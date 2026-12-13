// Modified by Praxis Labs.
//! Other machines: their profiles, and the pipe to the core on each.

use crate::addr::check_name;
use crate::rpc::RpcError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

pub mod install;

/// A machine this core added: how it is reached and what it last reported.
#[derive(Serialize, Deserialize, JsonSchema, Clone)]
pub struct Machine {
    /// What this core calls it: `rohan` in `rohan/t7`.
    pub name: String,
    /// How it is reached: an ssh target, or (`via`) a command.
    pub target: String,
    /// `target` is a command that runs a shell line there, given as its last
    /// argument, like ssh (a provider's own CLI, ssh with its options).
    #[serde(default)]
    pub via: bool,
    /// Short-lived (a sandbox for a task): clients may show it apart from the
    /// machines that stay. hc treats it like any other.
    #[serde(default)]
    pub temporary: bool,
    /// The hc session there (null: its default).
    pub session: Option<String>,
    /// The other core's permanent id.
    pub id: String,
    /// What that core calls itself (its hostname).
    pub host: String,
    /// Its hc version when last seen.
    pub version: String,
    /// The commit its build was made from when last seen; null when it names none.
    #[serde(default)]
    pub build: Option<String>,
    /// Last observed systemd logout protection; null for old or unsupported cores.
    #[serde(default)]
    pub keeps_running_after_logout: Option<bool>,
    /// Remote account for loginctl enable-linger, when applicable.
    #[serde(default)]
    pub logout_linger_user: Option<String>,
    #[serde(flatten)]
    pub facts: MachineFacts,
}

/// What a machine is, as its own core reports it. Each is null from a core too old to say.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Default, PartialEq, Debug)]
#[serde(default)]
pub struct MachineFacts {
    /// Its home folder.
    pub home: Option<String>,
    /// Its account's own shell's argv, as a terminal run with no argv starts it when no shell is configured.
    pub shell: Option<Vec<String>>,
    /// The host app config's `shell` key followed by its `shell-args`, as written there.
    /// Null when that config names no shell.
    pub configured_shell: Option<Vec<String>>,
    /// Rust's `std::env::consts::OS` there: `macos`, `linux`, `windows`, ...
    pub os: Option<String>,
    /// Its CPU, Rust's `std::env::consts::ARCH` there: `aarch64`, `x86_64`, ...
    pub arch: Option<String>,
    /// The folder holding ghostty's `shell-integration/`, the shells' GHOSTTY_RESOURCES_DIR.
    /// Null until it is installed in the data folder there.
    pub integration: Option<String>,
    /// The host app's executable folder, which the server appends to its
    /// terminals' PATH. Null when the server is not inside a host app.
    pub bin: Option<String>,
    /// The folder holding the compiled `xterm-ghostty` terminfo entry, `~/.terminfo`, for programs
    /// that ask for it by name; terminals still get `TERM=xterm-256color`. Null when it holds none.
    pub terminfo: Option<String>,
}

impl MachineFacts {
    /// This machine's facts now; `config` is our config file.
    pub fn here(config: &Path) -> MachineFacts {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let home = var("HOME").or_else(|| var("USERPROFILE"));
        let data = var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| Path::new(h).join(".local/share")));
        let exe = crate::host_app::exe();
        let in_app = exe.as_deref().and_then(crate::host_app::integration);
        let integration = in_app
            .or_else(|| data.map(|d| d.join(crate::brand::DATA_DIR)).filter(|d| d.join("shell-integration").is_dir()));
        MachineFacts {
            terminfo: home.as_deref().and_then(terminfo).map(|d| d.display().to_string()),
            home,
            shell: Some(crate::platform::own_shell()),
            configured_shell: crate::config::host_config(config).and_then(|text| crate::config::host_shell_in(&text)),
            os: Some(std::env::consts::OS.into()),
            arch: Some(std::env::consts::ARCH.into()),
            integration: integration.map(|d| d.display().to_string()),
            bin: exe.as_deref().and_then(crate::host_app::bin).map(|d| d.display().to_string()),
        }
    }
}

