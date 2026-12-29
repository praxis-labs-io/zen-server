//! What a program that asked for in-band resize reports (mode 2048) receives from its viewers.
#![cfg(unix)]

mod common;

use common::framed::Viewer;
use common::*;
use herdr_core::wire;
use serde_json::json;
use std::path::PathBuf;

const ASK: &str = "\x1b[?2048h";
const POINTER_MOVE: &str = "\x1b[<35;5;5M";
const BIG: (u16, u16) = (100, 30);
const SMALL: (u16, u16) = (80, 24);
const WIDE_CELL: (u32, u32) = (9, 18);
const NARROW_CELL: (u32, u32) = (7, 14);

struct Program<'a> {
    host: &'a Session,
    terminal: String,
    log: PathBuf,
    printed: usize,
    read: usize,
}

impl<'a> Program<'a> {
    fn start(host: &'a Session) -> Program<'a> {
        let log = host.root.join("input");
        let body = format!(
            "stty raw -echo; printf ready; (n=0; while :; do w print$n; cat {}/print$n; n=$((n+1)); done) & cat > {}",
            host.root.display(),
            log.display()
        );
        let terminal = run(host, &["sh", "-c", &script(host, &body)]);
        wait_until("ready", || text(host, &terminal).contains("ready"));
        Program { host, terminal, log, printed: 0, read: 0 }
    }

    fn print(&mut self, bytes: &str) -> String {
        let mark = format!("<{}>", self.printed);
        let whole = self.host.root.join("whole");
        std::fs::write(&whole, format!("{bytes}{mark}")).unwrap();
        std::fs::rename(whole, self.host.root.join(format!("print{}", self.printed))).unwrap();
        self.printed += 1;
        wait_until("printed", || text(self.host, &self.terminal).contains(&mark));
        mark
    }

    fn input_until(&mut self, end: &str) -> String {
        let input = || String::from_utf8_lossy(&std::fs::read(&self.log).unwrap_or_default()).into_owned();
        wait_until("input", || input()[self.read..].ends_with(end));
        let new = input().split_off(self.read);
        self.read += new.len();
        new.strip_suffix(end).unwrap().to_string()
    }

    fn heard(&mut self, bytes: &str, viewers: &mut [&mut Viewer]) -> String {
        let mark = self.print(bytes);
        for v in viewers.iter_mut() {
            v.shows(&mark);
            answer(v);
        }
        let last = viewers.last_mut().expect("a viewer");
        last.conn.send(last.channel, wire::AUTOMATIC_INPUT, mark.as_bytes());
        self.input_until(&mark)
    }

    fn size(&self) -> (u16, u16) {
        let t = get(self.host, &self.terminal);
        (t["cols"].as_u64().unwrap() as u16, t["rows"].as_u64().unwrap() as u16)
    }
}

/// Attaches as ZenTerm does. libghostty-vt stands in for its surface: both report on enable and on resize.
fn app(s: &Session, terminal: &str, (cols, rows): (u16, u16), cell: (u32, u32)) -> Viewer {
    let asks = json!({"resize_notifications": true, "size_owner": true, "display": {"cell": [cell.0, cell.1]}});
    let mut v = Viewer::attach(s, terminal, cols, rows, asks);
    v.screen.set_display(None, None, None, Some(cell));
    v
}

fn answer(v: &mut Viewer) {
    let replies = v.screen.take_responses();
    v.conn.send(v.channel, wire::AUTOMATIC_INPUT, &replies);
    v.conn.call("terminal.list", json!({}));
}

fn resize(v: &mut Viewer, (cols, rows): (u16, u16)) {
    v.conn.send(v.channel, wire::RESIZE, &[cols.to_le_bytes(), rows.to_le_bytes()].concat());
    v.screen.resize(cols, rows);
    answer(v);
}

fn types(v: &mut Viewer, key: &str) {
    v.typed(key.as_bytes());
    v.conn.call("terminal.list", json!({}));
}

fn report((cols, rows): (u16, u16), (width, height): (u32, u32)) -> String {
    format!("\x1b[48;{rows};{cols};{};{}t", u32::from(rows) * height, u32::from(cols) * width)
}

fn near(host: &Session) -> (Session, PathBuf) {
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, host);
    s.env.extend([("HC_SSH".into(), ssh), ("HC_RECONNECT_MS".into(), "200".into())]);
    s.json(&["machine", "add", "host"]);
    (s, line_pid)
}

