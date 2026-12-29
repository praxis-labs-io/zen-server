#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;
use serde_json::json;
use std::io::{Read, Write};

fn with_forward_master() -> (Session, Session) {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let control = s.root.join("forward-ssh");
    let cancelled = s.root.join("allow-cancel");
    std::fs::write(
        &control,
        format!(
            "#!/bin/sh\ncase \"$1:$2\" in\n-O:check) pid=$(cat '{}' 2>/dev/null || echo 1234); echo \"Master running (pid=$pid)\" >&2; exit 0;;\n-O:forward) [ ! -e '{}' ]; exit $?;;\n-O:cancel) [ -e '{}' ] || exit 1; touch '{}'; exit 0;;\nesac\nexec '{}' \"$@\"\n",
            s.root.join("master-pid").display(),
            s.root.join("fail-forward").display(),
            cancelled.display(),
            s.root.join("cancelled").display(),
            ssh
        ),
    )
    .unwrap();
    std::fs::set_permissions(&control, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), control.display().to_string()));
    s.json(&["machine", "add", "rohan"]);
    (rohan, s)
}

fn read_forwarded_folder(port: u16, path: &str, host: &str) -> String {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn a_served_folder_accepts_only_registered_forward_hosts() {
    let (rohan, s) = with_forward_master();
    let mut c = s.connect();
    let served = c.call(1, "folder.serve", json!({"on": "rohan", "folder": rohan.root}));
    let url = served["result"]["url"].as_str().unwrap();
    let (port, token) = url.strip_prefix("http://127.0.0.1:").unwrap().split_once('/').unwrap();
    let port: u16 = port.parse().unwrap();
    std::fs::write(rohan.root.join("index.html"), "served on rohan").unwrap();
    let fetch = |host: &str, path: &str| read_forwarded_folder(port, path, host);
    let params = json!({"machine": "rohan", "host": "127.0.0.1", "port": port});
    let added = c.call(2, "machine.forward", params.clone());
    let local = added["result"]["port"].as_u64().unwrap();
    assert_ne!(local, u64::from(port), "the listener occupies the requested port");
    let host = format!("127.0.0.1:{local}");
    assert!(fetch(&host, token).ends_with("served on rohan"));
    assert!(fetch(&host, "wrong/").starts_with("HTTP/1.1 404"));
    assert!(fetch(&format!("unregistered.example:{local}"), token).starts_with("HTTP/1.1 404"));
    assert!(fetch("127.0.0.1:1", token).starts_with("HTTP/1.1 404"));

    let folder = json!({"on": "rohan", "folder": rohan.root});
    assert_eq!(c.call(3, "folder.stop", folder.clone())["result"]["stopped"], true);
    assert_eq!(c.call(4, "folder.serve", folder)["result"]["url"], url);
    assert!(fetch(&host, token).ends_with("served on rohan"));

    assert!(s.hc(&["server", "stop"]).status.success());
    wait_until("the old relay releases its Host", || fetch(&host, token).starts_with("HTTP/1.1 404"));
    s.json(&["server", "status"]);
    wait_until("the new relay registers the forward again", || fetch(&host, token).ends_with("served on rohan"));

    std::fs::write(s.root.join("allow-cancel"), "").unwrap();
    assert_eq!(s.connect().call(1, "machine.unforward", params)["result"]["removed"], true);
    assert!(fetch(&host, token).starts_with("HTTP/1.1 404"));
    assert!(fetch(&format!("127.0.0.1:{port}"), token).ends_with("served on rohan"));
}

#[test]
fn an_unconfirmed_forward_is_never_registered_as_a_folder_host() {
    let (rohan, s) = with_forward_master();
    let mut c = s.connect();
    let served = c.call(1, "folder.serve", json!({"on": "rohan", "folder": rohan.root}));
    let url = served["result"]["url"].as_str().unwrap();
    let (port, token) = url.strip_prefix("http://127.0.0.1:").unwrap().split_once('/').unwrap();
    let port: u16 = port.parse().unwrap();
    std::fs::write(rohan.root.join("index.html"), "served").unwrap();
    let fail = s.root.join("fail-forward");
    std::fs::write(&fail, "").unwrap();
    let params = json!({"machine": "rohan", "host": "127.0.0.1", "port": port});
    assert_eq!(c.call(2, "machine.forward", params)["error"]["data"]["kind"], "forward_failed");
    let saved: serde_json::Value = serde_json::from_str(&s.log("forwards.json")).unwrap();
    let local = saved[0]["local"].as_u64().unwrap();
    assert_ne!(local, u64::from(port));

    std::fs::remove_file(fail).unwrap();
    let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let other = json!({"machine": "rohan", "host": "127.0.0.1", "port": occupied.local_addr().unwrap().port()});
    assert!(c.call(3, "machine.forward", other)["result"]["port"].is_u64());
    assert!(read_forwarded_folder(port, token, &format!("127.0.0.1:{local}")).starts_with("HTTP/1.1 404"));
}

#[test]
fn a_forward_that_returns_to_its_original_port_releases_the_replacement_host() {
    let (rohan, s) = with_forward_master();
    let mut c = s.connect();
    let folder = json!({"on": "rohan", "folder": rohan.root});
    let served = c.call(1, "folder.serve", folder.clone());
    let url = served["result"]["url"].as_str().unwrap();
    let (port, token) = url.strip_prefix("http://127.0.0.1:").unwrap().split_once('/').unwrap();
    let port: u16 = port.parse().unwrap();
    std::fs::write(rohan.root.join("index.html"), "served").unwrap();
    let params = json!({"machine": "rohan", "host": "127.0.0.1", "port": port});
    let local = c.call(2, "machine.forward", params.clone())["result"]["port"].as_u64().unwrap();
    assert_ne!(local, u64::from(port));
    let host = format!("127.0.0.1:{local}");
    assert!(read_forwarded_folder(port, token, &host).ends_with("served"));

    assert_eq!(c.call(3, "folder.stop", folder.clone())["result"]["stopped"], true);
    std::fs::write(s.root.join("master-pid"), "1235").unwrap();
    assert_eq!(c.call(4, "machine.forward", params)["result"]["port"], port);
    assert_eq!(c.call(5, "folder.serve", folder)["result"]["url"], url);
    assert!(read_forwarded_folder(port, token, &host).starts_with("HTTP/1.1 404"));
}

#[test]
fn a_failed_forward_cancel_can_be_retried() {
    let (_rohan, s) = with_forward_master();
    let mut c = s.connect();
    let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let params = json!({"machine": "rohan", "host": "localhost", "port": port});
    let added = c.call(1, "machine.forward", params.clone());
    assert!(added["result"]["port"].is_u64(), "{added}");
    let blocked = c.call(2, "machine.unforward", params.clone());
    assert_eq!(blocked["error"]["data"]["kind"], "forward_failed", "{blocked}");
    std::fs::write(s.root.join("allow-cancel"), "").unwrap();
    assert_eq!(c.call(3, "machine.unforward", params.clone())["result"]["removed"], true);
    assert_eq!(c.call(4, "machine.unforward", params)["result"]["removed"], false);
}

#[test]
fn a_forward_can_be_cancelled_after_the_core_restarts() {
    let (_rohan, s) = with_forward_master();
    let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let params = json!({"machine": "rohan", "host": "localhost", "port": port});
    let added = s.connect().call(1, "machine.forward", params.clone());
    assert!(added["result"]["port"].is_u64(), "{added}");
    s.hc(&["server", "restart"]);
    std::fs::write(s.root.join("allow-cancel"), "").unwrap();
    let removed = s.connect().call(1, "machine.unforward", params);
    assert_eq!(removed["result"]["removed"], true, "{removed}");
}

#[test]
fn removing_a_machine_cancels_its_forward_without_forgetting_the_other_session() {
    let (rohan, s) = with_forward_master();
    s.json(&["machine", "add", "rohan", "--name", "other", "--session", "other"]);
    let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let mut c = s.connect();
    let added = c.call(1, "machine.forward", json!({"machine": "rohan", "host": "localhost", "port": port}));
    assert!(added["result"]["port"].is_u64(), "{added}");
    let blocked = c.call(2, "machine.rm", json!({"machine": "rohan"}));
    assert_eq!(blocked["error"]["data"]["kind"], "forward_failed", "{blocked}");
    assert_eq!(s.json(&["machine", "ls"])["machines"].as_array().unwrap().len(), 2);
    std::fs::write(s.root.join("allow-cancel"), "").unwrap();
    s.json(&["machine", "rm", "rohan"]);
    assert!(s.root.join("cancelled").exists());
    assert_eq!(s.json(&["machine", "ls"])["machines"][0]["name"], "other");
    s.json(&["machine", "rm", "other"]);
    assert!(rohan.cmd().env("HC_SESSION", "other").args(["server", "stop"]).status().unwrap().success());
}

#[test]
fn a_machine_is_added_renamed_kept_and_forgotten() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    let peer = rohan.json(&["server", "status"])["core"]["id"].clone();

    let added = s.json(&["machine", "add", "can@rohan"]);
    assert_eq!((&added["name"], &added["id"], &added["target"]), (&json!("rohan"), &peer, &json!("can@rohan")));
    assert_eq!((&added["via"], &added["temporary"]), (&json!(false), &json!(false)), "ssh, kept: {added}");

    s.json(&["machine", "rename", "rohan", "vps"]);
    s.hc(&["server", "restart"]);
    let machines = s.json(&["machine", "ls"])["machines"].clone();
    assert_eq!((machines[0]["name"].as_str(), machines.as_array().unwrap().len()), (Some("vps"), 1), "{machines}");

    s.json(&["machine", "rm", "vps"]);
    assert_eq!(s.json(&["machine", "ls"])["machines"], json!([]));
}

