// Modified by Praxis Labs.
//! The core daemon: one per session, guarded by a lock, serving a local socket
//! (a named pipe on Windows).

use crate::api::{self, CoreInfo};
use crate::paths::Paths;
use crate::platform::{self, AsyncListener};
use crate::rpc::{self, RpcError};
use crate::runtime::Core;
use crate::wire::{self, Conn};
use serde_json::Value;
use std::io;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

tokio::task_local! {
    pub(crate) static SEND_CANCELLED: Arc<Cancel>;
}

/// Whether a call's caller gave up on it. Setting it wakes everything that waits for that.
#[derive(Default)]
pub(crate) struct Cancel {
    set: std::sync::atomic::AtomicBool,
    told: tokio::sync::Notify,
}

impl Cancel {
    pub(crate) fn set(&self) {
        self.set.store(true, std::sync::atomic::Ordering::Release);
        self.told.notify_waiters();
    }

    fn is_set(&self) -> bool {
        self.set.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Methods that stop for a caller that gave up. Only a wait (a send's too), a send's draft hold and a question to a
/// parent's machine do: input already being typed must finish, and so must a change already made.
pub(crate) fn stops_when_cancelled(method: &str) -> bool {
    matches!(method, "terminal.wait" | "terminal.send" | "terminal.end_with_parent")
}

/// Whether the caller of the call being handled gave up on it.
pub(crate) fn cancelled() -> bool {
    SEND_CANCELLED.try_with(|c| c.is_set()).unwrap_or(false)
}

pub(crate) fn check_cancelled() -> Result<(), RpcError> {
    if cancelled() {
        Err(RpcError::new("cancelled", "send cancelled before typing", "send again if still needed"))
    } else {
        Ok(())
    }
}

/// Returns once the caller of the call being handled gave up on it. Every poll checks, so news that wakes a call
/// after its caller left never counts as told.
pub(crate) async fn given_up() {
    let Ok(cancel) = SEND_CANCELLED.try_with(Arc::clone) else { return std::future::pending().await };
    let mut told = std::pin::pin!(cancel.told.notified());
    told.as_mut().enable();
    std::future::poll_fn(|cx| match cancel.is_set() {
        true => std::task::Poll::Ready(()),
        false => told.as_mut().poll(cx),
    })
    .await
}

/// `wait`'s answer, or an error once the caller of the call being handled gave up on it. Then `wait` is dropped.
pub(crate) async fn unless_given_up<T>(wait: impl Future<Output = T>) -> Result<T, RpcError> {
    tokio::select! {
        biased;
        () = given_up() => Err(RpcError::new("cancelled", "the wait was cancelled", "wait again if still needed")),
        answer = wait => Ok(answer),
    }
}

type Reader = BufReader<platform::AsyncRead>;
type Writer = platform::AsyncWrite;

pub fn serve() -> io::Result<()> {
    let served = serve_until_stopped();
    if let Err(error) = &served {
        crate::log::line(format_args!("core: stopped on an error: {error}"));
    }
    served
}

fn serve_until_stopped() -> io::Result<()> {
    platform::raise_nofile_limit();
    let paths = Paths::from_env().map_err(|e| io::Error::other(e.message))?;
    paths.create_dirs()?;
    crate::log::init(&paths.state.join("core.log"));
    let mut lock =
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(paths.state.join("core.lock"))?;
    // Someone else holds the lock: they serve (or are handing over to whoever
    // starts the next core). Waiting here would start an unwanted core after a stop.
    if !platform::try_lock(&lock) {
        crate::log::line(format_args!(
            "core: not needed (pid {}): another one runs or is stopping",
            std::process::id()
        ));
        return Ok(());
    }
    // A core of another state on this socket (another HOME or XDG_STATE_HOME):
    // adopting would take its holders and end their programs.
    if crate::client::connect_existing(&paths).is_some() {
        return Err(io::Error::other(format!("another core already listens at {}", paths.socket.display())));
    }
    // Where we listen, for clients whose env points elsewhere.
    lock.set_len(0)?;
    io::Write::write_all(&mut lock, paths.socket.as_os_str().as_encoded_bytes())?;
    // The winning serve is still single-threaded, including when launched by an old holder.
    let _ = platform::login_session();
    unsafe { crate::restart::restore(&paths) };
    let info = load_identity(&paths.state, platform::machine_id())?;
    let socket = paths.socket.clone();
    let _shutdown_watch = platform::monitor_host_shutdown();
    // Adopt the holder's terminals before anyone can talk to us.
    let core = Core::start(paths, info)?;
    crate::log::line(format_args!(
        "core: serving session {} (pid {}, version {}, live terminals: {})",
        core.paths.state.file_name().map_or_else(Default::default, |n| n.to_string_lossy()),
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        core.lock().reg.terminals.values().filter(|t| t.is_live()).count(),
    ));
    let bound = AsyncListener::bind(&socket)?;

    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let mut listener = AsyncListener::serve(bound)?;
        platform::start_logout_linger();
        crate::restart::discard(&core.paths);
        let kept = core.clone();
        tokio::spawn(async move {
            kept.clone().recover_kept(true).await;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                kept.clone().recover_kept(false).await;
            }
        });
        if let Some(jobs) = core.jobs_rx.lock().unwrap_or_else(|p| p.into_inner()).take() {
            tokio::spawn(core.clone().run_jobs(jobs));
        }
        core.recover_deferred_notes();
        core.recover_kept_tasks();
        crate::remote::start_all(&core);
        tokio::spawn(core.clone().watch_foreground());
        tokio::spawn(core.clone().save_when_due());
        tokio::spawn(core.clone().expire_image_answers());
        tokio::spawn(core.clone().keep_awake());
        let term = platform::termination();
        tokio::pin!(term);
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (read, write) = accepted?;
                    tokio::spawn(connection(core.clone(), read, write));
                }
                _ = core.stop.notified() => {
                    let restart = core.restart.load(std::sync::atomic::Ordering::SeqCst);
                    crate::log::line(if restart { "core: stopping: server restart" } else { "core: stopping: server stop" });
                    break;
                }
                // Keep programs/screens, but only an explicit restart preserves environment.
                _ = &mut term => {
                    crate::log::line(if platform::host_shutdown_in_progress() {
                        "core: stopping: SIGTERM, the host is shutting down"
                    } else {
                        "core: stopping: SIGTERM"
                    });
                    crate::restart::on_sigterm(&core);
                    break;
                }
            }
        }
        platform::remove_endpoint(&socket);
        let finished = finish(&core).await;
        crate::log::line("core: stopped");
        finished
    })
}

