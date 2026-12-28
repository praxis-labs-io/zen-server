//! Viewer streams relayed to other cores, including reattachment.

use super::*;
use std::collections::VecDeque;
use std::time::Instant;

/// A viewer here on a terminal there. It outlives a dropped line: when the
/// line is back, it is attached again on the same channel here.
#[derive(Clone)]
pub struct Relayed {
    pub automatic_input: bool,
    pub line: Arc<Line>,
    pub there: u32,
    pub conn: Arc<Conn>,
    pub machine: String,
    pub terminal: String,
    pub params: Value,
    /// When a person last typed into it here.
    pub typed_at: Option<Instant>,
    /// When it last came on screen here.
    pub shown_at: Instant,
    pub held: Held,
}

/// Keys typed into a relayed viewer while its line is down. Sent when it is
/// attached again within the cap of the first; past it, thrown away with
/// everything typed until then, so a half-typed command never runs.
#[derive(Clone, Default)]
pub struct Held {
    since: Option<Instant>,
    bytes: Vec<u8>,
    thrown: bool,
    /// When each key frame still possibly unwritten on the line was typed, oldest first.
    queued: VecDeque<Instant>,
}

impl Held {
    /// `typed`: when the oldest of `bytes` was typed; None when no longer known.
    fn push(&mut self, typed: Option<Instant>, frames: &[&[u8]]) {
        match (self.since, typed) {
            (_, None) => self.thrown = true,
            (Some(since), Some(typed)) => self.since = Some(since.min(typed)),
            (None, typed) => self.since = typed,
        }
        let len = self.bytes.len() + frames.iter().map(|f| f.len()).sum::<usize>();
        self.thrown |= self.since.is_some_and(|since| since.elapsed() > input_hold()) || len > wire::MAX_PENDING;
        if self.thrown {
            self.bytes = Vec::new();
        } else {
            frames.iter().for_each(|f| self.bytes.extend_from_slice(f));
        }
    }

    fn queued(&mut self, typed: Instant) {
        self.queued.push_back(typed);
        while self.queued.front().is_some_and(|at| at.elapsed() > input_hold()) {
            self.queued.pop_front();
        }
    }

    /// The line never wrote the last `frames` this viewer queued on it.
    fn handed_back(&mut self, frames: Vec<&[u8]>) {
        let typed = self.queued.len().checked_sub(frames.len()).map(|oldest| self.queued[oldest]);
        self.queued.clear();
        self.push(typed, &frames);
    }

    /// What to send on reattach, and when its oldest key was typed: nothing once past the cap.
    pub(super) fn take(&mut self) -> Option<(Instant, Vec<u8>)> {
        let held = std::mem::take(self);
        let since = held.since.filter(|since| !held.thrown && since.elapsed() <= input_hold())?;
        Some((since, held.bytes))
    }
}

/// Long enough for a line that drops and comes straight back; past it the
/// person has seen Not Connected, and what they typed is no longer one intent.
fn input_hold() -> Duration {
    crate::input::env_ms("HC_INPUT_HOLD_MS", 5000)
}

/// Frames a dead line never wrote: the keys among them wait for their viewer's reattach.
pub(super) fn hold_unwritten(st: &mut State, line: &Arc<Line>, frames: &[Vec<u8>]) {
    let mut keys: HashMap<(usize, u32), Vec<&[u8]>> = HashMap::new();
    for frame in frames {
        let Some(header) = frame.first_chunk::<{ wire::HEADER }>() else { continue };
        let Ok((there, wire::DATA, _)) = wire::decode_header(header) else { continue };
        if let Some((key, _)) = st.relayed.iter().find(|(_, r)| r.there == there && Arc::ptr_eq(&r.line, line)) {
            keys.entry(*key).or_default().push(&frame[wire::HEADER..]);
        }
    }
    for (key, frames) in keys {
        if let Some(r) = st.relayed.get_mut(&key) {
            r.held.handed_back(frames);
        }
    }
}

/// Why an opted-in stream was refused: a hop on the way lost resize support.
pub(super) const RESIZE_LOST: &str = "resize notifications lost";

