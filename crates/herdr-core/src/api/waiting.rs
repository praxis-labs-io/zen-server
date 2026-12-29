//! Waiting: on one terminal, or on children here and on other machines.

use super::*;

/// The given seconds, else config `wait_timeout`, else 180.
pub(super) fn wait_timeout(core: &Core, given: Option<f64>) -> Result<Duration, RpcError> {
    let secs = match given {
        Some(s) => s,
        None => crate::config::delivery(&core.paths.config).wait_timeout.unwrap_or(180.0),
    };
    Ok(seconds(Some(secs))?.unwrap_or_default())
}

pub(super) async fn terminal_wait(core: Ctx<'_>, p: WaitParams) -> Result<WaitResult, RpcError> {
    let timeout = wait_timeout(core, p.timeout)?;
    if let Some(mode) = p.children {
        let result = crate::server::unless_given_up(wait_children_everywhere(core, &p, &word(&mode), timeout)).await?;
        core.flush_observed().await?;
        return result;
    }
    let terminal = p.terminal.as_deref().ok_or_else(|| RpcError::invalid_params("give a terminal, or children"))?;
    let id = resolve(core, terminal)?;
    core.lock().reg.terminals.get(&id).map_or(Ok(()), Terminal::check_reach)?;
    let bare = p.output.is_none();
    // The turn the caller's last send started: kept through timeouts (a retry
    // still waits for it), dropped once a wait ends unless a newer send replaced it.
    let key = p.caller.clone().filter(|_| bare).map(|c| (c, id));
    let after_turn = key.as_ref().and_then(|k| core.lock().last_send.get(k).copied());
    let first_task = after_turn.is_none() && bare;
    let spec = WaitSpec {
        output: p.output,
        timeout,
        after_turn,
        first_task,
        from_start: p.from_start,
        any_message: p.any_message,
    };
    let r = watched(core, p.caller.clone(), id, spec).await?;
    if r.ended
        && let Some(k) = key
    {
        let mut st = core.lock();
        if st.last_send.get(&k).copied() == after_turn {
            st.last_send.remove(&k);
        }
    }
    core.flush_observed().await?;
    Ok(r)
}

pub(super) fn watching(core: &Arc<Core>, caller: Option<String>, id: u32) -> Watching {
    let key = caller.map(|c| (c, id));
    if let Some(key) = &key {
        *core.lock().waiting.entry(key.clone()).or_default() += 1;
    }
    Watching { core: core.clone(), key, answered: false }
}

/// A caller's wait in progress: while it runs, its parent needs no note about it. Dropped unanswered, it wakes the
/// parent for the news it held back.
pub(super) struct Watching {
    core: Arc<Core>,
    key: Option<(String, u32)>,
    answered: bool,
}

impl Watching {
    fn answered(mut self) {
        self.answered = true;
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        if let Some(key) = &self.key {
            let mut st = self.core.lock();
            if let Some(n) = st.waiting.get_mut(key) {
                *n -= 1;
                if *n == 0 {
                    st.waiting.remove(key);
                }
            }
            drop(st);
            if !self.answered {
                self.core.wake_parent_of(key.1);
            }
        }
    }
}

/// A wait the caller is watching; afterwards it has seen the result, and a
/// `--rm` child it was waiting for can go. An error once the caller gave up.
pub(super) async fn watched(
    core: &Arc<Core>,
    caller: Option<String>,
    id: u32,
    spec: WaitSpec,
) -> Result<WaitResult, RpcError> {
    let result = crate::server::unless_given_up(watch(core, caller.clone(), id, spec)).await?;
    has_seen(core, caller.as_deref(), id);
    Ok(result)
}

/// `watched` without removing a finished `--rm` child: while it runs, the
/// caller needs no note, and what it returns is seen before that ends (an
/// exit it reports never becomes a note too).
pub(super) async fn watch(core: &Arc<Core>, caller: Option<String>, id: u32, spec: WaitSpec) -> WaitResult {
    let waiter = caller.as_deref().and_then(crate::terminals::parse_id).map(|id| (id, std::time::Instant::now()));
    let guard = watching(core, caller.clone(), id);
    let result = core.wait(id, spec, waiter).await;
    core.saw(caller.as_deref(), id);
    guard.answered();
    result
}

/// The caller has this terminal's news now; a finished `--rm` child of its can go.
pub(super) fn has_seen(core: &Core, caller: Option<&str>, id: u32) {
    core.saw(caller, id);
    let mut st = core.lock();
    if st.reg.terminals.get(&id).is_some_and(|t| !t.is_live() && t.rm && t.parent.as_deref() == caller) {
        core.remove(&mut st, id);
    }
}

