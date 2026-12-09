# lolipoper

> **ロリポップ！AIゲートウェイの利用者による非公式ツールです。** 運営会社とは関係がなく、公式のサポートはありません。
>
> **An unofficial tool made by a user of Lolipop! AI Gateway.** It is not affiliated with or supported by the gateway's operator.

lolipoper は、ロリポップ！AIゲートウェイの API キーを選んで、端末ワークスペース管理ツール [herdr](https://github.com/herdrdev/herdr) を起動するランチャーです。その中で `claude` / `codex` / `pi` を打つと、自動でゲートウェイ経由になります。

lolipoper is a launcher: pick a Lolipop! AI Gateway API key, and it opens [herdr](https://github.com/herdrdev/herdr). Inside it, `claude`, `codex` and `pi` talk to the gateway automatically.

## Install

```sh
npx lolipoper
```

or

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/ryoshin0830/lolipoper/releases/latest/download/lolipoper-installer.sh | sh
```

The installer puts `lolipoper` in `~/.local/bin` and adds it to `PATH` in your shell profile. Set `LOLIPOPER_NO_MODIFY_PATH=1` to skip that.

Supported: macOS (arm64, x64), Linux (arm64, x64, including WSL2).

## What it changes, and what it does not

- It does **not** touch `~/.claude`, `~/.codex`, `~/.pi`, or your usual herdr config and sessions.
- herdr runs as its own session (`lolipoper`) with its own config file.
- API keys are stored in the macOS Keychain, or in `~/.config/lolipoper/` (mode 0600) on Linux.
- The key is read only when `claude` / `codex` / `pi` starts. It is not exported to your shell.
- No telemetry.

See [docs/design.md](docs/design.md) for details.

## License

MIT
