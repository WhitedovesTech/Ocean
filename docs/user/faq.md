# FAQ

## Is Ocean a harness?

No. A harness turns an LLM into an agent (tools, execution loop, and results)—like Claude Code's Agent SDK or Codex App Server. Ocean drives those harnesses through one fast interface; it does not work without at least one installed agent.

Bring your own: Claude Code, Codex, Grok Build, OpenCode, Google Antigravity, Kiro, Pi, Muse Code, fx, or any [ACP agent](./providers-acp.md). See [Provider setup](./install.md#providers).

## Why use Ocean instead of Claude Code or the Codex app?

- **Bring your own subscription**: Use Claude, Codex, and every other agent you already have installed in one place.
- **Remote-first**: Run `ocean up` on any box and drive it from anywhere.
- **Open source (MIT)**: Fork the source code under your own branding if you ever want something different.

## Can I use Ocean with my Claude Code subscription?

Yes.

## How much does Ocean cost?

Nothing. You pay your own model/agent providers. Ocean Connect needs your own deployment. You can also use your LAN or Tailscale.

## Can I connect more than 3 machines with Ocean Connect?

No. Deregister a host you no longer use, or reach the extra machines over your [local or private network](./remote-access.md#pair-over-a-lan-or-private-network).

## Why is my Claude 5-hour limit draining so fast?

Since v0.1.7, Claude in Ocean drains your 5-hour limit at the same rate as Claude Code directly (an earlier Anthropic Agent SDK discrepancy has been resolved). If you still see it, [update Ocean](./updating.md) on the machine running your agents.

## How do I use Ocean remotely?

Your agents run wherever the Ocean server runs (desktop, server, or VPS). Run `ocean up` on that machine and connect via Ocean Connect, LAN or Tailscale. See [Remote access](./remote-access.md).

## How do I use Ocean on my phone?

Run `ocean up` on your computer or turn on Ocean Connect, then open the pairing link in your phone's browser. The phone is a remote control—your host computer runs the agents and must stay on. See [Remote access](./remote-access.md).

## Why does Ocean Connect keep disconnecting?

Open **Settings → Environments**, select the machine, and choose **Details**—the first failed check identifies the cause. See [Ocean Connect troubleshooting](./ocean-connect-troubleshooting.md). Tailscale also works great as a direct fallback.

## Will I get banned for using my subscription?

No. Ocean stays within the TOS of Claude Code, Codex, Google Antigravity, Grok Build, and official ACP bindings.

## Can I add a bunch of accounts for one provider?

Ocean intentionally does not include an automatic multi-account switcher to avoid risking provider TOS bans. Adding a separate work/personal account is supported ([Codex](./providers-codex.md#use-multiple-accounts), [Claude](./providers-claude.md#multiple-accounts-and-presets)). For larger pools managed externally (e.g. via [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI)), Ocean can display pooled limits under Usage ([Connect a hub](./usage.md#connect-a-cliproxyapi-hub)).

## Can I use an API key or OpenRouter instead of a subscription?

Yes. Add another provider instance in **Settings → Providers** with its own environment variables and endpoint (your subscription setup stays untouched). See [OpenRouter for Claude](./providers-claude.md#openrouter-and-local-routers) and [Providers](./install.md#providers).

## Does Ocean support local models?

No. Ocean focuses on frontier coding agents.

## Does my code go to Ocean servers?

No. Code and prompts go directly from your machine to your chosen provider. With Ocean Connect, traffic travels over a Cloudflare tunnel (`cloudflared` on your machine); Ocean's relay coordinates the link without proxying your HTTP/WebSocket sessions.

Ocean sends basic product usage events (provider, model, token totals—no prompts or file contents). Disable with `OCEAN_TELEMETRY_ENABLED=false` or `DO_NOT_TRACK=1`. See [Product usage data](./telemetry.md).

## Worktrees are eating my disk. How do I clean them up?

Enable automatic cleanup in **Settings → Worktrees → Cleanup**, or run **Delete now** in **Settings → Maintenance → Cleanup**. See [Storage cleanup](./project-settings.md#storage-cleanup).

## Is there voice input?

Yes—on-device speech on macOS 26+ desktop, or via a paired environment on web or desktop. See [Voice input](./voice-input.md).

## Does it work on Windows, Mac, and Linux?

Yes, all three (desktop app and CLI). Note: there is no standalone `ocean` binary for Intel Macs (use the desktop app there), and Windows users can also run agents inside WSL. See [Install](./install.md).

## Why is my provider not showing up?

Usually the provider CLI is not installed, not signed in, or not on the `PATH` of the **server machine** (especially with version managers). Authenticate on the server machine first (e.g. `codex login` or `claude auth login`) and set **Binary path** in **Settings → Providers** if needed.

## Something I used is missing in the new server

On Windows, open **Settings → About → Server** and choose **Classic server**. Ocean restarts, and your chats and settings are the same.
