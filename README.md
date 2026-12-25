# lolipoper

> ロリポップ！AIゲートウェイの利用者による非公式ツールです。 / An unofficial tool made by a Lolipop! AI Gateway user.

lolipoper は、ロリポップ！AIゲートウェイの API キーを選んで、端末ワークスペース管理ツール [herdr](https://github.com/herdrdev/herdr) を起動するランチャーです。その中で `claude` / `codex` / `pi` / `dsh` を打つと、自動でゲートウェイ経由になります。`dsh` は `dsh web` で使います。ゲートウェイの設定と既定のモデルは lolipoper が決めるので、`dsh web` の設定画面では変えられません。既定のモデルは `Ctrl+B m` で選びます。会話ごとのモデルは画面で選べます。

lolipoper is a launcher: pick a Lolipop! AI Gateway API key, and it opens [herdr](https://github.com/herdrdev/herdr). Inside it, `claude`, `codex`, `pi` and `dsh` talk to the gateway automatically. Use dsh as `dsh web`. lolipoper sets the gateway provider and default model, so the `dsh web` settings cannot change them; pick the default with `Ctrl+B m`. You can still pick a model per chat in the web UI.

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

## Refresh models without restarting / 終了せずに最新にする

ゲートウェイのモデルなどが更新されたら、右側のパネルか `Ctrl+B m` の画面で `r` を押します。lolipoper を終了する必要はありません。右側のパネルへは `Ctrl+B l` で移れます。

- 取り直すもの：モデル一覧とプロバイダー。右側のパネルで押すと、キーの残高・利用額・期限も裏で取り直します。管理トークンを登録してあれば、その費用も取り直します。どれも、取得の途中で押したときは、新しい取得は始めずにそれを待ちます。
- モデル一覧とプロバイダーが終わると、増えた数と減った数が出ます（例：`✓ 更新済 · モデル +2 −1`）。残高や費用は、この表示より後に変わることがあります。
- キーで使えないプロバイダーには「利用不可」と出て、選べません。ゲートウェイのコンソールで許可してから `r` を押すと、選べるようになります。
- 失敗したときは理由が出ます。一覧は前のまま使えます。もう一度 `r` を押してください。
- 使っているモデルが一覧から消えても、lolipoper は勝手に別のモデルに替えません。画面に知らせが出るので、`Enter` で選び直してください。

すでに起動しているツールで、新しいモデルを選べるようになる時は次のとおりです。

| ツール | いつ | やること |
|---|---|---|
| `pi` | すぐ | `/model` を開く |
| `dsh web` | すぐ | 開いているページのモデル選択を開く |
| `claude` / `codex` | 起動し直したあと | パネルか `Ctrl+B m` でモデルを選ぶ。確認の画面で `Enter` を押すと、会話を続けたまま起動し直す |

`claude` の中で `/model <モデル名>` と打ってもすぐ使えますが、Claude Code がその名前を `~/.claude/settings.json` に保存するので、lolipoper の外にも影響します。

When the gateway's models change, press `r` in the right-side panel (`Ctrl+B l` moves there) or in the `Ctrl+B m` popup. There is no need to quit lolipoper.

- What is fetched again: the model list and providers. In the right-side panel, also the key's balance, usage and expiry and, if a management token is registered, its costs, both in the background. Pressing `r` while one of these is being fetched waits for that fetch instead of starting another.
- When the model list and providers are done, the panel says how many models came and went (e.g. `✓ Refreshed · models +2 −1`). The balance and costs may change a little after that.
- Providers your key cannot use are marked `unavailable` and cannot be picked. Allow them in the gateway console, then press `r`.
- If it fails, the panel says why and keeps the previous list. Press `r` again to retry.
- If the model you are using is no longer listed, lolipoper does not switch to another one. It shows a warning; pick another model with `Enter`.

When tools that are already running can use a new model:

| Tool | When | What to do |
|---|---|---|
| `pi` | right away | open `/model` |
| `dsh web` | right away | open the model picker on the page you have open |
| `claude` / `codex` | after a restart | pick the model in the panel or `Ctrl+B m`, then press `Enter` in the confirmation to restart and continue the conversation |

Typing `/model <id>` inside `claude` also works at once, but Claude Code saves that name in `~/.claude/settings.json`, which affects it outside lolipoper too.

## What it changes, and what it does not

- It does **not** touch `~/.claude`, `~/.codex`, `~/.pi`, `~/.dsh`, or your usual herdr config and sessions.
- herdr runs as its own session (`lolipoper`) with its own config file, and keeps that session and its state in `~/.config/lolipoper/`, not in `~/.config/herdr/`.
- Inside herdr, a single unified right-side panel (`lolipoper`) shows the active API key status, searchable model list, and a compact quick guide, and stays present in every tab and workspace. Choosing a model applies it to all harnesses (`claude` / `codex` / `pi` / `dsh`) strictly inside lolipoper and offers to safely restart and resume any running `claude` / `codex` / `pi`.
  - When the gateway serves a model through more than one provider, the provider rows under it let you pin one (Enter on the model row leaves the choice to the gateway, as before). The panel also shows which provider each model runs on.
  - `Ctrl+B ?`: open the lolipoper guide & pane recovery hub (`i` restore panel, `n` new shell, `m` models, `o` console, `q` quit)
  - `Ctrl+B m`: open the model selector popup anywhere
  - `r` (in the panel or the model selector): get the latest models and status from the gateway ([details](#refresh-models-without-restarting--終了せずに最新にする))
  - `Ctrl+B i`: toggle or restore the right-side `lolipoper` panel (restores a shell pane if the panel is alone)
  - `Ctrl+B q`: quit lolipoper completely with confirmation (stops the background herdr server)
  - `Ctrl+B d`: detach and keep running in the background (reattach with `lolipoper`, or stop with `lolipoper stop`)
  - `Ctrl+B H`: show all built-in herdr keybindings
- By default, herdr starts in your home directory (`~`). Pass `--cwd <path>` (e.g. `lolipoper --cwd .`) to start in a specific directory instead.
- Press `o` from the launcher, right-side panel, or `Ctrl+B ?` guide to open the gateway console in your browser (opens your organization page if a management token is set, otherwise the top page; prints the URL if a browser cannot be opened).
- Optional management token (`t` in the launcher): completely optional — every existing feature works without it. Adding one enables today/this-month cost summaries (org & project level), blocked-key & next-reset warnings, and direct API key issuance with `n`. Press `a` to paste an existing key. Because management tokens have full owner permissions, a short expiry (e.g. 30 days) is recommended. lolipoper only reads status/activity and issues/confirms new API keys (no delete/revoke/mutation operations), stores the token in the same Keychain / `0600` backend, and never exposes it to herdr panels or CLI shims (panels read non-secret cached summaries only).
- Processes running as your OS user can access unlocked credentials. Leave the management token unset when running agents in untrusted repositories.
- API keys (and the optional management token) are stored in the macOS Keychain, or in `~/.config/lolipoper/keys/` (mode 0600, directory mode 0700) on Linux.
- The key is read only when `claude` / `codex` / `pi` / `dsh` starts and is never exported to your pane shell. Note that Claude Code receives `ANTHROPIC_AUTH_TOKEN` and dsh receives `LOLIPOP_API_KEY` as a process environment variable (Claude Code due to the gateway's single-auth-header constraint, dsh because it only reads keys from the environment) and may pass it to child processes they spawn, and any process running as your user can run `lolipoper token` over a pipe; set a spending limit and expiry on keys used with untrusted repositories.
- No telemetry.
- Claude Code's output limit (`CLAUDE_CODE_MAX_OUTPUT_TOKENS`) and pi's and dsh's model `maxTokens` are set to 8192 tokens. The gateway reserves the cost of the output limit from your balance before each request, so large defaults can fail with `402 Insufficient balance` on a small balance. If you set `CLAUDE_CODE_MAX_OUTPUT_TOKENS` yourself, lolipoper keeps your value.
  Claude Code の出力上限 (`CLAUDE_CODE_MAX_OUTPUT_TOKENS`) と pi・dsh の `maxTokens` を 8192 トークンにします。ゲートウェイはリクエストの前に出力上限ぶんの料金を残高から見積もるため、既定の大きな上限だと残高が少ないときに 402 になります。`CLAUDE_CODE_MAX_OUTPUT_TOKENS` を自分で設定していれば、その値を使います。

See [docs/design.md](docs/design.md) for details.

## License

MIT
