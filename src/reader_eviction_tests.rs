//! Configured read path from a prepared snapshot to a fresh launch and atomic export.
//! No operator files, external service, SDK, or sandbox are needed.
use super::*;
use std::{
    process::Command,
    sync::{Arc, Mutex},
};
use tonic::{
    codec::ProstCodec,
    server::Grpc,
    transport::{Certificate, Identity, Server, ServerTlsConfig},
};

use crate::{proto as p, remote::unary_fixture::Unary};

#[derive(Default)]
struct Peer {
    manifest: Option<Blob>,
    blobs: BTreeMap<Blob, Vec<u8>>,
    evict_on_fetch: Option<Blob>,
    reads: Vec<Blob>,
    missing: Vec<Blob>,
    unexpected: Vec<String>,
}

impl Peer {
    fn read(&mut self, q: p::Many) -> p::BatchReadResponse {
        let items = q
            .digests
            .into_iter()
            .map(|d| {
                let key = p::Digest::parse(Some(d.clone())).unwrap();
                // Payload fetch follows manifest verification and admission by the plan.
                if self.evict_on_fetch.as_ref() == Some(&key) {
                    assert!(self.blobs.remove(&key).is_some());
                    self.evict_on_fetch = None;
                }
                self.reads.push(key.clone());
                let data = self.blobs.get(&key).cloned();
                if data.is_none() {
                    self.missing.push(key);
                }
                p::ReadItem {
                    digest: Some(d),
                    status: data.is_none().then_some(p::Status { code: 5 }),
                    data: data.unwrap_or_default(),
                    compressor: 0,
                }
            })
            .collect();
        p::BatchReadResponse { items }
    }
}

// Exercise the real authenticated client constructor, using only ephemeral local identities.
async fn serve(peer: Arc<Mutex<Peer>>, dir: &Path) -> Result<impl AsyncFn() -> Result<Remote>> {
    fs::write(
        dir.join("extensions"),
        "subjectAltName=DNS:localhost\nextendedKeyUsage=clientAuth,serverAuth\n",
    )?;
    for args in [
        "req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=test-ca -keyout ca.key -out ca.pem -addext basicConstraints=critical,CA:TRUE",
        "req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=localhost -keyout leaf.key -out leaf.csr",
        "x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -set_serial 2 -days 1 -extfile extensions -out leaf.pem",
    ] {
        let output = Command::new("openssl").args(args.split_whitespace()).current_dir(dir).output()?;
        ensure!(output.status.success(), "openssl fixture setup failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    let ca = fs::read(dir.join("ca.pem"))?;
    let cert = fs::read(dir.join("leaf.pem"))?;
    let key = fs::read(dir.join("leaf.key"))?;
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(&cert, &key))
        .client_ca_root(Certificate::from_pem(&ca));
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let endpoint = format!("https://{}", listener.local_addr()?);
    let router = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let peer = peer.clone();
        async move {
            let mut grpc = Grpc::new(ProstCodec::default());
            match request.uri().path().rsplit('/').next().unwrap() {
                "GetActionResult" if peer.lock().unwrap().manifest.is_none() => {
                    tonic::Status::not_found("no action result").into_http()
                }
                "GetActionResult" => {
                    grpc.unary(
                        Unary(|_: p::Get| p::ActionResult {
                            exit: 0,
                            files: vec![p::OutputFile {
                                path: "manifest".into(),
                                digest: peer.lock().unwrap().manifest.as_ref().map(Into::into),
                            }],
                        }),
                        request,
                    )
                    .await
                }
                "BatchReadBlobs" => {
                    Grpc::new(ProstCodec::default())
                        .unary(
                            Unary(|q: p::Many| {
                                let mut peer = peer.lock().unwrap();
                                peer.read(q)
                            }),
                            request,
                        )
                        .await
                }
                other => {
                    peer.lock().unwrap().unexpected.push(other.to_owned());
                    tonic::Status::unimplemented("read-only fixture").into_http()
                }
            }
        }
    });
    let server = Server::builder().tls_config(tls)?.add_routes(router.into());
    tokio::spawn(
        server.serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    Ok(async move || {
        Remote::connect(
            &endpoint,
            "localhost",
            "fixture",
            false,
            ca.clone(),
            cert.clone(),
            key.clone(),
        )
        .await
    })
}

fn prepared() -> Prepared {
    Prepared {
        source: Default::default(),
        build_contract: Blob::bytes(b"build-contract"),
        bwrap: Blob::bytes(b"sandbox"),
        kernel: "fixture".into(),
    }
}

const PROGRAM: &str = "target/check-payload";
const PAYLOAD: &str = "target/named-payload";
// Valid standalone programs as well as distinct payloads for the named check.
const OLD: &str = "#!/bin/sh\n# old";
const NEW: &str = "#!/bin/sh\n# new";

