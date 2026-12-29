//! `pullRequests.list`, `filterOptions` and `listStats` (`PullRequestService.ts`,
//! `GitHubPullRequestApi.ts`): rows across every project's repository.

use std::{
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed};
use regex_lite::Regex;
use serde_json::{Map, Value, json};

use crate::github_queries as queries;
use crate::{
    answer_shapes, github_client,
    pr_github::{self as github, Failure, Gh, Held, Reason},
    pr_held, pr_json,
    pr_projects::{self, Project},
    pr_service::{self, Reply, list_error, now_millis, operation_error, provider_detail, wire},
    state::AppState,
};

pub(crate) const ACTIONS: &[&str] = &[
    "merge",
    "ready",
    "draft",
    "close",
    "reopen",
    "delete-branch",
    "update-branch",
    "enable-auto-merge",
    "disable-auto-merge",
    "revert",
    "approve-workflows",
];
const DEFAULT_LIMIT: u64 = 99;
const SEARCH_ROWS: u64 = 100;

/// Whether search covers a repository changes only when it is renamed or moved.
static COVERED: LazyLock<Held<bool>> = LazyLock::new(|| Held::new(4096));

/// Which projects hold which repository, as the last listing of everything saw
/// them: `(project, host, repository)`.
type Index = Option<(Instant, Vec<(String, String, String)>)>;
static INDEX: Mutex<Index> = Mutex::new(None);

/// The projects a change to this repository touches, when a listing in the last
/// minute named them all.
pub(crate) fn projects_holding(host: &str, repository: &str) -> Option<Vec<String>> {
    let index = INDEX.lock().unwrap_or_else(PoisonError::into_inner);
    let (_, held) = index
        .as_ref()
        .filter(|(at, _)| at.elapsed() < Duration::from_secs(60))?;
    Some(
        held.iter()
            .filter(|(_, at, name)| {
                at.eq_ignore_ascii_case(host) && name.eq_ignore_ascii_case(repository)
            })
            .map(|(project, ..)| project.clone())
            .collect(),
    )
}

/// Where a repository's listing left off.
#[derive(Clone)]
struct Cursor {
    updated_before: String,
    delivered: u64,
    seen_at: Vec<u64>,
}

fn parse_cursor(raw: &str) -> Option<Cursor> {
    static PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?(?:Z|[+-]\d{2}:\d{2}))\|(\d{1,9})\|(\d{1,9}(?:,\d{1,9})*)?(?:\|([\w.:~+-]{1,128}))?$",
        )
        .ok()
    });
    let found = PATTERN.as_ref()?.captures(raw)?;
    Some(Cursor {
        updated_before: found.get(1)?.as_str().to_string(),
        delivered: found.get(2)?.as_str().parse().ok()?,
        seen_at: found.get(3).map_or(Vec::new(), |seen| {
            seen.as_str()
                .split(',')
                .filter_map(|number| number.parse().ok())
                .collect()
        }),
    })
}

fn cursor_at(previous: Option<&Cursor>, boundary: &str, fetched: &[Value], count: usize) -> String {
    let mut seen: Vec<u64> = previous
        .filter(|previous| previous.updated_before == boundary)
        .map(|previous| previous.seen_at.clone())
        .unwrap_or_default();
    for item in fetched {
        if item["updatedAt"] == boundary
            && let Some(number) = item["number"].as_u64()
            && !seen.contains(&number)
        {
            seen.push(number);
        }
    }
    let seen: Vec<String> = seen.iter().map(u64::to_string).collect();
    format!(
        "{boundary}|{}|{}",
        previous.map_or(0, |p| p.delivered) + count as u64,
        seen.join(",")
    )
}

/// What one listing asks for.
struct Asked<'a> {
    state: &'a str,
    involvement: &'a str,
    limit: u64,
    query: Option<&'a str>,
    filters: Option<&'a Value>,
}

fn author_filter<'a>(author: &'a str, viewer: &'a str) -> &'a str {
    let author = author.trim();
    let me = author
        .strip_prefix('@')
        .unwrap_or(author)
        .eq_ignore_ascii_case("me");
    if me && !viewer.trim().is_empty() {
        viewer
    } else {
        author
    }
}

fn texts(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn matches_filters(item: &Value, filters: Option<&Value>, viewer: &str) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    let holds = |label: &str| {
        pr_json::nodes(&json!({"nodes": item["labels"]}))
            .iter()
            .filter_map(|held| held["name"].as_str())
            .any(|held| held.trim().to_lowercase() == label.trim().to_lowercase())
    };
    filters["draft"]
        .as_str()
        .is_none_or(|draft| item["isDraft"] == (draft == "only"))
        && filters["review"].as_str().is_none_or(|review| {
            if review == "none" {
                item["reviewDecision"].is_null()
            } else {
                item["reviewDecision"] == review
            }
        })
        && filters["checks"]
            .as_str()
            .is_none_or(|checks| item["checksState"] == checks)
        && filters["labels"]
            .as_array()
            .is_none_or(|groups| groups.iter().all(|group| texts(group).any(holds)))
        && !texts(&filters["excludedLabels"]).any(holds)
        && filters["author"].as_str().is_none_or(|author| {
            item["author"]["login"].as_str().is_some_and(|login| {
                login.to_lowercase() == author_filter(author, viewer).to_lowercase()
            })
        })
}

fn requested(item: &Value, viewer: &str) -> bool {
    texts(&item["reviewRequestLogins"]).any(|login| login.to_lowercase() == viewer.to_lowercase())
}

