//! `hc run` works like a bash tool: it waits until the program is not
//! working (it exits, or says it is idle, done, blocked or error) and hands
//! back the output, the exit code as its own. A timeout leaves it running.

#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;

fn hc(s: &Session, args: &[&str]) -> (i32, String) {
    let out = s.hc(args);
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn initial_size_is_optional_and_applies_before_the_program_starts() {
    use serde_json::{Value, json};
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    for (id, size, expected) in [(1, Value::Null, "120 200"), (2, json!({"cols": 73, "rows": 19}), "19 73")] {
        let mut params = json!({"argv": ["sh", "-c", "stty size"], "wait": true});
        if !size.is_null() {
            params["size"] = size;
        }
        let reply = conn.call(id, "terminal.run", params);
        assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), expected, "{reply}");
    }
    for size in [json!({"cols": 0, "rows": 19}), json!({"cols": 73, "rows": 0}), json!({"cols": 73})] {
        let reply = conn.call(3, "terminal.run", json!({"argv": ["sh", "-c", "stty size"], "size": size}));
        assert_eq!(reply["error"]["data"]["kind"], "invalid_params", "{reply}");
    }
}

#[test]
fn a_run_waiting_on_output_sees_what_it_printed_before_the_wait_began() {
    use serde_json::json;
    let mut s = Session::new();
    s.env.push(("HC_STARTED_MS".into(), "300".into()));
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    let program = "printf 'ready on 4000\\n'; printf '\\033]7501;state=idle\\033\\\\'; read -r l; sleep 100";
    let params = json!({"argv": ["sh", "-c", program], "task": "go", "wait": true, "output": "ready on", "timeout": 5});
    let reply = conn.call(1, "terminal.run", params);
    assert_eq!(reply["result"]["wait"]["reason"], "output", "{reply}");
    let reply = conn.call(2, "terminal.run", json!({"argv": ["true"], "output": "ready on"}));
    assert_eq!(reply["error"]["data"]["kind"], "invalid_params", "{reply}");
    let (code, out) = hc(&s, &["run", "--output", "listening", "--", "sh", "-c", "echo listening; sleep 100"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("printed it and is still running"), "{out}");
}

#[test]
fn a_wait_from_start_sees_a_ready_line_a_carriage_return_wrote_over() {
    use serde_json::json;
    let s = Session::new();
    let t = s.json(&["run", "--bg", "sh", "-c", "printf 'READY\\rxxxxx\\n'; sleep 100"])["address"]
        .as_str()
        .unwrap()
        .to_string();
    wait_until("printed", || text(&s, &t).contains("xxxxx"));
    let params = json!({"terminal": t, "output": "READY", "from_start": true, "timeout": 2});
    let reply = s.connect().call(1, "terminal.wait", params);
    assert_eq!(reply["result"]["reason"], "output", "{reply}");
}

#[test]
fn a_run_with_a_task_waiting_on_output_sees_it_after_the_task_turn_ended() {
    use serde_json::json;
    let mut s = Session::new();
    s.env.push(("HC_STARTED_MS".into(), "300".into()));
    s.json(&["server", "start"]);
    let r = |state: &str| format!("printf '\\033]7501;state={state}\\033\\\\'");
    let program = format!("{}; read -r l; {}; echo ready on 4000; {}; sleep 100", r("idle"), r("working"), r("done"));
    let params = json!({"argv": ["sh", "-c", program], "task": "go", "wait": true, "output": "ready on", "timeout": 5});
    let reply = s.connect().call(1, "terminal.run", params);
    assert_eq!(reply["result"]["wait"]["reason"], "output", "{reply}");
}

#[test]
fn a_wait_from_start_sees_a_ready_line_printed_while_its_core_was_down() {
    use serde_json::json;
    let s = Session::new();
    let go = s.root.join("go");
    let program = format!("while [ ! -e {} ]; do sleep 0.02; done; printf 'READY\\rxxxxx\\n'; sleep 100", go.display());
    let t = s.json(&["run", "--bg", "sh", "-c", &program])["address"].as_str().unwrap().to_string();
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    unsafe { libc::kill(core as i32, libc::SIGKILL) };
    std::fs::write(&go, "").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    wait_until("printed", || text(&s, &t).contains("xxxxx"));
    let params = json!({"terminal": t, "output": "READY", "from_start": true, "timeout": 2});
    let reply = s.connect().call(1, "terminal.wait", params);
    assert_eq!(reply["result"]["reason"], "output", "{reply}");
}

#[test]
fn initial_display_answers_the_programs_first_color_query() {
    use serde_json::json;
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    // Asks for the background at once, like a TUI at startup, before any viewer attaches.
    let probe = "stty raw -echo min 0 time 10; printf '\\033]11;?\\033\\\\'; r=$(dd bs=256 count=1 2>/dev/null); \
                 stty sane; printf '%s' \"$r\" | od -An -c | tr -d ' \\n'";
    let params = json!({"argv": ["sh", "-c", probe], "wait": true, "display": {"bg": "#fbfcfb"}});
    let reply = conn.call(1, "terminal.run", params);
    assert!(reply["result"]["output"].as_str().unwrap().contains("fbfb/fcfc/fbfb"), "{reply}");
}

#[test]
fn xtversion_matches_the_programs_terminal_identity() {
    use serde_json::json;
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    let probe = r#"
        stty raw -echo min 0 time 10
        printf '\033[>0q'
        reply=$(dd bs=256 count=1 2>/dev/null)
        stty sane
        expected=$(printf '\033P>|%s%s\033\\' "$TERM_PROGRAM" "${TERM_PROGRAM_VERSION:+ $TERM_PROGRAM_VERSION}")
        if [ "$reply" = "$expected" ]; then printf 'matched'; else printf 'unexpected XTVERSION reply'; fi
        printf ' version=%s\n' "$TERM_PROGRAM_VERSION"
    "#;
    for (id, env, version) in [
        (1, json!({}), ghostty_vt::VERSION),
        (2, json!({"TERM_PROGRAM": "client"}), ""),
        (3, json!({"TERM_PROGRAM_VERSION": "custom"}), "custom"),
    ] {
        let params = json!({"argv": ["sh", "-c", probe], "env": env, "wait": true});
        let reply = conn.call(id, "terminal.run", params);
        assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), format!("matched version={version}"), "{reply}");
    }
}

