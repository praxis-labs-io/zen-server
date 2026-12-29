#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::Viewer;
use common::*;
use serde_json::{Value, json};

#[test]
fn remote_sends_outlive_a_draft_but_not_a_lost_or_frozen_line() {
    use std::time::{Duration, Instant};
    let mut rohan = Session::new();
    rohan.env.extend(
        [("HC_QUIET_MS", "0"), ("HC_DRAFT_MS", "1600"), ("HC_HEARTBEAT_MS", "100")].map(|(k, v)| (k.into(), v.into())),
    );
    let pid = rohan.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, &rohan);
    s.env.push(("HC_SSH".into(), ssh));
    s.env.extend([("HC_RECONNECT_MS", "200"), ("HC_HEARTBEAT_MS", "100")].map(|(k, v)| (k.into(), v.into())));
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 0.5\n").unwrap();
    s.json(&["machine", "add", "rohan"]);
    let t = run(&rohan, &["sh", "-c", BYTES]);
    let mut person = Viewer::attach(&rohan, &t, 80, 24, json!({}));
    let remote = format!("rohan/{t}");
    person.typed(b"draft");
    let start = Instant::now();
    s.json(&["send", &remote, "x"]);
    assert!(start.elapsed() >= Duration::from_millis(1500), "did not wait for the draft");
    person.typed(b"draft");
    let mut caller = s.cmd().args(["send", &remote, "^cancelled"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(caller.try_wait().unwrap().is_none());
    caller.kill().unwrap();
    caller.wait().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    person.typed(b"\r");
    std::thread::sleep(Duration::from_millis(400));
    assert!(!text(&rohan, &t).contains("5e"), "killed forward caller still typed");

    for failure in ["removed", "killed", "frozen", "wait"] {
        person.typed(b"draft");
        let sender = {
            let mut cmd = s.cmd();
            cmd.args(["send", &remote, "y"]);
            if failure == "wait" {
                cmd.args(["--wait", "--timeout", "2"]);
            }
            std::thread::spawn(move || cmd.output().unwrap())
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!sender.is_finished());
        let start = Instant::now();
        match failure {
            "frozen" => {
                unsafe { libc::kill(pid, libc::SIGSTOP) };
            }
            "killed" | "wait" => {
                let line: i32 = std::fs::read_to_string(&line_pid).unwrap().trim().parse().unwrap();
                assert_eq!(unsafe { libc::kill(line, libc::SIGKILL) }, 0);
            }
            _ => {
                s.json(&["machine", "rm", "rohan"]);
            }
        }
        let result = sender.join().unwrap();
        if failure == "frozen" {
            unsafe { libc::kill(pid, libc::SIGCONT) };
        }
        assert!(!result.status.success());
        let err = String::from_utf8_lossy(&result.stderr);
        assert!(err.contains("lost the line"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3), "hung on a dead line: {:?}", start.elapsed());
        eprintln!("{failure}: caller failed after {:?}: {err}", start.elapsed());
        if failure == "removed" {
            s.json(&["machine", "add", "rohan"]);
        }
        wait_until("reconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
        std::thread::sleep(Duration::from_millis(100));
        person.typed(b"\r");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!text(&rohan, &t).contains("79"), "{failure}: abandoned send typed y");
    }
}

#[test]
fn a_reverse_send_waits_for_a_draft_but_bounds_a_stuck_peer() {
    use std::time::{Duration, Instant};
    let mut rohan = Session::new();
    rohan.env.extend(
        [("HC_DRAFT_MS", "4000"), ("HC_QUIET_MS", "0"), ("HC_STARTED_MS", "0"), ("HC_HEARTBEAT_MS", "100")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, &rohan);
    s.env.push(("HC_SSH".into(), ssh));
    s.env.extend(
        [("HC_DRAFT_MS", "2500"), ("HC_QUIET_MS", "0"), ("HC_STARTED_MS", "0")].map(|(k, v)| (k.into(), v.into())),
    );
    let config = rohan.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 0.5\ndraft_wait = 0\n").unwrap();
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "draft_wait = 3\n").unwrap();
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);
    let (parent, _) = parent_with_child_on_rohan(&s, &[], &script(&rohan, "r state=working; sleep 100"));
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    let mut person = Viewer::attach(&s, &parent, 80, 24, json!({}));
    person.typed(b"draft");
    let start = Instant::now();
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "reverse"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(1100));
    assert!(!sender.is_finished());
    let out = sender.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(start.elapsed() >= Duration::from_millis(2900));
    eprintln!("reverse with parent draft_wait=3 and child=0: {:?}", start.elapsed());
    person.typed(b"draft before disconnect");
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "disconnected"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(200));
    let start = Instant::now();
    let line: i32 = std::fs::read_to_string(line_pid).unwrap().trim().parse().unwrap();
    assert_eq!(unsafe { libc::kill(line, libc::SIGKILL) }, 0);
    let out = sender.join().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("lost the line"));
    assert!(start.elapsed() < Duration::from_secs(2));
    eprintln!("reverse disconnected: caller failed after {:?}", start.elapsed());
    wait_until("reconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    std::fs::write(s.root.join("config/herdr-core/config.toml"), "draft_wait = 10\n").unwrap();
    person.typed(b"another draft");
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "held"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(200));
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let start = Instant::now();
    let out = sender.join().unwrap();
    unsafe { libc::kill(pid, libc::SIGCONT) };
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("didn't answer within"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(5), "stuck peer held the send: {:?}", start.elapsed());
    eprintln!("reverse frozen: caller failed after {:?}: {err}", start.elapsed());
    std::thread::sleep(Duration::from_millis(100));
    person.typed(b"\r");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!text(&s, &parent).contains("held"), "timed-out reverse send was typed");
}

