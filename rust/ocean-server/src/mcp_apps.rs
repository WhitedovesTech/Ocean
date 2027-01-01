//! MCP Apps: a tool's `ui://` page kept with the call that made it, as
//! `mcpApps/McpAppSnapshot.ts` and `@ocean/shared/mcpApp`.

use std::path::Path;

use base64::Engine as _;
use serde_json::{Map, Value, json};

use crate::attachment_writes::thread_segment;

pub(crate) const MIME_TYPE: &str = "text/html;profile=mcp-app";
const RESOURCE_SCHEME: &str = "ui://";
pub(crate) const MAX_HTML_BYTES: usize = 5 * 1024 * 1024;
const MAX_DOMAINS: usize = 32;
const MAX_DOMAIN_LENGTH: usize = 256;

/// Only scheme-qualified origins with an optional subdomain wildcard, so a
/// server cannot widen the page's policy.
fn is_domain(domain: &str) -> bool {
    let lower = domain.to_ascii_lowercase();
    let Some(rest) = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .find_map(|scheme| lower.strip_prefix(scheme))
    else {
        return false;
    };
    let rest = rest.strip_prefix("*.").unwrap_or(rest);
    let (host, port) = match rest.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    port.is_none_or(|port| {
        (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit())
    }) && host.split('.').all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

const CSP_KEYS: [&str; 4] = [
    "connectDomains",
    "resourceDomains",
    "frameDomains",
    "baseUriDomains",
];

/// The domains a page declares, or `None` when it declares none that are valid.
pub(crate) fn read_csp(value: &Value) -> Option<Value> {
    let mut csp = Map::new();
    for key in CSP_KEYS {
        let domains: Vec<&str> = value[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|domain| domain.len() <= MAX_DOMAIN_LENGTH && is_domain(domain))
            .take(MAX_DOMAINS)
            .collect();
        if !domains.is_empty() {
            csp.insert(key.into(), json!(domains));
        }
    }
    (!csp.is_empty()).then_some(Value::Object(csp))
}

pub(crate) fn read_permissions(value: &Value) -> Option<Value> {
    let permissions: Map<String, Value> = ["camera", "microphone", "geolocation", "clipboardWrite"]
        .iter()
        .filter(|key| value[**key].is_object())
        .map(|key| ((*key).to_string(), json!({})))
        .collect();
    (!permissions.is_empty()).then_some(Value::Object(permissions))
}

/// Blocks every origin the page did not declare, its own included, which
/// would expose Ocean's API.
fn content_security_policy(csp: Option<&Value>) -> String {
    let listed = |key: &str| {
        csp.and_then(|csp| csp[key].as_array())
            .map(|domains| {
                domains
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|joined| !joined.is_empty())
    };
    let resources = listed("resourceDomains").unwrap_or_default();
    let or_none = |key: &str| listed(key).unwrap_or_else(|| "'none'".into());
    [
        "default-src 'none'".into(),
        format!("script-src 'unsafe-inline' {resources}"),
        format!("style-src 'unsafe-inline' {resources}"),
        format!("img-src data: blob: {resources}"),
        format!("font-src data: {resources}"),
        format!("media-src data: blob: {resources}"),
        format!("connect-src {}", or_none("connectDomains")),
        // A blob: frame holds HTML the app already has, in the same sandbox.
        format!(
            "frame-src blob: {}",
            listed("frameDomains").unwrap_or_default()
        ),
        "object-src 'none'".into(),
        format!("base-uri {}", or_none("baseUriDomains")),
        "form-action 'none'".into(),
    ]
    .map(|directive: String| directive.trim_end().to_string())
    .join("; ")
}

/// Where a document's doctype ends, so that what follows it keeps standards mode.
pub(crate) fn doctype_end(html: &str) -> Option<usize> {
    let start = html.len() - html.trim_start_matches('\u{feff}').trim_start().len();
    let rest = &html[start..];
    let head = rest.get(..9)?;
    if !head.eq_ignore_ascii_case("<!doctype") {
        return None;
    }
    rest.find('>').map(|end| start + end + 1)
}

fn inject_csp(html: &str, csp: Option<&Value>) -> String {
    let policy = content_security_policy(csp)
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;");
    let meta = format!("<meta http-equiv=\"Content-Security-Policy\" content=\"{policy}\">");
    match doctype_end(html) {
        Some(end) => format!("{}{meta}{}", &html[..end], &html[end..]),
        None => format!("<!doctype html>{meta}{html}"),
    }
}

/// `^\s*<!doctype…>\s*`: how much of a page's start is its doctype.
fn doctype_prefix(html: &str) -> Option<usize> {
    doctype_end(html).map(|end| html.len() - html[end..].trim_start().len())
}

/// What follows `literal`, compared without case.
fn after<'a>(text: &'a str, literal: &str) -> Option<&'a str> {
    text.get(..literal.len())
        .filter(|head| head.eq_ignore_ascii_case(literal))
        .map(|_| &text[literal.len()..])
}

/// The length of the policy tag the snapshot wrote, when `html` starts with one.
fn stored_policy(html: &str) -> usize {
    after(
        html,
        "<meta http-equiv=\"Content-Security-Policy\" content=\"",
    )
    .and_then(|value| {
        let rest = value[value.find('"')? + 1..].strip_prefix('>')?;
        Some(html.len() - rest.len())
    })
    .unwrap_or(0)
}

