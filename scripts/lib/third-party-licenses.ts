// oxlint-disable effecttsgo/node-builtin-import, effecttsgo/global-fetch -- Vite's build plugin runs before an Effect runtime exists.

import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
import * as NodeModule from "node:module";
import * as NodeUtil from "node:util";

import type { Plugin } from "vite-plus";

const THIRD_PARTY_LICENSES_FILE_NAME = "third-party-licenses.json";
const SPDX_LICENSE_LIST_VERSION = "v3.28.0";
const SPDX_LICENSE_LIST_REVISION = "c4a7237ec8f4654e867546f9f409749300f1bf4c";
const SPDX_TEMPLATE_DIRECTORY = "third-party-licenses/spdx";

export interface ThirdPartyLicenseEntry {
  readonly bundles: ReadonlyArray<string>;
  readonly kind: "custom" | "package";
  readonly license: string;
  readonly name: string;
  readonly noticeText: string;
  readonly sourceUrl: string | null;
  readonly version: string | null;
}

export interface ThirdPartyLicenseManifest {
  readonly schemaVersion: 1;
  readonly entries: ReadonlyArray<ThirdPartyLicenseEntry>;
}

export interface ThirdPartyLicensePackageManifest {
  readonly bundle: string;
  readonly path: string | URL;
}

export interface ThirdPartyLicensesPluginOptions {
  readonly configFile?: string | URL;
  readonly packageManifests: ReadonlyArray<ThirdPartyLicensePackageManifest>;
  readonly bundleName: string;
}

interface GeneratedNoticeConfigEntry {
  readonly copyrights?: ReadonlyArray<string>;
  readonly licenseId: string;
  readonly preamble?: ReadonlyArray<string>;
}

interface PackageJson {
  readonly bin?: unknown;
  readonly browser?: unknown;
  readonly dependencies?: Readonly<Record<string, string>>;
  readonly exports?: unknown;
  readonly homepage?: unknown;
  readonly license?: unknown;
  readonly licenses?: unknown;
  readonly main?: unknown;
  readonly module?: unknown;
  readonly name?: unknown;
  readonly optionalDependencies?: Readonly<Record<string, string>>;
  readonly "react-native"?: unknown;
  readonly repository?: unknown;
  readonly sass?: unknown;
  readonly style?: unknown;
  readonly types?: unknown;
  readonly typings?: unknown;
  readonly version?: unknown;
}

interface CustomNoticeConfigEntry {
  readonly bundles?: ReadonlyArray<string>;
  readonly includeInBundles?: ReadonlyArray<string>;
  readonly license: string;
  readonly name: string;
  readonly generatedNotices?: ReadonlyArray<GeneratedNoticeConfigEntry>;
  readonly noticeFiles?: ReadonlyArray<string>;
  readonly sourceUrl?: string;
  readonly version?: string;
}

interface PackageNoticeOverrideConfigEntry {
  readonly generatedNotices?: ReadonlyArray<GeneratedNoticeConfigEntry>;
  readonly license?: string;
  readonly name?: string;
  readonly noticeFile?: string;
  readonly repositoryUrl?: string;
  readonly sourceUrl?: string;
  readonly version?: string;
}

/** Code from another project that a crate compiles into the binary. */
interface CargoComponentConfigEntry {
  /** Why a license outside the allow-list ships anyway. */
  readonly accepted?: string;
  readonly crate: string;
  /** Paths inside the crate's folder; they are left out of the crate's own notice. */
  readonly files?: ReadonlyArray<string>;
  readonly license: string;
  readonly name: string;
  readonly preamble?: ReadonlyArray<string>;
  /** What to do when the license check fails. */
  readonly remedy?: string;
  readonly sourceUrl: string;
}

interface CargoConfig {
  readonly components: ReadonlyArray<CargoComponentConfigEntry>;
  /** Crates whose C, assembly or prebuilt code someone has checked, at that version. */
  readonly nativeCode: ReadonlyArray<{ readonly crate: string; readonly version: string }>;
}

interface ThirdPartyLicensesConfig {
  readonly cargo: CargoConfig;
  readonly customNotices: ReadonlyArray<CustomNoticeConfigEntry>;
  readonly packageOverrides: ReadonlyArray<PackageNoticeOverrideConfigEntry>;
}

interface SpdxLicenseDetails {
  readonly licenseId: string;
  readonly licenseText: string;
}

interface CollectedPackage {
  readonly bundles: Set<string>;
  readonly packageJson: PackageJson;
  readonly packageRoot: string;
}

interface PackageCollection {
  readonly byIdentity: Map<string, CollectedPackage>;
}

const EMPTY_CONFIG: ThirdPartyLicensesConfig = {
  cargo: { components: [], nativeCode: [] },
  customNotices: [],
  packageOverrides: [],
};

const NOTICE_FILE_PATTERN = /^(?:licen[cs]e|copying|notice)(?:[._-].*)?$/i;
const NOTICE_TEXT_EXTENSIONS = new Set([
  "",
  ".0bsd",
  ".agpl",
  ".apache2",
  ".bsd",
  ".gpl",
  ".isc",
  ".lgpl",
  ".markdown",
  ".md",
  ".mit",
  ".mpl",
  ".mpl2",
  ".rst",
  ".txt",
  ".unlicense",
]);
const FIRST_PARTY_PACKAGE_PREFIX = "@ocean/";

function isNoticeTextFile(fileName: string): boolean {
  return (
    NOTICE_FILE_PATTERN.test(fileName) &&
    NOTICE_TEXT_EXTENSIONS.has(NodePath.extname(fileName).toLowerCase())
  );
}

