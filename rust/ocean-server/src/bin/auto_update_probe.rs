//! Answers the automatic provider update comparison
//! (`scripts/rust-compare/compare-provider-auto-update.ts`).

use std::io::{self, Read, Write};

use ocean_server::provider_update::auto;
use serde_json::Value;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let cases: Vec<Value> = serde_json::from_str(&input)?;
    let answers: Vec<Value> = cases.iter().map(auto::evaluate_release).collect();
    io::stdout().write_all(serde_json::to_string(&answers)?.as_bytes())?;
    Ok(())
}
