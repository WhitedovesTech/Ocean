import { DEFAULT_BROWSER_LINK_TARGET } from "@ocean/contracts";
import { describe, expect, it } from "vite-plus/test";

import { openLinkTarget, resolveLinkTarget } from "./browserLinkTarget";

const url = "https://example.com/";

const openWith = async (input: {
  readonly ctrlKey: boolean;
  readonly panelWorks?: boolean;
  readonly browserWorks?: boolean;
}) => {
  const opened: string[] = [];
  const target = resolveLinkTarget({
    url,
    event: { metaKey: false, ctrlKey: input.ctrlKey },
    preference: DEFAULT_BROWSER_LINK_TARGET,
    canOpenInApp: true,
  });
  await openLinkTarget({
    url,
    target,
    canOpenInApp: true,
    openInPanel: async () => {
      opened.push("panel");
      return input.panelWorks ?? true;
    },
    openInSystemBrowser: async () => {
      opened.push("browser");
      if (input.browserWorks === false) throw new Error("no browser");
    },
  }).catch(() => opened.push("failed"));
  return opened;
};

describe("opening a web link with default settings", () => {
  it("uses the panel for a click and the default browser for a Ctrl-click", async () => {
    expect(await openWith({ ctrlKey: false })).toEqual(["panel"]);
    expect(await openWith({ ctrlKey: true })).toEqual(["browser"]);
  });

  it("falls back to the other one, and fails only when neither works", async () => {
    expect(await openWith({ ctrlKey: true, browserWorks: false })).toEqual(["browser", "panel"]);
    expect(await openWith({ ctrlKey: false, panelWorks: false })).toEqual(["panel", "browser"]);
    expect(await openWith({ ctrlKey: false, panelWorks: false, browserWorks: false })).toEqual([
      "panel",
      "browser",
      "failed",
    ]);
  });
});
