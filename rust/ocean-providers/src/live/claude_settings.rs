//! What Claude's own settings files say, read as Node's `readSettingsSnapshot`
//! does: fresh each time, since they can change while Claude stays up.

use std::path::Path;

use serde_json::{Map, Value};

use super::env;

/// The files by precedence: local, project, user. On Windows, where Node does
/// not look for a main checkout, both local files are the working directory's.
fn files(environment: &env::Environment, cwd: Option<&str>) -> Vec<Map<String, Value>> {
    let home = env::lookup(environment, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Into::into)
        .unwrap_or_else(|| Path::new(&env::home_directory(environment)).join(".claude"));
    cwd.map(|cwd| Path::new(cwd).join(".claude"))
        .iter()
        .flat_map(|folder| {
            [
                folder.join("settings.local.json"),
                folder.join("settings.json"),
            ]
        })
        .chain([home.join("settings.json")])
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|contents| match lenient_json(&contents) {
            Some(Value::Object(settings)) => Some(settings),
            _ => None,
        })
        .collect()
}

/// JSON that may hold comments and trailing commas.
pub(crate) fn lenient_json(text: &str) -> Option<Value> {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.trim_start_matches('\u{feff}').chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            plain.push(c);
            match c {
                '\\' => plain.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('/', Some('/')) => while chars.next_if(|next| *next != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut star = false;
                for next in chars.by_ref() {
                    if star && next == '/' {
                        break;
                    }
                    star = next == '*';
                }
            }
            ('}' | ']', _) => {
                let kept = plain.trim_end();
                if kept.ends_with(',') {
                    plain.truncate(kept.len() - 1);
                }
                plain.push(c);
            }
            _ => {
                in_string = c == '"';
                plain.push(c);
            }
        }
    }
    serde_json::from_str(&plain).ok()
}

pub struct Snapshot<'a> {
    files: Vec<Map<String, Value>>,
    environment: &'a env::Environment,
}

/// Claude Code's `isEnvTruthy`.
fn truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        ["1", "true", "yes", "on"].contains(&value.trim().to_lowercase().as_str())
    })
}

/// A whole number of tokens in the range Claude takes.
fn window(value: &Value) -> Option<String> {
    let tokens = value.as_i64()?;
    (100_000..=1_000_000)
        .contains(&tokens)
        .then(|| tokens.to_string())
}

/// `parseClaudeEnvTokenCount`: a number that may end in `k` or `m`.
fn token_count(value: &str) -> Option<i64> {
    let value = value.trim();
    let (number, scale) = match value.char_indices().next_back() {
        Some((at, 'k' | 'K')) => (&value[..at], 1_000.0),
        Some((at, 'm' | 'M')) => (&value[..at], 1_000_000.0),
        _ => (value, 1.0),
    };
    let tokens = number.trim().parse::<f64>().ok()? * scale;
    (tokens.fract() == 0.0).then_some(tokens as i64)
}

impl<'a> Snapshot<'a> {
    pub fn read(environment: &'a env::Environment, cwd: Option<&str>) -> Self {
        Self {
            files: files(environment, cwd),
            environment,
        }
    }

    /// Puts the `--settings` launch argument over every file.
    pub fn under_launch(mut self, launch: Option<&Map<String, Value>>) -> Self {
        if let Some(settings) = launch {
            self.files.insert(0, settings.clone());
        }
        self
    }

    /// A variable as the files set it, else as the process does.
    pub fn env(&self, name: &str) -> Option<&str> {
        self.files
            .iter()
            .find_map(|settings| settings.get("env")?.get(name)?.as_str())
            .or_else(|| env::lookup(self.environment, name))
    }

    /// `resolveAutoCompactWindow`: where Claude compacts, for the context
    /// meter; empty when it is Claude's own default or compaction is off.
    pub fn auto_compact_window(&self, setting: &str, api_model_id: &str) -> String {
        if truthy(self.env("DISABLE_COMPACT")) || truthy(self.env("DISABLE_AUTO_COMPACT")) {
            return String::new();
        }
        let enabled = self
            .files
            .iter()
            .find_map(|settings| settings.get("autoCompactEnabled")?.as_bool());
        if enabled == Some(false) {
            return String::new();
        }
        if !setting.is_empty() {
            return setting.to_string();
        }
        if let Some(tokens) = self
            .env("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
            .and_then(token_count)
            .and_then(|tokens| window(&tokens.into()))
        {
            return tokens;
        }
        let model = api_model_id
            .strip_suffix("[1m]")
            .or_else(|| api_model_id.strip_suffix("[1M]"))
            .unwrap_or(api_model_id);
        for settings in &self.files {
            let own = settings
                .get("modelSettings")
                .and_then(|models| models.get(model)?.get("autoCompactWindow"));
            if own.is_some_and(|value| value == "auto") {
                return String::new();
            }
            if let Some(tokens) = own
                .and_then(window)
                .or_else(|| settings.get("autoCompactWindow").and_then(window))
            {
                return tokens;
            }
        }
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_settings_with_comments_and_trailing_commas() {
        let parsed = lenient_json("{ // note\n \"a\": \"x // y\", /* b */ \"c\": [1, 2,], }")
            .unwrap_or_default();
        assert_eq!(parsed, serde_json::json!({ "a": "x // y", "c": [1, 2] }));
        assert_eq!(token_count("150k"), Some(150_000));
        assert_eq!(token_count("1.2m"), Some(1_200_000));
        assert_eq!(token_count("soon"), None);
    }
}
