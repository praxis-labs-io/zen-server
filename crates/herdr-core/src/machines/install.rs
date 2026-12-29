//! Putting this server on another machine: `machine add --install` and `machine update`.

use super::{Reach, WINDOWS, WINDOWS_HC, check_target, unreachable};
use crate::addr::check_name;
use crate::rpc::RpcError;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// `uname -sm` as this binary names platforms: `linux x86_64`, `macos aarch64`.
fn platform(uname: &str) -> String {
    let mut words = uname.split_whitespace();
    let os = match words.next() {
        Some("Linux") => "linux",
        Some("Darwin") => "macos",
        Some(os) if os.starts_with("MINGW") || os.starts_with("MSYS") => "windows",
        other => other.unwrap_or("?"),
    };
    let arch = match words.next() {
        Some("arm64" | "aarch64") => "aarch64",
        Some("x86_64" | "amd64") => "x86_64",
        other => other.unwrap_or("?"),
    };
    format!("{os} {arch}")
}

/// Runs `command` there as its login shell takes it (riding the shared
/// login), feeding it `input`: the last line it printed.
fn run_there(paths: &crate::paths::Paths, to: Reach, command: &str, input: &[u8]) -> Result<String, RpcError> {
    let out = install_output(paths, to, command, input, "nothing was changed there")?;
    Ok(last_line(&out.stdout))
}

fn install_output(
    paths: &crate::paths::Paths,
    to: Reach,
    command: &str,
    input: &[u8],
    hint: &str,
) -> Result<Output, RpcError> {
    let out = run_raw(paths, to, command, input)?;
    if !out.status.success() {
        return Err(RpcError::new("install_failed", format!("on {}: {}", to.target, last_line(&out.stderr)), hint));
    }
    Ok(out)
}

fn last_line(b: &[u8]) -> String {
    String::from_utf8_lossy(b).lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default().trim().to_string()
}

