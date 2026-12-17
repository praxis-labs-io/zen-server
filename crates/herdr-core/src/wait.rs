//! `wait`: until a terminal is not working, driven by its events so even a
//! quick flicker counts. Already not working: it returns at once.

use crate::events::{Filter, Sink};
use crate::runtime::Core;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Output kept for `output` matching.
const SEEN_MAX: usize = 64 * 1024;

pub struct WaitSpec {
    /// Ends when output produced after the wait started contains this; then
    /// only blocked, error or exit end it otherwise.
    pub output: Option<String>,
    pub timeout: Duration,
    /// End at once if this turn already ended (a wait right after a send),
    /// unless a later turn is working: then that one's end is the answer.
    pub after_turn: Option<u64>,
    /// While the terminal's launch task is pending as the wait registers, ends when that task is done, as the
    /// children modes judge it, not on its startup words. Each status or turn event says whether the task was
    /// still pending when it happened, since reports read together queue together.
    pub first_task: bool,
    /// With `output`: also match what the program printed before the wait
    /// began: its screen and kept history, and the last 64 KiB it printed.
    /// Read under the lock that registers the watch, so no output falls between.
    pub from_start: bool,
}

#[derive(Serialize, Deserialize, JsonSchema, Debug)]
pub struct WaitResult {
    pub terminal: String,
    /// False on timeout: a check-in, the terminal is still running.
    pub ended: bool,
    /// status, exit (including program loss in a kept terminal), output, timeout,
    /// or not_started (after a send: it did not start working; a plain wait
    /// still follows that send's turn); with
    /// `children`: children; message (the waited terminal messaged the waiter;
    /// with `children`, or to a waiter that is Pi, anyone did); for each child in `children`: status, exit, or running (still
    /// working).
    pub reason: String,
    /// The exact word the program reported (current word on timeout or output).
    pub status: Option<String>,
    pub turn: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// The user ended it: `quit`, `close` or `keys` (see the terminal record).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_by_user: Option<crate::terminals::UserEnd>,
    /// With `children`: one result per child it reports on.
    pub children: Vec<WaitResult>,
    /// With a message: the sender's address (the text is already in your input);
    /// null when a person sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// Messages typed into a terminal while it worked, until one of its waits answers for them.
#[derive(Default)]
pub struct Messages(Vec<Message>);

struct Message {
    from: Option<String>,
    /// When it arrived during a wait: the waiter reads it before its next wait, so only waits begun by then answer.
    read_after: Option<Instant>,
}

impl Messages {
    /// A message arrives; `waiting`: while a wait of this terminal's runs.
    pub fn arrive(&mut self, from: Option<String>, at: Instant, waiting: bool) {
        self.0.retain(|m| m.from != from && (waiting || m.read_after.is_none()));
        self.0.push(Message { from, read_after: waiting.then_some(at) });
    }

    /// Takes a message from `from` that a wait begun at `begun` answers for; false when there is none.
    fn take_from(&mut self, from: &str, begun: Instant) -> bool {
        let found =
            self.0.iter().position(|m| m.from.as_deref() == Some(from) && m.read_after.is_none_or(|r| begun <= r));
        found.map(|at| self.0.remove(at)).is_some()
    }

    /// Takes every message: the sender of the latest that a wait begun at `begun` answers for.
    pub fn take_any(&mut self, begun: Instant) -> Option<Option<String>> {
        let latest = self.0.iter().rposition(|m| m.read_after.is_none_or(|r| begun <= r))?;
        Some(std::mem::take(&mut self.0).swap_remove(latest).from)
    }
}

/// Whether this agent reads a message only once the command it runs has ended, by the name in its own status report.
/// Pi 1.10.0 does, with no background mode, so a wait it runs would keep every message from it.
fn reads_after_commands(t: &crate::terminals::Terminal) -> bool {
    t.status.as_ref().is_some_and(|s| s.app == "pi")
}

/// Whether a status change from `prev` to `new` ends the wait.
fn ends(prev: Option<&str>, new: Option<&str>) -> bool {
    new != Some("working") && (prev == Some("working") || new != prev)
}

/// Blocked or errored: no output is coming, the caller has to look.
fn stuck(word: Option<&str>) -> bool {
    matches!(word, Some("blocked" | "error"))
}

/// The text of a chunk of output after what the last one `held`: a character
/// cut at the chunk's end waits there for the rest instead of becoming U+FFFD.
fn text_of(held: &mut Vec<u8>, bytes: &[u8]) -> String {
    held.extend_from_slice(bytes);
    // Only a start that more bytes could still make valid; anything else is U+FFFD now.
    let open =
        |at: usize| std::str::from_utf8(&held[at..]).is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none());
    let at = (held.len().saturating_sub(3)..held.len()).find(|at| open(*at)).unwrap_or(held.len());
    let rest = held.split_off(at);
    let text = strip(held);
    *held = rest;
    text
}

