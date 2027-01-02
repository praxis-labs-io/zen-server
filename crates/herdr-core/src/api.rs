// Modified by Praxis Labs.
//! The method table: every method's description, errors and handler. Its
//! params and results are in `api/types.rs`; `run`, the waits, typing and
//! machines have their own files.

use crate::holder_proto as proto;
use crate::rpc::{RpcError, methods};
use crate::runtime::{Core, now_ms};
use crate::terminals::{NewTerminal, Public, Terminal, UserEnd};
use crate::wait::{WaitResult, WaitSpec};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

pub const GENERATION: u32 = 1;
pub const FEATURES: &[&str] = &[
    "framed",
    "attach",
    "events",
    "status",
    "shell",
    "resize_notifications",
    "size_owner",
    "automatic_input",
    "restart_environment",
    "put_chunks",
    "machine_events",
    "quiet_loss",
    "paste",
    "run_output",
    "queue",
    "held_input",
    "folder_forward_ports",
    crate::remote::folders::FEATURE,
    "queued_report_receipt",
];
pub const FINISHED_LINES: usize = 1000;
/// Terminal identity variables replaced by the core's defaults unless explicitly overridden.
pub const IDENTITY_VARS: &[&str] = &["TERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "COLORTERM"];

mod app;
mod awake;
mod doc;
mod forward;
mod put;
mod run;
mod serve;
mod types;
pub use app::{APP_CALL_TIMEOUT, AppCallParams, AppCallResult, AppRegisterParams, app_call_timeout, app_request};
use app::{app_call, app_register};
use awake::*;
use doc::*;
use forward::*;
use input::*;
use machine::*;
use put::*;
pub use put::{begin_read, forget_puts};
use serve::{FolderForwardPortsParams, folder_forward_ports, folder_serve, folder_stop, folder_watch};
pub use serve::{FolderParams, ServeResult, StopServingResult, WATCH_TIMEOUT, WatchParams, WatchResult};
mod input;
pub(crate) use input::send_with_receipt;
mod machine;
mod waiting;
use run::*;
pub(crate) use run::{child_env, not_stopping, tail, terminal_env, terminal_identity};
pub use types::*;
use waiting::*;

/// The whole API as an OpenRPC document, generated from the method table.
pub fn openrpc() -> serde_json::Value {
    let (methods, defs) = discover();
    crate::rpc::openrpc(methods, defs, &version(), GENERATION)
}

/// One call: the core plus the connection it came on.
pub struct Call<'a> {
    pub core: &'a Arc<Core>,
    /// The framed connection, if any.
    pub conn: Option<&'a Arc<crate::wire::Conn>>,
    /// Where a plain connection receives its subscription.
    pub plain: Option<&'a std::sync::Mutex<Option<PlainSub>>>,
}

impl std::ops::Deref for Call<'_> {
    type Target = Arc<Core>;
    fn deref(&self) -> &Arc<Core> {
        self.core
    }
}

type Ctx<'a> = &'a Call<'a>;

