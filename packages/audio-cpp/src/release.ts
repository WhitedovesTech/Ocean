/** The repository release that carries Ocean's speech downloads. */
export const AUDIO_ASSET_REPOSITORY = "WhitedovesTech/Release_Harness";

export const AUDIO_CPP_VERSION = "2026.11.30";
export const VOICE_CLIP_VERSION = "2026.11.17";

// Each tag sorts below every app version and has its own prerelease name, so the app's updater
// and install scripts never take one for an app release.
const RUNTIME_TAG = `v0.0.0-speech-runtime.${AUDIO_CPP_VERSION.replaceAll(".", "")}`;
const VOICE_TAG = `v0.0.0-speech-voices.${VOICE_CLIP_VERSION.replaceAll(".", "")}`;

const assetUrl = (tag: string, filename: string) =>
  `https://github.com/${AUDIO_ASSET_REPOSITORY}/releases/download/${tag}/${filename}`;

export const audioRuntimeUrl = (filename: string) => assetUrl(RUNTIME_TAG, filename);
export const voiceClipUrl = (filename: string) => assetUrl(VOICE_TAG, filename);