#[test]
fn long_host_labels_get_short_names_and_numbered_collisions() {
    let first = Session::new();
    let second = Session::new();
    let third = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("node-07", &first), ("node-08", &second), ("node-09", &third)]));
    for (host, expected) in [
        ("alice@build-runner-staging-eu-west-3-node-07.example.com", "build-runner-staging-eu-west-3-n"),
        ("alice@build-runner-staging-eu-west-3-node-08.example.com", "build-runner-staging-eu-west-3-2"),
        ("alice@build-runner-staging-eu-west-3-node-09.example.com", "build-runner-staging-eu-west-3-3"),
    ] {
        let added = s.json(&["machine", "add", host, "--session", "test"]);
        assert_eq!(added["name"], expected, "{added}");
        assert_eq!(added["target"], host, "the connection target is never truncated");
        assert_eq!(added["session"], "test");
    }
    assert_eq!(s.json(&["machine", "ls"])["machines"].as_array().unwrap().len(), 3);
    let (_, error) = s.err(&["--json", "machine", "add", "other", "--name", "build-runner-staging-eu-west-3-n"]);
    assert_eq!(error["error"]["kind"], "name_taken", "explicit names still reject collisions");
}

#[test]
fn concurrent_machine_adds_allocate_names_from_the_registered_machines() {
    let first = Session::new();
    let second = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("node-07", &first), ("node-08", &second)]);
    let gate = s.root.join("gated-ssh");
    std::fs::write(
        &gate,
        format!(
            "#!/bin/sh\ntouch {root}/\"$1\"\nwhile [ ! -e {root}/release ]; do sleep 0.02; done\nexec {ssh} \"$@\"\n",
            root = s.root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gate, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), gate.display().to_string()));
    let hosts = ["build-runner-staging-eu-west-3-node-07", "build-runner-staging-eu-west-3-node-08"];
    let children: Vec<_> = hosts
        .iter()
        .map(|host| {
            s.cmd()
                .args(["--json", "machine", "add", host])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    wait_until("both adds connecting", || hosts.iter().all(|host| s.root.join(host).exists()));
    touch(&s, "release");
    let mut names: Vec<_> = children
        .into_iter()
        .map(|child| {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["name"].as_str().unwrap().to_string()
        })
        .collect();
    names.sort();
    assert_eq!(names, ["build-runner-staging-eu-west-3-2", "build-runner-staging-eu-west-3-n"]);
}

#[test]
fn a_windows_shell_with_sh_on_path_retries_the_native_line() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let wrapper = s.root.join("msys-ssh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \"$2\" in sh\\ *) exit 0;; esac\nexec {ssh} rohan '{} connect'\n",
            rohan.bin.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), wrapper.display().to_string()));
    let peer = rohan.json(&["server", "status"])["core"]["id"].clone();
    let added = s.json(&["machine", "add", "windows-msys"]);
    assert_eq!(added["id"], peer, "{added}");
    s.json(&["machine", "rm", "windows-msys"]);
}

