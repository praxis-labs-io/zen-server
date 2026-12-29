// Modified by Praxis Labs.
//! What runs in a terminal right now: its foreground process and that
//! process's folder. Raw facts, read about twice a second; clients name and
//! draw programs themselves.

use crate::runtime::Core;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct Foreground {
    /// The foreground process group's leader.
    pub pid: i32,
    /// Its name as the OS has it (`node`, `vim`, `sh`).
    pub name: String,
    pub argv: Vec<String>,
    /// Its working directory now, as the OS resolves it. Empty when Linux denies it.
    pub cwd: String,
    /// Only when `cwd` is empty: the folder the terminal last reported (OSC 7), if it is on this machine and the OS
    /// has not contradicted it. The program's own word: show it, never start anything in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cwd: Option<String>,
    /// It reads a password: canonical input with echo off (Unix).
    #[serde(default)]
    pub password_input: bool,
    /// The terminal's own shell process is in front: not a job, not a `-c` wrapper (Unix). It runs the
    /// terminal's shell argv (`restart_shell`, else config `shell`), blanks aside, or hc knows its name.
    #[serde(default)]
    pub shell: bool,
}

/// The facts about `pid`, if it is still there to read.
#[cfg(target_os = "linux")]
pub fn about(pid: i32) -> Option<Foreground> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim_end().to_string();
    let argv = cmdline_argv(&std::fs::read(format!("/proc/{pid}/cmdline")).ok()?);
    let cwd = observed_cwd(std::fs::read_link(format!("/proc/{pid}/cwd")), &argv)?;
    Some(Foreground { pid, name, argv, cwd, reported_cwd: None, password_input: false, shell: false })
}

// Another user's exited process also denies its folder, but has no command line left.
#[cfg(any(target_os = "linux", test))]
fn observed_cwd(read: std::io::Result<std::path::PathBuf>, argv: &[String]) -> Option<String> {
    match read {
        Ok(path) => Some(path.display().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && !argv.is_empty() => Some(String::new()),
        Err(_) => None,
    }
}

// Each argument ends in a NUL, and an empty one is still an argument: tcsh blanks its `-l`.
#[cfg(any(target_os = "linux", test))]
fn cmdline_argv(cmdline: &[u8]) -> Vec<String> {
    let Some(args) = cmdline.strip_suffix(&[0]).or((!cmdline.is_empty()).then_some(cmdline)) else { return vec![] };
    args.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect()
}

/// A pseudo console has no foreground group: this is the program the
/// platform put in front, with the folder and command line Windows keeps in
/// its memory. None for a 32-bit process, whose own copy of them lives elsewhere.
#[cfg(windows)]
pub fn about(pid: i32) -> Option<Foreground> {
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::Foundation::{HANDLE, UNICODE_STRING};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::*;

    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid as u32) };
    if raw.is_null() {
        return None;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let h = process.as_raw_handle() as HANDLE;
    let mut wow64 = 0;
    if unsafe { IsWow64Process(h, &mut wow64) } == 0 || wow64 != 0 {
        return None;
    }
    let read = |at: *const c_void, into: *mut c_void, len: usize| {
        let mut n = 0;
        unsafe { ReadProcessMemory(h, at, into, len, &mut n) != 0 && n == len }
    };
    fn value<T>(read: impl Fn(*const c_void, *mut c_void, usize) -> bool, at: *const c_void) -> Option<T> {
        let mut v = MaybeUninit::<T>::uninit();
        read(at, v.as_mut_ptr().cast(), size_of::<T>()).then(|| unsafe { v.assume_init() })
    }
    let text = |s: UNICODE_STRING| -> Option<Vec<u16>> {
        let mut buf = vec![0u16; s.Length as usize / 2];
        read(s.Buffer.cast(), buf.as_mut_ptr().cast(), buf.len() * 2).then_some(buf)
    };

    let mut basic: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let size = size_of::<PROCESS_BASIC_INFORMATION>() as u32;
    let status =
        unsafe { NtQueryInformationProcess(h, ProcessBasicInformation, (&raw mut basic).cast(), size, &mut 0) };
    if status != 0 || basic.PebBaseAddress.is_null() {
        return None;
    }
    let peb: PEB = value(read, basic.PebBaseAddress.cast())?;
    let params: RTL_USER_PROCESS_PARAMETERS = value(read, peb.ProcessParameters.cast())?;
    // CurrentDirectory.DosPath: right after the standard handles, in what the SDK calls Reserved2.
    let dir: UNICODE_STRING = value(read, peb.ProcessParameters.cast::<u8>().wrapping_add(0x38).cast())?;
    let mut cwd = String::from_utf16(&text(dir)?).ok()?;
    if cwd.len() > 3 && cwd.ends_with('\\') {
        cwd.pop(); // Windows keeps C:\dir\; only a drive's root has one
    }
    let image = String::from_utf16(&text(params.ImagePathName)?).ok()?;
    let name = image.rsplit('\\').next().unwrap_or(&image).to_string();

    let argv = crate::platform::split_command_line(text(params.CommandLine)?)
        .ok()?
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    Some(Foreground { pid, name, argv, cwd, reported_cwd: None, password_input: false, shell: false })
}

