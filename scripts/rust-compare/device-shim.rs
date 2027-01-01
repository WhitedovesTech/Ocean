//! Stands in for adb, the emulator, ffmpeg and ssh in a comparison: the program's
//! own name and arguments go to `fake-device-tools.mjs`, run by the Node named
//! in `FAKE_DEVICES_NODE`. Nothing real is started.

use std::process::{Command, exit};

fn main() {
    let name = std::env::current_exe()
        .ok()
        .and_then(|path| path.file_stem().map(|stem| stem.to_os_string()))
        .unwrap_or_default();
    let (Some(node), Some(script)) = (
        std::env::var_os("FAKE_DEVICES_NODE"),
        std::env::var_os("FAKE_DEVICES_TOOLS"),
    ) else {
        exit(127);
    };
    let status = Command::new(node)
        .arg(script)
        .arg(name)
        .args(std::env::args_os().skip(1))
        .status();
    exit(status.ok().and_then(|status| status.code()).unwrap_or(127));
}
