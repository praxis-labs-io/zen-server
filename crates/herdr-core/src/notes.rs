// Modified by Praxis Labs.
//! Parents and children: news about a child is typed into its parent agent
//! as a marked note, only when the parent can take it and hasn't seen it.

use crate::brand::Cli;
use crate::input::Step;
use crate::rpc::RpcError;
use crate::runtime::{Core, State, now_ms};
use crate::terminals::{Terminal, UserEnd, parse_id};
use std::sync::Arc;
use std::time::Duration;

/// Work that can't happen on the thread that noticed it.
pub enum Job {
    /// Try to type pending notes into this parent.
    Notes(u32),
    /// The parent finished: end children that asked to die with it.
    Orphaned(u32),
    /// News for a parent on a core that dialed in (`desktop/t3`).
    NotesAfar(String),
}

fn parent_id(t: &Terminal) -> Option<u32> {
    t.parent.as_deref().and_then(parse_id)
}

fn says(t: &Terminal, word: &str) -> bool {
    t.is_live() && t.status.as_ref().is_some_and(|s| s.state == word)
}

fn working(t: &Terminal) -> bool {
    says(t, "working")
}

fn blocked(t: &Terminal) -> bool {
    says(t, "blocked")
}

/// Blocked or errored: stuck in a way it can't report itself.
fn stuck(t: &Terminal) -> bool {
    blocked(t) || says(t, "error")
}

/// The last lines a plain program wrote, for its exit note: blanks dropped,
/// long lines cut, no control characters (the note is typed in).
fn last_lines(text: &str) -> Vec<String> {
    const LINES: usize = 20;
    const WIDTH: usize = 300;
    let mut lines: Vec<String> = text
        .lines()
        .rev()
        .map(|l| l.chars().filter(|c| !c.is_control() || *c == '\t').take(WIDTH).collect::<String>())
        .filter(|l| !l.trim().is_empty())
        .take(LINES)
        .collect();
    lines.reverse();
    lines
}

/// A parent can take a note: a live agent not on a dialog (typing could answer
/// it), with a program to type into. A working agent takes typed text as a
/// message, like any steer.
fn can_take_note(t: &Terminal) -> bool {
    t.is_live() && t.reported && !blocked(t) && t.check_program().is_ok()
}

/// `t7 reviewer`: address, then name or template.
pub fn who(t: &Terminal) -> String {
    match t.name.as_ref().or(t.template.as_ref()) {
        Some(name) => format!("{} {name}", t.address),
        None => t.address.clone(),
    }
}

impl Cli {
    /// Whether a tag says how to answer: zen's always, as the app's did; hc's on
    /// a worker's first message (`reach`).
    fn answers(self, reach: bool) -> bool {
        reach || matches!(self, Cli::Zen)
    }

    fn envelope(self, from: &str, reach: Option<&str>, text: &str) -> String {
        let tag = self.tag();
        let reach = match (self, reach) {
            (_, None) => String::new(),
            (Cli::Hc, Some(a)) => format!(" reach=\"hc send {a} when done or stuck\""),
            (Cli::Zen, Some(a)) => format!(" reply=\"zen pane send --pane {a} --enter\""),
        };
        format!("<{tag} from=\"{from}\"{reach}>{text}</{tag}>")
    }
}

/// What happened to a child, as it stands now: it stopped, it works again, it
/// is blocked, it hit an error, or it is gone. `address`: the child as its parent
/// calls it (`rohan/t7` from another machine). `last`: the last lines of a plain
/// program that ended.
fn note(cli: Cli, t: &Terminal, address: &str, last: &[String]) -> String {
    match cli {
        Cli::Hc => hc_note(t, address, last),
        Cli::Zen => zen_note(t, address, last),
    }
}

