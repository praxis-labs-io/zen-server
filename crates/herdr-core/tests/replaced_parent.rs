#![cfg(unix)]
//! A kept parent lost and replaced by a fresh shell: what its old children on another machine may still do.

mod common;

use common::framed::Viewer;
use common::*;
use serde_json::{Value, json};

fn session() -> (Session, Session) {
    with_rohan_env(&[("HC_QUIET_MS", "0"), ("HC_FOREGROUND_MS", "30"), ("SHELL", "/bin/sh")])
}

fn agent(s: &Session, on: Option<&str>, body: &str) -> String {
    let program = executable(s, &format!("#!/bin/sh\n{}\n", script(s, body)));
    let t = match on {
        None => run(s, &["--keep", &program]),
        Some(t) => {
            s.json(&["send", t, &program]);
            t.into()
        }
    };
    wait_until("the agent reports", || get(s, &t)["status"]["state"].is_string());
    t
}

fn child(s: &Session, parent: &str, body: &str) -> String {
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", parent)
        .args(["--json", "run", "--bg", "--on", "rohan", "sh", "-c", &script(s, body)])
        .output()
        .unwrap();
    let started: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    started["address"].as_str().unwrap().into()
}

fn local(address: &str) -> &str {
    address.strip_prefix("rohan/").unwrap()
}

fn as_child(rohan: &Session, address: &str, args: &[&str]) -> std::process::Command {
    let parent = get(rohan, local(address))["parent"].as_str().unwrap().to_string();
    let mut cmd = rohan.cmd();
    cmd.env("HC_TERMINAL_ID", local(address)).arg("--json");
    cmd.args(args.iter().map(|a| if *a == "PARENT" { parent.clone() } else { a.to_string() }));
    cmd
}

fn kind(out: &std::process::Output) -> String {
    let error: Value = serde_json::from_slice(&out.stderr)
        .unwrap_or_else(|_| panic!("it succeeded: {}", String::from_utf8_lossy(&out.stdout)));
    error["error"]["kind"].as_str().unwrap().into()
}

fn lose(s: &Session, t: &str) {
    let pid = get(s, t)["pid"].clone();
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    assert_eq!(unsafe { libc::kill(holder as i32, libc::SIGKILL) }, 0);
    wait_until("a fresh shell", || {
        let now = get(s, t)["pid"].clone();
        now.is_number() && now != pid
    });
}

/// The error reply comes on the same line after the note, so that core has read the note by then.
fn exit_told(rohan: &Session, s: &Session, address: &str) {
    wait_until("its exit was told", || {
        let state = std::fs::read(rohan.root.join("state/herdr-core/test/terminals.json")).unwrap();
        let state: Value = serde_json::from_slice(&state).unwrap();
        let id = herdr_core::terminals::parse_id(local(address)).unwrap().to_string();
        let t = &state["terminals"][id];
        t["state"] == "finished" && t["noted"] == t["news"]
    });
    let id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    rohan.err(&["--json", "get", &format!("{id}/t99")]);
}

#[test]
fn a_fresh_shell_and_its_next_agent_hear_nothing_from_the_last_ones_children_there() {
    let (rohan, s) = session();
    let t = agent(&s, None, "r state=idle; cat");
    let old = child(&s, &t, "r state=idle; w old; exit 3");
    assert!(as_child(&rohan, &old, &["send", "PARENT", "before"]).output().unwrap().status.success());
    wait_until("a message before the loss", || text(&s, &t).contains("before"));

    lose(&s, &t);
    for call in [&["send", "PARENT", "to-the-shell"][..], &["read", "PARENT"], &["get", "PARENT"], &["wait", "PARENT"]]
    {
        assert_eq!(kind(&as_child(&rohan, &old, call).output().unwrap()), "denied", "{call:?}");
    }

    agent(&s, Some(&t), "r state=idle; echo second-agent; cat");
    let new = child(&s, &t, "r state=idle; w new; exit 4");
    assert!(as_child(&rohan, &new, &["send", "PARENT", "from-new"]).output().unwrap().status.success());
    wait_until("the new child's message", || text(&s, &t).contains("from-new"));
    let refused = as_child(&rohan, &old, &["send", "PARENT", "from-old"]).output().unwrap();
    assert_eq!(kind(&refused), "denied", "the new agent's work there does not let the old child back in");

    touch(&s, "old");
    exit_told(&rohan, &s, &old);
    touch(&s, "new");
    wait_until("the new child's exit note", || text(&s, &t).contains(&format!("{new} exited (exit 4)")));
    let shown = text(&s, &t);
    for stale in ["to-the-shell", "from-old", "exit 3"] {
        assert!(!shown.contains(stale), "{stale}: {shown}");
    }
}

