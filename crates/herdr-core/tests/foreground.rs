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
        "stty -echo; echo ready; read -r task; while [ ! -e {} ]; do sleep 0.02; done; exec {}",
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

fn shell_bin(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|exe| exe.is_file())
}

fn hc_in(s: &Session, t: &str, args: &[&str]) -> Value {
    let out = s.cmd().env("HC_TERMINAL_ID", t).args(["--json"]).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn an_agent_exiting_to_its_shell_stops_notes_into_the_shell_and_a_new_one_gets_them_again() {
    let shells: Vec<(&str, std::path::PathBuf)> =
        ["bash", "zsh"].into_iter().filter_map(|name| Some((name, shell_bin(name)?))).collect();
    assert!(shells.iter().any(|(n, _)| *n == "bash"), "bash required");
    if cfg!(target_os = "macos") {
        assert!(shells.iter().any(|(n, _)| *n == "zsh"), "zsh required on macOS");
    }
    std::thread::scope(|scope| {
        for (name, shell) in &shells {
            scope.spawn(move || {
                let mut s = Session::new();
                s.env.push(("SHELL".into(), shell.display().to_string()));
                s.env.push(("ZDOTDIR".into(), s.root.display().to_string()));
                s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
                s.env.push(("HC_QUIET_MS".into(), "0".into()));
                s.env.push(("HC_STARTED_MS".into(), "300".into()));
                for rc in [".bashrc", ".bash_profile", ".zshrc", ".zprofile"] {
                    std::fs::write(s.root.join(rc), "").unwrap();
                }

                let agent = executable(
                    &s,
                    &format!(
                        "#!/bin/sh\n{}",
                        script(
                            &s,
                            "stty -echo; r state=idle; \
                             while read -r l; do \
                               case \"$l\" in \
                                 /exit) [ \"$1\" = clear ] && r state=clear; stty echo; exit 0 ;; \
                                 *) echo \"agent-got:$l\" ;; \
                               esac; \
                             done"
                        )
                    ),
                );

                let p = run(&s, &[]);
                wait_until("shell ready", || get(&s, &p)["foreground"]["shell"] == true);

                s.json(&["send", &p, &agent]);
                wait_until("first agent idle", || {
                    get(&s, &p)["reported"] == true && get(&s, &p)["status"]["state"] == "idle"
                });

                let h1 = hc_in(&s, &p, &["run", "--bg", "sh", "-c", &script(&s, "w h1; echo first-helper; exit 0")])
                    ["address"]
                    .as_str()
                    .unwrap()
                    .to_string();
                touch(&s, "h1");
                wait_until("running agent gets helper note", || {
                    let screen = text(&s, &p);
                    screen.contains("agent-got:") && screen.contains(&format!("{h1} exited"))
                });

                let ran = s.root.join("ran-in-shell");
                let h2_body = script(&s, &format!("w h2; echo 'touch {}'; echo second-line; exit 1", ran.display()));
                let h2 = hc_in(&s, &p, &["run", "--bg", "sh", "-c", &h2_body])["address"].as_str().unwrap().to_string();

                s.json(&["send", &p, "/exit"]);
                wait_until("returned to shell", || get(&s, &p)["foreground"]["shell"] == true);

                touch(&s, "h2");
                wait_until("h2 finished", || get(&s, &h2)["state"] == "finished");
                std::thread::sleep(std::time::Duration::from_millis(350));
                assert!(!ran.exists(), "{name}: helper exit note ran commands in plain shell");
                assert!(!text(&s, &p).contains(&format!("{h2} exited")), "{name}: note typed into shell");
                assert_eq!(get(&s, &p)["status"], Value::Null, "{name}");
                assert_eq!(get(&s, &p)["reported"], false, "{name}: shell must clear reported");

                let peer = run(&s, &["sh", "-c", &script(&s, "r state=idle; sleep 100")]);
                wait_until("peer ready", || get(&s, &peer)["reported"] == true);
                hc_in(&s, &peer, &["send", &p, "echo plain-shell-cmd"]);
                wait_until("plain shell command ran", || text(&s, &p).contains("plain-shell-cmd"));
                assert!(!text(&s, &p).contains(&format!("from=\"{peer}\"")), "{name}: shell got tagged agent envelope");
                assert_eq!(s.json(&["wait", &p, "--timeout", "0.2"])["reason"], "timeout", "{name}: shell waits");

                s.json(&["send", &p, &format!("{agent} clear")]);
                wait_until("second agent idle", || {
                    get(&s, &p)["reported"] == true && get(&s, &p)["status"]["state"] == "idle"
                });

                let h3 = hc_in(&s, &p, &["run", "--bg", "sh", "-c", &script(&s, "w h3; echo third-helper; exit 0")])
                    ["address"]
                    .as_str()
                    .unwrap()
                    .to_string();
                touch(&s, "h3");
                wait_until("restarted agent gets notes again", || {
                    let screen = text(&s, &p);
                    screen.contains(&format!("{h2} exited")) && screen.contains(&format!("{h3} exited"))
                });

                let h4_body = script(&s, &format!("w h4; echo 'touch {}'; exit 1", ran.display()));
                let h4 = hc_in(&s, &p, &["run", "--bg", "sh", "-c", &h4_body])["address"].as_str().unwrap().to_string();
                s.json(&["send", &p, "/exit"]);
                wait_until("returned to shell after clear", || get(&s, &p)["foreground"]["shell"] == true);
                assert_eq!(get(&s, &p)["reported"], false, "{name}: clear before exit still resets reported at shell");
                touch(&s, "h4");
                wait_until("h4 finished", || get(&s, &h4)["state"] == "finished");
                std::thread::sleep(std::time::Duration::from_millis(350));
                assert!(!ran.exists(), "{name}: helper note after state=clear exit ran in shell");
                assert!(!text(&s, &p).contains(&format!("{h4} exited")), "{name}: note typed after state=clear exit");
            });
        }
    });
}

#[test]
fn a_note_arriving_right_after_an_agent_returns_to_its_shell_before_a_foreground_poll_types_nothing() {
    let mut s = Session::new();
    s.env.push(("SHELL".into(), bash(&s)));
    s.env.push(("HC_FOREGROUND_MS".into(), "10000".into()));
    s.env.push(("HC_QUIET_MS".into(), "0".into()));
    for rc in [".bashrc", ".bash_profile"] {
        std::fs::write(s.root.join(rc), "").unwrap();
    }
    let agent =
        executable(&s, &format!("#!/bin/sh\n{}", script(&s, "stty -echo; r state=idle; read -r _; stty echo; exit 0")));
    let p = run(&s, &[]);
    s.json(&["send", &p, &format!("{agent}; printf '%s%s\\n' BACK_AT _SHELL_PROMPT")]);
    wait_until("agent reported", || get(&s, &p)["reported"] == true);

    let ran = s.root.join("race-ran");
    let h_body = script(&s, &format!("w go; echo 'touch {}'; exit 1", ran.display()));
    let h = hc_in(&s, &p, &["run", "--bg", "sh", "-c", &h_body])["address"].as_str().unwrap().to_string();

    s.json(&["send", &p, "/exit"]);
    wait_until("shell prompt returned before poll", || text(&s, &p).contains("BACK_AT_SHELL_PROMPT"));
    touch(&s, "go");
    wait_until("helper finished", || get(&s, &h)["state"] == "finished");
    std::thread::sleep(std::time::Duration::from_millis(350));
    assert!(!ran.exists(), "note beat foreground poll and ran command in shell");
    assert!(!text(&s, &p).contains(&format!("{h} exited")), "note typed into shell before foreground poll");
    assert_eq!(get(&s, &p)["reported"], false);
}

/// A bash the core can't read, so Linux denies the core its folder, as it does for another user's program.
#[cfg(target_os = "linux")]
fn guarded_shell(s: &Session) -> String {
    use std::os::unix::fs::PermissionsExt;
    let copy = s.root.join("guarded-shell");
    std::fs::copy(bash(s), &copy).unwrap();
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o111)).unwrap();
    copy.display().to_string()
}

