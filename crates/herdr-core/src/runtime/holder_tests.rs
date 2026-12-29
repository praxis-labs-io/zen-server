//! A starting core against holders that fail, answer late or are gone.
use super::tests::remove_root;
use super::*;
use std::path::Path;

/// A scratch session whose saved registry has one live terminal per holder named.
struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new(holders: &[&str]) -> Scratch {
        let root = crate::test_tmp().join(format!("hc-find-{}", platform::random_hex()));
        let s = Scratch { root };
        s.paths().create_dirs().unwrap();
        let mut reg = Registry::default();
        for holder in holders {
            let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() };
            let id = reg.create(new, now_ms()).unwrap();
            let t = reg.terminals.get_mut(&id).unwrap();
            (t.holder, t.pid) = (Some(holder.to_string()), Some(1));
        }
        std::fs::write(s.paths().state.join("terminals.json"), serde_json::to_vec(&reg).unwrap()).unwrap();
        s
    }

    fn paths(&self) -> Paths {
        Paths {
            state: self.root.join("state"),
            config: self.root.join("config.toml"),
            socket: self.root.join("run/core.sock"),
            holder_socket: self.root.join("run/core.holder.sock"),
        }
    }

    fn socket(&self, holder: &str) -> PathBuf {
        self.root.join(format!("run/core.holder.{holder}.sock"))
    }

    /// Holder `instance` running terminal `id`; hangs up on its first `failures` cores.
    fn serve(&self, instance: &str, id: u32, failures: usize) {
        self.serve_until(instance, id, failures, None);
    }

    /// The same, sending one frame no core can read once `spoiled` says so.
    fn serve_until(&self, instance: &str, id: u32, failures: usize, mut spoiled: Option<mpsc::Receiver<()>>) {
        let held = proto::HeldTerminal { id, pid: 1, cols: 80, rows: 24, exit: None, raw_offset: 0, saved_offset: 0 };
        let welcome = proto::Welcome {
            version: proto::VERSION,
            instance: instance.into(),
            pid: 0,
            build: crate::client::build_id(),
            login_session: None,
            draining: false,
            previous: "crash".into(),
            terminals: vec![held],
        };
        let mut answer = proto::json_frame(proto::WELCOME, 0, &welcome);
        answer.extend(proto::frame(proto::TAIL, id, b""));
        let listener = platform::listen(&self.socket(instance)).unwrap();
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let (mut stream, answer, spoiled) = (stream.unwrap(), answer.clone(), spoiled.take());
                std::thread::spawn(move || {
                    let Ok(Some(_)) = proto::read(&mut stream) else { return };
                    if n < failures {
                        return;
                    }
                    let _ = io::Write::write_all(&mut stream, &answer);
                    if spoiled.is_some_and(|s| s.recv().is_ok()) {
                        let _ = io::Write::write_all(&mut stream, &super::tests::GARBAGE);
                    }
                    while let Ok(Some(_)) = proto::read(&mut stream) {}
                });
            }
        });
    }

    /// A socket whose holder died without removing it.
    fn stale(&self, holder: &str) {
        drop(platform::listen(&self.socket(holder)).unwrap());
    }

    /// A path that answers neither yes nor no, even to root.
    fn unreadable(path: &Path) {
        std::os::unix::fs::symlink(path, path).unwrap();
    }

    fn start(&self) -> Arc<Core> {
        Core::start(self.paths(), CoreInfo { id: "test".into(), name: "test".into() }).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove_root(&self.root);
    }
}

fn adopted(core: &Core, id: u32) -> bool {
    core.lock().link(id).is_some()
}

/// Still what it was: live under its holder, no end recorded, nothing to respawn or sweep, and closed to typing.
fn undecided(core: &Core, id: u32) -> bool {
    let st = core.lock();
    let t = &st.reg.terminals[&id];
    t.is_live() && t.holder.is_some() && t.pid.is_some() && t.reason.is_none() && t.check_program().is_err()
}

fn lost(core: &Core, id: u32) -> bool {
    core.lock().reg.terminals[&id].reason.as_deref() == Some("stopped_by_restart")
}

#[test]
fn a_holder_that_fails_once_is_adopted_at_the_same_start() {
    let s = Scratch::new(&["aa"]);
    s.serve("aa", 1, 1);
    let core = s.start();
    assert!(adopted(&core, 1));
}

