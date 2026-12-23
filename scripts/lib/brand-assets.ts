const variantAssets = <const Directory extends string>(directory: Directory) =>
  ({
    source: `assets/${directory}/icon.svg`,
    macosPng: `assets/${directory}/macos-1024.png`,
    linuxPng: `assets/${directory}/linux-1024.png`,
    windowsIco: `assets/${directory}/windows.ico`,
    faviconIco: `assets/${directory}/web-favicon.ico`,
    favicon16Png: `assets/${directory}/web-favicon-16x16.png`,
    favicon32Png: `assets/${directory}/web-favicon-32x32.png`,
    appleTouchIconPng: `assets/${directory}/web-apple-touch-180.png`,
    icon192Png: `assets/${directory}/web-icon-192x192.png`,
    icon512Png: `assets/${directory}/web-icon-512x512.png`,
  }) as const;

export const BRAND_ASSETS = {
  development: variantAssets("dev"),
  nightly: variantAssets("nightly"),
  production: variantAssets("prod"),
} as const;

export type BrandAssets = (typeof BRAND_ASSETS)[keyof typeof BRAND_ASSETS];

export type WebAssetBrand = keyof typeof BRAND_ASSETS;

export const WEB_ASSET_CHANNELS = ["latest", "nightly"] as const;

export type WebAssetChannel = (typeof WEB_ASSET_CHANNELS)[number];

export function resolveWebAssetBrandForChannel(channel: WebAssetChannel): WebAssetBrand {
  return channel === "nightly" ? "nightly" : "production";
}

export interface IconOverride {
  readonly sourceRelativePath: string;
  readonly targetRelativePath: string;
}

const WEB_ICON_TARGET_FILENAMES = {
  faviconIco: "favicon.ico",
  favicon16Png: "favicon-16x16.png",
  favicon32Png: "favicon-32x32.png",
  appleTouchIconPng: "apple-touch-icon.png",
  icon192Png: "icon-192x192.png",
  icon512Png: "icon-512x512.png",
} as const;

export function resolveWebIconOverrides(
  brand: WebAssetBrand,
  targetDirectory: string,
): ReadonlyArray<IconOverride> {
  const assets = BRAND_ASSETS[brand];
  return (
    [
      "faviconIco",
      "favicon16Png",
      "favicon32Png",
      "appleTouchIconPng",
      "icon192Png",
      "icon512Png",
    ] as const
  ).map((key) => ({
    sourceRelativePath: assets[key],
    targetRelativePath: `${targetDirectory}/${WEB_ICON_TARGET_FILENAMES[key]}`,
  }));
}

export const DEVELOPMENT_ICON_OVERRIDES = resolveWebIconOverrides("development", "dist/client");

export const DEVELOPMENT_PUBLIC_ICON_OVERRIDES = resolveWebIconOverrides(
  "development",
  "apps/web/public",
);
