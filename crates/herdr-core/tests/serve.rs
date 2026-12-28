#![cfg(unix)]

mod common;

use common::*;
use serde_json::json;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;

fn fetch(port: u16, target: &str, host: &str) -> (u16, String) {
    request("GET", port, target, host)
}

fn load(url: &str) -> (u16, String) {
    let (host, path) = url.strip_prefix("http://").and_then(|rest| rest.split_once('/')).unwrap();
    let port = host.split_once(':').unwrap().1.parse().unwrap();
    fetch(port, &format!("/{path}"), host)
}

fn request(method: &str, port: u16, target: &str, host: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(stream, "{method} {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let status = answer[9..12].parse().unwrap();
    (status, answer)
}

#[test]
fn a_served_folder_answers_through_its_token_until_stopped() {
    let s = Session::new();
    let dir = test_tmp().join(format!("hc-serve-{}", std::process::id()));
    let site = dir.join("site");
    std::fs::create_dir_all(site.join("data")).unwrap();
    std::fs::create_dir(site.join("meeting notes")).unwrap();
    std::fs::write(site.join("index.html"), "<h1>hi</h1>").unwrap();
    std::fs::write(site.join("data/a.json"), r#"{"a":1}"#).unwrap();
    std::fs::write(dir.join("secret.txt"), "secret").unwrap();
    let folder = site.to_str().unwrap();

    s.json(&["server", "status"]);
    let mut c = s.connect();
    let url = c.call(1, "folder.serve", json!({"folder": folder}))["result"]["url"].as_str().unwrap().to_string();
    assert_eq!(c.call(2, "folder.serve", json!({"folder": folder}))["result"]["url"], url, "served once");
    let rest = url.strip_prefix("http://127.0.0.1:").unwrap();
    let (port, token) = rest.trim_end_matches('/').split_once('/').unwrap();
    let port: u16 = port.parse().unwrap();
    let host = format!("127.0.0.1:{port}");

    let (status, answer) = fetch(port, &format!("/{token}/data/a.json"), &host);
    assert_eq!(status, 200, "{answer}");
    assert!(answer.contains("Content-Type: application/json") && answer.ends_with(r#"{"a":1}"#), "{answer}");
    let (status, answer) = request("HEAD", port, &format!("/{token}/data/a.json"), &host);
    assert_eq!(status, 200, "{answer}");
    assert!(answer.contains("Content-Length: 7\r\n") && answer.ends_with("\r\n\r\n"), "{answer}");
    let (status, answer) = fetch(port, &format!("/{token}/"), &format!("localhost:{port}"));
    assert!(status == 200 && answer.contains("text/html") && answer.ends_with("<h1>hi</h1>"), "{answer}");
    let (status, answer) = fetch(port, &format!("/{token}/meeting%20notes"), &host);
    assert_eq!(status, 301, "{answer}");
    assert!(answer.contains(&format!("Location: /{token}/meeting%20notes/\r\n")), "{answer}");
    assert_eq!(fetch(port, "/data/a.json", &host).0, 404, "no token");
    assert_eq!(fetch(port, &format!("/{token}/data/a.json"), &format!("rebound.example:{port}")).0, 404);
    assert_eq!(fetch(port, &format!("/{token}/../secret.txt"), &host).0, 404, "above the folder");
    assert_eq!(fetch(port, &format!("/{token}/%2e%2e/secret.txt"), &host).0, 404, "above the folder, encoded");

    let mut idle = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    idle.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    write!(idle, "GET /{token}/ HTTP/1.1\r\nHost: {host}\r\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let stopped = c.call(3, "folder.stop", json!({"folder": folder}));
    assert_eq!(stopped["result"]["stopped"], true);
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err(), "its port closed");
    let mut answer = [0; 1];
    match idle.read(&mut answer) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("its connections should close: {other:?}"),
    }
    assert_eq!(c.call(4, "folder.stop", json!({"folder": folder}))["result"]["stopped"], false);
    let again = c.call(7, "folder.serve", json!({"folder": folder}))["result"]["url"].clone();
    assert_eq!(again, url, "served again at the origin and token it had, so a restored page's history still loads");
    assert_eq!(fetch(port, &format!("/{token}/data/a.json"), &host).0, 200, "served again");
    assert_eq!(c.call(8, "folder.stop", json!({"folder": folder}))["result"]["stopped"], true);
    let missing = c.call(5, "folder.serve", json!({"folder": dir.join("nope").to_str().unwrap()}));
    assert_eq!(missing["error"]["data"]["kind"], "not_found");
    assert_eq!(c.call(6, "folder.serve", json!({"folder": "site"}))["error"]["data"]["kind"], "invalid_params");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_unlisted_file_is_sent_whole_as_text_or_a_download_and_never_as_markup() {
    let s = Session::new();
    let markup = format!("<!DOCTYPE html><script>alert(1)</script>{}", "\u{e9}".repeat(8 << 10));
    std::fs::write(s.root.join("page"), &markup).unwrap();
    std::fs::write(s.root.join("blob.bin"), "<svg>\0</svg>").unwrap();
    s.json(&["server", "status"]);
    let mut c = s.connect();
    let url = c.call(1, "folder.serve", json!({"folder": s.root}))["result"]["url"].as_str().unwrap().to_string();
    let (host, token) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
    let port = host.split_once(':').unwrap().1.parse().unwrap();
    for (name, kind, content) in [
        ("page", "text/plain; charset=utf-8", markup.as_str()),
        ("blob.bin", "application/octet-stream", "<svg>\0</svg>"),
    ] {
        for (method, body) in [("GET", content), ("HEAD", "")] {
            let (status, answer) = request(method, port, &format!("/{token}{name}"), host);
            let (head, sent) = answer.split_once("\r\n\r\n").unwrap();
            assert_eq!(status, 200, "{method} {name}");
            assert!(head.contains(&format!("Content-Type: {kind}\r\n")), "{method} {name}: {head}");
            assert!(head.contains(&format!("Content-Length: {}\r\n", content.len())), "{method} {name}: {head}");
            assert!(head.contains("X-Content-Type-Options: nosniff"), "{method} {name}: {head}");
            assert!(sent == body, "{method} {name}: sent {} bytes", sent.len());
        }
    }
}

#[test]
fn a_machine_serves_its_own_folder() {
    let remote = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &remote)]));
    s.json(&["machine", "add", "rohan"]);
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    let folder = remote.root.to_str().unwrap();
    let mut c = s.connect();
    let url = c.call(1, "folder.serve", json!({"on": "rohan", "folder": folder}))["result"]["url"].clone();
    assert_eq!(remote.connect().call(1, "folder.serve", json!({"folder": folder}))["result"]["url"], url);
    assert_eq!(c.call(2, "folder.stop", json!({"folder": folder}))["result"]["stopped"], false, "not served here");
    assert_eq!(c.call(3, "folder.stop", json!({"on": "rohan", "folder": folder}))["result"]["stopped"], true);
}

