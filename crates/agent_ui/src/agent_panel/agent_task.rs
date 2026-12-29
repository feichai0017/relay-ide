use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, ensure};
use editor::Editor;
use gpui::{
    AppContext as _, AsyncWindowContext, Entity, EventEmitter, FocusHandle, Focusable, PromptLevel,
    Subscription, Task, WeakEntity,
};
use project::AgentId;
use ui::{Tooltip, prelude::*};
use util::{ResultExt as _, truncate_and_trailoff};
use workspace::{
    PathList, Workspace,
    item::{Item, ItemEvent},
    notifications::NotifyResultExt as _,
};

use super::{
    AgentPanel, CreateThreadOptions,
    agent_hub::{PROVIDERS, installed_provider},
    agent_workbench::{
        AgentWorkbench, create_isolated_workspace, owner_in_window, review, source_repository,
        visit_conversation,
    },
    session_diff::preview_editor,
    task_merge::{Preview, Target, TestReport, Worker},
};
use crate::{
    AgentInitialContent, AgentThreadSource, ConversationView, conversation_view::ConversationStatus,
};

struct Brief {
    provider: &'static str,
    name: &'static str,
    agent: AgentId,
    instructions: String,
}

impl Brief {
    fn options(&self, goal: &str, path: &Path) -> CreateThreadOptions {
        let prompt = format!(
            "{} · {goal}\n\nYour assignment\n{}\n\nWork only on this assignment in your current worktree. Other agents are working separately. Save your changes here for review. Do not merge, push, change branches or modify other worktrees. Report changes and any tests you ran.",
            self.name, self.instructions
        );
        CreateThreadOptions {
            agent: Some(self.agent.clone().into()),
            title: Some(
                format!(
                    "{} · {}",
                    self.name,
                    truncate_and_trailoff(&self.instructions, 60)
                )
                .into(),
            ),
            initial_content: Some(AgentInitialContent::ContentBlock {
                blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(prompt))],
                auto_submit: true,
            }),
            work_dirs: Some(PathList::new(&[path.to_owned()])),
            ..Default::default()
        }
    }
}

struct Assignment {
    worker: Worker,
    instructions: String,
    workspace: WeakEntity<Workspace>,
    conversation: WeakEntity<ConversationView>,
}

struct Plan {
    owner: WeakEntity<Workspace>,
    git: Task<Option<PathBuf>>,
    root: PathBuf,
    goal: String,
    briefs: Vec<Brief>,
}

struct Team {
    target: Target,
    goal: String,
    assignments: Vec<Assignment>,
}

fn checked_root(owner: &WeakEntity<Workspace>, window: &Window, cx: &App) -> Result<PathBuf> {
    let (_, workspace) = owner_in_window(owner, window, cx)?;
    let project = workspace.read(cx).project().read(cx);
    let repository = source_repository(project, cx)?;
    ensure!(
        project.dirty_buffers(cx).next().is_none(),
        "Save the open files in {} first",
        repository.read(cx).work_directory_abs_path.display()
    );
    Ok(repository.read(cx).work_directory_abs_path.to_path_buf())
}

