#![cfg(unix)] // Windows refuses like Linux, through the same platform call.

mod common;

use common::*;
use serde_json::{Value, json};

fn awake_session() -> (Session, std::path::PathBuf) {
    let mut s = Session::new();
    let battery = s.root.join("battery");
    s.env.push(("HC_BATTERY".into(), battery.display().to_string()));
    s.env.push(("HC_AWAKE_CHECK_MS".into(), "100".into()));
    s.json(&["server", "start"]);
    (s, battery)
}

fn call(s: &Session, method: &str, params: Value) -> Value {
    s.connect().call(1, method, params)
}

#[cfg(target_os = "macos")]
fn asserted_by(s: &Session) -> bool {
    let pid = s.json(&["server", "status"])["pid"].as_u64().unwrap();
    let out = std::process::Command::new("pmset").args(["-g", "assertions"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.contains(&format!("pid {pid}(")) && l.contains("PreventUserIdleSystemSleep"))
}

#[cfg(target_os = "macos")]
#[test]
fn a_hold_keeps_the_mac_awake_until_off_or_its_terminal_exits() {
    let (s, _) = awake_session();
    let t = run(&s, &["sleep", "100"]);
    let held = call(&s, "awake.on", json!({"terminal": t}));
    assert_eq!(held["result"]["holds"][0]["terminal"], t.as_str(), "{held}");
    assert_eq!(get(&s, &t)["awake"], json!({}), "a hold with no time has no end");
    wait_until("the core asserts", || asserted_by(&s));

    let off = call(&s, "awake.off", json!({"terminal": t}));
    assert_eq!(off["result"]["holds"], json!([]), "{off}");
    assert!(get(&s, &t)["awake"].is_null());
    wait_until("the core releases", || !asserted_by(&s));

    call(&s, "awake.on", json!({"terminal": t}));
    wait_until("the core asserts again", || asserted_by(&s));
    s.json(&["kill", &t]);
    assert!(get(&s, &t)["awake"].is_null(), "a finished terminal holds nothing");
    wait_until("the exit releases it", || !asserted_by(&s));
}

#[cfg(target_os = "macos")]
#[test]
fn a_hold_ends_when_its_time_passes_and_off_with_all_ends_every_hold() {
    let (s, _) = awake_session();
    let (a, b) = (run(&s, &["sleep", "100"]), run(&s, &["sleep", "100"]));
    let held = call(&s, "awake.on", json!({"terminal": a, "duration": 1}));
    assert!(held["result"]["holds"][0]["remaining"].as_u64().is_some_and(|r| r <= 1), "{held}");
    assert!(get(&s, &a)["awake"]["until_ms"].is_u64());
    wait_until("its time passes", || get(&s, &a)["awake"].is_null());

    call(&s, "awake.on", json!({"terminal": a}));
    call(&s, "awake.on", json!({"terminal": b}));
    let off = call(&s, "awake.off", json!({}));
    assert_eq!(off["result"]["holds"], json!([]), "{off}");
    assert!(get(&s, &a)["awake"].is_null() && get(&s, &b)["awake"].is_null());
}

#[cfg(target_os = "macos")]
#[test]
fn below_the_battery_stop_a_hold_is_refused_and_a_live_one_ends() {
    let (s, battery) = awake_session();
    let t = run(&s, &["sleep", "100"]);
    std::fs::write(&battery, "8").unwrap();
    let refused = call(&s, "awake.on", json!({"terminal": t}));
    assert_eq!(refused["error"]["data"]["kind"], "refused", "{refused}");
    assert_eq!(refused["error"]["message"], "Battery is at 8%, below the 10% stop.");
    assert_eq!(call(&s, "awake.status", json!({}))["result"]["battery_stop"], 10);

    std::fs::write(&battery, "50").unwrap();
    call(&s, "awake.on", json!({"terminal": t}));
    assert_eq!(get(&s, &t)["awake"], json!({}));
    std::fs::write(&battery, "9").unwrap();
    wait_until("the stop ends it", || get(&s, &t)["awake"].is_null());
}

#[cfg(target_os = "macos")]
#[test]
fn a_hold_on_another_machine_reaches_this_machines_subscribers() {
    let mut rohan = Session::new();
    rohan.env.push(("HC_BATTERY".into(), rohan.root.join("battery").display().to_string()));
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    let t = run(&rohan, &["sleep", "100"]);
    let there = format!("rohan/{t}");
    let mut conn = s.connect();
    conn.call(1, "events.subscribe", json!({}));
    let held = call(&s, "awake.on", json!({"terminal": there}));
    assert_eq!(held["result"]["holds"][0]["terminal"], there.as_str(), "{held}");
    let event = next_event(&mut conn, |m| m["params"]["type"] == "awake");
    assert_eq!(event["params"]["terminal"], there.as_str());
    assert_eq!(event["params"]["data"]["awake"], json!({}), "{event}");
    let snapshot = call(&s, "events.subscribe", json!({"terminal": there}));
    assert_eq!(snapshot["result"]["terminals"][0]["awake"], json!({}), "a later subscriber sees it: {snapshot}");
    let status = call(&s, "awake.status", json!({"on": "rohan"}));
    assert_eq!(status["result"]["holds"][0]["terminal"], there.as_str(), "{status}");
    let both = call(&s, "awake.off", json!({"terminal": there, "on": "rohan"}));
    assert_eq!(both["error"]["data"]["kind"], "invalid_params", "refused before it is routed: {both}");
    call(&s, "awake.off", json!({"on": "rohan"}));
    let event = next_event(&mut conn, |m| m["params"]["type"] == "awake");
    assert!(event["params"]["data"]["awake"].is_null(), "{event}");
}

#[cfg(not(target_os = "macos"))]
#[test]
fn only_a_mac_takes_a_hold() {
    let (s, _) = awake_session();
    let t = run(&s, &["sleep", "100"]);
    let refused = call(&s, "awake.on", json!({"terminal": t}));
    assert_eq!(refused["error"]["data"]["kind"], "refused", "{refused}");
    assert_eq!(refused["error"]["message"], "hc awake holds only a Mac.");
    assert!(get(&s, &t)["awake"].is_null());
}
