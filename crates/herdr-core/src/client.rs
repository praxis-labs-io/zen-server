//! Talking to the core from a short-lived process: connect, autostart, one call.

use crate::paths::Paths;
use crate::platform::{self, Stream};
use crate::rpc::RpcError;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

static EXE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Remembers our binary's path at startup. After an update swaps the file,
/// asking the OS again would name the deleted old binary.
pub fn remember_exe() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = EXE.set(exe);
    }
    build_id();
}

/// The package manager this hc came from, or "system package manager" as a
/// compatibility marker when its folder isn't writable. None for a replaceable install.
pub fn installed_by() -> Option<&'static str> {
    let exe = EXE.get().cloned().or_else(|| std::env::current_exe().ok())?;
    installed_by_path(&exe)
}

pub(crate) fn installed_by_path(exe: &std::path::Path) -> Option<&'static str> {
    let path = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    manager_of(&path.to_string_lossy()).or_else(|| (!platform::can_replace(&path)).then_some("system package manager"))
}

fn manager_of(path: &str) -> Option<&'static str> {
    [("/Cellar/", "homebrew"), ("/nix/store/", "nix"), ("/mise/installs/", "mise")]
        .into_iter()
        .find(|(mark, _)| path.contains(mark))
        .map(|(_, manager)| manager)
}

#[cfg(test)]
#[test]
fn the_package_manager_is_read_from_the_path() {
    assert_eq!(manager_of("/opt/homebrew/Cellar/herdr-core/0.2.0/bin/herdr-core"), Some("homebrew"));
    assert_eq!(manager_of("/nix/store/abc-herdr-core/bin/herdr-core"), Some("nix"));
    assert_eq!(manager_of("/home/me/.local/share/mise/installs/herdr-core/0.2.0/herdr-core"), Some("mise"));
    assert_eq!(manager_of("/home/me/.local/bin/herdr-core"), None);
}

/// Which build this process runs: the linker's build id, so a copy of the same
/// bytes is the same build (a lazy filesystem swaps in such a copy under a
/// running core). Elsewhere, or without one: same file, same build. Taken at
/// startup, so an update that swaps the file later doesn't change it.
pub fn build_id() -> String {
    static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BUILD
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            if let Some(id) = running_build_id() {
                return format!("elf:{id}");
            }
            let exe = EXE.get().cloned().or_else(|| std::env::current_exe().ok());
            exe.and_then(|e| std::fs::metadata(e).ok()).map(|m| platform::file_identity(&m)).unwrap_or_default()
        })
        .clone()
}

fn unavailable(message: String) -> RpcError {
    RpcError::new("unavailable", message, "check the core log in the state directory")
}

pub fn connect_existing(paths: &Paths) -> Option<Stream> {
    platform::connect(&paths.socket).ok()
}

/// Connects to this session's core, starting it if nobody is listening.
pub fn connect_or_start(paths: &Paths) -> Result<Stream, RpcError> {
    connect_starting(paths, false)
}

pub fn connect_or_start_explicit(paths: &Paths) -> Result<Stream, RpcError> {
    connect_starting(paths, true)
}