/// A child as it is now, for `--children` replies.
pub(super) fn as_is(t: &Terminal, ended: bool) -> WaitResult {
    let reason = match (ended, t.is_live() && !t.program_lost()) {
        (false, _) => "running",
        (true, true) => "status",
        (true, false) => "exit",
    };
    WaitResult {
        terminal: t.address.clone(),
        ended,
        reason: reason.into(),
        status: crate::status::current_word(t).map(String::from),
        turn: t.turn,
        exit_code: t.exit_code,
        signal: t.signal,
        ended_by_user: t.ended_by_user,
        children: Vec::new(),
        from: None,
    }
}

/// Resolve whose children: a local terminal or a parent on a peer.
pub(super) fn children_of(core: &Core, p: &WaitParams) -> Result<(Option<u32>, String), RpcError> {
    match (&p.terminal, &p.caller) {
        (Some(t), _) => {
            let afar = crate::remote::peer_address(core, &core.lock(), t);
            match afar {
                Some(afar) => Ok((None, afar)),
                None => resolve(core, t).map(|id| (Some(id), crate::terminals::address(id))),
            }
        }
        (None, Some(caller)) => {
            crate::terminals::parse_id(caller).map(|id| (Some(id), crate::terminals::address(id))).ok_or_else(|| {
                RpcError::new("needs_target", "whose children?", "run it inside a terminal, or name the parent")
            })
        }
        (None, None) => Err(RpcError::new("needs_target", "whose children?", "name the parent")),
    }
}

/// Children here and on every machine the parent started work on, waited on
/// together: `any` ends with the first news anywhere, `all` once none is
/// working anywhere, or with a message to the parent. A machine that can't be reached is left out.
pub(super) async fn wait_children_everywhere(
    core: &Arc<Core>,
    p: &WaitParams,
    mode: &str,
    timeout: Duration,
) -> Result<WaitResult, RpcError> {
    let begun = std::time::Instant::now();
    let (parent, address) = children_of(core, p)?;
    if mode == "all" {
        let st = core.lock();
        let mut kids = st.reg.terminals.values().filter(|t| t.parent.as_deref() == Some(address.as_str()));
        kids.try_for_each(Terminal::check_reach)?;
    }
    let afar: Vec<crate::machines::Machine> = {
        let st = core.lock();
        let ids = parent.and_then(|id| st.reg.terminals.get(&id)).map(|t| t.afar.clone()).unwrap_or_default();
        st.machines.iter().filter(|m| ids.contains(&m.id)).cloned().collect()
    };
    let Some(parent) = parent.filter(|_| !afar.is_empty()) else {
        return wait_children(core, p, mode, timeout, false).await;
    };
    let listen = p.caller.as_deref() == Some(address.as_str());
    let mut sides = tokio::task::JoinSet::new();
    let local = WaitParams {
        terminal: p.terminal.clone(),
        children: p.children,
        output: None,
        from_start: false,
        any_message: p.any_message,
        timeout: p.timeout,
        caller: p.caller.clone(),
    };
    let (c, m) = (core.clone(), mode.to_string());
    sides.spawn(async move { (Side::Here, wait_children(&c, &local, &m, timeout, true).await) });
    for machine in afar {
        let params = json!({
            "terminal": format!("{}/{}", core.info.id, crate::terminals::address(parent)),
            "children": mode,
            "timeout": timeout.as_secs_f64(),
            "caller": p.caller.as_ref().map(|c| format!("{}/{c}", core.info.id)),
        });
        let c = core.clone();
        sides.spawn(async move {
            let r = crate::remote::forward(&c, &machine, "terminal.wait", params).await;
            (Side::Afar, r.and_then(|r| serde_json::from_value(r).map_err(|e| RpcError::internal(e.to_string()))))
        });
    }
    merge_sides(core, parent, mode, listen.then_some(begun), sides).await
}

/// How long a message waits for machines about to answer: what one reported counts as seen there, so a reply
/// dropped on its way is lost.
const ANSWERS_GRACE: Duration = Duration::from_millis(500);

#[derive(PartialEq)]
enum Side {
    Here,
    Afar,
}