function asPath(value: string | URL): string {
  return value instanceof URL ? NodeURL.fileURLToPath(value) : NodePath.resolve(value);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readRequiredString(value: Record<string, unknown>, key: string, context: string): string {
  const field = value[key];
  if (typeof field !== "string" || field.trim().length === 0) {
    throw new Error(`${context} must define a non-empty "${key}" string.`);
  }
  return field.trim();
}

function readOptionalString(
  value: Record<string, unknown>,
  key: string,
  context: string,
): string | undefined {
  const field = value[key];
  if (field === undefined) return undefined;
  if (typeof field !== "string" || field.trim().length === 0) {
    throw new Error(`${context} must define "${key}" as a non-empty string when present.`);
  }
  return field.trim();
}

function readOptionalStringArray(
  value: Record<string, unknown>,
  key: string,
  context: string,
): ReadonlyArray<string> | undefined {
  const field = value[key];
  if (field === undefined) return undefined;
  if (
    !Array.isArray(field) ||
    field.length === 0 ||
    field.some((entry) => typeof entry !== "string" || entry.trim().length === 0)
  ) {
    throw new Error(`${context} must define "${key}" as a non-empty string array.`);
  }
  return field.map((entry) => (entry as string).trim());
}

function decodeGeneratedNotice(value: unknown, context: string): GeneratedNoticeConfigEntry {
  if (!isRecord(value)) throw new Error(`${context} must be an object.`);
  const copyrights = readOptionalStringArray(value, "copyrights", context);
  const preamble = readOptionalStringArray(value, "preamble", context);
  return {
    licenseId: readRequiredString(value, "licenseId", context),
    ...(copyrights !== undefined ? { copyrights } : {}),
    ...(preamble !== undefined ? { preamble } : {}),
  };
}

function decodeGeneratedNotices(
  value: unknown,
  context: string,
): ReadonlyArray<GeneratedNoticeConfigEntry> | undefined {
  if (value === undefined) return undefined;
  if (!Array.isArray(value) || value.length === 0) {
    throw new Error(`${context} must define "generatedNotices" as a non-empty array.`);
  }
  return value.map((entry, index) =>
    decodeGeneratedNotice(entry, `${context} generated notice at index ${String(index)}`),
  );
}

function decodeCustomNotices(value: unknown): ReadonlyArray<CustomNoticeConfigEntry> {
  if (value === undefined) return [];
  if (!Array.isArray(value)) {
    throw new Error('Third-party license config field "customNotices" must be an array.');
  }
  return value.map((entry, index) => {
    const context = `Third-party custom notice at index ${String(index)}`;
    if (!isRecord(entry)) throw new Error(`${context} must be an object.`);
    const version = readOptionalString(entry, "version", context);
    const sourceUrl = readOptionalString(entry, "sourceUrl", context);
    const bundles = readOptionalStringArray(entry, "bundles", context);
    const includeInBundles = readOptionalStringArray(entry, "includeInBundles", context);
    const noticeFile = readOptionalString(entry, "noticeFile", context);
    const noticeFiles = readOptionalStringArray(entry, "noticeFiles", context);
    const generatedNotices = decodeGeneratedNotices(entry.generatedNotices, context);
    const noticeSourceCount =
      Number(noticeFile !== undefined) +
      Number(noticeFiles !== undefined) +
      Number(generatedNotices !== undefined);
    if (noticeSourceCount !== 1) {
      throw new Error(
        `${context} must define exactly one of "noticeFile", "noticeFiles", or "generatedNotices".`,
      );
    }
    return {
      name: readRequiredString(entry, "name", context),
      license: readRequiredString(entry, "license", context),
      ...(noticeFile !== undefined ? { noticeFiles: [noticeFile] } : {}),
      ...(noticeFiles !== undefined ? { noticeFiles } : {}),
      ...(generatedNotices !== undefined ? { generatedNotices } : {}),
      ...(version !== undefined ? { version } : {}),
      ...(sourceUrl !== undefined ? { sourceUrl } : {}),
      ...(bundles !== undefined ? { bundles } : {}),
      ...(includeInBundles !== undefined ? { includeInBundles } : {}),
    };
  });
}

function decodePackageOverrides(value: unknown): ReadonlyArray<PackageNoticeOverrideConfigEntry> {
  if (value === undefined) return [];
  if (!Array.isArray(value)) {
    throw new Error('Third-party license config field "packageOverrides" must be an array.');
  }
  return value.map((entry, index) => {
    const context = `Third-party package override at index ${String(index)}`;
    if (!isRecord(entry)) throw new Error(`${context} must be an object.`);
    const name = readOptionalString(entry, "name", context);
    const repositoryUrl = readOptionalString(entry, "repositoryUrl", context);
    if ((name === undefined) === (repositoryUrl === undefined)) {
      throw new Error(`${context} must define exactly one of "name" or "repositoryUrl".`);
    }
    const version = readOptionalString(entry, "version", context);
    const license = readOptionalString(entry, "license", context);
    const noticeFile = readOptionalString(entry, "noticeFile", context);
    const generatedNotice =
      entry.generatedNotice === undefined
        ? undefined
        : decodeGeneratedNotice(entry.generatedNotice, `${context} generated notice`);
    const generatedNotices = decodeGeneratedNotices(entry.generatedNotices, context);
    if (
      Number(noticeFile !== undefined) +
        Number(generatedNotice !== undefined) +
        Number(generatedNotices !== undefined) >
      1
    ) {
      throw new Error(
        `${context} can define only one of "noticeFile", "generatedNotice", or "generatedNotices".`,
      );
    }
    const sourceUrl = readOptionalString(entry, "sourceUrl", context);
    return {
      ...(name !== undefined ? { name } : {}),
      ...(repositoryUrl !== undefined ? { repositoryUrl } : {}),
      ...(version !== undefined ? { version } : {}),
      ...(license !== undefined ? { license } : {}),
      ...(noticeFile !== undefined ? { noticeFile } : {}),
      ...(generatedNotice !== undefined ? { generatedNotices: [generatedNotice] } : {}),
      ...(generatedNotices !== undefined ? { generatedNotices } : {}),
      ...(sourceUrl !== undefined ? { sourceUrl } : {}),
    };
  });
}

function decodeCargoConfig(value: unknown): CargoConfig {
  if (value === undefined) return EMPTY_CONFIG.cargo;
  const context = 'Third-party license config field "cargo"';
  if (!isRecord(value)) throw new Error(`${context} must be an object.`);
  const list = (key: string) => {
    const field = value[key] ?? [];
    if (!Array.isArray(field) || !field.every(isRecord)) {
      throw new Error(`${context} must define "${key}" as an array of objects.`);
    }
    return field;
  };
  return {
    components: list("components").map((entry) => {
      const accepted = readOptionalString(entry, "accepted", context);
      const files = readOptionalStringArray(entry, "files", context);
      const preamble = readOptionalStringArray(entry, "preamble", context);
      const remedy = readOptionalString(entry, "remedy", context);
      if (files === undefined && preamble === undefined) {
        throw new Error(`${context} components must define "files" or "preamble".`);
      }
      return {
        crate: readRequiredString(entry, "crate", context),
        license: readRequiredString(entry, "license", context),
        name: readRequiredString(entry, "name", context),
        sourceUrl: readRequiredString(entry, "sourceUrl", context),
        ...(accepted !== undefined ? { accepted } : {}),
        ...(files !== undefined ? { files } : {}),
        ...(preamble !== undefined ? { preamble } : {}),
        ...(remedy !== undefined ? { remedy } : {}),
      };
    }),
    nativeCode: list("nativeCode").map((entry) => ({
      crate: readRequiredString(entry, "crate", context),
      version: readRequiredString(entry, "version", context),
    })),
  };
}

async function readConfig(configFile: string | URL | undefined): Promise<{
  readonly config: ThirdPartyLicensesConfig;
  readonly directory: string;
}> {
  if (configFile === undefined) {
    return { config: EMPTY_CONFIG, directory: NodePath.resolve(".") };
  }
  const configPath = asPath(configFile);
  const source = await NodeFSP.readFile(configPath, "utf8");
  const decoded = JSON.parse(source) as unknown;
  if (!isRecord(decoded)) throw new Error("Third-party license config must contain an object.");
  return {
    config: {
      cargo: decodeCargoConfig(decoded.cargo),
      customNotices: decodeCustomNotices(decoded.customNotices),
      packageOverrides: decodePackageOverrides(decoded.packageOverrides),
    },
    directory: NodePath.dirname(configPath),
  };
}

function spdxTemplatePath(configDirectory: string, licenseId: string): string {
  return NodePath.join(
    configDirectory,
    SPDX_TEMPLATE_DIRECTORY,
    SPDX_LICENSE_LIST_VERSION,
    `${licenseId}.json`,
  );
}

function decodeSpdxLicenseDetails(value: unknown, expectedLicenseId: string): SpdxLicenseDetails {
  if (
    !isRecord(value) ||
    value.licenseId !== expectedLicenseId ||
    typeof value.licenseText !== "string" ||
    value.licenseText.trim().length === 0
  ) {
    throw new Error(`SPDX returned invalid license details for ${expectedLicenseId}.`);
  }
  return { licenseId: expectedLicenseId, licenseText: value.licenseText.trim() };
}

async function readSpdxLicense(
  configDirectory: string,
  licenseId: string,
): Promise<SpdxLicenseDetails | null> {
  try {
    const source = await NodeFSP.readFile(spdxTemplatePath(configDirectory, licenseId), "utf8");
    return decodeSpdxLicenseDetails(JSON.parse(source) as unknown, licenseId);
  } catch (error) {
    const code = isRecord(error) && typeof error.code === "string" ? error.code : null;
    if (code === "ENOENT") return null;
    throw error;
  }
}

async function downloadSpdxLicense(configDirectory: string, licenseId: string): Promise<void> {
  const url = `https://raw.githubusercontent.com/spdx/license-list-data/${SPDX_LICENSE_LIST_REVISION}/json/details/${encodeURIComponent(licenseId)}.json`;
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(
      `Could not download SPDX license ${licenseId}: HTTP ${String(response.status)}.`,
    );
  }
  const details = decodeSpdxLicenseDetails((await response.json()) as unknown, licenseId);
  const templatePath = spdxTemplatePath(configDirectory, licenseId);
  await NodeFSP.mkdir(NodePath.dirname(templatePath), { recursive: true });
  await NodeFSP.writeFile(templatePath, `${JSON.stringify(details, null, 2)}\n`, "utf8");
}

