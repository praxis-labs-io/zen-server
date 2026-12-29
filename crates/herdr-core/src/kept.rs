//! Lost kept terminals stay live without a holder until recovery starts.
use crate::holder_proto as proto;
use crate::resume::{Launched, RAPID_LOSS_MS, launched, remove_launch};
use crate::rpc::RpcError;
use crate::runtime::{Core, now_ms};
use crate::terminals::{KEEP_RETRY_MS, Terminal};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// A resume its shell has not started by then counts as gone, until the shell does start it.
const RESUME_START_MS: u64 = 60_000;

impl Terminal {
    pub(crate) fn schedule_restart(&mut self, now: u64) {
        let stable = self.program_started_ms.is_some_and(|at| now.saturating_sub(at) >= 10_000);
        self.restart_delay_ms = if stable {
            KEEP_RETRY_MS
        } else {
            match self.restart_delay_ms {
                0 => KEEP_RETRY_MS,
                KEEP_RETRY_MS => 3000,
                3000 => 6000,
                6000 => 12_000,
                12_000 => 30_000,
                _ => 60_000,
            }
        };
        self.restart_after_ms = now + self.restart_delay_ms;
        self.program_started_ms = None;
    }

    fn start_next_program(&mut self, resuming: bool) {
        self.resuming_since = resuming.then(|| self.resuming_since.unwrap_or(self.agent_since));
        self.program += 1;
        self.agent_since = self.program;
    }

    fn still_runs(&self, state: &Path, now: u64, program: u64) -> Option<bool> {
        if (self.agent_since..=self.program).contains(&program) {
            return Some(true);
        }
        if self.resuming_since.is_none_or(|since| !(since..self.program).contains(&program)) {
            return Some(false);
        }
        match self.resumed(state) {
            Launched::Starting => {
                let late = self.program_started_ms.is_some_and(|at| now.saturating_sub(at) >= RESUME_START_MS);
                late.then_some(false)
            }
            Launched::Since(_) => Some(true),
            Launched::Ended => self.check_program().is_ok().then_some(false),
        }
    }

    fn resumed(&self, state: &Path) -> Launched {
        let launch = self.resume.as_ref().and_then(|r| r.launch.as_deref());
        launch.map_or(Launched::Ended, |launch| launched(state, launch))
    }

    /// Decides whether a resume worked, once its program ran for a while or ended for good. True when it did decide.
    pub(crate) fn settle_resume(&mut self, state: &Path, now: u64) -> bool {
        let Some(since) = self.resuming_since else { return false };
        match self.resumed(state) {
            Launched::Since(at) if now.saturating_sub(at) >= RAPID_LOSS_MS => self.agent_since = since,
            Launched::Ended if !self.resume.as_ref().is_some_and(|r| r.resumes_its_own(state)) => {}
            _ => return false,
        }
        self.resuming_since = None;
        true
    }

    /// Fails unless the agent that ran as `program` runs now: `dropped` once it is gone, `unavailable` while a
    /// recovery may still bring it back.
    pub(crate) fn check_agent(&self, state: &Path, now: u64, program: u64) -> Result<(), RpcError> {
        match self.still_runs(state, now, program) {
            Some(true) => Ok(()),
            Some(false) => Err(replaced(&self.address)),
            None => Err(RpcError::new(
                "unavailable",
                format!("{} is starting its program again", self.address),
                "retry once it has started",
            )),
        }
    }
}

/// The error for input to the program that ran in `address` before a recovery.
pub(crate) fn replaced(address: &str) -> RpcError {
    RpcError::new(
        "dropped",
        format!("the program in {address} this was for ended before all of it was typed"),
        crate::hints::Hint::Read(address).say(),
    )
}

/// Under what the lost program left on screen, so it isn't taken for something still running.
const RESTORED: &[u8] = b"\x1b[0m\r\n\x1b[2m-- the program above ended; this is a new shell --\x1b[0m\r\n";
const RESUMING: &[u8] = b"\x1b[0m\r\n\x1b[2m-- the program above ended; starting it again --\x1b[0m\r\n";

impl Core {
    pub(crate) fn spawn_failed(&self, st: &mut crate::runtime::State, id: u32) {
        let t = st.reg.terminals.get_mut(&id).expect("failed spawn");
        if let Some(resume) = t.resume.take() {
            remove_launch(&self.paths.state, resume.launch.as_deref());
        }
        t.holder = None;
        t.pid = None;
        if st.killing.contains(&id) || !t.keep || t.reason.as_deref().is_none_or(|r| r == "spawn_pending") {
            let reason = t.reason.clone().filter(|r| r != "spawn_pending").unwrap_or_else(|| "holder_lost".into());
            self.record_finish(st, id, proto::Exit { code: None, signal: None }, &reason);
        } else {
            t.schedule_restart(now_ms());
        }
        self.save(st);
        self.changed.notify_waiters();
    }