#[test]
fn a_frozen_machine_never_freezes_hc() {
    // rohan answers heartbeats every 200 ms; here, 2 s is all a machine gets.
    let mut rohan = Session::new();
    rohan.env.push(("HC_HEARTBEAT_MS".into(), "200".into()));
    let pid = rohan.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.extend([("HC_RECONNECT_MS", "200"), ("HC_HEARTBEAT_MS", "200")].map(|(k, v)| (k.into(), v.into())));
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 2\n").unwrap();
    s.json(&["machine", "add", "rohan"]);
    let state = |s: &Session| s.json(&["machine", "ls"])["machines"][0]["state"].clone();
    wait_until("connected", || state(&s) == "connected");

    unsafe { libc::kill(pid, libc::SIGSTOP) }; // alive, connected, answering nothing
    let started = std::time::Instant::now();
    // Not a wait: that one rides out the lost line until its own timeout.
    let (_, err) = s.err(&["run", "--bg", "--on", "rohan", "true"]);
    let took = started.elapsed();
    let thawed = || unsafe { libc::kill(pid, libc::SIGCONT) };
    if took > std::time::Duration::from_secs(6) {
        thawed();
        panic!("a call to a frozen machine took {took:?}: {err}");
    }
    assert_eq!(err["error"]["kind"], "unavailable", "{err}");
    let quiet = std::time::Instant::now();
    while state(&s) == "connected" && quiet.elapsed() < std::time::Duration::from_secs(8) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let after = state(&s);
    // Redialing a frozen machine doesn't hold calls past their deadline either.
    let started = std::time::Instant::now();
    let (_, err) = s.err(&["run", "--bg", "--on", "rohan", "true"]);
    let took = started.elapsed();
    thawed();
    assert_ne!(after, "connected", "a silent line is given up");
    assert!(took < std::time::Duration::from_secs(6), "a call while it redials took {took:?}: {err}");
    wait_until("back once it answers again", || state(&s) == "connected");
}

#[test]
fn a_big_answer_on_a_slow_link_is_not_mistaken_for_a_frozen_machine() {
    let mut rohan = Session::new();
    rohan.env.push(("HC_HEARTBEAT_MS".into(), "200".into()));
    let mut s = Session::new();
    let (var, fake) = fake_ssh(&s, &[("rohan", &rohan)]);
    // Everything rohan sends comes at ~320 KB/s; 2.2 s of silence is all a machine gets.
    let slow = s.root.join("slow-ssh");
    let throttle = "import sys, time\nwhile b := sys.stdin.buffer.read1(32768):\n    sys.stdout.buffer.write(b); sys.stdout.buffer.flush(); time.sleep(0.1)";
    std::fs::write(&slow, format!("#!/bin/sh\n{fake} \"$@\" | python3 -c '{throttle}'\n")).unwrap();
    std::fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push((var, slow.display().to_string()));
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 2\n").unwrap();
    s.env.push(("HC_HEARTBEAT_MS".into(), "200".into()));
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);

    std::thread::sleep(std::time::Duration::from_secs(1)); // idle, heartbeats keep it up
    let r = s.json(&["exec", "--on", "rohan", "head", "-c", "750000", "/dev/zero"]);
    assert_eq!(r["stdout"].as_str().unwrap().len(), 1_000_000, "took ~3 s to arrive, still flowing");
}

