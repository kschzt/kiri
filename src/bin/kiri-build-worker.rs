//! The same program as `kiri`, under the name that existing runners use.
fn main() -> std::process::ExitCode {
    cargo_kiri::session::run()
}
