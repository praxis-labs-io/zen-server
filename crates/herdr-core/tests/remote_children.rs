#![cfg(unix)] // Windows: tests/windows.rs
//! Parents here with children on another machine: reaching, reporting and ending together.

mod common;

use common::*;
use serde_json::{Value, json};
use std::io::Write;

#[test]
fn a_first_foreground_remote_child_can_reach_only_its_parent() {
    let (rohan, s) = with_rohan();
    let parent = run(&s, &["sleep", "100"]);
    let unrelated = run(&s, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    let probe = format!("{BIN} --json get {core_id}/{parent}");
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &parent)
        .args(["--json", "run", "--on", "rohan", "--no-notify", "sh", "-c", &probe])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["wait"]["exit_code"], 0, "{result}");
    assert!(result["output"].as_str().unwrap().contains("\"state\":\"live\""), "{result}");
    let (_, denied) = rohan.err(&["--json", "get", &format!("{core_id}/{unrelated}")]);
    assert_eq!(denied["error"]["kind"], "denied", "{denied}");
}

#[test]
fn failed_or_detached_remote_runs_do_not_grant_access_to_the_caller() {
    let (rohan, s) = with_rohan();
    let remote_parent = run(&rohan, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    for args in [
        vec!["--no-parent", "true"],
        vec!["--parent", &remote_parent, "true"],
        vec!["missing-program-for-callback-test"],
    ] {
        let parent = run(&s, &["sleep", "100"]);
        let out = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "run", "--on", "rohan", "--no-notify"])
            .args(&args)
            .output()
            .unwrap();
        if args.len() == 1 {
            assert!(!out.status.success());
            let error: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(error["error"]["kind"], "spawn_failed", "{error}");
        } else {
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let result: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                result["parent"],
                if args[0] == "--parent" { json!(format!("rohan/{remote_parent}")) } else { Value::Null },
                "{result}"
            );
        }
        let (_, denied) = rohan.err(&["--json", "get", &format!("{core_id}/{parent}")]);
        assert_eq!(denied["error"]["kind"], "denied", "{denied}");
    }
}

#[test]
fn a_failed_remote_launch_preserves_a_concurrent_and_then_established_grant() {
    let (rohan, s) = with_rohan();
    let parent = run(&s, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    let address = format!("{core_id}/{parent}");
    let probe = script(&rohan, &format!("w release; {BIN} --json get {address}"));
    let mut command = s.cmd();
    command.env("HC_TERMINAL_ID", &parent).args(["--json", "run", "--on", "rohan", "--no-notify", "sh", "-c", &probe]);
    let foreground = std::thread::spawn(move || command.output().unwrap());
    wait_until("remote child started", || !addresses(&rohan.json(&["ls"])).is_empty());
    for pending in [true, false] {
        let failed = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "run", "--on", "rohan", "missing-program-for-callback-test"])
            .output()
            .unwrap();
        assert!(!failed.status.success());
        assert_eq!(rohan.json(&["get", &address])["state"], "live");
        if pending {
            touch(&rohan, "release");
            wait_until("foreground run completes", || foreground.is_finished());
        }
    }
    let out = foreground.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["wait"]["exit_code"], 0, "{result}");
}

#[test]
fn a_child_on_another_machine_reports_back_to_its_parent() {
    let (rohan, s) = with_rohan_env(&[("HC_QUIET_MS", "0")]);
    let (parent, child) = parent_with_child_on_rohan(&s, &[], &script(&s, "r state=working; w go; exit 3"));
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    assert!(parent_there.ends_with(&format!("/{parent}")), "{parent_there}");

    let said = rohan.cmd().env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "hi-parent"]).output().unwrap();
    assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stderr));
    wait_until("the child's message", || text(&s, &parent).contains(&format!("<hc from=\"{child}\">hi-parent</hc>")));

    let other = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    let prefix = parent_there.split('/').next().unwrap();
    let (_, refused) = rohan.err(&["--json", "send", &format!("{prefix}/{other}"), "x"]);
    assert_eq!(refused["error"]["kind"], "denied", "only its parents: {refused}");

    touch(&s, "go");
    wait_until("the exit note", || {
        text(&s, &parent).contains(&format!("<hc>{child} exited (exit 3). Read: hc read {child}</hc>"))
    });
}

