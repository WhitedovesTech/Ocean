import { DEFAULT_SERVER_SETTINGS, type ServerSettings } from "@ocean/contracts";
import { applyServerSettingsPatch } from "@ocean/shared/serverSettings";
import { describe, expect, it } from "vite-plus/test";

import { sourceIdFromUrl } from "./AddUsageLimitSourceDialog.logic";

describe("adding usage limit sources", () => {
  it.each([["http://quota.test:8318/a", "http://quota.test:8318/b"]])(
    "retains saved configurations for %s and %s",
    (firstUrl, secondUrl) => {
      let settings: ServerSettings = DEFAULT_SERVER_SETTINGS;
      const sources = [
        [firstUrl, "First source", "first-key"],
        [secondUrl, "Second source", "second-key"],
        [`${secondUrl}/extra`, "Third source", "third-key"],
      ] as const;
      for (const [url, label, managementKey] of sources) {
        const id = sourceIdFromUrl(url, settings.usageLimitSources);
        settings = applyServerSettingsPatch(settings, {
          usageLimitSources: {
            [id]: { kind: "http", url, label, managementKey, enabled: true },
          },
        });
      }
      expect(Object.values(settings.usageLimitSources)).toEqual(
        sources.map(([url, label, managementKey]) => ({
          kind: "http",
          url,
          label,
          managementKey,
          enabled: true,
        })),
      );
    },
  );
});
