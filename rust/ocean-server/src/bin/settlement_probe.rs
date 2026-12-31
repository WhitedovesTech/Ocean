//! Answers the settlement comparison (`scripts/rust-compare/compare-settlement.ts`)
//! with the server's own auto-settlement decision functions.

use std::io::{self, Read, Write};

use ocean_server::settlement;
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let cases: Vec<Value> = serde_json::from_str(&input)?;
    let answers: Vec<Value> = cases
        .iter()
        .map(|case| {
            let thread = &case["thread"];
            let pull_request = case.get("pullRequest").filter(|v| !v.is_null());
            let now_ms = case["nowMs"].as_i64().unwrap_or(0);
            let after_days = case["autoSettleAfterDays"].as_f64();
            let on_merge = case["autoSettleOnMerge"].as_bool().unwrap_or(false);
            let keep_prs = case["autoSettleKeepPullRequests"]
                .as_bool()
                .unwrap_or(false);
            json!([
                settlement::is_auto_settlement_candidate(thread, now_ms),
                settlement::resolve_auto_settlement_at(
                    thread,
                    pull_request,
                    now_ms,
                    after_days,
                    on_merge,
                    keep_prs,
                ),
            ])
        })
        .collect();
    io::stdout().write_all(json!(answers).to_string().as_bytes())?;
    Ok(())
}
