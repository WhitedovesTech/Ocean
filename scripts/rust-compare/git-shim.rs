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
    // When it was started, to tell what a step ran from what followed it.
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let line = format!(
        "{{\"at\":{at},\"cwd\":{},\"args\":[{}],\"env\":{{{}}}}}\n",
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
    // While the file GIT_SHIM_FAIL names holds a commit, restoring from it fails,
    // as a restore over a file another program holds open does.
    if let Some(failing) = env::var_os("GIT_SHIM_FAIL").and_then(|path| std::fs::read_to_string(path).ok()) {
        if args.iter().any(|arg| arg == "restore") && args.iter().any(|arg| arg.to_str() == Some(&failing)) {
            eprintln!("fatal: unable to write a file");
            std::process::exit(128);
        }
    }
    let status = Command::new(env::var_os("GIT_SHIM_REAL").unwrap()).args(args).status().unwrap();
    std::process::exit(status.code().unwrap_or(1));
}
