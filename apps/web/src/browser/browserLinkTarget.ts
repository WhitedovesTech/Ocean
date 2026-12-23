import {
  AuthPreviewOperateScope,
  type BrowserLinkTarget,
  type ScopedThreadRef,
} from "@ocean/contracts";

import { ensureClientSettingsHydrated, getClientSettings } from "~/hooks/useSettings";
import { readEnvironmentScope } from "~/state/session";
import { isPreviewAvailableFor } from "./previewRuntime";
import { isWebUrl } from "@ocean/shared/url";

export { isWebUrl };

export interface ResolveLinkTargetInput {
  readonly url: string;
  readonly event: {
    readonly metaKey: boolean;
    readonly ctrlKey: boolean;
    readonly shiftKey?: boolean | undefined;
    readonly altKey?: boolean | undefined;
    readonly button?: number | undefined;
  };
  readonly preference: BrowserLinkTarget;
  readonly canOpenInApp: boolean;
}

export function resolveLinkTarget(input: ResolveLinkTargetInput): BrowserLinkTarget {
  if (
    input.event.metaKey ||
    input.event.ctrlKey ||
    input.event.shiftKey ||
    input.event.altKey ||
    input.event.button === 1
  )
    return "system";
  if (input.preference !== "app") return "system";
  if (!input.canOpenInApp) return "system";
  if (!isWebUrl(input.url)) return "system";
  return "app";
}

/**
 * Each target falls back to the other, so a machine without a working default browser still opens
 * the link in the panel. Rejects when neither can open it.
 */
export async function openLinkTarget(input: {
  readonly url: string;
  readonly target: BrowserLinkTarget;
  readonly canOpenInApp: boolean;
  /** Resolves false when the panel could not open the link. */
  readonly openInPanel: () => Promise<boolean>;
  readonly openInSystemBrowser: () => Promise<void>;
}): Promise<void> {
  if (input.target === "app" && (await input.openInPanel())) return;
  try {
    await input.openInSystemBrowser();
  } catch (cause) {
    const canFallBack = input.target !== "app" && input.canOpenInApp && isWebUrl(input.url);
    if (canFallBack && (await input.openInPanel())) return;
    throw cause;
  }
}

/** Before hydration, the default "system" would ignore a saved "app" link target. */
export async function resolveBrowserLinkTargetPreference(): Promise<BrowserLinkTarget> {
  await ensureClientSettingsHydrated();
  return getClientSettings().browserLinkTarget;
}

export function canOpenLinksInApp(threadRef: ScopedThreadRef | null | undefined): boolean {
  return (
    threadRef != null &&
    readEnvironmentScope(threadRef.environmentId, AuthPreviewOperateScope) &&
    isPreviewAvailableFor(threadRef.environmentId)
  );
}
