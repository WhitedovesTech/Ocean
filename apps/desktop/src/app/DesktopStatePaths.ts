import * as Option from "effect/Option";

export type JoinPath = (first: string, ...segments: string[]) => string;

function normalizeConfiguredBaseDir(oceanHome: Option.Option<string>): Option.Option<string> {
  if (Option.isNone(oceanHome)) {
    return Option.none();
  }
  const trimmed = oceanHome.value.trim();
  return trimmed.length > 0 ? Option.some(trimmed) : Option.none();
}

export function resolveDesktopBaseDir(input: {
  readonly homeDirectory: string;
  readonly joinPath: JoinPath;
  readonly oceanHome: Option.Option<string>;
}): string {
  return Option.getOrElse(normalizeConfiguredBaseDir(input.oceanHome), () =>
    input.joinPath(input.homeDirectory, ".ocean"),
  );
}

export function resolveDesktopStateDir(input: {
  readonly baseDir: string;
  readonly isDevelopment: boolean;
  readonly joinPath: JoinPath;
  readonly oceanHome: Option.Option<string>;
}): string {
  const useDevSubdir =
    input.isDevelopment && Option.isNone(normalizeConfiguredBaseDir(input.oceanHome));
  return input.joinPath(input.baseDir, useDevSubdir ? "dev" : "userdata");
}
