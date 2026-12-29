// Modified by Praxis Labs.
//! `terminal.run`: start a program or template, hand it a first task, and with `wait` see it through like a shell.

use super::*;

pub(super) async fn terminal_run(core: Ctx<'_>, mut p: RunParams) -> Result<RunResult, RpcError> {
    // A template is found only by template lookup, never by terminal name.
    let template = match p.argv.first() {
        Some(name) => crate::templates::load(&core.paths, name)?,
        None => None,
    };
    if p.task.as_deref().is_some_and(|task| task.trim().is_empty()) {
        return Err(RpcError::invalid_params("task is blank"));
    }
    let task = match (p.task.take(), template.is_some() && p.argv.len() > 1) {
        (Some(_), true) => return Err(RpcError::invalid_params("give a template's task in argv or task, not both")),
        (task, true) => task.or_else(|| Some(p.argv[1..].join(" "))),
        (task, false) => task,
    };
    let first = match &template {
        Some(t) => Some(crate::templates::first_message(t, task.as_deref().unwrap_or(""))),
        None => task,
    };
    match (&template, p.line.take(), p.argv.is_empty()) {
        // A shell line (VAR=value prefixes, quotes, ~); sh replaces itself with a single command.
        (Some(t), None, _) => p.argv = vec!["sh".into(), "-c".into(), t.command.clone()],
        // The shell is this machine's: the caller may be on another kind.
        (None, Some(line), true) => p.argv = crate::platform::shell_line(&line),
        (None, None, true) => p.argv = crate::config::load(&core.paths.config)?.shell()?,
        (None, None, false) => {}
        _ => return Err(RpcError::invalid_params("give argv or line, not both")),
    }
    let quiet_ready = template.as_ref().is_some_and(|t| t.ready_when_quiet);
    let (caller, caller_name) = (p.caller.clone(), p.caller_name.clone());
    if p.output.is_some() && !p.wait {
        return Err(RpcError::invalid_params("output needs wait"));
    }
    let output_text = p.output.clone();
    let timeout = if p.wait { Some(wait_timeout(core, p.timeout)?) } else { None }; // checked before it starts
    if p.wait {
        // A pager in a real terminal waits for a person: a waited run would hang on it.
        for pager in ["PAGER", "GIT_PAGER", "GH_PAGER"] {
            p.env.insert(pager.into(), "cat".into());
        }
    }
    let started = start(core, p, template).await?;
    let id = started.id();
    let first_message = match first.filter(|text| !text.is_empty()) {
        Some(text) => {
            let guard = watching(core, caller.clone(), id);
            let first = core.first_task(id, quiet_ready, &text, caller.as_deref(), caller_name.as_deref()).await;
            drop(guard);
            let ended = core.lock().reg.terminals.get(&id).is_some_and(|t| t.rm && !t.is_live());
            if ended && timeout.is_none() {
                has_seen(core, caller.as_deref(), id);
            }
            Some(first)
        }
        None => None,
    };
    let (wait, output) = match timeout {
        None => (None, None),
        Some(timeout) => {
            // A first task: wait for the turn it started, not the idle before it. Output ends a wait on its own.
            let after_turn = first_message.as_ref().and_then(|f| f.turn).filter(|_| output_text.is_none());
            let first_task = output_text.is_none() && first_message.as_ref().is_some_and(|f| f.kept);
            let spec =
                WaitSpec { output: output_text, timeout, after_turn, first_task, from_start: true, any_message: false };
            let r = watch(core, caller.clone(), id, spec).await;
            let full_screen = core.lock().screens.get(&id).is_some_and(|s| s.alt_screen());
            let read = ReadParams {
                terminal: crate::terminals::address(id),
                caller: None,
                lines: if full_screen { 0 } else { FINISHED_LINES },
                since: None,
            };
            let text = tail(terminal_read(core, read).await.map(|r| r.text).unwrap_or_default(), id);
            has_seen(core, caller.as_deref(), id);
            (Some(r), Some(text))
        }
    };
    core.flush_saved().await?;
    let terminal = Public::new(&core.lock(), started);
    Ok(RunResult { terminal, first_message, wait, output })
}

