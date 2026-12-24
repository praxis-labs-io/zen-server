#![cfg(unix)] // Windows: tests/windows.rs
//! Waits whose caller closed or cancelled: they end, and what they held back becomes a note.

mod common;

use common::framed::Framed;
use common::*;
use herdr_core::wire;
use serde_json::{Value, json};
use std::io::Write;
use std::time::Duration;

const PARENT: &str = "stty -echo; r state=idle; while read -r l; do echo \"parent-got:$l\"; done";
/// Longer than the server takes to see that a caller closed.
const NOTICED: Duration = Duration::from_millis(300);

fn parent(s: &Session) -> String {
    let p = run(s, &["sh", "-c", &script(s, PARENT)]);
    wait_until("the parent reports", || get(s, &p)["reported"] == true);
    p
}

/// A child of `p` that works until the file `go` exists, then stops.
fn child(s: &Session, p: &str, go: &str) -> String {
    let body = script(s, &format!("r state=working; w {go}; r state=idle; sleep 100"));
    let kid = run(s, &["--parent", p, "sh", "-c", &body]);
    wait_until("the child works", || get(s, &kid)["status"]["state"] == "working");
    kid
}

fn session() -> Session {
    let mut s = Session::new();
    s.env.push(("HC_QUIET_MS".into(), "0".into()));
    s
}

fn stops_told(s: &Session, p: &str, kid: &str) -> usize {
    text(s, p).matches(&format!("<hc>{kid} stopped")).count()
}

