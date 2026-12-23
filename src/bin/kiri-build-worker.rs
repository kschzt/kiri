//! Isolated trusted POSIX build-worker experiment. No persistent global daemon.
#[cfg(target_os = "linux")]
#[path = "build_worker/host.rs"]
mod host;
#[cfg(target_os = "linux")]
#[path = "build_worker/native_tool.rs"]
mod native_tool;
#[cfg(target_os = "linux")]
#[path = "build_worker/mod.rs"]
mod worker;
#[cfg(target_os = "linux")]
fn main() {
    if let Some(args) = native_tool::requested() {
        std::process::exit(native_tool::run(&args).unwrap_or_else(|e| {
            eprintln!("kiri: native tool: {e}");
            1
        }))
    }
    std::process::exit(worker::entry().unwrap_or_else(|_| {
        eprintln!("kiri: build worker refused operation");
        1
    }))
}
#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(2)
}
