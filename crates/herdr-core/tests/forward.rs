#![cfg(unix)] // Windows' ssh has no shared login to carry a forward

mod common;

use common::*;
use serde_json::{Value, json};

/// A core with `rohan` added and no shared login. Opening one logs in to `target` instead, and stays up
/// after its command ends in any status but ssh's own 255. `ssh-calls` lists the logins and control commands.
fn without_a_shared_login(target: &str) -> (Session, Session) {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let script = format!(
        r#"#!/bin/sh
root='{}'
case "$1:$2" in
-O:*)
  echo "$2" >> "$root/ssh-calls"
  [ -e "$root/master" ] || {{ echo "Control socket connect($root/s): No such file or directory" >&2; exit 255; }}
  echo 'Master running (pid=1234)' >&2
  exit 0 ;;
rohan:exit*)
  echo login >> "$root/ssh-calls"
  shift
  '{ssh}' '{target}' "$@"
  status=$?
  [ $status = 255 ] || touch "$root/master"
  exit $status ;;
esac
exec '{ssh}' "$@"
"#,
        s.root.display()
    );
    let control = s.root.join("forward-ssh");
    std::fs::write(&control, script).unwrap();
    std::fs::set_permissions(&control, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), control.display().to_string()));
    s.json(&["machine", "add", "rohan"]);
    (rohan, s)
}

fn params() -> Value {
    let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    json!({"machine": "rohan", "host": "localhost", "port": port})
}

#[test]
fn a_forward_opens_its_login_when_the_shell_startup_there_ends_in_a_failed_command() {
    let (_rohan, s) = without_a_shared_login("rc-rohan");
    let mut c = s.connect();
    let params = params();
    for id in [1, 2] {
        let added = c.call(id, "machine.forward", params.clone());
        assert_eq!(added["result"]["port"], params["port"], "{added}");
    }
    assert_eq!(c.call(3, "machine.unforward", params)["result"]["removed"], true);
    let calls = std::fs::read_to_string(s.root.join("ssh-calls")).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        ["check", "login", "check", "forward", "check", "forward", "check", "cancel"]
    );
}

#[test]
fn a_forward_whose_login_fails_says_why() {
    for (target, kind, why) in [
        ("otp-rohan", "needs_login", "rohan wants a login typed by a person (a password or a code)"),
        (
            "nowhere",
            "unreachable",
            "cannot reach rohan: ssh: Could not resolve hostname nowhere: Name or service not known",
        ),
        ("early-rohan", "unreachable", "cannot reach rohan: This account is closed."),
    ] {
        let (_rohan, s) = without_a_shared_login(target);
        let failed = s.connect().call(1, "machine.forward", params());
        assert_eq!(failed["error"]["data"]["kind"], kind, "{failed}");
        assert_eq!(failed["error"]["message"], why, "{failed}");
        assert_eq!(s.log("forwards.json"), "");
    }
}