/// Finish queued registry work before the runtime cancels its tasks (which still own Core).
pub(crate) async fn finish(core: &Core) -> io::Result<()> {
    if core.restart.load(std::sync::atomic::Ordering::SeqCst) {
        core.handover().await?;
    }
    if let Err(e) = core.flush_saved().await {
        crate::log::line(format_args!("core: final registry flush failed: {}", e.message));
    }
    Ok(())
}

/// core.json: the identity, and the system's machine id it was made on.
#[derive(serde::Serialize, serde::Deserialize)]
struct Identity {
    #[serde(flatten)]
    info: CoreInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine_id: Option<String>,
}

/// What a copy of another machine's disk must not bring along: that
/// machine's terminals, screens, files, execs, the cores that dialed it and
/// what it still owes the machines it reaches.
/// Kept: the machines it reaches and the clients' docs (settings, not life).
const CLONE_FORGETS: &[&str] = &["terminals.json", "peers.json", "orphan_notices.json", "screens", "files", "execs"];

/// Permanent core identity: created on first start, kept until state is
/// wiped, or until the disk turns up under another machine id (a snapshot,
/// an image): then this is a new machine, with a new id and none of the
/// old one's life. A hostname change is no clone: people rename machines.
/// A file from before machine ids adopts the current one; with none
/// readable, the id stays.
fn load_identity(state: &Path, machine_id: Option<String>) -> io::Result<CoreInfo> {
    let path = state.join("core.json");
    let saved: Option<Identity> = crate::paths::read_state(&path)?;
    let info = match saved {
        Some(saved) if saved.machine_id.is_some() && machine_id.is_some() && saved.machine_id != machine_id => {
            crate::log::line("core: this disk came from another machine: a new identity, its terminals forgotten");
            // All gone before the new identity is written, or the next start tries again.
            for name in CLONE_FORGETS {
                let p = state.join(name);
                let gone = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
                if let Err(e) = gone.or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) {
                    return Err(io::Error::new(e.kind(), format!("forgetting the copied {name}: {e}")));
                }
            }
            CoreInfo { id: platform::random_hex(), name: hostname() }
        }
        Some(saved) if saved.machine_id == machine_id || machine_id.is_none() => return Ok(saved.info),
        Some(saved) => saved.info,
        None => CoreInfo { id: platform::random_hex(), name: hostname() },
    };
    let identity = Identity { info, machine_id };
    crate::paths::write_atomic(&path, &serde_json::to_vec_pretty(&identity).map_err(io::Error::other)?)?;
    Ok(identity.info)
}

