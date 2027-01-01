//! Ocean's own OAuth client for HTTP MCP servers (`mcp/McpClientOAuth.ts` and
//! `mcpApps/McpSignIn.ts`). Tokens live only in Ocean's secret store
//! (`secrets/<key>.bin`); codes, verifiers, tokens, and callback URLs are never
//! logged or echoed in errors.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::StreamExt;
use ocean_providers::live::{LiveError, LiveSession};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use crate::{secret_store, state::AppState, time};

const REFRESH_MARGIN_MS: i64 = 5 * 60_000;
const PENDING_TTL_MS: i64 = 10 * 60_000;
const DISCOVERY_TTL_MS: i64 = 10 * 60_000;
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const GATEWAY_STATUS_WAIT: Duration = Duration::from_secs(10);

const OAUTH_ERROR_CODES: &[&str] = &[
    "invalid_request",
    "invalid_client",
    "invalid_grant",
    "unauthorized_client",
    "unsupported_grant_type",
    "invalid_scope",
    "access_denied",
    "server_error",
    "temporarily_unavailable",
];

#[derive(Debug, Clone)]
pub(crate) struct OAuthError {
    pub server: String,
    pub detail: String,
    pub untrusted: bool,
    pub rejected: bool,
}

impl OAuthError {
    fn new(server: &str, detail: impl Into<String>) -> Self {
        Self {
            server: server.to_string(),
            detail: detail.into(),
            untrusted: false,
            rejected: false,
        }
    }

    fn untrusted(server: &str) -> Self {
        Self {
            server: server.to_string(),
            detail: format!(
                "{server} sends its sign-in to a server it doesn't trust. Set its OAuth issuer and token endpoint to trust them."
            ),
            untrusted: true,
            rejected: false,
        }
    }

