//! Applies our Ghostty patch to a copy of its source, for `build.rs`.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Applies `patch` to the source tree `tree`, or leaves the tree as it is when it already has the patch.
/// Panics when the patch does neither.
pub fn apply(tree: &Path, patch: &str) {
    let patch = patch.replace("\r\n", "\n");
    if git_apply(tree, &patch, &["--reverse", "--check"]).is_ok() {
        return;
    }
    if let Err(error) = git_apply(tree, &patch, &["--apply"]) {
        panic!("a patch no longer applies to {}, rebase it onto the Ghostty pin: {error}", tree.display());
    }
}

/// Git exits 0 without doing anything for a tree inside a checkout, so `GIT_DIR` names no repository and only a listed
/// file counts as success.
fn git_apply(tree: &Path, patch: &str, mode: &[&str]) -> Result<(), String> {
    let mut git = Command::new("git")
        .current_dir(tree)
        .env("GIT_DIR", "no-repository")
        .args(["-c", "core.autocrlf=false", "apply", "--numstat", "--ignore-space-change"])
        .args(mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git is required to patch libghostty-vt");
    git.stdin.take().unwrap().write_all(patch.as_bytes()).unwrap();
    let output = git.wait_with_output().unwrap();
    if output.status.success() && !output.stdout.is_empty() {
        return Ok(());
    }
    Err(format!("git apply {mode:?} ended with {}: {}", output.status, String::from_utf8_lossy(&output.stderr)))
}
