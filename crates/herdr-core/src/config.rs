// Modified by Praxis Labs.
//! `~/.config/herdr-core/config.toml`. A missing file means defaults.

use crate::rpc::RpcError;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Deserialize, Default)]
pub struct Config {
    /// Executable and arguments for new interactive shells (default: this machine's shell).
    pub shell: Option<Vec<String>>,
    /// The chord that detaches `hc attach`: `ctrl+<key>`, default `ctrl+\`.
    pub detach_key: Option<String>,
    /// Seconds a `wait` runs before it checks in (default 180).
    pub wait_timeout: Option<f64>,
    /// Notes to parent agents and `<hc>` tags on messages between agents, on
    /// or off (default on). Off: hc types nothing on its own.
    pub notes: Option<bool>,
    /// Seconds of quiet before a note (default 3); after Enter or a clear it goes in at once.
    #[serde(default, deserialize_with = "seconds")]
    pub notes_quiet: Option<Duration>,
    /// Seconds an unfinished draft holds sends and notes after the last key (default 60); 0 disables it.
    #[serde(default, deserialize_with = "seconds")]
    pub draft_wait: Option<Duration>,
    /// Size of a terminal nobody is typing in, `COLSxROWS` (default 200x120).
    pub headless: Option<String>,
    /// Scrollback kept per live terminal, in MB (default 5, or the build's `HC_HISTORY_MB`).
    pub history_mb: Option<f64>,
    /// After a kept program is lost, show its last saved screen above its replacement (default off).
    pub restore_screen: Option<bool>,
    /// Where the core listens (default under $XDG_RUNTIME_DIR). `HC_SOCKET` wins.
    pub socket: Option<String>,
    /// Seconds another machine gets to answer a call (a wait gets its own
    /// timeout on top), and to send anything at all before its line is
    /// given up and dialed again (default 30).
    pub machine_timeout: Option<f64>,
    /// The file this was loaded from, beside which a missing `shell` falls back to the host app config's.
    #[serde(skip)]
    pub path: Option<std::path::PathBuf>,
}

fn seconds<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    Option::<f64>::deserialize(d)?
        .map(|s| {
            if !s.is_finite() {
                return Err(serde::de::Error::custom("seconds must be finite and fit in a duration"));
            }
            Duration::try_from_secs_f64(s.max(0.0))
                .map_err(|_| serde::de::Error::custom("seconds must be finite and fit in a duration"))
        })
        .transpose()
}

impl Config {
    pub fn shell(&self) -> Result<Vec<String>, RpcError> {
        shell_from(self.shell.as_deref(), || host_config(self.path.as_deref()?).and_then(|text| host_shell_in(&text)))
    }

    pub fn headless(&self) -> Result<(u16, u16), RpcError> {
        let Some(spec) = &self.headless else { return Ok((200, 120)) };
        spec.split_once('x')
            .and_then(|(c, r)| Some((c.trim().parse().ok()?, r.trim().parse().ok()?)))
            .filter(|(c, r): &(u16, u16)| *c > 0 && *r > 0)
            .ok_or_else(|| invalid(format!("headless {spec:?}: use COLSxROWS, like \"200x120\"")))
    }

    pub fn machine_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f64(self.machine_timeout.filter(|s| s.is_finite() && *s > 0.0).unwrap_or(30.0))
    }

    pub fn history_bytes(&self) -> usize {
        let default = crate::brand::HISTORY_MB.parse().expect("HC_HISTORY_MB is a number of MB");
        (self.history_mb.unwrap_or(default).max(0.0) * 1024.0 * 1024.0) as usize
    }
}

fn invalid(message: String) -> RpcError {
    RpcError::new("config", message, format!("fix ~/.config/{}/config.toml", crate::brand::DATA_DIR))
}

fn shell_from(own: Option<&[String]>, host: impl FnOnce() -> Option<Vec<String>>) -> Result<Vec<String>, RpcError> {
    match own {
        None => Ok(match host() {
            Some(argv) if argv.len() == 1 => crate::platform::login_shell(argv[0].clone()),
            Some(argv) => argv,
            None => crate::platform::own_shell(),
        }),
        Some(argv) if argv.first().is_some_and(|exe| !exe.is_empty()) => Ok(argv.to_vec()),
        Some(_) => Err(invalid("shell: give an executable and optional arguments, like [\"nu\"]".into())),
    }
}

pub fn load(path: &Path) -> Result<Config, RpcError> {
    let mut config: Config = match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| invalid(format!("{}: {e}", path.display())))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(e) => return Err(invalid(format!("{}: {e}", path.display()))),
    };
    config.path = Some(path.to_path_buf());
    Ok(config)
}

