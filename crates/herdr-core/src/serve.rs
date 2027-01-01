//! Folders served over http on 127.0.0.1, so a page opened from a file has a real origin.

use crate::remote::folders::RemoteOwner;
use crate::rpc::RpcError;
use crate::runtime::Core;
use crate::wire::Conn;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A request head larger than this is refused unread.
const MAX_HEAD: usize = 16 << 10;
/// A connection that has not sent its whole head by then is closed.
const HEAD_DEADLINE: Duration = Duration::from_secs(10);
const RESPONSE_DEADLINE: Duration = Duration::from_secs(60);
const PLAIN_TEXT: &str = "text/plain; charset=utf-8";
/// How much of a file with an unlisted extension is read to tell text from a download.
const TEXT_SAMPLE: u64 = 8 << 10;
/// How often a watch reads the files its site has served. Polling needs no watcher of each platform's own.
const WATCH_EVERY: Duration = Duration::from_millis(200);
/// A folder still changing after this long answers anyway, so a file written without end still reloads.
const SETTLE_AT_MOST: Duration = Duration::from_secs(1);

/// The folders this core serves, each on a port of its own.
#[derive(Default)]
pub struct Sites(tokio::sync::Mutex<Served>);

#[derive(Default)]
struct Served {
    sites: HashMap<PathBuf, Site>,
    aliases: HashMap<PathBuf, PathBuf>,
    remote_owners: HashSet<RemoteOwner>,
    /// Where each folder served in this run was, so serving it again keeps its origin and a page's restored history.
    addresses: HashMap<PathBuf, Arc<ServedAddress>>,
}

impl Served {
    fn registered_folder(&self, path: &Path) -> Option<&PathBuf> {
        self.aliases.get(path).or_else(|| self.sites.get_key_value(path).map(|(folder, _)| folder))
    }

    fn lease(&mut self, owner: FolderOwner<'_>) -> Lease {
        match owner {
            FolderOwner::Persistent => Lease::Persistent,
            FolderOwner::Local(conn) => Lease::Local(crate::remote::conn_key(conn)),
            FolderOwner::Remote(core, owner) => {
                if self.remote_owners.insert(owner.clone()) {
                    tokio::spawn(owner.clone().watch(core.clone()));
                }
                Lease::Remote(owner)
            }
        }
    }

    async fn release(&mut self, lease: &Lease) {
        let listeners: Vec<_> = self
            .sites
            .extract_if(|_, site| site.leases.remove(lease) && site.leases.is_empty())
            .map(|(_, site)| site.close())
            .collect();
        if !listeners.is_empty() {
            self.aliases.retain(|_, canonical| self.sites.contains_key(canonical));
        }
        for listener in listeners {
            let _ = listener.await;
        }
    }
}

