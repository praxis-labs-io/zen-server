// Modified by Praxis Labs.
//! Holding this machine awake for terminals (`awake.on`): which holds end,
//! the battery stop, and the power assertion that follows the holds.

use crate::rpc::RpcError;
use crate::runtime::{Core, State, now_ms};
use crate::terminals::Terminal;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// The longest `duration` a hold takes: a week.
pub const LONGEST_S: u64 = 604_800;
const DEFAULT_STOP: u8 = 10;
const STOPS: &[u8] = &[5, 10, 20];
const CHECK: Duration = Duration::from_secs(60);

/// The charge, and whether the machine runs on it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Battery {
    pub percent: u8,
    pub on_battery: bool,
}

/// `keep-awake-battery-stop` in a host app config: a valid line replaces the
/// one before it, an invalid one is ignored, `never` means no stop. A `#` at
/// the start of a line or after a space starts a comment, as the app reads it.
pub fn stop_in(config: &str) -> Option<u8> {
    config
        .split(is_line_end)
        .rev()
        .filter_map(|line| without_comment(line).split_once('='))
        .filter(|(key, _)| key.trim() == "keep-awake-battery-stop")
        .filter_map(|(_, value)| match value.trim().to_ascii_lowercase().as_str() {
            "never" => Some(None),
            n => n.parse().ok().filter(|n| STOPS.contains(n)).map(Some),
        })
        .next()
        .unwrap_or(Some(DEFAULT_STOP))
}

// Swift's `Character.isNewline`, which the app splits its config on.
fn is_line_end(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn without_comment(line: &str) -> &str {
    let mut after_space = true;
    for (at, c) in line.char_indices() {
        if c == '#' && after_space {
            return &line[..at];
        }
        after_space = c.is_whitespace();
    }
    line
}

/// The charge when the machine runs on battery below `stop`.
pub fn below_stop(battery: Option<Battery>, stop: Option<u8>) -> Option<u8> {
    let (battery, stop) = (battery?, stop?);
    (battery.on_battery && battery.percent < stop).then_some(battery.percent)
}

/// The live holds whose time has passed at `now_ms`.
pub fn ended<'a>(terminals: impl Iterator<Item = &'a Terminal>, now_ms: u64) -> Vec<u32> {
    terminals
        .filter(|t| t.is_live() && t.awake.as_ref().and_then(|a| a.until_ms).is_some_and(|until| until <= now_ms))
        .map(Terminal::id)
        .collect()
}

/// How long until the next hold's time passes, at most [`CHECK`].
pub fn next_check<'a>(terminals: impl Iterator<Item = &'a Terminal>, now_ms: u64, check: Duration) -> Duration {
    terminals
        .filter(|t| t.is_live())
        .filter_map(|t| t.awake.as_ref()?.until_ms)
        .map(|until| Duration::from_millis(until.saturating_sub(now_ms)))
        .fold(check, Duration::min)
}

fn holding(st: &State) -> bool {
    st.reg.terminals.values().any(|t| t.is_live() && t.awake.is_some())
}

/// This machine's stop, from the host app's config beside ours.
pub fn stop(core: &Core) -> Option<u8> {
    let host = crate::brand::HOST_CONFIG;
    if host.is_empty() {
        return Some(DEFAULT_STOP);
    }
    let Some(home) = core.paths.config.parent().and_then(|p| p.parent()) else { return Some(DEFAULT_STOP) };
    std::fs::read_to_string(home.join(host)).map_or(Some(DEFAULT_STOP), |text| stop_in(&text))
}

/// `HC_BATTERY` names a file holding the charge on battery (tests); a missing file is on power.
pub fn battery() -> Option<Battery> {
    match std::env::var_os("HC_BATTERY") {
        Some(file) => Some(match std::fs::read_to_string(file).ok().and_then(|s| s.trim().parse().ok()) {
            Some(percent) => Battery { percent, on_battery: true },
            None => Battery { percent: 100, on_battery: false },
        }),
        None => crate::platform::battery(),
    }
}

/// `on` refused below the stop, with the stop named.
pub fn refuse_below_stop(core: &Core) -> Result<(), RpcError> {
    let stop = stop(core);
    match below_stop(battery(), stop) {
        Some(percent) => Err(RpcError::new(
            "refused",
            format!("Battery is at {percent}%, below the {}% stop.", stop.unwrap_or_default()),
            "plug the machine in, or lower the stop",
        )),
        None => Ok(()),
    }
}

