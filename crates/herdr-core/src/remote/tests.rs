use super::*;
use crate::events::{Filter, Sink};
use crate::paths::Paths;
use std::sync::atomic::AtomicBool;

#[tokio::test]
async fn removing_or_replacing_a_machine_drops_its_status_poll() {
    for replacement in [false, true] {
        let root = std::path::PathBuf::from(format!("/var/tmp/hc-poll-{}", crate::platform::random_hex()));
        let paths = Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
        let machine: Machine = serde_json::from_value(json!({
            "name": "away", "target": "away", "id": "away", "host": "away",
            "version": "test", "session": null
        }))
        .unwrap();
        core.lock().machines.push(machine.clone());
        let mut child = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let dialed = crate::machines::Dialed {
            stdin: child.stdin.take().unwrap(),
            stdout: tokio::io::BufReader::new(child.stdout.take().unwrap()),
            stderr: child.stderr.take().unwrap(),
            child,
            hello: json!({}),
        };
        let owner = core.clone();
        let task = tokio::spawn(async move { hold(&owner, &machine, dialed).await });
        core.lock().line_tasks.insert("away".into(), task.abort_handle());
        let line = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(LineState::Connected(line)) = core.lock().lines.get("away")
                    && !lock(&line.pending).is_empty()
                {
                    break line.clone();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let weak = Arc::downgrade(&line);
        drop(line);
        {
            let mut st = core.lock();
            forget(&core, &mut st, "away");
            if replacement {
                st.lines.insert("away".into(), LineState::Connecting);
            } else {
                st.machines.clear();
            }
        }
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(1), async {
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("removed line is still retained by a detached poll");
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn a_send_on_an_already_closed_line_fails_without_waiting() {
    for writer_gone in [false, true] {
        let (frames, mut rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({}));
        if writer_gone {
            rx.close();
        } else {
            line.close(); // The writer may not have finished shutting down yet.
        }
        let sent = tokio::time::timeout(
            Duration::from_millis(200),
            line.call("away", "terminal.send", json!({"terminal": "t1", "text": "hi"}), Duration::from_secs(30)),
        )
        .await
        .expect("a closed transport must not hold a send");
        assert!(sent.unwrap_err().message.contains("lost the line"));
        assert!(lock(&line.pending).is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_delivery_receipt_survives_a_waited_sends_rpc_timeout() {
    let root = crate::test_tmp().join(format!("hc-receipt-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let child = core
        .lock()
        .reg
        .create(
            crate::terminals::NewTerminal { parent: Some("t7".into()), argv: vec!["x".into()], ..Default::default() },
            0,
        )
        .unwrap();
    let report = core.queue_report(Some(&crate::terminals::address(child)), "t7").unwrap();
    core.news(&mut core.lock(), child);
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({"features": ["queued_report_receipt"]}));
    let send = tokio::spawn({
        let line = line.clone();
        async move {
            line.call_with_report(
                "away",
                "terminal.send",
                json!({"queue": true, "wait": true}),
                Duration::from_secs(1),
                Some(report),
            )
            .await
        }
    });
    let frame = rx.recv().await.unwrap();
    let request: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
    let delivery_id = request["params"]["delivery_id"].as_u64().unwrap();
    line.take_reply(crate::rpc::response(delivery_id.into(), Ok(true.into())));
    assert!(send.await.unwrap().unwrap_err().message.contains("didn't answer"));
    let st = core.lock();
    assert_eq!(st.reg.terminals[&child].seen, 1);
    assert!(!st.reg.terminals[&child].deferred_stop);
    drop(st);
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn automatic_input_requires_support_at_every_hop() {
    for features in [json!([]), json!(["automatic_input"])] {
        let (frames, _rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({"features": features}));
        for reply in [json!({}), json!({"automatic_input": false}), json!({"automatic_input": true})] {
            assert_eq!(
                automatic_input(&line, &reply),
                !features.as_array().unwrap().is_empty() && reply["automatic_input"] == true
            );
        }
    }
}

#[tokio::test]
async fn automatic_input_survives_relays_but_not_a_capability_downgrade() {
    for (feature, confirmed) in [(false, true), (true, false), (true, true)] {
        let root = crate::test_tmp().join(format!(
            "hc-automatic-relay-{}-{}",
            std::process::id(),
            crate::platform::random_hex()
        ));
        let paths = Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
        let machine = Machine {
            name: "away".into(),
            target: "away".into(),
            via: false,
            temporary: false,
            session: None,
            id: "remote".into(),
            host: "away".into(),
            version: "test".into(),
            build: None,
            keeps_running_after_logout: None,
            logout_linger_user: None,
            facts: Default::default(),
        };
        let conn = Arc::new(Conn::default());
        conn.with(|out| out.open(7));
        let (old_frames, mut old_rx) = mpsc::unbounded_channel();
        conn.outbox().set_relayed(7, true);
        core.lock().relayed.insert(
            (conn_key(&conn), 7),
            Relayed {
                typed_at: None,
                shown_at: std::time::Instant::now(),
                held: Default::default(),
                automatic_input: true,
                line: Line::new(old_frames, &json!({"features": ["automatic_input"]})),
                there: 9,
                conn: conn.clone(),
                machine: machine.id.clone(),
                terminal: "t1".into(),
                params: json!({"terminal": "t1"}),
            },
        );
        assert!(relay_in(&core, &conn, 7, wire::AUTOMATIC_INPUT, b"\x1b"));
        let frame = old_rx.recv().await.unwrap();
        assert_eq!(frame, wire::encode(9, wire::AUTOMATIC_INPUT, b"\x1b"));
        let (frames, mut rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({"features": if feature { vec!["automatic_input"] } else { vec![] }}));
        let task = tokio::spawn(reattach(core.clone(), machine, line.clone()));
        let request = rx.recv().await.unwrap();
        let request: Value = serde_json::from_slice(&request[wire::HEADER..]).unwrap();
        line.take_reply(json!({"id": request["id"], "result": {"channel": 10, "automatic_input": confirmed}}));
        task.await.unwrap();
        if feature && confirmed {
            assert!(core.lock().relayed.contains_key(&(conn_key(&conn), 7)));
            assert!(relay_in(&core, &conn, 7, wire::AUTOMATIC_INPUT, b"[48;24;80t"));
            assert_eq!(rx.recv().await.unwrap(), wire::encode(10, wire::AUTOMATIC_INPUT, b"[48;24;80t"));
        } else {
            assert!(!core.lock().relayed.contains_key(&(conn_key(&conn), 7)));
            assert!(!lock(&line.streams).contains_key(&10));
            assert_eq!(rx.recv().await.unwrap(), wire::encode(10, wire::CLOSE, b""));
            let close = conn.outbox().next_frame().unwrap();
            assert_eq!(close[4], wire::CLOSE);
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn reattach_sends_sizes_missed_while_it_waited_and_never_replays_activity() {
    let root = crate::test_tmp().join(format!("hc-reattach-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap();
    let conn = Arc::new(Conn::default());
    let (old_frames, _old_rx) = mpsc::unbounded_channel();
    let old = Line::new(old_frames, &json!({}));
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let now = std::time::Instant::now();
    for (ch, shown_at, target, via) in
        [(7, now - Duration::from_secs(1), "t1", &old), (8, now, "t1", &old), (9, now, "t2", &line)]
    {
        conn.with(|out| {
            out.open(ch);
            out.set_relayed(ch, true);
        });
        core.lock().relayed.insert(
            (conn_key(&conn), ch),
            Relayed {
                typed_at: None,
                shown_at,
                held: Default::default(),
                automatic_input: false,
                line: via.clone(),
                there: ch,
                conn: conn.clone(),
                machine: machine.id.clone(),
                terminal: target.into(),
                params: json!({"terminal": target, "cols": 80, "rows": 24}),
            },
        );
    }
    let task = tokio::spawn(reattach(core.clone(), machine, line.clone()));
    let frame = rx.recv().await.unwrap();
    let first: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
    let size = [132, 0, 45, 0];
    assert!(relay_in(&core, &conn, 7, wire::RESIZE, &size));
    line.take_reply(json!({"id": first["id"], "result": {"channel": 17}}));
    assert_eq!(rx.recv().await.unwrap(), wire::encode(17, wire::RESIZE, &size));
    let frame = rx.recv().await.unwrap();
    let second: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
    let missed = [90, 0, 30, 0];
    assert!(relay_in(&core, &conn, 8, wire::RESIZE, &missed));
    assert!(relay_in(&core, &conn, 7, wire::FOCUS, &[1]));
    assert!(relay_in(&core, &conn, 9, wire::RESIZE, &size));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::FOCUS, &[1]));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(9, wire::RESIZE, &size));
    line.take_reply(json!({"id": second["id"], "result": {"channel": 18}}));
    task.await.unwrap();
    assert_eq!(rx.try_recv().unwrap(), wire::encode(18, wire::RESIZE, &missed), "a resize never claims the size");
    assert!(rx.try_recv().is_err(), "no activity is replayed");
    {
        let st = core.lock();
        assert_eq!(st.relayed[&(conn_key(&conn), 7)].params["cols"], 132);
        assert_eq!(st.relayed[&(conn_key(&conn), 8)].params["cols"], 90);
    }
    assert!(relay_in(&core, &conn, 8, wire::FOCUS, &[1]));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(18, wire::FOCUS, &[1]));
    let shown_at = core.lock().relayed[&(conn_key(&conn), 8)].shown_at;
    assert!(relay_in(&core, &conn, 8, wire::SHOWN, &[1]));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(18, wire::SHOWN, &[1]));
    assert_eq!(
        core.lock().relayed[&(conn_key(&conn), 8)].shown_at,
        shown_at,
        "already shown, as the core there sees it"
    );
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn keys_a_dead_line_never_wrote_are_held_ahead_of_keys_typed_after() {
    let root = crate::test_tmp().join(format!("hc-held-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let conn = Arc::new(Conn::default());
    let (frames, out) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    conn.with(|out| {
        out.open(8);
        out.set_relayed(8, true);
    });
    core.lock().relayed.insert(
        (conn_key(&conn), 8),
        Relayed {
            typed_at: None,
            shown_at: std::time::Instant::now(),
            held: Default::default(),
            automatic_input: false,
            line: line.clone(),
            there: 18,
            conn: conn.clone(),
            machine: "away".into(),
            terminal: "t1".into(),
            params: json!({"terminal": "t1", "cols": 80, "rows": 24}),
        },
    );
    assert!(relay_in(&core, &conn, 8, wire::DATA, b"a"));
    assert!(relay_in(&core, &conn, 8, wire::FOCUS, &[1]));
    assert!(relay_in(&core, &conn, 8, wire::DATA, b"b"));
    let (stdin, gone) = tokio::io::duplex(64);
    drop(gone);
    write_line(core.clone(), Arc::downgrade(&line), stdin, out, Arc::default()).await;
    assert!(relay_in(&core, &conn, 8, wire::DATA, b"c"));
    let held = core.lock().relayed.get_mut(&(conn_key(&conn), 8)).unwrap().held.take().unwrap().1;
    assert_eq!(held, b"abc", "the failed write, the frames queued behind it, then a key typed after");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn held_keys_go_only_to_the_terminal_they_were_typed_for() {
    for (address, sent) in [("t1", true), ("t9", false)] {
        let root = crate::test_tmp().join(format!("hc-held-to-{}", crate::platform::random_hex()));
        let paths = Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
        let machine: Machine = serde_json::from_value(json!({
            "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
        }))
        .unwrap();
        let conn = Arc::new(Conn::default());
        let (old_frames, old_rx) = mpsc::unbounded_channel();
        drop(old_rx);
        let (frames, mut rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({}));
        conn.with(|out| {
            out.open(8);
            out.set_relayed(8, true);
        });
        core.lock().relayed.insert(
            (conn_key(&conn), 8),
            Relayed {
                typed_at: None,
                shown_at: std::time::Instant::now(),
                held: Default::default(),
                automatic_input: false,
                line: Line::new(old_frames, &json!({})),
                there: 8,
                conn: conn.clone(),
                machine: machine.id.clone(),
                terminal: "t1".into(),
                params: json!({"terminal": "review", "cols": 80, "rows": 24}),
            },
        );
        assert!(relay_in(&core, &conn, 8, wire::DATA, b"ls\r"));
        let task = tokio::spawn(reattach(core.clone(), machine, line.clone()));
        let frame = rx.recv().await.unwrap();
        let call: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
        line.take_reply(json!({"id": call["id"], "result": {"channel": 18, "terminal": {"address": address}}}));
        task.await.unwrap();
        let got = rx.try_recv().ok();
        assert_eq!(got, sent.then(|| wire::encode(18, wire::DATA, b"ls\r")), "reattached to {address}");
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn reconnect_rejects_downgrade_before_mapping_fallback_data() {
    for stalled in [false, true] {
        // The immediate relay is capable, but its deeper path has downgraded.
        let (frames, mut rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({"features": ["resize_notifications"]}));
        let conn = Arc::new(Conn::default());
        conn.with(|out| {
            out.open(7);
            if stalled {
                out.data(7, &vec![120; wire::WINDOW]);
                while out.next_frame().is_some() {}
            }
        });
        let calling = line.clone();
        let sink = conn.clone();
        let task = tokio::spawn(async move {
            calling
                .call_into(
                    "relay",
                    "terminal.attach",
                    json!({"observe": true, "resumed": true, "resize_notifications": true}),
                    Some(((sink, 7), vec!["resize_notifications"])),
                    Duration::from_secs(1),
                )
                .await
        });
        let request = rx.recv().await.unwrap();
        let request: Value = serde_json::from_slice(&request[wire::HEADER..]).unwrap();
        line.take_reply(json!({"id": request["id"], "result": {"channel": 9, "resize_notifications": false}}));
        // Model buffered DATA consumed before the awakened caller can run.
        if let Some((sink, here)) = lock(&line.streams).get(&9) {
            sink.with(|out| {
                out.data(*here, b"unsupported fallback paint");
            });
        }
        assert!(task.await.unwrap().is_err(), "downgraded reattach must be rejected");
        conn.with(|out| {
            assert_eq!(out.queued(7), 0, "rejected fallback DATA must not enter the downstream queue");
            out.close(7, b"");
            let frame = out.next_frame().expect("CLOSE must not wait for credit");
            assert_eq!(wire::decode_header(frame[..wire::HEADER].try_into().unwrap()).unwrap().1, wire::CLOSE);
            assert!(out.next_frame().is_none());
        });
        assert!(!lock(&line.streams).contains_key(&9), "rejected stream must never be mapped");
    }
}

#[tokio::test]
async fn a_reattach_that_loses_size_owner_is_rejected_like_one_that_loses_resize() {
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({"features": ["resize_notifications", "size_owner"]}));
    let conn = Arc::new(Conn::default());
    conn.with(|out| out.open(7));
    let calling = line.clone();
    let task = tokio::spawn(async move {
        let params = json!({"resumed": true, "resize_notifications": true, "size_owner": true});
        let sink = Some(((conn, 7), vec!["resize_notifications", "size_owner"]));
        calling.call_into("relay", "terminal.attach", params, sink, Duration::from_secs(1)).await
    });
    let request = rx.recv().await.unwrap();
    let request: Value = serde_json::from_slice(&request[wire::HEADER..]).unwrap();
    let downgraded = json!({"channel": 9, "resize_notifications": true, "size_owner": false});
    line.take_reply(json!({"id": request["id"], "result": downgraded}));
    assert!(task.await.unwrap().is_err(), "a reattach without SIZED_BY must be rejected");
    assert!(!lock(&line.streams).contains_key(&9));
}

#[tokio::test]
async fn failed_reattach_drains_pending_data_before_close() {
    let root =
        crate::test_tmp().join(format!("hc-reattach-drain-{}-{}", std::process::id(), crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine = Machine {
        name: "away".into(),
        target: "away".into(),
        via: false,
        temporary: false,
        session: None,
        id: "remote".into(),
        host: "away".into(),
        version: "test".into(),
        build: None,
        keeps_running_after_logout: None,
        logout_linger_user: None,
        facts: Default::default(),
    };
    let conn = Arc::new(Conn::default());
    conn.with(|out| {
        out.open(7);
        assert!(out.data(7, &vec![b'x'; wire::WINDOW]));
        while out.next_frame().is_some() {}
        assert!(out.data(7, b"last output before the line dropped"));
        assert!(out.next_frame().is_none(), "pending output must wait for credit");
    });
    let (old_frames, old_rx) = mpsc::unbounded_channel();
    let old_line = Line::new(old_frames, &json!({}));
    core.lock().relayed.insert(
        (conn_key(&conn), 7),
        Relayed {
            typed_at: None,
            shown_at: std::time::Instant::now(),
            held: Default::default(),
            automatic_input: true,
            line: old_line,
            there: 9,
            conn: conn.clone(),
            machine: machine.id.clone(),
            terminal: "t1".into(),
            params: json!({"terminal": "t1"}),
        },
    );
    drop(old_rx); // The viewer survives its old line.
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let task = tokio::spawn(reattach(core.clone(), machine, line.clone()));
    let request = rx.recv().await.unwrap();
    let request: Value = serde_json::from_slice(&request[wire::HEADER..]).unwrap();
    assert_eq!(request["method"], "terminal.attach");
    line.take_reply(crate::rpc::response(
        request["id"].clone(),
        Err(RpcError::new("finished", "terminal finished", "")),
    ));
    task.await.unwrap();
    assert!(core.lock().relayed.is_empty());
    conn.with(|out| {
        out.credit(7, wire::WINDOW);
        let data = out.next_frame().expect("queued output before CLOSE");
        assert_eq!(wire::decode_header(data[..wire::HEADER].try_into().unwrap()).unwrap().1, wire::DATA);
        assert_eq!(&data[wire::HEADER..], b"last output before the line dropped");
        let close = out.next_frame().expect("CLOSE after queued output");
        assert_eq!(wire::decode_header(close[..wire::HEADER].try_into().unwrap()).unwrap().1, wire::CLOSE);
        assert!(out.next_frame().is_none());
    });
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_misses_and_renames_keep_subscribers_on_the_current_machine() {
    let root =
        crate::test_tmp().join(format!("hc-doc-missed-{}-{}", std::process::id(), crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine = Machine {
        name: "rohan".into(),
        target: "rohan".into(),
        via: false,
        temporary: false,
        session: None,
        id: "remote".into(),
        host: "rohan".into(),
        version: "test".into(),
        build: None,
        keeps_running_after_logout: None,
        logout_linger_user: None,
        facts: Default::default(),
    };
    let (tx, mut rx) = mpsc::channel(4);
    let (filtered_tx, mut filtered_rx) = mpsc::channel(4);
    {
        let mut st = core.lock();
        st.events.seq = 7;
        st.machines.push(machine.clone());
        core.subscribe(&mut st, Filter::default(), Sink::Plain { tx, behind: Arc::new(AtomicBool::new(false)) });
        core.subscribe(
            &mut st,
            Filter { terminal: Some("t1".into()), ..Default::default() },
            Sink::Plain { tx: filtered_tx, behind: Arc::new(AtomicBool::new(false)) },
        );
    }
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    mirror_events(&core, &machine, &line, b"{\"method\":\"missed\",\"params\":{\"seq\":9999,\"terminals\":[]}}\n");
    let msg: Value = serde_json::from_str(&rx.try_recv().expect("local missed notification")).unwrap();
    assert_eq!(msg["method"], "missed");
    assert_eq!(msg["params"]["seq"], 7);
    assert!(filtered_rx.try_recv().is_err());
    mirror_replace(&core, &machine, vec![json!({"address":"t1", "state":"live", "status":{"state":"working"}})]);
    rx.try_recv().unwrap();
    let conn = Arc::new(Conn::default());
    conn.with(|out| {
        out.open(1);
        assert!(out.data_lines(1, &vec![b'\n'; wire::MAX_PENDING]));
    });
    {
        let mut st = core.lock();
        core.subscribe(
            &mut st,
            Filter { terminal: Some("renamed/t1".into()), ..Default::default() },
            Sink::Framed { conn: conn.clone(), channel: 1 },
        );
        st.machines[0].name = "renamed".into();
        rename_mirror(&core, &mut st, &machine.id, "rohan", "renamed");
    }
    let mut bytes = Vec::new();
    conn.with(|out| {
        while let Some(frame) = out.next_frame() {
            bytes.extend_from_slice(&frame[wire::HEADER..]);
        }
    });
    let missed = bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find(|line| line["method"] == "missed")
        .expect("backpressure snapshot");
    assert_eq!(missed["params"]["terminals"][0]["address"], "renamed/t1");
    let removed: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    let created: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(removed["params"]["terminal"], "rohan/t1");
    assert_eq!(removed["params"]["type"], "removed");
    assert_eq!(created["params"]["terminal"], "renamed/t1");
    assert_eq!(created["params"]["data"]["status"]["state"], "working");
    mirror_events(&core, &machine, &line, b"{\"method\":\"event\",\"params\":{\"type\":\"status\",\"terminal\":\"t1\",\"data\":{\"status\":{\"state\":\"blocked\"}}}}\n");
    let status: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(status["params"]["terminal"], "renamed/t1");
    assert_eq!(core.lock().mirrors[&machine.id]["renamed/t1"]["status"]["state"], "blocked");
    core.lock().machines.clear();
    mirror_event(&core, &machine, json!({"type": "doc", "data": {"name": "app", "version": 1}}));
    assert!(rx.try_recv().is_err(), "removed machines must not emit doc events");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_line_lost_notice_shows_even_if_the_line_dropped_mid_sequence() {
    let mut screen = ghostty_vt::Terminal::new(80, 24, 0);
    screen.write(b"\x1b_Gm=1;AAAA");
    screen.write(lost_notice("rohan").as_bytes());
    assert!(screen.plain_text().contains("[line to rohan lost"));
}

#[test]
fn frames_on_a_connection_that_never_relayed_do_not_wait_for_the_state_lock() {
    let root = crate::test_tmp().join(format!("hc-relay-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let conn = Arc::new(Conn::default());
    // Stands in for output being parsed.
    let parsing = core.lock();
    let (done, credited) = std::sync::mpsc::channel();
    let c = core.clone();
    let credit =
        std::thread::spawn(move || done.send(relay_in(&c, &conn, 7, wire::CREDIT, &1u32.to_le_bytes())).unwrap());
    let relayed = credited.recv_timeout(std::time::Duration::from_secs(2));
    drop(parsing);
    credit.join().unwrap();
    assert_eq!(relayed, Ok(false));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn frames_on_a_local_channel_do_not_wait_for_the_state_lock_when_another_channel_is_relayed() {
    let root = crate::test_tmp().join(format!("hc-relay-shared-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let conn = Arc::new(Conn::default());
    conn.with(|out| {
        out.open(1);
        out.set_relayed(1, true);
        out.open(2);
    });
    // Stands in for output being parsed.
    let parsing = core.lock();
    let (done, credited) = std::sync::mpsc::channel();
    let c = core.clone();
    let credit =
        std::thread::spawn(move || done.send(relay_in(&c, &conn, 2, wire::CREDIT, &1u32.to_le_bytes())).unwrap());
    let relayed = credited.recv_timeout(std::time::Duration::from_secs(2));
    drop(parsing);
    credit.join().unwrap();
    assert_eq!(relayed, Ok(false));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_machine_wins_over_a_peer_in_a_children_wait_unless_they_are_one_core() {
    let root = std::path::PathBuf::from(format!("/var/tmp/hc-peer-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    core.lock().peers.insert("p1".into(), Peer { name: "desk".into(), ..Default::default() });
    for (machine, wait) in [("other", None), ("p1", Some("p1/t1".to_string()))] {
        let m: Machine = serde_json::from_value(json!({
            "name": "desk", "target": "desk", "id": machine, "host": "desk", "version": "test", "session": null
        }))
        .unwrap();
        core.lock().machines = vec![m];
        assert_eq!(peer_address(&core, &core.lock(), "desk/t1"), wait, "machine {machine}");
    }
    core.lock().peers.insert("p2".into(), Peer { name: "other".into(), ..Default::default() });
    core.lock().machines[0].id = "other".into();
    assert_eq!(peer_address(&core, &core.lock(), "other/t1"), None, "a machine's id wins too");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_parent_kept_by_a_peers_name_is_kept_by_its_id_after_a_restart_and_shown_by_its_name() {
    let root = std::path::PathBuf::from(format!("/var/tmp/hc-peer-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let mut reg = crate::terminals::Registry::default();
    let new = |parent: &str| crate::terminals::NewTerminal {
        parent: Some(parent.into()),
        argv: vec!["sh".into()],
        ..Default::default()
    };
    let child = reg.create(new("desk/t1"), 0).unwrap();
    let local = reg.create(new("t9"), 0).unwrap();
    std::fs::write(root.join("terminals.json"), serde_json::to_vec(&reg).unwrap()).unwrap();
    let peers = json!({"p1": {"name": "desk", "calls_me": "here"}});
    std::fs::write(root.join("peers.json"), peers.to_string()).unwrap();
    let desk =
        json!([{"name": "desk", "target": "desk", "id": "m1", "host": "desk", "version": "test", "session": null}]);
    std::fs::write(root.join("machines.json"), desk.to_string()).unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let st = core.lock();
    let parent = |id: u32| st.reg.terminals[&id].parent.clone();
    assert_eq!(parent(child).as_deref(), Some("p1/t1"));
    assert_eq!(parent(local).as_deref(), Some("t9"));
    let shown = json!(crate::terminals::Public::new(&st, st.reg.terminals[&child].clone()));
    assert_eq!(shown["parent"], "desk/t1");
    drop(st);
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_child_on_a_machine_this_core_added_may_be_answered_by_the_name_it_calls_back_with() {
    let rohan =
        json!({"name": "rohan", "target": "rohan", "id": "m1", "host": "rohan", "version": "test", "session": null});
    let st = State { machines: vec![serde_json::from_value(rohan).unwrap()], ..Default::default() };
    assert!(answerable(&st, "rohan/t5"));
    assert!(answerable(&st, "m1/t5"));
    assert!(!answerable(&st, "elsewhere/t5"));
}

/// A core with a terminal, and the line to the peer its parent is on.
fn core_with_a_child_of_a_peer() -> (Arc<Core>, u32, Arc<Line>, mpsc::UnboundedReceiver<Vec<u8>>, std::path::PathBuf) {
    let root = crate::test_tmp().join(format!("hc-afar-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let (frames, rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let child = {
        let mut st = core.lock();
        st.peers.insert("p1".into(), Peer { name: "desk".into(), calls_me: "here".into(), outbox: vec![] });
        st.peer_lines.insert("p1".into(), (1, line.clone()));
        let new = crate::terminals::NewTerminal {
            parent: Some("p1/t3".into()),
            argv: vec!["sh".into()],
            ..Default::default()
        };
        st.reg.create(new, 0).unwrap()
    };
    (core, child, line, rx, root)
}

#[tokio::test(start_paused = true)]
async fn a_parent_on_a_peer_is_asked_about_again_if_it_ends_meanwhile_and_is_not_waited_for_forever() {
    let (core, child, line, mut rx, root) = core_with_a_child_of_a_peer();
    let ask = || {
        let core = core.clone();
        tokio::spawn(async move {
            let call = crate::api::Call { core: &core, conn: None, plain: None };
            let params = json!({"terminal": crate::terminals::address(child)});
            crate::api::dispatch(&call, "terminal.end_with_parent", params).await
        })
    };
    let call = ask();
    for state in ["live", "finished"] {
        let asked = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        let frame = asked.expect("asked about the parent").unwrap();
        let request: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
        assert_eq!((&request["method"], &request["params"]["terminal"]), (&json!("terminal.get"), &json!("t3")));
        assert!(core.lock().end_with_parent("p1/t3").is_empty(), "nothing asked to end with it yet");
        line.take_reply(crate::rpc::response(request["id"].clone(), Ok(json!({"address": "t3", "state": state}))));
    }
    let refused = call.await.unwrap().unwrap_err();
    assert_eq!(
        (refused.kind.as_ref(), refused.message.as_ref()),
        ("unavailable", "desk/t3, the parent of t1, has ended")
    );
    let started = tokio::time::Instant::now();
    let unanswered = ask().await.unwrap().unwrap_err();
    assert!(unanswered.message.contains("did not say in time"), "{}", unanswered.message);
    assert!(started.elapsed() < Duration::from_secs(30), "sooner than a caller elsewhere gives up");
    assert!(!core.lock().reg.terminals[&child].die_with_parent);
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(start_paused = true)]
async fn a_parent_on_a_peer_is_asked_about_no_longer_than_a_caller_with_a_shorter_timeout_waits() {
    let (core, child, line, mut rx, root) = core_with_a_child_of_a_peer();
    let (frames, mut sent) = mpsc::unbounded_channel();
    let callers = Line::new(frames, &json!({}));
    let waits = Duration::from_secs(2);
    let params = json!({"terminal": crate::terminals::address(child)});
    let caller = callers.call("here", "terminal.end_with_parent", params, waits);
    let here = async {
        let request: Value = serde_json::from_slice(&sent.recv().await.unwrap()[wire::HEADER..]).unwrap();
        let call = crate::api::Call { core: &core, conn: None, plain: None };
        let refused = crate::api::dispatch(&call, "terminal.end_with_parent", request["params"].clone()).await;
        callers.take_reply(crate::rpc::response(request["id"].clone(), refused));
    };
    let (refused, ()) = tokio::join!(caller, here);
    let refused = refused.unwrap_err();
    assert!(refused.message.contains("did not say in time"), "the caller hears the refusal: {}", refused.message);
    assert!(!core.lock().reg.terminals[&child].die_with_parent);
    assert!(lock(&line.pending).is_empty(), "the question given up on waits for no reply");
    let asked: Value = serde_json::from_slice(&rx.recv().await.unwrap()[wire::HEADER..]).unwrap();
    let given_up: Value = serde_json::from_slice(&rx.recv().await.unwrap()[wire::HEADER..]).unwrap();
    assert_eq!((&given_up["method"], &given_up["params"]["id"]), (&json!("$/cancelRequest"), &asked["id"]));
    line.take_reply(crate::rpc::response(asked["id"].clone(), Ok(json!({"address": "t3", "state": "live"}))));
    assert!(!core.lock().reg.terminals[&child].die_with_parent, "a late answer changes nothing");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(start_paused = true)]
async fn an_end_with_parent_that_timed_out_says_it_may_already_have_completed() {
    let (frames, _sent) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let params = json!({"terminal": "t1"});
    let late = line.call("rohan", "terminal.end_with_parent", params, Duration::from_secs(30)).await.unwrap_err();
    assert_eq!(
        (late.message.as_ref(), late.hint.as_ref()),
        ("rohan didn't answer within 30 s", "it may already have completed; check the terminal before retrying")
    );
}

#[tokio::test(start_paused = true)]
async fn a_forwarded_call_cancelled_here_never_claims_it_did_nothing() {
    let end = ("cancelled, but rohan may already have made the change", "check the terminal before retrying");
    let send =
        ("send cancelled, but the text may already have been typed on rohan", "read the terminal before sending again");
    for (method, (why, hint)) in [("terminal.end_with_parent", end), ("terminal.send", send)] {
        for replied in std::iter::once(false).chain([true; 30]) {
            let (frames, mut sent) = mpsc::unbounded_channel();
            let line = Line::new(frames, &json!({}));
            let cancelled = Arc::new(AtomicBool::new(false));
            let call = line.call("rohan", method, json!({"terminal": "t1"}), Duration::from_secs(30));
            let mut call = Box::pin(crate::server::SEND_CANCELLED.scope(cancelled.clone(), call));
            let mut polled = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(call.as_mut().poll(&mut polled).is_pending());
            let mut next = || -> Value { serde_json::from_slice(&sent.try_recv().unwrap()[wire::HEADER..]).unwrap() };
            let asked = next();
            cancelled.store(true, Ordering::Relaxed);
            if replied {
                line.take_reply(crate::rpc::response(asked["id"].clone(), Ok(json!("done"))));
            }
            tokio::time::advance(Duration::from_millis(50)).await;
            let std::task::Poll::Ready(result) = call.as_mut().poll(&mut polled) else { panic!("still waiting") };
            if replied {
                assert_eq!(result.expect("the reply already here"), "done");
                continue;
            }
            let gave_up = result.unwrap_err();
            assert_eq!(
                (gave_up.kind.as_ref(), gave_up.message.as_ref(), gave_up.hint.as_ref()),
                ("cancelled", why, hint)
            );
            let told = next();
            assert_eq!((&told["method"], &told["params"]["id"]), (&json!("$/cancelRequest"), &asked["id"]));
        }
    }
}