function renderGeneratedNotice(config: GeneratedNoticeConfigEntry, licenseText: string): string {
  const copyrights = config.copyrights ?? [];
  let renderedLicense = licenseText;
  if (copyrights.length > 0) {
    const placeholderPattern = /^Copyright[^\n]*(?:<year>|<copyright holders>|<owner>)[^\n]*$/m;
    if (placeholderPattern.test(renderedLicense)) {
      renderedLicense = renderedLicense.replace(placeholderPattern, copyrights.join("\n"));
    } else if (config.licenseId === "ISC") {
      renderedLicense = renderedLicense.replace(
        /^(?:Copyright[^\n]*\n)+/m,
        `${copyrights.join("\n")}\n`,
      );
    } else {
      renderedLicense = `${copyrights.join("\n")}\n\n${renderedLicense}`;
    }
  }
  return [...(config.preamble ?? []), renderedLicense].join("\n\n").trim();
}

async function generatedNoticeText(
  configs: ReadonlyArray<GeneratedNoticeConfigEntry>,
  configDirectory: string,
): Promise<string> {
  const sections = await Promise.all(
    configs.map(async (config) => {
      const details = await readSpdxLicense(configDirectory, config.licenseId);
      if (!details) {
        throw new Error(
          `SPDX license template ${config.licenseId} is missing. Run \`vp run licenses:sync\` and commit ${SPDX_TEMPLATE_DIRECTORY}.`,
        );
      }
      return renderGeneratedNotice(config, details.licenseText);
    }),
  );
  return sections.join("\n\n---\n\n");
}

function configuredGeneratedNotices(
  config: ThirdPartyLicensesConfig,
): ReadonlyArray<GeneratedNoticeConfigEntry> {
  return [
    ...config.customNotices.flatMap((notice) => notice.generatedNotices ?? []),
    ...config.packageOverrides.flatMap((override) => override.generatedNotices ?? []),
  ];
}

async function syncConfiguredGeneratedNotices(
  config: ThirdPartyLicensesConfig,
  directory: string,
): Promise<void> {
  const licenseIds = [
    ...new Set(configuredGeneratedNotices(config).map((notice) => notice.licenseId)),
  ].sort((left, right) => left.localeCompare(right));
  await Promise.all(
    licenseIds.map(async (licenseId) => {
      if (!(await readSpdxLicense(directory, licenseId))) {
        await downloadSpdxLicense(directory, licenseId);
      }
    }),
  );
}

export async function syncThirdPartyLicenseNotices(configFile: string | URL): Promise<void> {
  const { config, directory } = await readConfig(configFile);
  await syncConfiguredGeneratedNotices(config, directory);
}

async function readPackageJson(packageJsonPath: string): Promise<PackageJson> {
  const source = await NodeFSP.readFile(packageJsonPath, "utf8");
  const value = JSON.parse(source) as unknown;
  if (!isRecord(value)) throw new Error(`Package manifest is not an object: ${packageJsonPath}`);
  return value as PackageJson;
}

function packageIdentity(packageJson: PackageJson, packageRoot: string): string {
  const name =
    typeof packageJson.name === "string" ? packageJson.name : NodePath.basename(packageRoot);
  const version = typeof packageJson.version === "string" ? packageJson.version : "unknown";
  return `${name}@${version}`;
}

async function findPackageRoot(
  resolvedPath: string,
  expectedName?: string,
): Promise<{ readonly packageJson: PackageJson; readonly packageRoot: string } | null> {
  let current = NodePath.dirname(resolvedPath);
  const root = NodePath.parse(current).root;

  while (current !== root) {
    const packageJsonPath = NodePath.join(current, "package.json");
    try {
      const packageJson = await readPackageJson(packageJsonPath);
      const matchesExpectedPackage =
        expectedName !== undefined
          ? packageJson.name === expectedName
          : typeof packageJson.name === "string" && typeof packageJson.version === "string";
      if (matchesExpectedPackage) {
        return { packageJson, packageRoot: await NodeFSP.realpath(current) };
      }
    } catch (error) {
      const code = isRecord(error) && typeof error.code === "string" ? error.code : null;
      if (code !== "ENOENT" && code !== "ENOTDIR") throw error;
    }
    current = NodePath.dirname(current);
  }
  return null;
}

async function resolveDependencyPackage(
  dependencyName: string,
  fromPackageJsonPath: string,
): Promise<{ readonly packageJson: PackageJson; readonly packageRoot: string } | null> {
  const requireFromPackage = NodeModule.createRequire(fromPackageJsonPath);
  const candidates = [`${dependencyName}/package.json`, dependencyName];
  for (const candidate of candidates) {
    try {
      const resolved = requireFromPackage.resolve(candidate);
      const found = await findPackageRoot(resolved, dependencyName);
      if (found) return found;
    } catch (error) {
      const code = isRecord(error) && typeof error.code === "string" ? error.code : null;
      if (code !== "MODULE_NOT_FOUND" && code !== "ERR_PACKAGE_PATH_NOT_EXPORTED") throw error;
    }
  }

  let current = NodePath.dirname(fromPackageJsonPath);
  const root = NodePath.parse(current).root;
  while (true) {
    const packageRoot = NodePath.join(current, "node_modules", dependencyName);
    try {
      const packageJson = await readPackageJson(NodePath.join(packageRoot, "package.json"));
      if (packageJson.name === dependencyName) {
        return { packageJson, packageRoot: await NodeFSP.realpath(packageRoot) };
      }
    } catch (error) {
      const code = isRecord(error) && typeof error.code === "string" ? error.code : null;
      if (code !== "ENOENT" && code !== "ENOTDIR") throw error;
    }
    if (current === root) break;
    current = NodePath.dirname(current);
  }
  return null;
}

function dependencyNames(packageJson: PackageJson): ReadonlyArray<string> {
  return [
    ...new Set([
      ...Object.keys(packageJson.dependencies ?? {}),
      ...Object.keys(packageJson.optionalDependencies ?? {}),
    ]),
  ].sort((left, right) => left.localeCompare(right));
}

interface ExportTarget {
  readonly path: string;
  readonly underTypesCondition: boolean;
}

function exportTargets(value: unknown, underTypesCondition = false): ReadonlyArray<ExportTarget> {
  if (typeof value === "string") return [{ path: value, underTypesCondition }];
  if (Array.isArray(value))
    return value.flatMap((item) => exportTargets(item, underTypesCondition));
  if (value === null || typeof value !== "object") return [];
  return Object.entries(value).flatMap(([key, item]) =>
    exportTargets(item, underTypesCondition || key.startsWith("types") || key === "typings"),
  );
}

