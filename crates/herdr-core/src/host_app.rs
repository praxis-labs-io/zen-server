//! The host app that carries this server (`ZenTerm.app` on macOS, desktop install on Linux), when the build names one.

use crate::brand::{HOST_APP, HOST_CONFIG, HOST_INTEGRATION};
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

/// The Linux payload directory in the host app or beside its dev server bundle.
pub fn linux_payloads(exe: &Path) -> Option<PathBuf> {
    if let Some(app) = app(exe) {
        return Some(app.join("Contents/Resources/linux"));
    }
    let bundle = Path::new(&crate::brand::bundled_executable()).components().count();
    let beside = exe.ends_with(crate::brand::bundled_executable()).then(|| exe.ancestors().nth(bundle)).flatten()?;
    Some(beside.join("linux")).filter(|d| d.is_dir())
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

fn linux_app_dir<'a>(host_app: &str, host_config: &'a str) -> Option<&'a str> {
    if host_app.is_empty() {
        return None;
    }
    host_config.split('/').next().filter(|dir| !dir.is_empty())
}

fn linux_prefix() -> String {
    std::env::var("HC_LINUX_PREFIX").unwrap_or_else(|_| "/usr".into())
}

/// sh that sets `$p` to the server a pipe to `session` runs there: on PATH,
/// else in ~/.local/bin, else inside the host app or its dev build in
/// /Applications or ~/Applications, or in a Linux desktop install.
/// `$HC_APPLICATIONS` replaces /Applications and `$HC_LINUX_PREFIX` replaces /usr (tests).
pub fn lookup(session: Option<&str>) -> String {
    let name = crate::brand::EXECUTABLE;
    let applications = std::env::var("HC_APPLICATIONS").unwrap_or_else(|_| "/Applications".into());
    let usr = linux_prefix();
    format!(
        "p=$(command -v {name}) || p=$HOME/.local/bin/{name}; {}",
        in_apps(&applications, &apps(HOST_APP, session), &usr, linux_app_dir(HOST_APP, HOST_CONFIG), name)
    )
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

fn in_apps(applications: &str, apps: &[String], usr: &str, linux_dir: Option<&str>, name: &str) -> String {
    let item = login_item();
    let mac_places: Vec<String> = apps
        .iter()
        .flat_map(|app| [format!("\"{applications}/{app}/{item}\""), format!("\"$HOME/Applications/{app}/{item}\"")])
        .collect();
    let mut script = String::new();
    if !mac_places.is_empty() {
        script.push_str(&format!(
            "[ -x \"$p\" ] || for a in {}; do [ -x \"$a\" ] && p=$a && break; done; ",
            mac_places.join(" ")
        ));
    }
    if let Some(dir) = linux_dir {
        let linux_places = [
            format!("\"{usr}/bin/{name}\""),
            format!("\"{usr}/lib/{dir}/{name}\""),
            format!("\"${{XDG_DATA_HOME:-$HOME/.local/share}}/{dir}/{name}\""),
            format!("\"$HOME/.local/share/{dir}/{name}\""),
        ];
        script.push_str(&format!(
            "[ -x \"$p\" ] || {{ [ \"$(uname -s)\" = Linux ] && for a in {}; do [ -x \"$a\" ] && p=$a && break; done; }}; ",
            linux_places.join(" ")
        ));
    }
    script
}

/// Apart from the exits of ssh (255), sh (1, 2, 126, 127) and signals (128 and up).
const NOT_APP: i32 = 41;

/// sh that prints the server and exits 0 when the pipe to `session` there runs
/// one inside the host app, its dev build, or a Linux desktop install, and exits
/// NOT_APP when it runs another; None when the build names no host app.
pub fn serves_from_app(session: Option<&str>) -> Option<String> {
    (!HOST_APP.is_empty()).then(|| {
        serves_from_app_in(
            &lookup(session),
            &login_item(),
            &linux_prefix(),
            linux_app_dir(HOST_APP, HOST_CONFIG),
            crate::brand::EXECUTABLE,
        )
    })
}

fn serves_from_app_in(lookup: &str, item: &str, usr: &str, linux_dir: Option<&str>, name: &str) -> String {
    let linux_check = match linux_dir {
        Some(dir) => {
            let mut candidates = vec![format!("\"{usr}/bin/{name}\"")];
            if usr == "/usr" {
                candidates.push(format!("\"/bin/{name}\""));
            }
            candidates.push(format!("\"{usr}/lib/{dir}/{name}\""));
            candidates.push(format!("\"${{XDG_DATA_HOME:-$HOME/.local/share}}/{dir}/{name}\""));
            candidates.push(format!("\"$HOME/.local/share/{dir}/{name}\""));
            let joined = candidates.join(" ");
            format!(
                "if [ \"$(uname -s)\" = Linux ] && [ -x \"$p\" ]; then \
                 r=$(readlink -f \"$p\" 2>/dev/null || printf \"%s\" \"$p\"); \
                 for c in {joined}; do \
                 rc=$(readlink -f \"$c\" 2>/dev/null || printf \"%s\" \"$c\"); \
                 if [ \"$p\" = \"$c\" ] || [ \"$r\" = \"$c\" ] || [ \"$r\" = \"$rc\" ]; then echo \"$p\"; exit 0; fi; \
                 done; \
                 fi; "
            )
        }
        None => String::new(),
    };
    format!("sh -c '{lookup}case \"$p\" in */\"{item}\") echo \"$p\"; exit 0;; esac; {linux_check}exit {NOT_APP}'")
}

/// Ok when `exit`, from `serves_from_app()` on `target`, says its server is in no app.
/// `app_managed` naming the app around `served`, its last stdout line, when it is;
/// `install_failed` naming `why`, its last stderr line, on any other exit.
pub fn not_app(target: &str, exit: Option<i32>, served: &str, why: &str) -> Result<(), RpcError> {
    let app = HOST_APP.trim_end_matches(".app");
    match exit {
        Some(NOT_APP) => Ok(()),
        Some(0) => {
            let app = served
                .strip_suffix(&format!("/{}", login_item()))
                .and_then(|parent| Path::new(parent).file_name())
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
        let found = in_apps("/Applications", &apps("ZenTerm.app", Some("dev-app")), "/usr", None, "zenterm-server");
        assert!(found.contains(&format!("{dev} {app}")), "{found}");
        for session in [None, Some("work")] {
            let found = in_apps("/Applications", &apps("ZenTerm.app", session), "/usr", None, "zenterm-server");
            assert!(found.contains(&format!("{app} {dev}")), "{session:?}: {found}");
        }
        assert_eq!(in_apps("/Applications", &apps("", Some("dev-app")), "/usr", None, "herdr-core"), "");
    }

    #[test]
    fn linux_desktop_paths_are_searched_and_recognized_as_app_managed() {
        assert_eq!(linux_app_dir("ZenTerm.app", "zen-term/config"), Some("zen-term"));
        assert_eq!(linux_app_dir("", "zen-term/config"), None);
        assert_eq!(linux_app_dir("ZenTerm.app", ""), None);

        let found = in_apps("/Applications", &apps("ZenTerm.app", None), "/usr", Some("zen-term"), "zenterm-server");
        assert!(found.contains("[ \"$(uname -s)\" = Linux ]"), "{found}");
        for expected in [
            "\"/usr/bin/zenterm-server\"",
            "\"/usr/lib/zen-term/zenterm-server\"",
            "\"${XDG_DATA_HOME:-$HOME/.local/share}/zen-term/zenterm-server\"",
            "\"$HOME/.local/share/zen-term/zenterm-server\"",
        ] {
            assert!(found.contains(expected), "{expected} missing from {found}");
        }

        let check =
            serves_from_app_in("p=/usr/bin/zenterm-server; ", "item", "/usr", Some("zen-term"), "zenterm-server");
        assert!(check.contains("readlink -f \"$p\""), "{check}");
        assert!(check.contains("[ \"$(uname -s)\" = Linux ]"), "{check}");
        for expected in [
            "\"/usr/bin/zenterm-server\"",
            "\"/bin/zenterm-server\"",
            "\"/usr/lib/zen-term/zenterm-server\"",
            "\"${XDG_DATA_HOME:-$HOME/.local/share}/zen-term/zenterm-server\"",
            "\"$HOME/.local/share/zen-term/zenterm-server\"",
        ] {
            assert!(check.contains(expected), "{expected} missing from {check}");
        }
    }
}
