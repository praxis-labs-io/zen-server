//! Status facts from OSC 7501, kept per terminal exactly as reported.
//! A report replaces its record; `clear` removes a record and its children.
//! The turn goes up each time the root record leaves `working`, for any reason.

use crate::terminals::Terminal;
use ghostty_vt::StatusReport;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const MAX_RECORDS: usize = 256;

/// One 7501 record. Words are the program's own; nothing is translated.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct Status {
    /// idle, working, done, blocked or error.
    pub state: String,
    /// permission, question or auth (blocked only, when the program said).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 0..100 (working or blocked, when the program said).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub app: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub msg: String,
}

impl Status {
    pub(crate) fn from(r: &StatusReport) -> Status {
        Status {
            state: r.state.into(),
            kind: r.kind.map(Into::into),
            progress: r.progress,
            app: r.app.clone(),
            title: r.title.clone(),
            msg: r.message.clone(),
        }
    }

    /// The report again as OSC 7501, for a new viewer's first paint.
    pub fn encode(&self, id: &str) -> String {
        let mut fields = vec![format!("state={}", self.state)];
        let mut push = |key: &str, value: &str| {
            if !value.is_empty() {
                fields.push(format!("{key}={value}"));
            }
        };
        push("id", id);
        push("kind", self.kind.as_deref().unwrap_or(""));
        push("progress", &self.progress.map(|p| p.to_string()).unwrap_or_default());
        push("app", &self.app);
        push("title", &base64(self.title.as_bytes()));
        push("msg", &base64(self.msg.as_bytes()));
        format!("\x1b]7501;{}\x1b\\", fields.join(":"))
    }
}

/// How long a block reported from rest waits before it applies: 1 s, or
/// `HC_BLOCK_SETTLE_MS`. Antigravity 1.5.30 reports a login block for 15 to 333 ms while it starts.
pub fn block_settle() -> Duration {
    crate::input::env_ms("HC_BLOCK_SETTLE_MS", 1000)
}

/// A root block from rest waiting `block_settle()` to apply; `seq` names its
/// timer, which a new core starts again.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HeldBlock {
    #[serde(skip)]
    pub seq: u64,
    pub status: Status,
}

/// The root status, a held block included, since its dialog may be up.
pub fn root(t: &Terminal) -> Option<&Status> {
    t.held.as_ref().map(|h| &h.status).or(t.status.as_ref())
}

/// The status that guards a dialog: the root's, else a blocked child's.
pub fn guarding(t: &Terminal) -> Option<&Status> {
    root(t).or_else(|| blocked_child(t))
}

/// The status in effect: the root's once applied, else a blocked child's.
pub fn current(t: &Terminal) -> Option<&Status> {
    t.status.as_ref().or_else(|| blocked_child(t))
}

/// The word of `current`.
pub fn current_word(t: &Terminal) -> Option<&str> {
    current(t).map(|s| s.state.as_str())
}

/// `current_word` of a terminal's JSON: its record, or a `status` event's data.
pub fn current_word_in(data: &serde_json::Value) -> Option<&str> {
    let blocked_child =
        || data["records"].as_object()?.values().filter_map(|s| s["state"].as_str()).find(|w| *w == "blocked");
    data["status"]["state"].as_str().or_else(blocked_child)
}

/// A blocked child record, a question last: a parent may answer that one, but not another prompt up with it.
fn blocked_child(t: &Terminal) -> Option<&Status> {
    let blocked = t.records.values().filter(|s| s.state == "blocked");
    blocked.min_by_key(|s| s.kind.as_deref() == Some("question"))
}

/// The next held block's timer.
pub fn next_hold() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Whether `r` is a root `blocked` arriving at rest (idle, done or no status), which
/// waits `block_settle()` before it applies.
pub fn waits_to_settle(t: &Terminal, r: &StatusReport) -> bool {
    r.id.is_empty() && r.state == "blocked" && rests(word(t).as_deref())
}

/// Idle, done or no status: not working, blocked or in error.
pub fn rests(word: Option<&str>) -> bool {
    !matches!(word, Some("working" | "blocked" | "error"))
}

/// The block a program is in, held ones too.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Block {
    /// What it said it waits on; none once it has said two different things.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// When it began, ms since the epoch; none when no core was there to see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
}

