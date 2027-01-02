#![cfg(unix)]

mod common;

use common::*;
use std::os::unix::process::CommandExt;

// macOS starts a server through launchd, which clears the mask. Over SSH it starts one directly.
#[test]
fn a_server_started_with_signals_blocked_gives_programs_none_blocked() {
    let mut s = Session::new();
    s.env.push(("SSH_CONNECTION".into(), "127.0.0.1 1 127.0.0.1 22".into()));
    let mut cmd = s.cmd();
    cmd.args(["server", "status"]);
    unsafe {
        cmd.pre_exec(|| {
            let mut all: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut all);
            if libc::sigprocmask(libc::SIG_SETMASK, &all, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");

    let mask = "import signal; print('blocked', sorted(signal.pthread_sigmask(signal.SIG_BLOCK, [])))";
    let out = s.hc(&["run", "python3", "-c", mask]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("blocked []"), "{said}{}", String::from_utf8_lossy(&out.stderr));
}