#[test]
fn powershell_with_git_sh_retries_after_a_mangled_script() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let wrapper = s.root.join("powershell-ssh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \"$2\" in sh\\ *) echo \"is: -c: line 2: syntax error: unexpected end of file from '{{' command on line 1\" >&2; exit 2;; esac\nexec {ssh} rohan '{} connect'\n",
            rohan.bin.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), wrapper.display().to_string()));
    let added = s.json(&["machine", "add", "windows-powershell"]);
    assert_eq!(added["id"], rohan.json(&["server", "status"])["core"]["id"], "{added}");
    s.json(&["machine", "rm", "windows-powershell"]);
}

#[test]
fn localized_windows_shells_connect_to_an_installed_core() {
    for (error, code) in [
        ("'sh' 不是內部或外部命令、可執行的程式或批次檔。", 9009),
        ("sh : 無法辨識 'sh' 詞彙是否為 Cmdlet、函數、指令檔或可執行程式的名稱。", 1),
        ("Der Befehl 'sh' ist entweder falsch geschrieben oder konnte nicht gefunden werden.", 9009),
    ] {
        let rohan = Session::new();
        let mut s = Session::new();
        let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
        let wrapper = s.root.join("localized-ssh");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncase \"$2\" in sh\\ *) cat >&2 <<'ERROR'\n{error}\nERROR\nexit {code};; esac\nexec {ssh} rohan '{} connect'\n",
                rohan.bin.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        s.env.push(("HC_SSH".into(), wrapper.display().to_string()));
        let added = s.json(&["machine", "add", "localized-windows"]);
        assert_eq!(added["id"], rohan.json(&["server", "status"])["core"]["id"], "{added}");
        s.json(&["machine", "rm", "localized-windows"]);
    }
}

#[test]
fn a_missing_unix_core_does_not_try_the_windows_line() {
    let mut s = Session::new();
    let wrapper = s.root.join("missing-unix-ssh");
    let calls = s.root.join("calls");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho call >> '{}'\necho 'herdr-core is not installed here' >&2\nexit 127\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), wrapper.display().to_string()));
    let (_, missing) = s.err(&["--json", "machine", "add", "unix-no-core"]);
    assert_eq!(missing["error"]["kind"], "hc_missing", "{missing}");
    assert_eq!(std::fs::read_to_string(calls).unwrap(), "call\n");
}

#[test]
fn an_ssh_connection_failure_does_not_try_the_windows_line() {
    for via in [false, true] {
        let mut s = Session::new();
        let wrapper = s.root.join("offline-ssh");
        let calls = s.root.join("calls");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\necho call >> '{}'\necho 'Connection timed out' >&2\nexit 255\n", calls.display()),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let wrapper = wrapper.display().to_string();
        let args = if via {
            vec!["--json", "machine", "add", "--via", &wrapper, "--name", "offline"]
        } else {
            s.env.push(("HC_SSH".into(), wrapper.clone()));
            vec!["--json", "machine", "add", "offline"]
        };
        let (_, error) = s.err(&args);
        assert_eq!(error["error"]["kind"], "unreachable", "{error}");
        assert!(error["error"]["message"].as_str().unwrap().ends_with("Connection timed out"), "{error}");
        assert_eq!(std::fs::read_to_string(calls).unwrap(), "call\n", "via={via}: dial only once");
    }
}

#[test]
fn a_windows_probe_keeps_a_native_protocol_mismatch() {
    let mut s = Session::new();
    let wrapper = s.root.join("incompatible-ssh");
    std::fs::write(&wrapper, "#!/bin/sh\ncase \"$2\" in sh\\ *) exit 0;; esac\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"data\":{\"kind\":\"unsupported_generation\"}}}'\n").unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), wrapper.display().to_string()));
    let (_, error) = s.err(&["--json", "machine", "add", "old-windows"]);
    assert_eq!(error["error"]["kind"], "incompatible", "{error}");
}

#[test]
fn a_windows_probe_keeps_native_core_errors() {
    let mut s = Session::new();
    let wrapper = s.root.join("unavailable-ssh");
    std::fs::write(&wrapper, "#!/bin/sh\ncase \"$2\" in sh\\ *) exit 0;; esac\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"message\":\"native startup failed\",\"data\":{\"kind\":\"unavailable\"}}}'\n").unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), wrapper.display().to_string()));
    let (_, error) = s.err(&["--json", "machine", "add", "unavailable-windows"]);
    assert_eq!(error["error"]["kind"], "unavailable", "{error}");
    assert_eq!(error["error"]["message"], "native startup failed", "{error}");
}

