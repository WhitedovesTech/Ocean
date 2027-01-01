//! What Ocean reads from GitHub about pull requests (`GitHubPullRequestApi.ts`,
//! `GitHubPullRequestProvider.ts`).

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};

use crate::{
    answer_shapes,
    github_auth::{Credential, CredentialError, Source},
    github_client::{self, Answer, ApiError, Call},
    github_queries as queries, pr_batch, pr_diff, pr_json,
    state::AppState,
};

mod actions;
pub(crate) use actions::Change;

const DIFF_LIMIT: usize = 8 * 1024 * 1024;
const WITHHELD_DIFF_LIMIT: usize = 32 * 1024 * 1024;
const FILE_LIMIT: usize = 1024 * 1024;
const ARTIFACT_PAGE_LIMIT: usize = 64 * 1024 * 1024;
const JSON_LIMIT: usize = 8 * 1024 * 1024;
const SETTINGS: &str = "Settings \u{2192} Source control & issues";

/// What kind of failure the reply reports.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    MissingTool,
    Unauthenticated,
    RateLimited,
    NotFound,
    Forbidden,
    Failed,
}

#[derive(Clone)]
pub(crate) struct Failure {
    pub reason: Reason,
    pub detail: String,
    /// Which credential missed, for a not-found the listing words itself.
    pub access_hint: Option<String>,
    pub retry_at: Option<i64>,
    /// GitHub itself broke (a 5xx), which another way of asking may avoid.
    pub server_error: bool,
}

impl Failure {
    pub fn new(reason: Reason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
            access_hint: None,
            retry_at: None,
            server_error: false,
        }
    }

    pub(crate) fn unreadable(operation: &str) -> Self {
        Self::new(
            Reason::Failed,
            format!("GitHub returned an unreadable {operation} response."),
        )
    }
}

pub(crate) type Read<T> = Result<T, Failure>;

/// Values kept for a while, newest winning once full.
pub(crate) struct Held<V> {
    entries: Mutex<HashMap<String, (Instant, u64, V)>>,
    capacity: usize,
}

impl<V: Clone> Held<V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            capacity,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Instant, u64, V)>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, key: &str) -> Option<V> {
        self.lock()
            .get(key)
            .filter(|(until, ..)| *until > Instant::now())
            .map(|(.., value)| value.clone())
    }

    pub fn put(&self, key: String, value: V, ttl: Duration) {
        static ORDER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let order = ORDER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut entries = self.lock();
        entries.insert(key, (Instant::now() + ttl, order, value));
        while entries.len() > self.capacity {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (_, order, _))| *order)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn forget(&self, matches: impl Fn(&str) -> bool) {
        self.lock().retain(|key, _| !matches(key));
    }
}

/// The signed-in login and its database id.
#[derive(Clone)]
pub(crate) struct Identity {
    pub login: String,
    pub account_id: String,
}

static IDENTITIES: LazyLock<Held<Identity>> = LazyLock::new(|| Held::new(64));
static REFUSED_REVIEWERS: LazyLock<Held<()>> = LazyLock::new(|| Held::new(512));
static REFUSED_CHECKS: LazyLock<Held<()>> = LazyLock::new(|| Held::new(512));
static COMMIT_STATS: LazyLock<Held<HashMap<String, Map<String, Value>>>> =
    LazyLock::new(|| Held::new(128));
static VALIDATORS: LazyLock<Held<(String, Value)>> = LazyLock::new(|| Held::new(512));

const TEN_MINUTES: Duration = Duration::from_secs(600);
const HOUR: Duration = Duration::from_secs(3600);

/// Tokens key caches only as hashes.
pub(crate) fn fingerprint(token: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    token.hash(&mut hasher);
    hasher.finish()
}

