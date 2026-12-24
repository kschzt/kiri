//! Storage-only REAPI. One persistent authenticated channel; no execution client.
use crate::{proto as p, Blob};
use anyhow::{anyhow, bail, ensure, Context as _, Result};
use futures_util::{stream, StreamExt, TryStreamExt};
use hyper_util::{client::legacy::connect::HttpConnector, rt::TokioIo};
use prost::Message;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    future::Future,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    pin::{pin, Pin},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpStream, UnixStream},
    sync::{mpsc, OnceCell, Semaphore, SemaphorePermit},
};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    client::Grpc,
    codec::ProstCodec,
    codegen::http::uri::PathAndQuery,
    transport::{Channel, ClientTlsConfig, Endpoint},
    Code, Request,
};
use tower::Service;

const MAX_BATCH: u64 = 3 << 20;
const SMALL: u64 = 512 << 10;
// Tonic limits the protobuf body, not the five-byte gRPC message prefix.
const BODY_LIMIT: usize = (16 << 20) - 5;
const WINDOW: usize = 8;
/// A build waits for what it fetches, and nobody for what is published. So each object of a
/// publication waits until nothing is fetched, but at most this long.
const GIVE_WAY: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(600);
// Static context is safe for the CLI to print; preserve inner RPC statuses separately.
const CLIENT_DEADLINE: &str = "storage client deadline exceeded";
const GET: &str = "/build.bazel.remote.execution.v2.ActionCache/GetActionResult";
const UPDATE: &str = "/build.bazel.remote.execution.v2.ActionCache/UpdateActionResult";
const FIND: &str = "/build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs";
const BATCH_GET: &str = "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchReadBlobs";
const BATCH_PUT: &str =
    "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchUpdateBlobs";

const ASK: &str = "/build.bazel.remote.execution.v2.Capabilities/GetCapabilities";
const STREAM_GET: &str = "/google.bytestream.ByteStream/Read";
const STREAM_PUT: &str = "/google.bytestream.ByteStream/Write";
const METHODS: [&str; 8] = [
    GET, UPDATE, FIND, BATCH_GET, BATCH_PUT, STREAM_GET, STREAM_PUT, ASK,
];

const LOOK: Duration = Duration::from_millis(100);
/// How long a server that hangs is waited for, and a busy one that has to confirm what it
/// received: that can take as long as its disk does.
pub const SILENT: Duration = Duration::from_secs(3);
const CONFIRM: Duration = Duration::from_secs(30);
/// A server that does not answer.
#[derive(Debug)]
pub struct Unreachable;
impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no answer")
    }
}

// Released on status errors, timeout and cancellation as well as normal completion.
struct Flight<'a>(&'a Remote, bool);
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Relaxed);
        self.0.writing.fetch_sub(self.1.into(), Relaxed);
    }
}

pub struct Remote {
    channel: Channel,
    slots: Semaphore,
    /// Locked by everyone who fetches from a store. Each compile can have a process and a
    /// connection of its own, and all of them use the same line.
    pub fetching: Option<PathBuf>,
    in_flight: AtomicU64,
    /// Those of them that send contents or a result.
    writing: AtomicU64,
    peak: AtomicU64,
    by_method: [AtomicU64; METHODS.len()],
    put_objects: AtomicU64,
    scope: String,
    writer: bool,
    zstd: OnceCell<bool>,
    calls: AtomicU64,
    lookups: AtomicU64,
    read_objects: AtomicU64,
    write_calls: AtomicU64,
    updates: AtomicU64,
    uploaded: AtomicU64,
    downloaded: AtomicU64,
    /// Bytes on the line, in both directions.
    moved: Arc<AtomicU64>,
    /// Somebody gave up waiting for it.
    hangs: AtomicBool,
}

fn batches(keys: impl IntoIterator<Item = Blob>) -> Vec<Vec<Blob>> {
    let mut result = Vec::new();
    let mut batch = Vec::new();
    let mut total = 0;
    for key in keys {
        if key.size > SMALL {
            result.push(vec![key]);
            continue;
        }
        if total + key.size > MAX_BATCH || batch.len() == 128 {
            result.push(std::mem::take(&mut batch));
            total = 0;
        }
        total += key.size;
        batch.push(key);
    }
    if !batch.is_empty() {
        result.push(batch);
    }
    result.sort_by_key(|v| std::cmp::Reverse(v.iter().map(|b| b.size).sum::<u64>()));
    result
}

