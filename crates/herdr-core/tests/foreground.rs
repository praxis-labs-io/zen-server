// Modified by Praxis Labs.
#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;
use serde_json::{Value, json};
use std::io::BufRead;

#[test]
fn what_runs_in_a_terminal_and_where_is_on_its_record_and_evented() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let sub = s.root.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let t = run(&s, &["sh", "-c", &script(&s, &format!("w go; cd {}; exec sleep 100", sub.display()))]);
    let canonical = |p: &str| std::fs::canonicalize(p).unwrap();
    // By its argv: the OS names macOS's /bin/sh `bash`, and that's the fact we pass on.
    wait_until("the shell in front", || get(&s, &t)["foreground"]["argv"][0] == "sh");
    let fg = get(&s, &t)["foreground"].clone();
    assert_eq!(fg["shell"], false, "a -c wrapper is not the shell at its prompt: {fg}");
    assert_eq!(canonical(fg["cwd"].as_str().unwrap()), canonical(get(&s, &t)["cwd"].as_str().unwrap()), "{fg}");
    assert!(fg["pid"].as_i64().unwrap() > 0 && !fg["name"].as_str().unwrap().is_empty(), "{fg}");

    let mut conn = s.connect();
    conn.call(1, "events.subscribe", json!({"terminal": t}));
    touch(&s, "go");
    let event = loop {
        let mut line = String::new();
        conn.reader.read_line(&mut line).expect("an event within 10 s");
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg["params"]["type"] == "foreground" && msg["params"]["data"]["name"] == "sleep" {
            break msg["params"]["data"].clone();
        }
    };
    assert_eq!(event["argv"], json!(["sleep", "100"]));
    assert_eq!(event["shell"], false);
    assert_eq!(canonical(event["cwd"].as_str().unwrap()), canonical(sub.to_str().unwrap()));
    assert_eq!(get(&s, &t)["foreground"], event, "the record says the same");
}

#[test]
fn a_password_prompt_turns_password_input_on_and_echo_turns_it_off() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let t = run(&s, &["sh", "-c", &script(&s, "w hide; stty -echo; w show; stty echo; exec sleep 100")]);
    wait_until("the shell in front", || get(&s, &t)["foreground"]["argv"][0] == "sh");
    assert_eq!(get(&s, &t)["foreground"]["password_input"], false);
    touch(&s, "hide");
    wait_until("echo off", || get(&s, &t)["foreground"]["password_input"] == true);
    touch(&s, "show");
    wait_until("echo back on", || get(&s, &t)["foreground"]["password_input"] == false);
}

#[test]
fn root_agent_keeps_status_when_a_foreground_tool_returns() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let tool = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "w finish")));
    let agent = executable(
        &s,
        &format!(
            "#!/bin/bash\nset -m\n{}",
            script(
                &s,
                &format!("r state=working; w tool; {tool}; touch {}/returned; read -r action", s.root.display())
            )
        ),
    );
    let t = run(&s, &["bash", &agent]);
    wait_until("root status", || get(&s, &t)["status"]["state"] == "working");
    touch(&s, "tool");
    wait_until("tool foreground", || {
        get(&s, &t)["foreground"]["argv"].as_array().is_some_and(|argv| argv.contains(&json!(tool)))
    });
    assert_eq!(get(&s, &t)["status"]["state"], "working");
    assert_eq!(get(&s, &t)["foreground"]["shell"], false, "a job is in front");
    touch(&s, "finish");
    wait_until("tool returned", || s.root.join("returned").exists());
    wait_until("root foreground", || get(&s, &t)["foreground"]["pid"] == get(&s, &t)["pid"]);
    assert_eq!(get(&s, &t)["status"]["state"], "working");
}

#[test]
fn a_shell_that_execs_an_agent_keeps_its_status() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=working; read -r action")));
    let t = run(&s, &["sh", "-c", &format!("exec {agent}")]);
    // Its argv is in front from the exec on, before it reports: wait for both.
    wait_until("agent status", || get(&s, &t)["status"]["state"] == "working");
    wait_until("agent is the root program", || {
        get(&s, &t)["foreground"]["argv"].as_array().is_some_and(|argv| argv.contains(&json!(agent)))
    });
    still_working_after_samples(&s, &t);
}

