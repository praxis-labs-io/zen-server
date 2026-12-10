//! The Mac app that carries this server as its login item (ZenTerm.app), when the build names one.

use crate::brand::{HOST_APP, HOST_INTEGRATION};
use crate::rpc::RpcError;
use std::path::{Path, PathBuf};

fn login_item() -> String {
    format!("Contents/Library/LoginItems/{}", crate::brand::bundled_executable())
}

/// The host app's folder holding ghostty's `shell-integration/`, when `exe`
/// is the server inside it.
pub fn integration(exe: &Path) -> Option<PathBuf> {
    integration_in(exe, HOST_INTEGRATION)
}

fn integration_in(exe: &Path, folder: &str) -> Option<PathBuf> {
    if folder.is_empty() {
        return None;
    }
    Some(app(exe)?.join(folder)).filter(|d| d.join("shell-integration").is_dir())
}

/// The host app's folder holding its executables (`Contents/MacOS`), when
/// `exe` is the server inside it.
pub fn bin(exe: &Path) -> Option<PathBuf> {
    Some(app(exe)?.join("Contents/MacOS")).filter(|d| d.is_dir())
}

/// This server's own executable, links resolved, as the walks above take it.
pub fn exe() -> Option<PathBuf> {
    std::env::current_exe().and_then(|e| e.canonicalize()).ok()
}

fn app(exe: &Path) -> Option<&Path> {
    let item = login_item();
    if !exe.ends_with(&item) {
        return None;
    }
    exe.ancestors().nth(Path::new(&item).components().count())
}

/// sh that sets `$p` to the server a pipe runs there: on PATH, else in
/// ~/.local/bin, else inside the host app in /Applications or ~/Applications.
/// `$HC_APPLICATIONS` replaces /Applications (tests).
pub fn lookup() -> String {
    let name = crate::brand::EXECUTABLE;
    let applications = std::env::var("HC_APPLICATIONS").unwrap_or_else(|_| "/Applications".into());
    format!("p=$(command -v {name}) || p=$HOME/.local/bin/{name}; {}", in_app(&applications, HOST_APP))
}

fn in_app(applications: &str, app: &str) -> String {
    match app {
        "" => String::new(),
        app => format!(
            "[ -x \"$p\" ] || for a in \"{applications}/{app}/{item}\" \"$HOME/Applications/{app}/{item}\"; \
             do [ -x \"$a\" ] && p=$a && break; done; ",
            item = login_item()
        ),
    }
}

/// Apart from the exits of ssh (255), sh (1, 2, 126, 127) and signals (128 and up).
const NOT_APP: i32 = 41;

/// sh that exits 0 when the pipe there runs the host app's server and
/// NOT_APP when it runs another; None when the build names no host app.
pub fn serves_from_app() -> Option<String> {
    (!HOST_APP.is_empty())
        .then(|| format!("sh -c '{}case \"$p\" in */\"{}\") exit 0;; esac; exit {NOT_APP}'", lookup(), login_item()))
}

/// Ok only when `exit`, what `serves_from_app()` exited with on `target`,
/// says its server is not the host app's. `app_managed` when it is,
/// `install_failed` naming `why` (its last stderr line) on any other exit.
pub fn not_app(target: &str, exit: Option<i32>, why: &str) -> Result<(), RpcError> {
    let app = HOST_APP.trim_end_matches(".app");
    match exit {
        Some(NOT_APP) => Ok(()),
        Some(0) => Err(RpcError::new(
            "app_managed",
            format!("{target} runs the server inside {app}"),
            format!("update {app} on {target}; it updates its own server"),
        )),
        _ => Err(RpcError::new(
            "install_failed",
            format!(
                "could not check whether {target} runs the server inside {app}: {}",
                match (why, exit) {
                    ("", Some(code)) => format!("the check exited {code}"),
                    ("", None) => "the check was stopped by a signal".to_string(),
                    (why, _) => why.to_string(),
                }
            ),
            "the check could not run there, so nothing was changed; try again",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_inside_its_host_app_reports_the_apps_integration_folder() {
        let root = crate::test_tmp().join(format!("hc-host-app-{}", std::process::id()));
        let exe = root.join("Host.app").join(login_item());
        let folder = "Contents/Resources/ghostty";
        std::fs::create_dir_all(root.join("Host.app").join(folder).join("shell-integration")).unwrap();
        assert_eq!(integration_in(&exe, folder), Some(root.join("Host.app").join(folder)));
        assert_eq!(integration_in(&exe, ""), None, "a build that names no folder");
        assert_eq!(integration_in(&root.join("bin/herdr-core"), folder), None, "not inside an app");
        assert_eq!(integration_in(&exe, "Contents/Resources/missing"), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_server_inside_its_host_app_reports_the_apps_executable_folder() {
        let root = crate::test_tmp().join(format!("hc-host-bin-{}", std::process::id()));
        let exe = root.join("Host.app").join(login_item());
        assert_eq!(bin(&exe), None, "no Contents/MacOS yet");
        std::fs::create_dir_all(root.join("Host.app/Contents/MacOS")).unwrap();
        assert_eq!(bin(&exe), Some(root.join("Host.app/Contents/MacOS")));
        assert_eq!(bin(&root.join("bin/herdr-core")), None, "not inside an app");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_host_apps_server_is_looked_for_in_both_applications_folders() {
        let item = format!("ZenTerm.app/Contents/Library/LoginItems/{}", crate::brand::bundled_executable());
        let found = in_app("/Applications", "ZenTerm.app");
        assert!(found.contains(&format!("\"/Applications/{item}\" \"$HOME/Applications/{item}\"")), "{found}");
        assert_eq!(in_app("/Applications", ""), "");
    }
}
