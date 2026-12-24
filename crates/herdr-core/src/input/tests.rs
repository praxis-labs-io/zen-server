use super::*;

#[test]
fn automatic_replies_preserve_the_human_quiet_gate() {
    let mut gate = Gate::default();
    assert_eq!(gate.viewer(b"reply", false), b"reply");
    assert!(gate.last_human.is_none());
    gate.viewer(b"x", true);
    let human = gate.last_human;
    gate.set_busy(true);
    assert!(gate.viewer(b"automatic", false).is_empty());
    assert!(!gate.has_held(), "automatic replies are not a person interrupting a scroll");
    assert_eq!(gate.last_human, human);
    gate.viewer(b"typed", true);
    assert!(gate.has_held());
    assert_eq!(gate.set_busy(false), b"automatictyped");
    assert!(!gate.has_held());
}

#[test]
fn a_draft_lasts_until_sent_or_cleared_in_legacy_and_kitty_modes() {
    let draft = |chunks: &[&[u8]]| {
        let mut g = Gate::default();
        for chunk in chunks {
            g.viewer(chunk, true);
        }
        g.draft
    };
    assert_eq!(draft(&[b"hey", "é".as_bytes()]), 4);
    for clear in [b"\r".as_slice(), b"\x03", b"\x15", b"\x1b[13u", b"\x1b[99;5u", b"\x1b[117;5:1u"] {
        assert_eq!(draft(&[b"hey", clear]), 0, "{clear:?}");
    }
    assert_eq!(draft(&[b"hi\x7f\x08\x7f"]), 0);
    assert_eq!(draft(&[b"\x1b[97u\x1b[98;;98u\x1b[127u"]), 1);
    assert_eq!(draft(&[b"\x1b[97;1:1u\x1b[97;1:2u\x1b[97;1:3u"]), 2);
    assert_eq!(draft(&[b"\x1b[97;129u\x1b[97;129:2u\x7f"]), 1);
    assert_eq!(draft(&[b"hey\x1b[99;133u"]), 0);
    assert_eq!(draft(&[b"hey\x1b", b"\r"]), 0);
    assert_eq!(draft(&[b"hey\x1b\r"]), 3, "legacy shift+enter does not submit");
    assert_eq!(draft(&[b"\x1b", b"\x1b[200~a\r\x1b[201~"]), 2);
    assert_eq!(draft(&[b"hey\x1b[13;1:3u\x1b[99;5:3u"]), 3);
    assert_eq!(draft(&[b"\x1b[A\x1bOB\x1bb\x1b[120;3u\x1b[13;2u\x1b[I\x1b[<0;1;1M"]), 0);
    assert_eq!(draft(&[b"\x1b[M !!"]), 0, "legacy mouse report");
    assert_eq!(draft(&[b"\x1b[200~a\rb\x1b[201~"]), 3, "pasted Enter does not submit");
    assert_eq!(draft(&[b"\x1b[200~a\x1b\x1b[201~\r"]), 0, "pasted Esc before end");
    assert_eq!(draft(&[b"\x1b[20", b"0~ab\x1b[20", b"1~\x1b[13", b"u"]), 0, "fragmented sequences");
    let mut g = Gate::default();
    g.viewer(b"automatic", false);
    assert_eq!(g.draft, 0);
    g.viewer(b"x", true);
    g.viewer(b"\r", false);
    assert_eq!(g.draft, 1);
    assert!(!g.wait(Duration::ZERO, true, Duration::from_secs(60)).is_zero());
    g.viewer(b"\x1b[99;5u", true);
    assert!(!g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero());
    g.last_human = Some(Instant::now() - PASTE_GAP);
    assert!(g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero());
    assert!(!g.wait(Duration::from_secs(3), false, Duration::from_secs(60)).is_zero(), "keys keep their quiet wait");
    g.viewer(b"\x1b[A", true);
    assert!(!g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero(), "other keys keep the quiet wait");
    g.viewer(b"x", true);
    g.last_human = Some(Instant::now() - Duration::from_secs(61));
    assert!(
        g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero(),
        "a draft expires after the last key"
    );
}

