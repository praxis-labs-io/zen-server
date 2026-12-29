// Modified by Praxis Labs.
//! Input from agents: one queue per terminal, so send, keys and interrupt
//! never interleave with each other, and never with a person typing.

use crate::holder_proto as proto;
use crate::remote::Grant;
use crate::rpc::RpcError;
use crate::runtime::{Core, State};
use crate::terminals::Terminal;
use crate::wire::Conn;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// Pause between the paste and Enter, so the program sees them apart.
pub const PASTE_GAP: Duration = Duration::from_millis(200);
/// Pause between keys, so ESC then x isn't read as alt+x.
const KEY_GAP: Duration = Duration::from_millis(30);
/// A program whose output stopped this long ago has finished drawing (`ready: quiet`).
pub const OUTPUT_SETTLE: Duration = Duration::from_millis(800);
/// How long after start an agent may still be setting itself up.
const STARTUP_MS: u64 = 10_000;
/// The longest a send waits for a starting agent to settle.
const SETTLE_MAX: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum ReplyKind {
    StOnly,
    OscStart,
    OscCode,
    OscBody,
}

struct ReplyStart {
    kind: ReplyKind,
    draft: usize,
    draft_ended: bool,
}

/// A person's typing, as it affects agent input to one terminal.
#[derive(Default)]
pub struct Gate {
    last_human: Option<Instant>,
    /// A person's last keys to reach the program since any agent input: mouse reports and focus changes are not keys.
    pub(crate) last_keys: Option<Instant>,
    held_keys: bool,
    /// An agent's input is going in right now: viewer input waits.
    busy: bool,
    held: Vec<u8>,
    held_human: bool,
    draft: usize,
    pasting: bool,
    sequence: Vec<u8>,
    draft_ended: bool,
    /// When a person or an agent last pressed the submit key.
    submitted: Option<Instant>,
    // A reply can undo provisional typing only within one viewer stream.
    // The reply and its source expire when the core restarts.
    reply: Option<ReplyStart>,
    viewer: Option<(Weak<Conn>, u32)>,
    /// The agent puts back a draft a held send set aside: held sends wait until then.
    restored_until: Option<Instant>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SavedGate {
    last_human_ms: u64,
    #[serde(default)]
    held: Vec<u8>,
    #[serde(default)]
    held_human: bool,
    draft: usize,
    pasting: bool,
    sequence: Vec<u8>,
    draft_ended: bool,
}

impl Gate {
    pub fn snapshot(&self) -> Option<SavedGate> {
        if self.last_human.is_none() && self.held.is_empty() {
            return None;
        }
        Some(SavedGate {
            last_human_ms: self.last_human.map_or(0, |at| {
                let elapsed = at.elapsed().as_millis().min(u64::MAX as u128) as u64;
                crate::runtime::now_ms().saturating_sub(elapsed)
            }),
            held: self.held.clone(),
            held_human: self.held_human,
            draft: self.draft,
            pasting: self.pasting,
            sequence: self.sequence.clone(),
            draft_ended: self.draft_ended,
        })
    }

    pub fn restore(saved: SavedGate) -> Self {
        let elapsed = Duration::from_millis(crate::runtime::now_ms().saturating_sub(saved.last_human_ms));
        Self {
            last_human: Instant::now().checked_sub(elapsed),
            held: saved.held,
            held_human: saved.held_human,
            draft: saved.draft,
            pasting: saved.pasting,
            sequence: saved.sequence,
            draft_ended: saved.draft_ended,
            ..Self::default()
        }
    }

    /// Submitting input also waits for the draft, bounded since the last human
    /// key, and for a draft a held send set aside to come back.
    fn wait(&self, quiet: Duration, submits: bool, draft: Duration) -> Duration {
        let restored = self
            .restored_until
            .filter(|_| submits)
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(Instant::now()));
        let Some(at) = self.last_human else { return restored };
        if submits && self.draft_ended {
            return PASTE_GAP.saturating_sub(at.elapsed()).max(restored);
        }
        let hold = if submits && self.draft > 0 { quiet.max(draft) } else { quiet };
        hold.saturating_sub(at.elapsed()).max(restored)
    }

