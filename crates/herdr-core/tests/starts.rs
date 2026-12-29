#![cfg(unix)]
//! Every way in at once while no core listens: one launch, whoever wins.

mod common;

use common::*;
use serde_json::json;
use std::fs::File;
use std::process::{Child, Stdio};

const CALLERS: usize = 8;

fn state_file(s: &Session, name: &str) -> File {
    let state = s.root.join("state/herdr-core/test");
    std::fs::create_dir_all(&state).unwrap();
    File::options().create(true).truncate(false).write(true).open(state.join(name)).unwrap()
}

fn lock(s: &Session, name: &str) -> File {
    let file = state_file(s, name);
    wait_until(name, || herdr_core::platform::try_lock(&file));
    file
}

/// The app's `connect`, plain commands and explicit starts, each with its own HC_TEST_CALLER.
fn start_together(s: &Session) -> Vec<Child> {
    let entries: [&[&str]; 4] = [&["connect"], &["--json", "ls"], &["server", "start"], &["server", "status"]];
    (0..CALLERS)
        .map(|caller| {
            let args = entries[caller % entries.len()];
            let mut child = s
                .cmd()
                .args(args)
                .env("HC_TEST_CALLER", format!("caller-{caller}"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {}});
            if args == ["connect"] {
                std::io::Write::write_all(child.stdin.as_mut().unwrap(), format!("{hello}\n").as_bytes()).unwrap();
            }
            drop(child.stdin.take());
            child
        })
        .collect()
}

fn all_answered(callers: Vec<Child>) {
    for caller in callers {
        let out = caller.wait_with_output().unwrap();
        assert!(out.status.success() && !out.stdout.is_empty(), "{out:?}");
    }
}

fn crash(s: &Session) {
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    unsafe { libc::kill(core as i32, libc::SIGKILL) };
    wait_until("the crash", || !s.connect_ok());
}

fn launches(s: &Session) -> (usize, usize) {
    let log = s.log("core.log");
    (log.matches("core: serving session").count(), log.matches("core: not needed").count())
}

fn core_env(s: &Session, name: &str) -> String {
    String::from_utf8(s.hc(&["exec", &format!("printf %s \"${name}\"")]).stdout).unwrap()
}

#[test]
fn concurrent_app_and_cli_starts_launch_one_core_with_one_callers_environment() {
    let s = Session::new();
    all_answered(start_together(&s));
    assert_eq!(launches(&s), (1, 0), "{}", s.log("core.log"));
    let winner = core_env(&s, "HC_TEST_CALLER");
    assert!((0..CALLERS).any(|caller| winner == format!("caller-{caller}")), "{winner:?}");
}

#[test]
fn a_holder_and_its_clients_replace_a_crashed_core_once() {
    let mut s = Session::new();
    s.env.push(("HC_HOLDER_GRACE_MS".into(), "100".into()));
    let t = run(&s, &["sleep", "100"]);
    let program = get(&s, &t)["pid"].clone();
    for crashes in 1..=3 {
        crash(&s);
        all_answered(start_together(&s));
        assert_eq!(launches(&s), (1 + crashes, 0), "{}", s.log("core.log"));
        assert_eq!(get(&s, &t)["pid"], program);
    }
}

#[test]
fn a_holder_leaves_a_core_that_is_starting_or_stopping_to_the_others() {
    for (held, why) in
        [("start.lock", "another process is launching one"), ("core.lock", "one still runs or is stopping")]
    {
        let mut s = Session::new();
        s.env.push(("HC_HOLDER_GRACE_MS".into(), "100".into()));
        run(&s, &["sleep", "100"]);
        let claim = (held == "start.lock").then(|| lock(&s, held));
        crash(&s);
        let claim = claim.unwrap_or_else(|| lock(&s, held));
        wait_until("the holder's first try", || s.log("holder.log").contains("holder: no core for"));
        let tried = s.log("holder.log");
        assert!(tried.contains(why), "{held}: {tried}");
        assert_eq!(launches(&s), (1, 0), "{held}: {}", s.log("core.log"));
        drop(claim);
        wait_until("the holder's own start", || s.connect_ok());
        assert_eq!(launches(&s), (2, 0), "{held}: {}", s.log("core.log"));
    }
}

#[test]
fn a_holder_replaces_a_crashed_core_whose_state_folder_is_gone() {
    let mut s = Session::new();
    s.env.push(("HC_HOLDER_GRACE_MS".into(), "100".into()));
    let t = run(&s, &["sleep", "100"]);
    let program = get(&s, &t)["pid"].as_i64().unwrap();
    crash(&s);
    std::fs::remove_dir_all(s.root.join("state")).unwrap();
    wait_until("the holder's start", || s.connect_ok());
    unsafe { libc::kill(program as i32, libc::SIGKILL) };
}

#[test]
fn a_core_that_ends_while_starting_frees_the_next_start() {
    let s = Session::new();
    let identity = s.root.join("state/herdr-core/test/core.json");
    drop(state_file(&s, "core.json"));
    std::fs::write(&identity, "broken").unwrap();
    for _ in 0..2 {
        let out = s.hc(&["server", "start"]);
        assert!(String::from_utf8_lossy(&out.stderr).contains("core ended before it answered"), "{out:?}");
    }
    std::fs::remove_file(&identity).unwrap();
    all_answered(start_together(&s));
    assert_eq!(launches(&s), (1, 0), "{}", s.log("core.log"));
}

#[test]
fn concurrent_starts_after_a_planned_restart_keep_the_cores_environment() {
    let mut s = Session::new();
    s.env.push(("HC_TEST_CALLER".into(), "original".into()));
    s.json(&["server", "start"]);
    let mut old = s.connect();
    assert!(old.call(1, "server.restart", json!({})).get("error").is_none());
    std::io::Read::read_to_end(&mut old.reader, &mut Vec::new()).unwrap();
    all_answered(start_together(&s));
    assert_eq!(launches(&s), (2, 0), "{}", s.log("core.log"));
    assert_eq!(core_env(&s, "HC_TEST_CALLER"), "original");
}

#[test]
fn a_caller_waiting_on_a_start_learns_that_the_core_listens_elsewhere() {
    let s = Session::new();
    let _claim = lock(&s, "start.lock");
    let elsewhere = s.root.join("run/elsewhere.sock");
    let caller = s.cmd().env("HC_SOCKET", &elsewhere).arg("ls").stderr(Stdio::piped()).spawn().unwrap();
    let mut core = s.cmd().env("SSH_CONNECTION", "test-direct").arg("serve").stderr(Stdio::null()).spawn().unwrap();
    let out = caller.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("the core listens at"), "{out:?}");
    s.json(&["server", "stop"]);
    assert!(core.wait().unwrap().success());
}
