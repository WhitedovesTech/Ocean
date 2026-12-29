//! Stands in for a provider program that does not answer, so a test can kill the
//! server while the program still runs.

fn main() {
    std::thread::sleep(std::time::Duration::from_secs(300));
}
