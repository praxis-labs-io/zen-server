use super::super::Line;
use super::*;
use crate::events::{Filter, Sink};
use crate::paths::Paths;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;

struct Here {
    core: Arc<Core>,
    root: std::path::PathBuf,
    rohan: Machine,
    desk: Machine,
    events: mpsc::Receiver<String>,
}

fn subscribe(core: &Core, filter: Filter, tx: mpsc::Sender<String>) {
    core.subscribe(&mut core.lock(), filter, Sink::Plain { tx, behind: Arc::new(AtomicBool::new(false)) });
}

impl Here {
    fn new() -> Self {
        let root = crate::test_tmp().join(format!("hc-mirror-{}", crate::platform::random_hex()));
        let paths = Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "here-id".into(), name: "here".into() }).unwrap();
        let machine = |name: &str| -> Machine {
            serde_json::from_value(json!({
                "name": name, "target": name, "id": format!("{name}-id"), "host": name, "version": "test", "session": null
            }))
            .unwrap()
        };
        let (rohan, desk) = (machine("rohan"), machine("desk"));
        let (tx, events) = mpsc::channel(64);
        {
            core.lock().machines.extend([rohan.clone(), desk.clone()]);
            subscribe(&core, Filter::default(), tx);
        }
        Self { core, root, rohan, desk, events }
    }

    fn heard(&mut self) -> Vec<(String, String, Value)> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .map(|line| serde_json::from_str::<Value>(&line).unwrap()["params"].clone())
            .map(|p| {
                let text = |key: &str| p[key].as_str().unwrap_or_default().to_owned();
                (text("type"), text("terminal"), p["data"].clone())
            })
            .collect()
    }

    fn event(&self, m: &Machine, kind: &str, terminal: Value, data: Value) {
        mirror_event(&self.core, m, json!({"type": kind, "terminal": terminal, "data": data}));
    }

    fn mirrored(&self, m: &Machine) -> Value {
        let mirror = self.core.lock().mirrors.get(&m.id).cloned().unwrap_or_default();
        json!(mirror.into_iter().map(|(address, record)| (address, record.shown)).collect::<BTreeMap<_, _>>())
    }

    fn rename(&self, m: &Machine, new: &str) {
        let mut st = self.core.lock();
        st.machines.iter_mut().find(|saved| saved.id == m.id).unwrap().name = new.into();
        rename_mirror(&self.core, &mut st, &m.id);
    }
}