#[test]
fn a_windows_machine_with_git_sh_installs_the_native_build_when_missing() {
    for (uname, sh_error, sh_code, missing_error) in [
        ("MINGW64_NT-10.0 x86_64", "", 0, "is not recognized"),
        ("MSYS_NT-10.0 x86_64", "", 0, "is not recognized"),
        ("", "'sh' 不是內部或外部命令、可執行的程式或批次檔。", 9009, "系統找不到指定的路徑。"),
        ("", "sh : 無法辨識 'sh' 詞彙是否為 Cmdlet、函數、指令檔或可執行程式的名稱。", 1, "系統找不到指定的路徑。"),
        (
            "",
            "Der Befehl 'sh' konnte nicht gefunden werden.",
            9009,
            "Das System kann den angegebenen Pfad nicht finden.",
        ),
    ] {
        let rohan = Session::new();
        let mut s = Session::new();
        let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
        let bin = s.root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let releases = s.root.join(format!("releases/core/{}", env!("CARGO_PKG_VERSION")));
        std::fs::create_dir_all(&releases).unwrap();
        std::fs::write(releases.join("windows.zip"), b"windows test build").unwrap();
        std::fs::write(
            releases.join("manifest.json"),
            json!({
                "version": env!("CARGO_PKG_VERSION"), "generation": 1,
                "targets": {"windows-x86_64": {
                    "url": format!("file://{}/windows.zip", releases.display()),
                    "sha256": "2ab258378fc8f9fb3de76603fe051843b98403eb35246087e05a6912ab85b88d"
                }}
            })
            .to_string(),
        )
        .unwrap();
        let wrapper = bin.join("ssh");
        std::fs::write(&wrapper, format!(r#"#!/bin/sh
case "$2" in
  sh\ *) cat >&2 <<'ERROR'
{sh_error}
ERROR
    exit {sh_code};;
  'uname -sm') [ -n '{uname}' ] || {{ echo '無法辨識 uname' >&2; exit 1; }}; echo '{uname}'; exit 0;;
  'cmd /d /c "echo herdr-core-windows"') echo herdr-core-windows; exit 0;;
  powershell\ *) [ -f '{root}/copied' ] || exit 1; touch '{root}/installed'; exit 0;;
  *--version) echo 'herdr-core test'; exit 0;;
esac
if [ ! -f '{root}/installed' ]; then
  case "$2" in
    'cmd /d /c '*"if exist "*"herdr-core is not installed here"*"exit /b 127"*) echo 'herdr-core is not installed here' >&2; exit 127;;
  esac
  echo '{missing_error}' >&2
  exit 1
fi
exec {ssh} rohan '{core} connect'
"#, root = s.root.display(), core = rohan.bin.display())).unwrap();
        let scp = bin.join("scp");
        std::fs::write(
            &scp,
            format!(
                r#"#!/bin/sh
for arg do
  case "$arg" in
    */hc-install.zip) [ "$(cat "$arg")" = 'windows test build' ] || exit 1; zip=yes;;
    */hc-install.ps1) [ -s "$arg" ] || exit 1; script=yes;;
  esac
done
[ "$zip:$script" = yes:yes ] || exit 1
touch '{root}/copied'
"#,
                root = s.root.display()
            ),
        )
        .unwrap();
        for file in [&wrapper, &scp] {
            std::fs::set_permissions(file, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        s.env.push(("PATH".into(), format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())));
        s.env.push(("HC_SSH".into(), wrapper.display().to_string()));
        s.env.push(("HERDR_RELEASES_URL".into(), format!("file://{}", s.root.join("releases").display())));
        let (_, missing) = s.err(&["--json", "machine", "add", "windows-msys"]);
        assert_eq!(missing["error"]["kind"], "hc_missing", "{missing}");
        let added = s.json(&["machine", "add", "windows-msys", "--install"]);
        assert_eq!(added["id"], rohan.json(&["server", "status"])["core"]["id"], "{added}");
        assert!(s.root.join("installed").exists(), "the native installer ran");
        s.json(&["machine", "rm", "windows-msys"]);
    }
}

#[test]
fn a_failed_windows_probe_keeps_the_original_posix_error() {
    let mut s = Session::new();
    let wrapper = s.root.join("closed-ssh");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\ncase \"$2\" in sh\\ *) exit 0;; esac\necho 'Windows retry error' >&2; exit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("HC_SSH".into(), wrapper.display().to_string()));
    let (_, error) = s.err(&["--json", "machine", "add", "posix"]);
    assert_eq!(error["error"]["kind"], "unreachable", "{error}");
    assert!(error["error"]["message"].as_str().unwrap().ends_with("the connection closed"), "{error}");
    assert!(!error.to_string().contains("Windows retry error"), "{error}");
}

#[test]
fn a_machine_shows_the_version_and_build_its_line_last_saw() {
    // Updated there since it was added (hc machine update, or by hand).
    let build = json!(option_env!("HC_BUILD").filter(|b| !b.is_empty()));
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    assert_eq!(s.json(&["machine", "add", "rohan"]).get("build"), Some(&build));
    s.hc(&["server", "stop"]);
    let saved = s.root.join("state/herdr-core/test/machines.json");
    let mut stale: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&saved).unwrap()).unwrap();
    stale[0]["build"] = json!("stale");
    std::fs::write(&saved, stale.to_string().replace(env!("CARGO_PKG_VERSION"), "0.0.1")).unwrap();
    wait_until("version and build refreshed", || {
        let m = &s.json(&["machine", "ls"])["machines"][0];
        m["version"] == env!("CARGO_PKG_VERSION") && m.get("build") == Some(&build)
    });
}

#[test]
fn another_session_on_the_same_box_is_another_machine() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    let first = s.json(&["machine", "add", "rohan"]);
    let other = s.json(&["machine", "add", "rohan", "--session", "scratch", "--name", "rohan-scratch"]);
    s.json(&["machine", "rm", "rohan-scratch"]); // else its line starts that core again
    // A dial already on its way when the machine was removed can still start
    // that core (the fake ssh's `hc connect` outlives it): stop until none comes back.
    let stop = || {
        let out = rohan.cmd().env("HC_SESSION", "scratch").args(["server", "stop"]).output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["stopped"] == true
    };
    wait_until("no scratch core comes back", || {
        stop();
        std::thread::sleep(std::time::Duration::from_millis(300));
        !stop()
    });
    assert_ne!(other["id"], first["id"]);
    assert_eq!(other["session"], "scratch");
}

