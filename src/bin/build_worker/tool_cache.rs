//! What identifies an unchanged file without reading it.
use std::{fs, os::unix::fs::MetadataExt};
pub(super) type Stamp = (u64, u64, u64, u32, i64, i64, i64, i64);
pub(super) fn stamp(m: &fs::Metadata) -> Stamp {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.mode(),
        m.ctime(),
        m.ctime_nsec(),
        m.mtime(),
        m.mtime_nsec(),
    )
}
