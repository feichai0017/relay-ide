> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Relay

Relay is a personal fork of [Zed](https://github.com/zed-industries/zed) for working with multiple coding agents in one editor. Version 0.8 adds time, token and cost tracking to Task Planner and Task & Merge Center. Choose which agents can work on a plan, set a shared budget and inspect usage for each assignment.

## 本地使用

1. 在 macOS 上，从本仓库运行 `./script/bundle-relay-dev` 构建后，双击 `target/debug/Relay Dev.app` 即可启动。如果已将应用复制到个人的「应用程序」目录，就可以在任何项目目录运行 `"$HOME/Applications/Relay Dev.app/Contents/MacOS/cli" .` 打开当前项目。首次构建所需的工具见下方说明。
2. 打开一个本地 Git 仓库的根目录，选择 **View → Agent Workbench**。点 **Add repository** 可多选其他仓库的根目录。每个目录会作为独立项目留在当前窗口。遇到受限模式时，请先打开对应项目检查信任设置。
3. 第一次使用时，点对应 Agent 的下载图标，在 ACP Registry 安装适配器。Claude Code 在注册表里叫 **Claude Agent**。回到工作台，在目标仓库的 **New worktree** 行点 `+ Codex`、`+ Claude Code` 或 `+ Antigravity`，按提示登录后发送消息。要直接编辑当前目录，可以使用 **View → Agent Hub** 里的加号。
4. 在工作台点 **Inbox** 查看所有项目的待处理请求，点击请求进入原会话核对和审批。在会话行点 **Diff**，可将多个仓库的审阅标签并排保留在当前编辑区。**Session** 查看累计改动，**Turn 1**、**Turn 2** 分别查看每轮改动。**Git diff** 查看对应项目尚未提交的修改。
5. 会话空闲后，可用 **Restore file** 恢复有完整前后快照的已有文件。如果整组改动都能安全恢复，可以点 **Restore turn** 或 **Restore session**。确认后改动会在编辑器中打开，可用撤销键回退，保存行为遵循当前自动保存设置。

新 Worktree 从当前提交以 detached HEAD 创建。原目录里未提交的修改不会复制过去。要保留成果，可在新目录运行 `git switch -c 分支名` 后提交。Worktree 共享 Git 历史和分支引用，Agent 的文件访问范围仍取决于各自的权限。关闭审阅标签不会合并或删除 Worktree。

直接写入的快照只保留在本次加载的会话中。历史会话能展示哪些改动取决于适配器重新提供的记录。仅通过终端写入且没有上报的修改请在 Git 面板检查。只有补丁、缺少原文或新增的文件只提供预览。跨仓库恢复会打开来源项目。文件有后续变化或未保存编辑时，Relay 会停止恢复。

### V0.8 从一句需求开始

1. 打开 **View → Task Planner**，或从 **Agent Workbench** 点 **Task Planner**。如果已经有计划，点 **New plan**。在 **Requirement** 输入需求，例如「给服务端添加 CSV 导出接口，客户端接入并补上空结果测试」。
2. 默认选中当前符合条件的仓库。跨仓库时，先用工作台添加项目，再点选参与的仓库。第一项是主仓库 **Primary**。在 **Allowed agents** 只保留当前可用的服务，**Plan with** 选择规划者。需要限制用量时先打开 **Budget & rates**，再点 **Generate plan**。
3. 规划 Agent 会收到需求、所选仓库名、分支名及各仓库可用的 Agent 名称。Relay 为它在主仓库创建独立的 Worktree，并要求只读查看和返回计划。实际权限由适配器控制。需要登录或回复时可点 **Open planner chat** 或对应状态，处理后回到原来的规划标签页。
4. 查看每项任务的目标仓库、分支、分工与前置任务。要修改需求并重新规划，点 **Change requirement**。在 **Execution** 选择执行方式。使用自动化时，先核对每个仓库的测试命令。点 **Start plan** 后，按提示确认授权，Relay 会保存任务并分派当前能开始的工作。规划和执行都会调用所选服务，可能产生费用。
5. 进度页分别显示完成的分工和已合并的任务。点 Agent 状态进入会话，点 **Open task** 查看冲突路径、测试输出和合并结果。独立仓库可以并行，同仓库的并行分工使用各自的 Worktree，一起测试和合并。同一仓库的不同任务按顺序合并，所有前置任务都合并后，下游才会自动启动。
6. 重启后重新打开任一参与任务的仓库，在 **Task Planner** 选择历史计划。缺少项目时点 **Open repository**，再点 **Resume plan** 继续。已完成的分工会跳过，之前失败或停止的分工需要手动 **Retry**。继续前请检查外部操作，合并前重新审阅并测试。

初始计划最多 12 项任务、24 份分工。循环依赖、未知的仓库或 Agent、额外的命令字段和格式错误都会阻止分派。可修改需求或更换规划 Agent 再试。每个执行 Agent 收到本任务的标题、自己的分工和前置合并信息。规划结果可能引用原需求中的内容，分派前请确认可以共享。已启动计划的原始需求和步骤随任务保存在本机，未启动的草稿不会跨重启保留。请勿填写密钥。

### 查看用量与设置预算

在 **Task Planner** 或 **Task & Merge Center** 新建任务时，打开 **Budget & rates**。可同时填写 Token 上限、美元上限和累计 Agent 秒数，留空表示该项不限。例如只填 `Agent seconds = 600`，两个并行会话各运行 5 分钟就达到预算。登录和审批等待时间也计入会话时长。独立任务使用自己的预算，计划内各仓库共享累计用量。

计划页按 Agent 汇总。点 **Open task** 可逐次查看规划、重新规划、执行、重试和失败诊断。规划用量只计入第一项任务一次。**Elapsed** 是从依赖满足后开始准备工作区到最近一次进度更新的实际经过时间，包含暂停、测试和审阅。**Agent time** 累计各会话的运行时间。已派发任务的记录会保存在本机，重启后继续累计。普通聊天和在其他程序中运行的会话不受任务预算控制。

| 显示 | 含义 |
| --- | --- |
| `tokens` | 优先使用 ACP 上报的会话累计量，否则累加逐次模型调用。适配器未上报的内部调用无法统计。 |
| `in context` | 当前上下文占用，仅供参考，不参与计费估算。 |
| `USD` 等币种 | 服务商回传的会话费用，按币种分别显示。 |
| `≈ USD … est.` | 有 Token 但没有费用时，使用你给该 Agent 填写的每百万 Token 综合美元单价估算。缓存、不同模型、订阅和折扣可能导致账单不同。 |
| `—` 或 `partial` | 缺少全部或部分上报数据，实际费用请查服务商账单。 |

达到任意上限时，Relay 会请求取消正在运行的任务会话，暂停自动执行并拦截后续派发。若一个已结束的会话缺少所限的 Token 或美元数据，Relay 也会暂停。审批等待中、并行请求和延迟上报都可能造成超额。需要严格控制支出时请同时使用服务商的限额。

规划后可以修改预算再启动。运行中被暂停时，进入 **Open task → Adjust budget**，检查新限制后点 **Apply budget and continue**。新限制只改当前任务，仍按整个计划的消耗判断。排队中的工作可能立即启动。已停止的分工需要手动 **Retry**，自动测试和合并需要重新授权。

### 选择自动化程度

| Execution | 分工完成后 | 合并 |
| --- | --- | --- |
| **Manual**（默认） | 手动检查冲突、运行测试 | 逐项确认 |
| **Test & repair** | 自动检查冲突、测试、诊断和修复 | 逐项确认 |
| **Test, repair & merge** | 同上 | 测试通过且目标干净时自动在本地合并，继续下游任务 |

如果希望只在需要判断时介入，选择 **Test, repair & merge**。Relay 依据仓库根目录已提交的 Cargo、Go、Python、CMake 项目文件建议命令。请按实际项目修改，例如 `cargo test --locked -p api && python3 -m pytest`。测试会在临时副本里以你的本机权限运行 Agent 改过的代码。只授权可信项目，确认测试命令覆盖必要检查。合并跳过提交钩子，Relay 不会自动推送。

- **调整分工**。前置任务合并后，下游任务的首位 Agent 会根据当前代码、前置提交、修复次数和跨仓库文件变更统计，决定保留分工、修改尚未执行的指令或暂停。目标、依赖关系、参与者、分支和测试命令保持不变。
- **修复失败**。测试失败时，首位 Agent 会在包含全部分工的独立 Worktree 检查失败现场，选择本任务的一名 Agent 修复。Relay 重新检查并运行原命令。进度页会列出修复原因和新增分工。每项任务最多追加两次修复，单次自动测试限时 30 分钟。修复后仍失败且代码没有变化、工作目录被改动、环境异常或次数耗尽时，打开任务查看 **Output**。
- **接手处理**。遇到审批、登录或提问，点 Agent 状态或 **Inbox**。冲突会阻止相关任务及其下游合并。处理后可在 **Open task** 中重新授权自动化或手动检查。**Stop automation** 停止该任务的自动化。多项任务启用自动化时可点 **Stop all automation**。已经分派的 Agent 和已经开始的合并会继续执行。
- **授权范围**。分工指令、前置任务的文件名和改动行数、经过截短和过滤的失败日志可能发给参与的 Agent。过滤无法保证去除所有敏感信息。诊断、重排和修复会新建会话，可能产生费用。任务记录保留指令、变更原因和测试命令。自动化授权只在本次运行有效，重启后需要在恢复的任务中重新授权。

### 手动分工与合并

1. 使用 Git 2.38 或更新版本，打开受信任的本地仓库根目录，切到已有提交的目标分支。选择 **View → Task & Merge Center**，或在 **Agent Workbench** 的仓库下点 **New task**。每个任务对应一个仓库、一个目标分支和分派时的提交。
2. 在 **Shared goal** 填写共同目标，例如「支持批量导入」。分别让 Codex 写解析器、Claude Code 接入 API、Antigravity 补边界测试。不参加的 Agent 留空。点 **Dispatch assignments**，每个参与者会在独立的 Worktree 收到共同目标和自己的分工。点状态查看会话或审批，点 **Diff** 审阅单个 Agent 的改动。
3. 等所有会话空闲、文件保存后，点 **Check conflicts**。**Combined diff** 展示各 Worktree 相对于起点的合并结果，包括已提交的修改、已保存的修改和 Git 未忽略的新文件。出现冲突时，在 **Output** 查看路径，回到对应 Worktree 修改或让 Agent 处理，再重新检查。预览超过 8 MiB 时请拆分任务或移除生成文件。
4. 先审阅合并结果，再填写测试命令，例如 `cargo test --locked && python3 -m pytest`，点 **Run tests**。测试在合并结果的临时副本中运行，使用当前用户的本机权限。只运行可信代码，先确认依赖可用。测试失败、改写受跟踪文件或切换提交时无法合并。改动代码后要重新检查和测试，改动命令后要重新测试。
5. 确认目标目录干净，点 **Merge…** 核对分支和提交。确认后 Relay 会把结果合为一个本地提交，保留各 Worktree，不自动推送。此操作使用 `git commit-tree` 和快进合并，跳过常规提交钩子。项目要求的检查请包含在测试命令中。

### V0.5 依赖、重试和恢复

- **串联多个仓库**。先在 **Agent Workbench** 添加服务端和客户端仓库。分派服务端任务后，在客户端点 **New task**，在 **Start after merge** 选中服务端任务，点 **Queue task**。可同时选择多个未合并的前置任务。等待时可点 **Pause queue** 暂停。
- **自动放行**。所有前置任务经测试并确认合并后，下游才会创建 Worktree 并分派。相同仓库的后续任务会跟进同一分支的前置提交。不同仓库各自保留测试、审批和合并步骤。下游 Agent 会收到选中任务的标题、仓库名、分支和提交号，请先检查这些信息是否适合共享。
- **失败重试**。分派前选择 **Automatic retries per agent**，默认关闭，可选 1 次或 2 次。Agent 报错后分别等待 2 秒、4 秒再试。每次重试在原 Worktree 新建会话，可能产生额外费用。审批、登录和等待回复需要你处理。取消、拒绝或用完次数后，若要继续，请先核对原因，再点 **Retry**。此设置只控制 Agent 会话报错后的重试。测试失败后的修复由 **Execution** 控制。
- **重启续做**。重新打开原仓库，从 **Agent Workbench** 选择任务，点 **Resume task**。Relay 重新检查分支、提交、Worktree 和信任状态，已记录完成的分工不会重新发送。中断的分工会使用原目录中的现有改动继续，必要时新建会话。请先检查可能仍在外部运行的操作。逐个恢复要继续的任务，重新审阅和测试后再合并。

从 V0.5 起，分派或排队时开始保存任务。任务 JSON 位于 Relay 数据目录的 `relay-tasks` 子目录，包含目标、分工、路径、会话标识、依赖、尝试次数和测试命令。请勿在输入框中填写密钥。删除或移动工作目录会影响恢复。尚未分派的草稿和 V0.4 的内存任务无法跨重启恢复。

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

## Use Task Planner

Choose **View → Task Planner** or run **agent: open task planner**. Enter a requirement. The current eligible project is selected by default. Use Agent Workbench to add more trusted repositories, then select the ones to include in your plan. The first selection is the primary repository.

Under **Allowed agents**, enable only providers that are ready to work. Choose a planner under **Plan with** and select **Generate plan**. Relay sends the requirement, selected repository names, branches and allowed agent names to that agent. It asks the planner to inspect a separate checkout of the primary repository read-only. The adapter controls actual permissions. Planning and execution may incur provider charges. Review requests in the planner conversation and return to the original planner tab.

Review the proposed assignments, branches and dependencies. **Change requirement** lets you revise the request and regenerate. Initial plans can contain up to 12 tasks and 24 assignments. Invalid replies, cycles, unavailable providers, unknown repositories and unexpected fields block dispatch. Each worker receives its task title, its own instructions and merged prerequisite references. Check what each provider will receive before you select **Start plan**.

Tasks in separate repositories can run in parallel. Assignments in one task use separate worktrees and merge together. Relay orders tasks on the same target so each starts from the previous merge. The dashboard tracks completed assignments separately from merged tasks. Select an agent status for its conversation or **Open task** for review, tests and local merge confirmation. Dependent tasks start only after all their prerequisites merge.

After restart, reopen a participating repository, select the saved plan, use **Open repository** for any missing projects and select **Resume plan**. Completed assignments are skipped. Stopped and failed assignments still need **Retry**. Started plans store the original requirement and steps in local task records. Keep secrets out of these fields. Draft plans do not survive a restart.

### Track usage and set budgets

Open **Budget & rates** before generating a plan or dispatching a standalone task. Each positive limit applies to the whole plan across repositories or to the standalone task. Blank limits are unlimited. **Agent seconds** adds parallel sessions, including connection and approval waits. **Elapsed** measures time from task release to its last update, including pauses and tests.

The dashboard groups usage by provider. **Open task** shows each attempt and planning or diagnosis session. The first task carries the plan's initial planning usage. ACP session totals take precedence over per-call token counts. Context occupancy is shown separately. A dash means unavailable, and **partial** means some sessions lack data. Only activity reported to Relay is visible. New unrelated chats and external terminals are outside the budget.

Reported costs stay in their original currencies. If an agent reports tokens without cost, an optional blended USD rate per million tokens gives an estimate marked **est.** The USD limit counts reported USD plus estimates. Missing required data after a session ends pauses automation. Use a time budget for providers without reliable usage reports.

At a limit Relay requests cancellation and blocks further dispatch. Concurrent requests and late reports can exceed the limit. Use provider controls for billing restrictions. **Open task → Adjust budget** changes that task's limits against the combined plan total. Applying a change can start pending work. Retry stopped assignments and authorize automation again when ready.

### Choose how the plan runs

**Manual** is the default. Choose **Test & repair** to check conflicts, run tests and repair failures automatically while confirming each local merge. Choose **Test, repair & merge** to also merge each tested result into its clean local target and release dependent tasks. Relay skips commit hooks and never pushes these commits.

Review the command for every repository before starting. Relay suggests commands from committed Cargo, Go, Python and CMake project files at the root. Include any required checks. Tests run on agent-written code in a temporary checkout with your local permissions. Only approve trusted projects and commands. Each automatic test run has a 30-minute limit.

After prerequisites merge, the first agent assigned to a dependent task reviews the current checkout and upstream results. It may keep or revise the pending assignments or request review. The goal, team, dependency graph, repositories, branches and commands stay fixed. For a test failure, the first agent inspects the failing combined snapshot and selects a team member to repair it in a fresh worktree. Relay rechecks the result and reruns the approved command. Each task can add up to two repairs. A repeated failing tree, stale inputs, a conflict or an exhausted repair budget stops automation for that task.

Select an agent status or **Inbox** for approvals, login or questions. **Open task** shows the test output and combined changes. After resolving a conflict you can approve automation again from the task. **Stop automation** applies to one task. **Stop all automation** appears when several tasks are automated. Assigned workers and merges already in progress continue.

The task's first agent may receive its team's instructions, upstream file names and change counts across repositories, and a filtered excerpt of failing output. Filtering may miss secrets. Additional sessions can incur charges. Task records retain the revised instructions, reasons and test commands. Automation approval expires on restart. Resume a task and approve its command again to re-enable automation.

## Use Task & Merge Center

Open a trusted local Git root on a branch with an initial commit. Use Git 2.38 or newer. Choose **View → Task & Merge Center**, run **agent: open task center**, or click **New task** on a repository in Agent Workbench. Each task targets one branch at its current commit.

1. Enter a **Shared goal** and fill in one assignment per participating agent. Leave unused agents blank. **Dispatch assignments** sends the goal and each agent's own instructions to a fresh conversation in a separate worktree. Click a status to reply or handle approvals. Use **Diff** for an individual review.
2. Save all edits and wait for the agents to finish. **Check conflicts** combines committed changes and saved work, including new files Git does not ignore, without staging anything in the agents' indexes. Resolve conflicts listed in **Output** in the relevant worktrees and check again. Split changes if the combined diff exceeds 8 MiB.
3. Review **Combined diff** before using **Run tests**. The command runs in a temporary checkout of the combined result with your local user permissions. Only run trusted code. A failed command or a change to tracked files or HEAD in that checkout blocks the merge. Check and test again after changes to agent files. Editing the command invalidates the test result.
4. With a clean target checkout, select **Merge…** and confirm the branch and commit. Relay rechecks the target and agent snapshots, creates one local commit with `git commit-tree` and fast-forwards the target branch. Include any required commit hook checks in the test command. Relay keeps the worktrees and does not push.

### Link and resume tasks

Use **New task** in any open repository and select one or more unfinished tasks under **Start after merge**. **Queue task** waits for all selected merges. You can pause the queue while it waits. The downstream agents receive each selected task's title, repository name, branch and commit ID. Tasks on the same branch follow their prerequisites' commits. Each repository keeps its own review, tests and merge confirmation.

Choose **Automatic retries per agent** before dispatch. The default is off. One or two retries start new sessions in the same worktree after two and four seconds. Agent usage may incur charges. Login, approvals and questions still require input. This setting controls session failures. The execution mode controls repairs after test failures.

After a restart, reopen the original project and select its task in **Agent Workbench**. Click **Resume task** to restart a queue or reopen its worktrees. Relay skips completed assignments and continues interrupted ones from saved files, starting a new conversation if needed. Inspect failed or stopped assignments before selecting **Retry**. Verify any external side effects before resuming. Review and test again before merging.

Dispatched and queued tasks are saved locally as JSON under `relay-tasks` in Relay's data directory. Records include instructions, paths, session IDs, dependencies, attempt counts and the test command. Keep secrets out of these fields. Drafts and pre-0.5 tasks have no saved record.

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

Run `cargo test --locked -p agent_ui -p agent_servers -p acp_thread --lib -- agent_plan task_plan agent_task task_store task_merge task_usage agent_workbench agent_hub session_diff token_usage metered_tokens relay_usage` for focused tests. These use simulated ACP agents and temporary Git repositories and need no provider credentials.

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
