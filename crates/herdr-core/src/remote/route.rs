// Where a call addressed elsewhere goes, and how addresses read on each side.

use super::*;

/// Methods whose `terminal` names the terminal they act on.
const ON_A_TERMINAL: &[&str] = &[
    "terminal.attach",
    "terminal.get",
    "terminal.kill",
    "terminal.user_quit",
    "terminal.rm",
    "terminal.label",
    "terminal.keep",
    "terminal.outlive_parent",
    "terminal.end_with_parent",
    "terminal.read",
    "terminal.send",
    "terminal.keys",
    "terminal.interrupt",
    "terminal.wait",
    "terminal.put",
    "awake.on",
    "awake.off",
];

/// Where a call goes when it isn't here.
pub enum To {
    /// A machine this core added.
    Machine(Box<Machine>),
    /// A core that dialed in: only to the parents of its terminals here.
    Peer { id: String, name: String },
}

/// What an address prefix names: this core (`None`), a machine, or a peer.
fn named(core: &Core, st: &State, prefix: &str) -> Result<Option<To>, RpcError> {
    if prefix == core.info.id || prefix == core.info.name {
        return Ok(None);
    }
    if let Some(m) = st.machines.iter().find(|m| m.name == prefix || m.id == prefix) {
        return Ok(Some(To::Machine(Box::new(m.clone()))));
    }
    match st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix) {
        Some((id, p)) => Ok(Some(To::Peer { id: id.clone(), name: p.name.clone() })),
        None => Err(crate::machines::unknown(&st.machines, prefix)),
    }
}

/// Where a call goes: here (`None`), or elsewhere with the params to send,
/// addresses as they are seen there.
pub fn route(core: &Core, method: &str, params: &Value) -> Result<Option<(To, Value)>, RpcError> {
    if method == "awake.off" && !params["terminal"].is_null() && !params["on"].is_null() {
        return Err(RpcError::invalid_params("give terminal or on, not both: `machine/t7` names a terminal there"));
    }
    let st = core.lock();
    let mut params = params.clone();
    let to = if matches!(
        method,
        "terminal.run"
            | "machine.exec"
            | "file.read"
            | "file.write"
            | "file.edit"
            | "doc.get"
            | "doc.set"
            | "awake.status"
            | "folder.serve"
            | "folder.stop"
            | "folder.watch"
            | "app.call"
    ) || (method == "awake.off" && params["terminal"].is_null())
    {
        let Some(on) = params["on"].as_str().map(String::from) else { return Ok(None) };
        params.as_object_mut().map(|p| p.remove("on"));
        match named(core, &st, &on)? {
            // A terminal a Mac started here shows in that Mac's app, which takes its calls back.
            Some(To::Peer { name, .. }) if method != "app.call" => {
                return Err(crate::machines::unknown(&st.machines, &name));
            }
            to => to,
        }
    } else if ON_A_TERMINAL.contains(&method) && params["children"].is_null() {
        let Some((prefix, local)) =
            params["terminal"].as_str().and_then(|t| t.split_once('/')).map(|(a, b)| (a.to_string(), b.to_string()))
        else {
            return Ok(None);
        };
        let to = named(core, &st, &prefix)?;
        if let Some(To::Peer { name, .. }) = &to
            && !CALLS_BACK.contains(&method)
        {
            return Err(RpcError::new("denied", format!("{name} only takes send, read, get and wait from here"), ""));
        }
        params["terminal"] = local.into();
        to
    } else {
        None
    };
    let Some(to) = to else { return Ok(None) };
    if method == "terminal.send" {
        params.as_object_mut().expect("terminal send params").remove("delivery_id");
    }
    let caller = params["caller"].as_str().and_then(crate::terminals::parse_id);
    if let Some(t) = caller.and_then(|id| st.reg.terminals.get(&id)) {
        // A caller's name goes with it: the other side has no record of it.
        if matches!(method, "terminal.send" | "terminal.run")
            && let Some(name) = t.name.as_ref().or(t.template.as_ref())
        {
            params["caller_name"] = name.clone().into();
        }
        match (&to, &t.origin) {
            (To::Machine(_), _) if method == "terminal.run" => params["caller_program"] = t.program.into(),
            (To::Peer { id, .. }, Some(Origin { parent, program })) if method != "app.call" => {
                if let Some(parent) = parent.strip_prefix(id.as_str()).and_then(|p| p.strip_prefix('/')) {
                    params["parent"] = parent.into();
                    params["program"] = (*program).into();
                }
            }
            _ => {}
        }
    }
    // Our callers travel by our id, which the machine keeps them by;
    // a peer names callers from here itself.
    if let (To::Machine(_), Some(caller)) = (&to, params["caller"].as_str()) {
        params["caller"] = format!("{}/{caller}", core.info.id).into();
    }
    Ok(Some((to, params)))
}

/// Addresses from the core called `name`: its `t7` is `name/t7` here; ours
/// (by our id, our name, or an `alias` it calls us) are bare again.
pub fn localize(core: &Core, name: &str, aliases: &[&str], v: Value) -> Value {
    localize_in(core, &core.lock(), name, aliases, v)
}

fn map_addresses(v: &mut Value, map: &dyn Fn(&str) -> String) {
    match v {
        Value::Object(o) => {
            for (k, v) in o.iter_mut() {
                match v {
                    Value::String(s) if ["address", "parent", "terminal", "from", "removed"].contains(&k.as_str()) => {
                        *s = map(s)
                    }
                    _ => map_addresses(v, map),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|v| map_addresses(v, map)),
        _ => {}
    }
}

pub(super) fn localize_in(core: &Core, st: &State, name: &str, aliases: &[&str], mut v: Value) -> Value {
    let map = |s: &str| match s.split_once('/') {
        None => format!("{name}/{s}"),
        Some((prefix, rest)) if prefix == core.info.id || prefix == core.info.name || aliases.contains(&prefix) => {
            rest.to_string()
        }
        Some((prefix, rest)) => match st.machines.iter().find(|m| m.id == prefix) {
            Some(m) => format!("{}/{rest}", m.name),
            None => s.to_string(),
        },
    };
    map_addresses(&mut v, &map);
    v
}
