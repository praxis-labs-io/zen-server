// Modified by Praxis Labs.
//! Parents and children: news about a child is typed into its parent agent
//! as a marked note, only when the parent can take it and hasn't seen it.

use crate::brand::Cli;
use crate::input::Step;
use crate::rpc::RpcError;
use crate::runtime::{Core, State, now_ms};
use crate::status::Status;
use crate::terminals::{Terminal, UserEnd, parse_id};
use std::collections::BTreeMap;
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
    /// Apply `id`'s held block, if it is still the one `seq` names, once it lasts `status::block_settle()`.
    Settle(u32, u64),
    /// Make `id`'s rest after a block news, if it is still the one `seq` names, once it lasts `status::block_settle()`.
    Rested(u32, u64),
}

/// What a typed note told a parent about its child `id`; `news`: its state news up to there, if it told any;
/// `task`: what became of its kept first task.
struct Told {
    id: u32,
    task: bool,
    news: Option<u64>,
    working_again: Option<u64>,
}

pub(crate) struct QueuedReport {
    core: Arc<Core>,
    child: u32,
    turn: u64,
    delivered: bool,
}

impl QueuedReport {
    pub(crate) fn delivered(mut self) {
        self.delivered = true;
    }
}

impl Drop for QueuedReport {
    fn drop(&mut self) {
        let mut st = self.core.lock();
        let key = (self.child, self.turn);
        let pending = st.queued_reports.get_mut(&key).expect("registered report");
        *pending -= 1;
        let last = *pending == 0;
        if last {
            st.queued_reports.remove(&key);
        }
        let Some(child) = st.reg.terminals.get_mut(&self.child).filter(|t| t.is_live()) else { return };
        if self.delivered && child.report_turn == self.turn {
            child.queued_report_delivered = true;
            self.core.save(&st);
        } else if child.deferred_stop && child.report_turn == self.turn + 1 {
            if self.delivered {
                child.seen = child.news;
                child.deferred_stop = false;
                self.core.save(&st);
            } else if last {
                self.core.wake_parent(child);
            }
        }
    }
}

fn parent_id(t: &Terminal) -> Option<u32> {
    t.parent.as_deref().and_then(parse_id)
}