#[test]
fn interactive_add_uses_the_same_ssh_target_for_login_and_install() {
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/herdr-core");
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("bare", &bare)]);
    let wrapper =
        executable(&s, &format!("#!/bin/sh\n[ \"$1\" = ssh://can@bare:2222 ] || exit 255\nexec {ssh} \"$@\"\n"));
    s.env.push(("HC_SSH".into(), wrapper));
    let t = run(&s, &["sh", "-c", &format!("{BIN} machine add can@bare:2222 --install; echo added-$?; sleep 100")]);
    wait_until("interactive add finished", || text(&s, &t).contains("added-"));
    let screen = text(&s, &t);
    assert!(screen.contains("added-0"), "{screen}");
    assert_eq!(s.json(&["machine", "ls"])["machines"][0]["target"], "ssh://can@bare:2222");
    bare.bin = bare.root.join(".local/bin/herdr-core");
    assert!(bare.bin.exists(), "installed through the normalized target");
}

#[test]
fn a_box_that_asks_for_a_code_is_added_from_a_terminal() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let attempts = s.root.join("ssh-attempts");
    let wrapper = executable(&s, &format!("#!/bin/sh\necho dial >> {}\nexec {ssh} \"$@\"\n", attempts.display()));
    s.env.push(("HC_SSH".into(), wrapper));
    s.env.push(("HC_RECONNECT_MS".into(), "100".into()));
    let (_, piped) = s.err(&["--json", "machine", "add", "otp-rohan"]);
    assert_eq!(piped["error"]["kind"], "needs_login", "{piped}");

    let t = run(&s, &["sh", "-c", &format!("{BIN} machine add otp-rohan; echo added-$?; sleep 100")]);
    wait_until("the code prompt", || text(&s, &t).contains("Verification code:"));
    s.json(&["send", &t, "123456"]);
    wait_until("added", || text(&s, &t).contains("added-0"));
    assert_eq!(s.json(&["machine", "ls"])["machines"][0]["name"], "otp-rohan");

    // The login lapses and the line drops: the line waits for a person.
    // (Connected first: the line's first dial is what starts hc there.)
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::remove_file(s.root.join("otp-ok")).unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("needs login", || s.json(&["machine", "ls"])["machines"][0]["state"] == "needs_login");
    let before = std::fs::read_to_string(&attempts).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert_eq!(std::fs::read_to_string(&attempts).unwrap(), before, "authentication must not retry rapidly");
    let t = run(&s, &["sh", "-c", &format!("{BIN} machine login otp-rohan; sleep 100")]);
    wait_until("the code prompt", || text(&s, &t).contains("Verification code:"));
    s.json(&["send", &t, "123456"]);
    wait_until("the line back at once", || text(&s, &t).contains("logged in to otp-rohan: connected"));
}

#[test]
fn a_box_without_hc_gets_this_one_when_you_say_yes() {
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/herdr-core"); // nothing there: no hc on that box
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("bare", &bare)]));
    let (_, piped) = s.err(&["--json", "machine", "add", "bare"]);
    assert_eq!(piped["error"]["kind"], "hc_missing");
    assert!(piped["error"]["hint"].as_str().unwrap().contains("in a terminal"), "{piped}");

    let t = run(&s, &["sh", "-c", &format!("{BIN} machine add bare; echo added-$?; sleep 100")]);
    wait_until("the offer", || text(&s, &t).contains("[Y/n]"));
    s.json(&["send", &t, "y"]);
    wait_until("added", || text(&s, &t).contains("added-0"));
    bare.bin = bare.root.join(".local/bin/herdr-core");
    assert!(bare.bin.exists() && bare.root.join(".local/bin/hc").exists(), "installed, with hc beside it");
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");

    let before = bare.json(&["server", "status"])["pid"].clone();
    let updated = s.json(&["machine", "update", "bare"]);
    assert!(updated["version"].as_str().is_some_and(|v| v.starts_with("hc ")), "{updated}");
    assert_ne!(bare.json(&["server", "status"])["pid"], before, "its core restarted on the new binary");
    wait_until("connected again", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
}

#[test]
fn a_machine_reached_through_any_command_works_like_one_over_ssh() {
    let rohan = Session::new();
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/herdr-core"); // no hc there
    let s = Session::new();
    // The fake ssh stands in for a provider's own command; hc's ssh is not involved.
    let (_, command) = fake_ssh(&s, &[("rohan", &rohan), ("bare", &bare)]);
    let via = format!("{command} rohan");
    let (_, nameless) = s.err(&["--json", "machine", "add", "--via", &via]);
    assert_eq!(nameless["error"]["kind"], "invalid_params", "{nameless}");

    let added = s.json(&["machine", "add", "--via", &via, "--name", "box", "--temp"]);
    let reach = |m: &serde_json::Value| (m["target"].clone(), m["via"].clone(), m["temporary"].clone());
    assert_eq!(reach(&added), (json!(via), json!(true), json!(true)), "{added}");
    let out = s.hc(&["exec", "--on", "box", "echo", "hi there"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hi there\n");
    s.hc(&["server", "restart"]);
    wait_until("back, as it was", || {
        let m = s.json(&["machine", "ls"])["machines"][0].clone();
        m["state"] == "connected" && reach(&m) == reach(&added)
    });

    // Some connection wrappers collapse all remote failures to exit code 1.
    // A box without hc still gets this one through that command; --install approves the copy.
    let bare_via = format!("f() {{ {command} bare \"$@\" || exit 1; }}; f");
    let (_, missing) = s.err(&["--json", "machine", "add", "--via", &bare_via, "--name", "bare"]);
    assert_eq!(missing["error"]["kind"], "hc_missing", "{missing}");
    s.json(&["machine", "add", "--via", &bare_via, "--name", "bare", "--install"]);
    bare.bin = bare.root.join(".local/bin/herdr-core"); // so it is stopped at the end
    assert!(bare.bin.exists());
    s.json(&["machine", "rm", "box"]);
}

#[test]
fn a_login_banner_does_not_get_in_the_way() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "noisy-rohan"]);
}

