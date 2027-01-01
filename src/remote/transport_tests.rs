//! Real HTTP/2 + tonic codecs over a private memory pipe; no resolver, port or credentials.
use super::*;
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::{
    convert::Infallible,
    future::{ready, Ready},
    sync::{Arc, Mutex},
};
use tonic::{codegen::http, server, Response, Status};

#[derive(Default)]
struct Peer {
    /// What a read gets, by digest. A read of anything else never ends.
    objects: Option<BTreeMap<String, Vec<u8>>>,
    stall_read: bool,
    /// These answers come late.
    late: BTreeMap<&'static str, Duration>,
    calls: Mutex<Vec<String>>,
    /// Uploads now, and the most at one time.
    sending: AtomicU64,
    peak: AtomicU64,
    partial: bool,
    lookup_error: Option<Status>,
    read: Vec<Result<p::Chunk, Status>>,
    ack: i64,
    compressors: Vec<i32>,
    written: Arc<Mutex<Vec<p::Write>>>,
}
use super::unary_fixture::Unary;
struct ReadParts(Arc<Peer>);
impl server::ServerStreamingService<p::Read> for ReadParts {
    type Response = p::Chunk;
    type ResponseStream = stream::BoxStream<'static, Result<p::Chunk, Status>>;
    type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;
    fn call(&mut self, q: Request<p::Read>) -> Self::Future {
        let (mut parts, mut stalls) = (self.0.read.clone(), self.0.stall_read);
        if let Some(objects) = &self.0.objects {
            let hash = q.get_ref().resource.rsplit('/').nth(1).unwrap();
            let data = objects.get(hash).cloned();
            stalls = data.is_none();
            parts.extend(data.map(|data| p::Chunk { data }).map(Ok));
        }
        let parts = stream::iter(parts);
        let parts = if stalls {
            parts.chain(stream::pending()).boxed()
        } else {
            parts.boxed()
        };
        ready(Ok(Response::new(parts)))
    }
}
struct Early(i64);
impl server::ClientStreamingService<p::Write> for Early {
    type Response = p::Written;
    type Future = Ready<Result<Response<p::Written>, Status>>;
    fn call(&mut self, _: Request<tonic::Streaming<p::Write>>) -> Self::Future {
        ready(Ok(Response::new(p::Written { committed: self.0 })))
    }
}
struct Whole(Arc<Mutex<Vec<p::Write>>>);
impl server::ClientStreamingService<p::Write> for Whole {
    type Response = p::Written;
    type Future = futures_util::future::BoxFuture<'static, Result<Response<p::Written>, Status>>;
    fn call(&mut self, q: Request<tonic::Streaming<p::Write>>) -> Self::Future {
        let written = self.0.clone();
        Box::pin(async move {
            let all: Vec<_> = q.into_inner().try_collect().await?;
            let committed = all.iter().map(|m| m.data.len() as i64).sum();
            *written.lock().unwrap() = all;
            Ok(Response::new(p::Written { committed }))
        })
    }
}
async fn dispatch(
    peer: Arc<Peer>,
    req: http::Request<Incoming>,
) -> Result<http::Response<tonic::body::BoxBody>, Infallible> {
    let path = req.uri().path().to_owned();
    peer.calls.lock().unwrap().push(path.clone());
    let sends = (path == BATCH_PUT).into();
    let n = peer.sending.fetch_add(sends, Relaxed) + sends;
    peer.peak.fetch_max(n, Relaxed);
    // Keep requests open long enough to expose overlapping independent callers.
    tokio::task::yield_now().await;
    if let Some(late) = peer.late.get(path.as_str()) {
        tokio::time::sleep(*late).await;
    }
    let reply = match path.as_str() {
        GET => peer.lookup_error.clone().unwrap().into_http(),
        FIND => {
            server::Grpc::new(ProstCodec::default())
                .max_decoding_message_size(32 << 20)
                .unary(Unary(|q: p::Many| p::Missing { digests: q.digests }), req)
                .await
        }
        BATCH_PUT => {
            server::Grpc::new(ProstCodec::default())
                .unary(
                    Unary(|q: p::BatchUpdate| {
                        let mut items: Vec<_> = q
                            .items
                            .into_iter()
                            .map(|i| {
                                assert_eq!(i.digest, Some((&Blob::bytes(&i.data)).into()));
                                p::WriteStatus {
                                    digest: i.digest,
                                    status: None,
                                }
                            })
                            .collect();
                        if peer.partial {
                            items.pop();
                        }
                        p::BatchUpdateResponse { items }
                    }),
                    req,
                )
                .await
        }
        UPDATE => {
            server::Grpc::new(ProstCodec::default())
                .unary(Unary(|q: p::Update| q.result.unwrap()), req)
                .await
        }
        "/test/Reply" => {
            server::Grpc::new(ProstCodec::default())
                .max_encoding_message_size(32 << 20)
                .unary(
                    Unary(|q: p::Read| p::Chunk {
                        data: vec![0; q.resource.parse::<usize>().unwrap()],
                    }),
                    req,
                )
                .await
        }
        "/google.bytestream.ByteStream/Read" => {
            server::Grpc::new(ProstCodec::default())
                .server_streaming(ReadParts(peer.clone()), req)
                .await
        }
        ASK => {
            server::Grpc::new(ProstCodec::default())
                .unary(
                    Unary(|_: p::Many| p::Capabilities {
                        cache: Some(p::CacheCapabilities {
                            compressors: peer.compressors.clone(),
                        }),
                        execution: None,
                    }),
                    req,
                )
                .await
        }
        STREAM_PUT if !peer.compressors.is_empty() && peer.ack == 0 => {
            server::Grpc::new(ProstCodec::default())
                .client_streaming(Whole(peer.written.clone()), req)
                .await
        }
        "/google.bytestream.ByteStream/Write" => {
            server::Grpc::new(ProstCodec::default())
                .client_streaming(Early(peer.ack), req)
                .await
        }
        _ => panic!("unexpected RPC {path}"),
    };
    peer.sending.fetch_sub(sends, Relaxed);
    Ok(reply)
}
/// The same on a line that has just brought so many bytes a second.
pub(crate) async fn with_line(contents: impl IntoIterator<Item = Vec<u8>>, speed: u64) -> Remote {
    let remote = with(contents);
    let other = Blob {
        hash: Blob::bytes(b"other").hash,
        size: 1 << 40,
    };
    let coming = remote.pace.fetch(&other);
    tokio::time::sleep(Duration::from_secs(1)).await;
    coming.came(speed);
    drop(coming);
    remote
}
/// A server that has these, and never ends a read of anything else.
pub(crate) fn with(objects: impl IntoIterator<Item = Vec<u8>>) -> Remote {
    let objects = objects.into_iter().map(|o| (Blob::bytes(&o).hash, o));
    let peer = Peer {
        objects: Some(objects.collect()),
        ..Peer::default()
    };
    client(peer, true).0
}
fn client(peer: Peer, writer: bool) -> (Remote, Arc<Peer>) {
    let peer = Arc::new(peer);
    let server = peer.clone();
    let moved = Arc::new(Moved::default());
    let count = Arc::clone(&moved);
    let connector = tower::service_fn(move |_| {
        let server = server.clone();
        let (client, transport) = tokio::io::duplex(128 << 10);
        tokio::spawn(async move {
            let svc = service_fn(move |req| dispatch(server.clone(), req));
            // Room for uploads that it does not read yet.
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .initial_connection_window_size(64 << 20)
                .serve_connection(TokioIo::new(transport), svc)
                .await;
        });
        ready(Ok::<_, std::io::Error>(TokioIo::new(Line(
            client,
            count.clone(),
            |_| (),
        ))))
    });
    let channel = tonic::transport::Endpoint::from_static("http://in-memory.invalid")
        .connect_with_connector_lazy(connector);
    let remote = Remote::from_channel(channel, "test", writer);
    (Remote { moved, ..remote }, peer)
}