/// Output without escape sequences, for matching what a person would read.
fn strip(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            if !c.is_control() || c == '\n' {
                out.push(c);
            }
            continue;
        }
        match chars.next() {
            Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
            Some(']') | Some('P') | Some('_') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// A wait's subscription and output watch, gone with it however it returns.
struct Registered<'a> {
    core: &'a Core,
    id: u32,
    events: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    output: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        let mut st = self.core.lock();
        self.core.unsubscribe_waiter(&mut st, &self.events);
        if let Some(watchers) = st.output_watch.get_mut(&self.id) {
            watchers.retain(|w| !w.same_channel(&self.output));
            if watchers.is_empty() {
                st.output_watch.remove(&self.id);
            }
        }
    }
}

impl Core {
    /// A wait's answer from the terminal's current facts; `word` overrides its status.
    pub fn wait_result(&self, id: u32, ended: bool, reason: &str, word: Option<Option<String>>) -> WaitResult {
        let st = self.lock();
        let t = st.reg.terminals.get(&id);
        WaitResult {
            terminal: crate::terminals::address(id),
            ended,
            reason: reason.into(),
            status: word.unwrap_or_else(|| t.and_then(|t| t.status.as_ref().map(|s| s.state.clone()))),
            turn: t.map_or(0, |t| t.turn),
            exit_code: t.and_then(|t| t.exit_code),
            signal: t.and_then(|t| t.signal),
            ended_by_user: t.and_then(|t| t.ended_by_user),
            children: Vec::new(),
            from: None,
        }
    }