fn request(id: u64, method: &str, params: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn cancel(caller: &mut Framed, id: u64) -> Value {
    let message = json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": id}});
    caller.send(0, wire::DATA, message.to_string().as_bytes());
    let (_, _, reply) = caller.read(Duration::from_secs(5)).expect("the cancelled call is answered");
    serde_json::from_slice(&reply).unwrap()
}

#[test]
fn a_stop_after_a_waits_caller_closed_is_one_note() {
    let s = session();
    let p = parent(&s);
    let mut kids = Vec::new();
    for (framed, children) in [(false, false), (true, false), (false, true), (true, true)] {
        let go = format!("go-{}", kids.len());
        let kid = child(&s, &p, &go);
        let params = match children {
            false => json!({"terminal": kid, "caller": p, "timeout": 60}),
            true => json!({"children": "all", "caller": p, "timeout": 60}),
        };
        let wait = request(42, "terminal.wait", &params);
        if framed {
            let mut caller = Framed::open(&s);
            caller.send(0, wire::DATA, wait.as_bytes());
            std::thread::sleep(NOTICED);
        } else {
            let mut caller = s.connect();
            writeln!(caller.writer, "{wait}").unwrap();
            std::thread::sleep(NOTICED);
        }
        std::thread::sleep(NOTICED);
        touch(&s, &go);
        wait_until(&format!("the stop note, framed {framed}, children {children}"), || stops_told(&s, &p, &kid) > 0);
        kids.push(kid);
    }
    for kid in &kids {
        assert_eq!(stops_told(&s, &p, kid), 1, "{}", text(&s, &p));
    }
}

#[test]
fn a_waits_caller_that_only_finished_sending_gets_its_answer() {
    let s = session();
    let p = parent(&s);
    let kid = child(&s, &p, "go");
    let wait = request(42, "terminal.wait", &json!({"terminal": kid, "caller": p, "timeout": 20}));
    let out = std::thread::scope(|scope| {
        let out = scope.spawn(|| s.hc_input(&["connect"], format!("{wait}\n").as_bytes()));
        std::thread::sleep(NOTICED * 2);
        touch(&s, "go");
        out.join().unwrap()
    });
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
    assert_eq!((&reply["id"], &reply["result"]["reason"]), (&json!(42), &json!("status")), "{reply}");
}

#[test]
fn an_answered_wait_and_an_all_wait_that_timed_out_add_no_note() {
    let s = session();
    let p = parent(&s);
    let (stops, _busy) = (child(&s, &p, "go"), child(&s, &p, "never"));
    let mut caller = Framed::open(&s);
    let wait = request(42, "terminal.wait", &json!({"children": "all", "caller": p, "timeout": 1.5}));
    caller.send(0, wire::DATA, wait.as_bytes());
    std::thread::sleep(NOTICED);
    touch(&s, "go");
    let (_, _, reply) = caller.read(Duration::from_secs(5)).expect("the timeout");
    let reply: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(reply["result"]["reason"], "timeout", "{reply}");
    let kids = reply["result"]["children"].as_array().unwrap();
    assert!(kids.iter().any(|k| k["terminal"] == stops.as_str() && k["ended"] == true), "{reply}");
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(stops_told(&s, &p, &stops), 0, "after the timeout: {}", text(&s, &p));

    let answered = caller.call("terminal.wait", json!({"terminal": stops, "caller": p, "timeout": 5}));
    assert_eq!(answered["result"]["reason"], "status", "{answered}");
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(stops_told(&s, &p, &stops), 0, "after the answer: {}", text(&s, &p));
}

#[test]
fn a_cancelled_wait_ends_and_the_stop_it_held_back_is_a_note() {
    let s = session();
    let p = parent(&s);
    let kid = child(&s, &p, "go");
    let mut caller = Framed::open(&s);
    let wait = request(42, "terminal.wait", &json!({"terminal": kid, "caller": p, "timeout": 60}));
    caller.send(0, wire::DATA, wait.as_bytes());
    let reply = cancel(&mut caller, 42);
    assert_eq!((&reply["id"], &reply["error"]["data"]["kind"]), (&json!(42), &json!("cancelled")), "{reply}");
    touch(&s, "go");
    wait_until("the stop note", || stops_told(&s, &p, &kid) == 1);
}

#[test]
fn a_cancelled_wait_on_another_machines_child_frees_its_notes_there() {
    let (_rohan, s) = with_rohan_env(&[("HC_QUIET_MS", "0")]);
    for children in [false, true] {
        let go = format!("go-{children}");
        let body = script(&s, &format!("r state=working; w {go}; r state=idle; sleep 100"));
        let (p, kid) = parent_with_child_on_rohan(&s, &[], &body);
        wait_until("the child works", || get(&s, &kid)["status"]["state"] == "working");
        let params = match children {
            false => json!({"terminal": kid, "caller": p, "timeout": 60}),
            true => json!({"children": "any", "caller": p, "timeout": 60}),
        };
        let mut caller = Framed::open(&s);
        caller.send(0, wire::DATA, request(42, "terminal.wait", &params).as_bytes());
        std::thread::sleep(NOTICED);
        let reply = cancel(&mut caller, 42);
        assert_eq!((&reply["id"], &reply["error"]["data"]["kind"]), (&json!(42), &json!("cancelled")), "{reply}");
        std::thread::sleep(NOTICED);
        touch(&s, &go);
        wait_until(&format!("the stop note, children {children}"), || stops_told(&s, &p, &kid) == 1);
    }
}

#[test]
fn a_send_cancelled_while_it_waited_says_it_was_sent_and_its_turns_end_is_a_note() {
    let s = session();
    let p = parent(&s);
    let body =
        "stty -echo; r state=idle; read -r l; r state=working; echo \"kid-got:$l\"; w go; r state=idle; sleep 100";
    let kid = run(&s, &["--parent", &p, "sh", "-c", &script(&s, body)]);
    wait_until("the child rests", || get(&s, &kid)["status"]["state"] == "idle");
    let mut caller = Framed::open(&s);
    let send = json!({"terminal": kid, "text": "task", "wait": true, "caller": p, "timeout": 60});
    caller.send(0, wire::DATA, request(42, "terminal.send", &send).as_bytes());
    wait_until("the task went in", || text(&s, &kid).contains("kid-got:"));
    std::thread::sleep(NOTICED);
    let reply = cancel(&mut caller, 42);
    assert!(reply["error"]["message"].as_str().unwrap().contains("the text was sent"), "{reply}");
    touch(&s, "go");
    wait_until("the stop note", || stops_told(&s, &p, &kid) == 1);
    assert_eq!(text(&s, &kid).matches("kid-got:").count(), 1);
}

#[test]
fn a_children_wait_whose_line_dropped_still_answers_for_the_children() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, &rohan);
    s.env.push(("HC_SSH".into(), ssh));
    s.env.push(("HC_RECONNECT_MS".into(), "200".into()));
    s.json(&["machine", "add", "rohan"]);
    // Rohan's own terminal with the parent's number, at rest: a wait on it answers at once.
    let other = run(&rohan, &["sh", "-c", &script(&rohan, "r state=idle; sleep 100")]);
    let body = script(&s, "r state=working; w go; r state=idle; sleep 100");
    let (p, kid) = parent_with_child_on_rohan(&s, &["--no-notify"], &body);
    assert_eq!(p, other);
    wait_until("the child works", || get(&s, &kid)["status"]["state"] == "working");

    let mut caller = Framed::open(&s);
    let wait = json!({"children": "all", "caller": p, "timeout": 30});
    caller.send(0, wire::DATA, request(42, "terminal.wait", &wait).as_bytes());
    std::thread::sleep(NOTICED);
    let dropped = std::fs::read_to_string(&line_pid).unwrap();
    unsafe { libc::kill(dropped.trim().parse().unwrap(), libc::SIGKILL) };
    wait_until("another line", || {
        std::fs::read_to_string(&line_pid).is_ok_and(|pid| !pid.trim().is_empty() && pid != dropped)
            && s.json(&["machine", "ls"])["machines"][0]["state"] == "connected"
    });
    assert!(caller.read(Duration::from_millis(700)).is_none(), "the child still works");
    touch(&s, "go");
    let (_, _, reply) = caller.read(Duration::from_secs(10)).expect("the answer");
    let reply: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(reply["result"]["children"][0]["terminal"], kid.as_str(), "{reply}");
}
