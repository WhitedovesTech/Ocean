//! Antigravity OAuth authorization URL extraction from stdout/stderr streams.

use regex_lite::Regex;

const MAX_AUTH_URL_LEN: usize = 16_384;

/// Extracts a Google/HTTPS OAuth authorization URL from a diagnostic chunk.
pub fn extract_authorization_url(text: &str) -> Option<String> {
    let re = Regex::new(r#"https://accounts\.google\.com/o/oauth2/[^\s'"<>]+"#).ok()?;
    let m = re.find(text)?;
    let url = m.as_str().trim_end_matches([',', '.', ';', ')']);
    if url.len() <= MAX_AUTH_URL_LEN {
        Some(url.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_oauth_url_from_stderr_line() {
        let line = "Open https://accounts.google.com/o/oauth2/v2/auth?client_id=abc&scope=openid to sign in.\n";
        assert_eq!(
            extract_authorization_url(line),
            Some("https://accounts.google.com/o/oauth2/v2/auth?client_id=abc&scope=openid".into())
        );
        assert_eq!(extract_authorization_url("no link here"), None);
    }
}