    fn key(&mut self, code: u32, modifiers: u32) {
        self.draft_ended = false;
        let modifiers = modifiers.saturating_sub(1) & !0xc0;
        if (code, modifiers) == (13, 0) {
            self.submitted = Some(Instant::now());
        }
        match (code, modifiers + 1) {
            (13 | 3 | 21, 1) | (99 | 117, 5) => {
                self.draft = 0;
                self.draft_ended = true;
            }
            (8 | 127, 1) => self.draft = self.draft.saturating_sub(1),
            (32..=0x10ffff, 1 | 2)
                if char::from_u32(code).is_some_and(|c| !c.is_control()) && !(57344..=63743).contains(&code) =>
            {
                self.draft = self.draft.saturating_add(1);
            }
            _ => {}
        }
    }

    pub(crate) fn has_draft(&self) -> bool {
        self.draft > 0
    }

    pub(crate) fn submitted_since(&self, at: Instant) -> bool {
        self.submitted.is_some_and(|last| last >= at)
    }

    /// What a person typed so far answered a prompt that is gone.
    pub(crate) fn forget_draft(&mut self) {
        self.draft = 0;
        self.draft_ended = true;
    }

    /// Whether a held send waits for this person: a draft, keys within `quiet`, or a draft coming back.
    fn holds(&self, quiet: Duration) -> bool {
        self.draft > 0
            || self.last_human.is_some_and(|at| at.elapsed() < quiet)
            || self.restored_until.is_some_and(|at| at > Instant::now())
    }

    /// How long until a held send may go in; None while only the person can
    /// release it (a draft and no key to set it aside).
    fn release(&self, quiet: Duration, draft: Duration, sets_aside: bool) -> Option<Duration> {
        let restored = self.restored_until.map_or(Duration::ZERO, |at| at.saturating_duration_since(Instant::now()));
        let Some(at) = self.last_human else { return Some(restored) };
        let hold = match (self.draft > 0, sets_aside) {
            (true, false) => return None,
            (true, true) => quiet.max(draft),
            (false, _) if self.draft_ended => PASTE_GAP,
            (false, _) => quiet,
        };
        Some(hold.saturating_sub(at.elapsed()).max(restored))
    }

    /// Common CSI-u and Win32 press forms; other terminal sequences type no text.
    fn escape(&mut self) {
        let seq = &self.sequence;
        if seq == b"\x1b[200~" {
            self.pasting = true;
        } else if seq.starts_with(b"\x1b[") && seq.ends_with(b"_") {
            let Ok(body) = std::str::from_utf8(&seq[2..seq.len() - 1]) else { return };
            // Omitted fields default to zero, the repeat count to one.
            let mut params = [0, 0, 0, 0, 0, 1];
            let mut fields = body.split(';');
            for (param, field) in params.iter_mut().zip(&mut fields) {
                if !field.is_empty() {
                    let Ok(value) = field.parse::<u32>() else { return };
                    *param = value;
                }
            }
            if fields.next().is_some() {
                return;
            }
            let [_, _, code, down, control, repeat] = &params;
            if *down == 0 || *repeat == 0 || (0xdc00..=0xdfff).contains(code) {
                return;
            }
            // UnicodeChar can be a UTF-16 pair: count its leading event once.
            let code = if (0xd800..=0xdbff).contains(code) { 0xfffd } else { *code };
            // AltGr arrives as Ctrl+Alt with the character it typed.
            let altgr = control & 3 != 0 && control & 12 != 0 && code >= 32;
            let modifiers = if altgr {
                1
            } else {
                1 + u32::from(control & 16 != 0)
                    + 2 * u32::from(control & 3 != 0)
                    + 4 * u32::from(control & 12 != 0 && !matches!(code, 3 | 21))
            };
            let before = self.draft;
            self.key(code, modifiers);
            let repeats = (*repeat - 1) as usize;
            if self.draft > before {
                self.draft = self.draft.saturating_add(repeats);
            } else if self.draft < before && !self.draft_ended {
                self.draft = self.draft.saturating_sub(repeats);
            }
            return;
        } else if seq.starts_with(b"\x1b[") && seq.ends_with(b"u") {
            let Ok(body) = std::str::from_utf8(&seq[2..seq.len() - 1]) else { return };
            let mut params = body.split(';');
            let code = params.next().and_then(|p| p.split(':').next()?.parse::<u32>().ok());
            let mut mods = params.next().unwrap_or("").split(':');
            let modifiers = mods.next().filter(|s| !s.is_empty()).unwrap_or("1").parse::<u32>().ok();
            let event = mods.next().unwrap_or("1");
            // Releases do not type another character.
            if event == "3" {
                return;
            }
            if let (Some(code), Some(modifiers)) = (code, modifiers) {
                self.key(code, modifiers);
            }
            return;
        }
        self.draft_ended = false;
    }