fn hostname() -> String {
    let name = platform::hostname();
    crate::addr::clean_name(name.split('.').next().unwrap_or_default())
}

/// How long what a client sent is still read once nothing can be written to it. One that closed ends it at once.
const LAST_READ: std::time::Duration = std::time::Duration::from_secs(1);

/// A connection starts in plain mode (one JSON-RPC message per line);
/// a successful `hello` with `framed: true` switches it to frames.
async fn connection(core: Arc<Core>, read: platform::AsyncRead, mut write: Writer) -> io::Result<()> {
    let mut read = BufReader::new(read);
    let mut line = String::new();
    let plain = std::sync::Mutex::new(None);
    let mut ahead = Vec::new(); // what came while an exec ran
    loop {
        line.clear();
        match ahead.iter().position(|b| *b == b'\n') {
            Some(at) => line = String::from_utf8_lossy(&ahead.drain(..=at).collect::<Vec<u8>>()).into_owned(),
            None => {
                if read.read_line(&mut line).await? == 0 && ahead.is_empty() {
                    return Ok(());
                }
                line.insert_str(0, &String::from_utf8_lossy(&std::mem::take(&mut ahead)));
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        let handling = handle(&core, None, Some(&plain), line.as_bytes());
        // An exec ends when its caller goes away.
        let method = serde_json::from_str::<Value>(&line).ok().and_then(|r| r["method"].as_str().map(String::from));
        let handled = match method.as_deref() {
            Some("machine.exec") => tokio::select! {
                handled = handling => handled,
                () = closed(&mut read, &mut ahead) => return Ok(()),
            },
            // A put ends only once its reply can't arrive: a caller done
            // sending (`printf … | hc connect`) still waits for its path.
            Some("terminal.put") => tokio::select! {
                handled = handling => handled,
                () = async {
                    closed(&mut read, &mut ahead).await;
                    platform::reply_closed(read.get_ref()).await;
                } => return Ok(()),
            },
            Some(method) if stops_when_cancelled(method) => {
                let cancelled = Arc::new(Cancel::default());
                let handling = SEND_CANCELLED.scope(cancelled.clone(), handling);
                tokio::pin!(handling);
                tokio::select! {
                    handled = &mut handling => handled,
                    () = async {
                        closed(&mut read, &mut ahead).await;
                        platform::reply_closed(read.get_ref()).await;
                    } => {
                        cancelled.set();
                        handling.await;
                        return Ok(());
                    }
                }
            }
            _ => handling.await,
        };
        let wrote = match &handled.reply {
            Some(reply) => write.write_all(format!("{reply}\n").as_bytes()).await,
            None => Ok(()),
        };
        // Even if the caller is gone: `hc server stop` typed in one of our
        // terminals ends its own caller before the reply.
        handled.after(&core);
        wrote?;
        let sub = plain.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(sub) = sub {
            return plain_events(&core, sub, read, write).await;
        }
        if handled.framed {
            break;
        }
    }
    let conn = Arc::new(Conn::default());
    let mut writer = tokio::spawn(write_frames(core.clone(), conn.clone(), write));
    // Another core dialing in says who it is in its hello.
    let hello: Value = serde_json::from_str(&line).unwrap_or_default();
    let quiet_loss = serde_json::from_value::<api::HelloParams>(hello["params"].clone()).is_ok_and(|p| p.quiet_loss);
    conn.quiet_loss.store(quiet_loss, std::sync::atomic::Ordering::Relaxed);
    crate::remote::peer_joined(&core, &conn, &hello["params"]);
    // It ends when it closes, can't be written to, or stopped reading so long
    // that its replies passed `MAX_CONTROL`.
    let reading = async {
        let mut reading = std::pin::pin!(read_frames(&core, &conn, &mut read));
        tokio::select! {
            result = &mut reading => result,
            // It closed, but what it sent first is still to be read: a person's last key, a call.
            _ = &mut writer => tokio::time::timeout(LAST_READ, &mut reading).await.unwrap_or(Ok(())),
        }
    };
    let result = tokio::select! {
        result = reading => result,
        () = conn.end.notified() => Ok(()),
        () = conn.overflowed.notified() => {
            crate::log::line("core: a client stopped reading its replies: disconnected");
            Ok(())
        }
    };
    core.detach(&conn, None);
    crate::remote::conn_gone(&core, &conn);
    crate::remote::peer_left(&core, &conn);
    conn.gone.store(true, std::sync::atomic::Ordering::SeqCst);
    let key = crate::remote::conn_key(&conn);
    {
        let mut st = core.lock();
        crate::api::forget_puts(&mut st, |t| t.conn == key);
        st.remote_folder_tokens.retain(|(owner, _), _| *owner != key);
    }
    writer.abort();
    core.sites.release(key).await;
    result
}

/// Returns once a plain connection is closed; what it sends meanwhile is
/// kept in `ahead` (up to a frame's worth, then it stops looking).
async fn closed(read: &mut Reader, ahead: &mut Vec<u8>) {
    while ahead.len() <= wire::MAX_PAYLOAD {
        let n = match read.fill_buf().await {
            Ok([]) | Err(_) => return,
            Ok(bytes) => {
                ahead.extend_from_slice(bytes);
                bytes.len()
            }
        };
        read.consume(n);
    }
    std::future::pending().await
}

pub fn heartbeat_every() -> std::time::Duration {
    let ms = std::env::var("HC_HEARTBEAT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(15_000);
    std::time::Duration::from_millis(ms)
}

/// A plain connection after `events.subscribe`: notifications only, until it closes.
async fn plain_events(core: &Arc<Core>, mut sub: api::PlainSub, mut read: Reader, mut write: Writer) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    let stuck = std::time::Duration::from_secs(30);
    let mut tick = tokio::time::interval(heartbeat_every());
    tick.tick().await;
    let mut ignored = String::new();
    loop {
        let line = tokio::select! {
            line = sub.rx.recv() => match line {
                Some(line) => line,
                None => return Ok(()),
            },
            _ = tick.tick() => crate::events::heartbeat_line(core.lock().events.seq),
            n = read.read_line(&mut ignored) => {
                ignored.clear();
                if n? == 0 { return Ok(()) }
                continue;
            }
        };
        let mut lines = vec![line];
        if sub.behind.swap(false, Ordering::SeqCst) {
            while sub.rx.try_recv().is_ok() {}
            lines = vec![core.missed_line(&sub.filter)];
        }
        for line in lines {
            // A client that stops reading for this long is dropped.
            match tokio::time::timeout(stuck, write.write_all(line.as_bytes())).await {
                Ok(result) => result?,
                Err(_) => return Ok(()),
            }
        }
    }
}

/// Heartbeats on a framed event channel until it is gone.
pub fn heartbeat(core: Arc<Core>, conn: Arc<Conn>, channel: u32) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(heartbeat_every()).await;
            let st = core.lock();
            if !core.subscribed(&st, &conn, channel) {
                return;
            }
            let line = crate::events::heartbeat_line(st.events.seq);
            // Only into an empty queue: queued events already say it's alive, and a
            // full queue must overflow on an event (which brings `missed`).
            conn.with(|out| {
                if out.queued(channel) == 0 {
                    out.data(channel, line.as_bytes());
                }
            });
        }
    });
}