/// The host app's config, under the config home beside ours (`path` is our config file).
/// None when the build names no host app config or it can't be read. Read again only when the
/// file is replaced or its modified time or length changes, or the last read failed.
pub fn host_config(path: &Path) -> Option<String> {
    let host = crate::brand::HOST_CONFIG;
    if host.is_empty() {
        return None;
    }
    read_changed(&path.parent()?.parent()?.join(host))
}

fn read_changed(file: &Path) -> Option<String> {
    static READ: std::sync::Mutex<Option<HashMap<PathBuf, HostRead>>> = std::sync::Mutex::new(None);
    let mut read = READ.lock().unwrap_or_else(|p| p.into_inner());
    let stamp = std::fs::metadata(file).ok().map(|m| (crate::platform::file_identity(&m), m.modified().ok()));
    reread(read.get_or_insert_default().entry(file.to_path_buf()).or_default(), stamp, || {
        std::fs::read_to_string(file).ok()
    })
}

type Stamp = Option<(String, Option<std::time::SystemTime>)>;

#[derive(Default)]
struct HostRead {
    stamp: Option<Stamp>,
    text: Option<String>,
}

fn reread(last: &mut HostRead, stamp: Stamp, read: impl FnOnce() -> Option<String>) -> Option<String> {
    if last.stamp.as_ref() != Some(&stamp) {
        let text = read();
        *last = HostRead { stamp: (text.is_some() || stamp.is_none()).then_some(stamp), text };
    }
    last.text.clone()
}

/// A host app config's `key = value` lines in order, trimmed, as the app reads them: a `#` at the
/// start of a line or after a space, outside quotes, starts a comment, and a leading BOM is dropped.
pub fn host_entries(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.strip_prefix('\u{FEFF}')
        .unwrap_or(text)
        .split(is_line_end)
        .filter_map(|line| without_comment(line).split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
}

/// The host app config's `shell` key and its `shell-args`, as the app reads them: the last
/// non-empty `shell` and the last `shell-args`, split on whitespace. None when it names no shell.
pub fn host_shell_in(text: &str) -> Option<Vec<String>> {
    let (mut program, mut args) = (None, Vec::new());
    for (key, value) in host_entries(text) {
        match key {
            "shell" if !value.is_empty() => program = Some(value),
            "shell-args" => args = value.split_whitespace().collect(),
            _ => {}
        }
    }
    Some(std::iter::once(program?).chain(args).map(String::from).collect())
}

// Swift's `Character.isNewline`, which the app splits its config on.
fn is_line_end(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn without_comment(line: &str) -> &str {
    let (mut after_space, mut in_quotes) = (true, false);
    for (at, c) in line.char_indices() {
        in_quotes ^= c == '"';
        if c == '#' && after_space && !in_quotes {
            return &line[..at];
        }
        after_space = c.is_whitespace();
    }
    line
}

/// Delivery must keep running even while the config is being fixed.
pub fn delivery(path: &Path) -> Config {
    load(path).unwrap_or_else(|error| {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            crate::log::line(format_args!("core: {}; using delivery defaults", error.message));
        });
        Config::default()
    })
}

/// A detach chord: the control byte it sends, and its key code for the
/// kitty and modifyOtherKeys encodings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetachKey {
    pub byte: u8,
    pub code: u32,
}

