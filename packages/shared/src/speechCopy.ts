import { CLOUD_SPEECH_PROVIDER_NAMES, type CloudSpeechProvider } from "@ocean/contracts";
import { mSource, msg } from "gt-i18n";
import type { M } from "gt-i18n";

/** @public */
export function cloudSpeechDisclosure(
  provider: CloudSpeechProvider,
  environment: string,
  resolve: M = mSource,
) {
  if (provider === "gemini")
    return resolve(
      msg`While you speak, ${{ environment }} streams your audio and vocabulary hints, including project names, to Google. On Google’s free tier, Google may use them to improve its products.`,
    );
  return provider === "openrouter"
    ? resolve(
        msg`After you stop, ${{ environment }} sends the recording to OpenRouter. OpenRouter chooses who runs your model. Ocean requests zero data retention; your OpenRouter account may allow safety retention.`,
      )
    : resolve(
        msg`After you stop, ${{ environment }} sends your recording and vocabulary hints, including project names, to ${{ provider: CLOUD_SPEECH_PROVIDER_NAMES[provider] }}.`,
      );
}
