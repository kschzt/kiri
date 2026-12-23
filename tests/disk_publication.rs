//! Kill a private-disk writer while it writes the action index, then read the store.
#![cfg(unix)]

#[allow(dead_code)]
#[path = "../src/disk.rs"]
mod disk;
#[allow(dead_code)]
#[path = "../src/local.rs"]
mod local;

use anyhow::Result;
use cargo_kiri::Blob;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::Path,
    process::Command,
    time::Duration,
};

const CHILD: &str = "KIRI_TEST_INTERRUPTED_DISK_WRITER";
// Larger than either object below, smaller than an index entry (two SHA-256 digests).
const LIMIT: usize = 112;

fn recipe(payload: &[u8]) -> Blob {
    Blob::bytes(&[b"recipe for ", payload].concat())
}

async fn publish(store: &Path, payload: &[u8]) -> Result<()> {
    let stage = tempfile::tempdir()?;
    let record = serde_json::to_vec(&Blob::bytes(payload))?;
    let mut files = BTreeMap::new();
    for (name, data) in [("payload", payload), ("record", &record)] {
        assert!(data.len() < LIMIT);
        let path = stage.path().canonicalize()?.join(name);
        fs::write(&path, data)?;
        files.insert(Blob::bytes(data), path);
    }
    disk::Remote::private(store.to_owned(), true)?
        .publish_files(&recipe(payload), &Blob::bytes(&record), files, stage.path())
        .await
}

async fn read(store: &Path, payload: &[u8]) -> Result<Option<Vec<u8>>> {
    let reader = disk::Remote::private(store.to_owned(), false)?;
    let Some(record) = reader.lookup(&recipe(payload)).await? else {
        return Ok(None);
    };
    let key = serde_json::from_slice(&reader.record(&record)?)?;
    Ok(Some(reader.record(&key)?))
}

fn limit(resource: i32, bytes: usize) {
    let value = libc::rlimit {
        rlim_cur: bytes as _,
        rlim_max: bytes as _,
    };
    assert_eq!(unsafe { libc::setrlimit(resource as _, &value) }, 0);
}

#[tokio::test]
async fn interrupted_index_write_is_not_a_published_result() -> Result<()> {
    if let Some(store) = std::env::var_os(CHILD) {
        limit(libc::RLIMIT_CORE as _, 0);
        limit(libc::RLIMIT_FSIZE as _, LIMIT);
        unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_DFL) };
        let result = publish(Path::new(&store), b"new").await;
        // macOS may return EFBIG to this thread, which then removes its temporary
        // file, before the signal ends the process. Do not exit first.
        std::thread::sleep(Duration::from_secs(10));
        panic!("writer survived: {result:?}");
    }
    let root = tempfile::tempdir()?;
    let store = root.path().canonicalize()?.join("store");
    fs::create_dir(&store)?;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700))?;
    publish(&store, b"old").await?;

    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "interrupted_index_write_is_not_a_published_result",
        ])
        .env(CHILD, &store)
        .output()?;
    assert_eq!(child.status.signal(), Some(libc::SIGXFSZ), "{child:?}");
    // Both objects landed, so the oversized write was the index.
    let payload = Blob::bytes(b"new");
    let record = Blob::bytes(&serde_json::to_vec(&payload)?);
    assert!(store.join(payload.hash).exists() && store.join(record.hash).exists());

    assert_eq!(read(&store, b"new").await?, None);
    assert_eq!(read(&store, b"old").await?.as_deref(), Some(&b"old"[..]));
    publish(&store, b"new").await?;
    assert_eq!(read(&store, b"new").await?.as_deref(), Some(&b"new"[..]));
    Ok(())
}