fn run_raw(paths: &crate::paths::Paths, to: Reach, command: &str, input: &[u8]) -> Result<Output, RpcError> {
    use std::io::Write;
    let mut cmd = to.command(paths, &["BatchMode=yes", "ConnectTimeout=10"], command)?;
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| unreachable(to, &format!("cannot run it: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped");
    let input = input.to_vec();
    let feeder = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().map_err(|e| unreachable(to, &e.to_string()))?;
    let _ = feeder.join();
    Ok(out)
}

/// Copies this very hc to `target` (same OS and CPU only), swaps it in at
/// ~/.local/bin/herdr-core (adding `hc` beside it only if there is none),
/// and restarts hc there in `session`, so terminals there keep running.
pub fn install(paths: &crate::paths::Paths, to: Reach, session: Option<&str>) -> Result<Installed, RpcError> {
    check_target(to)?;
    let target = to.target;
    if let Some(s) = session {
        check_name(s)?;
    }
    let here = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    let probe = run_raw(paths, to, "uname -sm", b"")?;
    let there = platform(&last_line(&probe.stdout));
    let windows = if probe.status.success() {
        there.starts_with("windows ")
    } else {
        let native = run_raw(paths, to, "cmd /d /c \"echo herdr-core-windows\"", b"")?;
        native.status.success() && last_line(&native.stdout) == "herdr-core-windows"
    };
    if windows {
        if to.via {
            return Err(RpcError::new(
                "install_failed",
                format!("{target} runs Windows"),
                crate::hints::Hint::InstallYourself.say(),
            ));
        }
        WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).push(target.to_string());
        return install_windows(paths, target, session).map(Installed::from);
    }
    if !probe.status.success() {
        return Err(RpcError::new(
            "install_failed",
            format!("on {target}: {}", last_line(&probe.stderr)),
            "nothing was changed there",
        ));
    }
    if (there.starts_with("macos ") || there.starts_with("linux "))
        && let Some(check) = crate::host_app::serves_from_app(session)
    {
        let out = run_raw(paths, to, &check, b"")?;
        crate::host_app::not_app(target, out.status.code(), &last_line(&out.stdout), &last_line(&out.stderr))?;
    }
    let scratch = crate::releases::Scratch::new()?;
    let current = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|e| RpcError::internal(format!("cannot find this hc: {e}")))?;
    let session = session.map(|s| format!("HC_SESSION={s} ")).unwrap_or_default();
    let name = crate::brand::EXECUTABLE;
    let alias = match crate::brand::ALIAS {
        "" => String::new(),
        a => format!("command -v {a} > /dev/null 2>&1 || [ -e $d/{a} ] || ln -s {name} $d/{a}; "),
    };
    if let Some(arch) = there.strip_prefix("linux ")
        && let Some(payloads) = crate::host_app::linux_payloads(&current)
    {
        if !matches!(arch, "aarch64" | "x86_64") {
            return Err(RpcError::new(
                "install_failed",
                format!("{target} reports unsupported platform {there}"),
                "nothing was changed there",
            ));
        }
        let payload = payloads.join(arch);
        let (tar, n, has_cli) = pack_linux_payload(target, &there, &payload, &scratch.0)?;
        let setup = AGENT_SETUP;
        let cli = crate::brand::AGENT_CLI;
        let script = format!(
            "set -e; d=$HOME/.local/bin; mkdir -p \"$d\"; \
             t=$(mktemp -d \"$d/.install.XXXXXXXX\"); cleanup() {{ rm -rf \"$t\"; }}; trap cleanup EXIT; \
             p=$t/p; mkdir \"$p\"; \
             head -c {n} > \"$t/p.tar\"; [ $(($(wc -c < \"$t/p.tar\"))) -eq {n} ] || {{ echo \"the copy arrived incomplete\" >&2; exit 3; }}; \
             tar -xf \"$t/p.tar\" -C \"$p\"; chmod 755 \"$p/{name}\"; \
             \"$p/{name}\" --version > /dev/null || {{ echo \"this server does not run there\" >&2; exit 4; }}; \
             if [ -f \"$p/{cli}\" ]; then chmod 755 \"$p/{cli}\"; \
             if [ -d \"$p/{setup}\" ]; then rm -rf \"$d/{setup}\"; mv \"$p/{setup}\" \"$d/\"; fi; \
             mv -f \"$p/{cli}\" \"$d/\"; fi; \
             mv -f \"$p/{name}\" \"$d/\"; {alias}\
             {session}\"$d/{name}\" server restart > /dev/null; \
             tic=$(command -v tic || :); \
             {session}\"$d/{name}\" exec --timeout 15 sh \"$p/{INSTALL_RESOURCES}\" \"$p\" \"$d/{name}\" \"$tic\"; \
             {session}\"$d/{name}\" --json server status; \"$d/{name}\" --version"
        );
        let out = install_output(
            paths,
            to,
            &format!("sh -c '{script}'"),
            &std::fs::read(&tar).map_err(internal)?,
            "check the files and server on the target before retrying",
        )?;
        for warning in String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|line| matches!(*line, TIC_FAILED | EXECUTABLE_CHECK_UNAVAILABLE))
        {
            eprintln!("warning: {warning} on {target}");
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut parts = stdout.split('\0').skip(1);
        let expected = parts.next();
        let terminfo = parts.next().filter(|path| !path.is_empty());
        let status = parts.next().and_then(|rest| rest.lines().next());
        let failure = |why| {
            RpcError::new(
                "install_failed",
                format!("on {target}: {why}"),
                "check the server on the target before retrying",
            )
        };
        let status: serde_json::Value = status
            .and_then(|line| serde_json::from_str(line).ok())
            .ok_or_else(|| failure("cannot read the restarted server's status"))?;
        if expected.is_none() || status["integration"].as_str() != expected {
            return Err(failure("the restarted server did not report the installed shell integration"));
        }
        if let Some(terminfo) = terminfo
            && status["terminfo"].as_str() != Some(terminfo)
        {
            eprintln!("warning: the restarted server on {target} did not report the compiled terminfo at {terminfo}");
        }
        let version = last_line(&out.stdout);
        let running =
            status["version"].as_str().ok_or_else(|| failure("the restarted server did not report a version"))?;
        let running = match status["build"].as_str() {
            Some(build) => format!("hc {running} (build {build})"),
            None => format!("hc {running}"),
        };
        if running != version {
            return Err(failure("the restarted server is running a different build from the installed file"));
        }
        let setup_failed = if has_cli { agent_setup(paths, to, &session) } else { Vec::new() };
        return Ok(Installed { version, setup_failed });
    }
    // Same OS and CPU: this very hc. Else this version's released build for it.
    let macos = there.starts_with("macos ");
    let bundle = !macos || run_there(paths, to, "id -u", b"")? != "0";
    let bin = if there == here && (bundle || !current.ends_with(crate::brand::bundled_executable())) {
        current
    } else {
        let version = env!("CARGO_PKG_VERSION");
        let not_released = |_| {
            RpcError::new(
                "install_failed",
                format!("{target} is {there}, and hc {version} has no release to download"),
                crate::hints::Hint::InstallYourself.say(),
            )
        };
        let m = crate::releases::manifest(Some(version), &scratch.0).map_err(not_released)?;
        crate::releases::download(&m, &there.replace(' ', "-"), &scratch.0, bundle)?
    };
    let (exe, bundled) = install_payload(&bin, &scratch.0)?;
    let n = exe.len();
    if bundled {
        let app_exe = crate::brand::bundled_executable();
        let script = format!(
            "set -e; d=$HOME/.local/bin; mkdir -p \"$d\"; t=$(mktemp -d); trap \"rm -rf \\\"$t\\\"\" EXIT; \
             head -c {n} > \"$t/core.tar\"; [ $(wc -c < \"$t/core.tar\") -eq {n} ]; \
             tar -xf \"$t/core.tar\" -C \"$t\"; b=\"$t/{app_exe}\"; \
             \"$b\" --hc-install-bundle \"$b\" \"$d/{name}\"; \
             {session}\"$d/{name}\" server restart > /dev/null; \"$d/{name}\" --version"
        );
        return run_there(paths, to, &format!("sh -c '{script}'"), &exe).map(Installed::from);
    }
    let guard = if macos {
        &format!(
            "case $(readlink \"$d/{name}\" || true) in */Contents/MacOS/{name}) \
         echo \"a bundled remote core needs a complete bundle; run hc update on that machine\" >&2; exit 5;; esac; "
        )
    } else {
        ""
    };
    // Into a temp file beside the target, checked whole and running, then swapped.
    let script = format!(
        "set -e; d=$HOME/.local/bin; mkdir -p $d; {guard}rm -f $d/.{name}.new.*; t=$d/.{name}.new.$$; \
         head -c {n} > $t; [ $(($(wc -c < $t))) -eq {n} ] || {{ rm -f $t; echo \"the copy arrived incomplete\" >&2; exit 3; }}; \
         chmod 755 $t; $t --version > /dev/null || {{ rm -f $t; echo \"this hc does not run there\" >&2; exit 4; }}; \
         mv -f $t $d/{name}; {alias}\
         {session}$d/{name} server restart > /dev/null; $d/{name} --version"
    );
    run_there(paths, to, &format!("sh -c '{script}'"), &exe).map(Installed::from)
}

