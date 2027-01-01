//! M4A recordings turned into 16 kHz mono PCM16 by the ffmpeg on this machine,
//! as `shared/m4a.ts`.

use std::{path::PathBuf, process::Stdio, time::Duration};

use tokio::{io::AsyncReadExt, process::Command, sync::Semaphore};

use super::{engine, options};
use crate::auth;

const DEADLINE: Duration = Duration::from_secs(30);
static PERMITS: Semaphore = Semaphore::const_new(2);

pub(super) fn find() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|folder| folder.join(name))
        .find(|path| path.is_file())
}

/// `None` when the recording cannot be decoded, or ffmpeg is not installed.
pub async fn decode(audio: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    if !options::has_m4a_header(audio) {
        return None;
    }
    let ffmpeg = find()?;
    let _permit = PERMITS.acquire().await.ok()?;
    // A phone may write the index after the samples, so ffmpeg needs a file.
    let input =
        std::env::temp_dir().join(format!("ocean-voice-{}.m4a", auth::random_uuid_v4().ok()?));
    let written = {
        let input = input.clone();
        let bytes = audio.to_vec();
        tokio::task::spawn_blocking(move || crate::settings::write_private(&input, &bytes))
            .await
            .ok()?
    };
    written.ok()?;
    let decoded = tokio::time::timeout(DEADLINE, run(ffmpeg, &input, max_bytes)).await;
    if let Err(error) = tokio::fs::remove_file(&input).await {
        eprintln!("removing a recording's temporary file failed: {error}");
    }
    decoded.ok().flatten()
}

async fn run(ffmpeg: PathBuf, input: &std::path::Path, max_bytes: usize) -> Option<Vec<u8>> {
    let mut command = Command::new(ffmpeg);
    command
        .args(["-nostdin", "-v", "error", "-xerror"])
        .args(["-protocol_whitelist", "file", "-f", "mov"])
        .args(["-enable_drefs", "0", "-codec_whitelist", "aac"])
        .args(["-threads", "1", "-i"])
        .arg(input)
        .args(["-map", "0:a:0", "-ac", "1", "-ar", "16000"])
        .args(["-f", "s16le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let (mut child, _fence) = engine::spawn(&mut command).ok()?;
    drop(child.stdin.take());
    let mut output = child.stdout.take()?;
    let mut pcm = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = output.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        if pcm.len() + read > max_bytes {
            return None;
        }
        pcm.extend_from_slice(&chunk[..read]);
    }
    let status = child.wait().await.ok()?;
    (status.success() && !pcm.is_empty() && pcm.len() % 2 == 0).then_some(pcm)
}