/// Applies to a plain listing what a search would have asked GitHub.
fn matches_listing(item: &Value, asked: &Asked, viewer: &str) -> bool {
    let state = asked.state == "all" || item["state"] == asked.state;
    let involved = match asked.involvement {
        "authored" => item["author"]["login"]
            .as_str()
            .is_some_and(|login| login.to_lowercase() == viewer.to_lowercase()),
        "reviewing" => item["hasTeamReviewRequest"] == true || requested(item, viewer),
        _ => true,
    };
    state && involved && matches_filters(item, asked.filters, viewer)
}

fn qualifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "").trim())
}

fn qualifiers(filters: Option<&Value>, viewer: &str) -> Vec<String> {
    let Some(filters) = filters else {
        return Vec::new();
    };
    let mut terms = Vec::new();
    for group in filters["labels"].as_array().into_iter().flatten() {
        let names: Vec<String> = texts(group).map(qualifier).collect();
        if !names.is_empty() {
            terms.push(format!("label:{}", names.join(",")));
        }
    }
    terms.extend(
        texts(&filters["excludedLabels"]).map(|label| format!("-label:{}", qualifier(label))),
    );
    if let Some(author) = filters["author"].as_str() {
        terms.push(format!(
            "author:{}",
            qualifier(author_filter(author, viewer))
        ));
    }
    if let Some(draft) = filters["draft"].as_str() {
        terms.push(format!("draft:{}", draft == "only"));
    }
    if let Some(review) = filters["review"].as_str() {
        let review = match review {
            "changes-requested" => "changes_requested",
            "review-required" => "required",
            other => other,
        };
        terms.push(format!("review:{review}"));
    }
    if let Some(checks) = filters["checks"].as_str() {
        let status = if checks == "passing" {
            "success"
        } else {
            "failure"
        };
        terms.push(format!("status:{status}"));
    }
    terms
}

fn addressable(repository: &str) -> bool {
    let part = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    repository
        .split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
}

fn unaddressable() -> Failure {
    Failure::new(
        Reason::Failed,
        "A repository was named that GitHub cannot address.",
    )
}

fn search_query(
    repositories: &[&str],
    asked: &Asked,
    viewer: &str,
    cursor: Option<&Cursor>,
) -> Result<String, Failure> {
    let repositories: Vec<&str> = repositories.iter().map(|r| r.trim()).collect();
    if repositories.is_empty() || !repositories.iter().all(|r| addressable(r)) {
        return Err(unaddressable());
    }
    let mut terms = vec!["is:pr".to_string()];
    match asked.state {
        "open" => terms.push("is:open".into()),
        "closed" => terms.extend(["is:closed".into(), "is:unmerged".into()]),
        "merged" => terms.push("is:merged".into()),
        _ => {}
    }
    match asked.involvement {
        "authored" => terms.push(format!("author:{viewer}")),
        "reviewing" => terms.push(format!("review-requested:{viewer}")),
        _ => {}
    }
    let query = asked.query.unwrap_or_default().trim();
    if !query.is_empty() {
        terms.push(github::search_phrase(query));
    }
    if let Some(cursor) = cursor {
        terms.push(format!("updated:<={}", cursor.updated_before));
    }
    terms.extend(qualifiers(asked.filters, viewer));
    terms.push("sort:updated-desc".into());
    terms.extend(repositories.iter().map(|r| format!("repo:{r}")));
    Ok(terms.join(" "))
}

/// One page of rows: those read, how many GitHub sent, and where the next starts.
struct Page {
    items: Vec<Value>,
    raw: u64,
    next: Option<String>,
}

fn rows_of(connection: &Value) -> Page {
    let nodes = connection["nodes"].as_array();
    Page {
        items: nodes
            .into_iter()
            .flatten()
            .filter_map(|node| {
                let node = Some(node).filter(|node| answer_shapes::fits("PullRequestRow", node))?;
                let (mut item, repository) = pr_json::row(node)?;
                if let Some(repository) = repository {
                    item["repository"] = json!(repository);
                }
                Some(item)
            })
            .collect(),
        raw: nodes.map_or(0, |nodes| nodes.len() as u64),
        next: pr_json::next_cursor(&connection["pageInfo"]),
    }
}

/// Reads pages until `rows` have arrived, `enough` is met or none are left.
fn collect(
    rows: u64,
    mut page: impl FnMut(Option<&str>, u64) -> Result<Page, Failure>,
    enough: impl Fn(&[Value]) -> bool,
) -> Result<(Vec<Value>, u64, bool), Failure> {
    let mut items = Vec::new();
    let mut raw = 0;
    let mut seen: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let read = page(after.as_deref(), rows.saturating_sub(raw))?;
        items.extend(read.items);
        raw += read.raw;
        let Some(next) = read.next else {
            return Ok((items, raw, false));
        };
        if seen.contains(&next) || raw >= rows || enough(&items) {
            return Ok((items, raw, true));
        }
        seen.push(next.clone());
        after = Some(next);
    }
}

fn page_rows(rows: u64) -> u64 {
    rows.clamp(1, SEARCH_ROWS)
}

