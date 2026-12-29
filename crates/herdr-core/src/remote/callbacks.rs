// Modified by Praxis Labs.
//! What a machine this core dialed may ask of the terminals here that started work on it, and tell them.

use super::*;
use crate::terminals::Terminal;
use std::path::Path;

#[cfg(test)]
mod tests;

/// Lets work on a machine call back to the terminal that started it, for as long as that program's agent runs.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Grant {
    /// Its core id.
    pub machine: String,
    pub program: u64,
}

/// The program on another machine that some work here is for.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Origin {
    /// Its terminal, by its core's id (`<id>/t3`).
    pub parent: String,
    pub program: u64,
}

impl Terminal {
    /// The latest of its programs to start work on `machine`, if any did.
    pub(super) fn last_program_on(&self, machine: &str) -> Option<u64> {
        self.afar.contains(machine).then(|| self.afar_programs.get(machine).copied().unwrap_or(0))
    }

    /// Fails with `denied` unless `grant` still holds, or `unavailable` while a resume decides whether it does.
    pub(crate) fn check_grant(&self, state: &Path, now: u64, grant: &Grant) -> Result<(), RpcError> {
        let denied =
            || RpcError::new("denied", format!("the program {} runs now did not start this work", self.address), "");
        if self.last_program_on(&grant.machine).is_none_or(|last| grant.program > last) {
            return Err(denied());
        }
        self.check_agent(state, now, grant.program).map_err(|e| if e.kind == "dropped" { denied() } else { e })
    }
}

/// What a machine may ask of terminals here that are parents of its own.
pub(super) const CALLS_BACK: &[&str] = &["terminal.send", "terminal.get", "terminal.read", "terminal.wait"];

/// A call or a note from a machine we dialed. It reaches only terminals here
/// that started work there: adding a machine gives it no say over the rest.
/// Its callers stay `<its id>/t3`: an id outlives the name it goes by here.
pub(super) async fn from_machine(core: Arc<Core>, m: Machine, line: Arc<Line>, message: Value) {
    let method = message["method"].as_str().unwrap_or_default();
    if method == folders::OWNER_ALIVE {
        folders::answer_owner_probe(&core, &m, &line, &message);
        return;
    }
    let params = message["params"].clone();
    if method == "app.call" {
        let result = app_call_from(&core, &m, params).await;
        if let Some(id) = message.get("id") {
            line.message(&crate::rpc::app_response(id.clone(), result));
        }
        return;
    }
    let called = called(&core, &m, if method == "notes" { "parent" } else { "terminal" }, &params);
    if method == "notes" {
        if let (Some((id, grant)), Some(text)) = (called, params["text"].as_str()) {
            core.lock().afar_notes.entry(id).or_default().push((grant, text.into()));
            let _ = core.jobs.send(crate::notes::Job::Notes(id));
        }
        return;
    }
    let result = match called.filter(|_| CALLS_BACK.contains(&method)) {
        None => Err(RpcError::new(
            "denied",
            format!("{} may only reach the terminals here that started its own", m.name),
            "",
        )),
        Some((id, grant)) => call_back(&core, &m, &line, method, id, grant, params).await,
    };
    if let Some(id) = message.get("id") {
        line.message(&crate::rpc::response(id.clone(), result));
    }
}

/// An older core, or a caller outside the work started there, names no program: the last to start any there stands in.
fn called(core: &Core, m: &Machine, key: &str, params: &Value) -> Option<(u32, Grant)> {
    let st = core.lock();
    let named = |v: &Value| {
        let local = crate::addr::local(v.as_str()?, &core.info.id, &core.info.name).ok()?;
        st.reg.resolve(local).ok()
    };
    let id = named(&params[key])?;
    let last = st.reg.terminals.get(&id)?.last_program_on(&m.id)?;
    let said = params["program"].as_u64().filter(|_| named(&params["parent"]) == Some(id));
    Some((id, Grant { machine: m.id.clone(), program: said.unwrap_or(last) }))
}

async fn call_back(
    core: &Arc<Core>,
    m: &Machine,
    line: &Arc<Line>,
    method: &str,
    id: u32,
    grant: Grant,
    mut params: Value,
) -> Result<Value, RpcError> {
    let address = crate::terminals::address(id);
    {
        let st = core.lock();
        let t = &st.reg.terminals[&st.reg.resolve(&address)?];
        if let Err(e) = t.check_grant(&core.paths.state, now_ms(), &grant) {
            let core_asks_if_it_runs = method == "terminal.get" && params["caller"].is_null();
            return if core_asks_if_it_runs { Ok(json!({"address": address, "state": t.state})) } else { Err(e) };
        }
    }
    params["terminal"] = address.into();
    if let Some(caller) = params["caller"].as_str() {
        params["caller"] = format!("{}/{caller}", m.id).into();
    }
    let call = crate::api::Call { core, conn: None, plain: None };
    if method != "terminal.send" {
        return crate::api::dispatch(&call, method, params).await;
    }
    params["grant"] = json!(grant);
    match params["delivery_id"].as_u64() {
        Some(id) => {
            let line = line.clone();
            send_with_receipt(&call, params, move |reply| line.message(&reply), id).await
        }
        None => crate::api::dispatch(&call, method, params).await,
    }
}

pub(crate) async fn send_with_receipt(
    call: &crate::api::Call<'_>,
    params: Value,
    reply: impl FnOnce(Value) + Send + 'static,
    id: u64,
) -> Result<Value, RpcError> {
    let params = crate::rpc::parse_params(params)?;
    let sent = crate::api::send_with_receipt(
        call,
        params,
        Some(Box::new(move |delivered| reply(crate::rpc::response(id.into(), Ok(delivered.into()))))),
    )
    .await?;
    Ok(json!(sent))
}

/// A machine's terminal calls the app here, which decides what that terminal may reach.
async fn app_call_from(core: &Arc<Core>, m: &Machine, mut params: Value) -> Result<Value, RpcError> {
    let Some(caller) = params["caller"].as_str().filter(|c| !c.contains('/')) else {
        return Err(RpcError::new(
            "denied",
            format!("{} may call the app here only from one of its terminals", m.name),
            "",
        ));
    };
    let name = core
        .lock()
        .machines
        .iter()
        .find(|current| current.id == m.id)
        .map(|current| current.name.clone())
        .ok_or_else(|| RpcError::new("denied", "the calling machine is no longer registered here", ""))?;
    params["caller"] = format!("{name}/{caller}").into();
    params.as_object_mut().map(|p| p.remove("on"));
    let call = crate::api::Call { core, conn: None, plain: None };
    crate::api::dispatch(&call, "app.call", params).await
}
