//! Requests to GitHub (`GitHubRest.ts`, `GitHubRequestPolicy.ts`), over HTTPS
//! or through the socket `gh config get http_unix_socket` names.

use std::{
    io::{Read, Write},
    sync::{Arc, LazyLock, OnceLock, mpsc},
    time::Duration,
};

use serde_json::{Value, json};
use url::Url;

use crate::{
    answer_shapes,
    github_auth::{self, Credential, CredentialError, Source},
    github_pace::{self, Account},
    github_sign_in,
    state::AppState,
};

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE: usize = 8 * 1024 * 1024;

pub(crate) enum ApiError {
    Credential(CredentialError),
    Unreachable,
    Unauthorized,
    /// When requests resume, in milliseconds, if GitHub said.
    RateLimited(Option<i64>),
    /// Nothing was sent: the account is paused until then.
    Paused(i64),
    NotFound,
    /// GitHub refused; `not_integration` when only the app lacks access.
    Failed {
        not_integration: bool,
        messages: Vec<String>,
    },
    /// An answer that is not what was asked for.
    Unreadable,
}

impl From<CredentialError> for ApiError {
    fn from(error: CredentialError) -> Self {
        Self::Credential(error)
    }
}

pub(crate) struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The body was longer than the caller would read.
    pub truncated: bool,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(found, _)| found.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

pub(crate) fn rest_base(host: &str) -> String {
    if host == "github.com" {
        "https://api.github.com".to_string()
    } else if host.ends_with(".ghe.com") {
        format!("https://api.{host}")
    } else {
        format!("https://{host}/api/v3")
    }
}

/// The token for a request about `repository`, and whether it is the app's.
pub(crate) fn credential(
    state: &AppState,
    host: &str,
    repository: Option<&str>,
    personal: bool,
) -> Result<Credential, ApiError> {
    if let Some(saved) = github_auth::saved(state, host)? {
        return Ok(saved);
    }
    // An owner or repository rule names who acts, so its login outranks the app.
    let ruled = !personal
        && repository
            .is_some_and(|r| github_auth::get(state, host, Some(r)).is_ok_and(|c| c.ruled));
    let own = || github_auth::get(state, host, repository).map_err(ApiError::from);
    if personal || ruled {
        return own();
    }
    match github_sign_in::token(state, host) {
        Ok(Some(token)) => Ok(Credential {
            token,
            source: Source::App,
            ruled: false,
            account: None,
        }),
        Ok(None) => own(),
        // A session that cannot refresh right now steps aside for the user's own.
        Err(()) => own().map_err(|_| ApiError::Unreachable),
    }
}

fn names_limit(text: &str) -> bool {
    let text = text.to_lowercase();
    text.contains("rate limit") || text.contains("abuse detection mechanism")
}

/// GitHub's short-term limit on bursts, which no quota window covers.
fn is_secondary(text: &str) -> bool {
    let text = text.to_lowercase();
    text.contains("secondary rate limit") || text.contains("abuse detection mechanism")
}