impl Core {
    /// Ends the holds of `ids`, says so, and lets the machine sleep once none is left.
    pub(crate) fn end_holds(&self, st: &mut State, ids: &[u32]) -> Result<(), String> {
        let mut ended = false;
        for &id in ids {
            let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.awake.is_some()) else { continue };
            let was = t.clone();
            t.awake = None;
            self.emit_from(st, "awake", id, json!({"awake": null}), Some(&was));
            ended = true;
        }
        if ended {
            self.save(st);
        }
        self.follow_holds(st)
    }

    /// Asserts while any live terminal holds the machine, releases once none does; a failure is logged too.
    pub(crate) fn follow_holds(&self, st: &State) -> Result<(), String> {
        crate::platform::hold_awake(holding(st)).inspect_err(|e| crate::log::line(format_args!("core: awake: {e}")))
    }

    /// Ends holds as their time passes or the battery falls below the stop.
    pub async fn keep_awake(self: Arc<Core>) {
        let check =
            std::env::var("HC_AWAKE_CHECK_MS").ok().and_then(|ms| ms.parse().ok()).map_or(CHECK, Duration::from_millis);
        let _ = self.follow_holds(&self.lock());
        loop {
            let due = self.awake_due.notified();
            tokio::pin!(due);
            due.as_mut().enable();
            let wait = {
                let mut st = self.lock();
                let now = now_ms();
                let mut ending = ended(st.reg.terminals.values(), now);
                if holding(&st) && below_stop(battery(), stop(&self)).is_some() {
                    ending = st.reg.terminals.values().filter(|t| t.awake.is_some()).map(Terminal::id).collect();
                }
                let _ = self.end_holds(&mut st, &ending);
                next_check(st.reg.terminals.values(), now, check)
            };
            tokio::select! {
                _ = due => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminals::{Awake, NewTerminal, Registry};

    #[test]
    fn the_stop_is_the_last_valid_line_and_never_means_none() {
        assert_eq!(stop_in(""), Some(10));
        assert_eq!(stop_in("font-size = 13\nkeep-awake-battery-stop = 20"), Some(20));
        assert_eq!(stop_in("keep-awake-battery-stop=5\nkeep-awake-battery-stop = 7"), Some(5));
        assert_eq!(stop_in("keep-awake-battery-stop = never"), None);
        assert_eq!(stop_in("# keep-awake-battery-stop = 20"), Some(10), "a comment sets nothing");
        assert_eq!(stop_in("keep-awake-battery-stop = 20 # never | 5 | 10 | 20"), Some(20));
        assert_eq!(stop_in("keep-awake-battery-stop = 5\t# after a tab"), Some(5));
        assert_eq!(stop_in("keep-awake-battery-stop = 20#x"), Some(10), "a # inside a value");
        assert_eq!(stop_in("keep-awake-battery-stop = Never"), None);
        assert_eq!(stop_in("font-size = 13\rkeep-awake-battery-stop = 5\r"), Some(5));
        assert_eq!(stop_in("keep-awake-battery-stop = never # off\u{2028}keep-awake-battery-stop = 20"), Some(20));
    }

    #[test]
    fn only_a_machine_on_battery_below_its_stop_is_below_it() {
        let at = |percent, on_battery| Some(Battery { percent, on_battery });
        assert_eq!(below_stop(at(9, true), Some(10)), Some(9));
        assert_eq!(below_stop(at(10, true), Some(10)), None);
        assert_eq!(below_stop(at(9, false), Some(10)), None, "on power the hold carries on");
        assert_eq!(below_stop(at(1, true), None), None, "never stops");
        assert_eq!(below_stop(None, Some(10)), None, "no battery, no stop");
    }

    #[test]
    fn a_hold_ends_at_its_time_and_the_next_check_waits_for_the_nearest() {
        let mut reg = Registry::default();
        let mut hold = |until_ms| {
            let id = reg.create(NewTerminal { argv: vec!["x".into()], ..Default::default() }, 0).unwrap();
            reg.terminals.get_mut(&id).unwrap().awake = Some(Awake { until_ms });
            id
        };
        let (soon, later, open) = (hold(Some(1_000)), hold(Some(5_000)), hold(None));
        let check = Duration::from_secs(60);
        assert_eq!(ended(reg.terminals.values(), 999), Vec::<u32>::new());
        assert_eq!(next_check(reg.terminals.values(), 400, check), Duration::from_millis(600));
        assert_eq!(ended(reg.terminals.values(), 1_000), vec![soon]);
        reg.finish(later, Some(0), None, "exited", 2_000);
        assert_eq!(ended(reg.terminals.values(), 9_000), vec![soon], "a finished terminal holds nothing");
        reg.terminals.get_mut(&soon).unwrap().awake = None;
        assert_eq!(next_check(reg.terminals.values(), 9_000, check), check, "{open} holds with no end");
    }
}