/// Viewers left waiting by a dropped line to `m` get their terminal back. Keys
/// held meanwhile go out under the core lock relay_in takes, ahead of later keys,
/// and only to the terminal they were typed for: a name can find another one.
pub(super) async fn reattach(core: Arc<Core>, m: Machine, line: Arc<Line>) {
    let mut waiting: Vec<_> = core
        .lock()
        .relayed
        .iter()
        .filter(|(_, r)| r.machine == m.id && !Arc::ptr_eq(&r.line, &line))
        .map(|(k, r)| (*k, (r.typed_at, r.shown_at)))
        .collect();
    // Resumed viewers tie there and the last attached wins, so they attach in the core's leader order.
    waiting.sort_by_key(|(_, order)| *order);
    for (key @ (_, here), _) in waiting {
        let Some(r) = core.lock().relayed.get(&key).cloned() else { continue };
        // The screen is painted again; the viewer already has its history.
        let mut params = r.params.clone();
        params["history"] = 0.into();
        params["resumed"] = true.into();
        params["typed_ms_ago"] = r.typed_at.map(|at| at.elapsed().as_millis() as u64).into();
        negotiate_features(&line, &mut params);
        let deadline = deadline_for(&core, "terminal.attach", &params);
        let required = STREAM_FEATURES.into_iter().filter(|f| r.params[*f] == true).collect();
        let sink = ((r.conn.clone(), here), required);
        let reply = line.call_into(&m.name, "terminal.attach", params, Some(sink), deadline).await;
        let lost_resize = matches!(&reply, Err(e) if e.message == RESIZE_LOST);
        let mut st = core.lock();
        // Gone meanwhile (the viewer detached): nothing to resume.
        let Some(current) = st.relayed.get(&key).filter(|v| Arc::ptr_eq(&v.line, &r.line)) else {
            if let Ok(reply) = reply {
                close_remote_viewer(&line, &reply);
            }
            continue;
        };
        let reply = reply.ok();
        if r.automatic_input && reply.as_ref().is_some_and(|reply| !automatic_input(&line, reply)) {
            st.relayed.remove(&key);
            close_remote_viewer(&line, reply.as_ref().unwrap());
            r.conn.with(|out| out.close(here, b""));
            continue;
        }
        match reply.as_ref().and_then(|reply| reply["channel"].as_u64()) {
            Some(there) => {
                let there = there as u32;
                let address = reply.as_ref().and_then(|r| r["terminal"]["address"].as_str());
                let same_terminal = address == Some(current.terminal.as_str());
                let terminal = address.unwrap_or(&current.terminal).to_owned();
                let current = st.relayed.get_mut(&key).expect("still attached");
                current.line = line.clone();
                current.there = there;
                current.terminal = terminal;
                if !same_terminal {
                    current.held = Held::default();
                }
                if current.params["cols"] != r.params["cols"] || current.params["rows"] != r.params["rows"] {
                    resend_size(current);
                }
                if current.params["shown"] != r.params["shown"] {
                    let shown = current.params["shown"] != false;
                    let _ = line.frames.send(wire::encode(there, wire::SHOWN, &[shown as u8]));
                }
                if current.params["display"] != r.params["display"] {
                    let _ = line.frames.send(wire::encode(
                        there,
                        wire::FACTS,
                        current.params["display"].to_string().as_bytes(),
                    ));
                }
                let kept = current.held.clone();
                if let Some((since, held)) = current.held.take().filter(|(_, held)| !held.is_empty()) {
                    if line.frames.send(wire::encode(there, wire::DATA, &held)).is_ok() {
                        current.held.queued(since);
                        if current.params["observe"] != true {
                            current.typed_at = Some(Instant::now());
                        }
                    } else {
                        current.held = kept;
                    }
                }
            }
            None => {
                st.relayed.remove(&key);
                // A downgraded path must not deliver paints sized for the old
                // contract; any other failure still hands over what arrived.
                if lost_resize {
                    r.conn.with(|out| out.close(here, b""));
                } else {
                    r.conn.with(|out| out.finish(here, b""));
                }
            }
        }
    }
}

fn resend_size(viewer: &Relayed) {
    let cols = viewer.params["cols"].as_u64().unwrap_or_default() as u16;
    let rows = viewer.params["rows"].as_u64().unwrap_or_default() as u16;
    let size = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
    let _ = viewer.line.frames.send(wire::encode(viewer.there, wire::RESIZE, &size));
}

fn close_remote_viewer(line: &Line, reply: &Value) {
    if let Some(there) = reply["channel"].as_u64() {
        lock(&line.streams).remove(&(there as u32));
        let _ = line.frames.send(wire::encode(there as u32, wire::CLOSE, b""));
    }
}

pub(super) fn automatic_input(line: &Line, reply: &Value) -> bool {
    line.features.iter().any(|f| f == "automatic_input") && reply["automatic_input"] == true
}

const STREAM_FEATURES: [&str; 2] = ["resize_notifications", "size_owner"];

/// A hop that lacks a stream feature turns the viewer's request for it off.
pub(super) fn negotiate_features(line: &Line, params: &mut Value) {
    for feature in STREAM_FEATURES {
        if params[feature] == true && !line.features.iter().any(|f| f == feature) {
            params[feature] = false.into();
        }
    }
}