/// `home`'s `.terminfo` when it holds `xterm-ghostty`, filed by first letter (ncurses on Linux) or its hex (macOS).
fn terminfo(home: &str) -> Option<PathBuf> {
    let dir = Path::new(home).join(".terminfo");
    ["x", "78"].iter().any(|first| dir.join(first).join("xterm-ghostty").is_file()).then_some(dir)
}

impl Machine {
    /// Takes the version and build its core answered `hello` with; returns whether either changed.
    pub fn seen(&mut self, hello: &Value) -> bool {
        let Some(version) = hello["version"].as_str() else { return false };
        let build = hello["build"].as_str();
        let changed = (version, build) != (self.version.as_str(), self.build.as_deref());
        if changed {
            (self.version, self.build) = (version.into(), build.map(String::from));
        }
        changed
    }

    pub fn reach(&self) -> Reach<'_> {
        Reach { target: &self.target, via: self.via }
    }
}

/// How hc gets there: `ssh <target> <line>`, or `<target> <line>` (`via`).
#[derive(Clone, Copy)]
pub struct Reach<'a> {
    pub target: &'a str,
    pub via: bool,
}

impl Reach<'_> {
    /// Says how to add it again, for hints.
    fn add(&self) -> String {
        match self.via {
            true => crate::platform::via_add_hint(self.target),
            false => format!("hc machine add {}", self.target),
        }
    }

    /// The command that runs `line` there.
    fn command(
        &self,
        paths: &crate::paths::Paths,
        extra: &[&str],
        line: &str,
    ) -> Result<std::process::Command, RpcError> {
        if self.via {
            return crate::platform::via_command(self.target, line).map_err(|e| unreachable(*self, &e.to_string()));
        }
        let mut cmd = ssh(paths, self.target, extra);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // A pipe from the detached core must not open a console of its own.
            cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        if std::env::var_os("HC_SSH").is_none() {
            cmd.arg("-T");
        }
        cmd.arg(self.target).arg(line);
        Ok(cmd)
    }
}

/// No machine by that name: the error lists the ones there are.
pub fn unknown(machines: &[Machine], name: &str) -> crate::rpc::RpcError {
    let names: Vec<&str> = machines.iter().map(|m| m.name.as_str()).collect();
    let hint =
        if names.is_empty() { crate::hints::Hint::NoMachines.say() } else { format!("machines: {}", names.join(", ")) };
    crate::rpc::RpcError::new("machine_unknown", format!("unknown machine {name:?}"), hint)
}

pub fn save(state: &Path, machines: &[Machine]) {
    let bytes = serde_json::to_vec_pretty(machines).expect("machines serialize");
    if let Err(e) = crate::paths::write_atomic(&state.join("machines.json"), &bytes) {
        crate::log::line(format_args!("core: cannot save machines: {e}"));
    }
}

/// `can@rohan:2222`, as people write a port, in the form ssh takes it
/// (`ssh://can@rohan:2222`): ssh reads a plain `rohan:2222` as a host name.
pub fn ssh_target(target: String) -> String {
    let host = target.rsplit_once('@').map_or(target.as_str(), |(_, host)| host);
    match host.split_once(':') {
        Some((h, port))
            if !target.starts_with("ssh://")
                && !h.is_empty()
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            format!("ssh://{target}")
        }
        _ => target,
    }
}

