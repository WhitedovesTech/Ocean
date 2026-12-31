//! What an agent's issue tools need beyond the socket methods, as Node's
//! `IssueService` has it: the tracker a bare key belongs to, the issue a web
//! address names, and the title a link is stored with.

use reqwest::Url;
use serde_json::{Value, json};

use super::{
    Call, Failure, Scope, described, issue, list_projects, operation_error, queries, read_one,
    require_project, text, tracker_unsupported,
};
use crate::{state::AppState, tracker};

fn not_found(operation: &str, detail: &str) -> Value {
    let mut error = operation_error(operation, detail);
    error["reason"] = json!("not-found");
    error
}

/// `ENG-7`, as Linear and Jira number their issues.
fn prefixed(key: &str) -> bool {
    key.split_once('-').is_some_and(|(team, number)| {
        team.starts_with(|first: char| first.is_ascii_alphabetic())
            && team
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// `{projectId, tracker, host, scope}` for a key or a new issue in a project.
pub(crate) fn project_scope(
    state: &AppState,
    project_id: &str,
    named: Option<&str>,
    key: Option<&str>,
) -> Result<Value, Value> {
    let supported = list_projects(state, Some(project_id), &Value::Null)?.supported;
    if supported.is_empty() {
        return Err(tracker_unsupported());
    }
    let key = key.map(str::trim);
    let own = match named.map(|named| named.trim().to_lowercase()) {
        Some(named) => supported
            .iter()
            .find(|candidate| candidate.scope.to_lowercase() == named),
        None => {
            let lower = key.map(str::to_lowercase).unwrap_or_default();
            supported
                .iter()
                .find(|candidate| {
                    lower.starts_with(&format!("{}-", candidate.scope.to_lowercase()))
                })
                .or_else(|| {
                    if key.is_some_and(prefixed) {
                        supported.iter().find(|candidate| candidate.standalone())
                    } else {
                        supported.first()
                    }
                })
        }
    };
    let Some(own) = own else {
        let detail = match named {
            None => format!(
                "This project does not track {}. Name the project bound to its team, or pass the issue's URL.",
                key.unwrap_or_default()
            ),
            Some(named) => {
                let mut scopes: Vec<&str> = Vec::new();
                for candidate in &supported {
                    if !scopes.contains(&candidate.scope.as_str()) {
                        scopes.push(&candidate.scope);
                    }
                }
                format!(
                    "This project does not track {}. Use one of: {}.",
                    named.trim(),
                    scopes.join(", ")
                )
            }
        };
        return Err(not_found("scope", &detail));
    };
    Ok(
        json!({"projectId": project_id, "tracker": own.tracker, "host": own.host,
             "scope": own.scope}),
    )
}

/// The name a thread link stores: `{displayKey, title, url}`.
pub(crate) fn link_metadata(state: &AppState, reference: &Value) -> Result<Value, Value> {
    let (project, _) = require_project(state, reference)?;
    let key = text(reference, "key");
    let read = if project.standalone() {
        read_one(state, &project, key)
    } else {
        github_link(state, &project, key)
    };
    read.map_err(|failure| failure.to_error("detail"))
}

fn github_link(state: &AppState, project: &Scope, key: &str) -> Result<Value, Failure> {
    let call = Call {
        state,
        host: &project.host,
        operation: "getIssue",
        urgent: false,
    };
    let target = issue(&project.scope, key)?;
    let data = call.query(queries::ISSUE_LINK_METADATA, target.variables())?;
    let found = &data["repository"]["issue"];
    if found.is_null() {
        return Err(Failure::not_found());
    }
    Ok(
        json!({"displayKey": format!("#{}", found["number"]), "title": found["title"],
             "url": found["url"]}),
    )
}

/// What a web address says it names.
struct Named {
    tracker: &'static str,
    host: String,
    scope: String,
    key: String,
    /// Linear's workspace or Jira's site; absent for GitHub.
    workspace: Option<String>,
}

fn segments(url: &Url) -> Vec<&str> {
    url.path().split('/').skip(1).collect()
}

/// `/owner/repo/issues/12`.
fn github_issue(url: &Url) -> Option<Named> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let [owner, name, "issues", number, ..] = segments(url)[..] else {
        return None;
    };
    let number = number
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| number.parse::<u64>().ok())??;
    if owner.is_empty() || name.is_empty() || number == 0 || number >= (1 << 53) {
        return None;
    }
    Some(Named {
        tracker: "github",
        host: url.host_str()?.to_lowercase(),
        scope: format!("{owner}/{name}").to_lowercase(),
        key: number.to_string(),
        workspace: None,
    })
}

fn is_github_host(host: &str) -> bool {
    host == "github.com"
        || host.ends_with(".ghe.com")
        || host.split('.').any(|part| part == "github")
}

/// The team of `ENG-7`, written as Linear and Jira write it.
fn team(key: &str) -> Option<&str> {
    let (team, number) = key.split_once('-')?;
    let fine = team.starts_with(|first: char| first.is_ascii_uppercase())
        && team
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        && number.starts_with(|first: char| matches!(first, '1'..='9'))
        && number.bytes().all(|byte| byte.is_ascii_digit());
    fine.then_some(team)
}

/// `linear.app/<workspace>/issue/<KEY>` or `<site>.atlassian.net/browse/<KEY>`.
fn standalone_issue(url: &Url) -> Option<Named> {
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?.to_lowercase();
    let parts = segments(url);
    if host == "linear.app" && url.port().is_none() {
        let [workspace, "issue", key, ..] = parts[..] else {
            return None;
        };
        return Some(Named {
            tracker: "linear",
            host,
            scope: team(key)?.to_string(),
            key: key.to_string(),
            workspace: Some(workspace.to_string()).filter(|workspace| !workspace.is_empty()),
        })
        .filter(|named| named.workspace.is_some());
    }
    if !host.ends_with(".atlassian.net") {
        return None;
    }
    let ["browse", key, ..] = parts[..] else {
        return None;
    };
    Some(Named {
        tracker: "jira",
        host: tracker::host("jira")?.to_string(),
        scope: team(key)?.to_string(),
        key: key.to_string(),
        workspace: Some(host),
    })
}

/// The checkouts that serve a link's host, the preferred project first.
fn on_host(state: &AppState, host: &str, authority: &str) -> Result<Vec<Scope>, Value> {
    let listed = list_projects(state, None, &Value::Null)?;
    Ok(listed
        .supported
        .into_iter()
        .filter(|scope| scope.host == host || scope.host == authority)
        .collect())
}

/// The candidate that lends its checkout, and whether the scope is its own.
fn serve<'a>(
    candidates: &[&'a Scope],
    scope: &str,
    preferred: Option<&str>,
) -> Option<(&'a Scope, bool)> {
    let first = |from: &[&'a Scope]| {
        from.iter()
            .find(|candidate| Some(candidate.project_id.as_str()) == preferred)
            .or(from.first())
            .copied()
    };
    let exact: Vec<&Scope> = candidates
        .iter()
        .filter(|candidate| candidate.scope.to_lowercase() == scope.to_lowercase())
        .copied()
        .collect();
    match first(&exact) {
        Some(own) => Some((own, true)),
        None => first(candidates).map(|lender| (lender, false)),
    }
}

/// Whether the tracker's own address for the issue names the link's workspace.
fn canonical(issue: &Value, named: &Named) -> bool {
    Url::parse(text(issue, "url"))
        .ok()
        .and_then(|url| standalone_issue(&url))
        .is_some_and(|canonical| canonical.workspace == named.workspace)
}

fn target(project: &Scope, scope: &str, key: &str, writable: bool) -> Value {
    json!({"projectId": project.project_id, "tracker": project.tracker, "host": project.host,
           "scope": scope, "key": key, "writable": writable})
}

/// The issue a web address names, read through whichever project here is a
/// checkout for it. Linear and Jira addresses are read to check the workspace,
/// and the reading comes back under `issue`.
pub(crate) fn resolve_url(
    state: &AppState,
    address: &str,
    preferred: Option<&str>,
) -> Result<Value, Value> {
    let unknown = || not_found("resolveUrl", "This is not a recognised issue URL.");
    let url = Url::parse(address).map_err(|_| unknown())?;
    let link_host = url.host_str().unwrap_or_default().to_lowercase();
    let authority = url
        .port()
        .map_or_else(|| link_host.clone(), |port| format!("{link_host}:{port}"));
    let named = github_issue(&url)
        .filter(|_| is_github_host(&link_host))
        .or_else(|| standalone_issue(&url));
    let named = match named {
        Some(named) => named,
        // A GitHub Enterprise Server under any name, vouched for by a project on it.
        None => github_issue(&url)
            .filter(|_| {
                on_host(state, &link_host, &authority)
                    .is_ok_and(|listed| listed.iter().any(|scope| scope.tracker == "github"))
            })
            .ok_or_else(unknown)?,
    };
    let listed = on_host(state, &named.host, &authority)?;
    let on_host: Vec<&Scope> = listed
        .iter()
        .filter(|scope| scope.tracker == named.tracker)
        .collect();
    let on_authority: Vec<&Scope> = on_host
        .iter()
        .filter(|scope| scope.host == authority)
        .copied()
        .collect();
    let candidates = if on_authority.is_empty() {
        on_host
    } else {
        on_authority
    };
    if named.workspace.is_none() {
        let Some((lender, own)) = serve(&candidates, &named.scope, preferred) else {
            let detail = format!(
                "No project in Ocean is on {host}. Add any {host} project to read its issues.",
                host = named.host
            );
            return Err(operation_error("resolveUrl", &detail));
        };
        let scope = if own { &lender.scope } else { &named.scope };
        return Ok(target(lender, scope, &named.key, own));
    }
    let as_resolved = |mut error: Value| {
        if error["_tag"] == "IssueOperationError" {
            error["operation"] = json!("resolveUrl");
        }
        error
    };
    let foreign = || {
        not_found(
            "resolveUrl",
            "This issue URL does not belong to the connected workspace.",
        )
    };
    if candidates.is_empty() {
        // No project is bound to the tracker: the caller's project reads the
        // link with the environment's credential.
        let preferred = preferred.ok_or_else(tracker_unsupported)?;
        let reference = json!({"projectId": preferred, "tracker": named.tracker,
                               "scope": named.scope, "key": named.key});
        let (project, writable) = require_project(state, &reference)?;
        let read = read_one(state, &project, &named.key)
            .map_err(|failure| as_resolved(failure.to_error("detail")))?;
        if !canonical(&read, &named) {
            return Err(foreign());
        }
        let mut resolved = target(&project, &project.scope, &named.key, writable);
        resolved["issue"] = described(read, &project, writable);
        return Ok(resolved);
    }
    // Team keys repeat across workspaces and each account reaches one, so each
    // is tried, the exact team and the preferred project first.
    let scope = named.scope.to_lowercase();
    let mut ordered: Vec<&Scope> = candidates.clone();
    ordered.sort_by_key(|candidate| {
        (
            candidate.scope.to_lowercase() != scope,
            Some(candidate.project_id.as_str()) != preferred,
        )
    });
    let mut accounts: Vec<&Option<String>> = Vec::new();
    for candidate in &ordered {
        if !accounts.contains(&&candidate.account) {
            accounts.push(&candidate.account);
        }
    }
    let mut failure: Option<Value> = None;
    for account in accounts {
        let of_account: Vec<&Scope> = candidates
            .iter()
            .filter(|candidate| candidate.account == *account)
            .copied()
            .collect();
        let Some((lender, own)) = serve(&of_account, &named.scope, preferred) else {
            continue;
        };
        let mut asked = lender.clone();
        asked.scope = named.scope.clone();
        match read_one(state, &asked, &named.key) {
            Ok(read) if canonical(&read, &named) => {
                let mut served = lender.clone();
                if !own {
                    served.scope = named.scope.clone();
                }
                let mut resolved = target(&served, &served.scope, &named.key, own);
                resolved["issue"] = described(read, &served, own);
                return Ok(resolved);
            }
            Ok(_) => {}
            // Another workspace's account lacking the key is a miss, not why
            // the link failed.
            Err(error) => {
                if failure
                    .as_ref()
                    .is_none_or(|kept| kept["reason"] == "not-found")
                {
                    failure = Some(as_resolved(error.to_error("detail")));
                }
            }
        }
    }
    Err(failure.unwrap_or_else(foreign))
}
