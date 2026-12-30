//! A review with line comments, behind the `pull_request_review` agent tool
//! (`handlers.ts` `reviewComments` with `pullRequestReviewPosition.ts`). The
//! write itself is the one `pullRequests.submitReview` makes.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::{pr_diff, pr_service, state::AppState};

const REVIEW_DIFF_PAGES: usize = 10;

fn forge_error(detail: &str) -> Value {
    json!({"_tag": "PullRequestForgeError", "detail": detail})
}

/// `new` numbers a line in the pull request's head, `old` in its base.
fn side(comment: &Value) -> usize {
    usize::from(comment["side"] != "old")
}

#[derive(Clone)]
struct Placed {
    position: Value,
    /// The file's path in the base, only when the patch renames it.
    old_path: Option<String>,
}

/// The lines asked about on each side of one file, and where each was found.
type Lines = [HashMap<u64, Option<Placed>>; 2];

/// The starting lines `@@ -old +new @@` names.
fn hunk(line: &str) -> Option<(u64, u64)> {
    let range = |text: &str| {
        let (start, count) = text
            .split_once(',')
            .map_or((text, None), |(a, b)| (a, Some(b)));
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        (digits(start) && count.is_none_or(digits))
            .then(|| start.parse::<u64>().ok())
            .flatten()
    };
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    Some((range(old)?, range(new)?))
}

/// The path a `--- ` or `+++ ` line names. Git quotes a name holding a tab,
/// quote or backslash, and ends one holding a space with a tab.
fn header_path(line: &str, prefix: &str) -> Option<String> {
    let rest = line.get(4..).unwrap_or_default();
    let token = rest.split('\t').next().unwrap_or_default();
    let path = if token.starts_with('"') {
        pr_diff::unquote(token)
    } else {
        token.to_string()
    };
    path.strip_prefix(prefix).map(String::from)
}

/// Walks a patch once and fills in every asked-for line it shows.
fn walk(patch: &str, files: &mut HashMap<String, Lines>) {
    let mut old_path: Option<String> = None;
    let mut renamed_from: Option<String> = None;
    let mut file: Option<String> = None;
    let mut in_hunks = false;
    let (mut old_line, mut new_line) = (0_u64, 0_u64);
    for segment in patch.split_inclusive('\n') {
        let text = match segment.strip_suffix('\n') {
            Some(line) => line.strip_suffix('\r').unwrap_or(line),
            None => segment,
        };
        if text.starts_with("diff --git ") {
            (old_path, renamed_from, file, in_hunks) = (None, None, None, false);
        } else if !in_hunks && text.starts_with("--- ") {
            old_path = header_path(text, "a/");
        } else if !in_hunks && text.starts_with("+++ ") {
            let path = header_path(text, "b/").or_else(|| old_path.clone());
            file = path.filter(|path| files.contains_key(path));
            renamed_from = old_path
                .clone()
                .filter(|old| file.as_ref().is_some_and(|path| path != old));
        } else if text.starts_with("@@") {
            // Every file's hunks count, so another file's `+++ ` source line
            // is never a header.
            let Some((old, new)) = hunk(text) else {
                continue;
            };
            (in_hunks, old_line, new_line) = (true, old, new);
        } else if in_hunks && let Some(lines) = file.as_ref().and_then(|path| files.get_mut(path)) {
            let mut fill = |side: usize, line: u64, position: Value| {
                if let Some(found @ None) = lines[side].get_mut(&line) {
                    *found = Some(Placed {
                        position,
                        old_path: renamed_from.clone(),
                    });
                }
            };
            if text.starts_with('+') {
                fill(1, new_line, json!({"kind": "added", "newLine": new_line}));
                new_line += 1;
            } else if text.starts_with('-') {
                fill(0, old_line, json!({"kind": "deleted", "oldLine": old_line}));
                old_line += 1;
            } else if text.starts_with(' ') {
                for (at, line, named) in [(1, new_line, "right"), (0, old_line, "left")] {
                    fill(
                        at,
                        line,
                        json!({"kind": "context", "oldLine": old_line,
                               "newLine": new_line, "side": named}),
                    );
                }
                old_line += 1;
                new_line += 1;
            }
        }
    }
}