methods! { Ctx<'_>;
    "hello" => hello, HelloParams => HelloResult,
        "Handshake: protocol generation, core identity, methods and features. `framed: true` switches the connection to framed mode.",
        errors ["unsupported_generation"];
    "server.status" => server_status, Empty => StatusResult,
        "This core's identity, version, pid, uptime, holder and terminal counts.",
        errors [];
    "server.stop" => server_stop, Empty => StopResult,
        "Stop the core and its programs. Kept terminals remain pending and get new shells when the core next starts.",
        errors [];
    "server.restart" => server_restart, RestartParams => StopResult,
        "Planned restart (e.g. after an update): screens are saved, programs keep running, the next core adopts them.",
        errors ["invalid_params"];
    "terminal.run" => terminal_run, RunParams => RunResult,
        "Start a program in a new terminal; or, when argv[0] names a template, start its command and send its body plus the rest of argv as the first message once the agent is ready. Returns once it runs (and the first message is sent or not).",
        errors ["invalid_params", "name_taken", "spawn_failed", "unavailable", "invalid_template", "not_found", "machine_unknown", "config"];
    "templates.list" => templates_list, Empty => TemplatesResult,
        "Templates by name and description, so you can pick a role without knowing its command.",
        errors [];
    "terminal.list" => terminal_list, ListParams => ListResult,
        "Live terminals (all with `all`), optionally filtered by labels.",
        errors [];
    "terminal.get" => terminal_get, TerminalParams => Public,
        "One terminal's facts, live or finished.",
        errors ["not_found", "machine_unknown"];
    "terminal.kill" => terminal_kill, KillParams => Public,
        "End the program: hangup, then terminate, then kill. Returns the observed result. `by_user`: a person closed it, so its end records `ended_by_user: close`.",
        errors ["not_found", "machine_unknown", "unavailable"];
    "terminal.user_quit" => terminal_user_quit, TerminalParams => Public,
        "A person quit the app this terminal's program launched: an end within 10 seconds records `ended_by_user: quit`, unless a close came first.",
        errors ["not_found", "machine_unknown", "finished", "unavailable"];
    "terminal.rm" => terminal_rm, TerminalParams => RemoveResult,
        "Remove a finished terminal.",
        errors ["not_found", "machine_unknown", "live", "unavailable"];
    "terminal.keep" => terminal_keep, KeepParams => Public,
        "Set whether a live terminal restarts as a shell after loss, including death by signal without an exit code. Exit with a code and explicit kill close it. Recovery runs on every OS after a grace delay, except while the core stops/restarts or Windows reports session shutdown. Streams end on loss; reattach after restarted.", errors ["not_found", "invalid_params", "unavailable"];
    "terminal.outlive_parent" => terminal_outlive_parent, TerminalParams => Public,
        "Let a live terminal keep running when its parent's program ends, as `terminal.run` with `outlive_parent` does. It keeps its parent, which still gets notes about it. `terminal.end_with_parent` sets it back; a terminal that already outlives its parent gets the same answer. Works after the parent ended too, until the core starts ending this terminal; from then on it is refused.",
        errors ["not_found", "machine_unknown", "finished", "unavailable"];
    "terminal.end_with_parent" => terminal_end_with_parent, EndWithParentParams => Public,
        "End a live terminal when its parent's program ends, as `terminal.run` does without `outlive_parent`. The reverse of `terminal.outlive_parent`; a terminal that already ends with its parent gets the same answer. Refused `unavailable` when it has no parent, when its parent has ended, when its parent's machine cannot be asked, and once the core starts ending this terminal.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "cancelled"];
    "terminal.label" => terminal_label, LabelParams => Public,
        "Set or remove labels (free-form `key=value`, never interpreted).",
        errors ["not_found", "machine_unknown", "invalid_params", "unavailable"];
    "terminal.read" => terminal_read, ReadParams => ReadResult,
        "The screen plus `lines` of history as text, live or finished.",
        errors ["not_found", "machine_unknown"];
    "terminal.attach" => terminal_attach, AttachParams => AttachResult,
        "Open a raw stream to a live terminal on this framed connection (see `hello` with `framed`). Loss ends the stream even when kept; reattach after the restarted event.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "needs_framed"];
    "terminal.send" => terminal_send, SendParams => SendResult,
        "Paste text and press Enter after a person sends or clears their draft (at most 60 s since their last key), otherwise after ~3 s of quiet. Keys pressed during delivery are held, then delivered. With `enter: false`, only pastes. Refuses a blocked program unless `force`, or it asks a question and the caller is its parent. With `queue`, a send held for a person answers `queued` at once and goes in later; with `wait` too, one that never goes in fails `dropped`.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "blocked", "status_mismatch", "invalid_params", "config", "cancelled", "dropped"];
    "terminal.wait" => terminal_wait, WaitParams => crate::wait::WaitResult,
        "Wait until the program is not working (any word but working, or it exited/was lost); already not working returns at once. A program that never reported status is working until it exits. After a send from the same caller, waits for the turn that send started. A message from that terminal to the caller also ends it: ended false, reason message; one from anyone else leaves it open. With children, a message from anyone ends it, from = sender. A timeout is a check-in: ended false, current status.",
        errors ["not_found", "machine_unknown", "invalid_params", "needs_target", "config", "unavailable"];
    "terminal.keys" => terminal_keys, KeysParams => KeysResult,
        "Press named keys, encoded for the program's current keyboard modes, after ~3 s of quiet. Does not wait for an unsent draft. Refuses a blocked program as `terminal.send` does.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "blocked", "invalid_params"];
    "terminal.interrupt" => terminal_interrupt, InterruptParams => InterruptResult,
        "Press the stop key (esc if it reports status, else ctrl+c), then report what was observed. Never escalates.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "invalid_params"];
    "terminal.put" => terminal_put, PutParams => PutResult,
        "Write bytes to a file beside a live terminal, on its machine, for its program to read (a pasted image). Lands in a folder of its own, removed with the terminal; the name is kept (a suffix when taken). On a direct route with chunk support, the timeout applies to each piece. A core sending the whole file to a relay applies its machine timeout to that call. Types nothing: paste the path yourself.",
        errors ["not_found", "machine_unknown", "finished", "invalid_params", "unavailable", "internal"];
    "terminal.put_begin" => terminal_put_begin, PutBeginParams => PutBeginResult,
        "Between cores: begin a put that comes in pieces, so a big file never holds up a line. The file appears only once finished.",
        errors ["not_found", "finished", "invalid_params", "unavailable", "internal", "needs_framed"];
    "terminal.put_chunk" => terminal_put_chunk, PutPieceParams => PutPieceResult,
        "Between cores: the next piece of a put, at exactly the offset received so far. Answers once written.",
        errors ["not_found", "finished", "invalid_params", "internal", "needs_framed"];
    "terminal.put_finish" => terminal_put_finish, PutTransferParams => PutResult,
        "Between cores: the put is whole: the file lands as terminal.put lands it, never replacing another.",
        errors ["not_found", "finished", "invalid_params", "internal", "needs_framed"];
    "terminal.put_abort" => terminal_put_abort, PutTransferParams => Empty,
        "Between cores: give up a put; what came is removed. Also happens when its connection or terminal goes.",
        errors ["invalid_params", "unavailable", "needs_framed"];
    "machine.exec" => machine_exec, ExecParams => ExecResult,
        "Run one program here or on a machine (`on`) without a terminal; return its exit code and exactly what it wrote (base64). `argv` runs as given, `line` in that machine's shell. Everything it started ends with it: at its exit, at `timeout` (default 60 s), or when the caller goes away. A nonzero exit or a timeout is a result, not an error.",
        errors ["invalid_params", "spawn_failed", "machine_unknown", "unavailable", "needs_update"];
    "file.read" => file_read, FileReadParams => FileReadResult,
        "Read a text file here or on a machine (`on`): lines from `offset`, at most `limit` and 8 MB, and how many it has.",
        errors ["invalid_params", "not_found", "not_text", "io", "machine_unknown", "unavailable", "needs_update"];
    "file.write" => file_write, FileWriteParams => FileResult,
        "Write a file here or on a machine (`on`), making missing folders. Swapped in whole: a reader sees old or new, never half. An existing file keeps its mode; a symlink is followed.",
        errors ["invalid_params", "io", "machine_unknown", "unavailable", "needs_update"];
    "file.edit" => file_edit, FileEditParams => FileResult,
        "Edit a text file here or on a machine (`on`): each `old` must be found exactly once in the file as it was, edits must not overlap; all are made or none. Written like file.write.",
        errors ["invalid_params", "edit_failed", "not_found", "not_text", "io", "machine_unknown", "unavailable", "needs_update"];
    "folder.serve" => folder_serve, FolderParams => ServeResult,
        "Serve a folder's files over http on 127.0.0.1 here or on a machine (`on`), so a page opened from a file has a real origin. A request must name the URL's token and a loopback Host, and reaches nothing above the folder, symlinks included; any other answers 404. Serving a folder already served answers its URL again. A framed client holds a folder until its connection closes. On another machine that supports remote folder leases, the folder also stops when the owner's server cannot confirm the connection for 15 seconds. Plain calls and relays without lease support hold a folder until explicitly stopped.",
        errors ["invalid_params", "not_found", "io", "machine_unknown", "unavailable", "needs_update"];
    "folder.stop" => folder_stop, FolderParams => StopServingResult,
        "Stop serving a folder here or on a machine (`on`), closing its port.",
        errors ["invalid_params", "not_found", "machine_unknown", "unavailable", "needs_update"];
    "folder.watch" => folder_watch, WatchParams => WatchResult,
        "Wait for a served folder's files to change, here or on a machine (`on`): answers the folder's stamp, at once without `since`, else once the files differ from that stamp and a burst of writes has settled, or unchanged at `timeout`. A replacement at the same path changes the stamp once the folder is available again. Polls every 200 ms; hidden entries and those past the first 5,000 are not watched. A folder stopped meanwhile answers not_found.",
        errors ["invalid_params", "not_found", "io", "machine_unknown", "unavailable", "needs_update"];
    "folder.forward_ports" => folder_forward_ports, FolderForwardPortsParams => Empty,
        "Between cores: replace this relay's registered Host ports for served folders until the relay closes.",
        errors ["denied", "invalid_params", "unavailable"];
    "app.register" => app_register, AppRegisterParams => Empty,
        "The host app says where it takes control calls: an absolute socket path, kept across restarts.",
        errors ["invalid_params", "io"];
    "app.call" => app_call, AppCallParams => AppCallResult,
        "Relay one request to the host app here, or on a machine or a core that dialed in (`on`), with its caller replaced by the terminal `caller` names. Answers the app's reply line as it wrote it. A call from a machine names its caller as that machine's terminal.",
        errors ["invalid_params", "unavailable", "timeout", "machine_unknown", "needs_update"];
    "doc.get" => doc_get, DocGetParams => DocGetResult,
        "Read an opaque JSON document and its version (zero when never written). Optional on selects another machine.",
        errors ["invalid_params", "machine_unknown", "unavailable", "needs_update"];
    "doc.set" => doc_set, DocSetParams => DocSetResult,
        "Write an opaque JSON document (at most 1 MiB) if its version still matches. Null deletes the value but retains its version. Persists atomically and emits a doc event.",
        errors ["invalid_params", "conflict", "internal", "machine_unknown", "unavailable", "needs_update"];
    "awake.on" => awake_on, AwakeOnParams => AwakeStatus,
        "Hold this machine awake from idle sleep, never the display, while the terminal is live: until `awake.off`, its end, `duration`, or the battery falling below the stop. Again replaces its hold. A kept terminal keeps it while it waits for a new shell. Refused below the stop on battery, and on any machine but a Mac.",
        errors ["not_found", "machine_unknown", "finished", "invalid_params", "refused", "unavailable"];
    "awake.off" => awake_off, AwakeOffParams => AwakeStatus,
        "End the terminal's hold, or with no terminal every hold on the machine (`on`). A terminal with no hold gets the same answer.",
        errors ["not_found", "machine_unknown", "invalid_params", "internal", "unavailable"];
    "awake.status" => awake_status, AwakeStatusParams => AwakeStatus,
        "What holds the machine (`on`) awake, in terminal order, and its battery stop.",
        errors ["machine_unknown", "unavailable"];
    "events.subscribe" => events_subscribe, SubscribeParams => SubscribeResult,
        "Snapshot of matching terminals and, unfiltered, added machines, then every matching fact change in order (created, lost, restarted, keep, die_with_parent, finished, removed, status, turn, title, labels, size, awake, doc, machine) as `event` notifications, `heartbeat` every 15 s, and `missed` + fresh snapshot for a subscriber that fell behind. Document-only subscriptions receive empty terminal snapshots.",
        errors ["not_found", "machine_unknown"];
    "machine.add" => machine_add, MachineAddParams => crate::machines::Machine,
        "Add another machine: dial it over ssh, check that hc answers there, and keep it under a name.",
        errors ["invalid_params", "name_taken", "already_added", "unreachable", "hc_missing", "incompatible"];
    "machine.list" => machine_list, Empty => MachineListResult,
        "The machines this core has added.",
        errors [];
    "machine.connect" => machine_connect, MachineParams => crate::remote::MachineView,
        "Dial a machine now instead of at its next retry (after a login), and report its line.",
        errors ["machine_unknown"];
    "machine.rename" => machine_rename, MachineRenameParams => crate::machines::Machine,
        "Give a machine a new name here. Only this core's name for it changes.",
        errors ["invalid_params", "name_taken", "machine_unknown"];
    "machine.rm" => machine_rm, MachineParams => RemoveResult,
        "Forget a machine. Its terminals keep running there.",
        errors ["machine_unknown", "forward_failed"];
    "machine.forward" => machine_forward, ForwardParams => ForwardResult,
        "Carry a loopback port on a machine (`host`, `port`) to this machine's localhost, over its shared ssh login, opening one that asks nothing (keys or an agent) when none is up. Keeps the port when it is free here, else picks one. A repeat answers the same port while the login lasts; after it ends, adds the forward again.",
        errors ["invalid_params", "machine_unknown", "no_login", "needs_login", "unreachable", "forward_failed"];
    "machine.unforward" => machine_unforward, ForwardParams => UnforwardResult,
        "End the forward machine.forward added for `host` and `port` on a machine.",
        errors ["machine_unknown", "forward_failed"];
    "rpc.discover" => rpc_discover, Empty => serde_json::Value,
        "The whole API as an OpenRPC document: every method with its params, result and errors in JSON Schema.",
        errors [];
}

