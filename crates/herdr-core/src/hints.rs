//! Error hints in the words of this build's agent CLI: `hc`, or `zen` and Settings > Machines.

use crate::brand::Cli;

/// A fix an error hint names.
#[derive(Clone, Copy)]
pub enum Hint<'a> {
    /// A send timed out: it may have been typed anyway.
    ReadBeforeRetry,
    /// A machine answered too late.
    BusyOrStuck,
    /// A machine needs a login: its name.
    Login(&'a str),
    /// A machine's server speaks another generation or lacks a feature: its name.
    Update(&'a str),
    /// A machine is unreachable.
    ComesBack,
    /// No machine is added yet.
    NoMachines,
    /// Adding again offers to install: the add command.
    AddToInstall(&'a str),
    /// Adding again asks for the login: the add command.
    AddToLogin(&'a str),
    /// Adding again offers to update: the add command.
    AddToUpdate(&'a str),
    /// The machine is added already: its name.
    Rename(&'a str),
    /// A copied disk answers as another machine's core.
    CopiedCore,
    /// No release to install from.
    InstallYourself,
    /// No terminal by that name.
    Terminals,
    /// Read the terminal: its address.
    Read(&'a str),
    /// Read what a finished terminal left: its address.
    ReadWhatItLeft(&'a str),
    /// No task mark to read since: its address.
    ReadWithoutSince(&'a str),
    /// Typing would answer a dialog: its address.
    ReadBeforeTyping(&'a str),
    /// Output has not settled: its address.
    ReadThenRetry(&'a str),
    /// A template's agent is not ready: its address.
    ReadThenSend(&'a str),
    /// A live terminal can't be removed: its address.
    Kill(&'a str),
    /// Attach on a connection that isn't framed.
    Framed,
    /// No file at that path.
    NoFile,
    /// A file that isn't text.
    NotText,
    /// A template file that doesn't parse.
    Templates,
    /// A protocol error.
    Schema,
    /// This build does not download releases.
    UpdatedWithApp,
    /// The holder could not start.
    RestartServer,
    /// The holder left before the terminal started.
    RetryThenRestart,
    /// An attach lost the core: the terminal's address. A whole line, not a hint.
    LostCore(&'a str),
    /// A run's output was cut to its end: the terminal's address and the lines a read keeps. A whole line.
    OutputCut(&'a str, usize),
}

impl Hint<'_> {
    /// The hint as this build writes it.
    pub fn say(self) -> String {
        self.text(Cli::of_build())
    }

    fn text(self, cli: Cli) -> String {
        match cli {
            Cli::Hc => self.hc(),
            Cli::Zen => self.zen(),
        }
    }

    fn zen(self) -> String {
        let read = |t: &str| Cli::Zen.read(t);
        match self {
            Hint::ReadBeforeRetry => "it may still have been typed; check with zen pane read before retrying".into(),
            Hint::BusyOrStuck => "it may be busy or stuck; Settings > Machines shows its state".into(),
            Hint::Login(m) => format!("log in to {m} in Settings > Machines"),
            Hint::Update(m) => format!("update {m} in Settings > Machines"),
            Hint::ComesBack => "Settings > Machines shows when it comes back".into(),
            Hint::NoMachines => "no machines yet: add one in Settings > Machines".into(),
            Hint::AddToInstall(_) => "add it in Settings > Machines, which offers to copy the server there".into(),
            Hint::AddToLogin(_) => "add it in Settings > Machines, which asks for the login".into(),
            Hint::AddToUpdate(_) => "add it in Settings > Machines, which offers to update it".into(),
            Hint::Rename(m) => format!("rename {m} in Settings > Machines"),
            Hint::CopiedCore => {
                "on the copy, stop the server and delete its core.json in its state folder, then add it again".into()
            }
            Hint::InstallYourself => "install the server there yourself".into(),
            Hint::Terminals => "see `zen list`".into(),
            Hint::Read(t) => read(t),
            Hint::ReadWhatItLeft(t) => format!("read what it left: {}", read(t)),
            Hint::ReadWithoutSince(t) => format!("read it without --since-task: {}", read(t)),
            Hint::ReadBeforeTyping(t) => {
                format!("typing would answer its dialog; read its screen first ({}), or --force", read(t))
            }
            Hint::ReadThenRetry(t) => format!("nothing was typed; check {}, then retry", read(t)),
            Hint::ReadThenSend(t) => format!("check its screen ({}), then zen pane send --pane {t} --enter", read(t)),
            Hint::Kill(t) => format!("stop it first: zen pane close --force {t}"),
            Hint::Framed => "send hello with framed: true first".into(),
            Hint::NoFile => "check the path".into(),
            Hint::NotText => "it can be read only as bytes".into(),
            Hint::Templates => "fix the template file".into(),
            Hint::Schema => "see the server's schema".into(),
            Hint::UpdatedWithApp => "it is updated with the app that ships it".into(),
            Hint::RestartServer => "retry; see holder.log and core.log in the server's state directory".into(),
            Hint::RetryThenRestart => {
                "retry; if it keeps failing, check holder.log in the server's state directory".into()
            }
            Hint::LostCore(t) => format!("[lost the core; it keeps {t} running]"),
            Hint::OutputCut(t, n) => format!("[zen] earlier output cut: {} --lines {n}", read(t)),
        }
    }

    fn hc(self) -> String {
        match self {
            Hint::ReadBeforeRetry => "it may still have been typed; check with hc read before retrying".into(),
            Hint::BusyOrStuck => "it may be busy or stuck; hc machine ls shows its line".into(),
            Hint::Login(m) if cfg!(windows) => format!("set up its SSH keys, then: hc machine login {m}"),
            Hint::Login(m) => format!("in a terminal: hc machine login {m}"),
            Hint::Update(m) => format!("hc machine update {m}"),
            Hint::ComesBack => "hc machine ls shows when it comes back".into(),
            Hint::NoMachines => "no machines yet: hc machine add <ssh-target>".into(),
            Hint::AddToInstall(add) => format!("in a terminal, `{add}` offers to copy this hc there"),
            Hint::AddToLogin(add) => format!("run `{add}` in a terminal"),
            Hint::AddToUpdate(add) => format!("in a terminal, `{add}` offers to update it"),
            Hint::Rename(m) => format!("rename it: hc machine rename {m} <name>"),
            Hint::CopiedCore => {
                "on the copy, stop hc and delete its core.json in hc's state folder, then add it again".into()
            }
            Hint::InstallYourself => "install hc there yourself".into(),
            Hint::Terminals => "see `hc ls --all`".into(),
            Hint::Read(t) => Cli::Hc.read(t),
            Hint::ReadWhatItLeft(t) => format!("read what it left: hc read {t}"),
            Hint::ReadWithoutSince(t) => format!("read it without since: hc read {t}"),
            Hint::ReadBeforeTyping(t) => {
                format!("typing would answer its dialog; read its screen first (hc read {t}), or --force")
            }
            Hint::ReadThenRetry(t) => format!("nothing was typed; check hc read {t}, then retry"),
            Hint::ReadThenSend(t) => format!("check its screen (hc read {t}), then hc send {t}"),
            Hint::Kill(t) => format!("kill it first: hc kill {t}"),
            Hint::Framed => "send hello with framed: true first, or use `hc attach`".into(),
            Hint::NoFile => "check the path, or hc exec ls".into(),
            Hint::NotText => "for bytes: hc exec cat".into(),
            Hint::Templates => "see hc templates".into(),
            Hint::Schema => "see `hc schema`".into(),
            Hint::UpdatedWithApp => "it is updated with the app that ships it, or with hc update --from".into(),
            Hint::RestartServer => {
                "run hc server restart on this machine, then retry; see holder.log and core.log in the state directory"
                    .into()
            }
            Hint::RetryThenRestart => {
                "retry; if it keeps failing, run hc server restart on this machine and check holder.log".into()
            }
            Hint::LostCore(t) => format!("[lost the core; it keeps {t} running: hc attach {t}]"),
            Hint::OutputCut(t, n) => format!("[hc] earlier output cut: hc read {t} --lines {n}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every() -> Vec<(Hint<'static>, &'static str, &'static str)> {
        let login = if cfg!(windows) {
            "set up its SSH keys, then: hc machine login mini"
        } else {
            "in a terminal: hc machine login mini"
        };
        vec![
            (
                Hint::ReadBeforeRetry,
                "it may still have been typed; check with hc read before retrying",
                "it may still have been typed; check with zen pane read before retrying",
            ),
            (
                Hint::BusyOrStuck,
                "it may be busy or stuck; hc machine ls shows its line",
                "it may be busy or stuck; Settings > Machines shows its state",
            ),
            (Hint::Login("mini"), login, "log in to mini in Settings > Machines"),
            (Hint::Update("mini"), "hc machine update mini", "update mini in Settings > Machines"),
            (Hint::ComesBack, "hc machine ls shows when it comes back", "Settings > Machines shows when it comes back"),
            (
                Hint::NoMachines,
                "no machines yet: hc machine add <ssh-target>",
                "no machines yet: add one in Settings > Machines",
            ),
            (
                Hint::AddToInstall("hc machine add mini"),
                "in a terminal, `hc machine add mini` offers to copy this hc there",
                "add it in Settings > Machines, which offers to copy the server there",
            ),
            (
                Hint::AddToLogin("hc machine add mini"),
                "run `hc machine add mini` in a terminal",
                "add it in Settings > Machines, which asks for the login",
            ),
            (
                Hint::AddToUpdate("hc machine add mini"),
                "in a terminal, `hc machine add mini` offers to update it",
                "add it in Settings > Machines, which offers to update it",
            ),
            (Hint::Rename("mini"), "rename it: hc machine rename mini <name>", "rename mini in Settings > Machines"),
            (
                Hint::CopiedCore,
                "on the copy, stop hc and delete its core.json in hc's state folder, then add it again",
                "on the copy, stop the server and delete its core.json in its state folder, then add it again",
            ),
            (Hint::InstallYourself, "install hc there yourself", "install the server there yourself"),
            (Hint::Terminals, "see `hc ls --all`", "see `zen list`"),
            (Hint::Read("t1"), "hc read t1", "zen pane read --pane t1"),
            (Hint::ReadWhatItLeft("t1"), "read what it left: hc read t1", "read what it left: zen pane read --pane t1"),
            (
                Hint::ReadWithoutSince("t1"),
                "read it without since: hc read t1",
                "read it without --since-task: zen pane read --pane t1",
            ),
            (
                Hint::ReadBeforeTyping("t1"),
                "typing would answer its dialog; read its screen first (hc read t1), or --force",
                "typing would answer its dialog; read its screen first (zen pane read --pane t1), or --force",
            ),
            (
                Hint::ReadThenRetry("t1"),
                "nothing was typed; check hc read t1, then retry",
                "nothing was typed; check zen pane read --pane t1, then retry",
            ),
            (
                Hint::ReadThenSend("t1"),
                "check its screen (hc read t1), then hc send t1",
                "check its screen (zen pane read --pane t1), then zen pane send --pane t1 --enter",
            ),
            (Hint::Kill("t1"), "kill it first: hc kill t1", "stop it first: zen pane close --force t1"),
            (
                Hint::Framed,
                "send hello with framed: true first, or use `hc attach`",
                "send hello with framed: true first",
            ),
            (Hint::NoFile, "check the path, or hc exec ls", "check the path"),
            (Hint::NotText, "for bytes: hc exec cat", "it can be read only as bytes"),
            (Hint::Templates, "see hc templates", "fix the template file"),
            (Hint::Schema, "see `hc schema`", "see the server's schema"),
            (
                Hint::UpdatedWithApp,
                "it is updated with the app that ships it, or with hc update --from",
                "it is updated with the app that ships it",
            ),
            (
                Hint::RestartServer,
                "run hc server restart on this machine, then retry; see holder.log and core.log in the state directory",
                "retry; see holder.log and core.log in the server's state directory",
            ),
            (
                Hint::RetryThenRestart,
                "retry; if it keeps failing, run hc server restart on this machine and check holder.log",
                "retry; if it keeps failing, check holder.log in the server's state directory",
            ),
            (
                Hint::LostCore("t1"),
                "[lost the core; it keeps t1 running: hc attach t1]",
                "[lost the core; it keeps t1 running]",
            ),
            (
                Hint::OutputCut("t1", 400),
                "[hc] earlier output cut: hc read t1 --lines 400",
                "[zen] earlier output cut: zen pane read --pane t1 --lines 400",
            ),
        ]
    }

    #[test]
    fn a_zenterm_build_names_zen_or_settings_and_an_upstream_build_names_hc_as_before() {
        for (hint, hc, zen) in every() {
            assert_eq!(hint.text(Cli::Hc), hc, "an upstream build keeps hc's words");
            let said = hint.text(Cli::Zen);
            assert_eq!(said, zen);
            assert!(!said.split(|c: char| !c.is_alphanumeric()).any(|w| w == "hc"), "{said}");
        }
    }

    #[test]
    fn this_build_says_the_hints_of_its_agent_cli() {
        let cli = crate::brand::AGENT_CLI;
        assert!(Hint::Read("t1").say().starts_with(&format!("{cli} ")), "{}", Hint::Read("t1").say());
    }
}