    pub(crate) async fn recover_kept(self: Arc<Self>, startup: bool) {
        let pending = self.lock().reg.terminals.values().any(|t| t.is_live() && t.keep && t.holder.is_none());
        if !pending || crate::platform::host_shutdown_in_progress() {
            return;
        }
        if self.sweeps.load(Ordering::SeqCst) != 0 || self.lock().stopping || self.restart.load(Ordering::SeqCst) {
            return;
        }
        if let Err(e) = self.ensure_holder().await {
            crate::log::line(format_args!("core: kept terminals waiting for a holder: {e}"));
            return;
        }
        let (configured, restore_screen) = match crate::config::load(&self.paths.config)
            .and_then(|settings| settings.shell().map(|shell| (shell, settings.restore_screen.unwrap_or(false))))
        {
            Ok(settings) => settings,
            Err(e) => {
                crate::log::line(format_args!("core: kept terminals waiting for a shell: {}", e.message));
                return;
            }
        };
        let base_env = crate::platform::program_env().await;
        let bin = crate::host_app::exe().as_deref().and_then(crate::host_app::terminal_bin);
        let mut st = self.lock();
        if st.stopping
            || self.restart.load(Ordering::SeqCst)
            || self.sweeps.load(Ordering::SeqCst) != 0
            || crate::platform::host_shutdown_in_progress()
        {
            return;
        }
        let ids: Vec<u32> = st
            .reg
            .terminals
            .values()
            .filter(|t| t.is_live() && t.keep && t.holder.is_none() && (startup || t.restart_after_ms <= now_ms()))
            .map(|t| t.id())
            .collect();
        for id in ids {
            let Some(holder) = st.current() else { break };
            let instance = holder.instance.clone();
            let t = st.reg.terminals.get_mut(&id).expect("pending");
            let shell = t.restart_shell.clone().unwrap_or_else(|| configured.clone());
            let env = crate::api::child_env(base_env.clone(), t.restart_env.clone(), bin.as_deref());
            t.identity = crate::api::terminal_identity(&env);
            let cwd = t
                .last_cwd
                .as_ref()
                .filter(|p| Path::new(p).is_dir())
                .or_else(|| Path::new(&t.cwd).is_dir().then_some(&t.cwd))
                .cloned()
                .unwrap_or_else(|| {
                    env.get("HOME").or_else(|| env.get("USERPROFILE")).cloned().unwrap_or_else(|| "/".into())
                });
            let mut resume = crate::resume::Resume::new(&self.paths.state);
            let attempt = t.resume.take().filter(|_| resume.is_some()).and_then(|old| {
                // The resume launcher takes only plain shell options, which a caller's restart shell may not be.
                old.prepare(&self.paths.state, id, &shell, &cwd)
                    .or_else(|| old.prepare(&self.paths.state, id, &configured, &cwd))
            });
            let (launch, argv, cwd) = match attempt {
                Some((file, argv, cwd)) => (Some(file), argv, cwd),
                None => (None, shell.clone(), cwd),
            };
            let resuming = launch.is_some();
            let (env, scope) = crate::api::terminal_env(&self, id, &cwd, env, resume.as_ref());
            if let Some(resume) = &mut resume {
                resume.rearmed = resuming;
                resume.launch = launch;
            }
            t.resume = resume;
            t.start_next_program(resuming);
            t.scope = Some(scope);
            t.holder = Some(instance);
            t.argv = shell.clone();
            t.cwd = cwd.clone();
            t.template = None;
            t.reported = false;
            t.held = None;
            t.title.clear();
            t.full_screen = false;
            t.win32_input = false;
            t.printed = 0;
            t.screen = "exact".into();
            t.submit = None;
            t.stop = None;
            t.paste_gap_ms = None;
            let spawn = proto::Spawn { argv, env, cwd, cols: t.cols, rows: t.rows };
            let identity = t.identity.clone();
            if !restore_screen {
                let _ = std::fs::remove_file(self.snapshot_path(id));
            }
            // A retry after a failed spawn keeps the screen the first try built.
            let mut screen = st.screens.remove(&id).filter(|_| restore_screen).unwrap_or_else(|| {
                let mut screen = ghostty_vt::Terminal::new(spawn.cols, spawn.rows, self.history_bytes());
                if restore_screen && let Some(old) = self.take_saved_screen(id) {
                    screen.write(&old.replay());
                    screen.write(if resuming { RESUMING } else { RESTORED });
                    // ConPTY paints a new console from the top left: move what was there into history.
                    if cfg!(windows) {
                        screen.write(&b"\n".repeat(spawn.rows as usize));
                        screen.write(b"\x1b[H");
                    }
                }
                screen
            });
            screen.set_xtversion(&identity);
            screen.take_pwd_reported();
            st.reg.terminals.get_mut(&id).expect("pending").stale_report = true;
            st.task_marks.remove(&id);
            st.screens.insert(id, screen);
            // Claim and queue the snapshot before sending: a slow holder never gets a second spawn.
            // If a crash leaves the spawn unrecorded, the next start kills it.
            self.save(&st);
            if let Some(link) = st.link(id) {
                link.send(&proto::json_frame(proto::SPAWN, id, &spawn));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::terminals::{NewTerminal, Registry};

    #[test]
    fn retries_back_off_forever_and_reset_only_after_a_stable_program() {
        let mut reg = Registry::default();
        let id = reg.create(NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0).unwrap();
        let t = reg.terminals.get_mut(&id).unwrap();
        for delay in [1500, 3000, 6000, 12_000, 30_000, 60_000, 60_000] {
            t.schedule_restart(100_000);
            assert_eq!(t.restart_delay_ms, delay);
            assert_eq!(t.restart_after_ms, 100_000 + delay);
        }
        t.program_started_ms = Some(90_001);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 60_000, "a short-lived program does not reset retries");
        t.program_started_ms = Some(90_000);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 1500);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 3000);
        assert!(t.is_live());
    }

