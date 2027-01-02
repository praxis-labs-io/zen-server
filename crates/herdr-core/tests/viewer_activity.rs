#![cfg(unix)]
mod common;

use common::framed::Viewer;
use common::*;
use herdr_core::wire;
use serde_json::json;
use std::time::Duration;

#[test]
fn automatic_replies_do_not_take_the_size() {
    let s = Session::new();
    let log = s.root.join("input");
    let program = format!(
        "stty raw -echo; dd bs=1 of={} </dev/tty 2>/dev/null & printf ready; \
         for n in 0 1 2; do while [ ! -e {}/query$n ]; do sleep 0.02; done; \
         printf '\\033[?2048l\\033[?2048h\\033_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\\033\\\\'; done; wait",
        log.display(),
        s.root.display()
    );
    let t = run(&s, &["sh", "-c", &program]);
    let mut idle = Viewer::attach(&s, &t, 80, 24, json!({}));
    idle.shows("ready");
    let mut leader = Viewer::attach(&s, &t, 100, 30, json!({}));
    leader.shows("ready");
    for round in 0..3 {
        idle.raw.clear();
        leader.raw.clear();
        touch(&s, &format!("query{round}"));
        idle.until("kitty query", |v| v.raw.windows(6).any(|w| w == b"AAAA\x1b\\"));
        leader.until("kitty query", |v| v.raw.windows(6).any(|w| w == b"AAAA\x1b\\"));
        for viewer in [&mut idle, &mut leader] {
            let replies = viewer.screen.take_responses();
            assert!(!replies.is_empty());
            viewer.conn.send(viewer.channel, wire::AUTOMATIC_INPUT, &replies);
            viewer.conn.call("terminal.get", json!({"terminal": t}));
            assert_eq!(get(&s, &t)["cols"], 100);
        }
    }
    leader.conn.send(leader.channel, wire::AUTOMATIC_INPUT, b"done");
    wait_until("program received replies", || input(&log).ends_with("done"));
    assert_eq!(input(&log).matches(";OK").count(), 3);
    // Every possible frame boundary is safe, including a delayed lone ESC.
    for byte in b"\x1bP1+r544e=787465726d\x1b\\\x1b[48;24;80;384;640t" {
        idle.conn.send(idle.channel, wire::AUTOMATIC_INPUT, &[*byte]);
    }
    idle.conn.send(idle.channel, wire::AUTOMATIC_INPUT, b"\x1b");
    idle.conn.call("terminal.get", json!({"terminal": t}));
    std::thread::sleep(Duration::from_millis(100));
    idle.conn.send(idle.channel, wire::AUTOMATIC_INPUT, b"[48;24;80;384;640t");
    idle.conn.call("terminal.get", json!({"terminal": t}));
    assert_eq!(get(&s, &t)["cols"], 100);
    idle.typed(b"x");
    wait_until("typing takes size", || get(&s, &t)["cols"] == 80);
    leader.conn.send(leader.channel, wire::FOCUS, &[1]);
    idle.conn.send(idle.channel, wire::RESIZE, &[90, 0, 25, 0]);
    idle.conn.call("terminal.get", json!({"terminal": t}));
    leader.conn.call("terminal.get", json!({"terminal": t}));
    assert_eq!(get(&s, &t)["cols"], 90, "the leader's own resize applies; focus is not typing");
    leader.typed(b"\x1b");
    wait_until("Escape key takes size", || get(&s, &t)["cols"] == 100);
    idle.typed(b"\x1b[A");
    wait_until("arrow key takes size", || get(&s, &t)["cols"] == 90);
}

/// Kitty's query, then DA1: how programs learn whether images work (an answer
/// before DA1 says yes). The core answers DA1, the viewer the query.
fn image_probe(s: &Session, log: &std::path::Path, rounds: usize) -> String {
    let rounds = (0..rounds).map(|n| n.to_string()).collect::<Vec<_>>().join(" ");
    let body = format!(
        "stty raw -echo; dd bs=1 of={} </dev/tty 2>/dev/null & printf ready; \
         for n in {rounds}; do w probe$n; printf '\\033_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\\033\\\\\\033[c'; done; wait",
        log.display()
    );
    run(s, &["sh", "-c", &script(s, &body)])
}

