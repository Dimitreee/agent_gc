//! `agc`: the short name of `agent-gc`. Runs the `agent-gc` next to it with the
//! same arguments, replacing this process, so signals and the exit status are
//! the real command's. Homebrew, npm and install.sh make `agc` a link instead;
//! this binary is for `cargo install agent-gc`, which can only install binaries.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let beside = std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("agent-gc"))
        .filter(|p| p.is_file());
    let target = beside.unwrap_or_else(|| PathBuf::from("agent-gc"));
    let err = Command::new(&target)
        .args(std::env::args_os().skip(1))
        .exec();
    eprintln!("agc: cannot run {}: {err}", target.display());
    std::process::exit(127);
}
