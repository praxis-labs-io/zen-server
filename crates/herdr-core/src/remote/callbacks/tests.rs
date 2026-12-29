use super::*;
use crate::holder_proto as proto;
use crate::input::{Step, Typing};
use crate::runtime::tests::{fake_terminal, remove_root, test_core};
use crate::terminals::NewTerminal;

fn away() -> Machine {
    serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap()
}

fn replace(core: &Core, id: u32) {
    let mut st = core.lock();
    let t = st.reg.terminals.get_mut(&id).unwrap();
    t.program += 1;
    t.agent_since = t.program;
}

fn reports_idle(core: &Core, st: &mut crate::runtime::State, id: u32) {
    let (app, title, message) = (String::new(), String::new(), String::new());
    let (state, id_of_root) = ("idle", String::new());
    let idle = ghostty_vt::StatusReport { state, kind: None, progress: None, id: id_of_root, app, title, message };
    core.take_report(st, id, &idle);
}

#[tokio::test]
async fn a_caller_that_names_no_program_calls_for_the_last_to_start_work_there() {
    let (core, root) = test_core();
    let (id, _frames) = fake_terminal(&core);
    let address = crate::terminals::address(id);
    let (frames, mut replies) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let ask = async |params: Value, replies: &mut mpsc::UnboundedReceiver<Vec<u8>>| {
        let message = json!({"id": 1, "method": "terminal.get", "params": params});
        from_machine(core.clone(), away(), line.clone(), message).await;
        serde_json::from_slice::<Value>(&replies.recv().await.unwrap()[wire::HEADER..]).unwrap()
    };
    let old_core = json!({"terminal": address, "caller": "t9"});
    assert_eq!(
        ask(old_core.clone(), &mut replies).await["error"]["data"]["kind"],
        "denied",
        "it started nothing there"
    );
    core.lock().reg.terminals.get_mut(&id).unwrap().afar.insert("away".into());
    assert_eq!(
        ask(old_core.clone(), &mut replies).await["result"]["address"],
        address,
        "a grant saved before programs"
    );
    replace(&core, id);
    assert_eq!(ask(old_core.clone(), &mut replies).await["error"]["data"]["kind"], "denied");
    let runs = ask(json!({"terminal": address}), &mut replies).await;
    assert_eq!(runs["result"], json!({"address": address, "state": "live"}), "all a core with children of it needs");
    core.lock().reg.terminals.get_mut(&id).unwrap().afar_programs.insert("away".into(), 1);
    assert_eq!(ask(old_core, &mut replies).await["result"]["address"], address);
    let child_of = |program: u64| json!({"terminal": address, "caller": "t9", "parent": address, "program": program});
    for (program, allowed) in [(0, false), (1, true), (2, false)] {
        let reply = ask(child_of(program), &mut replies).await;
        assert_eq!(reply["result"].is_object(), allowed, "program {program}: {reply}");
    }
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_grant_taken_back_before_a_send_is_typed_stops_it() {
    let (core, root) = test_core();
    let (id, frames) = fake_terminal(&core);
    core.lock().reg.terminals.get_mut(&id).unwrap().created_ms = 0;
    let grant = Grant { machine: "away".into(), program: 0 };
    let how = Typing { force: false, only_if: None, enter: true, caller: Some("away/t9"), grant: Some(&grant) };
    assert_eq!(core.send(id, "x", how).await.err().map(|e| e.kind), Some("denied".into()));
    assert!(frames.try_iter().next().is_none());
    drop(core);
    remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn what_is_left_to_type_never_goes_to_the_next_program() {
    let (core, root) = test_core();
    let (id, frames) = fake_terminal(&core);
    let typing = {
        let core = core.clone();
        tokio::spawn(async move {
            let steps =
                vec![Step::Write(b"a".to_vec()), Step::Pause(Duration::from_secs(5)), Step::Write(b"b".to_vec())];
            core.type_in(id, 0, &[], Duration::ZERO, false, |_, _| Ok(((), steps))).await
        })
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(core.lock().gates.get_mut(&id).unwrap().viewer(b"person", true).is_empty(), "held for now");
    replace(&core, id);
    assert_eq!(typing.await.unwrap().err().map(|e| e.kind), Some("dropped".into()));
    assert_eq!(frames.try_iter().collect::<Vec<_>>(), [proto::frame(proto::INPUT, id, b"a")]);
    let next = core.type_in(id, 1, &[], Duration::ZERO, false, |_, _| Ok(((), vec![Step::Write(b"c".to_vec())]))).await;
    assert!(next.is_ok(), "the terminal takes input again");
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn notes_for_a_parent_on_a_peer_say_which_program_started_each_child() {
    let (core, root) = test_core();
    let (frames, mut told) = mpsc::unbounded_channel();
    {
        let mut st = core.lock();
        st.peers.insert("desk".into(), Peer { name: "desk".into(), calls_me: "away".into(), outbox: vec![] });
        st.peer_lines.insert("desk".into(), (1, Line::new(frames, &json!({}))));
        for program in [Some(0), Some(1), None, Some(1)] {
            let parent = "desk/t3".to_string();
            let origin = program.map(|program| Origin { parent: parent.clone(), program });
            let argv = vec!["sh".into()];
            let new = NewTerminal { argv, parent: Some(parent), origin, notify: true, ..Default::default() };
            let id = st.reg.create(new, now_ms()).unwrap();
            st.reg.terminals.get_mut(&id).unwrap().news = 1;
        }
    }
    let (jobs, queue) = mpsc::unbounded_channel();
    jobs.send(crate::notes::Job::NotesAfar("desk/t3".into())).ok().unwrap();
    drop(jobs);
    core.clone().run_jobs(queue).await;
    let mut said = Vec::new();
    while let Ok(frame) = told.try_recv() {
        let params = serde_json::from_slice::<Value>(&frame[wire::HEADER..]).unwrap()["params"].clone();
        let text = params["text"].as_str().unwrap();
        let children: Vec<u32> = (1..=4).filter(|id| text.contains(&format!("away/t{id} "))).collect();
        said.push((params["program"].as_u64(), children));
    }
    assert_eq!(said, [(None, vec![3]), (Some(0), vec![1]), (Some(1), vec![2, 4])]);
    drop(core);
    remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn a_note_waits_until_a_resume_has_started_the_agent_it_is_for() {
    let (core, root) = test_core();
    let (id, frames) = fake_terminal(&core);
    let state = core.paths.state.clone();
    let grant = Grant { machine: "away".into(), program: 0 };
    std::fs::write(state.join("resume.json"), "").unwrap();
    {
        let mut st = core.lock();
        st.afar_notes.insert(id, vec![(grant, "a child exited".into())]);
        let t = st.reg.terminals.get_mut(&id).unwrap();
        t.afar.insert("away".into());
        (t.program, t.agent_since, t.resuming_since) = (1, 1, Some(0));
        (t.pid, t.resume) = (Some(42), Some(crate::resume::tests::starting("resume.json")));
        reports_idle(&core, &mut st, id);
    }
    let typed = || String::from_utf8_lossy(&frames.try_iter().flatten().collect::<Vec<u8>>()).into_owned();
    let (jobs, queue) = mpsc::unbounded_channel();
    jobs.send(crate::notes::Job::Notes(id)).ok().unwrap();
    let delivering = tokio::spawn(core.clone().run_jobs(queue));
    tokio::time::sleep(Duration::from_secs(90)).await;
    assert!(!typed().contains("a child exited"), "its shell reported before the agent started");
    crate::resume::tests::taken(&state, "resume.json", now_ms(), false);
    tokio::time::sleep(Duration::from_secs(90)).await;
    assert!(typed().contains("a child exited"));
    delivering.abort();
    let _ = delivering.await;
    drop(core);
    remove_root(&root);
}

/// The terminal's first program was lost, and its resume runs but has yet to last.
fn resumed_just_now(core: &Core, id: u32) -> Grant {
    crate::resume::tests::taken(&core.paths.state, "resume.json", now_ms(), false);
    let mut st = core.lock();
    let t = st.reg.terminals.get_mut(&id).unwrap();
    t.afar.insert("away".into());
    (t.created_ms, t.program, t.agent_since, t.resuming_since) = (0, 1, 1, Some(0));
    t.resume = Some(crate::resume::tests::starting("resume.json"));
    Grant { machine: "away".into(), program: 0 }
}

#[tokio::test(start_paused = true)]
async fn a_message_stops_where_its_resumed_agent_ends_or_its_grant_is_taken_back() {
    for (ends, set_aside) in [(true, false), (true, true), (false, false)] {
        let (core, root) = test_core();
        let (id, frames) = fake_terminal(&core);
        let grant = resumed_just_now(&core, id);
        let typing = {
            let core = core.clone();
            tokio::spawn(async move {
                if set_aside {
                    let steps = vec![
                        Step::SetAside(b"set aside".to_vec()),
                        Step::Pause(Duration::from_millis(200)),
                        Step::Write(b"text".to_vec()),
                    ];
                    return core.type_in(id, 0, &[], Duration::ZERO, true, |_, _| Ok(((), steps))).await;
                }
                let how =
                    Typing { force: false, only_if: None, enter: true, caller: Some("away/t9"), grant: Some(&grant) };
                core.send(id, "text", how).await.map(drop)
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        if ends {
            crate::resume::tests::taken(&core.paths.state, "resume.json", now_ms(), true);
        } else {
            core.lock().reg.terminals.get_mut(&id).unwrap().afar.clear();
        }
        assert!(core.lock().gates.get_mut(&id).unwrap().viewer(b"person", true).is_empty(), "held for now");
        let failed = typing.await.unwrap().err().map(|e| e.kind);
        let typed: Vec<_> = frames.try_iter().collect();
        assert_eq!(typed.len(), 2, "only what came before it, ends {ends}, set aside {set_aside}: {typed:?}");
        assert_eq!(typed[1], proto::frame(proto::INPUT, id, b"person"));
        assert_eq!(failed.as_deref(), Some(if ends { "dropped" } else { "denied" }));
        drop(core);
        remove_root(&root);
    }
}

#[tokio::test(start_paused = true)]
async fn a_note_stops_where_its_resumed_agent_ends() {
    let (core, root) = test_core();
    let (id, frames) = fake_terminal(&core);
    let grant = resumed_just_now(&core, id);
    {
        let mut st = core.lock();
        st.afar_notes.insert(id, vec![(grant, "a child exited".into())]);
        reports_idle(&core, &mut st, id);
        st.reg.terminals.get_mut(&id).unwrap().pid = Some(42);
    }
    let (jobs, queue) = mpsc::unbounded_channel();
    jobs.send(crate::notes::Job::Notes(id)).ok().unwrap();
    let delivering = tokio::spawn(core.clone().run_jobs(queue));
    let input = || frames.try_iter().filter(|frame| frame[0] == proto::INPUT);
    let mut typed = Vec::new();
    while typed.is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
        typed.extend(input());
    }
    crate::resume::tests::taken(&core.paths.state, "resume.json", now_ms(), true);
    tokio::time::sleep(Duration::from_secs(90)).await;
    typed.extend(input());
    assert_eq!(typed.len(), 1, "the note's paste, without Enter: {typed:?}");
    assert!(!core.lock().afar_notes.contains_key(&id), "it is dropped");
    delivering.abort();
    let _ = delivering.await;
    drop(core);
    remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn a_note_for_the_lost_agent_does_not_hold_up_the_next_ones() {
    let (core, root) = test_core();
    let (id, frames) = fake_terminal(&core);
    let old = resumed_just_now(&core, id);
    let state = core.paths.state.clone();
    std::fs::remove_file(state.join("resume.claim")).unwrap();
    std::fs::write(state.join("resume.json"), "").unwrap();
    let next = Grant { program: 1, ..old.clone() };
    let (jobs, queue) = mpsc::unbounded_channel();
    let told = |grant: &Grant, text: &str| {
        core.lock().afar_notes.entry(id).or_default().push((grant.clone(), text.into()));
        jobs.send(crate::notes::Job::Notes(id)).ok().unwrap();
    };
    {
        let mut st = core.lock();
        reports_idle(&core, &mut st, id);
        let t = st.reg.terminals.get_mut(&id).unwrap();
        (t.pid, t.program_started_ms) = (Some(42), Some(now_ms()));
        t.afar_programs.insert("away".into(), 1);
    }
    let delivering = tokio::spawn(core.clone().run_jobs(queue));
    let typed = async || {
        tokio::time::sleep(Duration::from_secs(10)).await;
        String::from_utf8_lossy(&frames.try_iter().flatten().collect::<Vec<u8>>()).into_owned()
    };
    told(&old, "old");
    assert!(!typed().await.contains("old"));
    told(&next, "first");
    let shown = typed().await;
    assert!(shown.contains("first") && !shown.contains("old"), "{shown:?}");
    core.lock().reg.terminals.get_mut(&id).unwrap().program_started_ms = Some(0);
    told(&next, "second");
    let shown = typed().await;
    assert!(shown.contains("second") && !shown.contains("old"), "{shown:?}");
    assert!(!core.lock().afar_notes.contains_key(&id), "the old one is given up");
    delivering.abort();
    let _ = delivering.await;
    drop((core, jobs));
    remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn what_a_loss_cuts_off_is_not_said_to_be_typed_and_a_note_waits_for_the_resumed_agent() {
    let (core, root) = test_core();
    let (id, frames) = fake_terminal(&core);
    let input = || frames.try_iter().filter(|frame| frame[0] == proto::INPUT).collect::<Vec<_>>();
    let runs = || {
        let mut st = core.lock();
        let t = st.reg.terminals.get_mut(&id).unwrap();
        (t.pid, t.holder, t.reason) = (Some(42), Some("fake".into()), None);
        reports_idle(&core, &mut st, id);
    };
    let lose = || {
        let killed = proto::Exit { code: None, signal: None };
        core.record_finish(&mut core.lock(), id, killed, "holder_lost");
    };
    {
        let mut st = core.lock();
        let t = st.reg.terminals.get_mut(&id).unwrap();
        (t.keep, t.created_ms) = (true, 0);
        t.afar.insert("away".into());
    }
    let sending = {
        let core = core.clone();
        tokio::spawn(async move {
            let how = Typing { force: false, only_if: None, enter: true, caller: None, grant: None };
            core.send(id, "text", how).await.map(drop)
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(input().len(), 1, "its paste");
    lose();
    assert_eq!(sending.await.unwrap().err().map(|e| e.kind), Some("unavailable".into()));

    let grant = Grant { machine: "away".into(), program: 0 };
    core.lock().afar_notes.insert(id, vec![(grant, "a child exited".into())]);
    runs();
    let (jobs, queue) = mpsc::unbounded_channel();
    jobs.send(crate::notes::Job::Notes(id)).ok().unwrap();
    let delivering = tokio::spawn(core.clone().run_jobs(queue));
    while input().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    lose();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(input().is_empty(), "nothing runs there");
    resumed_just_now(&core, id);
    runs();
    tokio::time::sleep(Duration::from_secs(90)).await;
    let typed = input();
    assert_eq!(typed.len(), 2, "the note again, then Enter: {typed:?}");
    assert!(String::from_utf8_lossy(&typed[0]).contains("a child exited"));
    delivering.abort();
    let _ = delivering.await;
    drop(core);
    remove_root(&root);
}
