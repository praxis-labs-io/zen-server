use super::*;
use crate::holder_proto::Exit;
use serde_json::json;

#[test]
fn a_note_is_one_message_with_or_without_bracketed_paste() {
    assert_eq!(note_paste("a\nb", false), b"a\nb");
    assert_eq!(note_paste("a\nb", true), b"\x1b[200~a\nb\x1b[201~");
}
use crate::terminals::{NewTerminal, Registry};

#[test]
fn notes_say_what_happened_and_where_to_look() {
    let mut r = Registry::default();
    let id = r
        .create(NewTerminal { name: Some("reviewer".into()), argv: vec!["x".into()], ..Default::default() }, 0)
        .unwrap();
    let t = r.terminals.get_mut(&id).unwrap();
    t.turn = 2;
    t.status = Some(crate::status::Status {
        state: "done".into(),
        kind: None,
        progress: None,
        app: String::new(),
        title: String::new(),
        msg: String::new(),
    });
    assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 reviewer stopped (done). Read: hc read t1</hc>");
    t.status.as_mut().unwrap().state = "working".into();
    assert_eq!(
        note(Cli::Hc, t, "t1", &[]),
        "<hc>t1 reviewer stopped. Read: hc read t1</hc>",
        "a stop it started a new turn after is still a stop"
    );
    t.working_again = Some(1);
    assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 reviewer is working again. Wait: hc wait t1</hc>");
    t.working_again = None;
    t.status.as_mut().unwrap().state = "blocked".into();
    t.status.as_mut().unwrap().kind = Some("permission".into());
    assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 reviewer is blocked (permission). See: hc read t1</hc>");
    t.status.as_mut().unwrap().state = "error".into();
    t.status.as_mut().unwrap().msg = format!("rate limited\n{}", "x".repeat(500));
    assert_eq!(
        note(Cli::Hc, t, "t1", &[]),
        "<hc>t1 reviewer hit an error: rate limited. See: hc read t1</hc>",
        "its first line"
    );
    t.status.as_mut().unwrap().msg.clear();
    assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 reviewer hit an error. See: hc read t1</hc>");
    r.finish(id, Some(3), None, "exited", 1);
    assert_eq!(
        note(Cli::Hc, &r.terminals[&id], "rohan/t1", &[]),
        "<hc>rohan/t1 reviewer exited (exit 3). Read: hc read rohan/t1</hc>"
    );
    let last = last_lines("a\n\n  \nb\x1b[201~\tc\n");
    assert_eq!(last, ["a", "b[201~\tc"], "blanks and control characters dropped");
    assert_eq!(
        note(Cli::Hc, &r.terminals[&id], "t1", &last),
        "<hc>t1 reviewer exited (exit 3). Last lines:\na\nb[201~\tc\nRead: hc read t1</hc>"
    );
}

#[test]
fn a_zenterm_build_names_zen_in_tags_and_notes() {
    let mut r = Registry::default();
    let id = r
        .create(NewTerminal { name: Some("reviewer".into()), argv: vec!["x".into()], ..Default::default() }, 0)
        .unwrap();
    r.finish(id, Some(3), None, "exited", 1);
    assert_eq!(
        Cli::Zen.envelope("t7 lead", Some("t7"), "hi"),
        "<zen from=\"t7 lead\" reply=\"zen pane send --pane t7 --enter\">hi</zen>"
    );
    assert_eq!(Cli::Zen.envelope("rohan/t7", None, "hi"), "<zen from=\"rohan/t7\">hi</zen>");
    assert_eq!(
        Cli::Hc.envelope("t7 lead", Some("t7"), "hi"),
        "<hc from=\"t7 lead\" reach=\"hc send t7 when done or stuck\">hi</hc>",
        "an upstream build keeps hc's words"
    );
    assert_eq!(Cli::Hc.envelope("t7", None, "hi"), "<hc from=\"t7\">hi</hc>");
    assert!(Cli::Zen.answers(false), "every zen tag says how to answer, as the app's did");
    assert!(!Cli::Hc.answers(false) && Cli::Hc.answers(true), "hc says it on a worker's first message");
}

fn status(state: &str, kind: Option<&str>) -> Option<crate::status::Status> {
    Some(crate::status::Status {
        state: state.into(),
        kind: kind.map(Into::into),
        progress: None,
        app: String::new(),
        title: String::new(),
        msg: "boom".into(),
    })
}

