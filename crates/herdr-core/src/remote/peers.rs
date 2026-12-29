//! Cores that dialed in: how this core names them, their calls, and their
//! terminals' parents here.

use super::{Line, conn_key, negotiate_features};
use crate::runtime::{Core, State};
use crate::wire::Conn;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::mpsc;

/// A core that dialed in, as this core remembers it (kept across restarts).
#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
pub struct Peer {
    /// What it calls itself: its terminals are `name/t3` here.
    pub name: String,
    /// What it calls this core: terminals here are `calls_me/t7` there.
    pub calls_me: String,
    /// What it must hear and couldn't yet (notes for its terminals), oldest first.
    #[serde(default)]
    pub outbox: Vec<Value>,
}

fn save_peers(core: &Core, st: &State) {
    let bytes = serde_json::to_vec(&st.peers).expect("peers serialize");
    if let Err(e) = crate::paths::write_atomic(&core.paths.state.join("peers.json"), &bytes) {
        crate::log::line(format_args!("core: cannot save peers: {e}"));
    }
}

/// A core dialed in on `conn`: calls to it go out on the same connection,
/// and whatever waited in its outbox goes now.
pub fn peer_joined(core: &Arc<Core>, conn: &Arc<Conn>, hello: &Value) {
    let (Some(id), Some(name)) = (hello["core"]["id"].as_str(), hello["core"]["name"].as_str()) else { return };
    conn.peer.store(true, std::sync::atomic::Ordering::Relaxed);
    let (frames, mut out) = mpsc::unbounded_channel::<Vec<u8>>();
    let line = Line::new(frames, hello);
    let c = conn.clone();
    tokio::spawn(async move {
        while let Some(frame) = out.recv().await {
            c.with(|o| o.control(frame));
        }
    });
    let mut st = core.lock();
    // Its name must mean it alone here; else it goes by its id.
    let name = crate::addr::clean_name(name);
    let taken = name == core.info.name
        || st.machines.iter().any(|m| m.name == name)
        || st.peers.iter().any(|(other, p)| other != id && p.name == name);
    let peer = st.peers.entry(id.into()).or_default();
    peer.name = if taken { id.into() } else { name };
    peer.calls_me = hello["calls_you"].as_str().unwrap_or(&core.info.name).into();
    for message in std::mem::take(&mut peer.outbox) {
        line.message(&message);
    }
    if let Some((_, old)) = st.peer_lines.insert(id.into(), (conn_key(conn), line)) {
        old.close();
    }
    save_peers(core, &st);
}

/// A call from a peer, with the features its line agreed. Its callers stay
/// `<its id>/t3`: an id outlives the name it goes by here.
pub fn from_peer(core: &Core, conn: Option<&Arc<Conn>>, mut params: Value) -> Value {
    let Some(conn) = conn else { return params };
    let st = core.lock();
    let key = conn_key(conn);
    if let Some((_, line)) = st.peer_lines.values().find(|(k, _)| *k == key) {
        negotiate_features(line, &mut params);
    }
    params
}

/// Whether `conn` is a core that dialed in.
pub fn is_peer(core: &Core, conn: &Arc<Conn>) -> bool {
    let key = conn_key(conn);
    core.lock().peer_lines.values().any(|(k, _)| *k == key)
}

pub fn peer_left(core: &Core, conn: &Arc<Conn>) {
    let key = conn_key(conn);
    core.lock().peer_lines.retain(|_, (k, line)| {
        if *k == key {
            line.close();
        }
        *k != key
    });
}

/// A reply from a peer to one of our calls. False: not a peer's connection.
pub fn reply_in(core: &Core, conn: &Arc<Conn>, reply: Value) -> bool {
    let key = conn_key(conn);
    let line = core.lock().peer_lines.values().find(|(k, _)| *k == key).map(|(_, l)| l.clone());
    line.map(|l| l.take_reply(reply)).is_some()
}