/// The length of any policy meta tag `html` starts with.
fn any_policy(html: &str) -> usize {
    after(html, "<meta")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .and_then(|rest| after(rest.trim_start(), "http-equiv=\"Content-Security-Policy\""))
        .and_then(|rest| Some(html.len() - rest.len() + rest.find('>')? + 1))
        .unwrap_or(0)
}

fn inserted(html: &str, at: usize, script: &str) -> String {
    format!("{}{script}{}", &html[..at], &html[at..])
}

/// A snapshot as it is served: Node's theme and cookie bootstraps and, unless
/// `proof` is kept from a plain fetch, the one that binds the host bridge to
/// this document. The captured policy stays ahead of every script.
pub(crate) fn served_page(html: &str, proof: Option<&str>, frame_navigation: bool) -> String {
    let theme = include_str!("mcp_app_theme.txt");
    let page = match doctype_prefix(html) {
        Some(end) => inserted(html, end + any_policy(&html[end..]), theme),
        None => format!("<!doctype html>{theme}{html}"),
    };
    let start = doctype_prefix(&page).unwrap_or(0);
    let at = start + stored_policy(&page[start..]);
    let page = inserted(&page, at, include_str!("mcp_app_cookie.txt"));
    if proof.is_some() && !frame_navigation {
        return page;
    }
    // Only a plain `<!doctype html>` counts here.
    let start = doctype_prefix(&page)
        .filter(|end| {
            after(
                page[..*end].trim_start_matches('\u{feff}').trim(),
                "<!doctype",
            )
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .and_then(|rest| after(rest.trim_start(), "html"))
            .is_some_and(|rest| rest.trim_start() == ">")
        })
        .unwrap_or(0);
    let at = start + stored_policy(&page[start..]);
    let encoded = proof.map_or_else(
        || "null".to_string(),
        |proof| {
            serde_json::to_string(proof)
                .unwrap_or_default()
                .replace('<', "\\u003c")
        },
    );
    let script = include_str!("mcp_app_document.txt").replace("__PROOF__", &encoded);
    if at == 0 {
        format!("<!doctype html>{script}{page}")
    } else {
        inserted(&page, at, &script)
    }
}

/// The page among a resource's contents and its `_meta.ui`. `Err` when it is
/// too large.
fn document<'a>(contents: &'a Value, uri: &str) -> Option<Result<(String, &'a Value), ()>> {
    for content in contents.as_array().into_iter().flatten() {
        if !content.is_object() || content.get("uri").is_some_and(|found| found != uri) {
            continue;
        }
        let mime: String = content["mimeType"]
            .as_str()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        if !mime.eq_ignore_ascii_case(MIME_TYPE) {
            continue;
        }
        // Bounded before decoding, to avoid oversized copies.
        let html = if let Some(text) = content["text"].as_str() {
            if text.len() > MAX_HTML_BYTES {
                return Some(Err(()));
            }
            text.to_string()
        } else if let Some(blob) = content["blob"].as_str() {
            if blob.len() > MAX_HTML_BYTES.div_ceil(3) * 4 {
                return Some(Err(()));
            }
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(blob) else {
                continue;
            };
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            continue;
        };
        if html.trim().is_empty() {
            continue;
        }
        return Some(Ok((html, &content["_meta"]["ui"])));
    }
    None
}

/// Stores a tool's page as an attachment and gives what the tool's row keeps of
/// it. `None` leaves a plain row.
pub(crate) fn snapshot(
    attachments_dir: &Path,
    thread_id: &str,
    server: &str,
    tool: &str,
    uri: &str,
    contents: &Value,
) -> Option<Value> {
    if !uri.starts_with(RESOURCE_SCHEME) {
        return None;
    }
    let (html, ui) = match document(contents, uri)? {
        Ok(found) if found.0.len() <= MAX_HTML_BYTES => found,
        _ => {
            eprintln!("an MCP app of {server} is too large: {uri}");
            return None;
        }
    };
    // The `-html` ending makes the asset route serve it as a sandboxed document.
    let attachment_id = format!(
        "{}-{}-html",
        thread_segment(thread_id)?,
        ocean_providers::live::random_uuid()
    );
    let csp = read_csp(&ui["csp"]);
    let file = attachments_dir.join(format!("{attachment_id}.html"));
    let written = std::fs::create_dir_all(attachments_dir)
        .and_then(|()| std::fs::write(&file, inject_csp(&html, csp.as_ref())));
    if written.is_err() {
        let _ = std::fs::remove_file(&file);
        return None;
    }
    let mut app = json!({
        "attachmentId": attachment_id,
        "server": server,
        "tool": tool,
        "resourceUri": uri,
    });
    if let Some(csp) = csp {
        app["csp"] = csp;
    }
    if let Some(permissions) = read_permissions(&ui["permissions"]) {
        app["permissions"] = permissions;
    }
    if let Some(border) = ui["prefersBorder"].as_bool() {
        app["prefersBorder"] = json!(border);
    }
    Some(app)
}
