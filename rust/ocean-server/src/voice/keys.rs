//! The voice settings this server writes. Keys are kept as Node keeps them: the
//! value in `secrets/voice-cloud-<provider>.bin`, a marker in `settings.json`.

use std::{
    fs, io,
    sync::{Mutex, PoisonError},
};

use serde_json::{Value, json};

use crate::settings::{SECRET_REDACTED, SettingsStore};

pub const DEFAULT_SPEECH_MODEL: &str = "handy-computer/parakeet-unified-en-0.6b-gguf";

/// One write at a time, so two saves cannot drop each other's change.
static WRITES: Mutex<()> = Mutex::new(());

#[derive(PartialEq, Eq)]
pub enum Credential {
    Literal(String),
    /// A named secret provider entry, read when it is needed (see `secrets`).
    Reference(Value),
}

fn settings_of(settings: &SettingsStore) -> Value {
    settings.snapshot().settings
}

fn secret_name(provider: &str) -> String {
    format!("voice-cloud-{provider}.bin")
}

/// The stored credential, or `None` when there is none.
pub fn credential(settings: &SettingsStore, provider: &str) -> io::Result<Option<Credential>> {
    let value = &settings_of(settings)["cloudSpeechCredentials"][provider];
    if value.is_object() {
        return Ok(Some(Credential::Reference(value.clone())));
    }
    let Some(text) = value.as_str() else {
        return Ok(None);
    };
    if text != SECRET_REDACTED {
        let text = text.trim();
        return Ok((!text.is_empty()).then(|| Credential::Literal(text.to_string())));
    }
    let Some(state_dir) = settings.state_dir() else {
        return Ok(None);
    };
    match fs::read(state_dir.join("secrets").join(secret_name(provider))) {
        Ok(bytes) => Ok((!bytes.is_empty())
            .then(|| Credential::Literal(String::from_utf8_lossy(&bytes).into_owned()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// A setting with its default filled in.
pub fn setting(settings: &SettingsStore, key: &str, default: &str) -> String {
    settings_of(settings)[key]
        .as_str()
        .unwrap_or(default)
        .to_string()
}

/// Saves a setting; a default is left out of the file, as Node leaves it.
pub fn set_setting(
    settings: &SettingsStore,
    key: &str,
    value: &str,
    default: &str,
) -> io::Result<()> {
    let _guard = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
    settings.edit_settings(|stored| {
        if value == default {
            stored.remove(key);
        } else {
            stored.insert(key.to_string(), json!(value));
        }
    })
}

/// `key` is the pasted key, a secret reference, or `None` to remove it.
pub fn set_credential(
    settings: &SettingsStore,
    provider: &str,
    key: Option<&Value>,
) -> io::Result<()> {
    let _guard = WRITES.lock().unwrap_or_else(PoisonError::into_inner);
    let state_dir = settings
        .state_dir()
        .ok_or_else(|| io::Error::other("no state folder"))?;
    let secret = state_dir.join("secrets").join(secret_name(provider));
    let remove = || match fs::remove_file(&secret) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    };
    let stored = match key {
        Some(Value::String(value)) => {
            crate::secret_store::write(
                &state_dir,
                &format!("voice-cloud-{provider}"),
                value.as_bytes(),
            )?;
            Some(json!(SECRET_REDACTED))
        }
        other => {
            remove()?;
            other.filter(|value| value.is_object()).cloned()
        }
    };
    settings.edit_settings(|all| {
        let credentials = all
            .entry("cloudSpeechCredentials")
            .or_insert_with(|| json!({}));
        if let Some(credentials) = credentials.as_object_mut() {
            match stored {
                Some(value) => credentials.insert(provider.to_string(), value),
                None => credentials.remove(provider),
            };
            if credentials.is_empty() {
                all.remove("cloudSpeechCredentials");
            }
        }
    })
}
