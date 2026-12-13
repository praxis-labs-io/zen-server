#![cfg(unix)]

mod common;

use common::*;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;

/// A host app on `s` that answers one request with `answer`, and hands back the request it read.
fn host_app(s: &Session, answer: &'static str) -> std::thread::JoinHandle<Value> {
    let path = s.root.join("app.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let registered = s.connect().call(1, "app.register", json!({"socket": path.display().to_string()}));
    assert!(registered["error"].is_null(), "{registered}");
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        (&stream).write_all(format!("{answer}\n").as_bytes()).unwrap();
        serde_json::from_str(&line).unwrap()
    })
}

/// `app.call` from rohan to the core that added it, once rohan knows that core.
fn call_back(rohan: &Session, s: &Session, caller: &str, request: &Value) -> Value {
    let mac = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    let params = json!({"on": mac, "caller": caller, "request": request});
    let mut answer = Value::Null;
    wait_until("rohan knows the core that added it", || {
        answer = rohan.connect().call(1, "app.call", params.clone());
        answer["error"]["data"]["kind"] != "machine_unknown"
    });
    answer
}

#[test]
fn a_terminal_on_a_machine_reaches_the_app_of_the_core_that_added_it_as_that_machines_terminal() {
    let (rohan, s) = with_rohan();
    let reply = r#"{"v":1,"id":4,"ok":true,"result":{"pane":7,"address":"t9"}}"#;
    let app = host_app(&s, reply);
    let t = run(&rohan, &["sh", "-c", "sleep 100"]);
    let request = json!({"v": 1, "id": 4, "cmd": "page.read", "args": {"pane": 7}, "caller": {"pane": 3}});
    let answer = call_back(&rohan, &s, &t, &request);
    assert_eq!(answer["result"]["reply"], reply, "{answer}");
    let sent = app.join().unwrap();
    assert_eq!(sent["caller"], json!({"terminal": format!("rohan/{t}")}), "the caller the machine claimed is replaced");
    assert_eq!(sent["args"], json!({"pane": 7}));

    let denied = call_back(&rohan, &s, "other/t1", &request);
    assert_eq!(denied["error"]["data"]["kind"], "denied", "{denied}");
}

#[test]
fn a_core_with_no_app_answers_unavailable() {
    let (rohan, s) = with_rohan();
    let request = json!({"v": 1, "id": 1, "cmd": "view"});
    let answer = call_back(&rohan, &s, "t1", &request);
    assert_eq!(answer["error"]["data"]["kind"], "unavailable", "{answer}");
}

#[test]
fn an_app_callback_uses_the_machines_current_name() {
    let (rohan, s) = with_rohan();
    let terminal = run(&rohan, &["sh", "-c", "sleep 100"]);
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    let app = host_app(&s, "{}");
    s.json(&["machine", "rename", "rohan", "renamed"]);
    let answer = call_back(&rohan, &s, &terminal, &json!({"cmd": "view"}));
    assert_eq!(answer["result"]["reply"], "{}", "{answer}");
    assert_eq!(app.join().unwrap()["caller"]["terminal"], format!("renamed/{terminal}"));
}

#[test]
fn a_call_with_no_time_left_answers_timeout() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let path = s.root.join("app.sock");
    let _listener = UnixListener::bind(&path).unwrap();
    let mut c = s.connect();
    let registered = c.call(1, "app.register", json!({"socket": path.display().to_string()}));
    assert!(registered["error"].is_null(), "{registered}");
    let answer = c.call(2, "app.call", json!({"request": {}, "timeout": 0}));
    assert_eq!(answer["error"]["data"]["kind"], "timeout", "{answer}");
}