/// What an install left there.
pub struct Installed {
    /// What the installed server says it is.
    pub version: String,
    /// Each `zen setup <agent>` that failed there, with its last error line.
    pub setup_failed: Vec<String>,
}

impl From<String> for Installed {
    fn from(version: String) -> Self {
        Installed { version, setup_failed: Vec::new() }
    }
}

const SETUP_AGENTS: [&str; 2] = ["claude", "pi"];
const SETUP_LIMIT: Duration = Duration::from_secs(15);
const SETUP_EXEC_LIMIT: Duration = Duration::from_secs(10);

fn agent_setup(paths: &crate::paths::Paths, to: Reach, session: &str) -> Vec<String> {
    let name = crate::brand::AGENT_CLI;
    let server = crate::brand::EXECUTABLE;
    let seconds = SETUP_EXEC_LIMIT.as_secs();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
    SETUP_AGENTS
        .into_iter()
        .filter_map(|agent| {
            let output = runtime.as_ref().map_err(ToString::to_string).and_then(|runtime| {
                let command = format!(
                    "sh -c '{session}exec \"$HOME/.local/bin/{server}\" exec --timeout {seconds} \"$HOME/.local/bin/{name}\" setup {agent} --keep-edits'"
                );
                let cmd =
                    to.command(paths, &["BatchMode=yes", "ConnectTimeout=10"], &command).map_err(|e| e.message)?;
                runtime.block_on(setup_output(cmd, SETUP_LIMIT))
            });
            let why = match output {
                Ok(out) => {
                    eprint!("{}", String::from_utf8_lossy(&out.stdout));
                    if out.status.success() {
                        return None;
                    }
                    let line = last_line(&out.stderr);
                    if line.is_empty() { out.status.to_string() } else { line }
                }
                Err(e) => e,
            };
            Some(format!("{name} setup {agent} failed on {}: {why}", to.target))
        })
        .collect()
}