/// One search across repositories that share a host and an account.
fn search(
    gh: &Gh,
    repositories: &[&str],
    asked: &Asked,
    viewer: &str,
    cursor: Option<&Cursor>,
    seen: &[(String, u64)],
) -> Result<(Vec<Value>, bool), Failure> {
    let query = search_query(repositories, asked, viewer, cursor)?;
    let document = if gh.host.eq_ignore_ascii_case("github.com") {
        queries::PULL_REQUEST_SEARCH_WITH_STACKS
    } else {
        queries::PULL_REQUEST_SEARCH
    };
    let mut ended_short = false;
    let wanted = (asked.limit + 1).min(SEARCH_ROWS) + seen.len() as u64;
    let (raw_items, raw, truncated) = collect(
        wanted,
        |after, rows| {
            let page = (query.as_str(), page_rows(rows), after);
            let found = pr_held::search(gh, document, page)?;
            let mut page = rows_of(&found);
            page.items.retain(|item| item["repository"].is_string());
            // A short page with more to come would repeat forever.
            if page.next.is_some() && page.raw < page_rows(rows) {
                ended_short = true;
                page.next = None;
            }
            Ok(page)
        },
        |_| false,
    )?;
    let total = raw_items.len() as u64;
    let items: Vec<Value> = raw_items
        .into_iter()
        .filter(|item| {
            cursor.is_none_or(|cursor| {
                item["updatedAt"] != cursor.updated_before.as_str()
                    || !seen.iter().any(|(repository, number)| {
                        item["repository"]
                            .as_str()
                            .is_some_and(|r| r.trim().to_lowercase() == *repository)
                            && item["number"] == *number
                    })
            })
        })
        .collect();
    let truncated = truncated || ended_short || raw - (total - items.len() as u64) > asked.limit;
    let items = items.into_iter().take(asked.limit as usize).collect();
    Ok((items, truncated))
}

/// The repositories a search said nothing about and does not cover. GitHub
/// answers for a renamed one with silence rather than an error.
fn unresolved(
    gh: &Gh,
    repositories: &[&str],
    viewer: &str,
    items: &[Value],
    partial: bool,
) -> Vec<String> {
    let key = |repository: &str| {
        format!(
            "{}\n{}",
            gh.host.to_lowercase(),
            repository.trim().to_lowercase()
        )
    };
    let hour = Duration::from_secs(3600);
    let answered: Vec<String> = items
        .iter()
        .filter_map(|item| item["repository"].as_str())
        .map(|repository| {
            COVERED.put(key(repository), true, hour);
            repository.trim().to_lowercase()
        })
        .collect();
    let silent = repositories
        .iter()
        .map(|r| r.trim().to_lowercase())
        .filter(|r| !answered.contains(r));
    // A truncated first slice can be silent about rows older than the cut.
    if partial {
        return silent.collect();
    }
    silent
        .filter(|repository| {
            if let Some(covered) = COVERED.get(&key(repository)) {
                return !covered;
            }
            let all = Asked {
                state: "all",
                involvement: "all",
                limit: 1,
                query: None,
                filters: None,
            };
            match search(gh, &[repository], &all, viewer, None, &[]) {
                Ok((items, _)) => {
                    COVERED.put(key(repository), !items.is_empty(), hour);
                    items.is_empty()
                }
                Err(_) => true,
            }
        })
        .collect()
}

/// A first read can start GitHub's calculation, so unknown rows are asked once more.
fn resolve_mergeability(gh: &Gh, items: &mut [Value]) {
    let pending = |item: &Value| item["state"] == "open" && item["mergeability"] == "unknown";
    let mut ids: Vec<Value> = Vec::new();
    for item in items.iter().filter(|item| pending(item)) {
        if !ids.contains(&item["nodeId"]) {
            ids.push(item["nodeId"].clone());
        }
    }
    if ids.is_empty() {
        return;
    }
    std::thread::sleep(Duration::from_millis(350));
    let found: Vec<Value> = ids
        .chunks(100)
        .filter_map(|ids| {
            gh.graphql(
                queries::PULL_REQUEST_MERGEABILITY,
                json!({"ids": ids}),
                "listMergeability",
            )
            .ok()
        })
        .flat_map(|data| data["nodes"].as_array().cloned().unwrap_or_default())
        .filter(|node| node["__typename"] == "PullRequest")
        .collect();
    for item in items.iter_mut().filter(|item| pending(item)) {
        if let Some(pr) = found.iter().find(|pr| pr["id"] == item["nodeId"])
            && pr["state"] == "OPEN"
            && pr["headRefName"] == item["headBranch"]
            && pr["baseRefName"] == item["baseBranch"]
            && pr["updatedAt"] == item["updatedAt"]
        {
            item["mergeability"] = json!(pr_json::mergeability(&pr["mergeable"]));
        }
    }
}

/// Search matched team requests GitHub does not name on the row.
fn name_viewer(item: &mut Value, asked: &Asked, viewer: &str) {
    if asked.involvement == "reviewing"
        && !requested(item, viewer)
        && let Some(logins) = item["reviewRequestLogins"].as_array_mut()
    {
        logins.push(json!(viewer));
    }
}

fn name_author(item: &mut Value, host: &str) {
    item["author"] = github::with_avatar(&item["author"], &pr_json::Actors::default(), host);
}