#[test]
fn two_machines_that_added_each_other_list_at_once() {
    let (mut rohan, mut s) = (Session::new(), Session::new()); // s stops first: it would dial rohan back up
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    rohan.env.push(fake_ssh(&rohan, &[("desk", &s)]));
    // Each core started with its own way to the other.
    let (here, there) = (run(&s, &["sleep", "100"]), run(&rohan, &["sleep", "100"]));
    s.json(&["machine", "add", "rohan"]);
    rohan.json(&["machine", "add", "desk"]);
    let wants = [[format!("rohan/{there}"), here.clone()], [format!("desk/{here}"), there]];
    for (s, want) in [&s, &rohan].into_iter().zip(wants) {
        let started = std::time::Instant::now();
        let list = s.json(&["ls"]);
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "took {:?}", started.elapsed());
        let mut got = addresses(&list);
        got.sort();
        assert_eq!(got, want, "each lists its own and the other's, nothing relayed back");
    }
    rohan.json(&["machine", "rm", "desk"]); // else it dials a stopped desk back up
}

#[test]
fn two_machines_that_added_each_other_never_echo_events_back() {
    let (mut rohan, mut s) = (Session::new(), Session::new()); // s stops first: it would dial rohan back up
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    rohan.env.push(fake_ssh(&rohan, &[("desk", &s)]));
    run(&s, &["sleep", "100"]);
    run(&rohan, &["sleep", "100"]);
    s.json(&["machine", "add", "rohan"]);
    rohan.json(&["machine", "add", "desk"]);
    wait_until("both connected", || {
        [&s, &rohan].iter().all(|s| s.json(&["machine", "ls"])["machines"][0]["state"] == "connected")
    });
    let mut c = s.connect();
    c.call(1, "events.subscribe", json!({}));
    // A plain subscription only receives events; make changes on a separate connection.
    s.connect().call(2, "doc.set", json!({"name": "app", "value": 1, "version": 0}));
    // Two sleeping terminals and one document change: a handful of events, not a storm.
    c.reader.get_ref().set_read_timeout(Some(std::time::Duration::from_millis(100))).unwrap();
    let (started, mut events) = (std::time::Instant::now(), 0);
    while started.elapsed() < std::time::Duration::from_secs(2) {
        let mut line = String::new();
        events += usize::from(std::io::BufRead::read_line(&mut c.reader, &mut line).is_ok_and(|n| n > 0));
    }
    assert!(events < 20, "{events} events in 2 s");
    rohan.json(&["machine", "rm", "desk"]); // else it dials a stopped desk back up
}

#[test]
fn terminals_on_another_machine_work_like_local_ones() {
    let (rohan, s) = with_rohan_env(&[("HC_TEST_SSH_DELAY", "0.4")]); // a login as slow as a real one
    let local = run(&s, &["sh", "-c", "sleep 100"]);
    let t = run(&s, &["--on", "rohan", "--name", "echo", "sh", "-c", "pwd; while read l; do echo got-$l; done"]);
    assert_eq!(t, "rohan/t1");
    assert_eq!(addresses(&rohan.json(&["ls"])), ["t1"], "on rohan it is its own");
    assert_eq!(addresses(&s.json(&["ls"])), [local.as_str(), "rohan/t1"]);

    wait_until("its output", || text(&s, &t).contains(&rohan.root.display().to_string()));
    s.json(&["send", "rohan/echo", "hello"]);
    wait_until("the reply", || text(&s, "rohan/echo").contains("got-hello"));
    assert_eq!(get(&s, &t)["name"], "echo");

    let done = run(&s, &["--on", "rohan", "sh", "-c", "sleep 0.3; exit 3"]);
    let w = s.json(&["wait", &done]);
    assert_eq!((w["terminal"].as_str(), w["exit_code"].as_i64()), (Some(done.as_str()), Some(3)), "{w}");
    let quits = run(&s, &["--on", "rohan", "sh", "-c", "read l; exit 0"]);
    let quit = s.connect().call(1, "terminal.user_quit", json!({"terminal": quits}));
    assert_eq!(quit["result"]["state"], "live", "{quit}");
    s.json(&["send", &quits, "bye"]);
    assert_eq!(s.json(&["wait", &quits])["ended_by_user"], "quit");
    // A restart there closes the line; a call right then waits for the redial.
    rohan.hc(&["server", "restart"]);
    assert!(text(&s, &t).contains("got-hello"), "no 'unreachable' in between");
    assert_eq!(s.json(&["kill", &t])["state"], "finished");
    s.json(&["rm", &t]);
    assert_eq!(s.err(&["--json", "read", "nope/t1"]).1["error"]["kind"], "machine_unknown");
}