function isTypeDeclaration(target: ExportTarget): boolean {
  return (
    target.underTypesCondition ||
    /\.d\.[cm]?ts$/u.test(target.path) ||
    target.path === "./package.json"
  );
}

function isDeclared(value: unknown): boolean {
  if (typeof value === "string") return value.trim() !== "";
  return value !== null && typeof value === "object" && Object.keys(value).length > 0;
}

async function fileExists(path: string): Promise<boolean> {
  try {
    await NodeFSP.access(path);
    return true;
  } catch {
    return false;
  }
}

/** Type declarations plus no JS entry mean nothing ships; a types name/condition alone does not prove that. */
async function isTypeOnlyPackage(packageJson: PackageJson, packageRoot: string): Promise<boolean> {
  const targets = exportTargets(packageJson.exports);
  const declaresTypes =
    isDeclared(packageJson.types) ||
    isDeclared(packageJson.typings) ||
    targets.some(isTypeDeclaration);
  if (!declaresTypes) return false;
  const entries = [
    packageJson.main,
    packageJson.module,
    packageJson.browser,
    packageJson["react-native"],
    packageJson.bin,
    packageJson.style,
    packageJson.sass,
  ];
  if (entries.some(isDeclared) || targets.some((target) => !isTypeDeclaration(target))) {
    return false;
  }
  // Without `exports`, Node still loads the package's index file, an empty `main` included.
  if (packageJson.exports !== undefined && packageJson.exports !== null) return true;
  for (const indexFile of ["index.js", "index.json", "index.node"]) {
    if (await fileExists(NodePath.join(packageRoot, indexFile))) return false;
  }
  return true;
}

async function collectProductionDependencyPackages(
  packageManifests: ReadonlyArray<ThirdPartyLicensePackageManifest>,
): Promise<PackageCollection> {
  const collection: PackageCollection = {
    byIdentity: new Map(),
  };
  const visited = new Set<string>();
  // Bundles share most of their tree, so the same edge would otherwise be resolved once per bundle.
  const resolutions = new Map<string, ReturnType<typeof resolveDependencyPackage>>();

  const visitManifest = async (
    packageJsonPath: string,
    bundle: string,
    packageJson: PackageJson,
  ): Promise<void> => {
    for (const dependencyName of dependencyNames(packageJson)) {
      const edge = `${packageJsonPath}\0${dependencyName}`;
      let resolution = resolutions.get(edge);
      if (!resolution) {
        resolution = resolveDependencyPackage(dependencyName, packageJsonPath);
        resolutions.set(edge, resolution);
      }
      const resolved = await resolution;
      if (!resolved) continue;
      const visitKey = `${bundle}:${resolved.packageRoot}`;
      if (visited.has(visitKey)) continue;
      visited.add(visitKey);

      const dependencyPackageJsonPath = NodePath.join(resolved.packageRoot, "package.json");
      const name =
        typeof resolved.packageJson.name === "string" ? resolved.packageJson.name : dependencyName;
      // Type-only packages ship nothing, but what they depend on may, so the walk goes on below.
      if (
        !name.startsWith(FIRST_PARTY_PACKAGE_PREFIX) &&
        !(await isTypeOnlyPackage(resolved.packageJson, resolved.packageRoot))
      ) {
        const identity = packageIdentity(resolved.packageJson, resolved.packageRoot);
        const existing = collection.byIdentity.get(identity);
        if (existing) {
          existing.bundles.add(bundle);
        } else {
          collection.byIdentity.set(identity, {
            bundles: new Set([bundle]),
            packageJson: resolved.packageJson,
            packageRoot: resolved.packageRoot,
          });
        }
      }

      await visitManifest(dependencyPackageJsonPath, bundle, resolved.packageJson);
    }
  };

  for (const manifest of packageManifests) {
    const path = asPath(manifest.path);
    await visitManifest(path, manifest.bundle, await readPackageJson(path));
  }
  return collection;
}