/// Notes for a parent on a peer, from work its `program` started: over its line now, else kept until it is back.
pub fn tell_peer(core: &Core, st: &mut State, parent: &str, program: Option<u64>, notes: &[String]) {
    let Some((prefix, local)) = parent.split_once('/') else { return };
    let Some(id) = st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix).map(|(id, _)| id.clone()) else {
        return;
    };
    let params = json!({"parent": local, "program": program, "text": notes.join("\n")});
    let message = json!({"jsonrpc": "2.0", "method": "notes", "params": params});
    match st.peer_lines.get(&id) {
        Some((_, line)) => line.message(&message),
        None => {
            st.peers.get_mut(&id).expect("found").outbox.push(message);
            save_peers(core, st);
        }
    }
}

/// An address on a core that dialed in, by that core's id (`<its id>/t3`), as
/// parents from there are kept here; `None` for anything else. A machine's
/// name or id wins over a peer's name, as in routing, unless the two are one core.
pub fn peer_address(core: &Core, st: &State, address: &str) -> Option<String> {
    let (prefix, rest) = address.split_once('/')?;
    if prefix == core.info.id || prefix == core.info.name {
        return None;
    }
    if let Some(m) = st.machines.iter().find(|m| m.name == prefix || m.id == prefix) {
        return st.peers.contains_key(&m.id).then(|| format!("{}/{rest}", m.id));
    }
    let (id, _) = st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix)?;
    Some(format!("{id}/{rest}"))
}

/// Parents kept by a peer's name before they were kept by its id: by its id
/// now. The name meant that peer when it was kept, whatever else took it since.
pub fn parents_by_peer_id(st: &mut State) -> bool {
    let moved: Vec<(u32, String)> = st
        .reg
        .terminals
        .values()
        .filter_map(|t| {
            let (prefix, rest) = t.parent.as_deref()?.split_once('/')?;
            if st.peers.contains_key(prefix) {
                return None;
            }
            let (id, _) = st.peers.iter().find(|(_, p)| p.name == prefix)?;
            Some((t.id(), format!("{id}/{rest}")))
        })
        .collect();
    for (id, parent) in &moved {
        st.reg.terminals.get_mut(id).expect("listed").parent = Some(parent.clone());
    }
    !moved.is_empty()
}

/// `address` with a peer's id as the name the peer goes by here (`desk/t3`);
/// anything else as is. Results and events name a peer so: the peer itself
/// reads its id back as its own.
pub fn peer_named(st: &State, address: &str) -> String {
    match address.split_once('/').and_then(|(prefix, rest)| Some((st.peers.get(prefix)?, rest))) {
        Some((peer, rest)) => format!("{}/{rest}", peer.name),
        None => address.into(),
    }
}

/// `address` as `machine ls` names its machine: a terminal on a machine this
/// core added, or on a peer it also added as a machine, goes by that machine's
/// name; on any other peer, by the peer's name.
pub fn as_listed(st: &State, address: &str) -> String {
    match address.split_once('/').and_then(|(prefix, rest)| Some((st.machines.iter().find(|m| m.id == prefix)?, rest)))
    {
        Some((m, rest)) => format!("{}/{rest}", m.name),
        None => peer_named(st, address),
    }
}

/// Whether a terminal here may send to `address`, a terminal elsewhere: any on
/// a machine this core added; on a peer, only a parent of a terminal here.
pub fn answerable(st: &State, address: &str) -> bool {
    let on_machine = address
        .split_once('/')
        .is_some_and(|(prefix, _)| st.machines.iter().any(|m| m.id == prefix || m.name == prefix));
    on_machine || st.reg.terminals.values().any(|t| t.parent.as_deref() == Some(address))
}

/// How terminals here are called on the peer `parent` lives on (`rohan`).
pub fn called_there(st: &State, parent: &str) -> Option<String> {
    let prefix = parent.split_once('/')?.0;
    st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix).map(|(_, p)| p.calls_me.clone())
}
