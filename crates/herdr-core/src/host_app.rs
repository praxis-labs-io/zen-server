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
    let item = login_item();
    if folder.is_empty() || !exe.ends_with(&item) {
        return None;
    }
    let app = exe.ancestors().nth(Path::new(&item).components().count())?;
    Some(app.join(folder)).filter(|d| d.join("shell-integration").is_dir())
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

/// sh that succeeds when the pipe there runs the host app's server; None when
/// the build names no host app.
pub fn serves_from_app() -> Option<String> {
    (!HOST_APP.is_empty())
        .then(|| format!("sh -c '{}case \"$p\" in */\"{}\") exit 0;; esac; exit 1'", lookup(), login_item()))
}

/// The error for a Mac whose server is the host app's: updating it is the app's job.
pub fn managed(target: &str) -> RpcError {
    let app = HOST_APP.trim_end_matches(".app");
    RpcError::new(
        "app_managed",
        format!("{target} runs the server inside {app}"),
        format!("update {app} on {target}; it updates its own server"),
    )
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
    fn the_host_apps_server_is_looked_for_in_both_applications_folders() {
        let item = format!("ZenTerm.app/Contents/Library/LoginItems/{}", crate::brand::bundled_executable());
        let found = in_app("/Applications", "ZenTerm.app");
        assert!(found.contains(&format!("\"/Applications/{item}\" \"$HOME/Applications/{item}\"")), "{found}");
        assert_eq!(in_app("/Applications", ""), "");
    }
}
