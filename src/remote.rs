//! Storage-only REAPI. One persistent authenticated channel; no execution client.
use crate::{proto as p, Blob};
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{stream, StreamExt, TryStreamExt};
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Mutex,
    },
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{watch, Semaphore, SemaphorePermit},
};
use tonic::{
    client::Grpc, codec::ProstCodec, codegen::http::uri::PathAndQuery, transport::Channel, Code,
    Request,
};

const MAX_BATCH: u64 = 3 << 20;
const SMALL: u64 = 512 << 10;
// Tonic limits the protobuf body, not the five-byte gRPC message prefix.
const BODY_LIMIT: usize = (16 << 20) - 5;
const WINDOW: usize = 8;
const TIMEOUT: Duration = Duration::from_secs(600);
// Static context is safe for the CLI to print; preserve inner RPC statuses separately.
const CLIENT_DEADLINE: &str = "storage client deadline exceeded";
const GET: &str = "/build.bazel.remote.execution.v2.ActionCache/GetActionResult";
const UPDATE: &str = "/build.bazel.remote.execution.v2.ActionCache/UpdateActionResult";
const FIND: &str = "/build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs";
const BATCH_GET: &str = "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchReadBlobs";
const BATCH_PUT: &str =
    "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchUpdateBlobs";

const STREAM_GET: &str = "/google.bytestream.ByteStream/Read";
const STREAM_PUT: &str = "/google.bytestream.ByteStream/Write";
const METHODS: [&str; 7] = [
    GET, UPDATE, FIND, BATCH_GET, BATCH_PUT, STREAM_GET, STREAM_PUT,
];

// Released on status errors, timeout and cancellation as well as normal completion.
struct Flight<'a>(&'a AtomicU64);
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

pub struct Remote {
    channel: Channel,
    slots: Semaphore,
    in_flight: AtomicU64,
    peak: AtomicU64,
    by_method: [AtomicU64; METHODS.len()],
    put_objects: AtomicU64,
    sending: Sending,
    scope: String,
    writer: bool,
    calls: AtomicU64,
    lookups: AtomicU64,
    read_objects: AtomicU64,
    write_calls: AtomicU64,
    updates: AtomicU64,
    uploaded: AtomicU64,
    downloaded: AtomicU64,
}

/// What is being sent now, and whether the service has it. Parallel compiles need the
/// same files, such as the toolchain. Nothing is remembered afterwards: a service may
/// drop an object at any time.
type Sending = Mutex<BTreeMap<Blob, watch::Receiver<bool>>>;
/// Ends with the caller, however it ends. Whoever waited then sends the rest.
struct Claim<'a> {
    sending: &'a Sending,
    keys: Vec<Blob>,
    sent: watch::Sender<bool>,
}
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut sending = self.sending.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            sending.remove(key);
        }
    }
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

/// Connect to `reapi+unix:///socket`, `grpc://host:port`, or `grpcs://host:port`,
/// which is encrypted and checked against the certificates this machine trusts.
pub async fn channel(url: &str) -> Result<Channel> {
    use tonic::transport::{ClientTlsConfig, Endpoint};
    if let Some(socket) = url.strip_prefix("reapi+unix://") {
        let socket = std::path::PathBuf::from(socket);
        let connector = tower::service_fn(move |_: tonic::transport::Uri| {
            let socket = socket.clone();
            async move {
                let s = tokio::net::UnixStream::connect(socket).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(s))
            }
        });
        return Ok(Endpoint::from_static("http://localhost")
            .http2_adaptive_window(true)
            .connect_with_connector(connector)
            .await?);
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
    Ok(endpoint.http2_adaptive_window(true).connect().await?)
}