/// A local core and `rohan`, each added to the other as a machine (`rohan`
/// calls it `desk`), both connected. Rohan starts first with its own way to
/// desk, and the local core stops first; remove `desk` on rohan before they
/// stop, or it dials a stopped desk back up.
fn added_each_other() -> (Session, Session) {
    let (mut rohan, mut s) = (Session::new(), Session::new());
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    rohan.env.push(fake_ssh(&rohan, &[("desk", &s)]));
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);
    rohan.json(&["machine", "add", "desk"]);
    wait_until("both connected", || {
        [&s, &rohan].iter().all(|s| s.json(&["machine", "ls"])["machines"][0]["state"] == "connected")
    });
    (rohan, s)
}

#[test]
fn machines_that_added_each_other_name_a_caller_as_their_machine_list_does() {
    let (rohan, s) = added_each_other();
    // Both cores call themselves by this host's name, so neither goes by its own name on the other.
    let lead = run(&s, &["--name", "lead", "sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("the parent reports", || get(&s, &lead)["reported"] == true);
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &lead)
        .args(["--json", "run", "--bg", "--on", "rohan", "--name", "kid", "--task", "go"])
        .args(["sh", "-c", &script(&s, "r state=idle; cat")])
        .output()
        .unwrap();
    let started: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    let child = started["address"].as_str().unwrap().to_string();
    assert_eq!(get(&s, &child)["parent"], lead.as_str(), "the parent is still its own here");
    let parent_there = format!("desk/{lead}");
    let task = format!("<hc from=\"{parent_there} lead\" reach=\"hc send {parent_there} when done or stuck\">go</hc>");
    wait_until("the task", || text(&rohan, "t1").contains(&task));

    let said = rohan.cmd().env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "hi-parent"]).output().unwrap();
    assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stderr));
    wait_until("the child's message", || text(&s, &lead).contains(&format!("<hc from=\"{child} kid\">hi-parent</hc>")));
    rohan.json(&["machine", "rm", "desk"]); // else it dials a stopped desk back up
}