/// Whether an answer refuses for the rate, and if so whether for a burst. A
/// GraphQL one can say so on a 200.
fn rate_limit(answer: &Answer, graphql: bool) -> Option<bool> {
    let spent = answer.header("x-ratelimit-remaining") == Some("0");
    let body = String::from_utf8_lossy(&answer.body);
    let errors: Vec<Value> = if graphql {
        answer
            .json()
            .and_then(|mut body| match body["errors"].take() {
                Value::Array(errors) => Some(errors),
                _ => None,
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let message = |error: &Value| error["message"].as_str().unwrap_or_default().to_string();
    let limited = answer.status == 429
        || (!errors.is_empty() && (spent || errors.iter().any(is_rate_limit)))
        || (answer.status == 403
            && (spent || names_limit(&body) || errors.iter().any(|e| names_limit(&message(e)))));
    limited.then(|| {
        answer.header("retry-after").is_some()
            || (!graphql && is_secondary(&body))
            || errors.iter().any(|e| is_secondary(&message(e)))
    })
}

/// What a request is: where it goes and what it carries.
struct Request<'a> {
    method: &'a str,
    url: String,
    accept: &'a str,
    body: Option<Vec<u8>>,
    /// Sent as `if-none-match`, so an unchanged answer comes back as a 304.
    etag: Option<&'a str>,
    /// The most body bytes read.
    limit: usize,
    /// Every status but a sign-in or rate-limit refusal comes back to the caller.
    raw: bool,
}

/// Sends under `credential` and reads the refusals GitHub answers with. A
/// request someone waits for (`urgent`) may use the quota's reserve and go out
/// during a pause.
fn perform(
    host: &str,
    credential: &Credential,
    urgent: bool,
    request: &Request,
) -> Result<Answer, ApiError> {
    let authorization = format!("Bearer {}", credential.token);
    let mut headers = vec![
        ("accept", request.accept),
        ("x-github-api-version", "2022-11-28"),
        ("user-agent", "ocean"),
        ("authorization", authorization.as_str()),
    ];
    if request.body.is_some() {
        headers.push(("content-type", "application/json"));
    }
    if let Some(etag) = request.etag {
        headers.push(("if-none-match", etag));
    }
    let account: Account = (host.to_string(), credential.token.clone());
    let graphql = request.url.ends_with("/graphql");
    let resource = if graphql { "graphql" } else { "core" };
    let lease = github_pace::admit(&account, resource, urgent).map_err(ApiError::Paused)?;
    let body = request.body.as_deref();
    let answer = send_once(request.method, &request.url, &headers, body, request.limit)
        .ok_or(ApiError::Unreachable)?;
    let status = answer.status;
    let exhausted = github_pace::observe(&account, |name| answer.header(name));
    if let Some(secondary) = rate_limit(&answer, graphql) {
        let retry_at = github_pace::retry_at(|name| answer.header(name));
        // A spent quota already holds requests back until it resets.
        if secondary || exhausted.as_deref() != Some(resource) {
            github_pace::limited(&account, lease, retry_at);
        }
        return Err(ApiError::RateLimited(retry_at));
    }
    if (200..300).contains(&status) || status == 304 {
        github_pace::succeeded(&account, lease);
    }
    match status {
        401 => {
            // The source may hold a newer token than the refused one.
            github_sign_in::refused(&credential.token);
            github_auth::forget(host);
            Err(ApiError::Unauthorized)
        }
        _ if request.raw => Ok(answer),
        404 => Err(ApiError::NotFound),
        200..=299 => Ok(answer),
        _ => {
            let text = String::from_utf8_lossy(&answer.body).to_lowercase();
            Err(ApiError::Failed {
                not_integration: status == 403 && text.contains("not accessible by integration"),
                messages: answer
                    .json()
                    .and_then(|v| v["message"].as_str().map(str::to_string))
                    .into_iter()
                    .collect(),
            })
        }
    }
}

fn rest_request<'a>(host: &str, method: &'a str, path: &str, body: Option<&Value>) -> Request<'a> {
    Request {
        method,
        url: format!("{}/{}", rest_base(host), path.trim_start_matches('/')),
        accept: "application/vnd.github+json",
        body: body.map(|body| body.to_string().into_bytes()),
        etag: None,
        limit: MAX_RESPONSE,
        raw: false,
    }
}

/// Whether GitHub says only the app lacks access.
fn not_integration(answer: &Answer) -> bool {
    answer.status == 403
        && String::from_utf8_lossy(&answer.body)
            .to_lowercase()
            .contains("not accessible by integration")
}

/// Whether there is a sign-in for `host`. A host Settings turned off counts, so
/// that reading it says why it failed.
pub(crate) fn signed_in(state: &AppState, host: &str) -> bool {
    matches!(
        credential(state, host, None, false),
        Ok(_) | Err(ApiError::Credential(CredentialError::HostDisabled))
    )
}

/// Until when a rate-limit pause holds this account's reads behind the page.
pub(crate) fn paused(host: &str, held: &Credential) -> Option<i64> {
    github_pace::paused(&(github_auth::normalize_host(host), held.token.clone()))
}

/// Whether a read behind the page would go out now, past both quota reserves
/// and any pause.
pub(crate) fn admits_read(state: &AppState, host: &str, repository: &str) -> bool {
    let host = github_auth::normalize_host(host);
    // The app can hand a read to the user's own credential, which has its own quota.
    credential(state, &host, Some(repository), false).is_ok_and(|held| {
        let account = (host, held.token);
        held.source != Source::App
            && ["graphql", "core"]
                .iter()
                .all(|resource| github_pace::admit(&account, resource, false).is_ok())
    })
}

