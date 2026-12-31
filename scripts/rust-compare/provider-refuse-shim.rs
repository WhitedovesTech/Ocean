//! Stands in for every provider program in a comparison, so a server that looks
//! one up by name never reaches the one installed on this machine.

fn main() {
    eprintln!("A comparison stub: no provider program runs here.");
    std::process::exit(1);
}