#[test]
fn a_task_from_a_machine_that_cannot_be_answered_says_no_way_to_answer() {
    let (rohan, s) = with_rohan();
    let lead = run(&s, &["--name", "lead", "sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("the lead reports", || get(&s, &lead)["reported"] == true);
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &lead)
        .args(["--json", "run", "--bg", "--on", "rohan", "--no-parent", "--task", "go"])
        .args(["sh", "-c", &script(&s, "r state=idle; cat")])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    wait_until("the task", || text(&rohan, "t1").contains(&format!("/{lead} lead\">go</hc>")));
    assert!(!text(&rohan, "t1").contains("reach="), "rohan may not send to a lead that is no parent there");
}

#[test]
fn a_send_from_a_plain_shell_on_another_machine_arrives_as_is() {
    let (_rohan, s) = with_rohan();
    let agent = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("the agent reports", || get(&s, &agent)["reported"] == true);
    s.json(&["send", &agent, "hello-plain"]);
    wait_until("the text", || text(&s, &agent).contains("hello-plain"));
    assert!(!text(&s, &agent).contains("<hc"), "a shell is not an agent: {}", text(&s, &agent));
}

#[test]
fn a_remote_templates_readiness_wait_leaves_its_child_able_to_report_back() {
    let mut rohan = Session::new();
    rohan.env.extend(
        [("HC_READY_MS", "3000"), ("HC_STARTED_MS", "100"), ("HC_QUIET_MS", "0"), ("HC_HEARTBEAT_MS", "100")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.extend(
        [("HC_READY_MS", "3000"), ("HC_STARTED_MS", "0"), ("HC_QUIET_MS", "0"), ("HC_HEARTBEAT_MS", "100")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    // Readiness must exceed the base call timeout, with room for normal scheduling gaps.
    std::fs::write(config, "machine_timeout = 2\n").unwrap();
    let templates = rohan.root.join("config/herdr-core/templates");
    std::fs::create_dir_all(&templates).unwrap();
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("parent reported", || get(&s, &parent)["reported"] == true);

    for (name, command, sent) in [
        ("mute", "stty -echo; cat", false),
        ("slow", "stty -echo; sleep 1; printf \"\\033]7501;state=idle\\033\\\\\"; cat", true),
    ] {
        std::fs::write(templates.join(format!("{name}.md")), format!("---\ncommand: sh -c '{command}'\n---\nhello\n"))
            .unwrap();
        let out = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "run", "--bg", "--on", "rohan", name, "task"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let started: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(started["first_message"]["sent"], sent, "{started}");
        if !sent {
            assert!(started["first_message"]["reason"].as_str().unwrap().contains("never reported"), "{started}");
        }
        let child = started["address"].as_str().unwrap();
        let local = child.strip_prefix("rohan/").unwrap();
        let parent_there = get(&rohan, local)["parent"].as_str().unwrap().to_string();
        let said = rohan.cmd().env("HC_TERMINAL_ID", local).args(["send", &parent_there, name]).output().unwrap();
        assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stderr));
        wait_until("child reports back", || {
            text(&s, &parent).contains(&format!("<hc from=\"{child} {name}\">{name}</hc>"))
        });
    }
}

#[test]
fn waiting_on_children_counts_the_ones_on_other_machines() {
    let (rohan, s) = with_rohan();
    // `--no-notify`: its stop stays news for a wait, not a note.
    let (parent, child) =
        parent_with_child_on_rohan(&s, &["--no-notify"], &script(&s, "r state=working; w go; r state=idle; sleep 100"));
    let wait = |mode: &str, timeout: &str| {
        let out = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "wait", "--children", mode, "--timeout", timeout])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
    };
    let still = wait("all", "0.5");
    assert_eq!((&still["ended"], &still["children"][0]["terminal"]), (&json!(false), &json!(child)), "{still}");

    touch(&s, "go");
    wait_until("it stopped there", || get(&rohan, "t1")["status"]["state"] == "idle");
    let any = wait("any", "10");
    assert_eq!(
        (&any["ended"], &any["terminal"], &any["children"][0]["terminal"]),
        (&json!(true), &json!(parent), &json!(child)),
        "{any}"
    );
    let all = wait("all", "10");
    assert_eq!((&all["ended"], &all["children"][0]["status"]), (&json!(true), &json!("idle")), "{all}");
}

#[test]
fn waiting_on_children_counts_the_ones_on_a_machine_that_added_this_one_too() {
    let (rohan, s) = added_each_other();
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("the parent reports", || get(&s, &parent)["reported"] == true);
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &parent)
        .args(["--json", "run", "--bg", "--on", "rohan", "--no-notify"])
        .args(["sh", "-c", &script(&s, "r state=working; w go; r state=idle; sleep 100")])
        .output()
        .unwrap();
    let started: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    let child = started["address"].as_str().unwrap().to_string();
    touch(&s, "go");
    wait_until("it stopped there", || get(&rohan, "t1")["status"]["state"] == "idle");
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &parent)
        .args(["--json", "wait", "--children", "any", "--timeout", "5"])
        .output()
        .unwrap();
    let any: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!((&any["ended"], &any["children"][0]["terminal"]), (&json!(true), &json!(child)), "{any}");
    rohan.json(&["kill", "t1"]);
    rohan.json(&["machine", "rm", "desk"]);
}

