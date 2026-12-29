//! A first task its program was not ready for in time: kept, then sent once the program reports it is ready, or dropped.

use crate::rpc::RpcError;
use crate::runtime::{Core, State, now_ms};
use crate::templates::{FirstMessage, Held};
use crate::terminals::Terminal;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a task is kept for a program that is not ready, before it is stale.
fn keep_for() -> Duration {
    crate::input::env_ms("HC_KEPT_TASK_MS", 3_600_000)
}

/// How long a program that just got ready may keep drawing before its task goes in anyway.
const DRAWS_FOR: Duration = Duration::from_secs(10);

/// A first task waiting for its program to be ready.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct KeptTask {
    text: String,
    from: Option<String>,
    from_name: Option<String>,
    kept_ms: u64,
    /// The last turn its program may end before the task: a later one was about something else.
    last_turn: u64,
    /// It may be going in: a core that starts now can't tell whether it arrived.
    sending: bool,
    /// Its program is idle or done.
    ready: bool,
    /// Since when; a person's or an agent's message after it goes first.
    #[serde(skip)]
    ready_at: Option<Instant>,
}

#[derive(Debug, PartialEq)]
enum Next {
    Wait,
    Send,
    Drop(&'static str),
}

impl KeptTask {
    fn next(&self, t: &Terminal, now_ms: u64) -> Next {
        if t.turn > self.last_turn {
            return Next::Drop("it worked on something else first");
        }
        if u128::from(now_ms.saturating_sub(self.kept_ms)) >= keep_for().as_millis() {
            return Next::Drop("it was not ready in time");
        }
        if rests(t) { Next::Send } else { Next::Wait }
    }
}

impl Terminal {
    /// Whether its launch task is still to finish: sent and running, or kept, while the program is not stuck.
    /// A sent one is over once the root is stuck after it, so only a child's block pauses it.
    pub fn awaits_first_task(&self) -> bool {
        let stuck = matches!(crate::status::current_word(self), Some("blocked" | "error"));
        (self.first_task_turn.is_some() && (self.status.is_some() || !stuck)) || (self.kept_task.is_some() && !stuck)
    }

    /// Follows a root report for its kept task. True when its program just got ready: a person's keys until now
    /// answered a prompt that is gone.
    pub(crate) fn kept_task_got_ready(&mut self) -> bool {
        let rests = rests(self);
        let Some(kept) = &mut self.kept_task else { return false };
        let got_ready = rests && !kept.ready;
        if got_ready {
            kept.ready_at = Some(Instant::now());
        }
        kept.ready = rests;
        got_ready
    }

    /// Whether the program it was started with, the one its first task is for, still runs.
    pub(crate) fn runs_its_first_program(&self) -> bool {
        self.is_live() && self.program == 0 && self.holder.is_some()
    }

    /// Its kept task went in. False when it had none.
    pub(crate) fn kept_task_sent(&mut self) -> bool {
        let kept = self.kept_task.take().is_some();
        if kept {
            self.first_message =
                Some(FirstMessage { sent: true, turn: self.first_task_turn, ..FirstMessage::unsent(None, None) });
            self.task_news = true;
        }
        kept
    }

    /// Forgets its kept task. False when it had none.
    pub(crate) fn forget_kept_task(&mut self, why: &str) -> bool {
        let kept = self.kept_task.take().is_some();
        if kept && let Some(first) = &mut self.first_message {
            first.kept = false;
            first.reason = Some(why.into());
        }
        kept
    }
}

fn rests(t: &Terminal) -> bool {
    t.held.is_none() && t.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "idle" | "done"))
}

fn next(st: &State, id: u32) -> Option<Next> {
    let t = st.reg.terminals.get(&id).filter(|t| t.is_live())?;
    t.kept_task.as_ref().map(|kept| kept.next(t, now_ms()))
}

/// Whether the kept task may be typed right now: its program is still ready, and since it got `ready` nobody else
/// submitted anything to it or has a draft there.
pub(crate) fn may_type(st: &State, t: &Terminal, ready: Instant) -> Result<(), RpcError> {
    let taken = st.gates.get(&t.id()).is_some_and(|g| g.has_draft() || g.submitted_since(ready));
    match next(st, t.id()) {
        Some(Next::Send) if !taken => Ok(()),
        _ => Err(RpcError::new("held", format!("{} is not ready for its first task", t.address), "")),
    }
}

