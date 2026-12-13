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

/// The folder a started terminal's PATH ends with: [`bin`], else `exe`'s own folder, where a
/// Linux install puts `zen` beside the server.
pub fn terminal_bin(exe: &Path) -> Option<PathBuf> {
    bin(exe).or_else(|| exe.parent().map(Path::to_path_buf))
}

/// The payload for a Linux machine with CPU `arch` (`aarch64`, `x86_64`): when `exe` is the server
/// inside the host app, that app's `Contents/Resources/linux/<arch>`, which may be missing; else, for
/// the app's dev build, `linux/<arch>` beside the server's own bundle when that `linux` folder exists.
pub fn linux_payload(exe: &Path, arch: &str) -> Option<PathBuf> {
    if let Some(app) = app(exe) {
        return Some(app.join("Contents/Resources/linux").join(arch));
    }
    let bundle = Path::new(&crate::brand::bundled_executable()).components().count();
    let beside = exe.ends_with(crate::brand::bundled_executable()).then(|| exe.ancestors().nth(bundle)).flatten()?;
    Some(beside.join("linux")).filter(|d| d.is_dir()).map(|d| d.join(arch))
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

/// sh that sets `$p` to the server a pipe to `session` runs there: on PATH,
/// else in ~/.local/bin, else inside the host app or its dev build in
/// /Applications or ~/Applications. `$HC_APPLICATIONS` replaces /Applications (tests).
pub fn lookup(session: Option<&str>) -> String {
    let name = crate::brand::EXECUTABLE;
    let applications = std::env::var("HC_APPLICATIONS").unwrap_or_else(|_| "/Applications".into());
    format!("p=$(command -v {name}) || p=$HOME/.local/bin/{name}; {}", in_apps(&applications, &apps(HOST_APP, session)))
}

/// The session the host app's dev build `<name> Dev.app` serves, as the app names it.
const DEV_SESSION: &str = "dev-app";

fn apps(app: &str, session: Option<&str>) -> Vec<String> {
    let Some(name) = app.strip_suffix(".app") else {
        return Vec::new();
    };
    let dev = format!("{name} Dev.app");
    match session {
        Some(DEV_SESSION) => vec![dev, app.to_string()],
        _ => vec![app.to_string(), dev],
    }
}

fn in_apps(applications: &str, apps: &[String]) -> String {
    if apps.is_empty() {
        return String::new();
    }
    let item = login_item();
    let places: Vec<String> = apps
        .iter()
        .flat_map(|app| [format!("\"{applications}/{app}/{item}\""), format!("\"$HOME/Applications/{app}/{item}\"")])
        .collect();
    format!("[ -x \"$p\" ] || for a in {}; do [ -x \"$a\" ] && p=$a && break; done; ", places.join(" "))
}

/// Apart from the exits of ssh (255), sh (1, 2, 126, 127) and signals (128 and up).
const NOT_APP: i32 = 41;

/// sh that prints the server and exits 0 when the pipe to `session` there runs
/// one inside the host app or its dev build, and exits NOT_APP when it runs
/// another; None when the build names no host app.
pub fn serves_from_app(session: Option<&str>) -> Option<String> {
    (!HOST_APP.is_empty()).then(|| {
        format!(
            "sh -c '{}case \"$p\" in */\"{}\") echo \"$p\"; exit 0;; esac; exit {NOT_APP}'",
            lookup(session),
            login_item()
        )
    })
}

/// Ok when `exit`, from `serves_from_app()` on `target`, says its server is in no app.
/// `app_managed` naming the app around `served`, its last stdout line, when it is;
/// `install_failed` naming `why`, its last stderr line, on any other exit.
pub fn not_app(target: &str, exit: Option<i32>, served: &str, why: &str) -> Result<(), RpcError> {
    let app = HOST_APP.trim_end_matches(".app");
    match exit {
        Some(NOT_APP) => Ok(()),
        Some(0) => {
            let app = Path::new(served.strip_suffix(&format!("/{}", login_item())).unwrap_or(served))
                .file_name()
                .and_then(|name| name.to_str()?.strip_suffix(".app"))
                .unwrap_or(app);
            Err(RpcError::new(
                "app_managed",
                format!("a dial to {target} runs the server inside {app}"),
                format!("update {app} on {target}; it updates its own server"),
            ))
        }
        _ => Err(RpcError::new(
            "install_failed",
            format!(
                "could not check whether {target} runs the server inside {app} or {app} Dev: {}",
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
    fn the_dev_build_is_looked_for_first_for_its_session_and_after_the_app_otherwise() {
        let place = |app: &str| {
            let item = format!("{app}/Contents/Library/LoginItems/{}", crate::brand::bundled_executable());
            format!("\"/Applications/{item}\" \"$HOME/Applications/{item}\"")
        };
        let (app, dev) = (place("ZenTerm.app"), place("ZenTerm Dev.app"));
        let found = in_apps("/Applications", &apps("ZenTerm.app", Some("dev-app")));
        assert!(found.contains(&format!("{dev} {app}")), "{found}");
        for session in [None, Some("work")] {
            let found = in_apps("/Applications", &apps("ZenTerm.app", session));
            assert!(found.contains(&format!("{app} {dev}")), "{session:?}: {found}");
        }
        assert_eq!(in_apps("/Applications", &apps("", Some("dev-app"))), "");
    }
}
