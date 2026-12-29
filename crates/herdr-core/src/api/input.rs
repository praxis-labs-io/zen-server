//! Typing into a terminal: send, keys and interrupt.

use super::*;

pub(super) async fn terminal_send(core: Ctx<'_>, p: SendParams) -> Result<SendResult, RpcError> {
    send_with_receipt(core, p, None).await
}

pub(crate) type SendReceipt = Box<dyn FnOnce(bool) + Send>;

pub(crate) async fn send_with_receipt(
    core: Ctx<'_>,
    p: SendParams,
    receipt: Option<SendReceipt>,
) -> Result<SendResult, RpcError> {
    let timeout = wait_timeout(core, p.timeout)?; // checked before anything is typed
    if p.wait && !p.enter {
        return Err(RpcError::invalid_params("wait needs enter: a paste alone starts no turn"));
    }
    if p.set_aside.is_some() && !p.queue {
        return Err(RpcError::invalid_params("set_aside needs queue: only a held send sets a draft aside"));
    }
    if p.set_aside.is_some() && !p.enter {
        return Err(RpcError::invalid_params("set_aside needs enter: the agent puts the draft back after a submit"));
    }
    let id = resolve(core, &p.terminal)?;
    core.check_agent_foreground(id).await;
    if let Some(cid) = p.caller.as_deref().and_then(crate::terminals::parse_id) {
        core.check_agent_foreground(cid).await;
    }
    let only_if = p.only_if.map(|w| word(&w));
    let how = crate::input::Typing {
        force: p.force,
        only_if: only_if.as_deref(),
        enter: p.enter,
        caller: p.caller.as_deref(),
        grant: p.grant.as_ref(),
    };
    let hold = if p.queue { held_for(core, id, &p)? } else { None };
    let (wait, caller) = (p.wait, p.caller.clone());
    let (sent, timeout) = match hold {
        None => {
            let sent = core.send_tagged(id, &p.text, p.caller_name.as_deref(), how).await?;
            if let Some(receipt) = receipt {
                receipt(true);
            }
            if p.enter {
                core.sent_to(p.caller.as_deref(), &crate::terminals::address(id));
            }
            delivered(core, &p, id, &sent);
            (sent, timeout)
        }
        Some(crate::input::Hold { waits_out_block, .. }) => {
            let asked = tokio::time::Instant::now();
            let text = core.tagged(p.caller.as_deref(), p.caller_name.as_deref(), id, &p.text, false);
            let (queued, typed, sent) = queue(core, id, text, p, waits_out_block, receipt);
            if !wait {
                return Ok(queued);
            }
            if tokio::time::timeout(timeout, typed).await.is_err() {
                return Ok(SendResult { wait: Some(core.wait_result(id, false, "timeout", None)), ..queued });
            }
            let sent = sent.await.map_err(|_| RpcError::internal("the held send stopped before it answered"))??;
            (sent, timeout.saturating_sub(asked.elapsed()))
        }
    };
    let wait = if wait && sent.started == Some(false) {
        core.saw(caller.as_deref(), id);
        Some(core.wait_result(id, false, "not_started", None))
    } else if wait {
        let spec = WaitSpec {
            output: None,
            timeout,
            after_turn: Some(sent.turn),
            first_task: false,
            from_start: false,
            any_message: false,
        };
        let answer = watched(core, caller, id, spec).await;
        Some(answer.map_err(|e| {
            RpcError::new(&e.kind, "the text was sent, but the wait after it was cancelled", "wait again, don't resend")
        })?)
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
    if let (Some(key), Some(screen)) = (p.set_aside.as_deref(), st.screens.get(&id)) {
        crate::keys::encode(screen, key)?;
    }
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
        None => {
            let address = crate::remote::as_listed(st, address);
            st.mirrors.values().find_map(|m| m.get(&address)).and_then(|r| r.shown["parent"].as_str()).map(String::from)
        }
    }
}

type Outcome = tokio::sync::oneshot::Receiver<Result<crate::input::Sent, RpcError>>;