fn version() -> String {
    env!("CARGO_PKG_VERSION").into()
}

fn resolve(core: &Core, address: &str) -> Result<u32, RpcError> {
    let local = crate::addr::local(address, &core.info.id, &core.info.name)?;
    core.lock().reg.resolve(local)
}

fn public(core: &Core, id: u32) -> Result<Public, RpcError> {
    let t = record(core, id)?;
    Ok(Public::new(&core.lock(), t))
}

fn record(core: &Core, id: u32) -> Result<Terminal, RpcError> {
    core.lock().reg.terminals.get(&id).cloned().ok_or_else(|| {
        let mut err = RpcError::new(
            "not_found",
            format!("{} was removed", crate::terminals::address(id)),
            crate::hints::Hint::Terminals.say(),
        );
        err.removed = true;
        err
    })
}

async fn hello(core: Ctx<'_>, p: HelloParams) -> Result<HelloResult, RpcError> {
    if let Some(g) = p.generation.filter(|g| *g != GENERATION) {
        return Err(RpcError::new(
            "unsupported_generation",
            format!("protocol generation {g} not supported"),
            format!("this core speaks generation {GENERATION}"),
        ));
    }
    let (keeps_running_after_logout, logout_linger_user) = crate::platform::logout_linger();
    Ok(HelloResult {
        generation: GENERATION,
        version: version(),
        build: crate::brand::build(),
        core: core.info.clone(),
        framed: p.framed,
        methods: METHOD_NAMES.iter().map(|m| m.to_string()).collect(),
        features: FEATURES.iter().map(|f| f.to_string()).collect(),
        login_session: core.login_session,
        keeps_running_after_logout,
        logout_linger_user,
        facts: crate::machines::MachineFacts::here(&core.paths.config),
    })
}