#[test]
fn a_replaced_peer_connection_still_serves_until_explicitly_stopped() {
    let s = Session::new();
    let hello = json!({"framed": true, "core": {"id": "peer", "name": "peer"}});
    let mut old = framed::Framed::open_with(&s, hello.clone());
    let mut replacement = framed::Framed::open_with(&s, hello);
    assert!(replacement.call("server.status", json!({}))["result"].is_object());

    let params = json!({"folder": s.root});
    let reply = old.call("folder.serve", params.clone());
    let authority = reply["result"]["url"].as_str().unwrap().split('/').nth(2).unwrap();
    let mut stream = std::net::TcpStream::connect(authority).unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_millis(300))).unwrap();
    drop(old);
    assert!(matches!(
        stream.read(&mut [0]),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
    ));
    assert_eq!(replacement.call("folder.stop", params)["result"]["stopped"], true);
}

#[test]
fn only_the_relay_that_registered_a_host_may_remove_it() {
    let s = Session::new();
    std::fs::write(s.root.join("index.html"), "served").unwrap();
    let mut peer = framed::Framed::open_with(&s, json!({"framed": true, "core": {"id": "peer", "name": "peer"}}));
    let served = peer.call("folder.serve", json!({"folder": s.root}));
    let url = served["result"]["url"].as_str().unwrap();
    let (port, path) = url.strip_prefix("http://127.0.0.1:").unwrap().split_once('/').unwrap();
    let port: u16 = port.parse().unwrap();
    let path = format!("/{path}");
    let local = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let host = format!("localhost:{local}");
    let params = json!({"ports": {port.to_string(): local}});

    let direct = framed::Framed::open(&s).call("folder.forward_ports", params.clone());
    assert_eq!(direct["error"]["data"]["kind"], "denied");
    assert_eq!(fetch(port, &path, &host).0, 404);
    assert_eq!(peer.call("folder.forward_ports", params)["result"], json!({}));
    assert_eq!(fetch(port, &path, &host).0, 200);

    let mut other = framed::Framed::open_with(&s, json!({"framed": true, "core": {"id": "other", "name": "other"}}));
    assert_eq!(other.call("folder.forward_ports", json!({"ports": {}}))["result"], json!({}));
    assert_eq!(fetch(port, &path, &host).0, 200);
    drop(peer);
    wait_until("the relay's Host registration expires", || fetch(port, &path, &host).0 == 404);
    assert_eq!(fetch(port, &path, &format!("127.0.0.1:{port}")).0, 200);
}