/// Output a run hands back: at most `RUN_OUTPUT` bytes, whole lines from the
/// end (errors are at the end), saying where the rest is.
pub(crate) fn tail(text: String, id: u32) -> String {
    const RUN_OUTPUT: usize = 50_000;
    if text.len() <= RUN_OUTPUT {
        return text;
    }
    let mut from = text.len() - RUN_OUTPUT;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let from = text[from..].find('\n').map_or(from, |at| from + at + 1);
    format!(
        "{}\n{}",
        crate::hints::Hint::OutputCut(&crate::terminals::address(id), FINISHED_LINES).say(),
        &text[from..]
    )
}

/// A stopping core starts nothing: whatever it started now would outlive the stop.
pub(crate) fn not_stopping(st: &crate::runtime::State) -> Result<(), RpcError> {
    match st.stopping {
        true => Err(RpcError::new("unavailable", "the core is stopping", "run it again once it has stopped")),
        false => Ok(()),
    }
}

pub(super) async fn start(
    core: &Arc<Core>,
    p: RunParams,
    template: Option<crate::templates::Template>,
) -> Result<Terminal, RpcError> {
    if p.restart_shell.as_ref().is_some_and(|argv| argv.first().is_none_or(|exe| exe.is_empty())) {
        return Err(RpcError::invalid_params("restart_shell: give an executable and optional arguments"));
    }
    not_stopping(&core.lock())?;
    core.ensure_holder().await.map_err(|e| {
        RpcError::new("unavailable", format!("no holder: {e}"), crate::hints::Hint::RestartServer.say())
    })?;
    let settings = crate::config::load(&core.paths.config)?;
    let (cols, rows) = match p.size {
        Some(size) if size.cols > 0 && size.rows > 0 => (size.cols, size.rows),
        Some(_) => return Err(RpcError::invalid_params("size.cols and size.rows must be at least 1")),
        None => settings.headless()?,
    };
    // A caller on another machine has no folder here: home, then.
    let from_afar = p.caller.as_deref().is_some_and(|c| c.contains('/'));
    let cwd = crate::exec::folder(p.cwd.as_deref(), from_afar);
    let env = child_env(
        crate::platform::program_env().await,
        p.env.clone(),
        crate::host_app::exe().as_deref().and_then(crate::host_app::terminal_bin).as_deref(),
    );
    let identity = terminal_identity(&env);
    // Set once, at start: an explicit parent, else the calling terminal.
    let parent = match (&p.parent, &p.caller) {
        (Some(parent), _) => Some(crate::terminals::address(resolve(core, parent)?)),
        // Started from a terminal on the machine that dialed in: `desktop/t3`.
        (None, Some(caller)) if !p.no_parent && from_afar => {
            caller.split_once('/').and_then(|(_, t)| crate::terminals::parse_id(t)).map(|_| caller.clone())
        }
        (None, Some(caller)) if !p.no_parent => crate::terminals::parse_id(caller)
            .filter(|id| core.lock().reg.terminals.contains_key(id))
            .map(crate::terminals::address),
        _ => None,
    };
    let (id, rx) = {
        let mut st = core.lock();
        not_stopping(&st)?;
        let instance = st
            .current()
            .ok_or_else(|| {
                RpcError::new(
                    "unavailable",
                    "no holder: the holder disconnected before the terminal could start",
                    crate::hints::Hint::RetryThenRestart.say(),
                )
            })?
            .instance
            .clone();
        let origin = parent.as_ref().and_then(|parent| match crate::terminals::parse_id(parent) {
            Some(id) => st.reg.terminals.get(&id)?.origin.clone(),
            None => Some(crate::remote::Origin { parent: parent.clone(), program: p.caller_program? }),
        });
        let new = NewTerminal {
            template,
            die_with_parent: parent.is_some() && !p.outlive_parent,
            parent,
            origin,
            notify: !p.no_notify,
            rm: p.rm,
            keep: p.keep,
            name: p.name,
            labels: labels(&p.labels),
            argv: p.argv.clone(),
            cwd: cwd.clone(),
            cols,
            rows,
            identity: identity.clone(),
        };
        let id = st.reg.create(new, now_ms())?;
        let mut screen = ghostty_vt::Terminal::new(cols, rows, settings.history_bytes());
        screen.set_xtversion(&identity);
        if let Some(display) = &p.display {
            display.apply(&mut screen);
        }
        st.screens.insert(id, screen);
        let resume = crate::resume::Resume::new(&core.paths.state);
        let (env, scope) = terminal_env(core, id, &cwd, env, resume.as_ref());
        let terminal = st.reg.terminals.get_mut(&id).expect("just created");
        terminal.scope = Some(scope);
        terminal.resume = resume;
        terminal.restart_env = p.env;
        terminal.restart_shell = p.restart_shell;
        terminal.holder = Some(instance);
        let (tx, rx) = tokio::sync::oneshot::channel();
        st.pending.insert(id, tx);
        let spawn = proto::Spawn { argv: p.argv, env, cwd, cols, rows };
        // Queue the snapshot before spawning; the next start kills any unrecorded spawn.
        core.save(&st);
        st.link(id).expect("assigned holder").send(&proto::json_frame(proto::SPAWN, id, &spawn));
        (id, rx)
    };
    let spawn_ms = std::env::var("HC_SPAWN_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
    let spawned = tokio::time::timeout(Duration::from_millis(spawn_ms), rx).await;
    let mut st = core.lock();
    match spawned {
        // As it was when it started: with --rm it may already be gone.
        Ok(Ok(Ok(started))) => Ok(started),
        other => {
            st.pending.remove(&id);
            let keep = st.reg.terminals.get(&id).is_some_and(|t| {
                t.keep && t.is_live() && (t.reason.is_some() || t.pid.is_some() || !matches!(&other, Ok(Ok(Err(_)))))
            });
            if keep {
                let t = st.reg.terminals.get_mut(&id).expect("kept live record");
                if t.pid.is_none() && t.reason.is_none() {
                    t.reason = Some("spawn_pending".into());
                    core.save(&st);
                }
            } else {
                st.screens.remove(&id);
                core.remove(&mut st, id);
            }
            let error = match other {
                Ok(Ok(Err(e))) => e,
                _ => "the holder did not answer".into(),
            };
            Err(RpcError::new("spawn_failed", error, "check the program name and cwd"))
        }
    }
}

/// Per-program runtime fields, shared by initial runs and replacement shells.
pub(crate) fn terminal_env(
    core: &Core,
    id: u32,
    cwd: &str,
    mut env: BTreeMap<String, String>,
    resume: Option<&crate::resume::Resume>,
) -> (BTreeMap<String, String>, String) {
    env.insert("HC_TERMINAL_ID".into(), crate::terminals::address(id));
    env.insert("HC_TERMINAL_SOCKET".into(), core.paths.socket.display().to_string());
    let scope = crate::sweep::token();
    env.insert(crate::sweep::VAR.into(), scope.clone());
    // Preserve the requested spelling, including symlinks.
    env.insert("PWD".into(), cwd.into());
    if let Some(resume) = resume {
        env.insert(crate::resume::TOKEN.into(), resume.token().into());
    }
    (env, scope)
}

pub(crate) fn terminal_identity(env: &BTreeMap<String, String>) -> String {
    format!(
        "{} {}",
        env.get("TERM_PROGRAM").map_or("", String::as_str),
        env.get("TERM_PROGRAM_VERSION").map_or("", String::as_str)
    )
    .trim()
    .to_string()
}

/// The core's environment with its own terminal identity and explicit client overrides.
/// `bin` goes on the end of a non-empty PATH that lacks it, unless `extra` sets PATH.
pub(crate) fn child_env(
    base: BTreeMap<String, String>,
    extra: BTreeMap<String, String>,
    bin: Option<&std::path::Path>,
) -> BTreeMap<String, String> {
    let is_path = |key: &str| crate::platform::environment_key_eq(key.as_ref(), "PATH");
    let sets_path = extra.keys().any(|key| is_path(key));
    let identity_key =
        |key: &str| IDENTITY_VARS.iter().copied().find(|name| crate::platform::environment_key_eq(key.as_ref(), name));
    let mut env: BTreeMap<String, String> = base
        .into_iter()
        .filter(|(k, _)| {
            identity_key(k).is_none()
                && !["HC_TERMINAL_ID", crate::sweep::VAR, crate::sweep::RUNTIME].contains(&k.as_str())
        })
        .collect();
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    env.insert("TERM_PROGRAM".into(), "ghostty".into());
    crate::platform::apply_terminal_terminfo(&mut env);
    let extra = extra.into_iter().map(|(key, value)| (identity_key(&key).map_or(key, str::to_owned), value)).collect();
    crate::platform::merge_env(&mut env, extra);
    let path = env.iter_mut().find(|(key, path)| is_path(key) && !path.is_empty()).map(|(_, path)| path);
    if let (Some(bin), Some(path), false) = (bin, path, sets_path) {
        let mut dirs: Vec<_> = std::env::split_paths(path.as_str()).collect();
        if !dirs.iter().any(|dir| dir == bin) {
            dirs.push(bin.into());
        }
        if let Some(joined) = std::env::join_paths(dirs).ok().and_then(|p| p.into_string().ok()) {
            *path = joined;
        }
    }
    env.retain(|key, _| !crate::platform::resume_env(key.as_ref()));
    if let Ok(session) = std::env::var("HC_SESSION") {
        env.insert("HC_SESSION".into(), session);
    }
    if let Some(lang) = crate::locale::for_programs(&env) {
        env.insert("LANG".into(), lang); // a core started from Finder has none
    }
    if env.get("TERM_PROGRAM").is_some_and(|p| p == "herdr") {
        env.insert("TERM_PROGRAM".into(), "ghostty".into());
        env.remove("TERM_PROGRAM_VERSION"); // the version belonged to whatever we replaced
    }
    if env.get("TERM_PROGRAM").is_some_and(|p| p == "ghostty") {
        env.entry("TERM_PROGRAM_VERSION".into()).or_insert_with(|| ghostty_vt::VERSION.into());
    }
    env
}

#[cfg(test)]
mod tests {
    #[test]
    fn child_env_replaces_herdr_and_preserves_an_explicit_empty_ghostty_version() {
        let (program, version) = if cfg!(windows) {
            ("term_program", "term_program_version")
        } else {
            ("TERM_PROGRAM", "TERM_PROGRAM_VERSION")
        };
        for (name, requested, expected) in [("herdr", "0.9.3", ghostty_vt::VERSION), ("ghostty", "", "")] {
            let overrides = [(program.into(), name.into()), (version.into(), requested.into())].into();
            let env = super::child_env(Default::default(), overrides, None);
            assert_eq!(env["TERM_PROGRAM"], "ghostty");
            assert_eq!(env["TERM_PROGRAM_VERSION"], expected);
        }
    }

    #[test]
    fn client_environment_cannot_override_the_resume_token() {
        let mut overrides = std::collections::BTreeMap::from([(crate::resume::TOKEN.into(), "client".into())]);
        if cfg!(windows) {
            overrides.insert("osc7577_token".into(), "client".into());
        }
        let env = super::child_env(Default::default(), overrides, None);
        assert!(!env.keys().any(|key| key.eq_ignore_ascii_case(crate::resume::TOKEN)));
    }

    #[test]
    fn the_host_apps_executable_folder_ends_path_unless_the_run_sets_path() {
        let bin = std::path::Path::new("/Apps/Host.app/Contents/MacOS");
        let joined = |dirs: &[&str]| std::env::join_paths(dirs).unwrap().into_string().unwrap();
        let base = std::collections::BTreeMap::from([("PATH".into(), joined(&["/usr/bin", "/bin"]))]);
        let env = super::child_env(base.clone(), Default::default(), Some(bin));
        assert_eq!(env["PATH"], joined(&["/usr/bin", "/bin", "/Apps/Host.app/Contents/MacOS"]));
        let again = super::child_env(env.clone(), Default::default(), Some(bin));
        assert_eq!(again["PATH"], env["PATH"], "never twice");
        let cwd_first = std::collections::BTreeMap::from([("PATH".into(), joined(&["", "/bin"]))]);
        let env = super::child_env(cwd_first, Default::default(), Some(bin));
        assert_eq!(env["PATH"], joined(&["", "/bin", "/Apps/Host.app/Contents/MacOS"]), "an empty entry stays");
        let empty = std::collections::BTreeMap::from([("PATH".into(), String::new())]);
        assert_eq!(super::child_env(empty, Default::default(), Some(bin))["PATH"], "", "never the only entry");
        assert!(!super::child_env(Default::default(), Default::default(), Some(bin)).contains_key("PATH"));
        let set = std::collections::BTreeMap::from([("PATH".into(), "/mine".into())]);
        assert_eq!(super::child_env(base.clone(), set, Some(bin))["PATH"], "/mine");
        assert_eq!(super::child_env(base, Default::default(), None)["PATH"], joined(&["/usr/bin", "/bin"]));
    }

    #[test]
    fn a_long_output_keeps_whole_lines_from_its_end_even_mid_character() {
        let text = "é".repeat(30_000) + "\nlast line";
        let cut = super::tail(text, 7);
        assert!(cut.contains("] earlier output cut: ") && cut.ends_with("\nlast line"), "{cut}");
        assert_eq!(super::tail("short".into(), 7), "short");
    }
}