async fn server_status(core: Ctx<'_>, _: Empty) -> Result<StatusResult, RpcError> {
    let (keeps_running_after_logout, logout_linger_user) = crate::platform::logout_linger();
    let st = core.lock();
    let live = st.reg.terminals.values().filter(|t| t.is_live()).count();
    let holders: Vec<HolderInfo> = st
        .holders
        .iter()
        .map(|l| HolderInfo {
            pid: l.pid,
            instance: l.instance.clone(),
            current: l.current,
            terminals: st
                .reg
                .terminals
                .values()
                .filter(|t| t.is_live() && t.holder.as_ref() == Some(&l.instance))
                .count(),
        })
        .collect();
    Ok(StatusResult {
        core: core.info.clone(),
        version: version(),
        build: crate::brand::build(),
        pid: std::process::id(),
        uptime_ms: core.started.elapsed().as_millis() as u64,
        holder: holders.iter().find(|h| h.current).cloned(),
        holders,
        live,
        finished: st.reg.terminals.len() - live,
        installed_by: crate::client::installed_by().map(String::from),
        keeps_running_after_logout,
        logout_linger_user,
        facts: crate::machines::MachineFacts::here(&core.paths.config),
    })
}

async fn server_stop(core: Ctx<'_>, _: Empty) -> Result<StopResult, RpcError> {
    if core.restart.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(RpcError::new("unavailable", "the core is restarting", "run it again once it has restarted"));
    }
    crate::restart::discard(&core.paths);
    if let Err(e) = core.shutdown().await {
        crate::log::line(format_args!("core: shutdown registry flush failed: {}", e.message));
    }
    Ok(StopResult { stopped: true })
}