/// Runs two reads at once, as Node does.
fn both<A: Send, B: Send>(a: impl FnOnce() -> A + Send, b: impl FnOnce() -> B + Send) -> (A, B) {
    std::thread::scope(|scope| {
        let second = scope.spawn(b);
        let first = a();
        match second.join() {
            Ok(second) => (first, second),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

fn percent(text: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    // What `encodeURIComponent` leaves alone.
    const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    utf8_percent_encode(text, COMPONENT).to_string()
}

fn is_commit_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// GitHub's words for a GraphQL error, with the field it names.
fn said(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or_default();
    let path: Vec<String> = error["path"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|part| match part.as_str() {
            Some(text) => text.to_string(),
            None => part.to_string(),
        })
        .collect();
    if path.is_empty() {
        message.to_string()
    } else {
        format!("{message} (at {})", path.join("."))
    }
}

fn path_is(error: &Value, wanted: &[&str]) -> bool {
    error["path"].as_array().is_some_and(|path| {
        path.len() == wanted.len()
            && path.iter().zip(wanted).all(|(part, wanted)| match *wanted {
                "#" => part.is_u64(),
                wanted => part == wanted,
            })
    })
}

fn not_found_only(errors: &[Value]) -> bool {
    errors.iter().all(|error| {
        error["type"] == "NOT_FOUND"
            && error["path"].as_array().is_none_or(|path| {
                path.iter().skip(1).all(Value::is_number)
                    || (path.len() == 2
                        && path[0] == "repository"
                        && matches!(
                            path[1].as_str(),
                            Some("issue" | "pullRequest" | "issueOrPullRequest")
                        ))
            })
    })
}

fn access_hint(host: &str, held: Option<&Credential>) -> String {
    let account = held.and_then(|held| held.account.as_deref());
    let as_account = account.map_or(String::new(), |a| format!(" (account {a})"));
    match held.map(|held| held.source) {
        Some(Source::Gh) => {
            let login = account.map_or("the active gh account".to_string(), |a| {
                format!("the gh account {a}")
            });
            format!(
                "Ocean used {login} for {host}. If another account can see it, pick that account in {SETTINGS}."
            )
        }
        Some(Source::Settings) => format!(
            "Ocean used the token saved in Settings for {host}{as_account}. If another account can see it, replace the token in {SETTINGS}."
        ),
        Some(Source::Env) => format!(
            "Ocean used the server's environment token for {host}{as_account}, which outranks the account picked in {SETTINGS}. If another account can see it, change or unset that token."
        ),
        Some(Source::App) => format!(
            "Ocean used its Ocean for GitHub sign-in for {host}{as_account}, which reaches only repositories where the app is installed. Change how Ocean signs in under {SETTINGS}."
        ),
        None => {
            format!("If another GitHub account can see it, pick that account in {SETTINGS}.")
        }
    }
}

pub(crate) fn rest_messages(answer: &Answer) -> Vec<String> {
    let Some(body) = answer.json().filter(Value::is_object) else {
        return Vec::new();
    };
    let details = body["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|error| {
            if let Some(text) = error.as_str() {
                return Some(text.to_string());
            }
            if let Some(text) = error["message"].as_str() {
                return Some(text.to_string());
            }
            Some(format!(
                "{} {}",
                error["field"].as_str()?,
                error["code"].as_str()?
            ))
        });
    body["message"]
        .as_str()
        .map(str::to_string)
        .into_iter()
        .chain(details)
        .collect()
}

/// One repository on one host, as the account its rules name.
#[derive(Clone, Copy)]
pub(crate) struct Gh<'a> {
    pub state: &'a AppState,
    pub host: &'a str,
    /// `owner/name`.
    pub repository: &'a str,
    /// The page someone opened, which goes out during a rate-limit pause.
    pub urgent: bool,
}

/// A GraphQL answer that may hold errors beside its data.
struct Answered {
    data: Value,
    errors: Vec<Value>,
    held: Credential,
    at: Option<i64>,
}

impl Gh<'_> {
    fn parts(&self) -> (&str, &str) {
        let mut parts = self
            .repository
            .trim()
            .split('/')
            .filter(|p| !p.is_empty())
            .rev();
        let name = parts.next().unwrap_or_default();
        (parts.next().unwrap_or_default(), name)
    }

    fn path(&self, rest: &str) -> String {
        let (owner, name) = self.parts();
        format!("repos/{owner}/{name}/{rest}")
    }

    fn dot_com(&self) -> bool {
        self.host.eq_ignore_ascii_case("github.com")
    }

    fn refused(&self, error: ApiError) -> Failure {
        let host = self.host;
        match error {
            ApiError::Credential(CredentialError::CliMissing) => Failure::new(
                Reason::MissingTool,
                format!(
                    "No GitHub credential for {host}: set GH_TOKEN, or install the GitHub CLI and run `gh auth login`."
                ),
            ),
            ApiError::Credential(CredentialError::CliOutdated) => Failure::new(
                Reason::Failed,
                format!(
                    "The GitHub CLI on the server is too old to retrieve a credential for {host}. Update `gh` to 2.40.0 or newer and try again."
                ),
            ),
            ApiError::Credential(CredentialError::NotSignedIn) => Failure::new(
                Reason::Unauthenticated,
                format!("No GitHub credential for {host}: run `gh auth login --hostname {host}`."),
            ),
            ApiError::Credential(CredentialError::HostDisabled) => Failure::new(
                Reason::Unauthenticated,
                format!("GitHub host {host} is turned off in {SETTINGS}."),
            ),
            ApiError::Credential(CredentialError::CliFailed) => Failure::new(
                Reason::Failed,
                format!(
                    "The GitHub CLI could not hand over a credential for {host}. Check `gh auth status` on the server."
                ),
            ),
            ApiError::Credential(CredentialError::Unresolved(provider)) => Failure::new(
                Reason::Unauthenticated,
                format!(
                    "Could not read the credential from the secret provider \"{provider}\". Unlock or fix it in Settings, then try again."
                ),
            ),
            ApiError::Credential(CredentialError::Unavailable) => Failure::new(
                Reason::Failed,
                format!(
                    "The GitHub CLI did not hand over a credential for {host} within 10 seconds. The server may be overloaded; try again."
                ),
            ),
            ApiError::Unauthorized => Failure::new(
                Reason::Unauthenticated,
                format!(
                    "GitHub refused the credential for {host}. Run `gh auth login --hostname {host}` and retry."
                ),
            ),
            ApiError::RateLimited(retry_at) => Failure {
                retry_at,
                ..Failure::new(Reason::RateLimited, "GitHub API rate limit exceeded.")
            },
            ApiError::Paused(retry_at) => Failure {
                retry_at: Some(retry_at),
                ..Failure::new(
                    Reason::RateLimited,
                    format!(
                        "github requests to {host} are paused due to a rate limit. {}",
                        retry_hint(retry_at)
                    ),
                )
            },
            _ => Failure::new(Reason::Failed, format!("Could not reach GitHub at {host}.")),
        }
    }

    /// GitHub found nothing; `visible` when it read the repository and missed
    /// something in it, so the credential is not why.
    fn missing(&self, words: &[String], visible: bool, held: Option<&Credential>) -> Failure {
        let said = if words.is_empty() {
            String::new()
        } else {
            format!(" GitHub said: {}", words.join("; "))
        };
        if visible {
            return Failure::new(
                Reason::NotFound,
                format!("GitHub could not find the requested resource.{said}"),
            );
        }
        let hint = access_hint(self.host, held);
        Failure {
            access_hint: Some(hint.clone()),
            ..Failure::new(
                Reason::NotFound,
                format!(
                    "GitHub could not find the requested resource, or the credential cannot see it.{said} {hint} Until then Ocean's own features stay broken for this repository, even if gh in a shell works, so the user needs to know."
                ),
            )
        }
    }

    fn answered(&self, status: u16, words: &[String], types: &[Option<&str>]) -> Failure {
        let forbidden = status == 403
            || (types.contains(&Some("FORBIDDEN"))
                && types
                    .iter()
                    .all(|kind| matches!(kind, Some("FORBIDDEN" | "NOT_FOUND"))));
        let detail = if words.is_empty() {
            format!("GitHub returned HTTP {status}.")
        } else {
            format!("GitHub returned an error: {}", words.join("; "))
        };
        let reason = if forbidden {
            Reason::Forbidden
        } else {
            Reason::Failed
        };
        Failure {
            server_error: status >= 500,
            ..Failure::new(reason, detail)
        }
    }

    fn graphql_failure(&self, errors: &[Value], status: u16, held: &Credential) -> Failure {
        let words: Vec<String> = errors.iter().map(said).collect();
        if !errors.is_empty() && not_found_only(errors) {
            let visible = errors.iter().all(|error| {
                error["path"]
                    .as_array()
                    .is_some_and(|path| path.len() > 1 && path[0] == "repository")
            });
            return self.missing(&words, visible, Some(held));
        }
        let types: Vec<Option<&str>> = errors.iter().map(|e| e["type"].as_str()).collect();
        self.answered(status, &words, &types)
    }

    fn ask(&self, document: (&str, &str), variables: &Value, operation: &str) -> Read<Answered> {
        let github_client::Sent {
            mut body,
            status,
            at,
            held,
        } = github_client::query(
            self.state,
            self.host,
            Some(self.repository),
            self.urgent,
            document,
            variables,
        )
        .map_err(|error| self.refused(error))?;
        let errors = body["errors"].as_array().cloned().unwrap_or_default();
        if status == 404 {
            return Err(self.missing(&[], false, Some(&held)));
        }
        if !(200..300).contains(&status) && status != 403 {
            return Err(self.graphql_failure(&errors, status, &held));
        }
        let data = body["data"].take();
        if errors.is_empty() {
            if status == 403 {
                return Err(self.answered(status, &[], &[]));
            }
            // A batch is checked item by item by whoever sent it.
            if !data.is_object()
                || (!answer_shapes::batched(&data) && !answer_shapes::fits(document.0, &data))
            {
                return Err(Failure::unreadable(operation));
            }
        }
        Ok(Answered {
            data,
            errors,
            held,
            at,
        })
    }

    /// The `data` of a query GitHub answered without errors.
    pub fn graphql(
        &self,
        document: (&str, &str),
        variables: Value,
        operation: &str,
    ) -> Read<Value> {
        self.graphql_dated(document, variables, operation)
            .map(|(data, _)| data)
    }

    /// `graphql`, with when GitHub says it answered.
    pub fn graphql_dated(
        &self,
        document: (&str, &str),
        variables: Value,
        operation: &str,
    ) -> Read<(Value, Option<i64>)> {
        let answer = self.ask(document, &variables, operation)?;
        if !answer.errors.is_empty() {
            return Err(self.graphql_failure(&answer.errors, 200, &answer.held));
        }
        if !answer_shapes::fits(document.0, &answer.data) {
            return Err(Failure::unreadable(operation));
        }
        Ok((answer.data, answer.at))
    }

    /// GitHub named nothing where the query expected something.
    fn found(&self, value: Option<Value>) -> Read<Value> {
        value.ok_or_else(|| self.missing(&[], false, None))
    }

    fn fetch(&self, path: &str, accept: &str, limit: usize, etag: Option<&str>) -> Read<Answer> {
        let call = Call {
            accept,
            etag,
            limit,
            ..Call::get(path)
        };
        let (answer, held) =
            github_client::call(self.state, self.host, self.repository, self.urgent, call)
                .map_err(|error| self.refused(error))?;
        match answer.status {
            200..=299 => Ok(answer),
            304 if etag.is_some() => Ok(answer),
            404 => Err(self.missing(&[], false, Some(&held))),
            status => Err(self.answered(status, &rest_messages(&answer), &[])),
        }
    }

    /// A REST request whose status the caller reads.
    pub(crate) fn answer(&self, method: &str, path: &str, limit: usize) -> Read<Answer> {
        let call = Call {
            method,
            limit,
            ..Call::get(path)
        };
        github_client::call(self.state, self.host, self.repository, self.urgent, call)
            .map(|(answer, _)| answer)
            .map_err(|error| self.refused(error))
    }

    fn rest(&self, path: &str, limit: usize) -> Read<Answer> {
        self.fetch(path, "application/vnd.github+json", limit, None)
    }

    fn rest_json(&self, path: &str, operation: &str) -> Read<Value> {
        self.rest(path, JSON_LIMIT)?
            .json()
            .ok_or_else(|| Failure::unreadable(operation))
    }

    /// A polled read that costs nothing when GitHub says it has not changed.
    fn revalidated(
        &self,
        path: &str,
        operation: &str,
        decode: impl Fn(&Value) -> Option<Value>,
    ) -> Read<Value> {
        let held = github_client::credential(self.state, self.host, Some(self.repository), false)
            .map_err(|error| self.refused(error))?;
        let key = format!("{}\0{}\0{path}", fingerprint(&held.token), self.host);
        let previous = VALIDATORS.get(&key);
        let answer = self.fetch(
            path,
            "application/vnd.github+json",
            JSON_LIMIT,
            previous.as_ref().map(|(etag, _)| etag.as_str()),
        )?;
        if answer.status == 304
            && let Some((etag, value)) = previous
        {
            VALIDATORS.put(key, (etag, value.clone()), HOUR);
            return Ok(value);
        }
        let value = answer
            .json()
            .as_ref()
            .and_then(decode)
            .ok_or_else(|| Failure::unreadable(operation))?;
        if let Some(etag) = answer.header("etag").filter(|etag| !etag.trim().is_empty()) {
            VALIDATORS.put(key, (etag.trim().to_string(), value.clone()), HOUR);
        }
        Ok(value)
    }

    fn addressable(&self) -> Read<()> {
        let (owner, name) = self.parts();
        if owner.is_empty() || name.is_empty() {
            return Err(Failure::new(
                Reason::Failed,
                "A repository was named that GitHub cannot address.",
            ));
        }
        Ok(())
    }

    /// The variables that name this repository.
    fn variables(&self, extra: Value) -> Value {
        let (owner, name) = self.parts();
        let mut variables = json!({"owner": owner, "name": name});
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                variables[key] = value;
            }
        }
        variables
    }

    /// The account requests go out as.
    pub fn identity_key(&self) -> Read<(String, Credential)> {
        let held = github_client::credential(self.state, self.host, Some(self.repository), false)
            .map_err(|error| self.refused(error))?;
        Ok((format!("{}\0{}", self.host, fingerprint(&held.token)), held))
    }

    /// Whose rows these are, asked behind the page: during a rate-limit pause
    /// only an account already known is named.
    pub fn viewer(&self) -> Read<String> {
        let (key, held) = self.identity_key()?;
        if let Some(identity) = IDENTITIES.get(&key) {
            return Ok(identity.login);
        }
        if let Some(until) = github_client::paused(self.host, &held) {
            return Err(self.refused(ApiError::Paused(until)));
        }
        self.identity().map(|identity| identity.login)
    }

    pub fn identity(&self) -> Read<Identity> {
        let (key, _) = self.identity_key()?;
        if let Some(identity) = IDENTITIES.get(&key) {
            return Ok(identity);
        }
        let (answer, _) = github_client::call(
            self.state,
            self.host,
            self.repository,
            true,
            Call::get("user"),
        )
        .map_err(|error| self.refused(error))?;
        let user = match answer.status {
            200..=299 => answer.json().unwrap_or_default(),
            // A token that may not read the profile still names its login here.
            403 => {
                let data = self.graphql(
                    queries::ROUTING_IDENTITY_VIEWER,
                    json!({}),
                    "getRoutingIdentity",
                )?;
                json!({"login": data["viewer"]["login"], "id": data["viewer"]["databaseId"]})
            }
            status => return Err(self.answered(status, &rest_messages(&answer), &[])),
        };
        let identity = user["login"]
            .as_str()
            .map(str::trim)
            .filter(|login| !login.is_empty())
            .zip(user["id"].as_u64())
            .map(|(login, id)| Identity {
                login: login.to_string(),
                account_id: id.to_string(),
            })
            .ok_or_else(|| {
                Failure::new(
                    Reason::Failed,
                    "GitHub returned no login for the authenticated account.",
                )
            })?;
        IDENTITIES.put(key, identity.clone(), TEN_MINUTES);
        Ok(identity)
    }

    pub fn preview(&self, number: u64) -> Read<Value> {
        let data = self.graphql(
            queries::PULL_REQUEST_PREVIEW,
            self.variables(json!({"number": number})),
            "getPullRequestPreview",
        )?;
        let pr = &data["repository"]["pullRequest"];
        self.found(pr.is_object().then(|| pr_json::preview(pr)))
    }

    pub fn summary(&self, number: u64) -> Read<Value> {
        self.addressable()?;
        let document = if self.dot_com() {
            queries::PULL_REQUEST_SUMMARY_WITH_STACKS
        } else {
            queries::PULL_REQUEST_SUMMARY
        };
        let repository = pr_batch::read(self, document, number, "getPullRequestSummary")?;
        let pr = &repository["pullRequest"];
        if !pr.is_object() {
            return Err(self.missing(&[], !repository.is_null(), None));
        }
        Ok(pr_json::summary(pr))
    }

    pub fn stack(&self, number: u64, details: bool) -> Read<Value> {
        let decode = |raw: &Value| pr_json::stack(raw).ok();
        let found = self.revalidated(
            &self.path(&format!("stacks?pull_request={number}")),
            "getPullRequestStack",
            decode,
        );
        let stack = found.and_then(|stack| {
            if !details || stack.is_null() {
                return Ok(stack);
            }
            let path = self.path(&format!("stacks/{}", stack["number"]));
            let raw = self.rest_json(&path, "getPullRequestStack")?;
            pr_json::stack(&json!([raw])).map_err(|()| Failure::unreadable("getPullRequestStack"))
        });
        match stack {
            // Stacks are not offered here.
            Err(failure) if failure.reason == Reason::NotFound => Ok(Value::Null),
            other => other,
        }
    }

    fn core_query(&self, number: u64, detailed: bool, reviewers: u64) -> Read<Answered> {
        let host = self.host.to_lowercase();
        let mut variables = self.variables(json!({
            "number": number,
            "headRef": format!("refs/pull/{number}/head"),
            "required": self.dot_com(),
            "requestedReviewers": reviewers,
            "detailedChecks": detailed,
            "mergeQueue": host == "github.com" || host.ends_with(".ghe.com"),
        }));
        let document = if self.dot_com() {
            variables["branchRules"] = json!(true);
            queries::PULL_REQUEST_CORE
        } else {
            queries::PULL_REQUEST_CORE_ENTERPRISE
        };
        self.ask(document, &variables, "getPullRequestDetail")
    }

    /// The pull request itself, with what GitHub refused left out.
    fn core(&self, number: u64) -> Read<Value> {
        let held = github_client::credential(self.state, self.host, Some(self.repository), false)
            .map_err(|error| self.refused(error))?;
        let checks_key = format!(
            "{}\0{}\0{}",
            fingerprint(&held.token),
            self.host,
            self.repository.to_lowercase()
        );
        let reviewers_key = format!("{checks_key}\0{number}");
        let mut detailed = REFUSED_CHECKS.get(&checks_key).is_none();
        let mut reviewers = if REFUSED_REVIEWERS.get(&reviewers_key).is_some() {
            0
        } else {
            100
        };
        let missing_ref = |error: &Value| {
            error["type"] == "NOT_FOUND"
                && path_is(error, &["repository", "pullRequest", "baseRef", "compare"])
        };
        let refused_reviewer = |error: &Value| {
            error["type"] == "FORBIDDEN"
                && path_is(
                    error,
                    &[
                        "repository",
                        "pullRequest",
                        "reviewRequests",
                        "nodes",
                        "#",
                        "requestedReviewer",
                    ],
                )
        };
        let refused_check = |error: &Value| {
            const CONTEXTS: [&str; 8] = [
                "repository",
                "pullRequest",
                "commits",
                "nodes",
                "#",
                "commit",
                "statusCheckRollup",
                "contexts",
            ];
            error["type"] == "FORBIDDEN"
                && matches!(
                    error["message"].as_str(),
                    Some(
                        "Resource not accessible by personal access token"
                            | "Resource not accessible by integration"
                    )
                )
                && error["path"].as_array().is_some_and(|path| {
                    let mut wanted = CONTEXTS.to_vec();
                    if path.len() == 10 {
                        wanted.extend(["nodes", "#"]);
                    }
                    path_is(error, &wanted)
                })
        };
        let answer = loop {
            let answer = self.core_query(number, detailed, reviewers)?;
            let errors = &answer.errors;
            if errors.iter().all(missing_ref) {
                break answer;
            }
            if reviewers > 0 && errors.iter().all(|e| missing_ref(e) || refused_reviewer(e)) {
                REFUSED_REVIEWERS.put(reviewers_key.clone(), (), TEN_MINUTES);
                reviewers = 0;
                continue;
            }
            if detailed
                && errors.iter().any(refused_check)
                && errors
                    .iter()
                    .all(|e| refused_check(e) || refused_reviewer(e) || missing_ref(e))
            {
                REFUSED_CHECKS.put(checks_key.clone(), (), TEN_MINUTES);
                if errors.iter().any(refused_reviewer) {
                    REFUSED_REVIEWERS.put(reviewers_key.clone(), (), TEN_MINUTES);
                    reviewers = 0;
                }
                detailed = false;
                continue;
            }
            return Err(self.graphql_failure(errors, 200, &answer.held));
        };
        let data = answer.data;
        let mut core = self.found(pr_json::core(&data))?;
        if core["checksTruncated"] == true {
            self.all_checks(number, &data, &mut core)?;
        }
        let repository = &data["repository"];
        let pr = &repository["pullRequest"];
        if self.dot_com() {
            let capabilities = self.merge_capabilities(repository, pr)?;
            core["viewerAccess"]["mergeCapabilities"] = capabilities;
        }
        Ok(core)
    }

    fn all_checks(&self, number: u64, data: &Value, core: &mut Value) -> Read<()> {
        let Some((head, mut contexts, mut after)) = pr_json::check_page(data) else {
            return Ok(());
        };
        let started = after.is_some();
        let mut truncated = false;
        for _ in 1..10 {
            let Some(cursor) = after.clone() else {
                break;
            };
            let page = self.graphql(
                queries::PULL_REQUEST_CHECK_CONTEXTS,
                self.variables(
                    json!({"number": number, "required": self.dot_com(), "after": cursor}),
                ),
                "getPullRequestDetail",
            )?;
            let next = pr_json::check_page(&page).filter(|next| next.0 == head);
            let Some((_, more, next)) = next else {
                return Err(Failure::unreadable("getPullRequestDetail"));
            };
            if next.as_ref() == Some(&cursor) {
                truncated = true;
                break;
            }
            contexts.extend(more);
            after = next;
        }
        core["checks"] = json!(pr_json::checks(&contexts));
        core["checksState"] = pr_json::rollup_state(&contexts);
        core["checksTruncated"] = json!(truncated || !started || after.is_some());
        Ok(())
    }

    /// The merge methods the base branch's rules leave.
    fn merge_capabilities(&self, repository: &Value, pr: &Value) -> Read<Value> {
        let base = pr["baseRefName"].as_str().unwrap_or_default();
        let branch = pr["stack"]["baseRefName"].as_str().unwrap_or(base);
        let at_hand = (branch == base).then(|| (repository.clone(), pr["baseRef"].clone()));
        self.branch_merge_capabilities(branch, at_hand)
    }

    /// `at_hand` is the repository and the branch's rules, when already read.
    fn branch_merge_capabilities(
        &self,
        branch: &str,
        at_hand: Option<(Value, Value)>,
    ) -> Read<Value> {
        let page = |after: Option<&str>| {
            let data = self.graphql(
                queries::PULL_REQUEST_BASE_MERGE_RULES,
                self.variables(json!({"ref": format!("refs/heads/{branch}"), "after": after})),
                "getPullRequestDetail",
            )?;
            let repository = &data["repository"];
            self.found(repository.is_object().then(|| repository.clone()))
        };
        let (first, reference) = match at_hand {
            Some(found) => found,
            None => {
                let first = page(None)?;
                let reference = first["ref"].clone();
                (first, reference)
            }
        };
        let mut capabilities = pr_json::merge_capabilities(&first);
        if reference["refUpdateRule"]["requiresLinearHistory"] == true {
            capabilities["merge"] = json!(false);
        }
        let mut rules = reference["rules"].clone();
        let mut seen = Vec::new();
        while rules.is_object() {
            pr_json::apply_merge_rules(&mut capabilities, &rules);
            if rules["pageInfo"]["hasNextPage"] != true {
                break;
            }
            let after = rules["pageInfo"]["endCursor"].as_str().map(str::to_string);
            let Some(after) = after.filter(|after| !seen.contains(after)) else {
                return Err(Failure::unreadable("getPullRequestDetail"));
            };
            let next = page(Some(&after))?;
            seen.push(after);
            rules = next["ref"]["rules"].clone();
            self.found(rules.is_object().then(|| rules.clone()))?;
        }
        Ok(capabilities)
    }

    /// Workflow runs on the head that wait for a maintainer.
    fn approvals(&self, number: u64, core: &Value) -> Read<Vec<Value>> {
        let failed = || Failure::unreadable("listWorkflowRunsRequiringApproval");
        let sha = core["headSha"].as_str().unwrap_or_default();
        let branch = core["headBranch"].as_str().unwrap_or_default();
        let cross = core["isCrossRepository"] == true;
        let owner = core["headRepositoryOwner"].as_str().unwrap_or_default();
        let mut runs: Vec<Value> = Vec::new();
        let mut page = 1;
        while runs.len() <= 1_000 {
            let path = self.path(&format!(
                "actions/runs?head_sha={}&branch={}&event=pull_request&status=action_required&per_page=100&page={page}",
                percent(sha),
                percent(branch)
            ));
            let read = self.rest_json(&path, "listWorkflowRunsRequiringApproval")?;
            let found = read["workflow_runs"]
                .as_array()
                .filter(|_| answer_shapes::fits("WorkflowRuns", &read))
                .ok_or_else(failed)?;
            let count = found.len();
            runs.extend(found.iter().cloned());
            if count < 100 {
                break;
            }
            page += 1;
        }
        let refused = |detail: String| Failure::new(Reason::Failed, detail);
        if runs.len() > 1_000 {
            return Err(refused(
                "GitHub returned more than 1000 workflow runs awaiting approval.".into(),
            ));
        }
        let numbers = |run: &Value| -> Vec<u64> {
            run["pull_requests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|pr| pr["number"].as_u64())
                .collect()
        };
        if !cross && runs.iter().any(|run| numbers(run).is_empty()) {
            return Err(failed());
        }
        let candidates: Vec<Value> = runs
            .into_iter()
            .filter(|run| {
                let named = numbers(run);
                if named.is_empty() {
                    cross
                } else {
                    named.contains(&number)
                }
            })
            .collect();
        if candidates.is_empty() {
            return Ok(candidates);
        }
        // The head must name this pull request and no other.
        let mut heads: Vec<Value> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut variables = self.variables(json!({"head": branch}));
            if let Some(after) = &after {
                variables["after"] = json!(after);
            }
            let data = self.graphql(
                queries::PULL_REQUEST_HEADS,
                variables,
                "listWorkflowRunsRequiringApproval",
            )?;
            let connection = &data["repository"]["pullRequests"];
            heads.extend(pr_json::nodes(connection));
            let next = pr_json::next_cursor(&connection["pageInfo"]);
            if next.is_none() || heads.len() > 1_000 {
                break;
            }
            if next == after {
                return Err(failed());
            }
            after = next;
        }
        let exact: Vec<&Value> = heads
            .iter()
            .filter(|head| {
                head["headRefOid"] == sha
                    && head["isCrossRepository"] == cross
                    && head["headRepositoryOwner"]["login"]
                        .as_str()
                        .is_some_and(|login| login.trim().eq_ignore_ascii_case(owner))
            })
            .collect();
        if heads.len() > 1_000 {
            return Err(refused(
                "GitHub returned more than 1000 pull requests for this head branch.".into(),
            ));
        }
        if exact.len() != 1 || exact[0]["number"] != number {
            return Err(refused(format!(
                "The head revision matched {} pull requests instead of uniquely matching #{number}.",
                exact.len()
            )));
        }
        Ok(candidates)
    }

    fn unfinished_runs(&self, sha: &str) -> Read<Value> {
        let path = self.path(&format!(
            "actions/runs?head_sha={}&per_page=100",
            percent(sha)
        ));
        self.revalidated(&path, "listUnfinishedWorkflowRuns", |raw| {
            let runs = raw["workflow_runs"]
                .as_array()
                .filter(|_| answer_shapes::fits("WorkflowRuns", raw))?;
            let unfinished = runs.iter().filter(|run| {
                matches!(
                    run["status"].as_str(),
                    Some("requested" | "queued" | "pending" | "waiting" | "in_progress")
                )
            });
            Some(json!(unfinished.cloned().collect::<Vec<_>>()))
        })
    }

    /// The pull request with every check, approvals and unfinished runs included.
    pub fn checked(&self, number: u64) -> Read<Value> {
        let mut core = self.core(number)?;
        let open = core["state"] == "open";
        let sha = core["headSha"].as_str().map(str::to_string);
        let known = sha.is_some() && core["headRepositoryOwner"].is_string();
        let (approvals, unfinished) = both(
            || {
                (open && known)
                    .then(|| self.approvals(number, &core))
                    .transpose()
            },
            || match &sha {
                Some(sha) if open => self.unfinished_runs(sha),
                _ => Ok(json!([])),
            },
        );
        let (approvals, unavailable) = match approvals {
            Ok(Some(runs)) => (runs, false),
            Ok(None) => (Vec::new(), open),
            Err(failure) if failure.reason == Reason::RateLimited => return Err(failure),
            Err(_) => (Vec::new(), true),
        };
        let unfinished = match unfinished {
            Ok(runs) => runs.as_array().cloned().unwrap_or_default(),
            Err(failure) if failure.reason == Reason::RateLimited => return Err(failure),
            Err(_) => Vec::new(),
        };
        let checks = core["checks"].as_array().cloned().unwrap_or_default();
        core["checks"] = json!(with_approvals(
            with_unfinished(checks, &unfinished),
            &approvals,
            unavailable
        ));
        if !unavailable {
            core["workflowApprovalsRequired"] = json!(approvals.len());
        }
        core["author"] = with_avatar(&core["author"], &pr_json::Actors::default(), self.host);
        Ok(core)
    }

    /// The pull request as `detail` answers it, without what the server adds.
    pub fn detail(&self, number: u64) -> Read<Value> {
        let mut found = self.checked(number)?;
        let mut reviewers: Vec<Value> = found["reviewRequestLogins"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|login| json!({"login": login, "name": null, "avatarUrl": null}))
            .collect();
        reviewers.extend(
            found["reviewRequestTeams"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        );
        let access = found["viewerAccess"].clone();
        let comparison = found["comparison"].clone();
        let behind = comparison["behindBy"].as_u64();
        found["reviewers"] = json!(reviewers);
        found["mergeCapabilities"] = access["mergeCapabilities"].clone();
        let mut permissions = viewer_permissions(&access, comparison["viewerCanUpdate"] == true);
        permissions["maintainerEdits"] = found["canEditMaintainerEdits"].clone();
        found["viewerPermissions"] = permissions;
        found["baseComparison"] = json!(match behind {
            None => "unknown",
            Some(0) => "up-to-date",
            Some(_) => "behind",
        });
        if let Some(behind) = behind {
            found["behindBy"] = json!(behind);
        }
        Ok(found)
    }

    /// The conversation, its review threads and the commits.
    pub fn activity(&self, number: u64) -> Read<Value> {
        let (conversation, threads) = both(|| self.conversation(number), || self.threads(number));
        let conversation = conversation?;
        let threads = match threads {
            Ok(threads) => threads,
            Err(failure) if failure.reason == Reason::RateLimited => return Err(failure),
            Err(_) => Threads {
                truncated: true,
                unread: true,
                ..Threads::default()
            },
        };
        let avatar = |raw: &Value| with_avatar(raw, &threads.actors, self.host);
        let commits: Vec<Value> = conversation
            .commits
            .into_iter()
            .map(|mut commit| {
                let authors: Vec<Value> = commit["authors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(avatar)
                    .collect();
                commit["authors"] = json!(authors);
                commit
            })
            .collect();
        let thread_comments = threads.thread_comments();
        let mut comments: Vec<Value> = conversation
            .remarks
            .iter()
            .chain(&thread_comments)
            .map(|comment| {
                let mut comment = comment.clone();
                let id = comment["id"].as_str().unwrap_or_default().to_string();
                comment["body"] = pr_json::review_body(&comment, &threads.dismissals);
                comment["author"] = avatar(&comment["author"]);
                if let Some(reactions) = threads.reactions_by_id.get(&id) {
                    comment["reactions"] = json!(reactions);
                } else if comment["reactions"].is_null() {
                    comment["reactions"] = json!([]);
                }
                if let Some(edited) = threads.edited.get(&id) {
                    comment["editedAt"] = json!(edited);
                }
                comment
            })
            .collect();
        pr_json::sort_by_created(&mut comments);
        let review_threads: Vec<Value> = threads
            .threads
            .iter()
            .map(|entry| {
                let mut thread = entry.thread.clone();
                thread["commentCount"] = json!(entry.count);
                if let Some(cursor) = &entry.next_comments {
                    thread["nextCommentsCursor"] = json!(cursor);
                }
                if let Some(comments) = thread["comments"].as_array_mut() {
                    for comment in comments {
                        let id = comment["id"].as_str().unwrap_or_default();
                        if let Some(reactions) = threads.reactions_by_id.get(id) {
                            comment["reactions"] = json!(reactions);
                        }
                        comment["author"] = avatar(&comment["author"]);
                    }
                }
                thread
            })
            .collect();
        let count: u64 = threads.threads.iter().map(|entry| entry.count).sum();
        let truncated = threads.truncated
            || threads
                .threads
                .iter()
                .any(|entry| entry.next_comments.is_some());
        let mut activity = json!({
            "author": avatar(&conversation.author),
            "reviewers": threads.reviewers,
            "reactions": threads.reactions,
            "commits": commits,
            "commentCount": conversation.remarks.len() as u64 + count,
            "comments": comments,
            "commentsTruncated": conversation.truncated || truncated,
            "reviewThreadsTruncated": threads.truncated,
            "reviewThreads": review_threads,
        });
        if threads.unread {
            activity["reviewThreadsTruncated"] = json!(true);
        }
        Ok(activity)
    }

    fn conversation(&self, number: u64) -> Read<Conversation> {
        let mut found = Conversation::default();
        let (mut comments_after, mut reviews_after) = (None::<String>, None::<String>);
        let (mut with_comments, mut with_reviews) = (true, true);
        let mut non_merge = Vec::new();
        for page in 0..10 {
            if page > 0 && !with_comments && !with_reviews {
                break;
            }
            let data = self.graphql(
                queries::PULL_REQUEST_ACTIVITY,
                self.variables(json!({
                    "number": number,
                    "head": page == 0,
                    "withComments": with_comments,
                    "commentsAfter": comments_after,
                    "withReviews": with_reviews,
                    "reviewsAfter": reviews_after,
                })),
                "getPullRequestActivity",
            )?;
            let pr = data["repository"]["pullRequest"].clone();
            let pr = self.found(pr.is_object().then_some(pr))?;
            if page == 0 {
                found.author = pr_json::actor(&pr["author"]);
                (found.commits, non_merge) = pr_json::activity_commits(&pr);
            }
            found.remarks.extend(pr_json::remarks(
                &pr_json::nodes(&pr["comments"]),
                &pr_json::nodes(&pr["reviews"]),
            ));
            comments_after = pr_json::next_cursor(&pr["comments"]["pageInfo"]);
            reviews_after = pr_json::next_cursor(&pr["reviews"]["pageInfo"]);
            with_comments &= comments_after.is_some();
            with_reviews &= reviews_after.is_some();
        }
        found.truncated = comments_after.is_some() || reviews_after.is_some();
        pr_json::sort_by_created(&mut found.remarks);
        if non_merge.is_empty() {
            return Ok(found);
        }
        let ids = Value::Array(non_merge.clone()).to_string();
        let key = format!("{}\0{ids}", self.host);
        let stats = match COMMIT_STATS.get(&key) {
            Some(stats) => stats,
            None => match self.graphql(
                queries::PULL_REQUEST_COMMIT_STATS,
                json!({"ids": non_merge}),
                "getPullRequestActivity",
            ) {
                Ok(data) => {
                    let stats = pr_json::commit_stats(&data);
                    let counted = stats.values().filter(|s| s.contains_key("changedFiles"));
                    if counted.count() == non_merge.len() {
                        COMMIT_STATS.put(key, stats.clone(), HOUR);
                    }
                    stats
                }
                Err(_) => HashMap::new(),
            },
        };
        for commit in &mut found.commits {
            let oid = commit["oid"].as_str().unwrap_or_default();
            if let Some(stats) = stats.get(oid) {
                for (name, value) in stats {
                    commit[name] = value.clone();
                }
            }
        }
        Ok(found)
    }

    fn threads(&self, number: u64) -> Read<Threads> {
        const OPERATION: &str = "listReviewThreadComments";
        let held = github_client::credential(self.state, self.host, Some(self.repository), false)
            .map_err(|error| self.refused(error))?;
        let key = format!(
            "{}\0{}\0{}\0{number}",
            fingerprint(&held.token),
            self.host,
            self.repository.to_lowercase()
        );
        let mut reviewers_wanted = if REFUSED_REVIEWERS.get(&key).is_some() {
            0
        } else {
            50
        };
        let data = loop {
            let variables =
                self.variables(json!({"number": number, "requestedReviewers": reviewers_wanted}));
            let answer = self.ask(queries::REVIEW_THREADS, &variables, OPERATION)?;
            if answer.errors.is_empty() {
                break answer.data;
            }
            let refused = answer.errors.iter().all(|error| {
                error["type"] == "FORBIDDEN"
                    && path_is(
                        error,
                        &[
                            "repository",
                            "pullRequest",
                            "reviewRequests",
                            "nodes",
                            "#",
                            "requestedReviewer",
                        ],
                    )
            });
            if refused && reviewers_wanted > 0 {
                REFUSED_REVIEWERS.put(key.clone(), (), TEN_MINUTES);
                reviewers_wanted = 0;
                continue;
            }
            return Err(self.graphql_failure(&answer.errors, 200, &answer.held));
        };
        let pr = data["repository"]["pullRequest"].clone();
        let pr = self.found(pr.is_object().then_some(pr))?;
        let viewer = data["viewer"]["login"]
            .as_str()
            .map(str::trim)
            .filter(|login| !login.is_empty());
        let first = pr_json::thread_page(&pr["reviewThreads"], viewer);
        let mut found = Threads::default();

        let requested: Vec<Value> = pr_json::nodes(&pr["reviewRequests"])
            .iter()
            .map(|node| node["requestedReviewer"].clone())
            .collect();
        let latest: Vec<Value> = pr_json::nodes(&pr["latestReviews"])
            .iter()
            .filter(|node| node["isMinimized"] != true)
            .map(|node| node["author"].clone())
            .collect();
        let comments = pr_json::nodes(&pr["comments"]);
        let reviews = pr_json::nodes(&pr["reviews"]);
        found.actors.learn(
            std::iter::once(&pr["author"])
                .chain(comments.iter().map(|node| &node["author"]))
                .chain(reviews.iter().map(|node| &node["author"]))
                .chain(&requested)
                .chain(&latest)
                .chain(&first.authors),
        );
        for raw in requested.iter().chain(&latest) {
            let actor = match pr_json::actor(raw) {
                Value::Null => pr_json::requested_team(raw),
                actor => actor,
            };
            if !actor.is_null() && !found.reviewers.iter().any(|r| r["login"] == actor["login"]) {
                found.reviewers.push(actor);
            }
        }
        for node in comments.iter().chain(&reviews) {
            let Some(id) = node["id"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            if let Some(edited) = node["lastEditedAt"]
                .as_str()
                .filter(|at| !at.trim().is_empty())
            {
                found
                    .edited
                    .insert(id.to_string(), edited.trim().to_string());
            }
            let reactions = pr_json::reactions(&node["reactionGroups"], viewer);
            if !reactions.is_empty() {
                found.reactions_by_id.insert(id.to_string(), reactions);
            }
        }
        found.reactions = pr_json::reactions(&pr["reactionGroups"], viewer);
        pr_json::dismissals(&pr["reviewDismissals"], &mut found.dismissals);
        let mut dismissal = pr_json::next_cursor(&pr["reviewDismissals"]["pageInfo"]);

        found.threads = first.threads;
        let mut cursor = first.next;
        let mut page = 1;
        while let Some(after) = cursor.clone().filter(|_| page < 10) {
            let data = self.graphql(
                queries::REVIEW_THREAD_PAGES,
                self.variables(json!({"number": number, "after": after})),
                OPERATION,
            )?;
            let threads = &data["repository"]["pullRequest"]["reviewThreads"];
            self.found(threads.is_object().then(|| threads.clone()))?;
            let later = pr_json::thread_page(threads, data["viewer"]["login"].as_str());
            found.actors.learn(&later.authors);
            found.threads.extend(later.threads);
            cursor = later.next;
            page += 1;
        }
        found.truncated = cursor.is_some();

        let mut seen = Vec::new();
        while let Some(after) = dismissal
            .clone()
            .filter(|a| seen.len() < 10 && !seen.contains(a))
        {
            seen.push(after.clone());
            let data = self.graphql(
                queries::REVIEW_DISMISSALS,
                self.variables(json!({"number": number, "after": after})),
                OPERATION,
            )?;
            let items = &data["repository"]["pullRequest"]["timelineItems"];
            self.found(items.is_object().then(|| items.clone()))?;
            pr_json::dismissals(items, &mut found.dismissals);
            dismissal = pr_json::next_cursor(&items["pageInfo"]);
        }

        // Names come only for the reactions somebody else is behind.
        let thread_reactions = found.threads.iter().flat_map(|entry| {
            entry.thread["comments"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|comment| (comment["id"].clone(), comment["reactions"].clone()))
        });
        let mut unnamed: Vec<Value> = thread_reactions
            .filter(|(_, reactions)| pr_json::has_reactors_to_name(reactions))
            .map(|(id, _)| id)
            .collect();
        let mut remarks: Vec<&String> = found
            .reactions_by_id
            .iter()
            .filter(|(_, reactions)| pr_json::has_reactors_to_name(&json!(reactions)))
            .map(|(id, _)| id)
            .collect();
        remarks.sort();
        unnamed.extend(remarks.into_iter().map(|id| json!(id)));
        let mut named = Vec::new();
        for ids in unnamed.chunks(100) {
            // A partial answer names what it can.
            let Ok(answer) = self.ask(queries::REACTOR_NAMES, &json!({"ids": ids}), OPERATION)
            else {
                continue;
            };
            let viewer = answer.data["viewer"]["login"].as_str().map(str::trim);
            for node in answer.data["nodes"].as_array().into_iter().flatten() {
                if let (Some(id), Some(groups)) = (
                    node["id"].as_str(),
                    node.get("reactionGroups").filter(|g| !g.is_null()),
                ) {
                    named.push((id.to_string(), pr_json::reactions(groups, viewer)));
                }
            }
        }
        found.reactions_by_id.extend(named);
        Ok(found)
    }

    /// What a change on the host moves, asked for with other watches'
    /// (`getPullRequestWatchFingerprint`); nothing for one not found.
    pub fn watch_fingerprint(&self, number: u64) -> Read<Option<(String, String)>> {
        const OPERATION: &str = "getPullRequestWatchFingerprint";
        let repository = match pr_batch::read(
            self,
            queries::PULL_REQUEST_WATCH_FINGERPRINT,
            number,
            OPERATION,
        ) {
            Ok(repository) => repository,
            Err(failure) if failure.reason == Reason::NotFound => return Ok(None),
            Err(failure) => return Err(failure),
        };
        let pr = &repository["pullRequest"];
        if !pr.is_object() {
            return Ok(None);
        }
        let contexts = &pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"];
        let status = json!([
            pr["state"],
            pr["mergeable"],
            pr["headRefOid"],
            contexts["checkRunCountsByState"],
            contexts["statusContextCountsByState"],
            pr["mergeQueueRemovals"]["filteredCount"],
        ]);
        let edited = |connection: &Value| {
            connection["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|node| node["lastEditedAt"].as_str())
                .max()
                .map(String::from)
        };
        let remarks = json!([
            pr["comments"]["totalCount"],
            edited(&pr["comments"]),
            pr["reviews"]["totalCount"],
            edited(&pr["reviews"]),
            pr["reviewThreads"]["totalCount"],
        ]);
        Ok(Some((status.to_string(), remarks.to_string())))
    }

    /// The remarks and threads in one request a page, as agents and watches
    /// read them (`getPullRequestConversation`), from `cursor` on.
    pub fn conversation_remarks(&self, number: u64, cursor: Option<&Value>) -> Read<Value> {
        const OPERATION: &str = "getPullRequestConversation";
        let text = |value: &Value| value.as_str().map(String::from);
        let mut comments_after = cursor.and_then(|c| text(&c["commentsAfter"]));
        let mut reviews_after = cursor.and_then(|c| text(&c["reviewsAfter"]));
        let (mut threads_after, mut dismissals_after) = (None::<String>, None::<String>);
        let mut seen: [Vec<String>; 4] = Default::default();
        for (place, held) in [&comments_after, &reviews_after].into_iter().enumerate() {
            seen[place].extend(held.clone());
        }
        let mut read_at = None;
        let mut remarks: Vec<Value> = Vec::new();
        let mut threads: Vec<pr_json::Thread> = Vec::new();
        let mut dismissals = HashMap::new();
        for page in 0..10 {
            let initial = page == 0 && cursor.is_none();
            let (data, date) = self.graphql_dated(
                queries::PULL_REQUEST_CONVERSATION,
                self.variables(json!({
                    "number": number,
                    "withComments": initial || comments_after.is_some(),
                    "commentsAfter": comments_after,
                    "withReviews": initial || reviews_after.is_some(),
                    "reviewsAfter": reviews_after,
                    "withThreads": initial || threads_after.is_some(),
                    "threadsAfter": threads_after,
                    "withDismissals": initial
                        || (page == 0 && reviews_after.is_some())
                        || dismissals_after.is_some(),
                    "dismissalsAfter": dismissals_after,
                })),
                OPERATION,
            )?;
            if initial {
                read_at = date;
            }
            let pr = data["repository"]["pullRequest"].clone();
            let pr = self.found(pr.is_object().then_some(pr))?;
            remarks.extend(pr_json::remarks(
                &pr_json::nodes(&pr["comments"]),
                &pr_json::nodes(&pr["reviews"]),
            ));
            if pr["reviewThreads"].is_object() {
                threads.extend(pr_json::thread_page(&pr["reviewThreads"], None).threads);
            }
            pr_json::dismissals(&pr["reviewDismissals"], &mut dismissals);
            let connections = ["comments", "reviews", "reviewThreads", "reviewDismissals"];
            let cursors: Vec<Option<String>> = connections
                .iter()
                .map(|name| pr_json::next_cursor(&pr[*name]["pageInfo"]))
                .collect();
            for (place, name) in connections.iter().enumerate() {
                let more = pr[*name]["pageInfo"]["hasNextPage"] == true;
                let repeated = cursors[place]
                    .as_ref()
                    .is_some_and(|next| seen[place].contains(next));
                if (more && cursors[place].is_none()) || repeated {
                    return Err(Failure::new(Reason::Failed, "Invalid conversation cursor."));
                }
                seen[place].extend(cursors[place].clone());
            }
            comments_after.clone_from(&cursors[0]);
            reviews_after.clone_from(&cursors[1]);
            threads_after.clone_from(&cursors[2]);
            dismissals_after.clone_from(&cursors[3]);
            if cursors.iter().all(Option::is_none) {
                break;
            }
        }
        let top = comments_after.is_some() || reviews_after.is_some();
        let count = remarks.len() as u64 + threads.iter().map(|t| t.count).sum::<u64>();
        let truncated =
            top || threads_after.is_some() || threads.iter().any(|t| t.next_comments.is_some());
        let review_threads: Vec<Value> = threads
            .iter()
            .map(|entry| {
                let mut thread = entry.thread.clone();
                thread["commentCount"] = json!(entry.count);
                if let Some(cursor) = &entry.next_comments {
                    thread["nextCommentsCursor"] = json!(cursor);
                }
                thread
            })
            .collect();
        for remark in &mut remarks {
            remark["body"] = pr_json::review_body(remark, &dismissals);
        }
        let held = Threads {
            threads,
            ..Threads::default()
        };
        remarks.extend(held.thread_comments());
        pr_json::sort_by_created(&mut remarks);
        let mut conversation = json!({
            "comments": remarks,
            "commentCount": count,
            "commentsTruncated": truncated,
            "reviewThreads": review_threads,
            "reviewThreadsTruncated": threads_after.is_some(),
        });
        if let Some(at) = read_at {
            conversation["remarksReadAt"] = json!(at);
        }
        if top {
            conversation["nextRemarks"] =
                json!({"commentsAfter": comments_after, "reviewsAfter": reviews_after});
        }
        Ok(conversation)
    }

    pub fn thread_comments(&self, number: u64, thread: &str, cursor: &str) -> Read<Value> {
        self.thread_page(queries::REVIEW_THREAD_COMMENTS, number, thread, cursor)
    }

    /// The same comments as a watch reads them, without the reader's own state.
    pub fn conversation_thread_comments(
        &self,
        number: u64,
        thread: &str,
        cursor: &str,
    ) -> Read<Value> {
        self.thread_page(
            queries::CONVERSATION_THREAD_COMMENTS,
            number,
            thread,
            cursor,
        )
    }

    fn thread_page(
        &self,
        document: (&str, &str),
        number: u64,
        thread: &str,
        cursor: &str,
    ) -> Read<Value> {
        let data = self.graphql(
            document,
            self.variables(json!({"number": number, "threadId": thread, "after": cursor})),
            "getReviewThreadComments",
        )?;
        let (belongs, page) = pr_json::thread_comments(&data);
        if !belongs {
            return Err(Failure::new(
                Reason::Failed,
                "The named subject did not belong to the named pull request.",
            ));
        }
        Ok(page)
    }

    /// What this account may do, from the light read.
    pub fn permissions(&self, number: u64) -> Read<Value> {
        let data = self.graphql(
            queries::VIEWER_PERMISSIONS,
            self.variables(json!({"number": number})),
            "getViewerAccess",
        )?;
        let access = self.found(pr_json::viewer_access(&data))?;
        let mut permissions = viewer_permissions(&access, false);
        if access["headSha"].is_string() {
            permissions["headSha"] = access["headSha"].clone();
        }
        Ok(permissions)
    }

    /// What this account may do, from the whole pull request, which also says
    /// whether the branch can be updated.
    pub fn permissions_with_branch(&self, number: u64) -> Read<Value> {
        match self.core(number) {
            Ok(core) => {
                let update =
                    core["state"] == "open" && core["comparison"]["viewerCanUpdate"] == true;
                let mut permissions = viewer_permissions(&core["viewerAccess"], update);
                permissions["headSha"] = core["headSha"].clone();
                Ok(permissions)
            }
            Err(failure) if failure.reason == Reason::RateLimited => Err(failure),
            Err(_) => self.permissions(number),
        }
    }

    pub fn reviewer_candidates(&self, number: u64, query: Option<&str>) -> Read<Value> {
        let data = self.graphql(
            queries::REVIEWER_CANDIDATES,
            self.variables(json!({"number": number, "query": query})),
            "listReviewerCandidates",
        )?;
        self.found(pr_json::reviewer_candidates(&data, query))
    }

    pub fn label_candidates(&self, number: u64) -> Read<Value> {
        let data = self.graphql(
            queries::LABEL_CANDIDATES,
            self.variables(json!({"number": number})),
            "listLabelCandidates",
        )?;
        self.found(pr_json::label_candidates(&data))
    }

    pub fn labels(&self, query: Option<&str>) -> Read<pr_json::Options> {
        let data = self.graphql(
            queries::REPOSITORY_LABELS,
            self.variables(json!({"query": query})),
            "listRepositoryLabels",
        )?;
        pr_json::repository_labels(&data).ok_or_else(|| self.missing(&[], false, None))
    }

    pub fn authors(&self, query: Option<&str>) -> Read<pr_json::Options> {
        let data = self.graphql(
            queries::REPOSITORY_AUTHORS,
            self.variables(json!({"query": query})),
            "searchRepositoryAuthors",
        )?;
        pr_json::repository_authors(&data).ok_or_else(|| self.missing(&[], false, None))
    }

    pub fn references(&self, query: Option<&str>) -> Read<pr_json::Options> {
        let text = query.unwrap_or_default();
        let number = if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
            text.parse::<i32>().unwrap_or(0)
        } else {
            0
        };
        let trimmed = text.trim();
        let titled = (!trimmed.is_empty() && !trimmed.bytes().all(|b| b.is_ascii_digit()))
            .then(|| format!("in:title {}", search_phrase(trimmed)));
        let q = [
            Some(format!("repo:{}", self.repository)),
            titled,
            Some("sort:updated-desc".to_string()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        let search = |lookup: bool| {
            let variables = self.variables(json!({"q": q,
                "number": if lookup { number } else { 0 }, "exact": lookup}));
            self.graphql(
                queries::REPOSITORY_REFERENCES,
                variables,
                "searchRepositoryReferences",
            )
        };
        let exact = number > 0;
        let data = match search(exact) {
            // The number names nothing; the titles may still.
            Err(failure) if exact && failure.reason == Reason::NotFound => search(false)?,
            other => other?,
        };
        Ok(pr_json::repository_references(&data))
    }

    fn file_pages(
        &self,
        number: u64,
        document: (&str, &str),
        operation: &str,
        page: fn(&Value) -> (Vec<Value>, Option<String>),
    ) -> Read<(Vec<Value>, bool)> {
        let mut files = Vec::new();
        let mut after: Option<String> = None;
        for read in 0..5 {
            let mut variables = self.variables(json!({"number": number}));
            if let Some(after) = &after {
                variables["after"] = json!(after);
            }
            let data = self.graphql(document, variables, operation)?;
            let (found, next) = page(&data);
            files.extend(found);
            if next.is_none() {
                return Ok((files, false));
            }
            if next == after || read == 4 {
                break;
            }
            after = next;
        }
        Ok((files, true))
    }

    pub fn files_viewed(&self, number: u64) -> Read<Value> {
        let (files, truncated) = self.file_pages(
            number,
            queries::PULL_REQUEST_FILES_VIEWED,
            "getPullRequestFilesViewed",
            pr_json::files_viewed_page,
        )?;
        Ok(json!({"files": files, "truncated": truncated}))
    }

    pub fn change_breakdown(&self, number: u64) -> Read<Value> {
        let (files, truncated) = self.file_pages(
            number,
            queries::PULL_REQUEST_FILE_STATS,
            "getPullRequestFileStats",
            pr_json::file_stats_page,
        )?;
        Ok(if truncated {
            Value::Null
        } else {
            pr_json::change_breakdown(&files)
        })
    }

    pub fn artifacts(&self, number: u64, page: u64, sha: Option<&str>) -> Read<Value> {
        const OPERATION: &str = "getPullRequestArtifacts";
        let commit = sha.map_or(String::new(), |sha| format!("&commit_oid={}", percent(sha)));
        let path = self.path(&format!(
            "pulls/{number}/artifacts?per_page=5&page={page}{commit}"
        ));
        let answer = self.rest(&path, ARTIFACT_PAGE_LIMIT)?;
        let rows = answer
            .json()
            .ok_or_else(|| Failure::unreadable(OPERATION))?;
        let rows = rows
            .as_array()
            .ok_or_else(|| Failure::unreadable(OPERATION))?;
        let items = rows
            .iter()
            .map(|row| {
                let number = row["number"].as_u64().filter(|n| *n > 0)?;
                let name = row["name"].as_str()?;
                let kind = row["type"].as_str()?;
                let body = row["body"].as_str()?;
                let updated = row["updated_at"].as_str()?;
                let length = body.encode_utf16().count();
                let cut: Vec<u16> = body.encode_utf16().take(32_000).collect();
                let mut item = json!({
                    "number": number,
                    "name": name,
                    "author": row["updated_by_actor"]["login"],
                    "commitSha": row["commit_oid"],
                    "type": kind,
                    "updatedAt": updated,
                    "body": String::from_utf16_lossy(&cut),
                    "truncated": length > 32_000,
                    "markdown": (kind == "generic" && length <= 65_536).then_some(body),
                });
                if kind == "embedded_html" && body.len() <= 2 * 1024 * 1024 {
                    item["html"] = json!(body);
                }
                Some(item)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Failure::unreadable(OPERATION))?;
        let more = answer
            .header("link")
            .is_some_and(|link| link.contains("rel=\"next\""));
        Ok(json!({"items": items, "hasNextPage": more}))
    }

    fn files_page(&self, number: u64, page: u64, commit: Option<&str>) -> Read<Value> {
        const OPERATION: &str = "getPullRequestDiff";
        let paging = format!("per_page=30&page={page}");
        let path = match commit {
            None => self.path(&format!("pulls/{number}/files?{paging}")),
            Some(commit) => self.path(&format!("commits/{commit}?{paging}")),
        };
        let answer = self.rest(&path, DIFF_LIMIT)?;
        if answer.truncated {
            return Err(Failure::unreadable(OPERATION));
        }
        let body = answer
            .json()
            .ok_or_else(|| Failure::unreadable(OPERATION))?;
        let entries = match commit {
            None => body.as_array(),
            Some(_) if !body.is_object() => None,
            Some(_) => body["files"].as_array().or(Some(const { &Vec::new() })),
        };
        let files = pr_diff::files_patch(entries.ok_or_else(|| Failure::unreadable(OPERATION))?);
        let next = (files.raw_count >= 30).then(|| (page + 1).to_string());
        let mut slice = json!({"patch": files.patch, "truncated": files.truncated,
                               "nextCursor": next});
        if !files.omitted.is_empty() {
            slice["omittedFileStats"] = json!(files.omitted);
        }
        Ok(slice)
    }

    pub fn diff(
        &self,
        number: u64,
        path: Option<&str>,
        cursor: Option<&str>,
        commit: Option<&str>,
    ) -> Read<Value> {
        const OPERATION: &str = "getPullRequestDiff";
        if commit.is_some_and(|commit| !is_commit_sha(commit)) {
            return Err(Failure::new(
                Reason::Failed,
                "The named commit was not a commit sha.",
            ));
        }
        let whole = |limit| {
            let path = match commit {
                None => self.path(&format!("pulls/{number}")),
                Some(commit) => self.path(&format!("commits/{commit}")),
            };
            self.fetch(&path, "application/vnd.github.diff", limit, None)
        };
        if let Some(path) = path {
            // GitHub has no per-file diff, so the file is cut from the whole patch.
            let answer = whole(WITHHELD_DIFF_LIMIT)?;
            let text = String::from_utf8_lossy(&answer.body);
            let section = (!answer.truncated)
                .then(|| pr_diff::section(&text, path))
                .flatten()
                .ok_or_else(|| Failure::unreadable(OPERATION))?;
            return Ok(
                json!({"patch": pr_diff::truncate_long_lines(section, 1_000),
                             "truncated": false, "nextCursor": null}),
            );
        }
        if let Some(cursor) = cursor {
            let page = (cursor.len() <= 7 && !cursor.starts_with('0'))
                .then(|| cursor.parse::<u64>().ok())
                .flatten()
                .filter(|_| cursor.bytes().all(|b| b.is_ascii_digit()));
            return match page {
                Some(page) => self.files_page(number, page, commit),
                None => Err(Failure::new(
                    Reason::Failed,
                    "The diff cursor was not one this pull request handed out.",
                )),
            };
        }
        // A withheld file is read from the whole diff, so it is readable unless
        // GitHub refused that.
        let first_page = || {
            let mut slice = self.files_page(number, 1, commit)?;
            slice["withheldFilesReadable"] = json!(true);
            Ok(slice)
        };
        if commit.is_some() {
            return first_page();
        }
        match whole(DIFF_LIMIT) {
            Ok(answer) if answer.truncated => first_page(),
            Ok(answer) => Ok(json!({"patch": String::from_utf8_lossy(&answer.body),
                                    "truncated": false, "nextCursor": null})),
            // Above GitHub's own limit it refuses, and only the paged files read.
            Err(refused) if matches!(refused.reason, Reason::Failed | Reason::Forbidden) => {
                self.files_page(number, 1, commit).map_err(|_| refused)
            }
            Err(failure) => Err(failure),
        }
    }

    pub fn file_contents(
        &self,
        number: u64,
        commit: Option<&str>,
        change: &str,
        old_path: &str,
        new_path: &str,
    ) -> Read<Value> {
        const OPERATION: &str = "getPullRequestDiffFileContents";
        if commit.is_some_and(|commit| !is_commit_sha(commit)) {
            return Err(Failure::new(
                Reason::Failed,
                "The named commit was not a commit sha.",
            ));
        }
        let path = match commit {
            None => self.path(&format!("pulls/{number}")),
            Some(commit) => self.path(&format!("commits/{commit}")),
        };
        let refs = self.rest_json(&path, OPERATION)?;
        let (base, head) = match commit {
            None => (refs["base"]["sha"].as_str(), refs["head"]["sha"].as_str()),
            Some(_) => (
                Some(refs["parents"][0]["sha"].as_str().unwrap_or_default()),
                refs["sha"].as_str(),
            ),
        };
        let unusable = || {
            Failure::new(
                Reason::Failed,
                match commit {
                    None => format!(
                        "Pull request #{number} reported no usable base and head revisions."
                    ),
                    Some(commit) => {
                        format!("Commit {commit} reported no usable revisions for this file.")
                    }
                },
            )
        };
        let head = head
            .filter(|head| is_commit_sha(head))
            .ok_or_else(unusable)?;
        let root_new_file = commit.is_some() && change == "new" && base == Some("");
        let base = match base {
            Some(base) if root_new_file || is_commit_sha(base) => base.to_string(),
            _ => return Err(unusable()),
        };
        // A pull request's patch runs from the merge base, which the base branch
        // may have moved past.
        let old_ref = if commit.is_none() && change != "new" {
            let path = self.path(&format!("compare/{base}...{head}?per_page=1&page=2"));
            self.rest_json(&path, OPERATION)
                .ok()
                .and_then(|compare| {
                    compare["merge_base_commit"]["sha"]
                        .as_str()
                        .filter(|sha| is_commit_sha(sha))
                        .map(str::to_string)
                })
                .unwrap_or(base)
        } else {
            base
        };
        let read = |revision: &str, file: &str| -> Read<String> {
            let encoded: Vec<String> = file.split('/').map(percent).collect();
            let path = self.path(&format!(
                "contents/{}?ref={}",
                encoded.join("/"),
                percent(revision)
            ));
            let answer = self.fetch(&path, "application/vnd.github.raw+json", FILE_LIMIT, None)?;
            if answer.truncated {
                return Err(Failure::new(
                    Reason::Failed,
                    format!("The diff file '{file}' exceeds the 1 MB expansion limit."),
                ));
            }
            String::from_utf8(answer.body)
                .ok()
                .filter(|text| !text.contains('\0'))
                .ok_or_else(|| {
                    Failure::new(Reason::Failed, format!("The diff file '{file}' is binary."))
                })
        };
        let (old, new) = both(
            || {
                if change == "new" {
                    Ok(String::new())
                } else {
                    read(&old_ref, old_path)
                }
            },
            || {
                if change == "deleted" {
                    Ok(String::new())
                } else {
                    read(head, new_path)
                }
            },
        );
        Ok(json!({"oldContents": old?, "newContents": new?}))
    }
}

#[derive(Default)]
struct Conversation {
    author: Value,
    remarks: Vec<Value>,
    commits: Vec<Value>,
    truncated: bool,
}

#[derive(Default)]
struct Threads {
    threads: Vec<pr_json::Thread>,
    actors: pr_json::Actors,
    reviewers: Vec<Value>,
    reactions: Vec<Value>,
    reactions_by_id: HashMap<String, Vec<Value>>,
    edited: HashMap<String, String>,
    dismissals: HashMap<String, String>,
    truncated: bool,
    /// The read failed, so nothing is known of them.
    unread: bool,
}

impl Threads {
    fn thread_comments(&self) -> Vec<Value> {
        self.threads
            .iter()
            .flat_map(|entry| {
                entry.thread["comments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|comment| {
                        let reactions = match &comment["reactions"] {
                            Value::Null => json!([]),
                            found => found.clone(),
                        };
                        json!({"id": comment["id"], "kind": "review-comment",
                            "author": comment["author"], "body": comment["body"],
                            "createdAt": comment["createdAt"], "editedAt": comment["editedAt"],
                            "url": comment["url"], "path": entry.thread["path"],
                            "reviewState": null, "reactions": reactions})
                    })
            })
            .collect()
    }
}

/// An avatar for an actor GitHub named without one.
pub(crate) fn with_avatar(actor: &Value, actors: &pr_json::Actors, host: &str) -> Value {
    let Some(login) = actor["login"].as_str() else {
        return actor.clone();
    };
    let mut found = actor.clone();
    if actors.bots.iter().any(|bot| bot == login) {
        found["isBot"] = json!(true);
    }
    if found["avatarUrl"].is_string() {
        return found;
    }
    // An app login has no profile page to take a picture from.
    let plain = (1..=39).contains(&login.len())
        && login
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if let Some(avatar) = actors.avatars.get(login) {
        found["avatarUrl"] = json!(avatar);
    } else if plain {
        found["avatarUrl"] = json!(format!("https://{host}/{login}.png?size=80"));
    }
    found
}

fn run_id(url: &Value) -> Option<u64> {
    let (_, rest) = url.as_str()?.split_once("/actions/runs/")?;
    rest.split('/').next()?.parse().ok()
}

fn run_name(run: &Value) -> String {
    run["name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Workflow run {}", run["id"]))
}

/// GitHub adds a run's check runs only as its jobs start, so a queued run can
/// have none yet.
fn with_unfinished(mut checks: Vec<Value>, runs: &[Value]) -> Vec<Value> {
    let running: Vec<u64> = checks
        .iter()
        .filter(|check| {
            matches!(
                check["status"].as_str(),
                Some("pending" | "action-required")
            )
        })
        .filter_map(|check| run_id(&check["url"]))
        .collect();
    checks.extend(
        runs.iter()
            .filter(|run| !run["id"].as_u64().is_some_and(|id| running.contains(&id)))
            .map(|run| {
                json!({"name": run_name(run), "status": "pending",
                       "description": "This workflow run has not finished.",
                       "url": pr_json::trimmed(&run["html_url"])})
            }),
    );
    checks
}

fn with_approvals(mut checks: Vec<Value>, runs: &[Value], unavailable: bool) -> Vec<Value> {
    let represented: Vec<u64> = checks
        .iter()
        .filter(|check| check["status"] == "action-required")
        .filter_map(|check| run_id(&check["url"]))
        .collect();
    checks.extend(
        runs.iter()
            .filter(|run| {
                !run["id"]
                    .as_u64()
                    .is_some_and(|id| represented.contains(&id))
            })
            .map(|run| {
                json!({"name": run_name(run), "status": "action-required",
                       "description": "A maintainer must approve this workflow before it can run.",
                       "url": pr_json::trimmed(&run["html_url"])})
            }),
    );
    if unavailable {
        checks.push(
            json!({"name": "Workflow approval status", "status": "action-required",
            "description": "GitHub could not determine whether workflows are awaiting approval.",
            "url": null, "placeholder": true}),
        );
    }
    checks
}

/// Asking somebody else for a review needs write access, which is the one thing
/// here an author cannot do on their own pull request.
fn viewer_permissions(access: &Value, can_update_branch: bool) -> Value {
    let flag = |key: &str| access[key] == true;
    let mut actions: Vec<&str> = Vec::new();
    if flag("canDeleteBranch") {
        actions.push("delete-branch");
    }
    if flag("canWrite") {
        actions.push("merge");
        if flag("autoMergeAllowed") && !flag("canMergeNow") {
            actions.push("enable-auto-merge");
        }
        actions.extend(["disable-auto-merge", "revert", "approve-workflows"]);
    }
    if flag("canUpdate") {
        actions.extend(["ready", "draft", "close", "reopen"]);
    }
    if can_update_branch {
        actions.push("update-branch");
    }
    let verdicts: &[&str] = if flag("didAuthor") {
        &["comment"]
    } else {
        &["comment", "approve", "request-changes"]
    };
    let mut permissions = json!({
        "actions": actions,
        "comment": true,
        "resolve": flag("canWrite") || flag("didAuthor"),
        "verdicts": verdicts,
        "requestReviewers": flag("canWrite"),
        "labels": flag("canTriage"),
    });
    if flag("canWrite") {
        permissions["stackRebase"] = json!(true);
    }
    if flag("approvalAdvisory") && !flag("didAuthor") {
        permissions["approvalAdvisory"] = json!(true);
    }
    if can_update_branch {
        permissions["updateMethods"] = json!(["merge", "rebase"]);
    }
    permissions
}

pub(crate) fn search_phrase(query: &str) -> String {
    format!("\"{}\"", query.replace('\\', "\\\\").replace('"', "\\\""))
}

/// One document doing the same thing once per item, each under its own alias,
/// with the variables renamed to match.
fn alias(document: &str, items: &[Value]) -> Option<(String, Value)> {
    let (header, body) = document.split_once("){")?;
    let (head, declared) = header.split_once('(')?;
    let names: Vec<&str> = declared
        .split('$')
        .filter_map(|part| part.split_once(':').map(|(name, _)| name))
        .collect();
    // The operation ends at its closing brace; fragments follow.
    let mut depth = 1;
    let end = body.char_indices().find(|(_, c)| {
        depth += i32::from(*c == '{') - i32::from(*c == '}');
        depth == 0
    })?;
    let (selection, fragments) = (&body[..end.0], &body[end.0 + 1..]);
    // Each root field ends with its own selection set.
    let mut fields = Vec::new();
    let (mut depth, mut start) = (0, 0);
    for (at, character) in selection.char_indices() {
        depth += i32::from(character == '{' || character == '(')
            - i32::from(character == '}' || character == ')');
        if depth == 0 && character == '}' {
            fields.push(&selection[start..=at]);
            start = at + 1;
        }
    }
    let renamed = |text: &str, index: usize| {
        let mut parts = text.split('$');
        let mut result = parts.next().unwrap_or_default().to_string();
        for part in parts {
            let length = part
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(part.len());
            result.push('$');
            if names.contains(&&part[..length]) {
                result.push_str(&format!("_{index}_"));
            }
            result.push_str(part);
        }
        result
    };
    let mut variables = json!({});
    let mut declarations = String::new();
    let mut selections = String::new();
    for (index, item) in items.iter().enumerate() {
        declarations.push_str(&renamed(declared, index));
        for field in &fields {
            let name = field.split(['(', '{', '@']).next().unwrap_or_default();
            selections.push_str(&format!("_{index}_{name}:{}", renamed(field, index)));
        }
        for name in &names {
            if let Some(value) = item.get(*name) {
                variables[format!("_{index}_{name}")] = value.clone();
            }
        }
    }
    let text = format!("{head}({declarations}){{{selections}}}{fragments}");
    Some((text, variables))
}

/// The pull requests of `repository` whose head branch is `head`, newest first.
/// A branch status asks this behind the page, so a rate-limit pause holds it.
pub(crate) fn pull_requests_by_head(
    state: &AppState,
    host: &str,
    repository: &str,
    head: &str,
) -> Read<Vec<Value>> {
    let states = ["OPEN", "CLOSED", "MERGED"];
    head_pull_requests(state, host, repository, head, &states, 100)
}

/// Those headed by `owner`'s branch. GraphQL cannot filter heads by owner, and
/// a fork's `main` shares its name with thousands, so Node lists a default
/// branch this way.
pub(crate) fn pull_requests_by_owner_head(
    state: &AppState,
    host: &str,
    repository: &str,
    owner: &str,
    head: &str,
) -> Read<Vec<Value>> {
    let gh = Gh {
        state,
        host,
        repository,
        urgent: false,
    };
    let path = gh.path(&format!(
        "pulls?head={}&state=all&sort=created&direction=desc&per_page=100",
        percent(&format!("{owner}:{head}")),
    ));
    let listed = gh.rest_json(&path, "listPullRequestsByHead")?;
    let rows = listed
        .as_array()
        .ok_or_else(|| Failure::unreadable("listPullRequestsByHead"))?;
    Ok(rows.iter().map(pr_json::rest_head_row).collect())
}

/// The same, for the states asked about.
pub(crate) fn head_pull_requests(
    state: &AppState,
    host: &str,
    repository: &str,
    head: &str,
    states: &[&str],
    first: u32,
) -> Read<Vec<Value>> {
    let gh = Gh {
        state,
        host,
        repository,
        urgent: false,
    };
    let (owner, name) = gh.parts();
    let (operation, document) = queries::PULL_REQUESTS_BY_HEAD;
    let item = json!({"owner": owner, "name": name, "head": head,
                      "states": states, "first": first});
    let (text, variables) = alias(document, &[item]).ok_or_else(|| {
        Failure::new(
            Reason::Failed,
            String::from("GitHub could not list the pull requests."),
        )
    })?;
    let data = gh.graphql((operation, &text), variables, "listPullRequestsByHead")?;
    let connection = &data["_0_repository"]["pullRequests"];
    Ok(pr_json::nodes(connection))
}

/// One pull request, or null when GitHub has none by that number. `Err`
/// carries the words for a person.
pub(crate) fn pull_request_by_number(
    state: &AppState,
    host: &str,
    repository: &str,
    number: u64,
) -> Result<Value, String> {
    let gh = Gh {
        state,
        host,
        repository,
        urgent: true,
    };
    let (owner, name) = gh.parts();
    let variables = json!({"owner": owner, "name": name, "number": number});
    match gh.graphql(queries::PULL_REQUEST_BY_NUMBER, variables, "getPullRequest") {
        Ok(data) => Ok(data["repository"]["pullRequest"].clone()),
        Err(failure) if matches!(failure.reason, Reason::NotFound) => Ok(Value::Null),
        Err(failure) => Err(failure.detail),
    }
}

/// One query about up to 25 pull requests. Each result is that alias's
/// `repository`, or why it could not be read.
pub(crate) fn aliased(
    gh: &Gh,
    (name, document): (&str, &str),
    wanted: &[(&str, u64)],
    operation: &str,
) -> Read<Vec<Read<Value>>> {
    let items: Vec<Value> = wanted
        .iter()
        .map(|(repository, number)| {
            let target = Gh { repository, ..*gh };
            let (owner, repository_name) = target.parts();
            // Only a document that declares a name takes it.
            let merge_queue = gh.host == "github.com" || gh.host.ends_with(".ghe.com");
            json!({"owner": owner, "name": repository_name, "number": number,
                   "mergeQueue": merge_queue})
        })
        .collect();
    let (text, values) = alias(document, &items).ok_or_else(|| Failure::unreadable(operation))?;
    let answer = gh.ask((name, &text), &values, operation)?;
    let own = |index: usize| {
        let alias = format!("_{index}_repository");
        let errors: Vec<Value> = answer
            .errors
            .iter()
            .filter(|error| error["path"][0] == alias.as_str())
            .map(|error| {
                let mut error = error.clone();
                error["path"][0] = json!("repository");
                error
            })
            .collect();
        if errors.is_empty() {
            answer
                .data
                .get(&alias)
                .filter(|repository| answer_shapes::fits(name, &json!({"repository": repository})))
                .cloned()
                .ok_or_else(|| Failure::unreadable(operation))
        } else {
            Err(gh.graphql_failure(&errors, 200, &answer.held))
        }
    };
    // An error that names no alias is about the whole request.
    let general = answer.errors.iter().any(|error| {
        !error["path"][0]
            .as_str()
            .is_some_and(|alias| alias.starts_with('_'))
    });
    if general {
        return Err(gh.graphql_failure(&answer.errors, 200, &answer.held));
    }
    Ok((0..wanted.len()).map(own).collect())
}

/// Several of one mutation in one request.
fn aliased_change(
    gh: &Gh,
    (name, document): (&str, &str),
    items: &[Value],
    operation: &str,
) -> Read<()> {
    let (text, values) = alias(document, items).ok_or_else(|| Failure::unreadable(operation))?;
    gh.graphql((name, &text), values, operation)?;
    Ok(())
}

/// When a paused host answers again, for an error that says so.
pub(crate) fn retry_hint(retry_at: i64) -> String {
    match u64::try_from(retry_at) {
        Ok(at) if at > 0 => format!(
            "Retry at {}.",
            crate::time::format_iso_utc(at / 1000, u32::try_from(at % 1000).unwrap_or(0))
        ),
        _ => "Retry later.".into(),
    }
}
