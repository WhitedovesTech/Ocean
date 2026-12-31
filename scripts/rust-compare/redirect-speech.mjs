// Preloaded into the Node server by the voice comparison: speech provider and
// model addresses go to the fake server on loopback instead.
const base = process.env.OCEAN_FAKE_PROVIDERS;
const hosts = new Set([
  "api.openai.com",
  "api.x.ai",
  "openrouter.ai",
  "api.elevenlabs.io",
  "huggingface.co",
  "github.com",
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
