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
    AttachRequest {
        observe,
        resize_notifications,
        size_owner: false,
        origin: Some("test".into()),
        history: 0,
        size,
        display: Display::default(),
        resumed: false,
        typed_ms_ago: None,
        shown: true,
    }
}

fn widened_after_attach(core: &Core, id: u32, observe: bool, size: (u16, u16)) -> String {
    let conn = Arc::new(Conn::default());
    let channel = core.attach(&conn, id, request(observe, false, size)).unwrap().channel;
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
    let channel = core.attach(&leader, id, request(false, false, (20, 6))).unwrap().channel;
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
    let channel = core.attach(&leader, id, request(false, false)).unwrap().channel;
    PAINTS.set(0);
    for cols in 81..100 {
        core.viewer_resize(&leader, channel, cols, 24);
    }
    assert_eq!(PAINTS.get(), 0, "desktop-only drags must not serialize paints");
    let observer = Arc::new(Conn::default());
    let observed = core.attach(&observer, id, request(true, true)).unwrap().channel;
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

fn attach_at(core: &Core, id: u32, size: (u16, u16), shown: bool) -> (Arc<Conn>, u32) {
    let conn = Arc::new(Conn::default());
    let channel = core.attach(&conn, id, AttachRequest { shown, ..request(false, false, size) }).unwrap().channel;
    (conn, channel)
}

fn size_of(core: &Core, id: u32) -> (u16, u16) {
    let st = core.lock();
    let t = &st.reg.terminals[&id];
    assert_eq!(st.screens[&id].size(), (t.cols, t.rows), "the screen and the record agree");
    (t.cols, t.rows)
}

#[test]
fn a_hidden_viewer_never_sets_the_size() {
    let (core, id, root) = core_with_terminal();
    let (shows, shown) = attach_at(&core, id, (142, 44), true);
    let (hides, hidden) = attach_at(&core, id, (168, 45), false);
    assert_eq!(size_of(&core, id), (142, 44), "attaching hidden");
    core.viewer_resize(&hides, hidden, 170, 46);
    core.viewer_focus(&hides, hidden, true);
    core.viewer_input(&hides, hidden, b"x", false);
    assert_eq!(size_of(&core, id), (142, 44), "resized, focused and typed into while hidden");
    core.viewer_input(&shows, shown, b"x", false);
    core.viewer_shown(&hides, hidden, true);
    assert_eq!(size_of(&core, id), (142, 44), "shown, but the other typed last");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_shown_viewer_typed_into_last_sets_the_size() {
    let (core, id, root) = core_with_terminal();
    let (a, ach) = attach_at(&core, id, (100, 30), true);
    let (b, bch) = attach_at(&core, id, (80, 24), true);
    assert_eq!(size_of(&core, id), (80, 24), "with no typing, the one shown last");
    core.viewer_input(&a, ach, b"a", false);
    assert_eq!(size_of(&core, id), (100, 30), "a typed");
    core.viewer_resize(&b, bch, 90, 20);
    core.viewer_focus(&b, bch, true);
    core.viewer_input(&b, bch, b"\x1b[0n", true);
    assert_eq!(size_of(&core, id), (100, 30), "b resized, focused and answered a query, but a typed last");
    core.viewer_input(&b, bch, b"b", false);
    assert_eq!(size_of(&core, id), (90, 20), "b typed");
    core.viewer_input(&a, ach, b"a", false);
    assert_eq!(size_of(&core, id), (100, 30), "a typed again");
    core.viewer_resize(&a, ach, 110, 35);
    assert_eq!(size_of(&core, id), (110, 35), "the leader resized");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

fn attach_from(core: &Core, id: u32, size: (u16, u16), origin: Option<&str>) -> (Arc<Conn>, u32) {
    let conn = Arc::new(Conn::default());
    let req = AttachRequest { origin: origin.map(Into::into), ..request(false, false, size) };
    let channel = core.attach(&conn, id, req).unwrap().channel;
    (conn, channel)
}

#[test]
fn until_a_person_types_the_machine_that_started_it_sets_the_size() {
    let (core, id, root) = core_with_terminal();
    core.lock().reg.terminals.get_mut(&id).unwrap().labels.insert(STARTED_BY.into(), "air".into());
    attach_from(&core, id, (80, 24), Some("tower"));
    assert_eq!(size_of(&core, id), (80, 24), "the only one showing it");
    let (air, air_channel) = attach_from(&core, id, (100, 30), Some("air"));
    let (studio, studio_channel) = attach_from(&core, id, (120, 40), Some("studio"));
    assert_eq!(size_of(&core, id), (100, 30), "started on air, whoever attached before or after it");
    core.viewer_shown(&studio, studio_channel, false);
    core.viewer_shown(&studio, studio_channel, true);
    assert_eq!(size_of(&core, id), (100, 30), "a tab switch on studio takes nothing from air");
    core.viewer_shown(&air, air_channel, false);
    assert_eq!(size_of(&core, id), (120, 40), "air stopped showing it");
    core.viewer_shown(&air, air_channel, true);
    assert_eq!(size_of(&core, id), (100, 30), "air shows it again");

    core.viewer_input(&studio, studio_channel, b"x", false);
    assert_eq!(size_of(&core, id), (120, 40), "typed into from studio");
    core.detach(&studio, Some(studio_channel));
    attach_from(&core, id, (130, 50), Some("studio"));
    attach_from(&core, id, (90, 20), Some("air"));
    assert_eq!(size_of(&core, id), (130, 50), "studio's app is back, and a person typed from there last");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_viewer_whose_machine_nobody_named_sets_the_size_only_by_typing_or_showing_last() {
    let (core, id, root) = core_with_terminal();
    attach_from(&core, id, (100, 30), Some("air"));
    let (old, old_channel) = attach_from(&core, id, (80, 24), None);
    assert_eq!(size_of(&core, id), (80, 24), "nobody said who started it: shown last");
    core.viewer_input(&old, old_channel, b"x", false);
    core.detach(&old, Some(old_channel));
    attach_from(&core, id, (80, 24), None);
    attach_from(&core, id, (110, 35), Some("air"));
    assert_eq!(size_of(&core, id), (110, 35), "typed from a machine nobody named, which credits no viewer");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_typing_viewer_that_asked_hears_another_viewers_size_before_its_repaint() {
    let (core, id, root) = core_with_terminal();
    let (a, ach) = attach_at(&core, id, (100, 30), true);
    let b = Arc::new(Conn::default());
    let bch =
        core.attach(&b, id, AttachRequest { size_owner: true, ..request(false, true, (80, 24)) }).unwrap().channel;
    let frames = |conn: &Arc<Conn>, channel| {
        core.prepare_repaints(conn);
        let mut frames = Vec::new();
        conn.with(|out| {
            out.resume(channel);
            let shown = std::iter::from_fn(|| out.next_frame()).filter(|f| f[4] != wire::SIZED_BY);
            frames.extend(shown.map(|f| (f[4], f[wire::HEADER..].to_vec())));
        });
        frames
    };
    let attached = frames(&b, bch);
    assert_eq!(attached[0], (wire::RESIZE, vec![80, 0, 24, 0]), "the size it attached at, before its first paint");
    assert_eq!(attached[1].0, wire::DATA);
    core.viewer_input(&a, ach, b"a", false);
    let typed = frames(&b, bch);
    assert_eq!(typed[0], (wire::RESIZE, vec![100, 0, 30, 0]), "a typed, so its size");
    assert_eq!((typed[1].0, typed[1].1[0]), (wire::DATA, 0x18), "then a repaint at that size");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_viewer_that_asked_hears_who_sets_the_size_once_per_change() {
    let (core, id, root) = core_with_terminal();
    let asks = |size| AttachRequest { size_owner: true, ..request(false, false, size) };
    let sized_by = |conn: &Arc<Conn>, channel| {
        let mut heard = Vec::new();
        conn.with(|out| {
            out.resume(channel);
            while let Some(f) = out.next_frame() {
                if f[4] == wire::SIZED_BY {
                    heard.push(String::from_utf8(f[wire::HEADER..].to_vec()).unwrap());
                }
            }
        });
        heard
    };
    let a = Arc::new(Conn::default());
    let ach = core.attach(&a, id, asks((100, 30))).unwrap().channel;
    assert_eq!(sized_by(&a, ach), ["{}"], "alone, it sets the size");
    let b = Arc::new(Conn::default());
    let bch = core.attach(&b, id, asks((80, 24))).unwrap().channel;
    assert_eq!(sized_by(&b, bch), ["{}"], "shown last, it sets the size");
    assert_eq!(sized_by(&a, ach), [r#"{"machine":"test"}"#], "another viewer on this machine does");
    core.viewer_input(&a, ach, b"a", false);
    core.viewer_input(&a, ach, b"a", false);
    assert_eq!(sized_by(&a, ach), ["{}"], "typed, and told once");
    assert_eq!(sized_by(&b, bch), [r#"{"machine":"test"}"#]);
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_typing_viewer_hears_no_resize_unless_it_can_also_hear_whose_size_it_is() {
    let (core, id, root) = core_with_terminal();
    let unnamed = AttachRequest { size_owner: true, origin: None, ..request(false, true, (80, 24)) };
    for (req, why) in [
        (request(false, true, (80, 24)), "it never asked for SIZED_BY"),
        (unnamed, "an old relay never named its machine"),
    ] {
        let conn = Arc::new(Conn::default());
        let attached = core.attach(&conn, id, req).unwrap();
        assert!(!attached.resize_notifications && !attached.size_owner, "{why}");
        let mut kinds = Vec::new();
        conn.with(|out| {
            out.resume(attached.channel);
            kinds.extend(std::iter::from_fn(|| out.next_frame()).map(|f| f[4]));
        });
        assert!(!kinds.contains(&wire::RESIZE) && !kinds.contains(&wire::SIZED_BY), "{why}: {kinds:?}");
    }
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_viewer_hears_that_nobody_sets_the_size_once_its_leader_leaves() {
    let (core, id, root) = core_with_terminal();
    let observer = Arc::new(Conn::default());
    let watching = core.attach(&observer, id, AttachRequest { size_owner: true, ..request(true, true, (80, 24)) });
    let och = watching.unwrap().channel;
    let sized_by = |conn: &Arc<Conn>, channel| {
        let mut heard = Vec::new();
        conn.with(|out| {
            out.resume(channel);
            while let Some(f) = out.next_frame() {
                if f[4] == wire::SIZED_BY {
                    heard.push(String::from_utf8(f[wire::HEADER..].to_vec()).unwrap());
                }
            }
        });
        heard
    };
    assert_eq!(sized_by(&observer, och), [r#"{"nobody":true}"#], "no typing viewer");
    let typing = Arc::new(Conn::default());
    let tch =
        core.attach(&typing, id, AttachRequest { origin: Some("air".into()), ..request(false, false, (100, 30)) });
    let tch = tch.unwrap().channel;
    assert_eq!(sized_by(&observer, och), [r#"{"machine":"air"}"#]);
    core.detach(&typing, Some(tch));
    assert_eq!(sized_by(&observer, och), [r#"{"nobody":true}"#], "its leader left");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_leader_relayed_by_an_old_core_is_an_unknown_machine_and_one_with_no_grid_is_nobody_yet() {
    let (core, id, root) = core_with_terminal();
    let sized_by = |conn: &Arc<Conn>, channel| {
        let mut heard = Vec::new();
        conn.with(|out| {
            out.resume(channel);
            while let Some(f) = out.next_frame() {
                if f[4] == wire::SIZED_BY {
                    heard.push(String::from_utf8(f[wire::HEADER..].to_vec()).unwrap());
                }
            }
        });
        heard
    };
    let asks = |size| AttachRequest { size_owner: true, ..request(false, false, size) };
    let a = Arc::new(Conn::default());
    let ach = core.attach(&a, id, asks((100, 30))).unwrap().channel;
    assert_eq!(sized_by(&a, ach), ["{}"]);
    let unnamed = Arc::new(Conn::default());
    core.attach(&unnamed, id, AttachRequest { origin: None, ..request(false, false, (80, 24)) }).unwrap();
    assert_eq!(sized_by(&a, ach), [r#"{"machine":null}"#], "a viewer leads, on a machine nobody named");
    let gridless = Arc::new(Conn::default());
    let uch = core.attach(&gridless, id, asks((0, 0))).unwrap().channel;
    assert!(sized_by(&gridless, uch).is_empty(), "with no grid it sets no size, so it is not told it does");
    assert!(sized_by(&a, ach).is_empty());
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn mouse_motion_does_not_count_as_typing_but_clicks_scrolls_and_keys_do() {
    let (core, id, root) = core_with_terminal();
    let (a, ach) = attach_at(&core, id, (100, 30), true);
    let (b, bch) = attach_at(&core, id, (80, 24), true);
    core.viewer_input(&a, ach, b"a", false);
    assert_eq!(size_of(&core, id), (100, 30));
    for motion in [
        &b"\x1b[<35;10;5M"[..],
        b"\x1b[<35;10;5M\x1b[<32;11;5M",
        b"\x1b[<51;1;1M",
        b"\x1b[MC*%",
        b"\x1b[MC\xc4\x80%",
        b"\x1b[67;10;5M",
    ] {
        core.viewer_input(&b, bch, motion, false);
        assert_eq!(size_of(&core, id), (100, 30), "b only moved the mouse: {motion:?}");
    }
    for (input, by) in [
        (&b"\x1b[<0;10;5M"[..], "click"),
        (b"\x1b[<0;10;5m", "release"),
        (b"\x1b[<64;10;5M", "scroll"),
        (b"\x1b[M *%", "x10 click"),
        (b"\x1b[M \xc4\x80%", "utf-8 click"),
        (b"\x1b[32;10;5M", "urxvt click"),
        (b"\x1b[A", "arrow key"),
        (b"\x1b[<35;10;5Mx", "motion then a key"),
        (b"x", "key"),
    ] {
        core.viewer_input(&a, ach, b"a", false);
        core.viewer_input(&b, bch, input, false);
        assert_eq!(size_of(&core, id), (80, 24), "b's {by} counts as typing");
    }
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_terminal_no_viewer_shows_keeps_its_size() {
    let (core, id, root) = core_with_terminal();
    let (a, ach) = attach_at(&core, id, (100, 30), true);
    let (b, bch) = attach_at(&core, id, (80, 24), false);
    core.viewer_input(&a, ach, b"a", false);
    core.viewer_shown(&a, ach, false);
    assert_eq!(size_of(&core, id), (100, 30), "hidden where it was sized, with another hidden viewer");
    core.viewer_resize(&b, bch, 90, 20);
    assert_eq!(size_of(&core, id), (100, 30), "the other hidden viewer resized");
    core.viewer_shown(&b, bch, true);
    assert_eq!(size_of(&core, id), (90, 20), "the only shown viewer leads");
    core.detach(&b, Some(bch));
    assert_eq!(size_of(&core, id), (90, 20), "the shown one left, a hidden one stays");
    core.detach(&a, Some(ach));
    assert_eq!(size_of(&core, id), core.headless(), "no viewer: headless");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_viewer_back_after_a_dropped_line_keeps_its_place_in_the_typing_order() {
    let (core, id, root) = core_with_terminal();
    let resumed = |typed_ms_ago, size| AttachRequest { resumed: true, typed_ms_ago, ..request(false, false, size) };
    let (stayed, channel) = attach_at(&core, id, (80, 24), true);
    core.viewer_input(&stayed, channel, b"x", false);
    let back = Arc::new(Conn::default());
    let back_channel = core.attach(&back, id, resumed(Some(0), (100, 30))).unwrap().channel;
    assert_eq!(size_of(&core, id), (100, 30), "typed into after the one that stayed");
    core.detach(&back, Some(back_channel));
    core.attach(&back, id, resumed(Some(60_000), (100, 30))).unwrap();
    assert_eq!(size_of(&core, id), (80, 24), "typed into before the one that stayed");

    let shown = Arc::new(Conn::default());
    let shown_channel = core.attach(&shown, id, resumed(None, (120, 40))).unwrap().channel;
    core.viewer_shown(&shown, shown_channel, false);
    core.viewer_shown(&shown, shown_channel, true);
    assert_eq!(size_of(&core, id), (80, 24), "shown again, but never typed into");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_observer_resized_is_painted_at_its_own_width() {
    let (core, id, root) = core_with_terminal();
    let observer = Arc::new(Conn::default());
    let channel = core.attach(&observer, id, request(true, false, (40, 6))).unwrap().channel;
    core.viewer_resize(&observer, channel, 60, 8);
    assert_eq!(core.lock().viewers[&id][0].size, (60, 8));
    assert_eq!(size_of(&core, id), (80, 24), "an observer never sizes the terminal");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_repaint_keeps_a_child_block_on_its_own_record() {
    let (core, id, root) = core_with_terminal();
    let mut st = core.lock();
    let block = serde_json::from_value(serde_json::json!({"state": "blocked"})).unwrap();
    st.reg.terminals.get_mut(&id).unwrap().records.insert("trust".into(), block);
    let mut viewer = ghostty_vt::Terminal::new(80, 24, 1 << 20);
    viewer.write(&first_paint(&st, id, 0, false));
    let ids: Vec<String> = viewer.take_status_reports().into_iter().map(|r| r.id).collect();
    assert_eq!(ids, ["trust"]);
    drop(st);
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

fn typed_from(core: &Core, id: u32) -> Option<Option<String>> {
    core.lock().reg.terminals[&id].last_typed.as_ref().map(|t| t.machine.clone())
}

#[test]
fn only_a_persons_keys_and_clicks_say_which_machine_typed_last() {
    let (core, id, root) = core_with_terminal();
    let (a, ach) = attach_at(&core, id, (80, 24), true);
    let observer = Arc::new(Conn::default());
    let och = core.attach(&observer, id, request(true, false, (80, 24))).unwrap().channel;
    core.viewer_input(&a, ach, b"\x1b[0n", true);
    core.viewer_input(&a, ach, b"\x1b[<35;10;5M", false);
    core.viewer_input(&observer, och, b"x", false);
    assert_eq!(typed_from(&core, id), None, "replies, mouse motion and an observer type nothing");
    core.viewer_input(&a, ach, b"\x1b[<0;10;5M", false);
    assert_eq!(typed_from(&core, id), Some(Some("test".into())), "a click");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_viewer_from_a_relay_too_old_to_name_its_machine_typed_from_an_unknown_one() {
    let (core, id, root) = core_with_terminal();
    let (a, ach) = attach_at(&core, id, (80, 24), true);
    core.viewer_input(&a, ach, b"a", false);
    let old = Arc::new(Conn::default());
    let channel =
        core.attach(&old, id, AttachRequest { origin: None, ..request(false, false, (80, 24)) }).unwrap().channel;
    core.viewer_input(&old, channel, b"b", false);
    assert_eq!(typed_from(&core, id), Some(None), "neither this machine nor the relay's");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn typing_moves_last_typed_when_the_machine_changes_and_otherwise_once_a_minute() {
    let last = crate::terminals::LastTyped { machine: Some("a".into()), ms: 60_000 };
    assert!(typing_moves_last_typed(None, Some("a"), 60_000), "the first typing");
    assert!(typing_moves_last_typed(Some(&last), Some("b"), 60_001), "another machine");
    assert!(typing_moves_last_typed(Some(&last), None, 60_001), "an unknown machine");
    assert!(!typing_moves_last_typed(Some(&last), Some("a"), 119_999), "the same machine within the minute");
    assert!(typing_moves_last_typed(Some(&last), Some("a"), 120_000), "the same machine in the next minute");
}