fn says(t: &Terminal, word: &str) -> bool {
    t.is_live() && crate::status::current_word(t) == Some(word)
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

/// Working after a block, straight from it or after a rest its parent hasn't heard of.
fn back_at_work(t: &Terminal) -> bool {
    t.working_again.is_some() || t.left_block.is_some() && working(t)
}

/// The last lines on a screen, for an exit note or an unsent first task: blanks dropped,
/// long lines cut, no control characters (the note is typed in).
pub(crate) fn last_lines(text: &str) -> Vec<String> {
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

/// A parent can take a note: a live agent whose root says what it does now (one
/// that cleared it may have left a shell), not on a dialog (typing could answer
/// it), with a program to type into. A working agent takes typed text as a
/// message, like any steer.
fn can_take_note(t: &Terminal) -> bool {
    let dialog = crate::status::guarding(t).is_some_and(|s| s.state == "blocked");
    t.is_live() && t.status.is_some() && !dialog && t.check_program().is_ok()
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

/// What became of a first task the child was not ready for in time.
fn task_note(cli: Cli, t: &Terminal, address: &str) -> String {
    let first = t.first_message.as_ref();
    let why = first.filter(|f| !f.sent).map(|f| f.reason.as_deref().unwrap_or("it was dropped"));
    let read = cli.read(address);
    match cli {
        Cli::Hc => {
            let name = t.name.as_ref().or(t.template.as_ref()).map(|n| format!(" {n}")).unwrap_or_default();
            match why {
                None => format!("<hc>{address}{name} was ready and got its first task. Wait: hc wait {address}</hc>"),
                Some(why) => format!("<hc>{address}{name} did not get its first task: {why}. Read: {read}</hc>"),
            }
        }
        Cli::Zen => zen_envelope(t, address, |who| match why {
            None => format!("{who} was ready and got its first task; wait on it with zen wait {address}"),
            Some(why) => format!("{who} did not get its first task: {}; read it with {read}", escaped(why)),
        }),
    }
}

/// Whether it ended without the first task its parent gave it.
fn never_got_task(t: &Terminal) -> bool {
    !t.is_live() && t.first_message.as_ref().is_some_and(|f| !f.sent)
}

fn hc_note(t: &Terminal, address: &str, last: &[String]) -> String {
    let status = crate::status::current(t);
    let read = Cli::Hc.read(address);
    let after_block = || {
        let after = t.left_block.as_ref().map(|b| {
            let kind = b.kind.as_deref().map(|k| format!(" ({k})")).unwrap_or_default();
            format!(" after {}{kind}", blocked_for(b))
        });
        after.unwrap_or_default()
    };
    let (what, look, how) = if blocked(t) {
        let kind = status.and_then(|s| s.kind.as_deref()).unwrap_or("waiting");
        (format!("is blocked ({kind})"), "See", read)
    } else if stuck(t) {
        match status.and_then(message) {
            Some(msg) => (format!("hit an error: {msg}"), "See", read),
            None => ("hit an error".into(), "See", read),
        }
    } else if back_at_work(t) {
        (format!("is working again{}", after_block()), "Wait", format!("hc wait {address}"))
    } else if t.is_live() {
        (format!("stopped{}{}", stopped_word(t), after_block()), "Read", read)
    } else {
        let how = match (t.exit_code, t.signal) {
            (Some(code), _) => format!("exit {code}"),
            (_, Some(sig)) => format!("signal {sig}"),
            _ => t.reason.clone().unwrap_or_else(|| "ended".into()),
        };
        let how = match t.ended_by_user {
            Some(UserEnd::Close) => "killed, the user closed it".into(),
            Some(UserEnd::Quit) => format!("{how}, the user quit it"),
            Some(UserEnd::Keys) => format!("{how}, after the user pressed keys"),
            None => how,
        };
        let untold = if never_got_task(t) { " before it got its first task" } else { "" };
        (format!("exited ({how}){untold}"), "Read", read)
    };
    let name = t.name.as_ref().or(t.template.as_ref()).map(|n| format!(" {n}")).unwrap_or_default();
    let gap = match last.is_empty() {
        true => ". ".to_string(),
        false => format!(". Last lines:\n{}\n", last.join("\n")),
    };
    format!("<hc>{address}{name} {what}{gap}{look}: {how}</hc>")
}

fn blocked_for(b: &crate::status::LeftBlock) -> String {
    match b.ms.map(|ms| ms / 1000) {
        None => "it was blocked".into(),
        Some(s @ 0..60) => format!("{s}s blocked"),
        Some(s @ 60..3600) => format!("{}m blocked", s / 60),
        Some(s) => format!("{}h {}m blocked", s / 3600, s % 3600 / 60),
    }
}

/// The first line of what a program said with its status, short and safe to type.
fn message(status: &Status) -> Option<String> {
    const WIDTH: usize = 200;
    let line = status.msg.lines().next()?.trim().trim_end_matches('.');
    let mut said: String = line.chars().filter(|c| !c.is_control()).take(WIDTH).collect();
    if line.chars().count() > WIDTH {
        said.push('…');
    }
    (!said.is_empty()).then_some(said)
}

/// ` (idle)`: the word it stopped with, unless it is already at work again.
fn stopped_word(t: &Terminal) -> String {
    t.status.as_ref().filter(|_| !working(t)).map(|s| format!(" ({})", s.state)).unwrap_or_default()
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A note about `t` in zen's envelope; `text` writes it from what `t` is called.
fn zen_envelope(t: &Terminal, address: &str, text: impl FnOnce(&str) -> String) -> String {
    let name = t.labels.get("zen.name").or(t.name.as_ref()).or(t.template.as_ref()).map(|n| escaped(n));
    let text = text(&name.clone().unwrap_or_else(|| format!("pane {address}")));
    let from = name.map_or_else(|| address.to_owned(), |n| format!("{address} {n}"));
    Cli::Zen.envelope(&from, Some(address), &text)
}

fn zen_note(t: &Terminal, address: &str, last: &[String]) -> String {
    zen_envelope(t, address, |who| zen_text(t, address, last, who))
}

fn zen_text(t: &Terminal, address: &str, last: &[String], who: &str) -> String {
    let read = format!("read it with zen pane read --pane {address}");
    let after_block = || {
        let after = t.left_block.as_ref().map(|b| {
            let on = match b.kind.as_deref() {
                Some("permission") => " on a permission prompt",
                Some("auth") => " on a login",
                Some("question") => " on a question",
                _ => "",
            };
            format!(" after {}{on}", blocked_for(b))
        });
        after.unwrap_or_default()
    };
    if blocked(t) {
        match crate::status::current(t).and_then(|s| s.kind.as_deref()) {
            Some("question") => {
                format!(
                    "{who} is asking a question: {read} and answer it, or ask the user when it is a product or scope call"
                )
            }
            Some("permission") => format!("{who} is blocked on a permission prompt; that decision is the user's"),
            Some("auth") => format!("{who} is blocked on a login; that decision is the user's"),
            _ => format!("{who} is blocked; that decision is the user's"),
        }
    } else if back_at_work(t) {
        format!("{who} is working again{}; wait on it with zen wait {address}", after_block())
    } else if t.is_live() {
        let said = t.status.as_ref().filter(|_| !working(t)).and_then(message);
        let said = said.map(|m| format!(" and says \"{}\"", escaped(&m))).unwrap_or_default();
        format!("{who} stopped{}{}{said}: {read}", stopped_word(t), after_block())
    } else {
        let code = t.exit_code.map(|c| format!(" with code {c}")).unwrap_or_default();
        let untold = if never_got_task(t) { " before it got its first task" } else { "" };
        let lines = match last.is_empty() {
            true => String::new(),
            false => format!(", last lines:\n{}", last.join("\n")),
        };
        match t.ended_by_user {
            Some(UserEnd::Close) => format!("{who} ended when the user closed its pane{untold}{lines}"),
            Some(UserEnd::Quit) => format!("{who} exited{code} after the user quit it{untold}{lines}"),
            Some(UserEnd::Keys) => format!("{who} exited{code} after the user pressed keys in it{untold}{lines}"),
            None => format!("{who} exited{code}{untold}{lines}"),
        }
    }
}

impl Core {
    /// The notes about child `id`, called `address` by its parent; `news`: one about its state too.
    fn notes_for(&self, st: &State, id: u32, address: &str, news: bool) -> Vec<String> {
        let t = &st.reg.terminals[&id];
        let task = t.task_news.then(|| task_note(Cli::of_build(), t, address));
        if !news {
            return task.into_iter().collect();
        }
        // Any end the parent hasn't seen is news, a success too: a background
        // build that worked is what it waits to hear. A plain program's shows its last lines.
        let last = match !t.is_live() && !t.reported {
            true => last_lines(&self.screen_text(st, id).unwrap_or_default()),
            false => Vec::new(),
        };
        task.into_iter().chain([note(Cli::of_build(), t, address, &last)]).collect()
    }

    /// Something notable happened to `id` (a turn ended, it got stuck, it exited).
    pub fn news(&self, st: &mut State, id: u32) {
        let Some(t) = st.reg.terminals.get_mut(&id) else { return };
        t.news += 1;
        t.heard_resume();
        t.resting = None;
        t.deferred_stop = false;
        let told = std::mem::take(&mut t.told_parent);
        if blocked(t) {
            t.queued_since_block = false;
        } else {
            let held = st.queued_reports.contains_key(&(id, t.report_turn));
            let delivered = t.end_report_turn();
            if t.is_live() && !stuck(t) {
                if told || delivered {
                    t.seen = t.news;
                } else {
                    t.deferred_stop = held;
                }
            }
        }
        self.wake_parent(t);
    }

    /// `id` left a block to work: a note of its own, unless its parent looked
    /// at it since the block (read, answered, waited).
    pub fn resumed(&self, st: &mut State, id: u32, left: Option<crate::status::LeftBlock>) {
        let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.seen < t.news) else { return };
        t.working_again = Some(t.news);
        t.left_block = left;
        self.wake_parent(t);
    }

    /// `id` left a block and came to rest: news once the rest has lasted, since it may work again at once.
    pub fn rested(&self, st: &mut State, id: u32, left: Option<crate::status::LeftBlock>) {
        let Some(t) = st.reg.terminals.get_mut(&id) else { return };
        let seq = crate::status::next_hold();
        t.resting = Some(crate::status::Resting { seq, left, awaits_root: false });
        drop(self.jobs.send(Job::Rested(id, seq)));
    }

    /// `id`'s child record left a block before its root reported: the root's next word says whether it works or rests.
    pub fn unblocked(&self, st: &mut State, id: u32, left: Option<crate::status::LeftBlock>) {
        let Some(t) = st.reg.terminals.get_mut(&id) else { return };
        t.resting = Some(crate::status::Resting { seq: 0, left, awaits_root: true });
    }

    /// `id` works again before its rest was news: as if it had left the block for work.
    /// One whose root had yet to speak rests from its first other word.
    pub fn back_from_rest(&self, st: &mut State, id: u32) {
        let Some(t) = st.reg.terminals.get_mut(&id) else { return };
        if working(t) {
            if let Some(rest) = t.resting.take() {
                self.resumed(st, id, rest.left);
            }
        } else if t.status.is_some()
            && let Some(rest) = t.resting.take_if(|r| r.awaits_root)
        {
            self.rested(st, id, rest.left);
        }
    }

    /// A child waiting for its first task tells its parent about that instead. A report
    /// queued before the block doesn't stand in for the rest.
    async fn settle_rest(self: Arc<Self>, id: u32, seq: u64) {
        tokio::time::sleep(crate::status::block_settle()).await;
        let mut st = self.lock();
        let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.is_live()) else { return };
        if t.held.is_some() && t.resting.as_ref().is_some_and(|r| r.seq == seq) {
            drop(self.jobs.send(Job::Rested(id, seq)));
            return;
        }
        let Some(rest) = t.resting.take_if(|r| r.seq == seq) else { return };
        if t.awaits_first_task() {
            self.wake_parent(t);
        } else {
            if !t.queued_since_block {
                t.end_report_turn();
            }
            self.news(&mut st, id);
            st.reg.terminals.get_mut(&id).expect("live").left_block = rest.left;
            self.changed.notify_waiters();
        }
        self.save(&st);
    }

    pub(crate) fn wake_parent_of(&self, id: u32) {
        if let Some(t) = self.lock().reg.terminals.get(&id) {
            self.wake_parent(t);
        }
    }

    pub(crate) fn wake_parent(&self, t: &Terminal) {
        match (parent_id(t), &t.parent) {
            (Some(p), _) if t.notify => drop(self.jobs.send(Job::Notes(p))),
            (None, Some(afar)) if t.notify => drop(self.jobs.send(Job::NotesAfar(afar.clone()))),
            _ => {}
        }
    }

    /// Notes the core before this one held: for a rest, a queued report, or a parent that cleared its status.
    pub(crate) fn recover_deferred_notes(&self) {
        let mut st = self.lock();
        let cleared = |t: &Terminal| t.is_live() && t.reported && t.status.is_none();
        let cleared: Vec<u32> = st.reg.terminals.values().filter(|t| cleared(t)).map(Terminal::id).collect();
        for t in st.reg.terminals.values_mut() {
            let held = t.deferred_stop || t.left_block.is_some() || parent_id(t).is_some_and(|p| cleared.contains(&p));
            if t.task_news || held && t.news > t.seen.max(t.noted) {
                self.wake_parent(t);
            }
            if let Some(rest) = t.resting.as_mut().filter(|r| !r.awaits_root) {
                rest.seq = crate::status::next_hold();
                drop(self.jobs.send(Job::Rested(parse_id(&t.address).expect("own address"), rest.seq)));
            }
        }
    }

    /// `caller` sent text that reached `to` (`t3`, or `laptop/t3` on another
    /// machine): if `to` is its parent, the end of this turn is no news.
    pub fn sent_to(&self, caller: Option<&str>, to: &str) {
        let mut st = self.lock();
        if let Some(child) = self.reporting_child(&st, caller, to) {
            st.reg.terminals.get_mut(&child).expect("found").told_parent = true;
        }
    }

    pub(crate) fn queue_report(self: &Arc<Self>, caller: Option<&str>, to: &str) -> Option<QueuedReport> {
        let mut st = self.lock();
        let child = self.reporting_child(&st, caller, to)?;
        let t = st.reg.terminals.get_mut(&child).expect("listed");
        t.queued_since_block = true;
        let turn = t.report_turn;
        *st.queued_reports.entry((child, turn)).or_default() += 1;
        Some(QueuedReport { core: self.clone(), child, turn, delivered: false })
    }

    fn reporting_child(&self, st: &State, caller: Option<&str>, to: &str) -> Option<u32> {
        let peer = crate::remote::peer_address(self, st, to);
        let id = caller.and_then(parse_id)?;
        let child = st.reg.terminals.get(&id)?;
        (child.parent.as_deref() == Some(peer.as_deref().unwrap_or(to))).then_some(id)
    }

    /// The caller looked at `id`; if it is the parent, that news is seen, a rest that isn't news yet too.
    pub fn saw(&self, caller: Option<&str>, id: u32) {
        let mut st = self.lock();
        if let Some(t) = st.reg.terminals.get_mut(&id)
            && caller.is_some()
            && t.parent.as_deref() == caller
            && t.resting.take().is_some()
        {
            self.save(&st);
        }
        drop(st);
        self.typed_into(caller, id);
    }

    /// The caller typed into `id`; if it is the parent, the news before that is seen.
    pub fn typed_into(&self, caller: Option<&str>, id: u32) {
        let mut st = self.lock();
        if let Some(t) = st.reg.terminals.get_mut(&id)
            && caller.is_some()
            && t.parent.as_deref() == caller
            && t.seen < t.news
        {
            t.seen = t.news;
            t.seen_ms = Some(now_ms());
            t.heard_resume();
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
        Self::tagged_in(&self.lock(), from, from_name, to, text, reach)
    }

    pub(crate) fn tagged_in(
        st: &State,
        from: Option<&str>,
        from_name: Option<&str>,
        to: u32,
        text: &str,
        reach: bool,
    ) -> String {
        let sender = from.and_then(parse_id).filter(|f| *f != to).and_then(|f| st.reg.terminals.get(&f));
        let to_agent = st.reg.terminals.get(&to).is_some_and(|t| t.reported || t.held.is_some());
        // A child on another machine calling back (`rohan/t7`), not a shell there (`rohan/ppid:12`).
        if let Some(afar) = from.filter(|f| f.rsplit_once('/').is_some_and(|(_, local)| parse_id(local).is_some()))
            && to_agent
        {
            let answerable = crate::remote::answerable(st, afar);
            let afar = crate::remote::as_listed(st, afar);
            let named = match from_name.filter(|n| crate::addr::check_name(n).is_ok()) {
                Some(name) => format!("{afar} {name}"),
                None => afar.clone(),
            };
            let reply = (answerable && Cli::of_build().answers(reach)).then_some(afar.as_str());
            return Cli::of_build().envelope(&named, reply, text);
        }
        match sender.filter(|s| s.reported && to_agent) {
            Some(s) => {
                Cli::of_build().envelope(&who(s), Cli::of_build().answers(reach).then_some(s.address.as_str()), text)
            }
            None => text.to_string(),
        }
    }

    /// Children of the parent at `address` it should hear about now, and whether each has news of its state: else only
    /// its kept first task was sent or dropped.
    fn unseen(&self, st: &State, address: &str) -> Vec<(u32, bool)> {
        st.reg
            .terminals
            .values()
            .filter(|t| t.parent.as_deref() == Some(address) && t.notify)
            .map(|t| (t, self.has_news(st, t, address)))
            .filter(|(t, news)| *news || t.task_news)
            .map(|(t, news)| (t.id(), news))
            .collect()
    }

    /// Whether `t` has news its parent hasn't seen or been told, or is back at work unheard, and its parent isn't
    /// already waiting for it.
    fn has_news(&self, st: &State, t: &Terminal, parent: &str) -> bool {
        let reporting =
            || t.report_turn.checked_sub(1).is_some_and(|turn| st.queued_reports.contains_key(&(t.id(), turn)));
        !t.interrupted
            && t.resting.is_none()
            && st.ended_by_parent.get(&t.id()).is_none_or(|at| !crate::terminals::still_closing(at.elapsed()))
            && (t.news > t.seen.max(t.noted) || t.working_again.is_some())
            && !(t.deferred_stop && reporting())
            && !st.waiting.contains_key(&(parent.to_string(), t.id()))
    }

    /// Runs jobs for as long as the core runs.
    async fn settle_block(self: Arc<Self>, id: u32, seq: u64) {
        tokio::time::sleep(crate::status::block_settle()).await;
        let mut st = self.lock();
        let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.is_live()) else { return };
        let Some(held) = t.held.take_if(|h| h.seq == seq) else { return };
        let change = crate::status::apply_held(t, held);
        self.status_changed(&mut st, id, change);
        self.save(&st);
    }

    pub async fn run_jobs(self: Arc<Self>, mut jobs: tokio::sync::mpsc::UnboundedReceiver<Job>) {
        while let Some(job) = jobs.recv().await {
            match job {
                Job::Notes(parent) => {
                    let start = self.lock().note_tasks.insert(parent);
                    if start {
                        tokio::spawn(self.clone().deliver_notes(parent));
                    } else {
                        self.changed.notify_waiters();
                    }
                }
                Job::Settle(id, seq) => {
                    tokio::spawn(self.clone().settle_block(id, seq));
                }
                Job::Rested(id, seq) => {
                    tokio::spawn(self.clone().settle_rest(id, seq));
                }
                Job::NotesAfar(parent) => {
                    let mut st = self.lock();
                    let Some(called) = crate::remote::called_there(&st, &parent) else { continue };
                    let kids = self.unseen(&st, &parent);
                    if kids.is_empty() {
                        continue;
                    }
                    let mut notes: BTreeMap<Option<u64>, Vec<String>> = BTreeMap::new();
                    for (id, news) in &kids {
                        let program = st.reg.terminals[id].origin.as_ref().map(|origin| origin.program);
                        let address = format!("{called}/{}", crate::terminals::address(*id));
                        notes.entry(program).or_default().extend(self.notes_for(&st, *id, &address, *news));
                    }
                    for (id, news) in &kids {
                        let t = st.reg.terminals.get_mut(id).expect("listed");
                        t.task_news = false;
                        if *news {
                            t.noted = t.noted.max(t.news);
                            t.heard_resume();
                        }
                    }
                    self.save(&st);
                    for (program, notes) in notes {
                        crate::remote::tell_peer(&self, &mut st, &parent, program, &notes);
                    }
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
    pub(crate) fn notes_on(&self) -> bool {
        crate::config::load(&self.paths.config).map(|c| c.notes.unwrap_or(true)).unwrap_or(true)
    }

    fn ready_for_note(&self, st: &State, t: &Terminal) -> bool {
        let waits = |grant| t.check_grant(&self.paths.state, now_ms(), grant).is_err_and(|e| e.kind == "unavailable");
        let all_wait = || {
            st.afar_notes.get(&t.id()).is_some_and(|notes| notes.iter().all(|(grant, _)| waits(grant)))
                && self.unseen(st, &t.address).is_empty()
        };
        can_take_note(t) && !all_wait()
    }

    async fn deliver_notes(self: Arc<Self>, parent: u32) {
        let enabled = self.notes_on();
        loop {
            let ready =
                |st: &State| st.reg.terminals.get(&parent).is_none_or(|t| !t.is_live() || self.ready_for_note(st, t));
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
        let (program, afar) = {
            let mut st = self.lock();
            let (mut afar, mut waiting) = (Vec::new(), Vec::new());
            let notes = st.afar_notes.remove(&parent).unwrap_or_default();
            for note in notes {
                let Some(t) = st.reg.terminals.get(&parent) else { break };
                match t.check_grant(&self.paths.state, now_ms(), &note.0) {
                    Ok(()) => afar.push(note),
                    Err(e) if e.kind == "unavailable" => waiting.push(note),
                    Err(_) => {}
                }
            }
            if !waiting.is_empty() {
                st.afar_notes.insert(parent, waiting);
            }
            (st.reg.program(parent), afar)
        };
        let grants: Vec<_> = afar.iter().map(|(grant, _)| grant).collect();
        let typed = self
            .type_in(parent, program, &grants, quiet, true, |st, t| {
                if !can_take_note(t) {
                    return Err(RpcError::new("busy", "the parent got busy", ""));
                }
                let kids = self.unseen(st, &crate::terminals::address(parent));
                if kids.is_empty() && afar.is_empty() {
                    return Ok((Vec::new(), Vec::new()));
                }
                let mut text: Vec<String> = kids
                    .iter()
                    .flat_map(|(id, news)| self.notes_for(st, *id, &st.reg.terminals[id].address, *news))
                    .collect();
                text.extend(afar.iter().map(|(_, note)| note.clone()));
                let bracketed = st.screens.get(&parent).is_some_and(|s| s.dec_mode(2004));
                let told = kids
                    .iter()
                    .map(|(id, news)| {
                        let t = &st.reg.terminals[id];
                        Told {
                            id: *id,
                            task: t.task_news,
                            news: news.then_some(t.news),
                            working_again: t.working_again,
                        }
                    })
                    .collect();
                let steps = vec![
                    Step::Write(note_paste(&text.join("\n"), bracketed)),
                    Step::Pause(crate::input::PASTE_GAP),
                    Step::Write(b"\r".to_vec()),
                ];
                Ok((told, steps))
            })
            .await;
        let told: Vec<Told> = match typed {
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
        for Told { id, task, news, working_again } in &told {
            let Some(t) = st.reg.terminals.get_mut(id) else { continue };
            t.task_news &= !task;
            if let Some(news) = news {
                t.noted = t.noted.max(*news);
                if t.news == *news && t.working_again == *working_again {
                    t.heard_resume();
                }
            }
        }
        self.save(&st);
        Ok(!told.is_empty() || had_afar)
    }
}

impl Terminal {
    pub(crate) fn heard_resume(&mut self) {
        self.working_again = None;
        self.left_block = None;
    }

    pub(crate) fn end_report_turn(&mut self) -> bool {
        self.report_turn += 1;
        std::mem::take(&mut self.queued_report_delivered)
    }
}

/// A note pasted as one message: bracketed as Ghostty pastes it, or raw, so a
/// program without bracketed paste reads its newlines as line breaks, not Enter.
fn note_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed { ghostty_vt::paste(text, true) } else { text.as_bytes().to_vec() }
}

#[cfg(test)]
mod tests;