async fn setup_output(command: Command, limit: Duration) -> Result<Output, String> {
    let mut cmd = tokio::process::Command::from(command);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    crate::platform::exec_group(&mut cmd);
    let child = cmd.spawn().map_err(|e| e.to_string())?;
    let group = crate::platform::ExecGroup::new(&child).map_err(|e| e.to_string())?;
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(out) => out.map_err(|e| e.to_string()),
        Err(_) => {
            group.kill();
            Err("timed out".into())
        }
    }
}

/// Where a Linux payload keeps ghostty's `xterm-ghostty` terminfo source, `infocmp -x` text.
const TERMINFO_SOURCE: &str = "terminfo/xterm-ghostty.terminfo";
const TIC_FAILED: &str = "tic could not compile xterm-ghostty";
const EXECUTABLE_CHECK_UNAVAILABLE: &str = "could not compare the running server's executable with the installed file";
const INSTALL_RESOURCES: &str = "install-resources.sh";

/// The folder `zen setup` reads the agents' skill and hooks from, beside `zen`.
const AGENT_SETUP: &str = "ZenTerm_AgentSetup.bundle";

fn internal(e: std::io::Error) -> RpcError {
    RpcError::internal(e.to_string())
}

fn pack_linux_payload(
    target: &str,
    there: &str,
    payload: &Path,
    scratch: &Path,
) -> Result<(PathBuf, usize, bool), RpcError> {
    let name = crate::brand::EXECUTABLE;
    let required = [name, "shell-integration", TERMINFO_SOURCE];
    let missing = required.into_iter().find(|f| !payload.join(f).exists());
    if let Some(missing) = missing {
        return Err(RpcError::new(
            "install_failed",
            format!(
                "{target} is {there}, and this app carries no server for it: no {}",
                payload.join(missing).display()
            ),
            "nothing was changed there",
        ));
    }
    let tar = scratch.join("linux-payload.tar");
    let mut pack = std::process::Command::new("tar");
    pack.arg("-cf").arg(&tar).arg("-C").arg(payload).args(required).env("COPYFILE_DISABLE", "1");
    let data = crate::brand::DATA_DIR;
    let resources = format!(
        "set -e
if [ -d /proc/self ]; then
    result=0
    cmp -s \"$2\" \"/proc/$PPID/exe\" 2>/dev/null || result=$?
    case $result in
        0) ;;
        1) echo 'the restarted server is running a different executable from the installed file' >&2; exit 1 ;;
        *) echo \"{EXECUTABLE_CHECK_UNAVAILABLE}\" >&2 ;;
    esac
