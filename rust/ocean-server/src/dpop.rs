use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{Signature, VerifyingKey, signature::hazmat::PrehashVerifier};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::time;

const DPOP_TYP: &str = "dpop+jwt";
const DPOP_ALG: &str = "ES256";
const MAX_CLOCK_SKEW_SECS: i64 = 300;
pub const DPOP_REPLAY_MARKER_PREFIX: &str = "dpop-proof-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDpopProof {
    pub thumbprint: String,
    pub jti: String,
    pub iat: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DpopError {
    MissingProof,
    MalformedProof,
    KeyMismatch,
    RequestMismatch,
    TokenMismatch,
    TimeWindow,
    Replay,
    InvalidProof,
}

impl DpopError {
    pub fn wire_reason(self) -> &'static str {
        match self {
            Self::MissingProof | Self::MalformedProof | Self::InvalidProof => "invalid_proof",
            Self::KeyMismatch => "key_mismatch",
            Self::RequestMismatch => "request_mismatch",
            Self::TokenMismatch => "token_mismatch",
            Self::TimeWindow => "time_window",
            Self::Replay => "replay",
        }
    }
}

#[derive(Debug, Deserialize)]
struct DpopJwk {
    kty: String,
    crv: String,
    x: String,
    y: String,
    #[serde(default)]
    d: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct DpopHeader {
    typ: String,
    alg: String,
    jwk: DpopJwk,
}

#[derive(Debug, Deserialize)]
struct DpopPayload {
    htm: String,
    htu: String,
    jti: String,
    iat: i64,
    #[serde(default)]
    ath: Option<String>,
}

pub fn normalize_dpop_htu(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if scheme_lc != "http" && scheme_lc != "https" {
        return None;
    }
    let without_frag = rest.split('#').next().unwrap_or(rest);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let (authority, path) = match without_query.find('/') {
        Some(idx) => (&without_query[..idx], &without_query[idx..]),
        None => (without_query, "/"),
    };
    if authority.is_empty() {
        return None;
    }
    let authority_norm = normalize_authority(&scheme_lc, authority);
    Some(format!("{scheme_lc}://{authority_norm}{path}"))
}

fn normalize_authority(scheme: &str, authority: &str) -> String {
    let lower = authority.to_ascii_lowercase();
    if scheme == "http"
        && let Some(stripped) = lower.strip_suffix(":80")
    {
        return stripped.to_string();
    }
    if scheme == "https"
        && let Some(stripped) = lower.strip_suffix(":443")
    {
        return stripped.to_string();
    }
    lower
}

pub fn compute_jwk_thumbprint(kty: &str, crv: &str, x: &str, y: &str) -> String {
    // RFC 7638 canonical member order: crv, kty, x, y.
    let canonical = serde_json::json!({
        "crv": crv,
        "kty": kty,
        "x": x,
        "y": y
    });
    let serialized = format!(
        r#"{{"crv":{},"kty":{},"x":{},"y":{}}}"#,
        canonical["crv"], canonical["kty"], canonical["x"], canonical["y"]
    );
    URL_SAFE_NO_PAD.encode(Sha256::digest(serialized.as_bytes()))
}

pub fn compute_access_token_hash(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn decode_canonical_b64url(input: &str) -> Option<Vec<u8>> {
    let bytes = URL_SAFE_NO_PAD.decode(input).ok()?;
    if URL_SAFE_NO_PAD.encode(&bytes) != input {
        return None;
    }
    Some(bytes)
}

pub fn verify_dpop_proof(
    proof: Option<&str>,
    method: &str,
    url: &str,
    now_epoch_secs: i64,
    expected_thumbprint: Option<&str>,
    expected_access_token: Option<&str>,
) -> Result<VerifiedDpopProof, DpopError> {
    let Some(raw) = proof.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(DpopError::MissingProof);
    };
    let mut parts = raw.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(DpopError::MalformedProof);
    };
    if header_b64.is_empty() || payload_b64.is_empty() || sig_b64.is_empty() {
        return Err(DpopError::MalformedProof);
    }

