> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Relay

Relay is a personal fork of [Zed](https://github.com/zed-industries/zed) for working with multiple coding agents in one editor. Version 0.4 adds **Task & Merge Center**. Give agents separate parts of one task, review their combined changes, test them together and merge them into a local branch.

## 本地使用

1. 在 macOS 上，从本仓库运行 `./script/bundle-relay-dev` 构建后，双击 `target/debug/Relay Dev.app` 即可启动。如果已将应用复制到个人的「应用程序」目录，就可以在任何项目目录运行 `"$HOME/Applications/Relay Dev.app/Contents/MacOS/cli" .` 打开当前项目。首次构建所需的工具见下方说明。
2. 打开一个本地 Git 仓库的根目录，选择 **View → Agent Workbench**。点 **Add repository** 可多选其他仓库的根目录。每个目录会作为独立项目留在当前窗口。遇到受限模式时，请先打开对应项目检查信任设置。
3. 第一次使用时，点对应 Agent 的下载图标，在 ACP Registry 安装适配器。Claude Code 在注册表里叫 **Claude Agent**。回到工作台，在目标仓库的 **New worktree** 行点 `+ Codex`、`+ Claude Code` 或 `+ Antigravity`，按提示登录后发送消息。要直接编辑当前目录，可以使用 **View → Agent Hub** 里的加号。
4. 在工作台点 **Inbox** 查看所有项目的待处理请求，点击请求进入原会话核对和审批。在会话行点 **Diff**，可将多个仓库的审阅标签并排保留在当前编辑区。**Session** 查看累计改动，**Turn 1**、**Turn 2** 分别查看每轮改动。**Git diff** 查看对应项目尚未提交的修改。
5. 会话空闲后，可用 **Restore file** 恢复有完整前后快照的已有文件。如果整组改动都能安全恢复，可以点 **Restore turn** 或 **Restore session**。确认后改动会在编辑器中打开，可用撤销键回退，保存行为遵循当前自动保存设置。

新 Worktree 从当前提交以 detached HEAD 创建。原目录里未提交的修改不会复制过去。要保留成果，可在新目录运行 `git switch -c 分支名` 后提交。Worktree 共享 Git 历史和分支引用，Agent 的文件访问范围仍取决于各自的权限。关闭审阅标签不会合并或删除 Worktree。

直接写入的快照只保留在本次加载的会话中。历史会话能展示哪些改动取决于适配器重新提供的记录。仅通过终端写入且没有上报的修改请在 Git 面板检查。只有补丁、缺少原文或新增的文件只提供预览。跨仓库恢复会打开来源项目。文件有后续变化或未保存编辑时，Relay 会停止恢复。

### V0.4 任务编排与合并

1. 使用 Git 2.38 或更新版本，打开受信任的本地仓库根目录，切到已有提交的目标分支。选择 **View → Task & Merge Center**，或在 **Agent Workbench** 的仓库下点 **New task**。每个任务对应一个仓库、一个目标分支和分派时的提交。
2. 在 **Shared goal** 填写共同目标，例如「支持批量导入」。分别让 Codex 写解析器、Claude Code 接入 API、Antigravity 补边界测试。不参加的 Agent 留空。点 **Dispatch assignments**，每个参与者会在独立的 Worktree 收到共同目标和自己的分工。点状态查看会话或审批，点 **Diff** 审阅单个 Agent 的改动。
3. 等所有会话空闲、文件保存后，点 **Check conflicts**。**Combined diff** 展示各 Worktree 相对于起点的合并结果，包括已提交的修改、已保存的修改和 Git 未忽略的新文件。出现冲突时，在 **Output** 查看路径，回到对应 Worktree 修改或让 Agent 处理，再重新检查。预览超过 8 MiB 时请拆分任务或移除生成文件。
4. 先审阅合并结果，再填写测试命令，例如 `cargo test --locked && python3 -m pytest`，点 **Run tests**。测试在合并结果的临时副本中运行，使用当前用户的本机权限。只运行可信代码，先确认依赖可用。测试失败、改写受跟踪文件或切换提交时无法合并。改动代码后要重新检查和测试，改动命令后要重新测试。
5. 确认目标目录干净，点 **Merge…** 核对分支和提交。确认后 Relay 会把结果合为一个本地提交，保留各 Worktree，不自动推送。此操作使用 `git commit-tree` 和快进合并，跳过常规提交钩子。项目要求的检查请包含在测试命令中。

在当前窗口的 **Agent Workbench** 中点原仓库下的任务即可重新打开。执行期间请保留来源项目、各 Worktree 和会话。任务记录只在本次窗口会话中可用，重启后 Worktree 文件仍在磁盘上。

## Run Relay

Follow the upstream build prerequisites for [macOS](./docs/src/development/macos.md), [Linux](./docs/src/development/linux.md) or [Windows](./docs/src/development/windows.md). From the repository root, run

```sh
cargo run --locked -p zed --bin relay
```

On macOS, you can compile Metal shaders at runtime with `cargo run --locked -p zed --bin relay --features gpui_platform/runtime_shaders`. For a local development app with an embedded CLI and assets, run `./script/bundle-relay-dev` and open `target/debug/Relay Dev.app`.

Relay has its own user settings and data directories. On macOS they are `~/.config/relay` and `~/Library/Application Support/Relay`. The project-level `.zed` configuration, Rust package name `zed` and upstream compatibility version are preserved. Relay does not poll for Zed updates.

## Use Agent Workbench

Choose **View → Agent Workbench**, click **Workbench** in Agent Hub, or run **agent: open agent workbench**. Use **Add repository** to select one or more local Git roots. Each opens as a separate project in this window. The workbench lists projects and linked worktrees held by the window. It shows their paths, branches, change counts and live conversations. Use **Open** to switch projects.

The provider buttons under **New worktree** use the editor’s Git worktree service. Each launch creates a fresh detached checkout of the selected repository’s HEAD in the configured `git.worktree_directory`. It leaves uncommitted work in place. Open a single trusted local repository root per project to enable this action. The normal create-worktree setup hooks apply. Worktrees share Git metadata and provider permissions still govern access outside the working directory. Create a branch in the new checkout before committing work you want to keep.

**Inbox** filters to conversations awaiting approval, a reply or sign-in. Select a request to review the original agent’s full prompt and options. **Diff** keeps session reviews from multiple projects in the same editor. Restoring a change opens the original project after validation. **Git diff** switches to the selected project’s uncommitted changes, including changes made outside ACP.

## Use Task & Merge Center

Open a trusted local Git root on a branch with an initial commit. Use Git 2.38 or newer. Choose **View → Task & Merge Center**, run **agent: open task center**, or click **New task** on a repository in Agent Workbench. Each task targets one branch at its current commit.

1. Enter a **Shared goal** and fill in one assignment per participating agent. Leave unused agents blank. **Dispatch assignments** sends the goal and each agent's own instructions to a fresh conversation in a separate worktree. Click a status to reply or handle approvals. Use **Diff** for an individual review.
2. Save all edits and wait for the agents to finish. **Check conflicts** combines committed changes and saved work, including new files Git does not ignore, without staging anything in the agents' indexes. Resolve conflicts listed in **Output** in the relevant worktrees and check again. Split changes if the combined diff exceeds 8 MiB.
3. Review **Combined diff** before using **Run tests**. The command runs in a temporary checkout of the combined result with your local user permissions. Only run trusted code. A failed command or a change to tracked files or HEAD in that checkout blocks the merge. Check and test again after changes to agent files. Editing the command invalidates the test result.
4. With a clean target checkout, select **Merge…** and confirm the branch and commit. Relay rechecks the target and agent snapshots, creates one local commit with `git commit-tree` and fast-forwards the target branch. Include any required commit hook checks in the test command. Relay keeps the worktrees and does not push.

Keep the projects and conversations open. Reopen a dispatched task from its source repository in Agent Workbench. Task records live in the current window session. Worktree files remain on disk after a restart.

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

Run `cargo test --locked -p agent_ui --lib -- agent_task task_merge agent_workbench agent_hub session_diff` for focused tests. These use simulated ACP agents and temporary Git repositories and need no provider credentials.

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