    fn track(&mut self, bytes: &[u8], viewer: Option<(&Arc<Conn>, u32)>) {
        let same_viewer = match (&self.viewer, viewer) {
            (None, None) => true,
            (Some((last, old)), Some((conn, channel))) => *old == channel && last.as_ptr() == Arc::as_ptr(conn),
            _ => false,
        };
        if !same_viewer {
            self.reply = None;
            self.viewer = viewer.map(|(conn, channel)| (Arc::downgrade(conn), channel));
        }

        for (index, &b) in bytes.iter().enumerate() {
            if let Some(reply) = &mut self.reply {
                let after_esc = self.sequence == b"\x1b";
                match (reply.kind, after_esc, b) {
                    (ReplyKind::OscStart | ReplyKind::OscCode, _, b'0'..=b'9') => reply.kind = ReplyKind::OscCode,
                    (ReplyKind::OscCode, _, b';') => reply.kind = ReplyKind::OscBody,
                    (ReplyKind::OscStart | ReplyKind::OscCode, _, _) => self.reply = None,
                    (_, true, b'\\') | (ReplyKind::OscBody, false, 0x07) => {
                        self.draft = reply.draft;
                        self.draft_ended = reply.draft_ended;
                        self.sequence.clear();
                        self.reply = None;
                        continue;
                    }
                    (_, true, _) => self.reply = None,
                    (_, false, 0x1b) => {}
                    (_, false, b) if b.is_ascii_control() => self.reply = None,
                    _ => {}
                }
            }
            if self.pasting {
                if b == 0x1b || !self.sequence.is_empty() {
                    self.sequence.push(b);
                    if self.sequence == b"\x1b[201~" {
                        self.pasting = false;
                        self.sequence.clear();
                    } else if !b"\x1b[201~".starts_with(&self.sequence) {
                        let restart = b == 0x1b;
                        self.draft = self.draft.saturating_add(
                            self.sequence.iter().filter(|b| **b & 0xc0 != 0x80).count() - usize::from(restart),
                        );
                        self.sequence.clear();
                        if restart {
                            self.sequence.push(b);
                        }
                    }
                } else if b & 0xc0 != 0x80 {
                    self.draft = self.draft.saturating_add(1);
                }
                self.draft_ended = false;
            } else if self.sequence == b"\x1b" && (b == 0x1b || (index == 0 && (b < 0x20 || b == 0x7f))) {
                self.sequence.clear();
                if b == 0x1b {
                    self.sequence.push(b);
                    self.draft_ended = false;
                } else {
                    self.key(b.into(), 1);
                }
            } else if b == 0x1b || !self.sequence.is_empty() {
                self.sequence.push(b);
                let seq = &self.sequence;
                let complete = match seq.as_slice() {
                    [0x1b] | [0x1b, b'[' | b'O'] => false,
                    [0x1b, opener @ (b'P' | b'X' | b']' | b'^' | b'_')] if index != 0 || same_viewer => {
                        // A legacy Alt key sends the same two bytes. Count
                        // subsequent keys normally until a terminator
                        // completes the sequence.
                        self.reply = Some(ReplyStart {
                            kind: if *opener == b']' { ReplyKind::OscStart } else { ReplyKind::StOnly },
                            draft: self.draft,
                            draft_ended: self.draft_ended,
                        });
                        true
                    }
                    [0x1b, b'[', b'M', ..] => seq.len() >= 6, // X10 mouse coordinates
                    [0x1b, b'[', ..] => (0x40..=0x7e).contains(&b),
                    _ => true,
                };
                if complete || self.sequence.len() >= 128 {
                    self.escape();
                    self.sequence.clear();
                }
            } else if b < 0x80 {
                self.key(b.into(), 1);
            } else if b & 0xc0 != 0x80 {
                self.draft_ended = false;
                self.draft = self.draft.saturating_add(1);
            }
        }
    }
    /// A person pressed keys while an agent's input was going in.
    pub fn has_held(&self) -> bool {
        self.held_human
    }