#[test]
fn terminal_reply_strings_sent_as_typing_leave_no_draft() {
    let draft = |chunks: &[&[u8]]| {
        let mut g = Gate::default();
        for chunk in chunks {
            g.viewer(chunk, true);
        }
        g.draft
    };
    let mut g = Gate::default();
    g.viewer(b"\x1b_Gi=31;OK\x1b\\", true);
    g.last_human = Some(Instant::now() - Duration::from_secs(3));
    assert!(g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero(), "a reply holds no send");
    for reply in
        [b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07".as_slice(), b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\", b"\x1bP1+r544e=78\x1b\\"]
    {
        assert_eq!(draft(&[reply]), 0, "{reply:?}");
    }
    assert_eq!(draft(&[b"\x1b_Gi=3", b"1;OK\x1b", b"\\hi"]), 2, "a fragmented reply, then typing");
    assert_eq!(draft(&[&[b"\x1b]52;c;".as_slice(), &[b'A'; 300], b"\x07"].concat()]), 0, "a long reply");
    assert_eq!(draft(&[b"\x1b]0;x\x1b[97u"]), 4, "another escape leaves ordinary typing counted");
    assert_eq!(draft(&[b"\x1b]", b"hi"]), 2, "alone it is Alt+]: what follows is typing");
}

#[test]
fn incomplete_reply_strings_keep_draft_protection() {
    let mut g = Gate::default();
    g.viewer(b"\x1b]hi", true);
    g.viewer(b"there", true);
    g.viewer(b"\x07", true);
    assert_eq!(g.draft, 7);
    g.viewer(b"\x15", true);
    assert_eq!(g.draft, 0);
    assert!(g.draft_ended);
}

#[test]
fn a_reply_can_be_split_after_the_opener() {
    let mut g = Gate::default();
    g.viewer(b"hi", true);
    for byte in b"\x1b_Gi=31;OK\x1b\\" {
        g.viewer(std::slice::from_ref(byte), true);
    }
    assert_eq!(g.draft, 2);
}

#[test]
fn a_different_viewer_cannot_finish_a_reply_string() {
    let first = Arc::new(Conn::default());
    let second = Arc::new(Conn::default());
    let mut g = Gate::default();
    g.viewer_from(b"\x1b]11;hi", true, Some((&first, 1)));
    g.viewer_from(b"there\x1b\\", true, Some((&second, 1)));
    assert_eq!(g.draft, 10);

    let mut g = Gate::default();
    g.viewer_from(b"\x1b", true, Some((&first, 1)));
    g.viewer_from(b"]11;hi\x07", true, Some((&second, 1)));
    assert_eq!(g.draft, 5);
}

#[test]
fn handover_restores_partial_input_and_elapsed_quiet() {
    let mut g = Gate::default();
    g.viewer(b"\x1b[200~draft\x1b[20", true);
    g.last_human = Some(Instant::now() - Duration::from_secs(20));
    let saved = serde_json::to_vec(&g.snapshot().unwrap()).unwrap();
    let mut restored = Gate::restore(serde_json::from_slice(&saved).unwrap());
    let left = restored.wait(Duration::ZERO, true, Duration::from_secs(60));
    assert!(left > Duration::from_secs(39) && left <= Duration::from_secs(40));
    restored.viewer(b"1~\r", true);
    assert_eq!(restored.draft, 0);
    assert!(!restored.pasting);
    assert!(restored.draft_ended);
}

#[test]
fn win32_key_events_track_text_repeats_and_clear_controls() {
    let mut g = Gate::default();
    for chunk in [b"\x1b[65;30;97;1;0;1_\x1b[0;0;".as_slice(), b"233;1;0;3_\x1b[65;30;97;0;0;1_"] {
        g.viewer(chunk, true);
    }
    assert_eq!(g.draft, 4);
    g.viewer(b"\x1b[0;0;55357;1;0;1_\x1b[0;0;56832;1;0;1_", true);
    assert_eq!(g.draft, 5, "a UTF-16 surrogate pair types one character");
    g.viewer(b"\x1b[8;14;8;1;0;3_", true);
    assert_eq!(g.draft, 2);
    for clear in [b"\x1b[13;28;13;1;0;1_".as_slice(), b"\x1b[67;46;3;1;8;1_", b"\x1b[85;22;21;1;4;1_"] {
        g.viewer(b"x", true);
        g.viewer(clear, true);
        assert_eq!(g.draft, 0);
        assert!(g.draft_ended);
    }
    g.viewer(b"\x1b[13;28;13;0;0;1_", true);
    assert!(g.draft_ended, "key-up preserves the submit");
    g.viewer(b"\x1b[81;16;64;1;9;1_x\x7f", true);
    assert_eq!(g.draft, 1, "AltGr types its character");
    g.viewer(b"\x1b[;;100;1_", true);
    assert_eq!(g.draft, 2, "omitted fields take their defaults");
    g.viewer(b"\x1b[;;13;1_", true);
    assert!(g.draft_ended);
}

#[tokio::test]
async fn held_sends_go_in_the_order_their_places_were_taken() {
    use std::sync::{Arc, Mutex};
    let (core, root) = crate::runtime::tests::test_core();
    let first = core.take_place(1);
    let cancelled = core.take_place(1);
    let mut third = core.take_place(1);
    assert_eq!(core.lock().held[&1].0, 3);
    let order = Arc::new(Mutex::new(Vec::new()));
    let went = Arc::clone(&order);
    let behind = tokio::spawn(async move {
        third.turn().await;
        went.lock().unwrap().push(3);
    });
    drop(cancelled);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(order.lock().unwrap().is_empty(), "went before the place ahead of it was done");
    order.lock().unwrap().push(1);
    drop(first);
    behind.await.unwrap();
    assert_eq!(*order.lock().unwrap(), [1, 3]);
    assert!(!core.lock().held.contains_key(&1), "the line stays once it is empty");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_set_aside_key_is_pressed_only_over_a_draft_still_there_as_the_send_goes_in() {
    use crate::holder_proto as proto;
    let (core, root) = crate::runtime::tests::test_core();
    let (id, frames) = crate::runtime::tests::fake_terminal(&core);
    core.lock().reg.terminals.get_mut(&id).unwrap().created_ms = 0;
    let how = Typing { force: false, only_if: None, enter: true, caller: None };
    let set_aside = proto::frame(proto::INPUT, id, b"\x13");
    let hold = Hold { set_aside: Some("ctrl+s"), waits_out_block: false };
    for draft in [0, 3] {
        core.lock().gates.entry(id).or_default().draft = draft;
        core.type_message(id, "x", how, Message::Held { hold, agent_gen: 0, caller_name: None }).await.unwrap();
        let pressed = frames.try_iter().any(|f| f == set_aside);
        assert_eq!(pressed, draft > 0, "draft {draft}");
        assert_eq!(core.lock().gates[&id].restored_until.is_some(), draft > 0, "draft {draft}");
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_held_send_goes_back_to_waiting_when_a_draft_appears_before_it_types() {
    let (core, root) = crate::runtime::tests::test_core();
    let (id, frames) = crate::runtime::tests::fake_terminal(&core);
    core.lock().reg.terminals.get_mut(&id).unwrap().created_ms = 0;
    std::fs::write(&core.paths.config, "draft_wait = 0\n").unwrap();
    let how = Typing { force: false, only_if: None, enter: true, caller: None };
    {
        let mut st = core.lock();
        let gate = st.gates.entry(id).or_default();
        gate.draft = 3;
        gate.last_human = Some(Instant::now().checked_sub(quiet() + Duration::from_secs(1)).expect("up 4 s"));
    }
    let hold = Hold { set_aside: None, waits_out_block: false };
    let held = core.type_message(id, "x", how, Message::Held { hold, agent_gen: 0, caller_name: None }).await;
    assert_eq!(held.err().map(|e| e.kind), Some("held".into()));
    assert!(frames.try_iter().next().is_none(), "typed into the person's draft");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_submit_waits_for_a_set_aside_draft_to_come_back() {
    let mut gate = Gate { restored_until: Some(Instant::now() + Duration::from_secs(5)), ..Gate::default() };
    let draft = Duration::from_secs(60);
    assert!(gate.wait(quiet(), true, draft) > Duration::from_secs(4), "with no key from the person");
    gate.viewer(b"x", true);
    gate.viewer(b"\r", true);
    assert!(gate.wait(quiet(), true, draft) > Duration::from_secs(4), "after the person's draft ended");
    assert_eq!(gate.wait(Duration::ZERO, false, draft), Duration::ZERO, "a paste alone doesn't wait for it");
}

#[test]
fn keys_held_behind_agent_input_count_once_they_reach_the_program() {
    let mut gate = Gate::default();
    gate.set_busy(true);
    gate.pressed_keys();
    assert_eq!(gate.last_keys, None, "held: the agent's input may end the program first");
    gate.set_busy(false);
    assert!(gate.last_keys.is_some());
    gate.set_busy(true);
    gate.pressed_keys();
    assert!(gate.take_keys().is_some(), "its program ended");
    gate.set_busy(false);
    assert_eq!(gate.last_keys, None, "the held keys never reached it");
}
