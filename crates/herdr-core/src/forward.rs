// Modified by Praxis Labs.
//! Forwards: a port here carrying a loopback port on another machine, over that machine's shared ssh login.

use crate::machines::{Machine, Reach};
use crate::paths::Paths;
use crate::remote::Line;
use crate::rpc::RpcError;
use crate::runtime::Core;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One forward this core added: the machine's `host:port`, carried by `local` here, on the login `master`.
#[derive(Deserialize, Serialize)]
struct Forward {
    machine: String,
    host: String,
    port: u16,
    local: u16,
    master: u32,
    #[serde(default)]
    confirmed: bool,
}

static FORWARDS: Mutex<()> = Mutex::new(());
const SSH_DEADLINE: Duration = Duration::from_secs(15);

/// This machine's port carrying `host:port` on machine `m`. Rides the shared login, or opens one that asks
/// nothing (keys or an agent) when none is up. Keeps `port` when it is free here, else picks a free one.
pub fn add(core: &crate::runtime::Core, m: &Machine, host: &str, port: u16) -> Result<u16, RpcError> {
    let host = check(m, host, port)?;
    let _lock = FORWARDS.lock().unwrap_or_else(|p| p.into_inner());
    {
        let state = core.lock();
        if !state.machines.iter().any(|registered| registered.id == m.id && registered.target == m.target) {
            return Err(crate::machines::unknown(&state.machines, &m.name));
        }
    }
    let paths = &core.paths;
    let mut forwards = load_forwards(paths)?;
    let master = match master_pid(paths, &m.target)? {
        Some(pid) => pid,
        None => {
            open_login(paths, m.reach())?;
            master_pid(paths, &m.target)?
                .ok_or_else(|| crate::machines::unreachable(m.reach(), "the shared login ended as it opened"))?
        }
    };
    let same = |f: &Forward| f.machine == m.id && f.host == host && f.port == port;
    let replaced_host = forwards.iter().any(|f| same(f) && f.local != port);
    let index = match forwards.iter().position(|f| same(f) && f.master == master) {
        Some(index) => index,
        None => {
            let local = choose_port(port, is_free).ok_or_else(|| {
                RpcError::new("forward_failed", "no free port here", "close something that listens here")
            })?;
            forwards.retain(|f| !same(f));
            forwards.push(Forward { machine: m.id.clone(), host: host.into(), port, local, master, confirmed: false });
            save_forwards(paths, &forwards)?;
            forwards.len() - 1
        }
    };
    let local = forwards[index].local;
    let (status, why) = control(paths, &m.target, "forward", &spec(local, host, port))?;
    if !status.success() {
        if why.lines().any(|line| line.ends_with(": Port forwarding failed")) {
            forwards.retain(|f| !same(f));
            save_forwards(paths, &forwards)?;
        }
        return Err(RpcError::new(
            "forward_failed",
            format!("ssh did not forward {host}:{port} on {}: {}", m.name, why.trim()),
            "check that the shared login to it is up",
        ));
    }
    if !forwards[index].confirmed {
        forwards[index].confirmed = true;
        if let Err(error) = save_forwards(paths, &forwards) {
            crate::log::line(format_args!("core: {}", error.message));
        }
    }
    if host == "127.0.0.1" && (local != port || replaced_host) {
        update_folder_ports(core, m, &forwards, Some(master));
    }
    Ok(local)
}

fn update_folder_ports(core: &Core, m: &Machine, forwards: &[Forward], master: Option<u32>) {
    if let Some(line) = crate::remote::folder_forward_line(core, m)
        && let Err(error) = set_folder_ports(m, &line, forwards, master)
    {
        crate::log::line(format_args!("core: {}", error.message));
    }
}

/// Ends the forward of `host:port` on machine `m`; returns whether there was one.
pub fn remove(core: &Core, m: &Machine, host: &str, port: u16) -> Result<bool, RpcError> {
    let Some(host) = loopback_host(host) else { return Ok(false) };
    let _lock = FORWARDS.lock().unwrap_or_else(|p| p.into_inner());
    let paths = &core.paths;
    let mut forwards = load_forwards(paths)?;
    let Some(i) = forwards.iter().position(|f| f.machine == m.id && f.host == host && f.port == port) else {
        return Ok(false);
    };
    let master = cancel(paths, m, &forwards[i])?;
    let removed = forwards.remove(i);
    save_forwards(paths, &forwards)?;
    if host == "127.0.0.1" && removed.local != port {
        update_folder_ports(core, m, &forwards, master);
    }
    Ok(true)
}

