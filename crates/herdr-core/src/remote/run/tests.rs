use super::*;

#[tokio::test]
async fn provisional_grants_survive_only_successful_or_ambiguous_launches() {
    let root = crate::test_tmp().join(format!("hc-run-grants-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap();
    let failed = || Err(RpcError::new("spawn_failed", "bad program", ""));
    for (first, second, retained) in [
        (Some(failed()), Some(failed()), false),
        (Some(failed()), Some(Ok(json!({}))), true),
        (Some(Ok(json!({}))), Some(failed()), true),
        (Some(failed()), None, true), // The forwarding future was cancelled.
        (Some(failed()), Some(Err(RpcError::new("unavailable", "lost the line", ""))), true),
        (Some(failed()), Some(Err(RpcError::new("spawn_failed", "the holder did not answer", ""))), true),
        (Some(failed()), Some(Err(RpcError::new("internal", "cannot save terminals", ""))), true),
    ] {
        let parent = core
            .lock()
            .reg
            .create(crate::terminals::NewTerminal { argv: vec!["true".into()], ..Default::default() }, 0)
            .unwrap();
        let params = json!({"caller": format!("here/{}", crate::terminals::address(parent)), "caller_program": 0});
        let a = RunGrant::start(&core, &machine, "terminal.run", &params).unwrap();
        let b = RunGrant::start(&core, &machine, "terminal.run", &params).unwrap();
        a.answered(&first.unwrap());
        assert!(core.lock().reg.terminals[&parent].afar.contains("away"), "another run still needs the grant");
        match second {
            Some(result) => b.answered(&result),
            None => drop(b),
        }
        assert_eq!(core.lock().reg.terminals[&parent].afar.contains("away"), retained);
        if retained {
            assert!(RunGrant::start(&core, &machine, "terminal.run", &params).is_none());
            assert!(core.lock().reg.terminals[&parent].afar.contains("away"));
        }
        assert!(core.lock().afar_runs.is_empty());
    }
    core.flush_saved().await.unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn each_runs_outcome_counts_only_for_the_program_that_asked_for_it() {
    let (core, root) = crate::runtime::tests::test_core();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap();
    let info = core.info.id.clone();
    for (old_started, new_started, last) in
        [(true, true, Some(1)), (true, false, Some(0)), (false, true, Some(1)), (false, false, None)]
    {
        for old_answers_first in [true, false] {
            let new = crate::terminals::NewTerminal { argv: vec!["true".into()], ..Default::default() };
            let parent = core.lock().reg.create(new, 0).unwrap();
            let run = |program: u64| {
                let caller = format!("{info}/{}", crate::terminals::address(parent));
                let params = json!({"caller": caller, "caller_program": program});
                RunGrant::start(&core, &machine, "terminal.run", &params).unwrap()
            };
            let answer = |started: bool| match started {
                true => Ok(json!({})),
                false => Err(RpcError::new("name_taken", "", "")),
            };
            let (old, new) = (run(0), run(1));
            if old_answers_first {
                old.answered(&answer(old_started));
                new.answered(&answer(new_started));
            } else {
                new.answered(&answer(new_started));
                old.answered(&answer(old_started));
            }
            let now = core.lock().reg.terminals[&parent].last_program_on("away");
            assert_eq!(now, last, "old {old_started}, new {new_started}, old first {old_answers_first}");
        }
    }
    drop(core);
    crate::runtime::tests::remove_root(&root);
}

#[test]
fn a_call_an_older_core_would_misread_needs_its_feature() {
    let needs = |method: &str, params: Value| -> Vec<&str> {
        needs_features(method, &params).into_iter().map(|(feature, _)| feature).collect()
    };
    assert_eq!(needs("terminal.send", json!({"text": "hi", "enter": false})), ["paste"]);
    assert_eq!(needs("terminal.send", json!({"text": "hi", "queue": true})), ["queue"]);
    assert!(needs("terminal.send", json!({"text": "hi", "enter": true})).is_empty());
    assert!(needs("terminal.send", json!({"text": "hi"})).is_empty());
    assert_eq!(needs("terminal.run", json!({"line": "ls"})), ["shell"]);
    assert!(needs("terminal.run", json!({"argv": ["ls"]})).is_empty());
    assert_eq!(needs("terminal.run", json!({"line": "ls", "output": "ready"})), ["shell", "run_output"]);
}
