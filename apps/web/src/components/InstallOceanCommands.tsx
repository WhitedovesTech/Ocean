import { T } from "gt-react";
import { cn } from "~/lib/utils";

import { CommandBlock } from "./CommandBlock";

/**
 * Setup steps for another computer: run `command` once `ocean` is installed there.
 * Ocean currently publishes no standalone CLI archive or installer script.
 */
export function InstallOceanCommands({
  command,
  className,
}: {
  readonly command: string;
  readonly className?: string;
}) {
  return (
    <div className={cn("space-y-2", className)}>
      <p className="text-xs text-muted-foreground">
        <T>
          Ocean does not publish a standalone <code className="font-mono">ocean</code> CLI installer
          yet. Once <code className="font-mono">ocean</code> is available on that computer, run:
        </T>
      </p>
      <CommandBlock command={command} />
      <p className="text-xs text-muted-foreground">
        <T>
          If <code className="font-mono">ocean</code> is not found, add the folder containing it to
          your PATH.
        </T>
      </p>
    </div>
  );
}