#[tokio::test]
async fn a_holder_that_keeps_failing_keeps_its_socket_and_terminals() {
    let s = Scratch::new(&["aa"]);
    s.serve("aa", 1, usize::MAX);
    let core = not_attached(&s);
    core.lock().reg.holder_sockets.insert("aa".into(), holders::file_name(&s.socket("aa")));
    core.attach_all();
    assert!(undecided(&core, 1));
    assert!(s.socket("aa").exists());
    core.shutdown().await.unwrap();
    assert!(undecided(&core, 1), "it took the stop's bytes, but never said goodbye");
}

#[test]
fn an_unreachable_socket_ends_nothing() {
    let s = Scratch::new(&["aa"]);
    Scratch::unreadable(&s.socket("aa"));
    let core = s.start();
    assert!(undecided(&core, 1));
    assert!(s.socket("aa").symlink_metadata().is_ok());
}

#[test]
fn an_unreadable_folder_is_not_an_empty_one() {
    let s = Scratch::new(&["aa"]);
    std::fs::remove_dir(s.root.join("run")).unwrap();
    Scratch::unreadable(&s.root.join("run"));
    assert!(undecided(&s.start(), 1));
}

#[test]
fn a_stale_socket_is_removed_and_its_terminals_end() {
    let s = Scratch::new(&["aa"]);
    s.stale("aa");
    let core = s.start();
    assert!(lost(&core, 1));
    assert!(!s.socket("aa").exists());
}

/// `answer`, after `failures` errors that say nothing about whether a holder is there.
fn after<T>(failures: usize, mut answer: impl FnMut() -> io::Result<T>) -> impl FnMut() -> io::Result<T> {
    let mut left = failures;
    move || match left {
        0 => answer(),
        _ => {
            left -= 1;
            Err(io::Error::from(io::ErrorKind::Interrupted))
        }
    }
}

/// A core whose first start found nobody to ask, so a test can look for holders itself.
fn not_attached(s: &Scratch) -> Arc<Core> {
    let saved = s.paths().state.join("terminals.json");
    let registry = std::fs::read(&saved).unwrap();
    std::fs::remove_file(&saved).unwrap();
    let core = s.start();
    core.lock().reg = serde_json::from_slice(&registry).unwrap();
    core
}

#[test]
fn a_connection_or_listing_that_fails_once_changes_nothing() {
    let s = Scratch::new(&["aa"]);
    s.serve("aa", 1, 0);
    let core = not_attached(&s);
    let socket = s.socket("aa");
    let mut connect = after(1, || platform::connect(&socket));
    core.attach_from(after(1, || Ok(vec![socket.clone()])), |_| connect());
    assert!(adopted(&core, 1));
}

#[test]
fn a_folder_that_stays_unreadable_still_leaves_the_sockets_on_record() {
    let s = Scratch::new(&["aa", "bb", "cc"]);
    s.serve("aa", 1, 0);
    s.stale("bb");
    let core = not_attached(&s);
    for holder in ["aa", "bb"] {
        core.lock().reg.holder_sockets.insert(holder.into(), holders::file_name(&s.socket(holder)));
    }
    core.attach_from(after(usize::MAX, || Ok(vec![])), platform::connect);
    assert!(adopted(&core, 1));
    assert!(lost(&core, 2));
    assert!(undecided(&core, 3), "no socket on record, so nothing was asked");
}

#[test]
fn each_holder_is_decided_on_its_own() {
    let s = Scratch::new(&["aa", "bb", "cc", "dd"]);
    s.serve("aa", 1, 0);
    s.serve("bb", 2, 0);
    s.serve("dd", 4, 0);
    let first = s.start();
    assert!(adopted(&first, 1) && adopted(&first, 2) && lost(&first, 3) && adopted(&first, 4));
    let registry = serde_json::to_vec(&first.lock().reg).unwrap();
    drop(first);

    std::fs::remove_file(s.socket("bb")).unwrap();
    Scratch::unreadable(&s.socket("bb"));
    std::fs::remove_file(s.socket("dd")).unwrap();
    s.stale("dd");
    let next = not_attached(&s);
    next.lock().reg = serde_json::from_slice(&registry).unwrap();
    next.attach_all();
    assert!(adopted(&next, 1));
    assert!(undecided(&next, 2));
    assert!(lost(&next, 4), "its holder is gone, whatever became of the other one");
    assert!(!s.socket("dd").exists());
}