fi
s=${{XDG_DATA_HOME:-$HOME/.local/share}}/{data}
mkdir -p \"$s\"
q=$(mktemp -d \"$s/.install.XXXXXXXX\")
cleanup() {{ rm -rf \"$q\"; }}
trap cleanup EXIT
cp -R \"$1/shell-integration\" \"$q/\"
rm -rf \"$s/shell-integration\"
mv \"$q/shell-integration\" \"$s/\"
printf '\\000%s\\000' \"$s\"
tic=${{3:-tic}}
if command -v \"$tic\" > /dev/null 2>&1; then
    if \"$tic\" -x -o \"$HOME/.terminfo\" \"$1/{TERMINFO_SOURCE}\" > /dev/null 2>&1; then
        printf '%s' \"$HOME/.terminfo\"
    else
        echo '{TIC_FAILED}' >&2
    fi
fi
printf '\\000'"
    );
    std::fs::write(scratch.join(INSTALL_RESOURCES), resources).map_err(internal)?;
    let cli = crate::brand::AGENT_CLI;
    let compressed = payload.join(format!("{cli}.gz"));
    let expand_error = |why: &dyn std::fmt::Display| {
        RpcError::new(
            "install_failed",
            format!("cannot expand {}: {why}", compressed.display()),
            "nothing was changed there",
        )
    };
    let has_cli = compressed.try_exists().map_err(|e| expand_error(&e))?;
    if has_cli {
        let staged = scratch.join(cli);
        let file = std::fs::File::create(&staged).map_err(|e| expand_error(&e))?;
        let expanded = std::process::Command::new("gzip")
            .arg("-dc")
            .arg(&compressed)
            .stdout(file)
            .output()
            .map_err(|e| expand_error(&e))?;
        if !expanded.status.success() {
            return Err(expand_error(&last_line(&expanded.stderr)));
        }
        crate::platform::make_executable(&staged).map_err(|e| expand_error(&e))?;
        if payload.join(AGENT_SETUP).is_dir() {
            pack.arg(AGENT_SETUP);
        }
        pack.arg("-C").arg(scratch).arg(cli);
    }
    pack.arg("-C").arg(scratch).arg(INSTALL_RESOURCES);
    let packed = pack.status().map_err(internal)?;
    if !packed.success() {
        return Err(RpcError::internal(format!("cannot pack {}", payload.display())));
    }
    let n = std::fs::metadata(&tar).map_err(internal)?.len() as usize;
    Ok((tar, n, has_cli))
}

fn install_payload(bin: &Path, scratch: &Path) -> Result<(Vec<u8>, bool), RpcError> {
    let bundled = bin.ends_with(crate::brand::bundled_executable());
    let path = if bundled {
        let root = bin.parent().unwrap().parent().unwrap().parent().unwrap();
        let archive = scratch.join("core-bundle.tar");
        let status = std::process::Command::new("tar")
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(root.parent().unwrap())
            .arg(crate::brand::app())
            .env("COPYFILE_DISABLE", "1")
            .status()
            .map_err(|e| RpcError::internal(e.to_string()))?;
        if !status.success() {
            return Err(RpcError::internal("cannot pack the core bundle"));
        }
        archive
    } else {
        bin.to_path_buf()
    };
    let bytes = std::fs::read(path).map_err(|e| RpcError::internal(e.to_string()))?;
    Ok((bytes, bundled))
}

/// Windows there: this version's release zip and the installer go to its
/// home folder, and the installer runs from them (no download there). It
/// swaps an hc already there the planned way, so its terminals keep running.
fn install_windows(paths: &crate::paths::Paths, target: &str, session: Option<&str>) -> Result<String, RpcError> {
    let scratch = crate::releases::Scratch::new()?;
    let version = env!("CARGO_PKG_VERSION");
    let m = crate::releases::manifest(Some(version), &scratch.0).map_err(|_| {
        RpcError::new(
            "install_failed",
            format!("{target} runs Windows, and hc {version} has no release to download"),
            crate::hints::Hint::InstallYourself.say(),
        )
    })?;
    let zip = crate::releases::fetch(&m, "windows-x86_64", &scratch.0)?;
    let script = scratch.0.join("hc-install.ps1");
    std::fs::write(&script, include_str!("../../../../distribution/install.ps1"))
        .map_err(|e| RpcError::internal(e.to_string()))?;
    std::fs::copy(&zip, scratch.0.join("hc-install.zip")).map_err(|e| RpcError::internal(e.to_string()))?;
    let mut scp = std::process::Command::new("scp");
    scp.arg("-q");
    #[cfg(unix)]
    scp.arg("-o")
        .arg(format!("ControlPath={}", super::control_path(paths, target).display()))
        .args(["-o", "ControlMaster=no"]);
    scp.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
    scp.arg(scratch.0.join("hc-install.zip")).arg(&script).arg(format!("{target}:"));
    let to = Reach { target, via: false };
    let out = scp.output().map_err(|e| unreachable(to, &format!("cannot run scp: {e}")))?;
    if !out.status.success() {
        return Err(RpcError::new(
            "install_failed",
            format!("copying hc to {target}: {}", String::from_utf8_lossy(&out.stderr).trim()),
            "nothing was changed there",
        ));
    }
    // No quotes or $ in it: cmd and PowerShell read it the same.
    let session = session.map(|s| format!(" {s}")).unwrap_or_default();
    run_there(
        paths,
        to,
        &format!("powershell -NoProfile -ExecutionPolicy Bypass -File hc-install.ps1 hc-install.zip{session}"),
        b"",
    )?;
    run_there(paths, to, &format!("{WINDOWS_HC} --version"), b"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_platform_is_named_from_uname() {
        assert_eq!(platform("Darwin arm64"), "macos aarch64");
        assert_eq!(platform("Linux x86_64"), "linux x86_64");
        assert_eq!(platform("MINGW64_NT-10.0 x86_64"), "windows x86_64");
        assert_eq!(platform("MSYS_NT-10.0 x86_64"), "windows x86_64");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_setup_has_a_deadline() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 5"]);
        let result = setup_output(command, Duration::from_millis(50)).await;
        assert_eq!(result.unwrap_err(), "timed out");
    }
}
