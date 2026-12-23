//! Cargo's compiler wrapper. See docs/architecture.md.
#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(cargo_kiri::worker::entry().unwrap_or_else(|e| {
        eprintln!("kiri: {e}");
        1
    }))
}
#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(2)
}