/// One REST request that keeps the status, for a caller that words refusals
/// itself. Returns the credential the answer was given to.
pub(crate) fn call(
    state: &AppState,
    host: &str,
    repository: &str,
    urgent: bool,
    Call {
        method,
        path,
        accept,
        body,
        etag,
        limit,
    }: Call,
) -> Result<(Answer, Credential), ApiError> {
    let host = github_auth::normalize_host(host);
    let request = Request {
        accept,
        etag,
        limit,
        raw: true,
        ..rest_request(&host, method, path, body)
    };
    let held = credential(state, &host, Some(repository), false)?;
    let first = perform(&host, &held, urgent, &request)?;
    if held.source == Source::App
        && (first.status == 404 || not_integration(&first))
        && let Ok(own) = credential(state, &host, Some(repository), true)
    {
        return Ok((perform(&host, &own, urgent, &request)?, own));
    }
    Ok((first, held))
}

/// What `call` sends.
pub(crate) struct Call<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub accept: &'a str,
    pub body: Option<&'a Value>,
    pub etag: Option<&'a str>,
    pub limit: usize,
}

impl<'a> Call<'a> {
    pub fn get(path: &'a str) -> Self {
        Self {
            method: "GET",
            path,
            accept: "application/vnd.github+json",
            body: None,
            etag: None,
            limit: MAX_RESPONSE,
        }
    }
}

/// One REST request under `credential`.
pub(crate) fn send(
    host: &str,
    credential: &Credential,
    method: &str,
    path: &str,
) -> Result<Answer, ApiError> {
    perform(
        host,
        credential,
        true,
        &rest_request(host, method, path, None),
    )
}

/// Sends with the chosen credential, then with the user's own when the app
/// cannot reach what the request names.
fn chosen(
    state: &AppState,
    host: &str,
    repository: Option<&str>,
    once: impl Fn(&Credential) -> Result<Answer, ApiError>,
) -> Result<Answer, ApiError> {
    let held = credential(state, host, repository, false)?;
    let first = once(&held);
    let refused = matches!(
        first,
        Err(ApiError::NotFound
            | ApiError::Failed {
                not_integration: true,
                ..
            })
    );
    if held.source == Source::App
        && refused
        && let Ok(own) = credential(state, host, repository, true)
    {
        return once(&own);
    }
    first
}

/// A REST request about `repository`.
pub(crate) fn rest(
    state: &AppState,
    host: &str,
    repository: Option<&str>,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Answer, ApiError> {
    // Stars are read and set behind the page, so a pause holds them back.
    let urgent = !path.starts_with("user/starred/");
    let host = github_auth::normalize_host(host);
    let request = rest_request(&host, method, path, body);
    chosen(state, &host, repository, |held| {
        perform(&host, held, urgent, &request)
    })
}

/// A field GitHub could not find, rather than a whole request it refused.
fn only_missing(errors: &[Value]) -> bool {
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

/// Runs a GraphQL document and returns its `data`.
/// A query also reports what it cost.
fn costed(document: &str) -> String {
    match document.split_once('{') {
        Some((head, rest)) if head.starts_with("query ") => {
            format!("{head}{{rateLimit{{cost}} {rest}")
        }
        _ => document.to_string(),
    }
}

fn graphql_request(host: &str, name: &str, document: &str, variables: &Value) -> Request<'static> {
    let base = rest_base(host);
    let base = base.strip_suffix("/v3").unwrap_or(&base);
    Request {
        method: "POST",
        url: format!("{base}/graphql"),
        accept: "application/graphql-response+json, application/json",
        body: Some(
            json!({"query": costed(document), "operationName": name, "variables": variables})
                .to_string()
                .into_bytes(),
        ),
        etag: None,
        limit: MAX_RESPONSE,
        raw: false,
    }
}

/// A GraphQL answer as it came.
pub(crate) struct Sent {
    pub body: Value,
    pub status: u16,
    /// GitHub's own clock when it answered, in epoch milliseconds.
    pub at: Option<i64>,
    pub held: Credential,
}

/// Sends a GraphQL document and returns the whole answer, with the credential it
/// was given to. Rate-limit refusals are already read; other errors are not.
pub(crate) fn query(
    state: &AppState,
    host: &str,
    repository: Option<&str>,
    urgent: bool,
    (name, document): (&str, &str),
    variables: &Value,
) -> Result<Sent, ApiError> {
    let host = github_auth::normalize_host(host);
    let request = Request {
        raw: true,
        ..graphql_request(&host, name, document, variables)
    };
    let held = credential(state, &host, repository, false)?;
    let mut answer = perform(&host, &held, urgent, &request)?;
    let mut used = held;
    if used.source == Source::App
        && (answer.status == 404 || not_integration(&answer) || withheld(&answer))
        && let Ok(own) = credential(state, &host, repository, true)
    {
        answer = perform(&host, &own, urgent, &request)?;
        used = own;
    }
    let at = answer
        .header("date")
        .and_then(|date| httpdate::parse_http_date(date).ok())
        .and_then(|date| date.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_millis()).ok());
    Ok(Sent {
        body: answer.json().unwrap_or_default(),
        status: answer.status,
        at,
        held: used,
    })
}

