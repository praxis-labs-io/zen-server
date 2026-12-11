#![cfg(unix)]

mod common;

use common::framed::{Framed, Viewer};
use common::*;
use herdr_core::wire;
use serde_json::json;
use std::time::Duration;

#[test]
fn attach_confirms_size_notifications_locally_and_through_two_relays() {
    let owner = Session::new();
    let t = run(&owner, &["sleep", "100"]);
    let _leader = Viewer::attach(&owner, &t, 80, 24, json!({}));
    let mut relay = Session::new();
    relay.env.push(fake_ssh(&relay, &[("owner", &owner)]));
    relay.json(&["machine", "add", "owner"]);
    let mut client = Session::new();
    client.env.push(fake_ssh(&client, &[("relay", &relay)]));
    client.json(&["machine", "add", "relay"]);
    for (session, terminal) in [(&owner, t.clone()), (&client, format!("relay/owner/{t}"))] {
        let cases = [(true, true, false), (true, false, false), (false, true, false), (false, true, true)];
        for (observe, requested, size_owner) in cases {
            let mut conn = Framed::open(session);
            let reply = conn.call(
                "terminal.attach",
                json!({
                    "terminal": terminal, "cols": 80, "rows": 24,
                    "observe": observe, "resize_notifications": requested, "size_owner": size_owner
                }),
            );
            let enabled = requested && (observe || size_owner);
            assert_eq!(reply["result"]["resize_notifications"], enabled, "{reply}");
            if enabled {
                let channel = reply["result"]["channel"].as_u64().unwrap() as u32;
                assert!(conn.stash.is_empty(), "reply must precede stream frames");
                let first = std::iter::from_fn(|| conn.read(Duration::from_secs(5))).find(|f| f.1 != wire::SIZED_BY);
                assert_eq!(first, Some((channel, wire::RESIZE, vec![80, 0, 24, 0])));
            }
        }
    }
}

#[test]
fn a_viewer_hears_which_machine_sets_the_size_here_and_through_a_line() {
    let owner = Session::new();
    let t = run(&owner, &["sleep", "100"]);
    let mut client = Session::new();
    client.env.push(fake_ssh(&client, &[("owner", &owner)]));
    client.json(&["machine", "add", "owner"]);
    let id = |s: &Session| s.json(&["server", "status"])["core"]["id"].clone();
    let asks = json!({"size_owner": true, "resize_notifications": true});
    let mut here = Viewer::attach(&owner, &t, 80, 24, asks.clone());
    let mut there = Viewer::attach(&client, &format!("owner/{t}"), 100, 30, asks);
    there.until("the size it set", |v| v.sized_by == Some(json!({})));
    here.until("the other machine's size", |v| v.sized_by.as_ref().is_some_and(|by| by.get("machine").is_some()));
    assert_eq!(here.sized_by, Some(json!({"machine": id(&client)})), "shown last there, so it sets the size");
    here.typed(b"x");
    here.until("its own size", |v| v.sized_by == Some(json!({})));
    there.until("the owner's size", |v| v.sized_by.as_ref().is_some_and(|by| by.get("machine").is_some()));
    assert_eq!(there.sized_by, Some(json!({"machine": id(&owner)})), "typed into here last");
}

#[test]
fn a_viewer_two_relays_away_is_named_by_its_own_machine() {
    let owner = Session::new();
    let t = run(&owner, &["sleep", "100"]);
    let mut relay = Session::new();
    relay.env.push(fake_ssh(&relay, &[("owner", &owner)]));
    relay.json(&["machine", "add", "owner"]);
    let mut client = Session::new();
    client.env.push(fake_ssh(&client, &[("relay", &relay)]));
    client.json(&["machine", "add", "relay"]);
    let id = |s: &Session| s.json(&["server", "status"])["core"]["id"].clone();
    let asks = json!({"size_owner": true, "resize_notifications": true});
    let mut here = Viewer::attach(&owner, &t, 80, 24, asks.clone());
    let mut far = Viewer::attach(&client, &format!("relay/owner/{t}"), 100, 30, asks);
    far.until("the size it set", |v| v.sized_by == Some(json!({})));
    here.until("the other machine's size", |v| v.sized_by.as_ref().is_some_and(|by| by.get("machine").is_some()));
    assert_eq!(here.sized_by, Some(json!({"machine": id(&client)})), "the client's machine, not the relay's");
}
