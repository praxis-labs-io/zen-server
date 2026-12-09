//! A send held for a person: answered at once as queued, typed once they release it.

use super::*;

/// How long a held send waits out its agent being blocked before it is dropped.
fn blocked_hold() -> Duration {
    env_ms("HC_BLOCKED_HOLD_MS", 600_000)
}

/// How long the agent takes to put back a draft a held send set aside.
fn restore_pause() -> Duration {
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

/// Counts a held send until it is typed or dropped.
struct Counted<'a> {
    core: &'a Core,
    id: u32,
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let mut st = self.core.lock();
        if let Some(n) = st.held.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                st.held.remove(&self.id);
            }
        }
    }
}

fn dropped(id: u32, reason: &str) -> RpcError {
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

    /// Types `text` once its person releases it, after the sends held before it.
    /// Fails with `dropped` when the terminal finishes or its agent stays blocked.
    pub async fn send_held(&self, id: u32, text: &str, how: Typing<'_>, hold: Hold<'_>) -> Result<Sent, RpcError> {
        let turns = {
            let mut st = self.lock();
            *st.held.entry(id).or_default() += 1;
            st.held_turns.entry(id).or_default().clone()
        };
        let _counted = Counted { core: self, id };
        let _turn = turns.lock().await;
        let draft_wait = draft_timeout(&self.paths.config);
        let mut blocked_since: Option<Instant> = None;
        loop {
            let (over_draft, left, blocked) = {
                let st = self.lock();
                let t = st.reg.terminals.get(&id).filter(|t| t.is_live());
                let t = t.ok_or_else(|| dropped(id, "its terminal finished"))?;
                let gate = st.gates.get(&id);
                let left =
                    gate.map_or(Some(Duration::ZERO), |g| g.release(quiet(), draft_wait, hold.set_aside.is_some()));
                (gate.is_some_and(|g| g.draft > 0), left, may_type(t, how.force, how.caller).is_err())
            };
            match left {
                Some(left) if left.is_zero() => {}
                left => {
                    blocked_since = None;
                    tokio::time::sleep(left.unwrap_or(RECHECK).min(RECHECK)).await;
                    continue;
                }
            }
            if blocked {
                let since = *blocked_since.get_or_insert_with(Instant::now);
                if !hold.waits_out_block && since.elapsed() >= blocked_hold() {
                    return Err(dropped(id, "its agent stayed blocked"));
                }
                tokio::time::sleep(RECHECK).await;
                continue;
            }
            let set_aside = hold.set_aside.filter(|_| over_draft);
            match self.send_message(id, text, how, false, set_aside).await {
                Err(e) if e.kind == "blocked" => continue,
                Err(e) if e.kind == "finished" => return Err(dropped(id, "its terminal finished")),
                sent => {
                    if sent.is_ok() && set_aside.is_some() {
                        let mut st = self.lock();
                        st.gates.entry(id).or_default().restored_until = Some(Instant::now() + restore_pause());
                    }
                    return sent;
                }
            }
        }
    }
}
