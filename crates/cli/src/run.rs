//! `agent-gc run [options] -- <command> [arguments]`: run an agent's command,
//! remove what it left according to the mode, report on standard error and
//! exit with a status a job can act on. Nothing is ever printed on standard
//! output, so the agent's own output passes through untouched.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_gc_core::engine::Engine;
use agent_gc_core::run::{
    boundary, config, default_on_unknown, files, report, Host, Mode, OnUnknown, Options, Verdict,
};

use crate::args;

/// The status of the wrapper's own errors, as `env` and `timeout` use it.
const OWN_ERROR: u8 = 125;

/// What the command line asked for.
#[derive(Debug, Default, PartialEq)]
struct Parsed {
    mode: Option<Mode>,
    unknown: Option<OnUnknown>,
    timeout: Option<Duration>,
    report: Option<PathBuf>,
    quiet: bool,
    command: Vec<String>,
}

#[derive(Debug, PartialEq)]
enum Parse {
    Help,
    Run(Parsed),
}

/// `90s`, `15m`, `2h`: digits followed by a unit.
fn duration(text: &str) -> Option<Duration> {
    let unit = match text.chars().last()? {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        _ => return None,
    };
    let digits = &text[..text.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds = digits.parse::<u64>().ok()?.checked_mul(unit)?;
    Some(Duration::from_secs(seconds))
}

/// Reads the options before `--`; everything after it is the command,
/// untouched.
fn parse(args: &[String]) -> Result<Parse, String> {
    let separator = args.iter().position(|a| a == "--");
    let options = &args[..separator.unwrap_or(args.len())];
    if options.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Parse::Help);
    }
    let Some(separator) = separator else {
        return Err("no `--` before the command".to_string());
    };
    let mut parsed = Parsed::default();
    let mut words = options.iter();
    while let Some(word) = words.next() {
        let mut value = || {
            words
                .next()
                .map(String::as_str)
                .ok_or_else(|| format!("{word} needs a value"))
        };
        match word.as_str() {
            "--mode" => {
                parsed.mode = Some(match value()? {
                    "clean" => Mode::Clean,
                    "strict" => Mode::Strict,
                    "report" => Mode::Report,
                    other => return Err(format!("unknown mode {other:?}")),
                })
            }
            "--unknown" => {
                parsed.unknown = Some(match value()? {
                    "fail" => OnUnknown::Fail,
                    "warn" => OnUnknown::Warn,
                    other => return Err(format!("unknown value {other:?} for --unknown")),
                })
            }
            "--timeout" => {
                let text = value()?;
                parsed.timeout = Some(
                    duration(text)
                        .ok_or_else(|| format!("bad duration {text:?}: use 90s, 15m or 2h"))?,
                );
            }
            "--report" => parsed.report = Some(PathBuf::from(value()?)),
            "--quiet" => parsed.quiet = true,
            other if other.starts_with('-') => return Err(format!("unknown option {other}")),
            other => return Err(format!("unexpected argument {other:?} before `--`")),
        }
    }
    parsed.command = args[separator + 1..].to_vec();
    if parsed.command.is_empty() {
        return Err("no command after `--`".to_string());
    }
    Ok(Parse::Run(parsed))
}

fn usage() -> &'static str {
    args::command_help("run").unwrap_or(args::HELP)
}

/// Writes to standard output. A closed or broken stream is ignored: a
/// panic here would replace the agent's status with 101.
fn to_stdout(text: &str) {
    let _ = std::io::stdout().lock().write_all(text.as_bytes());
}