async fn server_restart(core: Ctx<'_>, p: RestartParams) -> Result<StopResult, RpcError> {
    crate::restart::prepare(core, p.environment).map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidInput {
            RpcError::invalid_params(e.to_string())
        } else {
            RpcError::internal(e.to_string())
        }
    })?;
    Ok(StopResult { stopped: true })
}

async fn templates_list(core: Ctx<'_>, _: Empty) -> Result<TemplatesResult, RpcError> {
    Ok(TemplatesResult { templates: crate::templates::list(&core.paths) })
}

async fn terminal_list(core: Ctx<'_>, p: ListParams) -> Result<ListResult, RpcError> {
    // Asked from another machine: only ours. Two machines that added each
    // other would otherwise ask each other back until the timeout.
    let afar = from_afar(core);
    let (mut terminals, mut hidden_finished, machines) = {
        let mut st = core.lock();
        core.prune(&mut st);
        let matching: Vec<&Terminal> = st
            .reg
            .terminals
            .values()
            .filter(|t| p.labels.iter().all(|Label(k, v)| t.labels.get(k) == Some(v)))
            .collect();
        let hidden = if p.all { 0 } else { matching.iter().filter(|t| !t.is_live()).count() };
        let terminals: Vec<serde_json::Value> = matching
            .into_iter()
            .filter(|t| p.all || t.is_live())
            .cloned()
            .map(|t| json!(Public::new(&st, t)))
            .collect();
        let machines = if afar { Vec::new() } else { st.machines.clone() };
        (terminals, hidden, machines)
    };
    // Each machine at once, each given a moment: a slow one never holds up the list.
    let asks: Vec<_> = machines
        .iter()
        .map(|m| {
            let (core, m, params) = (core.core.clone(), m.clone(), serde_json::to_value(&p).unwrap_or_default());
            tokio::spawn(async move {
                let ask = crate::remote::forward(&core, &m, "terminal.list", params);
                tokio::time::timeout(Duration::from_secs(3), ask).await.ok().and_then(Result::ok)
            })
        })
        .collect();
    for ask in asks {
        if let Ok(Some(r)) = ask.await {
            terminals.extend(r["terminals"].as_array().cloned().unwrap_or_default());
            hidden_finished += r["hidden_finished"].as_u64().unwrap_or(0) as usize;
        }
    }
    let machines = {
        let st = core.lock();
        machines.iter().map(|m| crate::remote::view(&st, m)).collect()
    };
    core.flush_observed().await?;
    Ok(ListResult { terminals, hidden_finished, machines })
}