/// Ending a call is something on the line too.
#[tokio::test(start_paused = true)]
async fn all_who_wait_for_a_server_that_hangs_give_up_together() -> Result<()> {
    let late = BTreeMap::from([(FIND, Duration::from_secs(500))]);
    let peer = Peer {
        late,
        ..Peer::default()
    };
    let (remote, _) = client(peer, true);
    let source = tempfile::NamedTempFile::new()?;
    let files = BTreeMap::from([(Blob::bytes(b""), source.path().into())]);
    let began = tokio::time::Instant::now();
    let ends = (0..8).map(|n| {
        let (remote, files) = (&remote, &files);
        async move {
            tokio::time::sleep(LOOK / 10 * n).await;
            remote.unless_silent(remote.put(files)).await.unwrap_err()
        }
    });
    futures_util::future::join_all(ends).await;
    assert!(began.elapsed() < SILENT * 2, "{:?}", began.elapsed());
    Ok(())
}

/// A compile waits for these answers, and nobody for an upload.
#[tokio::test(start_paused = true)]
async fn a_question_and_a_fetch_do_not_wait_for_uploads() -> Result<()> {
    const HANGS: Duration = Duration::from_secs(500);
    let peer = Peer {
        lookup_error: Some(Status::not_found("")),
        late: BTreeMap::from([(STREAM_PUT, HANGS)]),
        read: vec![Ok(p::Chunk {
            data: vec![0; SMALL as usize + 1],
        })],
        ..Peer::default()
    };
    let (remote, _) = client(peer, true);
    let tmp = tempfile::tempdir()?;
    let mut files = BTreeMap::new();
    for i in 0..WINDOW as u8 {
        let bytes = vec![i; SMALL as usize + 1];
        let path = tmp.path().join(i.to_string());
        fs::write(&path, &bytes)?;
        files.insert(Blob::bytes(&bytes), path);
    }
    let first = Blob::bytes(&vec![0; SMALL as usize + 1]);
    let wanted = BTreeMap::from([(first, tmp.path().join("fetched"))]);
    let asks = async {
        while remote.writing.load(Relaxed) < WINDOW as u64 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let began = tokio::time::Instant::now();
        assert_eq!(remote.lookup(&Blob::bytes(b"recipe")).await?, None);
        remote.fetch(&wanted).await?;
        assert!(began.elapsed() < HANGS / 2);
        Ok(())
    };
    tokio::select! {
        sent = remote.put(&files) => bail!("sent {sent:?}"),
        asked = asks => asked,
    }
}

