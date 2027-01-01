//! Answers the shell command comparison
//! (`scripts/rust-compare/compare-pull-commands.ts`) with the server's own
//! reading of what a command did.

use std::io::{self, Read, Write};

use ocean_server::{pr_checks, pr_review, pull_watch::commands};
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let cases: Vec<Value> = serde_json::from_str(&input)?;
    let answers: Vec<Value> = cases
        .iter()
        .map(|case| {
            let command = case["input"].as_str().unwrap_or_default();
            let output = case["output"].as_str().unwrap_or_default();
            let lines = usize::try_from(case["lines"].as_u64().unwrap_or(1)).unwrap_or(1);
            let (log, truncated) = pr_checks::tail(case["log"].as_str().unwrap_or_default(), lines);
            let comments = case["comments"].as_array().cloned().unwrap_or_default();
            let mut placed = vec![None; comments.len()];
            let mut shown = vec![false; comments.len()];
            let patch = case["patch"].as_str().unwrap_or_default();
            pr_review::place(patch, &comments, &mut placed, &mut shown);
            json!({
                "placed": placed,
                "shown": shown,
                "created": commands::created_by(command, output),
                "closes": commands::closes_or_merges(command),
                "job": pr_checks::job_id(case["check"].as_str().unwrap_or_default()),
                "tail": { "log": log, "truncated": truncated },
            })
        })
        .collect();
    io::stdout().write_all(Value::from(answers).to_string().as_bytes())?;
    Ok(())
}