fn hc_note(t: &Terminal, address: &str, last: &[String]) -> String {
    let status = t.status.as_ref();
    let read = Cli::Hc.read(address);
    let (what, look, how) = if blocked(t) {
        let kind = status.and_then(|s| s.kind.as_deref()).unwrap_or("waiting");
        (format!("is blocked ({kind})"), "See", read)
    } else if stuck(t) {
        match status.and_then(|s| s.msg.lines().next()).map(|m| m.trim_end_matches('.')).filter(|m| !m.is_empty()) {
            Some(msg) => (format!("hit an error: {}", msg.chars().take(200).collect::<String>()), "See", read),
            None => ("hit an error".into(), "See", read),
        }
    } else if t.working_again.is_some() {
        ("is working again".into(), "Wait", format!("hc wait {address}"))
    } else if t.is_live() {
        (format!("stopped{}", stopped_word(t)), "Read", read)
    } else {
        let how = match (t.exit_code, t.signal) {
            (Some(code), _) => format!("exit {code}"),
            (_, Some(sig)) => format!("signal {sig}"),
            _ => t.reason.clone().unwrap_or_else(|| "ended".into()),
        };
        let how = match t.ended_by_user {
            Some(UserEnd::Close) => "killed, the user closed it".into(),
            Some(UserEnd::Quit) => format!("{how}, the user quit it"),
            None => how,
        };
        (format!("exited ({how})"), "Read", read)
    };
    let name = t.name.as_ref().or(t.template.as_ref()).map(|n| format!(" {n}")).unwrap_or_default();
    let gap = match last.is_empty() {
        true => ". ".to_string(),
        false => format!(". Last lines:\n{}\n", last.join("\n")),
    };
    format!("<hc>{address}{name} {what}{gap}{look}: {how}</hc>")
}