impl Core {
    /// Hands `id` its first task and answers how that went. One it was not ready for, with nothing typed, is kept.
    pub async fn first_task(
        self: &Arc<Self>,
        id: u32,
        quiet: bool,
        text: &str,
        from: Option<&str>,
        from_name: Option<&str>,
    ) -> FirstMessage {
        let mut first = self.first_message(id, quiet, text, from, from_name).await;
        if first.sent {
            return first;
        }
        let mut st = self.lock();
        let lines = crate::notes::last_lines(&self.screen_text(&st, id).unwrap_or_default());
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            if first.kept && !t.runs_its_first_program() {
                first = FirstMessage::unsent(Some(Held::NotReady), Some("it exited before it was ready".into()));
            }
            t.first_message = Some(first.clone());
            t.kept_task = first.kept.then(|| KeptTask {
                text: text.into(),
                from: from.map(Into::into),
                from_name: from_name.map(Into::into),
                kept_ms: now_ms(),
                last_turn: t.turn + u64::from(t.status.as_ref().is_some_and(|s| s.state == "working")),
                sending: false,
                ready: rests(t),
                ready_at: None,
            });
            self.save(&st);
        }
        drop(st);
        self.saw(from, id);
        if first.kept {
            tokio::spawn(self.clone().deliver_kept_task(id));
        }
        first.text = (!lines.is_empty()).then(|| lines.join("\n"));
        first
    }

    /// Takes up the tasks a core before this one kept.
    pub(crate) fn recover_kept_tasks(self: &Arc<Self>) {
        let mut st = self.lock();
        let kept: Vec<(u32, bool)> =
            st.reg.terminals.values().filter_map(|t| Some((t.id(), t.kept_task.as_ref()?.sending))).collect();
        for (id, sending) in kept {
            match sending {
                true => self.drop_kept_task(&mut st, id, "the server restarted as it went in, so it may have arrived"),
                false => drop(tokio::spawn(self.clone().deliver_kept_task(id))),
            }
        }
    }

    /// Drops the task kept for `id`, if any, and tells its parent why. A wait for it ends if
    /// its program reports status; a silent one counts as working until it exits.
    pub(crate) fn drop_kept_task(&self, st: &mut State, id: u32, why: &str) {
        let Some(t) = st.reg.terminals.get_mut(&id) else { return };
        if !t.forget_kept_task(why) {
            return;
        }
        t.task_news = true;
        self.wake_parent(t);
        if t.reported {
            let data = serde_json::json!({"status": t.status, "records": t.records, "reported": true, "first_task": t.awaits_first_task()});
            self.emit(st, "status", id, data);
        }
        self.save(st);
        self.changed.notify_waiters();
    }

    async fn deliver_kept_task(self: Arc<Self>, id: u32) {
        loop {
            while next(&self.lock(), id) == Some(Next::Wait) {
                self.wait_for(Duration::from_secs(60).min(keep_for()), |st| next(st, id) != Some(Next::Wait)).await;
            }
            let kept = {
                let mut st = self.lock();
                match next(&st, id) {
                    Some(Next::Send) => {}
                    Some(Next::Drop(why)) => return self.drop_kept_task(&mut st, id, why),
                    Some(Next::Wait) => continue,
                    None => return,
                }
                st.reg.terminals[&id].kept_task.clone().expect("next is Send")
            };
            let ready = kept.ready_at.unwrap_or_else(Instant::now);
            self.output_quiet(id, tokio::time::Instant::now() + DRAWS_FOR).await;
            let text = self.tagged(kept.from.as_deref(), kept.from_name.as_deref(), id, &kept.text, true);
            self.mark_sending(id, true);
            if let Err(e) = self.flush_saved().await {
                crate::log::line(format_args!("core: {}", e.message));
                self.mark_sending(id, false);
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            let sent = self.send_kept_task(id, &text, ready).await;
            match sent {
                Ok(_) => {
                    return self.drop_kept_task(
                        &mut self.lock(),
                        id,
                        "its connection was lost as it went in, so it may have arrived",
                    );
                }
                Err(e) if matches!(e.kind.as_str(), "held" | "blocked" | "unavailable") => {
                    self.mark_sending(id, false);
                    self.wait_for(crate::input::started_window(), |st| next(st, id) != Some(Next::Send)).await;
                }
                Err(e) => return self.drop_kept_task(&mut self.lock(), id, &e.message),
            }
        }
    }

    fn mark_sending(&self, id: u32, sending: bool) {
        let mut st = self.lock();
        if let Some(kept) = st.reg.terminals.get_mut(&id).and_then(|t| t.kept_task.as_mut()) {
            kept.sending = sending;
            if !sending {
                kept.ready_at = None;
            }
            self.save(&st);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::{HeldBlock, Status};
    use crate::terminals::{NewTerminal, Registry};

    fn status(state: &str) -> Status {
        serde_json::from_value(serde_json::json!({ "state": state })).unwrap()
    }

    #[test]
    fn a_kept_task_goes_in_only_at_rest_before_any_other_turn_and_within_its_hour() {
        let mut r = Registry::default();
        let id = r.create(NewTerminal { argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
        let t = r.terminals.get_mut(&id).unwrap();
        let kept = KeptTask {
            text: "go".into(),
            from: None,
            from_name: None,
            kept_ms: 1000,
            last_turn: 1,
            sending: false,
            ready: false,
            ready_at: None,
        };
        let hour = 3_600_000;
        assert_eq!(kept.next(t, 1000), Next::Wait, "it never reported");
        for (state, next) in [
            ("idle", Next::Send),
            ("done", Next::Send),
            ("working", Next::Wait),
            ("blocked", Next::Wait),
            ("error", Next::Wait),
        ] {
            t.status = Some(status(state));
            t.turn = 1;
            assert_eq!(kept.next(t, 999 + hour), next, "{state}");
            assert!(matches!(kept.next(t, 1000 + hour), Next::Drop(_)), "{state}: stale");
            t.turn = 2;
            assert!(matches!(kept.next(t, 1000), Next::Drop(_)), "{state}: another turn ended first");
        }
        (t.turn, t.status) = (1, Some(status("idle")));
        t.held = Some(HeldBlock { seq: 1, status: status("blocked") });
        assert_eq!(kept.next(t, 1000), Next::Wait, "a dialog may be up");
    }

    #[test]
    fn a_child_block_without_a_root_pauses_a_pending_launch_task_and_does_not_finish_it() {
        let mut r = Registry::default();
        let id = r.create(NewTerminal { argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
        let t = r.terminals.get_mut(&id).unwrap();
        t.first_task_turn = Some(0);
        t.records.insert("sub".into(), status("working"));
        assert!(t.awaits_first_task());
        t.records.insert("trust".into(), status("blocked"));
        assert!(!t.awaits_first_task(), "a person has to answer first");
        t.status = Some(status("idle"));
        assert!(t.awaits_first_task(), "its startup idle is not the task's end");
    }

    #[test]
    fn only_getting_ready_forgets_what_a_person_typed_before() {
        let mut r = Registry::default();
        let id = r.create(NewTerminal { argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
        let t = r.terminals.get_mut(&id).unwrap();
        t.kept_task = Some(KeptTask {
            text: "go".into(),
            from: None,
            from_name: None,
            kept_ms: 0,
            last_turn: 0,
            sending: false,
            ready: false,
            ready_at: None,
        });
        for (state, got_ready) in
            [("blocked", false), ("idle", true), ("idle", false), ("blocked", false), ("done", true)]
        {
            t.status = Some(status(state));
            assert_eq!(t.kept_task_got_ready(), got_ready, "{state}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_task_never_goes_to_the_program_that_replaced_the_one_it_was_for() {
        use crate::holder_proto as proto;
        use crate::runtime::tests::{fake_terminal, remove_root, reports_idle, test_core};
        for (quiet, cut_off) in [(true, false), (false, false), (false, true)] {
            let (core, root) = test_core();
            let (id, frames) = fake_terminal(&core);
            let input = || frames.try_iter().filter(|frame| frame[0] == proto::INPUT).count();
            let runs = |program: u64, ready: bool| {
                let mut st = core.lock();
                st.last_output.insert(id, Instant::now().checked_sub(Duration::from_secs(10)).unwrap());
                st.screens.insert(id, ghostty_vt::Terminal::new(80, 24, 1 << 20));
                let t = st.reg.terminals.get_mut(&id).unwrap();
                (t.keep, t.created_ms, t.program, t.agent_since) = (true, 0, program, program);
                (t.holder, t.reason) = (Some("fake".into()), None);
                if ready {
                    reports_idle(&core, &mut st, id);
                }
            };
            runs(0, cut_off);
            if !cut_off {
                core.lock().last_output.insert(id, Instant::now() + Duration::from_secs(60));
            }
            let handing = {
                let core = core.clone();
                tokio::spawn(async move { core.first_task(id, quiet, "the task", None, None).await })
            };
            if cut_off {
                while input() == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } else {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            core.record_finish(&mut core.lock(), id, proto::Exit { code: None, signal: None }, "holder_lost");
            tokio::time::sleep(Duration::from_secs(2)).await;
            runs(1, true);
            core.changed.notify_waiters();
            let first = handing.await.unwrap();
            tokio::time::sleep(Duration::from_secs(90)).await;
            assert_eq!(input(), 0, "quiet {quiet}, cut off {cut_off}: typed into the next program");
            assert!(!first.sent && !first.kept, "quiet {quiet}, cut off {cut_off}: {:?}", first.reason);
            drop(core);
            remove_root(&root);
        }
    }
}