#[test]
fn a_renamed_folder_can_be_stopped_by_its_registered_path() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let site = s.root.join("site");
    std::fs::create_dir(&site).unwrap();
    let params = json!({"folder": site});
    let mut c = s.connect();
    let answer = c.call(1, "folder.serve", params.clone());
    let url = answer["result"]["url"].as_str().unwrap();
    let authority = url.split('/').nth(2).unwrap();
    std::fs::rename(site, s.root.join("moved")).unwrap();
    let stopped = c.call(2, "folder.stop", params);
    assert_eq!(stopped["result"]["stopped"], true, "{stopped}");
    assert!(std::net::TcpStream::connect(authority).is_err());
}

#[test]
fn serving_a_retargeted_alias_uses_the_new_folder() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let old = s.root.join("old");
    let new = s.root.join("new");
    let alias = s.root.join("site");
    std::fs::create_dir(&old).unwrap();
    std::fs::create_dir(&new).unwrap();
    std::os::unix::fs::symlink(&old, &alias).unwrap();
    let params = json!({"folder": alias});
    let mut c = s.connect();
    let original = c.call(1, "folder.serve", params.clone())["result"]["url"].clone();
    let before = c.call(2, "folder.watch", params.clone())["result"]["stamp"].clone();

    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&new, &alias).unwrap();
    let reply = c.call(3, "folder.serve", params.clone());
    let url = reply["result"]["url"].as_str().unwrap();
    assert_ne!(url, original.as_str().unwrap());
    let after = c.call(4, "folder.watch", params)["result"]["stamp"].clone();
    assert_eq!(after, c.call(5, "folder.watch", json!({"folder": new}))["result"]["stamp"]);
    assert_ne!(after, before);
}