#[cfg(target_os = "macos")]
pub fn about(pid: i32) -> Option<Foreground> {
    let mut name = [0u8; 256];
    let n = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
    let name = String::from_utf8_lossy(&name[..n.max(0) as usize]).into_owned();
    let cwd = process_cwd(pid)?;
    let (argv, _) = procargs(pid)?;
    Some(Foreground { pid, name, argv, cwd, reported_cwd: None, password_input: false, shell: false })
}

#[cfg(target_os = "linux")]
pub(crate) fn process_cwd(pid: i32) -> Option<String> {
    Some(std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?.display().to_string())
}

#[cfg(windows)]
pub(crate) fn process_cwd(pid: i32) -> Option<String> {
    about(pid).map(|p| p.cwd)
}

#[cfg(target_os = "macos")]
pub(crate) fn process_cwd(pid: i32) -> Option<String> {
    let mut vnode: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut vnode).cast(), size) } != size {
        return None;
    }
    let path = unsafe { std::ffi::CStr::from_ptr(vnode.pvi_cdir.vip_path.as_ptr().cast()) };
    Some(path.to_string_lossy().into_owned())
}

/// KERN_PROCARGS2: argc, the executable path, the arguments, then the
/// environment, each NUL-terminated. Returns (arguments, environment).
#[cfg(target_os = "macos")]
pub fn procargs(pid: i32) -> Option<(Vec<String>, Vec<u8>)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let call = |buf: *mut libc::c_void, size: &mut libc::size_t, mib: &mut [i32; 3]| unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf, size, std::ptr::null_mut(), 0)
    };
    if call(std::ptr::null_mut(), &mut size, &mut mib) != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if call(buf.as_mut_ptr().cast(), &mut size, &mut mib) != 0 {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let mut rest = &buf[4..];
    let one = |r: &[u8]| -> Option<usize> { r.iter().position(|b| *b == 0) };
    rest = &rest[one(rest)? + 1..]; // the executable path
    while rest.first() == Some(&0) {
        rest = &rest[1..]; // its padding
    }
    let mut argv = Vec::with_capacity(argc);
    for _ in 0..argc {
        let end = one(rest)?;
        argv.push(String::from_utf8_lossy(&rest[..end]).into_owned());
        rest = &rest[end + 1..];
    }
    Some((argv, rest.to_vec()))
}

// A shell may blank its own arguments (tcsh blanks `-l`), so a blank matches any argument of `shell`.
fn at_shell(root: &Foreground, shell: Option<&[String]>) -> bool {
    let is_shell = |shell: &[String]| {
        root.argv.first() == shell.first()
            && root.argv.len() == shell.len()
            && root.argv.iter().zip(shell).skip(1).all(|(now, was)| now == was || now.is_empty())
            && !root.argv.iter().skip(1).any(|arg| runs_command(arg))
    };
    shell.is_some_and(is_shell) || shell_root(root)
}

fn runs_command(arg: &str) -> bool {
    matches!(arg.split('=').next(), Some("--command" | "--commands"))
        || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('c'))
}

