//! This executable as the Antigravity runtime's `BROWSER`: it reports the
//! sign-in link to its parent on stderr and opens nothing.

use ocean_providers::antigravity::profile::{BROWSER_HELPER_ARGUMENT, BROWSER_MARKER};
use std::io::Write as _;

/// Ends the process when it was started as the helper.
pub fn answer_browser_helper() {
    let mut arguments = std::env::args().skip(1);
    if arguments.next().as_deref() != Some(BROWSER_HELPER_ARGUMENT) {
        return;
    }
    let url = arguments.next().unwrap_or_default();
    // A closed pipe still exits well, or the runtime would try another browser.
    let _ = writeln!(
        std::io::stderr(),
        "{BROWSER_MARKER}{}",
        serde_json::Value::String(url)
    );
    std::process::exit(0);
}