/// A free name from the target's host: `can@rohan.lan` -> `rohan`; IPs stay whole.
pub fn default_name(target: &str, taken: impl Fn(&str) -> bool) -> Option<String> {
    let t = target.strip_prefix("ssh://").unwrap_or(target);
    let host = t.rsplit_once('@').map_or(t, |(_, host)| host);
    let host = host.split(':').next()?.to_ascii_lowercase();
    let ip = host.split('.').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    let mut name = if ip { host } else { host.split('.').next()?.to_string() };
    if name.len() > 32 {
        name = name.chars().take(32).collect::<String>().trim_end_matches('-').into();
    }
    if !crate::terminals::id_shaped(&name) {
        check_name(&name).ok()?;
    }
    let base = name.clone();
    let mut number = 1;
    while crate::terminals::id_shaped(&name) || taken(&name) {
        number += 1;
        let suffix = format!("-{number}");
        name = format!("{}{}", base[..base.len().min(32 - suffix.len())].trim_end_matches('-'), suffix);
    }
    Some(name)
}

/// An ssh target goes to ssh as one argument: never an option, never two
/// words. A command (`via`) is one local command line.
pub fn check_target(to: Reach) -> Result<(), RpcError> {
    let target = to.target;
    if to.via {
        if target.trim().is_empty() || target.chars().any(char::is_control) {
            return Err(RpcError::invalid_params(format!("bad command {target:?}: one line, no control characters")));
        }
        return crate::platform::check_via(target)
            .map_err(|e| RpcError::invalid_params(format!("bad command {target:?}: {e}")));
    }
    if target.is_empty() || target.starts_with('-') || target.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(RpcError::invalid_params(format!("bad ssh target {target:?}")));
    }
    Ok(())
}

/// One login per target, shared: a person logs in once in a terminal (codes,
/// passwords), and the core's connections ride that login. Short, private path.
#[cfg(unix)]
fn control_path(paths: &crate::paths::Paths, target: &str) -> std::path::PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    target.hash(&mut h);
    paths.socket.parent().expect("socket has a dir").join(format!("ssh-{:012x}", h.finish() & 0xffff_ffff_ffff))
}

/// `ssh` riding the shared login when there is one, with `extra` options; or
/// `$HC_SSH` in its place (tests), which takes only the target and the remote
/// command. Only `login` creates the shared login: one made by the line (or
/// an install) would end with it, and take every connection riding it along
/// (an update restarting hc there ended its own upload that way).
pub(crate) fn ssh(paths: &crate::paths::Paths, target: &str, extra: &[&str]) -> std::process::Command {
    if let Some(fake) = std::env::var_os("HC_SSH") {
        return std::process::Command::new(fake);
    }
    let mut ssh = std::process::Command::new("ssh");
    #[cfg(unix)]
    {
        let master = if extra.iter().any(|o| o.starts_with("ControlPersist")) { "auto" } else { "no" };
        ssh.arg("-S").arg(control_path(paths, target)).args(["-o", &format!("ControlMaster={master}")]);
    }
    #[cfg(windows)]
    let _ = (paths, target); // Windows OpenSSH has no ControlMaster support.
    for option in extra {
        ssh.args(["-o", option]);
    }
    ssh
}

/// Logs in from this terminal, so ssh can ask for a password or a code, or
/// with `askpass` through the caller's `SSH_ASKPASS` and no terminal. The
/// login stays up for the core's connections (10 minutes once unused). A
/// command (`via`) logs in its own way: nothing to do.
pub fn login(paths: &crate::paths::Paths, to: Reach, askpass: bool) -> Result<(), RpcError> {
    check_target(to)?;
    let target = to.target;
    if askpass && std::env::var_os("SSH_ASKPASS").is_none_or(|p| p.is_empty()) {
        return Err(RpcError::new(
            "usage",
            "--askpass needs SSH_ASKPASS",
            "set SSH_ASKPASS to the program that answers",
        ));
    }
    if to.via || cfg!(windows) {
        return Ok(());
    }
    paths.create_dirs().map_err(|e| RpcError::internal(e.to_string()))?;
    let mut cmd = ssh(paths, target, &["BatchMode=no", "ControlPersist=600"]);
    cmd.arg(target).arg("exit");
    if !askpass {
        cmd.env_remove("SSH_ASKPASS").env("SSH_ASKPASS_REQUIRE", "never");
        return match cmd.status() {
            Ok(s) if s.success() => Ok(()),
            Ok(_) => Err(RpcError::new("needs_login", format!("logging in to {target} failed"), "ssh said why, above")),
            Err(e) => Err(unreachable(to, &format!("cannot run ssh: {e}"))),
        };
    }
    // A file, not a pipe: the master ssh leaves behind may hold its stderr open.
    let said = paths.socket.with_file_name(format!("login-{}.err", crate::platform::random_hex()));
    let file = std::fs::File::create(&said).map_err(|e| RpcError::internal(e.to_string()))?;
    cmd.env("SSH_ASKPASS_REQUIRE", "force")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(file);
    let status = cmd.status();
    let why = std::fs::read_to_string(&said).unwrap_or_default();
    let _ = std::fs::remove_file(&said);
    let why = why.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("ssh said nothing").to_owned();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err(RpcError::new("needs_login", format!("logging in to {target} failed: {why}"), "log in again")),
        Err(e) => Err(unreachable(to, &format!("cannot run ssh: {e}"))),
    }
}

