//! Runs one shell script as a REAPI action. No retry ever starts the command on this machine.
//! An error that is `Unreachable` says that the service has no workers for anybody now.
use super::{
    pool::{Pool, Running},
    tree::{insert, Inputs},
    wire as x,
};
use crate::{
    proto::Digest,
    remote::{Remote, Unreachable},
    Blob,
};
use anyhow::{anyhow, bail, ensure, Context, Error, Result};
use prost::Message;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::{timeout_at, Instant};
use tonic::{
    client::Grpc, codec::ProstCodec, codegen::http::uri::PathAndQuery, transport::Channel, Code,
    Request, Status, Streaming,
};

const EXECUTE: &str = "/build.bazel.remote.execution.v2.Execution/Execute";
const WAIT: &str = "/build.bazel.remote.execution.v2.Execution/WaitExecution";
const ATTEMPTS: u32 = 5;
const QUEUED: i32 = 2;
const EXECUTING: i32 = 3;
const SCRIPT: &str = ".kiri/run.sh";

pub struct Client {
    channel: Channel,
    cas: Arc<Remote>,
    instance: String,
    /// How long a worker may take for one action.
    limit: Duration,
    pub pool: Arc<Pool>,
}
/// How far an action is.
struct Course<'a> {
    operation: Option<String>,
    running: Option<Running<'a>>,
    /// It has to be further by then.
    until: Instant,
}

pub struct Done {
    pub exit: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub tree: x::Tree,
}

impl Done {
    /// The digest of a file at the top of the output directory.
    pub fn output(&self, name: &str) -> Result<Blob> {
        Digest::parse(self.file(name)?.digest.clone())
    }
    pub fn executable(&self, name: &str) -> Result<bool> {
        Ok(self.file(name)?.is_executable)
    }
    /// The files at the top of the output directory.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.files().map(|f| &*f.name)
    }
    fn files(&self) -> impl Iterator<Item = &x::FileNode> {
        self.tree.root.iter().flat_map(|d| &d.files)
    }
    fn file(&self, name: &str) -> Result<&x::FileNode> {
        let file = self.files().find(|f| f.name == name);
        file.with_context(|| format!("the action did not make {name}"))
    }
}

async fn open<I: Message + Send + Sync + 'static>(
    channel: &Channel,
    path: &'static str,
    input: I,
) -> Result<Streaming<x::Operation>> {
    let mut grpc = Grpc::new(channel.clone()).max_decoding_message_size(16 << 20);
    grpc.ready()
        .await
        .map_err(|e| Status::unavailable(e.to_string()))?;
    let path = PathAndQuery::from_static(path);
    let codec = ProstCodec::<I, x::Operation>::default();
    let reply = grpc.server_streaming(Request::new(input), path, codec);
    Ok(reply.await?.into_inner())
}

