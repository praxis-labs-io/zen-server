//! A first task for an agent stuck at a prompt: kept, sent once when the agent reports it is ready, else dropped, and
//! its parent hears which.

#![cfg(unix)]

mod common;

use common::framed::Viewer;
use common::*;
use serde_json::{Value, json};
use std::time::Duration;

fn session(env: &[(&str, &str)]) -> Session {
    let mut s = Session::new();
    for (var, ms) in [("HC_QUIET_MS", "0"), ("HC_STARTED_MS", "600"), ("HC_READY_MS", "700")].iter().chain(env) {
        s.env.push((var.to_string(), ms.to_string()));
    }
    s
}

/// An agent that shows a trust prompt and reports `at_prompt` (a script line), ends on any key but `1`, and then
/// reports idle and works on each line it reads until the file `<line>-done` appears.
fn trust(s: &Session, at_prompt: &str) -> String {
    let body = format!(
        "stty -echo -icanon; echo 'Do you trust the files in this folder?'; echo '1. Yes, proceed'; {at_prompt}; \
         k=$(dd bs=1 count=1 2>/dev/null); [ \"$k\" = 1 ] || exit 1; stty icanon; echo trusted; r state=idle; \
         while read -r l; do r state=working; echo \"got:$l\"; case \"$l\" in *mine*) w mine-done;; *) w task-done;; esac; r state=done; done"
    );
    script(s, &body)
}

/// An agent that prints every line typed into it.
fn parent(s: &Session) -> String {
    let body = script(s, "stty -echo; r state=idle; while read -r l; do echo \"parent-got:$l\"; done");
    let p = run(s, &["sh", "-c", &body]);
    wait_until("parent ready", || get(s, &p)["reported"] == true);
    p
}

fn hc_in(s: &Session, t: &str, args: &[&str]) -> Value {
    let out = s.cmd().env("HC_TERMINAL_ID", t).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

/// Starts `program` as `p`'s helper with a task its prompt holds up, and answers its address.
fn held(s: &Session, p: &str, program: &str, kind: &str) -> String {
    let r = hc_in(s, p, &["run", "--bg", "--name", "review", "--task", "the task", "--", "sh", "-c", program]);
    let first = &r["first_message"];
    assert_eq!((&first["sent"], &first["kind"], &first["kept"]), (&json!(false), &json!(kind), &json!(true)), "{r}");
    assert_eq!(first["text"], "Do you trust the files in this folder?\n1. Yes, proceed", "{r}");
    let t = r["address"].as_str().unwrap().to_string();
    assert!(!text(s, &t).contains("trusted"), "the task answered the prompt");
    t
}

fn person(s: &Session, t: &str) -> Viewer {
    Viewer::attach(s, t, 80, 24, json!({}))
}

const SENT: &str = "review was ready and got its first task.";

#[test]
fn a_kept_task_goes_in_once_after_the_person_answers_the_prompt() {
    for (at_prompt, kind) in [(":", "no_status"), ("r state=blocked", "blocked"), ("r state=error", "not_ready")] {
        let s = session(&[]);
        let p = parent(&s);
        let t = held(&s, &p, &trust(&s, at_prompt), kind);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!text(&s, &p).contains("parent-got:"), "the answer already said it: {}", text(&s, &p));
        person(&s, &t).typed(b"1");
        wait_until("the task", || text(&s, &t).contains("got:") && text(&s, &t).contains("the task"));
        wait_until("the parent's note", || text(&s, &p).contains(&format!("{t} {SENT}")));
        let first = get(&s, &t)["first_message"].clone();
        assert_eq!((&first["sent"], first.get("kept")), (&json!(true), None), "{first}");
        touch(&s, "task-done");
        wait_until("its end", || text(&s, &p).contains("stopped (done)"));
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(text(&s, &t).matches("the task").count(), 1, "once: {}", text(&s, &t));
        assert_eq!(text(&s, &p).matches(SENT).count(), 1, "{}", text(&s, &p));
    }
}

#[test]
fn an_exit_at_the_prompt_drops_the_task_and_tells_the_parent() {
    for at_prompt in [":", "r state=blocked"] {
        let s = session(&[]);
        let p = parent(&s);
        let t = held(&s, &p, &trust(&s, at_prompt), if at_prompt == ":" { "no_status" } else { "blocked" });
        person(&s, &t).typed(b"2");
        wait_until("the exit note", || text(&s, &p).contains("before it got its first task"));
        assert!(text(&s, &p).contains(&format!("{t} review exited (exit 1")), "{}", text(&s, &p));
        let first = get(&s, &t)["first_message"].clone();
        assert_eq!((&first["sent"], first.get("kept")), (&json!(false), None), "{first}");
        assert_eq!(text(&s, &p).matches("review").count(), 1, "one note: {}", text(&s, &p));
    }
}