#[test]
fn callers_use_the_cores_terminal_identity() {
    let mut s = Session::new();
    s.env.extend(
        [("TERM", "dumb"), ("COLORTERM", ""), ("TERM_PROGRAM", "agent"), ("TERM_PROGRAM_VERSION", "1")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let probe =
        r#"sh -c 'printf "identity=%s:%s:%s:%s\n" "$TERM" "$COLORTERM" "$TERM_PROGRAM" "${TERM_PROGRAM_VERSION-}"'"#;
    let expected = format!("identity=xterm-256color:truecolor:ghostty:{}", ghostty_vt::VERSION);
    let (code, out) = hc(&s, &["run", probe]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.trim(), expected, "{out:?}");

    // The outer pane supplies a real PTY to the nested CLI.
    let command =
        format!("TERM=xterm-kitty COLORTERM=24bit TERM_PROGRAM=kitty TERM_PROGRAM_VERSION=0.40 {BIN} run {probe}");
    let (code, out) = hc(&s, &["run", "sh", "-c", &command]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.trim(), expected, "{out:?}");

    let reply = s.connect().call(
        1,
        "terminal.run",
        serde_json::json!({
            "argv": ["sh", "-c", "printf '%s:%s:%s:%s' \"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"$TERM_PROGRAM_VERSION\""],
            "env": {"TERM": "vt100", "COLORTERM": "24bit", "TERM_PROGRAM": "client", "TERM_PROGRAM_VERSION": "2"},
            "wait": true
        }),
    );
    assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), "vt100:24bit:client:2", "{reply}");
}