/// Whether GraphQL kept something from this credential that another may see. A
/// pull request or issue missing from a repository it did read is missing for all.
fn withheld(answer: &Answer) -> bool {
    let body = answer.json().unwrap_or_default();
    let Some(errors) = body["errors"].as_array().filter(|e| !e.is_empty()) else {
        return false;
    };
    let missing_inside = errors.iter().all(|error| {
        error["type"] == "NOT_FOUND"
            && error["path"].as_array().is_some_and(|path| {
                path.len() == 2
                    && path[0]
                        .as_str()
                        .is_some_and(|root| root.ends_with("repository"))
            })
    });
    !missing_inside
        && errors
            .iter()
            .any(|error| error["type"] == "NOT_FOUND" || error["type"] == "FORBIDDEN")
}

fn is_rate_limit(error: &Value) -> bool {
    error["type"] == "RATE_LIMITED"
        || error["message"].as_str().is_some_and(|message| {
            let message = message.to_lowercase();
            message.contains("rate limit exceeded")
                || message.contains("rate limit already exceeded")
        })
}

/// Runs a GraphQL document and returns its `data`.
pub(crate) fn graphql(
    state: &AppState,
    host: &str,
    urgent: bool,
    (name, document): (&str, &str),
    variables: Value,
) -> Result<Value, ApiError> {
    let host = github_auth::normalize_host(host);
    let request = graphql_request(&host, name, document, &variables);
    let answer = chosen(state, &host, None, |held| {
        let answer = perform(&host, held, urgent, &request)?;
        if held.source == Source::App
            && withheld(&answer)
            && let Ok(own) = credential(state, &host, None, true)
        {
            return perform(&host, &own, urgent, &request);
        }
        Ok(answer)
    })?;
    let mut body = answer.json().ok_or(ApiError::Unreadable)?;
    if let Some(errors) = body["errors"].as_array().filter(|e| !e.is_empty()) {
        if only_missing(errors) {
            return Err(ApiError::NotFound);
        }
        return Err(ApiError::Failed {
            not_integration: false,
            messages: errors
                .iter()
                .filter_map(|error| error["message"].as_str().map(str::to_string))
                .collect(),
        });
    }
    match body.get_mut("data") {
        Some(data) if answer_shapes::fits(name, data) => Ok(data.take()),
        _ => Err(ApiError::Unreadable),
    }
}

/// `gh`'s own socket, read once as Node does.
fn socket_path() -> Option<&'static str> {
    static PATH: OnceLock<String> = OnceLock::new();
    let path = PATH.get_or_init(|| {
        github_auth::run_gh(
            &["config", "get", "http_unix_socket"],
            None,
            &[("GH_DEBUG", "")],
            Duration::from_secs(10),
        )
        .unwrap_or_default()
    });
    (!path.is_empty()).then_some(path.as_str())
}

/// Sends one HTTP request. `None` when no answer came.
pub(crate) fn exchange(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Option<Answer> {
    send_once(method, url, headers, body, MAX_RESPONSE)
}

fn send_once(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    limit: usize,
) -> Option<Answer> {
    match socket_path() {
        Some(path) => through_socket(path, method, url, headers, body, limit),
        None => over_http(&AGENT, method, url, headers, body, limit),
    }
}

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| agent(true));