/// Opens a viewer here on a terminal there: the stream channel there is
/// relayed to a new channel on this connection, both ways.
pub async fn attach(core: &Core, conn: &Arc<Conn>, m: &Machine, mut params: Value) -> Result<Value, RpcError> {
    let line = line(core, m).await?;
    if !is_peer(core, conn) {
        params["origin"] = core.info.id.clone().into();
    }
    negotiate_features(&line, &mut params);
    let here = conn.new_channel();
    conn.with(|out| out.open_paused(here));
    let deadline = deadline_for(core, "terminal.attach", &params);
    match line
        .call_into(&m.name, "terminal.attach", params.clone(), Some(((conn.clone(), here), Vec::new())), deadline)
        .await
    {
        Ok(mut r) => {
            let there = r["channel"].as_u64().unwrap_or_default() as u32;
            let enabled = params["resize_notifications"] == true && r["resize_notifications"] == true;
            r["resize_notifications"] = enabled.into();
            params["resize_notifications"] = enabled.into();
            let size_owner = params["size_owner"] == true && r["size_owner"] == true;
            r["size_owner"] = size_owner.into();
            params["size_owner"] = size_owner.into();
            let automatic_input = automatic_input(&line, &r);
            r["automatic_input"] = automatic_input.into();
            let viewer = Relayed {
                automatic_input,
                line,
                there,
                conn: conn.clone(),
                machine: m.id.clone(),
                terminal: r["terminal"]["address"]
                    .as_str()
                    .or_else(|| params["terminal"].as_str())
                    .unwrap_or_default()
                    .into(),
                params,
                typed_at: None,
                shown_at: Instant::now(),
                held: Held::default(),
            };
            conn.outbox().set_relayed(here, true);
            core.lock().relayed.insert((conn_key(conn), here), viewer);
            r["channel"] = here.into();
            Ok(localize(core, &m.name, &[], r))
        }
        Err(e) => {
            conn.with(|out| out.close(here, b""));
            Err(e)
        }
    }
}

/// A viewer's frame for a relayed stream goes there. False: not relayed.
pub fn relay_in(core: &Core, conn: &Arc<Conn>, here: u32, kind: u8, payload: &[u8]) -> bool {
    // Local channels never relay: their credit must not wait while output is parsed.
    if !conn.outbox().is_relayed(here) {
        return false;
    }
    let mut st = core.lock();
    let key = (conn_key(conn), here);
    if kind == wire::CLOSE {
        let retired = retire(&mut st, key);
        if retired {
            conn.with(|out| out.close(here, b""));
        }
        return retired;
    }
    let Some(r) = st.relayed.get_mut(&key) else { return false };
    let resize = kind == wire::RESIZE && payload.len() == 4;
    let forwarded = r.line.frames.send(wire::encode(r.there, kind, payload)).is_ok();
    match (kind, forwarded) {
        (wire::DATA, true) => r.held.queued(Instant::now()),
        (wire::DATA, false) => r.held.push(Some(Instant::now()), &[payload]),
        _ => {}
    }
    if r.params["observe"] != true {
        if kind == wire::DATA && forwarded {
            r.typed_at = Some(Instant::now());
        } else if kind == wire::SHOWN && payload.first() == Some(&1) && r.params["shown"] == false {
            r.shown_at = Instant::now();
        }
    }
    // What a reattach after a dropped line brings back.
    if resize {
        r.params["cols"] = u16::from_le_bytes([payload[0], payload[1]]).into();
        r.params["rows"] = u16::from_le_bytes([payload[2], payload[3]]).into();
    } else if kind == wire::SHOWN {
        r.params["shown"] = (payload.first() == Some(&1)).into();
    } else if kind == wire::FACTS
        && let Ok(display) = serde_json::from_slice::<Value>(payload)
    {
        r.params["display"] = display;
    }
    // Read here: our stream to the viewer may send more, and so may the one there to us.
    if kind == wire::CREDIT && payload.len() == 4 {
        conn.with(|out| out.credit(here, u32::from_le_bytes(payload.try_into().unwrap()) as usize));
    }
    true
}

fn retire(st: &mut State, key: (usize, u32)) -> bool {
    let Some(r) = st.relayed.remove(&key) else { return false };
    lock(&r.line.streams).remove(&r.there);
    let _ = r.line.frames.send(wire::encode(r.there, wire::CLOSE, b""));
    true
}

/// A viewer's connection closed: its relayed streams there end.
pub fn conn_gone(core: &Core, conn: &Arc<Conn>) {
    let key = conn_key(conn);
    let mut st = core.lock();
    let gone: Vec<_> = st.relayed.keys().filter(|(k, _)| *k == key).copied().collect();
    for viewer in gone {
        retire(&mut st, viewer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_handed_back_keep_the_time_they_were_typed() {
        let stale = Instant::now() - input_hold() - Duration::from_millis(1);
        let mut held = Held::default();
        held.queued(stale);
        held.queued(Instant::now());
        held.handed_back(vec![b"old", b"new"]);
        assert!(held.take().is_none(), "a key typed past the cap is not sent, nor anything after it");
        let mut held = Held::default();
        held.queued(stale);
        held.queued(Instant::now());
        held.handed_back(vec![b"new"]);
        assert_eq!(held.take().unwrap().1, b"new", "the stale key was written; the fresh one is still sent");
    }
}