/// The clock of this test jumps, so it takes no time.
#[tokio::test(start_paused = true)]
async fn a_server_that_hangs_is_given_up_and_a_busy_one_is_not() -> Result<()> {
    const HANGS: Duration = Duration::from_secs(500);
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("source");
    fs::write(&source, "contents")?;
    let files = BTreeMap::from([(Blob::bytes(b"contents"), source)]);
    for (call, late, limit) in [
        (FIND, HANGS, Some(SILENT)),
        (BATCH_PUT, HANGS, Some(CONFIRM)),
        (BATCH_PUT, CONFIRM / 2, None),
    ] {
        let late = BTreeMap::from([(call, late)]);
        let peer = Peer {
            late,
            ..Peer::default()
        };
        let (remote, _) = client(peer, true);
        // Whoever packs something asks for nothing.
        let packs = async {
            tokio::time::sleep(HANGS).await;
            Ok(())
        };
        remote.unless_silent(packs).await?;
        let began = tokio::time::Instant::now();
        let sent = remote.unless_silent(remote.put(&files)).await;
        let took = began.elapsed();
        match limit {
            None => drop(sent?),
            Some(limit) => {
                assert!(sent.unwrap_err().is::<Unreachable>());
                assert!(took >= limit && took < limit * 2, "{call} {took:?}");
            }
        }
    }
    Ok(())
}