// Recipe index, not a claim that the recipe itself is remotely executable.
fn index(recipe: &Blob) -> (Blob, [Vec<u8>; 3]) {
    let empty = Vec::new();
    let command = p::Command {
        arguments: vec![
            "kiri-index-v1".into(),
            recipe.hash.clone(),
            recipe.size.to_string(),
        ],
        output_paths: vec!["manifest".into()],
    }
    .encode_to_vec();
    let action = p::Action {
        command: Some((&Blob::bytes(&command)).into()),
        root: Some((&Blob::bytes(&empty)).into()),
    }
    .encode_to_vec();
    (Blob::bytes(&action), [empty, command, action])
}

fn extract(result: p::ActionResult) -> Result<Blob> {
    ensure!(
        result.exit == 0 && result.files.len() == 1,
        "bad action result"
    );
    let file = result.files.into_iter().next().unwrap();
    ensure!(file.path == "manifest", "bad manifest path");
    let digest = p::Digest::parse(file.digest)?;
    ensure!(digest.size <= 96 << 20, "manifest too large");
    Ok(digest)
}

fn session_id() -> Result<String> {
    let mut bytes = [0; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let s = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &s[..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..]
    ))
}

// bb-storage may omit the default OK status, never the item or its digest.
// A successful RPC can still contain individual errors (e.g. PERMISSION_DENIED).
fn item_ok(status: Option<p::Status>) -> bool {
    status.is_none_or(|s| s.code == 0)
}

fn checked_update(mut pending: BTreeSet<Blob>, reply: p::BatchUpdateResponse) -> Result<u64> {
    let mut bytes = 0;
    for item in reply.items {
        let key = p::Digest::parse(item.digest)?;
        ensure!(
            pending.remove(&key) && item_ok(item.status),
            "upload refused"
        );
        bytes += key.size;
    }
    ensure!(pending.is_empty(), "incomplete upload");
    Ok(bytes)
}

fn checked_batch(keys: Vec<Blob>, reply: p::BatchReadResponse) -> Result<Vec<(Blob, Vec<u8>)>> {
    let mut pending: BTreeSet<_> = keys.into_iter().collect();
    let mut checked = Vec::new();
    for item in reply.items {
        if item.status.as_ref().is_some_and(|s| s.code == 5) {
            bail!(tonic::Status::not_found("CAS object not found"));
        }
        let b = p::Digest::parse(item.digest)?;
        ensure!(
            pending.remove(&b)
                && item_ok(item.status)
                && item.compressor == 0
                && Blob::bytes(&item.data) == b,
            "invalid batch object"
        );
        checked.push((b, item.data));
    }
    ensure!(pending.is_empty(), "incomplete batch");
    Ok(checked)
}