    #[test]
    fn a_resume_not_started_in_time_counts_as_gone_until_it_does_start() {
        for (file, contents) in [("resume.json", ""), ("resume.claim", r#"{"argv":[]}"#)] {
            let dir = crate::test_tmp().join(format!("hc-resume-{}", crate::platform::random_hex()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(file), contents).unwrap();
            let mut reg = Registry::default();
            let id = reg.create(NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0).unwrap();
            let t = reg.terminals.get_mut(&id).unwrap();
            t.start_next_program(true);
            t.program_started_ms = Some(0);
            t.resume = Some(crate::resume::tests::starting("resume.json"));
            for (now, kind) in [(59_999, "unavailable"), (60_000, "dropped")] {
                assert_eq!(t.check_agent(&dir, now, 0).unwrap_err().kind, kind, "{file} after {now} ms");
                assert!(t.check_agent(&dir, now, 1).is_ok(), "the next agent in its shell");
                assert!(!t.settle_resume(&dir, now), "it may still start");
            }
            crate::resume::tests::taken(&dir, "resume.json", 70_000, false);
            assert!(t.check_agent(&dir, 70_000, 0).is_ok(), "a slow shell started it");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn a_second_recovery_brings_back_the_first_agent_only_if_its_resume_ran_that_agent() {
        let launch = format!("resume-1-{}.json", crate::platform::random_hex());
        for (started, own, settled) in
            [(true, true, false), (true, false, false), (false, false, false), (true, true, true), (true, false, true)]
        {
            let (core, dir) = crate::runtime::tests::test_core();
            let state = core.paths.state.clone();
            let mut st = core.lock();
            let new = NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() };
            let id = st.reg.create(new, 0).unwrap();
            let t = st.reg.terminals.get_mut(&id).unwrap();
            t.start_next_program(true);
            if settled {
                (t.agent_since, t.resuming_since) = (0, None);
            }
            t.resume = Some(crate::resume::tests::reported(&launch, !own));
            match started {
                true => crate::resume::tests::taken(&state, &launch, 0, false),
                false => std::fs::write(state.join(&launch), "").unwrap(),
            }
            core.record_finish(&mut st, id, crate::holder_proto::Exit { code: None, signal: None }, "holder_lost");
            let left = [launch.clone(), launch.replace(".json", ".claim")].map(|name| state.join(name).exists());
            assert_eq!(left, [false, false], "its launch is removed");
            let t = st.reg.terminals.get_mut(&id).unwrap();
            let until_recovery = match (own, settled) {
                (true, true) => None,
                (true, false) => Some("unavailable"),
                (false, _) => Some("dropped"),
            };
            let refused = t.check_agent(&state, 0, 0).err().map(|e| e.kind);
            assert_eq!(refused.as_deref(), until_recovery, "started {started}, settled {settled}");
            t.start_next_program(true);
            t.resume = Some(crate::resume::tests::starting(&launch));
            crate::resume::tests::taken(&state, &launch, 0, false);
            assert_eq!(t.check_agent(&state, 0, 0).is_ok(), own, "started {started}, settled {settled}");
            assert!(t.check_agent(&state, 0, 1).is_ok(), "the one that ran last is back");
            drop(st);
            drop(core);
            crate::runtime::tests::remove_root(&dir);
        }
    }
}