// Wrappers can share their foreground group with a live agent. tcsh clears a lone `-l` and leaves a blank, which is
// the one blank that is not an operand: `bash ""` passes an empty script name.
fn shell_root(root: &Foreground) -> bool {
    let program =
        if root.name.is_empty() { root.argv.first().map(String::as_str).unwrap_or_default() } else { &root.name };
    let name = program.rsplit('/').next().unwrap_or(program);
    let cleared_login = matches!(name, "csh" | "tcsh") && root.argv.len() == 2 && root.argv[1].is_empty();
    if !cleared_login
        && root.argv.iter().skip(1).any(|arg| (!arg.starts_with('-') && !arg.starts_with('+')) || runs_command(arg))
    {
        return false;
    }
    matches!(name, "sh" | "bash" | "zsh" | "fish" | "nu" | "dash" | "ksh" | "tcsh" | "csh")
}

// Ghostty cuts a longer report short, which would name another folder.
const REPORT_MAX: usize = 4096;

/// The folder an OSC 7 report names, when it is an absolute path on this machine.
fn reported_folder(report: &str, hostname: &str) -> Option<String> {
    let (scheme, rest) = report.split_once(':').filter(|_| report.len() < REPORT_MAX)?;
    let path = match rest.strip_prefix("//") {
        Some(rest) => {
            let (host, path) = rest.split_at(rest.find('/')?);
            let local = ["", "localhost", hostname].iter().any(|name| host.eq_ignore_ascii_case(name));
            local.then_some(path)?
        }
        None => rest,
    };
    let path = match scheme {
        "file" if !path.contains(['?', '#']) => crate::serve::decoded(path)?,
        "kitty-shell-cwd" => path.to_string(),
        _ => return None,
    };
    let absolute = path.starts_with('/') && !path.starts_with("//") && !path.chars().any(char::is_control);
    absolute.then(|| if path.len() > 1 { path.trim_end_matches('/').to_string() } else { path })
}

// A report the OS contradicts turns `stale`, so it does not come back once the OS stops answering.
fn usable_report(os: &str, reported: Option<String>, stale: &mut bool) -> Option<String> {
    if os.is_empty() {
        return reported.filter(|_| !*stale);
    }
    *stale = reported.is_some_and(|path| path != os);
    None
}