#[test]
fn a_watch_answers_on_change_and_ends_with_its_folder() {
    let s = Session::new();
    let site = test_tmp().join(format!("hc-watch-{}", std::process::id()));
    std::fs::create_dir_all(&site).unwrap();
    std::fs::write(site.join("index.html"), "one").unwrap();
    let folder = site.to_str().unwrap().to_string();
    s.json(&["server", "status"]);
    let mut c = s.connect();
    assert_eq!(c.call(1, "folder.watch", json!({"folder": folder}))["error"]["data"]["kind"], "not_found", "unserved");
    let url = c.call(2, "folder.serve", json!({"folder": folder}))["result"]["url"].as_str().unwrap().to_owned();
    assert_eq!(load(&url).0, 200, "the page loads its file");
    let now = c.call(3, "folder.watch", json!({"folder": folder}))["result"].clone();
    assert_eq!(now["changed"], false);
    let stamp = now["stamp"].as_str().unwrap().to_string();
    let started = std::time::Instant::now();
    let quiet = c.call(4, "folder.watch", json!({"folder": folder, "since": stamp, "timeout": 0.15}))["result"].clone();
    assert_eq!(quiet, json!({"stamp": stamp, "changed": false}), "nothing written");
    assert!(started.elapsed() >= std::time::Duration::from_millis(150));

    let writer = {
        let site = site.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            std::fs::write(site.join("index.html"), "updated").unwrap();
        })
    };
    let changed = c.call(5, "folder.watch", json!({"folder": folder, "since": stamp, "timeout": 5}))["result"].clone();
    writer.join().unwrap();
    assert_eq!(changed["changed"], true);
    let settled = changed["stamp"].clone();
    let after =
        c.call(6, "folder.watch", json!({"folder": folder, "since": settled, "timeout": 0.5}))["result"].clone();
    assert_eq!(after["changed"], false, "no change after settle: {after}");

    let stop = {
        let folder = folder.clone();
        let mut other = s.connect();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            other.call(1, "folder.stop", json!({"folder": folder}));
        })
    };
    let ended = c.call(7, "folder.watch", json!({"folder": folder, "since": settled, "timeout": 5}));
    stop.join().unwrap();
    assert_eq!(ended["error"]["data"]["kind"], "not_found", "{ended}");
    std::fs::remove_dir_all(&site).unwrap();
}

#[test]
fn a_machine_watches_its_own_folder() {
    let remote = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &remote)]));
    s.json(&["machine", "add", "rohan"]);
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    let site = remote.root.join("site");
    std::fs::create_dir_all(&site).unwrap();
    std::fs::write(site.join("index.html"), "old").unwrap();
    let folder = site.to_str().unwrap().to_string();
    let mut c = s.connect();
    let url = c.call(1, "folder.serve", json!({"on": "rohan", "folder": folder}))["result"]["url"].clone();
    assert_eq!(load(url.as_str().unwrap()).0, 200, "the page loads its file");
    let stamp = c.call(2, "folder.watch", json!({"on": "rohan", "folder": folder}))["result"]["stamp"].clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::fs::write(site.join("index.html"), "new").unwrap();
    });
    let changed = c.call(3, "folder.watch", json!({"on": "rohan", "folder": folder, "since": stamp, "timeout": 5}));
    writer.join().unwrap();
    assert_eq!(changed["result"]["changed"], true, "{changed}");
}

#[test]
fn killing_the_connection_owner_closes_its_folders() {
    if serve_from_owner_process() {
        return;
    }
    let s = Session::new();
    let site = s.root.join("site");
    std::fs::create_dir(&site).unwrap();
    std::fs::write(site.join("index.html"), "leased").unwrap();
    let (authority, mut stream) = kill_folder_owner(&s, &site, None);
    wait_until("the owner's HTTP port closed", || std::net::TcpStream::connect(&authority).is_err());
    stream.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
    match stream.read(&mut [0]) {
        Ok(0) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("an existing connection should close: {other:?}"),
    }
}

#[test]
fn killing_the_connection_owner_closes_its_remote_folders() {
    if serve_from_owner_process() {
        return;
    }
    let (remote, s) = with_rohan();
    let (authority, _) = kill_folder_owner(&s, &remote.root, Some("rohan"));
    wait_until("the owner's remote HTTP port closed", || std::net::TcpStream::connect(&authority).is_err());
}