/// The next event's params for which `pick` holds.
fn next_params(conn: &mut Conn, pick: impl Fn(&Value) -> bool) -> Value {
    next_event(conn, |m| m["method"] == "event" && pick(&m["params"]))["params"].clone()
}

#[test]
fn events_cover_terminals_on_other_machines() {
    let (_rohan, s) = with_rohan();
    let mut all = s.connect();
    all.call(1, "events.subscribe", json!({}));
    let t = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "r state=working; w go; r state=idle; sleep 100")]);
    let created = next_params(&mut all, |e| e["type"] == "created" && e["terminal"] == t.as_str());
    assert_eq!(created["data"]["address"], t.as_str(), "its record speaks as seen from here: {created}");

    touch(&s, "go");
    let idle = next_params(&mut all, |e| {
        e["type"] == "status" && e["terminal"] == t.as_str() && e["data"]["status"]["state"] == "idle"
    });
    assert!(idle["seq"].as_u64().unwrap() > created["seq"].as_u64().unwrap(), "one ordered stream");

    let mut one = s.connect();
    let snap = one.call(1, "events.subscribe", json!({"terminal": t}));
    let terminals = snap["result"]["terminals"].as_array().unwrap().clone();
    assert_eq!((terminals.len(), &terminals[0]["status"]["state"]), (1, &json!("idle")), "{snap}");
    s.json(&["kill", &t]);
    next_params(&mut one, |e| e["type"] == "finished" && e["terminal"] == t.as_str());
}

#[test]
fn the_picker_starts_a_shell_on_another_machine() {
    let (rohan, s) = with_rohan();
    std::fs::write(rohan.root.join(".zshrc"), "").unwrap(); // a login zsh there skips its first-run setup
    let outer = run(&s, &[&s.bin.display().to_string()]);
    let mut v = Viewer::attach(&s, &outer, 100, 30, json!({}));
    v.shows("new on rohan");
    v.typed(b"on rohan\r");
    wait_until("a shell there", || addresses(&s.json(&["ls"])).contains(&"rohan/t1".to_string()));
    v.typed(b"echo hi-from-$HC_TERMINAL_ID\r");
    v.shows("hi-from-t1"); // rohan's t1: here it would be t2
}

#[test]
fn a_shell_or_a_shell_line_there_uses_that_machines_own_shell() {
    let mut rohan = Session::new();
    let shell = rohan.root.join("rohans-shell");
    std::fs::write(&shell, "#!/bin/sh\necho rohans own shell\nexec sleep 100\n").unwrap();
    std::fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    rohan.env.push(("SHELL".into(), shell.display().to_string()));
    rohan.json(&["server", "start"]);
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    let mut conn = s.connect();

    let t = conn.call(1, "terminal.run", json!({"on": "rohan"}))["result"]["address"].as_str().unwrap().to_string();
    wait_until("its shell", || text(&s, &t).contains("rohans own shell"));
    let mut own = vec![shell.display().to_string()];
    if cfg!(target_os = "macos") {
        own.push("-l".into()); // macOS starts its own shells as login shells
    }
    assert_eq!(get(&s, &t)["argv"], json!(own));

    let line = "echo $((6 * 7))";
    let r = conn.call(2, "terminal.run", json!({"on": "rohan", "line": line, "wait": true}))["result"].clone();
    assert!(r["output"].as_str().unwrap().contains("42"), "{r}");
    assert_eq!(r["argv"], json!(["sh", "-c", line]));
    let both = conn.call(3, "terminal.run", json!({"argv": ["true"], "line": "true"}));
    assert_eq!(both["error"]["data"]["kind"], "invalid_params", "{both}");
}

