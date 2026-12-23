import { matchers, routes, type Transform, type VercelConfig } from "@vercel/config/v1";

// One host can serve both release channels by forwarding to the deployment of each. There is no
// default address: without all three, a deployment serves only its own build.
const ROUTER_HOST = process.env.OCEAN_HOSTED_ROUTER_HOST;
const LATEST_ORIGIN = process.env.OCEAN_HOSTED_LATEST_ORIGIN;
const NIGHTLY_ORIGIN = process.env.OCEAN_HOSTED_NIGHTLY_ORIGIN;
const HOSTED_WEB_CHANNEL_COOKIE = "ocean_web_channel";
const CLEAN_CHANNEL_QUERY_TRANSFORMS = [
  {
    type: "request.query",
    op: "delete",
    target: { key: "channel" },
  },
] satisfies Transform[];

function channelCookie(channel: "latest" | "nightly"): string {
  return [
    `${HOSTED_WEB_CHANNEL_COOKIE}=${channel}`,
    "Path=/",
    "Max-Age=31536000",
    "HttpOnly",
    "Secure",
    "SameSite=Lax",
  ].join("; ");
}

export const config: VercelConfig = {
  buildCommand:
    'vp run --filter @ocean/web build && node ../../scripts/apply-web-brand-assets.ts --channel "${VITE_HOSTED_APP_CHANNEL:-latest}"',
  git: {
    deploymentEnabled: false,
  },
  // Vercel's cached node_modules is linked to the workspace's .pnpm-store.
  installCommand:
    "npm install -g vite-plus && vp exec -w -- env pnpm_config_store_dir=.pnpm-store vp install --ignore-scripts --filter '@ocean/scripts...' --filter '@ocean/web...'",
  routes: [
    {
      src: "/__ocean/channel",
      has: [matchers.query("channel", "nightly")],
      transforms: CLEAN_CHANNEL_QUERY_TRANSFORMS,
      headers: {
        Location: "/",
        "Set-Cookie": channelCookie("nightly"),
      },
      status: 302,
    },
    {
      src: "/__ocean/channel",
      transforms: CLEAN_CHANNEL_QUERY_TRANSFORMS,
      headers: {
        Location: "/",
        "Set-Cookie": channelCookie("latest"),
      },
      status: 302,
    },
    ...(ROUTER_HOST && LATEST_ORIGIN && NIGHTLY_ORIGIN
      ? [
          {
            src: "/(.*)",
            has: [
              matchers.host(ROUTER_HOST),
              matchers.cookie(HOSTED_WEB_CHANNEL_COOKIE, "nightly"),
            ],
            dest: `${NIGHTLY_ORIGIN}/$1`,
          },
          {
            src: "/(.*)",
            has: [matchers.host(ROUTER_HOST)],
            dest: `${LATEST_ORIGIN}/$1`,
          },
        ]
      : []),
  ],
  rewrites: [routes.rewrite("/(.*)", "/index.html")],
};