#[test]
fn zen_notes_use_the_pane_address_and_preserve_its_name() {
    let mut r = Registry::default();
    let labels = [("zen.pane", "2740"), ("zen.name", "zen-1181")].map(|(k, v)| (k.into(), v.into())).into();
    let id = r.create(NewTerminal { labels, argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
    let t = r.terminals.get_mut(&id).unwrap();
    let says = |text: &str| format!("<zen from=\"t1 zen-1181\" reply=\"zen pane send --pane t1 --enter\">{text}</zen>");
    let cases = [
        ("idle", None, "zen-1181 stopped (idle) and says \"boom\": read it with zen pane read --pane t1"),
        ("error", None, "zen-1181 stopped (error) and says \"boom\": read it with zen pane read --pane t1"),
        ("working", None, "zen-1181 stopped: read it with zen pane read --pane t1"),
        (
            "blocked",
            Some("question"),
            "zen-1181 is asking a question: read it with zen pane read --pane t1 and answer it, \
             or ask the user when it is a product or scope call",
        ),
        ("blocked", Some("permission"), "zen-1181 is blocked on a permission prompt; that decision is the user's"),
        ("blocked", Some("auth"), "zen-1181 is blocked on a login; that decision is the user's"),
        ("blocked", None, "zen-1181 is blocked; that decision is the user's"),
    ];
    for (state, kind, text) in cases {
        t.status = status(state, kind);
        assert_eq!(note(Cli::Zen, t, "t1", &[]), says(text), "{state} {kind:?}");
    }
    t.status = status("working", None);
    t.working_again = Some(1);
    assert_eq!(note(Cli::Zen, t, "t1", &[]), says("zen-1181 is working again; wait on it with zen wait t1"));
    t.working_again = None;
    t.status = None;
    assert_eq!(note(Cli::Zen, t, "t1", &[]), says("zen-1181 stopped: read it with zen pane read --pane t1"));
    assert_eq!(
        note(Cli::Zen, t, "rohan/t1", &[]),
        "<zen from=\"rohan/t1 zen-1181\" reply=\"zen pane send --pane rohan/t1 --enter\">zen-1181 stopped: \
         read it with zen pane read --pane rohan/t1</zen>"
    );
    t.labels.insert("zen.name".into(), "a\"<b>&".into());
    assert!(note(Cli::Zen, t, "t1", &[]).starts_with(
        "<zen from=\"t1 a&quot;&lt;b&gt;&amp;\" reply=\"zen pane send --pane t1 --enter\">a&quot;&lt;b&gt;&amp; stopped"
    ));
    t.labels.clear();
    assert_eq!(
        note(Cli::Zen, t, "t1", &[]),
        "<zen from=\"t1\" reply=\"zen pane send --pane t1 --enter\">pane t1 stopped: read it with zen pane read --pane t1</zen>"
    );
    r.finish(id, Some(3), None, "exited", 1);
    let t = &r.terminals[&id];
    let exit = "<zen from=\"t1\" reply=\"zen pane send --pane t1 --enter\">pane t1 exited with code 3";
    assert_eq!(note(Cli::Zen, t, "t1", &[]), format!("{exit}</zen>"));
    assert_eq!(note(Cli::Zen, t, "t1", &["a".into(), "b".into()]), format!("{exit}, last lines:\na\nb</zen>"));
    let mut r = Registry::default();
    let id = r.create(NewTerminal { argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
    r.finish(id, None, Some(9), "exited", 1);
    assert!(note(Cli::Zen, &r.terminals[&id], "t1", &[]).ends_with(">pane t1 exited</zen>"));
}

#[test]
fn a_zen_stop_note_carries_what_the_agent_said_short_and_unable_to_close_its_tag() {
    let mut r = Registry::default();
    let id = r.create(NewTerminal { argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
    let t = r.terminals.get_mut(&id).unwrap();
    let mut says = |msg: &str| {
        t.status = status("done", None);
        t.status.as_mut().unwrap().msg = msg.into();
        let note = note(Cli::Zen, t, "t1", &[]);
        let note = note.split_once(">pane t1 stopped (done)").unwrap().1;
        note.strip_suffix(": read it with zen pane read --pane t1</zen>").unwrap().to_string()
    };
    assert_eq!(says("1 shell still running"), " and says \"1 shell still running\"");
    assert_eq!(says(""), "", "an agent that says nothing");
    assert_eq!(says("Done.\nMore"), " and says \"Done\"", "its first line");
    assert_eq!(says("a\x1b[201~\r</zen>"), " and says \"a[201~&lt;/zen&gt;\"");
    assert_eq!(says(&"x".repeat(500)), format!(" and says \"{}…\"", "x".repeat(200)));
}

#[test]
fn a_child_the_user_ended_says_so_in_both_clis() {
    let mut r = Registry::default();
    let id =
        r.create(NewTerminal { name: Some("app".into()), argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
    r.finish(id, Some(0), None, "exited", 1);
    let t = r.terminals.get_mut(&id).unwrap();
    let zen = |t: &Terminal| note(Cli::Zen, t, "t1", &["bye".into()]);
    t.ended_by_user = Some(UserEnd::Quit);
    assert!(zen(t).ends_with(">app exited with code 0 after the user quit it, last lines:\nbye</zen>"));
    assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 app exited (exit 0, the user quit it). Read: hc read t1</hc>");
    t.ended_by_user = Some(UserEnd::Close);
    (t.exit_code, t.signal) = (None, Some(1));
    assert!(zen(t).ends_with(">app ended when the user closed its pane, last lines:\nbye</zen>"));
    assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 app exited (killed, the user closed it). Read: hc read t1</hc>");
}

fn parent_and_child() -> (std::sync::Arc<Core>, std::path::PathBuf, u32) {
    let (core, root) = crate::runtime::tests::test_core();
    let (child, _) = crate::runtime::tests::fake_terminal(&core);
    let mut st = core.lock();
    let parent = st.reg.create(NewTerminal { argv: vec!["sh".into()], ..Default::default() }, now_ms()).unwrap();
    let t = st.reg.terminals.get_mut(&child).unwrap();
    (t.parent, t.notify) = (Some(crate::terminals::address(parent)), true);
    drop(st);
    (core, root, child)
}

async fn call(core: &std::sync::Arc<Core>, method: &str, params: serde_json::Value) -> serde_json::Value {
    let call = crate::api::Call { core, conn: None, plain: None };
    crate::api::dispatch(&call, method, params).await.unwrap()
}

async fn end(
    core: &std::sync::Arc<Core>,
    child: u32,
    method: &str,
    mut params: serde_json::Value,
    exit: impl std::future::Future<Output = Exit>,
) -> Terminal {
    params["terminal"] = crate::terminals::address(child).into();
    let call = crate::api::Call { core, conn: None, plain: None };
    let ending = async {
        let exit = exit.await;
        core.finish(&mut core.lock(), child, exit);
    };
    let (answer, ()) = tokio::join!(crate::api::dispatch(&call, method, params), ending);
    answer.unwrap();
    core.lock().reg.terminals[&child].clone()
}

async fn killed() -> Exit {
    Exit { code: None, signal: Some(1) }
}

async fn quit_exit() -> Exit {
    Exit { code: Some(0), signal: None }
}

#[tokio::test]
async fn a_person_closing_a_child_tells_its_parent_and_its_parent_closing_it_tells_nothing() {
    let (core, root, child) = parent_and_child();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), Default::default(), crate::events::Sink::Waiter(tx));
    let t = end(&core, child, "terminal.kill", json!({"by_user": true}), killed()).await;
    assert_eq!(t.ended_by_user, Some(UserEnd::Close));
    assert!(note(Cli::Zen, &t, "t2", &[]).ends_with("ended when the user closed its pane</zen>"));
    assert!(t.seen < t.news, "news to its parent");
    let finished = std::iter::from_fn(|| events.try_recv().ok()).find(|e| e["type"] == "finished").unwrap();
    assert_eq!(finished["data"]["ended_by_user"], "close", "{finished}");
    assert_eq!(call(&core, "terminal.get", json!({"terminal": t.address})).await["ended_by_user"], "close");
    assert_eq!(core.wait_result(child, true, "exit", None).ended_by_user, Some(UserEnd::Close));
    drop(core);
    crate::runtime::tests::remove_root(&root);

    let (core, root, child) = parent_and_child();
    let parent = core.lock().reg.terminals[&child].parent.clone();
    let t = end(&core, child, "terminal.kill", json!({"caller": parent}), killed()).await;
    assert_eq!((t.ended_by_user, t.seen), (None, t.news), "its parent ended it: no note");
    assert_eq!(call(&core, "terminal.get", json!({"terminal": t.address})).await.get("ended_by_user").cloned(), None);
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test]
async fn a_stop_reported_while_its_parent_closes_it_is_no_news() {
    for (by_parent, told) in [(true, false), (false, true)] {
        let (core, root, child) = parent_and_child();
        reports(&core, child, "working", None);
        let parent = core.lock().reg.terminals[&child].parent.clone().unwrap();
        let mut unseen = Vec::new();
        let hangup = async {
            reports(&core, child, "idle", None);
            unseen = core.unseen(&core.lock(), &parent);
            killed().await
        };
        let caller = by_parent.then_some(&parent);
        end(&core, child, "terminal.kill", json!({"caller": caller}), hangup).await;
        assert_eq!(unseen.contains(&(child, true)), told, "closed by its parent: {by_parent}");
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }
}

#[tokio::test(start_paused = true)]
async fn a_child_that_survives_its_parents_close_tells_it_later_news_but_not_the_exit_that_close_caused() {
    for (before, stops) in [("working", true), ("working", false), ("blocked", true)] {
        let (core, root, child) = parent_and_child();
        let parent = core.lock().reg.terminals[&child].parent.clone().unwrap();
        let told = || core.unseen(&core.lock(), &parent).contains(&(child, true));
        reports(&core, child, before, None);
        let close = json!({"terminal": crate::terminals::address(child), "caller": parent});
        let real_clock_for_the_save = async {
            tokio::time::sleep(Duration::from_millis(2990)).await;
            tokio::time::resume();
        };
        let (answer, ()) = tokio::join!(call(&core, "terminal.kill", close), real_clock_for_the_save);
        assert_eq!(answer["state"], "live");
        if stops {
            reports(&core, child, "idle", None);
            assert!(told() || before == "blocked", "its stop, unless it may work again at once");
            core.saw(Some(&parent), child);
        }
        let exit = killed().await;
        core.finish(&mut core.lock(), child, exit);
        assert_eq!(told(), stops, "its exit, {before} before");
        drop(core);
        crate::runtime::tests::remove_root(&root);
        tokio::time::pause();
    }
}

#[tokio::test]
async fn a_parents_interrupt_hides_only_the_exit_it_caused() {
    let ctrl_c = Exit { code: None, signal: Some(2) };
    let crash = Exit { code: Some(1), signal: None };
    for (who, ago, exit, quiet) in [
        ("parent", 0, ctrl_c, true),
        ("parent", 1, crash, true),
        ("parent", 5, Exit { code: Some(130), signal: None }, true),
        ("parent", 5, crash, false),
        ("parent", 60, ctrl_c, false),
        ("another", 0, ctrl_c, false),
        ("nobody", 0, ctrl_c, false),
    ] {
        let (core, root, child) = parent_and_child();
        let parent = core.lock().reg.terminals[&child].parent.clone();
        let caller = match who {
            "parent" => parent,
            "another" => Some("t99".into()),
            _ => None,
        };
        core.lock().reg.terminals.get_mut(&child).unwrap().reported = true;
        let params = json!({"terminal": crate::terminals::address(child), "timeout": 0, "caller": caller});
        call(&core, "terminal.interrupt", params).await;
        if let Some(at) = core.lock().interrupted_by_parent.get_mut(&child) {
            *at -= Duration::from_secs(ago);
        }
        let t = end(&core, child, "terminal.get", json!({}), async { exit }).await;
        let told = core.unseen(&core.lock(), t.parent.as_deref().unwrap()).contains(&(child, true));
        assert_eq!(told, !quiet, "{who}, {ago} s before {:?} {:?}", t.exit_code, t.signal);
        assert!(t.news > t.seen.max(t.noted), "a wait still answers with it");
        assert!(core.lock().interrupted_by_parent.is_empty());
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }
}

#[tokio::test]
async fn an_agent_that_stopped_survived_its_parents_interrupt() {
    for before in ["working", "blocked"] {
        let (core, root, child) = parent_and_child();
        let parent = core.lock().reg.terminals[&child].parent.clone();
        reports(&core, child, before, None);
        let params = json!({"terminal": crate::terminals::address(child), "timeout": 0, "caller": parent});
        call(&core, "terminal.interrupt", params).await;
        reports(&core, child, "idle", None);
        let crash = async { Exit { code: Some(1), signal: None } };
        let t = end(&core, child, "terminal.get", json!({}), crash).await;
        assert!(
            core.unseen(&core.lock(), t.parent.as_deref().unwrap()).contains(&(child, true)),
            "its crash is news, {before} before"
        );
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }
}

#[tokio::test]
async fn a_holder_lost_during_a_persons_close_is_not_the_user_closing_it() {
    let (core, root, child) = parent_and_child();
    let params = json!({"terminal": crate::terminals::address(child), "by_user": true});
    let call = crate::api::Call { core: &core, conn: None, plain: None };
    let lost = async {
        core.record_finish(&mut core.lock(), child, Exit { code: None, signal: None }, "holder_lost");
        core.changed.notify_waiters();
    };
    let (answer, ()) = tokio::join!(crate::api::dispatch(&call, "terminal.kill", params), lost);
    answer.unwrap();
    let t = core.lock().reg.terminals[&child].clone();
    assert_eq!(t.ended_by_user, None, "no end was observed: {:?}", t.reason);
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test]
async fn a_quit_counts_for_an_exit_within_ten_seconds_after_it() {
    let (core, root, child) = parent_and_child();
    let quit = json!({"terminal": crate::terminals::address(child)});
    call(&core, "terminal.user_quit", quit.clone()).await;
    assert_eq!(core.lock().ending_by_user[&child].0, UserEnd::Quit);
    let t = end(&core, child, "terminal.get", json!({}), quit_exit()).await;
    assert_eq!(t.ended_by_user, Some(UserEnd::Quit));
    assert!(note(Cli::Zen, &t, "t2", &[]).ends_with("exited with code 0 after the user quit it</zen>"));
    assert_eq!(core.wait_result(child, true, "exit", None).ended_by_user, Some(UserEnd::Quit));
    let again = crate::api::Call { core: &core, conn: None, plain: None };
    let refused = crate::api::dispatch(&again, "terminal.user_quit", quit).await.unwrap_err();
    assert_eq!(refused.kind, "finished", "{refused:?}");
    drop(core);
    crate::runtime::tests::remove_root(&root);

    let (core, root, child) = parent_and_child();
    call(&core, "terminal.user_quit", json!({"terminal": crate::terminals::address(child)})).await;
    core.lock().ending_by_user.get_mut(&child).unwrap().1 -= crate::terminals::QUIT_WINDOW + Duration::from_millis(1);
    let t = end(&core, child, "terminal.get", json!({}), quit_exit()).await;
    assert_eq!(t.ended_by_user, None, "the quit was more than ten seconds before");
    assert!(note(Cli::Zen, &t, "t2", &[]).ends_with("exited with code 0</zen>"));
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test]
async fn a_close_wins_over_a_quit_and_a_restart_forgets_a_quit() {
    let (core, root, child) = parent_and_child();
    let address = json!({"terminal": crate::terminals::address(child)});
    let quit_while_closing = async {
        call(&core, "terminal.user_quit", address.clone()).await;
        Exit { code: Some(0), signal: None }
    };
    let close = json!({"by_user": true});
    let t = end(&core, child, "terminal.kill", close, quit_while_closing).await;
    assert_eq!(t.ended_by_user, Some(UserEnd::Close));
    drop(core);
    crate::runtime::tests::remove_root(&root);

    let (core, root, child) = parent_and_child();
    core.lock().reg.terminals.get_mut(&child).unwrap().keep = true;
    call(&core, "terminal.user_quit", address).await;
    core.record_finish(&mut core.lock(), child, Exit { code: None, signal: None }, "holder_lost");
    assert!(core.lock().reg.terminals[&child].is_live(), "kept: waiting for a new shell");
    let t = end(&core, child, "terminal.get", json!({}), quit_exit()).await;
    assert_eq!(t.ended_by_user, None, "the quit was for the run before");
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

fn viewer(core: &std::sync::Arc<Core>, id: u32) -> (std::sync::Arc<crate::wire::Conn>, u32) {
    let conn = std::sync::Arc::new(crate::wire::Conn::default());
    let request = crate::viewers::AttachRequest {
        observe: false,
        resize_notifications: false,
        size_owner: false,
        origin: None,
        history: 0,
        size: (80, 24),
        display: Default::default(),
        resumed: false,
        typed_ms_ago: None,
        shown: true,
    };
    let channel = core.attach(&conn, id, request).unwrap().channel;
    (conn, channel)
}

fn keys_ago(core: &Core, id: u32, ago: Duration) {
    let mut st = core.lock();
    let gate = st.gates.get_mut(&id).unwrap();
    gate.last_keys = Some(gate.last_keys.unwrap() - ago);
}

async fn ctrl_c_exit() -> Exit {
    Exit { code: Some(130), signal: None }
}

#[tokio::test]
async fn an_exit_within_two_seconds_of_a_persons_keys_says_the_user_pressed_keys() {
    let (core, root, child) = parent_and_child();
    let (conn, channel) = viewer(&core, child);
    core.viewer_input(&conn, channel, b"\x03", false);
    keys_ago(&core, child, Duration::from_secs(1));
    let t = end(&core, child, "terminal.get", json!({}), ctrl_c_exit()).await;
    assert_eq!(t.ended_by_user, Some(UserEnd::Keys));
    assert!(t.seen < t.news, "news to its parent");
    let zen = note(Cli::Zen, &t, "t2", &[]);
    assert!(zen.ends_with("exited with code 130 after the user pressed keys in it</zen>"), "{zen}");
    let hc = note(Cli::Hc, &t, "t2", &[]);
    assert!(hc.contains("exited (exit 130, after the user pressed keys)"), "{hc}");
    assert_eq!(core.wait_result(child, true, "exit", None).ended_by_user, Some(UserEnd::Keys));
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test]
async fn automatic_input_the_mouse_focus_reports_and_an_agents_keys_or_interrupt_are_not_a_persons_keys() {
    for how in ["automatic", "mouse", "focus", "terminal.keys", "terminal.interrupt"] {
        let (core, root, child) = parent_and_child();
        let (conn, channel) = viewer(&core, child);
        let address = crate::terminals::address(child);
        match how {
            "automatic" => core.viewer_input(&conn, channel, b"\x1b[0n", true),
            "mouse" => core.viewer_input(&conn, channel, b"\x1b[<35;5;5M\x1b[<0;5;5M\x1b[<0;5;5m\x1b[<64;5;5M", false),
            "focus" => {
                core.lock().screens.get_mut(&child).unwrap().write(b"\x1b[?1004h");
                core.viewer_focus(&conn, channel, true);
                core.viewer_focus(&conn, channel, false);
            }
            "terminal.keys" => drop(call(&core, how, json!({"terminal": address, "keys": ["ctrl+c"]})).await),
            _ => {
                core.lock().reg.terminals.get_mut(&child).unwrap().reported = true;
                core.viewer_input(&conn, channel, b"x", false);
                drop(call(&core, how, json!({"terminal": address, "timeout": 0})).await);
            }
        }
        let t = end(&core, child, "terminal.get", json!({}), ctrl_c_exit()).await;
        assert_eq!(t.ended_by_user, None, "{how}");
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }
}

#[tokio::test]
async fn a_kept_terminals_next_program_does_not_inherit_the_keys() {
    let (core, root, child) = parent_and_child();
    core.lock().reg.terminals.get_mut(&child).unwrap().keep = true;
    let (conn, channel) = viewer(&core, child);
    core.viewer_input(&conn, channel, b"\x03", false);
    core.record_finish(&mut core.lock(), child, Exit { code: None, signal: Some(2) }, "exited");
    assert!(core.lock().reg.terminals[&child].is_live(), "kept: waiting for a new shell");
    core.lock().reg.terminals.get_mut(&child).unwrap().keep = false;
    let t = end(&core, child, "terminal.get", json!({}), ctrl_c_exit()).await;
    assert_eq!(t.ended_by_user, None, "the keys were for the run before");
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[test]
fn this_builds_tags_name_the_agent_cli_it_was_built_for() {
    let tag = crate::brand::AGENT_CLI;
    assert_eq!(Cli::of_build().envelope("t7", None, "hi"), format!("<{tag} from=\"t7\">hi</{tag}>"));
}

#[test]
fn a_kept_parent_without_a_program_takes_no_note_until_it_has_one() {
    let mut r = Registry::default();
    let id = r.create(NewTerminal { argv: vec!["x".into()], keep: true, ..Default::default() }, 0).unwrap();
    let t = r.terminals.get_mut(&id).unwrap();
    t.reported = true;
    t.pid = Some(42);
    assert!(!can_take_note(t), "its agent cleared its status");
    t.status = status("idle", None);
    assert!(can_take_note(t));
    for reason in ["signaled", "spawn_pending"] {
        t.pid = None;
        t.reason = Some(reason.into());
        assert!(!can_take_note(t), "{reason}: typing would fail, and the delivery loop would retry at once");
    }
    t.pid = Some(43);
    t.reason = None;
    (t.reported, t.status) = (false, None); // a fresh shell, as recovery leaves it
    assert!(!can_take_note(t));
    (t.reported, t.status) = (true, status("idle", None));
    assert!(can_take_note(t), "its new program reported");
}

#[test]
fn a_kept_first_tasks_note_says_it_went_in_or_why_it_was_dropped() {
    let mut r = Registry::default();
    let id =
        r.create(NewTerminal { name: Some("review".into()), argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
    let t = r.terminals.get_mut(&id).unwrap();
    let zen = |text: &str| format!("<zen from=\"t1 review\" reply=\"zen pane send --pane t1 --enter\">{text}</zen>");
    let first = |sent: bool| {
        let reason = (!sent).then_some("it was not ready in time");
        serde_json::from_value(json!({ "sent": sent, "reason": reason })).unwrap()
    };
    t.first_message = Some(first(true));
    assert_eq!(
        task_note(Cli::Zen, t, "t1"),
        zen("review was ready and got its first task; wait on it with zen wait t1")
    );
    assert_eq!(task_note(Cli::Hc, t, "t1"), "<hc>t1 review was ready and got its first task. Wait: hc wait t1</hc>");
    t.first_message = Some(first(false));
    let dropped = "review did not get its first task: it was not ready in time; read it with zen pane read --pane t1";
    assert_eq!(task_note(Cli::Zen, t, "t1"), zen(dropped));
    r.finish(id, Some(1), None, "exited", 1);
    let exited = "review exited with code 1 before it got its first task, last lines:\nDo you trust this folder?";
    assert_eq!(note(Cli::Zen, &r.terminals[&id], "t1", &["Do you trust this folder?".into()]), zen(exited));
}

fn reports(core: &Core, id: u32, state: &str, kind: Option<&str>) {
    let mut st = core.lock();
    let held = crate::status::HeldBlock { seq: 0, status: status(state, kind).unwrap() };
    let change = crate::status::apply_held(st.reg.terminals.get_mut(&id).unwrap(), held);
    core.status_changed(&mut st, id, change);
}

fn began_earlier(core: &Core, id: u32, secs: u64) {
    let mut st = core.lock();
    let block = st.reg.terminals.get_mut(&id).unwrap().block.as_mut().unwrap();
    *block.since.as_mut().unwrap() -= secs * 1000;
}

fn blocks_for(core: &Core, id: u32, kind: Option<&str>, secs: u64) {
    reports(core, id, "blocked", kind);
    began_earlier(core, id, secs);
    reports(core, id, "working", None);
}

#[tokio::test]
async fn a_resume_note_says_what_the_block_was_and_how_long_it_lasted() {
    for (kind, secs, zen, hc) in [
        (Some("permission"), 29_940, "8h 19m blocked on a permission prompt", "8h 19m blocked (permission)"),
        (Some("auth"), 75, "1m blocked on a login", "1m blocked (auth)"),
        (Some("question"), 45, "45s blocked on a question", "45s blocked (question)"),
        (None, 3600, "1h 0m blocked", "1h 0m blocked"),
    ] {
        let (core, root, child) = parent_and_child();
        blocks_for(&core, child, kind, secs);
        let t = core.lock().reg.terminals[&child].clone();
        let said = note(Cli::Zen, &t, "t1", &[]);
        assert!(said.ends_with(&format!("is working again after {zen}; wait on it with zen wait t1</zen>")), "{said}");
        let said = note(Cli::Hc, &t, "t1", &[]);
        assert_eq!(said, format!("<hc>t1 is working again after {hc}. Wait: hc wait t1</hc>"));
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }
}

#[tokio::test]
async fn a_second_block_before_the_resume_note_replaces_the_first_and_its_parent_looking_clears_it() {
    let (core, root, child) = parent_and_child();
    blocks_for(&core, child, Some("permission"), 7200);
    blocks_for(&core, child, Some("question"), 60);
    let t = core.lock().reg.terminals[&child].clone();
    assert!(note(Cli::Hc, &t, "t1", &[]).contains("after 1m blocked (question)"), "{:?}", t.left_block);
    core.saw(t.parent.as_deref(), child);
    let t = core.lock().reg.terminals[&child].clone();
    assert_eq!((t.working_again, t.left_block), (None, None));
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

type Frames = std::sync::mpsc::Receiver<Vec<u8>>;

fn listening_parent() -> (std::sync::Arc<Core>, std::path::PathBuf, u32, u32, Frames) {
    let (core, root) = crate::runtime::tests::test_core();
    let (parent, frames) = crate::runtime::tests::fake_terminal(&core);
    let child = {
        let mut st = core.lock();
        let p = st.reg.terminals.get_mut(&parent).unwrap();
        (p.reported, p.status, p.pid) = (true, status("idle", None), Some(42));
        let of_parent = Some(crate::terminals::address(parent));
        let new = NewTerminal { argv: vec!["sh".into()], parent: of_parent, notify: true, ..Default::default() };
        st.reg.create(new, now_ms()).unwrap()
    };
    (core, root, parent, child, frames)
}

#[tokio::test(start_paused = true)]
async fn typing_the_resume_note_clears_the_block_it_told() {
    let (core, root, parent, child, frames) = listening_parent();
    blocks_for(&core, child, Some("permission"), 60);
    assert!(core.type_note(parent).await.unwrap());
    let typed: Vec<u8> = frames.try_iter().flatten().collect();
    assert!(String::from_utf8_lossy(&typed).contains("is working again after 1m blocked"));
    let t = core.lock().reg.terminals[&child].clone();
    assert_eq!((t.working_again, t.left_block), (None, None));
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test]
async fn a_block_whose_reason_changed_gives_its_time_and_no_reason() {
    let (core, root, child) = parent_and_child();
    reports(&core, child, "blocked", Some("permission"));
    began_earlier(&core, child, 7200);
    reports(&core, child, "blocked", Some("question"));
    reports(&core, child, "working", None);
    let t = core.lock().reg.terminals[&child].clone();
    assert_eq!(note(Cli::Hc, &t, "t1", &[]), "<hc>t1 is working again after 2h 0m blocked. Wait: hc wait t1</hc>");
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test]
async fn a_block_with_an_end_no_core_saw_gives_its_reason_and_no_time() {
    for (began_unseen, ended_unseen) in [(true, false), (false, true)] {
        let (core, root, child) = parent_and_child();
        let replaying = |on| core.lock().reg.terminals.get_mut(&child).unwrap().replaying = on;
        replaying(began_unseen);
        reports(&core, child, "blocked", Some("permission"));
        replaying(ended_unseen);
        reports(&core, child, "working", None);
        let t = core.lock().reg.terminals[&child].clone();
        let hc = "<hc>t1 is working again after it was blocked (permission). Wait: hc wait t1</hc>";
        assert_eq!(note(Cli::Hc, &t, "t1", &[]), hc);
        let zen = note(Cli::Zen, &t, "t1", &[]);
        assert!(zen.contains("is working again after it was blocked on a permission prompt; wait on it"), "{zen}");
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }
}

#[tokio::test]
async fn a_record_saved_before_blocks_were_kept_loads_and_its_resume_note_stays_plain() {
    let (core, root, child) = parent_and_child();
    blocks_for(&core, child, Some("permission"), 60);
    let mut saved = serde_json::to_value(&core.lock().reg.terminals[&child]).unwrap();
    assert!(saved.as_object_mut().unwrap().remove("left_block").is_some(), "{saved}");
    let t: Terminal = serde_json::from_value(saved).unwrap();
    assert_eq!(note(Cli::Hc, &t, "t1", &[]), "<hc>t1 is working again. Wait: hc wait t1</hc>");
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

async fn typed_after(frames: &Frames, ms: u64) -> String {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    String::from_utf8(frames.try_iter().flatten().collect())
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into())
}

#[tokio::test(start_paused = true)]
async fn a_child_that_rests_after_a_block_tells_its_parent_once() {
    let (core, root, _, child, frames) = listening_parent();
    let jobs = tokio::spawn(core.clone().run_jobs(core.jobs_rx.lock().unwrap().take().unwrap()));
    reports(&core, child, "blocked", Some("permission"));
    began_earlier(&core, child, 29_940);
    assert!(typed_after(&frames, 1500).await.contains("blocked"));
    let turn = core.lock().reg.terminals[&child].turn;
    let parent = core.lock().reg.terminals[&child].parent.clone().unwrap();
    let told = || core.unseen(&core.lock(), &parent).contains(&(child, true));
    reports(&core, child, "idle", None);
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(!told(), "it may work again at once");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(told());
    let t = core.lock().reg.terminals[&child].clone();
    assert_eq!(t.turn, turn);
    assert_eq!(
        note(Cli::Hc, &t, "t1", &[]),
        "<hc>t1 stopped (idle) after 8h 19m blocked (permission). Read: hc read t1</hc>"
    );
    assert!(note(Cli::Zen, &t, "t1", &[]).ends_with(
        ">pane t1 stopped (idle) after 8h 19m blocked on a permission prompt and says \"boom\": \
         read it with zen pane read --pane t1</zen>"
    ));
    let typed = typed_after(&frames, 5000).await;
    assert_eq!(typed.matches("stopped (idle) after 8h 19m blocked").count(), 1, "{typed}");
    assert_eq!(core.lock().reg.terminals[&child].left_block, None);
    jobs.abort();
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn a_short_rest_after_a_block_is_told_as_working_again() {
    let (core, root, parent, child, frames) = listening_parent();
    let jobs = tokio::spawn(core.clone().run_jobs(core.jobs_rx.lock().unwrap().take().unwrap()));
    reports(&core, child, "blocked", Some("question"));
    began_earlier(&core, child, 120);
    typed_after(&frames, 1500).await;
    reports(&core, child, "idle", None);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let parent = crate::terminals::address(parent);
    assert!(!core.unseen(&core.lock(), &parent).contains(&(child, true)));
    reports(&core, child, "working", None);
    let typed = typed_after(&frames, 5000).await;
    assert_eq!(typed.matches("is working again after 2m blocked").count(), 1, "{typed}");
    assert!(!typed.contains("stopped"), "{typed}");
    jobs.abort();
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn a_rest_its_parent_had_not_heard_of_is_told_as_working_again_once_the_child_works() {
    let (core, root, child) = parent_and_child();
    let jobs = tokio::spawn(core.clone().run_jobs(core.jobs_rx.lock().unwrap().take().unwrap()));
    reports(&core, child, "blocked", None);
    began_earlier(&core, child, 120);
    reports(&core, child, "idle", None);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    reports(&core, child, "working", None);
    let t = core.lock().reg.terminals[&child].clone();
    assert_eq!(note(Cli::Hc, &t, "t1", &[]), "<hc>t1 is working again after 2m blocked. Wait: hc wait t1</hc>");
    jobs.abort();
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn a_rest_during_the_send_that_answered_the_block_is_still_news() {
    let (core, root) = crate::runtime::tests::test_core();
    let (child, _frames) = crate::runtime::tests::fake_terminal(&core);
    let jobs = tokio::spawn(core.clone().run_jobs(core.jobs_rx.lock().unwrap().take().unwrap()));
    {
        let mut st = core.lock();
        let t = st.reg.terminals.get_mut(&child).unwrap();
        (t.reported, t.pid, t.parent, t.notify) = (true, Some(42), Some("t9".into()), true);
    }
    reports(&core, child, "blocked", Some("question"));
    let how = crate::input::Typing { force: false, only_if: None, enter: true, caller: Some("t9"), grant: None };
    let rests = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!core.unseen(&core.lock(), "t9").contains(&(child, true)), "answered");
        reports(&core, child, "idle", None);
    };
    let (sent, ()) = tokio::join!(core.send(child, "yes", how), rests);
    assert_eq!(sent.unwrap().started, Some(false));
    assert!(core.unseen(&core.lock(), "t9").contains(&(child, true)));
    jobs.abort();
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test]
async fn a_look_at_a_rest_too_new_to_tell_is_saved() {
    let (core, root, child) = parent_and_child();
    let parent = core.lock().reg.terminals[&child].parent.clone().unwrap();
    reports(&core, child, "blocked", None);
    core.typed_into(Some(&parent), child);
    reports(&core, child, "idle", None);
    core.save(&core.lock());
    core.saw(Some(&parent), child);
    core.flush_saved().await.unwrap();
    let saved = std::fs::read(core.paths.state.join("terminals.json")).unwrap();
    let saved: Registry = serde_json::from_slice(&saved).unwrap();
    assert_eq!(saved.terminals[&child].resting, None);
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn a_child_that_exits_right_after_resting_tells_only_its_exit() {
    let (core, root, _, child, frames) = listening_parent();
    let jobs = tokio::spawn(core.clone().run_jobs(core.jobs_rx.lock().unwrap().take().unwrap()));
    reports(&core, child, "blocked", None);
    typed_after(&frames, 1500).await;
    reports(&core, child, "idle", None);
    core.finish(&mut core.lock(), child, Exit { code: Some(3), signal: None });
    let typed = typed_after(&frames, 5000).await;
    assert_eq!((typed.matches("exited").count(), typed.matches("stopped").count()), (1, 0), "{typed}");
    jobs.abort();
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn a_rest_after_a_block_is_news_unless_its_parent_heard_of_it_or_is_closing_it() {
    for (case, told) in [
        ("the parent saw the block", true),
        ("the parent answered it as it came to rest", true),
        ("the parent answered it and it soon works again", false),
        ("a report queued before the block arrives after the rest", true),
        ("a report queued since the block was delivered", false),
        ("a report queued since the block still waits", false),
        ("it waits for its first task", false),
        ("its next dialog is up", false),
        ("its program was lost", false),
        ("a queued report was delivered in this turn", true),
        ("a report reached the parent after the block", false),
        ("the parent saw the rest", false),
        ("the parent is closing it", false),
    ] {
        let (core, root, child) = parent_and_child();
        let jobs = tokio::spawn(core.clone().run_jobs(core.jobs_rx.lock().unwrap().take().unwrap()));
        let parent = core.lock().reg.terminals[&child].parent.clone().unwrap();
        let mut queued = None;
        if case == "a report queued before the block arrives after the rest" {
            queued = core.queue_report(Some(&crate::terminals::address(child)), &parent);
        }
        reports(&core, child, "blocked", None);
        {
            let mut st = core.lock();
            let t = st.reg.terminals.get_mut(&child).unwrap();
            t.noted = t.news;
        }
        match case {
            "the parent saw the block" => core.saw(Some(&parent), child),
            "the parent answered it and it soon works again" => core.typed_into(Some(&parent), child),
            "a report queued since the block was delivered" => {
                core.queue_report(Some(&crate::terminals::address(child)), &parent).unwrap().delivered();
            }
            "a report queued since the block still waits" => {
                queued = core.queue_report(Some(&crate::terminals::address(child)), &parent);
            }
            "a queued report was delivered in this turn" => {
                core.lock().reg.terminals.get_mut(&child).unwrap().queued_report_delivered = true;
            }
            "a report reached the parent after the block" => {
                core.sent_to(Some(&crate::terminals::address(child)), &parent);
            }
            _ => {}
        }
        reports(&core, child, "done", None);
        match case {
            "the parent saw the rest" => core.saw(Some(&parent), child),
            "the parent answered it as it came to rest" => core.typed_into(Some(&parent), child),
            "the parent answered it and it soon works again" => reports(&core, child, "working", None),
            "a report queued before the block arrives after the rest" => queued.take().unwrap().delivered(),
            "it waits for its first task" => {
                core.lock().reg.terminals.get_mut(&child).unwrap().first_task_turn = Some(9);
            }
            "its next dialog is up" => {
                let held = crate::status::HeldBlock { seq: 0, status: status("blocked", None).unwrap() };
                core.lock().reg.terminals.get_mut(&child).unwrap().held = Some(held);
            }
            "its program was lost" => {
                core.lock().reg.terminals.get_mut(&child).unwrap().keep = true;
                core.record_finish(&mut core.lock(), child, Exit { code: None, signal: None }, "holder_lost");
                core.typed_into(Some(&parent), child);
                assert_eq!(core.lock().reg.terminals[&child].resting, None, "{case}");
            }
            "the parent is closing it" => {
                core.lock().ended_by_parent.insert(child, tokio::time::Instant::now());
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(core.unseen(&core.lock(), &parent).contains(&(child, true)), told, "{case}");
        if case == "its next dialog is up" {
            core.lock().reg.terminals.get_mut(&child).unwrap().held = None;
            tokio::time::sleep(Duration::from_millis(1100)).await;
            assert!(core.unseen(&core.lock(), &parent).contains(&(child, true)), "the dialog went away again");
        }
        drop(queued);
        jobs.abort();
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_core_still_tells_a_rest_the_last_one_was_holding() {
    let (core, root, child) = parent_and_child();
    let mut jobs = core.jobs_rx.lock().unwrap().take().unwrap();
    reports(&core, child, "blocked", None);
    reports(&core, child, "idle", None);
    while jobs.try_recv().is_ok() {}
    let saved = serde_json::to_value(&core.lock().reg.terminals[&child]).unwrap();
    let t: Terminal = serde_json::from_value(saved).unwrap();
    let parent = t.parent.clone().unwrap();
    core.lock().reg.terminals.insert(child, t);
    core.recover_deferred_notes();
    let told = || core.unseen(&core.lock(), &parent).contains(&(child, true));
    assert!(!told(), "nor does the block it hadn't told cut the hold short");
    let jobs = tokio::spawn(core.clone().run_jobs(jobs));
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(told());
    jobs.abort();
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

fn child_reports(core: &Core, id: u32, state: &'static str) {
    let report = ghostty_vt::StatusReport {
        state,
        kind: (state == "blocked").then_some("permission"),
        progress: None,
        id: "startup/trust".into(),
        app: String::new(),
        title: String::new(),
        message: String::new(),
    };
    core.take_report(&mut core.lock(), id, &report);
}

#[tokio::test(start_paused = true)]
async fn a_child_block_that_ended_is_told_by_the_roots_next_word() {
    for (word, said) in [
        ("working", "is working again after 1m blocked (permission)"),
        ("idle", "stopped (idle) after 1m blocked (permission)"),
    ] {
        for heard in [false, true] {
            let (core, root, parent, child, frames) = listening_parent();
            if !heard {
                core.lock().reg.terminals.get_mut(&parent).unwrap().status = status("blocked", None);
            }
            let jobs = tokio::spawn(core.clone().run_jobs(core.jobs_rx.lock().unwrap().take().unwrap()));
            child_reports(&core, child, "blocked");
            began_earlier(&core, child, 60);
            assert_eq!(typed_after(&frames, 1500).await.contains("is blocked (permission)"), heard);
            child_reports(&core, child, "clear");
            reports(&core, parent, "idle", None);
            let saved = serde_json::to_value(&core.lock().reg.terminals[&child]).unwrap();
            core.lock().reg.terminals.insert(child, serde_json::from_value(saved).unwrap());
            core.recover_deferred_notes();
            assert!(!typed_after(&frames, 5000).await.contains("<hc>"), "{word}: its root has yet to speak");
            reports(&core, child, word, None);
            let typed = typed_after(&frames, 5000).await;
            assert_eq!(typed.matches("<hc>").count(), 1, "{typed}");
            assert!(typed.contains(said), "{typed}");
            jobs.abort();
            drop(core);
            crate::runtime::tests::remove_root(&root);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_core_still_tells_a_parent_that_had_cleared_its_status() {
    let (core, root, parent, child, frames) = listening_parent();
    let jobs = core.jobs_rx.lock().unwrap().take().unwrap();
    core.lock().reg.terminals.get_mut(&parent).unwrap().status = None;
    core.lock().reg.terminals.get_mut(&child).unwrap().news = 1;
    core.recover_deferred_notes();
    let jobs = tokio::spawn(core.clone().run_jobs(jobs));
    assert!(!typed_after(&frames, 5000).await.contains("<hc>"));
    reports(&core, parent, "idle", None);
    assert!(typed_after(&frames, 5000).await.contains("stopped"));
    jobs.abort();
    drop(core);
    crate::runtime::tests::remove_root(&root);
}