/// A machine with too much to do does not see what the server sends.
#[tokio::test(start_paused = true)]
async fn a_server_does_not_hang_while_this_machine_stands_still() -> Result<()> {
    let (remote, _) = client(Peer::default(), true);
    let _asks = remote.start(GET);
    let mut waits = std::pin::pin!(remote.unless_silent(std::future::pending::<Result<()>>()));
    for _ in 0..3 {
        assert!(futures_util::poll!(&mut waits).is_pending());
        tokio::time::advance(SILENT * 2).await;
    }
    assert!(futures_util::poll!(&mut waits).is_pending());
    // Now it looks, and nothing comes.
    let began = tokio::time::Instant::now();
    assert!(waits.await.unwrap_err().is::<Unreachable>());
    assert!(began.elapsed() > SILENT / 2, "{:?}", began.elapsed());
    Ok(())
}

/// However long it takes: contents that Kiri fetches itself can be before it on the line.
#[tokio::test(start_paused = true)]
async fn an_answer_may_be_late_while_something_moves() -> Result<()> {
    let late = SILENT * 5;
    let short = Some(SILENT / 30);
    let cases = [
        (true, false, None),
        (false, false, None),
        (false, true, None),
        // That it hangs is for all to know, also from a command that is done sooner.
        (false, false, short),
        (false, true, short),
    ];
    for (moves, sends, without) in cases {
        let peer = Peer {
            late: BTreeMap::from([(GET, late)]),
            lookup_error: Some(Status::not_found("")),
            ..Peer::default()
        };
        let (remote, _) = client(peer, true);
        let _sends = sends.then(|| remote.start(STREAM_PUT));
        let line = async {
            loop {
                tokio::time::sleep(SILENT / 2).await;
                remote.moved.came.fetch_add(moves.into(), Relaxed);
            }
        };
        let recipe = Blob::bytes(b"recipe");
        let began = tokio::time::Instant::now();
        let answer = tokio::select! {
            answer = remote.answer(remote.lookup(&recipe), || without) => answer,
            () = line => unreachable!(),
        };
        let took = began.elapsed();
        if moves {
            assert_eq!(answer?, None);
            assert!(took >= late, "{took:?}");
        } else {
            assert!(answer.unwrap_err().is::<Unreachable>());
            assert!(took >= SILENT && took < SILENT + LOOK * 5, "{took:?}");
        }
        // What is being sent may still be confirmed.
        assert_eq!(remote.hangs.load(Relaxed), !moves && !sends);
    }
    Ok(())
}

/// A server can answer others and not this one, or the line is full of what another build gets.
#[tokio::test(start_paused = true)]
async fn a_question_takes_no_longer_than_the_command_unless_that_is_short() -> Result<()> {
    // How often something moves does not matter.
    for (without, limit, often) in [
        (SILENT / 30, SILENT, LOOK),
        (SILENT * 2, SILENT * 2, LOOK),
        (SILENT / 30, SILENT, SILENT / 2),
    ] {
        let peer = Peer {
            late: BTreeMap::from([(GET, SILENT * 50)]),
            ..Peer::default()
        };
        let (remote, _) = client(peer, true);
        let line = async {
            loop {
                tokio::time::sleep(often).await;
                remote.moved.came.fetch_add(1, Relaxed);
            }
        };
        let recipe = Blob::bytes(b"recipe");
        let began = tokio::time::Instant::now();
        let answer = tokio::select! {
            answer = remote.answer(remote.lookup(&recipe), || Some(without)) => answer,
            () = line => unreachable!(),
        };
        assert!(answer.unwrap_err().is::<Slower>());
        let took = began.elapsed();
        assert!(took >= limit && took < limit + often + LOOK * 3, "{took:?}");
        assert!(!remote.hangs.load(Relaxed));
    }
    Ok(())
}