fn drop_line(near: &Session, line_pid: &PathBuf) {
    let state = || near.json(&["machine", "ls"])["machines"][0]["state"].clone();
    touch(near, "down");
    let pid: i32 = std::fs::read_to_string(line_pid).unwrap().trim().parse().unwrap();
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    wait_until("the line down", || state() == "unreachable");
    std::fs::remove_file(near.root.join("down")).unwrap();
    wait_until("the line back", || state() == "connected");
}

fn attach_client(p: &Program, grid: (u16, u16), cell: (u32, u32)) -> Viewer {
    let start = format!("attach-{}", grid.0);
    let body = format!("w {start}; exec {} attach {}", p.host.bin.display(), p.terminal);
    let outer = run(p.host, &["sh", "-c", &script(p.host, &body)]);
    let v = app(p.host, &outer, grid, cell);
    touch(p.host, &start);
    wait_until("hc attach sets the size", || p.size() == grid);
    v
}

#[test]
fn one_viewer_reports_once_whether_it_attached_before_or_after_the_program_asked() {
    for headless in [false, true] {
        let s = Session::new();
        let mut p = Program::start(&s);
        if headless {
            p.print(ASK);
        }
        let mut v = app(&s, &p.terminal, BIG, WIDE_CELL);
        let heard = p.heard(if headless { "" } else { ASK }, &mut [&mut v]);
        assert_eq!(heard, report(BIG, WIDE_CELL), "headless={headless}");
        assert_eq!(p.heard("", &mut [&mut v]), "", "more output is no new geometry, headless={headless}");
    }
}

#[test]
fn a_handoff_that_changes_no_geometry_reports_nothing() {
    let s = Session::new();
    let mut p = Program::start(&s);
    let mut a = app(&s, &p.terminal, BIG, WIDE_CELL);
    let mut b = app(&s, &p.terminal, BIG, WIDE_CELL);
    p.heard(ASK, &mut [&mut a, &mut b]);
    for (key, a_leads) in [("a", true), ("b", false)] {
        types(if a_leads { &mut a } else { &mut b }, key);
        assert_eq!(p.heard("", &mut [&mut a, &mut b]), key, "only the key that took the size");
        assert_eq!((a.sized_by == Some(json!({})), b.sized_by == Some(json!({}))), (a_leads, !a_leads));
    }
}

#[test]
fn two_viewers_only_ever_report_the_applied_grid() {
    let s = Session::new();
    let mut p = Program::start(&s);
    let mut a = app(&s, &p.terminal, SMALL, NARROW_CELL);
    let mut b = app(&s, &p.terminal, BIG, WIDE_CELL);
    let check = |heard: String, applied, leader| {
        let mut rest = heard.clone();
        for cell in [NARROW_CELL, WIDE_CELL] {
            rest = rest.replace(&report(applied, cell), "");
        }
        assert_eq!(rest, "", "a report of another grid: {heard:?}");
        assert!(heard.contains(&report(applied, leader)), "none from the viewer that sets the size: {heard:?}");
    };
    check(p.heard(ASK, &mut [&mut a, &mut b]), BIG, WIDE_CELL);
    resize(&mut b, (90, 20));
    check(p.heard("", &mut [&mut a, &mut b]), (90, 20), WIDE_CELL);
    types(&mut a, "a");
    let heard = p.heard("", &mut [&mut a, &mut b]);
    check(heard.replacen('a', "", 1), SMALL, NARROW_CELL);
}

#[test]
fn a_report_is_never_typing_here_or_over_a_line() {
    for over_a_line in [false, true] {
        let mut host = Session::new();
        host.env.extend([("HC_QUIET_MS", "60000"), ("HC_STARTED_MS", "0")].map(|(k, v)| (k.into(), v.into())));
        let mut p = Program::start(&host);
        let far = over_a_line.then(|| near(&host).0);
        let address = if over_a_line { format!("host/{}", p.terminal) } else { p.terminal.clone() };
        let s = far.as_ref().unwrap_or(&host);
        let mut idle = app(s, &address, SMALL, NARROW_CELL);
        let mut leader = app(s, &address, BIG, WIDE_CELL);
        p.heard(ASK, &mut [&mut leader, &mut idle]);
        assert!(idle.screen.dec_mode(2048), "idle's terminal answers too");
        assert_eq!(p.size(), BIG, "over_a_line={over_a_line}");
        resize(&mut leader, (90, 20));
        p.heard("", &mut [&mut leader, &mut idle]);
        assert_eq!(p.size(), (90, 20), "over_a_line={over_a_line}");
        assert_eq!(leader.sized_by, Some(json!({})), "over_a_line={over_a_line}");
        let sent = host.connect().call(1, "terminal.send", json!({"terminal": p.terminal, "text": "hi"}));
        assert!(sent["error"].is_null(), "a send waits only for a person: {sent}");
        assert!(p.heard("", &mut [&mut idle]).contains("hi"));
    }
}

