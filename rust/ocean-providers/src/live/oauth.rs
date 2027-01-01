//! The address a browser comes back to after an MCP sign-in, as Node's
//! `oauthCallback.ts` reads it.

use std::time::Duration;

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

/// The longest pasted address Node accepts.
const MAX_LENGTH: usize = 16_384;
const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];

/// An `http` or `https` address, as far as the checks here need it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Address {
    scheme: String,
    /// Credentials were written into the address.
    user: bool,
    pub(super) hostname: String,
    port: u16,
    path: String,
    query: String,
    fragment: String,
}

impl Address {
    /// `host:port`, without a default port.
    pub(super) fn host(&self) -> String {
        if self.port == default_port(&self.scheme) {
            self.hostname.clone()
        } else {
            format!("{}:{}", self.hostname, self.port)
        }
    }

    pub(super) fn text(&self) -> String {
        let mut text = format!("{}://{}{}", self.scheme, self.host(), self.path);
        if !self.query.is_empty() {
            text.push('?');
            text.push_str(&self.query);
        }
        if !self.fragment.is_empty() {
            text.push('#');
            text.push_str(&self.fragment);
        }
        text
    }

    pub(super) fn loopback(&self) -> bool {
        LOOPBACK.contains(&self.hostname.as_str())
    }
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "https" { 443 } else { 80 }
}

pub(super) fn parse(value: &str) -> Option<Address> {
    // A browser reads a backslash as a slash in these addresses.
    let value = value.trim().replace('\\', "/");
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let (scheme, rest) = value.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, rest) = rest.split_at(end);
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, host)) => (!user.is_empty(), host),
        None => (false, authority),
    };
    let (hostname, port) = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => (name, Some(port)),
        _ => (host, None),
    };
    let port = match port {
        Some("") | None => default_port(&scheme),
        Some(port) => port.parse().ok()?,
    };
    if hostname.is_empty() {
        return None;
    }
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    Some(Address {
        user,
        hostname: hostname.to_ascii_lowercase(),
        port,
        path: if path.is_empty() { "/" } else { path }.to_string(),
        query: query.to_string(),
        fragment: fragment.to_string(),
        scheme,
    })
}

/// `pastedUrl`: an address bar can hide the scheme.
pub(super) fn pasted(value: &str, scheme: &str) -> Option<Address> {
    let value = value.trim();
    let named = value.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    if named {
        parse(value)
    } else {
        parse(&format!("{scheme}://{value}"))
    }
}

pub(super) fn query_value(address: &Address, name: &str) -> Vec<String> {
    form_urlencoded::parse(address.query.as_bytes())
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}

/// `oauthCallbackUrl`: `value` as the callback of the sign-in that asked for
/// `redirect_uri` with `state`.
pub(super) fn callback(value: &str, redirect_uri: &str, state: &str) -> Option<Address> {
    if value.len() > MAX_LENGTH {
        return None;
    }
    let expected = parse(redirect_uri)?;
    let callback = pasted(value, &expected.scheme)?;
    let states = query_value(&callback, "state");
    let codes = query_value(&callback, "code");
    let errors = query_value(&callback, "error");
    let answered = |values: &[String]| values.len() == 1 && !values[0].is_empty();
    let ours = callback.scheme == expected.scheme
        && callback.hostname == expected.hostname
        && callback.port == expected.port
        && callback.path == expected.path
        && !callback.user
        && callback.fragment.is_empty()
        && states.len() == 1
        && states[0] == state
        && (answered(&codes) && errors.is_empty() || answered(&errors) && codes.is_empty());
    ours.then_some(callback)
}

/// Opens a loopback callback address; true when something there answered.
pub(super) async fn visit(address: &Address, deadline: Duration) -> bool {
    if !address.loopback() || address.scheme != "http" {
        return false;
    }
    let host = address.hostname.trim_matches(['[', ']']);
    let mut target = address.path.clone();
    if !address.query.is_empty() {
        target.push('?');
        target.push_str(&address.query);
    }
    let request = format!(
        "GET {target} HTTP/1.1\r\nHost: {}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        address.host()
    );
    let asked = async {
        let mut stream = TcpStream::connect((host, address.port)).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut first = [0u8; 16];
        stream.read(&mut first).await
    };
    matches!(tokio::time::timeout(deadline, asked).await, Ok(Ok(read)) if read > 0)
}

#[cfg(test)]
mod tests {
    use super::callback;

    #[test]
    fn takes_only_its_own_callback() {
        let redirect = "http://127.0.0.1:1455/callback/abc";
        let ours = |value: &str| callback(value, redirect, "s 1").is_some();
        assert!(ours("http://127.0.0.1:1455/callback/abc?code=x&state=s+1"));
        assert!(ours("127.0.0.1:1455/callback/abc?error=denied&state=s%201"));
        for wrong in [
            "http://127.0.0.1:1456/callback/abc?code=x&state=s+1",
            "http://evil.test/callback/abc?code=x&state=s+1",
            "http://127.0.0.1:1455@evil.test/callback/abc?code=x&state=s+1",
            "http://evil.test@127.0.0.1:1455/callback/abc?code=x&state=s+1",
            "http://evil.test\\@127.0.0.1:1455/callback/abc?code=x&state=s+1",
            "http://127.0.0.1:1455/callback/other?code=x&state=s+1",
            "http://127.0.0.1:1455/callback/abc?code=x&state=other",
            "http://127.0.0.1:1455/callback/abc?state=s+1",
            "http://127.0.0.1:1455/callback/abc?code=x&error=y&state=s+1",
            "http://127.0.0.1:1455/callback/abc?code=x&state=s+1#f",
        ] {
            assert!(!ours(wrong), "{wrong}");
        }
    }
}