/// One answer from every side's. `listen`: when the parent's own wait began. In `all` its messages are the local
/// side's until that answers, then this one's, so each has one listener.
async fn merge_sides(
    core: &Core,
    parent: u32,
    mode: &str,
    listen: Option<std::time::Instant>,
    mut sides: tokio::task::JoinSet<(Side, Result<WaitResult, RpcError>)>,
) -> Result<WaitResult, RpcError> {
    let take = |begun| core.lock().messages.get_mut(&parent)?.take_any(begun);
    let mut listening = None;
    let mut grace: Option<tokio::time::Instant> = None;
    let mut merged: Option<WaitResult> = None;
    loop {
        let message = async {
            let Some(begun) = listening else { return std::future::pending().await };
            loop {
                let changed = core.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if core.lock().messages.get(&parent).is_some_and(|m| m.any(begun)) {
                    return;
                }
                changed.await;
            }
        };
        let side = tokio::select! {
            biased;
            side = sides.join_next() => side,
            () = message, if grace.is_none() => {
                grace = Some(tokio::time::Instant::now() + ANSWERS_GRACE);
                continue;
            }
            () = tokio::time::sleep_until(grace.unwrap_or_else(tokio::time::Instant::now)), if grace.is_some() => {
                grace = None;
                let Some(from) = listening.and_then(take) else { continue };
                let so_far = merged.expect("the local side answered");
                return Ok(WaitResult { ended: false, reason: "message".into(), from, ..so_far });
            }
        };
        let Some(side) = side else { break };
        let Ok((side, Ok(r))) = side else { continue };
        // News or a message anywhere ends `any` (dropping the others cancels them there).
        if r.reason == "message" || (mode == "any" && r.ended && !r.children.is_empty()) {
            return Ok(WaitResult { terminal: crate::terminals::address(parent), ..r });
        }
        if side == Side::Here && mode == "all" {
            listening = listen;
        }
        merged = Some(match merged {
            None => WaitResult { terminal: crate::terminals::address(parent), ..r },
            Some(mut m) => {
                m.children.extend(r.children);
                if !r.ended {
                    (m.ended, m.reason) = (false, r.reason);
                }
                m
            }
        });
    }
    let mut merged = merged.ok_or_else(|| RpcError::new("unavailable", "no answer from any machine", ""))?;
    if let Some(from) = listening.and_then(take) {
        if !merged.ended || merged.children.is_empty() {
            merged.reason = "message".into();
        }
        merged.from = from;
    }
    Ok(merged)
}

