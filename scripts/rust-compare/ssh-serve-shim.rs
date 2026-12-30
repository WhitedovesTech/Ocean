//! Stands in for `ssh` in a comparison: `git@host:path` is the bare repository
//! `path` under `SSH_SHIM_ROOT`, so a remote keeps a host's address while
//! nothing leaves the machine.

use std::{env, path::PathBuf, process::Command};

fn main() {
    let asked = env::args().next_back().unwrap_or_default();
    let Some((program, path)) = asked.split_once(' ') else {
        std::process::exit(255);
    };
    let root = PathBuf::from(env::var_os("SSH_SHIM_ROOT").expect("SSH_SHIM_ROOT"));
    let path = root.join(path.trim_matches('\'').trim_start_matches('/'));
    let status = Command::new(env::var_os("GIT_SHIM_REAL").expect("GIT_SHIM_REAL"))
        .arg(program.trim_start_matches("git-"))
        .arg(path)
        .status()
        .expect("git");
    std::process::exit(status.code().unwrap_or(255));
}
