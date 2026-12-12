// Modified by Praxis Labs.
//! The host app's control socket: where it takes calls, and one call relayed to it.

use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
pub struct AppRegisterParams {
    /// The absolute path of the socket the host app takes control calls on.
    pub socket: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct AppCallParams {
    /// The core whose host app answers: a machine, or a core that dialed in; omitted for this core's.
    pub on: Option<String>,
    /// The terminal the call comes from, as this core names it.
    pub caller: Option<String>,
    /// One request in the host app's own protocol, as a JSON object. Its `caller` is replaced.
    pub request: serde_json::Value,
    /// Seconds the host app may take to answer, 120 at most. Default 30.
    pub timeout: Option<f64>,
}

#[derive(Serialize, JsonSchema)]
pub struct AppCallResult {
    /// The host app's answer line, as it wrote it, without its newline.
    pub reply: String,
}

pub const APP_CALL_TIMEOUT: f64 = 30.0;
const APP_CALL_MAX: f64 = 120.0;

fn socket_file(core: &Core) -> std::path::PathBuf {
    core.paths.state.join("app-socket")
}

pub(super) async fn app_register(core: Ctx<'_>, p: AppRegisterParams) -> Result<Empty, RpcError> {
    if !std::path::Path::new(&p.socket).is_absolute() {
        return Err(RpcError::invalid_params("socket must be an absolute path"));
    }
    crate::paths::write_atomic(&socket_file(core), p.socket.as_bytes())
        .map_err(|e| RpcError::new("io", format!("cannot keep the app's socket: {e}"), ""))?;
    Ok(Empty {})
}

/// `timeout` as the call waits it: the default when omitted, never past the cap.
pub fn app_call_timeout(timeout: Option<f64>) -> f64 {
    timeout.unwrap_or(APP_CALL_TIMEOUT).clamp(0.0, APP_CALL_MAX)
}

/// The request as the host app gets it: the caller is the terminal the call names, or none.
pub fn app_request(mut request: serde_json::Value, caller: Option<&str>) -> Result<String, RpcError> {
    let Some(fields) = request.as_object_mut() else {
        return Err(RpcError::invalid_params("request must be a JSON object"));
    };
    match caller {
        Some(terminal) => fields.insert("caller".into(), json!({ "terminal": terminal })),
        None => fields.remove("caller"),
    };
    Ok(request.to_string())
}

pub(super) async fn app_call(core: Ctx<'_>, p: AppCallParams) -> Result<AppCallResult, RpcError> {
    let line = app_request(p.request, p.caller.as_deref())?;
    let unavailable = || {
        RpcError::new(
            "unavailable",
            format!("{} is running no app that takes calls", core.info.name),
            "open the app on that machine",
        )
    };
    let socket = std::fs::read_to_string(socket_file(core)).map_err(|_| unavailable())?;
    let timeout = Duration::from_secs_f64(app_call_timeout(p.timeout));
    let answered = blocking(move || {
        crate::platform::call_app(std::path::Path::new(&socket), &line, timeout).map_err(|e| match e.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                RpcError::new("timeout", format!("the app did not answer within {} s", timeout.as_secs()), "")
            }
            _ => RpcError::new("unavailable", e.to_string(), ""),
        })
    })
    .await;
    match answered {
        Err(e) if e.kind == "unavailable" => Err(unavailable()),
        other => other.map(|reply| AppCallResult { reply }),
    }
}