#[test]
fn a_child_there_that_reported_to_its_parent_stops_without_a_note() {
    let (rohan, s) = with_rohan_env(&[("HC_QUIET_MS", "0")]);
    let body = "r state=working; w go; r state=done; w again; r state=working; w end; r state=idle; sleep 100";
    let (parent, child) = parent_with_child_on_rohan(&s, &[], &script(&s, body));
    let local = child.strip_prefix("rohan/").unwrap();
    wait_until("working there", || get(&rohan, local)["status"]["state"] == "working");
    let parent_there = get(&rohan, local)["parent"].as_str().unwrap().to_string();
    let said = rohan.cmd().env("HC_TERMINAL_ID", local).args(["send", &parent_there, "my result"]).output().unwrap();
    assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stderr));
    wait_until("the result", || text(&s, &parent).contains("my result"));
    touch(&s, "go");
    wait_until("done there", || get(&rohan, local)["status"]["state"] == "done");
    touch(&s, "again");
    wait_until("working again there", || get(&rohan, local)["status"]["state"] == "working");
    touch(&s, "end");
    // A silent turn after it: its stop note marks where the reported one would have shown.
    wait_until("the silent turn's stop note", || text(&s, &parent).contains(&format!("{child} stopped (idle)")));
    assert!(!text(&s, &parent).contains("stopped (done)"), "the reported turn's end was news: {}", text(&s, &parent));
}

#[test]
fn a_child_ends_with_its_parent_on_another_machine_too() {
    let (rohan, s) = with_rohan();
    // `--rm`: the parent is forgotten at once, but its children there still hear.
    let parent = run(&s, &["--rm", "sh", "-c", &script(&s, "r state=idle; w go")]);
    let out =
        s.cmd().env("HC_TERMINAL_ID", &parent).args(["run", "--bg", "--on", "rohan", "sleep", "100"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    touch(&s, "go");
    wait_until("the child there ended", || get(&rohan, "t1")["state"] == "finished");
}

#[test]
fn a_child_ends_with_its_parent_when_the_machines_added_each_other() {
    let (rohan, s) = added_each_other();
    let parent = run(&s, &["sh", "-c", &script(&s, "w go")]);
    for flags in [&[][..], &["--outlive-parent"]] {
        let out = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["run", "--bg", "--on", "rohan"])
            .args(flags)
            .args(["sleep", "100"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    touch(&s, "go");
    wait_until("the child there ended", || get(&rohan, "t1")["state"] == "finished");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(get(&rohan, "t2")["state"], "live", "--outlive-parent keeps running");
    rohan.json(&["kill", "t2"]);
    rohan.json(&["machine", "rm", "desk"]);
}

#[test]
fn a_child_on_another_machine_told_to_outlive_its_parent_stays() {
    let (rohan, s) = with_rohan();
    let (parent, stays) = parent_with_child_on_rohan(&s, &[], "sleep 100");
    let out =
        s.cmd().env("HC_TERMINAL_ID", &parent).args(["run", "--bg", "--on", "rohan", "sleep", "100"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"terminal": stays}));
    let told = s.json(&["outlive-parent", &stays]);
    assert_eq!((&told["address"], &told["die_with_parent"]), (&json!(stays), &json!(false)), "{told}");
    let event = next_event(&mut events, |m| m["params"]["type"] == "die_with_parent");
    assert_eq!(event["params"]["data"], json!({"die_with_parent": false}), "{event}");
    let snapshot = s.connect().call(1, "events.subscribe", json!({"terminal": stays}));
    assert_eq!(snapshot["result"]["terminals"][0]["die_with_parent"], false, "{snapshot}");
    s.json(&["kill", &parent]);
    wait_until("the other child there ended", || get(&rohan, "t2")["state"] == "finished");
    assert_eq!(get(&rohan, "t1")["state"], "live");
}

#[test]
fn a_child_on_another_machine_told_to_end_with_its_parent_again_does() {
    let (rohan, s) = with_rohan();
    let (parent, child) = parent_with_child_on_rohan(&s, &["--outlive-parent"], "sleep 100");
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"terminal": child}));
    let told = s.json(&["end-with-parent", &child]);
    assert_eq!((&told["address"], &told["die_with_parent"]), (&json!(child), &json!(true)), "{told}");
    let event = next_event(&mut events, |m| m["params"]["type"] == "die_with_parent");
    assert_eq!(event["params"]["data"], json!({"die_with_parent": true}), "{event}");
    s.json(&["kill", &parent]);
    wait_until("the child there ended", || get(&rohan, "t1")["state"] == "finished");
}