pub(crate) enum FolderOwner<'a> {
    Persistent,
    Local(&'a Arc<Conn>),
    Remote(&'a Arc<Core>, RemoteOwner),
}

#[derive(Eq, Hash, PartialEq)]
enum Lease {
    Persistent,
    Local(usize),
    Remote(RemoteOwner),
}

struct Site {
    url: String,
    root: Arc<Root>,
    listener: tokio::task::JoinHandle<()>,
    stop: tokio::sync::oneshot::Sender<()>,
    leases: HashSet<Lease>,
}

impl Site {
    fn close(self) -> tokio::task::JoinHandle<()> {
        let _ = self.stop.send(());
        self.listener
    }
}

/// One served folder: what a request must name to reach it.
struct Root {
    folder: PathBuf,
    address: Arc<ServedAddress>,
    /// Random each time the folder is served, so a stamp from an earlier serving never matches a later one.
    serving: String,
    observation: Mutex<FolderObservation>,
}

#[derive(Default)]
struct ServedAddress {
    port: u16,
    token: String,
    forward_ports: Mutex<HashMap<usize, u16>>,
}

#[derive(Default)]
struct FolderObservation {
    last: Option<crate::platform::FolderIdentity>,
    replacements: u64,
    /// Each request the site has answered with a file or a 404, and the state of the file it reached when last read.
    files: BTreeMap<Vec<String>, Option<FileState>>,
    changes: u64,
}

/// The file a request reaches, relative to the folder, with its size, modified time and identity. The identity tells
/// a replacement that kept the size and modified time.
type FileState = (PathBuf, u64, Option<std::time::SystemTime>, [u64; 3]);

fn file_state(path: PathBuf, file: &File) -> Option<FileState> {
    let metadata = file.metadata().ok()?;
    let identity = crate::platform::folder_identity(file.try_clone().ok()?).ok()?;
    Some((path, metadata.len(), metadata.modified().ok(), identity.id))
}

impl FolderObservation {
    /// Keeps the state a request had when first answered, so a change before the next read still counts. A request
    /// that reached no file is kept as missing, so the file appearing counts as a change.
    fn record(&mut self, request: Vec<String>, state: Option<FileState>) {
        self.files.entry(request).or_insert(state);
    }
}

impl Sites {
    /// Serves an absolute folder at a loopback URL, reusing its old URL while its port is free.
    pub(crate) async fn serve(&self, folder: &str, owner: FolderOwner<'_>) -> Result<String, RpcError> {
        let requested = PathBuf::from(folder);
        let path = folder.to_owned();
        let resolved = crate::api::blocking(move || {
            let folder = real_folder(&path)?;
            let opened = crate::platform::open_folder(&folder);
            Ok((folder, opened))
        })
        .await;
        let mut served = self.0.lock().await;
        if matches!(&owner, FolderOwner::Local(conn) if conn.gone.load(std::sync::atomic::Ordering::SeqCst)) {
            return Err(RpcError::new("unavailable", "the serving connection closed", ""));
        }
        let registered = served
            .sites
            .contains_key(&requested)
            .then_some(&requested)
            .or_else(|| resolved.as_ref().ok().map(|(folder, _)| folder))
            .cloned();
        if let Some(folder) = registered.filter(|folder| served.sites.contains_key(folder)) {
            let lease = served.lease(owner);
            let site = served.sites.get_mut(&folder).expect("registered site");
            site.leases.insert(lease);
            let url = site.url.clone();
            served.aliases.insert(requested, folder);
            return Ok(url);
        }
        let (folder, directory) = resolved?;
        directory.map_err(|e| RpcError::new("io", format!("cannot open the folder to serve: {e}"), ""))?;
        let listen = |port: u16| {
            std::net::TcpListener::bind(("127.0.0.1", port))
                .and_then(|l| l.set_nonblocking(true).map(|()| l))
                .and_then(tokio::net::TcpListener::from_std)
        };
        let earlier = served.addresses.get(&folder).cloned();
        let (bound, address) = match earlier.and_then(|address| listen(address.port).ok().map(|l| (l, address))) {
            Some(found) => found,
            None => {
                let bound =
                    listen(0).map_err(|e| RpcError::new("io", format!("cannot listen on 127.0.0.1: {e}"), ""))?;
                let port = bound.local_addr().map_err(|e| RpcError::new("io", e.to_string(), ""))?.port();
                let address = Arc::new(ServedAddress {
                    port,
                    token: crate::platform::random_hex(),
                    forward_ports: Mutex::default(),
                });
                (bound, address)
            }
        };
        let url = format!("http://127.0.0.1:{}/{}/", address.port, address.token);
        served.addresses.insert(folder.clone(), address.clone());
        let root = Arc::new(Root {
            folder: folder.clone(),
            address,
            serving: crate::platform::random_hex(),
            observation: Mutex::default(),
        });
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let listener_root = root.clone();
        let listener = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => break,
                    _ = connections.join_next(), if !connections.is_empty() => {},
                    accepted = bound.accept() => match accepted {
                        Ok((stream, _)) => { connections.spawn(answer(stream, listener_root.clone())); }
                        Err(_) => break,
                    },
                }
            }
            drop(bound);
            connections.shutdown().await;
        });
        served.aliases.insert(requested, folder.clone());
        let lease = served.lease(owner);
        served.sites.insert(folder, Site { url: url.clone(), root, listener, stop, leases: HashSet::from([lease]) });
        Ok(url)
    }

    pub(crate) async fn release(&self, owner: usize) {
        let mut served = self.0.lock().await;
        for address in served.addresses.values() {
            address.forward_ports.lock().unwrap_or_else(|e| e.into_inner()).remove(&owner);
        }
        served.release(&Lease::Local(owner)).await;
    }

    pub(crate) async fn checks_remote_owner(&self, owner: &RemoteOwner) -> bool {
        let mut served = self.0.lock().await;
        let lease = Lease::Remote(owner.clone());
        let active = served.sites.values().any(|site| site.leases.contains(&lease));
        if !active {
            served.remote_owners.remove(owner);
        }
        active
    }

    pub(crate) async fn release_remote_owner(&self, owner: RemoteOwner) {
        let mut served = self.0.lock().await;
        served.remote_owners.remove(&owner);
        served.release(&Lease::Remote(owner)).await;
    }

    pub(crate) async fn set_forward_ports(&self, conn: &Arc<Conn>, ports: &BTreeMap<u16, u16>) -> Result<(), RpcError> {
        if ports.contains_key(&0) || ports.values().any(|port| *port == 0) {
            return Err(RpcError::invalid_params("forwarded ports must be 1 to 65535"));
        }
        let served = self.0.lock().await;
        if conn.gone.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(RpcError::new("unavailable", "the forwarding connection closed", ""));
        }
        let owner = crate::remote::conn_key(conn);
        for address in served.addresses.values() {
            let mut forwards = address.forward_ports.lock().unwrap_or_else(|e| e.into_inner());
            match ports.get(&address.port) {
                Some(port) => {
                    forwards.insert(owner, *port);
                }
                None => {
                    forwards.remove(&owner);
                }
            }
        }
        Ok(())
    }

    /// Waits for a served folder's files to change: the folder's stamp, and whether it differs from `since`. Without
    /// `since` it answers at once. With it, it answers once the stamp differs and has held for one read, so a burst of
    /// writes answers once, or unchanged at `timeout`. A folder not served, or stopped meanwhile, is `not_found`.
    pub async fn watch(
        &self,
        folder: &str,
        since: Option<&str>,
        timeout: Duration,
    ) -> Result<(String, bool), RpcError> {
        let path = folder.to_owned();
        let resolved = crate::api::blocking(move || real_folder(&path)).await;
        let requested = Path::new(folder);
        let served = self.0.lock().await;
        let folder = match resolved {
            _ if served.sites.contains_key(requested) => requested.to_path_buf(),
            Ok(folder) => folder,
            Err(error) => served.registered_folder(requested).cloned().ok_or(error)?,
        };
        let not_served = || RpcError::new("not_found", format!("{} is not served", folder.display()), "");
        let (id, root) =
            served.sites.get(&folder).map(|site| (site.listener.id(), site.root.clone())).ok_or_else(not_served)?;
        drop(served);
        let read = || {
            let root = root.clone();
            let folder = &folder;
            async move {
                let stamp = tokio::task::spawn_blocking(move || stamp(&root))
                    .await
                    .map_err(|e| RpcError::new("io", e.to_string(), ""))?;
                if self.0.lock().await.sites.get(folder).map(|site| site.listener.id()) != Some(id) {
                    return Err(not_served());
                }
                Ok(stamp)
            }
        };
        let Some(since) = since else {
            return read()
                .await?
                .map(|now| (now, false))
                .ok_or_else(|| RpcError::new("not_found", format!("{} is unavailable", folder.display()), ""));
        };
        settle_watch(since, timeout, read).await
    }

    /// Stops serving `folder`, closing its port. False when it was not served.
    pub async fn stop(&self, folder: &str) -> Result<bool, RpcError> {
        let requested = Path::new(folder);
        let registered = self.0.lock().await.registered_folder(requested).is_some();
        let fallback = if registered {
            None
        } else {
            let path = folder.to_owned();
            Some(crate::api::blocking(move || real_folder(&path)).await)
        };
        let mut served = self.0.lock().await;
        let folder = match served.registered_folder(requested) {
            Some(folder) => folder.clone(),
            None => match fallback {
                Some(folder) => folder?,
                None => return Ok(false),
            },
        };
        let Some(site) = served.sites.remove(&folder) else { return Ok(false) };
        served.aliases.retain(|_, canonical| *canonical != folder);
        let _ = site.close().await;
        Ok(true)
    }
}

