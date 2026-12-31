//! Answers the webhook comparison (`scripts/rust-compare/compare-webhooks.ts`)
//! with the server's own template, filter, signature and redaction functions.

use std::io::{self, Read, Write};

use ocean_server::scheduled::template::{self, Request};
use serde_json::{Value, json};

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let cases: Vec<Value> = serde_json::from_str(&input)?;
    let answers: Vec<Value> = cases
        .iter()
        .map(|case| {
            let headers: Vec<(String, String)> = case["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|pair| (text(&pair[0]), text(&pair[1])))
                .collect();
            let request = Request {
                method: text(&case["method"]),
                path: text(&case["path"]),
                query: text(&case["query"]),
                headers,
                body_text: text(&case["bodyText"]),
            };
            let shown = template::render(&text(&case["template"]), &request, "0a1b", false);
            let raw = template::render(&text(&case["template"]), &request, "", true);
            let filters = case["filters"].as_array().cloned().unwrap_or_default();
            json!({
                "shown": [shown.prompt, shown.missing],
                "raw": [raw.prompt, raw.missing],
                "failed": template::failed_filter(&filters, &request)
                    .map(|(place, path)| json!([place, path])),
                "signed": template::signed(
                    &case["signature"],
                    &text(&case["secret"]),
                    &request.headers,
                    request.body_text.as_bytes(),
                ),
                "query": template::redact_query(&request.query),
            })
        })
        .collect();
    io::stdout().write_all(Value::from(answers).to_string().as_bytes())?;
    Ok(())
}
