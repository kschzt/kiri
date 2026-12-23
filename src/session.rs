//! Shared process lifecycle for the standalone and Cargo subcommand entry points.
use serde_json::json;
use std::time::Instant;

mod help;
#[cfg(unix)]
mod native;

#[cfg(unix)]
pub(crate) fn allow_tool_entry() -> anyhow::Result<()> {
    anyhow::ensure!(
        !native::managed(std::path::Path::new("/etc/gl-hermetic"))?,
        "managed installation forbids native tool entry"
    );
    crate::checkout::allow_checkout()
}

async fn dispatch(start: Instant, args: &[String], runner: bool) -> anyhow::Result<bool> {
    let op = args[0].as_str();
    let cargo = !runner && matches!(op, "build" | "check" | "test");
    if (cargo || op == "local") && std::env::var_os("KIRI_STORE_URL").is_some_and(|v| !v.is_empty())
    {
        eprintln!("kiri: KIRI_STORE_URL is set, but this command does not use it. Nothing is restored from or saved to that store, unless a compiler wrapper you configured does so.");
    }
    if op == "local" {
        anyhow::ensure!(
            !cfg!(feature = "managed-runner"),
            "managed runner forbids local mode"
        );
        return crate::checkout::run(&args[1..]).await;
    }
    #[cfg(unix)]
    if cargo {
        return native::run(args).await;
    }
    #[cfg(target_os = "linux")]
    {
        anyhow::ensure!(
            runner || !matches!(op, "explain" | "compare"),
            "`explain` and `compare` need a runner configured for Kiri's shared cache. Use `build`, `check` or `test` here, or see https://github.com/kschzt/kiri/blob/main/docs/native-buildbarn.md to set one up."
        );
        crate::linux_run(start, args).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = start;
        anyhow::bail!("unknown command") // help::answer has already refused it
    }
}

pub fn run() -> std::process::ExitCode {
    #[cfg(unix)]
    if let Some(result) = crate::session_adapter::self_entry() {
        return match result {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(_) => {
                eprintln!("kiri: session tool request failed");
                std::process::ExitCode::FAILURE
            }
        };
    }
    let args: Result<Vec<_>, _> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect();
    let Ok(mut args) = args else {
        eprintln!("kiri: an argument is not valid UTF-8. Rename it, or run Cargo directly.");
        return std::process::ExitCode::FAILURE;
    };
    // Cargo runs `cargo kiri test` as `cargo-kiri kiri test`.
    if args.first().is_some_and(|s| s == "kiri") {
        args.remove(0);
    }
    if let Some(code) = help::answer(&args) {
        return code;
    }
    run_session(args)
}

#[tokio::main(worker_threads = 4)]
async fn run_session(args: Vec<String>) -> std::process::ExitCode {
    let start = Instant::now();
    #[cfg(unix)]
    let runner = native::managed(std::path::Path::new("/etc/gl-hermetic"));
    #[cfg(not(unix))]
    let runner = anyhow::Ok(false);
    // Scripts on configured runners read a JSON line. Elsewhere a person reads the error.
    let json = !matches!(runner, Ok(false));
    let run = async { dispatch(start, &args, runner?).await };
    #[cfg(unix)]
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
    #[cfg(unix)]
    let result = tokio::select! {
        biased;
        _ = term.recv() => Err(anyhow::anyhow!("cancelled")),
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("cancelled")),
        result = run => result,
    };
    #[cfg(not(unix))]
    let result = tokio::select! {
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("cancelled")),
        result = run => result,
    };
    match result {
        Ok(true) => std::process::ExitCode::SUCCESS,
        Ok(false) => std::process::ExitCode::from(101),
        Err(error) if !json => {
            // Cargo has already explained its own failure, so only pass on its status.
            if let Some(code) = error
                .downcast_ref::<std::process::ExitStatus>()
                .and_then(|s| s.code())
            {
                return std::process::ExitCode::from(u8::try_from(code).unwrap_or(1));
            }
            eprintln!("kiri: {error:#}");
            std::process::ExitCode::FAILURE
        }
        Err(error)
            if error
                .downcast_ref::<std::process::ExitStatus>()
                .and_then(|s| s.code())
                == Some(101) =>
        {
            eprintln!(
                "KIRI {}",
                json!({"outcome":"failed", "reason":"Cargo failed; no publication", "total_ms":start.elapsed().as_millis()})
            );
            std::process::ExitCode::from(101)
        }
        Err(error) => {
            // Never print server diagnostics, request metadata or private key paths.
            let reason = if let Some(text) = error.downcast_ref::<&'static str>() {
                text.to_string()
            } else {
                "operation refused or failed".to_string()
            };
            #[cfg(target_os = "linux")]
            let reason = error
                .downcast_ref::<tonic::Status>()
                .map_or(reason, |s| format!("storage {:?}", s.code()));
            eprintln!(
                "KIRI {}",
                json!({"outcome":"failed", "reason":reason,
                                        "total_ms":start.elapsed().as_millis()})
            );
            std::process::ExitCode::FAILURE
        }
    }
}