#[test]
fn a_template_command_wrapper_keeps_live_status() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let templates = s.root.join("config/herdr-core/templates");
    std::fs::create_dir_all(&templates).unwrap();
    std::fs::write(
        templates.join("agent.md"),
        "---\ncommand: printf '\\033]7501;state=idle\\033\\\\'; read -r action\n---\n",
    )
    .unwrap();
    let t = run(&s, &["agent"]);
    wait_until("wrapper is foreground", || get(&s, &t)["foreground"]["pid"] == get(&s, &t)["pid"]);
    assert_eq!(get(&s, &t)["status"]["state"], "idle");
}

#[test]
fn child_exit_before_a_foreground_sample_still_clears_status() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "1000".into()));
    let t = run(&s, &["sh", "-m"]);
    wait_until("root foreground", || !get(&s, &t)["foreground"].is_null());
    let path = s.root.join("quick.sh");
    std::fs::write(&path, script(&s, "r state=working; sleep 0.05")).unwrap();
    s.json(&["send", &t, &format!("sh {}", path.display())]);
    wait_until("reported", || get(&s, &t)["reported"] == true);
    wait_until("status cleared", || get(&s, &t)["status"].is_null());
}

#[test]
fn a_shell_script_root_keeps_its_agents_status() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=working; read -r action")));
    let wrapper = executable(&s, &format!("#!/bin/bash\n{agent}\n"));
    let t = run(&s, &["bash", &wrapper]);
    wait_until("agent status", || get(&s, &t)["status"]["state"] == "working");
    wait_until("script root is foreground", || get(&s, &t)["foreground"]["pid"] == get(&s, &t)["pid"]);
    still_working_after_samples(&s, &t);
}

/// About four foreground samples (`HC_FOREGROUND_MS` 50) after the agent reported, its status stands.
fn still_working_after_samples(s: &Session, t: &str) {
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(get(s, t)["status"]["state"], "working");
}

#[test]
fn an_app_command_wrapper_clears_status_after_execing_its_interactive_shell() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=working; w done")));
    let t = run(&s, &["bash", "-lic", "\"$@\"; exec \"$0\" -li", "bash", &agent]);
    wait_until("agent status", || get(&s, &t)["status"]["state"] == "working");
    wait_until("the first foreground sample", || !get(&s, &t)["foreground"].is_null());
    assert_eq!(get(&s, &t)["foreground"]["shell"], false, "an agent is in front");
    touch(&s, "done");
    wait_until("interactive shell returned", || get(&s, &t)["foreground"]["argv"] == json!(["bash", "-li"]));
    assert_eq!(get(&s, &t)["foreground"]["shell"], true, "the shell is at its prompt");
    wait_until("status cleared", || get(&s, &t)["status"].is_null());
}

fn bash(s: &Session) -> String {
    let path = s.program("sh").args(["-c", "command -v bash"]).output().unwrap().stdout;
    String::from_utf8(path).unwrap().trim().into()
}

// macOS kills a copy of a system binary, so there the unlisted shell is csh, which takes -l only alone.
fn unlisted_shell(s: &Session) -> Vec<String> {
    if cfg!(target_os = "macos") {
        return vec!["/bin/csh".into(), "-l".into()];
    }
    let copy = s.root.join("zen-test-shell");
    std::fs::copy(bash(s), &copy).unwrap();
    vec![copy.display().to_string(), "-l".into(), "-i".into()]
}

fn run_with_shell(s: &Session, argv: &[&str], shell: &[&str]) -> String {
    s.json(&["server", "start"]);
    let started = s.connect().call(1, "terminal.run", json!({"argv": argv, "keep": true, "restart_shell": shell}));
    started["result"]["address"].as_str().unwrap().to_string()
}

#[test]
fn a_shell_outside_the_known_names_reads_as_at_its_shell() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let shell = unlisted_shell(&s);
    let argv: Vec<&str> = shell.iter().map(String::as_str).collect();
    let config = s.root.join("config").join(option_env!("HC_DATA_DIR").unwrap_or("herdr-core")).join("config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, format!("shell = {shell:?}")).unwrap();
    let own = run_with_shell(&s, &argv, &argv);
    let configured = run(&s, &[]);
    for t in [own, configured] {
        wait_until("the shell at its prompt", || get(&s, &t)["foreground"]["shell"] == true);
        assert_eq!(get(&s, &t)["foreground"]["argv"][0], json!(shell[0]), "tcsh blanks its -l");
    }
}