/// ` (idle)`: the word it stopped with, unless it is already at work again.
fn stopped_word(t: &Terminal) -> String {
    t.status.as_ref().filter(|_| !working(t)).map(|s| format!(" ({})", s.state)).unwrap_or_default()
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

/// ZenTerm's words for a child's news, as if the child sent them.
/// A pane on this Mac goes by its app number (`zen.pane`), which `zen` takes
/// whether it talks to the app or to this server; anything else by its address.
fn zen_note(t: &Terminal, address: &str, last: &[String]) -> String {
    let number = t.labels.get("zen.pane").filter(|p| p.parse::<u32>().is_ok_and(|n| n > 0 && n.to_string() == **p));
    let pane = number.filter(|_| address == t.address).map_or(address, String::as_str).to_string();
    let name = t.labels.get("zen.name").or(t.name.as_ref()).or(t.template.as_ref()).map(|n| escaped(n));
    let who = name.clone().unwrap_or_else(|| format!("pane {pane}"));
    let read = format!("read it with zen pane read --pane {pane}");
    let text = if blocked(t) {
        match t.status.as_ref().and_then(|s| s.kind.as_deref()) {
            Some("question") => {
                format!(
                    "{who} is asking a question: {read} and answer it, or ask the user when it is a product or scope call"
                )
            }
            Some("permission") => format!("{who} is blocked on a permission prompt; that decision is the user's"),
            Some("auth") => format!("{who} is blocked on a login; that decision is the user's"),
            _ => format!("{who} is blocked; that decision is the user's"),
        }
    } else if t.working_again.is_some() {
        format!("{who} is working again; wait on it with zen wait {pane}")
    } else if t.is_live() {
        format!("{who} stopped{}: {read}", stopped_word(t))
    } else {
        let code = t.exit_code.map(|c| format!(" with code {c}")).unwrap_or_default();
        let lines = match last.is_empty() {
            true => String::new(),
            false => format!(", last lines:\n{}", last.join("\n")),
        };
        match t.ended_by_user {
            Some(UserEnd::Close) => format!("{who} ended when the user closed its pane{lines}"),
            Some(UserEnd::Quit) => format!("{who} exited{code} after the user quit it{lines}"),
            None => format!("{who} exited{code}{lines}"),
        }
    };
    let from = name.map_or_else(|| pane.clone(), |n| format!("{pane} {n}"));
    Cli::Zen.envelope(&from, Some(&pane), &text)
}

impl Core {
    /// The note about child `id`, called `address` by its parent.
    fn note_for(&self, st: &State, id: u32, address: &str) -> String {
        let t = &st.reg.terminals[&id];
        // Any end the parent hasn't seen is news, a success too: a background
        // build that worked is what it waits to hear. A plain program's shows its last lines.
        let last = match !t.is_live() && !t.reported {
            true => last_lines(&self.screen_text(st, id).unwrap_or_default()),
            false => Vec::new(),
        };
        note(Cli::of_build(), t, address, &last)
    }

    /// Something notable happened to `id` (a turn ended, it got stuck, it exited).
    pub fn news(&self, st: &mut State, id: u32) {
        let Some(t) = st.reg.terminals.get_mut(&id) else { return };
        t.news += 1;
        t.working_again = None;
        if std::mem::take(&mut t.told_parent) && !stuck(t) && t.is_live() {
            t.seen = t.news; // a turn that ended after reporting to the parent
        }
        self.wake_parent(t);
    }

    /// `id` left a block to work: a note of its own, unless its parent looked
    /// at it since the block (read, answered, waited).
    pub fn resumed(&self, st: &mut State, id: u32) {
        let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.seen < t.news) else { return };
        t.working_again = Some(t.news);
        self.wake_parent(t);
    }

    fn wake_parent(&self, t: &Terminal) {
        match (parent_id(t), &t.parent) {
            (Some(p), _) if t.notify => drop(self.jobs.send(Job::Notes(p))),
            (None, Some(afar)) if t.notify => drop(self.jobs.send(Job::NotesAfar(afar.clone()))),
            _ => {}
        }
    }

    /// `caller` sent text that reached `to` (`t3`, or `laptop/t3` on another
    /// machine): if `to` is its parent, the end of this turn is no news.
    pub fn sent_to(&self, caller: Option<&str>, to: &str) {
        let mut st = self.lock();
        let to = crate::remote::peer_address(self, &st, to).unwrap_or_else(|| to.to_string());
        if let Some(c) = caller.and_then(parse_id).and_then(|c| st.reg.terminals.get_mut(&c))
            && c.parent.as_deref() == Some(to.as_str())
        {
            c.told_parent = true;
        }
    }

    /// The caller looked at `id`; if it is the parent, that news is seen.
    pub fn saw(&self, caller: Option<&str>, id: u32) {
        let mut st = self.lock();
        if let Some(t) = st.reg.terminals.get_mut(&id)
            && caller.is_some()
            && t.parent.as_deref() == caller
            && t.seen < t.news
        {
            t.seen = t.news;
            t.seen_ms = Some(now_ms());
            t.working_again = None;
            self.save(&st);
        }
    }

    /// Text from the agent `from` (a caller address) to the agent `to`, wrapped in
    /// a tag that says who sent it. As is when either isn't an agent: a person,
    /// a shell, a dialog. `from_name`: the name of a caller on another machine.
    /// `reach`: also say how to answer (a worker's first message; always in zen's words).
    pub fn tagged(&self, from: Option<&str>, from_name: Option<&str>, to: u32, text: &str, reach: bool) -> String {
        // `notes = false`: nothing hc adds on its own, tags included.
        if !self.notes_on() {
            return text.to_string();
        }
        let st = self.lock();
        let sender = from.and_then(parse_id).filter(|f| *f != to).and_then(|f| st.reg.terminals.get(&f));
        let target = st.reg.terminals.get(&to);
        // A child on another machine calling back (`rohan/t7`), not a shell there (`rohan/ppid:12`).
        if let Some(afar) = from.filter(|f| f.rsplit_once('/').is_some_and(|(_, local)| parse_id(local).is_some()))
            && target.is_some_and(|t| t.reported)
        {
            let answerable = crate::remote::answerable(&st, afar);
            let afar = crate::remote::as_listed(&st, afar);
            let named = match from_name.filter(|n| crate::addr::check_name(n).is_ok()) {
                Some(name) => format!("{afar} {name}"),
                None => afar.clone(),
            };
            let reply = (answerable && Cli::of_build().answers(reach)).then_some(afar.as_str());
            return Cli::of_build().envelope(&named, reply, text);
        }
        match sender.filter(|s| s.reported && target.is_some_and(|t| t.reported)) {
            Some(s) => {
                Cli::of_build().envelope(&who(s), Cli::of_build().answers(reach).then_some(s.address.as_str()), text)
            }
            None => text.to_string(),
        }
    }

    /// Children of `parent` with news it hasn't seen or been told, or back at
    /// work unheard, that it isn't already waiting for.
    fn unseen(&self, st: &State, address: &str) -> Vec<u32> {
        let address = address.to_string();
        st.reg
            .terminals
            .values()
            .filter(|t| t.parent.as_deref() == Some(address.as_str()) && t.notify)
            .filter(|t| t.news > t.seen.max(t.noted) || t.working_again.is_some())
            .filter(|t| !st.waiting.contains_key(&(address.clone(), t.id())))
            .map(Terminal::id)
            .collect()
    }

    /// Runs jobs for as long as the core runs.
    pub async fn run_jobs(self: Arc<Self>, mut jobs: tokio::sync::mpsc::UnboundedReceiver<Job>) {
        while let Some(job) = jobs.recv().await {
            match job {
                Job::Notes(parent) => {
                    let start = self.lock().note_tasks.insert(parent);
                    if start {
                        tokio::spawn(self.clone().deliver_notes(parent));
                    }
                }
                Job::NotesAfar(parent) => {
                    let mut st = self.lock();
                    let Some(called) = crate::remote::called_there(&st, &parent) else { continue };
                    let kids = self.unseen(&st, &parent);
                    if kids.is_empty() {
                        continue;
                    }
                    let notes: Vec<String> = kids
                        .iter()
                        .map(|id| self.note_for(&st, *id, &format!("{called}/{}", crate::terminals::address(*id))))
                        .collect();
                    for id in &kids {
                        let t = st.reg.terminals.get_mut(id).expect("listed");
                        t.noted = t.noted.max(t.news);
                        t.working_again = None;
                    }
                    self.save(&st);
                    crate::remote::tell_peer(&self, &mut st, &parent, &notes);
                }
                Job::Orphaned(parent) => {
                    let address = crate::terminals::address(parent);
                    let kids = self.lock().end_with_parent(&address);
                    let core = self.clone();
                    tokio::spawn(async move { core.kill(&kids).await });
                    crate::remote::send_orphan_notices(&self);
                }
            }
        }
    }

    /// Types notes into `parent` whenever it can take them, until there are none.
    fn notes_on(&self) -> bool {
        crate::config::load(&self.paths.config).map(|c| c.notes.unwrap_or(true)).unwrap_or(true)
    }

    async fn deliver_notes(self: Arc<Self>, parent: u32) {
        let enabled = self.notes_on();
        loop {
            let ready = |st: &State| st.reg.terminals.get(&parent).is_none_or(|t| !t.is_live() || can_take_note(t));
            while !self.wait_for(Duration::from_secs(60), ready).await {}
            let alive = self.lock().reg.terminals.get(&parent).is_some_and(|t| t.is_live());
            if !alive || !enabled {
                break;
            }
            match self.type_note(parent).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => continue, // it got busy while we waited for quiet: try again
            }
            let mut st = self.lock();
            if self.unseen(&st, &crate::terminals::address(parent)).is_empty() && !st.afar_notes.contains_key(&parent) {
                st.note_tasks.remove(&parent);
                return;
            }
        }
        self.lock().note_tasks.remove(&parent);
    }

    /// One batch of notes, built at typing time so stale news is dropped.
    async fn type_note(&self, parent: u32) -> Result<bool, RpcError> {
        let quiet = crate::config::delivery(&self.paths.config).notes_quiet.unwrap_or_else(crate::input::quiet);
        // Notes from other machines were decided there: type them as they are.
        let afar = self.lock().afar_notes.remove(&parent).unwrap_or_default();
        let typed = self
            .type_in(parent, quiet, true, |st, t| {
                if !can_take_note(t) {
                    return Err(RpcError::new("busy", "the parent got busy", ""));
                }
                let kids = self.unseen(st, &crate::terminals::address(parent));
                if kids.is_empty() && afar.is_empty() {
                    return Ok((Vec::new(), Vec::new()));
                }
                let mut text: Vec<String> =
                    kids.iter().map(|id| self.note_for(st, *id, &st.reg.terminals[id].address)).collect();
                text.extend(afar.iter().cloned());
                let bracketed = st.screens.get(&parent).is_some_and(|s| s.dec_mode(2004));
                let told = kids
                    .iter()
                    .map(|id| (*id, st.reg.terminals[id].news, st.reg.terminals[id].working_again))
                    .collect();
                let steps = vec![
                    Step::Write(note_paste(&text.join("\n"), bracketed)),
                    Step::Pause(crate::input::PASTE_GAP),
                    Step::Write(b"\r".to_vec()),
                ];
                Ok((told, steps))
            })
            .await;
        let told: Vec<(u32, u64, Option<u64>)> = match typed {
            Ok(told) => told,
            Err(e) => {
                if !afar.is_empty() {
                    self.lock().afar_notes.entry(parent).or_default().splice(0..0, afar);
                }
                return Err(e);
            }
        };
        let had_afar = !afar.is_empty();
        let mut st = self.lock();
        for (id, news, working_again) in &told {
            if let Some(t) = st.reg.terminals.get_mut(id) {
                t.noted = t.noted.max(*news);
                if t.working_again == *working_again {
                    t.working_again = None;
                }
            }
        }
        self.save(&st);
        Ok(!told.is_empty() || had_afar)
    }
}

