#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;
use serde_json::Value;
use std::time::Duration;

fn session() -> Session {
    let mut s = Session::new();
    s.env.push(("HC_QUIET_MS".into(), "0".into()));
    s.env.push(("HC_STARTED_MS".into(), "1000".into()));
    s.env.push(("HC_READY_MS".into(), "1500".into()));
    s
}

fn wait_children(s: &Session, parent: &str, mode: &str, timeout: &str) -> Value {
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", parent)
        .args(["--json", "wait", "--children", mode, "--timeout", timeout])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn template(s: &Session, name: &str, body: &str) {
    let dir = s.root.join("config/herdr-core/templates");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.md")), body).unwrap();
}

/// An agent that says idle, then echoes each line it reads, working while it does.
const ECHO_AGENT: &str = r#"sh -c 'printf "\033]7501;state=idle\033\\"; stty -echo; while read -r l; do printf "\033]7501;state=working\033\\"; echo "got:$l"; printf "\033]7501;state=done\033\\"; done'"#;

#[test]
fn first_task_can_finish_without_a_working_report() {
    for mode in ["all", "any"] {
        for state in ["done", "blocked", "error", "exit", "blocked, then done"] {
            let mut s = session();
            s.env.push(("HC_STARTED_MS".into(), "100".into()));
            let gate = s.root.join("finish");
            let end = match state {
                "exit" => "exit 7".to_string(),
                "blocked, then done" => {
                    r#"printf "\033]7501;state=blocked\033\\"; printf "\033]7501;state=done\033\\"; sleep 100"#.into()
                }
                _ => format!(r#"printf "\033]7501;state={state}\033\\"; sleep 100"#),
            };
            let command = format!(
                r#"sh -c 'stty -echo; printf "\033]7501;state=idle\033\\"; read -r task; while [ ! -f "{}" ]; do sleep 0.01; done; {end}'"#,
                gate.display()
            );
            template(&s, "worker", &format!("---\ncommand: {command}\n---\n"));
            let parent = s.json(&["run", "--bg", "sh", "-c", "sleep 100"])["address"].as_str().unwrap().to_string();
            let r = s.json(&["run", "--bg", "--parent", &parent, "worker", "first task"]);
            assert_eq!(r["first_message"]["sent"], true, "{r}");
            std::fs::write(gate, "").unwrap();
            let r = wait_children(&s, &parent, mode, "5");
            assert_eq!(r["reason"], "children", "{mode} {state}: {r}");
            assert_eq!(r["children"][0]["ended"], true, "{r}");
            if state == "exit" {
                assert_eq!(r["children"][0]["exit_code"], 7, "{r}");
            } else {
                assert_eq!(r["children"][0]["status"], state.rsplit(' ').next().unwrap(), "{r}");
            }
        }
    }
}

#[test]
fn first_task_completion_inside_started_window_is_not_forgotten() {
    for mode in ["all", "any"] {
        let s = session();
        template(
            &s,
            "worker",
            r#"---
command: sh -c 'stty -echo; printf "\033]7501;state=idle\033\\"; read -r task; printf "\033]7501;state=done\033\\"; printf "\033]7501;state=idle\033\\"; sleep 100'
---
"#,
        );
        let parent = s.json(&["run", "--bg", "sleep", "100"])["address"].as_str().unwrap().to_string();
        let r = s.json(&["run", "--bg", "--parent", &parent, "worker", "first task"]);
        assert_eq!(r["first_message"]["sent"], true, "{r}");
        let r = wait_children(&s, &parent, mode, "0.1");
        assert_eq!(r["reason"], "children", "{mode}: {r}");
        assert_eq!(r["children"][0]["ended"], true, "{r}");
    }
}

#[test]
fn first_task_does_not_consume_a_pre_delivery_done_word() {
    let mut s = session();
    s.env.push(("HC_STARTED_MS".into(), "100".into()));
    let gate = s.root.join("finish");
    template(
        &s,
        "worker",
        &format!(
            r#"---
command: sh -c 'stty -echo; printf "\033]7501;state=done\033\\"; read -r task; while [ ! -f "{}" ]; do sleep 0.01; done; printf "\033]7501;state=done\033\\"; sleep 100'
---
"#,
            gate.display()
        ),
    );
    let parent = s.json(&["run", "--bg", "sleep", "100"])["address"].as_str().unwrap().to_string();
    let r = s.json(&["run", "--bg", "--parent", &parent, "worker", "first task"]);
    assert_eq!(r["first_message"]["sent"], true, "{r}");
    let wait = || wait_children(&s, &parent, "all", "0.1");
    let r = wait();
    assert_eq!(r["reason"], "timeout", "startup done is not task completion: {r}");
    std::fs::write(gate, "").unwrap();
    wait_until("delivered task completed", || wait()["reason"] == "children");
}

#[test]
fn first_task_startup_done_is_not_completion_after_recovery() {
    for recovery in ["restart", "crash"] {
        startup_done_stays_pending(Some(recovery));
    }
}

#[test]
fn first_task_startup_done_is_not_completion_after_a_child_report() {
    startup_done_stays_pending(None);
}

fn startup_done_stays_pending(recovery: Option<&str>) {
    for mode in ["all", "any"] {
        let mut s = session();
        s.env.push(("HC_STARTED_MS".into(), "100".into()));
        s.env.push(("HC_HOLDER_GRACE_MS".into(), "60000".into()));
        let child_gate = s.root.join("child-report");
        let finish = s.root.join("finish");
        template(
            &s,
            "worker",
            &format!(
                r#"---
command: sh -c 'stty -echo; printf "\033]7501;state=done\033\\"; read -r task; while [ ! -f "{}" ]; do sleep 0.01; done; printf "\033]7501;state=done:id=sub\033\\"; while [ ! -f "{}" ]; do sleep 0.01; done; printf "\033]7501;state=done\033\\"; sleep 100'
---
"#,
                child_gate.display(),
                finish.display()
            ),
        );
        let parent = s.json(&["run", "--bg", "sleep", "100"])["address"].as_str().unwrap().to_string();
        let r = s.json(&["run", "--bg", "--parent", &parent, "worker", "first task"]);
        assert_eq!(r["first_message"]["sent"], true, "{r}");
        let child = r["address"].as_str().unwrap();
        if recovery == Some("restart") {
            s.json(&["server", "restart"]);
        } else if recovery == Some("crash") {
            let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            wait_until("core absent", || !s.connect_ok());
        } else {
            std::fs::write(&child_gate, "").unwrap();
            wait_until("child report", || s.json(&["get", child])["records"]["sub"]["state"] == "done");
        }
        let wait = |timeout: &str| wait_children(&s, &parent, mode, timeout);
        let r = wait("0.1");
        assert_eq!(r["reason"], "timeout", "{mode}: startup done is not task completion: {r}");
        assert_eq!(r["children"][0]["ended"], false, "{r}");
        std::fs::write(child_gate, "").unwrap();
        std::fs::write(finish, "").unwrap();
        let r = wait("5");
        assert_eq!(r["reason"], "children", "{mode}: fresh root done completes the task: {r}");
        assert_eq!(r["children"][0]["ended"], true, "{r}");
    }
}

#[test]
fn first_task_completed_while_core_was_absent_is_reconciled() {
    for mode in ["all", "any"] {
        let mut s = session();
        s.env.push(("HC_HOLDER_GRACE_MS".into(), "60000".into()));
        s.env.push(("HC_STARTED_MS".into(), "100".into()));
        let gate = s.root.join("finish");
        let finished = s.root.join("finished");
        template(
            &s,
            "worker",
            &format!(
                r#"---
command: sh -c 'stty -echo; printf "\033]7501;state=idle\033\\"; read -r task; while [ ! -f "{}" ]; do sleep 0.01; done; printf "\033]7501;state=done\033\\"; touch "{}"; sleep 100'
---
"#,
                gate.display(),
                finished.display()
            ),
        );
        let parent = s.json(&["run", "--bg", "sleep", "100"])["address"].as_str().unwrap().to_string();
        let r = s.json(&["run", "--bg", "--parent", &parent, "worker", "first task"]);
        assert_eq!(r["first_message"]["sent"], true, "{r}");
        let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        wait_until("core absent", || !s.connect_ok());
        std::fs::write(&gate, "").unwrap();
        wait_until("task finished without core", || finished.exists());
        let r = wait_children(&s, &parent, mode, "0.1");
        assert_eq!(r["reason"], "children", "{mode}: {r}");
        assert_eq!(r["children"][0]["ended"], true, "{r}");
        if mode == "any" {
            s.json(&["server", "restart"]);
            let r = wait_children(&s, &parent, "any", "0.1");
            assert_eq!(r["reason"], "timeout", "completion news must only be emitted once: {r}");
        }
    }
}

#[test]
fn first_task_done_then_idle_during_handover_is_not_forgotten() {
    for mode in ["all", "any"] {
        let mut s = session();
        s.env.push(("HC_HOLDER_GRACE_MS".into(), "60000".into()));
        s.env.push(("HC_STARTED_MS".into(), "100".into()));
        let gate = s.root.join("finish");
        let finished = s.root.join("finished");
        template(
            &s,
            "worker",
            &format!(
                r#"---
command: sh -c 'stty -echo; printf "\033]7501;state=idle\033\\"; read -r task; while [ ! -f "{}" ]; do sleep 0.01; done; printf "\033]7501;state=done\033\\"; printf "\033]7501;state=idle\033\\"; touch "{}"; sleep 100'
---
"#,
                gate.display(),
                finished.display()
            ),
        );
        let parent = s.json(&["run", "--bg", "sleep", "100"])["address"].as_str().unwrap().to_string();
        let r = s.json(&["run", "--bg", "--parent", &parent, "worker", "first task"]);
        assert_eq!(r["first_message"]["sent"], true, "{r}");
        let child = r["address"].as_str().unwrap();
        let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap();
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
        wait_until("core exited gracefully", || !pid_alive(pid));
        std::fs::write(gate, "").unwrap();
        wait_until("task finished without core", || finished.exists());
        let r = wait_children(&s, &parent, mode, "0.1");
        assert_eq!(r["reason"], "children", "{mode}: {r}");
        assert_eq!(r["children"][0]["ended"], true, "{r}");
        assert_eq!(r["children"][0]["status"], "idle", "{r}");
        assert_eq!(s.json(&["get", child])["screen"], "exact");
    }
}

#[test]
fn children_wait_for_a_sent_first_task_not_startup_idle() {
    for (mode, launch) in [("all", "template"), ("any", "template"), ("all", "task"), ("any", "task")] {
        let s = session();
        let gate = s.root.join("start");
        let finish = s.root.join("finish");
        let command = format!(
            r#"sh -c 'stty -echo; printf "\033]7501;state=idle\033\\"; read -r task; while [ ! -f "{}" ]; do sleep 0.01; done; printf "\033]7501;state=working\033\\"; while [ ! -f "{}" ]; do sleep 0.01; done; printf "\033]7501;state=idle\033\\"; sleep 100'"#,
            gate.display(),
            finish.display()
        );
        template(&s, "worker", &format!("---\ncommand: {command}\n---\n"));
        let parent = s.json(&["run", "--bg", "sh", "-c", "sleep 100"])["address"].as_str().unwrap().to_string();
        let r = match launch {
            "template" => s.json(&["run", "--bg", "--parent", &parent, "worker", "first task"]),
            _ => s.json(&["run", "--bg", "--parent", &parent, "--task", "first task", "--", &command]),
        };
        assert_eq!(r["first_message"]["sent"], true, "{launch}: {r}");
        assert_eq!(r["first_message"]["started"], false, "{r}");
        let child = r["address"].as_str().unwrap();
        let wait = |timeout: &str| wait_children(&s, &parent, mode, timeout);
        let r = wait("0.1");
        assert_eq!(r["reason"], "timeout", "{mode} {launch}: startup idle is not task completion: {r}");
        assert_eq!(r["children"][0]["ended"], false, "{r}");
        std::fs::write(gate, "").unwrap();
        wait_until("first task working", || s.json(&["get", child])["status"]["state"] == "working");
        assert_eq!(wait("0.1")["reason"], "timeout");
        std::fs::write(finish, "").unwrap();
        let r = wait("5");
        assert_eq!(r["reason"], "children", "{r}");
        assert_eq!(r["children"][0]["turn"], 1, "{r}");
        assert_eq!(r["children"][0]["status"], "idle", "{r}");
    }
}

#[test]
fn a_wait_on_one_terminal_waits_for_its_sent_first_task_not_startup_idle() {
    for (caller, startup, task) in [(true, "idle", "working"), (false, "idle", "working"), (false, "done", "done")] {
        let s = session();
        let gate = s.root.join("start");
        let command = format!(
            r#"sh -c 'stty -echo; printf "\033]7501;state={startup}\033\\"; read -r task; while [ ! -f "{}" ]; do sleep 0.01; done; printf "\033]7501;state={task}\033\\"; printf "\033]7501;state=done\033\\"; sleep 100'"#,
            gate.display()
        );
        let parent = s.json(&["run", "--bg", "sh", "-c", "sleep 100"])["address"].as_str().unwrap().to_string();
        let r = s.json(&["run", "--bg", "--parent", &parent, "--task", "first task", "--", &command]);
        assert_eq!(r["first_message"]["sent"], true, "{r}");
        let child = r["address"].as_str().unwrap().to_string();
        let wait_cmd = |timeout: &str| {
            let mut cmd = s.cmd();
            if caller {
                cmd.env("HC_TERMINAL_ID", &parent);
            } else {
                cmd.env_remove("HC_TERMINAL_ID");
            }
            cmd.args(["--json", "wait", &child, "--timeout", timeout]);
            cmd
        };
        let answer =
            |mut cmd: std::process::Command| serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap();
        let wait = |timeout: &str| answer(wait_cmd(timeout));
        let r = wait("0.1");
        assert_eq!(r["reason"], "timeout", "caller {caller}: startup {startup} is not the task's end: {r}");
        let held = wait_cmd("5");
        let waiting = std::thread::spawn(move || answer(held));
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(&gate, "").unwrap();
        let r = waiting.join().unwrap();
        assert_eq!(r["reason"], "status", "caller {caller}: {r}");
        assert_eq!(r["status"], "done", "{r}");
        assert_eq!(wait("0.1")["reason"], "status", "caller {caller}: a finished task leaves nothing to wait for");
    }
}

#[test]
fn a_wait_on_a_launch_task_that_exits_while_working_answers_exit() {
    let s = session();
    let gate = s.root.join("start");
    let command = format!(
        r#"sh -c 'stty -echo; printf "\033]7501;state=idle\033\\"; read -r task; printf "\033]7501;state=working\033\\"; while [ ! -f "{}" ]; do sleep 0.01; done; exit 3'"#,
        gate.display()
    );
    let r = s.json(&["run", "--bg", "--task", "first task", "--", &command]);
    assert_eq!(r["first_message"]["sent"], true, "{r}");
    let child = r["address"].as_str().unwrap().to_string();
    wait_until("the task working", || s.json(&["get", &child])["status"]["state"] == "working");
    let waiting = {
        let mut cmd = s.cmd();
        cmd.env_remove("HC_TERMINAL_ID").args(["--json", "wait", &child, "--timeout", "5"]);
        std::thread::spawn(move || serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap())
    };
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&gate, "").unwrap();
    let r = waiting.join().unwrap();
    assert_eq!(r["reason"], "exit", "{r}");
    assert_eq!(r["exit_code"], 3, "{r}");
}

/// Antigravity 1.5.30's first two reports, 15 ms apart: a login block, then idle.
const ANTIGRAVITY_START: &str =
    "r state=blocked:kind=auth:app=antigravity:msg=U2lnbiBpbiByZXF1aXJlZA==; r state=idle:app=antigravity";

#[test]
fn a_task_goes_to_any_program_on_its_first_idle_or_done_report() {
    let s = session();
    let r = s.json(&["run", "--bg", "--task", "review x", "--", ECHO_AGENT]);
    assert_eq!(
        (r["first_message"]["sent"].as_bool(), r["first_message"]["started"].as_bool()),
        (Some(true), Some(true))
    );
    let t = r["address"].as_str().unwrap().to_string();
    wait_until("task typed", || text(&s, &t).contains("got:review x"));

    let late = script(&s, "stty -echo; r state=working; r state=done; read -r l; echo got:$l; sleep 100");
    let r = s.json(&["run", "--bg", "--task", "late", "--", "sh", "-c", &late]);
    assert_eq!(r["first_message"]["sent"], true, "a working report first only delays it: {r}");
    let t = r["address"].as_str().unwrap().to_string();
    wait_until("late task typed", || text(&s, &t).contains("got:late"));

    let flicker = script(&s, &format!("stty -echo; {ANTIGRAVITY_START}; read -r l; echo got:$l; sleep 100"));
    let r = s.json(&["run", "--bg", "--task", "flicker", "--", "sh", "-c", &flicker]);
    assert_eq!(r["first_message"]["sent"], true, "a block that ends at once only delays it: {r}");
    let t = r["address"].as_str().unwrap().to_string();
    wait_until("flicker task typed", || text(&s, &t).contains("got:flicker"));

    let late = "r state=idle; r state=blocked:kind=auth; sleep 0.1; r state=idle";
    let flicker = script(&s, &format!("stty -echo; {late}; read -r l; echo got:$l; sleep 100"));
    let r = s.json(&["run", "--bg", "--task", "late flicker", "--", "sh", "-c", &flicker]);
    assert_eq!(r["first_message"]["sent"], true, "a block held after idle only delays it: {r}");

    let held = [
        ("blocked", true, "r state=blocked; read -r l; echo got:$l; sleep 100"),
        ("not_ready", false, "r state=working; read -r l; echo got:$l; sleep 100"),
        ("not_ready", true, "r state=error; read -r l; echo got:$l; sleep 100"),
        ("not_ready", true, "exit 3"),
        ("no_status", false, "echo Trust this folder?; read -r l; echo got:$l; sleep 100"),
    ];
    for (kind, at_once, body) in held {
        let program = script(&s, &format!("stty -echo; {body}"));
        let started = std::time::Instant::now();
        let r = s.json(&["run", "--bg", "--task", "go", "--", "sh", "-c", &program]);
        assert_eq!(
            started.elapsed() < Duration::from_millis(1000),
            at_once,
            "answered before the ready timeout: {body}"
        );
        assert_eq!(
            (r["first_message"]["sent"].as_bool(), r["first_message"]["kind"].as_str()),
            (Some(false), Some(kind)),
            "{body}: {r}"
        );
        assert!(r["first_message"]["reason"].as_str().is_some_and(|why| !why.is_empty()), "{r}");
        let t = r["address"].as_str().unwrap().to_string();
        assert_eq!(s.json(&["get", &t])["first_message"]["kind"], kind, "kept for later: {body}");
        if body != "exit 3" {
            assert!(!text(&s, &t).contains("got:"), "nothing typed: {body}");
        }
    }

    template(&s, "reviewer", &format!("---\ncommand: {ECHO_AGENT}\n---\nYou review code.\n"));
    let (_, err) = s.err(&["run", "--bg", "--task", "a", "reviewer", "b"]);
    assert_eq!(err["error"]["kind"], "invalid_params", "{err}");
    let (_, err) = s.err(&["run", "--bg", "--task", " ", "--", ECHO_AGENT]);
    assert_eq!(err["error"]["kind"], "invalid_params", "a blank task: {err}");
    let r = s.json(&["run", "--bg", "--task", "review y", "reviewer"]);
    let t = r["address"].as_str().unwrap().to_string();
    assert_eq!(r["first_message"]["sent"], true, "{r}");
    wait_until("template body and task", || {
        let t = text(&s, &t);
        t.contains("got:You review code.") && t.contains("got:review y")
    });
}

#[test]
fn a_template_starts_its_command_and_sends_body_and_prompt_first() {
    let s = session();
    template(
        &s,
        "reviewer",
        &format!(
            "---\nname: reviewer\ndescription: Read-only code review.\ncommand: {ECHO_AGENT}\n---\nYou review code.\nBe brief.\n"
        ),
    );
    let r = s.json(&["run", "--bg", "reviewer", "review src/relay.rs"]);
    let t = r["address"].as_str().unwrap().to_string();
    assert_eq!(r["template"], "reviewer");
    assert_eq!(
        (r["first_message"]["sent"].as_bool(), r["first_message"]["started"].as_bool()),
        (Some(true), Some(true))
    );
    wait_until("first message", || {
        let t = text(&s, &t);
        t.contains("got:You review code.") && t.contains("got:Be brief.") && t.contains("got:review src/relay.rs")
    });
    assert_eq!(s.json(&["get", &t])["template"], "reviewer");

    let list = s.json(&["templates"]);
    assert_eq!(list["templates"][0]["name"], "reviewer");
    assert_eq!(list["templates"][0]["description"], "Read-only code review.");
}

#[test]
fn an_agent_starting_a_worker_tells_it_who_asked_and_how_to_answer() {
    let s = session();
    template(&s, "reviewer", &format!("---\ndescription: r\ncommand: {ECHO_AGENT}\n---\nYou review code.\n"));
    let boss =
        s.json(&["run", "--bg", "--name", "boss", "sh", "-c", r#"printf '\033]7501;state=idle\033\\'; sleep 100"#]);
    let boss = boss["address"].as_str().unwrap().to_string();
    wait_until("boss reported", || s.json(&["get", &boss])["reported"] == true);
    let out = s.cmd().env("HC_TERMINAL_ID", &boss).args(["run", "--bg", "reviewer", "review x"]).output().unwrap();
    let t: Value = serde_json::from_slice(&out.stdout).unwrap();
    let t = t["address"].as_str().unwrap().to_string();
    let open = format!("got:<hc from=\"{boss} boss\" reach=\"hc send {boss} when done or stuck\">You review code.");
    wait_until("tagged first message", || {
        let text = text(&s, &t);
        text.contains(&open) && text.contains("got:review x</hc>")
    });
}

#[test]
fn hc_flags_after_a_template_task_are_still_hcs() {
    let s = session();
    template(&s, "reviewer", &format!("---\ndescription: r\ncommand: {ECHO_AGENT}\n---\n"));
    let cwd = s.root.display().to_string();
    let r =
        s.json(&["run", "--bg", "--cwd", &cwd, "reviewer", "review x", "--name", "r1", "--label=k=v", "--no-notify"]);
    assert_eq!((r["name"].as_str(), r["first_message"]["sent"].as_bool()), (Some("r1"), Some(true)));
    let got = s.json(&["get", "r1"]);
    assert_eq!((got["labels"]["k"].as_str(), got["notify"].as_bool()), (Some("v"), Some(false)));
    assert_eq!(got["cwd"], cwd.as_str(), "flags before the template stay too");
    wait_until("task", || text(&s, "r1").contains("got:review x"));
    let r = s.json(&["run", "--bg", "reviewer", "--task", "review z", "--name", "r3"]);
    assert_eq!(r["first_message"]["sent"], true, "{r}");
    wait_until("--task after the template", || text(&s, "r3").contains("got:review z"));
    let (code, _) = s.err(&["run", "--bg", "--task", "a", "reviewer", "--task", "b"]);
    assert_eq!(code, 2, "two tasks");
    assert!(!text(&s, "r1").contains("--name"), "{}", text(&s, "r1"));
    // A flag after the task without its value is a mistake, not a program to run.
    let (code, err) = s.err(&["run", "--bg", "reviewer", "review x", "--name"]);
    assert_eq!((code, err["error"]["kind"].as_str()), (2, Some("usage")), "{err}");
    let (code, _) = s.err(&["run", "--bg", "--no-parent", "reviewer", "review x", "--parent", "t1"]);
    assert_eq!(code, 2, "conflicting flags on both sides");
    // A program's own arguments stay its own.
    let p = s.json(&["run", "--bg", "sh", "-c", "echo args:$*; sleep 100", "sh", "--name", "x"])["address"]
        .as_str()
        .unwrap()
        .to_string();
    wait_until("program args", || text(&s, &p).contains("args:--name x"));
    // --json after the task, in a terminal (where output is for people by default).
    let line = format!("{} run --bg reviewer 'review y' --name r2 --json; sleep 100", s.bin.display());
    let caller = s.json(&["run", "--bg", "sh", "-c", &line])["address"].as_str().unwrap().to_string();
    wait_until("json printed", || text(&s, &caller).contains("\"address\""));
}

#[test]
fn templates_are_read_fresh_and_programs_still_run_by_name() {
    let s = session();
    // Commands are shell lines: leading VAR=value assignments work.
    template(&s, "echo", "---\ndescription: one\ncommand: V=first-version sh -c 'echo got-$V; sleep 100'\n---\n");
    let a = s.json(&["run", "--bg", "echo"])["address"].as_str().unwrap().to_string();
    template(&s, "echo", "---\ndescription: two\ncommand: sh -c 'echo second-version; sleep 100'\n---\n");
    let b = s.json(&["run", "--bg", "echo"])["address"].as_str().unwrap().to_string();
    wait_until("versions", || text(&s, &a).contains("got-first-version") && text(&s, &b).contains("second-version"));
    assert_eq!(s.json(&["templates"])["templates"][0]["description"], "two");

    // Not a template: a plain program, as before.
    let plain = s.json(&["run", "--bg", "sh", "-c", "echo plain; sleep 100"]);
    assert!(plain["template"].is_null());
}

#[test]
fn the_first_message_waits_for_the_agent_to_be_ready() {
    let s = session();
    // Never reports status: by default nothing is typed (it could be a dialog).
    template(
        &s,
        "mute",
        "---\ncommand: sh -c 'stty -echo; echo Trust this folder?; read -r l; echo got:$l; sleep 100'\n---\nhello\n",
    );
    let r = s.json(&["run", "--bg", "mute", "go"]);
    assert_eq!(r["first_message"]["sent"], false);
    assert!(r["first_message"]["reason"].as_str().unwrap().contains("never reported"));
    let t = r["address"].as_str().unwrap().to_string();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!text(&s, &t).contains("got:"));
    assert_eq!(s.json(&["get", &t])["state"], "live");

    // An agent without status can opt into "ready when output goes quiet".
    template(
        &s,
        "quiet",
        "---\nready: quiet\ncommand: sh -c 'stty -echo; echo banner; while read -r l; do echo got:$l; done'\n---\nhello\n",
    );
    let r = s.json(&["run", "--bg", "quiet", "go"]);
    assert_eq!(r["first_message"]["sent"], true);
    let t = r["address"].as_str().unwrap().to_string();
    wait_until("sent after quiet", || text(&s, &t).contains("got:go"));

    // A program that exits before it is ready, even one removed at exit, says so.
    template(&s, "broken", "---\ncommand: sh -c 'exit 3'\n---\nhello\n");
    let r = s.json(&["run", "--bg", "--rm", "broken", "go"]);
    assert!(r["first_message"]["reason"].as_str().unwrap_or("").contains("exited"), "{r}");

    // Output that never goes quiet: not ready, nothing typed.
    template(
        &s,
        "noisy",
        "---\nready: quiet\ncommand: sh -c 'stty -echo; while :; do echo tick; sleep 0.1; done'\n---\nhello\n",
    );
    let r = s.json(&["run", "--bg", "noisy", "go"]);
    assert_eq!(r["first_message"]["sent"], false, "{r}");
}

#[test]
fn a_template_can_override_how_messages_are_submitted() {
    let s = session();
    template(
        &s,
        "tabby",
        &format!(
            "---\nsubmit: tab\nstop: ctrl+g\npaste_gap_ms: 50\ncommand: printf '\\033]7501;state=idle\\033\\\\'; {BYTES}\n---\n"
        ),
    );
    let r = s.json(&["run", "--bg", "tabby", "x"]);
    let t = r["address"].as_str().unwrap().to_string();
    wait_until("submitted with tab", || {
        let bytes: Vec<String> = text(&s, &t).split_whitespace().map(String::from).collect();
        bytes.ends_with(&["78".to_string(), "09".to_string()])
    });
    s.json(&["interrupt", &t]);
    wait_until("stopped with its own key", || text(&s, &t).split_whitespace().last() == Some("07"));
    let (code, err) = s.err(&["run", "--bg", "nosuch-template-or-program"]);
    assert_eq!((code, err["error"]["kind"].as_str()), (1, Some("spawn_failed")));
    let _: Value = s.json(&["templates"]);
}

#[test]
fn a_child_its_parent_kills_does_not_answer_a_children_wait_already_pending() {
    let s = session();
    let parent = s.json(&["run", "--bg", "sleep", "100"])["address"].as_str().unwrap().to_string();
    let child =
        s.json(&["run", "--bg", "--rm", "--parent", &parent, "sleep", "100"])["address"].as_str().unwrap().to_string();
    s.json(&["run", "--bg", "--parent", &parent, "sleep", "100"]);
    std::thread::scope(|scope| {
        let pending = scope.spawn(|| wait_children(&s, &parent, "any", "1"));
        std::thread::sleep(Duration::from_millis(300));
        let out = s.cmd().env("HC_TERMINAL_ID", &parent).args(["--json", "kill", &child]).output().unwrap();
        let killed: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(killed["reason"], "killed", "the kill reports what it ended: {killed}");
        let r = pending.join().unwrap();
        assert_eq!(r["reason"], "timeout", "the parent's own kill is no news to it: {r}");
    });
    assert_eq!(s.err(&["get", &child]).1["error"]["kind"], "not_found", "--rm: gone once it ended");
}
