//! What a service may lose while a build runs. The real client over a memory pipe.
use super::*;
use crate::{proto as p, remote::unary_fixture::Unary};
use futures_util::stream::{self, BoxStream, StreamExt};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::{
    convert::Infallible,
    future::{ready, Ready},
    sync::{Arc, Mutex},
};
use tonic::{codegen::http, server, Response};

type Updates = Vec<Result<x::Operation, Status>>;
#[derive(Default)]
struct Peer {
    stored: BTreeSet<Blob>,
    /// Answers to Execute and WaitExecution, in order.
    script: Vec<Result<Updates, Status>>,
    evict: bool,
    /// Say nothing after these answers, and keep the stream open.
    silent: bool,
    /// Fail this many uploads.
    refuse: usize,
    /// Every object received.
    writes: Vec<Blob>,
    /// The name of each call, and whether an Execute refused a cached answer.
    calls: Vec<(&'static str, bool)>,
}
struct Reply(Option<Result<Updates, Status>>, bool);
impl<I> server::ServerStreamingService<I> for Reply {
    type Response = x::Operation;
    type ResponseStream = BoxStream<'static, Result<x::Operation, Status>>;
    type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;
    fn call(&mut self, _: Request<I>) -> Self::Future {
        let (reply, silent) = (self.0.take().unwrap(), self.1);
        let more = move || match silent {
            true => stream::pending().boxed(),
            false => stream::empty().boxed(),
        };
        ready(reply.map(|updates| Response::new(stream::iter(updates).chain(more()).boxed())))
    }
}
struct Execute(Arc<Mutex<Peer>>);
impl server::ServerStreamingService<x::Execute> for Execute {
    type Response = x::Operation;
    type ResponseStream = BoxStream<'static, Result<x::Operation, Status>>;
    type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;
    fn call(&mut self, q: Request<x::Execute>) -> Self::Future {
        let mut peer = self.0.lock().unwrap();
        peer.calls.push(("execute", q.get_ref().skip_cache_lookup));
        if std::mem::take(&mut peer.evict) {
            peer.stored.clear();
        } else {
            let action = q.get_ref().action_digest.clone();
            assert!(peer.stored.contains(&Digest::parse(action).unwrap()));
        }
        Reply(Some(peer.script.remove(0)), peer.silent).call(q)
    }
}
async fn dispatch(
    peer: Arc<Mutex<Peer>>,
    req: http::Request<Incoming>,
) -> Result<http::Response<tonic::body::BoxBody>, Infallible> {
    let path = req.uri().path().to_owned();
    Ok(match path.rsplit('/').next().unwrap() {
        "FindMissingBlobs" => {
            let find = |q: p::Many| {
                let peer = peer.lock().unwrap();
                let gone = |d: &Digest| {
                    !peer
                        .stored
                        .contains(&Digest::parse(Some(d.clone())).unwrap())
                };
                p::Missing {
                    digests: q.digests.into_iter().filter(gone).collect(),
                }
            };
            let mut grpc = server::Grpc::new(ProstCodec::default());
            grpc.unary(Unary(find), req).await
        }
        "BatchUpdateBlobs" => {
            let put = |q: p::BatchUpdate| {
                let mut peer = peer.lock().unwrap();
                let refuse = peer.refuse > 0;
                peer.refuse = peer.refuse.saturating_sub(1);
                let items = q.items.into_iter().map(|i| {
                    let status = refuse.then_some(p::Status { code: 13 });
                    if !refuse {
                        peer.stored.insert(Blob::bytes(&i.data));
                        peer.writes.push(Blob::bytes(&i.data));
                    }
                    p::WriteStatus {
                        digest: i.digest,
                        status,
                    }
                });
                p::BatchUpdateResponse {
                    items: items.collect(),
                }
            };
            let mut grpc = server::Grpc::new(ProstCodec::default());
            grpc.unary(Unary(put), req).await
        }
        "Execute" => {
            let mut grpc = server::Grpc::new(ProstCodec::default());
            grpc.server_streaming(Execute(peer), req).await
        }
        "WaitExecution" => {
            let reply = {
                let mut peer = peer.lock().unwrap();
                peer.calls.push(("wait", false));
                Reply(Some(peer.script.remove(0)), peer.silent)
            };
            let mut grpc = server::Grpc::new(ProstCodec::<x::Operation, x::Wait>::default());
            grpc.server_streaming(reply, req).await
        }
        _ => panic!("unexpected call {path}"),
    })
}
fn connect(peer: Peer) -> (Arc<Remote>, Arc<Mutex<Peer>>) {
    let peer = Arc::new(Mutex::new(peer));
    let server = peer.clone();
    let connector = tower::service_fn(move |_| {
        let server = server.clone();
        let (client, transport) = tokio::io::duplex(128 << 10);
        tokio::spawn(async move {
            let svc = service_fn(move |req| dispatch(server.clone(), req));
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(transport), svc)
                .await;
        });
        ready(Ok::<_, std::io::Error>(TokioIo::new(client)))
    });
    let channel = tonic::transport::Endpoint::from_static("http://in-memory.invalid")
        .connect_with_connector_lazy(connector);
    (Arc::new(Remote::from_channel(channel, "test", true)), peer)
}
async fn run(peer: Peer) -> (Result<Done>, Vec<(&'static str, bool)>) {
    let (remote, peer) = connect(peer);
    let client = Client::over(remote, Duration::from_secs(600), watch::channel(false).1);
    let tmp = tempfile::tempdir().unwrap();
    let done = client.run("true", Inputs::default(), "out", tmp.path());
    let done = done.await;
    let calls = std::mem::take(&mut peer.lock().unwrap().calls);
    (done, calls)
}
fn started() -> Updates {
    vec![Ok(x::Operation {
        name: "one".into(),
        ..Default::default()
    })]
}
/// A finished action. Exit 1, because that needs no output directory.
fn finished(status: Option<x::Status>) -> Updates {
    let result = status.is_none().then(|| x::ActionResult {
        exit_code: 1,
        ..Default::default()
    });
    let response = x::ExecuteResponse { result, status };
    vec![Ok(x::Operation {
        name: "one".into(),
        done: true,
        response: Some(x::Any {
            type_url: String::new(),
            value: response.encode_to_vec(),
        }),
        ..Default::default()
    })]
}
fn evicted() -> Updates {
    finished(Some(x::Status {
        code: Code::FailedPrecondition as i32,
        message: "missing".into(),
    }))
}

#[tokio::test]
async fn an_evicted_input_is_sent_again() {
    let (done, calls) = run(Peer {
        script: vec![Ok(evicted()), Ok(finished(None))],
        evict: true,
        ..Default::default()
    })
    .await;
    assert_eq!(done.unwrap().exit, 1);
    assert_eq!(calls, [("execute", true), ("execute", true)]);
}
#[tokio::test]
async fn an_input_that_stays_away_is_an_error() {
    let (done, calls) = run(Peer {
        script: vec![Ok(evicted()), Ok(evicted())],
        ..Default::default()
    })
    .await;
    assert!(done.is_err());
    assert_eq!(calls.len(), 2);
}
#[tokio::test]
async fn a_dropped_stream_is_resumed() {
    let (done, calls) = run(Peer {
        script: vec![Ok(started()), Ok(finished(None))],
        ..Default::default()
    })
    .await;
    assert_eq!(done.unwrap().exit, 1);
    assert_eq!(calls, [("execute", true), ("wait", false)]);
}
#[tokio::test]
async fn a_forgotten_operation_is_started_again() {
    let (done, calls) = run(Peer {
        script: vec![
            Ok(started()),
            Err(Status::not_found("")),
            Ok(finished(None)),
        ],
        ..Default::default()
    })
    .await;
    assert_eq!(done.unwrap().exit, 1);
    let names: Vec<_> = calls.iter().map(|c| c.0).collect();
    assert_eq!(names, ["execute", "wait", "execute"]);
}
/// Upload overlapping sets of files at once, as parallel compiles do.
async fn upload_together(refuse: usize) -> (usize, Vec<Blob>, usize) {
    let (remote, peer) = connect(Peer {
        refuse,
        ..Default::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let file = |n: usize| {
        let (blob, path) = (
            Blob::bytes(&n.to_le_bytes()),
            dir.path().join(n.to_string()),
        );
        fs::write(&path, n.to_le_bytes()).unwrap();
        (blob, path)
    };
    // Each needs the first 40 files, one of its own, and one of its neighbour's.
    let sets = (0..20).map(|n| {
        (0..40)
            .chain([40 + n, 40 + (n + 1) % 20])
            .map(file)
            .collect()
    });
    let sets: Vec<BTreeMap<_, _>> = sets.collect();
    let done = futures_util::future::join_all(sets.iter().map(|files| remote.put(files))).await;
    let failed = done.iter().filter(|d| d.is_err()).count();
    let writes = std::mem::take(&mut peer.lock().unwrap().writes);
    let distinct = writes.iter().collect::<BTreeSet<_>>().len();
    (failed, writes, distinct)
}
#[tokio::test]
async fn parallel_compiles_send_each_file_once() {
    let (failed, writes, distinct) = upload_together(0).await;
    assert_eq!((failed, writes.len(), distinct), (0, 60, 60));
}
#[tokio::test]
async fn whoever_waited_for_a_failed_upload_sends_it() {
    let (failed, writes, distinct) = upload_together(1).await;
    assert_eq!((failed, writes.len(), distinct), (1, 60, 60));
}
/// What `run` says when the service goes silent after `updates`, and how long that took.
async fn silent(updates: Updates, down: bool) -> (anyhow::Error, Duration) {
    let (remote, _) = connect(Peer {
        script: vec![Ok(updates)],
        silent: true,
        ..Default::default()
    });
    let limit = Duration::from_secs(600);
    let down = watch::Sender::new(down);
    let client = Client::over(remote, limit, down.subscribe());
    let (tmp, start) = (tempfile::tempdir().unwrap(), Instant::now());
    let done = client.run("true", Inputs::default(), "out", tmp.path());
    (done.await.err().unwrap(), start.elapsed())
}
#[tokio::test(start_paused = true)]
async fn a_silent_service_is_given_up() {
    let mut running = started();
    let stage = x::Stage { stage: EXECUTING };
    running[0].as_mut().unwrap().metadata = Some(x::Any {
        type_url: String::new(),
        value: stage.encode_to_vec(),
    });
    let minutes = |n: u64| Duration::from_secs(60 * n)..Duration::from_secs(60 * n + 9);
    for (updates, down, time) in [
        (started(), false, minutes(1)),
        // Others have found out already.
        (started(), true, minutes(0)),
        // One more than the action has.
        (running, false, minutes(11)),
    ] {
        let (e, took) = silent(updates, down).await;
        assert!(
            e.is::<Unreachable>() && time.contains(&took),
            "{e:#} {took:?}"
        );
    }
}