#[tokio::test]
async fn a_restart_carries_the_replies_owed_to_a_program_out_of_reach() {
    let s = Scratch::new(&["aa"]);
    Scratch::unreadable(&s.socket("aa"));
    let core = not_attached(&s);
    core.lock().reg.replies.insert(1, b"answer".to_vec());
    core.lock().reg.replies.insert(9, b"stale".to_vec());
    core.attach_all();
    core.handover().await.unwrap();
    assert_eq!(core.lock().reg.replies, [(1, b"answer".to_vec())].into());
}

#[tokio::test]
async fn a_stop_records_no_end_it_could_not_cause() {
    let s = Scratch::new(&["aa", "bb"]);
    Scratch::unreadable(&s.socket("aa"));
    let core = not_attached(&s);
    for holder in ["aa", "bb"] {
        core.lock().reg.holder_sockets.insert(holder.into(), holders::file_name(&s.socket(holder)));
    }
    Scratch::unreadable(&s.socket("bb"));
    core.attach_all();
    assert!(undecided(&core, 1) && undecided(&core, 2));
    std::fs::remove_file(s.socket("bb")).unwrap();
    s.stale("bb");
    core.shutdown().await.unwrap();
    assert!(undecided(&core, 1));
    assert_eq!(core.lock().reg.terminals[&2].reason.as_deref(), Some("server_stop"));
}

#[tokio::test]
async fn an_orphan_out_of_reach_is_ended_by_the_start_that_reaches_it() {
    let s = Scratch::new(&["aa"]);
    Scratch::unreadable(&s.socket("aa"));
    let core = not_attached(&s);
    {
        let mut st = core.lock();
        let t = st.reg.terminals.get_mut(&1).unwrap();
        (t.parent, t.die_with_parent) = (Some("t7".into()), true);
    }
    core.attach_all();
    let kids = core.lock().end_with_parent("t7");
    core.kill(&kids).await;
    assert!(undecided(&core, 1), "nothing was sent, so nothing ended");
    let registry = serde_json::to_vec(&core.lock().reg).unwrap();

    std::fs::remove_file(s.socket("aa")).unwrap();
    s.serve("aa", 1, 0);
    let next = not_attached(&s);
    next.lock().reg = serde_json::from_slice(&registry).unwrap();
    next.attach_all();
    let mut jobs = next.jobs_rx.lock().unwrap().take().unwrap();
    let owed = std::iter::from_fn(|| jobs.try_recv().ok()).any(|j| matches!(j, crate::notes::Job::Orphaned(7)));
    assert!(adopted(&next, 1) && owed);
}

#[tokio::test]
async fn asking_after_a_terminal_out_of_reach_leaves_nothing_behind() {
    let s = Scratch::new(&["aa"]);
    Scratch::unreadable(&s.socket("aa"));
    let core = s.start();
    assert_eq!(core.foreground(1).await, -1);
    assert!(core.lock().foreground.is_empty());
}

/// A live listener whose queue is full, as a holder too busy to accept has: macOS refuses, as for a dead one.
#[cfg(target_os = "macos")]
fn saturated(socket: &Path) -> (platform::Listener, Vec<platform::Stream>) {
    let listener = platform::listen(socket).unwrap();
    let queued: Vec<_> = std::iter::from_fn(|| platform::connect(socket).ok()).collect();
    assert_eq!(platform::connect(socket).unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
    (listener, queued)
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_live_holder_with_a_full_queue_is_not_a_dead_one() {
    let s = Scratch::new(&["aa"]);
    let _busy = saturated(&s.socket("aa"));
    let core = not_attached(&s);
    core.lock().reg.holder_sockets.insert("aa".into(), holders::file_name(&s.socket("aa")));
    core.attach_all();
    assert!(undecided(&core, 1));
    assert!(s.socket("aa").exists());
    core.shutdown().await.unwrap();
    assert!(undecided(&core, 1), "a stop it refused to hear ends nothing either");
}

#[tokio::test]
async fn a_link_that_fails_while_its_holder_is_out_of_reach_ends_nothing() {
    let s = Scratch::new(&["aa"]);
    let (spoil, spoiled) = mpsc::channel();
    s.serve_until("aa", 1, 0, Some(spoiled));
    let core = s.start();
    assert!(adopted(&core, 1));
    std::fs::remove_file(s.socket("aa")).unwrap();
    Scratch::unreadable(&s.socket("aa"));
    spoil.send(()).unwrap();
    let start = Instant::now();
    while core.lock().link(1).is_some() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(core.holder_start.lock().unwrap());
    assert!(!adopted(&core, 1) && undecided(&core, 1));
    core.shutdown().await.unwrap();
    assert!(undecided(&core, 1), "the stop could not reach it either");
}
