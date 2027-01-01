//! Recording options and the upload framing shared with the client, as
//! `packages/shared/src/speech.ts` and the speech contracts define them.

use std::collections::HashSet;

use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

/// `SPEECH_MAX_OPTIONS_BYTES`.
pub const MAX_OPTIONS_BYTES: usize = 300_000;
/// `SPEECH_STREAM_MAX_CHUNK_BYTES`: one second of Float32 audio.
pub const MAX_CHUNK_BYTES: usize = 64_000;
const M4A_FLAG: u32 = 0x4000_0000;
const PCM16_FLAG: u32 = 0x8000_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub term: String,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub language: String,
    pub translate_to_english: bool,
    pub words: Vec<Word>,
    pub hints: Vec<String>,
    pub remove_filler_words: bool,
    pub correction_word: Option<String>,
    pub silence_filtering: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Float32,
    Pcm16,
    M4a,
}

/// The length the contracts check, which counts UTF-16 units.
pub fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn text_of(value: &Value, min: usize, max: usize) -> Option<String> {
    let text = value.as_str()?;
    (min..=max)
        .contains(&length(text))
        .then(|| text.to_string())
}

pub fn words_of(value: &Value) -> Option<Vec<Word>> {
    let entries = value.as_array()?;
    if entries.len() > 100 {
        return None;
    }
    let words: Vec<Word> = entries
        .iter()
        .map(|entry| {
            let aliases = entry.get("aliases")?.as_array()?;
            if aliases.len() > 8 {
                return None;
            }
            Some(Word {
                term: text_of(entry.get("term")?, 1, 50)?,
                aliases: aliases
                    .iter()
                    .map(|alias| text_of(alias, 1, 50))
                    .collect::<Option<_>>()?,
            })
        })
        .collect::<Option<_>>()?;
    let mut seen = HashSet::new();
    for word in &words {
        for spelling in std::iter::once(&word.term).chain(&word.aliases) {
            let key: String = spelling.trim().nfc().collect::<String>().to_lowercase();
            if key.is_empty() || !seen.insert(key) {
                return None;
            }
        }
    }
    Some(words)
}

/// `None` where the contract would refuse the value.
pub fn decode_options(value: &Value) -> Option<Options> {
    let object = value.as_object()?;
    Some(Options {
        language: text_of(object.get("speechLanguage")?, 2, 16)?,
        translate_to_english: object.get("speechTranslateToEnglish")?.as_bool()?,
        words: words_of(object.get("speechCustomWords")?)?,
        hints: match object.get("speechHints") {
            None => Vec::new(),
            Some(hints) => {
                let hints = hints.as_array()?;
                if hints.len() > 8 {
                    return None;
                }
                hints
                    .iter()
                    .map(|hint| text_of(hint, 1, 50))
                    .collect::<Option<_>>()?
            }
        },
        remove_filler_words: object.get("speechRemoveFillerWords")?.as_bool()?,
        correction_word: match object.get("speechCorrectionWord") {
            None => None,
            Some(word) => Some(text_of(word, 0, 50)?),
        },
        silence_filtering: match object.get("speechSilenceFiltering") {
            None => true,
            Some(value) => value.as_bool()?,
        },
    })
}

/// Splits the framed request: a length word whose high bits name the encoding,
/// the options as JSON, then the audio.
pub fn decode_upload(body: &[u8]) -> Option<(Options, Encoding, &[u8])> {
    let header = u32::from_le_bytes(body.get(..4)?.try_into().ok()?);
    let (encoding, length) = if header >= PCM16_FLAG {
        (Encoding::Pcm16, header - PCM16_FLAG)
    } else if header >= M4A_FLAG {
        (Encoding::M4a, header - M4A_FLAG)
    } else {
        (Encoding::Float32, header)
    };
    let length = length as usize;
    if length > MAX_OPTIONS_BYTES || 4 + length >= body.len() {
        return None;
    }
    let metadata = std::str::from_utf8(&body[4..4 + length]).ok()?;
    let metadata = metadata.strip_prefix('\u{feff}').unwrap_or(metadata);
    let options = decode_options(&serde_json::from_str(metadata).ok()?)?;
    let audio = &body[4 + length..];
    if encoding == Encoding::Pcm16 && !audio.len().is_multiple_of(2) {
        return None;
    }
    Some((options, encoding, audio))
}

pub fn has_m4a_header(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[4..8] == b"ftyp"
}

/// 16 kHz mono samples; `None` for audio Node refuses.
pub fn decode_pcm(bytes: &[u8], encoding: Encoding) -> Option<Vec<f32>> {
    match encoding {
        Encoding::Pcm16 => {
            if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
                return None;
            }
            let samples = bytes.as_chunks::<2>().0.iter();
            Some(
                samples
                    .map(|s| f32::from(i16::from_le_bytes(*s)) / 32768.0)
                    .collect(),
            )
        }
        Encoding::Float32 => {
            if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
                return None;
            }
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|s| {
                    let sample = f32::from_le_bytes(*s);
                    (sample.is_finite() && (-1.0..=1.0).contains(&sample)).then_some(sample)
                })
                .collect()
        }
        Encoding::M4a => None,
    }
}

/// Rounds Float32 samples to 16-bit PCM, as the client does.
pub fn encode_pcm16(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| {
            let sample = f64::from(sample.clamp(-1.0, 1.0));
            let scaled = if sample < 0.0 {
                sample * 32768.0
            } else {
                sample * 32767.0
            };
            // `Math.round`: halves go up.
            ((scaled + 0.5).floor() as i16).to_le_bytes()
        })
        .collect()
}

/// A 16 kHz mono PCM16 WAV file.
pub fn encode_wav(pcm: &[u8]) -> Vec<u8> {
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    for field in [16u32, 0x0001_0001, 16_000, 32_000, 0x0010_0002] {
        wav.extend_from_slice(&field.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_matches_the_client_encoder() {
        let wav = encode_wav(&[1, 0, 2, 0]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(wav[4..8], 40u32.to_le_bytes());
        assert_eq!(wav[20..24], [1, 0, 1, 0]);
        assert_eq!(wav[32..36], [2, 0, 16, 0]);
        assert_eq!(wav[40..44], 4u32.to_le_bytes());
    }
}
