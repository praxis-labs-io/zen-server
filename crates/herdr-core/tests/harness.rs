//! The test harness itself: a run ends what a killed run left behind.

#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;
use std::io::BufRead;
use std::process::{Command, Stdio};

/// Run by the test below as its own test binary: holds a session with a terminal until killed.
#[test]
fn holds_a_session_until_killed() {
    if std::env::var_os("HC_TEST_HOLD_SESSION").is_none() {
        return;
    }
    let s = Session::new();
    run(&s, &["sh", "-c", "cat"]);
    println!("held core {}", s.json(&["server", "status"])["pid"]);
    loop {
        std::thread::park();
    }
}

#[test]
fn a_run_ends_what_a_killed_run_left() {
    let mut killed = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "holds_a_session_until_killed", "--nocapture"])
        .env("HC_TEST_HOLD_SESSION", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufReader::new(killed.stdout.take().unwrap()).lines().map_while(Result::ok);
    let core: Option<i32> = lines.find_map(|l| l.strip_prefix("held core ")?.parse().ok());
    let folder = test_tmp().join(format!("hc-test-{}-0", killed.id()));
    let mentions = format!("{}/", folder.display());
    let left = procs_with(&mentions);
    killed.kill().unwrap();
    killed.wait().unwrap();
    let core = core.expect("the killed run never started its session");
    assert!(left.contains(&core), "the killed run's core {core} not found among {left:?}");
    assert!(left.iter().all(|&pid| pid_alive(pid.into())), "the kill itself ended the session");

    sweep_killed_runs();
    wait_until("the killed run's processes end", || procs_with(&mentions).is_empty());
    assert!(!folder.exists(), "the killed run's folder is still there");
}