#[test]
fn attaching_to_a_terminal_on_another_machine() {
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; read l; echo got-$l; read l"]);
    let size = |s: &Session, t: &str| (get(s, t)["cols"].as_u64(), get(s, t)["rows"].as_u64());
    let headless = size(&rohan, "t1");

    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.shows("ready");
    assert_eq!(size(&rohan, "t1"), (Some(100), Some(30)), "the viewer's size reaches the program there");
    v.typed(b"hi\r");
    v.shows("got-hi");
    drop(v);
    wait_until("rohan's viewer gone", || size(&rohan, "t1") == headless);

    let mut v = Viewer::attach(&s, &t, 80, 24, json!({}));
    v.typed(b"bye\r");
    v.until("the end", |v| v.closed.is_some());
}

#[test]
fn remote_observer_receives_grid_and_paint_including_after_reconnect() {
    use herdr_core::wire;
    use std::time::Duration;
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo retained; exec sleep 100"]);
    wait_until("retained", || text(&rohan, "t1").contains("retained"));
    let _leader = Viewer::attach(&rohan, "t1", 80, 24, json!({}));
    let mut observer = Viewer::attach(&s, &t, 40, 10, json!({"observe": true, "resize_notifications": true}));
    let mut check = |cols: u16, rows: u16| {
        let mut frames: Vec<_> = observer.conn.stash.drain(..).collect();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let mut screen = ghostty_vt::Terminal::new(cols, rows, 1 << 20);
        let mut sized = false;
        loop {
            for (ch, kind, payload) in frames.drain(..) {
                if ch != observer.channel {
                    continue;
                }
                if kind == wire::RESIZE {
                    assert_eq!(payload, [cols.to_le_bytes(), rows.to_le_bytes()].concat());
                    sized = true;
                } else if kind == wire::DATA && sized {
                    screen.write(&payload);
                }
            }
            if sized && screen.plain_text().contains("retained") {
                break;
            }
            assert!(std::time::Instant::now() < until, "missing remote grid or paint");
            if let Some(frame) = observer.conn.read(Duration::from_millis(100)) {
                frames.push(frame);
            }
        }
    };
    check(80, 24);
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.json(&["server", "restart"]);
    wait_until("remote disconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    let mut leader = Viewer::attach(&rohan, "t1", 90, 30, json!({}));
    std::fs::remove_file(s.root.join("down")).unwrap();
    check(90, 30);
    leader.conn.send(leader.channel, wire::RESIZE, &[100, 0, 40, 0]);
    check(100, 40);
}

#[test]
fn a_viewer_there_keeps_up_past_one_window_of_output() {
    let (_rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "read l; seq 1 100000; echo all-done; sleep 100"]);
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.typed(b"go\r");
    v.shows("all-done");
    assert!(v.received > herdr_core::wire::WINDOW, "more than a stream starts with");
}

#[test]
fn a_viewer_rides_out_a_dropped_line_and_keys_typed_meanwhile_arrive_once_in_order() {
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; while read l; do echo got-$l; done"]);
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.shows("ready");
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]); // the line drops; the program keeps running there
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    v.shows("lost"); // the viewer hears it, and stays open
    assert!(v.closed.is_none(), "the stream stays open while the line is down");
    v.typed(b"held\r");
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    v.typed(b"after\r");
    v.shows("got-after");
    v.typed(b"later\r");
    v.shows("got-later"); // same viewer, typing and output both ways again
    let screen = text(&rohan, "t1");
    let got: Vec<&str> = screen.lines().filter(|l| l.starts_with("got-")).collect();
    assert_eq!(got, ["got-held", "got-after", "got-later"], "{screen}");
}

#[test]
fn a_viewer_detached_while_the_line_is_down_never_comes_back() {
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; while read l; do echo got-$l; done"]);
    let mut stays = Viewer::attach(&s, &t, 80, 24, json!({}));
    stays.shows("ready");
    let mut leaves = Viewer::attach(&s, &t, 120, 40, json!({}));
    leaves.shows("ready");
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    leaves.typed(b"gone\r");
    leaves.conn.send(leaves.channel, herdr_core::wire::CLOSE, &[]);
    leaves.until("detached with the line still down", |v| v.closed.is_some());

    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    stays.typed(b"here\r");
    stays.shows("got-here");
    let screen = text(&rohan, "t1");
    assert!(!screen.contains("got-gone"), "{screen}");
    let size = (get(&rohan, "t1")["cols"].as_u64(), get(&rohan, "t1")["rows"].as_u64());
    assert_eq!(size, (Some(80), Some(24)), "only the viewer that stayed is attached there");
}

