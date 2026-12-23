import type { ScopedThreadRef } from "@ocean/contracts";
import {
  isAtomCommandInterrupted,
  squashAtomCommandFailure,
} from "@ocean/client-runtime/state/runtime";
import { recordVisitForThread } from "~/browserHistoryStore";
import { previewEnvironment } from "~/state/preview";
import { useAtomCommand } from "~/state/use-atom-command";

import {
  canOpenLinksInApp,
  openLinkTarget,
  resolveBrowserLinkTargetPreference,
  resolveLinkTarget,
  type ResolveLinkTargetInput,
} from "./browserLinkTarget";
import { isBrowserSettingsReadError, openUrlInPreview } from "./openFileInPreview";
import { useOpenInSystemBrowser } from "./useOpenInSystemBrowser";

const NO_MODIFIER = { metaKey: false, ctrlKey: false } as const;

/** Rejects on settings read failure without opening a browser, or when nothing can open the link. */
export function useOpenLink(threadRef: ScopedThreadRef | null | undefined): (
  url: string,
  options?: {
    readonly event?: ResolveLinkTargetInput["event"];
    readonly threadRef?: ScopedThreadRef | undefined;
  },
) => Promise<void> {
  const openPreview = useAtomCommand(previewEnvironment.open, { reportFailure: false });
  const openInSystemBrowser = useOpenInSystemBrowser(threadRef?.environmentId ?? null);
  return async (url, options = {}) => {
    const targetThreadRef = options.threadRef ?? threadRef;
    const canOpenInApp = canOpenLinksInApp(targetThreadRef);
    const target = resolveLinkTarget({
      url,
      event: options.event ?? NO_MODIFIER,
      preference: await resolveBrowserLinkTargetPreference(),
      canOpenInApp,
    });
    const openInPanel = async () => {
      if (!targetThreadRef) return false;
      const result = await openUrlInPreview({ threadRef: targetThreadRef, url, openPreview });
      if (isAtomCommandInterrupted(result)) return true;
      if (result._tag === "Success") {
        recordVisitForThread(targetThreadRef, url);
        return true;
      }
      const failure = squashAtomCommandFailure(result);
      if (isBrowserSettingsReadError(failure)) throw failure;
      console.error(result.cause);
      return false;
    };
    await openLinkTarget({
      url,
      target,
      canOpenInApp,
      openInPanel,
      openInSystemBrowser: () => openInSystemBrowser(url),
    });
  };
}