/// Fills `placed`, one per comment, with the draft of each comment `patch`
/// shows, and `shown` with those whose last line it shows.
#[doc(hidden)]
pub fn place(patch: &str, comments: &[Value], placed: &mut [Option<Value>], shown: &mut [bool]) {
    let mut files: HashMap<String, Lines> = HashMap::new();
    let pending: Vec<usize> = (0..comments.len())
        .filter(|&at| placed[at].is_none())
        .collect();
    for &at in &pending {
        let comment = &comments[at];
        let path = comment["path"].as_str().unwrap_or_default();
        let lines = &mut files.entry(path.to_string()).or_default()[side(comment)];
        for key in ["line", "startLine"] {
            if let Some(line) = comment[key].as_u64() {
                lines.insert(line, None);
            }
        }
    }
    walk(patch, &mut files);
    for at in pending {
        let comment = &comments[at];
        let lines = files
            .get(comment["path"].as_str().unwrap_or_default())
            .map(|file| &file[side(comment)]);
        let found = |key: &str| {
            let line = comment[key].as_u64()?;
            lines?.get(&line)?.clone()
        };
        let end = found("line");
        if end.is_some() {
            shown[at] = true;
        }
        let ranged = comment["startLine"].is_u64();
        let start = found("startLine");
        let Some(end) = end.filter(|_| !ranged || start.is_some()) else {
            continue;
        };
        let mut draft = json!({"path": comment["path"], "position": end.position,
                               "body": comment["body"]});
        if let Some(old_path) = end.old_path {
            draft["oldPath"] = json!(old_path);
        }
        if let Some(start) = start {
            draft["startPosition"] = start.position;
        }
        placed[at] = Some(draft);
    }
}

/// Line comments placed by the pull request's diff, which says whether each
/// line was added, removed or kept.
fn drafts(state: &AppState, reference: &Value, comments: &[Value]) -> Result<Vec<Value>, Value> {
    let mut placed: Vec<Option<Value>> = vec![None; comments.len()];
    let mut shown = vec![false; comments.len()];
    let mut cursor: Option<Value> = None;
    for _ in 0..REVIEW_DIFF_PAGES {
        if placed.iter().all(Option::is_some) {
            break;
        }
        let mut asked = reference.clone();
        if let Some(cursor) = &cursor {
            asked["cursor"] = cursor.clone();
        }
        let diff = pr_service::diff(state, &asked)?;
        place(
            diff["patch"].as_str().unwrap_or_default(),
            comments,
            &mut placed,
            &mut shown,
        );
        cursor = diff
            .get("nextCursor")
            .filter(|next| !next.is_null())
            .cloned();
        if cursor.is_none() {
            break;
        }
    }
    if let Some(at) = placed.iter().position(Option::is_none) {
        let comment = &comments[at];
        let line = match comment["startLine"].as_u64() {
            Some(start) if shown[at] => start,
            _ => comment["line"].as_u64().unwrap_or_default(),
        };
        return Err(forge_error(&format!(
            "{} line {line} ({} side) is not in this PR's diff. Comment on a changed line or one shown around it.",
            comment["path"].as_str().unwrap_or_default(),
            comment["side"].as_str().unwrap_or("new"),
        )));
    }
    Ok(placed.into_iter().flatten().collect())
}

/// Submits a review. `input` is `{projectId, host, repository, number,
/// verdict, body?, expectedHeadSha?, comments?: [{path, line, startLine?,
/// side?, body}]}`; errors are Node's tagged errors.
pub fn submit_review(state: &Arc<AppState>, input: &Value) -> Result<(), Value> {
    if input["verdict"] == "approve" && !input["expectedHeadSha"].is_string() {
        return Err(forge_error(
            "Approving needs expectedHeadSha: the headSha pull_request_read reported for the commits you reviewed.",
        ));
    }
    let reference = json!({
        "projectId": input["projectId"],
        "host": input["host"],
        "repository": input["repository"],
        "number": input["number"],
    });
    let comments = input["comments"].as_array().cloned().unwrap_or_default();
    let mut review = reference.clone();
    review["verdict"] = input["verdict"].clone();
    review["body"] = json!(input["body"].as_str().unwrap_or_default());
    review["comments"] = Value::Array(drafts(state, &reference, &comments)?);
    if let Some(head) = input["expectedHeadSha"].as_str() {
        review["expectedHeadSha"] = json!(head);
    }
    pr_service::answer(state, "pullRequests.submitReview", &review).map(|_| ())
}