/// Keeps `t.block` in step with the status that guards its dialog.
pub fn track_block(t: &mut Terminal) {
    let Some(kind) = guarding(t).filter(|s| s.state == "blocked").map(|s| s.kind.clone()) else {
        t.block = None;
        return;
    };
    let since = seen_at(t);
    let block = t.block.get_or_insert_with(|| Block { kind: kind.clone(), since });
    if block.kind != kind {
        block.kind = None;
    }
}

/// Now, unless the report being applied is a replay of an unknown time.
fn seen_at(t: &Terminal) -> Option<u64> {
    (!t.replaying).then(crate::runtime::now_ms)
}

/// A block a program left to work again.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LeftBlock {
    /// permission, question or auth, when the program said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// How long it was blocked, when a core saw both ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
}

/// A rest after a block, waiting `block_settle()` before it is news; `seq` names its timer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Resting {
    #[serde(skip)]
    pub seq: u64,
    /// The block it left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<LeftBlock>,
    /// A child's block ended and the root hasn't said what came next: no timer runs until it does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaits_root: bool,
}

/// What a report changed, for events and waiters.
#[derive(Default, Debug, PartialEq)]
pub struct Change {
    pub status: bool,
    /// A fresh root report, not a child record or an unchanged recovery replay.
    pub root_report: bool,
    pub turn_ended: bool,
    /// It just got stuck: blocked on the user or errored (wasn't that before).
    pub stuck: bool,
    /// It left a block to work on, in the same turn.
    pub resumed: bool,
    /// It left a block for idle or done.
    pub rested: bool,
    /// A child's block ended before the root said anything.
    pub unblocked: bool,
    /// With `resumed`, `rested` or `unblocked`: the block it left.
    pub left_block: Option<LeftBlock>,
}

fn working(t: &Terminal) -> bool {
    t.status.as_ref().is_some_and(|s| s.state == "working")
}

fn end_turn(t: &mut Terminal, was_working: bool) -> bool {
    let ended = was_working && !working(t);
    if ended {
        t.turn += 1;
    }
    ended
}

fn stuck(t: &Terminal) -> Option<&str> {
    current_word(t).filter(|w| *w == "blocked" || *w == "error")
}

fn word(t: &Terminal) -> Option<String> {
    t.status.as_ref().map(|s| s.state.clone())
}

fn stamp(t: &mut Terminal, was: Option<String>) {
    if word(t) != was {
        t.status_ms = Some(crate::runtime::now_ms());
    }
}

pub fn apply(t: &mut Terminal, r: &StatusReport) -> Change {
    let before = Before::of(t);
    t.reported = true;
    if r.state == "clear" {
        if r.id.is_empty() {
            t.status = None;
            t.records.clear();
        } else {
            let child = format!("{}/", r.id);
            t.records.retain(|id, _| *id != r.id && !id.starts_with(&child));
        }
    } else if r.id.is_empty() {
        t.status = Some(Status::from(r));
    } else {
        // Over the limit, the record updated longest ago goes (approximated by first id).
        if !t.records.contains_key(&r.id) && t.records.len() >= MAX_RECORDS - 1 {
            let oldest = t.records.keys().next().cloned().expect("non-empty");
            t.records.remove(&oldest);
        }
        t.records.insert(r.id.clone(), Status::from(r));
    }
    before.change(t, r.id.is_empty())
}

/// Applies a held block as the root report it was.
pub fn apply_held(t: &mut Terminal, held: HeldBlock) -> Change {
    let before = Before::of(t);
    t.reported = true;
    t.status = Some(held.status);
    before.change(t, true)
}

struct Before {
    working: bool,
    blocked: bool,
    word: Option<String>,
    stuck: Option<String>,
    block: Option<Block>,
}

impl Before {
    fn of(t: &Terminal) -> Before {
        Before {
            working: working(t),
            blocked: current_word(t) == Some("blocked"),
            word: word(t),
            stuck: stuck(t).map(String::from),
            block: t.block.clone(),
        }
    }

    fn change(self, t: &mut Terminal, root_report: bool) -> Change {
        let resumed = self.blocked && working(t);
        let rested = self.blocked && matches!(word(t).as_deref(), Some("idle" | "done"));
        let unblocked = self.blocked && self.word.is_none() && current_word(t).is_none();
        stamp(t, self.word);
        track_block(t);
        let left_block = self.block.filter(|_| resumed || rested || unblocked).map(|b| LeftBlock {
            kind: b.kind,
            ms: b.since.zip(seen_at(t)).map(|(since, now)| now.saturating_sub(since)),
        });
        Change {
            status: true,
            root_report,
            turn_ended: end_turn(t, self.working),
            stuck: stuck(t).is_some() && stuck(t) != self.stuck.as_deref(),
            resumed,
            rested,
            unblocked,
            left_block,
        }
    }
}

