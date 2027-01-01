//! Answers the idle compaction comparison (`scripts/rust-compare/compare-idle-compaction.ts`)
//! with the server's own decision function.

use std::io::{self, Read, Write};

use ocean_server::idle_compaction;
use serde_json::Value;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let cases: Vec<Value> = serde_json::from_str(&input)?;
    let answers: Vec<Value> = cases
        .iter()
        .map(|case| {
            idle_compaction::decide(
                &case["settings"],
                &case["records"],
                case.get("scheduledTask").filter(|v| !v.is_null()),
                case["hasUnsettledCapture"].as_bool().unwrap_or(false),
                case["nowMs"].as_i64().unwrap_or(0),
            )
        })
        .collect();
    io::stdout().write_all(serde_json::to_string(&answers)?.as_bytes())?;
    Ok(())
}
