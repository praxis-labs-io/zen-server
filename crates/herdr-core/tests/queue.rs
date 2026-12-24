//! `send --queue`: a send held for a person answers `queued` at once and goes
//! in once they send or clear their draft, in order, and is dropped when it
//! never can.

#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::Viewer;
use common::*;
use serde_json::json;
use std::time::{Duration, Instant};

fn session() -> Session {
    let mut s = Session::new();
    for (var, ms) in [
        ("HC_QUIET_MS", "600"),
        ("HC_STARTED_MS", "300"),
        ("HC_DRAFT_MS", "1500"),
        ("HC_RESTORE_MS", "1200"),
        ("HC_BLOCKED_HOLD_MS", "1000"),
    ] {
        s.env.push((var.into(), ms.into()));
    }
    s
}

/// Time for a waited send to take its place in line. The core shows no held send to wait on.
const PLACED: Duration = Duration::from_millis(300);

/// An agent that reports `state`, then prints each byte it reads in hex; once
/// the file `after` appears in the session root, it reports `then`.
fn agent(s: &Session, extra: &[&str], state: &str, after: Option<(&str, &str)>) -> String {
    let r = |state: &str| format!("printf '\\033]7501;state={state}\\033\\\\'");
    let later = after.map_or(String::new(), |(file, then)| {
        let file = s.root.join(file).display().to_string();
        format!("( while [ ! -e {file} ]; do sleep 0.05; done; {} ) & ", r(then))
    });
    let body = format!("{}; {later}{BYTES}", r(state));
    let mut args = vec!["run", "--bg"];
    args.extend_from_slice(extra);
    args.extend(["sh", "-c", body.as_str()]);
    let t = s.json(&args)["address"].as_str().unwrap().to_string();
    let word = state.split(':').next().unwrap();
    wait_until("it reports", || get(s, &t)["status"]["state"] == word);
    t
}

/// The bytes the agent has read, in order, as hex.
fn read(s: &Session, t: &str) -> Vec<String> {
    text(s, t).split_whitespace().map(String::from).collect()
}

fn queue(s: &Session, t: &str, text: &str, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["send", "--queue"];
    args.extend_from_slice(extra);
    args.extend([t, text]);
    s.json(&args)
}

#[test]
fn a_held_send_answers_queued_at_once_and_goes_in_once_the_person_sends() {
    let s = session();
    let t = agent(&s, &[], "idle", None);
    let r = queue(&s, &t, "a", &[]);
    assert!(r["queued"].is_null(), "nobody holds it: {r}");
    wait_until("a goes in", || read(&s, &t).starts_with(&["61".into(), "0d".into()]));

    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || read(&s, &t).len() == 5);
    let asked = Instant::now();
    let r = queue(&s, &t, "x", &[]);
    assert!(asked.elapsed() < Duration::from_millis(500), "answered after {:?}", asked.elapsed());
    assert_eq!(r["queued"], true, "{r}");
    let r = queue(&s, &t, "z", &[]);
    assert_eq!(r["queued"], true, "a send behind a held one is held too: {r}");
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(read(&s, &t).len(), 5, "typed into the draft past the draft wait");
    person.typed(b"\r");
    wait_until("both go in, in order", || read(&s, &t)[5..] == ["0d", "78", "0d", "7a", "0d"]);
}

#[test]
fn a_held_send_sets_a_draft_aside_with_its_key_and_waits_for_it_to_come_back() {
    let s = session();
    let t = agent(&s, &[], "idle", None);
    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || read(&s, &t).len() == 3);
    let typed = Instant::now();
    for text in ["x", "z"] {
        assert_eq!(queue(&s, &t, text, &["--set-aside", "ctrl+s"])["queued"], true);
    }
    wait_until("x goes in", || read(&s, &t).len() >= 6);
    assert!(typed.elapsed() >= Duration::from_millis(1400), "set aside after {:?}", typed.elapsed());
    let first = Instant::now();
    assert_eq!(read(&s, &t)[3..6], ["13", "78", "0d"]);
    wait_until("z goes in", || read(&s, &t).len() >= 9);
    assert!(first.elapsed() >= Duration::from_millis(1000), "z went in {:?} after x", first.elapsed());
    assert_eq!(read(&s, &t)[6..9], ["13", "7a", "0d"]);
}

