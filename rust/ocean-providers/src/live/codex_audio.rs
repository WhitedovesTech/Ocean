//! Audio Codex can take as sound, and what it costs of a turn's budget, as
//! Node's `CodexAudio.ts` judges a file.

/// Codex picks the MIME type from the saved path.
pub const EXTENSIONS: [&str; 5] = [".wav", ".mp3", ".m4a", ".ogg", ".webm"];
/// Codex's limit for one turn's audio as sent.
pub const ENCODED_BUDGET: u64 = 50 * 1024 * 1024;
/// One file's share: its data URL, prefix included, must fit that limit.
pub const FILE_BUDGET: u64 = (ENCODED_BUDGET - 24) / 4 * 3;
/// Codex budgets a turn's audio as 24 kHz PCM16 after decoding.
pub const DECODED_BUDGET: u64 = 64 * 1024 * 1024;

fn be(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |sum, byte| (sum << 8) | u64::from(*byte))
}

fn le32(bytes: &[u8], at: usize) -> Option<u64> {
    let four: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
    Some(u64::from(u32::from_le_bytes(four)))
}

fn is_wav(bytes: &[u8]) -> bool {
    let size = bytes.len() as u64;
    size > 44
        && &bytes[..4] == b"RIFF"
        && &bytes[8..12] == b"WAVE"
        // Streaming encoders can leave the RIFF length unknown.
        && le32(bytes, 4).is_some_and(|length| length == 0xffff_ffff || length + 8 <= size)
}

/// A Layer III frame at `at`: its length and playing time.
fn frame(bytes: &[u8], at: usize) -> Option<(usize, f64)> {
    let [sync, flags, info] = [*bytes.get(at)?, *bytes.get(at + 1)?, *bytes.get(at + 2)?];
    if sync != 0xff || flags & 0xe0 != 0xe0 {
        return None;
    }
    let version = (flags >> 3) & 3;
    if version == 1 || (flags >> 1) & 3 != 1 {
        return None;
    }
    let mpeg1 = version == 3;
    let index = usize::from(info >> 4);
    let kbps: u32 = *if mpeg1 {
        [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ]
    } else {
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
    }
    .get(index)?;
    let base: u32 = *[44_100, 48_000, 32_000].get(usize::from((info >> 2) & 3))?;
    if kbps == 0 {
        return None;
    }
    let rate = if mpeg1 {
        base
    } else if version == 2 {
        base / 2
    } else {
        base / 4
    };
    let samples: u32 = if mpeg1 { 1152 } else { 576 };
    let length = (samples / 8 * kbps * 1000 / rate) + u32::from((info >> 1) & 1);
    Some((length as usize, f64::from(samples) / f64::from(rate)))
}

/// The size an ID3v2 tag at the start takes, its footer included.
fn tag_length(bytes: &[u8]) -> usize {
    if bytes.len() < 10 || &bytes[..3] != b"ID3" {
        return 0;
    }
    let size = bytes[6..10]
        .iter()
        .fold(0usize, |sum, byte| (sum << 7) | usize::from(*byte));
    let footer = if bytes[3] == 4 && bytes[5] & 0x10 != 0 {
        10
    } else {
        0
    };
    10 + size + footer
}

fn is_mp3(bytes: &[u8]) -> bool {
    let start = tag_length(bytes);
    let Some(audio) = bytes.get(start..).filter(|audio| !audio.is_empty()) else {
        return false;
    };
    frame(audio, 0).is_some_and(|(length, _)| length <= audio.len())
}

fn is_ogg(bytes: &[u8]) -> bool {
    if bytes.len() < 28 || &bytes[..6] != b"OggS\x00\x02" {
        return false;
    }
    let packet = 27 + usize::from(bytes[26]);
    if packet == 27 || bytes[27] < 8 {
        return false;
    }
    let end = bytes
        .get(27..packet)
        .map(|sizes| packet + sizes.iter().map(|size| usize::from(*size)).sum::<usize>());
    let Some(end) = end else {
        return false;
    };
    // Another beginning-of-stream page can introduce a video stream.
    if end + 27 > bytes.len() || &bytes[end..end + 4] != b"OggS" || bytes[end + 5] & 2 != 0 {
        return false;
    }
    bytes.get(packet..packet + 8).is_some_and(|signature| {
        signature == b"OpusHead"
            || signature.starts_with(b"\x01vorbis")
            || signature.starts_with(b"\x7fFLAC")
            || signature == b"Speex   "
    })
}

