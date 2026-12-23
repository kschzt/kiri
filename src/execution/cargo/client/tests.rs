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

type Updates = Vec<Result<w::Operation, Status>>;
#[derive(Default)]
struct Peer {
    stored: BTreeSet<Blob>,
    recorded: Option<x::ActionResult>,
    /// Answers to Execute and WaitExecution, in order.
    script: Vec<Result<Updates, Status>>,
    evict: bool,
    /// The name of each call, and whether an Execute refused a cached answer.
    calls: Vec<(&'static str, bool)>,
}
struct Reply(Option<Result<Updates, Status>>);
impl<I> server::ServerStreamingService<I> for Reply {
    type Response = w::Operation;
    type ResponseStream = BoxStream<'static, Result<w::Operation, Status>>;
    type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;
    fn call(&mut self, _: Request<I>) -> Self::Future {
        let reply = self.0.take().unwrap();
        ready(reply.map(|updates| Response::new(stream::iter(updates).boxed())))
    }
}
struct Execute(Arc<Mutex<Peer>>);
impl server::ServerStreamingService<w::Execute> for Execute {
    type Response = w::Operation;
    type ResponseStream = BoxStream<'static, Result<w::Operation, Status>>;
    type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;
    fn call(&mut self, q: Request<w::Execute>) -> Self::Future {
        let mut peer = self.0.lock().unwrap();
        peer.calls.push(("execute", q.get_ref().skip_cache_lookup));
        if std::mem::take(&mut peer.evict) {
            peer.stored.clear();
        } else {
            let action = q.get_ref().action_digest.clone();
            assert!(peer.stored.contains(&Digest::parse(action).unwrap()));
        }
        Reply(Some(peer.script.remove(0))).call(q)
    }
}
async fn dispatch(
    peer: Arc<Mutex<Peer>>,
    req: http::Request<Incoming>,
) -> Result<http::Response<tonic::body::BoxBody>, Infallible> {
    let path = req.uri().path().to_owned();
    let recorded = peer.lock().unwrap().recorded.clone();
    Ok(match path.rsplit('/').next().unwrap() {
        "GetActionResult" => {
            let Some(found) = recorded else {
                return Ok(Status::not_found("").into_http());
            };
            let get = |_: p::Get| found.clone();
            let mut grpc = server::Grpc::new(ProstCodec::default());
            grpc.unary(Unary(get), req).await
        }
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
                let items = q.items.into_iter().map(|i| {
                    peer.stored.insert(Blob::bytes(&i.data));
                    p::WriteStatus {
                        digest: i.digest,
                        status: None,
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
                Reply(Some(peer.script.remove(0)))
            };
            let mut grpc = server::Grpc::new(ProstCodec::<w::Operation, w::Wait>::default());
            grpc.server_streaming(reply, req).await
        }
        _ => panic!("unexpected call {path}"),
    })
}
async fn run(peer: Peer) -> (Result<Done>, Vec<(&'static str, bool)>) {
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
    let client = Client::over(Remote::from_channel(channel, "test", true));
    let tmp = tempfile::tempdir().unwrap();
    let done = client.run("true", Inputs::default(), "out", tmp.path());
    let done = done.await;
    let calls = std::mem::take(&mut peer.lock().unwrap().calls);
    (done, calls)
}
fn started() -> Result<Updates, Status> {
    Ok(vec![Ok(w::Operation {
        name: "one".into(),
        ..Default::default()
    })])
}
/// A finished action. Exit 1, because that needs no output directory.
fn finished(status: Option<x::Status>) -> Result<Updates, Status> {
    let result = status.is_none().then(|| x::ActionResult {
        exit_code: 1,
        ..Default::default()
    });
    let response = x::ExecuteResponse {
        result,
        cached_result: false,
        status,
    };
    Ok(vec![Ok(w::Operation {
        name: "one".into(),
        done: true,
        response: Some(w::Any {
            type_url: String::new(),
            value: response.encode_to_vec(),
        }),
        ..Default::default()
    })])
}
fn evicted() -> Result<Updates, Status> {
    finished(Some(x::Status {
        code: Code::FailedPrecondition as i32,
        message: "missing".into(),
    }))
}

#[tokio::test]
async fn an_evicted_input_is_sent_again() {
    let (done, calls) = run(Peer {
        script: vec![evicted(), finished(None)],
        evict: true,
        ..Default::default()
    })
    .await;
    assert_eq!(done.unwrap().exit, 1);
    assert_eq!(calls, [("execute", false), ("execute", true)]);
}
#[tokio::test]
async fn an_input_that_stays_away_is_an_error() {
    let (done, calls) = run(Peer {
        script: vec![evicted(), evicted()],
        ..Default::default()
    })
    .await;
    assert!(done.is_err());
    assert_eq!(calls.len(), 2);
}
#[tokio::test]
async fn a_record_without_its_outputs_is_not_accepted_again() {
    let tree = Blob::bytes(b"evicted");
    let (done, calls) = run(Peer {
        recorded: Some(x::ActionResult {
            directories: vec![x::OutputDirectory {
                path: "out".into(),
                tree_digest: Some((&tree).into()),
            }],
            ..Default::default()
        }),
        script: vec![finished(None)],
        ..Default::default()
    })
    .await;
    assert_eq!(done.unwrap().exit, 1);
    assert_eq!(calls, [("execute", true)]);
}
#[tokio::test]
async fn a_dropped_stream_is_resumed() {
    let (done, calls) = run(Peer {
        script: vec![started(), finished(None)],
        ..Default::default()
    })
    .await;
    assert_eq!(done.unwrap().exit, 1);
    assert_eq!(calls, [("execute", false), ("wait", false)]);
}
#[tokio::test]
async fn a_forgotten_operation_is_started_again() {
    let (done, calls) = run(Peer {
        script: vec![started(), Err(Status::not_found("")), finished(None)],
        ..Default::default()
    })
    .await;
    assert_eq!(done.unwrap().exit, 1);
    let names: Vec<_> = calls.iter().map(|c| c.0).collect();
    assert_eq!(names, ["execute", "wait", "execute"]);
}
