// Modified by Praxis Labs.
//! Viewers: raw attach streams on framed connections. First paint, live
//! bytes (minus answered queries), input, and who sets the size.

use crate::holder_proto as proto;
use crate::relay::image_answer_wait;
use crate::rpc::RpcError;
use crate::runtime::{Core, State};
use crate::wire::Conn;
use ghostty_vt::Rgb;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

#[cfg(test)]
mod tests;

/// What a viewer's own terminal looks like, reported by the client.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Default, Debug, PartialEq)]
pub struct Display {
    /// Default foreground as `#rrggbb`.
    pub fg: Option<String>,
    /// Default background as `#rrggbb`.
    pub bg: Option<String>,
    /// Cursor color as `#rrggbb`.
    pub cursor: Option<String>,
    /// Cell size in pixels: `[width, height]`.
    pub cell: Option<[u32; 2]>,
    /// Palette colors as `#rrggbb`, from index 0; later indices keep the built-in palette.
    pub palette: Option<Vec<String>>,
}

pub struct Viewer {
    pub conn: Arc<Conn>,
    pub channel: u32,
    pub observe: bool,
    resize_notifications: bool,
    size_owner: bool,
    // The last SIZED_BY sent, so each change is told once.
    sized_by: Option<SizedBy>,
    // The machine whose person sits at this viewer; None through a relay too old to say.
    origin: Option<String>,
    repaint_pending: bool,
    size: (u16, u16),
    /// Whether its terminal is on its screen: a hidden viewer never sets the size.
    shown: bool,
    /// When a person last typed or pasted into it, kept across a dropped line.
    typed_at: Option<Instant>,
    /// When it last came on screen; None since it came back after a dropped line.
    shown_at: Option<Instant>,
    display: Display,
    /// An unfinished sequence exceeded continuation tracking; skip its tail.
    pub(crate) recovering: bool,
    answers: crate::relay::Answers,
}

impl Display {
    /// Answer the program's color and cell-size queries with these facts.
    pub(crate) fn apply(&self, screen: &mut ghostty_vt::Terminal) {
        if let Some(palette) = &self.palette {
            screen.set_palette(&palette.iter().take(256).map_while(|c| rgb(Some(c))).collect::<Vec<_>>());
        }
        screen.set_display(
            rgb(self.fg.as_deref()),
            rgb(self.bg.as_deref()),
            rgb(self.cursor.as_deref()),
            self.cell.map(|[w, h]| (w, h)),
        );
    }
}

/// Moving the pointer is not typing: only mouse reports, each with the motion bit.
fn mouse_motion_only(bytes: &[u8]) -> bool {
    mouse_reports_only(bytes, |button| button & 32 != 0)
}

