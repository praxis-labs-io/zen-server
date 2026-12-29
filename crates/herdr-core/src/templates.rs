// Modified by Praxis Labs.
//! Templates: `~/.config/herdr-core/templates/<name>.md`, read fresh on every
//! use. Frontmatter says how to start the agent; the body is its first message.

use crate::paths::Paths;
use crate::rpc::RpcError;
use crate::runtime::{Core, State};
use crate::terminals::Terminal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub name: String,
    pub description: String,
    /// Shell command line that starts the agent (the model is written here).
    pub command: String,
    pub body: String,
    /// `report` (default): ready at its first status report. `quiet`: ready
    /// once its output goes quiet, for agents that don't report status.
    pub ready_when_quiet: bool,
    pub submit: Option<String>,
    pub stop: Option<String>,
    pub paste_gap_ms: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
pub struct TemplateInfo {
    pub name: String,
    pub description: String,
    pub command: String,
    /// Set when the file can't be used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn dir(paths: &Paths) -> PathBuf {
    paths.config.parent().expect("config file has a dir").join("templates")
}

fn parse(name: &str, text: &str) -> Result<Template, String> {
    let text = text.replace("\r\n", "\n");
    let rest = text.strip_prefix("---\n").ok_or("no frontmatter (start the file with ---)")?;
    let end = rest.find("\n---").ok_or("frontmatter never closes (---)")?;
    let (front, body) = (&rest[..end], &rest[end + 4..]);
    let mut t = Template {
        name: name.into(),
        description: String::new(),
        command: String::new(),
        body: body.strip_prefix('\n').unwrap_or(body).trim_end().into(),
        ready_when_quiet: false,
        submit: None,
        stop: None,
        paste_gap_ms: None,
    };
    for line in front.lines().filter(|l| !l.trim().is_empty()) {
        let (key, value) = line.split_once(':').ok_or_else(|| format!("not `key: value`: {line:?}"))?;
        let value = value.trim().to_string();
        match key.trim() {
            "name" => {} // the file name is the name
            "description" => t.description = value,
            "command" => t.command = value,
            "ready" => t.ready_when_quiet = value == "quiet",
            "submit" => t.submit = Some(value),
            "stop" => t.stop = Some(value),
            "paste_gap_ms" => t.paste_gap_ms = Some(value.parse().map_err(|_| "paste_gap_ms must be a number")?),
            _ => {} // unknown keys are someone else's
        }
    }
    if t.command.is_empty() {
        return Err("no command".into());
    }
    Ok(t)
}

/// The template called `name`, if there is one.
pub fn load(paths: &Paths, name: &str) -> Result<Option<Template>, RpcError> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return Ok(None);
    }
    let path = dir(paths).join(format!("{name}.md"));
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(name, &text).map(Some).map_err(|e| {
            RpcError::new("invalid_template", format!("{}: {e}", path.display()), crate::hints::Hint::Templates.say())
        }),
        Err(_) => Ok(None),
    }
}

pub fn list(paths: &Paths) -> Vec<TemplateInfo> {
    let mut names: Vec<String> = std::fs::read_dir(dir(paths))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".md").map(String::from))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| match load(paths, &name) {
            Ok(Some(t)) => TemplateInfo { name, description: t.description, command: t.command, error: None },
            Ok(None) => TemplateInfo {
                name,
                description: String::new(),
                command: String::new(),
                error: Some("unreadable".into()),
            },
            Err(e) => TemplateInfo { name, description: String::new(), command: String::new(), error: Some(e.message) },
        })
        .collect()
}

/// Why a first message was not sent.
#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Held {
    /// It waits on a person, such as a permission ask.
    Blocked,
    /// It reported `working` or `error`, its output never went quiet, or it exited first.
    NotReady,
    /// It sent no status report in time.
    NoStatus,
}

