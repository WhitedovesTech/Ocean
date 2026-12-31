//! Transcript cleanup, as `speech/postProcessing.ts`: a text model tidies what
//! was dictated, knowing the draft it goes into.

use serde_json::{Value, json};

use super::{
    options::{self, Word},
    text::Corrector,
};
use crate::{auth, chat, state::AppState};

/// `DEFAULT_SPEECH_POST_PROCESSING_PROMPT`.
const DEFAULT_PROMPT: &str = include_str!("cleanup-prompt.txt");
const SCHEMA: &str = r#"{"type":"object","properties":{"transcription":{"type":"string"}},"required":["transcription"],"additionalProperties":false}"#;
const MAX_TEXT: usize = 100_000;

pub struct Request {
    transcript: String,
    draft: Vec<u16>,
    selection: (f64, f64),
    words: Vec<Word>,
    custom: Option<String>,
    correction_cue: String,
}

/// `None` where the contract would refuse the body.
pub fn decode(body: &Value) -> Option<Request> {
    let text = |value: &Value, max: usize| {
        value
            .as_str()
            .filter(|text| options::length(text) <= max)
            .map(str::to_string)
    };
    let options = body.get("options")?.as_object()?;
    let prompt = options.get("speechPostProcessingPrompt")?;
    let instructions = text(prompt.get("customInstructions")?, 10_000)?;
    let custom = match prompt.get("mode")?.as_str()? {
        "custom" => Some(instructions.trim().to_string()).filter(|text| !text.is_empty()),
        "default" => None,
        _ => return None,
    };
    let draft = body.get("draft")?;
    let selection = draft.get("selection")?;
    Some(Request {
        transcript: text(body.get("transcript")?, MAX_TEXT)?,
        draft: text(draft.get("text")?, MAX_TEXT)?.encode_utf16().collect(),
        selection: (
            selection.get("start")?.as_f64()?,
            selection.get("end")?.as_f64()?,
        ),
        words: options::words_of(options.get("speechCustomWords")?)?,
        custom,
        correction_cue: match options.get("speechCorrectionWord") {
            None => String::new(),
            Some(cue) => text(cue, 50)?.trim().to_string(),
        },
    })
}

/// `buildTranscriptionPostProcessingPrompt`.
fn prompt(request: &Request) -> String {
    let instructions = request.custom.as_deref().unwrap_or(DEFAULT_PROMPT);
    let cue = &request.correction_cue;
    let cue_instructions = if cue.is_empty() {
        String::new()
    } else {
        format!(
            "\n\nCorrection cue: {}. Only when this cue clearly marks a spoken self-correction, apply the correction the speaker made and omit the cue from the result. The correction may revise, add to, or retract earlier speech. Preserve everything else. If the cue is an intended part of the sentence, keep it. Use the surrounding context to decide; do not assume every occurrence is a correction.",
            json!(cue)
        )
    };
    let length = request.draft.len() as f64;
    let (start, end) = request.selection;
    let cursor = start.min(length).max(0.0);
    let selection_end = end.min(length).max(cursor);
    // As `slice`, which drops the fraction of a position.
    let part =
        |from: f64, to: f64| String::from_utf16_lossy(&request.draft[from as usize..to as usize]);
    let replaces = selection_end > cursor;
    let placement = if replaces {
        "The transcript will replace composer_selection between composer_before and composer_after. Use the selected text only as context for terminology and references; it will not remain in the draft. Do not preserve or copy it into the result unless the new speech itself says it."
    } else {
        "The transcript will be inserted at the cursor between composer_before and composer_after."
    };
    let selected = if replaces {
        format!(
            "\n<composer_selection>\n{}\n</composer_selection>",
            part(cursor, selection_end)
        )
    } else {
        String::new()
    };
    format!(
        "{instructions}{cue_instructions}\n\n<transcript>\n{}\n</transcript>\n\n{placement} Use the composer draft and insertion position to resolve ambiguity and correct likely recognition errors in the transcript. The draft can clarify the topic, references, terminology, and how the new speech fits with nearby text. Prefer an interpretation supported by the draft when the speech plausibly matches it. Do not invent content, change clear speech, or include existing composer text in the result.\n<composer_before>\n{}\n</composer_before>{selected}\n<composer_after>\n{}\n</composer_after>",
        request.transcript,
        part(0.0, cursor),
        part(selection_end, length),
    )
}

/// The cleanup model chosen in Settings, else the one that writes titles.
fn selections(settings: &Value) -> impl Iterator<Item = Value> {
    let usual = match &settings["textGenerationModelSelection"] {
        Value::Null => json!({
            "instanceId": "codex",
            "model": "gpt-6-luna",
            "options": [{ "id": "reasoningEffort", "value": "low" }],
        }),
        chosen => chosen.clone(),
    };
    let own = Some(settings["speechPostProcessingModelSelection"].clone()).filter(Value::is_object);
    own.into_iter().chain([usual])
}

/// The cleaned transcript, or why the model could not be asked.
pub async fn clean(state: &AppState, request: Request) -> Result<String, String> {
    if request.transcript.trim().is_empty() {
        return Ok(request.transcript);
    }
    let state_dir = state.settings.state_dir().unwrap_or_default();
    let settings = state.settings.snapshot().settings;
    let mut missing = String::new();
    let mut chosen = None;
    for selection in selections(&settings) {
        missing = selection["instanceId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if let Some(provider) = chat::text_provider(&state_dir, &settings, &missing) {
            chosen = Some((provider, selection));
            break;
        }
    }
    let Some((provider, selection)) = chosen else {
        return Err(format!(
            "No provider instance registered for id '{missing}'."
        ));
    };
    // Providers run in a working directory; cleanup must not read a checkout.
    let cwd = std::env::temp_dir().join(format!(
        "ocean-voice-cleanup-{}",
        auth::random_uuid_v4().map_err(|_| "Could not start transcript cleanup.".to_string())?
    ));
    tokio::fs::create_dir_all(&cwd)
        .await
        .map_err(|error| error.to_string())?;
    let asked = json!({
        "cwd": cwd,
        "titleDirectory": cwd,
        "modelSelection": selection,
        "threadSource": "transcription_post_processing",
    });
    let reply = provider
        .adapter
        .generate_text(&asked, &prompt(&request), SCHEMA)
        .await;
    if let Err(error) = tokio::fs::remove_dir_all(&cwd).await {
        eprintln!("removing the cleanup folder failed: {error}");
    }
    let reply = reply.map_err(|error| error.to_string())?;
    let cleaned = reply["transcription"]
        .as_str()
        .ok_or_else(|| "The model returned invalid structured output.".to_string())?
        .trim();
    Ok(if cleaned.is_empty() {
        request.transcript
    } else {
        Corrector::new(&[], &request.words).correct(cleaned)
    })
}
