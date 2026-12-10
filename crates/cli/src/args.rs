//! Help text and argument checks. Every command is checked before it runs:
//! `--help` anywhere shows help and does nothing else, and an option a
//! command does not know is an error, never ignored (`clean --dryrun` must
//! not clean).

pub const HELP: &str = "\
agc (agent-gc) — find where your coding agents waste tokens, switch off
unused sources, and clean up what agents leave behind.

Usage:
  agc [audit options]           multi-agent token-waste audit (default)
  agc <command> [options]
  agc <command> --help          help for one command

See:
  audit [options]               where tokens leaked across Claude, agy, Hermes
  tui                           interactive screen (in a terminal)
  scan [--json] [--probe]       start cost, heaviest sources, what to clean
  top [--json]                  live view of running Claude Code sessions
  heap [<session>] [--raw]      what is in a session's context, entry by entry
  heap --all                    every live session in one table
  budget repo [<path>]          this repository's start cost vs .agent-gc.toml

Clean:
  run [options] -- <command>    run an agent and leave the place clean after it
  clean --dry-run               what automatic cleaning would remove
  clean --yes                   clean now and confirm automatic mode
  clean                         clean now (once automatic mode is confirmed)
  restore [<id>]                list what can be put back, or put one back
  log [filters] [-f]            what Agent GC did, when and why

Switch context sources:
  toggle <install> <src> on|off switch one source on or off
  toggle <install> unused off   every source unused for 30 days
  budget <install> <n>|off      start-up budget of n tokens for one install

Background:
  auto on|off|status            automatic mode as a login service
  auto switch-off on            also switch off sources unused for 30 days
  notify on|off                 one line at session start after a switch-off
  limits on|off|status          record plan limits through the status line
  sched on [--yes]|off|status   warn and stop runaway agents
  sched release <id>            let a stopped agent continue
  hooks on [--yes]|off|status   clean before and after every Claude Code session

Options:
  -h, --help                    show help
  -V, --version                 show the version

Installation ids look like claude:~/.claude; `agc scan --json` lists
them and the id of every source.

Docs: https://dimitreee.github.io/agent_gc/cli/";