/// Here the command has asked for something large. Its questions are answered.
#[tokio::test(start_paused = true)]
async fn contents_that_never_come_are_slow_only_if_others_come() -> Result<()> {
    let large = Blob {
        size: 100 << 20,
        ..Blob::bytes(b"large")
    };
    let mine = || BTreeMap::from([(large.clone(), large.size)]);
    for came in [0, 50 << 20] {
        for moves in [false, true] {
            let (remote, _) = client(Peer::default(), true);
            let fetch = async {
                let _call = remote.start(STREAM_GET);
                let coming = remote.pace.fetch(&large);
                for _ in 0..10 {
                    tokio::time::sleep(LOOK).await;
                    coming.came(came / 10);
                    remote.moved.came.fetch_add(came / 10, Relaxed);
                }
                std::future::pending::<Result<()>>().await
            };
            let others = async {
                loop {
                    tokio::time::sleep(LOOK).await;
                    remote.moved.came.fetch_add(moves.into(), Relaxed);
                }
            };
            let without = || Some(SILENT);
            let began = tokio::time::Instant::now();
            let e = tokio::select! {
                e = remote.unless_silent(remote.unless_slower(fetch, mine, without)) => e.unwrap_err(),
                () = others => unreachable!(),
            };
            let took = began.elapsed();
            assert_eq!(e.is::<Slower>(), moves, "{came} {took:?}");
            assert_eq!(e.is::<Unreachable>(), !moves);
            assert_eq!(remote.hangs.load(Relaxed), !moves);
            assert!(took < SILENT * 2, "{took:?}");
        }
    }
    Ok(())
}

/// Every turn is taken by large contents, for as long as the test runs.
#[tokio::test(start_paused = true)]
async fn something_small_waits_for_no_turn() -> Result<()> {
    let (remote, peer) = client(Peer::default(), false);
    let _taken = remote.fetches.acquire_many(WINDOW as u32).await?;
    let to = tempfile::tempdir()?;
    let small = BTreeMap::from([(Blob::bytes(b"list"), to.path().join("list"))]);
    let fetched = tokio::time::timeout(SILENT, remote.fetch(&small));
    // This server has no contents.
    assert!(fetched.await?.is_err());
    assert_eq!(*peer.calls.lock().unwrap(), [BATCH_GET]);
    Ok(())
}

