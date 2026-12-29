//! How a terminal ends: its exit recorded, and finished records pruned and removed.

use super::{Core, State, finish_reason, now_ms};
use crate::holder_proto::{self as proto, Exit};
use crate::paths::write_atomic;
use crate::platform;

impl Core {
    /// A program ended: record it, keep its final screen on disk, let the holder forget it.
    pub fn finish(&self, st: &mut State, id: u32, exit: Exit) {
        let reason = finish_reason(st.killing.contains(&id), st.stopping, platform::host_shutdown_in_progress());
        if let Some(link) = st.link(id) {
            link.send(&proto::frame(proto::RELEASE, id, &[]));
        }
        self.record_finish(st, id, exit, reason);
        self.save(st);
        self.changed.notify_waiters();
    }

    pub(crate) fn record_finish(&self, st: &mut State, id: u32, exit: Exit, reason: &str) {
        if !st.reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
            return;
        }
        let observed = reason;
        let reason = if st.killing.remove(&id) {
            "killed"
        } else if reason == "exited" && st.reg.terminals[&id].keep && exit.code.is_none() && exit.signal.is_some() {
            "signaled"
        } else {
            reason
        };
        let (mut kept_task, mut same_agent) = (false, false);
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            if let Some(resume) = &mut t.resume {
                same_agent = resume.resumes_its_own(&self.paths.state);
                crate::resume::remove_launch(&self.paths.state, resume.launch.take().as_deref());
            }
            t.first_task_turn = None;
            kept_task = t.forget_kept_task("it exited before it was ready");
            let change = crate::status::reset(t);
            self.status_changed(st, id, change);
        }
        let pending_end = st.ending_by_user.remove(&id).map(|(end, at)| (end, at.elapsed()));
        let since_keys = st.gates.get_mut(&id).and_then(|g| g.take_keys()).map(|at| at.elapsed());
        let user_end = crate::terminals::user_end(pending_end, since_keys, observed);
        let interrupted = st.interrupted_by_parent.remove(&id).is_some_and(|at| {
            user_end.is_none() && observed == "exited" && crate::terminals::ended_by_interrupt(at.elapsed(), &exit)
        });
        st.reg.finish(id, exit.code, exit.signal, reason, now_ms());
        crate::log::line(format_args!(
            "core: {} ended: {reason}, exit code {}, signal {}",
            crate::terminals::address(id),
            exit.code.map_or_else(|| "none".into(), |c| c.to_string()),
            exit.signal.map_or_else(|| "none".into(), |s| s.to_string())
        ));
        let finished_ms = st.reg.terminals.get(&id).and_then(|t| t.finished_ms);
        let mut end = serde_json::json!({"reason": reason, "exit_code": exit.code, "signal": exit.signal, "finished_ms": finished_ms});
        let pending = st.reg.terminals[&id].is_live();
        if let Some(by) = user_end.filter(|_| !pending) {
            st.reg.terminals.get_mut(&id).expect("finished").ended_by_user = Some(by);
            end["ended_by_user"] = serde_json::json!(by);
        }
        let by_parent = !pending && st.ended_by_parent.remove(&id).is_some();
        self.emit(st, if pending { "lost" } else { "finished" }, id, end.clone());
        if pending {
            let t = st.reg.terminals.get_mut(&id).expect("lost");
            if !same_agent {
                (t.agent_since, t.resuming_since) = (t.program, None);
            }
            t.news += 1;
            t.heard_resume();
            t.resting = None;
            t.told_parent = false;
            t.deferred_stop = false;
            t.end_report_turn();
            if kept_task {
                t.task_news = true;
                self.wake_parent(t);
            }
        } else {
            self.news(st, id);
            st.reg.terminals.get_mut(&id).expect("finished").interrupted = interrupted;
            if by_parent && let Some(t) = st.reg.terminals.get_mut(&id) {
                t.seen = t.news;
                t.seen_ms = Some(now_ms());
            }
            let _ = self.end_holds(st, &[id]);
            let _ = self.jobs.send(crate::notes::Job::Orphaned(id));
            crate::remote::orphaned_afar(self, st, id); // before `--rm` forgets where it reached
        }
        if let (Some(relay), Some(screen)) = (st.relays.get_mut(&id), st.screens.get_mut(&id)) {
            relay.flush(screen);
        }
        self.queue_resize_paints(st, id, None);
        for v in st.viewers.remove(&id).unwrap_or_default() {
            v.conn.with(|out| out.finish(v.channel, end.to_string().as_bytes()));
        }
        st.relays.remove(&id);
        crate::task_marks::settle(st, id);
        if let Some(snapshot) = st.screens.remove(&id).and_then(|s| s.snapshot())
            && let Err(e) = write_atomic(&self.snapshot_path(id), &snapshot)
        {
            crate::log::line(format_args!("core: cannot save screen of {}: {e}", crate::terminals::address(id)));
        }
        // `--rm`: gone now, unless its parent is waiting for the exit code.
        let rm = st.reg.terminals.get(&id).is_some_and(|t| {
            !t.is_live() && t.rm && !t.parent.as_ref().is_some_and(|p| st.waiting.contains_key(&(p.clone(), id)))
        });
        if rm {
            self.remove(st, id);
        }
        self.prune(st);
    }

    /// Forgets finished terminals past their retention. Runs when one finishes,
    /// at startup and on every list, so a quiet core keeps nothing too long.
    pub fn prune(&self, st: &mut State) {
        for gone in st.reg.expired(now_ms()) {
            self.remove(st, gone);
        }
    }

    pub fn remove(&self, st: &mut State, id: u32) {
        // Gone before it is announced: a fresh snapshot for a subscriber that
        // fell behind must not bring it back.
        let Some(was) = st.reg.terminals.remove(&id) else { return };
        st.task_marks.remove(&id);
        st.ended_by_parent.remove(&id);
        st.interrupted_by_parent.remove(&id);
        st.ending_by_user.remove(&id);
        self.emit_from(st, "removed", id, serde_json::json!({}), Some(&was));
        if was.awake.is_some() {
            let _ = self.follow_holds(st);
        }
        let _ = std::fs::remove_file(self.snapshot_path(id));
        crate::api::forget_puts(st, |t| t.terminal == id);
        let _ = std::fs::remove_dir_all(crate::put::dir(&self.paths.state, id));
        self.save(st);
    }
}