/// Ends the shared login to `target`, if one is up (a forgotten machine).
pub fn logout(paths: &crate::paths::Paths, to: Reach) {
    let target = to.target;
    if cfg!(unix) && std::env::var_os("HC_SSH").is_none() && !to.via {
        let mut cmd = ssh(paths, target, &[]);
        cmd.args(["-O", "exit", target])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = cmd.status();
    }
}

/// Targets found to be Windows, so redials go straight.
static WINDOWS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn is_windows(target: &str) -> bool {
    WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|t| t == target)
}

/// Where install.ps1 puts hc, from the home folder an ssh session starts in.
/// Not PATH: sessions riding a shared login keep the PATH from before an
/// install. `.\` reads the same in cmd and PowerShell.
const WINDOWS_HC: &str = r".\AppData\Local\Programs\herdr-core\herdr-core.exe";

/// The pipe to the core there: `herdr-core connect`, found on PATH, else in
/// ~/.local/bin, else inside the host app or its dev build on a Mac. On Windows, whose shell may be cmd or PowerShell, one line
/// both read alike; the installer put hc on PATH. Never prompts: a login a
/// person must type fails fast.
fn pipe(
    paths: &crate::paths::Paths,
    to: Reach,
    session: Option<&str>,
    windows: bool,
) -> Result<tokio::process::Command, RpcError> {
    let remote = if windows {
        let session = session.map(|s| format!(" --session {s}")).unwrap_or_default();
        format!(
            "cmd /d /c \"if exist {WINDOWS_HC} ({WINDOWS_HC} connect{session}) else (echo {NOT_HERE} 1>&2 & exit /b 127)\""
        )
    } else {
        let lookup = crate::host_app::lookup(session);
        let session = session.map(|s| format!("HC_SESSION={s} ")).unwrap_or_default();
        format!(
            "sh -c '{lookup}[ -x \"$p\" ] || {{ echo \"{NOT_HERE}\" >&2; exit 127; }}; {session}exec \"$p\" connect'"
        )
    };
    let options = ["BatchMode=yes", "ConnectTimeout=10", "ServerAliveInterval=15", "ServerAliveCountMax=4"];
    let mut cmd = tokio::process::Command::from(to.command(paths, &options, &remote)?);
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    Ok(cmd)
}

/// What the pipe's line says when there is no hc there.
const NOT_HERE: &str = "herdr-core is not installed here";

pub(crate) fn unreachable(to: Reach, why: &str) -> RpcError {
    let target = to.target;
    let hint = match to.via {
        true => format!("check that `{target} 'echo ok'` prints ok without asking anything"),
        false => format!("check that `ssh {target}` logs in without a password prompt (keys or an agent)"),
    };
    RpcError::new("unreachable", format!("cannot reach {target}: {why}"), hint)
}

