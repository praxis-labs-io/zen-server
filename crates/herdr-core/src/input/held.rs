//! A send held for a person: answered at once as queued, typed once they release it.

use super::*;
use std::sync::Arc;

/// How long a held send waits out its agent being blocked before it is dropped.
fn blocked_hold() -> Duration {
    env_ms("HC_BLOCKED_HOLD_MS", 600_000)
}

/// How long the agent takes to put back a draft a held send set aside.
pub(super) fn restore_pause() -> Duration {
    env_ms("HC_RESTORE_MS", 2000)
}

const RECHECK: Duration = Duration::from_millis(100);

/// How a held send goes in once released.
#[derive(Clone, Copy)]
pub struct Hold<'a> {
    /// Pressed to set the person's draft aside once the draft wait has passed.
    /// Without it, the send waits until the person sends or clears their draft.
    pub set_aside: Option<&'a str>,
    /// Waits out any block (a child's report to its parent); other sends are
    /// dropped once the agent has been blocked for `HC_BLOCKED_HOLD_MS`.
    pub waits_out_block: bool,
}

/// A held send's place in its terminal's line, taken before its caller is
/// answered; it goes in after the places ahead of it are typed or dropped.
pub struct Place {
    core: Arc<Core>,
    id: u32,
    agent_gen: u64,
    ahead: Option<tokio::sync::watch::Receiver<()>>,
    mine: Option<tokio::sync::watch::Sender<()>>,
}

impl Place {
    pub(super) async fn turn(&mut self) {
        if let Some(ahead) = &mut self.ahead {
            while ahead.changed().await.is_ok() {}
        }
        self.ahead = None;
    }
}

/// A place given up before its turn frees the one behind it only once the
/// places ahead are done, so a cancelled wait never lets a later send jump the line.
impl Drop for Place {
    fn drop(&mut self) {
        {
            let mut st = self.core.lock();
            if let Some((n, _)) = st.held.get_mut(&self.id) {
                *n -= 1;
                if *n == 0 {
                    st.held.remove(&self.id);
                }
            }
        }
        if let (Some(mut ahead), Some(mine)) = (self.ahead.take(), self.mine.take()) {
            tokio::spawn(async move {
                while ahead.changed().await.is_ok() {}
                drop(mine);
            });
        }
    }
}

pub(super) fn dropped(id: u32, reason: &str) -> RpcError {
    let address = crate::terminals::address(id);
    RpcError::new(
        "dropped",
        format!("the send held for {address} was dropped: {reason}"),
        crate::hints::Hint::Read(&address).say(),
    )
}

impl Core {
    /// Whether a send to `id` is held for its person now: the program reports
    /// status, and the person has a draft, typed within the quiet time, or has
    /// another send held for them.
    pub fn holds(&self, id: u32) -> bool {
        let st = self.lock();
        st.reg.terminals.get(&id).is_some_and(|t| t.reported)
            && (st.held.contains_key(&id) || st.gates.get(&id).is_some_and(|g| g.holds(quiet())))
    }

    /// Joins the line of sends held for `id`.
    pub fn take_place(self: &Arc<Self>, id: u32) -> Place {
        let (mine, last) = tokio::sync::watch::channel(());
        let mut st = self.lock();
        let agent_gen = st.reg.terminals.get(&id).map_or(0, |t| t.agent_gen);
        let ahead = match st.held.get_mut(&id) {
            Some((n, tail)) => {
                *n += 1;
                Some(std::mem::replace(tail, last))
            }
            None => {
                st.held.insert(id, (1, last));
                None
            }
        };
        Place { core: Arc::clone(self), id, agent_gen, ahead, mine: Some(mine) }
    }

    /// Whether `id`'s agent blocks a held send now. Fails with `dropped` once
    /// its terminal finished or, unless the send waits out a block, it has been
    /// blocked for `HC_BLOCKED_HOLD_MS`.
    fn blocks(
        &self,
        id: u32,
        agent_gen: u64,
        how: Typing<'_>,
        hold: Hold<'_>,
        since: &mut Option<Instant>,
    ) -> Result<bool, RpcError> {
        let st = self.lock();
        let t = st.reg.terminals.get(&id).filter(|t| t.is_live());
        let t = t.ok_or_else(|| dropped(id, "its terminal finished"))?;
        if t.agent_gen != agent_gen || (!t.reported && t.held.is_none()) {
            return Err(dropped(id, "its program ended"));
        }
        let blocked = may_type(t, how.force, how.caller).is_err();
        if !blocked {
            *since = None;
        } else if !hold.waits_out_block && since.get_or_insert_with(Instant::now).elapsed() >= blocked_hold() {
            return Err(dropped(id, "its agent stayed blocked"));
        }
        Ok(blocked)
    }

    /// Types `text`, tagged by the caller since its sender may be gone by then,
    /// once its person releases it, after the sends ahead of its place, and calls
    /// `typed` as soon as it is in. Fails with `dropped` when the terminal
    /// finishes or its agent stays blocked.
    pub async fn send_held(
        &self,
        mut place: Place,
        text: &str,
        how: Typing<'_>,
        hold: Hold<'_>,
        typed: impl FnOnce(),
    ) -> Result<Sent, RpcError> {
        let (id, agent_gen) = (place.id, place.agent_gen);
        let mut blocked_since: Option<Instant> = None;
        {
            let turn = place.turn();
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    _ = &mut turn => break,
                    _ = tokio::time::sleep(RECHECK) => {
                        self.check_agent_foreground(id).await;
                        self.blocks(id, agent_gen, how, hold, &mut blocked_since)?;
                    }
                }
            }
        }
        let draft_wait = draft_timeout(&self.paths.config);
        loop {
            self.check_agent_foreground(id).await;
            let blocked = self.blocks(id, agent_gen, how, hold, &mut blocked_since)?;
            let left = self
                .lock()
                .gates
                .get(&id)
                .map_or(Some(Duration::ZERO), |g| g.release(quiet(), draft_wait, hold.set_aside.is_some()));
            match left {
                Some(left) if left.is_zero() && !blocked => {}
                left => {
                    tokio::time::sleep(left.filter(|l| !l.is_zero()).unwrap_or(RECHECK).min(RECHECK)).await;
                    continue;
                }
            }
            match self.type_message(id, text, how, Message::Held { hold, agent_gen }).await {
                Err(e) if e.kind == "blocked" || e.kind == "held" => continue,
                Err(e) if e.kind == "finished" => return Err(dropped(id, "its terminal finished")),
                Err(e) => return Err(e),
                Ok((status, turn, reported)) => {
                    typed();
                    drop(place);
                    self.typed_into(how.caller, id);
                    return Ok(Sent { status, turn, started: self.started(id, turn, reported && how.enter).await });
                }
            }
        }
    }
}
