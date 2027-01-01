//! Pull request searches on github.com (`gitHubPullRequestLists.ts`). The first
//! read of a list is a whole one. Later ones keep the reviews, review requests
//! and labels of a row until it moves and ask for all the rest, for 1 point and
//! not 3. A row left without pages that are surely its own, or a failure, has
//! the list read whole in the same call, so no answer mixes two states of a row.

use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};

use crate::{
    github_queries as queries,
    pr_github::{Gh, Read},
    time,
};

/// What the pull request page asks for. A shorter list has less to save.
const PAGE_ROWS: u64 = 100;
/// `updatedAt` has whole seconds, and right after a change GitHub can answer
/// from an older copy.
const SETTLE_MS: i64 = 30_000;
/// A label somebody renames, recolours or deletes moves no pull request.
const MAX_AGE_MS: i64 = 30 * 60_000;
const CAPACITY: usize = 64;
const PAGES: [&str; 4] = [
    "latestReviews",
    "latestOpinionatedReviews",
    "reviewRequests",
    "labels",
];

/// The pages of one row, and when they were read.
#[derive(Clone)]
struct Held {
    pages: Value,
    read_at: i64,
}

type Rows = HashMap<String, Held>;

#[derive(Clone)]
struct List {
    whole_at: i64,
    rows: Rows,
}

#[derive(Default)]
struct Lists {
    held: HashMap<String, List>,
    /// Least recently kept first.
    order: VecDeque<String>,
    /// Moves on when everything is forgotten, so a read it overtook is dropped.
    generation: u64,
}

impl Lists {
    fn keep(&mut self, generation: u64, key: &str, list: List) {
        if generation != self.generation {
            return;
        }
        self.drop_key(key);
        self.held.insert(key.to_string(), list);
        self.order.push_back(key.to_string());
        if self.held.len() > CAPACITY
            && let Some(oldest) = self.order.pop_front()
        {
            self.held.remove(&oldest);
        }
    }

    fn drop_key(&mut self, key: &str) {
        if self.held.remove(key).is_some() {
            self.order.retain(|kept| kept != key);
        }
    }
}

static LISTS: LazyLock<Mutex<Lists>> = LazyLock::new(Mutex::default);

fn lists() -> std::sync::MutexGuard<'static, Lists> {
    LISTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The next read of every list is a whole one.
pub(crate) fn forget() {
    let mut lists = lists();
    lists.held.clear();
    lists.order.clear();
    lists.generation += 1;
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

/// A row's id and when it last moved.
fn row(node: &Value) -> Option<(&str, &str)> {
    Some((node["id"].as_str()?, node["updatedAt"].as_str()?))
}

/// The rows whose pages a read brought.
fn pages_of(nodes: &Value, read_at: i64) -> Rows {
    nodes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| PAGES.iter().all(|page| node.get(*page).is_some()))
        .filter_map(|node| {
            let (id, updated) = row(node)?;
            let mut pages = json!({"id": id, "updatedAt": updated});
            for page in PAGES {
                pages[page] = node[page].clone();
            }
            Some((id.to_string(), Held { pages, read_at }))
        })
        .collect()
}

/// The pages that are surely the row's own: read together with it, or well
/// after it moved.
fn own_pages<'a>(
    (id, updated): (&str, &str),
    together: &'a Rows,
    before: &'a Rows,
) -> Option<&'a Held> {
    let same = |held: &&Held| held.pages["updatedAt"] == updated;
    together.get(id).filter(same).or_else(|| {
        let settled = time::parse_iso_utc_ms(&updated.replace('Z', ".000Z"))
            .or_else(|| time::parse_iso_utc_ms(updated))?
            + SETTLE_MS;
        before
            .get(id)
            .filter(same)
            .filter(|held| held.read_at >= settled)
    })
}

/// A short read with the pages filled in, or nothing when a row has none that
/// are surely its own.
fn filled_in(answer: &Value, read_at: i64, before: &Rows) -> Option<(Value, Rows)> {
    let together = pages_of(&answer["moved"]["nodes"], read_at);
    let search = &answer["search"];
    // A row can drop out and come back when another is closed, so all are kept.
    let mut rows = before.clone();
    let mut nodes = Vec::new();
    for node in search["nodes"].as_array().into_iter().flatten() {
        let Some(found) = row(node) else {
            nodes.push(node.clone());
            continue;
        };
        let own = own_pages(found, &together, before)?;
        let mut merged: Map<String, Value> = node.as_object().cloned().unwrap_or_default();
        if let Some(pages) = own.pages.as_object() {
            merged.extend(pages.clone());
        }
        rows.insert(found.0.to_string(), own.clone());
        nodes.push(Value::Object(merged));
    }
    Some((
        json!({"pageInfo": search["pageInfo"], "nodes": nodes}),
        rows,
    ))
}

/// The `search` connection for one page of a query. `whole` is the document that
/// reads it all, sent with `variables`.
pub(crate) fn search(
    gh: &Gh,
    whole: (&str, &str),
    (query, first, after): (&str, u64, Option<&str>),
) -> Read<Value> {
    const OPERATION: &str = "searchPullRequests";
    let variables = json!({"q": query, "first": first, "after": after, "stats": false});
    let read_whole = || {
        gh.graphql_dated(whole, variables.clone(), OPERATION)
            .map(|(mut data, at)| (data["search"].take(), at))
    };
    if !gh.host.eq_ignore_ascii_case("github.com") || first < PAGE_ROWS {
        return read_whole().map(|(search, _)| search);
    }
    let started = now();
    let (account, _) = gh.identity_key()?;
    let key = [account.as_str(), after.unwrap_or_default(), query].join("\0");
    let (generation, last) = {
        let lists = lists();
        (lists.generation, lists.held.get(&key).cloned())
    };
    if let Some(last) = last.filter(|last| started - last.whole_at < MAX_AGE_MS) {
        let moved = json!({"q": query, "first": first, "after": after});
        let short = gh
            .graphql_dated(queries::PULL_REQUEST_SEARCH_MOVED, moved, OPERATION)
            .ok()
            .and_then(|(answer, at)| filled_in(&answer, at.unwrap_or(started), &last.rows));
        if let Some((search, rows)) = short {
            let whole_at = last.whole_at;
            lists().keep(generation, &key, List { whole_at, rows });
            return Ok(search);
        }
        lists().drop_key(&key);
    }
    let (search, at) = read_whole()?;
    let rows = pages_of(&search["nodes"], at.unwrap_or(started));
    let list = List {
        whole_at: started,
        rows,
    };
    lists().keep(generation, &key, list);
    Ok(search)
}