impl Plan {
    async fn dispatch(self, cx: &mut AsyncWindowContext) -> Result<Team> {
        let git = self.git.await.unwrap_or_else(|| "git".into());
        let root = self.root;
        let target = cx
            .background_spawn(async move { Target::capture(git, root) })
            .await?;
        let mut prepared = Vec::new();
        for brief in self.briefs {
            let workspace = create_isolated_workspace(self.owner.clone(), brief.provider, cx)
                .await
                .with_context(|| format!("Preparing {}", brief.name))?;
            let owner = workspace.downgrade();
            let root = cx.update(|window, cx| checked_root(&owner, window, cx))??;
            let worker = Worker {
                name: brief.name.into(),
                root,
            };
            prepared.push((brief, worker, owner));
        }
        let (target, prepared) = cx
            .background_spawn(async move {
                target.verify()?;
                for (_, worker, _) in &prepared {
                    ensure!(
                        target.verify_worker(worker)? == target.base,
                        "{} started on a different commit",
                        worker.name
                    );
                }
                anyhow::Ok((target, prepared))
            })
            .await?;
        cx.update(|window, cx| {
            ensure!(
                checked_root(&self.owner, window, cx)? == target.root,
                "The target changed while preparing worktrees"
            );
            // Validate every adapter before sending the first message, so a setup failure
            // doesn't leave half a team working on an abandoned task.
            let mut ready = Vec::new();
            for (brief, worker, owner) in prepared {
                ensure!(
                    checked_root(&owner, window, cx)? == worker.root,
                    "The agent worktree changed"
                );
                let (_, workspace) = owner_in_window(&owner, window, cx)?;
                let workspace = workspace.read(cx);
                let panel = workspace
                    .panel::<AgentPanel>(cx)
                    .context("Agent panel unavailable")?;
                ensure!(
                    workspace
                        .project()
                        .read(cx)
                        .agent_server_store()
                        .read(cx)
                        .external_agents()
                        .any(|id| id == &brief.agent),
                    "{} is unavailable in the new worktree",
                    brief.name
                );
                ready.push((brief, worker, owner, panel));
            }
            let mut assignments = Vec::new();
            for (brief, worker, workspace, panel) in ready {
                let conversation = panel
                    .update(cx, |panel, cx| {
                        let id = panel.create_thread_with_options(
                            brief.options(&self.goal, &worker.root),
                            AgentThreadSource::AgentPanel,
                            window,
                            cx,
                        );
                        cx.notify();
                        panel.retained_threads().get(&id).map(Entity::downgrade)
                    })
                    .context("Could not retain the assigned conversation")?;
                assignments.push(Assignment {
                    worker,
                    instructions: brief.instructions,
                    workspace,
                    conversation,
                });
            }
            Ok(Team {
                target,
                goal: self.goal,
                assignments,
            })
        })?
    }
}

impl Team {
    fn check_idle(&self, source: &WeakEntity<Workspace>, window: &Window, cx: &App) -> Result<()> {
        for assignment in &self.assignments {
            let worker = &assignment.worker;
            let conversation = assignment
                .conversation
                .upgrade()
                .with_context(|| format!("{} session closed", worker.name))?;
            let view = conversation.read(cx);
            let (_, owner) = owner_in_window(&assignment.workspace, window, cx)?;
            ensure!(
                view.root_thread(cx)
                    .is_some_and(|thread| thread.read(cx).project() == owner.read(cx).project())
                    && view.status(cx) == ConversationStatus::Idle,
                "Wait for {} to finish and resolve any requests in Inbox",
                worker.name
            );
        }
        ensure!(
            checked_root(source, window, cx)? == self.target.root,
            "The target repository changed"
        );
        for assignment in &self.assignments {
            ensure!(
                checked_root(&assignment.workspace, window, cx)? == assignment.worker.root,
                "{} moved to a different worktree",
                assignment.worker.name
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Dispatch,
    Check,
    Test,
    Merge,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::Dispatch => "Preparing worktrees…",
            Self::Check => "Checking for conflicts…",
            Self::Test => "Testing the combined changes…",
            Self::Merge => "Confirming merge…",
        }
    }
}

enum Outcome {
    Assigned(Team),
    Checked(Preview),
    Tested(TestReport),
    Merged(String),
    Cancelled,
}

pub(super) struct AgentTask {
    source: WeakEntity<Workspace>,
    focus: FocusHandle,
    goal: Entity<Editor>,
    roles: [Entity<Editor>; 3],
    command: Entity<Editor>,
    team: Option<Team>,
    preview: Option<Arc<Preview>>,
    report: Option<Arc<TestReport>>,
    merged: Option<String>,
    diff: Option<Entity<Editor>>,
    output: Option<Entity<Editor>>,
    show_output: bool,
    error: Option<String>,
    busy: Option<Operation>,
    job: Option<Task<()>>,
    subscriptions: Vec<Subscription>,
}

fn input(placeholder: &str, lines: usize, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = if lines == 1 {
            Editor::single_line(window, cx)
        } else {
            Editor::auto_height(1, lines, window, cx)
        };
        editor.set_placeholder_text(placeholder, window, cx);
        editor
    })
}