const DA1: &str = "\x1b[?62;22c";

fn input(log: &std::path::Path) -> String {
    String::from_utf8_lossy(&std::fs::read(log).unwrap_or_default()).into_owned()
}

#[test]
fn image_answers_arrive_before_the_replies_after_them() {
    let mut s = Session::new();
    // Only the viewer's answer can let DA1 go in time.
    s.env.push(("HC_IMAGE_ANSWER_MS".into(), "60000".into()));
    let log = s.root.join("input");
    let t = image_probe(&s, &log, 2);
    let mut viewer = Viewer::attach(&s, &t, 80, 24, json!({}));
    viewer.shows("ready");
    // The app answers as automatic input, `hc attach` as typing.
    for (round, kind) in [wire::AUTOMATIC_INPUT, wire::DATA].into_iter().enumerate() {
        touch(&s, &format!("probe{round}"));
        viewer.until("query", |v| v.raw.windows(6).filter(|w| *w == b"AAAA\x1b\\").count() == round + 1);
        let replies = viewer.screen.take_responses();
        assert!(String::from_utf8_lossy(&replies).contains(";OK"), "the viewer answers: {replies:?}");
        viewer.conn.send(viewer.channel, kind, &replies);
        wait_until("DA1", || input(&log).matches(DA1).count() == round + 1);
        let input = input(&log);
        let start = if round == 0 { 0 } else { input.find(DA1).unwrap() + DA1.len() };
        let this = &input[start..];
        assert!(this.find(";OK").is_some_and(|ok| ok < this.find(DA1).unwrap()), "round {round}: {this:?}");
    }
}

#[test]
fn two_viewers_reply_once_per_image_query_even_when_one_is_late_or_detaches() {
    let mut s = Session::new();
    s.env.push(("HC_IMAGE_ANSWER_MS".into(), "60000".into()));
    let log = s.root.join("input");
    let t = image_probe(&s, &log, 3);
    let mut first = Viewer::attach(&s, &t, 80, 24, json!({}));
    let mut second = Viewer::attach(&s, &t, 80, 24, json!({}));
    first.shows("ready");
    second.shows("ready");
    let send = |v: &mut Viewer, bytes: &[u8]| v.conn.send(v.channel, wire::AUTOMATIC_INPUT, bytes);
    let read_probe = |v: &mut Viewer, round: usize| {
        v.until("query", |v| v.raw.windows(6).filter(|w| *w == b"AAAA\x1b\\").count() == round + 1);
        v.screen.take_responses()
    };

    touch(&s, "probe0");
    let first_reply = read_probe(&mut first, 0);
    let late_reply = read_probe(&mut second, 0);
    let reply = std::str::from_utf8(&first_reply).unwrap();
    assert_eq!(reply, "\x1b_Gi=31;OK\x1b\\");
    send(&mut first, &first_reply);
    let mut expected = format!("{reply}{DA1}");
    wait_until("first reply and DA1", || input(&log).contains(DA1));
    assert_eq!(input(&log), expected);

    touch(&s, "probe1");
    let first_reply = read_probe(&mut first, 1);
    let second_reply = read_probe(&mut second, 1);
    for byte in late_reply {
        send(&mut second, &[byte]);
    }
    send(&mut second, b"late");
    expected.push_str("late");
    wait_until("late reply processed", || input(&log).ends_with("late"));
    assert_eq!(input(&log), expected, "the old reply must neither reach the PTY nor release DA1");
    send(&mut second, &second_reply);
    second.conn.call("terminal.get", json!({"terminal": t}));
    first.typed(&first_reply);
    send(&mut first, b"both");
    expected.push_str(&format!("{reply}{DA1}both"));
    wait_until("both viewers answered", || input(&log).ends_with("both"));
    assert_eq!(input(&log), expected);

    touch(&s, "probe2");
    let first_reply = read_probe(&mut first, 2);
    let second_reply = read_probe(&mut second, 2);
    send(&mut second, &second_reply[..4]);
    second.conn.send(second.channel, wire::CLOSE, b"");
    second.conn.call("terminal.get", json!({"terminal": t}));
    send(&mut first, &first_reply);
    expected.push_str(&format!("{reply}{DA1}"));
    wait_until("remaining viewer answered", || input(&log).matches(DA1).count() == 3);
    assert_eq!(input(&log), expected);
}