#[test]
fn keys_held_past_the_cap_never_arrive() {
    let (rohan, s) = with_rohan_env(&[("HC_INPUT_HOLD_MS", "300")]);
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; while read l; do echo got-$l; done"]);
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.shows("ready");
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    v.typed(b"early\r");
    std::thread::sleep(std::time::Duration::from_millis(600));
    v.typed(b"late\r");
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("the viewer's input back", || {
        v.typed(b"probe\r");
        text(&rohan, "t1").contains("got-probe")
    });
    let screen = text(&rohan, "t1");
    assert!(!screen.contains("got-early") && !screen.contains("got-late"), "{screen}");
}

#[test]
fn returning_viewers_keep_the_last_active_viewers_size() {
    let (rohan, s) = with_rohan();
    let mark = rohan.root.join("mark");
    let body = format!("while :; do cat {} 2>/dev/null; sleep 0.05; done", mark.display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &body]);
    let mut viewers: Vec<_> = (0..8).map(|_| Viewer::attach(&s, &t, 200, 120, json!({}))).collect();
    let size = || (get(&rohan, "t1")["cols"].as_u64().unwrap(), get(&rohan, "t1")["rows"].as_u64().unwrap());
    let active = &mut viewers[0];
    active.conn.send(active.channel, herdr_core::wire::RESIZE, &[109, 0, 33, 0]);
    active.typed(b"x");
    wait_until("the viewer typed into leads", || size() == (109, 33));

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::write(&mark, "MARK-restored\n").unwrap();
    for viewer in &mut viewers {
        viewer.shows("MARK-restored");
    }
    assert_eq!(size(), (109, 33), "a hidden viewer must not take the size on recovery");
}

#[test]
fn a_viewer_back_after_a_dropped_line_does_not_take_the_size() {
    let (rohan, s) = with_rohan();
    let mark = rohan.root.join("mark");
    let shows_mark = format!("while :; do cat {} 2>/dev/null; sleep 0.05; done", mark.display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &shows_mark]);
    let size = |t: &str| (get(&rohan, t)["cols"].as_u64().unwrap(), get(&rohan, t)["rows"].as_u64().unwrap());
    let mut away = Viewer::attach(&s, &t, 100, 30, json!({}));
    away.conn.send(away.channel, herdr_core::wire::RESIZE, &[120, 0, 40, 0]);
    wait_until("its latest size there", || size("t1") == (120, 40));

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    let here = Viewer::attach(&rohan, "t1", 80, 24, json!({}));
    assert_eq!(size("t1"), (80, 24));
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::write(&mark, "MARK-back\n").unwrap();
    away.shows("MARK-back"); // reattached there
    assert_eq!(size("t1"), (80, 24), "coming back is not activity");

    drop(here);
    wait_until("the one left leads, at its latest size", || size("t1") == (120, 40));
}

#[test]
fn a_viewer_there_stays_hidden_across_a_dropped_line() {
    let (rohan, s) = with_rohan();
    let mark = rohan.root.join("mark");
    let shows_mark = format!("while :; do cat {} 2>/dev/null; sleep 0.05; done", mark.display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &shows_mark]);
    let size = || (get(&rohan, "t1")["cols"].as_u64().unwrap(), get(&rohan, "t1")["rows"].as_u64().unwrap());
    let _here = Viewer::attach(&rohan, "t1", 80, 24, json!({}));
    let mut away = Viewer::attach(&s, &t, 120, 40, json!({"shown": false}));
    assert_eq!(size(), (80, 24), "attaching hidden there");
    away.conn.send(away.channel, herdr_core::wire::SHOWN, &[1]);
    wait_until("shown last, it leads", || size() == (120, 40));
    away.conn.send(away.channel, herdr_core::wire::SHOWN, &[0]);
    wait_until("hidden again, the one here leads", || size() == (80, 24));

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::write(&mark, "MARK-back\n").unwrap();
    away.shows("MARK-back");
    let mut here = Viewer::attach(&rohan, "t1", 80, 24, json!({}));
    assert_eq!(size(), (80, 24));
    here.conn.send(here.channel, herdr_core::wire::CLOSE, &[]);
    here.until("detached", |v| v.closed.is_some());
    assert_eq!(size(), (80, 24), "a viewer back hidden does not take the size");
}