#[test]
fn a_held_send_typed_before_its_timeout_answers_as_sent() {
    let mut s = session();
    s.env.retain(|(var, _)| var != "HC_STARTED_MS");
    s.env.push(("HC_STARTED_MS".into(), "3000".into()));
    let t = agent(&s, &[], "idle", None);
    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || read(&s, &t).len() == 3);
    let mut conn = s.connect();
    let held = json!({"terminal": t, "text": "x", "queue": true, "wait": true, "timeout": 1.5});
    let waiting = std::thread::spawn(move || conn.call(1, "terminal.send", held));
    std::thread::sleep(PLACED);
    person.typed(b"\r");
    wait_until("x goes in", || read(&s, &t)[3..] == ["0d", "78", "0d"]);
    let reply = waiting.join().unwrap();
    assert!(reply["result"]["queued"].is_null(), "typed, yet answered as pending: {reply}");
    assert_eq!(reply["result"]["wait"]["reason"], "not_started", "{reply}");
}

#[test]
fn a_held_send_frees_its_place_once_typed() {
    let mut s = session();
    s.env.retain(|(var, _)| var != "HC_STARTED_MS");
    s.env.push(("HC_STARTED_MS".into(), "3000".into()));
    let t = agent(&s, &[], "idle", None);
    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || read(&s, &t).len() == 3);
    assert_eq!(queue(&s, &t, "x", &[])["queued"], true);
    person.typed(b"\r");
    wait_until("x goes in", || read(&s, &t).len() >= 6);
    std::thread::sleep(Duration::from_millis(700));
    let r = queue(&s, &t, "z", &[]);
    assert!(r["queued"].is_null(), "held behind a send already typed: {r}");
}

#[test]
fn a_plain_send_waits_its_whole_timeout_for_the_turn_after_a_draft_held_it() {
    let s = session();
    let r = |state: &str| format!("printf '\\033]7501;state={state}\\033\\\\'");
    let body = format!("{}; while read l; do {}; sleep 0.5; {}; done", r("idle"), r("working"), r("idle"));
    let t = s.json(&["run", "--bg", "sh", "-c", &body])["address"].as_str().unwrap().to_string();
    wait_until("it reports", || get(&s, &t)["status"]["state"] == "idle");
    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"hey");
    let reply = s.connect().call(1, "terminal.send", json!({"terminal": t, "text": "x", "wait": true, "timeout": 1}));
    assert_eq!(reply["result"]["wait"]["reason"], "status", "the draft wait ate the turn's budget: {reply}");
}

#[test]
fn a_held_send_waited_on_answers_queued_at_its_timeout_and_still_goes_in() {
    let s = session();
    let t = agent(&s, &[], "idle", None);
    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || read(&s, &t).len() == 3);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut conn = s.connect();
    let held = json!({"terminal": t, "text": "x", "queue": true, "wait": true, "timeout": 1});
    std::thread::spawn(move || tx.send(conn.call(1, "terminal.send", held)));
    let reply = rx.recv_timeout(Duration::from_secs(5)).expect("the wait outlived its timeout");
    assert_eq!(reply["result"]["queued"], true, "{reply}");
    assert_eq!(reply["result"]["wait"]["reason"], "timeout", "{reply}");
    person.typed(b"\r");
    wait_until("x goes in", || read(&s, &t)[3..] == ["0d", "78", "0d"]);
}

#[test]
fn a_paste_without_enter_leaves_the_persons_draft_held() {
    let s = session();
    let t = agent(&s, &[], "idle", None);
    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || read(&s, &t).len() == 3);
    s.json(&["send", "--no-enter", &t, "p"]);
    assert_eq!(read(&s, &t)[3..], ["70"]);
    assert_eq!(queue(&s, &t, "x", &[])["queued"], true, "the draft is still there, under the paste");
}

#[test]
fn a_held_send_is_dropped_when_its_agent_stays_blocked() {
    let s = session();
    let t = agent(&s, &[], "idle", Some(("block", "blocked:kind=permission")));
    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || read(&s, &t).len() == 3);
    assert_eq!(queue(&s, &t, "x", &[])["queued"], true);
    let waiting = {
        let mut conn = s.connect();
        let t = t.clone();
        std::thread::spawn(move || {
            conn.call(1, "terminal.send", json!({"terminal": t, "text": "z", "queue": true, "wait": true}))
        })
    };
    std::thread::sleep(PLACED);
    touch(&s, "block");
    let reply = waiting.join().unwrap();
    assert_eq!(reply["error"]["data"]["kind"], "dropped", "{reply}");
    wait_until("x's drop is logged", || s.log("core.log").contains("dropped: its agent stayed blocked"));
    assert_eq!(read(&s, &t), ["68", "65", "79"], "nothing went in");
}