#[derive(Serialize, Deserialize, JsonSchema, Debug, Clone, PartialEq)]
pub struct FirstMessage {
    pub sent: bool,
    /// Whether the agent started working on it (see terminal.send).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<bool>,
    /// Why it was not sent, as a word.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<Held>,
    /// Why it was not sent, and what to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// It was not sent yet, and goes in once the agent reports `idle` or `done`: don't send it again. Its parent
    /// gets a note when it is sent, or dropped because the agent worked on something else first, ended or was not
    /// ready within an hour.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept: bool,
    /// In a run's answer, when it was not sent: the last lines on the screen, such as the prompt it waits at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The turn when it went in (see terminal.send).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
}

impl FirstMessage {
    pub(crate) fn unsent(kind: Option<Held>, reason: Option<String>) -> FirstMessage {
        FirstMessage { sent: false, started: None, kind, reason, kept: false, text: None, turn: None }
    }
}

pub(crate) fn ready_timeout() -> Duration {
    let ms = std::env::var("HC_READY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000);
    Duration::from_millis(ms)
}

impl Core {
    /// Waits until the output of `id`'s first program has been quiet for `OUTPUT_SETTLE` or it ended; false at
    /// `deadline`.
    pub(crate) async fn output_quiet(&self, id: u32, deadline: tokio::time::Instant) -> bool {
        let quiet = |st: &State| {
            st.reg.terminals.get(&id).is_none_or(|t| !t.runs_its_first_program())
                || st.last_output.get(&id).is_some_and(|t| t.elapsed() >= crate::input::OUTPUT_SETTLE)
        };
        loop {
            if quiet(&self.lock()) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Sends a first message once the program is ready for input: its first
    /// `idle` or `done` report (or, with `ready: quiet`, its output going quiet).
    /// A `blocked` or `error` report ends the wait unsent.
    /// Without that, nothing is typed: the screen may be a dialog. The answer is
    /// `kept` when nothing was typed and a later report can still make it ready.
    /// From an agent, it says who asked and how to answer.
    pub async fn first_message(
        &self,
        id: u32,
        quiet: bool,
        text: &str,
        from: Option<&str>,
        from_name: Option<&str>,
    ) -> FirstMessage {
        let not_sent = |kind, reason: String| FirstMessage::unsent(Some(kind), Some(reason));
        let keep = |kind, why: &str| FirstMessage {
            kept: true,
            ..not_sent(
                kind,
                format!("{why}; the task is kept and goes in once it is idle or done, so don't send it again"),
            )
        };
        let exited = || not_sent(Held::NotReady, "it exited before it was ready".into());
        let runs = |st: &State| st.reg.terminals.get(&id).is_some_and(|t| t.runs_its_first_program());
        let address = crate::terminals::address(id);
        let look = crate::hints::Hint::ReadThenSend(&address).say();
        let deadline = tokio::time::Instant::now() + ready_timeout();
        let word = |t: &Terminal| crate::status::current_word(t).map(String::from);
        let settled = |st: &State| {
            st.reg.terminals.get(&id).is_none_or(|t| {
                !t.runs_its_first_program()
                    || (t.held.is_none() && matches!(word(t).as_deref(), Some("idle" | "done" | "blocked" | "error")))
            })
        };
        if quiet {
            if !self.output_quiet(id, deadline).await {
                return not_sent(Held::NotReady, format!("its output never went quiet; {look}"));
            }
        } else {
            let ready = |t: &Terminal| matches!(word(t).as_deref(), Some("idle" | "done"));
            self.wait_for(ready_timeout(), settled).await;
            let st = self.lock();
            let Some(t) = st.reg.terminals.get(&id).filter(|t| t.runs_its_first_program()) else {
                return exited();
            };
            if !ready(t) {
                return match crate::status::current_word(t) {
                    Some("blocked") => keep(Held::Blocked, "it is blocked, waiting on a person"),
                    Some(word) => keep(Held::NotReady, &format!("it is {word}, not idle or done")),
                    None if t.reported => keep(Held::NotReady, "it reported no state"),
                    None => keep(Held::NoStatus, "it never reported its status, so it may be showing a dialog"),
                };
            }
        }
        let text = self.tagged(from, from_name, id, text, true);
        let holding = |st: &State| st.reg.terminals.get(&id).is_some_and(|t| t.is_live() && t.held.is_some());
        let applied_block =
            |st: &State| st.reg.terminals.get(&id).and_then(crate::status::current_word) == Some("blocked");
        loop {
            if !runs(&self.lock()) {
                return exited();
            }
            match self.send_first_task(id, &text).await {
                Ok(sent) => {
                    return FirstMessage {
                        sent: true,
                        started: sent.started,
                        turn: Some(sent.turn),
                        ..FirstMessage::unsent(None, None)
                    };
                }
                // Only settle failures guarantee no input was typed. Never retry a paste.
                Err(e)
                    if e.kind == "unavailable"
                        && e.message.ends_with("is still starting: its output has not settled")
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e)
                    if e.kind == "blocked"
                        && !applied_block(&self.lock())
                        && tokio::time::Instant::now() < deadline =>
                {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    self.wait_for(left, |st| !holding(st)).await;
                    if quiet && !self.output_quiet(id, deadline).await {
                        return not_sent(Held::NotReady, format!("its output never went quiet; {look}"));
                    }
                    if !quiet {
                        self.wait_for(deadline.saturating_duration_since(tokio::time::Instant::now()), settled).await;
                    }
                    let st = self.lock();
                    let Some(t) = st.reg.terminals.get(&id).filter(|t| t.runs_its_first_program()) else {
                        return exited();
                    };
                    match (t.held.is_some(), crate::status::current_word(t)) {
                        (false, Some("idle" | "done")) => {}
                        (false, _) if quiet => {}
                        (true, _) | (false, Some("blocked")) => {
                            return match quiet {
                                true => not_sent(Held::Blocked, format!("{}; {}", e.message, e.hint)),
                                false => keep(Held::Blocked, &e.message),
                            };
                        }
                        (false, word) => {
                            let word = word.unwrap_or("silent");
                            return keep(Held::NotReady, &format!("it is {word}, not idle or done"));
                        }
                    }
                }
                Err(e) => {
                    let kind = if e.kind == "blocked" { Held::Blocked } else { Held::NotReady };
                    if !quiet && matches!(e.kind.as_str(), "blocked" | "unavailable") {
                        return keep(kind, &e.message);
                    }
                    return not_sent(kind, format!("{}; {}", e.message, e.hint));
                }
            }
        }
    }
}

/// The first message: instructions, then the task.
pub fn first_message(t: &Template, prompt: &str) -> String {
    [t.body.trim(), prompt.trim()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crlf_frontmatter_and_body_match_lf() {
        let text = "---\nname: reviewer\ndescription: Review code\ncommand: pi\nready: quiet\n\
                    submit: enter\nstop: ctrl-c\npaste_gap_ms: 10\n---\nFirst line.\nSecond line.\n";
        let expected = parse("reviewer", text).unwrap();
        assert_eq!(expected.body, "First line.\nSecond line.");
        assert_eq!(parse("reviewer", &text.replace('\n', "\r\n")).unwrap(), expected);
        let mixed = text.replacen("---\n", "---\r\n", 1).replace("Second line.\n", "Second line.\r\n");
        assert_eq!(parse("reviewer", &mixed).unwrap(), expected);
    }

    #[test]
    fn frontmatter_and_body_parse_like_the_spec_example() {
        let text = "---\nname: reviewer\ndescription: Read-only code review. Give it file paths and scope.\n\
                    command: pi --provider openai-codex --model gpt-6-astra --thinking high\n---\n\
                    You are a focused review agent.\nReturn findings.\n";
        let t = parse("reviewer", text).unwrap();
        assert_eq!(t.command, "pi --provider openai-codex --model gpt-6-astra --thinking high");
        assert_eq!(t.description, "Read-only code review. Give it file paths and scope.");
        assert_eq!(
            first_message(&t, "review src/relay.rs"),
            "You are a focused review agent.\nReturn findings.\n\nreview src/relay.rs"
        );
        assert!(!t.ready_when_quiet);
        assert!(parse("x", "no frontmatter").is_err());
        assert!(parse("x", "---\ndescription: d\n---\n").unwrap_err().contains("no command"));
    }
}