impl AgentTask {
    pub(super) fn open(
        workspace: &mut Workspace,
        new: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing = workspace
            .items_of_type::<Self>(cx)
            .find(|task| task.read(cx).team.is_none());
        let previous = workspace
            .panel::<AgentPanel>(cx)
            .and_then(|panel| panel.read(cx).relay_tasks.last().cloned());
        if let Some(task) = existing.or_else(|| if new { None } else { previous }) {
            Self::show(workspace, task, window, cx);
            return;
        }
        let source = workspace.weak_handle();
        let task = cx.new(|cx| Self::new(source, window, cx));
        Self::show(workspace, task, window, cx);
    }

    pub(super) fn show(
        workspace: &mut Workspace,
        task: Entity<Self>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if !workspace.activate_item(&task, true, true, window, cx) {
            workspace.add_item_to_center(Box::new(task), window, cx);
        }
    }

    fn new(source: WeakEntity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let command = input("e.g. cargo test --locked && go test ./...", 1, window, cx);
        let subscription = cx.subscribe(&command, |this: &mut Self, _, event, cx| {
            if matches!(event, editor::EditorEvent::Edited { .. }) {
                if this.report.take().is_some() {
                    this.output = None;
                    this.show_output = false;
                    this.error = None;
                }
                cx.notify();
            }
        });
        Self {
            source,
            focus: cx.focus_handle(),
            goal: input("What should the agents accomplish together?", 5, window, cx),
            roles: [
                input("e.g. Implement the parser", 4, window, cx),
                input("e.g. Add API integration", 4, window, cx),
                input("e.g. Cover edge cases with tests", 4, window, cx),
            ],
            command,
            team: None,
            preview: None,
            report: None,
            merged: None,
            diff: None,
            output: None,
            show_output: false,
            error: None,
            busy: None,
            job: None,
            subscriptions: vec![subscription],
        }
    }

    fn plan(&self, window: &Window, cx: &App) -> Result<Plan> {
        let root = checked_root(&self.source, window, cx)?;
        let (_, workspace) = owner_in_window(&self.source, window, cx)?;
        let workspace = workspace.read(cx);
        workspace
            .panel::<AgentPanel>(cx)
            .context("Enable the Agent Panel first")?;
        let project = workspace.project().read(cx);
        let repository = source_repository(project, cx)?;
        let servers = project.agent_server_store().read(cx);
        let goal = self.goal.read(cx).text(cx).trim().to_owned();
        ensure!(!goal.is_empty(), "Enter a shared goal");
        let mut briefs = Vec::new();
        for ((provider, name), field) in PROVIDERS.into_iter().zip(&self.roles) {
            let instructions = field.read(cx).text(cx).trim().to_owned();
            if instructions.is_empty() {
                continue;
            }
            let agent = installed_provider(servers.external_agents(), provider, name)
                .with_context(|| {
                    format!("Install {name} via Agent Workbench or leave its assignment blank")
                })?;
            briefs.push(Brief {
                provider,
                name,
                agent,
                instructions,
            });
        }
        ensure!(!briefs.is_empty(), "Fill in at least one assignment");
        Ok(Plan {
            owner: self.source.clone(),
            git: repository.read(cx).git_binary_path(cx),
            root,
            goal,
            briefs,
        })
    }

    fn ready(&self, window: &Window, cx: &App) -> Result<&Team> {
        let team = self.team.as_ref().context("Dispatch this task first")?;
        team.check_idle(&self.source, window, cx)?;
        Ok(team)
    }

