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
    stall_read: bool,
    calls: Mutex<Vec<String>>,
    peak: AtomicU64,
    active: AtomicU64,
    partial: bool,
    lookup_error: Option<Status>,
    read: Vec<Result<p::Chunk, Status>>,
    ack: i64,
}
use super::unary_fixture::Unary;
struct ReadParts(Vec<Result<p::Chunk, Status>>, bool);
impl server::ServerStreamingService<p::Read> for ReadParts {
    type Response = p::Chunk;
    type ResponseStream = stream::BoxStream<'static, Result<p::Chunk, Status>>;
    type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;
    fn call(&mut self, _: Request<p::Read>) -> Self::Future {
        let parts = stream::iter(std::mem::take(&mut self.0));
        let parts = if self.1 {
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
async fn dispatch(
    peer: Arc<Peer>,
    req: http::Request<Incoming>,
) -> Result<http::Response<tonic::body::BoxBody>, Infallible> {
    let path = req.uri().path().to_owned();
    peer.calls.lock().unwrap().push(path.clone());
    let n = peer.active.fetch_add(1, Relaxed) + 1;
    peer.peak.fetch_max(n, Relaxed);
    // Keep requests open long enough to expose overlapping independent callers.
    tokio::task::yield_now().await;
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
                .server_streaming(ReadParts(peer.read.clone(), peer.stall_read), req)
                .await
        }
        "/google.bytestream.ByteStream/Write" => {
            server::Grpc::new(ProstCodec::default())
                .client_streaming(Early(peer.ack), req)
                .await
        }
        _ => panic!("unexpected RPC {path}"),
    };
    peer.active.fetch_sub(1, Relaxed);
    Ok(reply)
}
fn client(peer: Peer, writer: bool) -> (Remote, Arc<Peer>) {
    let peer = Arc::new(peer);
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
    (Remote::from_channel(channel, "test", writer), peer)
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
            .publish_files(&recipe, &record, files, tmp.path())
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
    let src = tmp.path().join("one");
    fs::write(&src, [1])?;
    let files = BTreeMap::from([(Blob::bytes(&[1]), src)]);
    futures_util::future::try_join_all((0..32).map(|_| remote.put(&files))).await?;
    let stats = remote.stats();
    assert_eq!(stats["rpcs"], 64);
    assert_eq!(stats["cas_upload_bytes"], 32);
    assert_eq!(stats["in_flight"], 0);
    eprintln!("concurrent publications: {stats}");
    assert!((2..=8).contains(&stats["peak_in_flight"].as_u64().unwrap()));
    assert!(peer.peak.load(Relaxed) <= 8);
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
        let sent = remote.publish_files(&recipe, &record, files, tmp.path());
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
    Ok(())
}