pub(crate) fn restore_folder_ports(paths: &Paths, m: &Machine, line: &Line) -> Result<(), RpcError> {
    let _lock = FORWARDS.lock().unwrap_or_else(|p| p.into_inner());
    let forwards = load_forwards(paths)?;
    if !forwards.iter().any(|f| f.machine == m.id && f.host == "127.0.0.1" && f.local != f.port) {
        return Ok(());
    }
    set_folder_ports(m, line, &forwards, master_pid(paths, &m.target)?)
}

fn set_folder_ports(m: &Machine, line: &Line, forwards: &[Forward], master: Option<u32>) -> Result<(), RpcError> {
    let ports: BTreeMap<_, _> = forwards
        .iter()
        .filter(|f| {
            f.confirmed && Some(f.master) == master && f.machine == m.id && f.host == "127.0.0.1" && f.local != f.port
        })
        .map(|f| (f.port, f.local))
        .collect();
    tokio::runtime::Handle::current()
        .block_on(line.call(&m.name, "folder.forward_ports", json!({"ports": ports}), Duration::from_secs(2)))
        .map_err(|e| {
            RpcError::new(
                "forward_failed",
                format!("could not register folder forward ports on {}: {}", m.name, e.message),
                "",
            )
        })?;
    Ok(())
}

pub fn with_cancelled_forwards<T>(
    paths: &Paths,
    m: &Machine,
    forget: impl FnOnce() -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let _lock = FORWARDS.lock().unwrap_or_else(|p| p.into_inner());
    if crate::platform::HAS_SHARED_SSH && !m.via {
        let mut forwards = load_forwards(paths)?;
        let before = forwards.len();
        for forward in forwards.iter().filter(|f| f.machine == m.id) {
            cancel(paths, m, forward)?;
        }
        forwards.retain(|f| f.machine != m.id);
        if forwards.len() != before {
            save_forwards(paths, &forwards)?;
        }
    }
    forget()
}

fn cancel(paths: &Paths, m: &Machine, forward: &Forward) -> Result<Option<u32>, RpcError> {
    let master = master_pid(paths, &m.target)?;
    if master == Some(forward.master) {
        let (status, why) = control(paths, &m.target, "cancel", &spec(forward.local, &forward.host, forward.port))?;
        let already_gone = why.lines().any(|line| line.ends_with(": port not forwarded"));
        if !status.success() && !already_gone && master_pid(paths, &m.target)? == Some(forward.master) {
            return Err(RpcError::new("forward_failed", format!("ssh did not cancel the forward: {}", why.trim()), ""));
        }
    }
    Ok(master)
}

fn load_forwards(paths: &Paths) -> Result<Vec<Forward>, RpcError> {
    match std::fs::read(paths.state.join("forwards.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| RpcError::new("forward_failed", format!("cannot decode saved forwards: {e}"), "")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(RpcError::new("forward_failed", format!("cannot read saved forwards: {e}"), "")),
    }
}

fn save_forwards(paths: &Paths, forwards: &[Forward]) -> Result<(), RpcError> {
    crate::paths::write_atomic(
        &paths.state.join("forwards.json"),
        &serde_json::to_vec(forwards).expect("forwards serialize"),
    )
    .map_err(|e| RpcError::new("forward_failed", format!("cannot save forwards: {e}"), ""))
}

/// A forward needs a shared login, which a command (`via`) and Windows' ssh lack, and reaches only loopback there.
fn check(m: &Machine, host: &str, port: u16) -> Result<&'static str, RpcError> {
    if m.via || !crate::platform::HAS_SHARED_SSH {
        let how = if m.via { "through a command" } else { "from Windows" };
        return Err(RpcError::new(
            "no_login",
            format!("{} is reached {how}, which has no shared ssh login to carry a forward", m.name),
            "add it over ssh to reach its ports",
        ));
    }
    let host = loopback_host(host)
        .ok_or_else(|| RpcError::invalid_params(format!("{host:?} is not a loopback host there")))?;
    if port == 0 {
        return Err(RpcError::invalid_params("port must be 1 to 65535"));
    }
    Ok(host)
}