/// One repository's own listing: rows, whether more exist and whether a cursor
/// can carry on.
fn list_repository(
    gh: &Gh,
    asked: &Asked,
    viewer: &str,
    cursor: Option<&Cursor>,
) -> Result<(Vec<Value>, bool, bool), Failure> {
    let query = search_query(&[gh.repository], asked, viewer, cursor)?;
    let seen = cursor.map(|c| c.seen_at.as_slice()).unwrap_or_default();
    let limit = asked.limit as usize;
    let read = |continues: bool| -> Result<(Vec<Value>, bool, bool), Failure> {
        let wanted = asked.limit + 1 + if continues { seen.len() as u64 } else { 0 };
        let rows = if continues { wanted } else { wanted.max(1_000) };
        let states: &[&str] = match asked.state {
            "open" => &["OPEN"],
            "closed" => &["CLOSED", "MERGED"],
            "merged" => &["MERGED"],
            _ => &["OPEN", "CLOSED", "MERGED"],
        };
        let (owner, name) = gh.repository.trim().split_once('/').unwrap_or_default();
        let (raw_items, raw, cut) = collect(
            rows,
            |after, rows| {
                if continues {
                    let variables = json!({"q": query, "first": page_rows(rows), "after": after,
                                           "stats": true});
                    let data =
                        gh.graphql(queries::PULL_REQUEST_SEARCH, variables, "listPullRequests")?;
                    Ok(rows_of(&data["search"]))
                } else {
                    let first = match after {
                        None => rows.min(wanted),
                        Some(_) => rows,
                    };
                    let variables = json!({"owner": owner, "name": name, "states": states,
                        "first": page_rows(first), "after": after, "stats": true});
                    let data =
                        gh.graphql(queries::PULL_REQUEST_LIST, variables, "listPullRequests")?;
                    Ok(rows_of(&data["repository"]["pullRequests"]))
                }
            },
            |items| {
                !continues
                    && items
                        .iter()
                        .filter(|item| matches_listing(item, asked, viewer))
                        .count()
                        >= limit
            },
        )?;
        let total = raw_items.len() as u64;
        let items: Vec<Value> = raw_items
            .into_iter()
            .filter(|item| {
                if continues {
                    cursor.is_none_or(|cursor| {
                        item["updatedAt"] != cursor.updated_before.as_str()
                            || !item["number"].as_u64().is_some_and(|n| seen.contains(&n))
                    })
                } else {
                    matches_listing(item, asked, viewer)
                }
            })
            .collect();
        let truncated = cut
            || if continues {
                raw - (total - items.len() as u64) > asked.limit
            } else {
                items.len() > limit
            };
        Ok((
            items.into_iter().take(limit).collect(),
            truncated,
            continues,
        ))
    };
    let listing_serves = cursor.is_none() && asked.query.unwrap_or_default().trim().is_empty();
    let (mut items, truncated, continues) = match read(true) {
        Ok(batch) if !batch.0.is_empty() || !listing_serves => batch,
        Ok(_) => read(false)?,
        Err(failure) if listing_serves && failure.server_error => read(false)?,
        Err(failure) => return Err(failure),
    };
    if gh.host.eq_ignore_ascii_case("github.com") && !items.is_empty() {
        add_stacks(gh, &mut items);
    }
    resolve_mergeability(gh, &mut items);
    for item in &mut items {
        if continues {
            name_viewer(item, asked, viewer);
        }
        name_author(item, gh.host);
    }
    Ok((items, truncated, continues))
}

/// Which rows sit in a stack; a failed read leaves them without.
fn add_stacks(gh: &Gh, items: &mut [Value]) {
    for rows in items.chunks_mut(25) {
        let wanted: Vec<(&str, u64)> = rows
            .iter()
            .filter_map(|item| Some((gh.repository, item["number"].as_u64()?)))
            .collect();
        let Ok(found) = github::aliased(
            gh,
            queries::PULL_REQUEST_STACK_MEMBERSHIP,
            &wanted,
            "listPullRequestStackMemberships",
        ) else {
            continue;
        };
        for (item, repository) in rows.iter_mut().zip(found) {
            if let Ok(repository) = repository
                && let Some(stack) = pr_json::stack_membership(&repository["pullRequest"])
            {
                item["stack"] = stack;
            }
        }
    }
}

fn entry(project: &Project, item: &Value, viewer: &str, observed: u64) -> Value {
    let mine = item["author"]["login"]
        .as_str()
        .is_some_and(|login| login.to_lowercase() == viewer.to_lowercase());
    let mut entry = json!({
        "viewer": viewer,
        "provider": "github",
        "host": project.host,
        "projectId": project.id,
        "projectTitle": project.title,
        "repository": project.repository,
        "observedAt": observed,
        "viewerReviewRequested": !mine && requested(item, viewer),
    });
    for key in [
        "number",
        "title",
        "url",
        "author",
        "headBranch",
        "baseBranch",
        "state",
        "isDraft",
        "mergeability",
        "additions",
        "deletions",
        "createdAt",
        "updatedAt",
        "labels",
    ] {
        entry[key] = item[key].clone();
    }
    for key in ["stack", "checksState", "reviewDecision"] {
        if let Some(value) = item.get(key).filter(|value| !value.is_null()) {
            entry[key] = value.clone();
        }
    }
    entry
}

/// A project's repository as a listing reads it.
struct Listed {
    project: Project,
    /// The account that reads it.
    scope: u64,
    /// `host owner/name`, which cursors are filed under.
    key: String,
}

struct Account {
    host: String,
    scope: u64,
    viewer: Result<String, Failure>,
}

#[derive(Default)]
struct Batch {
    key: String,
    entries: Vec<Value>,
    errors: Vec<Value>,
    truncated: bool,
    next: Option<String>,
}

fn listed(state: &AppState, project: Project) -> Listed {
    let scope = github_client::credential(state, &project.host, Some(&project.repository), false)
        .map_or(0, |held| github::fingerprint(&held.token));
    let key = format!("{} {}", project.host, project.repository.to_lowercase());
    Listed {
        project,
        scope,
        key,
    }
}

