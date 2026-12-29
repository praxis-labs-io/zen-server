//! Output and exits stay with the program that made them.
#![cfg(unix)]

mod common;

use common::holder::*;
use common::{Session, pid_alive, wait_until};
use herdr_core::holder_proto as proto;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// As in holder.rs: how long an exit waits for its output.
const EXIT_DRAIN: Duration = Duration::from_millis(200);

fn next(core: &mut UnixStream) -> (u8, u32, Vec<u8>) {
    proto::read(core).expect("a holder frame within a second").expect("a connected holder")
}

fn frames_until_answered(core: &mut UnixStream, id: u32) -> Vec<(u8, u32, Vec<u8>)> {
    raw_send(core, proto::frame(proto::FOREGROUND, id, &[]));
    std::iter::from_fn(|| Some(next(core)).filter(|(kind, ..)| *kind != proto::FOREGROUND_IS)).collect()
}

fn output_until(core: &mut UnixStream, needle: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    while !output.windows(needle.len()).any(|w| w == needle) {
        let (kind, _, payload) = next(core);
        match kind {
            proto::OUTPUT => output.extend(payload),
            proto::SPAWNED => {}
            _ => panic!("frame {kind} before {:?}", String::from_utf8_lossy(needle)),
        }
    }
    output
}

fn release_and_spawn(core: &mut UnixStream, id: u32, argv: &[&str]) {
    raw_send(core, proto::frame(proto::RELEASE, id, &[]));
    raw_spawn(core, id, argv);
    while next(core).0 != proto::SPAWNED {}
}

fn shut_down(mut core: UnixStream) {
    raw_send(&mut core, proto::json_frame(proto::GOODBYE, 0, &proto::Goodbye::Shutdown));
    while next(&mut core).0 != proto::BYE {}
}

#[test]
fn a_released_programs_output_never_reaches_the_next_one_with_its_id() {
    let s = Session::new();
    let (_holder, socket) = raw_holder(&s, "reused-output");
    let (mut core, _) = raw_hello(&socket);
    for id in 1..=20 {
        raw_spawn(&mut core, id, &["yes", "OLD"]);
        output_until(&mut core, b"OLD");
        release_and_spawn(&mut core, id, &["sh", "-c", "printf NEW; exec sleep 100"]);
        let mut output = output_until(&mut core, b"NEW");
        output.extend(frames_until_answered(&mut core, id).into_iter().flat_map(|(_, _, payload)| payload));
        assert_eq!(String::from_utf8_lossy(&output), "NEW", "round {id}");
    }
    drop(core);
    let (mut core, welcome) = raw_hello(&socket);
    for held in &welcome.terminals {
        assert_eq!(next(&mut core), (proto::TAIL, held.id, b"NEW".to_vec()));
    }
    shut_down(core);
}

#[test]
fn a_released_programs_exit_never_ends_the_next_one_with_its_id() {
    let s = Session::new();
    let (_holder, socket) = raw_holder(&s, "reused-exit");
    let (mut core, _) = raw_hello(&socket);
    let end = s.root.join("end");
    let wait = "trap '' HUP; printf OLD; while [ ! -e \"$1\" ]; do sleep 0.02; done; exit 7";
    raw_spawn(&mut core, 1, &["sh", "-c", wait, "sh", end.to_str().unwrap()]);
    let (kind, _, spawned) = next(&mut core);
    assert_eq!(kind, proto::SPAWNED);
    let old = proto::parse::<proto::Spawned>(&spawned).unwrap().pid as i64;
    output_until(&mut core, b"OLD");
    release_and_spawn(&mut core, 1, &["sh", "-c", "printf NEW; exec sleep 100"]);
    output_until(&mut core, b"NEW");
    std::fs::write(end, "").unwrap();
    wait_until("the old program reaped", || !pid_alive(old));
    std::thread::sleep(2 * EXIT_DRAIN);
    assert_eq!(frames_until_answered(&mut core, 1), [], "frames for the running replacement");
    drop(core);
    let (mut core, welcome) = raw_hello(&socket);
    assert_eq!(welcome.terminals[0].exit, None);
    assert_eq!(next(&mut core), (proto::TAIL, 1, b"NEW".to_vec()));
    shut_down(core);
}

/// macOS revokes the PTY when its session leader exits, so no descendant can write to it there.
#[cfg(target_os = "linux")]
#[test]
fn a_descendant_holding_the_pty_sends_nothing_after_the_exit() {
    let s = Session::new();
    let (_holder, socket) = raw_holder(&s, "descendant");
    let (mut core, _) = raw_hello(&socket);
    let (go, wrote) = (s.root.join("go"), s.root.join("wrote"));
    let script = "trap '' HUP; (while [ ! -e \"$1\" ]; do sleep 0.02; done; printf AFTER; : > \"$2\"; sleep 100) & printf BEFORE";
    raw_spawn(&mut core, 1, &["sh", "-c", script, "sh", go.to_str().unwrap(), wrote.to_str().unwrap()]);
    assert_eq!(output_until(&mut core, b"BEFORE"), b"BEFORE");
    let (kind, _, exit) = next(&mut core);
    assert_eq!((kind, proto::parse::<proto::Exit>(&exit).unwrap().code), (proto::EXITED, Some(0)));
    std::fs::write(go, "").unwrap();
    wait_until("the descendant wrote", || wrote.exists());
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(frames_until_answered(&mut core, 1), [], "frames after the exit");

    drop(core);
    let (mut core, welcome) = raw_hello(&socket);
    assert_eq!(welcome.terminals[0].exit.and_then(|exit| exit.code), Some(0));
    assert_eq!(next(&mut core), (proto::TAIL, 1, b"BEFOREAFTER".to_vec()), "the recovery tail keeps every byte");
    shut_down(core);
}
