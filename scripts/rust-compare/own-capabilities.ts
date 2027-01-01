// What only the Rust server says about itself, on purpose: the parts it cannot
// do, so clients do not offer them. Compared exactly.
// Node says neither, which clients take for "all of them".
export const OWN: Readonly<Record<string, unknown>> = {
  providerDrivers: ["codex", "claudeAgent", "opencode", "antigravity"],
  managedProviderAccounts: false,
  workflows: false,
  guestLinks: false,
  backgroundCompaction: false,
  sourceControlHosts: ["github"],
};
