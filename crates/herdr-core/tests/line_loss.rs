#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::{Framed, Viewer};
use common::*;
use serde_json::json;

#[test]
fn a_quiet_loss_viewer_gets_no_text_when_the_line_drops_and_resumes_on_its_channel() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.push(("HC_RECONNECT_MS".into(), "200".into()));
    s.json(&["machine", "add", "rohan"]);
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; while read l; do echo got-$l; done"]);
    let conn = Framed::open_with(&s, json!({"framed": true, "quiet_loss": true}));
    let mut v = Viewer::attach_on(conn, &t, 100, 30, json!({}));
    v.shows("ready");
    v.drain(std::time::Duration::from_millis(100));
    let before = v.received;

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    v.drain(std::time::Duration::from_millis(300));
    assert_eq!(v.received, before, "no bytes on line loss: {:?}", String::from_utf8_lossy(&v.raw[before..]));
    assert!(v.closed.is_none(), "the stream stays open while the line is down");

    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("the viewer's input back", || {
        v.typed(b"probe\r");
        text(&rohan, "t1").contains("got-probe")
    });
    v.typed(b"after\r");
    v.shows("got-after");
    assert!(v.closed.is_none());
}