/// Help for each command, in the order of the overview.
const COMMANDS: &[(&str, &str)] = &[
    (
        "audit",
        "\
Usage: agc [audit] [--days N | --all] [--agent list] [--json] [--no-color]

Find where tokens were wasted across Claude Code, Antigravity (agy) and
Hermes: fat MCP responses, verbose shell output, repeated file reads, and
bloated sessions. Local-only and read-only; never spawns subprocesses.

Options:
  --days N      lookback window in days (default: 14; 0 for all)
  --all         include all available history
  --agent list  comma-separated filter: claude,agy,hermes
  --json        machine-readable report (version 1)
  --no-color    disable ANSI colors",
    ),
    (
        "tui",
        "\
Usage: agc tui

Open the interactive terminal screen.",
    ),
    (
        "scan",
        "\
Usage: agc scan [--json] [--probe]

Start cost per installation, the heaviest sources with notes, what could be
cleaned and what was switched off automatically (with restore ids). Uses
cached MCP probe results by default; pass --probe to start stdio servers.

Options:
  --json    machine-readable report
  --probe   start stdio MCP servers to size uncached tool schemas",
    ),
    (
        "clean",
        "\
Usage: agc clean [--dry-run | --yes]

Options:
  --dry-run   list what automatic cleaning would remove; change nothing
  --yes       clean now; the first time, this also confirms automatic mode

Without an option it cleans now once automatic mode has been confirmed, and
refuses until then.
Everything removed stays restorable for a while: agc restore",
    ),
    (
        "run",
        "\
agc run [options] -- <command> [arguments]

Run an agent and leave the place clean after it.

  --mode clean|strict|report   what to do with what the run left
                               (default: clean)
  --unknown fail|warn          when something could not be checked
                               (default: fail in CI)
  --timeout <duration>         end the command after this long: 90s, 15m, 2h
  --report <file>              write the report as JSON
  --quiet                      print nothing when the place is clean",
    ),
    (
        "restore",
        "\
Usage: agc restore          list what can be put back
       agc restore <id>     put one back",
    ),
    (
        "log",
        "\
Usage: agc log [filters] [--json] [-f] [-v]

Everything Agent GC did: files moved to the graveyard or deleted, processes
stopped and how they ended, sources switched off, things put back. Shows the
newest 50 by default.

Filters:
  --since <when>      30m, 2h, 3d, 1w or a date (2026-12-01); shows all of it
  --processes         stop, end, end session
  --files             quarantine, trash, delete, reclaim, worktree
  --sources           switch-off, enable, disable
  --action <a,b>      these actions (group names work too)
  --grep <text>       text in the path, label or command line
  -n, --limit <n>     the newest n (0: all); --all for everything

Output:
  -v, --verbose       full command lines and targets
  --json              one JSON object per line
  -f, --follow        keep printing new entries
  --daemon            the background service's own log instead

Examples:
  agc log --processes --since 1d -v
  agc log --grep playwright
  agc log -f",
    ),
    (
        "heap",
        "\
Usage: agc heap [<session>] [--raw | --show <id> | --grep <text> |
                                  --jumps] [--json]
       agc heap --all [--json]
       agc heap --config [<path>] [--json]

What is in one session's context right now, one line per entry.

Options:
  --all            every live session in one table, and the base entries
                   that two or more of them load
  --raw            every entry with its raw text
  --show <id>      one entry raw
  --grep <text>    entries whose raw text contains text
  --jumps          the 10 turns that added the most
  --config [path]  what a new session in a folder loads
  --json           the same as JSON

<session> is a name as in `agc top`, a session id prefix (4+ chars), a
pid, or a transcript path. Without one: the most recently active session in
the current directory.

Sizes marked ≈ are estimates; the others come from the session's own usage
records. Raw text is printed only here, nothing is stored or sent.",
    ),
    (
        "top",
        "\
Usage: agc top [--json]

Live view of running Claude Code sessions and subagents.

Options:
  --json    one snapshot: account limits and the session tree",
    ),
    (
        "auto",
        "\
Usage: agc auto on|off|status
       agc auto switch-off on

  on           run automatic mode as a login service (LaunchAgent / systemd)
  off          remove the service
  status       whether it is installed and running
  switch-off   also allow switching off sources unused for 30 days",
    ),
    (
        "toggle",
        "\
Usage: agc toggle <install> <source> on|off
       agc toggle <install> unused off

Switch one context source on or off, or every source unused for 30 days.
Takes effect in new sessions. Example:
  agc toggle claude:~/.claude mcp:global:meshy off",
    ),
    (
        "budget",
        "\
Usage: agc budget <install> <tokens>|off
       agc budget repo [<path>]

  <install> <tokens>   switch off only the heaviest unused sources until the
                       start cost fits
  <install> off        remove the budget
  repo [<path>]        a repository's start cost against its .agent-gc.toml",
    ),
    (
        "notify",
        "\
Usage: agc notify on|off

One line at the next session start after an automatic switch-off.",
    ),
    (
        "limits",
        "\
Usage: agc limits on|off|status

  on       record the plan's 5-hour and 7-day limits for `top` (wraps your
           status line; shared with sched)
  off      put back exactly the status line that was there
  status   per installation: installed, who uses it, age of the numbers",
    ),
    (
        "hooks",
        "\
Usage: agc hooks on [--yes]|off|status

  on       add SessionStart and SessionEnd hooks to Claude Code (asks first):
           each session is recorded and, when Claude Code exits, the processes
           it left are ended, its temp files deleted and new empty worktrees
           it worked in quarantined
  off      remove the hooks; sessions already watched still finish
  status   hooks per installation, live watches, the last session results

Options:
  --yes    with on: do not ask",
    ),
    (
        "sched",
        "\
Usage: agc sched on [--yes]|off|status
       agc sched release <id>

  on        warn and stop runaway Claude Code agents (asks first)
  off       remove the hooks
  status    hooks per installation, the window, stopped agents
  release   let a stopped agent continue

Options:
  --yes     with on: do not ask",
    ),
];

/// Help for one command; `None` for an unknown one.
pub fn command_help(cmd: &str) -> Option<&'static str> {
    COMMANDS.iter().find(|(c, _)| *c == cmd).map(|(_, h)| *h)
}

/// What `run` should do with the arguments.
#[derive(Debug, PartialEq)]
pub enum Check {
    /// Print this and exit successfully.
    Help(&'static str),
    Run,
}

/// Options each command accepts.
fn options(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "audit" => &["--days", "--all", "--agent", "--json", "--no-color"],
        "scan" => &["--json", "--probe"],
        "top" => &["--json"],
        "clean" => &["--dry-run", "--yes"],
        "log" => &[
            "--since",
            "--action",
            "--processes",
            "--files",
            "--sources",
            "--grep",
            "-n",
            "--limit",
            "--all",
            "--json",
            "-f",
            "--follow",
            "-v",
            "--verbose",
            "--daemon",
        ],
        "sched" | "hooks" => &["--yes"],
        "heap" => &[
            "--raw", "--show", "--grep", "--jumps", "--config", "--all", "--json",
        ],
        _ => &[],
    }
}

/// Commands that take no words after them (options only).
const NO_OPERANDS: &[&str] = &["scan", "clean", "top", "tui", "daemon"];