/// Sends whatever the outbox hands out: control first, then streams by credit.
async fn write_frames(core: Arc<Core>, conn: Arc<Conn>, mut write: Writer) -> io::Result<()> {
    loop {
        conn.wake.notified().await;
        core.prepare_repaints(&conn);
        loop {
            let next = conn.outbox().next_frame();
            match next {
                Some(frame) => write.write_all(&frame).await?,
                None => break,
            }
        }
    }
}

async fn read_frames(core: &Arc<Core>, conn: &Arc<Conn>, read: &mut Reader) -> io::Result<()> {
    let u16_at = |p: &[u8], i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
    // Execs and puts running for this connection by request id: they end when it
    // closes, or when it gives up on one (`$/cancelRequest`).
    let mut execs = Execs::default();
    let mut sends = Sends::default();
    while let Some((channel, kind, payload)) = wire::read_frame(read).await? {
        if channel != 0 && crate::remote::relay_in(core, conn, channel, kind, &payload) {
            continue;
        }
        match (channel, kind) {
            // Calls run side by side so a slow one (kill, wait) never holds up typing.
            (0, wire::DATA) => {
                // A peer's reply to a call of ours, not a call.
                if let Ok(reply) = serde_json::from_slice::<Value>(&payload)
                    && reply.get("method").is_none()
                    && crate::remote::reply_in(core, conn, reply)
                {
                    continue;
                }
                let request = serde_json::from_slice::<Value>(&payload).unwrap_or_default();
                if request["method"] == "$/cancelRequest" {
                    let id = request["params"]["id"].to_string();
                    execs.0.iter().filter(|(of, _)| *of == id).for_each(|(_, exec)| exec.abort());
                    sends.cancel(Some(&id));
                    continue;
                }
                let cancelled = sends.track(&request);
                let pending = crate::api::begin_read(conn, &request);
                let (core, conn) = (core.clone(), conn.clone());
                let call = async move {
                    let handled = SEND_CANCELLED.scope(cancelled, handle(&core, Some(&conn), None, &payload)).await;
                    drop(pending);
                    if let Some(reply) = &handled.reply {
                        conn.with(|out| {
                            out.control(wire::encode(0, wire::DATA, reply.to_string().as_bytes()));
                            if let Some(channel) = reply["result"]["channel"].as_u64() {
                                out.resume(channel as u32);
                            }
                        });
                    }
                    if handled.stop {
                        // Give the writer a moment to put the reply on the wire before we exit.
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    handled.after(&core);
                };
                // Abort only affects begins already read on this connection. Its
                // local handler never waits for a piece or for the network.
                if matches!(request["method"].as_str(), Some("terminal.put_abort" | "folder.forward_ports")) {
                    call.await;
                    continue;
                }
                let task = tokio::spawn(call);
                if matches!(request["method"].as_str(), Some("machine.exec" | "terminal.put" | "folder.watch")) {
                    execs.0.retain(|(_, exec)| !exec.is_finished());
                    execs.0.push((request["id"].to_string(), task.abort_handle()));
                }
            }
            (0, _) => {}
            (ch, wire::DATA) => core.viewer_input(conn, ch, &payload, false),
            (ch, wire::AUTOMATIC_INPUT) => core.viewer_input(conn, ch, &payload, true),
            (ch, wire::CREDIT) if payload.len() == 4 => {
                let n = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
                conn.with(|out| out.credit(ch, n));
            }
            (ch, wire::RESIZE) if payload.len() == 4 => {
                core.viewer_resize(conn, ch, u16_at(&payload, 0), u16_at(&payload, 2))
            }
            (ch, wire::FOCUS) => core.viewer_focus(conn, ch, payload.first() == Some(&1)),
            (ch, wire::SHOWN) => core.viewer_shown(conn, ch, payload.first() == Some(&1)),
            (ch, wire::FACTS) => {
                if let Ok(display) = serde_json::from_slice(&payload) {
                    core.viewer_facts(conn, ch, display);
                }
            }
            (ch, wire::CLOSE) => {
                core.detach(conn, Some(ch));
                conn.with(|out| out.close(ch, b""));
            }
            _ => {}
        }
    }
    Ok(())
}

/// A connection's running calls that stop when cancelled, by request id.
#[derive(Default)]
pub(crate) struct Sends(Vec<(String, std::sync::Weak<Cancel>)>);

impl Sends {
    pub(crate) fn track(&mut self, request: &Value) -> Arc<Cancel> {
        let cancelled = Arc::new(Cancel::default());
        if request["method"].as_str().is_some_and(stops_when_cancelled) {
            self.0.retain(|(_, cancel)| cancel.strong_count() > 0);
            self.0.push((request["id"].to_string(), Arc::downgrade(&cancelled)));
        }
        cancelled
    }

    pub(crate) fn cancel(&self, id: Option<&str>) {
        for (of, cancel) in &self.0 {
            if id.is_none_or(|id| id == of)
                && let Some(cancel) = cancel.upgrade()
            {
                cancel.set();
            }
        }
    }
}

impl Drop for Sends {
    fn drop(&mut self) {
        self.cancel(None);
    }
}

/// A connection's running execs by request id, ended with it.
#[derive(Default)]
struct Execs(Vec<(String, tokio::task::AbortHandle)>);

impl Drop for Execs {
    fn drop(&mut self) {
        self.0.iter().for_each(|(_, exec)| exec.abort());
    }
}

struct Handled {
    reply: Option<Value>,
    framed: bool,
    stop: bool,
}

impl Handled {
    /// Effects that must follow the reply on the wire.
    fn after(&self, core: &Core) {
        if self.stop {
            core.stop.notify_one();
        }
    }
}

async fn handle(
    core: &Arc<Core>,
    conn: Option<&Arc<Conn>>,
    plain: Option<&std::sync::Mutex<Option<api::PlainSub>>>,
    message: &[u8],
) -> Handled {
    let reply = |reply| Handled { reply: Some(reply), framed: false, stop: false };
    let request: Value = match serde_json::from_slice(message) {
        Ok(v) => v,
        Err(e) => return reply(rpc::response(Value::Null, Err(RpcError::parse_error(e.to_string())))),
    };
    let Some(method) = request["method"].as_str() else {
        let err = RpcError::invalid_request("missing method");
        return reply(rpc::response(request["id"].clone(), Err(err)));
    };
    let call = api::Call { core, conn, plain };
    let params = crate::remote::from_peer(core, conn, request["params"].clone());
    let result = match crate::remote::route(core, method, &params) {
        _ if method == "$/orphaned" => crate::remote::orphaned(core, conn, &params).await,
        Ok(None) if method == crate::remote::folders::SERVE_OWNED => {
            crate::remote::folders::serve_owned(core, conn, params).await
        }
        Ok(Some((crate::remote::To::Machine(machine), params)))
            if method == "folder.serve"
                && let Some(conn) = conn.filter(|conn| !conn.peer.load(std::sync::atomic::Ordering::Relaxed)) =>
        {
            crate::remote::folders::forward_serve(core, conn, &machine, params).await
        }
        Ok(Some((crate::remote::To::Machine(machine), params))) if method == "terminal.attach" => match conn {
            Some(conn) => crate::remote::attach(core, conn, &machine, params).await,
            None => {
                Err(RpcError::new("needs_framed", "attach needs a framed connection", crate::hints::Hint::Framed.say()))
            }
        },
        Ok(Some((to, routed))) => {
            let submits = method == "terminal.send" && params["enter"] != false;
            let caller = params["caller"].as_str();
            let target = params["terminal"].as_str().unwrap_or_default();
            let queued = submits && params["queue"] == true;
            let report = if queued { core.queue_report(caller, target) } else { None };
            let result = crate::remote::forward_to(core, &to, method, routed, report).await;
            if submits && !queued && result.is_ok() {
                core.sent_to(caller, target);
            }
            result
        }
        Ok(None)
            if method == "terminal.send"
                && params["delivery_id"].is_u64()
                && let Some(conn) = conn.filter(|conn| crate::remote::is_peer(core, conn)) =>
        {
            let conn = conn.clone();
            let id = params["delivery_id"].as_u64().expect("checked");
            crate::remote::send_with_receipt(
                &call,
                params,
                move |reply| {
                    conn.with(|out| out.control(wire::encode(0, wire::DATA, reply.to_string().as_bytes())));
                },
                id,
            )
            .await
        }
        Ok(None) => api::dispatch(&call, method, params).await,
        Err(e) => Err(e),
    };
    let ok = result.is_ok();
    let framed = ok && method == "hello" && result.as_ref().is_ok_and(|r| r["framed"] == true);
    let stop = ok && (method == "server.stop" || method == "server.restart");
    // Requests without an id are notifications: no reply.
    let reply = request.get("id").map(|id| {
        if method == "app.call" { rpc::app_response(id.clone(), result) } else { rpc::response(id.clone(), result) }
    });
    Handled { reply, framed, stop }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_waiting_call_hears_at_once_that_its_caller_gave_up() {
        for before in [true, false] {
            let cancel = Arc::new(Cancel::default());
            let start = tokio::time::Instant::now();
            let waiting = SEND_CANCELLED.scope(cancel.clone(), given_up());
            let heard = async {
                match before {
                    true => tokio::join!(async { cancel.set() }, waiting).1,
                    false => tokio::join!(waiting, async { cancel.set() }).0,
                }
            };
            let heard = tokio::time::timeout(std::time::Duration::from_secs(60), heard).await;
            assert!(heard.is_ok() && start.elapsed().is_zero(), "set before it waited: {before}");
        }
    }

    #[test]
    fn a_disk_under_another_machine_id_is_a_new_machine_without_the_old_ones_life() {
        let dir = std::env::temp_dir().join(format!("hc-identity-{}", platform::random_hex()));
        std::fs::create_dir_all(dir.join("screens")).unwrap();
        let id = |m: Option<&str>| load_identity(&dir, m.map(String::from)).unwrap().id;
        let first = id(Some("a"));
        assert_eq!(id(Some("a")), first, "the same machine keeps its id");
        assert_eq!(id(None), first, "none readable: kept");

        for f in ["terminals.json", "peers.json", "orphan_notices.json", "machines.json", "docs.json"] {
            std::fs::write(dir.join(f), "{}").unwrap();
        }
        let copy = id(Some("b"));
        assert_ne!(copy, first, "a copy is another machine");
        assert_eq!(id(Some("b")), copy);
        let left = |f: &str| dir.join(f).exists();
        assert!(
            !left("terminals.json") && !left("peers.json") && !left("orphan_notices.json") && !left("screens"),
            "its life forgotten"
        );
        assert!(left("machines.json") && left("docs.json"), "its settings kept");

        // A core.json from before machine ids adopts the current one, same id.
        std::fs::write(dir.join("core.json"), r#"{"id":"old","name":"x"}"#).unwrap();
        assert_eq!(id(Some("c")), "old");
        assert_eq!(id(Some("c")), "old");
        assert_ne!(id(Some("d")), "old", "and from then on a copy is told apart");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn what_a_client_sent_before_it_closed_is_read_though_writing_to_it_failed_first() {
        use serde_json::json;
        use tokio::io::AsyncReadExt;
        let root = crate::test_tmp().join(format!("hc-last-{}", platform::random_hex()));
        let paths = Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
        let id = core.lock().reg.create(new, 0).unwrap();
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        // A test whose exec fails leaves SIGPIPE on for this whole process.
        #[cfg(target_os = "macos")]
        unsafe {
            use std::os::fd::AsRawFd;
            let on: libc::c_int = 1;
            let size = std::mem::size_of_val(&on) as libc::socklen_t;
            let set = libc::setsockopt(
                server.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const on).cast(),
                size,
            );
            assert_eq!(set, 0);
        }
        let (read, write) = server.into_split();
        let serving = tokio::spawn(connection(core.clone(), read, write));
        let mut client = BufReader::new(client);
        let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "hello", "params": {"framed": true}});
        client.get_mut().write_all(format!("{hello}\n").as_bytes()).await.unwrap();
        client.read_line(&mut String::new()).await.unwrap();
        let frame = |message: Value| wire::encode(0, wire::DATA, message.to_string().as_bytes());
        let subscribe = json!({"jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {}});
        client.get_mut().write_all(&frame(subscribe)).await.unwrap();
        client.read_u8().await.unwrap();

        let last = json!({"jsonrpc": "2.0", "id": 2, "method": "terminal.label",
            "params": {"terminal": crate::terminals::address(id), "labels": {"last": "read"}}});
        client.get_mut().try_write(&frame(last)).unwrap();
        drop(client);
        core.emit(&mut core.lock(), "labels", id, json!({}));
        let _ = serving.await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(core.lock().reg.terminals[&id].labels.get("last").map(String::as_str), Some("read"));
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}
