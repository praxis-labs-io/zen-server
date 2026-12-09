//! Typing into a terminal: send, keys and interrupt.

use super::*;

pub(super) async fn terminal_send(core: Ctx<'_>, p: SendParams) -> Result<SendResult, RpcError> {
    let timeout = wait_timeout(core, p.timeout)?; // checked before anything is typed
    if p.wait && !p.enter {
        return Err(RpcError::invalid_params("wait needs enter: a paste alone starts no turn"));
    }
    if p.set_aside.is_some() && !p.queue {
        return Err(RpcError::invalid_params("set_aside needs queue: only a held send sets a draft aside"));
    }
    let id = resolve(core, &p.terminal)?;
    let text = core.tagged(p.caller.as_deref(), id, &p.text, false);
    let only_if = p.only_if.map(|w| word(&w));
    let how = crate::input::Typing {
        force: p.force,
        only_if: only_if.as_deref(),
        enter: p.enter,
        caller: p.caller.as_deref(),
    };
    let hold = if p.queue { held_for(core, id, &p)? } else { None };
    let sent = match hold {
        None => core.send(id, &text, how).await?,
        Some(hold) if p.wait => core.send_held(core.core.take_place(id), &text, how, hold).await?,
        Some(crate::input::Hold { waits_out_block, .. }) => return Ok(queue(core, id, text, p, waits_out_block)),
    };
    delivered(core, &p, id, &sent);
    let wait = if p.wait && sent.started == Some(false) {
        Some(core.wait_result(id, false, "not_started", None))
    } else if p.wait {
        let spec = WaitSpec { output: None, timeout, after_turn: Some(sent.turn), from_start: false };
        Some(watched(core, p.caller.clone(), id, spec).await)
    } else {
        None
    };
    core.flush_observed().await?;
    Ok(SendResult { status: sent.status, turn: sent.turn, started: sent.started, wait, queued: None })
}

/// How a queued send to `id` is held, or None when it can go in now. Refuses a
/// blocked program at once unless the caller may type into it or is its child,
/// whose report waits out the block.
fn held_for<'a>(core: &Core, id: u32, p: &'a SendParams) -> Result<Option<crate::input::Hold<'a>>, RpcError> {
    let holds = core.holds(id);
    let st = core.lock();
    let Some(t) = st.reg.terminals.get(&id) else { return Ok(None) };
    let caller = p.caller.as_deref();
    let child = caller.is_some_and(|c| parent_of(&st, c).as_deref() == Some(t.address.as_str()));
    let refused = crate::input::may_type(t, p.force, caller);
    if refused.is_err() && !child {
        return refused.map(|_| None);
    }
    let hold = crate::input::Hold { set_aside: p.set_aside.as_deref(), waits_out_block: child };
    Ok((holds || refused.is_err()).then_some(hold))
}

/// The parent of the terminal at `address`, here or on another machine.
fn parent_of(st: &crate::runtime::State, address: &str) -> Option<String> {
    match crate::terminals::parse_id(address) {
        Some(id) => st.reg.terminals.get(&id).and_then(|t| t.parent.clone()),
        None => st.mirrors.values().find_map(|m| m.get(address)).and_then(|r| r["parent"].as_str()).map(String::from),
    }
}

/// Answers `queued` now and types the send once its person releases it. A send
/// dropped meanwhile goes to the core's log: its caller already has its answer.
fn queue(core: Ctx<'_>, id: u32, text: String, p: SendParams, waits_out_block: bool) -> SendResult {
    let (status, turn) = {
        let st = core.lock();
        let t = st.reg.terminals.get(&id);
        (t.and_then(|t| t.status.as_ref().map(|s| s.state.clone())), t.map_or(0, |t| t.turn))
    };
    let place = core.core.take_place(id);
    let core = Arc::clone(core.core);
    tokio::spawn(async move {
        let only_if = p.only_if.map(|w| word(&w));
        let how = crate::input::Typing {
            force: p.force,
            only_if: only_if.as_deref(),
            enter: p.enter,
            caller: p.caller.as_deref(),
        };
        let hold = crate::input::Hold { set_aside: p.set_aside.as_deref(), waits_out_block };
        match core.send_held(place, &text, how, hold).await {
            Ok(sent) => {
                delivered(&core, &p, id, &sent);
                let _ = core.flush_observed().await;
            }
            Err(e) => crate::log::line(format_args!("core: {}", e.message)),
        }
    });
    SendResult { status, turn, started: None, wait: None, queued: Some(true) }
}

/// What a send that went in tells the core: a child's report, a message to a
/// working agent, and the turn a bare wait from its caller follows.
fn delivered(core: &Core, p: &SendParams, id: u32, sent: &crate::input::Sent) {
    if p.enter {
        core.sent_to(p.caller.as_deref(), &crate::terminals::address(id));
    }
    if p.enter && sent.status.as_deref() == Some("working") {
        let mut st = core.lock();
        let from = p
            .caller
            .as_deref()
            .and_then(crate::terminals::parse_id)
            .and_then(|c| st.reg.terminals.get(&c))
            .map(|t| t.address.clone());
        let from = from.or_else(|| p.caller.clone().filter(|c| c.contains('/')));
        st.messages.insert(id, from);
        drop(st);
        core.changed.notify_waiters();
    }
    core.saw(p.caller.as_deref(), id);
    if let Some(caller) = p.caller.as_ref().filter(|_| p.enter) {
        core.lock().last_send.insert((caller.clone(), id), sent.turn);
    }
}

pub(super) async fn terminal_keys(core: Ctx<'_>, p: KeysParams) -> Result<KeysResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let (status, turn) = core.keys(id, &p.keys, p.force, p.caller.as_deref()).await?;
    core.saw(p.caller.as_deref(), id);
    core.flush_observed().await?;
    Ok(KeysResult { status, turn })
}

pub(super) async fn terminal_interrupt(core: Ctx<'_>, p: InterruptParams) -> Result<InterruptResult, RpcError> {
    use crate::input::Interrupted;
    let timeout = seconds(p.timeout)?.unwrap_or(Duration::from_secs(10));
    let id = resolve(core, &p.terminal)?;
    let (outcome, key) = core.interrupt(id, timeout).await?;
    let outcome = match outcome {
        Interrupted::Stopped => "stopped",
        Interrupted::Exited => "exited",
        Interrupted::StillWorking => "still_working",
        Interrupted::Unknown => "unknown",
    };
    core.flush_observed().await?;
    Ok(InterruptResult { outcome: outcome.into(), key })
}
