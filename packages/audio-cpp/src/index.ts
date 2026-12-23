export {
  bindAudioCpp,
  type AudioCppAlignedWord,
  type AudioCppAligner,
  type AudioCppAudio,
  type AudioCppLibrary,
  type AudioCppModel,
  type AudioCppSynthesisRequest,
} from "./bindings.ts";
export {
  AUDIO_ASSET_REPOSITORY,
  AUDIO_CPP_VERSION,
  VOICE_CLIP_VERSION,
  voiceClipUrl,
} from "./release.ts";
export { AUDIO_CPP_ESPEAK_DATA, audioCppRuntime, type AudioCppRuntime } from "./runtime.ts";
