// oxlint-disable effecttsgo/node-builtin-import -- Tests exercise the Node filesystem build boundary.

import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

import { symlinksSupported } from "@ocean/shared/testing/symlinks";
import { afterEach, describe, expect, it } from "vite-plus/test";

import {
  type CargoCrate,
  cargoLicenseEntries,
  generateThirdPartyLicenseManifest,
  isAllowedLicenseExpression,
} from "./third-party-licenses.js";

const tempDirectories: string[] = [];

async function writeJson(path: string, value: unknown): Promise<void> {
  await NodeFSP.mkdir(NodePath.dirname(path), { recursive: true });
  await NodeFSP.writeFile(path, `${JSON.stringify(value)}\n`, "utf8");
}

async function createFixture(): Promise<{
  readonly appManifest: string;
  readonly configFile: string;
  readonly dependencyRoot: string;
  readonly root: string;
}> {
  const root = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "ocean-licenses-"));
  tempDirectories.push(root);
  const appManifest = NodePath.join(root, "package.json");
  const dependencyRoot = NodePath.join(root, "node_modules", "demo-dependency");
  const configFile = NodePath.join(root, "third-party-licenses.config.json");

  await writeJson(appManifest, {
    name: "fixture-app",
    dependencies: { "demo-dependency": "1.2.3" },
  });
  await writeJson(NodePath.join(dependencyRoot, "package.json"), {
    name: "demo-dependency",
    version: "1.2.3",
    license: "MIT",
    main: "index.js",
    repository: "example/demo-dependency",
  });
  await NodeFSP.writeFile(NodePath.join(dependencyRoot, "index.js"), "export {};\n", "utf8");
  await NodeFSP.writeFile(
    NodePath.join(dependencyRoot, "LICENSE"),
    "Demo MIT license text\n",
    "utf8",
  );
  await NodeFSP.writeFile(NodePath.join(root, "asset-notice.txt"), "Asset notice text\n", "utf8");
  await writeJson(configFile, {
    customNotices: [
      {
        name: "demo-asset",
        license: "CC-BY-4.0",
        noticeFile: "asset-notice.txt",
        bundles: ["assets", "web"],
      },
    ],
    packageOverrides: [],
  });
  return { appManifest, configFile, dependencyRoot, root };
}

afterEach(async () => {
  await Promise.all(
    tempDirectories
      .splice(0)
      .map((directory) => NodeFSP.rm(directory, { force: true, recursive: true })),
  );
});

describe("third-party license generation", () => {
  it("collects production packages and custom asset notices", async () => {
    const fixture = await createFixture();
    const manifest = await generateThirdPartyLicenseManifest({
      configFile: fixture.configFile,
      packageManifests: [{ bundle: "web", path: fixture.appManifest }],
    });

    expect(manifest).toEqual({
      schemaVersion: 1,
      entries: [
        {
          bundles: ["assets", "web"],
          kind: "custom",
          license: "CC-BY-4.0",
          name: "demo-asset",
          noticeText: "Asset notice text",
          sourceUrl: null,
          version: null,
        },
        {
          bundles: ["web"],
          kind: "package",
          license: "MIT",
          name: "demo-dependency",
          noticeText: "Demo MIT license text",
          sourceUrl: "https://github.com/example/demo-dependency",
          version: "1.2.3",
        },
      ],
    });
  });

  it.skipIf(!symlinksSupported)(
    "lists every package behind sibling symlinked bundled modules",
    async () => {
      const { dependencyRoot, root } = await createFixture();
      const otherRoot = NodePath.join(root, "node_modules", "other-dependency");
      await writeJson(NodePath.join(otherRoot, "package.json"), {
        name: "other-dependency",
        version: "2.0.0",
        license: "MIT",
      });
      await NodeFSP.writeFile(NodePath.join(otherRoot, "LICENSE"), "Other license\n", "utf8");
      await NodeFSP.writeFile(NodePath.join(otherRoot, "index.js"), "export {};\n", "utf8");
      const links = NodePath.join(root, "node_modules", ".links");
      await NodeFSP.mkdir(links);
      await NodeFSP.symlink(
        NodePath.join(dependencyRoot, "index.js"),
        NodePath.join(links, "a.js"),
      );
      await NodeFSP.symlink(NodePath.join(otherRoot, "index.js"), NodePath.join(links, "b.js"));

      const manifest = await generateThirdPartyLicenseManifest({
        packageManifests: [],
        bundleName: "web",
        bundledModuleIds: [NodePath.join(links, "a.js"), NodePath.join(links, "b.js")],
      });

      expect(manifest.entries.map((entry) => entry.name)).toEqual([
        "demo-dependency",
        "other-dependency",
      ]);
    },
  );

  it("fails when a production package has no distributable notice text", async () => {
    const fixture = await createFixture();
    await NodeFSP.rm(NodePath.join(fixture.dependencyRoot, "LICENSE"));

    await expect(
      generateThirdPartyLicenseManifest({
        configFile: fixture.configFile,
        packageManifests: [{ bundle: "web", path: fixture.appManifest }],
      }),
    ).rejects.toThrow("does not include a license or notice file");
  });
});

describe("Rust crate notices", () => {
  it.each([
    ["MIT/Apache-2.0", true],
    ["GPL-3.0-only OR MIT", true],
    ["(MIT OR Apache-2.0) AND Unicode-3.0", true],
    ["Apache-2.0 WITH LLVM-exception", true],
    ["MIT AND LGPL-2.1-or-later", false],
    ["AGPL-3.0-only", false],
    ["GPL-2.0-only WITH Classpath-exception-2.0", false],
    ["(MIT", false],
  ])("judges %s", (expression, allowed) => {
    expect(isAllowedLicenseExpression(expression)).toBe(allowed);
  });

  it("fails on a crate that carries C code nobody has checked", async () => {
    const { configFile, root } = await createFixture();
    await writeJson(NodePath.join(root, "vendor", "project", "code.c"), "");

    await expect(
      cargoLicenseEntries({
        configFile,
        crates: [
          {
            authors: [],
            directory: root,
            homepage: null,
            license: "MIT",
            name: "vendoring",
            repository: null,
            version: "1.0.0",
          },
        ],
      }),
    ).rejects.toThrow("nobody has checked, for example vendor/project/code.c");
  });

  // The fff_c notices are written by hand from one release's library.
  it("describes the fff_c release the server ships", async () => {
    const read = async (path: string) =>
      JSON.parse(await NodeFSP.readFile(new URL(path, import.meta.url), "utf8"));
    const config = await read("../../third-party-licenses.config.json");
    const server = await read("../../apps/server/package.json");
    const notice = config.customNotices.find((entry: { name: string }) =>
      entry.name.startsWith("fff_c "),
    );

    expect(notice.version).toBe(server.dependencies["@ff-labs/fff-node"]);
  });

  it("names every crate it cannot ship", async () => {
    const { configFile, root } = await createFixture();
    const crate = (name: string, license: string | null): CargoCrate => ({
      authors: [],
      directory: root,
      homepage: null,
      license,
      name,
      repository: null,
      version: "1.0.0",
    });

    await expect(
      cargoLicenseEntries({
        configFile,
        crates: [crate("copyleft", "GPL-3.0-only"), crate("unmarked", null)],
      }),
    ).rejects.toThrow(
      /copyleft@1\.0\.0 has a license that is not allowed[^]*unmarked@1\.0\.0 does not declare a license/,
    );
  });
});