/// The program ended: its status facts reset.
pub fn reset(t: &mut Terminal) -> Change {
    let (was_working, was_word) = (working(t), word(t));
    let had = t.status.is_some() || !t.records.is_empty();
    t.held = None;
    t.block = None;
    t.resting.take_if(|r| r.awaits_root);
    t.status = None;
    t.records.clear();
    stamp(t, was_word);
    Change { status: had, turn_ended: end_turn(t, was_working), ..Default::default() }
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { TABLE[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminals::{NewTerminal, Registry};

    fn terminal() -> Terminal {
        let mut r = Registry::default();
        let new = NewTerminal { argv: vec!["x".into()], cwd: "/".into(), ..Default::default() };
        let id = r.create(new, 0).unwrap();
        r.terminals.remove(&id).unwrap()
    }

    fn report(state: &'static str, id: &str) -> StatusReport {
        StatusReport {
            state,
            kind: None,
            progress: None,
            id: id.into(),
            app: String::new(),
            title: String::new(),
            message: String::new(),
        }
    }

    #[test]
    fn a_held_block_is_saved_without_its_timer_and_applies_as_a_root_report() {
        let mut t = terminal();
        apply(&mut t, &report("idle", ""));
        t.held = Some(HeldBlock { seq: 7, status: Status::from(&report("blocked", "")) });
        assert_eq!(guarding(&t).map(|s| s.state.as_str()), Some("blocked"));
        let mut back: Terminal = serde_json::from_value(serde_json::to_value(&t).unwrap()).unwrap();
        let held = back.held.take().expect("saved");
        assert_eq!((held.seq, held.status.state.as_str()), (0, "blocked"));
        let change = apply_held(&mut back, held);
        assert!(change.stuck && change.root_report && !change.turn_ended, "{change:?}");
        assert_eq!(word(&back).as_deref(), Some("blocked"));
    }

    #[test]
    fn only_a_root_block_from_rest_waits_to_settle() {
        let mut t = terminal();
        for (from, state, id, waits) in [
            (None, "blocked", "", true),
            (Some("idle"), "blocked", "", true),
            (Some("done"), "blocked", "", true),
            (Some("idle"), "error", "", false),
            (Some("idle"), "blocked", "sub", false),
            (Some("idle"), "idle", "", false),
            (Some("working"), "blocked", "", false),
            (Some("blocked"), "blocked", "", false),
            (Some("error"), "blocked", "", false),
        ] {
            t.status = from.map(|w| Status::from(&report(w, "")));
            assert_eq!(waits_to_settle(&t, &report(state, id)), waits, "{state} {id:?} from {from:?}");
        }
    }

    fn asks(kind: &'static str, id: &str) -> StatusReport {
        StatusReport { kind: Some(kind), ..report("blocked", id) }
    }

    fn guard(t: &Terminal) -> Option<&str> {
        guarding(t).filter(|s| s.state == "blocked").map(|s| s.kind.as_deref().unwrap_or("waiting"))
    }

    #[test]
    fn a_blocked_child_guards_only_without_a_root_and_a_question_comes_last() {
        for kind in ["permission", "auth"] {
            for (question, other) in [("a", "b"), ("b", "a")] {
                let mut t = terminal();
                apply(&mut t, &report("working", "build"));
                assert_eq!(guard(&t), None, "a working child is no dialog");
                apply(&mut t, &asks("question", question));
                assert_eq!(guard(&t), Some("question"));
                apply(&mut t, &asks(kind, other));
                assert_eq!(guard(&t), Some(kind));
                apply(&mut t, &report("clear", other));
                assert_eq!(guard(&t), Some("question"));
                t.held = Some(HeldBlock { seq: 1, status: Status::from(&asks("auth", "")) });
                assert_eq!(guard(&t), Some("auth"), "a held root block is the root's word");
                t.held = None;
                apply(&mut t, &report("idle", ""));
                assert_eq!(guard(&t), None, "the root's word wins");
            }
        }
    }

    #[test]
    fn a_child_block_without_a_root_is_news_once_and_ends_no_turn() {
        let mut t = terminal();
        let change = apply(&mut t, &asks("permission", "trust"));
        assert!(change.stuck && !change.root_report && !change.turn_ended, "{change:?}");
        assert_eq!(t.status_ms, None, "the root's word did not change");
        assert!(!apply(&mut t, &asks("permission", "trust")).stuck);
        assert!(waits_to_settle(&t, &report("blocked", "")), "a root block still settles");
        let change = apply(&mut t, &report("clear", "trust"));
        assert!(!change.stuck && !change.rested && !change.resumed, "{change:?}");
        assert!(!apply(&mut t, &report("error", "sub")).stuck, "a child's error is its own");
        apply(&mut t, &report("working", ""));
        assert!(!apply(&mut t, &asks("permission", "trust")).stuck, "the root says it works");
        assert_eq!(t.turn, 0);
    }

    #[test]
    fn the_turn_counts_every_way_of_leaving_working() {
        let mut t = terminal();
        assert!(!apply(&mut t, &report("idle", "")).turn_ended);
        apply(&mut t, &report("working", ""));
        assert!(apply(&mut t, &report("done", "")).turn_ended); // finished
        apply(&mut t, &report("working", ""));
        assert!(apply(&mut t, &report("idle", "")).turn_ended); // interrupted
        apply(&mut t, &report("working", ""));
        assert!(apply(&mut t, &report("blocked", "")).turn_ended); // asks permission
        apply(&mut t, &report("working", ""));
        assert!(apply(&mut t, &report("clear", "")).turn_ended); // cleared
        apply(&mut t, &report("working", ""));
        assert!(!apply(&mut t, &report("working", "sub")).turn_ended, "child records don't count");
        assert!(reset(&mut t).turn_ended); // exited
        assert_eq!(t.turn, 5);
        assert!(t.status.is_none() && t.reported);
    }

    #[test]
    fn the_status_time_moves_only_when_the_word_changes() {
        let mut t = terminal();
        assert_eq!(t.status_ms, None, "never said anything");
        apply(&mut t, &report("working", ""));
        let since = t.status_ms.expect("its first word");
        t.status_ms = Some(1);
        apply(&mut t, &report("working", ""));
        apply(&mut t, &report("done", "sub"));
        assert_eq!(t.status_ms, Some(1), "the same word again, or a child record");
        apply(&mut t, &report("done", ""));
        assert!(t.status_ms >= Some(since));
        t.status_ms = Some(1);
        reset(&mut t);
        assert!(t.status_ms > Some(1), "exiting clears the word");
    }

    #[test]
    fn getting_stuck_is_news_even_outside_a_turn() {
        let mut t = terminal();
        apply(&mut t, &report("idle", ""));
        assert!(apply(&mut t, &report("error", "")).stuck, "e.g. it failed while starting");
        assert!(!apply(&mut t, &report("error", "")).stuck, "once");
        assert!(apply(&mut t, &report("blocked", "")).stuck);
        assert!(!apply(&mut t, &report("idle", "")).stuck);
    }

    #[test]
    fn only_leaving_a_block_for_work_is_a_resume() {
        let mut t = terminal();
        apply(&mut t, &report("working", ""));
        assert!(!apply(&mut t, &report("idle", "")).resumed);
        assert!(!apply(&mut t, &report("working", "")).resumed, "a new turn from rest");
        apply(&mut t, &report("blocked", ""));
        assert!(!apply(&mut t, &report("working", "sub")).resumed, "child records don't count");
        assert!(apply(&mut t, &report("working", "")).resumed);
        apply(&mut t, &report("error", ""));
        assert!(!apply(&mut t, &report("working", "")).resumed, "an error ends the turn: working again is a new one");
    }

    #[test]
    fn clear_removes_a_record_and_its_children() {
        let mut t = terminal();
        for id in ["build", "build/test", "buildx", "deploy"] {
            apply(&mut t, &report("working", id));
        }
        apply(&mut t, &report("clear", "build"));
        assert_eq!(t.records.keys().collect::<Vec<_>>(), ["buildx", "deploy"]);
    }

    #[test]
    fn reports_encode_back_to_what_the_parser_reads() {
        let mut screen = ghostty_vt::Terminal::new(80, 24, 1 << 20);
        let sent = StatusReport {
            state: "blocked",
            kind: Some("permission"),
            progress: Some(40),
            id: "a/b".into(),
            app: "claude-code".into(),
            title: "Run tests".into(),
            message: "Apply these changes?".into(),
        };
        screen.write(Status::from(&sent).encode("a/b").as_bytes());
        assert_eq!(screen.take_status_reports(), vec![sent]);
        assert_eq!(base64(b"Apply?"), "QXBwbHk/");
        assert_eq!(base64(b"ab"), "YWI=");
    }
}
