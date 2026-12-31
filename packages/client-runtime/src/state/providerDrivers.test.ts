import { describe, expect, it } from "vite-plus/test";

import { canRunProviderDriver, offersManagedProviderAccounts } from "./providerDrivers.ts";

describe("what a server can run", () => {
  it("offers everything from a server that does not say", () => {
    expect(canRunProviderDriver(undefined, "pi")).toBe(true);
    expect(canRunProviderDriver({}, "pi")).toBe(true);
    expect(offersManagedProviderAccounts({})).toBe(true);
  });

  it("offers only the drivers a server names", () => {
    const capabilities = { providerDrivers: ["codex"], managedProviderAccounts: false };
    expect(canRunProviderDriver(capabilities, "codex")).toBe(true);
    expect(canRunProviderDriver(capabilities, "pi")).toBe(false);
    expect(offersManagedProviderAccounts(capabilities)).toBe(false);
  });
});