function moduleFilePath(moduleId: string): string | null {
  if (moduleId.startsWith("\0") || moduleId.includes("\0")) return null;
  const withoutQuery = moduleId.split(/[?#]/, 1)[0] ?? moduleId;
  const viteFilePath = withoutQuery.startsWith("/@fs/")
    ? withoutQuery.slice("/@fs/".length)
    : withoutQuery;
  const filePath = withoutQuery.startsWith("file:")
    ? NodeURL.fileURLToPath(withoutQuery)
    : /^[A-Za-z]:[\\/]/.test(viteFilePath)
      ? viteFilePath
      : NodePath.resolve("/", viteFilePath);
  const normalized = filePath.replaceAll("\\", "/");
  return normalized.includes("/node_modules/") ? filePath : null;
}

async function addBundledModulePackages(
  collection: PackageCollection,
  moduleIds: ReadonlyArray<string>,
  bundle: string,
): Promise<void> {
  const scanned = new Set<string>();
  for (const moduleId of moduleIds) {
    const filePath = moduleFilePath(moduleId);
    if (!filePath) continue;
    let found: Awaited<ReturnType<typeof findPackageRoot>>;
    try {
      // Resolve symlinks before grouping: neighbouring links can point into different packages.
      const resolved = await NodeFSP.realpath(filePath);
      const directory = NodePath.dirname(resolved);
      if (scanned.has(directory)) continue;
      scanned.add(directory);
      found = await findPackageRoot(resolved);
    } catch (error) {
      const code = isRecord(error) && typeof error.code === "string" ? error.code : null;
      if (code === "ENOENT" || code === "ENOTDIR") continue;
      throw error;
    }
    if (!found || typeof found.packageJson.name !== "string") continue;
    if (found.packageJson.name.startsWith(FIRST_PARTY_PACKAGE_PREFIX)) continue;
    const identity = packageIdentity(found.packageJson, found.packageRoot);
    const existing = collection.byIdentity.get(identity);
    if (existing) {
      existing.bundles.add(bundle);
    } else {
      collection.byIdentity.set(identity, {
        bundles: new Set([bundle]),
        packageJson: found.packageJson,
        packageRoot: found.packageRoot,
      });
    }
  }
}

function normalizeLicense(packageJson: PackageJson): string | null {
  if (typeof packageJson.license === "string" && packageJson.license.trim().length > 0) {
    return packageJson.license.trim();
  }
  if (isRecord(packageJson.license) && typeof packageJson.license.type === "string") {
    return packageJson.license.type.trim() || null;
  }
  const declaredLicenses = Array.isArray(packageJson.license)
    ? packageJson.license
    : packageJson.licenses;
  if (Array.isArray(declaredLicenses)) {
    const licenses = declaredLicenses
      .map((entry) => {
        if (typeof entry === "string") return entry.trim();
        if (isRecord(entry) && typeof entry.type === "string") return entry.type.trim();
        return "";
      })
      .filter((entry) => entry.length > 0);
    if (licenses.length > 0) return licenses.join(" OR ");
  }
  return null;
}

function normalizeRepositoryUrl(value: unknown): string | null {
  const raw =
    typeof value === "string"
      ? value
      : isRecord(value) && typeof value.url === "string"
        ? value.url
        : null;
  if (!raw) return null;
  const trimmed = raw.trim();
  if (trimmed.startsWith("github:")) return `https://github.com/${trimmed.slice(7)}`;
  const normalized = trimmed
    .replace(/^git\+ssh:\/\/git@github\.com\//, "https://github.com/")
    .replace(/^git\+/, "")
    .replace(/^git@github\.com:/, "https://github.com/")
    .replace(/^ssh:\/\/(?:git@)?github\.com\//, "https://github.com/")
    .replace(/^git:\/\/github\.com\//, "https://github.com/")
    .replace(/#.*$/, "")
    .replace(/\.git$/, "");
  if (/^[\w.-]+\/[\w.-]+$/.test(normalized)) return `https://github.com/${normalized}`;
  return normalized;
}

function packageSourceUrl(packageJson: PackageJson): string | null {
  if (typeof packageJson.homepage === "string" && packageJson.homepage.trim().length > 0) {
    return packageJson.homepage.trim();
  }
  return normalizeRepositoryUrl(packageJson.repository);
}

async function readPackageNoticeText(packageRoot: string): Promise<string | null> {
  const noticeFiles: string[] = [];
  const rootEntries = await NodeFSP.readdir(packageRoot, { withFileTypes: true });
  noticeFiles.push(
    ...rootEntries
      .filter((entry) => entry.isFile() && isNoticeTextFile(entry.name))
      .map((entry) => entry.name),
  );

  const collectNestedNoticeFiles = async (directory: string, depth: number): Promise<void> => {
    const directoryEntries = await NodeFSP.readdir(NodePath.join(packageRoot, directory), {
      withFileTypes: true,
    });
    const isLicenseDirectory = NodePath.basename(directory).toLowerCase() === "licenses";
    await Promise.all(
      directoryEntries.map(async (entry) => {
        const relativePath = NodePath.join(directory, entry.name);
        if (
          entry.isFile() &&
          (isNoticeTextFile(entry.name) ||
            (isLicenseDirectory &&
              NOTICE_TEXT_EXTENSIONS.has(NodePath.extname(entry.name).toLowerCase())))
        ) {
          noticeFiles.push(relativePath);
          return;
        }
        if (
          depth > 0 &&
          entry.isDirectory() &&
          entry.name !== "node_modules" &&
          entry.name !== ".git"
        ) {
          await collectNestedNoticeFiles(relativePath, depth - 1);
        }
      }),
    );
  };
  await Promise.all(
    rootEntries
      .filter(
        (entry) => entry.isDirectory() && entry.name !== "node_modules" && entry.name !== ".git",
      )
      .map((entry) => collectNestedNoticeFiles(entry.name, 2)),
  );
  noticeFiles.sort((left, right) => left.localeCompare(right));
  if (noticeFiles.length === 0) return null;

  const sections: string[] = [];
  for (const fileName of noticeFiles) {
    const contents = (await NodeFSP.readFile(NodePath.join(packageRoot, fileName), "utf8")).trim();
    if (contents.length === 0) continue;
    sections.push(noticeFiles.length === 1 ? contents : `${fileName}\n\n${contents}`);
  }
  return sections.length > 0 ? sections.join("\n\n---\n\n") : null;
}

function repositoryNoticeKey(packageJson: PackageJson, license: string): string | null {
  const repositoryUrl = normalizeRepositoryUrl(packageJson.repository);
  return repositoryUrl ? `${repositoryUrl.toLowerCase()}\n${license.toLowerCase()}` : null;
}

async function collectRepositoryNotices(
  collection: PackageCollection,
  packageNotices: Map<string, Promise<string | null>>,
): Promise<ReadonlyMap<string, string>> {
  const notices = new Map<string, string>();
  const candidates = await Promise.all(
    [...collection.byIdentity.values()].map(async (collected) => {
      const license = normalizeLicense(collected.packageJson);
      if (!license) return null;
      const key = repositoryNoticeKey(collected.packageJson, license);
      if (!key) return null;
      const noticeText = await packageNoticeText(collected.packageRoot, packageNotices);
      return noticeText ? { key, noticeText } : null;
    }),
  );
  for (const candidate of candidates) {
    if (candidate && !notices.has(candidate.key)) notices.set(candidate.key, candidate.noticeText);
  }
  return notices;
}

function packageNoticeText(
  packageRoot: string,
  cache: Map<string, Promise<string | null>>,
): Promise<string | null> {
  const existing = cache.get(packageRoot);
  if (existing) return existing;
  const notice = readPackageNoticeText(packageRoot);
  cache.set(packageRoot, notice);
  return notice;
}

function findPackageOverride(
  overrides: ReadonlyArray<PackageNoticeOverrideConfigEntry>,
  name: string,
  version: string,
  packageJson: PackageJson,
): PackageNoticeOverrideConfigEntry | undefined {
  const repositoryUrl = normalizeRepositoryUrl(packageJson.repository)?.toLowerCase();
  const matchesRepository = (override: PackageNoticeOverrideConfigEntry) =>
    repositoryUrl !== undefined &&
    override.repositoryUrl !== undefined &&
    normalizeRepositoryUrl(override.repositoryUrl)?.toLowerCase() === repositoryUrl;
  return (
    overrides.find((override) => override.name === name && override.version === version) ??
    overrides.find((override) => override.name === name && override.version === undefined) ??
    overrides.find((override) => matchesRepository(override) && override.version === version) ??
    overrides.find((override) => matchesRepository(override) && override.version === undefined)
  );
}

async function packageEntry(
  collected: CollectedPackage,
  config: ThirdPartyLicensesConfig,
  configDirectory: string,
  packageNotices: Map<string, Promise<string | null>>,
  repositoryNotices: ReadonlyMap<string, string>,
): Promise<ThirdPartyLicenseEntry> {
  const name =
    typeof collected.packageJson.name === "string"
      ? collected.packageJson.name
      : NodePath.basename(collected.packageRoot);
  const version =
    typeof collected.packageJson.version === "string" ? collected.packageJson.version : "unknown";
  const override = findPackageOverride(
    config.packageOverrides,
    name,
    version,
    collected.packageJson,
  );
  const license = override?.license ?? normalizeLicense(collected.packageJson);
  if (!license || /^(?:unlicensed|proprietary)$/i.test(license)) {
    throw new Error(
      `${name}@${version} does not declare a distributable license. Add a package override in the third-party license config if the package publishes its notice elsewhere.`,
    );
  }

  const repositoryKey = repositoryNoticeKey(collected.packageJson, license);
  const noticeText = override?.generatedNotices
    ? await generatedNoticeText(override.generatedNotices, configDirectory)
    : override?.noticeFile
      ? (
          await NodeFSP.readFile(NodePath.resolve(configDirectory, override.noticeFile), "utf8")
        ).trim()
      : ((await packageNoticeText(collected.packageRoot, packageNotices)) ??
        (repositoryKey ? repositoryNotices.get(repositoryKey) : undefined));
  if (!noticeText) {
    throw new Error(
      `${name}@${version} does not include a license or notice file. Add a package override with "noticeFile" or "generatedNotice" in the third-party license config.`,
    );
  }

  return {
    bundles: [...collected.bundles].sort((left, right) => left.localeCompare(right)),
    kind: "package",
    license,
    name,
    noticeText,
    sourceUrl: override?.sourceUrl ?? packageSourceUrl(collected.packageJson),
    version,
  };
}

async function customEntries(
  config: ThirdPartyLicensesConfig,
  configDirectory: string,
  includedBundles: ReadonlySet<string>,
): Promise<ReadonlyArray<ThirdPartyLicenseEntry>> {
  const deviceToolVersions: unknown = JSON.parse(
    await NodeFSP.readFile(
      new URL("../../apps/server/src/device/deviceToolVersions.json", import.meta.url),
      "utf8",
    ),
  );
  if (!isRecord(deviceToolVersions)) throw new Error("Device tool versions must be an object.");
  const entries = await Promise.all(
    config.customNotices
      .filter(
        (notice) =>
          (notice.includeInBundles ?? notice.bundles) === undefined ||
          (notice.includeInBundles ?? notice.bundles)?.some((bundle) =>
            includedBundles.has(bundle),
          ),
      )
      .map(async (notice) => {
        const noticeText = notice.generatedNotices
          ? await generatedNoticeText(notice.generatedNotices, configDirectory)
          : (
              await Promise.all(
                notice.noticeFiles!.map(async (noticeFile) => {
                  const contents = (
                    await NodeFSP.readFile(NodePath.resolve(configDirectory, noticeFile), "utf8")
                  ).trim();
                  if (contents.length === 0) {
                    throw new Error(`Custom third-party notice "${notice.name}" is empty.`);
                  }
                  return contents;
                }),
              )
            ).join("\n\n---\n\n");
        if (noticeText.length === 0) {
          throw new Error(`Custom third-party notice "${notice.name}" is empty.`);
        }
        return {
          bundles: [...(notice.bundles ?? ["assets"])].sort((left, right) =>
            left.localeCompare(right),
          ),
          kind: "custom" as const,
          license: notice.license,
          name: notice.name,
          noticeText,
          sourceUrl: notice.sourceUrl ?? null,
          version:
            readOptionalString(deviceToolVersions, notice.name, "Device tool versions") ??
            notice.version ??
            null,
        };
      }),
  );
  return entries;
}

function entrySort(left: ThirdPartyLicenseEntry, right: ThirdPartyLicenseEntry): number {
  return (
    left.name.localeCompare(right.name) ||
    (left.version ?? "").localeCompare(right.version ?? "") ||
    left.kind.localeCompare(right.kind)
  );
}

function assertUniqueEntries(entries: ReadonlyArray<ThirdPartyLicenseEntry>): void {
  const identities = new Set<string>();
  for (const entry of entries) {
    const identity = JSON.stringify([entry.kind, entry.name, entry.version]);
    if (identities.has(identity)) {
      throw new Error(
        `Third-party license generation found a duplicate ${entry.kind} notice for ${entry.name}${entry.version ? `@${entry.version}` : ""}.`,
      );
    }
    identities.add(identity);
  }
}

export async function generateThirdPartyLicenseManifest(input: {
  readonly configFile?: string | URL;
  readonly packageManifests: ReadonlyArray<ThirdPartyLicensePackageManifest>;
  readonly bundledModuleIds?: ReadonlyArray<string>;
  readonly bundleName?: string;
}): Promise<ThirdPartyLicenseManifest> {
  const [{ config, directory }, collection] = await Promise.all([
    readConfig(input.configFile),
    collectProductionDependencyPackages(input.packageManifests),
  ]);
  if (input.bundledModuleIds && input.bundleName) {
    await addBundledModulePackages(collection, input.bundledModuleIds, input.bundleName);
  }

  const packageNotices = new Map<string, Promise<string | null>>();
  const repositoryNotices = await collectRepositoryNotices(collection, packageNotices);

  const packageEntryResults = await Promise.allSettled(
    [...collection.byIdentity.values()].map((collected) =>
      packageEntry(collected, config, directory, packageNotices, repositoryNotices),
    ),
  );
  const failures = packageEntryResults.flatMap((result) =>
    result.status === "rejected"
      ? [result.reason instanceof Error ? result.reason.message : String(result.reason)]
      : [],
  );
  if (failures.length > 0) {
    throw new Error(
      `Third-party license generation found ${String(failures.length)} invalid package notice${failures.length === 1 ? "" : "s"}:\n${failures.map((failure) => `- ${failure}`).join("\n")}`,
    );
  }
  const packageEntries = packageEntryResults.flatMap((result) =>
    result.status === "fulfilled" ? [result.value] : [],
  );
  const includedBundles = new Set(input.packageManifests.map((manifest) => manifest.bundle));
  if (input.bundleName) includedBundles.add(input.bundleName);
  const manualEntries = await customEntries(config, directory, includedBundles);
  const entries = [...packageEntries, ...manualEntries].sort(entrySort);
  assertUniqueEntries(entries);
  return {
    schemaVersion: 1,
    entries,
  };
}

export interface CargoCrate {
  readonly authors: ReadonlyArray<string>;
  readonly directory: string;
  readonly homepage: string | null;
  readonly license: string | null;
  readonly name: string;
  readonly repository: string | null;
  readonly version: string;
}

const CARGO_ALLOWED_LICENSES = new Set([
  "0BSD",
  "Apache-2.0",
  "Apache-2.0 WITH LLVM-exception",
  "BSD-2-Clause",
  "BSD-3-Clause",
  "BSL-1.0",
  "CC0-1.0",
  "CDLA-Permissive-2.0",
  "ISC",
  "MIT",
  "MIT-0",
  "MPL-2.0",
  "OLDAP-2.8",
  "Unicode-3.0",
  "Unlicense",
  "Zlib",
]);

function licenseTokens(expression: string): string[] {
  // Cargo's old "MIT/Apache-2.0" means OR.
  return expression.replaceAll("/", " OR ").match(/[()]|[^\s()]+/g) ?? [];
}

/** Whether an SPDX expression can be met using only allowed licenses. */
export function isAllowedLicenseExpression(expression: string): boolean {
  const tokens = licenseTokens(expression);
  let index = 0;
  let malformed = false;
  const atom = (): boolean => {
    const token = tokens[index++];
    if (token === "(") {
      const value = anyOf();
      if (tokens[index++] !== ")") malformed = true;
      return value;
    }
    if (token === undefined || /^(?:\)|AND|OR|WITH)$/.test(token)) {
      malformed = true;
      return false;
    }
    if (tokens[index] !== "WITH") return CARGO_ALLOWED_LICENSES.has(token);
    index += 2;
    return CARGO_ALLOWED_LICENSES.has(`${token} WITH ${tokens[index - 1]}`);
  };
  const allOf = (): boolean => {
    let value = atom();
    while (tokens[index] === "AND") {
      index++;
      value = atom() && value;
    }
    return value;
  };
  const anyOf = (): boolean => {
    let value = allOf();
    while (tokens[index] === "OR") {
      index++;
      value = allOf() || value;
    }
    return value;
  };
  const allowed = anyOf();
  return allowed && !malformed && index === tokens.length;
}

/** The outside crates linked into a binary: Cargo's normal dependencies, proc-macros included. */
export async function readCargoCrates(input: {
  readonly workspaceDirectory: string;
  readonly packageName: string;
  readonly target: string;
}): Promise<ReadonlyArray<CargoCrate>> {
  const cargo = async (args: ReadonlyArray<string>) =>
    (
      await NodeUtil.promisify(NodeChildProcess.execFile)("cargo", [...args, "--locked"], {
        // rust-toolchain.toml is found from here.
        cwd: input.workspaceDirectory,
        maxBuffer: 256 * 1024 * 1024,
      })
    ).stdout;
  const [tree, metadata] = await Promise.all([
    cargo([
      "tree",
      "--package",
      input.packageName,
      "--target",
      input.target,
      "--edges",
      "normal",
      "--prefix",
      "none",
      "--format",
      "{p}",
    ]),
    cargo(["metadata", "--format-version", "1", "--filter-platform", input.target]),
  ]);
  return cargoCratesFromOutput(tree, JSON.parse(metadata) as CargoMetadata);
}

interface CargoMetadata {
  readonly packages: ReadonlyArray<{
    readonly authors: ReadonlyArray<string>;
    readonly homepage: string | null;
    readonly id: string;
    readonly license: string | null;
    readonly manifest_path: string;
    readonly name: string;
    readonly repository: string | null;
    readonly version: string;
  }>;
  readonly workspace_members: ReadonlyArray<string>;
}

export function cargoCratesFromOutput(
  tree: string,
  metadata: CargoMetadata,
): ReadonlyArray<CargoCrate> {
  const packages = new Map(metadata.packages.map((pkg) => [`${pkg.name} v${pkg.version}`, pkg]));
  const members = new Set(metadata.workspace_members);
  // A tree line is "name vVersion", then "(proc-macro)", a path or "(*)".
  const linked = new Set(
    tree
      .split("\n")
      .filter((line) => line.trim().length > 0)
      .map((line) => line.trim().split(" ").slice(0, 2).join(" ")),
  );
  return [...linked].flatMap((identity) => {
    const pkg = packages.get(identity);
    if (!pkg) throw new Error(`Cargo metadata does not describe the linked crate ${identity}.`);
    if (members.has(pkg.id)) return [];
    return [
      {
        authors: pkg.authors,
        directory: NodePath.dirname(pkg.manifest_path),
        homepage: pkg.homepage,
        license: pkg.license,
        name: pkg.name,
        repository: pkg.repository,
        version: pkg.version,
      },
    ];
  });
}

const CRATE_NOTICE_PATTERN = /^(?:licen[cs]e|copying|copyright|notice|unlicense)/i;
const SOURCE_FILE_PATTERN = /\.(?:c|cc|cpp|h|json|py|rs|sh|toml)$/i;
const NATIVE_CODE_PATTERN = /\.(?:a|asm|c|cc|cpp|cxx|dll|lib|m|mm|o|obj|s|zig)$/i;

/** Every file in a crate, as sorted "/" paths. */
async function crateFiles(directory: string, prefix = ""): Promise<string[]> {
  const entries = await NodeFSP.readdir(NodePath.join(directory, prefix), { withFileTypes: true });
  const found = await Promise.all(
    entries.map(async (entry) => {
      const path = prefix ? `${prefix}/${entry.name}` : entry.name;
      if (!entry.isDirectory()) return [path];
      return entry.name === "target" || entry.name === ".git" ? [] : crateFiles(directory, path);
    }),
  );
  return found.flat().sort();
}

function isCrateNoticeFile(path: string): boolean {
  const name = NodePath.posix.basename(path);
  return (
    (CRATE_NOTICE_PATTERN.test(name) || /(?:^|\/)licen[cs]es\//i.test(path)) &&
    !SOURCE_FILE_PATTERN.test(name)
  );
}

function normalizeNoticeText(text: string): string {
  return text.replaceAll("\r\n", "\n").trim();
}

async function joinNoticeFiles(directory: string, files: ReadonlyArray<string>): Promise<string> {
  const sections = new Map<string, string[]>();
  for (const file of files) {
    const text = normalizeNoticeText(
      await NodeFSP.readFile(NodePath.join(directory, file), "utf8"),
    );
    if (text.length === 0) continue;
    // Files with the same text share one copy under both names.
    sections.set(text, [...(sections.get(text) ?? []), file]);
  }
  return [...sections]
    .map(([text, names]) => (files.length === 1 ? text : `${names.join(", ")}\n\n${text}`))
    .join("\n\n---\n\n");
}

/** The standard texts for a crate that was published without its license file. */
async function standardCrateNotice(
  crate: CargoCrate,
  license: string,
  configDirectory: string,
): Promise<string> {
  const holders = crate.authors.length > 0 ? crate.authors.join(", ") : `the ${crate.name} authors`;
  const licenseIds = licenseTokens(license).filter((token) => !/^(?:\(|\)|AND|OR)$/.test(token));
  return normalizeNoticeText(
    await generatedNoticeText(
      licenseIds.map((licenseId) => ({ licenseId, copyrights: [`Copyright (c) ${holders}`] })),
      configDirectory,
    ),
  );
}

async function crateEntry(
  crate: CargoCrate,
  config: ThirdPartyLicensesConfig,
  configDirectory: string,
): Promise<ThirdPartyLicenseEntry> {
  const identity = `${crate.name}@${crate.version}`;
  const license = crate.license?.trim();
  if (!license) throw new Error(`Rust crate ${identity} does not declare a license.`);
  if (!isAllowedLicenseExpression(license)) {
    throw new Error(`Rust crate ${identity} has a license that is not allowed: ${license}.`);
  }

  const claimed = new Set(
    config.cargo.components
      .filter((component) => component.crate === crate.name)
      .flatMap((component) => component.files ?? []),
  );
  const allFiles = await crateFiles(crate.directory);
  const native = allFiles.find((file) => NATIVE_CODE_PATTERN.test(file));
  const checked = config.cargo.nativeCode.some(
    (entry) => entry.crate === crate.name && entry.version === crate.version,
  );
  if (native && !checked) {
    throw new Error(
      `Rust crate ${identity} carries C, assembly or prebuilt code that nobody has checked, for example ${native}. Read the licenses in its folder, add each separate project to "cargo.components", then add this version to "cargo.nativeCode" in the third-party license config.`,
    );
  }
  const files = allFiles.filter(isCrateNoticeFile);
  let noticeText = await joinNoticeFiles(
    crate.directory,
    files.filter((file) => !claimed.has(file)),
  );
  // A notice or a bundled component's license deeper down does not license the crate itself.
  if (!files.some((file) => /^(?:licen[cs]e|copying|unlicense)[^/]*$/i.test(file))) {
    const standard = await standardCrateNotice(crate, license, configDirectory);
    noticeText = [standard, noticeText].filter(Boolean).join("\n\n---\n\n");
  }

  const download = `https://crates.io/api/v1/crates/${crate.name}/${crate.version}/download`;
  const project = [crate.repository, crate.homepage]
    .map(normalizeRepositoryUrl)
    .find((url) => url !== null && /^https?:\/\//.test(url));
  if (licenseTokens(license).includes("MPL-2.0")) {
    noticeText = `Source code: this component is used unmodified. Its source is available at ${download}${project ? ` and ${project}` : ""}.\n\n${noticeText}`;
  }
  return {
    bundles: ["desktop"],
    kind: "package",
    license,
    name: crate.name,
    noticeText,
    sourceUrl: project ?? `https://crates.io/crates/${crate.name}/${crate.version}`,
    version: crate.version,
  };
}

async function componentEntry(
  component: CargoComponentConfigEntry,
  crate: CargoCrate,
): Promise<ThirdPartyLicenseEntry> {
  if (!component.accepted && !isAllowedLicenseExpression(component.license)) {
    throw new Error(
      [
        `${component.name}, compiled into ${crate.name}, has a license that is not allowed: ${component.license}.`,
        component.remedy,
      ]
        .filter(Boolean)
        .join(" "),
    );
  }
  const files = component.files
    ? await joinNoticeFiles(crate.directory, component.files).catch((error: unknown) => {
        throw new Error(
          `${component.name}: a license file listed for ${crate.name}@${crate.version} cannot be read.`,
          { cause: error },
        );
      })
    : "";
  return {
    bundles: ["desktop"],
    kind: "custom",
    license: component.license,
    name: `${component.name} (compiled into ${crate.name})`,
    noticeText: [...(component.preamble ?? []), files].filter(Boolean).join("\n\n"),
    sourceUrl: component.sourceUrl,
    version: null,
  };
}

/** One notice per linked crate, plus the code those crates compile in from elsewhere. */
export async function cargoLicenseEntries(input: {
  readonly configFile: string | URL;
  readonly crates: ReadonlyArray<CargoCrate>;
}): Promise<ReadonlyArray<ThirdPartyLicenseEntry>> {
  const { config, directory } = await readConfig(input.configFile);
  const results = await Promise.allSettled([
    ...input.crates.map((crate) => crateEntry(crate, config, directory)),
    ...config.cargo.components.flatMap((component) =>
      input.crates
        .filter((crate) => crate.name === component.crate)
        .map((crate) => componentEntry(component, crate)),
    ),
  ]);
  const failures = results.flatMap((result) =>
    result.status === "rejected"
      ? [result.reason instanceof Error ? result.reason.message : String(result.reason)]
      : [],
  );
  if (failures.length > 0) {
    throw new Error(
      `Third-party license generation found ${String(failures.length)} invalid Rust notice${failures.length === 1 ? "" : "s"}:\n${failures.map((failure) => `- ${failure}`).join("\n")}`,
    );
  }
  return results
    .flatMap((result) => (result.status === "fulfilled" ? [result.value] : []))
    .sort(entrySort);
}

function htmlToText(html: string): string {
  const entities: Record<string, string> = { amp: "&", apos: "'", gt: ">", lt: "<", quot: '"' };
  return html
    .replace(/<[^>]*>/g, "")
    .replace(/&(#x?)?(\w+);/g, (match, numeric: string | undefined, value: string) =>
      numeric
        ? String.fromCodePoint(Number.parseInt(value, numeric === "#x" ? 16 : 10))
        : (entities[value] ?? match),
    )
    .replace(/[ \t]+$/gm, "")
    .replace(/^[ \t]+(?=File\/Directory|License:|Copyright:|Authors:|URL:|Exceptions:)/gm, "")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

/** The standard library is linked into every Rust program; its notices come with the compiler. */
export async function rustStandardLibraryEntry(input: {
  readonly sysroot: string;
  readonly version: string;
}): Promise<ThirdPartyLicenseEntry> {
  const directory = NodePath.join(input.sysroot, "share", "doc", "rust");
  const read = async (file: string) =>
    normalizeNoticeText(
      await NodeFSP.readFile(NodePath.join(directory, file), "utf8").catch((error: unknown) => {
        throw new Error(`The Rust toolchain has no share/doc/rust/${file}.`, { cause: error });
      }),
    );
  // Dependencies repeat the same license files many times over.
  const seen = new Map<string, string>();
  let owner = "";
  const html = (await read("COPYRIGHT-library.html"))
    .replace(/^[^]*?<body>|<ul>[^]*?<\/ul>|<h2[^>]*>Table of Contents<\/h2>/g, "")
    .replace(
      /<h3[^>]*>([^]*?)<\/h3>|<summary>([^]*?)<\/summary>\s*<pre>([^]*?)<\/pre>/g,
      (match, heading: string | undefined, file: string, text: string) => {
        if (heading !== undefined) {
          owner = heading.trim();
          return match;
        }
        const first = seen.get(text.trim());
        if (first !== undefined) return `${file}: the same text as ${first}.`;
        seen.set(text.trim(), `${file} under ${owner}`);
        return `${file}:\n\n${text}`;
      },
    );
  const licenses = await Promise.all(["MIT", "Apache-2.0"].map((id) => read(`licenses/${id}.txt`)));
  return {
    bundles: ["desktop"],
    kind: "custom",
    license: "MIT OR Apache-2.0",
    name: "Rust standard library",
    noticeText: [htmlToText(html), ...licenses].join("\n\n---\n\n"),
    sourceUrl: "https://github.com/rust-lang/rust",
    version: input.version,
  };
}

/** Adds the Rust server's notices to a built manifest, for the package that carries that server. */
export async function addCargoLicenseEntries(input: {
  readonly manifestFile: string;
  readonly entries: ReadonlyArray<ThirdPartyLicenseEntry>;
}): Promise<void> {
  const manifest = JSON.parse(
    await NodeFSP.readFile(input.manifestFile, "utf8"),
  ) as ThirdPartyLicenseManifest;
  const identity = (entry: ThirdPartyLicenseEntry) =>
    JSON.stringify([entry.kind, entry.name, entry.version]);
  const taken = new Set(manifest.entries.map(identity));
  const entries = [
    ...manifest.entries,
    // A crate can share its name and version with an npm package.
    ...input.entries.map((entry) =>
      taken.has(identity(entry)) ? { ...entry, name: `${entry.name} (Rust crate)` } : entry,
    ),
  ].sort(entrySort);
  assertUniqueEntries(entries);
  await NodeFSP.writeFile(input.manifestFile, serializeManifest({ ...manifest, entries }), "utf8");
}

export async function addRustServerLicenseNotices(input: {
  readonly repoRoot: string;
  readonly manifestFile: string;
}): Promise<void> {
  const workspaceDirectory = NodePath.join(input.repoRoot, "rust");
  const rustc = async (args: ReadonlyArray<string>) =>
    (
      await NodeUtil.promisify(NodeChildProcess.execFile)("rustc", [...args], {
        cwd: workspaceDirectory,
      })
    ).stdout.trim();
  const [crates, sysroot, version] = await Promise.all([
    readCargoCrates({
      workspaceDirectory,
      packageName: "ocean-server",
      target: "x86_64-pc-windows-msvc",
    }),
    rustc(["--print", "sysroot"]),
    rustc(["--version"]),
  ]);
  await addCargoLicenseEntries({
    manifestFile: input.manifestFile,
    entries: [
      ...(await cargoLicenseEntries({
        configFile: NodePath.join(input.repoRoot, "third-party-licenses.config.json"),
        crates,
      })),
      await rustStandardLibraryEntry({ sysroot, version: version.split(" ")[1] ?? version }),
    ],
  });
}

function moduleIdsFromBundle(bundle: unknown): ReadonlyArray<string> {
  const ids = new Set<string>();
  if (!isRecord(bundle)) return [];
  for (const output of Object.values(bundle)) {
    if (!isRecord(output) || output.type !== "chunk" || !isRecord(output.modules)) continue;
    for (const id of Object.keys(output.modules)) ids.add(id);
  }
  return [...ids];
}

function serializeManifest(manifest: ThirdPartyLicenseManifest): string {
  return `${JSON.stringify(manifest)}\n`;
}

export function thirdPartyLicensesPlugin(options: ThirdPartyLicensesPluginOptions): Plugin {
  return {
    name: "ocean:third-party-licenses",
    configureServer(server) {
      let manifestPromise: Promise<ThirdPartyLicenseManifest> | null = null;
      server.middlewares.use((request, response, next) => {
        if (request.url?.split("?", 1)[0] !== `/${THIRD_PARTY_LICENSES_FILE_NAME}`) {
          next();
          return;
        }
        manifestPromise ??= generateThirdPartyLicenseManifest({
          packageManifests: options.packageManifests,
          bundleName: options.bundleName,
          ...(options.configFile !== undefined ? { configFile: options.configFile } : {}),
        }).catch((error: unknown) => {
          manifestPromise = null;
          throw error;
        });
        void manifestPromise.then(
          (manifest) => {
            response.statusCode = 200;
            response.setHeader("Content-Type", "application/json; charset=utf-8");
            response.setHeader("Cache-Control", "no-store");
            response.end(serializeManifest(manifest));
          },
          (error: unknown) => {
            next(error instanceof Error ? error : new Error(String(error)));
          },
        );
      });
    },
    async generateBundle(_outputOptions, bundle) {
      const manifest = await generateThirdPartyLicenseManifest({
        packageManifests: options.packageManifests,
        bundledModuleIds: moduleIdsFromBundle(bundle),
        bundleName: options.bundleName,
        ...(options.configFile !== undefined ? { configFile: options.configFile } : {}),
      });
      this.emitFile({
        type: "asset",
        fileName: THIRD_PARTY_LICENSES_FILE_NAME,
        source: serializeManifest(manifest),
      });
    },
  };
}