/// A client trusting the public roots and what `NODE_EXTRA_CA_CERTS` adds.
pub(crate) fn agent(https_only: bool) -> ureq::Agent {
    let extra = std::env::var_os("NODE_EXTRA_CA_CERTS").and_then(|p| std::fs::read(p).ok());
    let roots = match extra {
        Some(pem) => {
            let mut roots: Vec<ureq::tls::Certificate<'static>> =
                webpki_root_certs::TLS_SERVER_ROOT_CERTS
                    .iter()
                    .map(|cert| ureq::tls::Certificate::from_der(cert.as_ref()))
                    .collect();
            roots.extend(ureq::tls::parse_pem(&pem).filter_map(|item| match item {
                Ok(ureq::tls::PemItem::Certificate(cert)) => Some(cert),
                _ => None,
            }));
            ureq::tls::RootCerts::Specific(Arc::new(roots))
        }
        None => ureq::tls::RootCerts::WebPki,
    };
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .https_only(https_only)
        .proxy(None)
        .timeout_global(Some(TIMEOUT))
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(roots).build())
        .build()
        .into()
}

const MAX_SAME_ORIGIN_REDIRECTS: usize = 5;

fn same_origin_redirect(current: &str, location: &str) -> Option<String> {
    let base = Url::parse(current).ok()?;
    let next = base.join(location).ok()?;
    if next.scheme() != base.scheme() || !matches!(next.scheme(), "https" | "http") {
        return None;
    }
    if next.host_str() != base.host_str()
        || next.port_or_known_default() != base.port_or_known_default()
        || !next.username().is_empty()
        || next.password().is_some()
    {
        return None;
    }
    Some(next.to_string())
}

/// Sends with `agent`, never through `gh`'s socket. Follows only same-origin
/// redirects so credentials never cross hosts and HTTPS never downgrades.
pub(crate) fn over_http(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    limit: usize,
) -> Option<Answer> {
    let mut current_method = method.to_string();
    let mut current_url = url.to_string();
    let mut current_body = body.map(<[u8]>::to_vec);
    let mut current_headers: Vec<(&str, &str)> = headers.to_vec();
    let mut response = {
        let mut hops = 0;
        loop {
            let mut request = ureq::http::Request::builder()
                .method(current_method.as_str())
                .uri(current_url.as_str());
            for (name, value) in &current_headers {
                request = request.header(*name, *value);
            }
            let reply = match current_body.as_deref() {
                Some(bytes) => agent.run(request.body(bytes.to_vec()).ok()?),
                None => agent.run(request.body(()).ok()?),
            }
            .ok()?;
            let status = reply.status().as_u16();
            if hops < MAX_SAME_ORIGIN_REDIRECTS
                && matches!(status, 301 | 302 | 303 | 307 | 308)
                && let Some(location) = reply
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                && let Some(next_url) = same_origin_redirect(&current_url, location)
            {
                hops += 1;
                current_url = next_url;
                if matches!(status, 301 | 302 | 303)
                    && !current_method.eq_ignore_ascii_case("GET")
                    && !current_method.eq_ignore_ascii_case("HEAD")
                {
                    current_method = "GET".to_string();
                    current_body = None;
                    current_headers.retain(|(name, _)| {
                        !name.eq_ignore_ascii_case("content-type")
                            && !name.eq_ignore_ascii_case("content-length")
                    });
                }
                continue;
            }
            break reply;
        }
    };
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_string())))
        .collect();
    let mut body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(limit as u64 + 1)
        .read_to_end(&mut body)
        .ok()?;
    let truncated = body.len() > limit;
    body.truncate(limit);
    Some(Answer {
        status,
        headers,
        body,
        truncated,
    })
}