    let header_bytes = decode_canonical_b64url(header_b64).ok_or(DpopError::MalformedProof)?;
    let payload_bytes = decode_canonical_b64url(payload_b64).ok_or(DpopError::MalformedProof)?;
    let header: DpopHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| DpopError::MalformedProof)?;
    let payload: DpopPayload =
        serde_json::from_slice(&payload_bytes).map_err(|_| DpopError::MalformedProof)?;

    if header.typ != DPOP_TYP || header.alg != DPOP_ALG {
        return Err(DpopError::MalformedProof);
    }
    if header.jwk.kty != "EC" || header.jwk.crv != "P-256" || header.jwk.d.is_some() {
        return Err(DpopError::MalformedProof);
    }
    if payload.htm.is_empty() || payload.htu.is_empty() || payload.jti.is_empty() {
        return Err(DpopError::MalformedProof);
    }

    let thumbprint = compute_jwk_thumbprint(
        &header.jwk.kty,
        &header.jwk.crv,
        &header.jwk.x,
        &header.jwk.y,
    );
    if let Some(expected) = expected_thumbprint
        && thumbprint != expected
    {
        return Err(DpopError::KeyMismatch);
    }
    if !payload.htm.eq_ignore_ascii_case(method) {
        return Err(DpopError::RequestMismatch);
    }
    let normalized_htu = normalize_dpop_htu(url).ok_or(DpopError::RequestMismatch)?;
    if payload.htu != normalized_htu {
        return Err(DpopError::RequestMismatch);
    }
    if let Some(token) = expected_access_token {
        let expected_ath = compute_access_token_hash(token);
        if payload.ath.as_deref() != Some(expected_ath.as_str()) {
            return Err(DpopError::TokenMismatch);
        }
    }

    let x = decode_canonical_b64url(&header.jwk.x).ok_or(DpopError::InvalidProof)?;
    let y = decode_canonical_b64url(&header.jwk.y).ok_or(DpopError::InvalidProof)?;
    if x.len() != 32 || y.len() != 32 {
        return Err(DpopError::InvalidProof);
    }
    let mut sec1 = [0u8; 65];
    sec1[0] = 0x04;
    sec1[1..33].copy_from_slice(&x);
    sec1[33..65].copy_from_slice(&y);
    let verifying_key =
        VerifyingKey::from_sec1_bytes(&sec1).map_err(|_| DpopError::InvalidProof)?;

    let sig_bytes = decode_canonical_b64url(sig_b64).ok_or(DpopError::InvalidProof)?;
    let signature = Signature::from_slice(&sig_bytes).map_err(|_| DpopError::InvalidProof)?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    let digest = Sha256::digest(signing_input.as_bytes());
    verifying_key
        .verify_prehash(&digest, &signature)
        .map_err(|_| DpopError::InvalidProof)?;

    if now_epoch_secs.saturating_sub(payload.iat).abs() > MAX_CLOCK_SKEW_SECS {
        return Err(DpopError::TimeWindow);
    }

    Ok(VerifiedDpopProof {
        thumbprint,
        jti: payload.jti,
        iat: payload.iat,
    })
}

/// Atomically creates a replay marker matching Node's `ServerSecretStore.create`.
pub fn consume_replay_marker(
    secrets_dir: &Path,
    proof: &VerifiedDpopProof,
) -> Result<(), DpopError> {
    fs::create_dir_all(secrets_dir).map_err(|_| DpopError::InvalidProof)?;
    let key_input = format!("{}:{}", proof.thumbprint, proof.jti);
    let replay_key = URL_SAFE_NO_PAD.encode(Sha256::digest(key_input.as_bytes()));
    let path = secrets_dir.join(format!("{DPOP_REPLAY_MARKER_PREFIX}{replay_key}.bin"));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(DpopError::Replay);
        }
        Err(_) => return Err(DpopError::InvalidProof),
    };
    let body = format!(
        "thumbprint={}\njti={}\niat={}\nconsumedAt={}\n",
        proof.thumbprint,
        proof.jti,
        proof.iat,
        time::now_iso_utc()
    );
    record_use(&mut file, body.as_bytes(), fs::File::sync_all)
}

/// The name already marks the proof as used; a body that did not reach the disk
/// still refuses the request, since the record may not survive a crash.
fn record_use<W: Write>(
    file: &mut W,
    body: &[u8],
    sync: fn(&W) -> std::io::Result<()>,
) -> Result<(), DpopError> {
    file.write_all(body)
        .and_then(|()| sync(file))
        .map_err(|error| {
            eprintln!(
                "warning: a proof marker could not be saved: {}",
                error.kind()
            );
            DpopError::InvalidProof
        })
}

const REPLAY_MARKER_PREFIXES: [&str; 5] = [
    DPOP_REPLAY_MARKER_PREFIX,
    "cloud-mint-nonce-",
    "cloud-mint-jti-",
    "cloud-health-nonce-",
    "cloud-health-jti-",
];
const REPLAY_MARKER_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(86_400);
const REPLAY_MARKER_BATCH_SIZE: usize = 128;

/// Removes the file if it is an expired marker directly in the secrets folder.
fn prune_replay_marker(entry: &fs::DirEntry, cutoff: std::time::SystemTime) -> std::io::Result<()> {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    if !name.ends_with(".bin")
        || !REPLAY_MARKER_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || !entry.file_type()?.is_file()
    {
        return Ok(());
    }
    if entry.metadata()?.modified()? < cutoff {
        fs::remove_file(entry.path())?;
    }
    Ok(())
}

