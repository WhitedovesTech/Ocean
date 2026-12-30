// Stands in for git.exe during a comparison: writes down how it was started and
// runs the real Git (GIT_SHIM_REAL) the same way.
use std::{env, ffi::OsStr, fs::OpenOptions, io::Write, process::Command};

fn quote(value: &OsStr) -> String {
    let mut out = String::from("\"");
    for c in value.to_string_lossy().chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn main() {
    // The child of a held clone: it only reports being left to run.
    if let Some(marker) = env::var_os("GIT_SHIM_OUTLIVED") {
        std::thread::sleep(std::time::Duration::from_secs(5));
        std::fs::write(marker, "outlived").unwrap();
        return;
    }
    let args: Vec<_> = env::args_os().skip(1).collect();
    let settings: Vec<String> = env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy().to_uppercase();
            let read_by_git = ["GIT_", "LANG", "LC_", "SSH_ASKPASS"];
            !name.starts_with("GIT_SHIM_") && read_by_git.iter().any(|p| name.starts_with(p))
        })
        .map(|(name, value)| format!("{}:{}", quote(&name), quote(&value)))
        .collect();
    let line = format!(
        "{{\"cwd\":{},\"args\":[{}],\"env\":{{{}}}}}\n",
        quote(env::current_dir().unwrap().as_os_str()),
        args.iter().map(|arg| quote(arg)).collect::<Vec<_>>().join(","),
        settings.join(",")
    );
    let log = env::var_os("GIT_SHIM_LOG").unwrap();
    let mut file = OpenOptions::new().create(true).append(true).open(&log).unwrap();
    file.write_all(line.as_bytes()).unwrap();
    // Given the argument GIT_SHIM_HOLD names, waits for a child of its own, as Git
    // does for its helpers.
    if env::var_os("GIT_SHIM_HOLD").is_some_and(|held| args.contains(&held)) {
        let mut marker = log.clone();
        marker.push(".outlived");
        Command::new(env::current_exe().unwrap())
            .env("GIT_SHIM_OUTLIVED", marker)
            .status()
            .unwrap();
    }
    let status = Command::new(env::var_os("GIT_SHIM_REAL").unwrap()).args(args).status().unwrap();
    std::process::exit(status.code().unwrap_or(1));
}