#[test]
fn a_program_run_first_reads_as_running_until_it_execs_its_shell() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let shell = unlisted_shell(&s);
    let argv: Vec<&str> = shell.iter().map(String::as_str).collect();
    let first = script(&s, &format!("r state=working; read -r done; exec {}", shell.join(" ")));
    let t = run_with_shell(&s, &[&bash(&s), "-l", "-i", "-c", &first], &argv);
    wait_until("program status", || get(&s, &t)["status"]["state"] == "working");
    wait_until("wrapper in front", || get(&s, &t)["foreground"]["pid"] == get(&s, &t)["pid"]);
    still_working_after_samples(&s, &t);
    assert_eq!(get(&s, &t)["foreground"]["shell"], false, "the program runs");
    s.json(&["send", &t, "done"]);
    wait_until("the shell at its prompt", || get(&s, &t)["foreground"]["shell"] == true);
    wait_until("status cleared", || get(&s, &t)["status"].is_null());
}

#[test]
fn a_wrapper_running_the_shells_program_keeps_its_agents_status() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let shell = bash(&s);
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=working; read -r action")));
    let t = run_with_shell(&s, &[&shell, "-c", &format!("{agent}; true")], &[&shell, "-l", "-i"]);
    wait_until("agent status", || get(&s, &t)["status"]["state"] == "working");
    wait_until("wrapper in front", || get(&s, &t)["foreground"]["pid"] == get(&s, &t)["pid"]);
    still_working_after_samples(&s, &t);
    assert_eq!(get(&s, &t)["foreground"]["shell"], false);
}

#[test]
fn a_shell_that_execs_a_program_no_longer_reads_as_at_its_shell() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let shell = bash(&s);
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=working; read -r action")));
    let t = run_with_shell(&s, &[&shell, "-l", "-i"], &[&shell, "-l", "-i"]);
    wait_until("the shell at its prompt", || get(&s, &t)["foreground"]["shell"] == true);
    s.json(&["send", &t, &format!("exec {agent}")]);
    wait_until("agent status", || get(&s, &t)["status"]["state"] == "working");
    wait_until("agent in front", || get(&s, &t)["foreground"]["argv"] != json!([shell, "-l", "-i"]));
    still_working_after_samples(&s, &t);
    assert_eq!(get(&s, &t)["foreground"]["shell"], false);
}

#[test]
fn a_launch_task_ends_when_its_program_returns_to_the_shell_without_a_word() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let shell = unlisted_shell(&s);
    let config = s.root.join("config").join(option_env!("HC_DATA_DIR").unwrap_or("herdr-core")).join("config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, format!("shell = {shell:?}")).unwrap();
    let templates = s.root.join("config").join(option_env!("HC_DATA_DIR").unwrap_or("herdr-core")).join("templates");
    std::fs::create_dir_all(&templates).unwrap();
    let back = s.root.join("back");
    let command = format!(
        "sh -c 'stty -echo; echo ready; read -r task; while [ ! -e {} ]; do sleep 0.02; done; exec {}'",
        back.display(),
        shell.join(" ")
    );
    std::fs::write(templates.join("quiet.md"), format!("---\nready: quiet\ncommand: {command}\n---\n")).unwrap();
    let r = s.json(&["run", "--bg", "quiet", "first task"]);
    assert_eq!(r["first_message"]["sent"], true, "{r}");
    let t = r["address"].as_str().unwrap().to_string();
    let mut held = s.cmd();
    held.args(["--json", "wait", &t, "--timeout", "5"]);
    let waiting = std::thread::spawn(move || serde_json::from_slice::<Value>(&held.output().unwrap().stdout).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::fs::write(&back, "").unwrap();
    let r = waiting.join().unwrap();
    assert_eq!(r["reason"], "status", "a task whose program is back at the shell is over: {r}");
    assert_eq!(get(&s, &t)["foreground"]["shell"], true, "{r}");
}