async fn settle_watch<F, Fut>(since: &str, timeout: Duration, mut read: F) -> Result<(String, bool), RpcError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<String>, RpcError>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut candidate = None;
    let mut settle_by = None;
    loop {
        let now = read().await?;
        let time = tokio::time::Instant::now();
        let next = time + WATCH_EVERY;
        if let Some(now) = now.filter(|now| now != since) {
            let settle_by = *settle_by.get_or_insert(time + SETTLE_AT_MOST);
            if candidate.as_ref() == Some(&now) || time >= settle_by {
                return Ok((now, true));
            }
            candidate = Some(now);
            tokio::time::sleep_until(next.min(settle_by)).await;
        } else {
            candidate = None;
            settle_by = None;
            if time >= deadline {
                return Ok((since.to_owned(), false));
            }
            tokio::time::sleep_until(next.min(deadline)).await;
        }
    }
}

fn real_folder(folder: &str) -> Result<PathBuf, RpcError> {
    if !Path::new(folder).is_absolute() {
        return Err(RpcError::invalid_params("folder must be an absolute path"));
    }
    let real = std::fs::canonicalize(folder)
        .map_err(|e| RpcError::new("not_found", format!("cannot serve {folder}: {e}"), ""))?;
    if !real.is_dir() {
        return Err(RpcError::new("not_found", format!("{folder} is not a folder"), ""));
    }
    Ok(real)
}

