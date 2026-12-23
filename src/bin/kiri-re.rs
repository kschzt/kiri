//! Experimental: stock Cargo with every compile, link and build script on REAPI workers.
#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("remote execution requires Linux");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args = std::env::args_os().skip(1).map(|a| a.into_string());
    let code = match args.collect::<Result<Vec<_>, _>>() {
        Ok(args) => match cargo_kiri::execution::cargo::main(args).await {
            Ok(code) => code,
            Err(error) => {
                eprintln!("error: kiri-re: {error:#}");
                1
            }
        },
        Err(_) => {
            eprintln!("error: kiri-re: arguments must be UTF-8");
            1
        }
    };
    std::process::exit(code);
}
