//! What a service may lose while a build runs. The real client over a memory pipe.
use super::*;
use crate::{execution::pool::QUEUE, proto as p, remote::unary_fixture::Unary};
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
    /// How long the answers to each Execute take, in order.
    takes: std::vec::IntoIter<Duration>,
    /// Fail this many uploads.
    refuse: usize,
    /// Every object received.
    writes: Vec<Blob>,
    /// The name of each call, and whether an Execute refused a cached answer.
    calls: Vec<(&'static str, bool)>,
}
#[derive(Default)]
struct Reply {
    updates: Option<Result<Updates, Status>>,
    silent: bool,
    takes: Duration,
}
impl<I> server::ServerStreamingService<I> for Reply {
    type Response = x::Operation;
    type ResponseStream = BoxStream<'static, Result<x::Operation, Status>>;
    type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;
    fn call(&mut self, _: Request<I>) -> Self::Future {
        let (reply, silent, takes) = (self.updates.take().unwrap(), self.silent, self.takes);
        let more = move || match silent {
            true => stream::pending().boxed(),
            false => stream::empty().boxed(),
        };
        // The last answer is the late one.
        let late = move |mut updates: Updates| {
            let last = updates.pop();
            let last = stream::once(tokio::time::sleep(takes))
                .flat_map(move |()| stream::iter(last.clone()));
            Response::new(stream::iter(updates).chain(last).chain(more()).boxed())
        };
        ready(reply.map(late))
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
        let takes = peer.takes.next().unwrap_or_default();
        let mut reply = Reply {
            updates: Some(peer.script.remove(0)),
            silent: peer.silent,
            takes,
        };
        reply.call(q)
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
                Reply {
                    updates: Some(peer.script.remove(0)),
                    silent: peer.silent,
                    ..Default::default()
                }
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
fn pool() -> Arc<Pool> {
    Pool::new(QUEUE, "").into()
}
async fn run(peer: Peer) -> (Result<Done>, Vec<(&'static str, bool)>) {
    let (remote, peer) = connect(peer);
    let client = Client::over(remote, Duration::from_secs(600), pool());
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
/// An action that is so far.
fn at(stage: i32) -> Updates {
    let mut at = started();
    let stage = x::Stage { stage };
    at[0].as_mut().unwrap().metadata = Some(x::Any {
        type_url: String::new(),
        value: stage.encode_to_vec(),
    });
    at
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
fn ended(code: Code) -> Updates {
    finished(Some(x::Status {
        code: code as i32,
        message: "missing".into(),
    }))
}
fn evicted() -> Updates {
    ended(Code::FailedPrecondition)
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
async fn a_service_that_restarts_is_asked_again() {
    let (done, calls) = run(Peer {
        script: vec![
            Ok(started()),
            Err(Status::unknown("transport error")),
            Err(Status::unavailable("not yet")),
            Err(Status::not_found("")),
            Ok(finished(None)),
        ],
        ..Default::default()
    })
    .await;
    assert_eq!(done.unwrap().exit, 1);
    let names: Vec<_> = calls.iter().map(|c| c.0).collect();
    assert_eq!(names, ["execute", "wait", "wait", "wait", "execute"]);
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
/// What the client knows of the parts of an action whose result has these `times`.
async fn parts(times: Option<x::Times>) -> BTreeMap<String, u64> {
    let result = x::ActionResult {
        exit_code: 1,
        times,
        ..Default::default()
    };
    let response = x::ExecuteResponse {
        result: Some(result),
        status: None,
    };
    let mut end = finished(None);
    end[0].as_mut().unwrap().response = Some(x::Any {
        type_url: String::new(),
        value: response.encode_to_vec(),
    });
    let (remote, _) = connect(Peer {
        script: vec![Ok(end)],
        takes: vec![Duration::from_secs(9)].into_iter(),
        ..Default::default()
    });
    let client = Client::over(remote, Duration::from_secs(600), pool());
    let tmp = tempfile::tempdir().unwrap();
    let done = client.run("true", Inputs::default(), "out", tmp.path());
    done.await.unwrap();
    client.took()
}
#[tokio::test(start_paused = true)]
async fn an_action_tells_its_parts() {
    // The worker's clock is wrong by years, which does not matter.
    let at = |ms: i64| {
        Some(x::Time {
            seconds: 77 + ms / 1000,
            nanos: (ms % 1000 * 1_000_000) as i32,
        })
    };
    let times = x::Times {
        queued: at(900),
        taken: at(1000),
        fetch: at(1010),
        fetched: at(1310),
        start: at(1320),
        end: at(5320),
        store: at(5400),
        stored: at(7900),
    };
    let own = ["ask_ms", "fetch_ms", "find_ms", "send_ms"];
    let all = parts(Some(times.clone())).await;
    let theirs = |k: &str| !own.contains(&k);
    let theirs: Vec<_> = all.iter().filter(|(k, _)| theirs(k)).collect();
    let theirs: Vec<_> = theirs.into_iter().map(|(k, v)| (&**k, *v)).collect();
    let expected = [
        ("inputs_ms", 300),
        ("other_ms", 2000),
        ("outputs_ms", 2500),
        ("run_ms", 4000),
        ("wait_ms", 100),
    ];
    assert_eq!(theirs, expected);
    // A part that nobody measured is not there, which is not the same as 0.
    let some = parts(Some(x::Times {
        fetched: None,
        ..times
    }));
    assert!(!some.await.contains_key("inputs_ms"));
    assert!(parts(None).await.into_keys().eq(own));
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
async fn silent(updates: Updates, lost: bool) -> (anyhow::Error, Duration) {
    let (remote, _) = connect(Peer {
        script: vec![Ok(updates)],
        silent: true,
        ..Default::default()
    });
    let limit = Duration::from_secs(600);
    let pool = pool();
    if lost {
        pool.lose("others found out".into());
    }
    let client = Client::over(remote, limit, pool);
    let (tmp, start) = (tempfile::tempdir().unwrap(), Instant::now());
    let done = client.run("true", Inputs::default(), "out", tmp.path());
    (done.await.err().unwrap(), start.elapsed())
}
#[tokio::test(start_paused = true)]
async fn a_silent_service_is_given_up() {
    let minutes = |n: u64| Duration::from_secs(60 * n)..Duration::from_secs(60 * n + 9);
    for (updates, lost, time) in [
        (started(), false, minutes(1)),
        // Others have found out already.
        (started(), true, minutes(0)),
        // One more than the action has.
        (at(EXECUTING), false, minutes(11)),
        // The worker went away, and there is no other.
        ([at(EXECUTING), at(QUEUED)].concat(), false, minutes(1)),
    ] {
        let (e, took) = silent(updates, lost).await;
        assert!(
            e.is::<Unreachable>() && time.contains(&took),
            "{e:#} {took:?}"
        );
    }
}
/// The actions of one session at a service that answers the nth one after `takes[n]`.
struct Session {
    client: Client,
    peer: Arc<Mutex<Peer>>,
    pool: Arc<Pool>,
    tmp: tempfile::TempDir,
}
impl Session {
    fn new(answers: Vec<(Updates, u64)>) -> Self {
        let (script, takes): (Vec<_>, Vec<_>) = answers.into_iter().unzip();
        let takes = takes.into_iter().map(Duration::from_secs);
        let (remote, peer) = connect(Peer {
            script: script.into_iter().map(Ok).collect(),
            takes: takes.collect::<Vec<_>>().into_iter(),
            silent: true,
            ..Default::default()
        });
        let pool = pool();
        Self {
            client: Client::over(remote, Duration::from_secs(600), pool.clone()),
            peer,
            pool,
            tmp: tempfile::tempdir().unwrap(),
        }
    }
    /// Submitted after so many seconds. As the build does it: whoever finds that there are no
    /// workers says so to all.
    async fn run(&self, after: u64) -> Result<Done> {
        tokio::time::sleep(Duration::from_secs(after)).await;
        let done = self
            .client
            .run("true", Inputs::default(), "out", self.tmp.path());
        let done = done.await;
        if let Some(e) = done.as_ref().err().filter(|e| e.is::<Unreachable>()) {
            self.pool.lose(e.root_cause().to_string());
        }
        done
    }
}
fn why(done: Result<Done>) -> String {
    format!("{:#}", done.err().unwrap())
}
#[tokio::test(start_paused = true)]
async fn one_that_waits_too_long_comes_home_alone() {
    let ends = |n| (finished(None), n);
    // The service says nothing before an action ends.
    let s = Session::new(vec![
        ends(70),
        ends(20),
        ends(20),
        ends(20),
        ends(20),
        ends(1),
    ]);
    let others = async {
        for _ in 0..4 {
            s.run(1).await.unwrap();
        }
    };
    let (waiting, ()) = tokio::join!(s.run(0), others);
    assert_eq!(why(waiting), "every worker was busy for 60 s");
    assert_eq!(s.run(0).await.unwrap().exit, 1);

    // One long action has the only worker.
    let long = at(EXECUTING).into_iter().chain(finished(None)).collect();
    let s = Session::new(vec![(long, 300), ends(400), ends(1)]);
    let (long, waiting) = tokio::join!(s.run(0), s.run(100));
    assert_eq!(why(waiting), "every worker was busy for 60 s");
    assert_eq!(long.unwrap().exit, 1);
    assert_eq!(s.run(0).await.unwrap().exit, 1);
}
#[tokio::test(start_paused = true)]
async fn what_was_left_in_the_queue_can_keep_a_worker_busy() {
    let long = at(EXECUTING).into_iter().chain(finished(None)).collect();
    let s = Session::new(vec![
        (long, 65),
        (started(), 0),
        (started(), 0),
        (started(), 0),
    ]);
    let (_, left, after, later) = tokio::join!(s.run(0), s.run(1), s.run(66), s.run(130));
    // The worker is free after 65 seconds, and may take the one that was left after 61.
    assert_eq!(
        [why(left), why(after)],
        ["every worker was busy for 60 s"; 2]
    );
    assert_eq!(why(later), "no answer: the service has no workers");
}
#[tokio::test]
async fn all_rounds_have_one_limit() {
    let s = Session::new(vec![(finished(None), 0)]);
    s.client.add("command", Duration::from_secs(599));
    s.run(0).await.unwrap();
    s.client.add("command", Duration::from_millis(1));
    assert_eq!(why(s.run(0).await), "it takes longer than 600 s");
}
#[tokio::test(start_paused = true)]
async fn without_workers_all_come_home_together() {
    let s = Session::new(vec![(started(), 0), (started(), 0)]);
    let start = Instant::now();
    let (one, two) = tokio::join!(s.run(0), s.run(30));
    let none = "no answer: the service has no workers";
    assert_eq!([why(one), why(two)], [none; 2]);
    assert!(start.elapsed() < Duration::from_secs(69));
}
#[tokio::test]
async fn a_refusal_is_about_all_until_a_worker_has_done_something() {
    let no: Result<Updates, _> = Err(Status::failed_precondition("no such property"));
    for script in [vec![no; 2], vec![Ok(evicted()); 4]] {
        let (remote, _) = connect(Peer {
            script,
            ..Default::default()
        });
        let client = Client::over(remote, Duration::from_secs(600), pool());
        let tmp = tempfile::tempdir().unwrap();
        let run = || client.run("true", Inputs::default(), "out", tmp.path());
        assert!(run().await.err().unwrap().is::<Unreachable>());
        client.pool.complete();
        assert!(!run().await.err().unwrap().is::<Unreachable>());
    }
}
#[tokio::test]
async fn the_platform_is_sorted_and_in_both_messages() {
    let sent = |platform: &str| {
        let pool = Pool::new(QUEUE, platform);
        let (remote, _) = connect(Peer::default());
        let client = Client::over(remote, Duration::from_secs(600), pool.into());
        let mut blobs = BTreeMap::new();
        let action = client.action("true", &mut Inputs::default(), "out", &mut blobs);
        let action = action.unwrap();
        let decoded = x::Action::decode(blobs[&action].as_slice()).unwrap();
        let command = Digest::parse(decoded.command_digest).unwrap();
        let command = x::Command::decode(blobs[&command].as_slice()).unwrap();
        (action, decoded.platform, command.platform)
    };
    let (_, one, other) = sent("os=linux, cpu=x86=64,cpu=arm");
    let pairs = one.clone().unwrap().properties.into_iter();
    let pairs: Vec<_> = pairs.map(|p| (p.name, p.value)).collect();
    let wanted = [("cpu", "arm"), ("cpu", "x86=64"), ("os", "linux")];
    assert_eq!(pairs, wanted.map(|(n, v)| (n.into(), v.into())));
    assert_eq!(one, other);

    let (action, none, _) = sent("");
    assert!(none.is_none());
    // As it was before there were properties.
    assert_eq!(
        action.hash,
        "4620e8daae5c268ae182183c4942b663a0ec41f6df73e4cf057b29b61af87b75"
    );
    assert!(Pool::new(QUEUE, "linux").platform().is_err());
}
#[tokio::test]
async fn a_refusal_in_the_answer_counts_too() {
    let sent = |s: &Session| s.peer.lock().unwrap().calls.len();
    let refused = || (ended(Code::InvalidArgument), 0);
    let s = Session::new(vec![refused(), refused()]);
    for _ in 0..2 {
        assert!(s.run(0).await.err().unwrap().is::<Unreachable>());
    }
    assert_eq!(sent(&s), 1);

    let s = Session::new(vec![refused(), (finished(None), 0)]);
    s.pool.complete();
    assert!(!s.run(0).await.err().unwrap().is::<Unreachable>());
    assert_eq!(s.run(0).await.unwrap().exit, 1);

    // That is about the one action.
    let s = Session::new(vec![(ended(Code::DeadlineExceeded), 0)]);
    assert!(!s.run(0).await.err().unwrap().is::<Unreachable>());
}
