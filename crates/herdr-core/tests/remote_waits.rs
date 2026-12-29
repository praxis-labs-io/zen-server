#![cfg(unix)] // Windows: tests/windows.rs
//! A parent's wait on all its children while the only busy one is on another machine: messages to it, and its end.

mod common;

use common::framed::Framed;
use common::*;
use herdr_core::wire;
use serde_json::{Value, json};
use std::time::Duration;

/// Longer than a wait takes to reach the other machine and its local side to answer.
const SETTLED: Duration = Duration::from_millis(500);

struct Family {
    s: Session,
    _rohan: Session,
    /// Works until the file `rest` exists, so messages to it are kept for its waits; notes reach it once it rests.
    parent: String,
    /// Works on rohan until the file `go` exists.
    child: String,
    /// No child of the parent's.
    sender: String,
}

fn family() -> Family {
    let (rohan, s) = with_rohan_env(&[("HC_QUIET_MS", "0")]);
    let body = "stty -echo; r state=working; w rest; r state=idle; while read -r l; do echo \"got:$l\"; done";
    let parent = run(&s, &["sh", "-c", &script(&s, body)]);
    let sender = run(&s, &["sleep", "100"]);
    wait_until("the parent works", || get(&s, &parent)["status"]["state"] == "working");
    let body = script(&s, "r state=working; w go; r state=idle; sleep 100");
    let started = hc_in(&s, &parent, &["run", "--bg", "--on", "rohan", "sh", "-c", &body]);
    let child = started["address"].as_str().unwrap().to_string();
    wait_until("the child works", || get(&s, &child)["status"]["state"] == "working");
    Family { s, _rohan: rohan, parent, child, sender }
}

fn hc_in(s: &Session, terminal: &str, args: &[&str]) -> Value {
    let out = s.cmd().env("HC_TERMINAL_ID", terminal).arg("--json").args(args).output().unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {out:?}"))
}

impl Family {
    fn wait_all(&self, timeout: &str) -> Value {
        hc_in(&self.s, &self.parent, &["wait", "--children", "all", "--timeout", timeout])
    }

    fn message(&self, text: &str) {
        hc_in(&self.s, &self.sender, &["send", &self.parent, text]);
    }

    /// `text` arrives during a wait on all.
    fn wait_all_messaged(&self, text: &str) -> Value {
        std::thread::scope(|scope| {
            let wait = scope.spawn(|| self.wait_all("5"));
            std::thread::sleep(SETTLED);
            self.message(text);
            wait.join().unwrap()
        })
    }

    fn assert_message(&self, r: &Value) {
        let got = (&r["reason"], &r["ended"], &r["from"], &r["terminal"]);
        assert_eq!(got, (&json!("message"), &json!(false), &json!(self.sender), &json!(self.parent)), "{r}");
    }

    fn assert_timeout(&self, r: &Value) {
        assert_eq!((&r["reason"], &r["ended"], &r["from"]), (&json!("timeout"), &json!(false), &Value::Null), "{r}");
        let kids = r["children"].as_array().unwrap();
        assert!(kids.iter().any(|k| k["terminal"] == self.child.as_str() && k["ended"] == false), "{r}");
    }
}

#[test]
fn a_message_ends_a_wait_on_all_while_only_a_remote_child_works() {
    let f = family();
    f.assert_message(&f.wait_all_messaged("look at this"));
    f.assert_timeout(&f.wait_all("0.5"));

    touch(&f.s, "go");
    wait_until("the child rests", || get(&f.s, &f.child)["status"]["state"] == "idle");
    touch(&f.s, "rest");
    let stop = format!("{} stopped", f.child);
    wait_until("the stop note", || text(&f.s, &f.parent).contains(&stop));
    std::thread::sleep(SETTLED);
    let screen = text(&f.s, &f.parent);
    assert_eq!(screen.matches(&stop).count(), 1, "{screen}");
}

#[test]
fn a_message_kept_until_the_local_children_are_done_still_ends_a_wait_on_all() {
    let f = family();
    let local = run(&f.s, &["--parent", &f.parent, "sh", "-c", &script(&f.s, "r state=idle; sleep 100")]);
    wait_until("the local child rests", || get(&f.s, &local)["status"]["state"] == "idle");
    f.message("sent between two waits");
    let r = f.wait_all("3");
    f.assert_message(&r);
    assert_eq!((&r["children"][0]["terminal"], &r["children"][0]["ended"]), (&json!(local), &json!(true)), "{r}");
    f.assert_timeout(&f.wait_all("0.5"));
}

#[test]
fn a_message_that_ends_a_wait_on_all_hides_no_childs_end_from_the_next() {
    let f = family();
    f.message("sent before the child ended");
    f.assert_message(&f.wait_all("5"));
    let r = std::thread::scope(|scope| {
        let wait = scope.spawn(|| f.wait_all("5"));
        std::thread::sleep(SETTLED);
        touch(&f.s, "go");
        wait.join().unwrap()
    });
    assert_eq!((&r["reason"], &r["ended"], &r["from"]), (&json!("children"), &json!(true), &Value::Null), "{r}");
    assert_eq!((&r["children"][0]["terminal"], &r["children"][0]["status"]), (&json!(f.child), &json!("idle")), "{r}");
    touch(&f.s, "rest");
    wait_until("the parent rests", || get(&f.s, &f.parent)["status"]["state"] == "idle");
    std::thread::sleep(SETTLED * 2);
    let screen = text(&f.s, &f.parent);
    assert!(!screen.contains("stopped"), "the wait already told it: {screen}");
}

#[test]
fn a_kept_message_comes_with_the_end_of_a_remote_child_that_was_already_done() {
    let f = family();
    touch(&f.s, "go");
    wait_until("the child rests", || get(&f.s, &f.child)["status"]["state"] == "idle");
    f.message("sent as it finished");
    let r = f.wait_all("5");
    assert_eq!((&r["reason"], &r["ended"], &r["from"]), (&json!("children"), &json!(true), &json!(f.sender)), "{r}");
    assert!(r["children"].as_array().unwrap().iter().any(|k| k["terminal"] == f.child.as_str()), "{r}");
    assert_eq!(f.wait_all("5")["from"], Value::Null, "the message answered one wait");
}

#[test]
fn a_cancelled_wait_on_all_leaves_a_later_message_for_the_next_one() {
    let f = family();
    let mut caller = Framed::open(&f.s);
    let mut send = |message: Value| caller.send(0, wire::DATA, message.to_string().as_bytes());
    let params = json!({"children": "all", "caller": f.parent, "timeout": 60});
    send(json!({"jsonrpc": "2.0", "id": 42, "method": "terminal.wait", "params": params}));
    std::thread::sleep(SETTLED);
    send(json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 42}}));
    let (_, _, reply) = caller.read(Duration::from_secs(5)).expect("the cancelled wait is answered");
    let reply: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(reply["error"]["data"]["kind"], "cancelled", "{reply}");
    f.message("after the cancel");
    f.assert_message(&f.wait_all("5"));
}