#[test]
fn adding_says_what_went_wrong_and_saves_nothing() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan), ("self", &s)]));
    s.json(&["machine", "add", "rohan"]);
    let kind = |args: &[&str]| s.err(&[&["--json", "machine"], args].concat()).1["error"]["kind"].clone();

    assert_eq!(kind(&["add", "nohc"]), "hc_missing");
    let (_, down) = s.err(&["--json", "machine", "add", "down"]);
    assert_eq!(down["error"]["kind"], "unreachable");
    assert!(down["error"]["message"].as_str().unwrap().contains("Could not resolve"), "{down}");
    assert_eq!(kind(&["add", "self"]), "invalid_params");
    assert_eq!(kind(&["add", "rohan"]), "already_added");
    assert_eq!(kind(&["add", "rohan", "--name", "again"]), "already_added");
    // The same core reached at another address: a copy of rohan's disk.
    let (_, copy) = s.err(&["--json", "machine", "add", "can@rohan-copy", "--name", "copy"]);
    assert!(copy["error"]["message"].as_str().unwrap().contains("looks like a copy of rohan"), "{copy}");
    for bad in ["Rohan", "t7", "a b", "-x", ""] {
        assert_eq!(kind(&["add", "rohan", &format!("--name={bad}")]), "invalid_params", "{bad:?}");
    }
    assert_eq!(kind(&["rename", "nope", "x"]), "machine_unknown");
    assert_eq!(kind(&["rm", "nope"]), "machine_unknown");
    assert_eq!(s.json(&["machine", "ls"])["machines"].as_array().unwrap().len(), 1);
}

#[test]
fn each_machine_reports_its_home_shell_os_arch_integration_and_bin() {
    let rohan = Session::new();
    let resources = rohan.root.join(".local/share").join(option_env!("HC_DATA_DIR").unwrap_or("herdr-core"));
    std::fs::create_dir_all(resources.join("shell-integration")).unwrap();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.push(("SHELL".into(), "/bin/zsh".into()));
    let here = json!({
        "home": s.root,
        "shell": if cfg!(target_os = "macos") { json!(["/bin/zsh", "-l"]) } else { json!(["/bin/zsh"]) },
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "integration": null,
        "bin": null,
    });
    let facts = |v: &serde_json::Value| {
        assert!(v.get("bin").is_some(), "{v}");
        json!({
            "home": v["home"], "shell": v["shell"], "os": v["os"], "arch": v["arch"], "integration": v["integration"],
            "bin": v["bin"],
        })
    };
    assert_eq!(facts(&s.json(&["server", "status"])), here);
    assert_eq!(facts(&s.connect().call(1, "hello", json!({}))["result"]), here);

    s.json(&["machine", "add", "rohan"]);
    let rohan_here = json!({
        "home": rohan.root,
        "shell": if cfg!(target_os = "macos") { json!(["/bin/sh", "-l"]) } else { json!(["/bin/sh"]) },
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "integration": resources,
        "bin": null,
    });
    assert_eq!(facts(&s.json(&["machine", "ls"])["machines"][0]), rohan_here);

    std::fs::remove_dir_all(&resources).unwrap();
    wait_until("a connected machine's facts refreshed", || {
        s.json(&["machine", "ls"])["machines"][0]["integration"].is_null()
    });
}

#[test]
fn subscribers_hear_every_machine_change_and_see_machines_in_snapshots() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, &rohan);
    s.env.push(("HC_SSH".into(), ssh));
    s.env.push(("HC_RECONNECT_MS".into(), "200".into()));
    assert_eq!(s.json(&["machine", "ls"])["machines"], json!([]));
    let mut events = s.connect();
    let hello = events.call(0, "hello", json!({}));
    assert!(hello["result"]["features"].as_array().unwrap().contains(&json!("machine_events")), "{hello}");
    assert_eq!(events.call(1, "events.subscribe", json!({}))["result"]["machines"], json!([]));
    let mut next =
        || next_event(&mut events, |m| m["method"] == "event" && m["params"]["type"] == "machine")["params"].clone();

    s.json(&["machine", "add", "rohan"]);
    let added = next();
    assert_eq!(
        (&added["machine"], &added["data"]["name"], &added["data"]["state"]),
        (&json!("rohan"), &json!("rohan"), &json!("connecting")),
        "{added}"
    );
    assert_eq!(next()["data"]["state"], "connected");

    std::fs::write(s.root.join("down"), "").unwrap();
    let pid: i32 = std::fs::read_to_string(&line_pid).unwrap().trim().parse().unwrap();
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    assert_eq!(next()["data"]["state"], "connecting");
    let unreachable = next();
    assert_eq!(unreachable["data"]["state"], "unreachable", "{unreachable}");
    let mut late = s.connect();
    let snapshot = late.call(1, "events.subscribe", json!({}));
    assert_eq!(snapshot["result"]["machines"][0]["state"], "unreachable", "{snapshot}");
    std::fs::remove_file(s.root.join("down")).unwrap();
    assert_eq!(next()["data"]["state"], "connected");
    let missed = next_event(&mut late, |m| m["method"] == "missed");
    assert_eq!(missed["params"]["machines"][0]["state"], "connected", "{missed}");

    s.json(&["machine", "rename", "rohan", "vps"]);
    let mut next =
        || next_event(&mut late, |m| m["method"] == "event" && m["params"]["type"] == "machine")["params"].clone();
    let renamed = next();
    assert_eq!((&renamed["machine"], &renamed["data"]["name"]), (&json!("vps"), &json!("vps")), "{renamed}");
    s.json(&["machine", "rm", "vps"]);
    let removed = next();
    assert_eq!((&removed["machine"], &removed["data"]["state"]), (&json!("vps"), &json!("removed")), "{removed}");
}

