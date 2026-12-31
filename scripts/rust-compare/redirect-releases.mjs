// Preloaded into the Node server by the update comparison: the release channels
// and the npm registry answer from the stand-in on loopback instead.
const base = process.env.OCEAN_FAKE_RELEASES;
const hosts = new Set([
  "registry.npmjs.org",
  "downloads.claude.ai",
  "releases.openai.com",
  "antigravity-cli-auto-updater-974169037036.us-central1.run.app",
]);
const real = globalThis.fetch;
if (base) {
  globalThis.fetch = (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (!hosts.has(url.hostname)) return real(input, init);
    const target = `${base}/${url.hostname}${url.pathname}${url.search}`;
    return real(input instanceof Request ? new Request(target, input) : target, init);
  };
}