/// Writes to standard error; a closed or broken stream is ignored.
fn to_stderr(text: &str) {
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

/// One line on standard error and the wrapper's own status.
fn own_error(message: &str) -> u8 {
    to_stderr(&format!("agent-gc: {message}\n"));
    OWN_ERROR
}

fn non_empty_variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// The arguments after the word `run`; returns the exit status.
pub fn main(args: &[String]) -> u8 {
    let parsed = match parse(args) {
        Ok(Parse::Help) => {
            to_stdout(&format!("{}\n", usage()));
            return 0;
        }
        Ok(Parse::Run(parsed)) => parsed,
        Err(message) => return own_error(&format!("{message}\n\n{}", usage())),
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => return own_error(&format!("cannot read the current directory: {e}")),
    };
    // The command line wins over the repository's file, which wins over the
    // defaults. A bad file stops the run before the command starts.
    let file = match agent_gc_core::budget::repo_root(&cwd) {
        Some(repo) => match config::read(&repo) {
            Ok(file) => file,
            Err(message) => return own_error(&message),
        },
        None => config::RunConfig::default(),
    };
    let options = Options {
        mode: parsed.mode.or(file.mode).unwrap_or(Mode::Clean),
        on_unknown: parsed
            .unknown
            .or(file.unknown)
            .unwrap_or_else(|| default_on_unknown(non_empty_variable("CI").as_deref())),
        timeout: parsed.timeout,
        quiet: parsed.quiet,
    };
    let engine = match Engine::system() {
        Ok(engine) => engine,
        Err(e) => return own_error(&format!("{e:#}")),
    };
    let graveyard = engine.graveyard();
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let base = files::base_dir(non_empty_variable("AGENT_GC_RUN_DIR").as_deref(), euid);
    let outer_marker = non_empty_variable(boundary::MARKER_VARIABLE);
    let watches = agent_gc_core::watch::state::watches_dir(engine.store.root());
    let host = Host {
        table: &boundary::SystemRunTable,
        graveyard: &graveyard,
        cwd: &cwd,
        home: &engine.home,
        base: &base,
        outer_marker: outer_marker.as_deref(),
        boundary: boundary::platform_boundary(),
        watches: Some(&watches),
    };
    let finished = match agent_gc_core::run::run(&host, &options, &parsed.command) {
        Ok(finished) => finished,
        Err(e) => return own_error(&format!("{e:#}")),
    };
    let result = &finished.report;
    if !(options.quiet && result.verdict == Verdict::Clean) {
        to_stderr(&report::text(result, finished.kept_run_dir.as_deref()));
    }
    let status = u8::try_from(result.status).unwrap_or(1);
    if let Some(path) = &parsed.report {
        if let Err(message) = write_report(path, result) {
            to_stderr(&format!("agent-gc: {message}\n"));
            // Never hide the agent's own non-zero status.
            if status == 0 {
                return OWN_ERROR;
            }
        }
    }
    status
}

fn write_report(path: &Path, result: &agent_gc_core::run::Report) -> Result<(), String> {
    let json = serde_json::to_string_pretty(result)
        .map_err(|e| format!("cannot write the report: {e}"))?;
    std::fs::write(path, format!("{json}\n"))
        .map_err(|e| format!("cannot write the report to {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Parse, String> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn durations() {
        assert_eq!(duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(duration("15m"), Some(Duration::from_secs(900)));
        assert_eq!(duration("2h"), Some(Duration::from_secs(7200)));
        for bad in [
            "",
            "s",
            "5",
            "1d",
            "1.5h",
            "-1s",
            "+1s",
            " 1s",
            "1 s",
            "99999999999999999999h",
        ] {
            assert_eq!(duration(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn options_stop_at_the_separator() {
        let Ok(Parse::Run(parsed)) = p(&[
            "--mode",
            "report",
            "--unknown",
            "fail",
            "--timeout",
            "2h",
            "--report",
            "r.json",
            "--quiet",
            "--",
            "claude",
            "--help",
            "--",
            "-p",
        ]) else {
            panic!("did not parse");
        };
        assert_eq!(parsed.mode, Some(Mode::Report));
        assert_eq!(parsed.unknown, Some(OnUnknown::Fail));
        assert_eq!(parsed.timeout, Some(Duration::from_secs(7200)));
        assert_eq!(parsed.report, Some(PathBuf::from("r.json")));
        assert!(parsed.quiet);
        assert_eq!(parsed.command, ["claude", "--help", "--", "-p"]);
    }

    #[test]
    fn help_and_errors() {
        assert_eq!(p(&["--help"]), Ok(Parse::Help));
        assert_eq!(p(&["--quiet", "-h", "--", "x"]), Ok(Parse::Help));
        for bad in [
            &[][..],
            &["--"],
            &["true"],
            &["--mode"],
            &["--mode", "--", "x"],
            &["--report", "--", "x"],
            &["--quiet", "x", "--", "y"],
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
    }
}