/// Answers `queued` now and types the send once its person releases it. The
/// first receiver ends once it is typed or dropped; the outcome goes to the
/// second, or to the core's log once nobody waits on it.
fn queue(
    core: Ctx<'_>,
    id: u32,
    text: String,
    p: SendParams,
    waits_out_block: bool,
    mut receipt: Option<SendReceipt>,
) -> (SendResult, tokio::sync::oneshot::Receiver<()>, Outcome) {
    let (status, turn) = {
        let st = core.lock();
        let t = st.reg.terminals.get(&id);
        (t.and_then(crate::status::current_word).map(String::from), t.map_or(0, |t| t.turn))
    };
    let place = core.core.take_place(id);
    let report = p.enter.then(|| core.core.queue_report(p.caller.as_deref(), &crate::terminals::address(id))).flatten();
    let core = Arc::clone(core.core);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (typed_tx, typed_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let only_if = p.only_if.map(|w| word(&w));
        let how = crate::input::Typing {
            force: p.force,
            only_if: only_if.as_deref(),
            enter: p.enter,
            caller: p.caller.as_deref(),
            grant: p.grant.as_ref(),
        };
        let hold = crate::input::Hold { set_aside: p.set_aside.as_deref(), waits_out_block };
        let sent = core
            .send_held(place, &text, how, hold, || {
                if let Some(report) = report {
                    report.delivered();
                }
                if let Some(receipt) = receipt.take() {
                    receipt(true);
                }
                let _ = typed_tx.send(());
            })
            .await;
        if let Some(receipt) = receipt {
            receipt(false);
        }
        if let Ok(sent) = &sent {
            delivered(&core, &p, id, sent);
            let _ = core.flush_observed().await;
        }
        if let Err(Err(e)) = tx.send(sent) {
            crate::log::line(format_args!("core: {}", e.message));
        }
    });
    (SendResult { status, turn, started: None, wait: None, queued: Some(true) }, typed_rx, rx)
}

fn delivered(core: &Core, p: &SendParams, id: u32, sent: &crate::input::Sent) {
    if p.enter && sent.status.as_deref() == Some("working") {
        let mut st = core.lock();
        let from = p.caller.as_deref().and_then(|c| match crate::terminals::parse_id(c) {
            Some(id) => Some(crate::terminals::address(id)),
            None => c.contains('/').then(|| crate::remote::as_listed(&st, c)),
        });
        let waiter = crate::terminals::address(id);
        let waiting = st.waiting.keys().any(|(caller, _)| *caller == waiter);
        st.messages.entry(id).or_default().arrive(from, std::time::Instant::now(), waiting);
        drop(st);
        core.changed.notify_waiters();
    }
    if let Some(caller) = p.caller.as_ref().filter(|_| p.enter) {
        core.lock().last_send.insert((caller.clone(), id), sent.turn);
    }
}

pub(super) async fn terminal_keys(core: Ctx<'_>, p: KeysParams) -> Result<KeysResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let (status, turn) = core.keys(id, &p.keys, p.force, p.caller.as_deref()).await?;
    core.typed_into(p.caller.as_deref(), id);
    core.flush_observed().await?;
    Ok(KeysResult { status, turn })
}

pub(super) async fn terminal_interrupt(core: Ctx<'_>, p: InterruptParams) -> Result<InterruptResult, RpcError> {
    use crate::input::Interrupted;
    let timeout = seconds(p.timeout)?.unwrap_or(Duration::from_secs(10));
    let id = resolve(core, &p.terminal)?;
    let (outcome, key) = core.interrupt(id, timeout, p.caller.as_deref()).await?;
    let outcome = match outcome {
        Interrupted::Stopped => "stopped",
        Interrupted::Exited => "exited",
        Interrupted::StillWorking => "still_working",
        Interrupted::Unknown => "unknown",
    };
    core.flush_observed().await?;
    Ok(InterruptResult { outcome: outcome.into(), key })
}