/// A hash of the folder's identity, this serving of it, and how often a request the site has answered with a file
/// reached another file, one of another size or modified time, or none. A request answered since the last read joins
/// the watch without changing the stamp.
fn stamp(root: &Root) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let identity = || crate::platform::folder_identity(crate::platform::open_folder(&root.folder).ok()?).ok();
    let mut observation = root.observation.lock().unwrap_or_else(|e| e.into_inner());
    let directory = identity()?;
    let FolderObservation { files, changes, .. } = &mut *observation;
    for (request, seen) in files.iter_mut() {
        let now = match find(root, request) {
            Found::File(file, path) | Found::Folder(Some((file, path))) => file_state(path, &file),
            Found::Folder(None) | Found::Missing => None,
        };
        if now != *seen {
            *seen = now;
            *changes += 1;
        }
    }
    if identity()?.id != directory.id {
        return None;
    }
    if observation.last.as_ref().is_some_and(|last| last.id != directory.id) {
        observation.replacements += 1;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    directory.id.hash(&mut hasher);
    root.serving.hash(&mut hasher);
    observation.replacements.hash(&mut hasher);
    observation.changes.hash(&mut hasher);
    observation.last = Some(directory);
    Some(format!("{:016x}", hasher.finish()))
}

/// What a request asks of a served folder, decided from its head alone.
#[derive(Debug, PartialEq)]
pub(crate) enum Ask<'a> {
    /// The file at these segments below the folder; the encoded path is used for redirects.
    File {
        segments: Vec<String>,
        path: &'a str,
        head: bool,
    },
    Moved(String),
    NotFound,
    NotAllowed,
    Bad,
}

pub(crate) fn ask<'a>(head: &'a str, token: &str, ports: impl IntoIterator<Item = u16>) -> Ask<'a> {
    let mut lines = head.split("\r\n");
    let mut line = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version), None) = (line.next(), line.next(), line.next(), line.next()) else {
        return Ask::Bad;
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') || target.bytes().any(|b| b.is_ascii_control()) {
        return Ask::Bad;
    }
    let hosts: Vec<&str> = lines
        .filter_map(|l| l.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim())
        .collect();
    let allowed = |port| {
        [format!("127.0.0.1:{port}"), format!("localhost:{port}")].iter().any(|a| a.eq_ignore_ascii_case(hosts[0]))
    };
    if hosts.len() != 1 || !ports.into_iter().any(allowed) {
        return Ask::NotFound;
    }
    let head = match method {
        "GET" => false,
        "HEAD" => true,
        _ => return Ask::NotAllowed,
    };
    let path = target.split(['?', '#']).next().unwrap_or_default();
    let mut parts = path[1..].split('/');
    if parts.next() != Some(token) {
        return Ask::NotFound;
    }
    if path.len() == token.len() + 1 {
        return Ask::Moved(format!("{path}/"));
    }
    let mut segments = Vec::new();
    for part in parts.filter(|p| !p.is_empty()) {
        match decoded(part) {
            Some(s) if s != "." && s != ".." && !s.contains(['/', '\\', '\0']) => segments.push(s),
            _ => return Ask::NotFound,
        }
    }
    Ask::File { segments, path, head }
}