impl Core {
    /// Keeps every live terminal's `foreground` current, with an event on each change.
    pub async fn watch_foreground(self: Arc<Self>) {
        let ms = std::env::var("HC_FOREGROUND_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(500);
        loop {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let configured = crate::config::load(&self.paths.config).and_then(|c| c.shell()).ok();
            let live: Vec<u32> = self.lock().reg.terminals.values().filter(|t| t.is_live()).map(|t| t.id()).collect();
            for id in live {
                self.reconcile_resume(id);
                self.refresh_foreground(id, configured.as_deref()).await;
            }
        }
    }

    pub(crate) async fn check_agent_foreground(&self, id: u32) {
        let check = self
            .lock()
            .reg
            .terminals
            .get(&id)
            .is_some_and(|t| t.is_live() && t.pid.is_some() && (t.reported || t.held.is_some()));
        if check {
            let configured = crate::config::load(&self.paths.config).and_then(|c| c.shell()).ok();
            self.refresh_foreground(id, configured.as_deref()).await;
        }
    }

    async fn refresh_foreground(&self, id: u32, configured: Option<&[String]>) {
        for _ in 0..2 {
            let (stamp, report) = {
                let mut st = self.lock();
                let st = &mut *st;
                let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.is_live() && t.pid.is_some()) else {
                    return;
                };
                let screen = st.screens.get_mut(&id).filter(|_| cfg!(target_os = "linux"));
                let report = screen.and_then(|screen| {
                    t.stale_report &= !screen.take_pwd_reported();
                    screen.reported_pwd()
                });
                ((t.reported, t.status.clone(), t.held.clone(), t.records.clone()), report)
            };
            let (pgid, password_input) = self.foreground_facts(id).await;
            let mut now = (pgid > 0).then(|| about(pgid)).flatten().map(|f| Foreground { password_input, ..f });
            let mut st = self.lock();
            let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.is_live()) else {
                return;
            };
            if (t.reported, &t.status, &t.held, &t.records) != (stamp.0, &stamp.1, &stamp.2, &stamp.3) {
                continue;
            }
            let at_shell = crate::platform::foreground_tracks_jobs()
                && now.as_ref().is_some_and(|n| {
                    let shell = t.restart_shell.as_deref().or(configured);
                    Some(n.pid as u32) == t.pid && at_shell(n, shell)
                });
            if let Some(n) = &mut now {
                n.shell = at_shell;
                if cfg!(target_os = "linux") {
                    let reported = report.and_then(|r| reported_folder(&r, &crate::platform::hostname()));
                    n.reported_cwd = usable_report(&n.cwd, reported, &mut t.stale_report);
                }
                if !cfg!(target_os = "linux") || !n.cwd.is_empty() {
                    t.last_cwd = Some(n.cwd.clone());
                }
            }
            let returned = !t.foreground.as_ref().is_some_and(|f| f.shell);
            let pending_task = returned && t.first_task_turn.is_some();
            let kept_task_over = at_shell && returned && t.kept_task.is_some();
            let change = (at_shell
                && (t.status.is_some()
                    || t.held.is_some()
                    || !t.records.is_empty()
                    || t.reported
                    || pending_task
                    || kept_task_over))
                .then(|| {
                    t.first_task_turn = None;
                    if t.reported || t.held.is_some() {
                        t.agent_gen = t.agent_gen.wrapping_add(1);
                    }
                    t.reported = false;
                    crate::status::Change { status: true, ..crate::status::reset(t) }
                });
            let foreground_changed = t.foreground != now;
            t.foreground = now.clone();
            if kept_task_over {
                self.drop_kept_task(&mut st, id, "its program ended first");
            }
            if let Some(change) = change {
                self.status_changed(&mut st, id, change);
                self.save(&st);
            } else if foreground_changed {
                self.save_soon();
            }
            if foreground_changed {
                self.emit(&mut st, "foreground", id, serde_json::to_value(&now).unwrap_or_default());
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_flags_keep_shell_roots_from_clearing_live_status() {
        for shell in ["sh", "bash", "zsh", "fish", "nu", "dash", "ksh", "tcsh"] {
            let mut root = Foreground {
                pid: 1,
                name: shell.into(),
                argv: vec![shell.into()],
                cwd: "/".into(),
                reported_cwd: None,
                password_input: false,
                shell: false,
            };
            assert!(shell_root(&root), "{shell}");
            for arg in ["-i", "-li", "--login", "--no-config"] {
                root.argv = vec![shell.into(), arg.into()];
                assert!(shell_root(&root), "{shell} {arg}");
            }
            for arg in ["-c", "-cecho", "-ic echo", "--command", "--command=echo", "--commands", "--commands=echo"] {
                root.argv = vec![shell.into(), arg.into()];
                assert!(!shell_root(&root), "{shell} {arg}");
            }
        }
    }

    #[test]
    fn a_denied_folder_keeps_the_process_but_an_exited_one_is_gone() {
        use std::io::ErrorKind::{NotFound, PermissionDenied};
        let argv = ["sudo".to_string()];
        assert_eq!(observed_cwd(Ok("/work".into()), &argv).as_deref(), Some("/work"));
        assert_eq!(observed_cwd(Err(PermissionDenied.into()), &argv).as_deref(), Some(""));
        assert_eq!(observed_cwd(Err(NotFound.into()), &argv), None, "it exited");
        assert_eq!(observed_cwd(Err(PermissionDenied.into()), &[]), None, "it exited and awaits its parent");
    }

    #[test]
    fn a_folder_report_counts_only_as_an_absolute_path_on_this_machine() {
        for (report, path) in [
            ("file:/tmp", "/tmp"),
            ("file:///", "/"),
            ("file:///tmp/", "/tmp"),
            ("file://LOCALHOST/tmp/a%20b%23c", "/tmp/a b#c"),
            ("file://Host/tmp/%C3%A9", "/tmp/\u{e9}"),
            ("kitty-shell-cwd://host/tmp/a%20b#c", "/tmp/a%20b#c"),
        ] {
            assert_eq!(reported_folder(report, "host").as_deref(), Some(path), "{report}");
        }
        let long = format!("file:///{}", "a".repeat(REPORT_MAX));
        for report in [
            "",
            "/tmp",
            "https://host/tmp",
            "file://elsewhere/tmp",
            "file://host",
            "file:relative/path",
            "file:///tmp?query",
            "file:///tmp#fragment",
            "file:///%2Felsewhere/tmp",
            "file:///tmp/%00",
            "file:///tmp/%A",
            "file:///tmp/%FF",
            &long[..REPORT_MAX],
        ] {
            assert_eq!(reported_folder(report, "host"), None, "{report}");
        }
    }

    #[test]
    fn a_report_fills_in_for_a_denied_folder_until_the_os_contradicts_it() {
        let mut stale = false;
        let (a, b) = (|| Some("/a".to_string()), || Some("/b".to_string()));
        assert_eq!(usable_report("", None, &mut stale), None, "nothing reported");
        assert_eq!(usable_report("", a(), &mut stale), a());
        assert_eq!(usable_report("/os", a(), &mut stale), None, "the OS answers");
        assert_eq!(usable_report("", a(), &mut stale), None, "the report was already wrong");
        assert_eq!(usable_report("/b", b(), &mut stale), None);
        assert_eq!(usable_report("", b(), &mut stale), b(), "the OS agreed");
    }

    fn root(argv: &[&str]) -> Foreground {
        let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
        let name = argv[0].rsplit('/').next().unwrap().into();
        Foreground { pid: 1, name, argv, cwd: "/".into(), reported_cwd: None, password_input: false, shell: false }
    }

    #[test]
    fn a_shell_whose_integration_argv_has_a_positional_reads_by_its_shell_argv() {
        let nu = root(&["/opt/homebrew/bin/nu", "--execute", "use ghostty *", "-l", "-i"]);
        assert!(!shell_root(&nu), "by name alone the positional reads as a wrapper");
        assert!(at_shell(&nu, Some(&nu.argv)));
    }

    #[test]
    fn a_shell_with_blanked_arguments_stays_it_until_it_execs_a_command() {
        let shell: Vec<String> = ["/bin/csh", "-l"].map(String::from).into();
        assert!(at_shell(&root(&["/bin/csh", ""]), Some(&shell)), "tcsh blanks its -l");
        assert!(!at_shell(&root(&["/bin/csh", "-c", "agent"]), Some(&shell)));
        assert!(!at_shell(&root(&["/bin/csh", "agent.csh"]), Some(&shell)), "a script runs");
        let rcfile: Vec<String> = ["bash", "--rcfile", "/tmp/init", "-i"].map(String::from).into();
        assert!(!at_shell(&root(&["bash", "/tmp/init"]), Some(&rcfile)), "a start argument runs as a script");
    }

    #[test]
    fn a_shell_argv_that_runs_a_command_is_a_wrapper() {
        let wrapper: Vec<String> = ["/bin/sh", "-c", "agent; exec /bin/sh"].map(String::from).into();
        assert!(!at_shell(&root(&["/bin/sh", "-c", "agent; exec /bin/sh"]), Some(&wrapper)));
    }

    #[test]
    fn cmdline_keeps_empty_arguments_and_drops_only_the_final_nul() {
        assert_eq!(cmdline_argv(b"/bin/csh\0\0"), ["/bin/csh", ""]);
        assert_eq!(cmdline_argv(b"sh\0\0-i\0"), ["sh", "", "-i"]);
        assert_eq!(cmdline_argv(b"rewritten title"), ["rewritten title"]);
        assert!(cmdline_argv(b"").is_empty());
    }

    #[test]
    fn a_known_shell_that_blanked_an_argument_is_still_found_by_name() {
        let tcsh = root(&["tcsh", ""]);
        assert_eq!(cmdline_argv(b"tcsh\0\0"), tcsh.argv, "Linux reads tcsh -l with its -l blanked");
        assert!(at_shell(&tcsh, None));
        assert!(!at_shell(&root(&["tcsh", "", "agent.csh"]), None), "a script still runs");
        assert!(!at_shell(&root(&["bash", "-s", ""]), None), "a stdin script with an empty $1 runs");
        assert!(!at_shell(&root(&["bash", ""]), None), "an empty script operand runs");
        assert!(at_shell(&root(&["csh", ""]), None), "macOS runs tcsh as csh");
    }
}
