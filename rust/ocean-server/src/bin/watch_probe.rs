//! Answers the watch comparison (`scripts/rust-compare/compare-watch.ts`) with
//! the server's own wake rules.

use std::io::{self, Read, Write};

use ocean_server::pull_watch::wake::{self, Change, Report, Wake};
use serde_json::{Value, json};

fn shown(wake: &Wake) -> Value {
    json!({ "text": wake.text, "notification": wake.notification() })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let cases: Vec<Value> = serde_json::from_str(&input)?;
    let answers: Vec<Value> = cases
        .iter()
        .map(|case| {
            let detail = &case["detail"];
            let remarks = case["remarks"].as_array().map(Vec::as_slice);
            let now = case["now"].as_i64().unwrap_or(0);
            let report = wake::evaluate(&case["watch"], detail, remarks, now);
            let number = case["number"].as_u64().unwrap_or(0);
            let url = case["url"].as_str().unwrap_or_default();
            let base = case["baseBranch"].as_str().unwrap_or_default();
            let head = report.next["headSha"].as_str().map(String::from);
            let news = wake::message(number, url, base, head.as_deref(), &report);
            let ended = wake::end_message(number, url, &case["ended"]);
            let combined = wake::combine(&[news.clone(), ended.clone()]);
            json!({
                "kinds": report.changes.iter().map(Change::kind).collect::<Vec<_>>(),
                "next": report.next,
                "exhausted": report.exhausted,
                "news": shown(&news),
                "ended": shown(&ended),
                "combined": combined.as_ref().map(shown),
                "quoted": case["bodies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|remark| {
                        let only = Report {
                            changes: vec![Change::Remarks(vec![remark.clone()])],
                            next: Value::Null,
                            exhausted: false,
                        };
                        wake::message(number, url, base, None, &only).text
                    })
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    io::stdout().write_all(Value::from(answers).to_string().as_bytes())?;
    Ok(())
}
