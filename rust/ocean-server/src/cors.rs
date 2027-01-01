//! Node's browser CORS rules (`httpCors.ts`). The packaged desktop window is
//! its own origin and calls the server across it with a bearer token.

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

const METHODS: &str = "GET, POST, OPTIONS";
const HEADERS: &str = "authorization,b3,traceparent,content-type,content-encoding,dpop,\
if-none-match,if-modified-since,range,x-ocean-orchestration-protocol";
const EXPOSED: &str = "etag,content-range,content-encoding";
const DESKTOP_ORIGINS: [&str; 2] = ["ocean://app", "ocean-dev://app"];

/// The origins a development server may name with credentials; empty otherwise,
/// and then every origin is answered without them.
#[derive(Clone, Default)]
pub struct Cors {
    credentialed: Arc<Vec<String>>,
}

impl Cors {
    pub fn from_env() -> Self {
        let read = |name: &str| std::env::var(name).unwrap_or_default();
        let Some(dev) = origin_of(&read("VITE_DEV_SERVER_URL")) else {
            return Self::default();
        };
        let allowed = read("OCEAN_DEV_ALLOWED_ORIGINS");
        let credentialed = std::iter::once(dev)
            .chain(DESKTOP_ORIGINS.map(String::from))
            .chain(
                allowed
                    .split(',')
                    .map(str::trim)
                    .filter(|origin| !origin.is_empty())
                    .map(String::from),
            )
            .collect();
        Self {
            credentialed: Arc::new(credentialed),
        }
    }

    fn headers(&self, origin: Option<&HeaderValue>, preflight: bool) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let mut set = |name: HeaderName, value: HeaderValue| {
            headers.insert(name, value);
        };
        let text = HeaderValue::from_static;
        let dev = !self.credentialed.is_empty();
        // A development server answers a request without an origin as any
        // other server does, but says the answer depends on the origin.
        if dev && let Some(origin) = origin {
            set(header::VARY, text("Origin"));
            if self
                .credentialed
                .iter()
                .any(|allowed| origin == allowed.as_str())
            {
                set(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
            }
            set(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, text("true"));
        } else {
            set(header::ACCESS_CONTROL_ALLOW_ORIGIN, text("*"));
        }
        if dev {
            set(header::VARY, text("Origin"));
        }
        set(header::ACCESS_CONTROL_EXPOSE_HEADERS, text(EXPOSED));
        if preflight {
            set(header::ACCESS_CONTROL_ALLOW_METHODS, text(METHODS));
            set(header::ACCESS_CONTROL_MAX_AGE, text("600"));
            set(header::ACCESS_CONTROL_ALLOW_HEADERS, text(HEADERS));
        }
        headers
    }
}

fn origin_of(url: &str) -> Option<String> {
    let uri: axum::http::Uri = url.parse().ok()?;
    Some(format!("{}://{}", uri.scheme_str()?, uri.authority()?))
}

pub async fn apply(State(cors): State<Cors>, request: Request, next: Next) -> Response {
    // No browser is a client of MCP, so it gets no CORS answers, as in Node.
    if request.uri().path() == "/mcp" {
        return next.run(request).await;
    }
    let origin = request.headers().get(header::ORIGIN).cloned();
    if request.method() == Method::OPTIONS {
        return (StatusCode::NO_CONTENT, cors.headers(origin.as_ref(), true)).into_response();
    }
    let mut response = next.run(request).await;
    for (name, value) in &cors.headers(origin.as_ref(), false) {
        if name == header::VARY {
            response.headers_mut().append(name, value.clone());
        } else {
            response.headers_mut().insert(name, value.clone());
        }
    }
    response
}