/// Connect to a socket. When many compiles start at once, more may knock than a server lets
/// wait. Linux then says so at once instead of waiting, so do that here; the caller has a limit.
async fn attach(socket: &Path) -> io::Result<UnixStream> {
    loop {
        match UnixStream::connect(socket).await {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            done => return done,
        }
    }
}
/// Connect to `reapi+unix:///socket`, `grpc://host:port`, or `grpcs://host:port`,
/// which is encrypted and checked against the certificates this machine trusts. `moved` counts
/// the bytes.
async fn channel(url: &str, moved: Arc<AtomicU64>) -> Result<Channel> {
    if let Some(socket) = url.strip_prefix("reapi+unix://") {
        let socket = std::path::PathBuf::from(socket);
        let connector = tower::service_fn(move |_: tonic::transport::Uri| {
            let (socket, moved) = (socket.clone(), moved.clone());
            async move {
                let s = attach(&socket).await?;
                Ok::<_, io::Error>(TokioIo::new(Line(s, moved, |_| ())))
            }
        });
        let endpoint = Endpoint::from_static("http://localhost");
        return Ok(wide(endpoint).connect_with_connector(connector).await?);
    }
    let endpoint = if let Some(host) = url.strip_prefix("grpcs://") {
        Endpoint::from_shared(format!("https://{host}"))?
            .tls_config(ClientTlsConfig::new().with_native_roots())?
    } else {
        let host = url.strip_prefix("grpc://").with_context(|| {
            format!("unknown address {url}; use file://, grpc://, grpcs:// or reapi+unix://")
        })?;
        Endpoint::from_shared(format!("http://{host}"))?
    };
    let mut tcp = HttpConnector::new();
    tcp.enforce_http(false);
    tcp.set_nodelay(true);
    let connector = tower::service_fn(move |to: tonic::transport::Uri| {
        let (made, moved) = (tcp.call(to), moved.clone());
        async move {
            let line = |s: TokioIo<TcpStream>| Line(s.into_inner(), moved, prompt);
            made.await.map(|s| TokioIo::new(line(s)))
        }
    });
    Ok(wide(endpoint).connect_with_connector(connector).await?)
}
/// Confirm what arrived at once. Many servers send an answer in two small parts and hold the
/// second until the first is confirmed, for which Linux takes 40 ms. It forgets this after a
/// while, so it is asked for after every read. Other systems have no such option.
fn prompt(_s: &TcpStream) {
    #[cfg(target_os = "linux")]
    let _ = _s.set_quickack(true);
}
/// A connection, the count of its bytes, and what to do after a read.
struct Line<S>(S, Arc<AtomicU64>, fn(&S));
impl<S: AsyncRead + Unpin> AsyncRead for Line<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.0).poll_read(cx, buf);
        if read.is_ready() {
            self.1
                .fetch_add((buf.filled().len() - before) as u64, Relaxed);
            self.2(&self.0);
        }
        read
    }
}
impl<S> Line<S> {
    fn wrote(&self, n: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if let Poll::Ready(Ok(n)) = n {
            self.1.fetch_add(n as u64, Relaxed);
        }
        n
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Line<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = Pin::new(&mut self.0).poll_write(cx, buf);
        self.wrote(n)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        parts: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let n = Pin::new(&mut self.0).poll_write_vectored(cx, parts);
        self.wrote(n)
    }
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
/// What a server may send before it hears that it arrived. A window that adapts starts at
/// 64 KiB for the whole connection, and a build would wait while it grows.
pub(crate) fn wide(endpoint: Endpoint) -> Endpoint {
    const STREAM: u32 = 8 << 20;
    endpoint
        .initial_stream_window_size(STREAM)
        .initial_connection_window_size(STREAM * WINDOW as u32)
}

impl Remote {
    pub async fn connect(url: &str, scope: &str, writer: bool) -> Result<Self> {
        let moved = Arc::default();
        let channel = channel(url, Arc::clone(&moved)).await?;
        let new = Self::from_channel(channel, scope, writer);
        Ok(Self { moved, ..new })
    }
    /// Whether the server takes and sends large objects as zstd. Digests stay those of
    /// the contents.
    async fn zstd(&self, slot: &SemaphorePermit<'_>) -> bool {
        let ask = || async {
            let instance = self.scope.clone();
            let q = p::Many {
                instance,
                digests: vec![],
            };
            let can: Result<p::Capabilities> = self.unary_in(slot, ASK, q).await;
            let cache = can.ok().and_then(|c| c.cache).unwrap_or_default();
            cache.compressors.contains(&1)
        };
        *self.zstd.get_or_init(ask).await
    }
    // An empty instance name has no path segment.
    fn resource(&self, rest: String) -> String {
        if self.scope.is_empty() {
            rest
        } else {
            format!("{}/{rest}", self.scope)
        }
    }
    pub fn from_channel(channel: Channel, scope: &str, writer: bool) -> Self {
        Self {
            channel,
            scope: scope.to_owned(),
            writer,
            zstd: OnceCell::new(),
            slots: Semaphore::new(WINDOW),
            fetching: None,
            by_method: Default::default(),
            peak: 0.into(),
            in_flight: 0.into(),
            writing: 0.into(),
            put_objects: 0.into(),
            calls: 0.into(),
            lookups: 0.into(),
            read_objects: 0.into(),
            write_calls: 0.into(),
            updates: 0.into(),
            uploaded: 0.into(),
            downloaded: 0.into(),
            moved: Default::default(),
            hangs: false.into(),
        }
    }
    pub fn stats(&self) -> serde_json::Value {
        let methods: BTreeMap<_, _> = METHODS
            .iter()
            .zip(&self.by_method)
            .map(|(p, n)| (p.rsplit('/').next().unwrap(), n.load(Relaxed)))
            .collect();
        serde_json::json!({"rpcs":self.calls.load(Relaxed), "rpc_attempts_by_method":methods,
            "in_flight":self.in_flight.load(Relaxed), "peak_in_flight":self.peak.load(Relaxed),
            "put_object_attempts":self.put_objects.load(Relaxed), "lookup_attempts":self.lookups.load(Relaxed),
            "read_attempts":self.read_objects.load(Relaxed), "write_attempts":self.write_calls.load(Relaxed),
            "ac_updates":self.updates.load(Relaxed), "cas_upload_bytes":self.uploaded.load(Relaxed),
            "cas_download_bytes":self.downloaded.load(Relaxed), "wire_bytes":null})
    }
    /// Holds the lock until the file is dropped.
    fn fetches(&self) -> Option<fs::File> {
        let file = fs::File::create(self.fetching.as_ref()?).ok()?;
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
        Some(file)
    }
    async fn nobody_fetches(&self) {
        let open = |p| fs::File::create(p).ok();
        let Some(file) = self.fetching.as_ref().and_then(open) else {
            return;
        };
        while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    /// Wait for `f`, unless the server hangs: a call is open and nothing is on the line. It
    /// does not hang while something is packed, or gives way to what others fetch. Whoever finds
    /// out first does so for all who wait: their calls end with something on the line.
    pub async fn unless_silent<T>(&self, f: impl Future<Output = Result<T>>) -> Result<T> {
        let mut f = pin!(f);
        let now = tokio::time::Instant::now;
        let mut last = (now(), self.moved.load(Relaxed));
        loop {
            if let Ok(done) = tokio::time::timeout(LOOK, &mut f).await {
                return done;
            }
            let moved = self.moved.load(Relaxed);
            if moved != last.1 || self.in_flight.load(Relaxed) == 0 {
                last = (now(), moved);
            }
            let limit = match self.writing.load(Relaxed) {
                0 => SILENT,
                _ => CONFIRM,
            };
            if now() - last.0 >= limit {
                self.hangs.store(true, Relaxed);
            }
            ensure!(!self.hangs.load(Relaxed), Unreachable);
        }
    }
    async fn slot(&self) -> Result<SemaphorePermit<'_>> {
        Ok(self.slots.acquire().await?)
    }
    async fn grpc(&self) -> Result<Grpc<Channel>> {
        let mut g = Grpc::new(self.channel.clone())
            .max_decoding_message_size(BODY_LIMIT)
            .max_encoding_message_size(BODY_LIMIT);
        g.ready()
            .await
            .map_err(|_| anyhow!("storage unavailable"))?;
        Ok(g)
    }
    fn start(&self, _slot: &SemaphorePermit<'_>, path: &'static str) -> Flight<'_> {
        let n = self.in_flight.fetch_add(1, Relaxed) + 1;
        self.peak.fetch_max(n, Relaxed);
        self.calls.fetch_add(1, Relaxed);
        if let Some(i) = METHODS.iter().position(|&p| p == path) {
            self.by_method[i].fetch_add(1, Relaxed);
        }
        let writes = [UPDATE, BATCH_PUT, STREAM_PUT].contains(&path);
        self.writing.fetch_add(writes.into(), Relaxed);
        Flight(self, writes)
    }
    async fn unary<I, O>(&self, path: &'static str, input: I) -> Result<O>
    where
        I: Message + Send + Sync + 'static,
        O: Message + Default + Send + Sync + 'static,
    {
        let slot = self.slot().await?;
        self.unary_in(&slot, path, input).await
    }
    async fn unary_in<I, O>(
        &self,
        slot: &SemaphorePermit<'_>,
        path: &'static str,
        input: I,
    ) -> Result<O>
    where
        I: Message + Send + Sync + 'static,
        O: Message + Default + Send + Sync + 'static,
    {
        ensure!(
            input.encoded_len() <= BODY_LIMIT,
            "oversize storage message"
        );
        let mut req = Request::new(input);
        req.set_timeout(TIMEOUT);
        let _rpc = self.start(slot, path);
        let mut g = self.grpc().await?;
        let reply = tokio::time::timeout(
            TIMEOUT,
            g.unary(
                req,
                PathAndQuery::from_static(path),
                ProstCodec::<I, O>::default(),
            ),
        )
        .await
        .context(CLIENT_DEADLINE)?;
        Ok(reply?.into_inner())
    }
    /// Execution-instance AC read keyed by the actual Command/input Action, never index(recipe).
    #[cfg(feature = "remote-execution")]
    pub(crate) async fn get_executable_action<O: Message + Default + Send + Sync + 'static>(
        &self,
        action: &Blob,
    ) -> Result<Option<O>> {
        action.validate()?;
        let req = p::Get {
            instance: self.scope.clone(),
            action: Some(action.into()),
        };
        self.lookups.fetch_add(1, Relaxed);
        match self.unary(GET, req).await {
            Ok(value) => Ok(Some(value)),
            Err(e)
                if e.downcast_ref::<tonic::Status>()
                    .is_some_and(|s| s.code() == Code::NotFound) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
    pub async fn lookup(&self, recipe: &Blob) -> Result<Option<Blob>> {
        recipe.validate()?;
        let req = p::Get {
            instance: self.scope.clone(),
            action: Some((&index(recipe).0).into()),
        };
        self.lookups.fetch_add(1, Relaxed);
        match self.unary(GET, req).await {
            Ok(value) => Ok(Some(extract(value)?)),
            Err(e)
                if e.downcast_ref::<tonic::Status>()
                    .is_some_and(|s| s.code() == Code::NotFound) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
    /// The index and its referenced content share one deduplicated CAS phase.
    /// A failed/missing per-object acknowledgement must never reach the AC update.
    pub async fn publish_files(
        &self,
        recipe: &Blob,
        manifest: &Blob,
        mut files: BTreeMap<Blob, PathBuf>,
        tmp: &Path,
    ) -> Result<()> {
        ensure!(self.writer, "reader cannot publish");
        recipe.validate()?;
        manifest.validate()?;
        ensure!(
            manifest.size <= 96 << 20 && files.contains_key(manifest),
            "invalid publication record"
        );
        let (action, parts) = index(recipe);
        let scratch = tempfile::tempdir_in(tmp)?;
        for part in parts {
            let b = Blob::bytes(&part);
            if let std::collections::btree_map::Entry::Vacant(entry) = files.entry(b) {
                let path = scratch.path().join(&entry.key().hash);
                fs::write(&path, part)?;
                entry.insert(path);
            }
        }
        self.send(&files, true).await?;
        let result = p::ActionResult {
            files: vec![p::OutputFile {
                path: "manifest".into(),
                digest: Some(manifest.into()),
            }],
            exit: 0,
        };
        self.write_calls.fetch_add(1, Relaxed);
        let ack = self
            .unary(
                UPDATE,
                p::Update {
                    instance: self.scope.clone(),
                    action: Some((&action).into()),
                    result: Some(result),
                },
            )
            .await?;
        ensure!(extract(ack)? == *manifest, "AC publication mismatch");
        self.updates.fetch_add(1, Relaxed);
        Ok(())
    }
    fn many(&self, keys: &[Blob]) -> p::Many {
        p::Many {
            instance: self.scope.clone(),
            digests: keys.iter().map(Into::into).collect(),
        }
    }
    /// Which of these the server does not have.
    pub(crate) async fn missing(&self, keys: &BTreeSet<Blob>) -> Result<BTreeSet<Blob>> {
        if keys.is_empty() {
            return Ok(BTreeSet::new());
        }
        ensure!(keys.len() <= 128, "too many graph inputs");
        let requested: Vec<_> = keys.iter().cloned().collect();
        let reply: p::Missing = self.unary(FIND, self.many(&requested)).await?;
        let mut missing = BTreeSet::new();
        for d in reply.digests {
            let b = p::Digest::parse(Some(d))?;
            ensure!(keys.contains(&b) && missing.insert(b), "bad missing set");
        }
        Ok(missing)
    }
    /// For something that is needed now, such as the inputs of a remote action.
    pub async fn put(&self, files: &BTreeMap<Blob, PathBuf>) -> Result<()> {
        self.send(files, false).await
    }
    async fn send(&self, files: &BTreeMap<Blob, PathBuf>, give_way: bool) -> Result<()> {
        ensure!(self.writer, "reader cannot upload");
        for key in files.keys() {
            key.validate()?;
        }
        let keys: Vec<_> = files.keys().cloned().collect();
        let chunks: Vec<Vec<Blob>> = keys.chunks(512).map(<[_]>::to_vec).collect();
        let groups: Vec<Vec<Blob>> = stream::iter(chunks)
            .map(|chunk| async move {
                let missing: p::Missing = self.unary(FIND, self.many(&chunk)).await?;
                let mut selected = BTreeSet::new();
                for d in missing.digests {
                    let key = p::Digest::parse(Some(d))?;
                    ensure!(
                        chunk.binary_search(&key).is_ok() && selected.insert(key),
                        "bad missing set"
                    );
                }
                Ok::<_, anyhow::Error>(selected.into_iter().collect())
            })
            .buffer_unordered(WINDOW)
            .try_collect()
            .await?;
        stream::iter(batches(groups.into_iter().flatten()))
            .map(|chunk| async move {
                if give_way {
                    let _ = tokio::time::timeout(GIVE_WAY, self.nobody_fetches()).await;
                }
                // Admit before loading a batch, not after buffering its payload.
                let slot = self.slot().await?;
                self.put_objects.fetch_add(chunk.len() as u64, Relaxed);
                if chunk[0].size > SMALL {
                    let key = &chunk[0];
                    return tokio::time::timeout(TIMEOUT, self.upload(&slot, key, &files[key]))
                        .await
                        .context(CLIENT_DEADLINE)?;
                }
                let mut pending = BTreeSet::new();
                let mut items = Vec::new();
                for b in chunk {
                    let mut data = vec![0; b.size as usize];
                    let mut file = File::open(&files[&b]).await?;
                    file.read_exact(&mut data).await?;
                    ensure!(
                        file.read(&mut [0; 1]).await? == 0 && Blob::bytes(&data) == b,
                        "input changed"
                    );
                    items.push(p::WriteItem {
                        digest: Some((&b).into()),
                        data,
                    });
                    pending.insert(b);
                }
                self.write_calls.fetch_add(1, Relaxed);
                let ack: p::BatchUpdateResponse = self
                    .unary_in(
                        &slot,
                        BATCH_PUT,
                        p::BatchUpdate {
                            instance: self.scope.clone(),
                            items,
                        },
                    )
                    .await?;
                self.uploaded
                    .fetch_add(checked_update(pending, ack)?, Relaxed);
                Ok(())
            })
            .buffer_unordered(WINDOW)
            .try_collect::<Vec<_>>()
            .await?;
        Ok(())
    }
    async fn upload(&self, slot: &SemaphorePermit<'_>, b: &Blob, source: &Path) -> Result<()> {
        let zstd = !is_packed(source)? && self.zstd(slot).await;
        let kind = if zstd {
            "compressed-blobs/zstd"
        } else {
            "blobs"
        };
        let id = session_id()?;
        let name = format!("uploads/{id}/{kind}/{}/{}", b.hash, b.size);
        let _rpc = self.start(slot, STREAM_PUT);
        let mut grpc = self.grpc().await?;
        let (tx, rx) = mpsc::channel(2);
        // What the server has to have received, known once everything was sent.
        let whole = Arc::new(AtomicU64::new(0));
        let mut to = Sending {
            to: tx,
            resource: self.resource(name),
            offset: 0,
            data: Vec::new(),
            whole: whole.clone(),
        };
        let (b, source) = (b.clone(), source.to_owned());
        let size = b.size;
        let feed = tokio::task::spawn_blocking(move || {
            let from = fs::File::open(source)?.take(b.size + 1);
            let read = if zstd {
                let mut packed = zstd::Encoder::new(&mut to, 1)?;
                let read = Blob::read(Copying(from, &mut packed))?;
                packed.finish()?;
                read
            } else {
                Blob::read(Copying(from, &mut to))?
            };
            ensure!(read == b, "input changed");
            Ok(to.end()?)
        });
        let messages = ReceiverStream::new(rx);
        let send = async {
            self.write_calls.fetch_add(1, Relaxed);
            let response = grpc
                .client_streaming(
                    Request::new(messages),
                    PathAndQuery::from_static(STREAM_PUT),
                    ProstCodec::<p::Write, p::Written>::default(),
                )
                .await?;
            Ok::<_, anyhow::Error>(response.into_inner())
        };
        // A server that has the object already may answer early: then nobody reads the
        // rest, and that is neither a failure nor an acknowledgement.
        tokio::pin!(send);
        let reply = tokio::select! {
            biased;
            ack = &mut send => ack?,
            sent = feed => {
                let closed = |e: &anyhow::Error| {
                    let e = e.downcast_ref::<io::Error>();
                    e.is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
                };
                match sent? {
                    Err(e) if !closed(&e) => return Err(e),
                    _ => send.await?,
                }
            }
        };
        // Compressed, the standard has -1 for an object that is there already.
        let whole = whole.load(Relaxed);
        let good = match zstd {
            true => reply.committed == -1 || whole > 0 && reply.committed == whole as i64,
            false => reply.committed == size as i64,
        };
        ensure!(good, "short upload");
        self.uploaded.fetch_add(size, Relaxed);
        Ok(())
    }
    /// Coalesce duplicate digests before dispatch. All files remain in unpublished scratch.
    pub async fn fetch(&self, files: &BTreeMap<Blob, PathBuf>) -> Result<()> {
        let _fetching = self.fetches();
        for key in files.keys() {
            key.validate()?;
        }
        stream::iter(batches(files.keys().cloned()))
            .map(|chunk| async move {
                let slot = self.slot().await?;
                self.read_objects.fetch_add(chunk.len() as u64, Relaxed);
                if chunk[0].size > SMALL {
                    let key = &chunk[0];
                    return tokio::time::timeout(TIMEOUT, self.download(&slot, key, &files[key]))
                        .await
                        .context(CLIENT_DEADLINE)?;
                }
                let response: p::BatchReadResponse =
                    self.unary_in(&slot, BATCH_GET, self.many(&chunk)).await?;
                for (b, data) in checked_batch(chunk, response)? {
                    let dest = &files[&b];
                    let (mut file, path) = staging(dest)?;
                    file.write_all(&data).await?;
                    file.flush().await?;
                    path.persist_noclobber(dest)?;
                    self.downloaded.fetch_add(b.size, Relaxed);
                }
                Ok(())
            })
            .buffer_unordered(WINDOW)
            .try_collect::<Vec<_>>()
            .await?;
        Ok(())
    }
    async fn download(&self, slot: &SemaphorePermit<'_>, b: &Blob, dest: &Path) -> Result<()> {
        let packed = dest.extension().is_some_and(|e| e == "zst");
        let zstd = !packed && self.zstd(slot).await;
        let kind = if zstd {
            "compressed-blobs/zstd"
        } else {
            "blobs"
        };
        let resource = self.resource(format!("{kind}/{}/{}", b.hash, b.size));
        let req = p::Read { resource };
        ensure!(req.encoded_len() <= BODY_LIMIT, "oversize storage message");
        let _rpc = self.start(slot, STREAM_GET);
        let mut grpc = self.grpc().await?;
        let mut chunks = grpc
            .server_streaming(
                Request::new(req),
                PathAndQuery::from_static(STREAM_GET),
                ProstCodec::<p::Read, p::Chunk>::default(),
            )
            .await?
            .into_inner();
        let (file, path) = staging(dest)?;
        let mut file = file.into_std().await;
        let (tx, rx) = mpsc::channel(4);
        let limit = b.size + 1;
        let made = tokio::task::spawn_blocking(move || {
            let from = Receiving(rx, io::Cursor::default());
            if zstd {
                Blob::read(Copying(zstd::Decoder::new(from)?.take(limit), &mut file))
            } else {
                Blob::read(Copying(from.take(limit), &mut file))
            }
        });
        while let Some(chunk) = chunks.message().await? {
            // Its reader has stopped at an error, or has more than it should.
            if tx.send(chunk.data).await.is_err() {
                break;
            }
        }
        drop(tx);
        ensure!(made.await?? == *b, "corrupt stream");
        path.persist_noclobber(dest)?;
        self.downloaded.fetch_add(b.size, Relaxed);
        Ok(())
    }
}
/// Whether a file is zstd itself. Compressing it again would only take time.
pub(crate) fn is_packed(file: &Path) -> io::Result<bool> {
    let mut start = Vec::new();
    fs::File::open(file)?.take(4).read_to_end(&mut start)?;
    Ok(start == 0xFD2F_B528_u32.to_le_bytes())
}
/// Reads the first and writes it to the second.
pub(crate) struct Copying<R, W>(pub R, pub W);
impl<R: Read, W: Write> Read for Copying<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.write_all(&buf[..n])?;
        Ok(n)
    }
}
/// The messages of one upload.
struct Sending {
    to: mpsc::Sender<p::Write>,
    resource: String,
    offset: u64,
    data: Vec<u8>,
    whole: Arc<AtomicU64>,
}
impl Sending {
    fn send(&mut self, finish: bool) -> io::Result<()> {
        let data = std::mem::take(&mut self.data);
        let offset = self.offset as i64;
        self.offset += data.len() as u64;
        if finish {
            self.whole.store(self.offset, Relaxed);
        }
        let resource = self.resource.clone();
        let message = p::Write {
            resource,
            offset,
            finish,
            data,
        };
        let sent = self.to.blocking_send(message);
        sent.map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
    fn end(mut self) -> io::Result<()> {
        self.send(true)
    }
}
impl Write for Sending {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // The last message says so: keep it until the contents were checked.
        if self.data.len() + buf.len() > 256 << 10 && !self.data.is_empty() {
            self.send(false)?;
        }
        self.data.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
/// The contents of the messages of one download.
struct Receiving(mpsc::Receiver<Vec<u8>>, io::Cursor<Vec<u8>>);
impl Read for Receiving {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // An empty message only says that the server is still there.
        while self.1.position() == self.1.get_ref().len() as u64 {
            match self.0.blocking_recv() {
                Some(data) => self.1 = io::Cursor::new(data),
                None => return Ok(0),
            }
        }
        Read::read(&mut self.1, buf)
    }
}

// Same-directory no-clobber installation only after verified completion. On
// timeout, error or cancellation the private pathname is removed by TempPath.
fn staging(dest: &Path) -> Result<(File, tempfile::TempPath)> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("no destination parent"))?;
    let (file, path) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
    Ok((File::from_std(file), path))
}

#[cfg(test)]
mod transport_tests;
#[cfg(test)]
pub(crate) mod unary_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn batch_update_accepts_omitted_ok_but_requires_every_digest_once() {
        let a = Blob::bytes(b"a");
        let b = Blob::bytes(b"bb");
        let first = p::WriteStatus {
            digest: Some((&a).into()),
            status: None,
        };
        let second = p::WriteStatus {
            digest: Some((&b).into()),
            status: Some(p::Status { code: 0 }),
        };
        let check = |items| {
            checked_update(
                BTreeSet::from([a.clone(), b.clone()]),
                p::BatchUpdateResponse { items },
            )
        };
        assert_eq!(check(vec![second.clone(), first.clone()]).unwrap(), 3);
        assert!(check(vec![first.clone()]).is_err());
        assert!(check(vec![first.clone(), first.clone(), second.clone()]).is_err());
        assert!(check(vec![
            first.clone(),
            p::WriteStatus {
                digest: None,
                status: None
            }
        ])
        .is_err());
        assert!(check(vec![
            first.clone(),
            p::WriteStatus {
                digest: Some((&Blob::bytes(b"other")).into()),
                status: None
            }
        ])
        .is_err());
        assert!(check(vec![
            first,
            p::WriteStatus {
                status: Some(p::Status { code: 7 }),
                ..second
            }
        ])
        .is_err());
    }