#[test]
fn a_named_parent_is_as_closed_to_its_last_programs_children_as_its_address() {
    let (rohan, s) = session();
    let program = executable(&s, &format!("#!/bin/sh\n{}\n", script(&s, "r state=idle; cat")));
    let t = run(&s, &["--keep", "--name", "lead", &program]);
    let old = child(&s, &t, "sleep 100");
    lose(&s, &t);
    child(&s, &t, "sleep 100");
    let parent = get(&rohan, local(&old))["parent"].as_str().unwrap().replace(&format!("/{t}"), "/lead");
    assert_eq!(kind(&as_child(&rohan, &old, &["send", &parent, "x"]).output().unwrap()), "denied");
}

#[test]
fn a_grandchild_there_reaches_only_the_program_its_line_started_from() {
    let (rohan, s) = session();
    let t = agent(&s, None, "r state=idle; cat");
    let start = |body: &str| {
        let kid = child(&s, &t, "sleep 100");
        let mut cmd = rohan.cmd();
        cmd.env("HC_TERMINAL_ID", local(&kid)).args(["--json", "run", "--bg", "sh", "-c", body]);
        let out = cmd.output().unwrap();
        let grandchild: Value = serde_json::from_slice(&out.stdout).unwrap();
        (kid, grandchild["address"].as_str().unwrap().to_string())
    };
    let send = |(kid, grandchild): &(String, String)| {
        let parent = get(&rohan, local(kid))["parent"].as_str().unwrap().to_string();
        rohan.cmd().env("HC_TERMINAL_ID", grandchild).args(["--json", "send", &parent, "hi"]).output().unwrap()
    };
    let old = start("sleep 100");
    assert!(send(&old).status.success());
    lose(&s, &t);
    let new = start("sleep 100");
    assert_eq!(kind(&send(&old)), "denied");
    assert!(send(&new).status.success());
}

#[test]
fn notes_waiting_on_a_lost_parent_never_reach_the_next_agent() {
    let (rohan, s) = session();
    let blocked = agent(&s, None, "r state=blocked:kind=permission; cat");
    let queued = child(&s, &blocked, "w go; exit 3");
    let drafting = agent(&s, None, "r state=idle; cat");
    let mut person = Viewer::attach(&s, &drafting, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || text(&s, &drafting).contains("hey"));
    let in_flight = child(&s, &drafting, "w go; exit 5");
    touch(&s, "go");
    exit_told(&rohan, &s, &queued);
    exit_told(&rohan, &s, &in_flight);
    let sending = as_child(&rohan, &in_flight, &["send", "PARENT", "sent-before"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));

    lose(&s, &blocked);
    wait_until("the other one's fresh shell", || get(&s, &drafting)["pid"].is_number());
    let mut person = Viewer::attach(&s, &drafting, 80, 24, json!({}));
    person.typed(b"\x15");
    assert_ne!(kind(&sending.wait_with_output().unwrap()), "", "a send for the lost program says it was not typed");
    for t in [&blocked, &drafting] {
        agent(&s, Some(t), "r state=idle; echo second-agent; cat");
        let new = child(&s, t, "exit 4");
        wait_until("a note for the new agent", || text(&s, t).contains(&format!("{new} exited (exit 4)")));
        let shown = text(&s, t);
        for stale in ["exit 3", "exit 5", "sent-before"] {
            assert!(!shown.contains(stale), "{stale}: {shown}");
        }
    }
}

#[test]
fn a_replaced_parent_still_waits_for_its_children_there_and_ends_them_with_it() {
    let (rohan, s) = session();
    let t = agent(&s, None, "r state=idle; cat");
    let old = child(&s, &t, "r state=working; w rest; r state=idle; sleep 100");
    wait_until("it works", || get(&rohan, local(&old))["status"]["state"] == "working");
    lose(&s, &t);
    let wait = |timeout: &str| {
        let mut cmd = s.cmd();
        cmd.env("HC_TERMINAL_ID", &t).args(["--json", "wait", "--children", "all", "--timeout", timeout]);
        serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap()
    };
    let still = wait("0.5");
    assert_eq!((&still["ended"], &still["children"][0]["terminal"]), (&json!(false), &json!(old)), "{still}");
    touch(&s, "rest");
    assert_eq!(wait("10")["ended"], true);

    for change in ["outlive-parent", "end-with-parent"] {
        let out = rohan.hc(&["--json", change, local(&old)]);
        assert!(out.status.success(), "{change}: {}", String::from_utf8_lossy(&out.stderr));
    }
    s.json(&["kill", &t]);
    wait_until("the child there ended with it", || get(&rohan, local(&old))["state"] == "finished");
}
