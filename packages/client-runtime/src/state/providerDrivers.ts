import type { ExecutionEnvironmentCapabilities } from "@ocean/contracts";

type Capabilities = Pick<
  ExecutionEnvironmentCapabilities,
  "providerDrivers" | "managedProviderAccounts"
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