fn read_error(repository: &str, failure: Option<&Failure>) -> String {
    match failure {
        Some(failure) if failure.reason == Reason::RateLimited && failure.retry_at.is_some() => {
            format!(
                "Reads of {repository} are paused due to a rate limit. {}",
                github::retry_hint(failure.retry_at.unwrap_or_default())
            )
        }
        Some(Failure {
            access_hint: Some(hint),
            ..
        }) => format!("{repository} could not be read. {hint}"),
        _ => format!("{repository} could not be read."),
    }
}

fn reason_name(reason: Reason) -> Option<&'static str> {
    match reason {
        Reason::MissingTool => Some("missing-tool"),
        Reason::Unauthenticated => Some("unauthenticated"),
        Reason::RateLimited => Some("rate-limited"),
        Reason::NotFound => Some("not-found"),
        Reason::Forbidden => Some("forbidden"),
        Reason::Failed => None,
    }
}

/// Repositories read in one search: their host, account and resume point.
type Group<'a> = ((String, u64, String), Vec<&'a Listed>);
/// One account's rows to count: its host and account, then each number with the
/// projects asking for it.
type Counted<'a> = ((String, u64), Vec<(Vec<&'a Project>, u64)>);

struct Listing<'a> {
    state: &'a AppState,
    asked: Asked<'a>,
    cursors: Option<Vec<(String, Cursor)>>,
    /// The cursors as they came, to hand back for a repository not read.
    given: Map<String, Value>,
    accounts: Vec<Account>,
}

impl Listing<'_> {
    fn viewer(&self, project: &Listed) -> Option<&str> {
        self.account(project)
            .and_then(|account| account.viewer.as_ref().ok())
            .map(String::as_str)
    }

    fn account(&self, project: &Listed) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|a| a.host == project.project.host && a.scope == project.scope)
    }

    fn cursor(&self, project: &Listed) -> Option<&Cursor> {
        self.cursors
            .as_ref()?
            .iter()
            .find(|(key, _)| *key == project.key)
            .map(|(_, cursor)| cursor)
    }

    fn gh<'b>(&'b self, project: &'b Listed) -> Gh<'b> {
        Gh {
            state: self.state,
            host: &project.project.host,
            repository: &project.project.repository,
            urgent: false,
        }
    }

    fn entries(&self, project: &Listed, items: &[Value], observed: u64) -> Vec<Value> {
        let viewer = self.viewer(project).unwrap_or_default();
        items
            .iter()
            .filter(|item| matches_filters(item, self.asked.filters, viewer))
            .map(|item| entry(&project.project, item, viewer, observed))
            .collect()
    }

    /// Rows a cursor has not delivered yet.
    fn unseen(&self, cursor: Option<&Cursor>, items: &[Value]) -> Vec<Value> {
        items
            .iter()
            .filter(|item| {
                cursor.is_none_or(|cursor| {
                    item["updatedAt"] != cursor.updated_before.as_str()
                        || !item["number"]
                            .as_u64()
                            .is_some_and(|n| cursor.seen_at.contains(&n))
                })
            })
            .cloned()
            .collect()
    }

    fn slice(&self, project: &Listed, cursor: Option<&Cursor>) -> Batch {
        let viewer = self.viewer(project).unwrap_or_default();
        match list_repository(&self.gh(project), &self.asked, viewer, cursor) {
            Ok((page, truncated, continues)) => {
                let observed = now_millis();
                let items = self.unseen(cursor, &page);
                // The oldest row fetched, so a slice of only repeats still advances.
                let oldest = page
                    .iter()
                    .filter_map(|item| item["updatedAt"].as_str())
                    .min();
                Batch {
                    key: project.key.clone(),
                    entries: self.entries(project, &items, observed),
                    errors: Vec::new(),
                    truncated,
                    next: oldest
                        .filter(|_| continues && truncated)
                        .map(|oldest| cursor_at(cursor, oldest, &page, items.len())),
                }
            }
            Err(failure) => {
                let mut error = json!({"projectId": project.project.id,
                    "projectTitle": project.project.title,
                    "message": read_error(&project.project.repository, Some(&failure))});
                if let Some(reason) = reason_name(failure.reason) {
                    error["reason"] = json!(reason);
                }
                Batch {
                    key: project.key.clone(),
                    entries: Vec::new(),
                    errors: vec![error],
                    truncated: cursor.is_some(),
                    next: cursor
                        .and(self.given.get(&project.key))
                        .and_then(|raw| raw.as_str().map(str::to_string)),
                }
            }
        }
    }

    /// One repository, reading on while a filter leaves its page short.
    fn repository(&self, project: &Listed) -> Batch {
        let mut batch = self.slice(project, self.cursor(project));
        for _ in 1..5 {
            let Some(cursor) = batch.next.as_deref().and_then(parse_cursor) else {
                break;
            };
            if self.asked.filters.is_none()
                || !batch.errors.is_empty()
                || batch.entries.len() as u64 >= self.asked.limit
            {
                break;
            }
            let mut next = self.slice(project, Some(&cursor));
            if !next.errors.is_empty() {
                break;
            }
            let mut entries = std::mem::take(&mut batch.entries);
            entries.append(&mut next.entries);
            batch = next;
            batch.entries = entries;
        }
        batch
    }

    /// Repositories that share an account, asked in one search.
    fn together(&self, group: &[&Listed]) -> Vec<Batch> {
        let Some(first) = group.first() else {
            return Vec::new();
        };
        let viewer = self.viewer(first).unwrap_or_default();
        let cursor = self.cursor(first);
        let repositories: Vec<&str> = group
            .iter()
            .map(|p| p.project.repository.as_str())
            .collect();
        let seen: Vec<(String, u64)> = group
            .iter()
            .flat_map(|project| {
                let repository = project.project.repository.trim().to_lowercase();
                self.cursor(project)
                    .map(|c| c.seen_at.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |number| (repository.clone(), number))
            })
            .collect();
        let gh = self.gh(first);
        let Ok((mut items, truncated)) =
            search(&gh, &repositories, &self.asked, viewer, cursor, &seen)
        else {
            return group.iter().map(|p| self.repository(p)).collect();
        };
        let partial = cursor.is_none() && truncated;
        let unresolved = unresolved(&gh, &repositories, viewer, &items, partial);
        resolve_mergeability(&gh, &mut items);
        for item in &mut items {
            name_viewer(item, &self.asked, viewer);
            name_author(item, gh.host);
        }
        let observed = now_millis();
        let boundary = items
            .iter()
            .filter_map(|item| item["updatedAt"].as_str())
            .min()
            .map(str::to_string);
        group
            .iter()
            .map(|project| {
                let key = project.project.repository.trim().to_lowercase();
                let fetched: Vec<Value> = items
                    .iter()
                    .filter(|item| {
                        item["repository"]
                            .as_str()
                            .is_some_and(|r| r.trim().to_lowercase() == key)
                    })
                    .cloned()
                    .collect();
                if fetched.is_empty() && unresolved.contains(&key) {
                    return self.repository(project);
                }
                let rows = self.unseen(self.cursor(project), &fetched);
                Batch {
                    key: project.key.clone(),
                    entries: self.entries(project, &rows, observed),
                    errors: Vec::new(),
                    truncated,
                    next: boundary.as_deref().filter(|_| truncated).map(|boundary| {
                        cursor_at(self.cursor(project), boundary, &fetched, rows.len())
                    }),
                }
            })
            .collect()
    }
}