pub(crate) fn decoded(part: &str) -> Option<String> {
    let bytes = part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Where a decided request lands in the folder, symlinks resolved, with the file's path relative to the folder.
enum Found {
    File(File, PathBuf),
    /// A folder, with its index.html when it has one.
    Folder(Option<(File, PathBuf)>),
    Missing,
}

fn find(root: &Root, segments: &[String]) -> Found {
    let Ok(directory) = crate::platform::open_folder(&root.folder) else { return Found::Missing };
    let inside = |path: &Path| {
        let real = std::fs::canonicalize(path).ok()?;
        let relative = real.strip_prefix(&root.folder).ok()?;
        let file = crate::platform::open_beneath(&directory, &root.folder, relative).ok()?;
        let metadata = file.metadata().ok()?;
        Some((relative.to_path_buf(), file, metadata))
    };
    let Some((relative, file, metadata)) = inside(&segments.iter().fold(root.folder.clone(), |p, s| p.join(s))) else {
        return Found::Missing;
    };
    if metadata.is_file() {
        return Found::File(file, relative);
    }
    if metadata.is_dir() {
        return Found::Folder(
            inside(&root.folder.join(&relative).join("index.html"))
                .and_then(|(path, file, metadata)| metadata.is_file().then_some((file, path))),
        );
    }
    Found::Missing
}

async fn answer(mut stream: TcpStream, root: Arc<Root>) {
    let Ok(Some(head)) = tokio::time::timeout(HEAD_DEADLINE, read_head(&mut stream)).await else {
        let _ = stream.write_all(&reply(400, "text/plain", b"bad request\n", false, &[])).await;
        return;
    };
    let request = {
        let address = &root.address;
        let forwarded = address.forward_ports.lock().unwrap_or_else(|e| e.into_inner());
        ask(&head, &address.token, std::iter::once(address.port).chain(forwarded.values().copied()))
    };
    let bytes = match request {
        Ask::File { segments, path, head } => {
            let site = root.clone();
            let slash = path.ends_with('/');
            let found = tokio::task::spawn_blocking(move || {
                let reached = match find(&site, &segments) {
                    Found::Folder(_) if !slash => return Some(None),
                    Found::File(mut file, path) | Found::Folder(Some((mut file, path))) => {
                        let listed = listed_type(&path);
                        file_state(path, &file).and_then(|state| {
                            let kind = match listed {
                                Some(kind) => kind,
                                None => unlisted_type(&read_start(&mut file).ok()?, state.1),
                            };
                            Some((file, kind, state))
                        })
                    }
                    Found::Folder(None) | Found::Missing => None,
                };
                let state = reached.as_ref().map(|(_, _, state)| state.clone());
                site.observation.lock().unwrap_or_else(|e| e.into_inner()).record(segments, state);
                reached.map(|(file, kind, (_, len, ..))| Some((file, kind, len)))
            })
            .await
            .ok()
            .flatten();
            match found {
                Some(Some((file, kind, len))) => {
                    let _ = tokio::time::timeout(RESPONSE_DEADLINE, async {
                        stream.write_all(header(200, kind, len, &[]).as_bytes()).await?;
                        if !head {
                            let mut file = tokio::fs::File::from_std(file).take(len);
                            tokio::io::copy(&mut file, &mut stream).await?;
                        }
                        stream.shutdown().await
                    })
                    .await;
                    return;
                }
                Some(None) => {
                    let to = format!("{path}/");
                    reply(301, "text/plain", b"moved\n", head, &[("Location", &to)])
                }
                None => reply(404, "text/plain", b"not found\n", head, &[]),
            }
        }
        Ask::Moved(to) => reply(301, "text/plain", b"moved\n", false, &[("Location", &to)]),
        Ask::NotFound => reply(404, "text/plain", b"not found\n", false, &[]),
        Ask::NotAllowed => reply(405, "text/plain", b"method not allowed\n", false, &[("Allow", "GET, HEAD")]),
        Ask::Bad => reply(400, "text/plain", b"bad request\n", false, &[]),
    };
    let _ = stream.write_all(&bytes).await;
    let _ = stream.shutdown().await;
}

async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        if head.len() > MAX_HEAD {
            return None;
        }
        let n = stream.read(&mut chunk).await.ok().filter(|n| *n > 0)?;
        head.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8(head).ok()
}

fn reply(status: u16, kind: &str, body: &[u8], head: bool, extra: &[(&str, &str)]) -> Vec<u8> {
    let mut out = header(status, kind, body.len() as u64, extra).into_bytes();
    if !head {
        out.extend_from_slice(body);
    }
    out
}

fn header(status: u16, kind: &str, length: u64, extra: &[(&str, &str)]) -> String {
    let reason = match status {
        200 => "OK",
        301 => "Moved Permanently",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Request",
    };
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nConnection: close\r\n"
    );
    for (name, value) in extra {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    out
}

fn listed_type(file: &Path) -> Option<&'static str> {
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    Some(match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "txt" | "md" | "markdown" => PLAIN_TEXT,
        "csv" => "text/csv; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        _ => return None,
    })
}

/// Reads up to `TEXT_SAMPLE` bytes and rewinds, so the whole file can still be sent.
fn read_start(file: &mut File) -> std::io::Result<Vec<u8>> {
    let mut start = Vec::new();
    file.by_ref().take(TEXT_SAMPLE).read_to_end(&mut start)?;
    file.rewind()?;
    Ok(start)
}