#[test]
fn a_child_whose_parent_on_another_machine_ended_is_not_told_it_will_end_with_it() {
    let (rohan, s) = with_rohan();
    let (parent, child) = parent_with_child_on_rohan(&s, &["--outlive-parent"], "sleep 100");
    s.json(&["kill", &parent]);
    for removed in [false, true] {
        if removed {
            s.json(&["rm", &parent]);
        }
        let (_, refused) = s.err(&["--json", "end-with-parent", &child]);
        assert_eq!(refused["error"]["kind"], "unavailable", "{refused}");
        assert!(refused["error"]["message"].as_str().unwrap().contains("has ended"), "{refused}");
    }
    let kept = get(&rohan, "t1");
    assert_eq!((&kept["state"], &kept["die_with_parent"]), (&json!("live"), &json!(false)), "{kept}");
}

#[test]
fn a_child_whose_parents_machine_cannot_be_asked_is_not_told_it_will_end_with_it() {
    let (rohan, s) = with_rohan();
    let (parent, _) = parent_with_child_on_rohan(&s, &["--outlive-parent"], "sleep 100");
    let out =
        s.cmd().env("HC_TERMINAL_ID", &parent).args(["run", "--bg", "--on", "rohan", "sleep", "100"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    s.json(&["machine", "rm", "rohan"]);
    wait_until("rohan saw the line close", || {
        String::from_utf8_lossy(&rohan.hc(&["get", &parent_there]).stderr).contains("is not connected")
    });
    let (_, refused) = rohan.err(&["--json", "end-with-parent", "t1"]);
    assert_eq!(refused["error"]["kind"], "unavailable", "{refused}");
    let why = refused["error"]["message"].as_str().unwrap();
    assert!(why.contains("cannot ask") && why.contains("is not connected"), "{refused}");
    let kept = get(&rohan, "t1");
    assert_eq!((&kept["state"], &kept["die_with_parent"]), (&json!("live"), &json!(false)), "{kept}");
    let told = rohan.json(&["end-with-parent", "t2"]);
    assert_eq!(told["die_with_parent"], true, "one that already does needs no answer: {told}");
}

struct PausedCore(i32);

impl Drop for PausedCore {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGCONT) };
    }
}

#[test]
fn a_caller_that_gave_up_does_not_have_the_child_end_with_its_parent_later() {
    let (rohan, s) = with_rohan();
    parent_with_child_on_rohan(&s, &["--outlive-parent"], "sleep 100");
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let paused = PausedCore(pid);
    let request =
        json!({"jsonrpc": "2.0", "id": 1, "method": "terminal.end_with_parent", "params": {"terminal": "t1"}});
    writeln!(rohan.connect().writer, "{request}").unwrap();
    let mut caller = common::framed::Framed::open(&rohan);
    let mut send = |message: Value| caller.send(0, herdr_core::wire::DATA, message.to_string().as_bytes());
    send(json!({"jsonrpc": "2.0", "id": 42, "method": "terminal.end_with_parent", "params": {"terminal": "t1"}}));
    send(json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 42}}));
    caller.call("server.status", json!({}));
    drop(paused);
    let (_, _, reply) = caller.read(std::time::Duration::from_secs(5)).expect("the cancelled call is answered");
    let reply: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!((&reply["id"], &reply["error"]["data"]["kind"]), (&json!(42), &json!("cancelled")), "{reply}");
    get(&rohan, &parent_there);
    assert_eq!(get(&rohan, "t1")["die_with_parent"], false);
}

#[test]
fn a_caller_on_another_machine_that_gave_up_hears_at_once_that_the_change_may_have_been_made() {
    let (rohan, s) = with_rohan();
    parent_with_child_on_rohan(&s, &["--outlive-parent"], "sleep 100");
    let mut desk = Session::new();
    desk.env.push(fake_ssh(&desk, &[("rohan", &rohan)]));
    desk.json(&["machine", "add", "rohan"]);
    let mut caller = common::framed::Framed::open(&desk);
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let _paused = PausedCore(pid);
    let mut send = |message: Value| caller.send(0, herdr_core::wire::DATA, message.to_string().as_bytes());
    send(json!({"jsonrpc": "2.0", "id": 42, "method": "terminal.end_with_parent", "params": {"terminal": "rohan/t1"}}));
    send(json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 42}}));
    let (_, _, reply) = caller.read(std::time::Duration::from_secs(5)).expect("the cancel is answered");
    let reply: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!((&reply["id"], &reply["error"]["data"]["kind"]), (&json!(42), &json!("cancelled")), "{reply}");
    assert!(reply["error"]["message"].as_str().unwrap().contains("may already have made the change"), "{reply}");
}