    fn execute(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.merged.is_some() {
            return;
        }
        self.error = None;
        self.busy = Some(operation);
        if operation == Operation::Check {
            self.preview = None;
            self.diff = None;
        }
        if matches!(operation, Operation::Check | Operation::Test) {
            self.report = None;
            self.output = None;
            self.show_output = false;
        }
        self.lock_fields(true, cx);
        self.job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = Self::perform(&this, operation, cx).await;
            this.update_in(cx, |this, window, cx| {
                this.finish(result, window, cx);
            })
            .log_err();
        }));
        cx.notify();
    }

    async fn perform(
        this: &WeakEntity<Self>,
        operation: Operation,
        cx: &mut AsyncWindowContext,
    ) -> Result<Outcome> {
        match operation {
            Operation::Dispatch => {
                let plan = this.update_in(cx, |this, window, cx| this.plan(window, cx))??;
                Ok(Outcome::Assigned(plan.dispatch(cx).await?))
            }
            Operation::Check => {
                let (target, workers) = this.update_in(cx, |this, window, cx| {
                    let team = this.ready(window, cx)?;
                    let workers = team
                        .assignments
                        .iter()
                        .map(|assignment| assignment.worker.clone())
                        .collect::<Vec<_>>();
                    anyhow::Ok((team.target.clone(), workers))
                })??;
                let preview = cx
                    .background_spawn(async move { target.preview(&workers) })
                    .await?;
                Ok(Outcome::Checked(preview))
            }
            Operation::Test => {
                let (preview, script) = this.update_in(cx, |this, window, cx| {
                    this.ready(window, cx)?;
                    let preview = this.preview.clone().context("Check conflicts first")?;
                    let script = this.command.read(cx).text(cx);
                    ensure!(!script.trim().is_empty(), "Enter a test command");
                    anyhow::Ok((preview, script))
                })??;
                let report = cx
                    .background_spawn(async move { preview.test(script).await })
                    .await?;
                Ok(Outcome::Tested(report))
            }
            Operation::Merge => {
                let answer = this.update_in(cx, |this, window, cx| {
                    let team = this.ready(window, cx)?;
                    let message = format!(
                        "Create one local commit on {} at {:.10} in {}?\n\n{}\n\nTested with {}\n\n\
                         This keeps the agent worktrees and skips commit hooks. Nothing will be pushed.",
                        team.target.branch,
                        team.target.base,
                        team.target.root.display(),
                        team.goal,
                        this.command.read(cx).text(cx)
                    );
                    anyhow::Ok(window.prompt(
                        PromptLevel::Warning,
                        "Merge the tested changes?",
                        Some(&message),
                        &["Merge", "Cancel"],
                        cx,
                    ))
                })??;
                if answer.await? != 0 {
                    return Ok(Outcome::Cancelled);
                }
                let (preview, goal, report, script) =
                    this.update_in(cx, |this, window, cx| {
                        let team = this.ready(window, cx)?;
                        anyhow::Ok((
                            this.preview.clone().context("Check conflicts first")?,
                            team.goal.clone(),
                            this.report.clone().context("Run tests first")?,
                            this.command.read(cx).text(cx),
                        ))
                    })??;
                let commit = cx
                    .background_spawn(async move { preview.merge(&goal, &report, &script) })
                    .await?;
                Ok(Outcome::Merged(commit))
            }
        }
    }

    fn lock_fields(&self, locked: bool, cx: &mut Context<Self>) {
        for field in self.roles.iter().chain([&self.goal]) {
            field.update(cx, |editor, _| {
                editor.set_read_only(locked || self.team.is_some())
            });
        }
        self.command.update(cx, |editor, _| {
            editor.set_read_only(locked || self.merged.is_some())
        });
    }

    fn finish(&mut self, result: Result<Outcome>, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = None;
        match result {
            Ok(Outcome::Assigned(team)) => {
                for assignment in &team.assignments {
                    if let Some(view) = assignment.conversation.upgrade() {
                        self.subscriptions
                            .push(cx.observe(&view, |_, _, cx| cx.notify()));
                    }
                }
                self.team = Some(team);
                if let Some(panel) = self
                    .source
                    .upgrade()
                    .and_then(|source| source.read(cx).panel::<AgentPanel>(cx))
                {
                    let task = cx.entity();
                    panel.update(cx, |panel, cx| {
                        panel.relay_tasks.push(task);
                        cx.emit(super::AgentPanelEvent::EntryChanged);
                        cx.notify();
                    });
                }
                cx.emit(ItemEvent::UpdateTab);
            }
            Ok(Outcome::Checked(preview)) => {
                self.diff = Some(cx.new(|cx| preview_editor(preview.patch.clone(), window, cx)));
                self.preview = Some(Arc::new(preview));
            }
            Ok(Outcome::Tested(report)) => {
                self.output = Some(cx.new(|cx| preview_editor(report.log.clone(), window, cx)));
                self.report = Some(Arc::new(report));
                self.show_output = true;
            }
            Ok(Outcome::Merged(commit)) => {
                self.merged = Some(commit);
                self.show_output = false;
                cx.emit(ItemEvent::UpdateTab);
            }
            Ok(Outcome::Cancelled) => {}
            Err(error) => {
                let message = format!("{error:#}");
                self.error = message.lines().next().map(str::to_owned);
                self.output = Some(cx.new(|cx| preview_editor(message, window, cx)));
                self.show_output = true;
            }
        }
        self.lock_fields(false, cx);
        cx.notify();
    }

    fn status(&self, cx: &App) -> (String, Color) {
        if let Some(operation) = self.busy {
            return (operation.label().into(), Color::Accent);
        }
        if let Some(commit) = &self.merged {
            return (format!("Merged · {commit:.10}"), Color::Success);
        }
        if let Some(error) = &self.error {
            return (error.clone(), Color::Error);
        }
        let Some(team) = &self.team else {
            return ("New task".into(), Color::Muted);
        };
        let mut idle = 0;
        for assignment in &team.assignments {
            let Some(view) = assignment.conversation.upgrade() else {
                return ("Session closed".into(), Color::Error);
            };
            let status = view.read(cx).status(cx);
            if status.needs_input() || status == ConversationStatus::Error {
                let (label, color) = status.label();
                return (format!("{} · {label}", assignment.worker.name), color);
            }
            if status == ConversationStatus::Idle {
                idle += 1;
            }
        }
        if idle != team.assignments.len() {
            return (
                format!("{idle} of {} finished", team.assignments.len()),
                Color::Accent,
            );
        }
        if let Some(report) = &self.report {
            if report.passed {
                return ("Tests passed".into(), Color::Success);
            }
            return ("Tests failed".into(), Color::Error);
        }
        if self.preview.is_some() {
            return ("No conflicts · review changes".into(), Color::Success);
        }
        ("Ready to check".into(), Color::Accent)
    }

    pub(super) fn summary(&self, cx: &App) -> SharedString {
        let goal = self
            .team
            .as_ref()
            .map(|team| team.goal.as_str())
            .unwrap_or_default();
        format!(
            "Task · {} · {}",
            truncate_and_trailoff(goal.lines().next().unwrap_or_default(), 50),
            truncate_and_trailoff(&self.status(cx).0, 38)
        )
        .into()
    }

    fn field(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
        div()
            .w_full()
            .min_w_0()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().editor_background)
            .child(editor.clone())
    }

    fn render_draft(&self, cx: &Context<Self>) -> impl IntoElement {
        let agents = self
            .source
            .upgrade()
            .map(|workspace| {
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .agent_server_store()
                    .read(cx)
                    .external_agents()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let assignments =
            PROVIDERS
                .into_iter()
                .zip(&self.roles)
                .map(|((provider, name), editor)| {
                    let available = installed_provider(agents.iter(), provider, name).is_some();
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Label::new(name))
                                .when(!available, |row| {
                                    row.child(
                                        Label::new("Install in Workbench")
                                            .size(LabelSize::Small)
                                            .color(Color::Warning),
                                    )
                                }),
                        )
                        .child(Self::field(editor, cx))
                });
        let dispatch = Button::new("dispatch-task", "Dispatch assignments")
            .style(ButtonStyle::Filled)
            .color(Color::Accent)
            .disabled(self.busy.is_some())
            .on_click(
                cx.listener(|this, _, window, cx| this.execute(Operation::Dispatch, window, cx)),
            );
        let hint = "Each agent gets the shared goal and its own assignment in a separate worktree. Leave unused agents blank.";
        let notice = "Run manually after reviewing the combined diff. Tests run locally with your permissions.";
        v_flex()
            .gap_2()
            .child(Label::new("Shared goal"))
            .child(Self::field(&self.goal, cx))
            .child(Label::new("Assignments").color(Color::Accent))
            .child(Label::new(hint).size(LabelSize::Small).color(Color::Muted))
            .children(assignments)
            .child(Label::new("Test command").color(Color::Accent))
            .child(Self::field(&self.command, cx))
            .child(
                Label::new(notice)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                h_flex().justify_end().child(
                    div()
                        .debug_selector(|| "task-dispatch".into())
                        .child(dispatch),
                ),
            )
    }

    fn render_assignment(&self, assignment: &Assignment, cx: &App) -> impl IntoElement {
        let name = &assignment.worker.name;
        let owner = assignment.workspace.clone();
        let conversation = assignment.conversation.clone();
        let view = conversation.upgrade();
        let (label, color) = view
            .as_ref()
            .map(|view| view.read(cx).status(cx).label())
            .unwrap_or(("Closed", Color::Error));
        let title = format!("{} · {}", assignment.worker.root.display(), name);
        let path = assignment.worker.root.display().to_string();
        h_flex()
            .gap_2()
            .min_w_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .py_1()
            .child(Label::new(name.clone()).color(Color::Accent))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .id(format!("assignment-{name}"))
                    .tooltip(Tooltip::text(path))
                    .child(Label::new(assignment.instructions.clone()).truncate()),
            )
            .child(
                Button::new(format!("message-{name}"), label)
                    .color(color)
                    .disabled(view.is_none())
                    .tooltip(Tooltip::text(
                        "Open the conversation and review pending requests",
                    ))
                    .on_click({
                        let owner = owner.clone();
                        let conversation = conversation.clone();
                        move |_, window, cx| {
                            visit_conversation(&owner, &conversation, false, window, cx)
                                .notify_app_err(cx);
                        }
                    }),
            )
            .child(
                Button::new(format!("diff-{name}"), "Diff")
                    .disabled(view.is_none())
                    .on_click(move |_, window, cx| {
                        review(&owner, &conversation, title.clone().into(), window, cx)
                            .notify_app_err(cx);
                    }),
            )
    }

    fn render_team(&self, team: &Team, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let unavailable = if self.merged.is_none() {
            team.check_idle(&self.source, window, cx).err()
        } else {
            None
        };
        let disabled = self.busy.is_some() || self.merged.is_some() || unavailable.is_some();
        let passed = self.report.as_ref().is_some_and(|report| {
            report.passed && report.command == self.command.read(cx).text(cx)
        });
        let target = format!(
            "Target  {} · {:.10} · {}",
            team.target.branch,
            team.target.base,
            team.target.root.display()
        );
        let check = Button::new("check-task", "Check conflicts")
            .disabled(disabled)
            .tooltip(Tooltip::text(
                "Combine saved changes from all assignments, including new files not ignored by Git",
            ))
            .on_click(cx.listener(|this, _, window, cx| {
                this.execute(Operation::Check, window, cx)
            }));
        let test = if self.busy == Some(Operation::Test) {
            Button::new("cancel-tests", "Cancel tests")
                .color(Color::Warning)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.job.take();
                    this.finish(Ok(Outcome::Cancelled), window, cx);
                }))
        } else {
            Button::new("test-task", "Run tests")
                .disabled(disabled || self.preview.is_none())
                .on_click(
                    cx.listener(|this, _, window, cx| this.execute(Operation::Test, window, cx)),
                )
        };
        let merge = Button::new("merge-task", "Merge…")
            .style(ButtonStyle::Filled)
            .color(Color::Accent)
            .disabled(disabled || !passed)
            .on_click(
                cx.listener(|this, _, window, cx| this.execute(Operation::Merge, window, cx)),
            );
        v_flex()
            .gap_2()
            .child(Label::new(team.goal.clone()))
            .child(
                Label::new(target)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .children(
                team.assignments
                    .iter()
                    .map(|assignment| self.render_assignment(assignment, cx)),
            )
            .child(
                Label::new("Test command · local shell in a temporary checkout")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(Self::field(&self.command, cx))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(div().debug_selector(|| "task-check".into()).child(check))
                    .child(div().debug_selector(|| "task-test".into()).child(test))
                    .child(div().debug_selector(|| "task-merge".into()).child(merge)),
            )
            .when_some(unavailable, |body, error| {
                body.child(
                    Label::new(error.to_string())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
    }
}

impl EventEmitter<ItemEvent> for AgentTask {}

impl Focusable for AgentTask {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Item for AgentTask {
    type Event = ItemEvent;
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let Some(team) = &self.team else {
            return "Task & Merge Center".into();
        };
        let prefix = if self.merged.is_some() {
            "Merged"
        } else {
            "Task"
        };
        format!(
            "{prefix} · {}",
            truncate_and_trailoff(team.goal.lines().next().unwrap_or_default(), 32)
        )
        .into()
    }
    fn show_toolbar(&self) -> bool {
        false
    }
    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        emit(*event);
    }
}

impl Render for AgentTask {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (status, color) = self.status(cx);
        let source = self.source.clone();
        let root = source
            .upgrade()
            .and_then(|workspace| workspace.read(cx).root_paths(cx).first().cloned());
        let toolbar = h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .flex_wrap()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Label::new("Task & Merge Center").color(Color::Accent))
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(
                        root.as_deref()
                            .and_then(Path::file_name)
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    )
                    .truncate(),
                ),
            )
            .when(self.team.is_some(), |bar| {
                bar.child(
                    Button::new("task-new", "New task")
                        .label_size(LabelSize::Small)
                        .on_click({
                            let source = source.clone();
                            move |_, window, cx| {
                                source
                                    .update(cx, |workspace, cx| {
                                        Self::open(workspace, true, window, cx)
                                    })
                                    .notify_app_err(cx);
                            }
                        }),
                )
            })
            .child(
                Button::new("task-workbench", "Workbench")
                    .label_size(LabelSize::Small)
                    .on_click(move |_, window, cx| {
                        source
                            .update(cx, |workspace, cx| {
                                AgentWorkbench::open(workspace, Some(false), window, cx)
                            })
                            .notify_app_err(cx);
                    }),
            );
        let details = v_flex()
            .id("task-scroll")
            .min_h_0()
            .overflow_y_scroll()
            .gap_2()
            .p_3()
            .child(Label::new(status).color(color).truncate())
            .when_some(self.team.as_ref(), |body, team| {
                body.child(self.render_team(team, window, cx))
            })
            .when(self.team.is_none(), |body| {
                body.child(self.render_draft(cx))
            });
        let viewer = if self.show_output {
            &self.output
        } else {
            &self.diff
        };
        v_flex()
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(toolbar)
            .child(details)
            .when_some(viewer.as_ref(), |body, editor| {
                body.child(
                    h_flex()
                        .px_2()
                        .gap_2()
                        .border_t_1()
                        .border_color(cx.theme().colors().border)
                        .when(self.diff.is_some(), |bar| {
                            bar.child(
                                Button::new("combined-diff", "Combined diff")
                                    .toggle_state(!self.show_output)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_output = false;
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(self.output.is_some(), |bar| {
                            bar.child(
                                Button::new("task-output", "Output")
                                    .toggle_state(self.show_output)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_output = true;
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .child(div().flex_1().min_h(px(140.)).child(editor.clone()))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent_panel::tests::setup_workspaces, test_support::set_stub_agent_connection};
    use acp_thread::{AgentThreadEntry, StubAgentConnection};
    use gpui::{Modifiers, TestAppContext, size};

    #[gpui::test]
    async fn dispatch_options_send_each_agent_its_own_assignment(cx: &mut TestAppContext) {
        let (first, second, mut cx) = setup_workspaces(cx).await;
        for (workspace, path, role, other) in [
            (
                &first,
                "/project_a",
                "Implement the parser",
                "Write fixtures",
            ),
            (
                &second,
                "/project_b",
                "Write fixtures",
                "Implement the parser",
            ),
        ] {
            let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
                let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
                workspace.add_panel(panel.clone(), window, cx);
                panel
            });
            let _connection = set_stub_agent_connection(StubAgentConnection::new());
            let brief = Brief {
                provider: "stub",
                name: "Stub",
                agent: "stub".into(),
                instructions: role.into(),
            };
            let options = brief.options("Ship the importer", Path::new(path));
            assert_eq!(
                options.work_dirs.as_ref().expect("worktree").paths(),
                &[PathBuf::from(path)]
            );
            let id = panel.update_in(&mut cx, |panel, window, cx| {
                panel.create_thread_with_options(options, AgentThreadSource::AgentPanel, window, cx)
            });
            cx.run_until_parked();
            panel.read_with(&cx, |panel, cx| {
                let view = panel
                    .retained_threads()
                    .get(&id)
                    .expect("dispatched conversation");
                let thread = view.read(cx).root_thread(cx).expect("connected");
                let text = thread
                    .read(cx)
                    .entries()
                    .iter()
                    .find_map(|entry| {
                        let AgentThreadEntry::UserMessage(message) = entry else {
                            return None;
                        };
                        message.content.source_blocks().iter().find_map(|block| {
                            if let acp::ContentBlock::Text(text) = block {
                                Some(text.text.to_string())
                            } else {
                                None
                            }
                        })
                    })
                    .expect("initial message was submitted");
                assert!(text.starts_with("Stub · Ship the importer") && text.contains(role));
                assert!(!text.contains(other));
            });
        }
    }

    #[gpui::test]
    async fn task_center_keeps_the_draft_and_rejects_non_git_targets(cx: &mut TestAppContext) {
        let (_, workspace, mut cx) = setup_workspaces(cx).await;
        cx.simulate_resize(size(px(1300.), px(900.)));
        for _ in 0..2 {
            workspace.update_in(&mut cx, |workspace, window, cx| {
                AgentTask::open(workspace, false, window, cx)
            });
            cx.run_until_parked();
        }
        let task = workspace.read_with(&cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<AgentTask>(cx).count(), 1);
            workspace.item_of_type::<AgentTask>(cx).expect("task")
        });
        let bounds = cx.debug_bounds("task-dispatch").expect("dispatch");
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
        task.read_with(&cx, |task, cx| {
            assert!(
                task.error
                    .as_ref()
                    .is_some_and(|error| error.contains("Git repository")),
                "{:?}",
                task.error
            );
            assert!(task.busy.is_none() && task.team.is_none());
            assert!(!task.goal.read(cx).read_only(cx));
        });
    }
}
