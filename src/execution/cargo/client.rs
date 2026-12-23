//! Runs one shell script as a REAPI action. No retry ever starts the command on this machine.
use super::{
    tree::{insert, Inputs},
    wire as x,
};
use crate::{
    execution::wire as w,
    proto::Digest,
    remote::{wide, Remote},
    Blob,
};
use anyhow::{bail, ensure, Context, Result};
use prost::Message;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tonic::{
    client::Grpc, codec::ProstCodec, codegen::http::uri::PathAndQuery, transport::Channel, Code,
    Request, Status, Streaming,
};

const EXECUTE: &str = "/build.bazel.remote.execution.v2.Execution/Execute";
const WAIT: &str = "/build.bazel.remote.execution.v2.Execution/WaitExecution";
const ATTEMPTS: u32 = 5;
const SCRIPT: &str = ".kiri/run.sh";

pub struct Client {
    channel: Channel,
    cas: Remote,
    instance: String,
    salt: Vec<u8>,
}

pub struct Done {
    pub action: Blob,
    pub operation: String,
    pub cached: bool,
    pub exit: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub tree: x::Tree,
    pub metadata: x::ExecutionMetadata,
    /// Output files whose bytes are already here.
    pub read: BTreeMap<Blob, Vec<u8>>,
}

async fn open<I: Message + Send + Sync + 'static>(
    channel: &Channel,
    path: &'static str,
    input: I,
) -> Result<Streaming<w::Operation>> {
    let mut grpc = Grpc::new(channel.clone()).max_decoding_message_size(16 << 20);
    grpc.ready()
        .await
        .map_err(|e| Status::unavailable(e.to_string()))?;
    let path = PathAndQuery::from_static(path);
    let codec = ProstCodec::<I, w::Operation>::default();
    let reply = grpc.server_streaming(Request::new(input), path, codec);
    Ok(reply.await?.into_inner())
}

/// Follow one stream. `None` means it ended or broke before the operation finished.
async fn follow(
    stream: &mut Streaming<w::Operation>,
    name: &mut Option<String>,
) -> Result<Option<x::ExecuteResponse>> {
    loop {
        let op = match stream.message().await {
            Ok(Some(op)) => op,
            Ok(None) => return Ok(None),
            Err(s) if matches!(s.code(), Code::Unavailable | Code::Unknown) => return Ok(None),
            Err(s) => return Err(s.into()),
        };
        *name = Some(op.name);
        if op.done {
            ensure!(op.error.is_none(), "remote operation failed");
            let any = op.response.context("operation without a response")?;
            return Ok(Some(x::ExecuteResponse::decode(any.value.as_slice())?));
        }
    }
}