fn connect_starting(paths: &Paths, explicit: bool) -> Result<Stream, RpcError> {
    match platform::connect(&paths.socket) {
        Ok(stream) => return Ok(stream),
        Err(e) => {
            if let Some(error) = platform::connect_error(&e, false) {
                return Err(error);
            }
        }
    }
    if let Some(err) = listening_elsewhere(paths) {
        return Err(err);
    }
    platform::may_autostart(explicit)?;
    paths.create_dirs().map_err(cannot_start)?;
    let start = Instant::now();
    loop {
        let waited = start.elapsed();
        let late = match StartClaim::take(paths).map_err(cannot_start)? {
            Claim::Ours(claim) => return claim.launch(paths),
            Claim::Launching => waited > 2 * LAUNCH_WAIT,
            Claim::Running(age) => waited.min(age) > START_WAIT,
        };
        if let Ok(stream) = platform::connect(&paths.socket) {
            return Ok(stream);
        }
        if let Some(err) = listening_elsewhere(paths) {
            return Err(err);
        }
        if late {
            return Err(unavailable(format!("core did not stop or start within {} s", waited.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn cannot_start(error: std::io::Error) -> RpcError {
    unavailable(format!("cannot start core: {error}"))
}

/// Longer than any launch: launchd has 10 s to start the job and 10 s to hand over, then the core has START_WAIT.
const LAUNCH_WAIT: Duration = Duration::from_secs(40);

/// Who may launch this session's core.
pub(crate) enum Claim {
    Ours(StartClaim),
    /// Another process has the claim.
    Launching,
    /// A core answers, or one runs or is still stopping: how long ago it took core.lock.
    Running(Duration),
}

/// The right to launch this session's core, held by one process at a time. The OS ends it with that process.
/// start.lock is the launcher's, and its age the launch's. claim.lock is held to decide who launches, and for the whole
/// launch by a caller that passed over one older than LAUNCH_WAIT, so no one else decides meanwhile.
pub(crate) struct StartClaim {
    held: File,
    core: File,
}

fn lock_file(paths: &Paths, name: &str) -> std::io::Result<File> {
    std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(paths.state.join(name))
}

/// After the clock is set back, how far ahead the lock's time is: a small step keeps a new claim new, and a large one
/// can't keep a claim that hangs.
fn age(lock: &File) -> std::io::Result<Duration> {
    Ok(lock.metadata()?.modified()?.elapsed().unwrap_or_else(|ahead| ahead.duration()))
}

impl StartClaim {
    /// Never waits.
    pub(crate) fn take(paths: &Paths) -> std::io::Result<Claim> {
        let (claim, start) = (lock_file(paths, "claim.lock")?, lock_file(paths, "start.lock")?);
        if !platform::try_lock(&claim) {
            return Ok(Claim::Launching);
        }
        let first = platform::try_lock(&start);
        if !first && age(&start)? <= LAUNCH_WAIT {
            return Ok(Claim::Launching);
        }
        let core = lock_file(paths, "core.lock")?;
        if !platform::try_lock(&core) || connect_existing(paths).is_some() {
            return Ok(Claim::Running(age(&core)?));
        }
        if first {
            start.set_modified(SystemTime::now())?;
        }
        Ok(Claim::Ours(StartClaim { held: if first { start } else { claim }, core }))
    }

    /// Starts a core with this process's environment. The claim lasts until that core answers or ends.
    pub(crate) fn launch(self, paths: &Paths) -> Result<Stream, RpcError> {
        let StartClaim { held: _held, core } = self;
        core.set_len(0).map_err(cannot_start)?;
        drop(core);
        spawn_detached(paths, &["serve"], "core.log").map_err(cannot_start)?;
        wait_for_socket(&paths.socket, "core", || core_ended(paths)).map_err(unavailable)
    }
}

/// serve writes its socket's path into core.lock once it holds it, so a path in a free lock is from a core that ended.
fn core_ended(paths: &Paths) -> bool {
    lock_file(paths, "core.lock")
        .is_ok_and(|core| core.metadata().is_ok_and(|m| m.len() > 0) && platform::try_lock(&core))
}

/// Alone, because a program another test starts holds a copy of each lock open here until its exec.
#[cfg(test)]
#[test]
fn one_process_launches_and_one_more_once_its_claim_is_overdue() {
    if !crate::test_alone("client::one_process_launches_and_one_more_once_its_claim_is_overdue") {
        return;
    }
    let state = crate::test_tmp().join(format!("hc-claim-{}", platform::random_hex()));
    let at = |name: &str| state.join(name);
    let paths = Paths { socket: at("s"), holder_socket: at("h"), config: at("c"), state: state.clone() };
    std::fs::create_dir_all(&state).unwrap();
    let take = || StartClaim::take(&paths).unwrap();
    let ago = |time| SystemTime::now() - time;
    lock_file(&paths, "start.lock").unwrap().set_modified(ago(LAUNCH_WAIT * 2)).unwrap();
    let Claim::Ours(StartClaim { held: hung, core }) = take() else { panic!("nobody else starts a core") };
    assert!(matches!(take(), Claim::Launching), "a new claim is not as old as the launch before it");

    hung.set_modified(SystemTime::now() + LAUNCH_WAIT / 2).unwrap();
    assert!(matches!(take(), Claim::Launching), "a clock set back a little does not make a new claim overdue");
    hung.set_modified(SystemTime::now() + LAUNCH_WAIT * 2).unwrap();
    assert!(matches!(take(), Claim::Running(_)), "a clock set back far does not keep a claim that hangs");

    hung.set_modified(ago(LAUNCH_WAIT * 2)).unwrap();
    core.set_modified(ago(START_WAIT * 2)).unwrap();
    assert!(matches!(take(), Claim::Running(age) if age > START_WAIT), "core.lock still admits one core");
    core.set_modified(ago(Duration::ZERO)).unwrap();
    assert!(matches!(take(), Claim::Running(age) if age < START_WAIT), "a core that just started has time left");
    drop(core);

    let Claim::Ours(StartClaim { held: second, core }) = take() else { panic!("the first launch hangs") };
    drop(core);
    assert!(matches!(take(), Claim::Launching), "one caller at a time passes over a launch that hangs");
    drop(hung);
    assert!(matches!(take(), Claim::Launching), "also once the hung process ended");
    drop(second);
    assert!(matches!(take(), Claim::Ours(_)));
    std::fs::remove_dir_all(state).unwrap();
}

pub fn require_existing(paths: &Paths) -> Result<Stream, RpcError> {
    platform::connect(&paths.socket)
        .map_err(|e| platform::connect_error(&e, true).unwrap_or_else(|| unavailable(e.to_string())))
}

/// This session's core runs, but on a socket this env doesn't point at.
fn listening_elsewhere(paths: &Paths) -> Option<RpcError> {
    let actual = std::path::PathBuf::from(std::fs::read_to_string(paths.state.join("core.lock")).ok()?);
    if actual == paths.socket || platform::connect(&actual).is_err() {
        return None;
    }
    Some(RpcError::new(
        "unavailable",
        format!("the core listens at {}, but this shell looks at {}", actual.display(), paths.socket.display()),
        "XDG_RUNTIME_DIR or HC_SOCKET differs from where the core started; set HC_SOCKET to the first path",
    ))
}

#[cfg(target_os = "linux")]
fn running_build_id() -> Option<String> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open("/proc/self/exe").ok()?.take(64 << 10).read_to_end(&mut head).ok()?;
    elf_build_id(&head)
}

/// The GNU build-id note of a 64-bit little-endian ELF, from its first bytes.
#[cfg(target_os = "linux")]
fn elf_build_id(elf: &[u8]) -> Option<String> {
    let int = |at: usize, len: usize| {
        let bytes = elf.get(at..at.checked_add(len)?)?;
        Some(bytes.iter().rev().fold(0usize, |n, &b| n << 8 | b as usize))
    };
    if elf.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (table, size) = (int(0x20, 8)?, int(0x36, 2)?);
    (0..int(0x38, 2)?).find_map(|i| {
        let header = table.checked_add(i.checked_mul(size)?)?;
        if int(header, 4)? != 4 {
            return None; // not PT_NOTE
        }
        let mut at = int(header + 8, 8)?;
        let end = at.checked_add(int(header + 0x20, 8)?)?;
        while at.checked_add(12)? <= end {
            let (name, desc, kind) = (int(at, 4)?, int(at + 4, 4)?, int(at + 8, 4)?);
            let desc_at = (at + 12).checked_add(name.next_multiple_of(4))?;
            if kind == 3 && elf.get(at + 12..at + 12 + name)? == b"GNU\0" {
                let id = elf.get(desc_at..desc_at.checked_add(desc)?)?;
                return Some(id.iter().map(|b| format!("{b:02x}")).collect());
            }
            at = desc_at.checked_add(desc.next_multiple_of(4))?;
        }
        None
    })
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn the_build_is_named_by_the_linkers_build_id() {
    let elf = std::fs::read("/proc/self/exe").unwrap();
    let id = elf_build_id(&elf).expect("the linker stamps a build id");
    assert_eq!(build_id(), format!("elf:{id}"));
    let note = elf.windows(16).position(|w| w[12..] == *b"GNU\0" && w[8..12] == [3, 0, 0, 0]).unwrap() + 16;
    assert_eq!(id.len() / 2, elf[note - 12] as usize);
    assert_eq!(&id[..2], format!("{:02x}", elf[note]));
    assert_eq!(elf_build_id(b"#!/bin/sh\n"), None);
}

/// Starts `herdr-core <args>` on its own (Linux: as a user service), logging
/// to the state dir.
pub fn spawn_detached(paths: &Paths, args: &[&str], log: &str) -> std::io::Result<()> {
    paths.create_dirs()?;
    let log = paths.state.join(log);
    let exe = EXE.get().cloned().map_or_else(std::env::current_exe, Ok)?;
    let exe = if args.first() == Some(&"serve") { platform::core_executable(&exe) } else { exe };
    let mut cmd = Command::new(exe);
    if args.first() == Some(&"serve") {
        platform::core_environment(&mut cmd, &paths.state);
    }
    // A core or holder started from inside a terminal is not that terminal's:
    // ending the terminal must not end them.
    cmd.args(args).env_remove(crate::sweep::VAR).env_remove(crate::resume::TOKEN).env(crate::sweep::RUNTIME, "1");
    #[cfg(target_os = "linux")]
    if let Some(started) = platform::systemd::spawn(&cmd, &log) {
        return started;
    }
    if platform::spawn_core_job(&mut cmd, &log) {
        return Ok(());
    }
    let log = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
    platform::spawn_detached(cmd, log)
}

/// How long a starting core or holder may take to answer. A busy machine (or
/// one right after an update) can need well over 5 s; giving up early reports
/// a failure while the program is still coming up.
const START_WAIT: Duration = Duration::from_secs(15);

pub fn wait_for_socket(path: &std::path::Path, what: &str, ended: impl Fn() -> bool) -> Result<Stream, String> {
    let start = Instant::now();
    loop {
        if let Ok(stream) = platform::connect(path) {
            return Ok(stream);
        }
        if ended() {
            return Err(format!("{what} ended before it answered"));
        }
        if start.elapsed() > START_WAIT {
            return Err(format!("{what} did not start within {} s", START_WAIT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

const CLOSED: &str = "the core closed the connection";

/// A call the core cut off: if a core answers again soon it was a restart
/// (an update, usually) and the command can simply run again.
pub fn explain_closed(paths: &Paths, err: RpcError) -> RpcError {
    if err.message != CLOSED {
        return err;
    }
    // A loaded machine can take seconds to bring the new core up (seen on CI
    // at over 3 s); only a core that really stopped waits this out.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if connect_existing(paths).is_some() {
            return RpcError::new(
                "unavailable",
                "the core restarted while this ran (an update?)",
                "run the command again; terminals kept running",
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    RpcError::new(
        "unavailable",
        "the core stopped while this ran",
        "run the command again to start it; see core.log in the state directory if it keeps stopping",
    )
}

/// One plain-mode call. Returns the result, the core's error, or `unavailable`.
pub fn call(stream: &Stream, method: &str, params: Value) -> Result<Value, RpcError> {
    let lost = |e: std::io::Error| unavailable(format!("lost the core: {e}"));
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    (&*stream).write_all(format!("{req}\n").as_bytes()).map_err(lost)?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).map_err(lost)?;
    if line.is_empty() {
        return Err(unavailable(CLOSED.into()));
    }
    let reply: Value = serde_json::from_str(&line).map_err(|e| unavailable(e.to_string()))?;
    match reply.get("error") {
        Some(err) => Err(RpcError::from_json(err)),
        None => Ok(reply["result"].clone()),
    }
}

/// The hc terminal we run in, if it belongs to the core we talk to: its id
/// means nothing to another session's core.
pub fn terminal_id() -> Option<String> {
    let own_core = std::env::var_os("HC_TERMINAL_SOCKET")
        .is_none_or(|s| Paths::from_env().is_ok_and(|p| p.socket.as_os_str() == s));
    std::env::var("HC_TERMINAL_ID").ok().filter(|_| own_core)
}
