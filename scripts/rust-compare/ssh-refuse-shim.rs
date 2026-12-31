//! Stands in for `ssh` in a comparison: every connection is refused the way a
//! host refuses a key it does not know. Nothing is sent anywhere.

fn main() {
    eprintln!("git@github.com: Permission denied (publickey).");
    std::process::exit(255);
}