#[cfg(windows)]
fn open_socket(path: &str) -> Option<std::fs::File> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        {
            Ok(pipe) => return Some(pipe),
            // Every instance of the pipe is taken for a moment.
            Err(error)
                if error.raw_os_error() == Some(231) && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

#[cfg(unix)]
fn open_socket(path: &str) -> Option<std::os::unix::net::UnixStream> {
    std::os::unix::net::UnixStream::connect(path).ok()
}

/// Plain HTTP over the socket, keeping the API's own authority, as `gh` does.
fn through_socket(
    path: &str,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    limit: usize,
) -> Option<Answer> {
    let url = Url::parse(url).ok()?;
    let authority = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str()?),
        None => url.host_str()?.to_string(),
    };
    let target = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let mut request =
        format!("{method} {target} HTTP/1.1\r\nhost: {authority}\r\nconnection: close\r\n");
    for (name, value) in headers {
        if value.contains(['\r', '\n']) {
            return None;
        }
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if body.is_some() || method != "GET" {
        request.push_str(&format!(
            "content-length: {}\r\n",
            body.map_or(0, <[u8]>::len)
        ));
    }
    request.push_str("\r\n");
    let mut request = request.into_bytes();
    request.extend_from_slice(body.unwrap_or_default());
    let path = path.to_string();
    let (sender, receiver) = mpsc::channel();
    // A pipe read cannot be timed out, so it waits on its own thread.
    std::thread::spawn(move || {
        let answer = || -> Option<Answer> {
            let mut socket = open_socket(&path)?;
            socket.write_all(&request).ok()?;
            let mut raw = Vec::new();
            let mut buffer = [0u8; 16 * 1024];
            loop {
                if let Some(answer) = parse(&raw, false) {
                    return Some(answer);
                }
                let read = socket.read(&mut buffer).ok()?;
                if read == 0 {
                    return parse(&raw, true);
                }
                raw.extend_from_slice(&buffer[..read]);
                // The head and a chunked body's framing fit in the margin.
                if raw.len() > limit + 64 * 1024 {
                    let (_, mut answer) = head(&raw)?;
                    answer.truncated = true;
                    return Some(answer);
                }
            }
        };
        let _ = sender.send(answer().map(|mut answer| {
            answer.truncated |= answer.body.len() > limit;
            answer.body.truncate(limit);
            answer
        }));
    });
    receiver.recv_timeout(TIMEOUT).ok()?
}

/// The status and headers, with the body still unread.
fn head(raw: &[u8]) -> Option<(usize, Answer)> {
    let end = raw.windows(4).position(|bytes| bytes == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..end]).ok()?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_lowercase(), value.trim().to_string()))
        .collect();
    let answer = Answer {
        status,
        headers,
        body: Vec::new(),
        truncated: false,
    };
    Some((end + 4, answer))
}

/// The response once all of it has arrived; `closed` ends an unsized body.
fn parse(raw: &[u8], closed: bool) -> Option<Answer> {
    let (start, mut answer) = head(raw)?;
    answer.body = raw[start..].to_vec();
    let status = answer.status;
    if matches!(status, 204 | 304) {
        answer.body.clear();
    } else if answer
        .header("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        answer.body = chunks(&answer.body)?;
    } else if let Some(length) = answer.header("content-length") {
        let length: usize = length.parse().ok()?;
        if answer.body.len() < length {
            return None;
        }
        answer.body.truncate(length);
    } else if !closed {
        return None;
    }
    Some(answer)
}

fn chunks(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = data.windows(2).position(|bytes| bytes == b"\r\n")?;
        let size = std::str::from_utf8(&data[..line]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        if size == 0 {
            return Some(out);
        }
        data = &data[line + 2..];
        out.extend_from_slice(data.get(..size)?);
        data = data.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::TcpListener,
        sync::atomic::{AtomicUsize, Ordering},
        thread,
    };

    #[test]
    fn same_origin_redirect_blocks_cross_host_and_downgrade() {
        assert_eq!(
            same_origin_redirect(
                "https://api.github.com/repos/old/name",
                "/repositories/123"
            )
            .as_deref(),
            Some("https://api.github.com/repositories/123")
        );
        assert!(
            same_origin_redirect(
                "https://api.github.com/repos/old/name",
                "http://api.github.com/repositories/123"
            )
            .is_none()
        );
        assert!(
            same_origin_redirect(
                "https://api.github.com/repos/old/name",
                "https://evil.example/steal"
            )
            .is_none()
        );
        assert!(
            same_origin_redirect("http://127.0.0.1:8080/a", "http://127.0.0.1:9090/b").is_none()
        );
        assert!(
            same_origin_redirect("https://api.github.com/a", "//evil.example/b").is_none()
        );
    }

    #[test]
    fn over_http_refuses_cross_port_redirect_and_keeps_auth_private() {
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_port = target_listener.local_addr().unwrap().port();
        let hits = target_hits.clone();
        thread::spawn(move || {
            for stream in target_listener.incoming().flatten() {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            }
        });

        let source_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let source_port = source_listener.local_addr().unwrap().port();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = source_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/steal\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });

        let client = agent(false);
        let url = format!("http://127.0.0.1:{source_port}/start");
        let answer = over_http(
            &client,
            "GET",
            &url,
            &[("authorization", "Bearer secret-token")],
            None,
            1024,
        )
        .unwrap();
        assert_eq!(answer.status, 302);
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        let https_only = agent(true);
        assert!(over_http(&https_only, "GET", &url, &[], None, 1024).is_none());
    }
}
