use super::*;
use crate::paths::Paths;

fn core() -> (Arc<Core>, std::path::PathBuf) {
    let root = std::path::PathBuf::from(format!("/var/tmp/hc-detach-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    (Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap(), root)
}

fn away() -> Machine {
    serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap()
}

fn view(core: &Core, conn: &Arc<Conn>, here: u32, line: &Arc<Line>) {
    let there = here + 10;
    conn.with(|out| {
        out.open(here);
        out.set_relayed(here, true);
    });
    lock(&line.streams).insert(there, (conn.clone(), here));
    core.lock().relayed.insert(
        (conn_key(conn), here),
        Relayed {
            automatic_input: false,
            line: line.clone(),
            there,
            conn: conn.clone(),
            machine: "away".into(),
            terminal: "t1".into(),
            params: json!({"terminal": "t1", "cols": 80, "rows": 24}),
            typed_at: None,
            shown_at: std::time::Instant::now(),
            held: Default::default(),
        },
    );
}

fn frames(conn: &Conn) -> Vec<Vec<u8>> {
    let mut out = conn.outbox();
    std::iter::from_fn(|| out.next_frame()).collect()
}

async fn call(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    serde_json::from_slice(&frame[wire::HEADER..]).unwrap()
}

#[tokio::test]
async fn a_detach_ends_a_viewer_whose_output_waits_for_credit_and_no_other() {
    let (core, root) = core();
    let conn = Arc::new(Conn::default());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(tx, &json!({}));
    view(&core, &conn, 7, &line);
    view(&core, &conn, 8, &line);
    conn.with(|out| {
        out.data(7, &vec![b'x'; wire::WINDOW + 1]);
    });
    frames(&conn);
    assert_eq!(conn.outbox().queued(7), 1, "the last byte waits for credit");

    assert!(relay_in(&core, &conn, 7, wire::DATA, b"q"));
    assert!(relay_in(&core, &conn, 7, wire::CLOSE, b""));

    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::DATA, b"q"));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::CLOSE, b""));
    assert_eq!(frames(&conn), [wire::encode(7, wire::CLOSE, b"")]);
    assert!(!lock(&line.streams).contains_key(&17));
    assert!(lock(&line.streams).contains_key(&18));
    assert!(!core.lock().relayed.contains_key(&(conn_key(&conn), 7)));
    assert!(relay_in(&core, &conn, 8, wire::DATA, b"still here"));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(18, wire::DATA, b"still here"));
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_viewer_detached_while_its_line_is_down_is_not_attached_again() {
    let (core, root) = core();
    let conn = Arc::new(Conn::default());
    let (tx, gone) = mpsc::unbounded_channel();
    let old = Line::new(tx, &json!({}));
    view(&core, &conn, 7, &old);
    view(&core, &conn, 8, &old);
    lock(&old.streams).clear();
    drop(gone);
    assert!(relay_in(&core, &conn, 7, wire::DATA, b"rm -rf build\r"));
    assert!(relay_in(&core, &conn, 8, wire::DATA, b"ls\r"));

    assert!(relay_in(&core, &conn, 7, wire::CLOSE, b""));
    assert_eq!(frames(&conn), [wire::encode(7, wire::CLOSE, b"")], "answered without the line");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(tx, &json!({}));
    let task = tokio::spawn(reattach(core.clone(), away(), line.clone()));
    let attach = call(&mut rx).await;
    line.take_reply(json!({"id": attach["id"], "result": {"channel": 28, "terminal": {"address": "t1"}}}));
    tokio::time::timeout(Duration::from_secs(5), task).await.expect("only one viewer is attached again").unwrap();
    assert_eq!(rx.try_recv().unwrap(), wire::encode(28, wire::DATA, b"ls\r"), "the other viewer keeps its held keys");
    assert!(rx.try_recv().is_err());
    assert_eq!(core.lock().relayed.keys().copied().collect::<Vec<_>>(), [(conn_key(&conn), 8)]);
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_viewer_detached_while_it_is_attached_again_is_closed_there() {
    let (core, root) = core();
    let conn = Arc::new(Conn::default());
    let (tx, gone) = mpsc::unbounded_channel();
    let old = Line::new(tx, &json!({}));
    view(&core, &conn, 7, &old);
    lock(&old.streams).clear();
    drop(gone);
    assert!(relay_in(&core, &conn, 7, wire::DATA, b"ls\r"));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(tx, &json!({}));
    let task = tokio::spawn(reattach(core.clone(), away(), line.clone()));
    let attach = call(&mut rx).await;

    assert!(relay_in(&core, &conn, 7, wire::CLOSE, b""));
    line.take_reply(json!({"id": attach["id"], "result": {"channel": 27, "terminal": {"address": "t1"}}}));
    if let Some((conn, here)) = lock(&line.streams).get(&27) {
        conn.with(|out| {
            out.data(*here, b"repaint");
        });
    }
    task.await.unwrap();

    assert_eq!(rx.try_recv().unwrap(), wire::encode(27, wire::CLOSE, b""), "the late stream is closed, no key sent");
    assert!(rx.try_recv().is_err());
    assert_eq!(frames(&conn), [wire::encode(7, wire::CLOSE, b"")]);
    assert!(lock(&line.streams).is_empty());
    assert!(core.lock().relayed.is_empty());
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

/// `cat` stands in for the machine, so every frame sent on the line comes back from it.
async fn echoing_line(core: &Arc<Core>) -> (Arc<Line>, tokio::task::JoinHandle<()>) {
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
    core.lock().machines.push(away());
    let owner = core.clone();
    let task = tokio::spawn(async move { hold(&owner, &away(), dialed).await });
    let line = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(LineState::Connected(line)) = core.lock().lines.get("away") {
                break line.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (line, task)
}

async fn closed(conn: &Conn) -> Vec<Vec<u8>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut sent = Vec::new();
        loop {
            sent.extend(frames(conn));
            if sent.last().is_some_and(|f| f[4] == wire::CLOSE) {
                return sent;
            }
            conn.wake.notified().await;
        }
    })
    .await
    .expect("the viewer hears CLOSE")
}