#[test]
fn the_viewer_typed_into_last_still_leads_after_a_dropped_line() {
    let (rohan, s) = with_rohan();
    let mark = rohan.root.join("mark");
    let shows_mark = format!("while :; do cat {} 2>/dev/null; sleep 0.05; done", mark.display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &shows_mark]);
    let size = || (get(&rohan, "t1")["cols"].as_u64().unwrap(), get(&rohan, "t1")["rows"].as_u64().unwrap());
    let mut typed = Viewer::attach(&s, &t, 100, 30, json!({}));
    typed.typed(b"x");
    let mut shown = Viewer::attach(&s, &t, 120, 40, json!({}));
    wait_until("typed into last, it leads", || size() == (100, 30));

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::write(&mark, "MARK-back\n").unwrap();
    typed.shows("MARK-back");
    shown.shows("MARK-back");
    assert_eq!(size(), (100, 30), "the viewer only shown last took the size back from the one typed into");
}

fn run_output(s: &Session) -> (String, String) {
    let read = |name: &str| std::fs::read_to_string(s.root.join(name)).unwrap_or_default();
    (read("run.out"), read("run.err"))
}

fn wait_started_there(s: &Session, rohan: &Session, run: &mut std::process::Child) {
    let start = std::time::Instant::now();
    let mut failed_probe = String::from("none");
    loop {
        let probe = rohan.hc(&["--json", "ls"]);
        match serde_json::from_slice::<Value>(&probe.stdout) {
            Ok(list) if probe.status.success() => {
                if list["terminals"].as_array().is_some_and(|t| !t.is_empty()) {
                    return;
                }
            }
            parsed => {
                let bad_json = match parsed {
                    Err(e) if probe.status.success() => format!("bad json ({e}): "),
                    _ => String::new(),
                };
                failed_probe = format!(
                    "{}: {bad_json}{}{}",
                    probe.status,
                    String::from_utf8_lossy(&probe.stdout),
                    String::from_utf8_lossy(&probe.stderr)
                );
            }
        }
        let ended = run.try_wait().unwrap();
        if ended.is_none() && start.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(20));
            continue;
        }
        let _ = run.kill();
        let _ = run.wait();
        let (out, err) = run_output(s);
        let tail = |session: &Session| {
            let log = session.log("core.log");
            let lines: Vec<&str> = log.lines().collect();
            lines[lines.len().saturating_sub(40)..].join("\n")
        };
        let why = match ended {
            Some(status) => format!("the run there ended before it started ({status})"),
            None => "timed out waiting for started there".into(),
        };
        panic!(
            "{why}\n--- run stdout:\n{out}\n--- run stderr:\n{err}\n--- last failed ls on rohan:\n{failed_probe}\n\
             --- core log here:\n{}\n--- core log on rohan:\n{}",
            tail(s),
            tail(rohan)
        );
    }
}

