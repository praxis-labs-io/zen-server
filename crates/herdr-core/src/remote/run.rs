// Modified by Praxis Labs.
//! Forward a call after granting a remote run access to its local parent.

use super::*;

#[cfg(test)]
mod tests;

/// A new grant is shared by concurrent runs until each launch has an outcome.
/// Cancellation or a lost reply may hide a started child, so retain by default.
struct RunGrant<'a> {
    core: &'a Core,
    key: (u32, String),
    program: u64,
    keep: bool,
}

impl<'a> RunGrant<'a> {
    fn start(core: &'a Core, m: &Machine, method: &str, params: &Value) -> Option<Self> {
        // An explicit parent is resolved on the destination, not on this core.
        if method != "terminal.run" || params["no_parent"] == true || !params["parent"].is_null() {
            return None;
        }
        let caller = crate::addr::local(params["caller"].as_str()?, &core.info.id, &core.info.name).ok()?;
        let parent = crate::terminals::parse_id(caller)?;
        let program = params["caller_program"].as_u64()?;
        let key = (parent, m.id.clone());
        let mut st = core.lock();
        let last = st.reg.terminals.get(&parent)?.last_program_on(&m.id);
        if last >= Some(program) && !st.afar_runs.contains_key(&key) {
            return None; // A previous launch already made this grant permanent.
        }
        st.afar_runs.entry(key.clone()).or_insert((0, last)).0 += 1;
        let t = st.reg.terminals.get_mut(&parent)?;
        t.afar.insert(m.id.clone());
        t.afar_programs.insert(m.id.clone(), last.max(Some(program)).unwrap_or(program));
        core.save(&st);
        Some(Self { core, key, program, keep: true })
    }

    fn answered(mut self, result: &Result<Value, RpcError>) {
        if let Err(e) = result {
            self.keep = !not_started(e);
        }
    }
}

impl Drop for RunGrant<'_> {
    fn drop(&mut self) {
        let mut st = self.core.lock();
        let Some((pending, last)) = st.afar_runs.get_mut(&self.key) else { return };
        if self.keep {
            *last = (*last).max(Some(self.program));
        }
        *pending -= 1;
        if *pending != 0 {
            return;
        }
        let last = *last;
        st.afar_runs.remove(&self.key);
        let (parent, machine) = &self.key;
        let Some(t) = st.reg.terminals.get_mut(parent).filter(|t| t.last_program_on(machine) != last) else { return };
        match last {
            Some(program) => drop(t.afar_programs.insert(machine.clone(), program)),
            None => {
                t.afar.remove(machine);
                t.afar_programs.remove(machine);
            }
        }
        self.core.save(&st);
    }
}

/// Only errors that prove no child started permit revoking a new grant.
/// In particular, spawn timeouts and persistence errors can follow a real spawn.
fn not_started(e: &RpcError) -> bool {
    match e.kind.as_str() {
        "invalid_params" | "invalid_template" | "config" | "name_taken" | "not_found" | "machine_unknown"
        | "unknown_method" => true,
        "spawn_failed" => e.message != "the holder did not answer",
        "unavailable" => {
            e.message == "the core is stopping"
                || e.message.starts_with("no holder:")
                || e.message == "this core has used every terminal id"
        }
        _ => false,
    }
}

/// The features a call needs from the core there, where an older core would
/// do something else with it (ignore `output`, `enter` or `queue`, or read no
/// program as nothing to run), each with what it couldn't do.
fn needs_features(method: &str, params: &Value) -> Vec<(&'static str, &'static str)> {
    let own_shell = params["argv"].as_array().is_none_or(Vec::is_empty) || params.get("line").is_some();
    let run = method == "terminal.run";
    [
        (run && own_shell, ("shell", "pick its own shell")),
        (run && !params["output"].is_null(), ("run_output", "wait on a run's output")),
        (method == "terminal.send" && params["enter"] == false, ("paste", "paste without pressing Enter")),
        (method == "terminal.send" && params["queue"] == true, ("queue", "queue a send for a person")),
    ]
    .into_iter()
    .filter_map(|(needed, feature)| needed.then_some(feature))
    .collect()
}

pub(super) async fn forward_once(
    core: &Core,
    m: &Machine,
    method: &str,
    mut params: Value,
    report: Option<QueuedReport>,
) -> Result<Value, RpcError> {
    if method == "terminal.run" {
        // An older core ends a child with its parent only when asked to.
        params["die_with_parent"] = json!(params["outlive_parent"] != true);
    }
    let deadline = if method == "terminal.send" { Duration::MAX } else { deadline_for(core, method, &params) };
    let line = line(core, m).await?;
    if let Some((_, cannot)) =
        needs_features(method, &params).into_iter().find(|(feature, _)| !line.features.iter().any(|f| f == feature))
    {
        return Err(RpcError::new(
            "needs_update",
            format!("{}'s hc is older and can't {cannot}", m.name),
            crate::hints::Hint::Update(&m.name).say(),
        ));
    }
    let grant = RunGrant::start(core, m, method, &params);
    let result = line.call_with_report(&m.name, method, params, deadline, report).await;
    if let Some(grant) = grant {
        grant.answered(&result);
    }
    let reply = result.map_err(|e| match e.kind.as_str() {
        "unknown_method" => RpcError::new(
            "needs_update",
            format!("{}'s hc is older and has no {method}", m.name),
            crate::hints::Hint::Update(&m.name).say(),
        ),
        _ => e,
    })?;
    // Document contents are opaque: address-shaped keys belong to the client.
    Ok(if method.starts_with("doc.") { reply } else { localize(core, &m.name, &[], reply) })
}