/// Decided from the children's current facts, again on every change:
/// `all`: none is working (unreported children and sent first tasks still pending count too);
/// the reply lists every child, finished ones too. `any`: a child with news
/// (for the parent itself: news it hasn't seen, even from before the wait), or
/// a message typed into the waiting parent (it sits in its queue until this
/// call ends); idle children are waited on too.
/// `others`: children on other machines count too, so none here is no answer,
/// and once `all` here are done a message is left for the wait on every machine.
pub(super) async fn wait_children(
    core: &Arc<Core>,
    p: &WaitParams,
    mode: &str,
    timeout: Duration,
    others: bool,
) -> Result<WaitResult, RpcError> {
    if p.output.is_some() {
        return Err(RpcError::invalid_params("children waits take no output; wait on one terminal for that"));
    }
    let (parent, address) = children_of(core, p)?;
    let shown = crate::remote::peer_named(&core.lock(), &address);
    let done = |children: Vec<WaitResult>| WaitResult {
        terminal: shown.clone(),
        ended: true,
        reason: "children".into(),
        status: None,
        turn: 0,
        exit_code: None,
        signal: None,
        ended_by_user: None,
        children,
        from: None,
    };
    let any = mode == "any";
    let caller = p.caller.clone();
    let listen = caller.as_deref() == Some(address.as_str());
    let kids_of = |st: &crate::runtime::State| -> Vec<Terminal> {
        st.reg.terminals.values().filter(|t| t.parent.as_deref() == Some(address.as_str())).cloned().collect()
    };
    let busy = |t: &Terminal| {
        t.is_live()
            && !t.program_lost()
            && (!t.reported || t.awaits_first_task() || t.status.as_ref().is_some_and(|s| s.state == "working"))
    };
    let begun = std::time::Instant::now();
    // While the caller waits on them, it needs no notes about them.
    let (start, watching): (std::collections::HashMap<u32, u64>, Vec<Watching>) = {
        let mut st = core.lock();
        let kids = kids_of(&st);
        let watching = kids
            .iter()
            .filter_map(|t| caller.clone().map(|c| (c, t.id())))
            .map(|key| {
                *st.waiting.entry(key.clone()).or_default() += 1;
                Watching { core: core.clone(), key: Some(key), answered: false }
            })
            .collect();
        (kids.iter().map(|t| (t.id(), t.news)).collect(), watching)
    };
    let news = |t: &Terminal| match listen {
        true => t.news > t.seen.max(t.noted),
        false => t.news > start.get(&t.id()).copied().unwrap_or(0),
    };
    // The caller has these now; a `--rm` child it was waiting for can go.
    let seen = |ids: &[u32]| ids.iter().for_each(|&id| has_seen(core, caller.as_deref(), id));
    let answer = |r: WaitResult| {
        watching.into_iter().for_each(Watching::answered);
        Ok(r)
    };
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let (kids, message) = {
            let mut st = core.lock();
            let kids = kids_of(&st);
            let ours = listen && (any || !others || kids.iter().any(busy));
            let message = parent.filter(|_| ours).and_then(|id| st.messages.get_mut(&id)?.take_any(begun));
            (kids, message)
        };
        let ready: Option<Vec<&Terminal>> = match any {
            true => {
                let fresh: Vec<&Terminal> =
                    kids.iter().filter(|t| news(t) && (!busy(t) || !t.awaits_first_task())).collect();
                let nothing_can_happen = !others && !kids.iter().any(Terminal::is_live) && message.is_none();
                (!fresh.is_empty() || message.is_some() || nothing_can_happen).then_some(fresh)
            }
            false => (!kids.iter().any(busy)).then(|| kids.iter().collect()),
        };
        if let (None, Some(from)) = (&ready, &message) {
            let children = kids.iter().map(|t| as_is(t, !busy(t))).collect();
            return answer(WaitResult { ended: false, reason: "message".into(), from: from.clone(), ..done(children) });
        }
        if let Some(results) = ready {
            seen(&results.iter().map(|t| t.id()).collect::<Vec<_>>());
            let mut r = done(results.iter().map(|t| as_is(t, true)).collect());
            if let Some(from) = message {
                if r.children.is_empty() {
                    r.reason = "message".into();
                }
                r.from = from;
            }
            return answer(r);
        }
        if tokio::time::Instant::now() >= deadline {
            let children = kids.iter().filter(|t| t.is_live()).map(|t| as_is(t, !busy(t))).collect();
            return answer(WaitResult { ended: false, reason: "timeout".into(), ..done(children) });
        }
        let _ = tokio::time::timeout_at(deadline, changed).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_wait_dropped_unanswered_wakes_the_parent_and_an_answered_one_does_not() {
        let (core, root) = crate::runtime::tests::test_core();
        let mut jobs = core.jobs_rx.lock().unwrap().take().unwrap();
        for parent in [None, Some("t1".to_string()), Some("t1".into())] {
            let new = NewTerminal { argv: vec!["x".into()], parent, notify: true, ..Default::default() };
            core.lock().reg.create(new, now_ms()).unwrap();
        }
        let wait = |params: serde_json::Value| {
            let core = core.clone();
            async move { dispatch(&Call { core: &core, conn: None, plain: None }, "terminal.wait", params).await }
        };
        for params in [json!({"terminal": "t2", "caller": "t1"}), json!({"children": "all", "caller": "t1"})] {
            let mut answered = params.clone();
            answered["timeout"] = 0.into();
            assert_eq!(wait(answered).await.unwrap()["reason"], "timeout");
            assert!(core.lock().waiting.is_empty() && jobs.try_recv().is_err(), "{params}");

            let mut held = Box::pin(wait(params.clone()));
            let mut polled = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(held.as_mut().poll(&mut polled).is_pending());
            assert!(!core.lock().waiting.is_empty());
            let (done, dropped) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                drop(held);
                let _ = done.send(());
            });
            dropped.recv_timeout(Duration::from_secs(5)).expect("dropping a wait locked state twice");
            assert!(core.lock().waiting.is_empty());
            assert!(matches!(jobs.try_recv(), Ok(crate::notes::Job::Notes(1))), "{params}");
            while jobs.try_recv().is_ok() {}
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    fn side_answer(ended: bool) -> Result<WaitResult, RpcError> {
        let result = |reason: &str, children| WaitResult {
            terminal: "t2".into(),
            ended,
            reason: reason.into(),
            status: None,
            turn: 0,
            exit_code: None,
            signal: None,
            ended_by_user: None,
            children,
            from: None,
        };
        let child = result(if ended { "status" } else { "running" }, Vec::new());
        Ok(result(if ended { "children" } else { "timeout" }, vec![child]))
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_waits_for_a_reply_on_its_way_but_not_for_a_working_machine() {
        let (core, root) = crate::runtime::tests::test_core();
        let begun = std::time::Instant::now();
        for (reply_in, reason, children) in [(ANSWERS_GRACE / 2, "children", 2), (ANSWERS_GRACE * 100, "message", 1)] {
            let mut sides = tokio::task::JoinSet::new();
            sides.spawn(async { (Side::Here, side_answer(true)) });
            sides.spawn(async move {
                tokio::time::sleep(reply_in).await;
                (Side::Afar, side_answer(true))
            });
            core.lock().messages.entry(1).or_default().arrive(Some("t3".into()), begun, true);
            let started = tokio::time::Instant::now();
            let r = merge_sides(&core, 1, "all", Some(begun), sides).await.unwrap();
            assert_eq!((r.reason.as_str(), r.from.as_deref(), r.children.len()), (reason, Some("t3"), children));
            assert_eq!(r.ended, reason == "children");
            assert!(started.elapsed() < ANSWERS_GRACE * 2);
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_message_and_the_last_sides_answer_at_once_come_together() {
        let (core, root) = crate::runtime::tests::test_core();
        let begun = std::time::Instant::now();
        let earlier = begun.checked_sub(Duration::from_secs(1)).unwrap();
        for (ended, arrived, reason, from) in [
            (true, begun, "children", Some("t3")),
            (false, begun, "message", Some("t3")),
            (true, earlier, "children", None),
            (false, earlier, "timeout", None),
        ] {
            let mut sides = tokio::task::JoinSet::new();
            for (side, ended) in [(Side::Here, true), (Side::Afar, ended)] {
                sides.spawn(async move { (side, side_answer(ended)) });
            }
            tokio::task::yield_now().await;
            core.lock().messages.entry(1).or_default().arrive(Some("t3".into()), arrived, true);
            let r = merge_sides(&core, 1, "all", Some(begun), sides).await.unwrap();
            assert_eq!((r.ended, r.reason.as_str(), r.from.as_deref()), (ended, reason, from));
            assert_eq!((r.terminal.as_str(), r.children.len()), ("t1", 2));
            let left = core.lock().messages.get_mut(&1).unwrap().take_any(earlier);
            assert_eq!(left.is_some(), from.is_none(), "taken once, and only by a wait open when it arrived");
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_wait_refused_for_an_unreachable_child_leaves_the_message_for_the_next() {
        let (core, root) = crate::runtime::tests::test_core();
        for parent in [None, Some("t1".to_string())] {
            let new = NewTerminal { argv: vec!["x".into()], parent, ..Default::default() };
            core.lock().reg.create(new, now_ms()).unwrap();
        }
        let reach = |lost: bool| core.lock().reg.terminals.get_mut(&2).unwrap().unreachable = lost;
        let call = Call { core: &core, conn: None, plain: None };
        let all = || dispatch(&call, "terminal.wait", json!({"children": "all", "caller": "t1", "timeout": 0}));
        core.lock().messages.entry(1).or_default().arrive(Some("t3".into()), std::time::Instant::now(), false);
        reach(true);
        assert_eq!(all().await.unwrap_err().kind, "unavailable");
        reach(false);
        let r = all().await.unwrap();
        assert_eq!((&r["reason"], &r["from"]), (&json!("message"), &json!("t3")), "{r}");
        assert_eq!(all().await.unwrap()["reason"], "timeout", "the message answered one wait");
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(start_paused = true)]
    async fn news_right_after_the_caller_gave_up_is_not_seen() {
        let (core, root) = crate::runtime::tests::test_core();
        for parent in [None, Some("t1".to_string())] {
            let new = NewTerminal { argv: vec!["x".into()], parent, ..Default::default() };
            core.lock().reg.create(new, now_ms()).unwrap();
        }
        let cancelled = Arc::new(crate::server::Cancel::default());
        let call = Call { core: &core, conn: None, plain: None };
        let wait = dispatch(&call, "terminal.wait", json!({"children": "any", "caller": "t1"}));
        let mut wait = Box::pin(crate::server::SEND_CANCELLED.scope(cancelled.clone(), wait));
        let mut polled = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(wait.as_mut().poll(&mut polled).is_pending());
        cancelled.set();
        core.news(&mut core.lock(), 2);
        core.changed.notify_waiters();
        let std::task::Poll::Ready(result) = wait.as_mut().poll(&mut polled) else { panic!("still waiting") };
        assert_eq!(result.unwrap_err().kind, "cancelled");
        let (seen, news) = {
            let st = core.lock();
            (st.reg.terminals[&2].seen, st.reg.terminals[&2].news)
        };
        assert!(seen < news, "seen {seen}, news {news}");
        drop(wait);
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}
