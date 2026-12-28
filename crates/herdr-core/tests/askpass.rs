#![cfg(unix)] // Windows logs in with keys only

mod common;

use common::*;

#[test]
fn askpass_logs_in_to_add_and_again_with_no_terminal() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.push(("HC_RECONNECT_MS".into(), "100".into()));
    let asked = s.root.join("asked");
    let askpass = s.root.join("askpass");
    std::fs::write(&askpass, format!("#!/bin/sh\necho \"$1\" >> '{}'\necho 123456\n", asked.display())).unwrap();
    std::fs::set_permissions(&askpass, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("SSH_ASKPASS".into(), askpass.display().to_string()));
    let questions = || std::fs::read_to_string(&asked).unwrap_or_default();

    let (_, no_login) = s.err(&["--json", "machine", "add", "otp-rohan"]);
    assert_eq!(no_login["error"]["kind"], "needs_login", "without --askpass nothing asks: {no_login}");
    assert_eq!(questions(), "");
    let added = s.json(&["machine", "add", "otp-rohan", "--askpass"]);
    assert_eq!(added["name"], "otp-rohan", "{added}");
    assert_eq!(questions(), "Verification code: \n");

    // The login lapses and the line drops: it waits for a login.
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::remove_file(s.root.join("otp-ok")).unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("needs login", || s.json(&["machine", "ls"])["machines"][0]["state"] == "needs_login");
    let wrong = s.root.join("wrong-askpass");
    std::fs::write(&wrong, "#!/bin/sh\necho 000000\n").unwrap();
    std::fs::set_permissions(&wrong, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut typo = s.cmd();
    typo.args(["--json", "machine", "login", "otp-rohan", "--askpass"]).env("SSH_ASKPASS", &wrong);
    let out = typo.stdin(std::process::Stdio::null()).output().unwrap();
    let failed: serde_json::Value = serde_json::from_slice(&out.stderr).expect("only JSON on stderr");
    assert_eq!(failed["error"]["kind"], "needs_login", "{failed}");
    assert!(failed["error"]["message"].as_str().unwrap().ends_with("Permission denied (keyboard-interactive)."));

    let (_, refused) = s.err(&["--json", "machine", "login", "otp-rohan"]);
    assert_eq!(refused["error"]["kind"], "usage", "without --askpass login still needs a terminal: {refused}");
    let back = s.json(&["machine", "login", "otp-rohan", "--askpass"]);
    assert_eq!(back["state"], "connected", "{back}");
    assert_eq!(questions(), "Verification code: \n".repeat(2));
}

#[test]
fn askpass_add_reports_a_missing_hc_without_asking_to_install() {
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/herdr-core");
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("bare", &bare)]));
    s.env.push(("SSH_ASKPASS".into(), "/usr/bin/false".into()));
    let (_, missing) = s.err(&["--json", "machine", "add", "bare", "--askpass"]);
    assert_eq!(missing["error"]["kind"], "hc_missing", "{missing}");
}

#[test]
fn a_login_counts_when_the_shell_startup_there_ends_in_a_failed_command() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    let t = run(&s, &["sh", "-c", &format!("{BIN} machine add rc-rohan; echo added-$?; sleep 100")]);
    wait_until("interactive add finished", || text(&s, &t).contains("added-"));
    let screen = text(&s, &t);
    assert!(screen.contains("added-0"), "{screen}");
}

#[test]
fn an_askpass_login_counts_when_the_shell_startup_there_ends_in_a_failed_command() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.push(("SSH_ASKPASS".into(), "/usr/bin/false".into()));
    s.json(&["machine", "add", "rc-rohan", "--askpass"]);
}

#[test]
fn a_login_that_fails_says_why_with_and_without_askpass() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    let wrong = executable(&s, "#!/bin/sh\necho 000000\n");
    s.env.push(("SSH_ASKPASS".into(), wrong));
    for (target, why) in [
        ("otp-rohan", "Permission denied (keyboard-interactive)."),
        ("nowhere", "Could not resolve hostname nowhere: Name or service not known"),
        ("early-rohan", "This account is closed."),
    ] {
        let (_, failed) = s.err(&["--json", "machine", "add", target, "--askpass"]);
        assert_eq!(failed["error"]["kind"], "needs_login", "{failed}");
        assert!(failed["error"]["message"].as_str().unwrap().ends_with(why), "{failed}");

        let t = run(&s, &["sh", "-c", &format!("{BIN} machine add {target}; echo added-$?; sleep 100")]);
        if target.starts_with("otp-") {
            wait_until("the code prompt", || text(&s, &t).contains("Verification code:"));
            s.json(&["send", &t, "000000"]);
        }
        wait_until("interactive add finished", || text(&s, &t).contains("added-"));
        let screen = text(&s, &t);
        assert!(screen.contains("added-1") && screen.contains(why), "{screen}");
        assert!(screen.contains(&format!("logging in to {target} failed")), "{screen}");
    }
    assert_eq!(s.json(&["machine", "ls"])["machines"], serde_json::json!([]));
}
