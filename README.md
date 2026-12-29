> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Relay

Relay is a personal fork of [Zed](https://github.com/zed-industries/zed) for working with multiple coding agents in one editor. Version 0.2 adds **Session Diff** to **Agent Hub**.

## 本地使用

1. 在 macOS 上，从本仓库运行 `./script/bundle-relay-dev` 构建后，双击 `target/debug/Relay Dev.app` 即可启动。如果已将应用复制到个人的「应用程序」目录，就可以在任何项目目录运行 `"$HOME/Applications/Relay Dev.app/Contents/MacOS/cli" .` 打开当前项目。首次构建所需的工具见下方说明。
2. 打开项目文件夹，选择 **View → Agent Hub**。第一次使用时，点击对应 Agent 的下载图标，在 ACP Registry 安装适配器。回到面板，点击 `+` 新建会话并按提示登录。Claude Code 在注册表里的名称是 **Claude Agent**。
3. 发出第一条消息后，可以切到另一个 Agent 继续工作。点击 **Inbox** 处理审批或回复问题。每条消息只发给当前会话。
4. 在会话行点 **Diff**。**Session** 查看累计改动，**Turn 1**、**Turn 2** 分别查看每次发消息后的改动。选中文件可查看增删行。点击 **Refresh** 可以在运行中重新读取记录。
5. 会话空闲后，可用 **Restore file** 恢复有完整前后快照的已有文件。如果整组改动都能安全恢复，可以点 **Restore turn** 或 **Restore session**。确认后改动会在编辑器中打开，可用撤销键回退，保存行为遵循当前自动保存设置。

直接写入的快照只保留在本次加载的会话中。历史会话能展示哪些改动取决于适配器重新提供的记录。仅通过终端写入且没有上报的修改请在 Git 面板检查。只有补丁、缺少原文或新增的文件只提供预览。文件有后续变化或未保存编辑时，Relay 会停止恢复。

## Run Relay

Follow the upstream build prerequisites for [macOS](./docs/src/development/macos.md), [Linux](./docs/src/development/linux.md) or [Windows](./docs/src/development/windows.md). From the repository root, run

```sh
cargo run --locked -p zed --bin relay
```

On macOS, you can compile Metal shaders at runtime with `cargo run --locked -p zed --bin relay --features gpui_platform/runtime_shaders`. For a local development app with an embedded CLI and assets, run `./script/bundle-relay-dev` and open `target/debug/Relay Dev.app`.

Relay has its own user settings and data directories. On macOS they are `~/.config/relay` and `~/Library/Application Support/Relay`. The project-level `.zed` configuration, Rust package name `zed` and upstream compatibility version are preserved. Relay does not poll for Zed updates.

## Use Agent Hub

1. Open a project folder and choose **View → Agent Hub** or run **agent: open agent hub** from the command palette.
2. Select a provider. A download icon opens its entry in the [ACP Registry](https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json). Review the adapter before installing it, then click the plus button and follow the provider’s sign-in instructions. Each service uses its own account, permissions and billing.
3. Send a message, then start a second thread while the first runs. Each row shows the provider, thread title, current state and latest text or pending request. Select a row to read its transcript and reply. Messages go only to the selected conversation. The stop button cancels only that thread.
4. Click **Inbox** to filter for conversations waiting for approval, an answer or sign-in. Select a row to inspect the full request and choose from the actions offered by that agent. The counter counts conversations. If another request remains, the conversation stays in the inbox.

| Agent Hub | Registry entry | ID |
| --- | --- | --- |
| Codex | Codex | `codex-acp` |
| Claude Code | Claude Agent | `claude-acp` |
| Antigravity | Google Antigravity | `antigravity-acp` |

The hub lists live and recently retained conversations for the current project. Older saved sessions remain in the editor’s thread history when supported by the adapter. It does not attach to sessions running in separate apps or terminals. Only requests the adapter exposes over ACP can appear in the inbox. Agents working in the same checkout can edit the same files. Use separate worktrees for independent changes.

## Review a session

Open **Diff** on any connected conversation, or run **agent: open session diff** on the current one. Choose **Session** for cumulative changes or a numbered turn to review one prompt. Select a file to inspect the read-only unified diff. The view refreshes when the agent stops. Use **Refresh** during a run.

Relay groups completed tool diffs and direct ACP file writes by user message. It combines successive edits only when their contents match at the boundary. Direct writes are held in memory for the loaded session. Reopened sessions rely on the adapter’s transcript. Shell commands and other changes the adapter never reports may only appear in Git.

**Restore file** requires an existing local project file with complete before and after text. A selection with multiple distinct restorable files also offers **Restore turn** or **Restore session**. Relay asks for confirmation and checks every file against its recorded result before editing any buffer. New files, patch-only reports and incomplete snapshots are preview-only. Unsaved edits, conflicts and changed files block restore. Restores are undoable in each editor and follow your autosave settings. The conversation history stays intact.

Run `cargo test --locked -p agent_ui agent_hub` and `cargo test --locked -p agent_ui session_diff` for the focused tests. These use simulated ACP agents and need no provider credentials.

### Upstream

Relay is maintained independently of Zed Industries. See [Zed](https://zed.dev) and its [contribution guide](./CONTRIBUTING.md) for the original project.

### Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).

## Upstream sponsorship

Zed is developed by **Zed Industries, Inc.**, a for-profit company.

If you’d like to financially support the project, you can do so via GitHub Sponsors.
Sponsorships go directly to Zed Industries and are used as general company revenue.
There are no perks or entitlements associated with sponsorship.