#[test]
fn a_message_that_goes_in_first_drops_the_task() {
    let s = session(&[]);
    let p = parent(&s);
    let t = held(&s, &p, &trust(&s, "r state=blocked"), "blocked");
    let mut person = person(&s, &t);
    person.typed(b"1");
    wait_until("ready", || get(&s, &t)["status"]["state"] == "idle");
    person.typed(b"mine\r");
    wait_until("the person's message", || text(&s, &t).contains("got:mine"));
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!text(&s, &t).contains("the task"), "typed into a turn of the person's: {}", text(&s, &t));
    touch(&s, "mine-done");
    let dropped = "review did not get its first task: it worked on something else first.";
    wait_until("the parent's note", || text(&s, &p).contains(dropped));
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!text(&s, &t).contains("the task"), "{}", text(&s, &t));

    s.json(&["kill", &t]);
    let _ = std::fs::remove_file(s.root.join("mine-done"));
    let t = held(&s, &p, &trust(&s, "r state=blocked"), "blocked");
    touch(&s, "mine-done");
    Viewer::attach(&s, &t, 80, 24, json!({})).typed(b"1");
    wait_until("ready", || get(&s, &t)["status"]["state"] == "idle");
    hc_in(&s, &p, &["send", &t, "mine, from the parent"]);
    wait_until("the parent's second note", || text(&s, &p).matches(dropped).count() == 2);
    assert!(!text(&s, &t).contains("the task"), "{}", text(&s, &t));
}

#[test]
fn a_kept_task_waits_for_a_persons_draft() {
    let s = session(&[("HC_DRAFT_MS", "300")]);
    let p = parent(&s);
    let t = held(&s, &p, &trust(&s, ":"), "no_status");
    let mut person = person(&s, &t);
    person.typed(b"1");
    wait_until("ready", || get(&s, &t)["status"]["state"] == "idle");
    person.typed(b"half a thought");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!text(&s, &t).contains("got:"), "it submitted the draft: {}", text(&s, &t));
    person.typed(b"\x15");
    wait_until("the task once the draft is gone", || text(&s, &t).contains("the task"));
    assert!(!text(&s, &t).contains("half a thought"), "{}", text(&s, &t));
}

#[test]
fn a_task_kept_too_long_is_dropped_and_never_typed() {
    let s = session(&[("HC_KEPT_TASK_MS", "1000")]);
    let p = parent(&s);
    let t = held(&s, &p, &trust(&s, ":"), "no_status");
    wait_until("the parent's note", || {
        text(&s, &p).contains("review did not get its first task: it was not ready in time.")
    });
    person(&s, &t).typed(b"1");
    wait_until("ready", || get(&s, &t)["status"]["state"] == "idle");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!text(&s, &t).contains("the task"), "{}", text(&s, &t));
}

#[test]
fn a_kept_task_survives_a_restart_of_the_core() {
    let s = session(&[]);
    let p = parent(&s);
    let t = held(&s, &p, &trust(&s, ":"), "no_status");
    s.json(&["server", "restart"]);
    assert_eq!(get(&s, &t)["first_message"]["kept"], true);
    person(&s, &t).typed(b"1");
    wait_until("the task", || text(&s, &t).contains("the task"));
    s.json(&["server", "restart"]);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(text(&s, &t).matches("the task").count(), 1, "once: {}", text(&s, &t));
}

#[test]
fn a_wait_on_a_helper_with_a_kept_task_lasts_until_that_task_is_done() {
    let s = session(&[]);
    let p = parent(&s);
    let t = held(&s, &p, &trust(&s, ":"), "no_status");
    let waiting: Vec<_> = [vec!["wait", &t, "--timeout", "20"], vec!["wait", "--children", "all", "--timeout", "20"]]
        .into_iter()
        .map(|args| {
            let mut cmd = s.cmd();
            cmd.env("HC_TERMINAL_ID", &p).arg("--json").args(args);
            std::thread::spawn(move || serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap())
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    person(&s, &t).typed(b"1");
    wait_until("the task", || text(&s, &t).contains("the task"));
    wait_until("the note, though its parent waits", || text(&s, &p).contains(SENT));
    assert!(waiting.iter().all(|w| !w.is_finished()), "its startup idle is not the task's end");
    touch(&s, "task-done");
    for waited in waiting {
        let r = waited.join().unwrap();
        let end = r["children"].get(0).unwrap_or(&r);
        assert_eq!((&end["reason"], &end["status"]), (&json!("status"), &json!("done")), "{r}");
    }
}

#[test]
fn a_helper_removed_at_its_exit_is_gone_once_its_run_answers_that_it_exited() {
    let s = session(&[]);
    let p = parent(&s);
    let r = hc_in(&s, &p, &["run", "--bg", "--rm", "--task", "go", "--", "sh", "-c", "echo no; sleep 0.2; exit 3"]);
    assert_eq!(r["first_message"]["sent"], false, "{r}");
    assert_eq!(s.err(&["get", r["address"].as_str().unwrap()]).1["error"]["kind"], "not_found");
}