/// ssh refused us a login only a person can give (code, password, key).
pub(crate) fn wants_login(err: &str) -> bool {
    // Too many keys offered (sshd's MaxAuthTries) fails auth the same way; retrying fast gets banned.
    err.contains("Too many authentication failures")
        || err.contains("Permission denied")
            && ["publickey", "keyboard-interactive", "password"].iter().any(|k| err.contains(k))
}

/// An open pipe to the core there, past its hello.
pub struct Dialed {
    pub child: tokio::process::Child,
    pub stdin: tokio::process::ChildStdin,
    /// Framed from here on (when dialed framed); may hold bytes already read.
    pub stdout: BufReader<tokio::process::ChildStdout>,
    pub stderr: tokio::process::ChildStderr,
    pub hello: Value,
}

/// Dials, says hello and hangs up: the other core's hello, or why not.
pub async fn hello(paths: &crate::paths::Paths, to: Reach<'_>, session: Option<&str>) -> Result<Value, RpcError> {
    Ok(dial(paths, to, session, json!({})).await?.hello)
}

/// Dials and says hello, with `hello` added to its params (`framed`, who we are).
pub async fn dial(
    paths: &crate::paths::Paths,
    to: Reach<'_>,
    session: Option<&str>,
    hello: Value,
) -> Result<Dialed, RpcError> {
    let mut probe_windows = false;
    match dial_once(paths, to, session, hello.clone(), is_windows(to.target), &mut probe_windows).await {
        Err(e) if probe_windows => match dial_once(paths, to, session, hello, true, &mut probe_windows).await {
            Err(_) if !is_windows(to.target) => Err(e),
            result => result,
        },
        other => other,
    }
}

