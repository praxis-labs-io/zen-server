//! A parent here that finished ends its children on other machines, and a
//! peer's finished parent ends its children here.

use super::{Line, LineState, To, conn_key, forward_to, peer_named};
use crate::rpc::RpcError;
use crate::runtime::{Core, State};
use crate::wire::Conn;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// A parent here finished: machines it started work on end its children that
/// asked to die with it. The notice is kept on disk until each machine answers
/// it; [`send_orphan_notices`] sends it.
pub fn orphaned_afar(core: &Core, st: &mut State, parent: u32) {
    let afar = st.reg.terminals.get(&parent).map(|t| t.afar.clone()).unwrap_or_default();
    let afar: Vec<String> = afar.into_iter().filter(|id| st.machines.iter().any(|m| m.id == *id)).collect();
    if afar.is_empty() {
        return;
    }
    let notice = json!({"parent": format!("{}/{}", core.info.id, crate::terminals::address(parent))});
    for id in afar {
        st.orphan_notices.entry(id).or_default().push(notice.clone());
    }
    save_orphan_notices(core, st);
}

/// Sends the kept parent-finished notices to every connected machine.
pub fn send_orphan_notices(core: &Arc<Core>) {
    let st = core.lock();
    for id in st.orphan_notices.keys() {
        if let Some(LineState::Connected(line)) = st.lines.get(id) {
            tokio::spawn(deliver_orphan_notices(core.clone(), id.clone(), line.clone()));
        }
    }
}

/// Each notice is forgotten once the machine says its children ended; any
/// other answer keeps it for the next connection or the next parent to finish.
pub(super) async fn deliver_orphan_notices(core: Arc<Core>, id: String, line: Arc<Line>) {
    let (name, notices) = {
        let st = core.lock();
        let name = st.machines.iter().find(|m| m.id == id).map_or_else(|| id.clone(), |m| m.name.clone());
        (name, st.orphan_notices.get(&id).cloned().unwrap_or_default())
    };
    for notice in notices {
        if let Err(e) = line.call(&name, "$/orphaned", notice.clone(), Duration::from_secs(30)).await {
            crate::log::line(format_args!("core: {name} kept a finished parent's children: {}", e.message));
            continue;
        }
        let mut st = core.lock();
        if let Some(kept) = st.orphan_notices.get_mut(&id) {
            kept.retain(|n| *n != notice);
            if kept.is_empty() {
                st.orphan_notices.remove(&id);
            }
        }
        save_orphan_notices(&core, &st);
    }
}

fn save_orphan_notices(core: &Core, st: &State) {
    let bytes = serde_json::to_vec(&st.orphan_notices).expect("notices serialize");
    if let Err(e) = crate::paths::write_atomic(&core.paths.state.join("orphan_notices.json"), &bytes) {
        crate::log::line(format_args!("core: cannot save the parent-finished notices: {e}"));
    }
}

/// From a peer: its terminal `parent` finished. Children here that asked to
/// die with it end; the answer is an error while any is still running.
pub async fn orphaned(core: &Arc<Core>, conn: Option<&Arc<Conn>>, params: &Value) -> Result<Value, RpcError> {
    let kids = orphans_of(&mut core.lock(), conn, &params["parent"])
        .ok_or_else(|| RpcError::new("denied", "only a core that dialed in says its own terminals finished", ""))?;
    core.kill(&kids).await;
    let st = core.lock();
    match kids.iter().filter_map(|id| st.reg.terminals.get(id)).find(|t| t.is_live()) {
        Some(t) => Err(RpcError::new(
            "unavailable",
            format!("{} is still running", crate::terminals::address(t.id())),
            "send it again",
        )),
        None => Ok(json!({})),
    }
}

fn orphans_of(st: &mut State, conn: Option<&Arc<Conn>>, parent: &Value) -> Option<Vec<u32>> {
    let key = conn_key(conn?);
    let (id, _) = st.peer_lines.iter().find(|(_, (k, _))| *k == key)?;
    let parent = parent.as_str()?;
    parent.strip_prefix(id.as_str())?.strip_prefix('/')?;
    Some(st.end_with_parent(parent))
}

/// Refuses unless `parent`, on a peer, runs. Always asked as a peer, even when this core added that machine too: a peer
/// answers only for the parents whose end it reports here.
pub async fn parent_afar_runs(core: &Core, parent: &str, child: &str) -> Result<(), RpcError> {
    let (peer, shown) = {
        let st = core.lock();
        let peer = parent.split_once('/').and_then(|(id, local)| Some((id, st.peers.get(id)?.name.clone(), local)));
        (peer, peer_named(&st, parent))
    };
    let refused = |why: String| RpcError::new("unavailable", why, "");
    let Some((id, name, local)) = peer else {
        return Err(refused(format!("cannot ask whether {shown}, the parent of {child}, is running")));
    };
    let to = To::Peer { id: id.into(), name };
    match forward_to(core, &to, "terminal.get", json!({"terminal": local}), None).await {
        Ok(t) if t["state"] == "live" => Ok(()),
        Ok(_) => Err(refused(format!("{shown}, the parent of {child}, has ended"))),
        // It answers for no parent it removed, or that started nothing here.
        Err(e) if matches!(e.kind.as_ref(), "denied" | "not_found") => {
            Err(refused(format!("{shown}, the parent of {child}, has ended or did not start it")))
        }
        Err(e) => Err(refused(format!("cannot ask whether {shown}, the parent of {child}, is running: {}", e.message))),
    }
}

/// A removed machine is owed nothing.
pub fn forget_orphan_notices(core: &Core, st: &mut State, id: &str) {
    if st.orphan_notices.remove(id).is_some() {
        save_orphan_notices(core, st);
    }
}
