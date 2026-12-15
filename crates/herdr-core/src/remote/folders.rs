use super::*;
use crate::serve::FolderOwner;
use tokio::time::Instant;

pub(crate) const FEATURE: &str = "remote_folder_leases";
pub(crate) const SERVE_OWNED: &str = "$/folder.serve_owned";
pub(super) const OWNER_ALIVE: &str = "$/folder.owner_alive";
const OWNER_CHECK_EVERY: Duration = Duration::from_secs(2);
const OWNER_CHECK_TIMEOUT: Duration = Duration::from_secs(1);
const OWNER_GRACE: Duration = Duration::from_secs(15);

#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct RemoteOwner {
    peer: String,
    token: String,
}

pub(crate) async fn forward_serve(
    core: &Core,
    conn: &Arc<Conn>,
    machine: &Machine,
    params: Value,
) -> Result<Value, RpcError> {
    let line = line(core, machine).await?;
    if !line.features.iter().any(|feature| feature == FEATURE) {
        return forward_once(core, machine, "folder.serve", params, None).await;
    }
    let token = {
        let mut st = core.lock();
        if conn.gone.load(Ordering::SeqCst) {
            return Err(RpcError::new("unavailable", "the serving connection closed", ""));
        }
        st.remote_folder_tokens
            .entry((conn_key(conn), machine.id.clone()))
            .or_insert_with(crate::platform::random_hex)
            .clone()
    };
    let deadline = deadline_for(core, "folder.serve", &params);
    line.call(&machine.name, SERVE_OWNED, json!({"folder": params["folder"], "owner": token}), deadline).await
}

pub(crate) async fn serve_owned(core: &Arc<Core>, conn: Option<&Arc<Conn>>, params: Value) -> Result<Value, RpcError> {
    let peer = conn.and_then(|conn| {
        core.lock().peer_lines.iter().find(|(_, (key, _))| *key == conn_key(conn)).map(|(id, _)| id.clone())
    });
    let peer = peer.ok_or_else(|| RpcError::new("denied", "only a connected peer can own a remote folder", ""))?;
    let folder = params["folder"].as_str().ok_or_else(|| RpcError::invalid_params("folder must be a string"))?;
    let token = params["owner"].as_str().ok_or_else(|| RpcError::invalid_params("owner must be a string"))?;
    let owner = RemoteOwner { peer, token: token.into() };
    let url = core.sites.serve(folder, FolderOwner::Remote(core, owner)).await?;
    Ok(json!({"url": url}))
}

pub(super) fn answer_owner_probe(core: &Core, machine: &Machine, line: &Arc<Line>, message: &Value) {
    let Some(id) = message.get("id") else { return };
    let st = core.lock();
    if !matches!(st.lines.get(&machine.id), Some(LineState::Connected(current)) if Arc::ptr_eq(current, line)) {
        return;
    }
    let token = message["params"]["owner"].as_str();
    let alive = st
        .remote_folder_tokens
        .iter()
        .any(|((_, target), value)| target == &machine.id && Some(value.as_str()) == token);
    line.message(&crate::rpc::response(id.clone(), Ok(json!(alive))));
}

impl RemoteOwner {
    pub(crate) async fn watch(self, core: Arc<Core>) {
        let mut deadline = Instant::now() + OWNER_GRACE;
        loop {
            tokio::time::sleep_until((Instant::now() + OWNER_CHECK_EVERY).min(deadline)).await;
            if !core.sites.checks_remote_owner(&self).await {
                return;
            }
            let line = core.lock().peer_lines.get(&self.peer).map(|(_, line)| line.clone());
            if let Some(line) = line {
                let reply = line.call(&self.peer, OWNER_ALIVE, json!({"owner": self.token}), OWNER_CHECK_TIMEOUT).await;
                match reply.as_ref().ok().and_then(Value::as_bool) {
                    Some(true) => deadline = Instant::now() + OWNER_GRACE,
                    Some(false) => break,
                    None => {}
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        core.sites.release_remote_owner(self).await;
    }
}