    #[test]
    fn batch_rejects_missing_duplicate_unsolicited_failed_and_corrupted_items() {
        let key = Blob::bytes(b"a");
        let good = p::ReadItem {
            digest: Some((&key).into()),
            data: vec![b'a'],
            status: Some(p::Status { code: 0 }),
            compressor: 0,
        };
        let check = |items| checked_batch(vec![key.clone()], p::BatchReadResponse { items });
        assert!(check(vec![good.clone()]).is_ok());
        let implicit = p::ReadItem {
            status: None,
            ..good.clone()
        };
        assert_eq!(
            check(vec![implicit.clone()]).unwrap(),
            vec![(key.clone(), vec![b'a'])]
        );
        assert!(check(vec![p::ReadItem {
            digest: None,
            ..implicit.clone()
        }])
        .is_err());
        assert!(check(vec![p::ReadItem {
            data: vec![],
            ..implicit.clone()
        }])
        .is_err());
        assert!(check(vec![p::ReadItem {
            data: vec![b'b'],
            ..implicit.clone()
        }])
        .is_err());
        assert!(check(vec![p::ReadItem {
            compressor: 1,
            ..implicit.clone()
        }])
        .is_err());
        assert!(check(vec![p::ReadItem {
            status: Some(p::Status { code: 7 }),
            ..implicit
        }])
        .is_err());
        assert!(check(vec![]).is_err());
        assert!(check(vec![good.clone(), good.clone()]).is_err());
        assert!(check(vec![p::ReadItem {
            data: vec![b'b'],
            ..good.clone()
        }])
        .is_err());
        assert!(check(vec![p::ReadItem {
            status: Some(p::Status { code: 5 }),
            ..good.clone()
        }])
        .is_err());
        assert!(check(vec![p::ReadItem {
            digest: Some((&Blob::bytes(b"b")).into()),
            data: vec![b'b'],
            ..good
        }])
        .is_err());
    }