#[test]
fn a_viewer_back_after_a_dropped_line_reports_the_applied_geometry_once() {
    let host = Session::new();
    let mut p = Program::start(&host);
    let (s, line_pid) = near(&host);
    let mut v = app(&s, &format!("host/{}", p.terminal), BIG, WIDE_CELL);
    assert_eq!(p.heard(ASK, &mut [&mut v]), report(BIG, WIDE_CELL));
    drop_line(&s, &line_pid);
    assert_eq!(p.heard("", &mut [&mut v]), report(BIG, WIDE_CELL), "it ran headless meanwhile, at another size");
    assert_eq!(p.size(), BIG);
}

#[test]
fn hc_attach_passes_on_one_report() {
    let s = Session::new();
    let mut p = Program::start(&s);
    let mut client = attach_client(&p, BIG, WIDE_CELL);
    let mark = p.print(ASK);
    client.shows(&mark);
    answer(&mut client);
    client.typed(POINTER_MOVE.as_bytes());
    assert_eq!(p.input_until(POINTER_MOVE), report(BIG, WIDE_CELL));
}

#[test]
#[ignore = "ZEN-1561: the repaint after a resize asks the viewer's terminal to report again"]
fn one_viewer_reports_its_resize_once() {
    let s = Session::new();
    let mut p = Program::start(&s);
    let mut v = app(&s, &p.terminal, BIG, WIDE_CELL);
    p.heard(ASK, &mut [&mut v]);
    resize(&mut v, SMALL);
    assert_eq!(p.heard("", &mut [&mut v]), report(SMALL, WIDE_CELL));
}

#[test]
#[ignore = "ZEN-1561: every viewer reports, each with its own cell size"]
fn two_viewers_report_once_when_the_program_asks() {
    let s = Session::new();
    let mut p = Program::start(&s);
    let mut idle = app(&s, &p.terminal, BIG, NARROW_CELL);
    let mut leader = app(&s, &p.terminal, BIG, WIDE_CELL);
    assert_eq!(p.heard(ASK, &mut [&mut idle, &mut leader]), report(BIG, WIDE_CELL));
}

#[test]
#[ignore = "ZEN-1561: every viewer reports a resize, and again after its repaint"]
fn two_viewers_report_a_resize_once() {
    let s = Session::new();
    let mut p = Program::start(&s);
    let mut idle = app(&s, &p.terminal, BIG, NARROW_CELL);
    let mut leader = app(&s, &p.terminal, BIG, WIDE_CELL);
    p.heard(ASK, &mut [&mut idle, &mut leader]);
    resize(&mut leader, SMALL);
    assert_eq!(p.heard("", &mut [&mut idle, &mut leader]), report(SMALL, WIDE_CELL));
}

#[test]
#[ignore = "ZEN-1561: nobody reports when only the cell size changes hands"]
fn a_handoff_to_another_cell_size_reports_the_new_geometry_once() {
    let s = Session::new();
    let mut p = Program::start(&s);
    let mut idle = app(&s, &p.terminal, BIG, NARROW_CELL);
    let mut leader = app(&s, &p.terminal, BIG, WIDE_CELL);
    p.heard(ASK, &mut [&mut idle, &mut leader]);
    types(&mut idle, "a");
    let heard = p.heard("", &mut [&mut idle, &mut leader]);
    assert_eq!(heard.replacen('a', "", 1), report(BIG, NARROW_CELL));
}

#[test]
#[ignore = "ZEN-1561: hc attach sends its terminal's replies as typing"]
fn a_report_through_hc_attach_does_not_take_the_size() {
    let s = Session::new();
    let mut p = Program::start(&s);
    let mut idle = attach_client(&p, SMALL, NARROW_CELL);
    let _leader = attach_client(&p, BIG, WIDE_CELL);
    let mark = p.print(ASK);
    idle.shows(&mark);
    answer(&mut idle);
    idle.typed(POINTER_MOVE.as_bytes());
    p.input_until(POINTER_MOVE);
    assert_eq!(p.size(), BIG, "nobody typed");
}
