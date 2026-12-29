mod automation;

use automation::Automation;
pub(super) use automation::Mode;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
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
    agent_plan::{AgentPlan, conversation_button, planning_turn},
    agent_workbench::{
        AgentWorkbench, add_repository, create_isolated_workspace, owner_in_window, review,
        source_repository, visit_conversation,
    },
    session_diff::preview_editor,
    task_merge::{Preview, Target, TestReport, Worker},
    task_plan,
    task_store::{Dependency, Lease, MAX_REPAIRS, Progress, Record, Role, TaskStore},
    task_usage::{BudgetFields, Ledger, Run, Stage, Totals},
};
use crate::{
    AgentInitialContent, AgentThreadSource, ConversationView, conversation_view::ConversationStatus,
};

struct Brief {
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
    conversation: Option<WeakEntity<ConversationView>>,
    retry_at: Option<Instant>,
    retry_requested: bool,
}

struct Team {
    target: Target,
    goal: String,
    assignments: Vec<Assignment>,
}

pub(super) fn checked_root(
    owner: &WeakEntity<Workspace>,
    window: &Window,
    cx: &App,
) -> Result<PathBuf> {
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

pub(super) fn adapter(
    owner: &WeakEntity<Workspace>,
    (provider, name): (&str, &str),
    window: &Window,
    cx: &App,
) -> Result<AgentId> {
    let (_, workspace) = owner_in_window(owner, window, cx)?;
    let project = workspace.read(cx).project().read(cx);
    let servers = project.agent_server_store().read(cx);
    installed_provider(servers.external_agents(), provider, name)
        .with_context(|| format!("Install {name} in Agent Workbench first"))
}

pub(super) fn progress(view: &ConversationView, cx: &App) -> Progress {
    let status = view.status(cx);
    let thread = view.root_thread(cx);
    let thread = thread.as_ref().map(|thread| thread.read(cx));
    let reason = thread.and_then(|thread| match thread.foreground_state()? {
        acp::StateUpdate::Idle(idle) => idle.stop_reason.as_ref(),
        _ => None,
    });
    let submitted = status == ConversationStatus::Idle
        && thread.is_some_and(|thread| {
            thread
                .entries()
                .iter()
                .any(|entry| matches!(entry, acp_thread::AgentThreadEntry::UserMessage(_)))
        });
    session_progress(
        status,
        reason,
        submitted,
        thread.is_some_and(|thread| thread.uses_reported_activity()),
    )
}

fn session_progress(
    status: ConversationStatus,
    reason: Option<&acp::StopReason>,
    submitted: bool,
    reported: bool,
) -> Progress {
    match status {
        ConversationStatus::Idle | ConversationStatus::Error
            if matches!(
                reason,
                Some(
                    acp::StopReason::Refusal
                        | acp::StopReason::Cancelled
                        | acp::StopReason::MaxTokens
                        | acp::StopReason::MaxTurnRequests
                )
            ) =>
        {
            Progress::Stopped
        }
        ConversationStatus::RegionBlocked => Progress::Stopped,
        ConversationStatus::Error => Progress::Failed,
        // Cancelling a legacy ACP turn locally produces Idle with no stop reason.
        ConversationStatus::Idle if submitted && !reported && reason.is_none() => Progress::Stopped,
        ConversationStatus::Idle if submitted => Progress::Done,
        _ => Progress::Running,
    }
}

impl Assignment {
    fn view(&self) -> Option<Entity<ConversationView>> {
        self.conversation.as_ref()?.upgrade()
    }

    fn launch(
        &mut self,
        role: &Role,
        goal: &str,
        handoff: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<ConversationView>> {
        let (_, workspace) = owner_in_window(&self.workspace, window, cx)?;
        let panel = workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .context("Agent panel unavailable")?;
        ensure!(
            checked_root(&self.workspace, window, cx)? == self.worker.root,
            "Agent worktree changed"
        );
        if let Some(view) = self.view() {
            ensure!(
                matches!(
                    progress(view.read(cx), cx),
                    Progress::Failed | Progress::Stopped
                ),
                "Agent resumed before retry. Inspect the original conversation."
            );
        }
        let (provider, name) = role.provider()?;
        let mut instructions = if let Some(repair) = &self.worker.repair {
            format!(
                "Repair the combined changes. {}\nDiagnosis: {}\nPreserve the other assignments. Do not weaken tests, change test configuration or bypass checks. Relay will rerun the approved tests.",
                role.instructions, repair.reason
            )
        } else {
            role.instructions.clone()
        };
        if !handoff.is_empty() {
            instructions.push_str("\n\nMerged prerequisites (reference only)\n");
            instructions.push_str(handoff);
        }
        if role.attempts > 1 {
            instructions.push_str("\n\nContinue the previous attempt in this same worktree. Inspect existing changes first. Preserve completed work and do not repeat external side effects.");
        }
        let brief = Brief {
            name,
            agent: adapter(&self.workspace, (provider, name), window, cx)?,
            instructions,
        };
        let view = panel
            .update(cx, |panel, cx| {
                let id = panel.create_thread_with_options(
                    brief.options(goal, &self.worker.root),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
                cx.notify();
                panel.retained_threads().get(&id).cloned()
            })
            .context("Could not retain the assigned conversation")?;
        self.conversation = Some(view.downgrade());
        self.retry_at = None;
        self.retry_requested = false;
        Ok(view)
    }
}

async fn save(lease: &Arc<Lease>, record: &Record, cx: &mut AsyncWindowContext) -> Result<()> {
    let lease = lease.clone();
    let record = record.clone();
    cx.background_spawn(async move { lease.save(&record) })
        .await
        .context("Saving task state")
}

impl Team {
    async fn prepare(
        source: &WeakEntity<Workspace>,
        record: &mut Record,
        lease: &Arc<Lease>,
        cx: &mut AsyncWindowContext,
    ) -> Result<Self> {
        let mut assignments = Vec::new();
        let target = record.target.clone();
        let projects = cx.update(|window, cx| {
            ensure!(
                checked_root(source, window, cx)? == target.root,
                "The target changed"
            );
            for role in &record.roles {
                if role.progress != Progress::Done {
                    adapter(source, role.provider()?, window, cx)?;
                }
            }
            anyhow::Ok(owner_in_window(source, window, cx)?.0.downgrade())
        })??;
        for index in 0..record.roles.len() {
            let role = record.roles.get(index).context("Missing role")?;
            let (provider, name) = role.provider()?;
            let (worker, workspace) = if let Some(worker) = role.worker.clone() {
                let verified = worker.clone();
                let target = target.clone();
                cx.background_spawn(async move { target.verify_worker(&verified) })
                    .await?;
                add_repository(&projects, worker.root.clone(), cx).await?;
                let paths = PathList::new(std::slice::from_ref(&worker.root));
                let workspace = projects
                    .read_with(cx, |projects, cx| {
                        projects.workspace_for_paths(&paths, None, cx)
                    })?
                    .context("Could not reopen the saved worktree")?;
                (worker, workspace)
            } else {
                let workspace = create_isolated_workspace(source.clone(), provider, cx)
                    .await
                    .with_context(|| format!("Preparing {name}"))?;
                let root =
                    cx.update(|window, cx| checked_root(&workspace.downgrade(), window, cx))??;
                let worker = Worker {
                    name: name.into(),
                    root,
                    repair: None,
                };
                let verified = worker.clone();
                let target = target.clone();
                cx.background_spawn(async move {
                    ensure!(
                        target.verify_worker(&verified)? == target.base,
                        "{name} started on a different commit"
                    );
                    anyhow::Ok(())
                })
                .await?;
                record.roles.get_mut(index).context("Missing role")?.worker = Some(worker.clone());
                save(lease, record, cx).await?;
                (worker, workspace)
            };
            let role = record.roles.get(index).context("Missing role")?;
            let owner = workspace.downgrade();
            let conversation = cx.update(|window, cx| {
                ensure!(
                    checked_root(&owner, window, cx)? == worker.root,
                    "Worktree changed"
                );
                if role.progress != Progress::Done {
                    adapter(&owner, (provider, name), window, cx)?;
                }
                let panel = workspace
                    .read(cx)
                    .panel::<AgentPanel>(cx)
                    .context("Agent panel unavailable")?;
                let mut existing = None;
                for (view, status) in panel.read(cx).hub_threads(false, cx) {
                    let matching = role.session.as_ref().is_some_and(|session| {
                        view.read(cx).root_thread(cx).is_some_and(|thread| {
                            thread.read(cx).session_id().to_string() == *session
                        })
                    });
                    if matching
                        && (status == ConversationStatus::Running
                            || status.needs_input()
                            || (role.progress == Progress::Done
                                && progress(view.read(cx), cx) == Progress::Done))
                    {
                        existing = Some(view.downgrade());
                    } else {
                        ensure!(
                            !matches!(
                                status,
                                ConversationStatus::Running | ConversationStatus::Unconfirmed
                            ) && !status.needs_input(),
                            "Another session in {name}'s worktree needs attention"
                        );
                    }
                }
                anyhow::Ok(existing)
            })??;
            assignments.push(Assignment {
                worker,
                workspace: owner,
                instructions: role.instructions.clone(),
                conversation,
                retry_at: None,
                retry_requested: false,
            });
        }
        Ok(Self {
            target,
            goal: record.goal.clone(),
            assignments,
        })
    }
    fn check_idle(
        &self,
        source: &WeakEntity<Workspace>,
        record: &Record,
        window: &Window,
        cx: &App,
    ) -> Result<()> {
        ensure!(
            self.assignments.len() == record.roles.len(),
            "Missing task assignments"
        );
        for (assignment, role) in self.assignments.iter().zip(&record.roles) {
            let worker = &assignment.worker;
            ensure!(
                role.progress == Progress::Done,
                "Wait for {} to finish and resolve any requests in Inbox",
                worker.name
            );
            let (_, owner) = owner_in_window(&assignment.workspace, window, cx)?;
            if let Some(panel) = owner.read(cx).panel::<AgentPanel>(cx) {
                ensure!(
                    !panel
                        .read(cx)
                        .hub_threads(false, cx)
                        .iter()
                        .any(|(_, status)| {
                            status.needs_input()
                                || matches!(
                                    status,
                                    ConversationStatus::Running | ConversationStatus::Unconfirmed
                                )
                        }),
                    "A session in {}'s worktree is active or needs attention",
                    worker.name
                );
            }
            let Some(conversation) = assignment.view() else {
                continue;
            };
            let view = conversation.read(cx);
            ensure!(
                view.root_thread(cx)
                    .is_some_and(|thread| thread.read(cx).project() == owner.read(cx).project())
                    && progress(view, cx) == Progress::Done,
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
    Adapt,
    Diagnose,
    AutoMerge,
    Authorize(Mode),
    Check,
    Test,
    Merge,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::Dispatch => "Preparing worktrees…",
            Self::Adapt => "Revising assignments after upstream merges…",
            Self::Diagnose => "Diagnosing test failure…",
            Self::AutoMerge => "Merging the tested changes locally…",
            Self::Authorize(_) => "Waiting for automation approval…",
            Self::Check => "Checking for conflicts…",
            Self::Test => "Testing the combined changes…",
            Self::Merge => "Confirming merge…",
        }
    }
}

enum Outcome {
    Registered(Record, Arc<Lease>),
    Checked(Preview),
    Tested(TestReport),
    Repair(Role, Assignment),
    Approved(Automation),
    Merged(String),
    Cancelled,
}

pub(super) struct AgentTask {
    source: WeakEntity<Workspace>,
    focus: FocusHandle,
    goal: Entity<Editor>,
    roles: [Entity<Editor>; 3],
    command: Entity<Editor>,
    dependencies: Vec<Dependency>,
    retry_limit: u8,
    budget: BudgetFields,
    budget_hold: Option<String>,
    automation: Option<Automation>,
    analysis: Option<(WeakEntity<Workspace>, Entity<ConversationView>)>,
    record: Option<Record>,
    lease: Option<Arc<Lease>>,
    scheduler: Option<Task<()>>,
    wake: Option<async_channel::Sender<()>>,
    saving: bool,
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

pub(super) fn input(
    placeholder: &str,
    lines: usize,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Editor> {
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
            .find(|task| task.read(cx).record.is_none());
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
                this.wake();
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
            dependencies: Vec::new(),
            retry_limit: 0,
            budget: BudgetFields::new(window, cx),
            budget_hold: None,
            automation: None,
            analysis: None,
            record: None,
            lease: None,
            scheduler: None,
            wake: None,
            saving: false,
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

    pub(super) fn restore(
        source: WeakEntity<Workspace>,
        record: Record,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut task = Self::new(source, window, cx);
        task.command.update(cx, |field, cx| {
            field.set_text(record.command.clone(), window, cx)
        });
        task.budget.load(&record.usage.budget, window, cx);
        task.merged = record.merged.clone();
        task.record = Some(record);
        task.lock_fields(false, cx);
        task
    }

    fn register(&self, window: &Window, cx: &Context<Self>) -> Result<Task<Result<Outcome>>> {
        let root = checked_root(&self.source, window, cx)?;
        let (_, workspace) = owner_in_window(&self.source, window, cx)?;
        let workspace = workspace.read(cx);
        workspace
            .panel::<AgentPanel>(cx)
            .context("Enable the Agent Panel first")?;
        let repository = source_repository(workspace.project().read(cx), cx)?;
        let binary = repository.read(cx).git_binary_path(cx);
        let saved = self.record.clone();
        let mut roles = Vec::new();
        let goal = self.goal.read(cx).text(cx).trim().to_owned();
        let command = self.command.read(cx).text(cx);
        let dependencies = self.dependencies.clone();
        let retry_limit = self.retry_limit;
        let budget = self.budget.read(cx)?;
        if let Some(record) = &saved {
            ensure!(root == record.target.root, "Reopen the original target");
        } else {
            ensure!(!goal.is_empty(), "Enter a shared goal");
            for ((provider, _), field) in PROVIDERS.into_iter().zip(&self.roles) {
                let instructions = field.read(cx).text(cx).trim().to_owned();
                if instructions.is_empty() {
                    continue;
                }
                let role = Role::new(provider, instructions);
                adapter(&self.source, role.provider()?, window, cx)?;
                roles.push(role);
            }
            ensure!(!roles.is_empty(), "Fill in at least one assignment");
        }
        Ok(cx.background_spawn(async move {
            let binary = binary.await.unwrap_or_else(|| "git".into());
            let resume = saved.is_some();
            let mut record = if let Some(mut record) = saved {
                record.target.git = binary;
                record
            } else {
                Record {
                    command,
                    usage: Ledger {
                        budget,
                        ..Ledger::default()
                    },
                    retry_limit,
                    dependencies,
                    ..Record::new(Target::capture(binary, root)?, goal, roles)
                }
            };
            let lease = TaskStore::local().acquire(&mut record, resume)?;
            Ok(Outcome::Registered(record, Arc::new(lease)))
        }))
    }

    fn wake(&self) {
        if let Some(sender) = &self.wake
            && let Err(async_channel::TrySendError::Closed(())) = sender.try_send(())
        {
            log::warn!("Task scheduler stopped");
        }
    }

    fn observe(&mut self, view: &Entity<ConversationView>, cx: &mut Context<Self>) {
        self.subscriptions.push(cx.observe(view, |this, _, cx| {
            this.wake();
            cx.notify();
        }));
    }

    fn run(
        &mut self,
        record: Record,
        lease: Arc<Lease>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = self.source.clone();
        let (sender, receiver) = async_channel::bounded(1);
        self.budget_hold = None;
        self.lease = Some(lease.clone());
        self.wake = Some(sender);
        self.scheduler = Some(cx.spawn_in(window, async move |this, cx| {
            if let Err(error) = Self::coordinate(&this, source, record, lease, receiver, cx).await {
                this.update_in(cx, |this, window, cx| {
                    if let Some(record) = &mut this.record
                        && record.usage.budget.limited()
                    {
                        record.usage.cancel_active(cx);
                    }
                    this.lease = None;
                    this.wake = None;
                    this.saving = false;
                    this.team = None;
                    this.preview = None;
                    this.report = None;
                    this.subscriptions.truncate(1);
                    this.finish(Err(error), window, cx);
                })
                .log_err();
            }
        }));
    }

    async fn coordinate(
        this: &WeakEntity<Self>,
        source: WeakEntity<Workspace>,
        mut record: Record,
        lease: Arc<Lease>,
        wake: async_channel::Receiver<()>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        loop {
            let store = lease.store.clone();
            let (updated, released) = cx
                .background_spawn(async move {
                    let ready = record.release(&store)?;
                    anyhow::Ok((record, ready))
                })
                .await?;
            record = updated;
            if released {
                break;
            }
            cx.background_executor().timer(Duration::from_secs(2)).await;
        }
        record.usage.mark();
        save(&lease, &record, cx).await?;
        this.update(cx, |this, cx| {
            this.record = Some(record.clone());
            this.saving = true;
            cx.notify();
        })?;
        let mut team = Team::prepare(&source, &mut record, &lease, cx).await?;
        if this.read_with(cx, |this, _| this.automation.is_some())?
            && !record.dependencies.is_empty()
            && record.adjustment.is_none()
            && record.roles.iter().all(|role| role.attempts == 0)
        {
            this.update(cx, |this, cx| {
                this.record = Some(record.clone());
                cx.notify();
            })?;
            let result = Self::adapt(this, &mut record, &mut team, lease.store.clone(), cx).await;
            record.usage = this
                .read_with(cx, |this, _| {
                    this.record.as_ref().map(|record| record.usage.clone())
                })?
                .context("Missing usage")?;
            save(&lease, &record, cx).await?;
            result?;
        }
        this.update(cx, |this, cx| {
            this.busy = None;
            for view in record.usage.runs.iter().filter_map(Run::live_view) {
                this.observe(&view, cx);
            }
            this.analysis = None;
            for (index, (role, assignment)) in
                record.roles.iter().zip(&team.assignments).enumerate()
            {
                if let Some(view) = assignment.view() {
                    record.usage.attach(index, role.attempts, &view);
                    this.observe(&view, cx);
                }
            }
            this.record = Some(record.clone());
            this.team = Some(team);
            this.saving = false;
            this.lock_fields(false, cx);
            cx.notify();
        })?;
        let mut peers = Totals::default();
        let mut refreshed = None;
        loop {
            if record.usage.budget.limited()
                && record.plan.is_some()
                && refreshed.is_none_or(|last: Instant| last.elapsed() >= Duration::from_secs(1))
            {
                let store = lease.store.clone();
                let snapshot = record.clone();
                peers = cx
                    .background_spawn(async move { store.peers(&snapshot) })
                    .await?;
                refreshed = Some(Instant::now());
            }
            let Some((next, launches, delay)) = this.update(cx, |this, cx| {
                if this.busy.is_some() {
                    return Ok(None);
                }
                this.step(&peers, cx).map(Some)
            })??
            else {
                wake.recv().await?;
                continue;
            };
            if next != record || !launches.is_empty() {
                record = next;
                let target = record.target.clone();
                let workers = launches
                    .iter()
                    .filter_map(|index| record.roles.get(*index)?.worker.clone())
                    .collect::<Vec<_>>();
                if !workers.is_empty() {
                    cx.background_spawn(async move {
                        target.verify()?;
                        for worker in workers {
                            target.verify_worker(&worker)?;
                        }
                        anyhow::Ok(())
                    })
                    .await?;
                }
                // Checkpoint the attempt before submitting to ACP. After a crash, only an
                // explicit resume may continue work whose outcome was never acknowledged.
                save(&lease, &record, cx).await?;
                this.update_in(cx, |this, window, cx| {
                    if !launches.is_empty() {
                        ensure!(
                            checked_root(&source, window, cx)? == record.target.root,
                            "The target changed"
                        );
                    }
                    for index in launches {
                        let role = record
                            .roles
                            .get(index)
                            .context("Missing saved assignment")?;
                        let assignment = this
                            .team
                            .as_mut()
                            .and_then(|team| team.assignments.get_mut(index))
                            .context("Missing worktree")?;
                        let view = assignment.launch(
                            role,
                            &record.goal,
                            record.handoff.as_deref().unwrap_or_default(),
                            window,
                            cx,
                        )?;
                        this.usage_mut()?.attach(index, role.attempts, &view);
                        this.observe(&view, cx);
                        this.wake();
                    }
                    this.saving = false;
                    cx.notify();
                    anyhow::Ok(())
                })??;
            }
            this.update_in(cx, |this, window, cx| this.advance(window, cx))?;
            if let Some(delay) = delay {
                let timer = cx.background_executor().timer(delay);
                let event = wake.recv();
                futures::pin_mut!(timer, event);
                if let futures::future::Either::Right((result, _)) =
                    futures::future::select(timer, event).await
                {
                    result?;
                }
            } else {
                wake.recv().await?;
            }
        }
    }

    fn step(
        &mut self,
        peers: &Totals,
        cx: &mut Context<Self>,
    ) -> Result<(Record, Vec<usize>, Option<Duration>)> {
        let record = self.record.as_mut().context("Missing task")?;
        let team = self.team.as_mut().context("Missing assignments")?;
        let mut launches = Vec::new();
        let mut delay: Option<Duration> = None;
        let now = Instant::now();
        let mut changed = record.usage.refresh(cx);
        if record.usage.runs.iter().any(|run| !run.finished) {
            delay = Some(Duration::from_secs(1));
        }
        let hold = record
            .usage
            .check(peers)
            .err()
            .map(|error| error.to_string());
        if hold != self.budget_hold {
            self.budget_hold = hold;
            if self.budget_hold.is_some() {
                self.automation = None;
                for assignment in &mut team.assignments {
                    assignment.retry_at = None;
                    assignment.retry_requested = false;
                }
                self.command
                    .update(cx, |command, _| command.set_read_only(false));
            }
            cx.notify();
        }
        if self.budget_hold.is_some() {
            record.usage.cancel_active(cx);
        }
        let command = self.command.read(cx).text(cx);
        if record.command != command {
            record.command = command;
            changed = true;
        }
        for (index, (role, assignment)) in record
            .roles
            .iter_mut()
            .zip(&mut team.assignments)
            .enumerate()
        {
            let before = role.progress;
            let mut launch = false;
            let mut automatic = false;
            if let Some(view) = assignment.view() {
                let view = view.read(cx);
                role.progress =
                    record
                        .usage
                        .attempt_progress(index, role.attempts, progress(view, cx));
                if let Some(thread) = view.root_thread(cx) {
                    let session = thread.read(cx).session_id().to_string();
                    if role.session.as_ref() != Some(&session) {
                        role.session = Some(session);
                        changed = true;
                    }
                }
                if self.budget_hold.is_some()
                    || !matches!(role.progress, Progress::Failed | Progress::Stopped)
                {
                    assignment.retry_requested = false;
                    assignment.retry_at = None;
                } else if assignment.retry_requested {
                    launch = true;
                } else if let Some(backoff) = role.retry_delay(record.retry_limit) {
                    let at = *assignment.retry_at.get_or_insert(now + backoff);
                    if now >= at {
                        launch = true;
                        automatic = true;
                    } else {
                        let wait = at.duration_since(now);
                        delay = Some(delay.unwrap_or(wait).min(wait));
                    }
                } else {
                    assignment.retry_at = None;
                }
            } else if role.progress != Progress::Done {
                if role.progress == Progress::Running {
                    role.progress =
                        record
                            .usage
                            .attempt_progress(index, role.attempts, Progress::Pending);
                }
                if (assignment.conversation.is_none() && role.progress.resumable())
                    || assignment.retry_requested
                {
                    launch = true;
                } else if assignment.conversation.is_some() {
                    role.progress = Progress::Stopped;
                }
            }
            if self.budget_hold.is_some() {
                launch = false;
                assignment.retry_at = None;
                assignment.retry_requested = false;
            }
            if launch {
                role.start(automatic)?;
                record.usage.runs.push(Run::new(
                    &role.provider,
                    Stage::Work {
                        index,
                        attempt: role.attempts,
                    },
                ));
                launches.push(index);
            }
            changed |= before != role.progress || launch;
            if before == Progress::Done && role.progress != Progress::Done {
                self.preview = None;
                self.diff = None;
                self.report = None;
                self.output = None;
                self.show_output = false;
            }
        }
        if changed {
            record.usage.mark();
            self.saving = true;
            cx.notify();
        }
        Ok((record.clone(), launches, delay))
    }

    fn ready(&self, window: &Window, cx: &App) -> Result<&Team> {
        let team = self.team.as_ref().context("Dispatch this task first")?;
        ensure!(!self.saving, "Wait for Relay to save the task");
        team.check_idle(
            &self.source,
            self.record.as_ref().context("Missing task")?,
            window,
            cx,
        )?;
        Ok(team)
    }

    fn execute(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some()
            || self.merged.is_some()
            || self.saving
            || (self.budget_hold.is_some()
                && matches!(
                    operation,
                    Operation::Authorize(_) | Operation::Diagnose | Operation::AutoMerge
                ))
        {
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
            Operation::Adapt => anyhow::bail!("Replanning runs before dispatch"),
            Operation::Authorize(mode) => Self::authorize(this, mode, cx).await,
            Operation::Diagnose => Self::diagnose(this, cx).await,
            Operation::Dispatch => {
                this.update_in(cx, |this, window, cx| this.register(window, cx))??
                    .await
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
                let automatic = this.read_with(cx, |this, _| this.automation.is_some())?;
                let test = cx.background_spawn(async move { preview.test(script).await });
                let report = if automatic {
                    let timeout = cx.background_executor().timer(Duration::from_secs(1800));
                    futures::pin_mut!(timeout);
                    match futures::future::select(test, timeout).await {
                        futures::future::Either::Left((report, _)) => report?,
                        futures::future::Either::Right(_) => anyhow::bail!(
                            "Automated test exceeded 30 minutes. Inspect the command before continuing."
                        ),
                    }
                } else {
                    test.await?
                };
                Ok(Outcome::Tested(report))
            }
            Operation::Merge | Operation::AutoMerge => {
                if operation == Operation::Merge {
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
                }
                let (preview, mut record, lease, report, script) =
                    this.update_in(cx, |this, window, cx| {
                        this.ready(window, cx)?;
                        if operation == Operation::AutoMerge {
                            ensure!(
                                this.automation
                                    .as_ref()
                                    .is_some_and(|approval| approval.mode == Mode::Merge
                                        && approval.command == this.command.read(cx).text(cx)),
                                "Automatic merge is not approved"
                            );
                        }
                        anyhow::Ok((
                            this.preview.clone().context("Check conflicts first")?,
                            this.record.clone().context("Missing task")?,
                            this.lease.clone().context("Resume this task first")?,
                            this.report.clone().context("Run tests first")?,
                            this.command.read(cx).text(cx),
                        ))
                    })??;
                let commit = cx
                    .background_spawn(async move {
                        record.command = script.clone();
                        record.usage.mark();
                        let goal = record.goal.clone();
                        let commit =
                            preview.merge_with_checkpoint(&goal, &report, &script, |commit| {
                                record.merging = Some(commit.to_owned());
                                lease.save(&record)
                            })?;
                        record.merging = None;
                        record.merged = Some(commit.clone());
                        record.usage.mark();
                        lease.save(&record).context(
                            "Merged locally. Resume after reopening to reconcile the task",
                        )?;
                        anyhow::Ok(commit)
                    })
                    .await?;
                Ok(Outcome::Merged(commit))
            }
        }
    }

    fn lock_fields(&self, locked: bool, cx: &mut Context<Self>) {
        self.budget.lock(locked, cx);
        for field in self.roles.iter().chain([&self.goal]) {
            field.update(cx, |editor, _| {
                editor.set_read_only(locked || self.record.is_some())
            });
        }
        self.command.update(cx, |editor, _| {
            editor.set_read_only(
                locked
                    || self.automation.is_some()
                    || self.merged.is_some()
                    || (self.record.is_some() && self.team.is_none()),
            )
        });
    }

    fn finish(&mut self, result: Result<Outcome>, window: &mut Window, cx: &mut Context<Self>) {
        let operation = self.busy.take();
        if let Some(record) = &mut self.record
            && record.usage.started.is_some()
        {
            record.usage.mark();
            if let Some((_, view)) = &self.analysis
                && let Some(run) = record.usage.runs.last_mut()
                && !run.finished
                && matches!(run.stage, Stage::Diagnose | Stage::Revise)
            {
                run.sample(Some(view.read(cx)), true, cx);
            }
        }
        if let Some((_, view)) = self.analysis.take() {
            self.observe(&view, cx);
        }
        match result {
            Ok(Outcome::Registered(record, lease)) => {
                if self.record.is_none()
                    && let Some(panel) = self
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
                self.budget.load(&record.usage.budget, window, cx);
                self.merged = record.merged.clone();
                self.command.update(cx, |field, cx| {
                    field.set_text(record.command.clone(), window, cx)
                });
                self.record = Some(record.clone());
                self.output = None;
                self.show_output = false;
                if self.merged.is_none() {
                    self.run(record, lease, window, cx);
                }
                cx.emit(ItemEvent::UpdateTab);
            }
            Ok(Outcome::Checked(preview)) => {
                self.diff = Some(cx.new(|cx| preview_editor(preview.patch.clone(), window, cx)));
                self.preview = Some(Arc::new(preview));
            }
            Ok(Outcome::Approved(approval)) => {
                self.automation = Some(approval);
                self.preview = None;
                self.report = None;
                self.diff = None;
                self.output = None;
                self.show_output = false;
            }
            Ok(Outcome::Repair(role, assignment)) => {
                if let (Some(record), Some(team)) = (&mut self.record, &mut self.team) {
                    record.roles.push(role);
                    team.assignments.push(assignment);
                    self.preview = None;
                    self.report = None;
                    self.diff = None;
                    self.saving = true;
                }
            }
            Ok(Outcome::Tested(report)) => {
                self.output = Some(cx.new(|cx| preview_editor(report.log.clone(), window, cx)));
                self.report = Some(Arc::new(report));
                self.show_output = true;
            }
            Ok(Outcome::Merged(commit)) => {
                self.automation = None;
                if let Some(record) = &mut self.record {
                    record.merged = Some(commit.clone());
                }
                self.scheduler = None;
                self.wake = None;
                self.lease = None;
                self.merged = Some(commit);
                self.show_output = false;
                cx.emit(ItemEvent::UpdateTab);
            }
            Ok(Outcome::Cancelled) => self.automation = None,
            Err(error) => {
                self.automation = None;
                let mut message = format!("{error:#}");
                self.error = message.lines().next().map(str::to_owned);
                if operation == Some(Operation::Diagnose)
                    && let Some(report) = &self.report
                {
                    message.push_str("\n\n");
                    message.push_str(&report.log);
                }
                self.output = Some(cx.new(|cx| preview_editor(message, window, cx)));
                self.show_output = true;
            }
        }
        self.lock_fields(false, cx);
        self.wake();
        cx.notify();
    }

    pub(super) fn planning_checkpoint(&self) -> Option<(Arc<Lease>, Record)> {
        Some((self.lease.clone()?, self.record.clone()?))
    }

    pub(super) fn usage_mut(&mut self) -> Result<&mut Ledger> {
        Ok(&mut self.record.as_mut().context("Missing active task")?.usage)
    }

    pub(super) fn record(&self) -> Option<&Record> {
        self.record.as_ref()
    }

    pub(super) fn start_planned(
        source: WeakEntity<Workspace>,
        panel: &Entity<AgentPanel>,
        record: Record,
        lease: Lease,
        mode: Mode,
        window: &mut Window,
        cx: &mut App,
    ) {
        let task = cx.new(|cx| Self::restore(source, record.clone(), window, cx));
        task.update(cx, |task, cx| {
            task.automation = mode.approval(&record);
            task.lock_fields(false, cx);
            task.run(record, Arc::new(lease), window, cx);
        });
        panel.update(cx, |panel, cx| {
            panel.relay_tasks.push(task);
            cx.emit(super::AgentPanelEvent::EntryChanged);
            cx.notify();
        });
    }

    pub(super) fn can_resume(&self) -> bool {
        self.record.is_some()
            && self.merged.is_none()
            && self.lease.is_none()
            && self.busy.is_none()
    }

    pub(super) fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_resume() {
            self.execute(Operation::Dispatch, window, cx);
        }
    }

    pub(super) fn status(&self, cx: &App) -> (String, Color) {
        if let Some((_, view)) = self.analysis_view() {
            let status = view.read(cx).status(cx);
            if status.needs_input() {
                let (label, color) = status.label();
                return (format!("Planner · {label}"), color);
            }
        }
        if let Some(operation) = self.busy {
            return (operation.label().into(), Color::Accent);
        }
        if let Some(commit) = &self.merged {
            return (format!("Merged · {commit:.10}"), Color::Success);
        }
        if let Some(reason) = &self.budget_hold {
            return (format!("Budget paused · {reason}"), Color::Warning);
        }
        if let Some(error) = &self.error {
            return (error.clone(), Color::Error);
        }
        let Some(record) = &self.record else {
            return ("New task".into(), Color::Muted);
        };
        let Some(team) = &self.team else {
            return if self.lease.is_none() {
                ("Saved · resume task".into(), Color::Warning)
            } else if record.handoff.is_none() && !record.dependencies.is_empty() {
                ("Waiting for upstream merges".into(), Color::Accent)
            } else {
                ("Preparing worktrees…".into(), Color::Accent)
            };
        };
        let mut idle = 0;
        for (assignment, role) in team.assignments.iter().zip(&record.roles) {
            if role.progress == Progress::Done {
                idle += 1;
                continue;
            }
            if assignment.retry_at.is_some() {
                return (
                    format!("{} · retry scheduled", assignment.worker.name),
                    Color::Warning,
                );
            }
            if role.progress == Progress::Stopped {
                if assignment.view().is_some_and(|view| {
                    view.read(cx).status(cx) == ConversationStatus::RegionBlocked
                }) {
                    return (
                        format!(
                            "{} · API unavailable in this region",
                            assignment.worker.name
                        ),
                        Color::Error,
                    );
                }
                return (
                    format!("{} · stopped", assignment.worker.name),
                    Color::Warning,
                );
            }
            if role.progress == Progress::Failed {
                return (
                    format!("{} · retry required", assignment.worker.name),
                    Color::Error,
                );
            }
            let Some(view) = assignment.view() else {
                continue;
            };
            let status = view.read(cx).status(cx);
            if status.needs_input() || status == ConversationStatus::Error {
                let (label, color) = status.label();
                return (format!("{} · {label}", assignment.worker.name), color);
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
            .record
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

    pub(super) fn field(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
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

    fn render_draft(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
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
        let mut available = self.dependencies.clone();
        if let Ok((projects, _)) = owner_in_window(&self.source, window, cx) {
            for project in projects.read(cx).workspaces() {
                if let Some(panel) = project.read(cx).panel::<AgentPanel>(cx) {
                    for task in &panel.read(cx).relay_tasks {
                        if let Some(record) = &task.read(cx).record
                            && record.merged.is_none()
                            && !available.iter().any(|item| item.id == record.id)
                        {
                            available.push(record.dependency());
                        }
                    }
                }
            }
        }
        let label = if self.dependencies.is_empty() {
            "Dispatch assignments"
        } else {
            "Queue task"
        };
        let dispatch = Button::new("dispatch-task", label)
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
            .when(!available.is_empty(), |body| {
                body.child(Label::new("Start after merge").color(Color::Accent))
                    .child(Label::new("Select prerequisites from open projects. Agents receive their titles, branches and commit IDs.")
                        .size(LabelSize::Small).color(Color::Muted))
                    .child(h_flex().gap_1().flex_wrap().children(available.into_iter().map(|dependency| {
                        let selected = self.dependencies.contains(&dependency);
                        Button::new(format!("dependency-{}", dependency.id), dependency.label())
                            .toggle_state(selected)
                            .disabled(self.busy.is_some())
                            .tooltip(Tooltip::text(format!("{} · {}", dependency.root.display(), dependency.branch)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if selected {
                                    this.dependencies.retain(|item| item.id != dependency.id);
                                } else {
                                    this.dependencies.push(dependency.clone());
                                }
                                cx.notify();
                            }))
                    })))
            })
            .child(h_flex().gap_2().child(Label::new("Automatic retries per agent"))
                .children([0, 1, 2].into_iter().map(|limit| {
                    Button::new(format!("retry-limit-{limit}"), if limit == 0 { "Off".into() } else { limit.to_string() })
                        .toggle_state(self.retry_limit == limit)
                        .disabled(self.busy.is_some())
                        .tooltip(Tooltip::text("A new session continues failed work in the same worktree. Provider charges may apply."))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.retry_limit = limit;
                            cx.notify();
                        }))
                })))
            .child(Label::new("Test command").color(Color::Accent))
            .child(Self::field(&self.command, cx))
            .child(self.budget_controls(cx))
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

    fn apply_budget(&mut self, cx: &mut Context<Self>) {
        if self.budget_hold.is_none() || self.busy.is_some() || self.saving {
            return;
        }
        match self.budget.read(cx) {
            Ok(budget) => {
                if let Some(record) = &mut self.record {
                    record.usage.budget = budget;
                    self.error = None;
                    self.budget.visible = false;
                    self.wake();
                }
            }
            Err(error) => self.error = Some(error.to_string()),
        }
        cx.notify();
    }

    fn budget_controls(&self, cx: &Context<Self>) -> impl IntoElement {
        let paused = self.budget_hold.is_some();
        let label = if paused {
            "Adjust budget"
        } else {
            "Budget & rates"
        };
        let notice = "Updates this task only. Plan tasks still count combined usage. Pending work can start immediately. Retry stopped agents and authorize automation separately.";
        let toggle = Button::new("task-budget", label)
            .toggle_state(self.budget.visible)
            .on_click(cx.listener(|this, _, _, cx| {
                this.budget.visible = !this.budget.visible;
                cx.notify();
            }));
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(toggle)
                    .when(!self.budget.visible && !paused, |row| {
                        row.child(self.budget.summary(cx))
                    }),
            )
            .when(self.budget.visible, |body| {
                body.child(self.budget.render(cx)).when(paused, |body| {
                    body.child(
                        Label::new(notice)
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    )
                    .child(
                        Button::new("apply-budget", "Apply budget and continue")
                            .disabled(self.busy.is_some() || self.saving)
                            .on_click(cx.listener(|this, _, _, cx| this.apply_budget(cx))),
                    )
                    .when_some(self.error.as_ref(), |body, error| {
                        body.child(Label::new(error.clone()).color(Color::Error))
                    })
                })
            })
    }

    pub(super) fn role_view(
        &self,
        index: usize,
    ) -> Option<(WeakEntity<Workspace>, Entity<ConversationView>)> {
        if self.merged.is_some() {
            return None;
        }
        let assignment = self.team.as_ref()?.assignments.get(index)?;
        Some((assignment.workspace.clone(), assignment.view()?))
    }

    fn render_assignment(
        &self,
        index: usize,
        assignment: &Assignment,
        role: &Role,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let name = &assignment.worker.name;
        let label_name = if assignment.worker.repair.is_some() {
            format!("{name} · Repair")
        } else {
            name.clone()
        };
        let owner = assignment.workspace.clone();
        let conversation = assignment.conversation.clone();
        let view = assignment.view();
        let (label, color) = view
            .as_ref()
            .map(|view| view.read(cx).status(cx).label())
            .unwrap_or(match role.progress {
                Progress::Done => ("Saved", Color::Success),
                Progress::Stopped => ("Stopped", Color::Warning),
                Progress::Failed => ("Failed", Color::Error),
                _ => ("Starting…", Color::Muted),
            });
        let title = format!("{} · {}", assignment.worker.root.display(), name);
        let path = assignment.worker.root.display().to_string();
        h_flex()
            .gap_2()
            .min_w_0()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .py_1()
            .child(Label::new(label_name).color(Color::Accent))
            .child(
                Label::new(format!("Attempt {}", role.attempts))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .when(
                matches!(role.progress, Progress::Failed | Progress::Stopped)
                    && self.merged.is_none(),
                |row| {
                    row.child(
                        Button::new(format!("retry-{index}"), "Retry")
                            .disabled(
                                self.saving || self.busy.is_some() || self.budget_hold.is_some(),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(assignment) = this
                                    .team
                                    .as_mut()
                                    .and_then(|team| team.assignments.get_mut(index))
                                {
                                    assignment.retry_requested = true;
                                    this.wake();
                                    cx.notify();
                                }
                            })),
                    )
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .id(format!("assignment-{index}"))
                    .tooltip(Tooltip::text(path))
                    .child(Label::new(assignment.instructions.clone()).truncate()),
            )
            .child(
                Button::new(format!("message-{index}"), label)
                    .color(color)
                    .disabled(view.is_none())
                    .tooltip(Tooltip::text(
                        "Open the conversation and review pending requests",
                    ))
                    .on_click({
                        let owner = owner.clone();
                        let conversation = conversation.clone();
                        move |_, window, cx| {
                            if let Some(conversation) = &conversation {
                                visit_conversation(&owner, conversation, false, window, cx)
                                    .notify_app_err(cx);
                            }
                        }
                    }),
            )
            .child(
                Button::new(format!("diff-{index}"), "Diff")
                    .disabled(view.is_none())
                    .on_click(move |_, window, cx| {
                        if let Some(conversation) = &conversation {
                            review(&owner, conversation, title.clone().into(), window, cx)
                                .notify_app_err(cx);
                        }
                    }),
            )
    }

    fn render_saved(&self, record: &Record, cx: &Context<Self>) -> impl IntoElement {
        let resume = self.lease.is_none() && self.merged.is_none();
        let waiting = self.lease.is_some()
            && !self.saving
            && !record.dependencies.is_empty()
            && record.handoff.is_none();
        v_flex().gap_2()
            .child(Label::new(record.goal.clone()))
            .child(Label::new(format!("{} · {:.10} · {}", record.target.branch, record.target.base, record.target.root.display()))
                .size(LabelSize::Small).color(Color::Muted))
            .children(record.roles.iter().map(|role| {
                let name = role.provider().map(|(_, name)| name).unwrap_or("Unknown");
                let state = match role.progress {
                    Progress::Pending => "Queued",
                    Progress::Running => "Interrupted",
                    Progress::Failed => "Failed",
                    Progress::Stopped => "Stopped",
                    Progress::Done => "Done",
                };
                Label::new(format!("{name} · {state} · Attempts {} · {}", role.attempts, role.instructions))
            }))
            .child(Label::new(format!("Automatic retries per agent · {}", record.retry_limit)).size(LabelSize::Small))
            .when(!record.command.is_empty(), |body| body.child(Self::field(&self.command, cx)))
            .when(resume, |body| {
                body.child(Label::new("Resume reopens worktrees and continues queued or interrupted assignments. Use Retry for failed or stopped agents. New sessions may incur charges. Review and test again before merging.")
                    .color(Color::Muted).size(LabelSize::Small))
                    .child(h_flex().child(Button::new("resume-task", "Resume task")
                        .disabled(self.busy.is_some())
                        .style(ButtonStyle::Filled).color(Color::Accent)
                        .on_click(cx.listener(|this, _, window, cx| this.execute(Operation::Dispatch, window, cx)))))
            })
            .when(waiting, |body| body.child(h_flex().child(
                Button::new("pause-task", "Pause queue").on_click(cx.listener(|this, _, _, cx| {
                    this.automation = None;
                    this.scheduler = None;
                    this.wake = None;
                    this.lease = None;
                    cx.notify();
                }))
            )))
    }

    fn render_team(
        &self,
        team: &Team,
        record: &Record,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let unavailable = if self.merged.is_none() {
            team.check_idle(&self.source, record, window, cx).err()
        } else {
            None
        };
        let disabled = self.saving
            || self.busy.is_some()
            || self.automation.is_some()
            || self.merged.is_some()
            || unavailable.is_some();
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
            .children(team.assignments.iter().zip(&record.roles).enumerate().map(
                |(index, (assignment, role))| self.render_assignment(index, assignment, role, cx),
            ))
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
                    .child(div().debug_selector(|| "task-merge".into()).child(merge))
                    .when(
                        self.automation.is_none()
                            && self.merged.is_none()
                            && self.budget_hold.is_none(),
                        |row| {
                            row.children([Mode::Verify, Mode::Merge].into_iter().map(|mode| {
                                Button::new(format!("auto-{}", mode.label()), mode.label())
                                    .disabled(
                                        self.saving
                                            || self.busy.is_some()
                                            || record.roles.iter().any(|role| {
                                                matches!(
                                                    role.progress,
                                                    Progress::Stopped | Progress::Failed
                                                )
                                            }),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.execute(Operation::Authorize(mode), window, cx)
                                    }))
                            }))
                        },
                    ),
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
        let Some(team) = &self.record else {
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
        let plan_id = self
            .record
            .as_ref()
            .and_then(|record| record.plan.as_ref()?.id());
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
            .when(self.record.is_some(), |bar| {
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
                Button::new("task-planner", "Task Planner")
                    .label_size(LabelSize::Small)
                    .on_click(move |_, window, cx| AgentPlan::open_here(plan_id, window, cx)),
            )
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
            .child(self.automation_controls(cx.entity().downgrade(), cx))
            .when_some(self.record.as_ref(), |body, record| {
                let body = body
                    .child(record.usage.details())
                    .when(self.budget_hold.is_some() && self.team.is_some(), |body| {
                        body.child(self.budget_controls(cx))
                    })
                    .child(Self::decisions(record))
                    .children(record.dependencies.iter().map(|item| {
                        Label::new(format!("Requires  {}", item.label()))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                    }));
                if let Some(team) = &self.team {
                    body.child(self.render_team(team, record, window, cx))
                } else {
                    body.child(self.render_saved(record, cx))
                }
            })
            .when(self.record.is_none(), |body| {
                body.child(self.render_draft(window, cx))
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

    #[test]
    fn interruptions_and_approval_requests_do_not_trigger_failure_retries() {
        assert_eq!(
            session_progress(
                ConversationStatus::RegionBlocked,
                Some(&acp::StopReason::EndTurn),
                true,
                false
            ),
            Progress::Stopped
        );
        for status in [
            ConversationStatus::SignIn,
            ConversationStatus::Approval,
            ConversationStatus::Question,
            ConversationStatus::Unconfirmed,
        ] {
            assert_eq!(
                session_progress(status, None, true, false),
                Progress::Running
            );
        }
        for reason in [
            acp::StopReason::Cancelled,
            acp::StopReason::Refusal,
            acp::StopReason::MaxTurnRequests,
            acp::StopReason::MaxTokens,
        ] {
            for status in [ConversationStatus::Idle, ConversationStatus::Error] {
                let state = session_progress(status, Some(&reason), true, false);
                assert_eq!(state, Progress::Stopped);
                assert!(!state.resumable());
            }
        }
        assert_eq!(
            session_progress(ConversationStatus::Error, None, true, false),
            Progress::Failed
        );
        assert_eq!(
            session_progress(ConversationStatus::Idle, None, true, false),
            Progress::Stopped
        );
        assert_eq!(
            session_progress(ConversationStatus::Idle, None, false, false),
            Progress::Running
        );
        let done = session_progress(
            ConversationStatus::Idle,
            Some(&acp::StopReason::EndTurn),
            true,
            false,
        );
        assert_eq!(done, Progress::Done);
        assert!(!done.resumable());
        assert!(!Progress::Failed.resumable());
        assert!(Progress::Running.resumable() && Progress::Pending.resumable());
    }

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
