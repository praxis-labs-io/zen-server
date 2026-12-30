//! A machine's terminals as this core last saw them, kept from its event stream.

use super::route::localize_in;
use super::{Line, lock};
use crate::machines::Machine;
use crate::runtime::{Core, State};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

/// A terminal on another machine, as that machine sent it and as it shows here.
#[derive(Clone)]
pub struct Mirrored {
    sent: Value,
    pub shown: Value,
}

/// A machine's terminals by their address here.
pub type Mirror = BTreeMap<String, Mirrored>;

/// Only a bare ID: a machine name before it could claim another machine's terminal or this core's.
fn own_address(machine: &str, id: &Value) -> Option<String> {
    let id = id.as_str().filter(|id| crate::terminals::parse_id(id).is_some())?;
    Some(format!("{machine}/{id}"))
}

/// `sent` as shown here, under its address here.
fn mirrored(core: &Core, st: &State, machine: &str, sent: Value) -> Option<(String, Mirrored)> {
    let address = own_address(machine, &sent["address"])?;
    let shown = localize_in(core, st, machine, &[], sent.clone());
    Some((address, Mirrored { sent, shown }))
}

/// A machine's terminals now (after a connect, or after it says we missed
/// some): subscribers here hear what appeared, changed or went.
pub(super) fn mirror_replace(core: &Core, m: &Machine, terminals: Vec<Value>) {
    let mut st = core.lock();
    let Some(name) = st.machines.iter().find(|current| current.id == m.id).map(|m| m.name.clone()) else { return };
    let fresh: Mirror = terminals.into_iter().filter_map(|t| mirrored(core, &st, &name, t)).collect();
    let old = st.mirrors.insert(m.id.clone(), fresh.clone()).unwrap_or_default();
    deliver_changes(core, &mut st, &old, &fresh);
}

/// Tells subscribers what went, then what appeared or shows differently.
fn deliver_changes(core: &Core, st: &mut State, old: &Mirror, new: &Mirror) {
    for (address, Mirrored { shown, .. }) in old.iter().filter(|(a, _)| !new.contains_key(*a)) {
        core.deliver(st, "removed", address, json!({}), shown, Some(shown));
    }
    for (address, Mirrored { shown, .. }) in new {
        let was = old.get(address).map(|was| &was.shown);
        if was != Some(shown) {
            core.deliver(st, "created", address, shown.clone(), shown, was);
        }
    }
}

/// Shows every mirrored record by the names machines go by now, after `id` was renamed.
pub fn rename_mirror(core: &Core, st: &mut State, id: &str) {
    let names: Vec<(String, String)> = st.machines.iter().map(|m| (m.id.clone(), m.name.clone())).collect();
    let mut changes = Vec::new();
    for (machine, name) in names {
        let Some(old) = st.mirrors.remove(&machine) else { continue };
        let new: Mirror = old.values().filter_map(|r| mirrored(core, st, &name, r.sent.clone())).collect();
        st.mirrors.insert(machine.clone(), new.clone());
        changes.push((machine != id, old, new));
    }
    changes.sort_by_key(|(other, ..)| *other);
    for (_, old, new) in &changes {
        deliver_changes(core, st, old, new);
    }
}

/// Event lines from a machine: applied to its mirror, passed on as seen from here.
pub(super) fn mirror_events(core: &Core, m: &Machine, line: &Line, payload: &[u8]) {
    let lines: Vec<Vec<u8>> = {
        let mut mirror = lock(&line.mirror);
        mirror.2.extend_from_slice(payload);
        let whole = mirror.2.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
        let done: Vec<u8> = mirror.2.drain(..whole).collect();
        done.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(<[u8]>::to_vec).collect()
    };
    for l in lines {
        let Ok(msg) = serde_json::from_slice::<Value>(&l) else { continue };
        match msg["method"].as_str() {
            Some("event") => mirror_event(core, m, msg["params"].clone()),
            Some("missed") => {
                mirror_replace(core, m, msg["params"]["terminals"].as_array().cloned().unwrap_or_default());
                core.documents_missed(&mut core.lock());
            }
            _ => {}
        }
    }
}

pub(super) fn mirror_event(core: &Core, m: &Machine, p: Value) {
    let mut st = core.lock();
    let Some(name) = st.machines.iter().find(|current| current.id == m.id).map(|m| m.name.clone()) else { return };
    let kind = p["type"].as_str().unwrap_or_default();
    if kind == "doc" {
        // Only this machine, not docs it in turn watches on a third core.
        if p.get("machine").is_none() {
            let doc = p["data"]["name"].as_str().unwrap_or_default();
            core.doc_event(&mut st, doc, p["data"].clone(), Some(&name));
        }
        return;
    }
    let Some(address) = own_address(&name, &p["terminal"]) else { return };
    if matches!(kind, "created" | "restarted") && p["data"]["address"] != p["terminal"] {
        return;
    }
    let was = st.mirrors.get(&m.id).and_then(|mirror| mirror.get(&address)).cloned();
    let sent = match (kind, &was) {
        ("created" | "restarted", _) => p["data"].clone(),
        (_, None) => return,
        (_, Some(was)) => {
            let mut sent = was.sent.clone();
            apply(&mut sent, kind, &p["data"]);
            sent
        }
    };
    let Some((address, record)) = mirrored(core, &st, &name, sent) else { return };
    let mirror = st.mirrors.entry(m.id.clone()).or_default();
    if kind == "removed" {
        mirror.remove(&address);
    } else {
        mirror.insert(address.clone(), record.clone());
    }
    let was = was.filter(|_| !matches!(kind, "created" | "restarted")).map(|was| was.shown);
    let data = localize_in(core, &st, &name, &[], p["data"].clone());
    core.deliver(&mut st, kind, &address, data, &record.shown, was.as_ref());
}

/// An event's change, applied to a terminal record (see schema/README.md).
fn apply(record: &mut Value, kind: &str, data: &Value) {
    let set = |record: &mut Value, keys: &[&str]| keys.iter().for_each(|k| record[*k] = data[*k].clone());
    match kind {
        "finished" | "lost" => {
            record["state"] = if kind == "lost" { "live" } else { "finished" }.into();
            if kind == "lost" {
                record["pid"] = Value::Null;
            }
            set(record, &["reason", "exit_code", "signal", "finished_ms"]);
            if let Some(by) = data.get("ended_by_user") {
                record["ended_by_user"] = by.clone();
            }
            record.as_object_mut().map(|r| r.remove("foreground"));
        }
        "status" => set(record, &["status", "records", "reported"]),
        "turn" => set(record, &["turn"]),
        "title" => set(record, &["title"]),
        "labels" => set(record, &["labels"]),
        "keep" => set(record, &["keep"]),
        "die_with_parent" => set(record, &["die_with_parent"]),
        "awake" => set(record, &["awake"]),
        "size" => set(record, &["cols", "rows"]),
        "foreground" => record["foreground"] = data.clone(),
        "last_typed" => record["last_typed"] = data.clone(),
        _ => {}
    }
}
