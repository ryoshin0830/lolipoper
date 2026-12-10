# lolipoper

> **ロリポップ！AIゲートウェイの利用者による非公式ツールです。** 運営会社とは関係がなく、公式のサポートはありません。
>
> **An unofficial tool made by a user of Lolipop! AI Gateway.** It is not affiliated with or supported by the gateway's operator.

lolipoper は、ロリポップ！AIゲートウェイの API キーを選んで、端末ワークスペース管理ツール [herdr](https://github.com/herdrdev/herdr) を起動するランチャーです。その中で `claude` / `codex` / `pi` を打つと、自動でゲートウェイ経由になります。

lolipoper is a launcher: pick a Lolipop! AI Gateway API key, and it opens [herdr](https://github.com/herdrdev/herdr). Inside it, `claude`, `codex` and `pi` talk to the gateway automatically.

## Install

```sh
npx lolipoper@latest
```

(or `npx lolipoper` if already cached) or

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/ryoshin0830/lolipoper/releases/latest/download/lolipoper-installer.sh | sh
```

The installer puts `lolipoper` in `~/.local/bin` and adds it to `PATH` in your shell profile. Set `LOLIPOPER_NO_MODIFY_PATH=1` to skip that.

Supported: macOS (arm64, x64), Linux (arm64, x64, including WSL2).

## What it changes, and what it does not

- It does **not** touch `~/.claude`, `~/.codex`, `~/.pi`, or your usual herdr config and sessions.
- herdr runs as its own session (`lolipoper`) with its own config file, and keeps that session and its state in `~/.config/lolipoper/`, not in `~/.config/herdr/`.
- Inside herdr, a single unified right-side panel (`lolipoper`) shows the active API key status and searchable model list. Choosing a model applies it to all harnesses (`claude` / `codex` / `pi`) strictly inside lolipoper and offers to safely restart and resume any running harnesses. Use `Ctrl+B m` anywhere to open the model selector popup, or `Ctrl+B i` to toggle the right panel in the current tab.
- API keys are stored in the macOS Keychain, or in `~/.config/lolipoper/keys/` (mode 0600, directory mode 0700) on Linux.
- The key is read only when `claude` / `codex` / `pi` starts and is never exported to your pane shell. Note that Claude Code receives `ANTHROPIC_AUTH_TOKEN` as a process environment variable (due to the gateway's single-auth-header constraint) and may pass it to child processes it spawns, and any process running as your user can run `lolipoper token` over a pipe; set a spending limit and expiry on keys used with untrusted repositories.
- No telemetry.
- Claude Code's output limit (`CLAUDE_CODE_MAX_OUTPUT_TOKENS`) and pi's model `maxTokens` are set to 8192 tokens. The gateway reserves the cost of the output limit from your balance before each request, so large defaults can fail with `402 Insufficient balance` on a small balance. If you set `CLAUDE_CODE_MAX_OUTPUT_TOKENS` yourself, lolipoper keeps your value.
  Claude Code の出力上限 (`CLAUDE_CODE_MAX_OUTPUT_TOKENS`) と pi の `maxTokens` を 8192 トークンにします。ゲートウェイはリクエストの前に出力上限ぶんの料金を残高から見積もるため、既定の大きな上限だと残高が少ないときに 402 になります。`CLAUDE_CODE_MAX_OUTPUT_TOKENS` を自分で設定していれば、その値を使います。

See [docs/design.md](docs/design.md) for details.

## License

MIT