#[test]
fn a_child_ends_with_its_parent_after_the_parents_machine_was_renamed() {
    let (rohan, s) = with_rohan();
    let rename = |name: &str| {
        let path = s.root.join("state/herdr-core/test/core.json");
        let mut identity: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        identity["name"] = name.into();
        std::fs::write(&path, identity.to_string()).unwrap();
        s.hc(&["server", "restart"]);
        wait_until("connected again", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    };
    rename("desk");
    let (parent, child) = parent_with_child_on_rohan(&s, &["--no-notify"], &script(&s, "r state=idle; sleep 100"));
    rename("office");
    let any = s
        .cmd()
        .env("HC_TERMINAL_ID", &parent)
        .args(["--json", "wait", "--children", "any", "--timeout", "5"])
        .output()
        .unwrap();
    let any: Value =
        serde_json::from_slice(&any.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&any.stderr)));
    assert_eq!(any["children"][0]["terminal"], child.as_str(), "{any}");
    assert_eq!(get(&rohan, "t1")["parent"], format!("office/{parent}"), "shown by its name there, never its id");
    s.json(&["kill", &parent]);
    wait_until("the child there ended", || get(&rohan, "t1")["state"] == "finished");
}

#[test]
fn a_child_ends_with_a_parent_that_ended_while_the_line_was_down_and_the_core_restarted() {
    let (rohan, s) = with_rohan();
    let parent = run(&s, &["sh", "-c", &script(&s, "w go")]);
    let out =
        s.cmd().env("HC_TERMINAL_ID", &parent).args(["run", "--bg", "--on", "rohan", "sleep", "100"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    touch(&s, "down");
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    touch(&s, "go");
    wait_until("the parent ended", || get(&s, &parent)["state"] == "finished");
    s.hc(&["server", "restart"]);
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("the child there ended", || get(&rohan, "t1")["state"] == "finished");
    let kept = s.root.join("state/herdr-core/test/orphan_notices.json");
    wait_until("the answered notice forgotten", || std::fs::read_to_string(&kept).is_ok_and(|k| k == "{}"));
}

#[test]
fn a_note_made_while_the_line_is_down_arrives_when_it_is_back() {
    let (rohan, s) = with_rohan_env(&[("HC_QUIET_MS", "0")]);
    let (parent, child) = parent_with_child_on_rohan(&s, &[], &script(&s, "r state=working; w go; exit 4"));
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    touch(&s, "go");
    wait_until("it exited there", || get(&rohan, "t1")["state"] == "finished");
    rohan.hc(&["server", "restart"]); // the note is kept across a restart there too
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("the exit note", || text(&s, &parent).contains(&format!("{child} exited (exit 4)")));
}

#[test]
fn a_childs_queued_send_from_another_machine_waits_out_its_parents_block() {
    let (rohan, s) = with_rohan();
    queued_reports_cross_the_line(&rohan, &s);
}

#[test]
fn a_child_can_queue_its_report_when_both_machines_added_each_other() {
    let (rohan, s) = added_each_other();
    queued_reports_cross_the_line(&rohan, &s);
    rohan.json(&["machine", "rm", "desk"]);
}

fn queued_reports_cross_the_line(rohan: &Session, s: &Session) {
    let parent = run(s, &["sh", "-c", &script(s, "r state=blocked:kind=permission; w answered; r state=idle; cat")]);
    wait_until("the parent blocks", || get(s, &parent)["status"]["state"] == "blocked");
    let body = script(s, "r state=working; w done; r state=done; sleep 100");
    for (child, flags, report) in [("t1", &[][..], "my result"), ("t2", &["--if", "working"][..], "rejected report")] {
        let out = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "run", "--bg", "--on", "rohan", "sh", "-c", &body])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let address = format!("rohan/{child}");
        wait_until("the parent's core sees its working child", || {
            let snapshot = s.connect().call(1, "events.subscribe", json!({}));
            snapshot["result"]["terminals"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|t| t["address"] == address && t["status"]["state"] == "working"))
        });
        let record = get(rohan, child);
        let parent_there = record["parent"].as_str().unwrap();
        let out = rohan
            .cmd()
            .env("HC_TERMINAL_ID", child)
            .args(["--json", "send", "--queue"])
            .args(flags)
            .args([parent_there, report])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let r: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(r["queued"], true, "{r}");
    }
    touch(s, "done");
    wait_until("both children stop while their reports are held", || {
        ["t1", "t2"].into_iter().all(|child| get(rohan, child)["status"]["state"] == "done")
    });
    assert!(!text(s, &parent).contains("my result"), "typed into the dialog");
    touch(s, "answered");
    wait_until("the good report and the rejected report's stop note go in", || {
        let screen = text(s, &parent);
        assert!(!screen.contains("rohan/t1 stopped (done)"), "the reported turn got a note: {screen}");
        assert!(!screen.contains("rejected report"), "the rejected report went in: {screen}");
        screen.contains("my result") && screen.contains("rohan/t2 stopped (done)")
    });
}

