#!/usr/bin/env node

import * as NodeRuntime from "@effect/platform-node/NodeRuntime";
import * as NodeServices from "@effect/platform-node/NodeServices";
import * as Console from "effect/Console";
import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";
import * as Path from "effect/Path";
import * as Schema from "effect/Schema";
import { Command, Flag } from "effect/cli";
import sharp from "sharp";

import { BRAND_ASSETS, DEVELOPMENT_PUBLIC_ICON_OVERRIDES } from "./lib/brand-assets.ts";
import { encodePngIco, WINDOWS_ICON_SIZES } from "./lib/icon-export.ts";

const FAVICON_SIZES = [16, 32, 48] as const;
const ROUNDED_TILE = 'rx="228"';
// macOS draws app icons on an 824px body inside a 1024px canvas.
const MACOS_BODY = 824;
const MACOS_INSET = 100;

class IconExportError extends Schema.TaggedError<IconExportError>()("IconExportError", {
  path: Schema.String,
  cause: Schema.Defect(),
}) {
  override get message(): string {
    return `Could not export ${this.path}.`;
  }
}

class IconsOutdatedError extends Schema.TaggedError<IconsOutdatedError>()("IconsOutdatedError", {
  paths: Schema.Array(Schema.String),
}) {
  override get message(): string {
    return `Run \`vp run icons:export\`. These icons do not match their SVG source:\n${this.paths.join("\n")}`;
  }
}

const renderPng = (svg: string, size: number) =>
  sharp(Buffer.from(svg), { density: Math.min(2400, Math.max(72, (72 * size * 2) / 1024)) })
    .resize(size, size)
    .png({ compressionLevel: 9 })
    .toBuffer();

const renderIco = async (svg: string, sizes: ReadonlyArray<number>) =>
  encodePngIco(
    await Promise.all(sizes.map(async (size) => ({ size, contents: await renderPng(svg, size) }))),
  );

const renderMacos = async (svg: string) =>
  sharp(await renderPng(svg, MACOS_BODY))
    .extend({
      top: MACOS_INSET,
      bottom: MACOS_INSET,
      left: MACOS_INSET,
      right: MACOS_INSET,
      background: { r: 0, g: 0, b: 0, alpha: 0 },
    })
    .png({ compressionLevel: 9 })
    .toBuffer();

const run = Effect.fn("exportBrandIcons")(function* (check: boolean) {
  const fs = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;
  const root = yield* path.fromFileUrl(new URL("..", import.meta.url));
  const outdated: string[] = [];

  const emit = Effect.fn("exportBrandIcons.emit")(function* (
    relativePath: string,
    render: () => Promise<Buffer>,
  ) {
    const file = path.join(root, relativePath);
    const contents = yield* Effect.tryPromise({
      try: render,
      catch: (cause) => new IconExportError({ path: relativePath, cause }),
    });
    if (!check) return yield* fs.writeFile(file, contents);
    const current = yield* fs.readFile(file).pipe(Effect.orElseSucceed(() => new Uint8Array()));
    if (!contents.equals(current)) outdated.push(relativePath);
  });

  for (const assets of Object.values(BRAND_ASSETS)) {
    const svg = yield* fs.readFileString(path.join(root, assets.source));
    // iOS rounds home-screen icons itself, so transparent corners would show as black.
    const square = svg.replace(ROUNDED_TILE, "");
    yield* emit(assets.macosPng, () => renderMacos(svg));
    yield* emit(assets.linuxPng, () => renderPng(svg, 1024));
    yield* emit(assets.windowsIco, () => renderIco(svg, WINDOWS_ICON_SIZES));
    yield* emit(assets.faviconIco, () => renderIco(svg, FAVICON_SIZES));
    yield* emit(assets.favicon16Png, () => renderPng(svg, 16));
    yield* emit(assets.favicon32Png, () => renderPng(svg, 32));
    yield* emit(assets.appleTouchIconPng, () => renderPng(square, 180));
    yield* emit(assets.icon192Png, () => renderPng(svg, 192));
    yield* emit(assets.icon512Png, () => renderPng(svg, 512));
  }

  for (const { sourceRelativePath, targetRelativePath } of DEVELOPMENT_PUBLIC_ICON_OVERRIDES) {
    const source = yield* fs.readFile(path.join(root, sourceRelativePath));
    yield* emit(targetRelativePath, () => Promise.resolve(Buffer.from(source)));
  }

  if (outdated.length > 0) return yield* new IconsOutdatedError({ paths: outdated });
  yield* Console.log(check ? "Brand icons match their sources." : "Exported brand icons.");
});

const exportBrandIconsCommand = Command.make(
  "export-brand-icons",
  {
    check: Flag.Boolean("check").pipe(
      Flag.withDescription("Verify the tracked icons without writing."),
      Flag.withDefault(false),
    ),
  },
  ({ check }) => run(check),
).pipe(Command.withDescription("Render every app icon from its SVG source."));

Command.run(exportBrandIconsCommand, { version: "0.0.0" }).pipe(
  Effect.provide(NodeServices.layer),
  NodeRuntime.runMain,
);
