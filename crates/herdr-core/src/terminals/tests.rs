// Modified by Praxis Labs.
use super::*;

#[test]
fn a_close_counts_for_any_end_it_caused_and_a_quit_only_for_an_exit_within_ten_seconds() {
    let ms = std::time::Duration::from_millis;
    let end = |end, since, reason| user_end(Some((end, since)), None, reason);
    assert_eq!(end(UserEnd::Close, ms(60_000), "killed"), Some(UserEnd::Close));
    assert_eq!(end(UserEnd::Close, ms(0), "exited"), Some(UserEnd::Close));
    assert_eq!(end(UserEnd::Quit, QUIT_WINDOW, "exited"), Some(UserEnd::Quit));
    assert_eq!(end(UserEnd::Quit, QUIT_WINDOW + ms(1), "exited"), None);
    assert_eq!(end(UserEnd::Quit, ms(0), "killed"), None, "someone else's kill after the quit");
    for unseen in ["holder_lost", "stopped_by_restart", "server_stop", "host_shutdown"] {
        assert_eq!(end(UserEnd::Quit, ms(0), unseen), None, "{unseen}: no exit was observed");
        assert_eq!(end(UserEnd::Close, ms(0), unseen), None, "{unseen}");
    }
}

#[test]
fn a_lost_program_restarts_in_the_last_folder_the_os_gave_not_a_reported_one() {
    let mut reg = Registry::default();
    let id = reg.create(NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0).unwrap();
    let t = reg.terminals.get_mut(&id).unwrap();
    t.last_cwd = Some("/observed".into());
    t.foreground = Some(crate::foreground::Foreground {
        pid: 1,
        name: "sh".into(),
        argv: vec!["sh".into()],
        cwd: String::new(),
        reported_cwd: Some("/reported".into()),
        password_input: false,
        shell: true,
    });
    reg.finish(id, None, None, "holder_lost", 0);
    assert_eq!(reg.terminals[&id].last_cwd.as_deref(), Some("/observed"));
}

#[test]
fn keys_count_for_an_exit_within_two_seconds_unless_a_close_or_quit_does() {
    let ms = std::time::Duration::from_millis;
    assert_eq!(user_end(None, Some(KEYS_WINDOW), "exited"), Some(UserEnd::Keys));
    assert_eq!(user_end(None, Some(KEYS_WINDOW + ms(1)), "exited"), None);
    assert_eq!(user_end(None, Some(ms(0)), "killed"), None, "an agent's kill after the keys");
    assert_eq!(user_end(None, Some(ms(0)), "holder_lost"), None, "no exit was observed");
    assert_eq!(user_end(Some((UserEnd::Close, ms(0))), Some(ms(0)), "exited"), Some(UserEnd::Close));
    assert_eq!(user_end(Some((UserEnd::Quit, ms(0))), Some(ms(0)), "exited"), Some(UserEnd::Quit));
    let late_quit = Some((UserEnd::Quit, QUIT_WINDOW + ms(1)));
    assert_eq!(user_end(late_quit, Some(ms(0)), "exited"), Some(UserEnd::Keys), "the quit was too long ago");
}

fn new(name: Option<&str>) -> NewTerminal {
    NewTerminal { name: name.map(Into::into), argv: vec!["true".into()], cwd: "/".into(), ..Default::default() }
}

#[test]
fn keep_preserves_losses_without_retention_or_rm_but_exit_and_kill_are_final() {
    for reason in ["holder_lost", "stopped_by_restart", "host_shutdown", "server_stop", "signaled", "exited", "killed"]
    {
        for keep in [false, true] {
            let mut r = Registry::default();
            let id = r.create(NewTerminal { keep, rm: true, ..new(None) }, 0).unwrap();
            r.finish(id, Some(3), None, reason, 5);
            let pending = keep && !matches!(reason, "exited" | "killed");
            assert_eq!(r.terminals[&id].is_live(), pending, "{reason}, keep={keep}");
            assert_eq!(r.expired(RETAIN_MS * 5).is_empty(), pending);
            assert_eq!(r.terminals[&id].finished_ms.is_none(), pending);
        }
    }
}

