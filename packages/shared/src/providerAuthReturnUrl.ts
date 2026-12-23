import { APP_SCHEME, DEV_APP_SCHEME } from "./appScheme.ts";
import { isLoopbackHost } from "./preview.ts";

function configuredHostedOrigin(hostedAppUrl: string | undefined): string | null {
  const candidate =
    hostedAppUrl !== undefined
      ? hostedAppUrl.trim()
      : typeof process !== "undefined"
        ? (process.env.OCEAN_HOSTED_APP_URL?.trim() ?? "")
        : "";
  if (!candidate) return null;
  try {
    const url = new URL(candidate);
    if (url.username || url.password) return null;
    if (url.protocol === "https:") return url.origin;
    if (url.protocol === "http:" && isLoopbackHost(url.hostname)) return url.origin;
    return null;
  } catch {
    return null;
  }
}

export function providerAuthReturnUrl(
  value: string | undefined,
  hostedAppUrl?: string,
): string | undefined {
  if (!value) return undefined;
  try {
    const url = new URL(value);
    const desktop =
      [`${APP_SCHEME}:`, `${DEV_APP_SCHEME}:`].includes(url.protocol) && url.host === "app";
    const hostedOrigin = configuredHostedOrigin(hostedAppUrl);
    const web =
      ["http:", "https:"].includes(url.protocol) &&
      (isLoopbackHost(url.hostname) || (hostedOrigin !== null && url.origin === hostedOrigin));
    if (
      url.username ||
      url.password ||
      (!desktop && !web) ||
      (url.pathname !== "/welcome" &&
        url.pathname !== "/settings" &&
        !url.pathname.startsWith("/settings/"))
    )
      return undefined;
    for (const key of Array.from(url.searchParams.keys())) {
      if (
        url.pathname === "/welcome" ||
        !["machine", "project", "checkout", "environmentId", "instanceId"].includes(key)
      ) {
        url.searchParams.delete(key);
      }
    }
    if (url.pathname !== "/welcome" || !/^#agents:[\w-]+$/u.test(url.hash)) url.hash = "";
    return url.toString();
  } catch {
    return undefined;
  }
}