async fn terminal_get(core: Ctx<'_>, p: TerminalParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    core.saw(p.caller.as_deref(), id);
    let result = public(core, id);
    core.flush_observed().await?;
    result
}

async fn terminal_kill(core: Ctx<'_>, p: KillParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let live = {
        let mut st = core.lock();
        st.reg.terminals.get(&id).map_or(Ok(()), Terminal::check_reach)?;
        if p.by_user && st.reg.terminals.get(&id).is_some_and(Terminal::is_live) {
            st.ending_by_user.insert(id, (UserEnd::Close, std::time::Instant::now()));
        }
        let by_parent = st
            .reg
            .terminals
            .get(&id)
            .filter(|t| t.is_live())
            .map(|t| p.caller.is_some() && t.parent.as_deref() == p.caller.as_deref());
        if by_parent == Some(true) {
            st.ended_by_parent.insert(id, tokio::time::Instant::now());
        }
        if by_parent.is_some() {
            st.killing.insert(id);
        }
        by_parent.is_some()
    };
    if live {
        core.kill(&[id]).await;
    }
    core.saw(p.caller.as_deref(), id);
    let result = public(core, id);
    waiting::has_seen(core, p.caller.as_deref(), id);
    core.flush_saved().await?;
    result
}

async fn terminal_user_quit(core: Ctx<'_>, p: TerminalParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        match st.reg.terminals.get(&id).filter(|t| t.is_live()) {
            Some(t) => t.check_program()?,
            None => {
                let address = crate::terminals::address(id);
                let hint = crate::hints::Hint::Read(&address).say();
                return Err(RpcError::new("finished", format!("{address} has finished"), hint));
            }
        }
        if !matches!(st.ending_by_user.get(&id), Some((UserEnd::Close, _))) {
            st.ending_by_user.insert(id, (UserEnd::Quit, std::time::Instant::now()));
        }
    }
    public(core, id)
}

async fn terminal_rm(core: Ctx<'_>, p: TerminalParams) -> Result<RemoveResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        if st.reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
            return Err(RpcError::new(
                "live",
                format!("{} is still running", crate::terminals::address(id)),
                crate::hints::Hint::Kill(&crate::terminals::address(id)).say(),
            ));
        }
        core.remove(&mut st, id);
    }
    core.flush_saved().await?;
    Ok(RemoveResult { removed: crate::terminals::address(id) })
}

async fn terminal_keep(core: Ctx<'_>, p: KeepParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        let t = st.reg.terminals.get_mut(&id).expect("resolved");
        if !t.is_live() {
            return Err(RpcError::invalid_params("only live terminals can be kept"));
        }
        t.keep = p.keep;
        let lost = (!p.keep && t.holder.is_none()).then(|| t.reason.clone().unwrap_or_else(|| "holder_lost".into()));
        core.emit(&mut st, "keep", id, json!({"keep": p.keep}));
        if let Some(reason) = lost {
            core.record_finish(&mut st, id, proto::Exit { code: None, signal: None }, &reason);
            core.changed.notify_waiters();
        }
        core.save(&st);
    }
    let result = public(core, id);
    core.flush_saved().await?;
    result
}

async fn terminal_outlive_parent(core: Ctx<'_>, p: TerminalParams) -> Result<Public, RpcError> {
    die_with_parent(core, p, false, None).await
}

async fn terminal_end_with_parent(core: Ctx<'_>, p: EndWithParentParams) -> Result<Public, RpcError> {
    die_with_parent(core, p.of, true, p.caller_waits_ms).await
}