#[test]
fn a_child_is_kept_until_its_live_parent_has_seen_it() {
    let mut r = Registry::default();
    let parent = r.create(new(None), 0).unwrap();
    let child = r.create(NewTerminal { parent: Some(address(parent)), ..new(None) }, 0).unwrap();
    r.finish(child, Some(0), None, "exited", 0);
    r.terminals.get_mut(&child).unwrap().news = 2;
    assert!(r.expired(RETAIN_MS * 5).is_empty(), "unseen by a live parent");
    let c = r.terminals.get_mut(&child).unwrap();
    c.seen = 2;
    c.seen_ms = Some(RETAIN_MS * 5);
    assert!(r.expired(RETAIN_MS * 5 + 10).is_empty(), "a day after it was seen");
    assert_eq!(r.expired(RETAIN_MS * 6 + 10), vec![child]);
    // Without a live parent, the day runs from the finish.
    r.terminals.get_mut(&child).unwrap().seen = 0;
    r.finish(parent, Some(0), None, "exited", 0);
    assert!(r.expired(RETAIN_MS + 10).contains(&child));
}

#[test]
fn ids_are_never_reused_and_names_follow_their_live_holder() {
    let mut r = Registry::default();
    let a = r.create(new(Some("w")), 0).unwrap();
    assert_eq!(r.create(new(Some("w")), 0).unwrap_err().kind, "name_taken");
    r.finish(a, Some(0), None, "exited", 1);
    assert_eq!(r.resolve("w").unwrap(), a);
    let b = r.create(new(Some("w")), 2).unwrap();
    assert_eq!(r.resolve("w").unwrap(), b);
    r.terminals.remove(&b);
    assert_eq!(r.create(new(None), 3).unwrap(), b + 1);
    assert_eq!(r.resolve("t99").unwrap_err().kind, "not_found");
}

#[test]
fn an_issued_id_without_a_record_reads_as_removed() {
    let mut r = Registry::default();
    let id = r.create(new(Some("w")), 0).unwrap();
    r.finish(id, Some(0), None, "exited", 1);
    for gone in r.expired(RETAIN_MS * 2) {
        r.terminals.remove(&gone);
    }
    let removed = r.resolve(&address(id)).unwrap_err();
    assert_eq!((removed.kind.as_str(), removed.removed), ("not_found", true));
    let never = r.resolve(&address(id + 1)).unwrap_err();
    assert_eq!((never.kind.as_str(), never.removed), ("not_found", false));
    assert!(!r.resolve("w").unwrap_err().removed, "a name may never have been used");
}

#[test]
fn ids_count_with_a_digit_then_digits_and_consonants() {
    for (n, a) in [(1, "t1"), (9, "t9"), (10, "t10"), (19, "t19"), (20, "t1b"), (39, "t1z"), (40, "t20"), (279, "t9z")]
    {
        assert_eq!(address(n), a);
    }
    for (n, a) in [(280, "t100"), (8379, "t9zz"), (8380, "t1000"), (148377, "t65jk")] {
        assert_eq!(address(n), a);
        assert_eq!(parse_id(a), Some(n), "{a}");
    }
    assert_eq!(parse_id(&address(u32::MAX)), Some(u32::MAX));
    for not_id in ["t", "t0", "t01", "tb", "t1l", "t1a", "T1", "t1B", "x1", "tmp", "t3po"] {
        assert_eq!(parse_id(not_id), None, "{not_id}");
    }
    assert!(id_shaped("t9zzzzzzzzzz") && parse_id("t9zzzzzzzzzz").is_none(), "too big is still id-shaped");
    let mut r = Registry { next_id: u32::MAX - 1, ..Default::default() };
    r.create(new(None), 0).unwrap();
    assert_eq!(r.create(new(None), 0).unwrap_err().kind, "unavailable");
}

#[test]
fn retention_keeps_a_day_and_at_most_500_finished() {
    let mut r = Registry::default();
    for i in 0..502u64 {
        let id = r.create(new(None), i).unwrap();
        r.finish(id, Some(0), None, "exited", i);
    }
    let live = r.create(new(None), 0).unwrap();
    assert_eq!(r.expired(1000), vec![1, 2]);
    // Over the cap, plus finished at 0..=99 now over a day old.
    let old = r.expired(RETAIN_MS + 100);
    assert_eq!(old.len(), 100);
    assert!(!old.contains(&live));
}