impl Remote {
    pub async fn connect(url: &str, scope: &str, writer: bool) -> Result<Self> {
        Ok(Self::from_channel(channel(url).await?, scope, writer))
    }
    // An empty instance name has no path segment.
    fn resource(&self, rest: String) -> String {
        if self.scope.is_empty() {
            rest
        } else {
            format!("{}/{rest}", self.scope)
        }
    }
    /// The connection and the instance, to run actions where the results are.
    pub(crate) fn channel(&self) -> (Channel, String) {
        (self.channel.clone(), self.scope.clone())
    }
    pub fn from_channel(channel: Channel, scope: &str, writer: bool) -> Self {
        Self {
            channel,
            scope: scope.to_owned(),
            writer,
            slots: Semaphore::new(WINDOW),
            by_method: Default::default(),
            peak: 0.into(),
            in_flight: 0.into(),
            put_objects: 0.into(),
            sending: Sending::default(),
            calls: 0.into(),
            lookups: 0.into(),
            read_objects: 0.into(),
            write_calls: 0.into(),
            updates: 0.into(),
            uploaded: 0.into(),
            downloaded: 0.into(),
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
        Flight(&self.in_flight)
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
        let mut g = self.grpc().await?;
        let _rpc = self.start(slot, path);
        let reply = tokio::time::timeout(
            TIMEOUT,
            g.unary(
                req,
                PathAndQuery::from_static(path),
                ProstCodec::<I, O>::default(),
            ),
        )
        .await
        .context(CLIENT_DEADLINE)??;
        Ok(reply.into_inner())
    }
    /// Execution-instance AC read keyed by the actual Command/input Action, never index(recipe).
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
        self.put(&files).await?;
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
    pub async fn put(&self, files: &BTreeMap<Blob, PathBuf>) -> Result<()> {
        ensure!(self.writer, "reader cannot upload");
        for key in files.keys() {
            key.validate()?;
        }
        let mut left = files.keys().cloned().collect();
        while !BTreeSet::is_empty(&left) {
            let (mine, others) = self.claim(std::mem::take(&mut left));
            // Before waiting, so that two callers never wait for each other.
            if !mine.keys.is_empty() {
                self.put_missing(files, &mine.keys).await?;
                mine.sent.send_replace(true);
            }
            drop(mine);
            for (key, mut sent) in others {
                if sent.wait_for(|sent| *sent).await.is_err() {
                    left.insert(key);
                }
            }
        }
        Ok(())
    }
    /// Divide `keys` into those that this caller now sends and those that another does.
    fn claim(&self, keys: BTreeSet<Blob>) -> (Claim<'_>, Vec<(Blob, watch::Receiver<bool>)>) {
        let (sent, waiting) = watch::channel(false);
        let mut sending = self.sending.lock().unwrap();
        let (mut mine, mut others) = (Vec::new(), Vec::new());
        for key in keys {
            match sending.get(&key) {
                Some(other) => others.push((key, other.clone())),
                None => {
                    sending.insert(key.clone(), waiting.clone());
                    mine.push(key);
                }
            }
        }
        let sending = &self.sending;
        let keys = mine;
        (
            Claim {
                sending,
                keys,
                sent,
            },
            others,
        )
    }
    async fn put_missing(&self, files: &BTreeMap<Blob, PathBuf>, keys: &[Blob]) -> Result<()> {
        let groups: Vec<Vec<Blob>> = stream::iter(keys.chunks(512))
            .map(|chunk| async move {
                let missing: p::Missing = self.unary(FIND, self.many(chunk)).await?;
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
                    let path = &files[&b];
                    let mut file = File::open(path).await?;
                    file.read_exact(&mut data).await?;
                    ensure!(
                        file.read(&mut [0; 1]).await? == 0 && Blob::bytes(&data) == b,
                        "input changed: {}",
                        path.display()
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
        let resource = self.resource(format!(
            "uploads/{}/blobs/{}/{}",
            session_id()?,
            b.hash,
            b.size
        ));
        let mut file = File::open(source).await?;
        let changed = || format!("input changed: {}", source.display());
        ensure!(file.metadata().await?.len() == b.size, changed());
        let mut grpc = self.grpc().await?;
        let _rpc = self.start(slot, STREAM_PUT);
        let (tx, rx) = tokio::sync::mpsc::channel::<p::Write>(2);
        let feed = async {
            let mut offset = 0;
            let mut h = Sha256::new();
            while offset < b.size {
                let mut data = vec![0; (b.size - offset).min(256 << 10) as usize];
                file.read_exact(&mut data).await?;
                h.update(&data);
                let end = offset + data.len() as u64;
                if end == b.size {
                    ensure!(crate::hex(h.clone().finalize()) == b.hash, changed());
                }
                let msg = p::Write {
                    resource: resource.clone(),
                    offset: offset as i64,
                    finish: end == b.size,
                    data,
                };
                ensure!(msg.encoded_len() <= BODY_LIMIT, "oversize storage message");
                // A competing uploader may have won. Channel closure is neither a failure nor an ack.
                if tx.send(msg).await.is_err() {
                    break;
                }
                offset = end;
            }
            drop(tx);
            Ok::<(), anyhow::Error>(())
        };
        let send = async {
            self.write_calls.fetch_add(1, Relaxed);
            let response = grpc
                .client_streaming(
                    Request::new(tokio_stream::wrappers::ReceiverStream::new(rx)),
                    PathAndQuery::from_static(STREAM_PUT),
                    ProstCodec::<p::Write, p::Written>::default(),
                )
                .await?;
            Ok::<_, anyhow::Error>(response.into_inner())
        };
        // A successful early server reply with the complete size is sufficient;
        // never wait indefinitely for a producer whose stream is no longer being read.
        tokio::pin!(send);
        let reply = tokio::select! {
            biased;
            ack = &mut send => ack?,
            sent = feed => { sent?; send.await? },
        };
        ensure!(reply.committed == b.size as i64, "short upload");
        self.uploaded.fetch_add(b.size, Relaxed);
        Ok(())
    }
    /// Coalesce duplicate digests before dispatch. All files remain in unpublished scratch.
    pub async fn fetch(&self, files: &BTreeMap<Blob, PathBuf>) -> Result<()> {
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
        let resource = self.resource(format!("blobs/{}/{}", b.hash, b.size));
        let req = p::Read { resource };
        ensure!(req.encoded_len() <= BODY_LIMIT, "oversize storage message");
        let mut grpc = self.grpc().await?;
        let _rpc = self.start(slot, STREAM_GET);
        let mut chunks = grpc
            .server_streaming(
                Request::new(req),
                PathAndQuery::from_static(STREAM_GET),
                ProstCodec::<p::Read, p::Chunk>::default(),
            )
            .await?
            .into_inner();
        let (mut file, path) = staging(dest)?;
        let mut h = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = chunks.message().await? {
            size += chunk.data.len() as u64;
            ensure!(size <= b.size, "oversize stream");
            if chunk.data.is_empty() {
                continue;
            } // valid ByteStream progress event
            h.update(&chunk.data);
            file.write_all(&chunk.data).await?;
        }
        ensure!(
            size == b.size && crate::hex(h.finalize()) == b.hash,
            "corrupt stream"
        );
        file.flush().await?;
        path.persist_noclobber(dest)?;
        self.downloaded.fetch_add(b.size, Relaxed);
        Ok(())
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
