//! The names a build is installed and signed under, fixed at build time so a
//! repackaged build never claims the upstream bundle's identity.

macro_rules! setting {
    ($var:literal, $default:literal) => {
        match option_env!($var) {
            Some(value) => value,
            None => $default,
        }
    };
}

/// The macOS bundle identifier, also the code-signing identifier.
pub const BUNDLE_ID: &str = setting!("HC_BUNDLE_ID", "dev.herdr.core");
/// The bundle's name: `<BUNDLE_NAME>.app`.
pub const BUNDLE_NAME: &str = setting!("HC_BUNDLE_NAME", "Herdr Core");
/// The executable inside the bundle and on PATH.
pub const EXECUTABLE: &str = setting!("HC_EXECUTABLE", "herdr-core");
/// The Developer ID team a non-ad-hoc build must be signed by.
pub const TEAM_ID: &str = setting!("HC_TEAM_ID", "2W9652Q7QR");

/// The Mac app that carries this server as its login item, as `<name>.app`; empty: none.
pub const HOST_APP: &str = setting!("HC_HOST_APP", "");
/// Inside that app, the folder holding ghostty's `shell-integration/`.
pub const HOST_INTEGRATION: &str = setting!("HC_HOST_INTEGRATION", "");

/// The host app's config, under the config home beside ours, holding `keep-awake-battery-stop`; empty: none.
pub const HOST_CONFIG: &str = setting!("HC_HOST_CONFIG", "");

/// The commit this build was made from, as `scripts/zenterm-server` stamps it.
pub fn build() -> Option<String> {
    Some(setting!("HC_BUILD", "")).filter(|b| !b.is_empty()).map(String::from)
}

/// The folder name for state, config, sockets and installed bundles.
pub const DATA_DIR: &str = setting!("HC_DATA_DIR", "herdr-core");

/// Scrollback kept per live terminal, in MB, when the config sets no `history_mb`.
pub const HISTORY_MB: &str = setting!("HC_HISTORY_MB", "5");

/// The short command linked beside the executable when none exists; empty links none.
pub const ALIAS: &str = setting!("HC_ALIAS", "hc");

/// The CLI agents answer with, named in message tags and notes: `hc` or `zen`.
pub const AGENT_CLI: &str = setting!("HC_AGENT_CLI", "hc");
const _: () = assert!(matches!(AGENT_CLI.as_bytes(), b"hc" | b"zen"), "HC_AGENT_CLI is hc or zen");

/// [`AGENT_CLI`] as a value, so a test can build either CLI's words.
#[derive(Clone, Copy)]
pub enum Cli {
    Hc,
    Zen,
}

impl Cli {
    /// The CLI this build was made for.
    pub fn of_build() -> Cli {
        match AGENT_CLI {
            "zen" => Cli::Zen,
            _ => Cli::Hc,
        }
    }

    /// The command name, also the message tag.
    pub fn tag(self) -> &'static str {
        match self {
            Cli::Hc => "hc",
            Cli::Zen => "zen",
        }
    }

    /// The command that reads terminal `address`.
    pub fn read(self, address: &str) -> String {
        match self {
            Cli::Hc => format!("hc read {address}"),
            Cli::Zen => format!("zen pane read --pane {address}"),
        }
    }
}

/// Where released builds are downloaded from; empty means this build never downloads one.
pub const RELEASES_URL: &str = setting!("HC_RELEASES_URL", "https://releases.herdr.dev");

/// `<BUNDLE_NAME>.app`.
pub fn app() -> String {
    format!("{BUNDLE_NAME}.app")
}

/// `<BUNDLE_NAME>.app/Contents/MacOS/<EXECUTABLE>`: where a bundled executable sits.
pub fn bundled_executable() -> String {
    format!("{BUNDLE_NAME}.app/Contents/MacOS/{EXECUTABLE}")
}