#[test]
fn a_run_or_wait_there_rides_out_a_dropped_line() {
    let (rohan, s) = with_rohan();
    let state = |s: &Session| s.json(&["machine", "ls"])["machines"][0]["state"].clone();
    let drop_line = || {
        std::fs::write(s.root.join("down"), "").unwrap();
        rohan.hc(&["server", "restart"]);
        wait_until("rohan unreachable", || state(&s) == "unreachable");
        std::fs::remove_file(s.root.join("down")).unwrap();
    };
    // A waited run: the line drops while it runs; it still ends with its output and code.
    let body = script(&s, "echo started; w go; echo finished-fine; exit 3");
    let mut waited = s
        .cmd()
        .args(["run", "--on", "rohan", "--timeout", "30", "sh", "-c", &body])
        .stdout(std::fs::File::create(s.root.join("run.out")).unwrap())
        .stderr(std::fs::File::create(s.root.join("run.err")).unwrap())
        .spawn()
        .unwrap();
    wait_started_there(&s, &rohan, &mut waited);
    drop_line();
    touch(&s, "go");
    let status = waited.wait().unwrap();
    let (text, err) = run_output(&s);
    assert!(text.contains("finished-fine"), "{text} / {err}");
    assert_eq!(status.code(), Some(3), "its own exit code");

    // A wait on a terminal there, the same.
    let t = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "w go2; exit 0")]);
    let waiting = {
        let mut cmd = s.cmd();
        cmd.args(["wait", &t, "--timeout", "30"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    drop_line();
    touch(&s, "go2");
    let out = waiting.join().unwrap();
    let r: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    assert_eq!(r["reason"], "exit", "{r} / {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_machine_that_drops_off_is_shown_not_waited_on_and_comes_back() {
    let (rohan, s) = with_rohan();
    run(&s, &["--on", "rohan", "sh", "-c", "sleep 100"]);
    assert_eq!(s.json(&["machine", "ls"])["machines"][0]["state"], "connected");

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]); // drops the line; the terminal keeps running there
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    let list = s.json(&["ls"]);
    assert_eq!(list["machines"][0]["state"], "unreachable", "{list}");
    assert!(addresses(&list).is_empty());
    assert_eq!(s.err(&["--json", "read", "rohan/t1"]).1["error"]["kind"], "unavailable");

    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    assert_eq!(addresses(&s.json(&["ls"])), ["rohan/t1"]);
}

#[test]
fn a_wait_there_from_start_keeps_from_start_after_the_line_was_down() {
    let (rohan, s) = with_rohan();
    let body = script(&s, "w go; echo ready-now; sleep 100");
    s.json(&["run", "--bg", "--on", "rohan", "sh", "-c", &body]);
    let mut conn = s.connect();
    let params = json!({"terminal": "rohan/t1", "output": "ready-now", "from_start": true, "timeout": 15});
    let waited = std::thread::spawn(move || conn.call(1, "terminal.wait", params));
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    touch(&s, "go");
    wait_until("printed there", || text(&rohan, "t1").contains("ready-now"));
    std::fs::remove_file(s.root.join("down")).unwrap();
    let reply = waited.join().unwrap();
    assert_eq!(reply["result"]["reason"], "output", "{reply}");
}

#[test]
fn a_run_there_waiting_on_output_sees_a_line_printed_while_the_line_was_down() {
    let (rohan, s) = with_rohan();
    let body = script(&s, "w go; echo ready-now; sleep 100");
    let waited = {
        let mut cmd = s.cmd();
        cmd.args(["--json", "run", "--on", "rohan", "--output", "ready-now", "--timeout", "15", "sh", "-c", &body]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    wait_until("started there", || rohan.json(&["ls"])["terminals"].as_array().is_some_and(|t| !t.is_empty()));
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    touch(&s, "go");
    wait_until("printed there", || text(&rohan, "t1").contains("ready-now"));
    std::fs::remove_file(s.root.join("down")).unwrap();
    let out = waited.join().unwrap();
    let r: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    assert_eq!(r["wait"]["reason"], "output", "{r} / {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn one_id_on_two_machines_stays_apart_across_a_rename_and_a_dropped_line() {
    let (rohan, desk) = (Session::new(), Session::new());
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan), ("desk", &desk)]));
    s.env.push(("HC_RECONNECT_MS".into(), "200".into()));
    for (machine, core) in [("rohan", &rohan), ("desk", &desk)] {
        s.json(&["machine", "add", machine]);
        assert_eq!(run(core, &["--name", machine, "sleep", "100"]), "t1");
    }
    let listed = || {
        let mut c = s.connect();
        let snapshot = c.call(1, "events.subscribe", json!({}));
        let mut all: Vec<(String, String)> = snapshot["result"]["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["address"].as_str().unwrap().into(), t["name"].as_str().unwrap().into()))
            .collect();
        all.sort();
        all
    };
    let pairs = |all: &[(&str, &str)]| -> Vec<(String, String)> {
        all.iter().map(|(address, name)| ((*address).into(), (*name).into())).collect()
    };
    wait_until("both mirrored", || listed() == pairs(&[("desk/t1", "desk"), ("rohan/t1", "rohan")]));
    s.json(&["machine", "rename", "rohan", "office"]);
    s.json(&["machine", "rename", "desk", "rohan"]);
    assert_eq!(listed(), pairs(&[("office/t1", "rohan"), ("rohan/t1", "desk")]));

    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({}));
    rohan.hc(&["server", "restart"]);
    desk.json(&["kill", "t1"]);
    next_params(&mut events, |e| e["type"] == "finished" && e["terminal"] == "rohan/t1");
    wait_until("connected again", || {
        s.json(&["machine", "ls"])["machines"].as_array().unwrap().iter().all(|m| m["state"] == "connected")
    });
    assert_eq!(run(&rohan, &["--name", "later", "sleep", "100"]), "t2");
    next_params(&mut events, |e| e["type"] == "created" && e["terminal"] == "office/t2");
    assert_eq!(listed(), pairs(&[("office/t1", "rohan"), ("office/t2", "later"), ("rohan/t1", "desk")]));
}