fn filters_of(payload: &Value) -> (Option<&str>, Option<Vec<&str>>, Option<&str>) {
    let ids = payload["projectIds"]
        .as_array()
        .map(|ids| ids.iter().filter_map(Value::as_str).collect());
    (payload["projectId"].as_str(), ids, payload["host"].as_str())
}

pub(crate) fn list(state: &AppState, payload: &Value) -> Reply {
    let mut cursors = None;
    if let Some(given) = payload["cursors"].as_object() {
        let mut decoded = Vec::new();
        for (key, raw) in given {
            let Some(cursor) = raw.as_str().and_then(parse_cursor) else {
                return Err(operation_error(
                    "list",
                    "The list could not be carried on from where it left off.",
                ));
            };
            decoded.push((key.clone(), cursor));
        }
        cursors = Some(decoded);
    }
    let (project_id, project_ids, host) = filters_of(payload);
    let projects: Vec<Listed> = pr_projects::among(state, project_id, project_ids.as_deref(), host)
        .map_err(|_| list_error())?
        .into_iter()
        .map(|project| listed(state, project))
        .collect();
    let others = pr_projects::other_hosts(state, project_id, project_ids.as_deref(), host)
        .map_err(|_| list_error())?;
    if project_id.is_none() && project_ids.is_none() && host.is_none() {
        index_projects(state)?;
    }

    let mut accounts: Vec<Account> = Vec::new();
    for project in &projects {
        let (host, scope) = (&project.project.host, project.scope);
        if accounts.iter().any(|a| a.host == *host && a.scope == scope) {
            continue;
        }
        let repository = projects
            .iter()
            .filter(|p| p.project.host == *host && p.scope == scope)
            .map(|p| p.project.repository.as_str())
            .min()
            .unwrap_or_default();
        let viewer = Gh {
            state,
            host,
            repository,
            urgent: false,
        }
        .viewer();
        accounts.push(Account {
            host: host.clone(),
            scope,
            viewer,
        });
    }
    let mut viewers = Map::new();
    let mut hosts: Vec<&str> = Vec::new();
    for account in &accounts {
        if let Ok(viewer) = &account.viewer {
            viewers
                .entry(account.host.clone())
                .or_insert_with(|| json!(viewer));
        }
        if !hosts.contains(&account.host.as_str()) {
            hosts.push(&account.host);
        }
    }
    let mut providers: Vec<Value> = hosts
        .iter()
        .map(|host| {
            let on_host = || accounts.iter().filter(|a| a.host == *host);
            let configured = on_host().any(|a| a.viewer.is_ok());
            let detail = (!configured)
                .then(|| on_host().find_map(|a| a.viewer.as_ref().err()))
                .flatten()
                .map(provider_detail);
            json!({"host": host, "kind": "github", "searchesOnHost": true, "actions": ACTIONS,
                "projectCount": projects.iter().filter(|p| p.project.host == *host).count(),
                "projectIds": null, "configured": configured, "detail": detail})
        })
        .collect();
    providers.extend(others.iter().map(|other| {
        json!({"host": other.host, "kind": other.kind, "searchesOnHost": false, "actions": [],
            "projectCount": other.repositories.len(), "projectIds": null, "configured": false,
            "detail": "This host cannot be browsed here yet."})
    }));

    let listing = Listing {
        state,
        asked: Asked {
            state: payload["state"].as_str().unwrap_or("open"),
            involvement: payload["involvement"].as_str().unwrap_or("all"),
            limit: payload["limit"].as_u64().unwrap_or(DEFAULT_LIMIT),
            query: payload["query"].as_str(),
            filters: payload.get("filters").filter(|f| !f.is_null()),
        },
        given: payload["cursors"].as_object().cloned().unwrap_or_default(),
        cursors,
        accounts,
    };
    let selected: Vec<&Listed> = projects
        .iter()
        .filter(|project| listing.cursors.is_none() || listing.cursor(project).is_some())
        .collect();
    let (readable, unread): (Vec<&Listed>, Vec<&Listed>) = selected
        .iter()
        .partition(|project| listing.viewer(project).is_some());
    let failure_of = |project: &Listed| {
        listing
            .account(project)
            .and_then(|account| account.viewer.as_ref().err())
    };
    let unreadable: Vec<Value> = unread
        .iter()
        .map(|project| {
            json!({"projectId": project.project.id, "projectTitle": project.project.title,
                "message": read_error(&project.project.repository, failure_of(project))})
        })
        .collect();
    if readable.is_empty() {
        let result = json!({"viewers": viewers, "providers": providers, "entries": [],
            "errors": unreadable, "truncated": false, "nextCursors": {}});
        let failures: Vec<&Failure> = listing
            .accounts
            .iter()
            .filter(|account| {
                selected
                    .iter()
                    .any(|p| p.project.host == account.host && p.scope == account.scope)
            })
            .filter_map(|account| account.viewer.as_ref().err())
            .collect();
        let blocking = failures
            .iter()
            .find(|f| matches!(f.reason, Reason::MissingTool | Reason::Unauthenticated))
            .or_else(|| failures.first());
        return match blocking {
            Some(failure) => {
                let mut error = wire("list", failure);
                error["listResult"] = result;
                Err(error)
            }
            None => Ok(result),
        };
    }

    // One search per account and resume point, at most a hundred repositories each.
    let mut groups: Vec<Group> = Vec::new();
    for project in &readable {
        let resume = listing
            .cursor(project)
            .map(|c| c.updated_before.clone())
            .unwrap_or_default();
        let key = (project.project.host.clone(), project.scope, resume);
        match groups.iter_mut().find(|(found, _)| *found == key) {
            Some((_, group)) => group.push(project),
            None => groups.push((key, vec![project])),
        }
    }
    let batches: Vec<Batch> = groups
        .iter()
        .flat_map(|(_, group)| group.chunks(100))
        .flat_map(|chunk| listing.together(chunk))
        .collect();

    let mut next = Map::new();
    for project in &selected {
        if listing.viewer(project).is_none()
            && let Some(cursor) = listing.given.get(&project.key)
        {
            next.insert(project.key.clone(), cursor.clone());
        }
    }
    let mut entries = Vec::new();
    let mut errors = unreadable;
    let mut truncated = false;
    for batch in batches {
        if let Some(cursor) = batch.next {
            next.insert(batch.key, json!(cursor));
        }
        entries.extend(batch.entries);
        errors.extend(batch.errors);
        truncated |= batch.truncated;
    }
    entries.sort_by(|a, b| b["updatedAt"].as_str().cmp(&a["updatedAt"].as_str()));
    if payload["expectedAccountId"].is_null() {
        pr_service::seed_previews(state, &entries);
    }
    Ok(
        json!({"viewers": viewers, "providers": providers, "entries": entries, "errors": errors,
        "truncated": truncated || !next.is_empty(), "nextCursors": next}),
    )
}