/// Whether `bytes` are only mouse reports, each with a button code `counts` accepts.
fn mouse_reports_only(mut bytes: &[u8], counts: impl Fn(u32) -> bool) -> bool {
    while let Some((button, rest)) = mouse_report(bytes) {
        if !counts(button) {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        bytes = rest;
    }
    false
}

/// A mouse report's button code and the bytes after it, in SGR (`ESC [ < b ; x ; y M`),
/// urxvt (`ESC [ b ; x ; y M`), X10 or UTF-8 (`ESC [ M b x y`) form.
/// None when it is not one, or is cut off.
pub(crate) fn mouse_report(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let rest = bytes.strip_prefix(b"\x1b[")?;
    if let Some(mut rest) = rest.strip_prefix(b"M") {
        let mut codes = [0; 3];
        for code in &mut codes {
            (*code, rest) = match rest {
                [a @ 0xc2..=0xdf, b @ 0x80..=0xbf, rest @ ..] => (u32::from(a & 0x1f) << 6 | u32::from(b & 0x3f), rest),
                [0xc2..=0xdf] | [] => return None,
                [a, rest @ ..] => (u32::from(*a), rest),
            };
        }
        return Some((codes[0].saturating_sub(32), rest));
    }
    let (sgr, rest) = rest.strip_prefix(b"<").map_or((false, rest), |rest| (true, rest));
    let end = rest.iter().position(|b| !b.is_ascii_digit() && *b != b';')?;
    let fields: Vec<u32> =
        rest[..end].split(|b| *b == b';').map(|f| std::str::from_utf8(f).ok()?.parse().ok()).collect::<Option<_>>()?;
    let button = match (rest[end], sgr) {
        (b'M' | b'm', true) => fields[0],
        (b'M', false) => fields[0].saturating_sub(32),
        _ => return None,
    };
    (fields.len() == 3).then_some((button, &rest[end + 1..]))
}

/// The shown typing viewer a person typed into last; with none typed, the one shown last.
fn leader(viewers: &[Viewer]) -> Option<&Viewer> {
    viewers.iter().filter(|v| !v.observe && v.shown).max_by_key(|v| (v.typed_at, v.shown_at))
}

fn rgb(hex: Option<&str>) -> Option<Rgb> {
    let hex = hex?.strip_prefix('#')?;
    let n = u32::from_str_radix(hex, 16).ok().filter(|_| hex.len() == 6)?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

#[derive(Clone, PartialEq)]
enum SizedBy {
    This,
    Machine(String),
    // A viewer relayed by a core too old to name its machine.
    UnknownMachine,
    Nobody,
}

/// A new viewer's channel and the stream features it was granted.
pub struct Attached {
    pub channel: u32,
    pub resize_notifications: bool,
    pub size_owner: bool,
}

pub struct AttachRequest {
    pub observe: bool,
    pub resize_notifications: bool,
    pub size_owner: bool,
    /// The machine the viewer's person sits at: SIZED_BY names it to the others.
    pub origin: Option<String>,
    pub history: usize,
    pub size: (u16, u16),
    pub display: Display,
    pub resumed: bool,
    pub typed_ms_ago: Option<u64>,
    pub shown: bool,
}

impl Core {
    /// Adds a viewer: queues the first paint, then every live byte follows in order.
    pub fn attach(&self, conn: &Arc<Conn>, id: u32, req: AttachRequest) -> Result<Attached, RpcError> {
        let mut st = self.lock();
        if let Some(t) = st.reg.terminals.get(&id) {
            t.check_program()?;
        }
        if !st.screens.contains_key(&id) {
            return Err(RpcError::new(
                "finished",
                format!("{} has finished", crate::terminals::address(id)),
                crate::hints::Hint::ReadWhatItLeft(&crate::terminals::address(id)).say(),
            ));
        }
        let channel = conn.new_channel();
        let recovering = st.screens[&id].continuation().is_none();
        // A typing viewer that hears RESIZE must also hear whose size it is, or it cannot place the paint.
        let size_owner = req.size_owner && req.origin.is_some();
        let resize_notifications = req.resize_notifications && (req.observe || size_owner);
        st.viewers.entry(id).or_default().push(Viewer {
            conn: conn.clone(),
            channel,
            observe: req.observe,
            resize_notifications,
            size_owner,
            sized_by: None,
            origin: req.origin,
            repaint_pending: false,
            size: req.size,
            shown: req.shown,
            typed_at: req
                .typed_ms_ago
                .filter(|_| req.resumed)
                .and_then(|ms| Instant::now().checked_sub(std::time::Duration::from_millis(ms))),
            shown_at: (req.shown && !req.resumed).then(Instant::now),
            display: req.display,
            recovering,
            answers: Default::default(),
        });
        if !req.observe {
            self.apply_size(&mut st, id);
        }
        let sized_by = (size_owner && !leader_is_unsized(&st, id))
            .then(|| self.sized_by_for(&st, id, st.viewers[&id].last().expect("viewer just added")));
        st.viewers.get_mut(&id).unwrap().last_mut().unwrap().sized_by = sized_by.clone();
        let viewer = st.viewers[&id].last().expect("viewer just added");
        let paint = first_paint(&st, id, req.history, reflows(viewer, st.screens[&id].size().0));
        st.viewers.get_mut(&id).unwrap().last_mut().unwrap().repaint_pending = false;
        conn.with(|out| {
            out.open_paused(channel);
            if let Some(by) = &sized_by {
                out.ordered(channel, crate::wire::SIZED_BY, &sized_by_payload(by));
            }
            if resize_notifications {
                let t = &st.reg.terminals[&id];
                let size = [t.cols.to_le_bytes(), t.rows.to_le_bytes()].concat();
                out.resize(channel, &size);
            }
            out.data(channel, &paint);
        });
        drop(st);
        crate::log::line(format_args!(
            "core: a {} attached to {} at {}x{}, channel {channel}",
            if req.observe { "observer" } else { "viewer" },
            crate::terminals::address(id),
            req.size.0,
            req.size.1
        ));
        Ok(Attached { channel, resize_notifications, size_owner })
    }

    /// A single runtime task owns image deadlines, including output from holder threads.
    pub async fn expire_image_answers(self: Arc<Self>) {
        loop {
            let next = {
                let mut st = self.lock();
                let now = tokio::time::Instant::now();
                let due: Vec<_> = st
                    .image_deadlines
                    .iter()
                    .filter(|(_, (_, at))| *at <= now)
                    .map(|(&id, &(wait, _))| (id, wait))
                    .collect();
                for (id, wait) in due {
                    st.image_deadlines.remove(&id);
                    let late = st.relays.get_mut(&id).map(|r| r.expire(wait)).unwrap_or_default();
                    let Some(gate) = st.gates.get_mut(&id) else { continue };
                    let late = gate.viewer(&late, false);
                    if let Some(link) = st.link(id) {
                        link.input(id, &late);
                    }
                }
                st.image_deadlines.values().map(|&(_, at)| at).min()
            };
            match next {
                Some(at) => tokio::select! {
                    _ = tokio::time::sleep_until(at) => {}
                    _ = self.image_due.notified() => {}
                },
                None => self.image_due.notified().await,
            }
        }
    }

    /// Program output: through the relay to the screen and every viewer,
    /// then whatever status or title it reported.
    pub fn output(self: &Arc<Self>, st: &mut State, id: u32, bytes: &[u8]) {
        self.resume_output(st, id, bytes, crate::runtime::now_ms());
        st.last_output.insert(id, Instant::now());
        *st.output_seq.entry(id).or_default() += 1;
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            t.printed += bytes.iter().filter(|b| **b == b'\n').count() as u64;
        }
        // While a read scrolls the app, its frames are ours alone: viewers get one repaint after.
        let scrolling = st.stitching.contains(&id);
        let instance = st.reg.terminals.get(&id).and_then(|t| t.holder.clone());
        let State { screens, relays, viewers, holders, output_watch, gates, .. } = st;
        let holder = holders.iter().find(|l| Some(&l.instance) == instance.as_ref());
        let Some(screen) = screens.get_mut(&id) else { return };
        let relay = relays.entry(id).or_default();
        let recovering = viewers.get(&id).into_iter().flatten().any(|v| v.recovering);
        let (out, recovered) =
            if recovering { relay.feed_to_ground(screen, bytes) } else { (relay.feed(screen, bytes), None) };
        let win32_input = relay.win32_input.take();
        if !scrolling {
            relay.remember(&out);
        }
        if let Some(watchers) = output_watch.get_mut(&id).filter(|_| !scrolling) {
            watchers.retain(|w| w.send(out.clone()).is_ok());
        }
        relay.expect_answers(viewers.get_mut(&id).into_iter().flatten().filter(|v| !v.observe).map(|v| &mut v.answers));
        let (replies, wait) = relay.take_replies(screen, answering(viewers.get(&id)));
        let replies = ordered_replies(gates.entry(id).or_default(), &replies);
        if let Some(link) = holder {
            link.input(id, &replies);
        }
        if let Some(wait) = wait {
            st.image_deadlines.insert(id, (wait, tokio::time::Instant::now() + image_answer_wait()));
            self.image_due.notify_one();
        }
        let reports = screen.take_status_reports();
        let title = screen.take_title_changed().then(|| screen.title());
        let full_screen = screen.alt_screen();
        // Before any repaint below, so it carries the mode this output just set.
        if let Some(on) = win32_input
            && let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.win32_input != on)
        {
            t.win32_input = on;
            self.save(st);
        }
        let recovered = recovered.map(|(at, paint)| {
            let mut paint = paint_state(st, id, paint);
            paint.extend_from_slice(&out[at..]);
            paint
        });
        let mut behind = Vec::new();
        for (index, v) in st.viewers.get_mut(&id).into_iter().flatten().enumerate().filter(|_| !scrolling) {
            if v.repaint_pending {
                continue;
            }
            let bytes = if v.recovering {
                let Some(paint) = &recovered else { continue };
                v.recovering = false;
                paint
            } else {
                &out
            };
            v.conn.with(|ob| {
                if !ob.data(v.channel, bytes) {
                    behind.push(index);
                }
            });
        }
        if !behind.is_empty() {
            let paints = paints_for(st, id, behind.iter().map(|&index| &st.viewers[&id][index]));
            let cols = st.screens[&id].size().0;
            let recovering = st.screens[&id].continuation().is_none();
            let viewers = st.viewers.get_mut(&id).expect("viewers with queued output");
            for index in behind {
                let v = &mut viewers[index];
                v.recovering = recovering;
                let paint = repaint(&paints, v, cols);
                v.conn.with(|ob| {
                    ob.data(v.channel, paint);
                });
            }
        }
        if full_screen && let Some(t) = st.reg.terminals.get_mut(&id) {
            t.full_screen = true;
        }
        if !reports.is_empty() {
            self.report_status(st, id, &reports);
        }
        if let Some(title) = title {
            st.reg.terminals.get_mut(&id).expect("live terminal").title = title.clone();
            self.save_soon();
            self.emit(st, "title", id, serde_json::json!({"title": title}));
        }
    }

    /// Applies 7501 reports and tells subscribers what changed.
    pub fn report_status(&self, st: &mut State, id: u32, reports: &[ghostty_vt::StatusReport]) {
        let word = |st: &State| crate::status::current_word(&st.reg.terminals[&id]).map(String::from);
        let mut word_changed = false;
        for r in reports {
            let was = word(st);
            self.take_report(st, id, r);
            word_changed |= word(st) != was;
        }
        // Losing the holder too (a reboot) leaves no tail to replay: queue a new word,
        // and with it a turn or news, for immediate persistence. Messages and progress can wait.
        if word_changed { self.save(st) } else { self.save_soon() }
    }

    /// Applies one 7501 report. A block from rest is held instead, and a later
    /// root report drops it unapplied: it applies only once it lasts `status::block_settle()`.
    pub fn take_report(&self, st: &mut State, id: u32, r: &ghostty_vt::StatusReport) {
        let t = st.reg.terminals.get_mut(&id).expect("live terminal");
        let held = if r.id.is_empty() { t.held.take() } else { None };
        if crate::status::waits_to_settle(t, r) {
            let seq = match held {
                Some(h) if h.status.state == r.state && h.seq != 0 => h.seq,
                _ => {
                    let seq = crate::status::next_hold();
                    drop(self.jobs.send(crate::notes::Job::Settle(id, seq)));
                    seq
                }
            };
            t.held = Some(crate::status::HeldBlock { seq, status: crate::status::Status::from(r) });
            crate::status::track_block(t);
            return;
        }
        let change = crate::status::apply(t, r);
        self.status_changed(st, id, change);
    }

    pub fn status_changed(&self, st: &mut State, id: u32, change: crate::status::Change) {
        let t = st.reg.terminals.get_mut(&id).expect("reported terminal");
        if change.root_report && t.kept_task_got_ready() {
            st.gates.entry(id).or_default().forget_draft();
        }
        let t = st.reg.terminals.get_mut(&id).expect("reported terminal");
        let first_task_finished = t.first_task_turn.is_some_and(|turn| {
            t.turn > turn
                || (change.root_report
                    && t.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "done" | "blocked" | "error")))
        });
        if first_task_finished {
            t.first_task_turn = None;
        }
        let (status, records, turn, reported) = (t.status.clone(), t.records.clone(), t.turn, t.reported);
        let first_task = t.awaits_first_task();
        if change.status {
            self.emit(
                st,
                "status",
                id,
                serde_json::json!({"status": status, "records": records, "reported": reported, "first_task": first_task}),
            );
        }
        if (change.turn_ended || change.rested) && status.is_some() {
            st.interrupted_by_parent.remove(&id);
            if st.ended_by_parent.get(&id).is_some_and(|at| !crate::terminals::still_closing(at.elapsed())) {
                st.ended_by_parent.remove(&id);
            }
        }
        if change.turn_ended {
            let state = status.map(|s| s.state);
            self.emit(st, "turn", id, serde_json::json!({"turn": turn, "state": state, "first_task": first_task}));
        }
        if !st.reg.terminals[&id].is_live() {
            return;
        }
        if change.rested {
            self.rested(st, id, change.left_block);
        } else if change.turn_ended || change.stuck || first_task_finished {
            self.news(st, id);
        } else if change.resumed {
            self.resumed(st, id, change.left_block);
        } else if change.unblocked {
            self.unblocked(st, id, change.left_block);
        } else {
            self.back_from_rest(st, id);
        }
    }

    fn viewer<'a>(st: &'a mut State, conn: &Arc<Conn>, channel: u32) -> Option<(u32, &'a mut Viewer)> {
        st.viewers.iter_mut().find_map(|(id, vs)| {
            vs.iter_mut().find(|v| Arc::ptr_eq(&v.conn, conn) && v.channel == channel).map(|v| (*id, v))
        })
    }

    /// Typing makes a viewer the one whose size and colors count while it is shown.
    fn typed(&self, st: &mut State, conn: &Arc<Conn>, channel: u32) -> Option<u32> {
        let (id, v) = Self::viewer(st, conn, channel).filter(|(_, v)| !v.observe)?;
        v.typed_at = Some(Instant::now());
        let machine = v.origin.clone();
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            if t.last_typed.as_ref().is_none_or(|last| last.machine != machine) {
                self.save_soon();
            }
            t.last_typed = Some(crate::terminals::LastTyped { machine, ms: crate::runtime::now_ms() });
        }
        self.apply_size(st, id);
        Some(id)
    }

    pub fn viewer_input(&self, conn: &Arc<Conn>, channel: u32, bytes: &[u8], automatic: bool) {
        let mut st = self.lock();
        let id = if automatic || mouse_motion_only(bytes) {
            Self::viewer(&mut st, conn, channel).filter(|(_, v)| !v.observe).map(|(id, _)| id)
        } else {
            self.typed(&mut st, conn, channel)
        };
        if let Some(id) = id {
            if !automatic && !bytes.is_empty() && !mouse_reports_only(bytes, |_| true) {
                st.gates.entry(id).or_default().pressed_keys();
            }
            let (bytes, answered) = Self::viewer(&mut st, conn, channel).unwrap().1.answers.input(bytes, automatic);
            let mut now = Vec::new();
            let mut from = 0;
            let viewer = Some((conn, channel));
            // Insert at the complete answer, before any trailing unfinished APC.
            // Queue both through the gate so expiry cannot overtake them.
            for (end, query) in answered {
                now.extend(st.gates.entry(id).or_default().viewer_from(&bytes[from..end], !automatic, viewer));
                let waited = st.relays.get_mut(&id).map(|r| r.answered(&[(end, query)])).unwrap_or_default();
                now.extend(st.gates.entry(id).or_default().viewer(&waited, false));
                from = end;
            }
            now.extend(st.gates.entry(id).or_default().viewer_from(&bytes[from..], !automatic, viewer));
            if let Some(link) = st.link(id) {
                link.input(id, &now);
            }
        }
    }

    /// A viewer's new size: the terminal takes it only while that viewer leads.
    pub fn viewer_resize(&self, conn: &Arc<Conn>, channel: u32, cols: u16, rows: u16) {
        let mut st = self.lock();
        let Some((id, v)) = Self::viewer(&mut st, conn, channel) else { return };
        v.size = (cols, rows);
        if !v.observe {
            self.apply_size(&mut st, id);
        }
    }

    /// A viewer's terminal came on its screen or left it.
    pub fn viewer_shown(&self, conn: &Arc<Conn>, channel: u32, shown: bool) {
        let mut st = self.lock();
        let Some((id, v)) = Self::viewer(&mut st, conn, channel).filter(|(_, v)| !v.observe) else { return };
        if v.shown == shown {
            return;
        }
        v.shown = shown;
        if shown {
            v.shown_at = Some(Instant::now());
        }
        self.apply_size(&mut st, id);
    }

    pub fn viewer_facts(&self, conn: &Arc<Conn>, channel: u32, display: Display) {
        let mut st = self.lock();
        let Some((id, v)) = Self::viewer(&mut st, conn, channel) else { return };
        v.display.fg = display.fg.or(v.display.fg.take());
        v.display.bg = display.bg.or(v.display.bg.take());
        v.display.cursor = display.cursor.or(v.display.cursor.take());
        v.display.cell = display.cell.or(v.display.cell);
        v.display.palette = display.palette.or(v.display.palette.take());
        let display = leader(&st.viewers[&id])
            .filter(|v| Arc::ptr_eq(&v.conn, conn) && v.channel == channel)
            .map(|v| v.display.clone());
        if let Some(display) = display {
            self.apply_display(&mut st, id, Some(&display));
        }
    }

    /// Focus changes reach programs that asked for them.
    pub fn viewer_focus(&self, conn: &Arc<Conn>, channel: u32, focused: bool) {
        let mut st = self.lock();
        let id = Self::viewer(&mut st, conn, channel).filter(|(_, v)| !v.observe).map(|(id, _)| id);
        if let Some(id) = id
            && st.screens.get(&id).is_some_and(|s| s.dec_mode(1004))
            && let Some(link) = st.link(id)
        {
            link.input(id, if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    /// A viewer left (`channel` = None: the whole connection went away).
    pub fn detach(&self, conn: &Arc<Conn>, channel: Option<u32>) {
        let mut st = self.lock();
        self.unsubscribe(&mut st, conn, channel);
        let mut touched = Vec::new();
        let mut left = Vec::new();
        for (id, vs) in st.viewers.iter_mut() {
            let mut typing_left = false;
            vs.retain(|v| {
                let leaves = Arc::ptr_eq(&v.conn, conn) && channel.is_none_or(|c| c == v.channel);
                typing_left |= leaves && !v.observe;
                if leaves {
                    left.push((*id, v.channel, v.observe));
                }
                !leaves
            });
            if typing_left {
                touched.push(*id);
            }
        }
        st.viewers.retain(|_, vs| !vs.is_empty());
        for id in touched {
            self.apply_size(&mut st, id);
        }
        drop(st);
        for (id, channel, observe) in left {
            crate::log::line(format_args!(
                "core: a {} left {}, channel {channel}",
                if observe { "observer" } else { "viewer" },
                crate::terminals::address(id)
            ));
        }
    }

    /// The leader sets size and display facts. With typing viewers but none
    /// shown, the size stays; with no typing viewer, the terminal runs headless.
    fn apply_size(&self, st: &mut State, id: u32) {
        if !leader_is_unsized(st, id) {
            self.tell_size_owner(st, id);
        }
        let typing = st.viewers.get(&id).is_some_and(|vs| vs.iter().any(|v| !v.observe));
        let leader = st.viewers.get(&id).and_then(|vs| leader(vs));
        if typing && leader.is_none() {
            return;
        }
        let (cols, rows) = leader.map_or_else(|| self.headless(), |v| v.size);
        let display = leader.map(|v| v.display.clone());
        if !st.screens.contains_key(&id) {
            return;
        }
        self.apply_display(st, id, display.as_ref());
        let rec = st.reg.terminals.get_mut(&id).expect("live terminal");
        if (rec.cols, rec.rows) == (cols, rows) || cols == 0 || rows == 0 {
            return;
        }
        st.screens.get_mut(&id).expect("live screen").resize(cols, rows);
        rec.cols = cols;
        rec.rows = rows;
        if let Some(link) = st.link(id) {
            link.send(&proto::json_frame(proto::RESIZE, id, &proto::Size { cols, rows }));
        }
        let size = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
        for v in st.viewers.get_mut(&id).into_iter().flatten().filter(|v| v.resize_notifications) {
            v.repaint_pending = true;
            v.conn.repaints.store(true, Ordering::SeqCst);
            v.conn.with(|out| out.resize(v.channel, &size));
        }
        self.save_soon();
        self.emit(st, "size", id, serde_json::json!({"cols": cols, "rows": rows}));
    }

    fn sized_by_for(&self, st: &State, id: u32, viewer: &Viewer) -> SizedBy {
        let Some(leader) = st.viewers.get(&id).and_then(|vs| leader(vs)) else { return SizedBy::Nobody };
        if Arc::ptr_eq(&leader.conn, &viewer.conn) && leader.channel == viewer.channel {
            return SizedBy::This;
        }
        leader.origin.clone().map_or(SizedBy::UnknownMachine, SizedBy::Machine)
    }

    // Ahead of any RESIZE, so a viewer knows whose grid the next paint is drawn for.
    fn tell_size_owner(&self, st: &mut State, id: u32) {
        let Some(viewers) = st.viewers.get(&id) else { return };
        let told: Vec<_> = viewers
            .iter()
            .map(|v| Some(self.sized_by_for(st, id, v)).filter(|by| v.size_owner && v.sized_by.as_ref() != Some(by)))
            .collect();
        for (v, by) in st.viewers.get_mut(&id).unwrap().iter_mut().zip(told) {
            let Some(by) = by else { continue };
            v.conn.with(|out| out.ordered(v.channel, crate::wire::SIZED_BY, &sized_by_payload(&by)));
            v.sized_by = Some(by);
        }
    }

    /// Serialize only the latest grid, when a viewer has credit to receive it.
    pub fn prepare_repaints(&self, conn: &Arc<Conn>) {
        // Most wakes have nothing to repaint: they must not wait while output is parsed.
        if !conn.repaints.load(Ordering::SeqCst) {
            return;
        }
        let mut st = self.lock();
        let ids: Vec<u32> = st.viewers.keys().copied().collect();
        for id in ids {
            self.queue_resize_paints(&mut st, id, Some(conn));
        }
        // Still set for a viewer without credit: its paint goes when credit wakes the writer.
        let waiting = st.viewers.values().flatten().any(|v| v.repaint_pending && Arc::ptr_eq(&v.conn, conn));
        conn.repaints.store(waiting, Ordering::SeqCst);
    }

    /// On exit there will be no later writer pass over this screen.
    pub(crate) fn queue_resize_paints(&self, st: &mut State, id: u32, conn: Option<&Arc<Conn>>) {
        let ready = |v: &Viewer| {
            v.repaint_pending && conn.is_none_or(|conn| Arc::ptr_eq(&v.conn, conn) && conn.outbox().can_send(v.channel))
        };
        if !st.viewers.get(&id).into_iter().flatten().any(ready) {
            return;
        }
        let paints = paints_for(st, id, st.viewers[&id].iter().filter(|v| ready(v)));
        let cols = st.screens[&id].size().0;
        let recovering = st.screens[&id].continuation().is_none();
        for v in st.viewers.get_mut(&id).into_iter().flatten().filter(|v| ready(v)) {
            let paint = repaint(&paints, v, cols);
            v.conn.with(|out| {
                out.data(v.channel, paint);
            });
            v.repaint_pending = false;
            v.recovering = recovering;
        }
    }

    fn apply_display(&self, st: &mut State, id: u32, display: Option<&Display>) {
        let answering = answering(st.viewers.get(&id));
        let State { screens, relays, .. } = st;
        let Some(screen) = screens.get_mut(&id) else { return };
        if let Some(d) = display {
            d.apply(screen);
        }
        // Display changes can notify an idle program, even without a resize or output.
        // In order behind a viewer's image answer; only output begins a wait.
        let (replies, _) = relays.entry(id).or_default().take_replies(screen, answering);
        let replies = ordered_replies(st.gates.entry(id).or_default(), &replies);
        if let Some(link) = st.link(id) {
            link.input(id, &replies);
        }
    }
}

// A leader with no grid yet sets no size, so nobody is told it does until it has one.
fn leader_is_unsized(st: &State, id: u32) -> bool {
    st.viewers.get(&id).and_then(|vs| leader(vs)).is_some_and(|v| v.size.0 == 0 || v.size.1 == 0)
}

fn sized_by_payload(by: &SizedBy) -> Vec<u8> {
    match by {
        SizedBy::This => serde_json::json!({}),
        SizedBy::Machine(machine) => serde_json::json!({ "machine": machine }),
        SizedBy::UnknownMachine => serde_json::json!({ "machine": null }),
        SizedBy::Nobody => serde_json::json!({ "nobody": true }),
    }
    .to_string()
    .into_bytes()
}

/// DA1 must follow already queued viewer answers, even after their relay wait ended.
/// Prompt queries and other screen replies remain immediate.
fn ordered_replies(gate: &mut crate::input::Gate, replies: &[u8]) -> Vec<u8> {
    let mut now = Vec::with_capacity(replies.len());
    let mut i = 0;
    while i < replies.len() {
        if let Some(n) = crate::relay::da1_len(&replies[i..]) {
            now.extend(gate.viewer(&replies[i..i + n], false));
            i += n;
        } else {
            now.push(replies[i]);
            i += 1;
        }
    }
    now
}

/// Whether a viewer could answer an image: observers' replies never reach the program.
fn answering(viewers: Option<&Vec<Viewer>>) -> bool {
    viewers.is_some_and(|vs| vs.iter().any(|v| !v.observe))
}

/// The screen, then the latest 7501 report of every record and whether the
/// program wants win32 key events (both pass through to viewers, so a new one
/// must see them too; a viewer repainted after falling behind gets the mode
/// either way).
fn first_paint(st: &State, id: u32, history: usize, reflow: bool) -> Vec<u8> {
    #[cfg(test)]
    tests::PAINTS.with(|n| n.set(n.get() + 1));
    let screen = &st.screens[&id];
    let mut paint = paint_state(st, id, screen.paint_with_reflow(history, reflow));
    if let Some(continuation) = screen.continuation() {
        paint.extend(continuation);
    }
    paint
}

/// Hard breaks keep a wider viewer's rows where the program's later cursor moves expect them.
fn reflows(v: &Viewer, cols: u16) -> bool {
    v.resize_notifications || v.size.0 == cols
}

/// Repaints for `viewers`, each variant serialized once: index 1 keeps soft wraps.
pub(crate) fn paints_for<'a>(st: &State, id: u32, viewers: impl Iterator<Item = &'a Viewer>) -> [Option<Vec<u8>>; 2] {
    let cols = st.screens[&id].size().0;
    let mut paints = [None, None];
    for v in viewers {
        let reflow = reflows(v, cols);
        if paints[usize::from(reflow)].is_none() {
            paints[usize::from(reflow)] = Some(first_paint(st, id, 0, reflow));
        }
    }
    paints
}

pub(crate) fn repaint<'a>(paints: &'a [Option<Vec<u8>>; 2], v: &Viewer, cols: u16) -> &'a [u8] {
    paints[usize::from(reflows(v, cols))].as_deref().expect("painted for this viewer")
}

fn paint_state(st: &State, id: u32, screen: Vec<u8>) -> Vec<u8> {
    // A backlog may have ended in any parser state, not at an escape boundary.
    let mut paint = vec![0x18];
    paint.extend(screen);
    let t = &st.reg.terminals[&id];
    paint.extend(if t.win32_input { b"\x1b[?9001h" } else { b"\x1b[?9001l" });
    let root = crate::status::root(t).into_iter().map(|s| ("", s));
    for (rid, status) in root.chain(t.records.iter().map(|(k, s)| (k.as_str(), s))) {
        paint.extend(status.encode(rid).as_bytes());
    }
    paint
}