/// A note pasted as one message: bracketed as Ghostty pastes it, or raw, so a
/// program without bracketed paste reads its newlines as line breaks, not Enter.
fn note_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed { ghostty_vt::paste(text, true) } else { text.as_bytes().to_vec() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::holder_proto::Exit;
    use serde_json::json;

    #[test]
    fn a_note_is_one_message_with_or_without_bracketed_paste() {
        assert_eq!(note_paste("a\nb", false), b"a\nb");
        assert_eq!(note_paste("a\nb", true), b"\x1b[200~a\nb\x1b[201~");
    }
    use crate::terminals::{NewTerminal, Registry};

    #[test]
    fn notes_say_what_happened_and_where_to_look() {
        let mut r = Registry::default();
        let id = r
            .create(NewTerminal { name: Some("reviewer".into()), argv: vec!["x".into()], ..Default::default() }, 0)
            .unwrap();
        let t = r.terminals.get_mut(&id).unwrap();
        t.turn = 2;
        t.status = Some(crate::status::Status {
            state: "done".into(),
            kind: None,
            progress: None,
            app: String::new(),
            title: String::new(),
            msg: String::new(),
        });
        assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 reviewer stopped (done). Read: hc read t1</hc>");
        t.status.as_mut().unwrap().state = "working".into();
        assert_eq!(
            note(Cli::Hc, t, "t1", &[]),
            "<hc>t1 reviewer stopped. Read: hc read t1</hc>",
            "a stop it started a new turn after is still a stop"
        );
        t.working_again = Some(1);
        assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 reviewer is working again. Wait: hc wait t1</hc>");
        t.working_again = None;
        t.status.as_mut().unwrap().state = "blocked".into();
        t.status.as_mut().unwrap().kind = Some("permission".into());
        assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 reviewer is blocked (permission). See: hc read t1</hc>");
        t.status.as_mut().unwrap().state = "error".into();
        t.status.as_mut().unwrap().msg = format!("rate limited\n{}", "x".repeat(500));
        assert_eq!(
            note(Cli::Hc, t, "t1", &[]),
            "<hc>t1 reviewer hit an error: rate limited. See: hc read t1</hc>",
            "its first line"
        );
        t.status.as_mut().unwrap().msg.clear();
        assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 reviewer hit an error. See: hc read t1</hc>");
        r.finish(id, Some(3), None, "exited", 1);
        assert_eq!(
            note(Cli::Hc, &r.terminals[&id], "rohan/t1", &[]),
            "<hc>rohan/t1 reviewer exited (exit 3). Read: hc read rohan/t1</hc>"
        );
        let last = last_lines("a\n\n  \nb\x1b[201~\tc\n");
        assert_eq!(last, ["a", "b[201~\tc"], "blanks and control characters dropped");
        assert_eq!(
            note(Cli::Hc, &r.terminals[&id], "t1", &last),
            "<hc>t1 reviewer exited (exit 3). Last lines:\na\nb[201~\tc\nRead: hc read t1</hc>"
        );
    }

    #[test]
    fn a_zenterm_build_names_zen_in_tags_and_notes() {
        let mut r = Registry::default();
        let id = r
            .create(NewTerminal { name: Some("reviewer".into()), argv: vec!["x".into()], ..Default::default() }, 0)
            .unwrap();
        r.finish(id, Some(3), None, "exited", 1);
        assert_eq!(
            Cli::Zen.envelope("t7 lead", Some("t7"), "hi"),
            "<zen from=\"t7 lead\" reply=\"zen pane send --pane t7 --enter\">hi</zen>"
        );
        assert_eq!(Cli::Zen.envelope("rohan/t7", None, "hi"), "<zen from=\"rohan/t7\">hi</zen>");
        assert_eq!(
            Cli::Hc.envelope("t7 lead", Some("t7"), "hi"),
            "<hc from=\"t7 lead\" reach=\"hc send t7 when done or stuck\">hi</hc>",
            "an upstream build keeps hc's words"
        );
        assert_eq!(Cli::Hc.envelope("t7", None, "hi"), "<hc from=\"t7\">hi</hc>");
        assert!(Cli::Zen.answers(false), "every zen tag says how to answer, as the app's did");
        assert!(!Cli::Hc.answers(false) && Cli::Hc.answers(true), "hc says it on a worker's first message");
    }

    fn status(state: &str, kind: Option<&str>) -> Option<crate::status::Status> {
        Some(crate::status::Status {
            state: state.into(),
            kind: kind.map(Into::into),
            progress: None,
            app: String::new(),
            title: String::new(),
            msg: "boom".into(),
        })
    }

    #[test]
    fn a_zenterm_build_words_notes_as_the_app_does_and_names_a_pane_by_its_number() {
        let mut r = Registry::default();
        let labels = [("zen.pane", "2740"), ("zen.name", "zen-1181")].map(|(k, v)| (k.into(), v.into())).into();
        let id = r.create(NewTerminal { labels, argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
        let t = r.terminals.get_mut(&id).unwrap();
        let says = |text: &str| {
            format!("<zen from=\"2740 zen-1181\" reply=\"zen pane send --pane 2740 --enter\">{text}</zen>")
        };
        let cases = [
            ("idle", None, "zen-1181 stopped (idle): read it with zen pane read --pane 2740"),
            ("error", None, "zen-1181 stopped (error): read it with zen pane read --pane 2740"),
            ("working", None, "zen-1181 stopped: read it with zen pane read --pane 2740"),
            (
                "blocked",
                Some("question"),
                "zen-1181 is asking a question: read it with zen pane read --pane 2740 and answer it, \
                 or ask the user when it is a product or scope call",
            ),
            ("blocked", Some("permission"), "zen-1181 is blocked on a permission prompt; that decision is the user's"),
            ("blocked", Some("auth"), "zen-1181 is blocked on a login; that decision is the user's"),
            ("blocked", None, "zen-1181 is blocked; that decision is the user's"),
        ];
        for (state, kind, text) in cases {
            t.status = status(state, kind);
            assert_eq!(note(Cli::Zen, t, "t1", &[]), says(text), "{state} {kind:?}");
        }
        t.status = status("working", None);
        t.working_again = Some(1);
        assert_eq!(note(Cli::Zen, t, "t1", &[]), says("zen-1181 is working again; wait on it with zen wait 2740"));
        t.working_again = None;
        t.status = None;
        assert_eq!(note(Cli::Zen, t, "t1", &[]), says("zen-1181 stopped: read it with zen pane read --pane 2740"));
        assert_eq!(
            note(Cli::Zen, t, "rohan/t1", &[]),
            "<zen from=\"rohan/t1 zen-1181\" reply=\"zen pane send --pane rohan/t1 --enter\">zen-1181 stopped: \
             read it with zen pane read --pane rohan/t1</zen>",
            "the number is this Mac's app's: from another machine, the address"
        );
        t.labels.insert("zen.name".into(), "a\"<b>&".into());
        assert!(note(Cli::Zen, t, "t1", &[]).starts_with(
            "<zen from=\"2740 a&quot;&lt;b&gt;&amp;\" reply=\"zen pane send --pane 2740 --enter\">a&quot;&lt;b&gt;&amp; stopped"
        ));
        for not_a_pane in ["", "abc", "0", "+5", "007", "-1"] {
            t.labels.insert("zen.pane".into(), not_a_pane.into());
            assert!(
                note(Cli::Zen, t, "t1", &[]).contains("reply=\"zen pane send --pane t1 --enter\""),
                "{not_a_pane:?} is no app pane: the address"
            );
        }
        t.labels.clear();
        assert_eq!(
            note(Cli::Zen, t, "t1", &[]),
            "<zen from=\"t1\" reply=\"zen pane send --pane t1 --enter\">pane t1 stopped: read it with zen pane read --pane t1</zen>",
            "no pane: the address, which zen takes once it talks to this server"
        );
        r.finish(id, Some(3), None, "exited", 1);
        let t = &r.terminals[&id];
        let exit = "<zen from=\"t1\" reply=\"zen pane send --pane t1 --enter\">pane t1 exited with code 3";
        assert_eq!(note(Cli::Zen, t, "t1", &[]), format!("{exit}</zen>"));
        assert_eq!(note(Cli::Zen, t, "t1", &["a".into(), "b".into()]), format!("{exit}, last lines:\na\nb</zen>"));
        let mut r = Registry::default();
        let id = r.create(NewTerminal { argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
        r.finish(id, None, Some(9), "exited", 1);
        assert!(note(Cli::Zen, &r.terminals[&id], "t1", &[]).ends_with(">pane t1 exited</zen>"));
    }

    #[test]
    fn a_child_the_user_ended_says_so_in_both_clis() {
        let mut r = Registry::default();
        let id = r
            .create(NewTerminal { name: Some("app".into()), argv: vec!["x".into()], ..Default::default() }, 0)
            .unwrap();
        r.finish(id, Some(0), None, "exited", 1);
        let t = r.terminals.get_mut(&id).unwrap();
        let zen = |t: &Terminal| note(Cli::Zen, t, "t1", &["bye".into()]);
        t.ended_by_user = Some(UserEnd::Quit);
        assert!(zen(t).ends_with(">app exited with code 0 after the user quit it, last lines:\nbye</zen>"));
        assert_eq!(note(Cli::Hc, t, "t1", &[]), "<hc>t1 app exited (exit 0, the user quit it). Read: hc read t1</hc>");
        t.ended_by_user = Some(UserEnd::Close);
        (t.exit_code, t.signal) = (None, Some(1));
        assert!(zen(t).ends_with(">app ended when the user closed its pane, last lines:\nbye</zen>"));
        assert_eq!(
            note(Cli::Hc, t, "t1", &[]),
            "<hc>t1 app exited (killed, the user closed it). Read: hc read t1</hc>"
        );
    }

    /// A child on a fake holder with notes on, and its live parent.
    fn parent_and_child() -> (std::sync::Arc<Core>, std::path::PathBuf, u32) {
        let (core, root) = crate::runtime::tests::test_core();
        let (child, _) = crate::runtime::tests::fake_terminal(&core);
        let mut st = core.lock();
        let parent = st.reg.create(NewTerminal { argv: vec!["sh".into()], ..Default::default() }, now_ms()).unwrap();
        let t = st.reg.terminals.get_mut(&child).unwrap();
        (t.parent, t.notify) = (Some(crate::terminals::address(parent)), true);
        drop(st);
        (core, root, child)
    }

    async fn call(core: &std::sync::Arc<Core>, method: &str, params: serde_json::Value) -> serde_json::Value {
        let call = crate::api::Call { core, conn: None, plain: None };
        crate::api::dispatch(&call, method, params).await.unwrap()
    }

    /// `method` on the child while its program ends with what `exit` gives: the child's record after.
    async fn end(
        core: &std::sync::Arc<Core>,
        child: u32,
        method: &str,
        mut params: serde_json::Value,
        exit: impl std::future::Future<Output = Exit>,
    ) -> Terminal {
        params["terminal"] = crate::terminals::address(child).into();
        let call = crate::api::Call { core, conn: None, plain: None };
        let ending = async {
            let exit = exit.await;
            core.finish(&mut core.lock(), child, exit);
        };
        let (answer, ()) = tokio::join!(crate::api::dispatch(&call, method, params), ending);
        answer.unwrap();
        core.lock().reg.terminals[&child].clone()
    }

    async fn killed() -> Exit {
        Exit { code: None, signal: Some(1) }
    }

    async fn quit_exit() -> Exit {
        Exit { code: Some(0), signal: None }
    }

    #[tokio::test]
    async fn a_person_closing_a_child_tells_its_parent_and_its_parent_closing_it_tells_nothing() {
        let (core, root, child) = parent_and_child();
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        core.subscribe(&mut core.lock(), Default::default(), crate::events::Sink::Waiter(tx));
        let t = end(&core, child, "terminal.kill", json!({"by_user": true}), killed()).await;
        assert_eq!(t.ended_by_user, Some(UserEnd::Close));
        assert!(note(Cli::Zen, &t, "t2", &[]).ends_with("ended when the user closed its pane</zen>"));
        assert!(t.seen < t.news, "news to its parent");
        let finished = std::iter::from_fn(|| events.try_recv().ok()).find(|e| e["type"] == "finished").unwrap();
        assert_eq!(finished["data"]["ended_by_user"], "close", "{finished}");
        assert_eq!(call(&core, "terminal.get", json!({"terminal": t.address})).await["ended_by_user"], "close");
        assert_eq!(core.wait_result(child, true, "exit", None).ended_by_user, Some(UserEnd::Close));
        drop(core);
        crate::runtime::tests::remove_root(&root);

        let (core, root, child) = parent_and_child();
        let parent = core.lock().reg.terminals[&child].parent.clone();
        let t = end(&core, child, "terminal.kill", json!({"caller": parent}), killed()).await;
        assert_eq!((t.ended_by_user, t.seen), (None, t.news), "its parent ended it: no note");
        assert_eq!(
            call(&core, "terminal.get", json!({"terminal": t.address})).await.get("ended_by_user").cloned(),
            None
        );
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }

    #[tokio::test]
    async fn a_quit_counts_for_an_exit_within_ten_seconds_after_it() {
        let (core, root, child) = parent_and_child();
        let quit = json!({"terminal": crate::terminals::address(child)});
        call(&core, "terminal.user_quit", quit.clone()).await;
        assert_eq!(core.lock().ending_by_user[&child].0, UserEnd::Quit);
        let t = end(&core, child, "terminal.get", json!({}), quit_exit()).await;
        assert_eq!(t.ended_by_user, Some(UserEnd::Quit));
        assert!(note(Cli::Zen, &t, "t2", &[]).ends_with("exited with code 0 after the user quit it</zen>"));
        assert_eq!(core.wait_result(child, true, "exit", None).ended_by_user, Some(UserEnd::Quit));
        let again = crate::api::Call { core: &core, conn: None, plain: None };
        let refused = crate::api::dispatch(&again, "terminal.user_quit", quit).await.unwrap_err();
        assert_eq!(refused.kind, "finished", "{refused:?}");
        drop(core);
        crate::runtime::tests::remove_root(&root);

        let (core, root, child) = parent_and_child();
        call(&core, "terminal.user_quit", json!({"terminal": crate::terminals::address(child)})).await;
        core.lock().ending_by_user.get_mut(&child).unwrap().1 -= crate::terminals::QUIT_WINDOW_MS + 1;
        let t = end(&core, child, "terminal.get", json!({}), quit_exit()).await;
        assert_eq!(t.ended_by_user, None, "the quit was more than ten seconds before");
        assert!(note(Cli::Zen, &t, "t2", &[]).ends_with("exited with code 0</zen>"));
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }

    #[tokio::test]
    async fn a_close_wins_over_a_quit_and_a_restart_forgets_a_quit() {
        let (core, root, child) = parent_and_child();
        let address = json!({"terminal": crate::terminals::address(child)});
        let quit_while_closing = async {
            call(&core, "terminal.user_quit", address.clone()).await;
            Exit { code: Some(0), signal: None }
        };
        let close = json!({"by_user": true});
        let t = end(&core, child, "terminal.kill", close, quit_while_closing).await;
        assert_eq!(t.ended_by_user, Some(UserEnd::Close));
        drop(core);
        crate::runtime::tests::remove_root(&root);

        let (core, root, child) = parent_and_child();
        core.lock().reg.terminals.get_mut(&child).unwrap().keep = true;
        call(&core, "terminal.user_quit", address).await;
        core.record_finish(&mut core.lock(), child, Exit { code: None, signal: None }, "holder_lost");
        assert!(core.lock().reg.terminals[&child].is_live(), "kept: waiting for a new shell");
        let t = end(&core, child, "terminal.get", json!({}), quit_exit()).await;
        assert_eq!(t.ended_by_user, None, "the quit was for the run before");
        drop(core);
        crate::runtime::tests::remove_root(&root);
    }

    #[test]
    fn this_builds_tags_name_the_agent_cli_it_was_built_for() {
        let tag = crate::brand::AGENT_CLI;
        assert_eq!(Cli::of_build().envelope("t7", None, "hi"), format!("<{tag} from=\"t7\">hi</{tag}>"));
    }

    #[test]
    fn a_kept_parent_without_a_program_takes_no_note_until_it_has_one() {
        let mut r = Registry::default();
        let id = r.create(NewTerminal { argv: vec!["x".into()], keep: true, ..Default::default() }, 0).unwrap();
        let t = r.terminals.get_mut(&id).unwrap();
        t.reported = true;
        t.pid = Some(42);
        assert!(can_take_note(t));
        for reason in ["signaled", "spawn_pending"] {
            t.pid = None;
            t.reason = Some(reason.into());
            assert!(!can_take_note(t), "{reason}: typing would fail, and the delivery loop would retry at once");
        }
        t.pid = Some(43);
        t.reason = None;
        t.reported = false; // a fresh shell, as recovery leaves it
        assert!(!can_take_note(t));
        t.reported = true;
        assert!(can_take_note(t), "its new program reported");
    }
}