async fn dial_once(
    paths: &crate::paths::Paths,
    to: Reach<'_>,
    session: Option<&str>,
    hello: Value,
    windows: bool,
    probe_windows: &mut bool,
) -> Result<Dialed, RpcError> {
    let target = to.target;
    let mut child =
        pipe(paths, to, session, windows)?.spawn().map_err(|e| unreachable(to, &format!("cannot run it: {e}")))?;
    let (mut stdin, stdout, mut stderr) =
        (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let mut params = json!({"generation": crate::api::GENERATION});
    params.as_object_mut().unwrap().extend(hello.as_object().cloned().unwrap_or_default());
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": params});
    let _ = stdin.write_all(format!("{req}\n").as_bytes()).await;
    // A login may print a banner first: the reply is the first line that is one.
    let mut lines = BufReader::new(stdout);
    let reply = async {
        let mut line = String::new();
        loop {
            line.clear();
            match lines.read_line(&mut line).await {
                Ok(1..) => match serde_json::from_str::<Value>(&line) {
                    Ok(reply) if reply["id"] == 1 => return Some(reply),
                    _ => continue,
                },
                _ => return None,
            }
        }
    };
    let reply = tokio::time::timeout(Duration::from_secs(20), reply).await;
    let reply = match reply {
        Err(_) => return Err(unreachable(to, "no answer within 20 s")),
        Ok(Some(reply)) => reply,
        Ok(None) => {
            // Bounded: something it started may hold stderr open, and a dial
            // that never ends leaves the machine "connecting" for good.
            let mut err = String::new();
            let status = tokio::time::timeout(Duration::from_secs(5), async {
                let _ = stderr.read_to_string(&mut err).await;
                child.wait().await.ok().and_then(|s| s.code())
            })
            .await
            .ok()
            .flatten();
            if !windows {
                // Windows may find Git's sh but fail in its shim or mangle
                // the script's quoting. Only our marker proves the script ran.
                *probe_windows = status != Some(255) && !err.contains(NOT_HERE) && !wants_login(&err);
            }
            let missing_windows = windows && err.contains(NOT_HERE);
            if missing_windows && !is_windows(target) {
                WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).push(target.to_string());
            }
            // Some connection wrappers collapse all remote failures to exit code 1.
            if status == Some(127) || err.contains(NOT_HERE) {
                return Err(RpcError::new(
                    "hc_missing",
                    format!("hc is not installed on {target}"),
                    crate::hints::Hint::AddToInstall(&to.add()).say(),
                ));
            }
            if wants_login(&err) {
                if cfg!(windows) && !to.via {
                    return Err(RpcError::new(
                        "needs_login",
                        format!("SSH authentication to {target} failed"),
                        format!("check that `ssh {target}` logs in without a password prompt (keys or an agent)"),
                    ));
                }
                return Err(RpcError::new(
                    "needs_login",
                    format!("{target} wants a login typed by a person (a password or a code)"),
                    crate::hints::Hint::AddToLogin(&to.add()).say(),
                ));
            }
            let why = err.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("the connection closed");
            return Err(unreachable(to, why.trim()));
        }
    };
    if windows && !is_windows(target) {
        WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).push(target.to_string());
    }
    match reply.get("error") {
        Some(e) if e["data"]["kind"] == "unsupported_generation" => Err(RpcError::new(
            "incompatible",
            format!("hc on {target} speaks another protocol generation"),
            crate::hints::Hint::AddToUpdate(&to.add()).say(),
        )),
        Some(e) => Err(RpcError::from_json(e)),
        None => Ok(Dialed { child, stdin, stdout: lines, stderr, hello: reply["result"].clone() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_comes_from_the_target_host() {
        let default_name = |target| super::default_name(target, |_| false);
        assert_eq!(default_name("rohan").as_deref(), Some("rohan"));
        assert_eq!(default_name("can@Rohan.lan").as_deref(), Some("rohan"));
        assert_eq!(default_name("ssh://can@rohan:2222").as_deref(), Some("rohan"));
        assert_eq!(ssh_target("can@10.0.0.7:4396".into()), "ssh://can@10.0.0.7:4396");
        assert_eq!(ssh_target("rohan:2222".into()), "ssh://rohan:2222");
        for unchanged in ["rohan", "can@rohan", "ssh://can@rohan:2222", "can@fe80::1", "[::1]:22x", "can@rohan:"] {
            assert_eq!(ssh_target(unchanged.into()), unchanged);
        }
        assert_eq!(default_name("root@10.0.0.7").as_deref(), Some("10.0.0.7"));
        assert_eq!(default_name("[::1]"), None);
        assert_eq!(default_name(&format!("{}-extra.example.com", "a".repeat(31))), Some("a".repeat(31)));
        assert_eq!(super::default_name("rohan", |name| name == "rohan"), Some("rohan-2".into()));
        let ssh = |target| Reach { target, via: false };
        assert!(check_target(ssh("-oProxyCommand=x")).is_err() && check_target(ssh("a b")).is_err());
        assert!(check_target(Reach { target: "fly ssh console -C", via: true }).is_ok());
    }

    #[test]
    fn id_shaped_hosts_get_a_free_name() {
        for host in ["t440s", "t14", &format!("t1{}", "b".repeat(30))] {
            let expected = format!("{}-2", &host[..host.len().min(30)]);
            assert_eq!(default_name(host, |_| false), Some(expected));
            assert_eq!(
                default_name(host, |name| name.ends_with("-2")),
                Some(format!("{}-3", &host[..host.len().min(30)]))
            );
        }
        assert_eq!(default_name("t14!", |_| false), None);
    }

    #[test]
    fn a_windows_box_gets_one_line_cmd_and_powershell_read_alike() {
        let paths = crate::paths::Paths::from_env().unwrap();
        let cmd = pipe(&paths, Reach { target: "winbox", via: false }, Some("s1"), true).unwrap();
        let line = cmd.as_std().get_args().last().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            line,
            format!(
                "cmd /d /c \"if exist {WINDOWS_HC} ({WINDOWS_HC} connect --session s1) else (echo {NOT_HERE} 1>&2 & exit /b 127)\""
            )
        );
    }
}
