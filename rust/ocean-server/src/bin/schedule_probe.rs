//! Answers the schedule comparison (`scripts/rust-compare/compare-schedule.ts`)
//! with the server's own due-time functions, in the zone of its environment.

use std::io::{self, Read, Write};

use jiff::tz::TimeZone;
use ocean_server::schedule;
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let cases: Vec<Value> = serde_json::from_str(&input)?;
    let zone = TimeZone::system();
    let answers: Vec<Value> = cases
        .iter()
        .map(|case| {
            let (given, other) = (&case["schedule"], &case["other"]);
            let from = case["from"].as_i64().unwrap_or(0);
            let due = case["due"].as_i64();
            let now = case["now"].as_i64().unwrap_or(0);
            json!([
                schedule::next_run(given, from, due, &zone),
                schedule::same(given, other, &zone),
                schedule::missed(given, due.unwrap_or(from), now),
                schedule::current_slot(given, now, &zone),
            ])
        })
        .collect();
    let answer = json!({"zone": schedule::zone_name(&zone), "cases": answers});
    io::stdout().write_all(answer.to_string().as_bytes())?;
    Ok(())
}