/// Goes through up to `limit` entries: how many were seen and how many failed.
/// As in Node, one file that cannot be pruned does not stop the others.
fn prune_replay_marker_batch(
    entries: &mut fs::ReadDir,
    cutoff: std::time::SystemTime,
    limit: usize,
) -> (usize, usize) {
    let mut count = 0;
    let mut failed = 0;
    for entry in entries.take(limit) {
        count += 1;
        let pruned = entry.and_then(|entry| prune_replay_marker(&entry, cutoff));
        if pruned.is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound) {
            failed += 1;
        }
    }
    (count, failed)
}

pub async fn prune_expired_replay_markers(secrets_dir: std::path::PathBuf) -> std::io::Result<()> {
    let mut entries = tokio::task::spawn_blocking(move || fs::read_dir(secrets_dir))
        .await
        .map_err(std::io::Error::other)??;
    let cutoff = std::time::SystemTime::now()
        .checked_sub(REPLAY_MARKER_MAX_AGE)
        .ok_or_else(|| std::io::Error::other("invalid system time"))?;
    let mut failures = 0;
    loop {
        let (next, (count, failed)) = tokio::task::spawn_blocking(move || {
            let batch = prune_replay_marker_batch(&mut entries, cutoff, REPLAY_MARKER_BATCH_SIZE);
            (entries, batch)
        })
        .await
        .map_err(std::io::Error::other)?;
        entries = next;
        failures += failed;
        if count < REPLAY_MARKER_BATCH_SIZE {
            break;
        }
        tokio::task::yield_now().await;
    }
    if failures > 0 {
        return Err(std::io::Error::other(format!(
            "{failures} replay markers could not be pruned"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{SigningKey, signature::hazmat::PrehashSigner};

    fn make_proof(
        key: &SigningKey,
        method: &str,
        htu: &str,
        jti: &str,
        iat: i64,
        ath: Option<&str>,
        include_private_d: bool,
    ) -> Result<(String, String), Box<dyn std::error::Error>> {
        let vk = key.verifying_key();
        let point = vk.to_sec1_point(false);
        let x = URL_SAFE_NO_PAD.encode(point.x().map_or(&[][..], |v| v.as_slice()));
        let y = URL_SAFE_NO_PAD.encode(point.y().map_or(&[][..], |v| v.as_slice()));
        let jwk = if include_private_d {
            serde_json::json!({ "kty": "EC", "crv": "P-256", "x": x, "y": y, "d": "secret" })
        } else {
            serde_json::json!({ "kty": "EC", "crv": "P-256", "x": x, "y": y })
        };
        let header = serde_json::json!({ "typ": "dpop+jwt", "alg": "ES256", "jwk": jwk });
        let mut payload = serde_json::json!({ "htm": method, "htu": htu, "jti": jti, "iat": iat });
        if let Some(a) = ath {
            payload["ath"] = serde_json::json!(a);
        }
        let h = URL_SAFE_NO_PAD.encode(header.to_string().as_bytes());
        let p = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        let digest = Sha256::digest(format!("{h}.{p}").as_bytes());
        let sig: Signature = key.sign_prehash(&digest)?;
        let s = URL_SAFE_NO_PAD.encode(sig.to_bytes());
        Ok((
            format!("{h}.{p}.{s}"),
            compute_jwk_thumbprint("EC", "P-256", &x, &y),
        ))
    }

    #[test]
    fn verifies_valid_proof_and_rejects_bad_cases() -> Result<(), Box<dyn std::error::Error>> {
        let mut rng_bytes = [7u8; 32];
        rng_bytes[0] = 1;
        let key = SigningKey::from_slice(&rng_bytes)?;
        let now = 1_780_000_000i64;
        let token = "abc.def";
        let ath = compute_access_token_hash(token);
        let (proof, jkt) = make_proof(
            &key,
            "POST",
            "http://127.0.0.1:4800/oauth/token",
            "jti-1",
            now,
            Some(&ath),
            false,
        )?;
        let ok = verify_dpop_proof(
            Some(&proof),
            "POST",
            "http://127.0.0.1:4800/oauth/token?x=1#frag",
            now,
            Some(&jkt),
            Some(token),
        );
        assert!(ok.is_ok());

        // Reject wrong method, URL, ath, thumbprint, stale iat, private d, missing proof.
        assert_eq!(
            verify_dpop_proof(
                Some(&proof),
                "GET",
                "http://127.0.0.1:4800/oauth/token",
                now,
                Some(&jkt),
                Some(token)
            ),
            Err(DpopError::RequestMismatch)
        );
        assert_eq!(
            verify_dpop_proof(
                Some(&proof),
                "POST",
                "http://127.0.0.1:4800/other",
                now,
                Some(&jkt),
                Some(token)
            ),
            Err(DpopError::RequestMismatch)
        );
        assert_eq!(
            verify_dpop_proof(
                Some(&proof),
                "POST",
                "http://127.0.0.1:4800/oauth/token",
                now,
                Some(&jkt),
                Some("wrong")
            ),
            Err(DpopError::TokenMismatch)
        );
        assert_eq!(
            verify_dpop_proof(
                Some(&proof),
                "POST",
                "http://127.0.0.1:4800/oauth/token",
                now,
                Some("other-jkt"),
                Some(token)
            ),
            Err(DpopError::KeyMismatch)
        );
        assert_eq!(
            verify_dpop_proof(
                Some(&proof),
                "POST",
                "http://127.0.0.1:4800/oauth/token",
                now + 600,
                Some(&jkt),
                Some(token)
            ),
            Err(DpopError::TimeWindow)
        );
        let (priv_proof, _) = make_proof(
            &key,
            "POST",
            "http://127.0.0.1:4800/oauth/token",
            "jti-2",
            now,
            None,
            true,
        )?;
        assert_eq!(
            verify_dpop_proof(
                Some(&priv_proof),
                "POST",
                "http://127.0.0.1:4800/oauth/token",
                now,
                None,
                None
            ),
            Err(DpopError::MalformedProof)
        );
        assert_eq!(
            verify_dpop_proof(
                None,
                "POST",
                "http://127.0.0.1:4800/oauth/token",
                now,
                None,
                None
            ),
            Err(DpopError::MissingProof)
        );
        Ok(())
    }

    #[test]
    fn replay_marker_cleanup_is_bounded_and_preserves_recent_and_other_files() -> std::io::Result<()>
    {
        use std::time::{Duration, SystemTime};
        let dir = std::env::temp_dir().join(format!("ocean-replay-prune-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let old = dir.join("dpop-proof-old.bin");
        let recent = dir.join("dpop-proof-recent.bin");
        let other = dir.join("secret.bin");
        let pending = dir.join("dpop-proof-old.bin.tmp");
        for path in [&old, &recent, &other, &pending] {
            fs::write(path, b"test")?;
        }
        let cutoff = SystemTime::now() - Duration::from_secs(86_400);
        let old_time = cutoff - Duration::from_secs(1);
        for path in [&old, &other, &pending] {
            fs::File::options()
                .write(true)
                .open(path)?
                .set_times(fs::FileTimes::new().set_modified(old_time))?;
        }
        let mut entries = fs::read_dir(&dir)?;
        let mut total = 0;
        loop {
            let (count, failed) = prune_replay_marker_batch(&mut entries, cutoff, 1);
            assert!(count <= 1);
            assert_eq!(failed, 0);
            total += count;
            if count == 0 {
                break;
            }
        }
        assert_eq!(total, 4);
        assert!(!old.exists());
        assert!(recent.exists() && other.exists() && pending.exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_marker_that_does_not_reach_the_disk_is_an_error() {
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert_eq!(
            record_use(&mut Full, b"body", |_| Ok(())),
            Err(DpopError::InvalidProof)
        );
        assert_eq!(
            record_use(&mut Vec::new(), b"body", |_| Err(
                std::io::ErrorKind::Other.into()
            )),
            Err(DpopError::InvalidProof)
        );
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn a_marker_that_cannot_be_removed_does_not_keep_the_others() -> std::io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::time::{Duration, SystemTime};
        let dir = std::env::temp_dir().join(format!("ocean-replay-held-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let old_time = SystemTime::now() - Duration::from_secs(90_000);
        let names = ["dpop-proof-a.bin", "dpop-proof-b.bin", "dpop-proof-c.bin"];
        for name in names {
            let path = dir.join(name);
            fs::write(&path, b"test")?;
            fs::File::options()
                .write(true)
                .open(path)?
                .set_times(fs::FileTimes::new().set_modified(old_time))?;
        }
        // Shares reading only, so it cannot be deleted while held.
        let held = fs::File::options()
            .read(true)
            .share_mode(1)
            .open(dir.join(names[0]))?;
        assert!(prune_expired_replay_markers(dir.clone()).await.is_err());
        assert_eq!(
            names.map(|name| dir.join(name).exists()),
            [true, false, false]
        );
        drop(held);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn replay_marker_allows_first_use_and_rejects_second() {
        let dir = std::env::temp_dir().join(format!("ocean-dpop-replay-{}", time::now_unix_secs()));
        let proof = VerifiedDpopProof {
            thumbprint: "thumb".into(),
            jti: "unique-jti".into(),
            iat: 1,
        };
        assert!(consume_replay_marker(&dir, &proof).is_ok());
        assert_eq!(consume_replay_marker(&dir, &proof), Err(DpopError::Replay));
        let _ = fs::remove_dir_all(&dir);
    }
}