#[test]
fn a_viewer_that_shows_no_images_delays_replies_only_briefly() {
    let s = Session::new();
    let log = s.root.join("input");
    let t = image_probe(&s, &log, 1);
    let mut viewer = Viewer::attach(&s, &t, 80, 24, json!({}));
    viewer.shows("ready");
    touch(&s, "probe0");
    viewer.until("query", |v| v.raw.windows(6).any(|w| w == b"AAAA\x1b\\"));
    wait_until_for("DA1 without an answer", Duration::from_secs(2), || input(&log).contains(DA1));
    assert!(!input(&log).contains(";OK"), "{:?}", input(&log));
}

#[test]
fn a_terminal_names_the_machine_a_person_last_typed_from_here_and_through_a_line() {
    let owner = Session::new();
    let t = run(&owner, &["cat"]);
    let mut client = Session::new();
    client.env.push(fake_ssh(&client, &[("owner", &owner)]));
    client.json(&["machine", "add", "owner"]);
    let [owner_id, client_id] = [&owner, &client].map(|s| s.json(&["server", "status"])["core"]["id"].clone());
    let far = format!("owner/{t}");
    owner.json(&["send", &t, "a"]);
    owner.json(&["keys", &t, "Enter"]);
    assert_eq!(get(&owner, &t).get("last_typed"), None, "API input is nobody's typing");
    let mut here = Viewer::attach(&owner, &t, 80, 24, json!({}));
    let mut there = Viewer::attach(&client, &far, 80, 24, json!({}));
    here.typed(b"a");
    wait_until("typed here", || get(&owner, &t)["last_typed"]["machine"] == owner_id);
    there.typed(b"b");
    wait_until("typed there", || get(&owner, &t)["last_typed"]["machine"] == client_id);
    assert_eq!(get(&client, &far)["last_typed"]["machine"], client_id, "read through the line");
    wait_until("the other machine's events tell it", || {
        let snapshot = client.connect().call(1, "events.subscribe", json!({"terminal": far}));
        snapshot["result"]["terminals"][0]["last_typed"]["machine"] == client_id
    });
    drop((here, there));
    let typed = get(&owner, &t)["last_typed"].clone();
    assert_eq!(typed["machine"], client_id, "its viewers left");
    owner.json(&["server", "restart"]);
    assert_eq!(get(&owner, &t)["last_typed"], typed, "kept across a restart");
}

#[test]
fn a_terminal_keeps_the_size_of_the_machine_that_started_it_until_a_person_types_elsewhere() {
    let owner = Session::new();
    let mut client = Session::new();
    client.env.push(fake_ssh(&client, &[("owner", &owner)]));
    client.json(&["machine", "add", "owner"]);
    let client_id = client.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();
    let far = run(&client, &["--on", "owner", "--label", &format!("zen.started-by={client_id}"), "cat"]);
    let t = far.strip_prefix("owner/").unwrap();
    let cols = || get(&owner, t)["cols"].clone();
    let _there = Viewer::attach(&client, &far, 100, 30, json!({}));
    let mut here = Viewer::attach(&owner, t, 80, 24, json!({}));
    assert_eq!(cols(), 100, "attached last, but started there");
    let owner_id = owner.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();
    for (id, size) in [(&owner_id, 80), (&client_id, 100)] {
        owner.json(&["label", t, &format!("zen.started-by={id}")]);
        assert_eq!(cols(), size, "the label names another machine");
    }
    owner.json(&["send", t, "a"]);
    owner.json(&["keys", t, "Enter"]);
    here.shows("a");
    assert_eq!(cols(), 100, "API input is nobody's typing");
    here.typed(b"b");
    wait_until("typing here takes the size", || cols() == 80);
}
