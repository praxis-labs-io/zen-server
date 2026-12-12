// Modified by Praxis Labs.
//! Forwards: a port here carrying a loopback port on another machine.

use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
pub struct ForwardParams {
    /// The machine, by its name or its id.
    pub machine: String,
    /// A loopback host there, as its programs name it: `localhost`, `127.0.0.1`, `::1`.
    pub host: String,
    /// The port there.
    pub port: u16,
}

#[derive(Serialize, JsonSchema)]
pub struct ForwardResult {
    /// The port on this machine's localhost that carries it.
    pub port: u16,
}

#[derive(Serialize, JsonSchema)]
pub struct UnforwardResult {
    /// Whether there was a forward to end.
    pub removed: bool,
}

fn machine(core: &Core, name: &str) -> Result<crate::machines::Machine, RpcError> {
    let st = core.lock();
    st.machines
        .iter()
        .find(|m| m.name == name || m.id == name)
        .cloned()
        .ok_or_else(|| crate::machines::unknown(&st.machines, name))
}

pub(super) async fn machine_forward(core: Ctx<'_>, p: ForwardParams) -> Result<ForwardResult, RpcError> {
    let m = machine(core, &p.machine)?;
    let core = Arc::clone(core.core);
    let port = blocking(move || crate::forward::add(&core.paths, &m, &p.host, p.port)).await?;
    Ok(ForwardResult { port })
}

pub(super) async fn machine_unforward(core: Ctx<'_>, p: ForwardParams) -> Result<UnforwardResult, RpcError> {
    let m = machine(core, &p.machine)?;
    let core = Arc::clone(core.core);
    let removed = blocking(move || Ok(crate::forward::remove(&core.paths, &m, &p.host, p.port))).await?;
    Ok(UnforwardResult { removed })
}