#[tokio::test]
async fn a_program_that_exits_there_still_delivers_its_last_output() {
    let (core, root) = core();
    let (line, task) = echoing_line(&core).await;
    let conn = Arc::new(Conn::default());
    view(&core, &conn, 7, &line);
    conn.with(|out| {
        out.data(7, &vec![b'x'; wire::WINDOW]);
    });
    frames(&conn);
    let exited = br#"{"reason":"exited"}"#;
    line.frames.send(wire::encode(17, wire::DATA, b"last words")).unwrap();
    line.frames.send(wire::encode(17, wire::CLOSE, exited)).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !core.lock().relayed.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(frames(&conn).is_empty(), "it waits for credit");
    conn.with(|out| out.credit(7, wire::WINDOW));
    assert_eq!(closed(&conn).await, [wire::encode(7, wire::DATA, b"last words"), wire::encode(7, wire::CLOSE, exited)]);
    task.abort();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn viewers_ending_here_and_there_at_once_never_block_each_other() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let (core, root) = core();
            let (line, task) = echoing_line(&core).await;
            let conns: Vec<_> = (0..3000).map(|_| Arc::new(Conn::default())).collect();
            for (n, conn) in conns.iter().enumerate() {
                view(&core, conn, n as u32 + 1, &line);
            }
            for n in 0..conns.len() as u32 {
                line.frames.send(wire::encode(n + 11, wire::CLOSE, b"")).unwrap();
            }
            let (c, closing) = (core.clone(), conns.clone());
            let here = std::thread::spawn(move || {
                for (n, conn) in closing.iter().enumerate().rev() {
                    if n % 2 == 0 {
                        conn_gone(&c, conn);
                    } else {
                        relay_in(&c, conn, n as u32 + 1, wire::CLOSE, b"");
                    }
                }
            });
            tokio::task::spawn_blocking(move || here.join().unwrap()).await.unwrap();
            assert!(core.lock().relayed.is_empty());
            assert!(lock(&line.streams).is_empty());
            for conn in conns.iter().skip(1).step_by(2) {
                let sent = frames(conn);
                assert!(sent.iter().filter(|f| f[4] == wire::CLOSE).count() <= 1, "one CLOSE for one viewer");
            }
            task.abort();
            drop(core);
            std::fs::remove_dir_all(root).unwrap();
        });
        done.send(()).unwrap();
    });
    finished.recv_timeout(Duration::from_secs(15)).expect("the two cleanups deadlocked");
}
