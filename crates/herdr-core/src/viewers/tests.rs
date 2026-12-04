// Modified by Praxis Labs.
use super::*;
use crate::wire;
use std::cell::Cell;

thread_local! {
    pub(super) static PAINTS: Cell<usize> = const { Cell::new(0) };
}

fn core_with_terminal() -> (Arc<Core>, u32, std::path::PathBuf) {
    let root = crate::test_tmp().join(format!("hc-resize-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let id = {
        let mut st = core.lock();
        let id = st
            .reg
            .create(
                crate::terminals::NewTerminal { argv: vec!["sh".into()], cols: 80, rows: 24, ..Default::default() },
                0,
            )
            .unwrap();
        st.screens.insert(id, ghostty_vt::Terminal::new(80, 24, 1 << 20));
        id
    };
    (core, id, root)
}

fn request(observe: bool, resize_notifications: bool, size: (u16, u16)) -> AttachRequest {
    AttachRequest { observe, resize_notifications, history: 0, size, display: Display::default(), resumed: false }
}

fn widened_after_attach(core: &Core, id: u32, observe: bool, size: (u16, u16)) -> String {
    let conn = Arc::new(Conn::default());
    let channel = core.attach(&conn, id, request(observe, false, size)).unwrap();
    let mut viewer = ghostty_vt::Terminal::new(size.0, size.1, 1 << 20);
    conn.with(|out| {
        out.resume(channel);
        while let Some(frame) = out.next_frame() {
            if frame[4] == wire::DATA {
                viewer.write(&frame[wire::HEADER..]);
            }
        }
    });
    viewer.resize(80, size.1);
    viewer.plain_text()
}

#[test]
fn a_viewer_attaching_at_the_terminals_size_after_a_resize_gets_soft_wraps() {
    let (core, id, root) = core_with_terminal();
    let leader = Arc::new(Conn::default());
    let channel = core.attach(&leader, id, request(false, false, (20, 6))).unwrap();
    let line = "$ one long line that wraps twice";
    core.lock().screens.get_mut(&id).unwrap().write(line.as_bytes());
    core.detach(&leader, Some(channel));
    assert_ne!(core.lock().screens[&id].size(), (20, 6), "no viewer: the headless size");

    assert_eq!(widened_after_attach(&core, id, false, (20, 6)), line, "attached at its own size");
    assert_eq!(
        widened_after_attach(&core, id, true, (40, 6)),
        "$ one long line that\n wraps twice",
        "a wider observer that never resizes keeps the terminal's rows"
    );
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resize_drags_serialize_nothing_without_observers_and_only_latest_when_stalled() {
    let (core, id, root) = core_with_terminal();
    let leader = Arc::new(Conn::default());
    let request = |observe, resize_notifications| request(observe, resize_notifications, (80, 24));
    let channel = core.attach(&leader, id, request(false, false)).unwrap();
    PAINTS.set(0);
    for cols in 81..100 {
        core.viewer_resize(&leader, channel, cols, 24);
    }
    assert_eq!(PAINTS.get(), 0, "desktop-only drags must not serialize paints");
    let observer = Arc::new(Conn::default());
    let observed = core.attach(&observer, id, request(true, true)).unwrap();
    observer.with(|out| {
        out.resume(observed);
        out.data(observed, &vec![b'x'; wire::WINDOW]);
        while out.next_frame().is_some() {}
    });
    PAINTS.set(0);
    for cols in 100..200 {
        core.viewer_resize(&leader, channel, cols, 24);
        core.prepare_repaints(&observer);
    }
    assert_eq!(PAINTS.get(), 0, "no serialization while credit stalled");
    observer.with(|out| {
        assert_eq!(out.queued(observed), 0, "no obsolete paints accumulated");
        assert!(out.next_frame().is_none());
        out.credit(observed, wire::WINDOW);
    });
    core.prepare_repaints(&observer);
    assert_eq!(PAINTS.get(), 1);
    observer.with(|out| {
        let frame = out.next_frame().unwrap();
        assert_eq!(frame[4], wire::RESIZE);
        assert_eq!(&frame[wire::HEADER..], &[199, 0, 24, 0]);
        let frame = out.next_frame().unwrap();
        assert_eq!(frame[4], wire::DATA);
        assert_eq!(frame[wire::HEADER], 0x18, "cancel a partial old-grid sequence");
    });
    core.prepare_repaints(&observer);
    assert_eq!(PAINTS.get(), 1, "unchanged grid is not repainted twice");
    // Exit before the writer next wakes must still deliver the final screen.
    core.viewer_resize(&leader, channel, 200, 24);
    core.record_finish(&mut core.lock(), id, proto::Exit { code: Some(0), signal: None }, "exited");
    observer.with(|out| {
        let size = out.next_frame().expect("final resize");
        assert_eq!(size[4], wire::RESIZE);
        assert_eq!(&size[wire::HEADER..], &[200, 0, 24, 0]);
        assert_eq!(out.next_frame().unwrap()[4], wire::DATA);
        while let Some(frame) = out.next_frame() {
            if frame[4] == wire::CLOSE {
                break;
            }
        }
    });
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_writer_with_no_repaint_waiting_does_not_wait_for_the_state_lock() {
    let root = crate::test_tmp().join(format!("hc-repaint-lock-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let viewer = Arc::new(Conn::default());
    // Stands in for output being parsed.
    let parsing = core.lock();
    let (done, prepared) = std::sync::mpsc::channel();
    let c = core.clone();
    let writer = std::thread::spawn(move || {
        c.prepare_repaints(&viewer);
        done.send(()).unwrap();
    });
    let waited = prepared.recv_timeout(std::time::Duration::from_secs(2));
    drop(parsing);
    writer.join().unwrap();
    assert_eq!(waited, Ok(()));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}
