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

pub(super) async fn folder_serve(core: Ctx<'_>, p: FolderParams) -> Result<ServeResult, RpcError> {
    Ok(ServeResult { url: core.sites.serve(&p.folder)? })
}

pub(super) async fn folder_stop(core: Ctx<'_>, p: FolderParams) -> Result<StopServingResult, RpcError> {
    Ok(StopServingResult { stopped: core.sites.stop(&p.folder)? })
}