#[cfg(target_os = "linux")]
fn run_guarded_shell(s: &Session) -> (String, u64) {
    let shell = guarded_shell(s);
    let argv = [shell.as_str(), "--norc", "--noprofile", "-i"];
    let t = run_with_shell(s, &argv, &argv);
    wait_until("the shell at its prompt", || get(s, &t)["foreground"]["shell"] == true);
    let pid = get(s, &t)["pid"].as_u64().unwrap();
    let denied = std::fs::read_link(format!("/proc/{pid}/cwd")).expect_err("run this test without root");
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
    (t, pid)
}

#[cfg(target_os = "linux")]
fn report(s: &Session, t: &str, url: &str) {
    s.json(&["send", t, &format!("printf '\\033]7;%s\\007' '{url}'")]);
}

#[cfg(target_os = "linux")]
fn shows_report(s: &Session, t: &str, path: Value) {
    wait_until(&format!("reported folder {path}"), || get(s, t)["foreground"]["reported_cwd"] == path);
    assert_eq!(get(s, t)["foreground"]["cwd"], "", "a report is never given as the OS's folder");
}

#[cfg(target_os = "linux")]
#[test]
fn a_program_whose_folder_linux_denies_keeps_its_other_facts() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let (t, pid) = run_guarded_shell(&s);
    let foreground = get(&s, &t)["foreground"].clone();
    assert_eq!(foreground["pid"], pid);
    assert_eq!(foreground["name"], "guarded-shell");
    assert_eq!(foreground["argv"][1], "--norc");
    assert_eq!(foreground["cwd"], "", "nothing reported a folder");
    assert_eq!(foreground["password_input"], false);

    s.json(&["send", &t, "read -s secret"]);
    wait_until("a password prompt", || get(&s, &t)["foreground"]["password_input"] == true);
    s.json(&["keys", &t, "enter"]);
    wait_until("the prompt back", || get(&s, &t)["foreground"]["password_input"] == false);

    s.json(&["send", &t, "exit"]);
    wait_until("exit", || get(&s, &t)["state"] == "finished");
    assert!(get(&s, &t)["foreground"].is_null());
}

