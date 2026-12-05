#![cfg(unix)]
mod common;
use common::*;

fn log(s: &Session, name: &str) -> String {
    std::fs::read_to_string(s.root.join("state/herdr-core/test").join(name)).unwrap_or_default()
}

fn wait_for_line(s: &Session, name: &str, needle: &str) {
    wait_until(&format!("{needle:?} in {name}"), || log(s, name).contains(needle));
}

#[test]
fn the_core_logs_its_life_its_viewers_and_each_terminals_end() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", "exit 7"]);
    wait_until("exit", || get(&s, &t)["state"] == "finished");
    let viewed = run(&s, &["sleep", "100"]);
    drop(framed::Viewer::attach(&s, &viewed, 90, 30, serde_json::json!({})));
    s.json(&["server", "stop"]);
    wait_until("core gone", || !s.connect_ok());
    wait_for_line(&s, "core.log", "core: stopped");
    let core = log(&s, "core.log");
    let stamped = |line: &str| line.len() > 22 && line.as_bytes()[4] == b'-' && line[19..].starts_with("Z  ");
    for wanted in [
        "core: serving session test",
        "core: linked holder",
        &format!("core: {t} ended: exited, exit code 7, signal none"),
        &format!("core: a viewer attached to {viewed} at 90x30"),
        &format!("core: a viewer left {viewed}"),
        "core: stopping: server stop",
        "core: stopped",
    ] {
        let line = core.lines().find(|l| l.contains(wanted)).unwrap_or_else(|| panic!("no {wanted:?} in:\n{core}"));
        assert!(stamped(line), "{line:?} carries a UTC timestamp");
    }
    assert!(log(&s, "holder.log").contains("holder: started"), "{}", log(&s, "holder.log"));
}

#[test]
fn killing_the_holder_or_the_core_leaves_a_line_saying_so() {
    let s = Session::new();
    let t = run(&s, &["sleep", "100"]);
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    unsafe { libc::kill(holder as i32, libc::SIGKILL) };
    wait_for_line(&s, "core.log", "is gone; terminals lost with it: 1");
    wait_for_line(&s, "core.log", &format!("core: {t} ended: holder_lost"));

    run(&s, &["sleep", "100"]);
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    unsafe { libc::kill(core as i32, libc::SIGKILL) };
    wait_for_line(&s, "holder.log", "holder: the core left (crash); terminals held: 1");
}