/// Never a type a browser runs, whatever the content: only plain text or a download.
fn unlisted_type(start: &[u8], len: u64) -> &'static str {
    let utf8 = match std::str::from_utf8(start) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() && (start.len() as u64) < len,
    };
    if utf8 && !start.contains(&0) { PLAIN_TEXT } else { "application/octet-stream" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(target: &str, host: &str) -> String {
        format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nAccept: */*\r\n\r\n")
    }

    fn file<'a>(segments: &[&str], path: &'a str) -> Ask<'a> {
        Ask::File { segments: segments.iter().map(|s| s.to_string()).collect(), path, head: false }
    }

    #[test]
    fn a_request_reaches_a_file_only_through_its_token_and_a_loopback_host() {
        let host = "127.0.0.1:4000";
        assert_eq!(
            ask(&get("/tok/data/a.json?x=1", host), "tok", [4000]),
            file(&["data", "a.json"], "/tok/data/a.json")
        );
        assert_eq!(ask(&get("/tok/", "LOCALHOST:4000"), "tok", [4000]), file(&[], "/tok/"));
        assert_eq!(ask(&get("/tok", host), "tok", [4000]), Ask::Moved("/tok/".into()));
        assert_eq!(ask(&get("/other/a.json", host), "tok", [4000]), Ask::NotFound, "another token");
        assert_eq!(ask(&get("/a.json", host), "tok", [4000]), Ask::NotFound, "no token");
        assert_eq!(ask(&get("/tok/a.json", "evil.example:4000"), "tok", [4000]), Ask::NotFound, "rebinding");
        assert_eq!(ask(&get("/tok/a.json", "127.0.0.1:4001"), "tok", [4000]), Ask::NotFound, "another port");
        assert_eq!(ask("GET /tok/a.json HTTP/1.1\r\n\r\n", "tok", [4000]), Ask::NotFound, "no host");
        let two = "GET /tok/ HTTP/1.1\r\nHost: 127.0.0.1:4000\r\nHost: evil.example\r\n\r\n";
        assert_eq!(ask(two, "tok", [4000]), Ask::NotFound, "two hosts");
    }

    #[test]
    fn a_listed_extension_decides_the_type_in_either_case() {
        for (name, kind) in [
            ("notes.md", "text/plain; charset=utf-8"),
            ("NOTES.MARKDOWN", "text/plain; charset=utf-8"),
            ("clip.mov", "video/quicktime"),
            ("IMG_1.HEIC", "image/heic"),
            ("memo.m4a", "audio/mp4"),
        ] {
            assert_eq!(listed_type(Path::new(name)), Some(kind), "{name}");
        }
        for name in ["main.rs", "Makefile", ".gitignore", "page.xhtml"] {
            assert_eq!(listed_type(Path::new(name)), None, "{name}");
        }
    }

    #[test]
    fn an_unlisted_file_is_text_only_when_its_start_is_utf8_without_a_nul() {
        for (start, len, text, why) in [
            (&b""[..], 0, true, "empty"),
            ("fn main() {} // \u{e9}".as_bytes(), 18, true, "utf-8"),
            (b"<script>alert(1)</script>", 25, true, "markup is only text"),
            (b"caf\xc3", 9000, true, "a character cut by the end of the read"),
            (b"caf\xc3", 4, false, "a character cut by the end of the file"),
            (b"caf\xe9 noir", 9000, false, "latin-1"),
            (b"a\0b", 3, false, "a NUL"),
            (b"\xff\xfeh\0i\0", 6, false, "utf-16"),
        ] {
            let kind = if text { "text/plain; charset=utf-8" } else { "application/octet-stream" };
            assert_eq!(unlisted_type(start, len), kind, "{why}");
        }
    }

    #[test]
    fn a_path_never_climbs_out_of_its_folder() {
        let host = "127.0.0.1:4000";
        for target in ["/tok/../x", "/tok/a/%2e%2e/%2e%2e/x", "/tok/a%2fb", "/tok/a%5cb", "/tok/%00", "/tok/%zz"] {
            assert_eq!(ask(&get(target, host), "tok", [4000]), Ask::NotFound, "{target}");
        }
        assert_eq!(ask(&get("/tok/a%20b.html", host), "tok", [4000]), file(&["a b.html"], "/tok/a%20b.html"));
    }

    #[test]
    fn only_get_and_head_are_answered() {
        let head = "HEAD /tok/a HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n";
        assert_eq!(ask(head, "tok", [4000]), Ask::File { segments: vec!["a".into()], path: "/tok/a", head: true });
        let post = "POST /tok/a HTTP/1.1\r\nHost: 127.0.0.1:4000\r\n\r\n";
        assert_eq!(ask(post, "tok", [4000]), Ask::NotAllowed);
        assert_eq!(ask("GET /tok/a\r\n\r\n", "tok", [4000]), Ask::Bad);
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_a_folder_ends_a_watch_during_settling_even_if_served_again() {
        let dir = crate::test_tmp().join(format!("hc-watch-{}", crate::platform::random_hex()));
        std::fs::create_dir(&dir).unwrap();
        let canonical = dir.canonicalize().unwrap();
        let folder = canonical.to_str().unwrap();
        let sites = Sites::default();
        sites.serve(folder, FolderOwner::Persistent).await.unwrap();
        let root = sites.0.lock().await.sites[&canonical].root.clone();

        let watch = sites.watch(folder, Some("old stamp"), Duration::from_secs(5));
        tokio::pin!(watch);
        tokio::select! {
            biased;
            result = &mut watch => panic!("the watch answered while settling: {result:?}"),
            _ = tokio::time::sleep(WATCH_EVERY / 2) => {}
        }
        assert!(root.observation.lock().unwrap().last.is_some());

        assert!(sites.stop(folder).await.unwrap());
        sites.serve(folder, FolderOwner::Persistent).await.unwrap();
        assert_eq!(watch.await.unwrap_err().kind, "not_found");

        assert!(sites.stop(folder).await.unwrap());
        std::fs::remove_dir(&dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_answers_once_after_a_burst_of_writes_settles() {
        let current = Arc::new(Mutex::new("one".to_owned()));
        let read = {
            let current = current.clone();
            move || {
                let stamp = current.lock().unwrap().clone();
                async move { Ok(Some(stamp)) }
            }
        };

        let watch = settle_watch("one", Duration::from_secs(5), read.clone());
        tokio::pin!(watch);
        tokio::select! {
            biased;
            result = &mut watch => panic!("the watch answered before any write: {result:?}"),
            _ = tokio::time::sleep(WATCH_EVERY / 2) => {}
        }

        for body in ["burst 0", "burst 11", "burst 222"] {
            *current.lock().unwrap() = body.to_owned();
            tokio::select! {
                biased;
                result = &mut watch => panic!("the watch answered during the burst ({body}): {result:?}"),
                _ = tokio::time::sleep(WATCH_EVERY) => {}
            }
        }

        let (settled, changed) = watch.await.unwrap();
        assert!(changed);
        assert_eq!(settled, "burst 222");
        let (after_stamp, after_changed) = settle_watch(&settled, Duration::from_millis(500), read).await.unwrap();
        assert_eq!(after_stamp, settled);
        assert!(!after_changed);
    }

    async fn fetch(url: &str, file: &str) -> String {
        let (host, path) = url.strip_prefix("http://").and_then(|rest| rest.split_once('/')).unwrap();
        let mut stream = TcpStream::connect(host).await.unwrap();
        stream.write_all(get(&format!("/{path}{file}"), host).as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn a_watch_covers_the_files_its_site_has_served() {
        let dir = crate::test_tmp().join(format!("hc-served-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        std::fs::write(dir.join("index.html"), "<p>hi</p>").unwrap();
        std::fs::write(dir.join("lib/app.js"), "1").unwrap();
        std::fs::write(dir.join("notes.txt"), "a").unwrap();
        let folder = dir.to_str().unwrap();
        let sites = Sites::default();
        let url = sites.serve(folder, FolderOwner::Persistent).await.unwrap();
        let stamp = || async { sites.watch(folder, None, Duration::ZERO).await.unwrap().0 };

        let first = stamp().await;
        assert!(fetch(&url, "").await.starts_with("HTTP/1.1 200"));
        assert_eq!(stamp().await, first, "a file joins when served");
        std::fs::write(dir.join("notes.txt"), "ab").unwrap();
        assert_eq!(stamp().await, first, "a file no page loaded");
        std::fs::write(dir.join("index.html"), "<p>hello</p>").unwrap();
        let changed = stamp().await;
        assert_ne!(changed, first, "a served file");

        assert!(fetch(&url, "lib/app.js").await.starts_with("HTTP/1.1 200"));
        assert_eq!(stamp().await, changed, "a file fetched later joins");
        std::fs::remove_file(dir.join("lib/app.js")).unwrap();
        let deleted = stamp().await;
        assert_ne!(deleted, changed, "a served file deleted");
        std::fs::write(dir.join("lib/app.js"), "1").unwrap();
        let back = stamp().await;
        assert_ne!(back, deleted, "a deleted file back");

        assert!(fetch(&url, "data.json").await.starts_with("HTTP/1.1 404"));
        assert!(fetch(&url, "data.json").await.starts_with("HTTP/1.1 404"));
        assert_eq!(stamp().await, back, "a request that stays missing");
        std::fs::write(dir.join("data.json"), "{}").unwrap();
        assert_ne!(stamp().await, back, "a file a page got a 404 for appears");

        assert!(sites.stop(folder).await.unwrap());
        sites.serve(folder, FolderOwner::Persistent).await.unwrap();
        assert_ne!(stamp().await, first, "a stamp from an earlier serving");
        assert!(sites.stop(folder).await.unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn site(folder: PathBuf) -> Root {
        Root { folder, address: Arc::default(), serving: String::new(), observation: Mutex::default() }
    }

    fn load(root: &Root, request: &[&str]) {
        let request: Vec<String> = request.iter().map(|s| s.to_string()).collect();
        let (Found::File(file, path) | Found::Folder(Some((file, path)))) = find(root, &request) else { panic!() };
        root.observation.lock().unwrap().record(request, file_state(path, &file));
    }

    #[cfg(unix)]
    #[test]
    fn a_stamp_follows_what_a_served_request_reaches_inside_the_folder() {
        let dir = crate::test_tmp().join(format!("hc-retarget-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(dir.join("site/sub")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let folder = dir.join("site");
        for file in ["site/a.html", "site/b.html", "site/sub/c.html", "outside/c.html"] {
            std::fs::write(dir.join(file), "same").unwrap();
        }
        std::os::unix::fs::symlink("a.html", folder.join("page.html")).unwrap();
        let root = site(folder.clone());
        load(&root, &["page.html"]);
        load(&root, &["sub", "c.html"]);
        let first = stamp(&root);

        std::fs::remove_file(folder.join("page.html")).unwrap();
        std::os::unix::fs::symlink("b.html", folder.join("page.html")).unwrap();
        let retargeted = stamp(&root);
        assert_ne!(retargeted, first, "a symlink retargeted");

        let written = std::fs::metadata(folder.join("sub/c.html")).unwrap().modified().unwrap();
        std::fs::write(folder.join("sub/next.html"), "same").unwrap();
        File::options().write(true).open(folder.join("sub/next.html")).unwrap().set_modified(written).unwrap();
        std::fs::rename(folder.join("sub/next.html"), folder.join("sub/c.html")).unwrap();
        let replaced = stamp(&root);
        assert_ne!(replaced, retargeted, "a file replaced with the same size and modified time");

        std::fs::remove_dir_all(folder.join("sub")).unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), folder.join("sub")).unwrap();
        let escaped = stamp(&root);
        assert_ne!(escaped, replaced, "a file now reached only outside the folder");
        std::fs::write(dir.join("outside/c.html"), "changed outside").unwrap();
        assert_eq!(stamp(&root), escaped, "a write outside the folder");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct StampFixture(PathBuf);

    impl StampFixture {
        fn new() -> Self {
            let dir = crate::test_tmp().join(format!("hc-stamp-{}", crate::platform::random_hex()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for StampFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_stamp_fixture_is_removed_even_on_unwind() {
        let fixture = StampFixture::new();
        std::fs::write(fixture.0.join("page.html"), "a").unwrap();
        let dir = fixture.0.clone();
        let result = std::panic::catch_unwind(move || {
            let _fixture = fixture;
            panic!("interrupted fixture");
        });
        assert!(result.is_err());
        assert!(!dir.try_exists().unwrap());
    }

    #[test]
    fn a_stamp_tracks_only_requested_files() {
        let fixture = StampFixture::new();
        let dir = fixture.0.canonicalize().unwrap();
        std::fs::create_dir(dir.join("z")).unwrap();
        let unserved = dir.join("unserved.txt");
        let served = dir.join("z/page.html");
        std::fs::write(&unserved, "a").unwrap();
        std::fs::write(&served, "a").unwrap();
        let root = site(dir);
        load(&root, &["z", "page.html"]);
        let first = stamp(&root).unwrap();

        std::fs::write(&unserved, "ab").unwrap();
        assert_eq!(stamp(&root).unwrap(), first, "a write to an unrequested file");
        std::fs::write(&served, "ab").unwrap();
        assert_ne!(stamp(&root).unwrap(), first, "a write to a requested file in a subfolder");
        assert_eq!(root.observation.lock().unwrap().files.len(), 1);
    }

    #[test]
    fn a_stamp_changes_when_an_empty_folder_is_replaced() {
        let dir = crate::test_tmp().join(format!("hc-replace-{}", crate::platform::random_hex()));
        std::fs::create_dir(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let root = site(dir.clone());
        let first = stamp(&root).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(stamp(&root), None);
        std::fs::create_dir(&dir).unwrap();
        let next = stamp(&root).unwrap();
        assert_ne!(next, first);
        assert_eq!(stamp(&root), Some(next));
        std::fs::remove_dir(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_folder_is_missing() {
        let dir = crate::test_tmp().join(format!("hc-serve-{}", crate::platform::random_hex()));
        let site = dir.join("site");
        std::fs::create_dir_all(site.join("sub")).unwrap();
        std::fs::write(dir.join("secret.txt"), "secret").unwrap();
        std::fs::write(site.join("sub/index.html"), "hi").unwrap();
        std::os::unix::fs::symlink(dir.join("secret.txt"), site.join("link.txt")).unwrap();
        std::os::unix::fs::symlink("sub/index.html", site.join("inside.html")).unwrap();
        let site = std::fs::canonicalize(&site).unwrap();
        let root = self::site(site);
        let at = |s: &[&str]| find(&root, &s.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let index = Path::new("sub/index.html");
        assert!(matches!(at(&["link.txt"]), Found::Missing), "a symlink out");
        assert!(matches!(at(&["inside.html"]), Found::File(_, path) if path == index));
        assert!(matches!(at(&["sub"]), Found::Folder(Some((_, path))) if path == index), "a folder's index");
        assert!(matches!(at(&[]), Found::Folder(None)), "a folder without an index");
        assert!(matches!(at(&["nope"]), Found::Missing));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
