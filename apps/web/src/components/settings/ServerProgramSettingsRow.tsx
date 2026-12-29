import type { DesktopServerProgram } from "@ocean/contracts";
import { T, useGT } from "gt-react";
import { useState } from "react";

import { desktopServerProgramAtom } from "~/state/desktopServerProgram";
import { useEnvironmentQuery } from "~/state/query";
import {
  AlertDialog,
  AlertDialogClose,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogPopup,
  AlertDialogTitle,
} from "../ui/alert-dialog";
import { Button } from "../ui/button";
import { Select, SelectItem, SelectPopup, SelectTrigger, SelectValue } from "../ui/select";
import { stackedThreadToast, toastManager } from "../ui/toast";
import { SettingsRow } from "./settingsLayout";
import { useSearchableSetting } from "./settingsSearch";

/** Which server the desktop app runs on this computer. Changing it restarts the app. */
export function ServerProgramSettingsRow() {
  const gt = useGT();
  const setting = useSearchableSetting();
  const state = useEnvironmentQuery(desktopServerProgramAtom).data;
  const [asked, setAsked] = useState<DesktopServerProgram | null>(null);

  if (!state?.available) return null;
  const labels = { node: gt`Classic server`, rust: gt`New server` };
  const restart = (program: DesktopServerProgram) => {
    setAsked(null);
    void window.desktopBridge?.setServerProgram?.(program).catch(() => {
      toastManager.add(
        stackedThreadToast({ type: "error", title: gt`Could not switch the server` }),
      );
    });
  };

  return (
    <>
      <SettingsRow
        {...setting("server-program")}
        description={
          state.forced
            ? gt`Set by the OCEAN_SERVER_PROGRAM variable on this computer.`
            : gt`The server Ocean runs on this computer. With network access on, the classic server runs.`
        }
        control={
          <Select
            value={state.program}
            onValueChange={(value) => {
              if (value !== state.program) setAsked(value as DesktopServerProgram);
            }}
          >
            <SelectTrigger
              size="sm"
              className="w-full sm:w-40"
              aria-label={gt`Server`}
              disabled={state.forced}
            >
              <SelectValue>{labels[state.program]}</SelectValue>
            </SelectTrigger>
            <SelectPopup align="end" alignItemWithTrigger={false}>
              <SelectItem hideIndicator value="rust">
                {labels.rust}
              </SelectItem>
              <SelectItem hideIndicator value="node">
                {labels.node}
              </SelectItem>
            </SelectPopup>
          </Select>
        }
      />
      {asked === null ? null : (
        <AlertDialog open onOpenChange={(open) => !open && setAsked(null)}>
          <AlertDialogPopup>
            <AlertDialogHeader>
              <AlertDialogTitle>
                <T>Restart Ocean to switch the server?</T>
              </AlertDialogTitle>
              <AlertDialogDescription>
                <T>Running agents stop. Your chats and settings stay.</T>
              </AlertDialogDescription>
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogClose render={<Button variant="outline" />}>
                <T>Cancel</T>
              </AlertDialogClose>
              <Button onClick={() => restart(asked)}>
                <T>Restart</T>
              </Button>
            </AlertDialogFooter>
          </AlertDialogPopup>
        </AlertDialog>
      )}
    </>
  );
}