/// Checks `args` before anything runs.
pub fn check(args: &[String]) -> Result<Check, String> {
    let cmd = args.first().map(String::as_str);
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Check::Help(cmd.and_then(command_help).unwrap_or(HELP)));
    }
    let Some(cmd) = cmd else {
        return Ok(Check::Run);
    };
    if cmd == "help" {
        return Ok(Check::Help(
            args.get(1).and_then(|c| command_help(c)).unwrap_or(HELP),
        ));
    }
    if cmd.starts_with('-') {
        let allowed = options("audit");
        for a in args {
            if a.starts_with('-') && a.len() > 1 && !allowed.contains(&a.as_str()) {
                return Err(format!("unknown option {a}\nRun `agc --help` for usage."));
            }
        }
        return Ok(Check::Run);
    }
    if command_help(cmd).is_none() && cmd != "daemon" {
        return Err(format!(
            "unknown command {cmd:?}\nRun `agc --help` for usage."
        ));
    }
    let allowed = options(cmd);
    for a in &args[1..] {
        if a.starts_with('-') && a.len() > 1 && !allowed.contains(&a.as_str()) {
            return Err(format!(
                "unknown option {a} for `agc {cmd}`\nRun `agc {cmd} --help` for usage."
            ));
        }
    }
    if NO_OPERANDS.contains(&cmd) {
        if let Some(extra) = args[1..].iter().find(|a| !a.starts_with('-')) {
            return Err(format!(
                "unexpected argument {extra:?} for `agc {cmd}`\nRun `agc {cmd} --help` for usage."
            ));
        }
    }
    Ok(Check::Run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(args: &[&str]) -> Result<Check, String> {
        check(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn help_anywhere_never_runs_the_command() {
        assert_eq!(c(&["--help"]), Ok(Check::Help(HELP)));
        assert_eq!(c(&["help"]), Ok(Check::Help(HELP)));
        for args in [
            &["clean", "--help"][..],
            &["clean", "--yes", "-h"],
            &["help", "clean"],
            &["auto", "on", "--help"],
            &["limits", "on", "-h"],
        ] {
            assert!(matches!(c(args), Ok(Check::Help(_))), "{args:?}");
        }
        assert_eq!(
            c(&["clean", "-h"]),
            Ok(Check::Help(command_help("clean").unwrap()))
        );
    }

    #[test]
    fn heap_options() {
        for args in [
            &["heap", "--raw"][..],
            &["heap", "x", "--show", "3"],
            &["heap", "--config", "/tmp/x"],
            &["heap", "--json"],
            &["heap", "--all", "--json"],
        ] {
            assert_eq!(c(args), Ok(Check::Run), "{args:?}");
        }
        assert!(c(&["heap", "--rwa"]).is_err());
    }

    #[test]
    fn unknown_options_and_operands_are_errors() {
        for args in [
            &["clean", "--dryrun"][..],
            &["clean", "-n"],
            &["clean", "now"],
            &["scan", "--jsn"],
            &["auto", "on", "--force"],
            &["limits", "on", "--yes"],
            &["frobnicate"],
            &["--bogus"],
        ] {
            assert!(c(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn known_forms_run() {
        for args in [
            &[][..],
            &["scan"],
            &["scan", "--json"],
            &["clean", "--dry-run"],
            &["clean", "--yes"],
            &["top", "--json"],
            &["sched", "on", "--yes"],
            &["hooks", "on", "--yes"],
            &["toggle", "claude:~/.claude", "mcp:global:x", "off"],
            &["budget", "repo", "/tmp/x"],
            &["restore", "18ed2e9b0b0c8390-a2aa-5"],
            &["daemon"],
        ] {
            assert_eq!(c(args), Ok(Check::Run), "{args:?}");
        }
    }

    #[test]
    fn help_fits_80_columns() {
        assert!(command_help("run").is_some());
        let all = std::iter::once(HELP).chain(COMMANDS.iter().map(|(_, h)| *h));
        for text in all {
            for line in text.lines() {
                assert!(line.chars().count() <= 80, "{line}");
            }
        }
    }

    #[test]
    fn bare_agc_accepts_audit_options() {
        assert_eq!(c(&["--days", "30"]), Ok(Check::Run));
        assert_eq!(c(&["--json"]), Ok(Check::Run));
        assert_eq!(c(&["--agent", "claude,agy"]), Ok(Check::Run));
        assert!(c(&["--bogus"]).is_err());
    }

    #[test]
    fn tui_and_scan_probe_accepted() {
        assert_eq!(c(&["tui"]), Ok(Check::Run));
        assert_eq!(c(&["scan", "--probe"]), Ok(Check::Run));
    }
}
