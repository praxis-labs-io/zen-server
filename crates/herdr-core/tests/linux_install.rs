#![cfg(unix)] // Windows: tests/windows.rs
//! Installing a Linux machine from the host app's payload.

mod common;

use common::*;
use serde_json::json;

#[test]
fn a_linux_box_gets_the_payload_from_beside_the_app_server_with_no_download() {
    use herdr_core::brand::{AGENT_CLI, DATA_DIR, EXECUTABLE, bundled_executable};
    let write = |path: &std::path::Path, text: &str, mode: u32| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
    };
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/herdr-core");
    let mut s = Session::new();
    let app = s.root.join("Host.app");
    s.bin = app.join("Contents/Library/LoginItems").join(bundled_executable());
    std::fs::create_dir_all(s.bin.parent().unwrap()).unwrap();
    std::fs::copy(BIN, &s.bin).unwrap();
    let payload = app.join("Contents/Resources/linux/aarch64");
    std::fs::create_dir_all(&payload).unwrap();
    std::fs::copy(BIN, payload.join(EXECUTABLE)).unwrap();
    // zen's setup: logs each call there, and fails claude's while ~/broken-settings exists.
    let zen = "#!/bin/sh\necho \"$@\" >> \"$HOME/setup-log\"\n\
               [ \"$2\" = claude ] && [ -e \"$HOME/broken-settings\" ] && { echo 'settings.json is not JSON' >&2; exit 1; }\nexit 0\n";
    write(&payload.join(AGENT_CLI), zen, 0o644);
    write(&payload.join("ZenTerm_AgentSetup.bundle/skill/SKILL.md"), "skill", 0o644);
    write(&payload.join("terminfo/xterm-ghostty.terminfo"), "xterm-ghostty|test,\n\tcolors#256,\n", 0o644);
    write(&payload.join("shell-integration/bash/ghostty.bash"), "# marks", 0o644);

    write(&bare.root.join("fakebin/uname"), "#!/bin/sh\necho Linux aarch64\n", 0o755);
    let tic = format!(
        "#!/bin/sh\necho \"$@\" > {0}/tic-args\nmkdir -p \"$3/x\"; touch \"$3/x/xterm-ghostty\"\n",
        bare.root.display()
    );
    write(&bare.root.join("fakebin/tic"), &tic, 0o755);
    s.env.push(fake_ssh(&s, &[("bare", &bare)]));
    // Any download would fail.
    s.env.push(("HERDR_RELEASES_URL".into(), "http://127.0.0.1:9".into()));

    let added = s.json(&["machine", "add", "bare", "--install"]);
    bare.bin = bare.root.join(".local/bin").join(EXECUTABLE);
    let local = bare.root.join(".local");
    assert!(bare.bin.exists(), "the payload's server is installed");
    assert_eq!(std::fs::read_to_string(local.join("bin").join(AGENT_CLI)).unwrap(), zen);
    let setup_log = || std::fs::read_to_string(bare.root.join("setup-log")).unwrap_or_default();
    assert_eq!(setup_log(), "setup claude\nsetup pi\n", "once the server restarted, zen set up both agents");
    assert_eq!(added["setup_failed"], json!([]), "{added}");
    assert!(local.join("bin/ZenTerm_AgentSetup.bundle/skill/SKILL.md").is_file(), "its agent setup beside it");
    let data = local.join("share").join(DATA_DIR);
    assert!(data.join("shell-integration/bash/ghostty.bash").is_file());
    let tic_args = std::fs::read_to_string(bare.root.join("tic-args")).unwrap();
    let terminfo = bare.root.join(".terminfo");
    assert!(tic_args.starts_with(&format!("-x -o {} ", terminfo.display())), "{tic_args}");
    assert!(tic_args.trim_end().ends_with("/terminfo/xterm-ghostty.terminfo"), "{tic_args}");
    assert_eq!((&added["integration"], &added["terminfo"]), (&json!(data), &json!(terminfo)), "{added}");

    // A setup that fails is reported, and the install and the next agent's setup still go on.
    std::fs::write(bare.root.join("broken-settings"), "").unwrap();
    let out = s.hc(&["--json", "machine", "update", "bare"]);
    assert!(out.status.success(), "{out:?}");
    let updated: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let failed = format!("{AGENT_CLI} setup claude failed on bare: settings.json is not JSON");
    assert_eq!(updated["setup_failed"], json!([failed]), "{updated}");
    assert!(String::from_utf8_lossy(&out.stderr).contains(&failed), "{out:?}");
    assert_eq!(setup_log(), "setup claude\nsetup pi\n".repeat(2));
    std::fs::remove_file(bare.root.join("broken-settings")).unwrap();

    // A payload without zen leaves the one there and runs no setup; a machine whose tic fails reports no terminfo.
    std::fs::remove_file(payload.join(AGENT_CLI)).unwrap();
    std::fs::remove_dir_all(&terminfo).unwrap();
    write(&bare.root.join("fakebin/tic"), "#!/bin/sh\nexit 1\n", 0o755);
    s.json(&["machine", "update", "bare"]);
    assert!(local.join("bin").join(AGENT_CLI).is_file(), "zen stays");
    assert_eq!(setup_log(), "setup claude\nsetup pi\n".repeat(2), "no zen in the payload, no setup");
    wait_until("the update's facts", || {
        let m = &s.json(&["machine", "ls"])["machines"][0];
        m["state"] == "connected" && m["terminfo"].is_null() && m["integration"] == json!(data)
    });

    write(&bare.root.join("fakebin/uname"), "#!/bin/sh\necho Linux x86_64\n", 0o755);
    let (_, missing) = s.err(&["--json", "machine", "update", "bare"]);
    assert_eq!(missing["error"]["kind"], "install_failed", "{missing}");
    assert!(missing["error"]["message"].as_str().unwrap().contains("linux x86_64"), "{missing}");
}

#[test]
fn a_dev_build_installs_a_linux_box_from_the_payload_beside_its_bundle() {
    use herdr_core::brand::{EXECUTABLE, bundled_executable};
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/herdr-core");
    let mut s = Session::new();
    s.bin = s.root.join("Server").join(bundled_executable());
    std::fs::create_dir_all(s.bin.parent().unwrap()).unwrap();
    std::fs::copy(BIN, &s.bin).unwrap();
    let payload = s.root.join("Server/linux/x86_64");
    std::fs::create_dir_all(payload.join("shell-integration")).unwrap();
    std::fs::create_dir_all(payload.join("terminfo")).unwrap();
    std::fs::write(payload.join("terminfo/xterm-ghostty.terminfo"), "xterm-ghostty|test,\n").unwrap();
    std::fs::copy(BIN, payload.join(EXECUTABLE)).unwrap();
    std::fs::create_dir_all(bare.root.join("fakebin")).unwrap();
    let uname = bare.root.join("fakebin/uname");
    std::fs::write(&uname, "#!/bin/sh\necho Linux x86_64\n").unwrap();
    std::fs::set_permissions(&uname, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(fake_ssh(&s, &[("bare", &bare)]));
    s.env.push(("HERDR_RELEASES_URL".into(), "http://127.0.0.1:9".into()));
    s.json(&["machine", "add", "bare", "--install"]);
    bare.bin = bare.root.join(".local/bin").join(EXECUTABLE);
    assert!(bare.bin.exists(), "installed from Server/linux/x86_64");
}
