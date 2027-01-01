import type { ExecutionEnvironmentCapabilities } from "@ocean/contracts";

import {
  isSourceControlProviderOffered,
  type OfferedSourceControlProviders,
} from "../operations/projects.ts";
import { sourceControlClients } from "../sourceControlClients.ts";

type Capabilities = Pick<
  ExecutionEnvironmentCapabilities,
  "providerDrivers" | "managedProviderAccounts" | "sourceControlHosts"
>;

/** Whether the environment's server can run agents of this driver. Older servers run them all. */
export function canRunProviderDriver(
  capabilities: Capabilities | null | undefined,
  driver: string,
): boolean {
  return capabilities?.providerDrivers?.includes(driver) ?? true;
}

/** Whether the server can sign a provider account in by itself. */
export function offersManagedProviderAccounts(
  capabilities: Capabilities | null | undefined,
): boolean {
  return capabilities?.managedProviderAccounts !== false;
}

/** Whether the server reads this code host's pull requests and issues. */
export function canUseSourceControlHost(
  capabilities: Capabilities | null | undefined,
  kind: string,
): boolean {
  return capabilities?.sourceControlHosts?.includes(kind) ?? true;
}

/** The person's choice of hosts to offer, less those the server cannot use. */
export function offeredSourceControlHosts(
  offered: OfferedSourceControlProviders | undefined,
  capabilities: Capabilities | null | undefined,
): OfferedSourceControlProviders | undefined {
  if (capabilities?.sourceControlHosts === undefined) return offered;
  return Object.fromEntries(
    sourceControlClients.definitions.map(({ kind }) => [
      kind,
      canUseSourceControlHost(capabilities, kind) && isSourceControlProviderOffered(offered, kind),
    ]),
  );
}