/// Lowercase with accented Latin letters folded, as the clients match.
fn fold(text: &str) -> String {
    let lower = text.to_lowercase().replace('\u{3c2}', "\u{3c3}");
    if lower.is_ascii() {
        return lower;
    }
    let decompose = DecomposingNormalizerBorrowed::new_nfkd();
    let mut folded = String::new();
    let mut latin = false;
    for character in ComposingNormalizerBorrowed::new_nfc()
        .normalize(&lower)
        .chars()
    {
        if latin && ('\u{300}'..='\u{36f}').contains(&character) {
            continue;
        }
        latin = character.is_ascii_alphabetic()
            || ('\u{c0}'..='\u{24f}').contains(&character)
            || ('\u{1e00}'..='\u{1eff}').contains(&character);
        if !latin {
            folded.push(character);
            continue;
        }
        let plain = match character {
            'ð' => "d",
            'ß' => "ss",
            'ł' => "l",
            'ø' => "o",
            'æ' => "ae",
            'œ' => "oe",
            'þ' => "th",
            'ħ' => "h",
            'ı' => "i",
            'ĸ' => "q",
            'ŋ' => "n",
            'ŧ' => "t",
            _ => "",
        };
        if plain.is_empty() {
            let one = character.to_string();
            folded.extend(
                decompose
                    .normalize(&one)
                    .chars()
                    .filter(|c| !('\u{300}'..='\u{36f}').contains(c)),
            );
        } else {
            folded.push_str(plain);
        }
    }
    folded
}