fn seed(peer: &mut Peer, plan: &Plan, payload: &[u8], no_run: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("target"))?;
    let script=b"#!/bin/sh\nset -eu\ntest \"$(cat target/named-payload)\" = \"$1\"\nprintf 'test reads_named_payload ... ok\\n'\n";
    fs::write(root.path().join(PROGRAM), script)?;
    fs::set_permissions(root.path().join(PROGRAM), fs::Permissions::from_mode(0o755))?;
    fs::write(root.path().join(PAYLOAD), payload)?;
    let mut built = Built {
        files: BTreeSet::from([PROGRAM.into(), PAYLOAD.into()]),
        launch: vec![Launch {
            args: vec![format!("/{PROGRAM}"), std::str::from_utf8(payload)?.into()],
            cwd: "/src".into(),
            env: Default::default(),
        }],
        cargo_units: 1,
        ..Built::default()
    };
    if no_run {
        // The handoff inventory contains only Cargo-reported executable paths.
        fs::set_permissions(root.path().join(PAYLOAD), fs::Permissions::from_mode(0o755))?;
        built.launch.clear();
        built.test_programs = built
            .files
            .iter()
            .map(|name| cargo::TestProgram {
                package_id: "fixture".into(),
                name: name[7..].into(),
                kind: vec!["test".into()],
                path: name.clone(),
                test: true,
            })
            .collect();
    }
    let doc = make_document(
        root.path(),
        built,
        plan.recipe(ACTION).clone(),
        plan.execution(ACTION)?.unwrap(),
    )?;
    let bytes = serde_json::to_vec(&doc)?;
    peer.manifest = Some(Blob::bytes(&bytes));
    for data in [bytes, script.to_vec(), payload.to_vec()] {
        peer.blobs.insert(Blob::bytes(&data), data);
    }
    Ok(())
}

fn launch(work: &Path, arg: &str) -> Result<bool> {
    let output = Command::new(work.join(PROGRAM))
        .arg(arg)
        .current_dir(work)
        .output()?;
    if output.status.success() {
        assert_eq!(output.stdout, b"test reads_named_payload ... ok\n");
    }
    Ok(output.status.success())
}

async fn check_recovery(no_run: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    let peer = Arc::new(Mutex::new(Peer::default()));
    let policy: Policy = serde_json::from_value(
        json!({"role":"reader","scope":"fixture","source":root.path(),"epoch":1,"jobs":1,"commit":"fixture","sdk_sha256":"fixture","endpoint":"unused","domain":"unused"}),
    )?;
    let previous = root.path().join("previous");
    let next = root.path().join("next");
    let request = |dest: &Path| {
        let mut args = vec![
            "test".into(),
            "--tests".into(),
            "--kiri-out".into(),
            dest.to_str().unwrap().into(),
        ];
        if no_run {
            args.push("--no-run".into());
        }
        Request::parse(args)
    };
    let plan = prepared().plan(&policy, &request(&previous)?)?;
    let connect = serve(peer.clone(), root.path()).await?;
    let launches = std::cell::Cell::new(0);
    let run = async |dest: &Path| {
        let work = tempfile::tempdir_in(root.path())?;
        let req = request(dest)?;
        let result = prepared_run(
            Invocation {
                start: Instant::now(),
                explain: false,
                policy: &policy,
                work: work.path(),
                req: &req,
            },
            prepared(),
            &connect,
            async |item, _, work, _| {
                launches.set(launches.get() + 1);
                assert_eq!(item.args[0], format!("/{PROGRAM}"));
                launch(work, &item.args[1])
            },
        )
        .await;
        if no_run && matches!(result, Ok(true)) {
            // Same filesystem, private single-link programs: the no-run export
            // consumed the installed source rather than taking the normal copy path.
            assert!(!work.path().join(PROGRAM).try_exists()?);
        }
        result
    };

    let miss = run(&next).await.unwrap_err();
    assert_eq!(miss.to_string(), "reader-cache-miss");
    assert!(!next.try_exists()?);
    assert_eq!(launches.get(), 0);
    assert!(peer.lock().unwrap().reads.is_empty());

    seed(&mut peer.lock().unwrap(), &plan, OLD.as_bytes(), no_run)?;
    assert!(run(&previous).await?);
    let inventory = fs::read(previous.join("inventory.json"))?;

    let key = Blob::bytes(NEW.as_bytes());
    {
        let mut p = peer.lock().unwrap();
        seed(&mut p, &plan, NEW.as_bytes(), no_run)?;
        p.reads.clear();
        p.evict_on_fetch = Some(key.clone());
    }
    let refused = run(&next).await;
    // The command line prints only static reasons.
    assert_eq!(
        refused.unwrap_err().downcast_ref::<&'static str>(),
        Some(&"CAS object not found")
    );
    assert!(!next.try_exists()?);
    assert_eq!(launches.get(), if no_run { 0 } else { 1 });
    {
        let p = peer.lock().unwrap();
        assert_eq!(p.reads.first(), p.manifest.as_ref());
        assert_eq!(p.missing.as_slice(), std::slice::from_ref(&key));
        assert!(p.unexpected.is_empty(), "reader attempted a non-read RPC");
    }
    assert_eq!(fs::read(previous.join("inventory.json"))?, inventory);
    assert!(launch(&previous, OLD)?);

    assert!(peer
        .lock()
        .unwrap()
        .blobs
        .insert(key, NEW.as_bytes().to_vec())
        .is_none());
    assert!(run(&next).await?);
    assert_eq!(launches.get(), if no_run { 0 } else { 2 });
    assert!(launch(&next, NEW)?);
    assert!(!launch(&next, OLD)?);
    assert!(
        peer.lock().unwrap().unexpected.is_empty(),
        "reader attempted a non-read RPC"
    );
    Ok(())
}

#[tokio::test]
async fn eviction_after_manifest_refuses_launch_and_export_then_recovers() -> Result<()> {
    check_recovery(false).await
}

#[tokio::test]
async fn eviction_after_manifest_refuses_no_run_handoff_then_recovers() -> Result<()> {
    check_recovery(true).await
}