    /// Starts or ends an agent's input; ending returns the viewer bytes held meanwhile.
    pub fn set_busy(&mut self, busy: bool) -> Vec<u8> {
        self.busy = busy;
        if busy {
            Vec::new()
        } else {
            self.held_human = false;
            if std::mem::take(&mut self.held_keys) {
                self.last_keys = Some(Instant::now());
            }
            std::mem::take(&mut self.held)
        }
    }

    /// When a person's keys last reached the program, forgetting them and any held ones: its program ended.
    pub(crate) fn take_keys(&mut self) -> Option<Instant> {
        self.held_keys = false;
        self.last_keys.take()
    }

    /// A person pressed keys: they count once they reach the program, after any agent input holding them.
    pub(crate) fn pressed_keys(&mut self) {
        match self.busy {
            true => self.held_keys = true,
            false => self.last_keys = Some(Instant::now()),
        }
    }

    /// Viewer bytes: straight through, or held while an agent types.
    /// Only human input resets the quiet period.
    pub fn viewer(&mut self, bytes: &[u8], human: bool) -> Vec<u8> {
        self.viewer_from(bytes, human, None)
    }

    pub(crate) fn viewer_from(&mut self, bytes: &[u8], human: bool, viewer: Option<(&Arc<Conn>, u32)>) -> Vec<u8> {
        if human {
            self.last_human = Some(Instant::now());
            self.track(bytes, viewer);
        }
        if self.busy {
            self.held_human |= human && !bytes.is_empty();
            self.held.extend_from_slice(bytes);
            Vec::new()
        } else {
            bytes.to_vec()
        }
    }
}

pub enum Step {
    /// The cursor's row is where this task or message starts, for a read since it.
    MarkTask,
    FirstTask(Vec<u8>),
    /// A kept first task and its submit key went in.
    KeptTaskSent,
    Write(Vec<u8>),
    /// A parent's stop key for its child.
    ParentInterrupt(Vec<u8>),
    Pause(Duration),
    EndDraft(Vec<u8>),
    /// Sets the person's draft aside; the agent puts it back, so it still counts.
    SetAside(Vec<u8>),
}

pub(crate) fn env_ms(var: &str, default: u64) -> Duration {
    Duration::from_millis(std::env::var(var).ok().and_then(|v| v.parse().ok()).unwrap_or(default))
}

/// How long a person must have stopped typing before an agent's send goes in.
pub fn quiet() -> Duration {
    env_ms("HC_QUIET_MS", 3000)
}

pub(crate) fn default_draft_timeout() -> Duration {
    env_ms("HC_DRAFT_MS", 60_000)
}

pub(crate) fn draft_timeout(config: &std::path::Path) -> Duration {
    crate::config::delivery(config).draft_wait.unwrap_or_else(default_draft_timeout)
}

/// How long `send` watches for the program to start working.
pub(crate) fn started_window() -> Duration {
    env_ms("HC_STARTED_MS", 5000)
}

fn working(t: &Terminal) -> bool {
    t.status.as_ref().is_some_and(|s| s.state == "working")
}

fn state_word(t: &Terminal) -> Option<String> {
    crate::status::current_word(t).map(String::from)
}

/// Typing into a blocked program would answer its dialog, which is not the
/// caller's to answer, unless `force`. A question is its parent's to answer:
/// the parent gave it the task it asks about.
pub(crate) fn may_type(t: &Terminal, force: bool, caller: Option<&str>) -> Result<(), RpcError> {
    let status = crate::status::guarding(t);
    if force || status.is_none_or(|s| s.state != "blocked") {
        return Ok(());
    }
    let asks = status.and_then(|s| s.kind.as_deref()) == Some("question");
    if asks && caller.is_some() && t.parent.as_deref() == caller {
        return Ok(());
    }
    let kind = status.and_then(|s| s.kind.as_deref()).unwrap_or("waiting");
    Err(RpcError::new(
        "blocked",
        format!("{} is blocked ({kind})", t.address),
        crate::hints::Hint::ReadBeforeTyping(&t.address).say(),
    ))
}

/// How a send types.
#[derive(Clone, Copy)]
pub struct Typing<'a> {
    /// Type even into a blocked program.
    pub force: bool,
    /// Type only if the status word is exactly this.
    pub only_if: Option<&'a str>,
    /// Press the submit key after the paste.
    pub enter: bool,
    /// Who types (`t3`, or `machine/t3`): its parent may answer its question.
    pub caller: Option<&'a str>,
    /// What lets a caller on another machine type, checked again as it goes in.
    pub(crate) grant: Option<&'a Grant>,
}