#[test]
fn a_remote_folder_closes_after_the_requesting_machine_stays_unreachable() {
    let (remote, s) = with_rohan();
    let mut owner = framed::Framed::open(&s);
    let served = owner.call("folder.serve", json!({"folder": remote.root, "on": "rohan"}));
    let authority = served["result"]["url"].as_str().unwrap().split('/').nth(2).unwrap();
    s.json(&["machine", "rm", "rohan"]);
    assert!(std::net::TcpStream::connect(authority).is_ok(), "the folder survives the lost line");
    wait_until_for("the unreachable owner's HTTP port closed", std::time::Duration::from_secs(25), || {
        std::net::TcpStream::connect(authority).is_err()
    });
    assert!(owner.call("server.status", json!({}))["result"].is_object(), "the owner never quit");
}

#[test]
fn a_remote_folder_keeps_its_page_when_the_owner_reconnects() {
    let (remote, s) = with_rohan();
    std::fs::write(remote.root.join("index.html"), "kept").unwrap();
    let mut owner = framed::Framed::open(&s);
    let served = owner.call("folder.serve", json!({"folder": remote.root, "on": "rohan"}));
    let url = served["result"]["url"].as_str().unwrap();
    s.json(&["machine", "rm", "rohan"]);
    assert!(load(url).1.ends_with("kept"));
    s.json(&["machine", "add", "rohan"]);
    let watched = owner.call("folder.watch", json!({"folder": remote.root, "on": "rohan"}));
    assert!(watched["result"]["stamp"].is_string(), "{watched}");
    assert!(load(url).1.ends_with("kept"));
    drop(owner);
    let authority = url.split('/').nth(2).unwrap();
    wait_until("the reconnected owner's HTTP port closed", || std::net::TcpStream::connect(authority).is_err());
}

fn serve_from_owner_process() -> bool {
    let Some(root) = std::env::var_os("HC_SERVE_OWNER_ROOT") else { return false };
    let s = std::mem::ManuallyDrop::new(Session { root: root.into(), env: Vec::new(), bin: BIN.into() });
    let mut owner = framed::Framed::open(&s);
    let reply = owner.call(
        "folder.serve",
        json!({"folder": std::env::var("HC_SERVE_OWNER_FOLDER").unwrap(), "on": std::env::var("HC_SERVE_OWNER_ON").ok()}),
    );
    println!("serving {}", reply["result"]["url"].as_str().unwrap_or_else(|| panic!("{reply}")));
    let _ = std::io::stdin().read(&mut [0]);
    true
}

fn kill_folder_owner(s: &Session, site: &std::path::Path, on: Option<&str>) -> (String, std::net::TcpStream) {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let test = if on.is_some() {
        "killing_the_connection_owner_closes_its_remote_folders"
    } else {
        "killing_the_connection_owner_closes_its_folders"
    };
    let mut command = s.program(std::env::current_exe().unwrap());
    command
        .args(["--exact", test, "--nocapture"])
        .env("HC_SERVE_OWNER_ROOT", &s.root)
        .env("HC_SERVE_OWNER_FOLDER", site);
    if let Some(on) = on {
        command.env("HC_SERVE_OWNER_ON", on);
    }
    let mut child = command.arg("--test-threads=1").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let url = (&mut output)
        .lines()
        .map_while(Result::ok)
        .find_map(|line| line.split_once("serving ").map(|(_, url)| url.to_owned()));
    let held = url
        .as_deref()
        .and_then(|url| url.split('/').nth(2))
        .map(|authority| std::net::TcpStream::connect(authority).map(|stream| (authority, stream)));
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    let (authority, stream) = held.expect("the owner reported a URL").expect("the port was open");
    (authority.to_owned(), stream)
}