fn loopback_host(host: &str) -> Option<&'static str> {
    let host = host.to_ascii_lowercase();
    match host.as_str() {
        "::1" | "[::1]" => Some("::1"),
        "127.0.0.1" | "localhost" => Some("127.0.0.1"),
        name if name.ends_with(".localhost") => Some("127.0.0.1"),
        _ => None,
    }
}

/// ssh's `-L` argument: an IPv6 host goes in brackets.
fn spec(local: u16, host: &str, port: u16) -> String {
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.into() };
    format!("localhost:{local}:{host}:{port}")
}

/// `wanted` when free, else a free port the system picks.
fn choose_port(wanted: u16, free: impl Fn(u16) -> bool) -> Option<u16> {
    if free(wanted) {
        return Some(wanted);
    }
    (0..8).find_map(|_| {
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?.local_addr().ok()?.port();
        free(port).then_some(port)
    })
}

/// ssh binds localhost on both families and succeeds when either binds, so both must be free. A bind alone
/// passes beside a wildcard listener, since std sets SO_REUSEADDR, so a port that answers is taken too.
fn is_free(port: u16) -> bool {
    let answers = |ip: IpAddr| TcpStream::connect_timeout(&(ip, port).into(), Duration::from_millis(200)).is_ok();
    if answers(Ipv4Addr::LOCALHOST.into()) || answers(Ipv6Addr::LOCALHOST.into()) {
        return false;
    }
    let v6 = match TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
        Ok(_) => true,
        Err(e) => e.kind() == std::io::ErrorKind::AddrNotAvailable,
    };
    v6 && TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

fn control(paths: &Paths, target: &str, op: &str, spec: &str) -> Result<(ExitStatus, String), RpcError> {
    let mut cmd = crate::machines::ssh(paths, target, &[]);
    cmd.args(["-O", op, "-L", spec, target]);
    run_ssh(paths, &mut cmd, SSH_DEADLINE)
        .map_err(|e| RpcError::new("forward_failed", format!("cannot run ssh {op}: {e}"), ""))
}

fn master_pid(paths: &Paths, target: &str) -> Result<Option<u32>, RpcError> {
    let mut cmd = crate::machines::ssh(paths, target, &[]);
    cmd.args(["-O", "check", target]);
    let (status, said) = run_ssh(paths, &mut cmd, SSH_DEADLINE)
        .map_err(|e| RpcError::new("forward_failed", format!("cannot check the shared ssh login: {e}"), ""))?;
    if status.success() {
        if let Some(pid) = pid_in(&said) {
            return Ok(Some(pid));
        }
    } else if said.lines().any(|line| {
        line.starts_with("Control socket connect(")
            && (line.ends_with(": No such file or directory") || line.ends_with(": Connection refused"))
    }) {
        return Ok(None);
    }
    Err(RpcError::new("forward_failed", format!("cannot check the shared ssh login: {}", said.trim()), ""))
}

/// The pid in ssh's `Master running (pid=1234)`.
fn pid_in(said: &str) -> Option<u32> {
    let rest = &said[said.find("pid=")? + 4..];
    rest[..rest.find(')')?].parse().ok()
}

/// A shared login with no prompt: keys or an agent. It outlives this ssh, as one from `machine login` does.
fn open_login(paths: &Paths, to: Reach) -> Result<(), RpcError> {
    let mut cmd = crate::machines::ssh(paths, to.target, &["BatchMode=yes", "ConnectTimeout=10", "ControlPersist=600"]);
    cmd.arg(to.target).arg("exit");
    let (status, err) = run_ssh(paths, &mut cmd, SSH_DEADLINE)
        .map_err(|e| crate::machines::unreachable(to, &format!("cannot run ssh: {e}")))?;
    if status.success() {
        return Ok(());
    }
    if crate::machines::wants_login(&err) {
        return Err(RpcError::new(
            "needs_login",
            format!("{} wants a login typed by a person (a password or a code)", to.target),
            "log in to it, then try again",
        ));
    }
    let why = err.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("ssh said nothing");
    Err(crate::machines::unreachable(to, why))
}

