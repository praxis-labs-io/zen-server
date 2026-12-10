use super::*;
use crate::terminals::Awake;

pub(super) async fn awake_on(core: Ctx<'_>, p: AwakeOnParams) -> Result<AwakeStatus, RpcError> {
    let id = resolve(core, &p.terminal)?;
    if p.duration.is_some_and(|d| !(1..=crate::awake::LONGEST_S).contains(&d)) {
        return Err(RpcError::invalid_params(format!("duration is 1 to {} seconds, a week", crate::awake::LONGEST_S)));
    }
    live(&core.lock(), id)?;
    crate::awake::refuse_below_stop(core)?;
    {
        let mut st = core.lock();
        live(&st, id)?;
        let t = st.reg.terminals.get_mut(&id).expect("live");
        let was = t.clone();
        t.awake = Some(Awake { until_ms: p.duration.map(|s| now_ms() + s * 1000) });
        if let Err(why) = crate::platform::hold_awake(true) {
            t.awake = was.awake;
            return Err(RpcError::new("refused", why, ""));
        }
        let awake = serde_json::to_value(&t.awake).unwrap_or_default();
        core.emit_from(&mut st, "awake", id, json!({ "awake": awake }), Some(&was));
        core.save(&st);
    }
    core.awake_due.notify_one();
    core.flush_saved().await?;
    Ok(status(core))
}

pub(super) async fn awake_off(core: Ctx<'_>, p: AwakeOffParams) -> Result<AwakeStatus, RpcError> {
    if p.terminal.is_some() && p.on.is_some() {
        return Err(RpcError::invalid_params("give terminal or on, not both: `machine/t7` names a terminal there"));
    }
    let ids = match &p.terminal {
        Some(terminal) => vec![resolve(core, terminal)?],
        None => core.lock().reg.terminals.values().filter(|t| t.awake.is_some()).map(Terminal::id).collect(),
    };
    let released = core.end_holds(&mut core.lock(), &ids);
    core.flush_saved().await?;
    released.map_err(RpcError::internal)?;
    Ok(status(core))
}

pub(super) async fn awake_status(core: Ctx<'_>, _: AwakeStatusParams) -> Result<AwakeStatus, RpcError> {
    Ok(status(core))
}

fn live(st: &crate::runtime::State, id: u32) -> Result<(), RpcError> {
    match st.reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
        true => Ok(()),
        false => {
            let address = crate::terminals::address(id);
            Err(RpcError::new("finished", format!("{address} has finished"), crate::hints::Hint::Read(&address).say()))
        }
    }
}

fn status(core: &Core) -> AwakeStatus {
    let now = now_ms();
    let st = core.lock();
    let mut holds: Vec<&Terminal> = st.reg.terminals.values().filter(|t| t.is_live() && t.awake.is_some()).collect();
    holds.sort_by_key(|t| t.id());
    AwakeStatus {
        holds: holds
            .into_iter()
            .map(|t| AwakeHold {
                terminal: t.address.clone(),
                name: t.name.clone().or_else(|| Some(t.title.clone()).filter(|title| !title.is_empty())),
                remaining: t
                    .awake
                    .as_ref()
                    .and_then(|a| a.until_ms)
                    .map(|until| until.saturating_sub(now).div_ceil(1000)),
            })
            .collect(),
        battery_stop: crate::awake::stop(core),
    }
}
