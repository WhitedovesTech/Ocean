import type { ProviderDriverKind } from "@ocean/contracts";
import { T } from "gt-react";

/** What turning on usage access lets Ocean read for this agent. Keep in step with its usage reader. */
export function UsageAccessReads({ driver }: { readonly driver: ProviderDriverKind }) {
  switch (driver) {
    case "claudeAgent":
      return (
        <T>
          Reads its session history, and the account ID Claude Code saved, to match limits to your
          account.
        </T>
      );
    case "antigravity":
      return (
        <T>
          Reads its conversation history, and hands a copy of its sign-in file, unread, to
          Antigravity to ask Google for your limits.
        </T>
      );
    case "cursor":
      return <T>Asks Grok Build for your account's usage, using the API key you gave Ocean.</T>;
    default:
      return <T>Reads its session history.</T>;
  }
}
