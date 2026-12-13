#![cfg(unix)] // Windows: tests/windows.rs
//! Installing a Linux machine from the host app's payload.

mod common;

use common::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(path: &Path, contents: impl AsRef<[u8]>, mode: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn gzip(path: &Path) -> Vec<u8> {
    let output = Command::new("gzip").arg("-9c").arg(path).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

#[test]
fn a_linux_box_gets_the_payload_from_beside_the_app_server_with_no_download() {
    use herdr_core::brand::{AGENT_CLI, DATA_DIR, EXECUTABLE, bundled_executable};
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
               [ \"$3\" = --keep-edits ] || { echo 'expected --keep-edits' >&2; exit 1; }\n\
               echo 'Skipped the skill: edited'\n\
               [ \"$2\" = claude ] && [ -e \"$HOME/broken-settings\" ] && { echo 'settings.json is not JSON' >&2; exit 1; }\nexit 0\n";
    let fixture = s.root.join(AGENT_CLI);
    write(&fixture, zen, 0o644);
    let compressed = payload.join(format!("{AGENT_CLI}.gz"));
    write(&compressed, gzip(&fixture), 0o644);
    write(&payload.join("ZenTerm_AgentSetup.bundle/skill/SKILL.md"), "skill", 0o644);
    write(&payload.join("terminfo/xterm-ghostty.terminfo"), "xterm-ghostty|test,\n\tcolors#256,\n", 0o644);
    write(&payload.join("shell-integration/bash/ghostty.bash"), "# marks", 0o644);

    write(&bare.root.join("fakebin/uname"), "#!/bin/sh\necho Linux aarch64\n", 0o755);
    write(&bare.root.join("fakebin/gzip"), "#!/bin/sh\ntouch \"$HOME/remote-gzip\"\nexit 1\n", 0o755);
    let tic = format!(
        "#!/bin/sh\necho \"$@\" > {0}/tic-args\nmkdir -p \"$3/x\"; touch \"$3/x/xterm-ghostty\"\n",
        bare.root.display()
    );
    write(&bare.root.join("fakebin/tic"), &tic, 0o755);
    s.env.push(fake_ssh(&s, &[("bare", &bare)]));
    // Any download would fail.
    s.env.push(("HERDR_RELEASES_URL".into(), "http://127.0.0.1:9".into()));

    let out = s.hc(&["--json", "machine", "add", "bare", "--install"]);
    assert!(out.status.success(), "{out:?}");
    let added: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    bare.bin = bare.root.join(".local/bin").join(EXECUTABLE);
    let local = bare.root.join(".local");
    assert!(bare.bin.exists(), "the payload's server is installed");
    let installed_zen = local.join("bin").join(AGENT_CLI);
    assert!(installed_zen.is_file(), "the decompressed CLI is installed");
    assert_eq!(std::fs::read_to_string(&installed_zen).unwrap(), zen);
    assert_eq!(std::fs::metadata(&installed_zen).unwrap().permissions().mode() & 0o777, 0o755);
    assert!(!bare.root.join("remote-gzip").exists());
    let setup_log = || std::fs::read_to_string(bare.root.join("setup-log")).unwrap_or_default();
    let setup_calls = "setup claude --keep-edits\nsetup pi --keep-edits\n";
    assert_eq!(setup_log(), setup_calls, "once the server restarted, zen set up both agents");
    assert_eq!(String::from_utf8_lossy(&out.stderr).matches("Skipped the skill: edited").count(), 2, "{out:?}");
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
    assert_eq!(setup_log(), setup_calls.repeat(2));
    std::fs::remove_file(bare.root.join("broken-settings")).unwrap();

    // A payload without zen leaves the one there and runs no setup; a machine whose tic fails reports no terminfo.
    std::fs::remove_file(compressed).unwrap();
    std::fs::remove_dir_all(&terminfo).unwrap();
    write(&bare.root.join("fakebin/tic"), "#!/bin/sh\nexit 1\n", 0o755);
    write(
        &bare.root.join("fakebin/mktemp"),
        "#!/bin/sh\ncase $* in *\"$HOME/.local/\"*) exec /usr/bin/mktemp \"$@\";; esac\necho 'stage inside the install directories' >&2; exit 1\n",
        0o755,
    );
    let mv = format!(
        "#!/bin/sh\ncase $* in *\"/p/{EXECUTABLE} \"*)\n[ -x \"$HOME/.local/bin/{EXECUTABLE}\" ] || {{ echo 'the installed server disappeared' >&2; exit 1; }};; esac\nexec /bin/mv \"$@\"\n"
    );
    write(&bare.root.join("fakebin/mv"), mv, 0o755);
    let out = s.hc(&["--json", "machine", "update", "bare"]);
    assert!(out.status.success(), "{out:?}");
    let warnings = String::from_utf8_lossy(&out.stderr);
    assert!(warnings.contains("tic could not compile xterm-ghostty"), "{out:?}");
    assert!(!warnings.contains("did not report shell integration"), "{out:?}");
    assert!(local.join("bin").join(AGENT_CLI).is_file(), "zen stays");
    assert_eq!(setup_log(), setup_calls.repeat(2), "no zen in the payload, no setup");
    wait_until("the update's facts", || {
        let m = &s.json(&["machine", "ls"])["machines"][0];
        m["state"] == "connected" && m["terminfo"].is_null() && m["integration"] == json!(data)
    });

    write(&bare.root.join("fakebin/tic"), "#!/bin/sh\nexit 0\n", 0o755);
    let out = s.hc(&["--json", "machine", "update", "bare"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("did not report the compiled terminfo"), "{out:?}");

    write(&bare.root.join("fakebin/uname"), "#!/bin/sh\necho Linux x86_64\n", 0o755);
    let (_, missing) = s.err(&["--json", "machine", "update", "bare"]);
    assert_eq!(missing["error"]["kind"], "install_failed", "{missing}");
    assert!(missing["error"]["message"].as_str().unwrap().contains("linux x86_64"), "{missing}");

    write(&bare.root.join("fakebin/uname"), "#!/bin/sh\necho Linux riscv64\n", 0o755);
    let (_, unsupported) = s.err(&["--json", "machine", "update", "bare"]);
    assert_eq!(unsupported["error"]["kind"], "install_failed", "{unsupported}");
    assert!(unsupported["error"]["message"].as_str().unwrap().contains("unsupported platform linux riscv64"));
}

fn dev_linux_install() -> (Session, Session, PathBuf) {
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
    write(&bare.root.join("fakebin/uname"), "#!/bin/sh\necho Linux x86_64\n", 0o755);
    s.env.push(fake_ssh(&s, &[("bare", &bare)]));
    s.env.push(("HERDR_RELEASES_URL".into(), "http://127.0.0.1:9".into()));
    (bare, s, payload)
}

#[test]
fn a_dev_build_installs_its_server_without_a_compressed_agent_cli() {
    use herdr_core::brand::{AGENT_CLI, EXECUTABLE};
    let (mut bare, s, payload) = dev_linux_install();
    write(&payload.join(AGENT_CLI), "#!/bin/sh\ntouch \"$HOME/setup-log\"\n", 0o755);
    let added = s.json(&["machine", "add", "bare", "--install"]);
    bare.bin = bare.root.join(".local/bin").join(EXECUTABLE);
    assert!(bare.bin.exists(), "installed from Server/linux/x86_64");
    let cli = bare.bin.with_file_name(AGENT_CLI);
    assert!(!cli.symlink_metadata().is_ok_and(|m| m.is_file()), "the payload has no compressed CLI");
    assert!(!bare.root.join("setup-log").exists());
    assert_eq!(added["setup_failed"], json!([]), "{added}");
}

#[cfg(target_os = "macos")]
#[test]
fn linux_install_uses_the_running_servers_data_directory_and_checks_its_build() {
    use herdr_core::brand::{DATA_DIR, EXECUTABLE};
    let (mut bare, s, payload) = dev_linux_install();
    let executable = payload.join(EXECUTABLE);
    let bin = BIN.replace('\'', "'\\''");
    let server = format!(
        "#!/bin/sh\nif [ \"$*\" = 'server restart' ]; then export XDG_DATA_HOME=\"$HOME/served-data\"; fi\n\
         if [ \"$1\" = --version ] && [ -e \"$HOME/other-build\" ]; then echo 'hc 0.0.1 (build other)'; exit 0; fi\n\
         exec '{bin}' \"$@\"\n"
    );
    write(&executable, server, 0o755);
    let added = s.json(&["machine", "add", "bare", "--install"]);
    bare.bin = bare.root.join(".local/bin").join(EXECUTABLE);
    let served_data = bare.root.join("served-data").join(DATA_DIR);
    assert_eq!(added["integration"], json!(served_data), "{added}");
    assert!(served_data.join("shell-integration").is_dir());

    std::fs::write(bare.root.join("other-build"), []).unwrap();
    let (_, err) = s.err(&["--json", "machine", "update", "bare"]);
    assert_eq!(err["error"]["kind"], "install_failed", "{err}");
    assert!(err["error"]["message"].as_str().unwrap().contains("running a different build"), "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_linux_install_distinguishes_a_different_executable_from_an_unavailable_check() {
    use herdr_core::brand::EXECUTABLE;
    let (mut bare, s, _) = dev_linux_install();
    let cmp = bare.root.join("fakebin/cmp");
    write(&cmp, "#!/bin/sh\nexit 1\n", 0o755);
    let (_, err) = s.err(&["--json", "machine", "add", "bare", "--install"]);
    assert_eq!(err["error"]["kind"], "install_failed", "{err}");
    assert!(err["error"]["message"].as_str().unwrap().contains("running a different executable"), "{err}");
    bare.bin = bare.root.join(".local/bin").join(EXECUTABLE);

    s.json(&["machine", "add", "bare"]);
    write(&cmp, "#!/bin/sh\nexit 2\n", 0o755);
    let out = s.hc(&["--json", "machine", "update", "bare"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("could not compare the running server"), "{out:?}");
}

#[test]
fn a_corrupt_or_truncated_agent_cli_fails_before_the_payload_is_sent() {
    use herdr_core::brand::{AGENT_CLI, EXECUTABLE};
    let (mut bare, s, payload) = dev_linux_install();
    bare.bin = bare.root.join(".local/bin").join(EXECUTABLE);
    write(
        &bare.root.join("fakebin/head"),
        "#!/bin/sh\ntouch \"$HOME/upload-started\"\nexec /usr/bin/head \"$@\"\n",
        0o755,
    );
    let fixture = s.root.join(AGENT_CLI);
    write(&fixture, "#!/bin/sh\nexit 0\n", 0o644);
    let mut truncated = gzip(&fixture);
    truncated.truncate(truncated.len() - 4);
    let name = format!("{AGENT_CLI}.gz");
    for bytes in [b"not gzip".as_slice(), truncated.as_slice()] {
        write(&payload.join(&name), bytes, 0o644);
        let (_, err) = s.err(&["--json", "machine", "add", "bare", "--install"]);
        assert_eq!(err["error"]["kind"], "install_failed", "{err}");
        assert!(err["error"]["message"].as_str().unwrap().contains(&name), "{err}");
        assert!(!bare.root.join("upload-started").exists());
        assert!(!bare.root.join(".local").exists());
    }
}