    pub fn to_wire(&self) -> Value {
        json!({
            "_tag": "ProviderMcpSignInError",
            "server": self.server,
            "detail": self.detail,
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredToken {
    access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
    token_endpoint: String,
    client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    issued_client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    configured_client: Option<bool>,
    issuer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    basic_auth: Option<bool>,
    resource: String,
    url: String,
}

#[derive(Debug, Clone)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    scopes: Vec<String>,
    basic_auth_only: bool,
}

#[derive(Clone)]
struct PendingSignIn {
    id: u64,
    started_at: i64,
    configured_client: bool,
    state: String,
    verifier: String,
    redirect_uri: String,
    client_id: String,
    issued_client_secret: Option<String>,
    discovery: Discovery,
    url: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedServer {
    pub name: String,
    pub transport: Value,
}

impl ResolvedServer {
    pub fn url(&self) -> Option<&str> {
        (self.transport["type"] == "http")
            .then(|| self.transport["url"].as_str())
            .flatten()
    }

    fn configured_oauth(&self) -> Option<&Value> {
        (self.transport["type"] == "http")
            .then(|| self.transport.get("oauth"))
            .flatten()
            .filter(|v| v.is_object())
    }

    fn configured_client_id(&self) -> Option<&str> {
        self.configured_oauth()?["clientId"]
            .as_str()
            .filter(|s| !s.is_empty())
    }

    fn configured_secret(&self) -> Option<&str> {
        let oauth = self.configured_oauth()?;
        oauth["clientSecret"]["value"]
            .as_str()
            .filter(|s| !s.is_empty())
    }

    fn pinned_issuer(&self) -> Option<&str> {
        self.configured_oauth()?["issuer"]
            .as_str()
            .filter(|s| !s.is_empty())
    }

    fn pinned_token_endpoint(&self) -> Option<&str> {
        self.configured_oauth()?["tokenEndpoint"]
            .as_str()
            .filter(|s| !s.is_empty())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerStatus {
    SignedIn,
    SignedOut,
    NoSignIn,
    Unreachable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SignInOwner {
    Ocean,
    Agent,
}

#[derive(Default)]
struct Memory {
    pending: HashMap<String, PendingSignIn>,
    discovered: HashMap<String, (i64, Option<Discovery>)>,
    unsaved: HashMap<String, StoredToken>,
    sign_outs: HashMap<String, u64>,
    owners: HashMap<String, (u64, SignInOwner)>,
    locks: HashMap<String, Arc<AsyncMutex<()>>>,
}

#[derive(Clone)]
pub(crate) struct McpOAuth {
    memory: Arc<Mutex<Memory>>,
    next_id: Arc<AtomicU64>,
}

impl Default for McpOAuth {
    fn default() -> Self {
        Self {
            memory: Arc::new(Mutex::new(Memory::default())),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }
}

/// Shared instance scoped to the running server process.
pub(crate) fn global() -> McpOAuth {
    use std::sync::LazyLock;
    static INSTANCE: LazyLock<McpOAuth> = LazyLock::new(McpOAuth::default);
    INSTANCE.clone()
}

pub(crate) fn parse_credential_destination(text: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => {
            let lower = name.to_ascii_lowercase();
            lower == "localhost" || lower.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    (url.scheme() == "https" || (url.scheme() == "http" && loopback)).then_some(url)
}

fn origin_string(url: &Url) -> String {
    url.origin().ascii_serialization()
}

fn same_identifier(left: &str, right: &str) -> bool {
    left.trim_end_matches('/') == right.trim_end_matches('/')
}

fn configured_issuer_allowed(server: &ResolvedServer, issuer: &str) -> bool {
    if let Some(pinned) = server.pinned_issuer() {
        return same_identifier(pinned, issuer);
    }
    if server.configured_secret().is_none() {
        return true;
    }
    let (Some(issuer_url), Some(server_url)) = (
        Url::parse(issuer).ok(),
        server.url().and_then(|u| Url::parse(u).ok()),
    ) else {
        return false;
    };
    origin_string(&issuer_url) == origin_string(&server_url)
}

fn token_endpoint_trusted(server: &ResolvedServer, issuer: &str, endpoint: &str) -> bool {
    if let Some(pinned) = server.pinned_token_endpoint() {
        return Url::parse(pinned)
            .ok()
            .is_some_and(|u| u.as_str() == endpoint);
    }
    if server.configured_secret().is_none() {
        return true;
    }
    let (Some(ep_url), Some(issuer_url)) = (Url::parse(endpoint).ok(), Url::parse(issuer).ok())
    else {
        return false;
    };
    origin_string(&ep_url) == origin_string(&issuer_url)
}

fn grant_matches(
    server: &ResolvedServer,
    configured_client: bool,
    client_id: &str,
    issuer: &str,
    token_endpoint: &str,
) -> bool {
    if !token_endpoint_trusted(server, issuer, token_endpoint) {
        return false;
    }
    if !configured_client {
        return server.configured_oauth().is_none();
    }
    server.configured_client_id() == Some(client_id) && configured_issuer_allowed(server, issuer)
}

fn key_of(server: &ResolvedServer) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server.name.as_bytes());
    hasher.update(b"\0");
    hasher.update(server.url().unwrap_or_default().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("mcp-client-oauth-{hex}")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn random_base64url(byte_len: usize) -> Result<String, ()> {
    let mut bytes = vec![0u8; byte_len];
    getrandom::fill(&mut bytes).map_err(|_| ())?;
    Ok(URL_SAFE_NO_PAD.encode(&bytes))
}

fn random_loopback_port() -> Result<u16, ()> {
    let mut buf = [0u8; 4];
    getrandom::fill(&mut buf).map_err(|_| ())?;
    let span = 60_000u32 - 20_000u32 + 1;
    Ok((20_000u32 + (u32::from_le_bytes(buf) % span)) as u16)
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let a = left.as_bytes();
    let b = right.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_pasted_url(text: &str) -> Option<Url> {
    let trimmed = text.trim();
    Url::parse(trimmed)
        .ok()
        .or_else(|| Url::parse(&format!("http://{trimmed}")).ok())
}

fn http_client() -> Result<reqwest::Client, ()> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| ())
}

async fn read_capped_json(response: reqwest::Response) -> Option<Map<String, Value>> {
    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if buf.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&buf).ok()?;
    match value {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn discovery_from(
    issuer: &str,
    protected_resource: Option<&Map<String, Value>>,
    auth_server: Option<&Map<String, Value>>,
) -> Option<Discovery> {
    let auth_server = auth_server?;
    let named = auth_server.get("issuer")?.as_str()?;
    if !same_identifier(named, issuer) {
        return None;
    }
    let endpoint = |key: &str| {
        auth_server
            .get(key)
            .and_then(Value::as_str)
            .and_then(parse_credential_destination)
            .map(|u| u.to_string())
    };
    let authorization_endpoint = endpoint("authorization_endpoint")?;
    let token_endpoint = endpoint("token_endpoint")?;
    let registration_endpoint = endpoint("registration_endpoint");
    let scopes = protected_resource
        .and_then(|pr| pr.get("scopes_supported"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let methods = auth_server.get("token_endpoint_auth_methods_supported");
    let basic_auth_only = match methods {
        None => true,
        Some(Value::Array(list)) => {
            list.iter().any(|v| v == "client_secret_basic")
                && !list.iter().any(|v| v == "client_secret_post")
        }
        _ => false,
    };
    Some(Discovery {
        issuer: issuer.to_string(),
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        scopes,
        basic_auth_only,
    })
}

fn extract_resource_metadata_header(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let needle = "resource_metadata=\"";
    let start = lower.find(needle)? + needle.len();
    let rest = &value[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

impl McpOAuth {
    fn lock_for(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut mem = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mem.locks.entry(key.to_string()).or_default().clone()
    }

    async fn fetch_metadata(client: &reqwest::Client, url: &str) -> Option<Map<String, Value>> {
        let response = client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .ok()?;
        if response.status().as_u16() != 200 {
            return None;
        }
        read_capped_json(response).await
    }

    async fn challenged_metadata(
        client: &reqwest::Client,
        resource: &Url,
    ) -> Option<Map<String, Value>> {
        let response = client.get(resource.as_str()).send().await.ok()?;
        if response.status().as_u16() != 401 {
            return None;
        }
        let header = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)?
            .to_str()
            .ok()?;
        let named = extract_resource_metadata_header(header)?;
        let url = parse_credential_destination(&named)?;
        if origin_string(&url) != origin_string(resource) {
            return None;
        }
        Self::fetch_metadata(client, url.as_str()).await
    }

    async fn discover(&self, url: &str) -> Option<Discovery> {
        let now = now_ms();
        {
            let mem = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((at, value)) = mem.discovered.get(url)
                && now - *at < DISCOVERY_TTL_MS
            {
                return value.clone();
            }
        }
        let resource = parse_credential_destination(url)?;
        let client = http_client().ok()?;
        let resource_origin = origin_string(&resource);
        let resource_path = if resource.path() == "/" {
            ""
        } else {
            resource.path()
        };
        let mut protected_resource = Self::fetch_metadata(
            &client,
            &format!("{resource_origin}/.well-known/oauth-protected-resource{resource_path}"),
        )
        .await;
        if protected_resource.is_none() {
            protected_resource = Self::fetch_metadata(
                &client,
                &format!("{resource_origin}/.well-known/oauth-protected-resource"),
            )
            .await;
        }
        if protected_resource.is_none() {
            protected_resource = Self::challenged_metadata(&client, &resource).await;
        }
        if let Some(named) = protected_resource
            .as_ref()
            .and_then(|pr| pr.get("resource"))
            .and_then(Value::as_str)
            && !same_identifier(named, url)
        {
            self.cache_discovery(url, now, None);
            return None;
        }
        let issuer_text = protected_resource
            .as_ref()
            .and_then(|pr| pr.get("authorization_servers"))
            .and_then(Value::as_array)
            .and_then(|list| list.first())
            .and_then(Value::as_str)
            .unwrap_or(&resource_origin);
        let issuer = parse_credential_destination(issuer_text)?;
        let issuer_origin = origin_string(&issuer);
        let issuer_path = if issuer.path() == "/" {
            ""
        } else {
            issuer.path()
        };
        let mut auth_server = Self::fetch_metadata(
            &client,
            &format!("{issuer_origin}/.well-known/oauth-authorization-server{issuer_path}"),
        )
        .await;
        if auth_server.is_none() {
            auth_server = Self::fetch_metadata(
                &client,
                &format!("{issuer_origin}/.well-known/openid-configuration{issuer_path}"),
            )
            .await;
        }
        if auth_server.is_none() && !issuer_path.is_empty() {
            auth_server = Self::fetch_metadata(
                &client,
                &format!("{issuer_origin}{issuer_path}/.well-known/openid-configuration"),
            )
            .await;
        }
        let value = discovery_from(
            issuer.as_str(),
            protected_resource.as_ref(),
            auth_server.as_ref(),
        );
        self.cache_discovery(url, now, value.clone());
        value
    }

    fn cache_discovery(&self, url: &str, at: i64, value: Option<Discovery>) {
        let mut mem = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mem.discovered.insert(url.to_string(), (at, value));
    }

    fn read_stored(&self, state: &AppState, server: &ResolvedServer) -> Option<StoredToken> {
        let key = key_of(server);
        let held = {
            let mem = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mem.unsaved.get(&key).cloned()
        };
        let token = held.or_else(|| {
            let bytes = secret_store::get(state, &key).ok().flatten()?;
            serde_json::from_slice::<StoredToken>(&bytes).ok()
        })?;
        let url = server.url()?;
        if token.url != url {
            return None;
        }
        if !grant_matches(
            server,
            token.configured_client == Some(true),
            &token.client_id,
            &token.issuer,
            &token.token_endpoint,
        ) {
            return None;
        }
        Some(token)
    }

    fn write_stored(
        state: &AppState,
        server: &ResolvedServer,
        token: &StoredToken,
    ) -> Result<(), ()> {
        let bytes = serde_json::to_vec(token).map_err(|_| ())?;
        secret_store::set(state, &key_of(server), &bytes).map_err(|_| ())
    }

    fn forget(&self, state: &AppState, server: &ResolvedServer) {
        let key = key_of(server);
        {
            let mut mem = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mem.unsaved.remove(&key);
        }
        let _ = secret_store::remove(state, &key);
    }

    async fn register(
        server: &ResolvedServer,
        endpoint: &str,
        redirect_uri: &str,
    ) -> Result<(String, Option<String>), OAuthError> {
        let client = http_client()
            .map_err(|()| OAuthError::new(&server.name, "Couldn't create HTTP client."))?;
        let body = json!({
            "client_name": "Ocean",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        let response = client
            .post(endpoint)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|_| {
                OAuthError::new(
                    &server.name,
                    format!("Couldn't reach {}'s sign-in server.", server.name),
                )
            })?;
        let parsed = read_capped_json(response).await;
        let Some(client_id) = parsed
            .as_ref()
            .and_then(|obj| obj.get("client_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(OAuthError::new(
                &server.name,
                format!("{} didn't register Ocean as a client.", server.name),
            ));
        };
        let issued_client_secret = parsed
            .as_ref()
            .and_then(|obj| obj.get("client_secret"))
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok((client_id.to_string(), issued_client_secret))
    }

    async fn token_request(
        server: &ResolvedServer,
        endpoint: &str,
        mut form: Vec<(&str, String)>,
        client_id: &str,
        client_secret: Option<&str>,
        basic_auth_only: bool,
    ) -> Result<(String, Option<String>, Option<i64>), OAuthError> {
        let client = http_client()
            .map_err(|()| OAuthError::new(&server.name, "Couldn't create HTTP client."))?;
        form.push(("client_id", client_id.to_string()));
        let mut request = client
            .post(endpoint)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(secret) = client_secret {
            if basic_auth_only {
                let encoded_id = percent_encoding::utf8_percent_encode(
                    client_id,
                    percent_encoding::NON_ALPHANUMERIC,
                );
                let encoded_secret = percent_encoding::utf8_percent_encode(
                    secret,
                    percent_encoding::NON_ALPHANUMERIC,
                );
                request =
                    request.basic_auth(encoded_id.to_string(), Some(encoded_secret.to_string()));
            } else {
                form.push(("client_secret", secret.to_string()));
            }
        }
        let body_text = {
            let mut encoded = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in &form {
                encoded.append_pair(k, v);
            }
            encoded.finish()
        };
        let response = request
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body_text)
            .send()
            .await
            .map_err(|_| {
                OAuthError::new(
                    &server.name,
                    format!("Couldn't reach {}'s sign-in server.", server.name),
                )
            })?;
        let status = response.status().as_u16();
        let body = read_capped_json(response).await;
        if status == 200
            && let Some(access_token) = body
                .as_ref()
                .and_then(|b| b.get("access_token"))
                .and_then(Value::as_str)
        {
            let refresh_token = body
                .as_ref()
                .and_then(|b| b.get("refresh_token"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let expires_at = body
                .as_ref()
                .and_then(|b| b.get("expires_in"))
                .and_then(Value::as_f64)
                .filter(|secs| secs.is_finite())
                .map(|secs| now_ms() + (secs * 1000.0) as i64);
            return Ok((access_token.to_string(), refresh_token, expires_at));
        }
        let code = body
            .as_ref()
            .and_then(|b| b.get("error"))
            .and_then(Value::as_str)
            .filter(|sent| OAUTH_ERROR_CODES.contains(sent))
            .unwrap_or("");
        let rejected = matches!(status, 400 | 401) && code == "invalid_grant";
        let detail = if code == "invalid_client" {
            format!(
                "{} didn't accept the client. Check its client ID and secret.",
                server.name
            )
        } else if code.is_empty() {
            format!("{} didn't accept the sign-in. Start again.", server.name)
        } else {
            format!(
                "{} didn't accept the sign-in ({code}). Start again.",
                server.name
            )
        };
        Err(OAuthError {
            server: server.name.clone(),
            detail,
            untrusted: false,
            rejected,
        })
    }

    pub(crate) async fn start(&self, server: &ResolvedServer) -> Result<String, OAuthError> {
        let key = key_of(server);
        let sign_outs_at_start = {
            let mem = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mem.sign_outs.get(&key).copied().unwrap_or(0)
        };
        let Some(url) = server.url() else {
            return Err(OAuthError::new(
                &server.name,
                format!("{} runs locally; it has no sign-in.", server.name),
            ));
        };
        let Some(discovery) = self.discover(url).await else {
            return Err(OAuthError::new(
                &server.name,
                format!("{} doesn't offer an OAuth sign-in.", server.name),
            ));
        };
        if !token_endpoint_trusted(server, &discovery.issuer, &discovery.token_endpoint) {
            return Err(OAuthError::untrusted(&server.name));
        }
        let port = random_loopback_port()
            .map_err(|()| OAuthError::new(&server.name, "Couldn't start the sign-in."))?;
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let (client_id, issued_client_secret, configured_client) = if let Some(registered) =
            server.configured_client_id()
        {
            if !configured_issuer_allowed(server, &discovery.issuer) {
                return Err(OAuthError::untrusted(&server.name));
            }
            (registered.to_string(), None, true)
        } else if let Some(reg_endpoint) = discovery.registration_endpoint.as_deref() {
            let (id, secret) = Self::register(server, reg_endpoint, &redirect_uri).await?;
            (id, secret, false)
        } else {
            return Err(OAuthError::new(
                &server.name,
                format!(
                    "{} needs a client you register with it. Add its client ID (and secret) to the server.",
                    server.name
                ),
            ));
        };
        let verifier = random_base64url(32)
            .map_err(|()| OAuthError::new(&server.name, "Couldn't start the sign-in."))?;
        let state = random_base64url(16)
            .map_err(|()| OAuthError::new(&server.name, "Couldn't start the sign-in."))?;
        let challenge = pkce_challenge(&verifier);
        let mut authorization = Url::parse(&discovery.authorization_endpoint)
            .map_err(|_| OAuthError::new(&server.name, "Couldn't start the sign-in."))?;
        let is_google = authorization
            .host_str()
            .is_some_and(|host| host.ends_with("google.com"));
        {
            let mut params = authorization.query_pairs_mut();
            params.append_pair("response_type", "code");
            params.append_pair("client_id", &client_id);
            params.append_pair("redirect_uri", &redirect_uri);
            params.append_pair("state", &state);
            params.append_pair("code_challenge", &challenge);
            params.append_pair("code_challenge_method", "S256");
            params.append_pair("resource", url);
            if !discovery.scopes.is_empty() {
                params.append_pair("scope", &discovery.scopes.join(" "));
            }
            if is_google {
                params.append_pair("access_type", "offline");
                params.append_pair("prompt", "consent");
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let attempt = PendingSignIn {
            id,
            started_at: now_ms(),
            configured_client,
            state,
            verifier,
            redirect_uri,
            client_id,
            issued_client_secret,
            discovery,
            url: url.to_string(),
        };
        let mut mem = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if mem.sign_outs.get(&key).copied().unwrap_or(0) != sign_outs_at_start {
            return Err(OAuthError::new(
                &server.name,
                format!("Start the sign-in to {} again.", server.name),
            ));
        }
        mem.pending.insert(key, attempt);
        Ok(authorization.to_string())
    }

    pub(crate) async fn complete(
        &self,
        state: &AppState,
        server: &ResolvedServer,
        callback_url: &str,
    ) -> Result<(), OAuthError> {
        let key = key_of(server);
        let attempt = {
            let mem = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mem.pending.get(&key).cloned()
        };
        let Some(attempt) = attempt else {
            return Err(OAuthError::new(
                &server.name,
                format!("Start the sign-in to {} again.", server.name),
            ));
        };
        let now = now_ms();
        let valid_attempt = now - attempt.started_at <= PENDING_TTL_MS
            && Some(attempt.url.as_str()) == server.url()
            && grant_matches(
                server,
                attempt.configured_client,
                &attempt.client_id,
                &attempt.discovery.issuer,
                &attempt.discovery.token_endpoint,
            );
        if !valid_attempt {
            let mut mem = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if mem.pending.get(&key).is_some_and(|p| p.id == attempt.id) {
                mem.pending.remove(&key);
            }
            return Err(OAuthError::new(
                &server.name,
                format!("Start the sign-in to {} again.", server.name),
            ));
        }
        let Some(callback) = parse_pasted_url(callback_url) else {
            return Err(OAuthError::new(
                &server.name,
                "That isn't an address. Paste the whole address from your browser.",
            ));
        };
        let callback_base = format!("{}{}", origin_string(&callback), callback.path());
        let received_state = callback
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned());
        if callback_base != attempt.redirect_uri
            || received_state
                .as_deref()
                .is_none_or(|s| !constant_time_eq(s, &attempt.state))
        {
            return Err(OAuthError::new(
                &server.name,
                "That address isn't from this sign-in. Paste the address your browser went to after you approved.",
            ));
        }
        let code = callback
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.into_owned());
        let Some(code) = code else {
            let err = callback
                .query_pairs()
                .find(|(k, _)| k == "error")
                .map(|(_, v)| v.into_owned());
            let detail = if err.as_deref() == Some("access_denied") {
                format!("The sign-in to {} was declined.", server.name)
            } else {
                format!("{} didn't finish the sign-in. Start again.", server.name)
            };
            return Err(OAuthError::new(&server.name, detail));
        };
        let client_secret = attempt.issued_client_secret.as_deref().or_else(|| {
            if attempt.configured_client {
                server.configured_secret()
            } else {
                None
            }
        });
        let (access_token, refresh_token, expires_at) = Self::token_request(
            server,
            &attempt.discovery.token_endpoint,
            vec![
                ("grant_type", "authorization_code".to_string()),
                ("code", code),
                ("redirect_uri", attempt.redirect_uri.clone()),
                ("code_verifier", attempt.verifier.clone()),
                ("resource", attempt.url.clone()),
            ],
            &attempt.client_id,
            client_secret,
            attempt.discovery.basic_auth_only,
        )
        .await?;
        let grant = StoredToken {
            access_token,
            refresh_token,
            expires_at,
            token_endpoint: attempt.discovery.token_endpoint.clone(),
            client_id: attempt.client_id.clone(),
            issued_client_secret: attempt.issued_client_secret.clone(),
            configured_client: attempt.configured_client.then_some(true),
            issuer: attempt.discovery.issuer.clone(),
            basic_auth: attempt.discovery.basic_auth_only.then_some(true),
            resource: attempt.url.clone(),
            url: attempt.url.clone(),
        };
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;
        {
            let mem = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if mem.pending.get(&key).is_none_or(|p| p.id != attempt.id) {
                return Err(OAuthError::new(
                    &server.name,
                    format!("Start the sign-in to {} again.", server.name),
                ));
            }
        }
        Self::write_stored(state, server, &grant).map_err(|()| {
            OAuthError::new(
                &server.name,
                format!("Couldn't save the sign-in to {}.", server.name),
            )
        })?;
        let mut mem = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mem.unsaved.remove(&key);
        if mem.pending.get(&key).is_some_and(|p| p.id == attempt.id) {
            mem.pending.remove(&key);
        }
        Ok(())
    }

    pub(crate) fn holds_token(&self, state: &AppState, server: &ResolvedServer) -> bool {
        let Some(token) = self.read_stored(state, server) else {
            return false;
        };
        token.refresh_token.is_some() || token.expires_at.is_none_or(|exp| exp > now_ms())
    }

    async fn fresh_token(&self, state: &AppState, server: &ResolvedServer) -> Option<StoredToken> {
        let key = key_of(server);
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;
        let token = self.read_stored(state, server)?;
        let now = now_ms();
        if token
            .expires_at
            .is_none_or(|exp| exp - now > REFRESH_MARGIN_MS)
        {
            let unsaved = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .unsaved
                .contains_key(&key);
            if unsaved && Self::write_stored(state, server, &token).is_ok() {
                self.memory
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .unsaved
                    .remove(&key);
            }
            return Some(token);
        }
        let Some(refresh_token) = token.refresh_token.clone() else {
            if token.expires_at.is_some_and(|exp| exp > now) {
                return Some(token);
            }
            self.forget(state, server);
            return None;
        };
        let secret = token.issued_client_secret.as_deref().or_else(|| {
            if token.configured_client == Some(true) {
                server.configured_secret()
            } else {
                None
            }
        });
        match Self::token_request(
            server,
            &token.token_endpoint,
            vec![
                ("grant_type", "refresh_token".to_string()),
                ("refresh_token", refresh_token),
                ("resource", token.resource.clone()),
            ],
            &token.client_id,
            secret,
            token.basic_auth == Some(true),
        )
        .await
        {
            Ok((access_token, next_refresh, expires_at)) => {
                let next = StoredToken {
                    access_token,
                    refresh_token: next_refresh.or(token.refresh_token),
                    expires_at,
                    ..token
                };
                if Self::write_stored(state, server, &next).is_ok() {
                    let mut mem = self
                        .memory
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    mem.unsaved.remove(&key);
                } else {
                    let mut mem = self
                        .memory
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    mem.unsaved.insert(key, next.clone());
                }
                Some(next)
            }
            Err(err) => {
                let after = now_ms();
                let usable = token
                    .expires_at
                    .is_some_and(|exp| exp > after)
                    .then_some(token);
                if err.rejected && usable.is_none() {
                    self.forget(state, server);
                }
                usable
            }
        }
    }

    pub(crate) async fn status(
        &self,
        state: &AppState,
        server: &ResolvedServer,
    ) -> Option<ServerStatus> {
        let url = server.url()?;
        if self.fresh_token(state, server).await.is_some() {
            return Some(ServerStatus::SignedIn);
        }
        if self.discover(url).await.is_some() {
            return Some(ServerStatus::SignedOut);
        }
        let client = http_client().ok()?;
        match client.head(url).send().await {
            Ok(_) => Some(ServerStatus::NoSignIn),
            Err(_) => {
                let mut mem = self
                    .memory
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                mem.discovered.remove(url);
                Some(ServerStatus::Unreachable)
            }
        }
    }

    pub(crate) async fn status_bounded(
        &self,
        state: &AppState,
        server: &ResolvedServer,
    ) -> Option<ServerStatus> {
        tokio::time::timeout(GATEWAY_STATUS_WAIT, self.status(state, server))
            .await
            .unwrap_or(Some(ServerStatus::Unreachable))
    }

    pub(crate) async fn sign_out(
        &self,
        state: &AppState,
        server: &ResolvedServer,
    ) -> Result<(), OAuthError> {
        let key = key_of(server);
        let lock = self.lock_for(&key);
        let _guard = lock.lock().await;
        {
            let mut mem = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let count = mem.sign_outs.entry(key.clone()).or_insert(0);
            *count += 1;
            mem.pending.remove(&key);
        }
        secret_store::remove(state, &key).map_err(|_| {
            OAuthError::new(
                &server.name,
                format!("Couldn't sign out of {}.", server.name),
            )
        })?;
        let mut mem = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mem.unsaved.remove(&key);
        Ok(())
    }

    fn set_owner(&self, key: &str, owner: SignInOwner) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut mem = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mem.owners.insert(key.to_string(), (id, owner));
    }

    fn get_owner(&self, key: &str) -> Option<(u64, SignInOwner)> {
        let mem = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mem.owners.get(key).copied()
    }

    fn clear_owner_if(&self, key: &str, id: u64) {
        let mut mem = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if mem.owners.get(key).is_some_and(|(cur, _)| *cur == id) {
            mem.owners.remove(key);
        }
    }
}

fn configured_servers(
    settings: &Value,
    project_id: Option<&str>,
) -> (bool, Vec<ResolvedServer>, HashSet<String>) {
    let enabled = settings["mcpGatewayEnabled"] == true;
    let empty = Map::new();
    let env_map = settings["mcpServers"].as_object().unwrap_or(&empty);
    let proj_map = project_id
        .and_then(|id| settings["projectSettingsOverrides"][id]["mcpServers"].as_object())
        .unwrap_or(&empty);
    let own = if project_id.is_some() {
        proj_map
    } else {
        env_map
    };
    let mut switched_on = HashSet::new();
    for name in own.keys() {
        let on = proj_map
            .get(name)
            .or_else(|| env_map.get(name))
            .is_some_and(|entry| entry["enabled"] == true);
        if on {
            switched_on.insert(name.clone());
        }
    }
    let mut servers: Vec<ResolvedServer> = own
        .iter()
        .filter(|(_, entry)| entry.get("transport").is_some_and(|t| !t.is_null()))
        .map(|(name, entry)| ResolvedServer {
            name: name.clone(),
            transport: entry["transport"].clone(),
        })
        .collect();
    servers.sort_by(|a, b| ocean_git::refs::compare_names(&a.name, &b.name));
    (enabled, servers, switched_on)
}

fn unavailable_reason(
    enabled: bool,
    switched_on: &HashSet<String>,
    server: &ResolvedServer,
) -> Option<&'static str> {
    if server.transport["type"] != "http" {
        Some("runs-locally")
    } else if !switched_on.contains(&server.name) {
        Some("turned-off")
    } else if parse_credential_destination(server.url().unwrap_or_default()).is_none() {
        Some("insecure-address")
    } else if !enabled {
        Some("labs-off")
    } else {
        None
    }
}

fn gateway_server(
    settings: &Value,
    name: &str,
    project_id: Option<&str>,
) -> Result<ResolvedServer, OAuthError> {
    let (enabled, servers, switched_on) = configured_servers(settings, project_id);
    let Some(server) = servers.into_iter().find(|s| s.name == name) else {
        let detail = if project_id.is_none() {
            format!("{name} isn't one of this environment's servers.")
        } else {
            format!("{name} isn't one of this project's servers.")
        };
        return Err(OAuthError::new(name, detail));
    };
    match unavailable_reason(enabled, &switched_on, &server) {
        Some("labs-off") => Err(OAuthError::new(
            name,
            "Turn on Labs → MCP gateway to sign servers in here.",
        )),
        Some(_) => Err(OAuthError::new(
            name,
            format!("Ocean can't sign {name} in for the gateway."),
        )),
        None => Ok(server),
    }
}

fn clear_dismissed(state: &AppState, server_name: &str) {
    let current = state.settings.snapshot().settings;
    let Some(list) = current["dismissedMcpSignIns"].as_array() else {
        return;
    };
    if !list.iter().any(|v| v.as_str() == Some(server_name)) {
        return;
    }
    let next: Vec<Value> = list
        .iter()
        .filter(|v| v.as_str() != Some(server_name))
        .cloned()
        .collect();
    let mut patch = Map::new();
    patch.insert("dismissedMcpSignIns".to_string(), Value::Array(next));
    let _ = state.settings.apply_patch(&patch, None);
}

fn other_config_uses(
    state: &AppState,
    oauth: &McpOAuth,
    settings: &Value,
    name: &str,
    transport: &Value,
    excluded_project: Option<&str>,
) -> bool {
    let Some(url) = (transport["type"] == "http")
        .then(|| transport["url"].as_str())
        .flatten()
    else {
        return false;
    };
    let mut others = Vec::new();
    if let Some(overrides) = settings["projectSettingsOverrides"].as_object() {
        for (id, entry) in overrides {
            if Some(id.as_str()) == excluded_project {
                continue;
            }
            if let Some(own) = entry
                .get("mcpServers")
                .and_then(|s| s.get(name))
                .and_then(|s| s.get("transport"))
                && own["type"] == "http"
            {
                others.push(ResolvedServer {
                    name: name.to_string(),
                    transport: own.clone(),
                });
            }
        }
    }
    if excluded_project.is_some()
        && let Some(env_t) = settings
            .get("mcpServers")
            .and_then(|s| s.get(name))
            .and_then(|s| s.get("transport"))
        && env_t["type"] == "http"
    {
        others.push(ResolvedServer {
            name: name.to_string(),
            transport: env_t.clone(),
        });
    }
    others
        .iter()
        .any(|server| server.url() == Some(url) && oauth.holds_token(state, server))
}

fn thread_project_id(state: &AppState, thread_id: &str) -> Option<String> {
    let db_path = state.db_path.as_deref()?;
    let store = crate::storage::Store::open(db_path).ok()?;
    let (_, proj) = store.read_thread_snapshot(thread_id).ok().flatten()?;
    proj["thread"]["projectId"].as_str().map(str::to_string)
}

fn resolve_thread_gateway_server(
    state: &AppState,
    thread_id: &str,
    server_name: &str,
) -> Option<ResolvedServer> {
    let settings = state.settings.snapshot().settings;
    if settings["mcpGatewayEnabled"] != true {
        return None;
    }
    let project_id = thread_project_id(state, thread_id);
    if let Some(pid) = project_id.as_deref()
        && let Some(entry) =
            settings["projectSettingsOverrides"][pid]["mcpServers"].get(server_name)
        && entry["enabled"] == true
        && entry["transport"]["type"] == "http"
        && parse_credential_destination(entry["transport"]["url"].as_str().unwrap_or_default())
            .is_some()
    {
        return Some(ResolvedServer {
            name: server_name.to_string(),
            transport: entry["transport"].clone(),
        });
    }
    let entry = settings["mcpServers"].get(server_name)?;
    if entry["enabled"] != true || entry["transport"]["type"] != "http" {
        return None;
    }
    parse_credential_destination(entry["transport"]["url"].as_str().unwrap_or_default())?;
    Some(ResolvedServer {
        name: server_name.to_string(),
        transport: entry["transport"].clone(),
    })
}

pub(crate) async fn gateway_sign_in_start(
    state: &AppState,
    name: &str,
    project_id: Option<&str>,
) -> Result<Value, Value> {
    let settings = state.settings.snapshot().settings;
    let server = gateway_server(&settings, name, project_id).map_err(|e| e.to_wire())?;
    let oauth = global();
    let authorization_url = oauth.start(&server).await.map_err(|e| e.to_wire())?;
    Ok(json!({ "authorizationUrl": authorization_url }))
}

pub(crate) async fn gateway_sign_in_complete(
    state: &AppState,
    name: &str,
    project_id: Option<&str>,
    callback_url: &str,
) -> Result<Value, Value> {
    let settings = state.settings.snapshot().settings;
    let server = gateway_server(&settings, name, project_id).map_err(|e| e.to_wire())?;
    let oauth = global();
    oauth
        .complete(state, &server, callback_url)
        .await
        .map_err(|e| e.to_wire())?;
    clear_dismissed(state, name);
    Ok(json!({ "signedInAt": time::now_iso_utc() }))
}

pub(crate) async fn gateway_sign_out(
    state: &AppState,
    name: &str,
    project_id: Option<&str>,
    removing_from: Option<Option<&str>>,
) -> Result<Value, Value> {
    let settings = state.settings.snapshot().settings;
    let target_project = match removing_from {
        Some(excluded) => excluded,
        None => project_id,
    };
    let transport = match target_project {
        None => settings["mcpServers"]
            .get(name)
            .and_then(|s| s.get("transport")),
        Some(pid) => settings["projectSettingsOverrides"][pid]["mcpServers"]
            .get(name)
            .and_then(|s| s.get("transport")),
    };
    let Some(transport) = transport.filter(|t| !t.is_null()) else {
        return Err(OAuthError::new(name, format!("{name} isn't configured here.")).to_wire());
    };
    let oauth = global();
    if let Some(excluded) = removing_from
        && other_config_uses(state, &oauth, &settings, name, transport, excluded)
    {
        return Ok(Value::Null);
    }
    let server = ResolvedServer {
        name: name.to_string(),
        transport: transport.clone(),
    };
    oauth
        .sign_out(state, &server)
        .await
        .map_err(|e| e.to_wire())?;
    Ok(Value::Null)
}

pub(crate) async fn provider_sign_in_start(
    state: &AppState,
    thread_id: &str,
    provider_thread_id: &str,
    server_name: &str,
) -> Result<Value, Value> {
    let oauth = global();
    let owner_key = format!("{thread_id}\0{provider_thread_id}\0{server_name}");
    let mut refused = None;
    if let Some(server) = resolve_thread_gateway_server(state, thread_id, server_name) {
        match oauth.start(&server).await {
            Ok(authorization_url) => {
                oauth.set_owner(&owner_key, SignInOwner::Ocean);
                return Ok(json!({
                    "authorizationUrl": authorization_url,
                    "signedInAt": Value::Null,
                }));
            }
            Err(err) if err.untrusted => return Err(err.to_wire()),
            // Ocean can't sign this one in; the agent's own sign-in still can.
            Err(err) => refused = Some(err),
        }
    }
    let (provider_thread, session) = agent_session(state, thread_id, provider_thread_id)
        .await
        .ok_or_else(|| {
            refused
                .unwrap_or_else(|| session_over(server_name))
                .to_wire()
        })?;
    let input = json!({ "providerThread": provider_thread, "server": server_name });
    let started = session.start_mcp_sign_in(&input).await.map_err(|error| {
        let fallback = format!("Couldn't start the sign-in to {server_name}.");
        agent_refusal(server_name, error, fallback)
    })?;
    oauth.set_owner(&owner_key, SignInOwner::Agent);
    let url = started["authorizationUrl"].clone();
    let signed_in_at = if url.is_null() {
        clear_dismissed(state, server_name);
        json!(time::now_iso_utc())
    } else {
        Value::Null
    };
    Ok(json!({ "authorizationUrl": url, "signedInAt": signed_in_at }))
}

/// The live session and provider thread that a chat's sign-in card names.
async fn agent_session(
    state: &AppState,
    thread_id: &str,
    provider_thread_id: &str,
) -> Option<(Value, Arc<dyn LiveSession>)> {
    let db_path = state.db_path.clone()?;
    let chat = state.chat.as_ref()?;
    let thread_id = thread_id.to_string();
    let (_, projection) = tokio::task::spawn_blocking(move || {
        crate::storage::Store::open(&db_path)
            .and_then(|store| store.read_thread_snapshot(&thread_id))
    })
    .await
    .ok()?
    .ok()??;
    let provider_thread = projection["providerThreads"]
        .as_array()?
        .iter()
        .find(|thread| thread["id"] == provider_thread_id)?;
    let session = chat
        .engine
        .session(provider_thread["providerSessionId"].as_str()?)?;
    Some((provider_thread.clone(), session))
}

fn session_over(server: &str) -> OAuthError {
    OAuthError::new(
        server,
        "The agent session has ended. Send a message, then sign in again.",
    )
}

/// What a client is told when the agent's own sign-in fails: the adapter's
/// sign-in messages, and otherwise a line that can't echo an address or a token.
fn agent_refusal(server: &str, error: LiveError, fallback: String) -> Value {
    let refusal = match error {
        LiveError::Unsupported(_) => {
            OAuthError::new(server, "This agent can't sign MCP servers in from Ocean.")
        }
        LiveError::Ended(_) => session_over(server),
        LiveError::Invalid(detail) => OAuthError::new(server, detail),
        error => {
            eprintln!("MCP sign-in to {server} failed: {error}");
            OAuthError::new(server, fallback)
        }
    };
    refusal.to_wire()
}

pub(crate) async fn provider_sign_in_complete(
    state: &AppState,
    thread_id: &str,
    provider_thread_id: &str,
    server_name: &str,
    callback_url: &str,
) -> Result<Value, Value> {
    let oauth = global();
    let owner_key = format!("{thread_id}\0{provider_thread_id}\0{server_name}");
    let start_again = || {
        OAuthError::new(
            server_name,
            format!("Start the sign-in to {server_name} again."),
        )
        .to_wire()
    };
    let (owner_id, owner) = oauth.get_owner(&owner_key).ok_or_else(start_again)?;
    match owner {
        SignInOwner::Ocean => {
            let Some(server) = resolve_thread_gateway_server(state, thread_id, server_name) else {
                oauth.clear_owner_if(&owner_key, owner_id);
                return Err(start_again());
            };
            oauth
                .complete(state, &server, callback_url)
                .await
                .map_err(|e| e.to_wire())?;
            oauth.clear_owner_if(&owner_key, owner_id);
        }
        SignInOwner::Agent => {
            let (provider_thread, session) = agent_session(state, thread_id, provider_thread_id)
                .await
                .ok_or_else(|| session_over(server_name).to_wire())?;
            let input = json!({
                "providerThread": provider_thread,
                "server": server_name,
                "callbackUrl": callback_url,
            });
            session
                .complete_mcp_sign_in(&input)
                .await
                .map_err(|error| {
                    let fallback = format!("Couldn't finish the sign-in to {server_name}.");
                    agent_refusal(server_name, error, fallback)
                })?;
        }
    }
    clear_dismissed(state, server_name);
    Ok(json!({ "signedInAt": time::now_iso_utc() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_matches_node_sha256_prefix() {
        let server = ResolvedServer {
            name: "demo".into(),
            transport: json!({ "type": "http", "url": "http://127.0.0.1:9999/mcp" }),
        };
        let key = key_of(&server);
        assert!(key.starts_with("mcp-client-oauth-"));
        assert_eq!(key.len(), "mcp-client-oauth-".len() + 32);
    }

    #[test]
    fn destination_policy_allows_https_and_loopback_only() {
        assert!(parse_credential_destination("https://example.com/mcp").is_some());
        assert!(parse_credential_destination("http://127.0.0.1:8080/mcp").is_some());
        assert!(parse_credential_destination("http://localhost:8080/mcp").is_some());
        assert!(parse_credential_destination("http://[::1]:8080/mcp").is_some());
        assert!(parse_credential_destination("http://example.com/mcp").is_none());
        assert!(parse_credential_destination("https://user:pass@example.com/mcp").is_none());
    }

    #[test]
    fn pkce_challenge_is_s256_base64url() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn constant_time_eq_checks_length_and_bytes() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
    }

    #[test]
    fn discovery_checks_issuer_and_unsafe_endpoints() {
        let pr = json!({ "scopes_supported": ["read", "write"] });
        let auth = json!({
            "issuer": "http://127.0.0.1:4000",
            "authorization_endpoint": "http://127.0.0.1:4000/authorize",
            "token_endpoint": "http://127.0.0.1:4000/token",
            "registration_endpoint": "http://127.0.0.1:4000/register",
        });
        let found = discovery_from("http://127.0.0.1:4000/", pr.as_object(), auth.as_object());
        assert!(found.is_some());
        let bad = json!({
            "issuer": "http://127.0.0.1:4000",
            "authorization_endpoint": "http://evil.example/authorize",
            "token_endpoint": "http://127.0.0.1:4000/token",
        });
        assert!(
            discovery_from("http://127.0.0.1:4000/", pr.as_object(), bad.as_object()).is_none()
        );
        let wrong_issuer = json!({
            "issuer": "http://127.0.0.1:5000",
            "authorization_endpoint": "http://127.0.0.1:4000/authorize",
            "token_endpoint": "http://127.0.0.1:4000/token",
        });
        assert!(
            discovery_from(
                "http://127.0.0.1:4000/",
                pr.as_object(),
                wrong_issuer.as_object()
            )
            .is_none()
        );
    }
}