#[test]
fn replacing_a_served_folder_updates_the_files_and_notifies_once() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let site = s.root.join("site");
    let params = json!({"folder": site});
    let replacement = s.root.join("replacement");
    std::fs::create_dir(&site).unwrap();
    std::fs::write(site.join("index.html"), "original").unwrap();
    std::fs::create_dir(&replacement).unwrap();
    std::fs::write(replacement.join("index.html"), "replacement").unwrap();

    let mut c = s.connect();
    let reply = c.call(1, "folder.serve", params.clone());
    let url = reply["result"]["url"].as_str().unwrap();
    let (host, token) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
    let port = host.split_once(':').unwrap().1.parse().unwrap();
    let target = format!("/{token}");
    assert!(fetch(port, &target, host).1.ends_with("original"));
    let stamp = c.call(2, "folder.watch", params.clone())["result"]["stamp"].clone();

    std::fs::remove_dir_all(&site).unwrap();
    let build = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(650));
        std::fs::rename(replacement, site).unwrap();
    });
    let changed = c.call(3, "folder.watch", json!({"folder": params["folder"], "since": stamp, "timeout": 5}));
    build.join().unwrap();
    assert_eq!(changed["result"]["changed"], true, "{changed}");
    let (status, body) = fetch(port, &target, host);
    assert_eq!(status, 200, "{body}");
    assert!(body.ends_with("replacement"), "{body}");
    let settled = &changed["result"]["stamp"];
    let quiet = c.call(4, "folder.watch", json!({"folder": params["folder"], "since": settled, "timeout": 0.5}));
    assert_eq!(quiet["result"], json!({"stamp": settled, "changed": false}));
}

#[test]
fn a_disconnected_owner_leaves_another_owners_folder_served() {
    let s = Session::new();
    let first_folder = s.root.join("first");
    let shared_folder = s.root.join("shared");
    std::fs::create_dir(&first_folder).unwrap();
    std::fs::create_dir(&shared_folder).unwrap();
    let mut owner = framed::Framed::open(&s);
    let mut other = framed::Framed::open(&s);
    let first = owner.call("folder.serve", json!({"folder": first_folder}));
    let shared = owner.call("folder.serve", json!({"folder": shared_folder}));
    let first = first["result"]["url"].as_str().unwrap().split('/').nth(2).unwrap();
    assert_eq!(other.call("folder.serve", json!({"folder": shared_folder}))["result"], shared["result"]);
    let shared = shared["result"]["url"].as_str().unwrap().split('/').nth(2).unwrap();

    drop(owner);
    wait_until("the first owner's port closed", || std::net::TcpStream::connect(first).is_err());
    assert!(std::net::TcpStream::connect(shared).is_ok());
    drop(other);
    wait_until("the shared port closed", || std::net::TcpStream::connect(shared).is_err());
}

#[test]
fn replacing_a_served_folders_ancestor_with_a_symlink_keeps_the_other_tree_private() {
    use std::os::unix::fs::PermissionsExt;

    let s = Session::new();
    s.json(&["server", "status"]);
    let parent = s.root.join("parent");
    let site = parent.join("site");
    let outside = s.root.join("outside");
    std::fs::create_dir_all(&site).unwrap();
    std::fs::write(site.join("index.html"), "public").unwrap();
    std::fs::create_dir_all(outside.join("site")).unwrap();
    std::fs::write(outside.join("site/index.html"), "private").unwrap();
    let mut c = s.connect();
    let params = json!({"folder": std::fs::canonicalize(site).unwrap()});
    let reply = c.call(1, "folder.serve", params.clone());
    let url = reply["result"]["url"].as_str().unwrap();
    let (host, token) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
    let port = host.split_once(':').unwrap().1.parse().unwrap();
    let stamp = c.call(2, "folder.watch", params.clone())["result"]["stamp"].clone();

    let original = std::fs::metadata(&parent).unwrap().permissions();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o111)).unwrap();
    let response = fetch(port, &format!("/{token}"), host);
    std::fs::set_permissions(&parent, original).unwrap();
    assert_eq!(response.0, 200, "search permission on the ancestor is enough");

    std::fs::rename(&parent, s.root.join("moved")).unwrap();
    std::os::unix::fs::symlink(outside, parent).unwrap();
    assert_eq!(fetch(port, &format!("/{token}"), host).0, 404);
    let watched = c.call(3, "folder.watch", json!({"folder": params["folder"], "since": stamp, "timeout": 0.25}));
    assert_eq!(watched["result"], json!({"stamp": stamp, "changed": false}));
    assert_eq!(c.call(4, "folder.serve", params)["result"]["url"], url);
}
