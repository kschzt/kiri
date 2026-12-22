//! Isolated trusted POSIX build-worker experiment. No persistent global daemon.
#[cfg(target_os = "linux")]
#[path = "build_worker/mod.rs"]
mod worker;
#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(worker::entry().unwrap_or_else(|_| {
        eprintln!("kiri: build worker refused operation");
        1
    }))
}
#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(2)
}