/// Which message a paste is, for what it checks and records as it goes in.
#[derive(Clone, Copy)]
enum Message<'a> {
    Plain {
        caller_name: Option<&'a str>,
        tag: bool,
    },
    /// Rechecks its release under the input lock and fails with `held` if its person holds it again.
    Held {
        hold: Hold<'a>,
        agent_gen: u64,
    },
    FirstTask,
    /// A first task kept until its program was ready, at this instant. Fails with `held` if it no longer is.
    KeptTask(Instant),
}

pub struct Sent {
    pub status: Option<String>,
    pub turn: u64,
    /// Whether it went `working` soon after; None when it never reports status.
    pub started: Option<bool>,
}

pub enum Interrupted {
    Stopped,
    Exited,
    StillWorking,
    Unknown,
}

impl Core {
    /// Types `steps` (built by `prepare` from the live state) into terminal `id`, for as long as its agent that ran
    /// as `program` does and `grants` hold. It fails with `unavailable` only when nothing was typed.
    /// `quiet`: how long a person must have stopped typing first.
    /// `submits`: also wait for their unfinished draft, releasing immediately on send/clear.
    pub(crate) async fn type_in<T>(
        &self,
        id: u32,
        program: u64,
        grants: &[&Grant],
        quiet: Duration,
        submits: bool,
        prepare: impl FnOnce(&State, &Terminal) -> Result<(T, Vec<Step>), RpcError>,
    ) -> Result<T, RpcError> {
        let may_go_on = |t: &Terminal| {
            t.check_program()?;
            let now = crate::runtime::now_ms();
            t.check_agent(&self.paths.state, now, program)?;
            grants.iter().try_for_each(|grant| t.check_grant(&self.paths.state, now, grant))
        };
        let draft = draft_timeout(&self.paths.config);
        let queue = self.lock().queues.entry(id).or_default().clone();
        let sends = self.lock().sends.entry(id).or_default().clone();
        let _send_turn = if submits { Some(sends.lock().await) } else { None };
        let (out, steps, typed_into, _turn) = 'waiting: loop {
            if submits {
                loop {
                    crate::server::check_cancelled()?;
                    let left = self.lock().gates.get(&id).map_or(Duration::ZERO, |g| g.wait(quiet, true, draft));
                    if left.is_zero() || !self.lock().reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
                        break;
                    }
                    tokio::time::sleep(left.min(Duration::from_millis(25))).await;
                }
            }
            let turn = queue.lock().await;
            loop {
                if submits {
                    crate::server::check_cancelled()?;
                    self.check_agent_foreground(id).await;
                }
                let left = {
                    let mut st = self.lock();
                    let t = st.reg.terminals.get(&id).filter(|t| t.is_live()).ok_or_else(|| {
                        RpcError::new(
                            "finished",
                            format!("{} has finished", crate::terminals::address(id)),
                            crate::hints::Hint::Read(&crate::terminals::address(id)).say(),
                        )
                    })?;
                    may_go_on(t)?;
                    let typed_into = t.program;
                    let left = st.gates.get(&id).map_or(Duration::ZERO, |g| g.wait(quiet, submits, draft));
                    if left.is_zero() {
                        let prepared = prepare(&st, t)?;
                        let gate = st.gates.entry(id).or_default();
                        gate.busy = true;
                        gate.last_keys = None;
                        let ends_draft = prepared.1.iter().any(|step| matches!(step, Step::EndDraft(_)));
                        let sets_aside = prepared.1.iter().any(|step| matches!(step, Step::SetAside(_)));
                        let enters = prepared.1.iter().any(|step| matches!(step, Step::MarkTask));
                        if (submits && enters || ends_draft) && !sets_aside {
                            gate.draft = 0;
                            gate.reply = None;
                        }
                        if enters {
                            gate.submitted = Some(Instant::now());
                        }
                        if ends_draft {
                            gate.draft_ended = true;
                        }
                        break 'waiting (prepared.0, prepared.1, typed_into, turn);
                    }
                    left
                };
                if submits {
                    drop(turn);
                    continue 'waiting;
                }
                tokio::time::sleep(left.min(Duration::from_millis(25))).await;
            }
        };
        let sets_aside = steps.iter().any(|step| matches!(step, Step::SetAside(_)));
        let mut lost = None;
        for step in steps {
            if let Step::Pause(d) = step {
                tokio::time::sleep(d).await;
            } else if let Err(e) = self.take_step(id, typed_into, may_go_on, step) {
                lost = Some(e);
                break;
            }
        }
        let mut st = self.lock();
        let same_program = st.reg.program(id) == typed_into;
        let gate = st.gates.entry(id).or_default();
        if sets_aside {
            gate.restored_until = Some(Instant::now() + held::restore_pause());
        }
        let held = gate.set_busy(false);
        if same_program && let Some(link) = st.link(id) {
            link.input(id, &held);
        }
        lost.map_or(Ok(out), Err)
    }

    fn take_step(
        &self,
        id: u32,
        program: u64,
        may_go_on: impl Fn(&Terminal) -> Result<(), RpcError>,
        step: Step,
    ) -> Result<(), RpcError> {
        let mut st = self.lock();
        if st.reg.program(id) != program {
            return Err(crate::kept::replaced(&crate::terminals::address(id)));
        }
        st.reg.terminals.get(&id).map_or(Ok(()), may_go_on).map_err(|e| match e.kind.as_str() {
            "unavailable" => RpcError { kind: "dropped".into(), ..e },
            _ => e,
        })?;
        match step {
            Step::MarkTask => crate::task_marks::mark(&mut st, id),
            Step::FirstTask(bytes) => {
                if st.link(id).is_some() {
                    if let Some(t) = st.reg.terminals.get_mut(&id) {
                        t.first_task_turn = Some(t.turn);
                    }
                    st.link(id).expect("delivery link").input(id, &bytes);
                    self.save(&st);
                    self.changed.notify_waiters();
                }
            }
            Step::KeptTaskSent => {
                if st.link(id).is_some()
                    && let Some(t) = st.reg.terminals.get_mut(&id)
                    && t.kept_task_sent()
                {
                    self.wake_parent(t);
                    self.save(&st);
                }
            }
            Step::ParentInterrupt(bytes) => {
                if st.link(id).is_some() {
                    st.interrupted_by_parent.insert(id, std::time::Instant::now());
                    st.link(id).expect("delivery link").input(id, &bytes);
                }
            }
            Step::Write(bytes) | Step::EndDraft(bytes) | Step::SetAside(bytes) => {
                if let Some(link) = st.link(id) {
                    link.input(id, &bytes);
                }
            }
            Step::Pause(_) => {}
        }
        Ok(())
    }

    /// Paste, then Enter unless `how.enter` is false, after a person has paused
    /// typing. Refuses a blocked program (typing would answer its dialog) unless
    /// `force`, or it asks its parent, the caller, a question.
    pub async fn send(&self, id: u32, text: &str, how: Typing<'_>) -> Result<Sent, RpcError> {
        self.send_message(id, text, how, Message::Plain { caller_name: None, tag: false }).await
    }

    pub(crate) async fn send_tagged(
        &self,
        id: u32,
        text: &str,
        caller_name: Option<&str>,
        how: Typing<'_>,
    ) -> Result<Sent, RpcError> {
        self.send_message(id, text, how, Message::Plain { caller_name, tag: true }).await
    }

    pub(crate) async fn send_first_task(&self, id: u32, text: &str) -> Result<Sent, RpcError> {
        let how = Typing { force: false, only_if: None, enter: true, caller: None, grant: None };
        self.send_message(id, text, how, Message::FirstTask).await
    }

    pub(crate) async fn send_kept_task(&self, id: u32, text: &str, ready: Instant) -> Result<Sent, RpcError> {
        let how = Typing { force: false, only_if: None, enter: true, caller: None, grant: None };
        self.send_message(id, text, how, Message::KeptTask(ready)).await
    }

    async fn send_message(&self, id: u32, text: &str, how: Typing<'_>, message: Message<'_>) -> Result<Sent, RpcError> {
        let (status, turn, reported) = self.type_message(id, text, how, message).await?;
        self.typed_into(how.caller, id);
        Ok(Sent { status, turn, started: self.started(id, turn, reported && how.enter).await })
    }

    /// Types the message and answers the status word, turn and whether the
    /// program reports status, as of typing.
    async fn type_message(
        &self,
        id: u32,
        text: &str,
        Typing { force, only_if, enter, caller, grant }: Typing<'_>,
        message: Message<'_>,
    ) -> Result<(Option<String>, u64, bool), RpcError> {
        let program = {
            let st = self.lock();
            if let Some(t) = st.reg.terminals.get(&id) {
                t.check_program()?;
            }
            grant.map_or_else(|| st.reg.program(id), |grant| grant.program)
        };
        self.settle(id).await?;
        let hold = if let Message::Held { hold, .. } = message { Some(hold) } else { None };
        let notes_on = matches!(message, Message::Plain { tag: true, .. }) && self.notes_on();
        let draft_wait = draft_timeout(&self.paths.config);
        self.type_in(id, program, grant.as_slice(), quiet(), true, |st, t| {
            if let Message::Held { agent_gen, .. } = message
                && (t.agent_gen != agent_gen
                    || (!t.reported && t.held.is_none() && t.foreground.as_ref().is_some_and(|f| f.shell)))
            {
                return Err(held::dropped(id, "its program ended"));
            }
            may_type(t, force, caller)?;
            if let Message::KeptTask(ready) = message {
                crate::first_task::may_type(st, t, ready)?;
            }
            let gate = st.gates.get(&id);
            if let Some(hold) = hold {
                let left =
                    gate.map_or(Some(Duration::ZERO), |g| g.release(quiet(), draft_wait, hold.set_aside.is_some()));
                if left != Some(Duration::ZERO) {
                    return Err(RpcError::new("held", "its person holds it again", "it waits for its turn"));
                }
            }
            let word = state_word(t);
            if let Some(want) = only_if
                && word.as_deref() != Some(want)
            {
                return Err(RpcError::new(
                    "status_mismatch",
                    format!("{} is {}, not {want}", crate::terminals::address(id), word.as_deref().unwrap_or("silent")),
                    "nothing was typed",
                ));
            }
            let screen = st.screens.get(&id).expect("live terminal has a screen");
            // A template may say how its agent submits (default: Enter after 200 ms).
            let submit = match &t.submit {
                Some(key) => crate::keys::encode(screen, key)?,
                None => b"\r".to_vec(),
            };
            let gap = t.paste_gap_ms.map_or(PASTE_GAP, Duration::from_millis);
            let formatted;
            let paste_text = match message {
                Message::Plain { caller_name, tag: true } if notes_on => {
                    formatted = Self::tagged_in(st, caller, caller_name, id, text, false);
                    formatted.as_str()
                }
                _ => text,
            };
            let bytes = ghostty_vt::paste(paste_text, screen.dec_mode(2004));
            let paste = match message {
                Message::FirstTask | Message::KeptTask(_) => Step::FirstTask(bytes),
                Message::Plain { .. } | Message::Held { .. } => Step::Write(bytes),
            };
            let set_aside = hold.and_then(|h| h.set_aside).filter(|_| gate.is_some_and(|g| g.draft > 0));
            let mut steps = match set_aside {
                Some(key) => vec![Step::SetAside(crate::keys::encode(screen, key)?), Step::Pause(gap)],
                None => Vec::new(),
            };
            if enter {
                steps.extend([Step::MarkTask, paste, Step::Pause(gap), Step::Write(submit)]);
                if let Message::KeptTask(_) = message {
                    steps.push(Step::KeptTaskSent);
                }
            } else {
                steps.push(paste);
            }
            Ok(((word, t.turn, t.reported), steps))
        })
        .await
    }

    /// Whether the program went working soon after a submitted message; None
    /// when nothing was submitted or it reports no status.
    async fn started(&self, id: u32, turn: u64, watch: bool) -> Option<bool> {
        if !watch {
            return None;
        }
        let went = |st: &State| st.reg.terminals.get(&id).is_none_or(|t| t.turn > turn || working(t) || !t.is_live());
        self.wait_for(started_window(), went).await;
        let st = self.lock();
        Some(st.reg.terminals.get(&id).is_some_and(|t| t.turn > turn || working(t)))
    }

    /// A starting agent can report before it is ready for a paste (Pi swaps its
    /// input box right after its first report and drops a paste in flight):
    /// in its first seconds, wait until its screen has been still a moment.
    async fn settle(&self, id: u32) -> Result<(), RpcError> {
        let deadline = Instant::now() + SETTLE_MAX;
        loop {
            let ready = {
                let st = self.lock();
                let age = st
                    .reg
                    .terminals
                    .get(&id)
                    .map(|t| Duration::from_millis(crate::runtime::now_ms().saturating_sub(t.created_ms)));
                age.is_none_or(|age| {
                    age >= Duration::from_millis(STARTUP_MS)
                        || st.last_output.get(&id).map_or(age, Instant::elapsed) >= env_ms("HC_SETTLE_MS", 800)
                })
            };
            if ready {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(RpcError::new(
                    "unavailable",
                    format!("{} is still starting: its output has not settled", crate::terminals::address(id)),
                    crate::hints::Hint::ReadThenRetry(&crate::terminals::address(id)).say(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Named keys, after a person has paused typing. Refuses a blocked program
    /// as `send` does.
    pub async fn keys(
        &self,
        id: u32,
        names: &[String],
        force: bool,
        caller: Option<&str>,
    ) -> Result<(Option<String>, u64), RpcError> {
        let program = self.lock().reg.program(id);
        self.type_in(id, program, &[], quiet(), false, |st, t| {
            may_type(t, force, caller)?;
            let screen = st.screens.get(&id).expect("live terminal has a screen");
            let mut steps = Vec::new();
            for name in names {
                let bytes = crate::keys::encode(screen, name)?;
                let mut key = Gate::default();
                key.track(&bytes, None);
                steps.push(if key.draft_ended { Step::EndDraft(bytes) } else { Step::Write(bytes) });
                steps.push(Step::Pause(KEY_GAP));
            }
            Ok(((state_word(t), t.turn), steps))
        })
        .await
    }

    /// Esc for programs that report status, else ctrl+c; then watch what happens.
    pub async fn interrupt(
        &self,
        id: u32,
        timeout: Duration,
        caller: Option<&str>,
    ) -> Result<(Interrupted, String), RpcError> {
        self.check_agent_foreground(id).await;
        let (program, reported, pid) = {
            let st = self.lock();
            let t = st.reg.terminals.get(&id).ok_or_else(|| RpcError::new("not_found", "terminal removed", ""))?;
            t.check_program()?;
            (t.program, t.reported, t.pid.unwrap_or(0) as i32)
        };
        let before = if reported { -1 } else { self.foreground(id).await };
        let key = self
            .type_in(id, program, &[], Duration::ZERO, false, |st, t| {
                let default = if reported { "esc" } else { "ctrl+c" };
                let key = t.stop.clone().unwrap_or_else(|| default.into());
                let screen = st.screens.get(&id).expect("live terminal has a screen");
                let bytes = crate::keys::encode(screen, &key)?;
                let by_parent = caller.is_some() && t.parent.as_deref() == caller;
                Ok((key, vec![if by_parent { Step::ParentInterrupt(bytes) } else { Step::Write(bytes) }]))
            })
            .await?;
        let live = |st: &State| st.reg.terminals.get(&id).is_some_and(|t| t.is_live());
        if reported {
            let settled = |st: &State| st.reg.terminals.get(&id).is_none_or(|t| !t.is_live() || !working(t));
            self.wait_for(timeout, settled).await;
            let st = self.lock();
            let outcome = match st.reg.terminals.get(&id) {
                Some(t) if !t.is_live() => Interrupted::Exited,
                Some(t) if working(t) => Interrupted::StillWorking,
                _ => Interrupted::Stopped,
            };
            return Ok((outcome, key));
        }
        // No status reports: a shell that gets the terminal back has stopped its job.
        let deadline = Instant::now() + timeout;
        loop {
            if !live(&self.lock()) {
                return Ok((Interrupted::Exited, key));
            }
            if before != pid && self.foreground(id).await == pid {
                return Ok((Interrupted::Stopped, key));
            }
            if Instant::now() >= deadline {
                return Ok((Interrupted::Unknown, key));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The process group in the foreground of terminal `id`, or -1.
    pub(crate) async fn foreground(&self, id: u32) -> i32 {
        self.foreground_facts(id).await.0
    }

    /// The foreground group, and whether it reads a password.
    pub(crate) async fn foreground_facts(&self, id: u32) -> (i32, bool) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut st = self.lock();
            let Some(link) = st.link(id) else { return (-1, false) };
            link.send(&proto::frame(proto::FOREGROUND, id, &[]));
            st.foreground.entry(id).or_default().push(tx);
        }
        tokio::time::timeout(Duration::from_secs(1), rx).await.ok().and_then(Result::ok).unwrap_or((-1, false))
    }
}

mod held;
pub use held::{Hold, Place};

#[cfg(test)]
mod tests;