#[cfg(target_os = "linux")]
#[test]
fn a_folder_report_fills_in_only_while_linux_denies_the_folder() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let (t, pid) = run_guarded_shell(&s);
    report(&s, &t, "file://localhost/reported%20folder");
    shows_report(&s, &t, json!("/reported folder"));
    report(&s, &t, "file://elsewhere.invalid/remote");
    shows_report(&s, &t, Value::Null);
    report(&s, &t, "file:///reported");
    shows_report(&s, &t, json!("/reported"));

    let launched_in = std::fs::canonicalize(get(&s, &t)["cwd"].as_str().unwrap()).unwrap();
    let job = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "w back")));
    s.json(&["send", &t, &job]);
    wait_until("the OS folder", || get(&s, &t)["foreground"]["cwd"] == json!(launched_in));
    assert_ne!(get(&s, &t)["foreground"]["pid"], pid, "a job the OS lets us read is in front");
    touch(&s, "back");
    wait_until("the shell back in front", || get(&s, &t)["foreground"]["pid"] == pid);
    assert!(get(&s, &t)["foreground"]["reported_cwd"].is_null(), "the OS contradicted the report");
    report(&s, &t, "file:///reported");
    shows_report(&s, &t, json!("/reported"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_kept_terminal_restarts_in_the_last_folder_linux_gave_not_a_reported_one() {
    let mut s = Session::new();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let root = std::fs::canonicalize(&s.root).unwrap();
    let (observed, reported) = (root.join("observed"), root.join("reported"));
    std::fs::create_dir(&observed).unwrap();
    std::fs::create_dir(&reported).unwrap();
    let (t, pid) = run_guarded_shell(&s);
    let job = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "w back")));
    s.json(&["send", &t, &format!("cd {}; {job}", observed.display())]);
    wait_until("the OS folder", || get(&s, &t)["foreground"]["cwd"] == json!(observed));
    touch(&s, "back");
    wait_until("the shell back in front", || get(&s, &t)["foreground"]["pid"] == pid);
    report(&s, &t, &format!("file://localhost{}", reported.display()));
    shows_report(&s, &t, json!(reported));

    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    unsafe { libc::kill(holder as i32, libc::SIGKILL) };
    wait_until("a new shell", || get(&s, &t)["pid"].as_u64().is_some_and(|now| now != pid));
    assert_eq!(get(&s, &t)["cwd"], observed.to_str().unwrap());
}