fn run_ssh(paths: &Paths, cmd: &mut Command, timeout: Duration) -> io::Result<(ExitStatus, String)> {
    let log = paths.socket.with_file_name(format!("forward-{}.err", crate::platform::random_hex()));
    let file = std::fs::File::options().write(true).create_new(true).open(&log)?;
    let child = cmd.env("LC_ALL", "C").stdin(Stdio::null()).stdout(Stdio::null()).stderr(file).spawn();
    cmd.stderr(Stdio::null());
    let deadline = Instant::now() + timeout;
    let status = child.and_then(|mut child| {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                status => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(status.err().unwrap_or_else(|| io::ErrorKind::TimedOut.into()));
                }
            }
        }
    });
    let said = std::fs::read(&log).map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    let _ = std::fs::remove_file(log);
    Ok((status?, said?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_free_port_is_kept_and_a_taken_one_is_replaced() {
        assert_eq!(choose_port(3000, |_| true), Some(3000));
        let other = choose_port(3000, |p| p != 3000).unwrap();
        assert_ne!(other, 3000);
    }

    #[test]
    fn a_port_held_on_either_loopback_is_taken() {
        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(!is_free(v4.local_addr().unwrap().port()));
        if let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) {
            assert!(!is_free(v6.local_addr().unwrap().port()));
        }
        let port = v4.local_addr().unwrap().port();
        drop(v4);
        assert!(is_free(port));
    }

    #[test]
    fn a_port_a_wildcard_listener_holds_is_taken() {
        let any = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).unwrap();
        assert!(!is_free(any.local_addr().unwrap().port()));
    }

    #[test]
    fn ssh_reads_an_ipv6_host_in_brackets() {
        assert_eq!(spec(3000, "localhost", 3000), "localhost:3000:localhost:3000");
        assert_eq!(spec(4100, "::1", 3000), "localhost:4100:[::1]:3000");
        assert_eq!(spec(4100, "[::1]", 3000), "localhost:4100:[::1]:3000");
    }

    #[test]
    fn the_master_pid_comes_from_ssh_check() {
        assert_eq!(pid_in("Master running (pid=75139)\r\n"), Some(75139));
        assert_eq!(pid_in("Control socket connect(/x): No such file or directory"), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_unresponsive_ssh_command_times_out() {
        let dir = crate::test_tmp().join(format!("hc-forward-{}", crate::platform::random_hex()));
        std::fs::create_dir(&dir).unwrap();
        let paths = Paths {
            socket: dir.join("socket"),
            holder_socket: dir.join("holder"),
            state: dir.clone(),
            config: dir.clone(),
        };
        let result = run_ssh(&paths, Command::new("sleep").arg("2"), Duration::from_millis(30));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn only_a_machines_own_loopback_is_forwarded() {
        let m = |via| Machine {
            name: "rohan".into(),
            target: "rohan".into(),
            via,
            temporary: false,
            session: None,
            id: "id".into(),
            host: "rohan".into(),
            version: String::new(),
            build: None,
            keeps_running_after_logout: None,
            logout_linger_user: None,
            facts: Default::default(),
        };
        let kind = |r: Result<&str, RpcError>| r.unwrap_err().kind;
        assert_eq!(kind(check(&m(true), "localhost", 3000)), "no_login");
        if crate::platform::HAS_SHARED_SSH {
            assert_eq!(kind(check(&m(false), "localhost", 0)), "invalid_params");
        } else {
            assert_eq!(kind(check(&m(false), "localhost", 5173)), "no_login");
        }
        assert_eq!(loopback_host("example.com"), None);
        assert_eq!(loopback_host("0.0.0.0"), None);
        assert_eq!(loopback_host("app.localhost"), Some("127.0.0.1"));
        assert_eq!(loopback_host("[::1]"), Some("::1"));
    }
}