async fn die_with_parent(
    core: Ctx<'_>,
    p: TerminalParams,
    dies: bool,
    caller_waits_ms: Option<u64>,
) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let address = crate::terminals::address(id);
    // A parent on a peer is asked for again when a parent there ended meanwhile: its notice may have come before the
    // change. A caller elsewhere gives up after the whole timeout, and must not be told of a failure that then succeeds.
    let mut asked = None;
    let settle = async {
        while let Some(parent) = set_die_with_parent(core, id, dies, &mut asked)? {
            crate::remote::parent_afar_runs(core, &parent, &address).await?;
            if crate::server::cancelled() {
                let why = "cancelled before it changed anything";
                return Err(RpcError::new("cancelled", why, "call again if still needed"));
            }
        }
        Ok(())
    };
    let caller_waits = caller_waits_ms.map(std::time::Duration::from_millis);
    let caller_waits =
        caller_waits.unwrap_or_else(|| crate::config::load(&core.paths.config).unwrap_or_default().machine_timeout());
    tokio::time::timeout(caller_waits / 2, settle).await.unwrap_or_else(|_| {
        let why = format!("the machine of {address}'s parent did not say in time whether it is running");
        Err(RpcError::new("unavailable", why, "try again later"))
    })?;
    let result = public(core, id);
    core.flush_saved().await?;
    result
}

/// The parent on a peer to ask for first, with nothing changed, or `None` once set.
fn set_die_with_parent(core: &Core, id: u32, dies: bool, asked: &mut Option<u64>) -> Result<Option<String>, RpcError> {
    let mut st = core.lock();
    live(&st, id)?;
    let address = crate::terminals::address(id);
    if st.killing.contains(&id) {
        let hint = crate::hints::Hint::Read(&address).say();
        return Err(RpcError::new("unavailable", format!("{address} is already ending"), hint));
    }
    if dies {
        let parent = st.reg.parent_to_end_with(id).map_err(|why| RpcError::new("unavailable", why, ""))?;
        if parent.contains('/') && !st.reg.terminals[&id].die_with_parent && *asked != Some(st.peer_parents_ended) {
            *asked = Some(st.peer_parents_ended);
            return Ok(Some(parent.into()));
        }
    }
    let t = st.reg.terminals.get_mut(&id).expect("live");
    if std::mem::replace(&mut t.die_with_parent, dies) != dies {
        core.emit(&mut st, "die_with_parent", id, json!({"die_with_parent": dies}));
        core.save(&st);
    }
    Ok(None)
}

async fn terminal_label(core: Ctx<'_>, p: LabelParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        let was = st.reg.terminals.get(&id).cloned();
        st.reg.label(id, &labels(&p.labels))?;
        core.save(&st);
        let labels = serde_json::to_value(&st.reg.terminals[&id].labels).unwrap_or_default();
        core.emit_from(&mut st, "labels", id, json!({"labels": labels}), was.as_ref());
        core.labeled(&mut st, id);
    }
    let result = public(core, id);
    core.flush_saved().await?;
    result
}

async fn terminal_read(core: Ctx<'_>, p: ReadParams) -> Result<ReadResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    core.saw(p.caller.as_deref(), id);
    if p.since.is_some() {
        if p.lines > 0 {
            return Err(RpcError::new("usage", "lines and since do not go together", "pass one of them"));
        }
        let (text, truncated) = core.read_since_task(&core.lock(), id)?;
        core.flush_observed().await?;
        return Ok(ReadResult {
            text,
            complete: !truncated,
            how: "since".into(),
            why: None,
            truncated: Some(truncated),
        });
    }
    // A full-screen app keeps its history to itself: scroll it to read it.
    let full_screen = core.lock().screens.get(&id).is_some_and(|s| s.alt_screen());
    if full_screen && p.lines > 0 {
        let lines = p.lines.min(FINISHED_LINES);
        let result = match core.stitch(id, lines).await {
            Some((text, complete)) => ReadResult { text, complete, how: "stitched".into(), why: None, truncated: None },
            None => {
                let st = core.lock();
                let text = st.screens.get(&id).map(|s| crate::stitch::text(&s.screen_rows())).unwrap_or_default();
                let why = st
                    .reg
                    .terminals
                    .get(&id)
                    .and_then(crate::status::guarding)
                    .filter(|s| matches!(s.state.as_str(), "working" | "blocked" | "error"))
                    .map(|s| s.state.clone());
                ReadResult { text, complete: false, how: "screen".into(), why, truncated: None }
            }
        };
        core.flush_observed().await?;
        return Ok(result);
    }
    let result = {
        let st = core.lock();
        let t = st.reg.terminals.get(&id).expect("resolved");
        let lines = if t.is_live() { p.lines } else { p.lines.min(FINISHED_LINES) };
        let rows = t.rows as usize;
        let exact = t.screen == "exact" && !t.unreachable;
        let text = core.screen_text(&st, id);
        let mut complete = exact && text.is_some();
        let text = text.unwrap_or_default();
        let all: Vec<&str> = text.trim_end_matches('\n').lines().collect();
        let start = all.len().saturating_sub(rows + lines);
        // Asked for more than is kept, and more was printed than is kept: some is gone.
        let kept = all.len().saturating_sub(rows).min(lines);
        if p.lines > kept && t.printed > (kept + rows) as u64 {
            complete = false;
        }
        if p.lines > 0 && !t.is_live() && t.full_screen {
            complete = false;
        }
        ReadResult {
            text: all[start..].join("\n"),
            complete,
            how: if p.lines == 0 { "screen" } else { "history" }.into(),
            why: None,
            truncated: None,
        }
    };
    core.flush_observed().await?;
    Ok(result)
}

