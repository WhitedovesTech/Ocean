import {
  OCEAN_PROJECT_FILE_NAME,
  type EnvironmentId,
  type OceanProjectFile,
  type OceanProjectFileScript,
} from "@ocean/contracts";
import { parseOceanProjectFile } from "@ocean/shared/oceanProjectFile";

import { useProjectFileQuery } from "~/components/files/projectFilesQueryState";

const NO_SCRIPTS: ReadonlyArray<OceanProjectFileScript> = [];

export interface OceanProjectFileState {
  status: "loading" | "missing" | "invalid" | "valid";
  file: OceanProjectFile | null;
  scripts: ReadonlyArray<OceanProjectFileScript>;
  refresh: () => void;
}

export function useOceanProjectFileState(
  environmentId: EnvironmentId,
  cwd: string | null,
): OceanProjectFileState {
  const query = useProjectFileQuery(
    environmentId,
    cwd ?? "",
    OCEAN_PROJECT_FILE_NAME,
    cwd !== null,
  );
  const contents = query.data && !query.data.truncated ? query.data.contents : null;
  const isPending = query.isPending;
  const refresh = query.refresh;
  if (contents === null) {
    return {
      status: isPending ? "loading" : "missing",
      file: null,
      scripts: NO_SCRIPTS,
      refresh,
    } as const;
  }
  const file = parseOceanProjectFile(contents);
  if (file === null) {
    return { status: "invalid", file: null, scripts: NO_SCRIPTS, refresh } as const;
  }
  return { status: "valid", file, scripts: file.scripts ?? NO_SCRIPTS, refresh } as const;
}