#[test]
fn a_child_on_another_machine_its_parent_kills_does_not_answer_a_children_wait_already_pending() {
    let (_rohan, s) = with_rohan();
    let (parent, child) = parent_with_child_on_rohan(&s, &["--no-notify"], "sleep 100");
    let as_parent = |args: &[&str]| -> Value {
        let out = s.cmd().env("HC_TERMINAL_ID", &parent).args(args).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
    };
    as_parent(&["--json", "run", "--bg", "--on", "rohan", "--no-notify", "sleep", "100"]);
    std::thread::scope(|scope| {
        let pending = scope.spawn(|| as_parent(&["--json", "wait", "--children", "any", "--timeout", "2"]));
        std::thread::sleep(std::time::Duration::from_millis(500));
        as_parent(&["--json", "kill", &child]);
        let r = pending.join().unwrap();
        assert_eq!(r["reason"], "timeout", "the parent's own kill is no news to it: {r}");
    });
    let r = as_parent(&["--json", "wait", "--children", "any", "--timeout", "0.2"]);
    assert_eq!(r["reason"], "timeout", "nor to a later wait: {r}");
}

/// Dials fail once it returns: a message can only come over the lines open before a rename.
fn one_parent_on_two_machines(state: &str) -> (Session, Session, Session, String) {
    let (rohan, desk, mut s) = (Session::new(), Session::new(), Session::new());
    s.env.push(fake_ssh(&s, &[("rohan", &rohan), ("desk", &desk)]));
    s.env.extend([("HC_QUIET_MS", "0"), ("HC_STARTED_MS", "100")].map(|(k, v)| (k.into(), v.into())));
    let parent = run(&s, &["sh", "-c", &script(&s, &format!("r state={state}; cat"))]);
    wait_until("the parent reports", || get(&s, &parent)["reported"] == true);
    for machine in ["rohan", "desk"] {
        s.json(&["machine", "add", machine]);
        let child = script(&s, "r state=working; cat");
        let run = ["--json", "run", "--bg", "--no-notify", "--on", machine, "sh", "-c", &child];
        let out = s.cmd().env("HC_TERMINAL_ID", &parent).args(run).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    touch(&s, "down");
    (rohan, desk, s, parent)
}

fn pass_rohans_name_to_desk(s: &Session) {
    s.json(&["machine", "rename", "rohan", "office"]);
    s.json(&["machine", "rename", "desk", "rohan"]);
}

fn call_from_t1(machine: &Session, id: u64, method: &str, params: Value) -> Value {
    let mut params = params;
    params["caller"] = "t1".into();
    machine.connect().call(id, method, params)
}

#[test]
fn a_message_after_a_rename_names_its_machine_as_it_is_called_now() {
    let (rohan, desk, s, parent) = one_parent_on_two_machines("working");
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    let send = |from: &Session, text: &str| {
        call_from_t1(from, 1, "terminal.send", json!({"terminal": parent_there, "text": text}))
    };
    let arrived = |text: &str| wait_until(text, || self::text(&s, &parent).contains(text));
    assert!(send(&rohan, "before")["error"].is_null());
    arrived("<hc from=\"rohan/t1\">before</hc>");

    pass_rohans_name_to_desk(&s);
    assert!(send(&rohan, "after")["error"].is_null());
    arrived("<hc from=\"office/t1\">after</hc>");
    assert!(send(&desk, "reused")["error"].is_null());
    arrived("<hc from=\"rohan/t1\">reused</hc>");
    assert!(text(&s, &parent).contains("<hc from=\"rohan/t1\">before</hc>"), "a delivered message stays as it was");
    let waited = s.connect().call(1, "terminal.wait", json!({"children": "any", "caller": parent, "timeout": 5}));
    assert_eq!((&waited["result"]["reason"], &waited["result"]["from"]), (&json!("message"), &json!("rohan/t1")));

    s.json(&["send", "office/t1", "to-office"]);
    s.json(&["send", "rohan/t1", "to-desk"]);
    wait_until("both replies", || text(&rohan, "t1").contains("to-office") && text(&desk, "t1").contains("to-desk"));
    assert!(!text(&rohan, "t1").contains("to-desk") && !text(&desk, "t1").contains("to-office"));

    let other = run(&s, &["sleep", "100"]);
    let not_a_parent = parent_there.replace(&format!("/{parent}"), &format!("/{other}"));
    let refused = call_from_t1(&rohan, 1, "terminal.send", json!({"terminal": not_a_parent, "text": "x"}));
    assert_eq!(refused["error"]["data"]["kind"], "denied", "{refused}");
    s.json(&["machine", "rm", "office"]);
    let refused = send(&rohan, "removed");
    assert!(!refused["error"].is_null(), "{refused}");
    assert!(send(&desk, "still-added")["error"].is_null());
    arrived("<hc from=\"rohan/t1\">still-added</hc>");
    assert!(!text(&s, &parent).contains("removed"));
}

#[test]
fn a_message_held_by_a_draft_during_a_rename_names_its_machine_as_it_is_called_now() {
    let (rohan, _desk, s, parent) = one_parent_on_two_machines("idle");
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    let mut person = framed::Viewer::attach(&s, &parent, 80, 24, json!({}));
    person.typed(b"draft");
    let mut there = framed::Framed::open(&rohan);
    let held = json!({"terminal": parent_there, "caller": "t1", "text": "held"});
    let send = json!({"jsonrpc": "2.0", "id": "held", "method": "terminal.send", "params": held});
    there.send(0, herdr_core::wire::DATA, send.to_string().as_bytes());
    let passed = there.call("terminal.get", json!({"terminal": parent_there}));
    assert!(passed["error"].is_null() && there.stash.is_empty(), "the send before it is still held: {passed}");
    pass_rohans_name_to_desk(&s);
    person.typed(b"\r");
    wait_until("the held message", || text(&s, &parent).contains("<hc from=\"office/t1\">held</hc>"));
}

#[test]
fn a_wait_after_a_rename_still_waits_for_the_turn_the_caller_started() {
    let (rohan, _desk, s, _parent) = one_parent_on_two_machines("idle");
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    let sent = call_from_t1(&rohan, 1, "terminal.send", json!({"terminal": parent_there, "text": "go"}));
    assert_eq!(sent["result"]["started"], false, "{sent}");
    pass_rohans_name_to_desk(&s);
    let waited = call_from_t1(&rohan, 1, "terminal.wait", json!({"terminal": parent_there, "timeout": 0.5}));
    assert_eq!(waited["result"]["reason"], "timeout", "{waited}");
}
