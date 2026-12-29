// Modified by Praxis Labs.
//! Lines to other machines: the core keeps one framed connection open to each
//! machine it added, and calls naming `machine/…` go over it. The other way,
//! a core that dialed in (a peer) may have parents of terminals here: they
//! hear from them over the same line, or later from an outbox kept here.

use crate::machines::Machine;
use crate::notes::QueuedReport;
use crate::rpc::RpcError;
use crate::runtime::{Core, State, now_ms};
use crate::wire::{self, Conn};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

/// A viewer here that a stream there goes to: its connection and channel.
type Sink = (Arc<Conn>, u32);
/// A pending reply, its stream sink and the stream features its reply must confirm.
type Waiting = (oneshot::Sender<Value>, Option<(Sink, Vec<&'static str>)>);

pub(crate) mod folders;
mod mirror;
mod orphans;
mod peers;
mod put;
mod route;
mod run;
mod viewers;
#[cfg(test)]
use mirror::mirror_event;
pub use mirror::{Mirror, rename_mirror};
use mirror::{mirror_events, mirror_replace};
use orphans::deliver_orphan_notices;
pub use orphans::{forget_orphan_notices, orphaned, orphaned_afar, parent_afar_runs, send_orphan_notices};
pub use peers::{
    Peer, answerable, as_listed, called_there, from_peer, is_peer, parents_by_peer_id, peer_address, peer_joined,
    peer_left, peer_named, reply_in, tell_peer,
};
pub use route::{To, localize, route};
use run::forward_once;
#[cfg(test)]
use viewers::automatic_input;
use viewers::{RESIZE_LOST, negotiate_features, reattach};
pub use viewers::{Relayed, attach, conn_gone, relay_in};

#[cfg(test)]
mod detach_tests;
#[cfg(test)]
mod tests;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// One open line: calls go out on channel 0, replies come back by id;
/// attach streams there are relayed to viewers here.
pub struct Line {
    frames: mpsc::UnboundedSender<Vec<u8>>,
    pending: Mutex<HashMap<u64, Waiting>>,
    /// Stream channel there -> the viewer here. The core lock is never taken while this one is held.
    streams: Mutex<HashMap<u32, Sink>>,
    next: AtomicU64,
    /// The events subscription that keeps this machine's mirror: its call id,
    /// then its channel, and a line of events not yet whole.
    mirror: Mutex<(u64, Option<u32>, Vec<u8>)>,
    /// What the core there said it can do (its `hello`).
    features: Vec<String>,
    closed: AtomicBool,
    /// Puts in pieces take turns on it.
    bulk: put::Lane,
    /// Given up though it still hears from there (`remote/put.rs`): dialed again.
    pub(super) retired: tokio::sync::Notify,
}

impl Line {
    fn supports_folder_forwards(&self) -> bool {
        self.features.iter().any(|feature| feature == "folder_forward_ports")
    }

    fn new(frames: mpsc::UnboundedSender<Vec<u8>>, hello: &Value) -> Arc<Line> {
        let features = hello["features"].as_array().into_iter().flatten();
        Arc::new(Line {
            features: features.filter_map(|f| f.as_str().map(String::from)).collect(),
            frames,
            closed: AtomicBool::new(false),
            pending: Mutex::default(),
            streams: Mutex::default(),
            next: AtomicU64::new(2),
            mirror: Mutex::default(),
            bulk: Default::default(),
            retired: Default::default(),
        })
    }

    fn close(&self) {
        let mut pending = lock(&self.pending);
        self.closed.store(true, Ordering::Relaxed);
        pending.clear();
    }

    /// A reply to one of our calls: to whoever waits for it.
    fn take_reply(&self, mut reply: Value) {
        let Some((waiter, sink)) = reply["id"].as_u64().and_then(|id| lock(&self.pending).remove(&id)) else { return };
        if let (Some((sink, required)), Some(there)) = (sink, reply["result"]["channel"].as_u64()) {
            if required.iter().any(|f| reply["result"][*f] != true) {
                let _ = self.frames.send(wire::encode(there as u32, wire::CLOSE, b""));
                reply = crate::rpc::response(
                    reply["id"].clone(),
                    Err(RpcError::new("unavailable", RESIZE_LOST, "attach again")),
                );
            } else {
                lock(&self.streams).insert(there as u32, sink);
            }
        }
        let _ = waiter.send(reply);
    }

    fn message(&self, message: &Value) {
        let _ = self.frames.send(wire::encode(0, wire::DATA, message.to_string().as_bytes()));
    }

    /// A call bounded by its deadline and the line's health.
    pub async fn call(
        &self,
        machine: &str,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, RpcError> {
        self.call_into(machine, method, params, None, deadline).await
    }

    async fn call_with_report(
        &self,
        machine: &str,
        method: &str,
        mut params: Value,
        deadline: Duration,
        report: Option<QueuedReport>,
    ) -> Result<Value, RpcError> {
        let Some(report) = report else { return self.call(machine, method, params, deadline).await };
        let receipt = if self.features.iter().any(|f| f == "queued_report_receipt") {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            let mut pending = lock(&self.pending);
            if self.closed.load(Ordering::Relaxed) {
                None
            } else {
                pending.insert(id, (tx, None));
                params["delivery_id"] = id.into();
                Some((id, rx))
            }
        } else {
            None
        };
        let call = self.call(machine, method, params, deadline);
        let Some((id, mut receipt)) = receipt else {
            let result = call.await;
            if result.as_ref().is_ok_and(|r| r["queued"] != true) {
                report.delivered();
            }
            return result;
        };
        tokio::pin!(call);
        tokio::select! {
            biased;
            reply = &mut receipt => {
                if reply.is_ok_and(|r| r["result"] == true) {
                    report.delivered();
                } else {
                    drop(report);
                }
                call.await
            }
            result = &mut call => {
                if result.as_ref().is_ok_and(|r| r["queued"] == true) {
                    tokio::spawn(async move {
                        if receipt.await.is_ok_and(|r| r["result"] == true) {
                            report.delivered();
                        }
                    });
                } else {
                    lock(&self.pending).remove(&id);
                    if result.is_ok() {
                        report.delivered();
                    }
                }
                result
            }
        }
    }

    /// A call whose reply may open a stream (`channel`): it goes to `sink`
    /// from its first byte.
    async fn call_into(
        &self,
        machine: &str,
        method: &str,
        mut params: Value,
        sink: Option<(Sink, Vec<&'static str>)>,
        deadline: Duration,
    ) -> Result<Value, RpcError> {
        // It asks another machine before it changes anything: by its own timeout it could outlast this call.
        if method == "terminal.end_with_parent" {
            params["caller_waits_ms"] = (deadline.as_millis() as u64).into();
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        // Too big for one frame would end the whole line: refuse just this call.
        if req.len() > wire::MAX_PAYLOAD {
            return Err(RpcError::invalid_params(format!(
                "too big to send to {machine} ({} MB at most)",
                wire::MAX_PAYLOAD >> 20
            )));
        }
        let lost = || {
            RpcError::new(
                "unavailable",
                format!("lost the line to {machine} during the call"),
                "it may have happened there; check, then retry",
            )
        };
        let (tx, mut rx) = oneshot::channel();
        {
            let mut pending = lock(&self.pending);
            if self.closed.load(Ordering::Relaxed) {
                return Err(lost());
            }
            pending.insert(id, (tx, sink));
        }
        let _asked = Asked { line: self, id };
        let late = match method {
            "terminal.send" => crate::hints::Hint::ReadBeforeRetry.say(),
            "terminal.end_with_parent" => "it may already have completed; check the terminal before retrying".into(),
            _ => crate::hints::Hint::BusyOrStuck.say(),
        };
        self.frames.send(wire::encode(0, wire::DATA, req.as_bytes())).map_err(|_| lost())?;
        let reply = tokio::select! {
            reply = tokio::time::timeout(deadline, &mut rx) => reply.map_err(|_| {
                RpcError::new(
                    "unavailable",
                    format!("{machine} didn't answer within {} s", deadline.as_secs()),
                    late,
                )
            })?,
            () = crate::server::given_up(), if crate::server::stops_when_cancelled(method) => {
                // It may be done there with its reply on the way, or the reply is already here.
                let (why, hint) = match method {
                    "terminal.send" => (
                        format!("send cancelled, but the text may already have been typed on {machine}"),
                        "read the terminal before sending again",
                    ),
                    "terminal.wait" => ("the wait was cancelled".into(), "wait again if still needed"),
                    _ => (
                        format!("cancelled, but {machine} may already have made the change"),
                        "check the terminal before retrying",
                    ),
                };
                Ok(rx.try_recv().map_err(|_| RpcError::new("cancelled", why, hint))?)
            },
        };
        let reply = reply.map_err(|_| lost())?;
        match reply.get("error") {
            Some(e) => Err(RpcError::from_json(e)),
            None => Ok(reply["result"].clone()),
        }
    }
}

/// A call on its way: given up on (its deadline passed, or its caller went
/// away) before the reply came, the other side hears so and can stop it. A
/// call no longer pending was answered, or its line is gone.
struct Asked<'a> {
    line: &'a Line,
    id: u64,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if lock(&self.line.pending).remove(&self.id).is_some() {
            self.line.message(&json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": self.id}}));
        }
    }
}

pub enum LineState {
    Connecting,
    Connected(Arc<Line>),
    NeedsLogin {
        since_ms: u64,
    },
    /// Its hc speaks another protocol generation.
    NeedsUpdate {
        since_ms: u64,
    },
    Unreachable {
        since_ms: u64,
        why: String,
    },
}

/// A machine as `machine ls` and `ls` show it: its profile and its line now.
#[derive(Serialize, JsonSchema, Clone)]
pub struct MachineView {
    #[serde(flatten)]
    pub machine: Machine,
    /// connecting, connected, needs_login, needs_update or unreachable; in a
    /// `machine` event also removed.
    pub state: String,
    /// Since when it is not connected (ms since the epoch).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

pub fn view(st: &State, m: &Machine) -> MachineView {
    let (state, since_ms, why) = match st.lines.get(&m.id) {
        None | Some(LineState::Connecting) => ("connecting", None, None),
        Some(LineState::Connected(_)) => ("connected", None, None),
        Some(LineState::NeedsLogin { since_ms }) => ("needs_login", Some(*since_ms), None),
        Some(LineState::NeedsUpdate { since_ms }) => ("needs_update", Some(*since_ms), None),
        Some(LineState::Unreachable { since_ms, why }) => ("unreachable", Some(*since_ms), Some(why.clone())),
    };
    MachineView { machine: m.clone(), state: state.into(), since_ms, why }
}

/// A machine's line is now `state`: subscribers hear it when that changes
/// what `machine ls` shows.
fn set_line(core: &Core, st: &mut State, id: &str, state: LineState) {
    let machine = st.machines.iter().find(|m| m.id == id).cloned();
    let was = machine.as_ref().map(|m| json!(view(st, m)));
    st.lines.insert(id.into(), state);
    if let Some(m) = machine {
        let now = view(st, &m);
        if was != Some(json!(now)) {
            core.machine_event(st, &now);
        }
    }
    core.changed.notify_waiters();
}

fn reconnect_max() -> Duration {
    Duration::from_millis(std::env::var("HC_RECONNECT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(30_000))
}

/// Keeps the line to every added machine up.
pub fn start_all(core: &Arc<Core>) {
    let ids: Vec<String> = core.lock().machines.iter().map(|m| m.id.clone()).collect();
    for id in ids {
        keep_up(core, id);
    }
}

/// Dials the machine, holds the line, and dials again after a drop (backing
/// off to 30 s, or more slowly when a login is needed) until it is removed.
pub fn keep_up(core: &Arc<Core>, id: String) {
    let mut st = core.lock();
    set_line(core, &mut st, &id, LineState::Connecting);
    let task = tokio::spawn(supervise(core.clone(), id.clone()));
    if let Some(old) = st.line_tasks.insert(id, task.abort_handle()) {
        old.abort();
    }
}

pub fn forget(core: &Core, st: &mut State, id: &str) {
    forget_orphan_notices(core, st, id);
    for (address, mirror::Mirrored { shown, .. }) in st.mirrors.remove(id).unwrap_or_default() {
        core.deliver(st, "removed", &address, json!({}), &shown, Some(&shown));
    }
    if let Some(LineState::Connected(line)) = st.lines.remove(id) {
        line.close();
    }
    if let Some(task) = st.line_tasks.remove(id) {
        task.abort();
    }
    // Viewers waiting for it won't get it back.
    let waiting: Vec<(usize, u32)> = st.relayed.iter().filter(|(_, r)| r.machine == id).map(|(k, _)| *k).collect();
    for key in waiting {
        if let Some(r) = st.relayed.remove(&key) {
            r.conn.with(|out| out.finish(key.1, b""));
        }
    }
}

async fn supervise(core: Arc<Core>, id: String) {
    let mut backoff = Duration::from_millis(250);
    let mut login_backoff = Duration::ZERO;
    loop {
        let Some(m) = core.lock().machines.iter().find(|m| m.id == id).cloned() else { return };
        let down = |st: &mut State, why: String| {
            let since_ms = match st.lines.get(&id) {
                Some(
                    LineState::Unreachable { since_ms, .. }
                    | LineState::NeedsLogin { since_ms }
                    | LineState::NeedsUpdate { since_ms },
                ) => *since_ms,
                _ => now_ms(),
            };
            let state = match why.as_str() {
                "needs_login" => LineState::NeedsLogin { since_ms },
                "needs_update" => LineState::NeedsUpdate { since_ms },
                _ => LineState::Unreachable { since_ms, why },
            };
            set_line(&core, st, &id, state);
        };
        let hello = json!({"framed": true, "core": core.info, "calls_you": m.name, "features": crate::api::FEATURES});
        match crate::machines::dial(&core.paths, m.reach(), m.session.as_deref(), hello).await {
            Ok(d) if d.hello["core"]["id"] != m.id.as_str() => {
                down(&mut core.lock(), format!("a different core answers there ({})", d.hello["core"]["id"]));
            }
            Ok(d) => {
                backoff = Duration::from_millis(250);
                login_backoff = Duration::ZERO;
                // It may have been updated since it was added.
                {
                    let mut st = core.lock();
                    if st.machines.iter_mut().find(|x| x.id == id).is_some_and(|saved| saved.seen(&d.hello)) {
                        crate::machines::save(&core.paths.state, &st.machines);
                    }
                }
                hold(&core, &m, d).await;
                // Dial again at once: most drops are a restart there. Calls meanwhile
                // wait for that dial instead of failing; only a failed one is "down".
                set_line(&core, &mut core.lock(), &id, LineState::Connecting);
                continue;
            }
            Err(e) if e.kind == "needs_login" => {
                down(&mut core.lock(), "needs_login".into());
                // Slow enough that a failing key doesn't get the person banned (fail2ban, CrowdSec),
                // but an ssh-agent unlocked later still reconnects on its own.
                login_backoff = Duration::from_secs(match login_backoff.as_secs() {
                    0 => 120,
                    120 => 300,
                    _ => 600,
                });
                tokio::time::sleep(login_backoff).await;
                continue;
            }
            Err(e) if e.kind == "incompatible" => down(&mut core.lock(), "needs_update".into()),
            Err(e) => down(&mut core.lock(), e.message),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(reconnect_max());
    }
}

async fn refresh_status(core: &Arc<Core>, m: &Machine, line: &Arc<Line>) {
    loop {
        if let Ok(status) = line.call(&m.name, "server.status", json!({}), Duration::from_secs(2)).await {
            let mut st = core.lock();
            let Some(saved) = st.machines.iter_mut().find(|saved| saved.id == m.id) else { return };
            saved.keeps_running_after_logout = status["keeps_running_after_logout"].as_bool();
            saved.logout_linger_user = status["logout_linger_user"].as_str().map(String::from);
            if let Some(facts) = serde_json::from_value(status).ok().filter(|facts| *facts != saved.facts) {
                saved.facts = facts;
                crate::machines::save(&core.paths.state, &st.machines);
            }
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// Serves one open line until it closes.
async fn hold(core: &Arc<Core>, m: &Machine, mut d: crate::machines::Dialed) {
    let (frames, out) = mpsc::unbounded_channel::<Vec<u8>>();
    let line = Line::new(frames, &d.hello);
    {
        let mut st = core.lock();
        set_line(core, &mut st, &m.id, LineState::Connected(line.clone()));
        if st.orphan_notices.contains_key(&m.id) {
            tokio::spawn(deliver_orphan_notices(core.clone(), m.id.clone(), line.clone()));
        }
    }
    if !m.via && crate::platform::HAS_SHARED_SSH && line.supports_folder_forwards() {
        let (core, m, line) = (core.clone(), m.clone(), line.clone());
        tokio::task::spawn_blocking(move || {
            if let Err(error) = crate::forward::restore_folder_ports(&core.paths, &m, &line) {
                crate::log::line(format_args!(
                    "core: could not restore folder forward ports for {}: {}",
                    m.name, error.message
                ));
            }
        });
    }
    tokio::spawn(reattach(core.clone(), m.clone(), line.clone()));
    let refresh = refresh_status(core, m, &line);
    tokio::pin!(refresh);
    // Everything that happens there, to keep its mirror here and tell subscribers.
    let id = line.next.fetch_add(1, Ordering::Relaxed);
    lock(&line.mirror).0 = id;
    line.message(&json!({"jsonrpc": "2.0", "id": id, "method": "events.subscribe", "params": {}}));
    let stop = Arc::new(tokio::sync::Notify::new());
    let writer = tokio::spawn(write_line(core.clone(), Arc::downgrade(&line), d.stdin, out, stop.clone()));
    // ssh's own messages must not fill its pipe.
    let mut stderr = d.stderr;
    let drain = tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
    // It sends heartbeats: a machine silent this long is stuck, not quiet.
    let silence = crate::config::load(&core.paths.config).unwrap_or_default().machine_timeout()
        + crate::server::heartbeat_every();
    // Silence is no bytes at all: a big frame on a slow link keeps flowing.
    let heard = wire::Heard::default();
    let mut stdout = heard.watch(&mut d.stdout);
    let mut sends = crate::server::Sends::default();
    loop {
        let (channel, kind, payload) = tokio::select! {
            () = &mut refresh => break,
            frame = wire::read_frame(&mut stdout) => match frame {
                Ok(Some(frame)) => frame,
                _ => break,
            },
            () = line.retired.notified() => break,
            () = heard.silent_for(silence) => {
                crate::log::line(format_args!("core: {} sent nothing for {} s: line given up", m.name, silence.as_secs()));
                break;
            }
        };
        match (channel, kind) {
            (0, wire::DATA) => {
                let Ok(message) = serde_json::from_slice::<Value>(&payload) else { continue };
                let mirror_call = lock(&line.mirror).0;
                match message["method"].as_str() {
                    None if message["id"] == mirror_call => {
                        lock(&line.mirror).1 = message["result"]["channel"].as_u64().map(|c| c as u32);
                        mirror_replace(core, m, message["result"]["terminals"].as_array().cloned().unwrap_or_default());
                        if message["result"]["channel"].is_u64() {
                            // Docs are not in terminal snapshots: readers must refetch after a gap.
                            core.documents_missed(&mut core.lock());
                        }
                    }
                    None => line.take_reply(message),
                    Some("$/cancelRequest") => sends.cancel(Some(&message["params"]["id"].to_string())),
                    Some(_) => {
                        let cancelled = sends.track(&message);
                        drop(tokio::spawn(
                            crate::server::SEND_CANCELLED
                                .scope(cancelled, from_machine(core.clone(), m.clone(), line.clone(), message)),
                        ));
                    }
                }
            }
            (0, _) => {}
            (there, wire::DATA) if lock(&line.mirror).1 == Some(there) => {
                mirror_events(core, m, &line, &payload);
                let _ = line.frames.send(wire::encode(there, wire::CREDIT, &(payload.len() as u32).to_le_bytes()));
            }
            (there, wire::DATA) => {
                if let Some((conn, here)) = lock(&line.streams).get(&there) {
                    conn.with(|out| {
                        out.data(*here, &payload);
                    });
                }
            }
            (there, kind @ (wire::RESIZE | wire::SIZED_BY)) if kind != wire::RESIZE || payload.len() == 4 => {
                if let Some((conn, here)) = lock(&line.streams).get(&there) {
                    conn.with(|out| out.ordered(*here, kind, &payload));
                }
            }
            (there, wire::CLOSE) => {
                let mut st = core.lock();
                if let Some((conn, here)) = lock(&line.streams).remove(&there) {
                    st.relayed.remove(&(conn_key(&conn), here));
                    conn.with(|out| out.finish(here, &payload));
                }
            }
            _ => {}
        }
    }
    stop.notify_one();
    let _ = writer.await;
    drain.abort();
    // No longer the line to use, before anyone waiting hears it is lost (a
    // retry must not pick this dead line up again).
    {
        let mut st = core.lock();
        if matches!(st.lines.get(&m.id), Some(LineState::Connected(l)) if Arc::ptr_eq(l, &line)) {
            set_line(core, &mut st, &m.id, LineState::Connecting);
        }
    }
    // Calls still waiting on it fail now ("lost the line"), not at their deadline.
    line.close();
    // Viewers here hear that the line is gone and stay open; the programs keep
    // running there, and the viewers get them back with the line.
    let notice = lost_notice(&m.name);
    for (_, (conn, here)) in lock(&line.streams).drain() {
        if !conn.quiet_loss.load(Ordering::Relaxed) {
            conn.with(|out| {
                out.data(here, notice.as_bytes());
            });
        }
    }
    // Killed, not waited for: a Mac core once never heard the old ssh had
    // died and stayed "connecting" for good. It is reaped in the background.
    let _ = d.child.start_kill();
}

pub(crate) fn folder_forward_line(core: &Core, m: &Machine) -> Option<Arc<Line>> {
    match core.lock().lines.get(&m.id) {
        Some(LineState::Connected(line)) if line.supports_folder_forwards() => Some(line.clone()),
        _ => None,
    }
}

/// Writes frames to the line until a write fails or `stop`. Then it closes the
/// queue under the core lock that relay_in sends under, and holds the keys it
/// never wrote, so a key relay_in holds after that goes behind them.
async fn write_line(
    core: Arc<Core>,
    line: std::sync::Weak<Line>,
    mut stdin: impl tokio::io::AsyncWrite + Unpin,
    mut out: mpsc::UnboundedReceiver<Vec<u8>>,
    stop: Arc<tokio::sync::Notify>,
) {
    let unwritten = loop {
        let frame = tokio::select! {
            biased;
            () = stop.notified() => break None,
            frame = out.recv() => match frame {
                Some(frame) => frame,
                None => return,
            },
        };
        tokio::select! {
            biased;
            () = stop.notified() => break Some(frame),
            written = stdin.write_all(&frame) => if written.is_err() {
                break Some(frame);
            },
        }
    };
    let Some(line) = line.upgrade() else { return };
    let mut st = core.lock();
    out.close();
    let unwritten: Vec<_> = unwritten.into_iter().chain(std::iter::from_fn(|| out.try_recv().ok())).collect();
    viewers::hold_unwritten(&mut st, &line, &unwritten);
}

/// CAN first: the line may have dropped mid-sequence, which would swallow this.
fn lost_notice(machine: &str) -> String {
    format!("\x18\r\n[line to {machine} lost; reconnecting...]\r\n")
}

/// What a machine may ask of terminals here that are parents of its own.
const CALLS_BACK: &[&str] = &["terminal.send", "terminal.get", "terminal.read", "terminal.wait"];

/// A call or a note from a machine we dialed. It reaches only terminals here
/// that started work there: adding a machine gives it no say over the rest.
/// Its callers stay `<its id>/t3`: an id outlives the name it goes by here.
async fn from_machine(core: Arc<Core>, m: Machine, line: Arc<Line>, message: Value) {
    let method = message["method"].as_str().unwrap_or_default();
    if method == folders::OWNER_ALIVE {
        folders::answer_owner_probe(&core, &m, &line, &message);
        return;
    }
    let mut params = message["params"].clone();
    let key = if method == "notes" { "parent" } else { "terminal" };
    let parent = params[key].as_str().and_then(|t| {
        let st = core.lock();
        let id = st.reg.resolve(crate::addr::local(t, &core.info.id, &core.info.name).ok()?).ok()?;
        st.reg.terminals.get(&id).filter(|t| t.afar.contains(&m.id)).map(|_| id)
    });
    if method == "app.call" {
        let result = app_call_from(&core, &m, params).await;
        if let Some(id) = message.get("id") {
            line.message(&crate::rpc::app_response(id.clone(), result));
        }
        return;
    }
    if method == "notes" {
        if let (Some(id), Some(text)) = (parent, params["text"].as_str()) {
            core.lock().afar_notes.entry(id).or_default().push(text.into());
            let _ = core.jobs.send(crate::notes::Job::Notes(id));
        }
        return;
    }
    let result = match parent.filter(|_| CALLS_BACK.contains(&method)) {
        None => Err(RpcError::new(
            "denied",
            format!("{} may only reach the terminals here that started its own", m.name),
            "",
        )),
        Some(id) => {
            params["terminal"] = crate::terminals::address(id).into();
            if let Some(caller) = params["caller"].as_str() {
                params["caller"] = format!("{}/{caller}", m.id).into();
            }
            let call = crate::api::Call { core: &core, conn: None, plain: None };
            if method == "terminal.send"
                && let Some(id) = params["delivery_id"].as_u64()
            {
                let line = line.clone();
                send_with_receipt(&call, params, move |reply| line.message(&reply), id).await
            } else {
                crate::api::dispatch(&call, method, params).await
            }
        }
    };
    if let Some(id) = message.get("id") {
        line.message(&crate::rpc::response(id.clone(), result));
    }
}

pub(crate) async fn send_with_receipt(
    call: &crate::api::Call<'_>,
    params: Value,
    reply: impl FnOnce(Value) + Send + 'static,
    id: u64,
) -> Result<Value, RpcError> {
    let params = crate::rpc::parse_params(params)?;
    let sent = crate::api::send_with_receipt(
        call,
        params,
        Some(Box::new(move |delivered| reply(crate::rpc::response(id.into(), Ok(delivered.into()))))),
    )
    .await?;
    Ok(json!(sent))
}

/// A machine's terminal calls the app here, which decides what that terminal may reach.
async fn app_call_from(core: &Arc<Core>, m: &Machine, mut params: Value) -> Result<Value, RpcError> {
    let Some(caller) = params["caller"].as_str().filter(|c| !c.contains('/')) else {
        return Err(RpcError::new(
            "denied",
            format!("{} may call the app here only from one of its terminals", m.name),
            "",
        ));
    };
    let name = core
        .lock()
        .machines
        .iter()
        .find(|current| current.id == m.id)
        .map(|current| current.name.clone())
        .ok_or_else(|| RpcError::new("denied", "the calling machine is no longer registered here", ""))?;
    params["caller"] = format!("{name}/{caller}").into();
    params.as_object_mut().map(|p| p.remove("on"));
    let call = crate::api::Call { core, conn: None, plain: None };
    crate::api::dispatch(&call, "app.call", params).await
}

pub fn conn_key(conn: &Arc<Conn>) -> usize {
    Arc::as_ptr(conn) as usize
}

/// Returns once the machine's line is past dialing (or `machine_timeout` passed).
pub async fn dialed(core: &Core, id: &str) {
    let wait = crate::config::load(&core.paths.config).unwrap_or_default().machine_timeout();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if !matches!(core.lock().lines.get(id), Some(LineState::Connecting)) || tokio::time::Instant::now() >= deadline
        {
            return;
        }
        let _ = tokio::time::timeout_at(deadline, changed).await;
    }
}

/// The open line to `m` (waiting while it is first dialed), or why there is none.
async fn line(core: &Core, m: &Machine) -> Result<Arc<Line>, RpcError> {
    dialed(core, &m.id).await;
    let st = core.lock();
    match st.lines.get(&m.id) {
        Some(LineState::Connected(line)) => Ok(line.clone()),
        Some(LineState::NeedsLogin { .. }) => Err(RpcError::new(
            "unavailable",
            format!("{} needs a login typed by a person", m.name),
            crate::hints::Hint::Login(&m.name).say(),
        )),
        Some(LineState::NeedsUpdate { .. }) => Err(RpcError::new(
            "needs_update",
            format!("{}'s hc speaks another protocol generation", m.name),
            crate::hints::Hint::Update(&m.name).say(),
        )),
        Some(LineState::Unreachable { why, .. }) => Err(RpcError::new(
            "unavailable",
            format!("{} is unreachable: {why}", m.name),
            crate::hints::Hint::ComesBack.say(),
        )),
        _ => Err(RpcError::new("unavailable", format!("still connecting to {}", m.name), "try again in a moment")),
    }
}

/// A watch answers up to a second past its timeout while a burst settles.
const SETTLE_ROOM: Duration = Duration::from_secs(2);

/// Sends a call to `m` and returns the reply with addresses as this core sees them.
/// How long a call there may take: `machine_timeout`, plus the wait it asks
/// for when it waits (`wait`, a waited `run` or `send`), and template readiness.
fn deadline_for(core: &Core, method: &str, params: &Value) -> Duration {
    let config = crate::config::load(&core.paths.config).unwrap_or_default();
    if method == "machine.exec" {
        // Its own timeout, then the time to end everything it started.
        let secs = params["timeout"].as_f64().unwrap_or(crate::exec::DEFAULT_TIMEOUT).clamp(0.0, 600.0);
        return config.machine_timeout() + Duration::from_secs_f64(secs) + Duration::from_secs(5);
    }
    if method == "app.call" {
        return config.machine_timeout()
            + Duration::from_secs_f64(crate::api::app_call_timeout(params["timeout"].as_f64()));
    }
    if method == "folder.watch" {
        let secs = params["timeout"].as_f64().unwrap_or(crate::api::WATCH_TIMEOUT).clamp(0.0, 300.0);
        return config.machine_timeout() + Duration::from_secs_f64(secs) + SETTLE_ROOM;
    }
    let waits =
        method == "terminal.wait" || (params["wait"] == true && matches!(method, "terminal.run" | "terminal.send"));
    let wait = match params["timeout"].as_f64() {
        Some(secs) => secs,
        None => config.wait_timeout.unwrap_or(180.0),
    };
    // Only the remote core knows whether argv names one of its templates.
    let ready = if method == "terminal.run" { crate::templates::ready_timeout() } else { Duration::ZERO };
    config.machine_timeout()
        + ready
        + if waits { Duration::from_secs_f64(wait.clamp(0.0, 86_400.0)) } else { Duration::ZERO }
}

fn waits(method: &str, params: &Value) -> bool {
    method == "terminal.wait" || (params["wait"] == true && matches!(method, "terminal.run" | "terminal.send"))
}

fn line_lost(e: &RpcError) -> bool {
    e.message.starts_with("lost the line")
}

/// A wait there outlives a dropped line: once the line is back it waits
/// again, until its own deadline. A run is found again by a label it was
/// started with; its output is read once it is done.
async fn forward_waiting(core: &Core, m: &Machine, method: &str, mut params: Value) -> Result<Value, RpcError> {
    let deadline = tokio::time::Instant::now() + deadline_for(core, method, &params);
    let mark = (method == "terminal.run").then(crate::platform::random_hex);
    if let Some(mark) = &mark {
        params["labels"]["hc.run"] = mark.clone().into();
    }
    let first = match forward_once(core, m, method, params.clone(), None).await {
        Err(e) if line_lost(&e) && method != "terminal.send" => e,
        done => return done,
    };
    let mut target = params["terminal"].as_str().map(String::from);
    loop {
        if tokio::time::Instant::now() >= deadline || crate::server::cancelled() {
            return Err(first);
        }
        dialed(core, &m.id).await;
        if line(core, m).await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        if target.is_none()
            && let Some(mark) = &mark
        {
            let found =
                forward_once(core, m, "terminal.list", json!({"all": true, "labels": {"hc.run": mark}}), None).await;
            target = found.ok().and_then(|r| r["terminals"][0]["address"].as_str().map(String::from));
            if target.is_none() {
                return Err(first); // it never started there
            }
        }
        let Some(terminal) = target.clone() else { return Err(first) };
        let local = terminal.split_once('/').map_or(terminal.as_str(), |(_, t)| t).to_string();
        let left = deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs_f64();
        let mut wait = match method {
            "terminal.run" => {
                json!({"terminal": local, "caller": params["caller"], "output": params["output"], "from_start": true})
            }
            _ => params.clone(),
        };
        wait["timeout"] = left.into();
        let r = match forward_once(core, m, "terminal.wait", wait, None).await {
            Err(e) if line_lost(&e) => continue,
            other => other?,
        };
        return Ok(match method {
            "terminal.run" => {
                let mut record = forward_once(core, m, "terminal.get", json!({"terminal": local}), None).await?;
                let read = json!({"terminal": local, "lines": crate::api::FINISHED_LINES});
                let text = forward_once(core, m, "terminal.read", read, None)
                    .await
                    .map(|r| r["text"].clone())
                    .unwrap_or_default();
                let id = crate::terminals::parse_id(&local).unwrap_or_default();
                record["wait"] = r;
                record["output"] = crate::api::tail(text.as_str().unwrap_or_default().to_string(), id).into();
                record
            }
            "terminal.send" => json!({"status": r["status"], "turn": r["turn"], "wait": r}),
            _ => r,
        });
    }
}

pub async fn forward(core: &Core, m: &Machine, method: &str, params: Value) -> Result<Value, RpcError> {
    if method == "terminal.put" {
        return put::forward(core, m, params).await;
    }
    match waits(method, &params) {
        true => forward_waiting(core, m, method, params).await,
        false => forward_once(core, m, method, params, None).await,
    }
}

pub(crate) async fn forward_to(
    core: &Core,
    to: &To,
    method: &str,
    params: Value,
    report: Option<QueuedReport>,
) -> Result<Value, RpcError> {
    match to {
        To::Machine(m) if report.is_some() => forward_once(core, m, method, params, report).await,
        To::Machine(m) => forward(core, m, method, params).await,
        To::Peer { id, name } => {
            let found = core.lock().peer_lines.get(id).map(|(_, l)| l.clone());
            let line = found
                .ok_or_else(|| RpcError::new("unavailable", format!("{name} is not connected"), "try again later"))?;
            let calls_me = core.lock().peers.get(id).map(|p| p.calls_me.clone()).unwrap_or_default();
            // Reverse calls have no incoming heartbeat monitor: leave room for
            // a walked-away draft, but still bound a stuck peer. Its config may
            // differ: never shorten the default allowance using our local cap.
            let draft = if method == "terminal.send" {
                crate::input::draft_timeout(&core.paths.config)
                    .max(crate::input::default_draft_timeout())
                    .max(crate::input::quiet())
                    + crate::server::heartbeat_every().min(Duration::from_secs(5))
            } else {
                Duration::ZERO
            };
            let deadline = deadline_for(core, method, &params) + draft;
            let reply = line.call_with_report(name, method, params, deadline, report).await?;
            Ok(if method.starts_with("doc.") { reply } else { localize(core, name, &[calls_me.as_str()], reply) })
        }
    }
}