impl Client {
    pub async fn connect(endpoint: &str, instance: &str, salt: &str) -> Result<Self> {
        let endpoint = tonic::transport::Endpoint::from_shared(endpoint.to_owned())?;
        let channel = wide(endpoint)
            .connect_timeout(Duration::from_secs(12))
            .connect()
            .await
            .context("connect to the remote execution service")?;
        Ok(Self {
            cas: Remote::from_channel(channel.clone(), instance, true),
            channel,
            instance: instance.into(),
            salt: salt.into(),
        })
    }
    pub fn stats(&self) -> serde_json::Value {
        self.cas.stats()
    }
    /// `output` is a directory below the action root.
    pub async fn run(
        &self,
        script: &str,
        mut inputs: Inputs,
        output: &str,
        tmp: &Path,
    ) -> Result<Done> {
        let mut blobs = BTreeMap::new();
        let blob = insert(&mut blobs, script.as_bytes().to_vec());
        inputs.put(Path::new(SCRIPT), blob, true)?;
        let root = inputs.encode(&mut blobs);
        let command = x::Command {
            arguments: vec!["/bin/sh".into(), SCRIPT.into()],
            output_paths: vec![output.into()],
        };
        let command = insert(&mut blobs, command.encode_to_vec());
        let action = x::Action {
            command_digest: Some((&command).into()),
            input_root_digest: Some((&root).into()),
            salt: self.salt.clone(),
        };
        let action = insert(&mut blobs, action.encode_to_vec());

        // Not every scheduler consults the action cache, so ask before uploading anything.
        if let Some(done) = self.cached(&action, tmp).await? {
            return Ok(done);
        }
        self.upload(inputs.local, blobs, tmp).await?;

        let (operation, response) = self.execute(&action).await?;
        if let Some(status) = response.status.filter(|s| s.code != 0) {
            if status.code == Code::FailedPrecondition as i32 {
                bail!("an input is no longer in remote storage; remove the target directory and rebuild ({})", status.message);
            }
            bail!("remote execution error {}: {}", status.code, status.message);
        }
        let result = response.result.context("no action result")?;
        let mut done = self.complete(action, result, tmp).await?;
        done.operation = operation;
        done.cached = response.cached_result;
        Ok(done)
    }
    async fn upload(
        &self,
        mut files: BTreeMap<Blob, PathBuf>,
        blobs: BTreeMap<Blob, Vec<u8>>,
        tmp: &Path,
    ) -> Result<()> {
        let staged = tempfile::tempdir_in(tmp)?;
        for (blob, bytes) in blobs {
            let path = staged.path().join(&blob.hash);
            fs::write(&path, bytes)?;
            files.insert(blob, path);
        }
        self.cas.put(&files).await.context("upload action inputs")
    }
    /// Upload a directory once, so that later actions can name it by digest alone.
    pub async fn store(&self, dir: &Path, tmp: &Path) -> Result<Blob> {
        let mut inputs = Inputs::default();
        inputs.tree(dir, &|_| false)?;
        let mut blobs = BTreeMap::new();
        let root = inputs.encode_at(dir, &mut blobs)?;
        self.upload(inputs.local, blobs, tmp).await?;
        Ok(root)
    }
    /// A recorded success counts only while every output it names is still stored.
    async fn cached(&self, action: &Blob, tmp: &Path) -> Result<Option<Done>> {
        let found = self.cas.get_executable_action::<x::ActionResult>(action);
        let Some(result) = found.await.context("query the action cache")? else {
            return Ok(None);
        };
        let [dir] = result.directories.as_slice() else {
            return Ok(None);
        };
        let direct = [
            &dir.tree_digest,
            &result.stdout_digest,
            &result.stderr_digest,
        ];
        let direct = direct.into_iter().flatten().cloned().collect();
        if result.exit_code != 0 || !self.stored(direct).await? {
            return Ok(None);
        }
        let mut done = self.complete(action.clone(), result, tmp).await?;
        let dirs = done.tree.root.iter().chain(&done.tree.children);
        let files = dirs.flat_map(|d| d.files.iter().filter_map(|f| f.digest.clone()));
        if !self.stored(files.collect()).await? {
            return Ok(None);
        }
        done.cached = true;
        Ok(Some(done))
    }
    async fn stored(&self, digests: Vec<Digest>) -> Result<bool> {
        let digests = digests.into_iter().filter(|d| d.size > 0);
        let blobs = digests.map(|d| Digest::parse(Some(d)));
        let blobs = blobs.collect::<Result<BTreeSet<_>>>()?;
        let blobs: Vec<_> = blobs.into_iter().collect();
        for chunk in blobs.chunks(128) {
            let chunk = chunk.iter().cloned().collect();
            if !self.cas.missing(&chunk).await?.is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    }
    async fn complete(&self, action: Blob, result: x::ActionResult, tmp: &Path) -> Result<Done> {
        let tree = match result.directories.as_slice() {
            [dir] => dir.tree_digest.clone(),
            [] if result.exit_code != 0 => None,
            _ => bail!("expected one output directory"),
        };
        // One request for all three: every unit does this, and round trips add up.
        let wanted = [&tree, &result.stdout_digest, &result.stderr_digest];
        let wanted = wanted.into_iter().flatten().filter(|d| d.size > 0);
        let wanted = wanted.map(|d| Digest::parse(Some(d.clone())));
        let mut wanted = wanted.collect::<Result<BTreeSet<_>>>()?;
        for raw in [&result.stdout_raw, &result.stderr_raw] {
            wanted.remove(&Blob::bytes(raw));
        }
        let read = self.read(wanted, tmp).await?;
        let bytes = |raw: Vec<u8>, digest: Option<Digest>| -> Result<Vec<u8>> {
            let Some(digest) = digest.filter(|d| d.size > 0) else {
                return Ok(raw);
            };
            Ok(read
                .get(&Digest::parse(Some(digest))?)
                .cloned()
                .unwrap_or(raw))
        };
        Ok(Done {
            action,
            operation: String::new(),
            cached: false,
            exit: result.exit_code,
            stdout: bytes(result.stdout_raw, result.stdout_digest)?,
            stderr: bytes(result.stderr_raw, result.stderr_digest)?,
            tree: x::Tree::decode(bytes(vec![], tree)?.as_slice())?,
            metadata: result.metadata.unwrap_or_default(),
            read: BTreeMap::new(),
        })
    }
    async fn execute(&self, action: &Blob) -> Result<(String, x::ExecuteResponse)> {
        let mut name = None;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
            }
            // Once an operation exists, resume it instead of submitting the action again.
            let stream = match name.clone() {
                Some(name) => open(&self.channel, WAIT, w::Wait { name }).await,
                None => {
                    let request = w::Execute {
                        instance_name: self.instance.clone(),
                        skip_cache_lookup: false,
                        action_digest: Some(action.into()),
                    };
                    open(&self.channel, EXECUTE, request).await
                }
            };
            match stream {
                Ok(mut stream) => {
                    if let Some(done) = follow(&mut stream, &mut name).await? {
                        return Ok((name.unwrap_or_default(), done));
                    }
                }
                Err(e)
                    if e.downcast_ref::<Status>()
                        .is_some_and(|s| s.code() == Code::Unavailable) => {}
                Err(e) => return Err(e).context("start remote action"),
            }
        }
        bail!("lost contact with the remote action after {ATTEMPTS} attempts")
    }
    /// Small outputs, in as few requests as possible.
    pub async fn read(&self, blobs: BTreeSet<Blob>, tmp: &Path) -> Result<BTreeMap<Blob, Vec<u8>>> {
        let dir = tempfile::tempdir_in(tmp)?;
        let files = blobs.into_iter().map(|b| {
            let path = dir.path().join(&b.hash);
            (b, path)
        });
        let files: BTreeMap<_, _> = files.collect();
        self.fetch(files.clone()).await?;
        let read = files.into_iter().map(|(b, path)| Ok((b, fs::read(path)?)));
        read.collect()
    }
    pub async fn fetch(&self, files: BTreeMap<Blob, PathBuf>) -> Result<()> {
        self.cas
            .fetch(&files)
            .await
            .context("download action outputs")
    }
}