    #[test]
    fn batch_limits_include_count_and_bytes() {
        let groups = batches((0..400).map(|i| Blob {
            hash: format!("{i:064x}"),
            size: match i {
                0..=200 => 5,
                201..=398 => SMALL,
                _ => SMALL + 1,
            },
        }));
        assert_eq!(groups.iter().map(Vec::len).sum::<usize>(), 400);
        for group in groups {
            assert!(group.len() <= 128);
            assert!(group.len() == 1 || group.iter().map(|b| b.size).sum::<u64>() <= MAX_BATCH);
        }
    }
    /// Over the whole connection, not only at its beginning.
    #[tokio::test]
    async fn answers_in_two_parts_do_not_wait() -> Result<()> {
        const TIMES: u32 = 100;
        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let to = server.local_addr()?;
        let answer = std::thread::spawn(move || -> io::Result<()> {
            // Without TCP_NODELAY the second part leaves when the first is confirmed.
            let (mut peer, _) = server.accept()?;
            for _ in 0..TIMES {
                peer.read_exact(&mut [0])?;
                io::Write::write_all(&mut peer, b"a")?;
                io::Write::write_all(&mut peer, b"b")?;
            }
            Ok(())
        });
        let stream = TcpStream::connect(to).await?;
        stream.set_nodelay(true)?;
        let (mut stream, began) = (
            Line(stream, Arc::default(), prompt),
            std::time::Instant::now(),
        );
        for _ in 0..TIMES {
            stream.write_all(b"q").await?;
            stream.read_exact(&mut [0; 2]).await?;
        }
        let took = began.elapsed();
        answer.join().unwrap()?;
        // Waiting takes 40 ms each time.
        assert!(took < Duration::from_millis(10) * TIMES, "{took:?}");
        Ok(())
    }
    #[test]
    fn index_binds_recipe_and_ignores_no_failure() {
        assert_ne!(index(&Blob::bytes(b"a")).0, index(&Blob::bytes(b"b")).0);
        assert!(extract(p::ActionResult {
            files: vec![],
            exit: 1
        })
        .is_err());
    }
}
