//! A dialog reported on a child record before the root reports, such as a startup trust prompt, and notes to a parent
//! whose agent cleared its status.

#![cfg(unix)]

mod common;

use common::framed::Viewer;
use common::*;
use serde_json::{Value, json};
use std::time::Duration;

const TRUST: &str = "r state=blocked:kind=permission:id=startup/trust";
const LISTENS: &str = "while read -r l; do echo \"parent-got:$l\"; done";

fn session() -> Session {
    let mut s = Session::new();
    for (var, ms) in [("HC_QUIET_MS", "0"), ("HC_STARTED_MS", "300"), ("HC_READY_MS", "5000")] {
        s.env.push((var.into(), ms.into()));
    }
    s
}

fn hc_in(s: &Session, t: &str, args: &[&str]) -> Value {
    let out = s.cmd().env("HC_TERMINAL_ID", t).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn agent(s: &Session, body: &str) -> String {
    run(s, &["sh", "-c", &script(s, body)])
}

fn has_record(s: &Session, t: &str, id: &str) -> bool {
    get(s, t)["records"][id]["state"] == "blocked"
}

fn end(r: &Value) -> (Option<bool>, Option<&str>, Option<&str>) {
    (r["ended"].as_bool(), r["reason"].as_str(), r["status"].as_str())
}

#[test]
fn a_child_block_before_the_root_reports_ends_waits_and_refuses_input() {
    let s = session();
    let body = format!(
        "stty -echo; w ask; {TRUST}; w answered; r state=clear:id=startup/trust; r state=idle; \
         while read -r l; do echo \"got:$l\"; done"
    );
    let t = agent(&s, &body);
    let waiting = {
        let mut cmd = s.cmd();
        cmd.args(["wait", &t, "--timeout", "10"]);
        std::thread::spawn(move || serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap())
    };
    std::thread::sleep(Duration::from_millis(300));
    touch(&s, "ask");
    let blocked = (Some(true), Some("status"), Some("blocked"));
    let r = waiting.join().unwrap();
    assert_eq!(end(&r), blocked, "a wait begun before the prompt: {r}");
    let r = s.json(&["wait", &t, "--timeout", "5"]);
    assert_eq!(end(&r), blocked, "{r}");
    let r = s.json(&["wait", &t, "--output", "never", "--timeout", "5"]);
    assert_eq!(end(&r), blocked, "{r}");

    for args in [&["--json", "send", &t, "hello"][..], &["--json", "keys", &t, "y", "enter"]] {
        let (code, err) = s.err(args);
        assert_eq!((code, err["error"]["kind"].as_str()), (9, Some("blocked")), "{args:?}");
        assert!(err["error"]["message"].as_str().unwrap().contains("permission"), "{err}");
    }
    let info = get(&s, &t);
    assert!(info["status"].is_null() && info["turn"] == 0, "the record stays as reported: {info}");
    assert_eq!(s.json(&["ls"])["terminals"][0]["status"], "blocked");

    touch(&s, "answered");
    wait_until("the root ready", || get(&s, &t)["status"]["state"] == "idle");
    s.json(&["send", &t, "hello"]);
    wait_until("the send", || text(&s, &t).contains("got:hello"));
    assert!(!text(&s, &t).contains("got:y"), "{}", text(&s, &t));
    assert_eq!(get(&s, &t)["turn"], 0, "a child record ended a turn");
}

#[test]
fn a_parent_answers_a_child_records_question_only_when_no_other_prompt_is_up() {
    let s = session();
    let p = agent(&s, "sleep 100");
    let asks = |extra: &str| {
        let body =
            format!("stty -echo; r state=blocked:kind=question:id=a; {extra} while read -r l; do echo got:$l; done");
        let kid = run(&s, &["--parent", &p, "sh", "-c", &script(&s, &body)]);
        wait_until("the question", || has_record(&s, &kid, "a"));
        kid
    };
    let question = asks("");
    hc_in(&s, &p, &["send", &question, "answer"]);
    wait_until("the answer", || text(&s, &question).contains("got:answer"));
    assert_eq!(s.err(&["--json", "send", &question, "stranger"]).0, 9);

    for kind in ["permission", "auth"] {
        let both = asks(&format!("r state=blocked:kind={kind}:id=b;"));
        wait_until("the other prompt", || has_record(&s, &both, "b"));
        let out = s.cmd().env("HC_TERMINAL_ID", &p).args(["send", &both, "allow"]).output().unwrap();
        assert_eq!(out.status.code(), Some(9), "{kind}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(!text(&s, &both).contains("got:"), "{kind}: the parent answered it");
    }
}

#[test]
fn a_first_task_is_kept_through_a_child_block_and_goes_in_once_when_the_root_is_ready() {
    let s = session();
    let p = agent(&s, &format!("stty -echo; r state=idle; {LISTENS}"));
    wait_until("the parent", || get(&s, &p)["reported"] == true);
    let body = format!(
        "stty -echo -icanon; {TRUST}; k=$(dd bs=1 count=1 2>/dev/null); [ \"$k\" = 1 ] || exit 1; stty icanon; \
         r state=clear:id=startup/trust; w ready; r state=idle; \
         while read -r l; do r state=working; echo \"got:$l\"; w done; r state=done; done"
    );
    let r = hc_in(&s, &p, &["run", "--bg", "--task", "the task", "--", "sh", "-c", &script(&s, &body)]);
    let first = &r["first_message"];
    assert_eq!((&first["kind"], &first["kept"]), (&json!("blocked"), &json!(true)), "{r}");
    let t = r["address"].as_str().unwrap().to_string();
    let r = hc_in(&s, &p, &["wait", &t, "--timeout", "5"]);
    assert_eq!(end(&r), (Some(true), Some("status"), Some("blocked")), "{r}");
    let r = hc_in(&s, &p, &["wait", "--children", "all", "--timeout", "5"]);
    assert_eq!((&r["ended"], &r["children"][0]["status"]), (&json!(true), &json!("blocked")), "{r}");

    Viewer::attach(&s, &t, 80, 24, json!({})).typed(b"1");
    wait_until("the prompt gone", || !has_record(&s, &t, "startup/trust"));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(get(&s, &t)["first_message"]["kept"], true, "typed before the root was ready");
    touch(&s, "ready");
    wait_until("the task", || text(&s, &t).contains("the task"));
    touch(&s, "done");
    wait_until("its end", || get(&s, &t)["status"]["state"] == "done");
    assert_eq!((text(&s, &t).matches("the task").count(), &get(&s, &t)["turn"]), (1, &json!(1)));
}

#[test]
fn a_parent_hears_that_a_childs_first_prompt_blocks_it() {
    let s = session();
    let p = agent(&s, &format!("stty -echo; r state=idle; {LISTENS}"));
    wait_until("the parent", || get(&s, &p)["reported"] == true);
    let kid = run(&s, &["--parent", &p, "sh", "-c", &script(&s, &format!("{TRUST}; sleep 100"))]);
    wait_until("the note", || text(&s, &p).contains(&format!("{kid} is blocked (permission)")));
}

#[test]
fn a_note_waits_while_its_parent_has_no_root_status_and_goes_in_once_it_is_ready() {
    for away in ["r state=clear".to_string(), format!("r state=clear; {TRUST}")] {
        let s = session();
        let body = format!("stty -echo; r state=idle; (w leave; {away}; w back; r state=idle) & {LISTENS}");
        let p = agent(&s, &body);
        wait_until("the parent", || get(&s, &p)["status"]["state"] == "idle");
        let kid = run(&s, &["--parent", &p, "sh", "-c", &script(&s, "w news; exit 3")]);
        touch(&s, "leave");
        wait_until("the status gone", || get(&s, &p)["status"].is_null());
        touch(&s, "news");
        wait_until("the exit", || get(&s, &kid)["state"] == "finished");
        std::thread::sleep(Duration::from_millis(700));
        assert!(!text(&s, &p).contains("parent-got:"), "{away}: {}", text(&s, &p));
        assert_eq!(get(&s, &p)["reported"], true, "it did report once");
        touch(&s, "back");
        wait_until("the note", || text(&s, &p).contains(&format!("{kid} exited (exit 3)")));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(text(&s, &p).matches("parent-got:").count(), 1, "{away}: {}", text(&s, &p));
    }
}