#[test]
fn a_person_pressing_keys_does_not_keep_a_held_send_past_its_blocked_hold() {
    let s = session();
    let t = agent(&s, &[], "idle", Some(("block", "blocked:kind=permission")));
    let mut person = Viewer::attach(&s, &t, 80, 24, json!({}));
    person.typed(b"\x1b[A");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut conn = s.connect();
    let held = json!({"terminal": t, "text": "z", "queue": true, "wait": true});
    std::thread::spawn(move || tx.send(conn.call(1, "terminal.send", held)));
    std::thread::sleep(PLACED);
    touch(&s, "block");
    let pressing = Instant::now();
    let reply = loop {
        if let Ok(reply) = rx.try_recv() {
            break reply;
        }
        assert!(pressing.elapsed() < Duration::from_secs(4), "still held while the person presses keys");
        person.typed(b"\x1b[B");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(reply["error"]["data"]["kind"], "dropped", "{reply}");
}

#[test]
fn a_held_send_behind_a_childs_report_is_dropped_once_the_block_outlasts_its_hold() {
    let s = session();
    let parent = agent(&s, &[], "idle", Some(("block", "blocked:kind=permission")));
    let child = s.json(&["run", "--bg", "--parent", &parent, "sleep", "100"])["address"].as_str().unwrap().to_string();
    let mut person = Viewer::attach(&s, &parent, 80, 24, json!({}));
    person.typed(b"hey");
    wait_until("the draft", || read(&s, &parent).len() == 3);
    let out = s.cmd().env("HC_TERMINAL_ID", &child).args(["send", "--queue", &parent, "x"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let mut conn = s.connect();
    let behind = json!({"terminal": parent, "text": "z", "queue": true, "wait": true, "timeout": 6});
    let waiting = std::thread::spawn(move || conn.call(1, "terminal.send", behind));
    std::thread::sleep(PLACED);
    touch(&s, "block");
    let reply = waiting.join().unwrap();
    assert_eq!(reply["error"]["data"]["kind"], "dropped", "{reply}");
}

#[test]
fn a_childs_send_to_its_blocked_parent_waits_out_the_block() {
    let s = session();
    let parent = agent(&s, &[], "blocked:kind=permission", Some(("answered", "idle")));
    let child = s.json(&["run", "--bg", "--parent", &parent, "sleep", "100"])["address"].as_str().unwrap().to_string();
    let (code, _) = s.err(&["send", "--queue", &parent, "stranger"]);
    assert_eq!(code, 9, "anyone else is refused");
    let out = s.cmd().env("HC_TERMINAL_ID", &child).args(["send", "--queue", &parent, "x"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["queued"], true, "{r}");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(read(&s, &parent).is_empty(), "typed into the dialog");
    touch(&s, "answered");
    wait_until("x goes in", || read(&s, &parent) == ["78", "0d"]);
}

#[test]
fn a_childs_queued_report_replaces_only_its_own_stop_note() {
    let s = session();
    let parent = blocked_parent(&s);
    let body = "r state=working; w block; r state=blocked:kind=permission; w resume; r state=working; w done; r state=done; w again; r state=working; w end; r state=idle; sleep 100";
    let child = run(&s, &["--parent", &parent, "sh", "-c", &script(&s, body)]);
    wait_until("the child works", || get(&s, &child)["status"]["state"] == "working");
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &child)
        .args(["--json", "send", "--queue", &parent, "my result"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["queued"], true, "{reply}");
    touch(&s, "block");
    wait_until("the child blocks while the report is held", || get(&s, &child)["status"]["state"] == "blocked");
    touch(&s, "resume");
    wait_until("the child resumes while the report is held", || get(&s, &child)["status"]["state"] == "working");
    touch(&s, "done");
    wait_until("the child stops while the report is held", || get(&s, &child)["status"]["state"] == "done");
    touch(&s, "answered");
    wait_until("the parent's PTY sees the report", || text(&s, &parent).contains("my result"));
    touch(&s, "again");
    wait_until("the child starts another turn", || get(&s, &child)["status"]["state"] == "working");
    touch(&s, "end");
    wait_until("the silent turn's note", || {
        let screen = text(&s, &parent);
        assert!(!screen.contains("stopped (done)"), "the reported turn got a note: {screen}");
        screen.contains("stopped (idle)")
    });
}

#[test]
fn a_dropped_report_releases_the_childs_stop_note() {
    let s = session();
    let parent = blocked_parent(&s);
    let body = "r state=working; w done; r state=done; sleep 100";
    let child = run(&s, &["--parent", &parent, "sh", "-c", &script(&s, body)]);
    wait_until("the child works", || get(&s, &child)["status"]["state"] == "working");
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &child)
        .args(["--json", "send", "--queue", "--if", "working", &parent, "my result"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["queued"], true, "{reply}");
    touch(&s, "done");
    wait_until("the child stops while the report is held", || get(&s, &child)["status"]["state"] == "done");
    touch(&s, "answered");
    wait_until("the rejected report releases the stop note", || text(&s, &parent).contains("stopped (done)"));
    assert!(!text(&s, &parent).contains("my result"));
}

#[test]
fn a_restart_releases_the_stop_note_for_a_lost_queued_report() {
    let s = session();
    let parent = blocked_parent(&s);
    let body = "r state=working; w done; r state=done; sleep 100";
    let child = run(&s, &["--parent", &parent, "sh", "-c", &script(&s, body)]);
    wait_until("the child works", || get(&s, &child)["status"]["state"] == "working");
    let reply = s.connect().call(
        1,
        "terminal.send",
        json!({"terminal": parent, "caller": child, "text": "my result", "queue": true}),
    );
    assert_eq!(reply["result"]["queued"], true, "{reply}");
    touch(&s, "done");
    wait_until("the child stops while the report is held", || get(&s, &child)["status"]["state"] == "done");
    let pid = s.json(&["server", "status"])["pid"].clone();
    assert_ne!(s.json(&["server", "restart"])["pid"], pid);
    touch(&s, "answered");
    wait_until("the restarted core sends the fallback stop note", || text(&s, &parent).contains("stopped (done)"));
    assert!(!text(&s, &parent).contains("my result"));
}

fn blocked_parent(s: &Session) -> String {
    let parent = run(s, &["sh", "-c", &script(s, "r state=blocked:kind=permission; w answered; r state=idle; cat")]);
    wait_until("the parent blocks", || get(s, &parent)["status"]["state"] == "blocked");
    parent
}

#[test]
fn a_held_send_is_dropped_when_its_agent_exits_to_its_shell() {
    let mut s = session();
    let bash_out = s.program("sh").args(["-c", "command -v bash"]).output().unwrap().stdout;
    let bash = String::from_utf8(bash_out).unwrap().trim().to_string();
    s.env.push(("SHELL".into(), bash));
    s.env.push(("HC_FOREGROUND_MS".into(), "10000".into()));
    for rc in [".bashrc", ".bash_profile"] {
        std::fs::write(s.root.join(rc), "").unwrap();
    }
    let agent_bin = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=idle; read -r _; exit 0")));
    let parent = run(&s, &[]);
    s.json(&["send", &parent, &format!("{agent_bin}; printf '%s%s\\n' SHELL _READY")]);
    wait_until("agent idle", || get(&s, &parent)["status"]["state"] == "idle");

    let mut person = Viewer::attach(&s, &parent, 80, 24, json!({}));
    person.typed(b"/exit");
    let ran = s.root.join("queued-ran-in-shell");
    let mut conn = s.connect();
    let target = parent.clone();
    let payload = format!("touch {}", ran.display());
    let held = json!({"terminal": target, "text": payload, "queue": true, "wait": true});
    let waiting = std::thread::spawn(move || conn.call(1, "terminal.send", held));
    std::thread::sleep(PLACED);

    person.typed(b"\r");
    wait_until("back at shell", || text(&s, &parent).contains("SHELL_READY"));
    let reply = waiting.join().unwrap();
    assert_eq!(reply["error"]["data"]["kind"], "dropped", "{reply}");
    std::thread::sleep(Duration::from_millis(350));
    assert!(!ran.exists(), "queued send ran in plain shell after agent exited");
}

/// A working parent at whose prompt a person has typed `draft`.
fn drafting_parent(s: &Session) -> (String, Viewer) {
    let parent = run(s, &["sh", "-c", &script(s, "stty -echo; r state=working; cat")]);
    wait_until("the parent works", || get(s, &parent)["status"]["state"] == "working");
    let mut person = Viewer::attach(s, &parent, 80, 24, json!({}));
    person.typed(b"draft");
    std::thread::sleep(PLACED);
    (parent, person)
}

fn hold_from(s: &Session, sender: Option<&str>, to: &str, text: &str) {
    let params = json!({"terminal": to, "caller": sender, "text": text, "queue": true});
    let reply = s.connect().call(1, "terminal.send", params);
    assert_eq!(reply["result"]["queued"], true, "{reply}");
}

#[test]
fn a_held_message_names_its_sender_after_the_senders_agent_exits_to_its_shell() {
    let mut s = session();
    let bash = s.program("sh").args(["-c", "command -v bash"]).output().unwrap().stdout;
    s.env.push(("SHELL".into(), String::from_utf8(bash).unwrap().trim().to_string()));
    for rc in [".bashrc", ".bash_profile"] {
        std::fs::write(s.root.join(rc), "").unwrap();
    }
    let (parent, mut person) = drafting_parent(&s);
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=working; w quit; exit 0")));
    let child = run(&s, &["--parent", &parent]);
    s.json(&["send", &child, &agent]);
    wait_until("the child works", || get(&s, &child)["status"]["state"] == "working");
    hold_from(&s, Some(&child), &parent, "my result");
    touch(&s, "quit");
    wait_until("the child is back at its shell", || get(&s, &child)["reported"] == false);
    person.typed(b"\r");
    let tagged = format!("<hc from=\"{child}\">my result</hc>");
    wait_until("the message", || text(&s, &parent).contains("my result"));
    assert!(text(&s, &parent).contains(&tagged), "{}", text(&s, &parent));
}

#[test]
fn a_held_message_names_its_sender_after_the_senders_record_is_removed() {
    let s = session();
    let (parent, mut person) = drafting_parent(&s);
    let child = run(&s, &["--rm", "--parent", &parent, "sh", "-c", &script(&s, "r state=working; w end; exit 0")]);
    run(&s, &["--parent", &parent, "sleep", "100"]);
    wait_until("the child works", || get(&s, &child)["status"]["state"] == "working");
    hold_from(&s, Some(&child), &parent, "my result");
    touch(&s, "end");
    wait_until("the record is removed", || s.hc(&["get", &child]).status.code() == Some(3));
    let mut wait = s.cmd();
    wait.env("HC_TERMINAL_ID", &parent).args(["--json", "wait", "--children", "any", "--timeout", "10"]);
    let waiting = std::thread::spawn(move || wait.output().unwrap().stdout);
    std::thread::sleep(PLACED);
    person.typed(b"\r");
    let answer: serde_json::Value = serde_json::from_slice(&waiting.join().unwrap()).unwrap();
    let screen = text(&s, &parent);
    let tagged = screen.contains(&format!("<hc from=\"{child}\">my result</hc>"));
    assert_eq!((tagged, answer["from"].as_str()), (true, Some(child.as_str())), "{answer}\n{screen}");
}

#[test]
fn a_held_message_from_a_person_or_a_plain_shell_has_no_tag() {
    let s = session();
    let (parent, mut person) = drafting_parent(&s);
    let shell = run(&s, &["sleep", "100"]);
    hold_from(&s, None, &parent, "from a person");
    hold_from(&s, Some(&shell), &parent, "from a shell");
    person.typed(b"\r");
    wait_until("both go in", || text(&s, &parent).contains("from a shell"));
    let screen = text(&s, &parent);
    assert!(screen.contains("from a person") && !screen.contains("<hc"), "{screen}");
}

#[test]
fn a_message_held_by_its_receivers_first_block_names_its_sender() {
    let mut s = session();
    s.env.push(("HC_BLOCK_SETTLE_MS".into(), "3000".into()));
    let body = "stty -echo; w block; r state=blocked:kind=permission; w answered; r state=idle; cat";
    let parent = run(&s, &["sh", "-c", &script(&s, body)]);
    let child = run(&s, &["--parent", &parent, "sh", "-c", &script(&s, "r state=working; sleep 100")]);
    wait_until("the child works", || get(&s, &child)["status"]["state"] == "working");
    touch(&s, "block");
    std::thread::sleep(Duration::from_millis(700));
    assert_ne!(get(&s, &parent)["reported"], true, "its first block has not settled");
    hold_from(&s, Some(&child), &parent, "my result");
    touch(&s, "answered");
    wait_until("the message", || text(&s, &parent).contains("my result"));
    assert!(text(&s, &parent).contains(&format!("<hc from=\"{child}\">my result</hc>")), "{}", text(&s, &parent));
}
