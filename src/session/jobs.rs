//! How many commands Cargo starts at once. One that waits for a worker counts as one that runs, so
//! with Cargo's own number the workers would have as little to do at once as this machine.
use super::{
    attach::own_wrapper,
    turns::{processors, TURN},
};
use crate::{cargo_config::Config, worker::remote};
use std::{env, ffi::OsString};

/// No service tells how many workers it has. Those too many only wait.
const LEAST: usize = 48;
/// Those whose work comes to Kiri. The others keep Cargo's number.
const COMMANDS: [&str; 10] = [
    "build", "b", "check", "c", "clippy", "test", "t", "run", "r", "bench",
];

/// `args` with a number of jobs, if there are workers and the user named none. And whether Cargo
/// then starts more commands than there are processors, by that number or the user's.
pub(super) fn more(args: &[OsString]) -> (Option<Vec<OsString>>, bool) {
    // Below a command with a turn there are no more processors than that has.
    if !remote::wanted() || env::var_os(TURN).is_some() || own_wrapper(args).is_some() {
        return (None, false);
    }
    let setting = || {
        Some(
            Config::of(args)?
                .build("jobs")?
                .0
                .to_string_lossy()
                .into_owned(),
        )
    };
    if let Some(jobs) = named(args).or_else(setting) {
        return (None, jobs.parse().is_ok_and(|n: usize| n > processors()));
    }
    let Some(command) = command(args) else {
        return (None, false);
    };
    let jobs = LEAST.max(2 * processors());
    let mut all = args.to_vec();
    // Not a variable: scripts and tests would have it too.
    let ours = ["--config".into(), format!("build.jobs={jobs}").into()];
    all.splice(command + 1..command + 1, ours);
    (Some(all), true)
}
/// Where Cargo's command is, if it is one of those.
fn command(args: &[OsString]) -> Option<usize> {
    let mut at = 0;
    loop {
        let arg = args.get(at)?.to_str()?;
        at += match arg {
            "--config" | "--color" | "-C" | "-Z" => 2,
            _ if arg.starts_with(['+', '-']) => 1,
            _ => return COMMANDS.contains(&arg).then_some(at),
        };
    }
}
/// The number that an argument has.
fn named(args: &[OsString]) -> Option<String> {
    let mut args = args.iter().take_while(|a| *a != "--");
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy();
        // Also `-vj4`.
        let short = arg.strip_prefix('-');
        let short = short.and_then(|a| a.trim_start_matches(['q', 'r', 'v']).strip_prefix('j'));
        if let Some(n) = arg.strip_prefix("--jobs").or(short) {
            let mut next = || Some(args.next()?.to_string_lossy().into_owned());
            return match n.trim_start_matches('=') {
                "" => next().or(Some(String::new())),
                n => Some(n.into()),
            };
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_command_and_a_number_of_the_users() {
        let at = |line: &str| command(&line.split(' ').map(Into::into).collect::<Vec<_>>());
        assert_eq!(at("build -p a"), Some(0));
        assert_eq!(at("+nightly --config a=1 --color=never -q test"), Some(5));
        for other in [
            "doc",
            "nextest run",
            "-C build doc",
            "--version",
            "xtask test",
        ] {
            assert_eq!(at(other), None, "{other}");
        }
        let n = |line: &str| named(&line.split(' ').map(Into::into).collect::<Vec<_>>());
        for yes in ["-j 4", "-j4", "-j=4", "-vj4", "--jobs 4", "--jobs=4 -v"] {
            assert_eq!(n(&format!("build {yes}")).as_deref(), Some("4"), "{yes}");
        }
        for no in ["-v", "--json", "-Fjson", "j", "--release", "-pj", "-- -j4"] {
            assert_eq!(n(&format!("build {no}")), None, "{no}");
        }
    }
}
