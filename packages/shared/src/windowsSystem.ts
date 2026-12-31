// Effect-free so the standalone service launcher can use it.

/** Windows system tools are run by absolute path, independent of PATH and the working directory. */
export const windowsSystem32Path = (env: NodeJS.ProcessEnv, executable: string) =>
  `${env.SystemRoot || env.SYSTEMROOT || env.windir || String.raw`C:\Windows`}\\System32\\${executable}`;

export const windowsPowerShellPath = (env: NodeJS.ProcessEnv) =>
  windowsSystem32Path(env, String.raw`WindowsPowerShell\v1.0\powershell.exe`);

export const isWindowsPowerShellCommand = (command: string) =>
  /(?:^|[\\/])powershell\.exe$/i.test(command);

/**
 * Removes `PSModulePath` so Windows PowerShell 5.1 does not inherit a PowerShell 7 module path
 * and fail to load its built-in modules (`Get-Acl`, `Get-Process`, `Start-Process`, etc.).
 */
export const withoutPsModulePath = <T extends Record<string, unknown>>(env: T): T => {
  const next = { ...env };
  for (const key of Object.keys(next)) {
    if (key.toLowerCase() === "psmodulepath") delete next[key];
  }
  return next;
};