#[test]
fn a_mac_whose_server_is_inside_its_host_app_is_reached_there_and_never_replaced() {
    use herdr_core::brand::{HOST_APP, HOST_INTEGRATION, bundled_executable};
    let mut mac = Session::new();
    mac.bin = mac.root.join("bin/herdr-core");
    let app = mac.root.join("Applications").join(if HOST_APP.is_empty() { "Host.app" } else { HOST_APP });
    let exe = app.join("Contents/Library/LoginItems").join(bundled_executable());
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::copy(BIN, &exe).unwrap();
    let folder = app.join(HOST_INTEGRATION);
    std::fs::create_dir_all(folder.join("shell-integration")).unwrap();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("mac", &mac)]));
    if HOST_APP.is_empty() {
        let (_, missing) = s.err(&["--json", "machine", "add", "mac"]);
        assert_eq!(missing["error"]["kind"], "hc_missing", "a build with no host app looks in none: {missing}");
        return;
    }
    let added = s.json(&["machine", "add", "mac"]);
    assert_eq!(added["integration"], folder.canonicalize().unwrap().display().to_string(), "{added}");
    let (_, refused) = s.err(&["--json", "machine", "update", "mac"]);
    assert_eq!(refused["error"]["kind"], "app_managed", "{refused}");
    assert!(std::fs::read_dir(mac.root.join(".local/bin")).is_err(), "nothing was installed beside it");
    let local = mac.root.join(".local/bin").join(herdr_core::brand::EXECUTABLE);
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::copy(BIN, &local).unwrap();
    s.json(&["machine", "update", "mac"]);
}

#[test]
fn a_dev_app_session_is_reached_through_the_dev_apps_server_and_others_through_the_release_apps() {
    use herdr_core::brand::{HOST_APP, HOST_INTEGRATION, bundled_executable};
    let Some(name) = HOST_APP.strip_suffix(".app") else {
        return;
    };
    let dev_app = format!("{name} Dev.app");
    let install_app = |mac: &Session, app: &str| {
        let app = mac.root.join("Applications").join(app);
        let exe = app.join("Contents/Library/LoginItems").join(bundled_executable());
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::copy(BIN, &exe).unwrap();
        let folder = app.join(HOST_INTEGRATION);
        std::fs::create_dir_all(folder.join("shell-integration")).unwrap();
        folder.canonicalize().unwrap().display().to_string()
    };
    let mut dev = Session::new();
    dev.bin = dev.root.join("bin/herdr-core");
    let dev_only = install_app(&dev, &dev_app);
    let mut both = Session::new();
    both.bin = both.root.join("bin/herdr-core");
    let both_dev = install_app(&both, &dev_app);
    let both_release = install_app(&both, HOST_APP);
    fn stop_dev_app(mac: &Session) -> bool {
        let out = mac.program(BIN).env("HC_SESSION", "dev-app").args(["server", "stop"]).output().ok();
        out.and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
            .is_some_and(|reply| reply["stopped"] == true)
    }
    struct StopsDevApp<'a>([&'a Session; 2]);
    impl Drop for StopsDevApp<'_> {
        fn drop(&mut self) {
            for mac in self.0 {
                for _ in 0..10 {
                    stop_dev_app(mac);
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    if !stop_dev_app(mac) {
                        break;
                    }
                }
            }
        }
    }
    let _stops = StopsDevApp([&dev, &both]);
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("dev", &dev), ("both", &both)]));

    let added = s.json(&["machine", "add", "dev", "--session", "dev-app"]);
    assert_eq!(added["integration"], dev_only, "only the dev app there: {added}");
    let (_, refused) = s.err(&["--json", "machine", "update", "dev"]);
    assert_eq!(refused["error"]["kind"], "app_managed", "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().ends_with(&format!("inside {name} Dev")), "{refused}");
    assert!(std::fs::read_dir(dev.root.join(".local/bin")).is_err(), "nothing was installed beside it");

    let added = s.json(&["machine", "add", "both", "--session", "dev-app"]);
    assert_eq!(added["integration"], both_dev, "a dev-app dial runs the dev app's server: {added}");
    let added = s.json(&["machine", "add", "both", "--name", "both-release"]);
    assert_eq!(added["integration"], both_release, "a default dial runs the release app's server: {added}");
    let (_, refused) = s.err(&["--json", "machine", "update", "both-release"]);
    assert!(refused["error"]["message"].as_str().unwrap().ends_with(&format!("inside {name}")), "{refused}");

    s.json(&["machine", "rm", "both"]);
    wait_until("no dev-app core comes back", || {
        stop_dev_app(&both);
        std::thread::sleep(std::time::Duration::from_millis(300));
        !stop_dev_app(&both)
    });
    let local = both.root.join(".local/bin").join(herdr_core::brand::EXECUTABLE);
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::copy(BIN, &local).unwrap();
    let added = s.json(&["machine", "add", "both", "--session", "dev-app"]);
    assert_eq!(added["integration"], json!(null), "~/.local/bin still comes first: {added}");
}