#[test]
fn a_quick_command_returns_its_output_and_exit_code_and_leaves_no_note() {
    let mut s = Session::new();
    s.env.push(("HC_QUIET_MS".into(), "0".into()));
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    let out = s.cmd().env("HC_TERMINAL_ID", &parent).args(["run", "sh", "-c", "echo hi; exit 3"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "the program's exit code");
    assert!(String::from_utf8_lossy(&out.stdout).contains("hi"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!text(&s, &parent).contains("<hc>"), "it saw the exit itself: no note\n{}", text(&s, &parent));

    let (code, out) = hc(&s, &["run", "echo a && echo b | tr b c"]);
    assert_eq!(code, 0);
    assert!(out.contains("a\nc"), "one quoted string is a shell line: {out:?}");
}

#[test]
fn pagers_never_hold_a_run_and_huge_output_keeps_its_tail() {
    let s = Session::new();
    let repo = s.root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let r = repo.display().to_string();
    let setup = format!(
        "cd {r} && git init -q && for i in $(seq 1 150); do git -c user.name=t -c user.email=t@t commit -q --allow-empty -m c$i; done"
    );
    assert!(std::process::Command::new("sh").args(["-c", &setup]).status().unwrap().success());
    // Longer than the 120-row screen: git would open less and wait.
    let (code, out) = hc(&s, &["run", "--timeout", "10", "--cwd", &r, "git", "log", "--oneline"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(" c1\n") || out.trim_end().ends_with(" c1"), "all of it, no pager");

    let (code, out) = hc(&s, &["run", "awk 'BEGIN{for(i=1;i<=1000;i++) printf \"%0180d\\n\", i}'"]);
    assert_eq!(code, 0);
    assert!(out.len() < 60_000, "capped: {} bytes", out.len());
    assert!(out.starts_with("[hc] earlier output cut: hc read t"), "{}", &out[..100]);
    assert!(out.trim_end().ends_with(&format!("{:0180}", 1000)), "the tail is kept");
}

#[test]
fn a_program_that_says_it_stopped_working_returns_and_a_slow_one_keeps_running() {
    let s = Session::new();
    let (code, out) = hc(
        &s,
        &["run", "sh", "-c", &script(&s, "r state=working; echo busy; sleep 0.4; echo ready; r state=idle; cat")],
    );
    assert_eq!(code, 0);
    assert!(out.contains("ready") && out.contains("idle"), "back once idle, not at working: {out:?}");

    let (code, out) = hc(&s, &["run", "--timeout", "0.5", "sh", "-c", "echo started; sleep 100"]);
    assert_eq!(code, 124, "timed out, like timeout(1)");
    assert!(out.contains("started") && out.contains("still running as t2"), "{out:?}");
    assert_eq!(get(&s, "t2")["state"], "live");

    let started = s.json(&["run", "--bg", "sleep", "100"]);
    assert_eq!((started["address"].as_str(), started["state"].as_str()), (Some("t3"), Some("live")), "--bg: at once");
    let full = s.json(&["run", "sh", "-c", "echo json"]);
    assert_eq!(
        (full["wait"]["exit_code"].as_i64(), full["output"].as_str().map(str::trim)),
        (Some(0), Some("json")),
        "{full}"
    );
}

#[test]
fn a_server_inside_its_host_app_puts_the_apps_executable_folder_on_its_terminals_path() {
    use serde_json::json;
    let mut s = Session::new();
    let app = s.root.join("Host.app");
    let exe = app.join("Contents/Library/LoginItems").join(herdr_core::brand::bundled_executable());
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::copy(BIN, &exe).unwrap();
    s.bin = exe;
    let bin = app.join("Contents/MacOS").canonicalize().unwrap().display().to_string();
    assert_eq!(s.json(&["server", "status"])["bin"], bin);
    let mut conn = s.connect();
    let mut path = |id, env| {
        let params = json!({"argv": ["sh", "-c", "printf '%s\\n' \"$PATH\""], "env": env, "wait": true});
        conn.call(id, "terminal.run", params)["result"]["output"].as_str().unwrap().trim().to_string()
    };
    let inherited = path(1, json!({}));
    assert!(inherited.ends_with(&format!(":{bin}")), "{inherited}");
    assert_eq!(path(2, json!({"PATH": "/usr/bin:/bin"})), "/usr/bin:/bin", "a run that sets PATH keeps it");
}

#[test]
fn a_server_outside_a_host_app_puts_its_own_folder_on_its_terminals_path_once_and_in_place() {
    use serde_json::json;
    let path_with = |path: &str| {
        let mut s = Session::new();
        let exe = s.root.join("own/bin/herdr-core");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::copy(BIN, &exe).unwrap();
        let own = exe.parent().unwrap().canonicalize().unwrap().display().to_string();
        s.bin = exe;
        s.env.push(("PATH".into(), path.replace("{own}", &own)));
        assert_eq!(s.json(&["server", "status"])["bin"], json!(null), "no host app, no bin fact");
        let params = json!({"argv": ["sh", "-c", "printf '%s\\n' \"$PATH\""], "wait": true});
        let out = s.connect().call(1, "terminal.run", params)["result"]["output"].as_str().unwrap().trim().to_string();
        out.replace(&own, "{own}")
    };
    assert_eq!(path_with("/usr/bin:/bin"), "/usr/bin:/bin:{own}", "a Linux pane finds the zen installed beside it");
    assert_eq!(path_with("/usr/bin:{own}:/bin"), "/usr/bin:{own}:/bin", "never twice, never reordered");
}

#[cfg(target_os = "linux")]
#[test]
fn linux_terminals_use_machine_terminfo_when_the_caller_omits_it() {
    use serde_json::json;
    let mut s = Session::new();
    s.env.push(("TERMINFO".into(), "/stale/terminfo".into()));
    s.env.push(("HC_SOCKET".into(), s.socket().display().to_string()));
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    let mut terminfo = |id, env| {
        let params = json!({"argv": ["sh", "-c", "printf '%s\\n' \"${TERMINFO-unset}\""], "env": env, "wait": true});
        let reply = conn.call(id, "terminal.run", params);
        reply["result"]["output"].as_str().unwrap().trim().to_string()
    };
    let absent = terminfo(1, json!({}));
    let compiled = s.root.join(".terminfo/x/xterm-ghostty");
    std::fs::create_dir_all(compiled.parent().unwrap()).unwrap();
    std::fs::write(compiled, []).unwrap();
    let present = terminfo(2, json!({}));
    assert_eq!(terminfo(3, json!({"TERMINFO": "/caller/terminfo"})), "/caller/terminfo");
    assert_eq!((absent.as_str(), present.as_str()), ("unset", s.root.join(".terminfo").to_str().unwrap()));
}