/// Phone recordings share video's `ftyp` brand, so the track handlers decide.
fn is_audio_mp4(bytes: &[u8]) -> bool {
    let size = bytes.len();
    let mut at = 0usize;
    let mut audio = false;
    let mut movie_end = None;
    let mut boxes = 0;
    while at < movie_end.unwrap_or(size) && boxes < 48 {
        boxes += 1;
        let rest = &bytes[at.min(size)..];
        if rest.len() < 8 {
            return false;
        }
        let small = be(&rest[..4]);
        let kind = &rest[4..8];
        let header = if small == 1 { 16 } else { 8 };
        if header == 16 && rest.len() < 16 {
            return false;
        }
        let end = movie_end.unwrap_or(size);
        let length = if header == 16 {
            be(&rest[8..16])
        } else if small == 0 && movie_end.is_none() {
            // A top-level box of size 0 reaches the end of the file.
            (end - at) as u64
        } else {
            small
        };
        if length < header as u64 || length > (end - at) as u64 {
            return false;
        }
        let length = length as usize;
        if at == 0 && kind != b"ftyp" {
            return false;
        }
        if kind == b"moov" {
            if movie_end.is_some() {
                return false;
            }
            movie_end = Some(at + length);
        }
        if movie_end.is_some() && kind == b"hdlr" {
            if length < header + 12 {
                return false;
            }
            match rest.get(header + 8..header + 12) {
                Some(b"vide") | None => return false,
                Some(b"soun") => audio = true,
                Some(_) => {}
            }
        }
        at += if matches!(kind, b"moov" | b"trak" | b"mdia") {
            header
        } else {
            length
        };
    }
    movie_end == Some(at) && audio
}

/// An EBML element: its id and where its data starts and ends.
fn element(bytes: &[u8], at: usize) -> Option<(u64, usize, usize)> {
    // A variable-length integer has one byte plus one per leading zero bit.
    let width = |at: usize| Some(bytes.get(at)?.leading_zeros() as usize + 1);
    let id_length = width(at)?;
    let size_at = at + id_length;
    let size_length = width(size_at)?;
    let start = size_at + size_length;
    if id_length > 4 || size_length > 8 || start > bytes.len() {
        return None;
    }
    let mut size = u64::from(bytes[size_at]) & (0xff >> size_length);
    for byte in &bytes[size_at + 1..start] {
        size = size * 256 + u64::from(*byte);
    }
    // All data bits set means unknown, as a streaming segment's can be.
    let end = if size == (1u64 << (7 * size_length)) - 1 {
        usize::MAX
    } else {
        start.saturating_add(usize::try_from(size).ok()?)
    };
    Some((be(&bytes[at..size_at]), start, end))
}

fn is_audio_webm(bytes: &[u8]) -> bool {
    let Some((0x1a45_dfa3, start, header_end)) = element(bytes, 0) else {
        return false;
    };
    let named = bytes
        .get(start..header_end)
        .is_some_and(|header| header.windows(4).any(|window| window == b"webm"));
    let Some((0x1853_8067, mut at, segment_end)) =
        named.then(|| element(bytes, header_end)).flatten()
    else {
        return false;
    };
    while at < segment_end {
        let Some((id, start, end)) = element(bytes, at) else {
            return false;
        };
        if end > bytes.len() || end > segment_end {
            return false;
        }
        at = end;
        // Tracks.
        if id != 0x1654_ae6b {
            continue;
        }
        let mut audio = false;
        let mut position = start;
        while position < end {
            let Some((id, start, field_end)) = element(bytes, position) else {
                return false;
            };
            if field_end > end {
                return false;
            }
            // Into a TrackEntry only.
            position = if id == 0xae { start } else { field_end };
            if id == 0x83 {
                let width = field_end - start;
                if !(1..=4).contains(&width) || be(&bytes[start..field_end]) != 2 {
                    return false;
                }
                audio = true;
            }
        }
        return audio;
    }
    false
}