#[test]
fn a_mac_whose_app_check_does_not_answer_cleanly_is_never_installed_to() {
    use herdr_core::brand::{HOST_APP, bundled_executable};
    if HOST_APP.is_empty() {
        return;
    }
    let (ssh_lost_the_line, check_killed) = (255, 137);
    for code in [ssh_lost_the_line, check_killed] {
        let failing_check = |mac: &Session| {
            let fakebin = mac.root.join("fakebin");
            std::fs::create_dir_all(&fakebin).unwrap();
            let sh = fakebin.join("sh");
            std::fs::write(
                &sh,
                format!("#!/bin/sh\ncase \"$*\" in *'case \"$p\" in'*) exit {code};; esac\nexec /bin/sh \"$@\"\n"),
            )
            .unwrap();
            std::fs::set_permissions(&sh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        };
        let mut bare = Session::new();
        bare.bin = bare.root.join("bin/herdr-core");
        failing_check(&bare);
        let mut app = Session::new();
        app.bin = app.root.join("bin/herdr-core");
        let exe =
            app.root.join("Applications").join(HOST_APP).join("Contents/Library/LoginItems").join(bundled_executable());
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::copy(BIN, &exe).unwrap();
        let mut s = Session::new();
        s.env.push(fake_ssh(&s, &[("bare", &bare), ("app", &app)]));

        let (_, refused) = s.err(&["--json", "machine", "add", "bare", "--install"]);
        assert!(refused["error"]["hint"].as_str().unwrap().contains("could not run"), "exit {code}: {refused}");
        assert!(std::fs::read_dir(bare.root.join(".local/bin")).is_err(), "exit {code}: nothing installed on add");

        s.json(&["machine", "add", "app"]);
        failing_check(&app);
        let (_, refused) = s.err(&["--json", "machine", "update", "app"]);
        assert!(refused["error"]["hint"].as_str().unwrap().contains("could not run"), "exit {code}: {refused}");
        assert!(std::fs::read_dir(app.root.join(".local/bin")).is_err(), "exit {code}: nothing installed on update");
    }
}

#[test]
fn a_linux_desktop_whose_server_is_app_managed_is_reached_there_and_never_replaced() {
    use herdr_core::brand::{EXECUTABLE, HOST_APP, HOST_CONFIG};
    let linux_dir = HOST_CONFIG.split('/').next().unwrap_or("");
    let install_fake_uname = |host: &Session| {
        let fakebin = host.root.join("fakebin");
        std::fs::create_dir_all(&fakebin).unwrap();
        let uname = fakebin.join("uname");
        std::fs::write(
            &uname,
            format!(
                "#!/bin/sh\nif [ \"$1\" = -s ]; then echo Linux; else echo \"Linux {}\"; fi\n",
                std::env::consts::ARCH
            ),
        )
        .unwrap();
        std::fs::set_permissions(&uname, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    };

    let mut share_host = Session::new();
    share_host.bin = share_host.root.join("bin/herdr-core");
    install_fake_uname(&share_host);
    let share_exe = share_host
        .root
        .join(".local/share")
        .join(if linux_dir.is_empty() { "zen-term" } else { linux_dir })
        .join(EXECUTABLE);
    std::fs::create_dir_all(share_exe.parent().unwrap()).unwrap();
    std::fs::copy(BIN, &share_exe).unwrap();

    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("linux-share", &share_host)]));
    if HOST_APP.is_empty() || linux_dir.is_empty() {
        let (_, missing) = s.err(&["--json", "machine", "add", "linux-share"]);
        assert_eq!(missing["error"]["kind"], "hc_missing", "a build with no host app looks in none: {missing}");
        return;
    }

    let app = HOST_APP.trim_end_matches(".app");
    s.json(&["machine", "add", "linux-share", "--install"]);
    assert!(
        std::fs::read_dir(share_host.root.join(".local/bin")).is_err(),
        "add --install wrote nothing to ~/.local/bin"
    );
    let (_, refused) = s.err(&["--json", "machine", "update", "linux-share"]);
    assert_eq!(refused["error"]["kind"], "app_managed", "{refused}");
    assert_eq!(refused["error"]["hint"], format!("update {app} on linux-share; it updates its own server"));
    assert!(std::fs::read_dir(share_host.root.join(".local/bin")).is_err(), "update wrote nothing to ~/.local/bin");

    for (label, rel, on_path) in [
        ("linux-usr-bin", format!("usr/bin/{EXECUTABLE}"), true),
        ("linux-usr-lib", format!("usr/lib/{linux_dir}/{EXECUTABLE}"), false),
    ] {
        let mut host = Session::new();
        let exe = host.root.join(&rel);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::copy(BIN, &exe).unwrap();
        host.bin = if on_path { exe } else { host.root.join("bin/herdr-core") };
        install_fake_uname(&host);

        let mut client = Session::new();
        client.env.push(("HC_LINUX_PREFIX".into(), host.root.join("usr").display().to_string()));
        client.env.push(fake_ssh(&client, &[(label, &host)]));
        client.json(&["machine", "add", label]);
        assert!(std::fs::read_dir(host.root.join(".local/bin")).is_err(), "{label}: add wrote nothing");
        let (_, refused) = client.err(&["--json", "machine", "update", label]);
        assert_eq!(refused["error"]["kind"], "app_managed", "{label}: {refused}");
        assert_eq!(refused["error"]["hint"], format!("update {app} on {label}; it updates its own server"));
        assert!(std::fs::read_dir(host.root.join(".local/bin")).is_err(), "{label}: update wrote nothing");
    }

    let local_dir = share_host.root.join(".local/bin");
    let local = local_dir.join(EXECUTABLE);
    std::fs::create_dir_all(&local_dir).unwrap();
    std::os::unix::fs::symlink(&share_exe, &local).unwrap();
    let (_, refused) = s.err(&["--json", "machine", "update", "linux-share"]);
    assert_eq!(refused["error"]["kind"], "app_managed", "symlink to app-managed install: {refused}");
    assert!(std::fs::symlink_metadata(&local).unwrap().file_type().is_symlink(), "symlink stays intact");
    std::fs::remove_file(&local).unwrap();

    let mut mac_shared_home = Session::new();
    mac_shared_home.bin = mac_shared_home.root.join("bin/herdr-core");
    let mac_fakebin = mac_shared_home.root.join("fakebin");
    std::fs::create_dir_all(&mac_fakebin).unwrap();
    let mac_uname = mac_fakebin.join("uname");
    std::fs::write(&mac_uname, "#!/bin/sh\nif [ \"$1\" = -s ]; then echo Darwin; else echo 'Darwin arm64'; fi\n")
        .unwrap();
    std::fs::set_permissions(&mac_uname, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mac_linux_share = mac_shared_home.root.join(".local/share").join(linux_dir).join(EXECUTABLE);
    std::fs::create_dir_all(mac_linux_share.parent().unwrap()).unwrap();
    std::fs::copy(BIN, &mac_linux_share).unwrap();
    let mut mac_client = Session::new();
    mac_client.env.push(fake_ssh(&mac_client, &[("mac-shared", &mac_shared_home)]));
    let (_, missing) = mac_client.err(&["--json", "machine", "add", "mac-shared"]);
    assert_eq!(missing["error"]["kind"], "hc_missing", "macOS ignores Linux desktop paths: {missing}");

    if cfg!(target_os = "linux") {
        std::fs::copy(BIN, &local).unwrap();
        s.json(&["machine", "update", "linux-share"]);
    }
}