    /// A message this terminal types into `waiter` while it works ends the wait
    /// too. One from anywhere else leaves it open and is read as input, unless
    /// `waiter` would not read it before the wait ends (`reads_after_commands`).
    /// `waiter`: who waits, and since when.
    pub async fn wait(&self, id: u32, spec: WaitSpec, waiter: Option<(u32, Instant)>) -> WaitResult {
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, mut output) = tokio::sync::mpsc::unbounded_channel();
        let address = crate::terminals::address(id);
        let (start, mut seen) = {
            let mut st = self.lock();
            self.subscribe(
                &mut st,
                Filter { terminal: Some(address.clone()), ..Default::default() },
                Sink::Waiter(tx.clone()),
            );
            if spec.output.is_some() {
                st.output_watch.entry(id).or_default().push(out_tx.clone());
            }
            let printed = spec.output.is_some() && spec.from_start;
            let seen = if printed {
                let screen = self.screen_text(&st, id).unwrap_or_default();
                let relayed = st.relays.get(&id).map_or(String::new(), |r| strip(r.printed()));
                format!("{screen}\n{relayed}")
            } else {
                String::new()
            };
            (st.reg.terminals.get(&id).cloned(), seen)
        };
        let _registered = Registered { core: self, id, events: tx, output: out_tx };
        let result =
            |ended: bool, reason: &str, word: Option<Option<String>>| self.wait_result(id, ended, reason, word);
        let Some(start) = start.filter(|t| t.is_live() && !t.program_lost()) else {
            return result(true, "exit", None);
        };
        let first_task = spec.first_task && start.first_task_turn.is_some();
        if spec.output.as_deref().is_some_and(|needle| seen.contains(needle)) {
            return result(true, "output", None);
        }
        // Already not working: that is the answer. A program that never reported
        // is working until it exits. Not after a send whose turn hasn't started:
        // idle then is the old turn's word.
        let now = start.status.as_ref().map(|s| s.state.as_str());
        if spec.after_turn.is_some_and(|k| start.turn > k) && now != Some("working") {
            return result(true, "status", None);
        }
        let pending = (spec.after_turn.is_some() && !stuck(now)) || first_task;
        let already =
            if spec.output.is_some() { stuck(now) } else { start.reported && !pending && ends(Some("working"), now) };
        if already {
            return result(true, "status", None);
        }
        let task_done =
            |data: &serde_json::Value, word: Option<&str>| data["first_task"] == false && word != Some("working");
        // A finish clears the status just before it says how the program
        // ended: that is an exit, and its finished or lost event follows.
        let gone = || !self.lock().reg.terminals.get(&id).is_some_and(|t| t.is_live() && !t.program_lost());
        let deadline = tokio::time::Instant::now() + spec.timeout;
        let mut prev = start.status.map(|s| s.state);
        let mut held = Vec::new();
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let messaged = waiter.and_then(|(w, begun)| {
                let mut st = self.lock();
                let any = st.reg.terminals.get(&w).is_some_and(reads_after_commands);
                let messages = st.messages.get_mut(&w)?;
                match any {
                    true => messages.take_any(begun),
                    false => messages.take_from(&address, begun).then(|| Some(address.clone())),
                }
            });
            if let Some(from) = messaged {
                return WaitResult { from, ..result(false, "message", None) };
            }
            tokio::select! {
                _ = changed, if waiter.is_some() => {}
                event = events.recv() => {
                    let Some(event) = event else { return result(true, "exit", None) };
                    match event["type"].as_str() {
                        Some("status") => {
                            let new = event["data"]["status"]["state"].as_str().map(String::from);
                            let stop = if spec.output.is_some() {
                                stuck(new.as_deref())
                            } else if first_task {
                                task_done(&event["data"], new.as_deref())
                            } else {
                                ends(prev.as_deref(), new.as_deref())
                            };
                            if stop && !(new.is_none() && gone()) {
                                return result(true, "status", Some(new));
                            }
                            prev = new;
                        }
                        Some("turn") if first_task => {
                            let word = event["data"]["state"].as_str().map(String::from);
                            if task_done(&event["data"], word.as_deref()) && !(word.is_none() && gone()) {
                                return result(true, "status", Some(word));
                            }
                        }
                        Some("finished") | Some("lost") | Some("removed") => {
                            // With --rm the record may already be gone: the event says how it ended.
                            let mut r = result(true, "exit", Some(None));
                            let data = &event["data"];
                            r.exit_code = r.exit_code.or(data["exit_code"].as_i64().map(|c| c as i32));
                            r.signal = r.signal.or(data["signal"].as_i64().map(|s| s as i32));
                            r.turn = r.turn.max(start.turn);
                            return r;
                        }
                        _ => {}
                    }
                }
                Some(bytes) = output.recv() => {
                    seen.push_str(&text_of(&mut held, &bytes));
                    if spec.output.as_deref().is_some_and(|needle| seen.contains(needle)) {
                        return result(true, "output", None);
                    }
                    if seen.len() > SEEN_MAX {
                        let cut = seen.len() - SEEN_MAX / 2;
                        let cut = (cut..seen.len()).find(|i| seen.is_char_boundary(*i)).unwrap_or(0);
                        seen.drain(..cut);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => return result(false, "timeout", None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_ends_a_wait() {
        assert!(ends(Some("working"), Some("done")));
        assert!(ends(Some("working"), Some("blocked")));
        assert!(ends(Some("working"), Some("idle")));
        assert!(ends(Some("working"), Some("error")));
        assert!(ends(Some("working"), None), "cleared counts as not working");
        assert!(!ends(Some("idle"), Some("idle")), "a repeated word is no change");
        assert!(!ends(Some("idle"), Some("working")));
        assert!(ends(Some("idle"), Some("done")));
    }

    #[test]
    fn a_wait_on_one_terminal_takes_only_its_message() {
        let (t0, t1) = (Instant::now(), Instant::now() + Duration::from_secs(1));
        let mut messages = Messages::default();
        messages.arrive(Some("t2".into()), t1, true);
        messages.arrive(Some("t3".into()), t1, true);
        messages.arrive(None, t1, true);
        assert!(!messages.take_from("t4", t0));
        assert!(messages.take_from("t2", t0), "a later message from another terminal does not hide it");
        assert!(!messages.take_from("t2", t0), "each message wakes one wait");
    }

    #[test]
    fn a_message_read_during_one_wait_does_not_end_the_next() {
        let at = |secs| Instant::now() + Duration::from_secs(secs);
        let (first, arrived, next) = (at(0), at(1), at(2));
        let mut messages = Messages::default();
        messages.arrive(Some("t2".into()), arrived, true);
        assert!(!messages.take_from("t2", next) && messages.take_any(next).is_none());
        assert_eq!(messages.take_any(first), Some(Some("t2".into())), "a wait open when it arrived");

        messages.arrive(Some("t2".into()), arrived, false);
        assert!(messages.take_from("t2", next), "typed between two waits: the next one on its sender answers");
    }

    #[test]
    fn output_is_matched_without_escape_sequences() {
        assert_eq!(strip(b"\x1b[31mRE\x1b[0mADY\x1b]2;t\x07!\r\n"), "READY!\n");
    }

    #[test]
    fn a_character_cut_between_chunks_is_matched_whole() {
        let out = "é 준비 ✓ 완료 🚀\n".as_bytes();
        for cut in 0..=out.len() {
            let mut held = Vec::new();
            let text = text_of(&mut held, &out[..cut]) + &text_of(&mut held, &out[cut..]);
            assert_eq!(text, "é 준비 ✓ 완료 🚀\n", "cut at byte {cut}");
            assert!(held.is_empty());
        }
        let mut held = Vec::new();
        let text: String = out.iter().map(|b| text_of(&mut held, &[*b])).collect();
        assert_eq!(text, "é 준비 ✓ 완료 🚀\n", "one byte at a time");
        for bad in [&b"a\xc0"[..], b"a\xe0\x80", b"a\xf4\x90"] {
            assert_eq!(text_of(&mut held, bad), String::from_utf8_lossy(bad), "{bad:?} can never become a character");
            assert!(held.is_empty());
        }
    }
}