/// Whether the file holds audio alone, in the format its name says.
pub fn is_audio(bytes: &[u8], extension: &str) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    match extension {
        ".wav" => is_wav(bytes),
        ".mp3" => is_mp3(bytes),
        ".ogg" => is_ogg(bytes),
        ".m4a" => is_audio_mp4(bytes),
        ".webm" => is_audio_webm(bytes),
        _ => false,
    }
}

/// The decoded size of a WAV or MP3; other formats count their size on disk.
pub fn decoded_bytes(bytes: &[u8], extension: &str) -> u64 {
    let size = bytes.len() as u64;
    match extension {
        ".mp3" => {
            let mut at = tag_length(bytes);
            let mut seconds = 0.0f64;
            while at + 4 <= bytes.len() {
                match frame(bytes, at) {
                    Some((length, time)) if at + length <= bytes.len() => {
                        seconds += time;
                        at += length;
                    }
                    Some(_) => break,
                    None => at += 1,
                }
            }
            if seconds > 0.0 {
                // Less an epsilon, so float rounding adds no sample.
                ((seconds * 24_000.0 - 1e-3).ceil() as u64) * 2
            } else {
                size
            }
        }
        ".wav" => {
            let mut rate = 0;
            let mut at = 12usize;
            for _ in 0..64 {
                if at + 8 > bytes.len() {
                    break;
                }
                let id = &bytes[at..at + 4];
                let Some(length) = le32(bytes, at + 4) else {
                    break;
                };
                if id == b"fmt " {
                    rate = le32(bytes, at + 16).unwrap_or(rate);
                }
                if id == b"data" {
                    if rate == 0 {
                        return size;
                    }
                    let rest = size - at as u64 - 8;
                    let data = if length == 0 || length > rest {
                        rest
                    } else {
                        length
                    };
                    return (data * 24_000).div_ceil(rate) * 2;
                }
                // RIFF pads odd-sized chunks to an even length.
                at += 8 + (length + length % 2) as usize;
            }
            size
        }
        _ => size,
    }
}

#[cfg(test)]
mod tests {
    use super::{decoded_bytes, is_audio};

    /// One second of 8 kHz mono PCM16.
    fn wav() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend(16_036u32.to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend([1, 0, 1, 0]);
        bytes.extend(8_000u32.to_le_bytes());
        bytes.extend(16_000u32.to_le_bytes());
        bytes.extend([2, 0, 16, 0]);
        bytes.extend(b"data");
        bytes.extend(16_000u32.to_le_bytes());
        bytes.extend(vec![0; 16_000]);
        bytes
    }

    #[test]
    fn reads_each_format_by_its_name() {
        assert!(is_audio(&wav(), ".wav"));
        assert!(!is_audio(&wav(), ".mp3"));
        assert_eq!(decoded_bytes(&wav(), ".wav"), 48_000);
        // 128 kbps MPEG-1 frames of 1152 samples at 44.1 kHz.
        let frame: Vec<u8> = [0xff, 0xfb, 0x90, 0x00]
            .into_iter()
            .chain(std::iter::repeat_n(0, 413))
            .collect();
        let mp3 = frame.repeat(10);
        assert!(is_audio(&mp3, ".mp3"));
        assert_eq!(
            decoded_bytes(&mp3, ".mp3"),
            (10 * 1152 * 24_000u64).div_ceil(44_100) * 2
        );
        let mut mp4 = Vec::new();
        for (kind, body) in [
            (b"ftyp", vec![0; 8]),
            (b"moov", {
                let mut handler = 20u32.to_be_bytes().to_vec();
                handler.extend(b"hdlr\0\0\0\0\0\0\0\0soun");
                handler
            }),
        ] {
            mp4.extend((body.len() as u32 + 8).to_be_bytes());
            mp4.extend(kind);
            mp4.extend(body);
        }
        assert!(is_audio(&mp4, ".m4a"));
        let video: Vec<u8> = mp4
            .windows(4)
            .position(|window| window == b"soun")
            .map(|at| {
                let mut video = mp4.clone();
                video[at..at + 4].copy_from_slice(b"vide");
                video
            })
            .unwrap_or_default();
        assert!(!is_audio(&video, ".m4a"));
    }
}
