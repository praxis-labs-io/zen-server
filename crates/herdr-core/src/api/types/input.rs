//! Params and results of typing into a terminal and waiting on it.

use super::*;

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct SendParams {
    /// The terminal: `t7`, a name, or `machine/t7`.
    pub terminal: String,
    /// Pasted, then submitted with Enter unless `enter` is false.
    pub text: String,
    /// Press Enter after the paste (the default). With `false`, only paste: a
    /// program without bracketed paste still reads each newline as Enter.
    #[arg(
        long = "no-enter",
        action = clap::ArgAction::SetFalse,
        default_value_t = true,
        help = "Only paste it: press no key. A newline still ends a line where the program takes no bracketed paste"
    )]
    #[serde(default = "submits")]
    pub enter: bool,
    /// Type even if the program is blocked (it may answer its dialog).
    #[arg(long)]
    #[serde(default)]
    pub force: bool,
    /// Only type if the status is exactly this.
    #[arg(long = "if", value_name = "STATUS")]
    #[serde(rename = "if")]
    pub only_if: Option<IdleOrWorking>,
    /// Then wait for the turn this send started.
    #[arg(long)]
    #[serde(default)]
    pub wait: bool,
    /// With wait: seconds before it checks in (default: config, else 180).
    #[arg(long, value_parser = cli_seconds)]
    pub timeout: Option<f64>,
    /// When a person holds the program's prompt (a draft, recent keys, or a send
    /// already held for them): answer `queued` at once and type it once they send
    /// or clear their draft. A child's send to its blocked parent waits out the
    /// block; any other is dropped after 10 minutes blocked. With wait, answers
    /// once its turn ends instead.
    #[arg(long)]
    #[serde(default)]
    pub queue: bool,
    /// With queue: a key that sets the person's draft aside (the agent puts it
    /// back), pressed once the draft wait has passed. Without it, a held send
    /// waits for the person.
    #[arg(long, requires = "queue", value_name = "KEY")]
    pub set_aside: Option<String>,
    /// Who is sending (`HC_TERMINAL_ID`, else the calling process's parent), so a
    /// bare wait from the same caller waits for this send's turn.
    #[arg(skip)]
    pub caller: Option<String>,
    /// The caller's name or template, when its server forwards the call from
    /// another machine, where this core has no record of the caller.
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_name: Option<String>,
    /// What lets a caller on another machine send here, checked again as the text is typed.
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    pub(crate) grant: Option<crate::remote::Grant>,
}

fn submits() -> bool {
    true
}

#[derive(Serialize, JsonSchema)]
pub struct SendResult {
    /// The program's status word when the text went in (null: it never said).
    pub status: Option<String>,
    /// The turn when the text went in.
    pub turn: u64,
    /// Whether it went `working` within a few seconds; null when it doesn't
    /// report status, so nobody can tell, or when nothing was submitted.
    pub started: Option<bool>,
    /// With `wait`: how that turn ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<crate::wait::WaitResult>,
    /// With `queue`: held for a person and not typed yet (status and turn are now's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued: Option<bool>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct WaitParams {
    /// The terminal; with `children`, whose children (default: the caller).
    pub terminal: Option<String>,
    /// Wait on children instead: all = until none is working, any = next news or a message to you.
    ///
    /// `all`: until none of the children is working (one that hasn't reported
    /// yet counts as working). `any`: the parent's unseen news (a turn ended, it
    /// blocked, it came to rest after a block, it hit an error, it exited), else the
    /// next child to stop working; for the parent itself, also a message typed into it
    /// while it worked (reason `message`).
    /// A child with a sent launch task counts as working until its turn advances
    /// past delivery, or it reports done, blocked, error, or exits. Startup idle
    /// does not complete that task in either mode. Without a launch task, idle
    /// still counts as stopped.
    #[arg(long)]
    pub children: Option<Children>,
    /// For programs, not agents: end when output printed after the wait started
    /// contains this text (plain text, escape sequences stripped). Blocked,
    /// error or exit end it too.
    #[arg(long)]
    pub output: Option<String>,
    /// With `output`: also match what the program printed before the wait
    /// started, as `terminal.run` does. A run there uses it to wait again after a lost line.
    #[arg(skip)]
    #[serde(default)]
    pub from_start: bool,
    /// Also end when anyone messages you, not only this terminal (reason `message`).
    ///
    /// For an agent that reads a message only once the command it runs has ended. A wait on a terminal
    /// on another machine does not see messages to a caller here. A wait on `children` always ends on one.
    #[arg(long)]
    #[serde(default)]
    pub any_message: bool,
    /// Seconds before it checks in (default: config `wait_timeout`, else 180).
    #[arg(long, value_parser = cli_seconds)]
    pub timeout: Option<f64>,
    /// See `terminal.send`.
    #[arg(skip)]
    pub caller: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct KeysParams {
    /// The terminal: `t7`, a name, or `machine/t7`.
    pub terminal: String,
    #[arg(skip)]
    pub caller: Option<String>,
    /// Key names: enter, esc, tab, up, ctrl+c, alt+x, f5, a, ...
    #[arg(required = true)]
    pub keys: Vec<String>,
    /// Press them even if the program is blocked (they may answer its dialog).
    #[arg(long)]
    #[serde(default)]
    pub force: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct KeysResult {
    pub status: Option<String>,
    pub turn: u64,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct InterruptParams {
    /// The terminal: `t7`, a name, or `machine/t7`.
    #[arg(default_value = "", hide_default_value = true)]
    pub terminal: String,
    /// Who interrupts it: a parent gets no note of the exit its interrupt causes.
    #[arg(skip)]
    pub caller: Option<String>,
    /// Seconds to watch for an effect (default 10).
    #[arg(long, value_parser = cli_seconds)]
    pub timeout: Option<f64>,
}

#[derive(Serialize, JsonSchema)]
pub struct InterruptResult {
    /// stopped (left working, or a shell got its prompt back), exited,
    /// still_working (no change in time), or unknown (it doesn't report status).
    pub outcome: String,
    /// The key sent: esc for programs that report status, else ctrl+c.
    pub key: String,
}
