// Modified by Praxis Labs.
pub mod addr;
pub mod api;
pub mod attach;
pub mod awake;
pub mod brand;
pub mod cli;
pub mod client;
pub mod config;
pub mod events;
pub mod exec;
pub mod files;
pub mod first_task;
pub mod foreground;
pub mod forward;
pub mod hints;
pub mod holder;
pub mod holder_proto;
mod host_app;
pub mod input;
mod kept;
pub mod keys;
pub mod locale;
pub mod log;
pub mod machines;
pub mod notes;
pub mod paths;
pub mod picker;
pub mod platform;
pub mod put;
pub mod relay;
pub mod releases;
pub mod remote;
mod restart;
mod resume;
pub mod rpc;
pub mod runtime;
pub mod serve;
pub mod server;
pub mod status;
pub mod stitch;
pub mod sweep;
mod task_marks;
pub mod templates;
pub mod terminals;
pub mod viewers;
pub mod wait;
pub mod wire;

/// The folder tests put their scratch data in: `HC_TEST_TMPDIR` if set, else
/// /var/tmp, whose short path keeps socket paths under the macOS limit.
#[cfg(test)]
pub(crate) fn test_tmp() -> std::path::PathBuf {
    std::env::var_os("HC_TEST_TMPDIR").map_or_else(|| "/var/tmp".into(), Into::into)
}

/// Runs the calling test, `name`, again in a process that runs no other test, and fails if it fails there. True in that
/// process: the test goes on. False in the first one: it returns.
#[cfg(test)]
pub(crate) fn test_alone(name: &str) -> bool {
    const ALONE: &str = "HC_TEST_ALONE";
    if std::env::var_os(ALONE).is_some_and(|test| test == name) {
        return true;
    }
    let mut test = std::process::Command::new(std::env::current_exe().unwrap());
    let out = test.args(["--exact", name, "--nocapture"]).env(ALONE, name).output().unwrap();
    let (said, errors) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && said.contains("1 passed"), "{name} alone: {}\n{said}{errors}", out.status);
    false
}