impl Config {
    pub fn detach_key(&self) -> Result<DetachKey, RpcError> {
        let spec = self.detach_key.as_deref().unwrap_or("ctrl+\\");
        let key = spec.strip_prefix("ctrl+").and_then(|k| {
            let mut chars = k.chars();
            let c = chars.next()?.to_ascii_lowercase();
            (chars.next().is_none() && (c.is_ascii_lowercase() || "@[\\]^_".contains(c))).then_some(c)
        });
        let c = key.ok_or_else(|| {
            invalid(format!("detach_key {spec:?}: use a ctrl chord like \"ctrl+\\\\\" or \"ctrl+]\""))
        })?;
        Ok(DetachKey { byte: c as u8 & 0x1f, code: c as u32 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(spec: &str) -> Result<DetachKey, RpcError> {
        Config { detach_key: Some(spec.into()), ..Default::default() }.detach_key()
    }

    #[test]
    fn delivery_seconds_keep_negative_quiet_compatible_and_reject_nonfinite_or_overflow() {
        let c: Config = toml::from_str("notes_quiet = -1\nshell = ['sh']").unwrap();
        assert_eq!(c.notes_quiet, Some(Duration::ZERO));
        assert_eq!(c.shell().unwrap(), ["sh"]);
        for setting in ["notes_quiet", "draft_wait"] {
            for value in ["nan", "inf", "-inf", "1e100"] {
                assert!(toml::from_str::<Config>(&format!("{setting} = {value}")).is_err());
            }
        }
    }

    #[test]
    fn the_host_shell_key_is_read_as_the_app_reads_it_and_a_missing_shell_falls_back_to_it() {
        assert_eq!(host_shell_in(""), None);
        assert_eq!(host_shell_in("\u{FEFF}shell = nu"), Some(vec!["nu".into()]), "a BOM is not part of the key");
        assert_eq!(host_shell_in("shell-args = -i"), None, "arguments alone name no shell");
        assert_eq!(
            host_shell_in("shell = /opt/bin/fish\nshell = \nfont-size = 13"),
            Some(vec!["/opt/bin/fish".into()])
        );
        assert_eq!(
            host_shell_in("shell = nu # mine\rshell-args = -l   --no-std-lib\u{2028}"),
            Some(vec!["nu".into(), "-l".into(), "--no-std-lib".into()])
        );
        assert_eq!(host_shell_in("shell = nu\nshell-args = -l\nshell-args ="), Some(vec!["nu".into()]));
        assert_eq!(host_shell_in("# shell = nu\nshell = fish#x"), Some(vec!["fish#x".into()]));
        assert_eq!(
            host_shell_in("shell = \"/my #1/sh\" # x"),
            Some(vec!["\"/my #1/sh\"".into()]),
            "quotes stay, as the app keeps them"
        );

        let host = |argv: &[&str]| Some(argv.iter().map(|s| s.to_string()).collect());
        assert_eq!(shell_from(None, || host(&["nu", "-l"])).unwrap(), ["nu", "-l"]);
        assert_eq!(shell_from(None, || host(&["fish"])).unwrap(), crate::platform::login_shell("fish".into()));
        let own = shell_from(Some(&["sh".into()]), || panic!("the host config is read only without our own shell"));
        assert_eq!(own.unwrap(), ["sh"], "our own shell setting wins");
        assert_eq!(Config::default().shell().unwrap(), crate::platform::own_shell());
    }

    #[test]
    fn the_host_config_is_read_again_only_when_its_file_changes() {
        let (mut last, reads) = (HostRead::default(), std::cell::Cell::new(0));
        let mut at = |stamp: Stamp| {
            reread(&mut last, stamp, || {
                reads.set(reads.get() + 1);
                Some(format!("read {}", reads.get()))
            })
        };
        let file = |id: &str| Some((id.to_string(), None));
        assert_eq!(at(file("a")).as_deref(), Some("read 1"));
        assert_eq!(at(file("a")).as_deref(), Some("read 1"), "unchanged: not read again");
        assert_eq!(at(file("b")).as_deref(), Some("read 2"), "a replaced or edited file is read");
        assert_eq!(at(None).as_deref(), Some("read 3"), "a missing file is read once");
        assert_eq!(at(None).as_deref(), Some("read 3"));
        assert_eq!(reads.get(), 3);
        let failed = reread(&mut last, file("c"), || None);
        assert_eq!(
            (failed, reread(&mut last, file("c"), || Some("again".into())).as_deref()),
            (None, Some("again")),
            "a failed read is tried again"
        );

        let dir = crate::test_tmp().join(format!("hc-host-config-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config");
        assert_eq!(read_changed(&file), None);
        std::fs::write(&file, "shell = nu").unwrap();
        assert_eq!(read_changed(&file).as_deref(), Some("shell = nu"), "a file that appears is read");
        std::fs::write(&file, "shell = fish").unwrap();
        assert_eq!(read_changed(&file).as_deref(), Some("shell = fish"), "an edit is read");
        std::fs::remove_file(&file).unwrap();
        assert_eq!(read_changed(&file), None);
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn history_defaults_to_the_brand_and_config_overrides_it() {
        let brand: f64 = crate::brand::HISTORY_MB.parse().unwrap();
        assert_eq!(Config::default().history_bytes(), (brand * 1024.0 * 1024.0) as usize);
        let c: Config = toml::from_str("history_mb = 0.5").unwrap();
        assert_eq!(c.history_bytes(), 512 * 1024);
    }

    #[test]
    fn detach_keys_are_ctrl_chords_only() {
        assert_eq!(Config::default().detach_key().unwrap(), DetachKey { byte: 0x1c, code: 92 });
        assert_eq!(key("ctrl+]").unwrap(), DetachKey { byte: 0x1d, code: 93 });
        assert_eq!(key("ctrl+A").unwrap(), DetachKey { byte: 0x01, code: 97 });
        for bad in ["alt+x", "ctrl+", "ctrl+ab", "ctrl+1", "x"] {
            assert_eq!(key(bad).unwrap_err().kind, "config", "{bad}");
        }
    }
}