/// Exact matches first, then names beginning with the query, then the rest.
fn rank(
    pages: Vec<pr_json::Options>,
    query: Option<&str>,
    key: fn(&Value) -> String,
    text_keys: &[&str],
    host_order: bool,
) -> (Vec<Value>, bool) {
    let query = fold(query.unwrap_or_default().trim());
    let more = pages.iter().any(|(_, truncated)| *truncated);
    let mut seen: Vec<String> = Vec::new();
    let mut ranked: Vec<(u8, String, Value)> = Vec::new();
    for item in pages.into_iter().flat_map(|(items, _)| items) {
        let named = key(&item);
        if seen.contains(&named.to_lowercase()) {
            continue;
        }
        seen.push(named.to_lowercase());
        let texts: Vec<String> = text_keys
            .iter()
            .filter_map(|name| match &item[*name] {
                Value::String(text) if !text.is_empty() => Some(fold(text)),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect();
        let score = if query.is_empty() || texts.contains(&query) {
            0
        } else if texts.iter().any(|t| t.starts_with(&query)) {
            1
        } else if texts.iter().any(|t| t.contains(&query)) {
            2
        } else {
            continue;
        };
        ranked.push((score, fold(&named), item));
    }
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            if host_order {
                std::cmp::Ordering::Equal
            } else {
                a.1.cmp(&b.1)
            }
        })
    });
    let truncated = ranked.len() > 100 || more;
    (
        ranked
            .into_iter()
            .take(100)
            .map(|(.., item)| item)
            .collect(),
        truncated,
    )
}

/// Remembers which projects hold what, after a read of all of them.
fn index_projects(state: &AppState) -> Result<(), Value> {
    let held = pr_projects::holders(state).map_err(|_| list_error())?;
    *INDEX.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), held));
    Ok(())
}

pub(crate) fn filter_options(state: &AppState, payload: &Value) -> Reply {
    let (project_id, project_ids, host) = filters_of(payload);
    if project_id.is_none() && project_ids.is_none() && host.is_none() {
        index_projects(state)?;
    }
    let projects = pr_projects::among(state, project_id, project_ids.as_deref(), host)
        .map_err(|_| list_error())?;
    let query = payload["query"].as_str();
    let kind = payload["kind"].as_str().unwrap_or_default();
    let pages: Vec<pr_json::Options> = projects
        .iter()
        .filter_map(|project| {
            let gh = Gh {
                state,
                host: &project.host,
                repository: &project.repository,
                urgent: true,
            };
            match kind {
                "labels" => gh.labels(query),
                "references" => gh.references(query),
                _ => gh.authors(query),
            }
            .ok()
        })
        .collect();
    let mut options = json!({"labels": [], "authors": [], "references": []});
    let (field, (items, truncated)) = match kind {
        "labels" => (
            "labels",
            rank(pages, query, |l| text_of(&l["name"]), &["name"], false),
        ),
        "references" => (
            "references",
            rank(
                pages,
                query,
                |c| text_of(&c["reference"]),
                &["number", "title"],
                true,
            ),
        ),
        _ => (
            "authors",
            rank(
                pages,
                query,
                |a| text_of(&a["login"]),
                &["login", "name"],
                false,
            ),
        ),
    };
    options[field] = json!(items);
    options["truncated"] = json!(truncated);
    Ok(options)
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// Line counts for listed rows, one aliased query per account.
pub(crate) fn stats<'a>(
    state: &AppState,
    wanted: impl Iterator<Item = (&'a Project, u64)>,
) -> Result<Vec<Value>, Value> {
    // By host and account, then by repository and number: the projects asking.
    let mut accounts: Vec<Counted> = Vec::new();
    for (project, number) in wanted {
        // A repository the project does not hold has no row to count.
        let held = pr_projects::list(state, Some(&project.id), Some(&project.host))
            .map_err(|_| list_error())?
            .iter()
            .any(|p| p.repository.eq_ignore_ascii_case(&project.repository));
        if !held {
            continue;
        }
        let key = (project.host.clone(), listed(state, project.clone()).scope);
        let index = match accounts.iter().position(|(found, _)| *found == key) {
            Some(index) => index,
            None => {
                accounts.push((key, Vec::new()));
                accounts.len() - 1
            }
        };
        let requests = &mut accounts[index].1;
        match requests.iter_mut().find(|(projects, n)| {
            *n == number
                && projects[0]
                    .repository
                    .eq_ignore_ascii_case(&project.repository)
        }) {
            Some((projects, _)) => projects.push(project),
            None => requests.push((vec![project], number)),
        }
    }
    let mut stats = Vec::new();
    for ((host, _), requests) in &accounts {
        let mut found = Vec::new();
        let mut failed = false;
        for chunk in requests.chunks(25) {
            let wanted: Vec<(&str, u64)> = chunk
                .iter()
                .map(|(projects, number)| (projects[0].repository.as_str(), *number))
                .collect();
            let gh = Gh {
                state,
                host,
                repository: wanted[0].0,
                urgent: false,
            };
            let Ok(answers) = github::aliased(
                &gh,
                queries::PULL_REQUEST_STATS,
                &wanted,
                "listPullRequestStats",
            ) else {
                failed = true;
                break;
            };
            for ((projects, number), answer) in chunk.iter().zip(answers) {
                match answer {
                    Ok(repository) => {
                        let pr = &repository["pullRequest"];
                        if !pr.is_object() {
                            continue;
                        }
                        found.extend(projects.iter().map(|project| {
                            json!({"projectId": project.id, "host": project.host,
                                "repository": project.repository, "number": number,
                                "additions": pr["additions"], "deletions": pr["deletions"]})
                        }));
                    }
                    Err(failure) if failure.reason == Reason::NotFound => {}
                    Err(_) => failed = true,
                }
            }
        }
        // An account that could not be read answers with nothing.
        if !failed {
            stats.append(&mut found);
        }
    }
    Ok(stats)
}