impl Client {
    /// Execute where `cas` stores, on its connection.
    pub fn over(cas: Arc<Remote>, limit: Duration, pool: Arc<Pool>) -> Self {
        let (channel, instance) = cas.channel();
        Self {
            cas,
            channel,
            instance,
            limit,
            pool,
        }
    }
    fn action(
        &self,
        script: &str,
        inputs: &mut Inputs,
        output: &str,
        blobs: &mut BTreeMap<Blob, Vec<u8>>,
    ) -> Result<Blob> {
        let blob = insert(blobs, script.as_bytes().to_vec());
        inputs.put(Path::new(SCRIPT), blob, true)?;
        let root = inputs.encode(blobs);
        let platform = self.pool.platform().map_err(Error::msg)?;
        let command = x::Command {
            arguments: vec!["/bin/sh".into(), SCRIPT.into()],
            platform: platform.clone(),
            output_paths: vec![output.into()],
        };
        let command = insert(blobs, command.encode_to_vec());
        let action = x::Action {
            command_digest: Some((&command).into()),
            input_root_digest: Some((&root).into()),
            timeout: Some(x::Duration {
                seconds: self.limit.as_secs() as i64,
            }),
            platform,
        };
        Ok(insert(blobs, action.encode_to_vec()))
    }
    /// `output` is a directory below the action root.
    pub async fn run(
        &self,
        script: &str,
        mut inputs: Inputs,
        output: &str,
        tmp: &Path,
    ) -> Result<Done> {
        // Found out while this one was prepared.
        if let Some(why) = self.pool.why_lost() {
            return Err(anyhow!(why).context(Unreachable));
        }
        let mut blobs = BTreeMap::new();
        let action = self.action(script, &mut inputs, output, &mut blobs)?;
        let mut again = false;
        let response = loop {
            self.upload(inputs.local.clone(), blobs.clone(), tmp)
                .await?;
            let response = self.execute(&action).await?;
            let Some(status) = response.status.as_ref().filter(|s| s.code != 0) else {
                break response;
            };
            let why = format!("remote execution error {}: {}", status.code, status.message);
            match Code::from(status.code) {
                // An input was evicted after we asked for it. Uploading sends what is gone.
                Code::FailedPrecondition if !again => again = true,
                // This one takes too long.
                Code::DeadlineExceeded => bail!(why),
                _ => return Err(self.refused(why)),
            }
        };
        let result = response.result.context("no action result")?;
        self.complete(result, tmp).await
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
        let sent = self.cas.unless_silent(self.cas.put(&files));
        sent.await.context("upload action inputs")
    }
    async fn complete(&self, result: x::ActionResult, tmp: &Path) -> Result<Done> {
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
            exit: result.exit_code,
            stdout: bytes(result.stdout_raw, result.stdout_digest)?,
            stderr: bytes(result.stderr_raw, result.stderr_digest)?,
            tree: x::Tree::decode(bytes(vec![], tree)?.as_slice())?,
        })
    }
    async fn execute(&self, action: &Blob) -> Result<x::ExecuteResponse> {
        let mut at = Course {
            operation: None,
            running: None,
            until: Instant::now() + self.pool.queue,
        };
        let mut said = String::new();
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
            }
            // Once an operation exists, resume it instead of submitting the action again.
            let name = at.operation.clone();
            let resumed = name.is_some();
            let stream = async {
                match name {
                    Some(name) => open(&self.channel, WAIT, x::Wait { name }).await,
                    None => {
                        let request = x::Execute {
                            instance_name: self.instance.clone(),
                            // Kiri's own key knows when a result may be used again. The
                            // service does not.
                            skip_cache_lookup: true,
                            action_digest: Some(action.into()),
                        };
                        open(&self.channel, EXECUTE, request).await
                    }
                }
            };
            match self.in_time(&at, stream).await? {
                Ok(mut stream) => {
                    if let Some(done) = self.follow(&mut stream, &mut at).await? {
                        return Ok(done);
                    }
                }
                Err(e) => {
                    let s: Status = e.downcast()?;
                    match s.code() {
                        Code::Unavailable => said = format!(": {}", s.message()),
                        // The service restarted and forgot the operation.
                        Code::NotFound if resumed => at.operation = None,
                        code => {
                            let why = format!("the service refuses: {code:?}: {}", s.message());
                            return Err(self.refused(why));
                        }
                    }
                }
            }
        }
        Err(anyhow!("lost contact after {ATTEMPTS} attempts{said}").context(Unreachable))
    }
    /// The service does not run an action. That can be due to the action, or to what all of
    /// them have in common.
    fn refused(&self, why: String) -> Error {
        let e = anyhow!(why);
        match self.pool.has_completed() {
            true => e,
            false => e.context(Unreachable),
        }
    }
    /// What the service says next, unless it is silent for too long.
    async fn in_time<T>(&self, at: &Course<'_>, next: impl Future<Output = T>) -> Result<T> {
        let waits = at.running.is_none();
        let queue = self.pool.queue;
        let why = tokio::select! {
            next = timeout_at(at.until, next) => match next {
                Ok(next) => return Ok(next),
                // The others get their turn, and only this one has waited too long.
                Err(_) if waits && self.pool.ran_since(at.until - queue) => {
                    bail!("every worker was busy for {} s", queue.as_secs())
                }
                Err(_) if waits => "the service has no workers".into(),
                Err(_) => "the service does not say how the action ended".into(),
            },
            // Whoever waits for a worker need not find out alone that there is none.
            why = self.pool.lost(), if waits => why,
        };
        Err(anyhow!(why).context(Unreachable))
    }
    /// Follow one stream. `None` means it ended or broke before the operation finished.
    async fn follow<'a>(
        &'a self,
        stream: &mut Streaming<x::Operation>,
        at: &mut Course<'a>,
    ) -> Result<Option<x::ExecuteResponse>> {
        loop {
            let op = match self.in_time(at, stream.message()).await? {
                Ok(Some(op)) => op,
                Ok(None) => return Ok(None),
                Err(s) if matches!(s.code(), Code::Unavailable | Code::Unknown) => return Ok(None),
                Err(s) => return Err(s.into()),
            };
            at.operation = Some(op.name);
            let stage = op
                .metadata
                .and_then(|m| x::Stage::decode(m.value.as_slice()).ok());
            match (stage.map(|s| s.stage), &at.running) {
                (Some(EXECUTING), None) => {
                    at.running = Some(self.pool.start());
                    // The service ends an action that takes longer, and says so.
                    at.until = Instant::now() + self.limit + self.pool.queue;
                }
                // Its worker went away.
                (Some(QUEUED), Some(_)) => {
                    at.running = None;
                    at.until = Instant::now() + self.pool.queue;
                }
                _ => {}
            }
            if op.done {
                ensure!(op.error.is_none(), "remote operation failed");
                let any = op.response.context("operation without a response")?;
                let done = x::ExecuteResponse::decode(any.value.as_slice())?;
                // Not every service says when an action starts.
                if at.running.is_none() && done.result.is_some() {
                    at.running = Some(self.pool.start());
                }
                return Ok(Some(done));
            }
        }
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
        let fetched = self.cas.unless_silent(self.cas.fetch(&files));
        fetched.await.context("download action outputs")
    }
}

#[cfg(test)]
mod tests;
