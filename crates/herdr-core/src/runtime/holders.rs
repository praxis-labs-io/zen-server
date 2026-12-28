//! What a starting core takes over. A holder is given up only once its socket shows nobody is there.

use super::{Core, State, proto};
use crate::platform::{self, Stream};
use crate::terminals::Terminal;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const TRIES: u32 = 3;
const RETRY_GAP: Duration = Duration::from_millis(50);

/// The last of up to `TRIES` answers. "Not there" is final at once, and so is a timeout, which Windows gives only
/// after retrying a busy pipe itself. A refusal is not: a macOS holder with a full queue may catch up.
fn retried<T>(mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 1..TRIES {
        match attempt() {
            Err(e) if !matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::TimedOut) => {
                std::thread::sleep(RETRY_GAP)
            }
            answer => return answer,
        }
    }
    attempt()
}

/// Whether the holder answered a stop, which it does once it has killed its programs.
pub(super) fn said_goodbye(stream: &mut Stream) -> bool {
    std::iter::from_fn(|| proto::read(stream).ok().flatten()).any(|(kind, ..)| kind == proto::BYE)
}

pub(super) fn file_name(socket: &Path) -> String {
    socket.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

impl State {
    /// Live terminals whose program ran under a holder. A kept one already waiting for its shell is not
    /// among them, so it retains why it stopped. One whose replacement a holder still claims (holder set,
    /// no pid yet) is.
    fn held(&self) -> impl Iterator<Item = &Terminal> {
        self.reg.terminals.values().filter(|t| t.is_live() && !(t.program_lost() && t.holder.is_none()))
    }

    /// Whether a holder out of reach may still run `t`. One from an older core's registry has no socket on
    /// record: any socket out of reach may be its.
    fn may_run(&self, t: &Terminal, unreachable: &HashSet<String>, unlisted: bool) -> bool {
        let Some(instance) = t.holder.as_ref().or(self.reg.holder.as_ref()) else { return false };
        match self.reg.holder_sockets.get(instance) {
            Some(socket) => unreachable.contains(socket),
            None => unlisted || !unreachable.is_empty(),
        }
    }

    /// The holder at `socket` ended its programs, or is gone: what it ran is no longer in doubt.
    pub(super) fn settled(&mut self, socket: &Path) {
        let (sockets, name) = (&self.reg.holder_sockets, file_name(socket));
        for t in self.reg.terminals.values_mut() {
            if t.holder.as_ref().and_then(|instance| sockets.get(instance)) == Some(&name) {
                t.unreachable = false;
            }
        }
    }

    /// Cleanup tokens of terminals lost with their holder, even if a crash cut an earlier cleanup short:
    /// sweeping again is harmless.
    fn leftovers(&self) -> Vec<String> {
        let lost =
            |t: &&Terminal| !t.unreachable && matches!(t.reason.as_deref(), Some("holder_lost" | "stopped_by_restart"));
        self.reg.terminals.values().filter(lost).filter_map(|t| t.scope.clone()).collect()
    }
}

impl Core {
    /// Holder sockets are `<session>.holder.<id>.sock`, next to `<session>.holder.sock`
    /// (older holders: a 32-hex id).
    pub(super) fn holder_prefix(&self) -> String {
        let base = self.paths.holder_socket.display().to_string();
        format!("{}.", base.strip_suffix(".sock").unwrap_or(&base))
    }

    fn list_holders(&self) -> io::Result<Vec<PathBuf>> {
        let prefix = self.holder_prefix();
        let entries = match std::fs::read_dir(self.paths.holder_socket.parent().expect("socket has a dir")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut sockets = entries.map(|e| Ok(e?.path())).collect::<io::Result<Vec<PathBuf>>>()?;
        sockets.retain(|p| {
            let p = p.display().to_string();
            p == self.paths.holder_socket.display().to_string() || (p.starts_with(&prefix) && p.ends_with(".sock"))
        });
        sockets.sort();
        Ok(sockets)
    }

    /// At startup: adopt from every holder still running. Live records no holder
    /// runs any more ended with it (a reboot, a killed holder).
    pub(super) fn attach_all(self: &Arc<Self>) {
        self.attach_from(|| self.list_holders(), platform::connect);
    }

    pub(super) fn attach_from(
        self: &Arc<Self>,
        list: impl FnMut() -> io::Result<Vec<PathBuf>>,
        mut connect: impl FnMut(&Path) -> io::Result<Stream>,
    ) {
        let listed = retried(list);
        let unlisted = listed.is_err();
        let sockets = listed.unwrap_or_else(|e| {
            crate::log::line(format_args!("core: cannot list holder sockets, trying the ones on record: {e}"));
            let beside = |name: &String| self.paths.holder_socket.with_file_name(name);
            self.lock().reg.holder_sockets.values().map(beside).collect()
        });
        let mut adopted = HashSet::new();
        let mut unreachable = HashSet::new();
        for socket in sockets {
            let taken = retried(|| {
                let stream = connect(&socket)?;
                self.take_over(stream, false, &socket, None).map_err(|e| io::Error::other(format!("no handshake: {e}")))
            });
            match taken {
                Ok(ids) => adopted.extend(ids),
                Err(e) if platform::nobody_listens(&socket, &e) => platform::remove_endpoint(&socket),
                Err(e) => {
                    crate::log::line(format_args!("core: cannot reach a holder at {}: {e}", socket.display()));
                    self.lock().disconnected.insert(file_name(&socket), socket.clone());
                    unreachable.insert(file_name(&socket));
                }
            }
        }
        let mut st = self.lock();
        let (undecided, lost): (Vec<_>, Vec<_>) =
            st.held().filter(|t| !adopted.contains(&t.id())).partition(|t| st.may_run(t, &unreachable, unlisted));
        let ids = |terminals: Vec<&Terminal>| terminals.into_iter().map(Terminal::id).collect::<Vec<u32>>();
        let (undecided, lost) = (ids(undecided), ids(lost));
        for id in undecided {
            let t = st.reg.terminals.get_mut(&id).expect("undecided");
            t.unreachable = true;
            crate::log::line(format_args!("core: {} may still run under a holder out of reach: left live", t.address));
        }
        for id in lost {
            self.record_finish(&mut st, id, proto::Exit { code: None, signal: None }, "stopped_by_restart");
        }
        for parent in std::mem::take(&mut st.reg.orphaning) {
            let _ = self.jobs.send(crate::notes::Job::Orphaned(parent));
        }
        self.sweep_in_background(st.leftovers());
        crate::exec::sweep_leftovers(&self.paths.state);
        crate::put::sweep(&self.paths.state);
        self.prune(&mut st);
        let live: HashSet<String> = st.held().filter_map(|t| t.holder.clone()).collect();
        let linked: HashSet<String> = st.holders.iter().map(|l| l.instance.clone()).collect();
        st.reg.holder_sockets.retain(|instance, _| live.contains(instance) || linked.contains(instance));
        self.save(&st);
    }
}