async fn terminal_attach(core: Ctx<'_>, p: AttachParams) -> Result<AttachResult, RpcError> {
    let Some(conn) = core.conn else {
        return Err(RpcError::new(
            "needs_framed",
            "attach needs a framed connection",
            crate::hints::Hint::Framed.say(),
        ));
    };
    let id = resolve(core, &p.terminal)?;
    if p.caller.as_deref().and_then(crate::terminals::parse_id) == Some(id) {
        return Err(RpcError::new(
            "refused",
            format!(
                "{} is the terminal you are in: attached to itself, it would show its own output forever",
                crate::terminals::address(id)
            ),
            "attach from another terminal",
        ));
    }
    let req = crate::viewers::AttachRequest {
        observe: p.observe,
        resize_notifications: p.resize_notifications,
        size_owner: p.size_owner,
        origin: if from_afar(core) { p.origin.clone() } else { Some(core.info.id.clone()) },
        history: p.history,
        size: (p.cols, p.rows),
        display: p.display,
        resumed: p.resumed,
        typed_ms_ago: p.typed_ms_ago,
        shown: p.shown,
    };
    let attached = core.attach(conn, id, req)?;
    Ok(AttachResult {
        channel: attached.channel,
        terminal: public(core, id)?,
        resize_notifications: attached.resize_notifications,
        size_owner: attached.size_owner,
        automatic_input: true,
    })
}

async fn machine_exec(core: Ctx<'_>, p: ExecParams) -> Result<ExecResult, RpcError> {
    crate::exec::run(core, p, from_afar(core)).await
}

fn from_afar(core: Ctx<'_>) -> bool {
    core.conn.is_some_and(|conn| crate::remote::is_peer(core, conn))
}

async fn file_read(core: Ctx<'_>, p: FileReadParams) -> Result<FileReadResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::read(p, afar)).await
}

async fn file_write(core: Ctx<'_>, p: FileWriteParams) -> Result<FileResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::write(p, afar)).await
}

async fn file_edit(core: Ctx<'_>, p: FileEditParams) -> Result<FileResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::edit(p, afar)).await
}

pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| RpcError::internal(e.to_string()))?
}

async fn events_subscribe(core: Ctx<'_>, p: SubscribeParams) -> Result<SubscribeResult, RpcError> {
    use crate::events::{Filter, Sink};
    // A terminal on a machine is named as it is here; one here, by its id.
    let address = |t: &str| match t.split_once('/').filter(|(m, _)| core.lock().machines.iter().any(|x| x.name == *m)) {
        Some(_) => Ok(t.to_string()),
        None => resolve(core, t).map(crate::terminals::address),
    };
    let terminal = p.terminal.as_deref().map(address).transpose()?;
    let children_of = p.children_of.as_deref().map(address).transpose()?;
    let filter = Filter { terminal, children_of, labels: labels(&p.labels), docs: p.docs, here_only: from_afar(core) };
    let (sink, channel) = match (core.conn, core.plain) {
        (Some(conn), _) => {
            let channel = conn.new_channel();
            conn.with(|out| out.open(channel));
            (Sink::Framed { conn: conn.clone(), channel }, Some(channel))
        }
        (None, Some(slot)) => {
            let (tx, rx) = tokio::sync::mpsc::channel(crate::events::PLAIN_QUEUE);
            let behind = Arc::new(std::sync::atomic::AtomicBool::new(false));
            *slot.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(PlainSub { rx, behind: behind.clone(), filter: filter.clone() });
            (Sink::Plain { tx, behind }, None)
        }
        (None, None) => return Err(RpcError::internal("no connection to deliver events on")),
    };
    let (seq, terminals, machines) = {
        let mut st = core.lock();
        let terminals = core.matching(&st, &filter);
        let machines = core.matching_machines(&st, &filter);
        core.subscribe(&mut st, filter, sink);
        (st.events.seq, terminals, machines)
    };
    if let Some(channel) = channel {
        crate::server::heartbeat(core.core.clone(), core.conn.expect("framed").clone(), channel);
    }
    Ok(SubscribeResult { seq, terminals, machines, channel })
}

async fn rpc_discover(_: Ctx<'_>, _: Empty) -> Result<serde_json::Value, RpcError> {
    Ok(openrpc())
}
