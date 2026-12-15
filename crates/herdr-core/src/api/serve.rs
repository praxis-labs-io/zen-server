use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
pub struct FolderParams {
    /// An absolute folder, on this core's machine or the one `on` names.
    pub folder: String,
    /// Another machine; omitted for this core.
    pub on: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct ServeResult {
    /// Where the folder's files load: `http://127.0.0.1:<port>/<token>/`, reachable only on that machine.
    pub url: String,
}

#[derive(Serialize, JsonSchema)]
pub struct StopServingResult {
    /// False when the folder was not served.
    pub stopped: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct WatchParams {
    /// An absolute folder that is served, on this core's machine or the one `on` names.
    pub folder: String,
    /// Another machine; omitted for this core.
    pub on: Option<String>,
    /// The stamp of an earlier answer. Omitted, the call answers at once with the current stamp.
    pub since: Option<String>,
    /// Seconds to wait for a change, 300 at most. Default 30.
    pub timeout: Option<f64>,
}

#[derive(Serialize, JsonSchema)]
pub struct WatchResult {
    /// What the files pages have requested from the folder are now: pass it as `since` to wait for the next change.
    pub stamp: String,
    /// True when a file a page requested from the folder changed, was deleted or appeared since `since`; false at the
    /// timeout, or without `since`. Files no page has requested are not watched.
    pub changed: bool,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct FolderForwardPortsParams {
    pub ports: BTreeMap<u16, u16>,
}

/// How long a watch waits when it names no timeout.
pub const WATCH_TIMEOUT: f64 = 30.0;

pub(super) async fn folder_serve(core: Ctx<'_>, p: FolderParams) -> Result<ServeResult, RpcError> {
    use crate::serve::FolderOwner;
    let owner = core
        .conn
        .filter(|conn| !conn.peer.load(std::sync::atomic::Ordering::Relaxed))
        .map_or(FolderOwner::Persistent, FolderOwner::Local);
    Ok(ServeResult { url: core.sites.serve(&p.folder, owner).await? })
}

pub(super) async fn folder_stop(core: Ctx<'_>, p: FolderParams) -> Result<StopServingResult, RpcError> {
    Ok(StopServingResult { stopped: core.sites.stop(&p.folder).await? })
}

pub(super) async fn folder_watch(core: Ctx<'_>, p: WatchParams) -> Result<WatchResult, RpcError> {
    let timeout = std::time::Duration::from_secs_f64(p.timeout.unwrap_or(WATCH_TIMEOUT).clamp(0.0, 300.0));
    let (stamp, changed) = core.sites.watch(&p.folder, p.since.as_deref(), timeout).await?;
    Ok(WatchResult { stamp, changed })
}

pub(super) async fn folder_forward_ports(core: Ctx<'_>, p: FolderForwardPortsParams) -> Result<Empty, RpcError> {
    let conn = core
        .conn
        .filter(|conn| crate::remote::is_peer(core, conn))
        .ok_or_else(|| RpcError::new("denied", "only a connected peer can register forwarded folder ports", ""))?;
    core.sites.set_forward_ports(conn, &p.ports).await?;
    Ok(Empty {})
}
