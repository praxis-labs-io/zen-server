//! A machine's terminals as this core last saw them, kept from its event stream.

use super::route::{localize_in, map_addresses};
use super::{Line, lock};
use crate::machines::Machine;
use crate::runtime::{Core, State};
use serde_json::{Value, json};

#[cfg(test)]
mod tests;

/// Only a bare ID: a machine name before it could claim another machine's terminal or this core's.
fn own_address(machine: &str, id: &Value) -> Option<String> {
    let id = id.as_str().filter(|id| crate::terminals::parse_id(id).is_some())?;
    Some(format!("{machine}/{id}"))
}

/// A machine's terminals now (after a connect, or after it says we missed
/// some): subscribers here hear what appeared, changed or went.
pub(super) fn mirror_replace(core: &Core, m: &Machine, terminals: Vec<Value>) {
    let mut st = core.lock();
    let Some(name) = st.machines.iter().find(|current| current.id == m.id).map(|m| m.name.clone()) else { return };
    let fresh: std::collections::BTreeMap<String, Value> = terminals
        .into_iter()
        .filter_map(|t| Some((own_address(&name, &t["address"])?, localize_in(core, &st, &name, &[], t))))
        .collect();
    let old = st.mirrors.remove(&m.id).unwrap_or_default();
    for (address, record) in old.iter().filter(|(a, _)| !fresh.contains_key(*a)) {
        core.deliver(&mut st, "removed", address, json!({}), record, Some(record));
    }
    for (address, record) in fresh.iter().filter(|(a, r)| old.get(*a) != Some(*r)) {
        core.deliver(&mut st, "created", address, record.clone(), record, None);
    }
    st.mirrors.insert(m.id.clone(), fresh);
}

/// Moves machine `id`'s terminals to its new name, also where another machine's name one as parent.
pub fn rename_mirror(core: &Core, st: &mut State, id: &str, old: &str, new: &str) {
    let rename = |record: &Value| {
        let mut record = record.clone();
        map_addresses(&mut record, &|s| match s.split_once('/') {
            Some((prefix, rest)) if prefix == old => format!("{new}/{rest}"),
            _ => s.to_owned(),
        });
        record
    };
    let records = st.mirrors.remove(id).unwrap_or_default();
    let mut created: Vec<Value> = records.values().map(rename).collect();
    let by_address = |record: &Value| (record["address"].as_str().unwrap_or_default().to_owned(), record.clone());
    let renamed = created.iter().map(by_address).collect();
    for record in st.mirrors.values_mut().flat_map(|mirror| mirror.values_mut()) {
        let now = rename(record);
        if *record != now {
            *record = now.clone();
            created.push(now);
        }
    }
    st.mirrors.insert(id.to_owned(), renamed);
    for (address, record) in records {
        core.deliver(st, "removed", &address, json!({}), &record, Some(&record));
    }
    for record in created {
        let address = record["address"].as_str().unwrap_or_default();
        core.deliver(st, "created", address, record.clone(), &record, None);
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
    let data = localize_in(core, &st, &name, &[], p["data"].clone());
    let mirror = st.mirrors.entry(m.id.clone()).or_default();
    let (record, was) = match kind {
        "created" | "restarted" => {
            mirror.insert(address.clone(), data.clone());
            (data.clone(), None)
        }
        "removed" => match mirror.remove(&address) {
            Some(record) => (record.clone(), Some(record)),
            None => return,
        },
        _ => {
            let Some(record) = mirror.get_mut(&address) else { return };
            let was = record.clone();
            apply(record, kind, &data);
            (record.clone(), Some(was))
        }
    };
    core.deliver(&mut st, kind, &address, data, &record, was.as_ref());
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
        _ => {}
    }
}