impl Drop for Here {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn terminal(address: &str) -> Value {
    json!({"address": address, "state": "live", "status": {"state": "idle"}})
}

fn not_its_own() -> Vec<Value> {
    let named = ["here/t1", "here-id/t1", "desk/t1", "desk-id/t1", "rohan/t1", "rohan-id/t1", "other/t1"];
    let malformed = ["", "/", "/t1", "t1/", "t0", "review", "a/b/t1", "t9zzzzzzzzzz"];
    named.into_iter().chain(malformed).map(Value::from).chain([Value::Null, json!(1), json!(["t1"])]).collect()
}

#[test]
fn a_snapshot_keeps_only_the_terminals_its_machine_names_by_their_own_id() {
    let mut here = Here::new();
    mirror_replace(&here.core, &here.desk, vec![terminal("t1")]);
    here.heard();
    let mut terminals: Vec<Value> = not_its_own().into_iter().map(|a| json!({"address": a})).collect();
    terminals.extend([Value::Null, json!("t1"), json!([]), json!({}), terminal("t2")]);
    mirror_replace(&here.core, &here.rohan, terminals);
    assert_eq!(here.mirrored(&here.rohan), json!({"rohan/t2": terminal("rohan/t2")}));
    assert_eq!(here.mirrored(&here.desk), json!({"desk/t1": terminal("desk/t1")}));
    assert_eq!(here.heard(), [("created".into(), "rohan/t2".into(), terminal("rohan/t2"))]);
}

#[test]
fn an_event_reaches_only_a_terminal_its_machine_names_by_its_own_id() {
    let mut here = Here::new();
    mirror_replace(&here.core, &here.rohan, vec![terminal("t1")]);
    mirror_replace(&here.core, &here.desk, vec![terminal("t1")]);
    let before = (here.mirrored(&here.rohan), here.mirrored(&here.desk));
    here.heard();
    for address in not_its_own() {
        for kind in ["created", "restarted"] {
            here.event(&here.rohan, kind, address.clone(), json!({"address": address}));
        }
        here.event(&here.rohan, "status", address.clone(), json!({"status": {"state": "blocked"}}));
        here.event(&here.rohan, "removed", address, json!({}));
    }
    assert_eq!(here.heard(), []);
    assert_eq!((here.mirrored(&here.rohan), here.mirrored(&here.desk)), before);
}

#[test]
fn an_event_whose_record_is_another_terminals_changes_nothing() {
    let mut here = Here::new();
    mirror_replace(&here.core, &here.rohan, vec![terminal("t1")]);
    let before = here.mirrored(&here.rohan);
    here.heard();
    for data in [terminal("t2"), terminal("here/t1"), terminal("rohan/t1"), json!({}), Value::Null, json!("t1")] {
        for kind in ["created", "restarted"] {
            here.event(&here.rohan, kind, "t1".into(), data.clone());
        }
    }
    assert_eq!(here.heard(), []);
    assert_eq!(here.mirrored(&here.rohan), before);
}

#[test]
fn one_id_on_two_machines_stays_two_terminals() {
    let mut here = Here::new();
    mirror_replace(&here.core, &here.rohan, vec![terminal("t1")]);
    mirror_replace(&here.core, &here.desk, vec![terminal("t1")]);
    here.heard();
    here.event(&here.rohan, "status", "t1".into(), json!({"status": {"state": "blocked"}}));
    assert_eq!(here.mirrored(&here.rohan)["rohan/t1"]["status"]["state"], "blocked");
    assert_eq!(here.mirrored(&here.desk), json!({"desk/t1": terminal("desk/t1")}));
    here.event(&here.desk, "removed", "t1".into(), json!({}));
    let heard: Vec<_> = here.heard().into_iter().map(|(kind, terminal, _)| (kind, terminal)).collect();
    assert_eq!(heard, [("status".into(), "rohan/t1".into()), ("removed".into(), "desk/t1".into())]);
    assert_eq!(here.mirrored(&here.desk), json!({}));
    assert_eq!(here.mirrored(&here.rohan)["rohan/t1"]["address"], "rohan/t1");
}

#[test]
fn a_record_reads_the_same_from_a_snapshot_and_an_event_wherever_its_parent_is() {
    let mut here = Here::new();
    let parents = [
        ("t9", "rohan/t9"),
        ("here/t9", "t9"),
        ("here-id/t9", "t9"),
        ("desk-id/t9", "desk/t9"),
        ("other/t9", "other/t9"),
    ];
    for (parent, shown) in parents {
        let with_parent = |address: &str, parent: &str| {
            let mut record = terminal(address);
            record["parent"] = parent.into();
            record
        };
        here.event(&here.rohan, "created", "t1".into(), with_parent("t1", parent));
        let want = with_parent("rohan/t1", shown);
        assert_eq!(here.mirrored(&here.rohan), json!({"rohan/t1": want}));
        assert_eq!(here.heard(), [("created".into(), "rohan/t1".into(), want)]);
        mirror_replace(&here.core, &here.rohan, vec![with_parent("t1", parent)]);
        assert_eq!(here.heard(), [], "a reconnect finds nothing new for a parent {parent}");
    }
}

#[test]
fn renaming_a_machine_renames_it_as_a_parent_on_other_machines_too() {
    let mut here = Here::new();
    let snapshot = || vec![json!({"address": "t1", "parent": "rohan-id/t1"}), json!({"address": "t2", "parent": "t1"})];
    mirror_replace(&here.core, &here.rohan, vec![terminal("t1")]);
    mirror_replace(&here.core, &here.desk, snapshot());
    here.heard();
    here.rename(&here.rohan, "office");
    here.rename(&here.desk, "rohan");
    let want = json!({
        "rohan/t1": {"address": "rohan/t1", "parent": "office/t1"},
        "rohan/t2": {"address": "rohan/t2", "parent": "rohan/t1"},
    });
    assert_eq!(here.mirrored(&here.desk), want);
    assert_eq!(here.mirrored(&here.rohan), json!({"office/t1": terminal("office/t1")}));
    let child = |machine: &str, parent: &str| json!({"address": format!("{machine}/t1"), "parent": parent});
    assert_eq!(
        here.heard(),
        [
            ("removed".into(), "rohan/t1".into(), json!({})),
            ("created".into(), "office/t1".into(), terminal("office/t1")),
            ("created".into(), "desk/t1".into(), child("desk", "office/t1")),
            ("removed".into(), "desk/t1".into(), json!({})),
            ("removed".into(), "desk/t2".into(), json!({})),
            ("created".into(), "rohan/t1".into(), child("rohan", "office/t1")),
            ("created".into(), "rohan/t2".into(), json!({"address": "rohan/t2", "parent": "rohan/t1"})),
        ]
    );
    mirror_replace(&here.core, &here.desk, snapshot());
    assert_eq!(here.heard(), [], "a reconnect after the renames finds nothing new");
}

#[test]
fn a_rename_leaves_a_parent_its_child_names_by_a_name_of_its_own() {
    let mut here = Here::new();
    let snapshot = || vec![json!({"address": "t1", "parent": "rohan/t1"})];
    for m in [&here.rohan, &here.desk] {
        mirror_replace(&here.core, m, snapshot());
    }
    here.rename(&here.rohan, "office");
    assert_eq!(here.mirrored(&here.rohan)["office/t1"]["parent"], "rohan/t1");
    assert_eq!(here.mirrored(&here.desk)["desk/t1"]["parent"], "rohan/t1");
    here.heard();
    for m in [&here.rohan, &here.desk] {
        mirror_replace(&here.core, m, snapshot());
    }
    assert_eq!(here.heard(), [], "a reconnect after the rename finds nothing new");
}

#[test]
fn a_children_subscriber_hears_a_child_leave_when_its_parent_is_shown_differently() {
    let mut here = Here::new();
    let child = |parent: &str| json!({"address": "t1", "parent": parent});
    mirror_replace(&here.core, &here.desk, vec![child("rohan-id/t1")]);
    let (tx, events) = mpsc::channel(64);
    let filter = Filter { children_of: Some("rohan/t1".into()), ..Default::default() };
    subscribe(&here.core, filter, tx);
    here.events = events;
    here.rename(&here.rohan, "office");
    let left = json!({"address": "desk/t1", "parent": "office/t1"});
    assert_eq!(here.heard(), [("created".into(), "desk/t1".into(), left)]);
    here.rename(&here.rohan, "rohan");
    here.heard();
    mirror_replace(&here.core, &here.desk, vec![child("rohan-id/t2")]);
    let left = json!({"address": "desk/t1", "parent": "rohan/t2"});
    assert_eq!(here.heard(), [("created".into(), "desk/t1".into(), left)]);
}

#[test]
fn a_document_event_needs_no_terminal_and_passes_on_as_sent() {
    let mut here = Here::new();
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let event = |params: Value| format!("{}\n", json!({"method": "event", "params": params})).into_bytes();
    let data = json!({"name": "app", "version": 3, "terminal": "t1"});
    mirror_events(&here.core, &here.rohan, &line, &event(json!({"type": "doc", "data": data})));
    let heard: Value = serde_json::from_str(&here.events.try_recv().unwrap()).unwrap();
    assert_eq!((&heard["params"]["machine"], &heard["params"]["data"]), (&json!("rohan"), &data));
    mirror_events(&here.core, &here.rohan, &line, &event(json!({"type": "doc", "machine": "third", "data": data})));
    assert_eq!(here.heard(), []);
}