#[tokio::test]
async fn only_ac_not_found_is_a_miss() -> Result<()> {
    for code in [Code::NotFound, Code::PermissionDenied, Code::Unavailable] {
        let (remote, _) = client(
            Peer {
                lookup_error: Some(Status::new(code, "")),
                ..Peer::default()
            },
            false,
        );
        match remote.lookup(&Blob::bytes(b"recipe")).await {
            Ok(hit) => assert_eq!((code, hit), (Code::NotFound, None)),
            Err(e) => {
                assert_ne!(code, Code::NotFound);
                assert_eq!(e.downcast::<Status>()?.code(), code);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn publication_has_one_missing_query_and_no_ac_after_partial_cas() -> Result<()> {
    for (writer, partial) in [(true, false), (true, true), (false, false)] {
        let (remote, peer) = client(
            Peer {
                partial,
                ..Peer::default()
            },
            writer,
        );
        let tmp = tempfile::tempdir()?;
        let bytes = b"manifest";
        let record = Blob::bytes(bytes);
        let src = tmp.path().join("record");
        fs::write(&src, bytes)?;
        // Empty is both a payload and an index input; there must be just one copy.
        let empty = tmp.path().join("empty");
        fs::write(&empty, [])?;
        let files = BTreeMap::from([(record.clone(), src), (Blob::bytes(b""), empty)]);
        let recipe = Blob::bytes(b"recipe");
        let ok = remote
            .publish_files(&recipe, &record, files, None, tmp.path())
            .await
            .is_ok();
        assert_eq!(ok, writer && !partial);
        let expected = if !writer {
            vec![]
        } else if partial {
            vec![FIND, BATCH_PUT]
        } else {
            vec![FIND, BATCH_PUT, UPDATE]
        };
        assert_eq!(*peer.calls.lock().unwrap(), expected);
        let stats = remote.stats();
        assert_eq!(stats["rpcs"], expected.len() as u64);
        assert_eq!(
            stats["rpc_attempts_by_method"]["FindMissingBlobs"],
            u64::from(writer)
        );
        assert_eq!(
            stats["rpc_attempts_by_method"]["BatchUpdateBlobs"],
            u64::from(writer)
        );
        assert_eq!(
            stats["rpc_attempts_by_method"]["UpdateActionResult"],
            u64::from(ok)
        );
        eprintln!("publication writer={writer} partial={partial} {stats}");
        let bytes = if ok {
            record.size + index(&recipe).1.iter().map(|v| v.len() as u64).sum::<u64>()
        } else {
            0
        };
        assert_eq!(stats["cas_upload_bytes"], bytes);
        assert!(stats["wire_bytes"].is_null());
    }
    Ok(())
}
#[tokio::test]
async fn encoded_limit_includes_protobuf_and_grpc_envelope() -> Result<()> {
    let (remote, peer) = client(Peer::default(), false);
    let limit = 16 << 20;
    for extra in [0, 1] {
        let q = p::Many {
            instance: "a".repeat(limit - 10 + extra),
            digests: vec![],
        };
        assert_eq!(q.encoded_len() + 5, limit + extra);
        let r: Result<p::Missing> = remote.unary(FIND, q).await;
        assert_eq!(r.is_ok(), extra == 0);
    }
    assert_eq!(
        peer.calls.lock().unwrap().len(),
        1,
        "oversize request dispatched"
    );
    for extra in [0, 1] {
        let q = p::Read {
            resource: (limit - 10 + extra).to_string(),
        };
        let r: Result<p::Chunk> = remote.unary("/test/Reply", q).await;
        assert_eq!(r.is_ok(), extra == 0, "inbound encoded bound");
    }
    Ok(())
}
#[tokio::test]
async fn independent_puts_share_a_window() -> Result<()> {
    let (remote, peer) = client(Peer::default(), true);
    let tmp = tempfile::tempdir()?;
    let sets = (0..32).map(|n: u8| {
        let src = tmp.path().join(n.to_string());
        fs::write(&src, [n])?;
        Ok(BTreeMap::from([(Blob::bytes(&[n]), src)]))
    });
    let sets = sets.collect::<Result<Vec<_>>>()?;
    futures_util::future::try_join_all(sets.iter().map(|files| remote.put(files))).await?;
    let stats = remote.stats();
    assert_eq!(stats["rpcs"], 64);
    assert_eq!(stats["cas_upload_bytes"], 32);
    assert_eq!(stats["in_flight"], 0);
    eprintln!("concurrent publications: {stats}");
    assert!((2..=8).contains(&peer.peak.load(Relaxed)));
    Ok(())
}
#[tokio::test]
async fn bytestream_verifies_completion_before_counting_or_exposing_data() -> Result<()> {
    let bytes = vec![7; SMALL as usize + 1];
    let key = Blob::bytes(&bytes);
    let part = |data: Vec<u8>| p::Chunk { data };
    let tmp = tempfile::tempdir()?;
    for (i, (ok, read)) in [
        (
            true,
            vec![Ok(part(vec![])), Ok(part(bytes.clone())), Ok(part(vec![]))],
        ),
        (false, vec![Ok(part(bytes[..17].to_vec()))]),
        (false, vec![Ok(part(vec![9; bytes.len()]))]),
        (false, vec![Ok(part(vec![7; bytes.len() + 1]))]),
        (
            false,
            vec![Ok(part(bytes.clone())), Err(Status::unavailable("lost"))],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (remote, _) = client(
            Peer {
                read,
                ..Peer::default()
            },
            false,
        );
        let out = tmp.path().join(i.to_string());
        assert_eq!(
            remote
                .fetch(&BTreeMap::from([(key.clone(), out.clone())]))
                .await
                .is_ok(),
            ok
        );
        assert_eq!(out.exists(), ok);
        if ok {
            assert_eq!(fs::read(out)?, bytes);
        }
        assert_eq!(
            remote.stats()["cas_download_bytes"],
            if ok { key.size } else { 0 }
        );
    }
    Ok(())
}
#[tokio::test]
async fn stalled_read_reports_client_deadline_without_installing_a_partial_object() -> Result<()> {
    let (remote, _) = client(
        Peer {
            read: vec![Ok(p::Chunk { data: vec![7; 17] })],
            stall_read: true,
            ..Peer::default()
        },
        false,
    );
    let tmp = tempfile::tempdir()?;
    let out = tmp.path().join("output");
    let files = BTreeMap::from([(Blob::bytes(&vec![7; SMALL as usize + 1]), out.clone())]);
    let fetch = tokio::spawn(async move { remote.fetch(&files).await });
    // Advance the clock only after the actual reader has staged the prefix.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            for entry in fs::read_dir(tmp.path())? {
                if entry?.metadata()?.len() == 17 {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    assert!(!out.exists());
    tokio::time::pause();
    tokio::time::advance(TIMEOUT).await;
    let err = fetch.await?.unwrap_err();
    assert!(err.downcast_ref::<tokio::time::error::Elapsed>().is_some());
    assert_eq!(fs::read_dir(tmp.path())?.count(), 0);
    assert_eq!(
        err.downcast_ref::<&'static str>(),
        Some(&"storage client deadline exceeded")
    );
    Ok(())
}

#[tokio::test]
async fn a_publication_gives_way_to_a_fetch_but_not_for_ever() -> Result<()> {
    for ends in [true, false] {
        // Two processes, each with its own connection.
        let (mut remote, peer) = client(Peer::default(), true);
        let stalls = Peer {
            stall_read: true,
            ..Peer::default()
        };
        let (mut other, from) = client(stalls, false);
        let tmp = tempfile::tempdir()?;
        remote.fetching = Some(tmp.path().join("fetching"));
        other.fetching = remote.fetching.clone();
        let (large, record) = (Blob::bytes(&vec![7; SMALL as usize + 1]), Blob::bytes(b"m"));
        let source = tmp.path().join("record");
        fs::write(&source, b"m")?;
        let called = |peer: &Peer, path: &str| peer.calls.lock().unwrap().iter().any(|p| p == path);
        let until = async |peer: &Peer, path: &str| {
            while !called(peer, path) {
                tokio::task::yield_now().await;
            }
        };
        let wanted = [(large, tmp.path().join("out"))].into();
        let fetch = tokio::spawn(async move { other.fetch(&wanted).await });
        until(&from, STREAM_GET).await;
        let recipe = Blob::bytes(b"r");
        let files = [(record.clone(), source)].into();
        let sent = remote.publish_files(&recipe, &record, files, None, tmp.path());
        let look = async {
            until(&peer, FIND).await;
            for _ in 0..1000 {
                tokio::task::yield_now().await;
            }
            assert!(!called(&peer, BATCH_PUT));
            if ends {
                fetch.abort();
            } else {
                tokio::time::pause();
                tokio::time::advance(GIVE_WAY).await;
            }
        };
        tokio::join!(sent, look).0?;
        assert!(called(&peer, UPDATE));
    }
    Ok(())
}
#[tokio::test]
async fn racing_bytestream_writer_needs_exact_ack() -> Result<()> {
    let bytes = vec![42; 4 << 20];
    let key = Blob::bytes(&bytes);
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("blob");
    fs::write(&path, bytes)?;
    let files = BTreeMap::from([(key.clone(), path)]);
    for ack in [
        key.size as i64,
        -1,
        0,
        key.size as i64 - 1,
        key.size as i64 + 1,
    ] {
        let (remote, _) = client(
            Peer {
                ack,
                ..Peer::default()
            },
            true,
        );
        let ok = ack == key.size as i64;
        assert_eq!(remote.put(&files).await.is_ok(), ok);
        assert_eq!(
            remote.stats()["cas_upload_bytes"],
            if ok { key.size } else { 0 }
        );
    }
    // Compressed: it is there already, or only a part arrived.
    for (ack, ok) in [(-1, true), (1, false)] {
        let peer = Peer {
            ack,
            compressors: vec![1],
            ..Peer::default()
        };
        assert_eq!(client(peer, true).0.put(&files).await.is_ok(), ok);
    }
    Ok(())
}
#[tokio::test]
async fn large_objects_travel_compressed_and_are_checked_as_they_are() -> Result<()> {
    let bytes: Vec<u8> = (0..1u32 << 20)
        .flat_map(|i| (i / 7).to_le_bytes())
        .collect();
    let key = Blob::bytes(&bytes);
    let tmp = tempfile::tempdir()?;
    let at = |n: &str| BTreeMap::from([(key.clone(), tmp.path().join(n))]);
    fs::write(tmp.path().join("in"), &bytes)?;
    let peer = Peer {
        compressors: vec![0, 1],
        ..Peer::default()
    };
    let (remote, peer) = client(peer, true);
    for _ in 0..2 {
        remote.put(&at("in")).await?;
    }
    let asked = |c: &&String| *c == ASK;
    assert_eq!(peer.calls.lock().unwrap().iter().filter(asked).count(), 1);
    let sent = std::mem::take(&mut *peer.written.lock().unwrap());
    let (mut packed, last) = (Vec::new(), sent.len() - 1);
    for (i, m) in sent.into_iter().enumerate() {
        let name = format!("/compressed-blobs/zstd/{}/{}", key.hash, key.size);
        assert!(m.resource.starts_with("test/uploads/") && m.resource.ends_with(&name));
        assert_eq!((m.offset, m.finish), (packed.len() as i64, i == last));
        packed.extend(m.data);
    }
    assert!(packed.len() < bytes.len() / 2);
    assert_eq!(zstd::decode_all(&*packed)?, bytes);

    // What is zstd already goes as it is, both ways.
    let magic = 0xFD2F_B528_u32.to_le_bytes();
    let own = [&magic[..], &bytes].concat();
    let own_key = Blob::bytes(&own);
    let at_own = |n: &str| BTreeMap::from([(own_key.clone(), tmp.path().join(n))]);
    fs::write(tmp.path().join("own"), &own)?;
    let peer = Peer {
        compressors: vec![1],
        read: vec![Ok(p::Chunk { data: own.clone() })],
        ..Peer::default()
    };
    let (remote, peer) = client(peer, true);
    remote.put(&at_own("own")).await?;
    let sent = std::mem::take(&mut *peer.written.lock().unwrap());
    let sent: Vec<u8> = sent.into_iter().flat_map(|m| m.data).collect();
    assert!(sent == own);
    remote.fetch(&at_own("back.zst")).await?;
    assert!(fs::read(tmp.path().join("back.zst"))? == own);

    // Whole, cut short, and with other contents.
    let other = zstd::encode_all(&*vec![7; bytes.len()], 1)?;
    let short = packed[..packed.len() / 2].to_vec();
    for (i, (ok, data)) in [(true, packed), (false, short), (false, other)]
        .into_iter()
        .enumerate()
    {
        let parts = data.chunks(1000).map(|c| p::Chunk { data: c.into() });
        let peer = Peer {
            compressors: vec![1],
            read: parts.map(Ok).collect(),
            ..Peer::default()
        };
        let out = tmp.path().join(i.to_string());
        let (remote, _) = client(peer, false);
        assert_eq!(remote.fetch(&at(&i.to_string())).await.is_ok(), ok);
        assert_eq!(fs::read(out).ok(), ok.then(|| bytes.clone()));
    }
    Ok(())
}

/// macOS refuses instead, as if nobody listened.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_server_with_a_full_queue_is_waited_for() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("s");
    let listener = std::os::unix::net::UnixListener::bind(&path)?;
    // One may wait.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let first = attach(&path).await?;
    let full = UnixStream::connect(&path).await.unwrap_err();
    assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
    let second = tokio::spawn(async move { attach(&path).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!second.is_finished());
    drop(listener.accept()?);
    second.await??;
    drop(first);
    Ok(())
}
