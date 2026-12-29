use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, ensure};
use collections::{HashMap, HashSet};
use editor::Editor;
use gpui::{
    AppContext as _, AsyncWindowContext, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    Subscription, Task, WeakEntity,
};
use project::git_store::GitStoreEvent;
use ui::{ProgressBar, Tooltip, prelude::*};
use util::{ResultExt as _, truncate_and_trailoff};
use uuid::Uuid;
use workspace::{
    MultiWorkspace, PathList, Workspace,
    item::{Item, ItemEvent},
    notifications::{NotifyResultExt as _, NotifyTaskExt as _},
};

use super::{
    AgentPanel, AgentPanelEvent, CreateThreadOptions,
    agent_hub::{PROVIDERS, installed_provider},
    agent_task::{AgentTask, Mode, adapter, checked_root, input, progress},
    agent_workbench::{
        AgentWorkbench, add_repository, create_isolated_workspace, owner_in_window,
        source_repository, visit_conversation,
    },
    task_merge::Target,
    task_plan::{self, Destination},
    task_store::{Lease, Plan, Progress, Record, TaskStore},
    task_usage::{BudgetFields, Ledger, Run, Stage, Totals},
};
use crate::{
    AgentInitialContent, AgentThreadSource, ConversationView, conversation_view::ConversationStatus,
};

pub(super) trait PlanningClient: Sized + 'static {
    fn ledger(&mut self) -> Result<&mut Ledger>;
    fn checkpoint(&self) -> Option<(Arc<Lease>, Record)> {
        None
    }
}

impl PlanningClient for AgentPlan {
    fn ledger(&mut self) -> Result<&mut Ledger> {
        Ok(&mut self.usage)
    }
}

impl PlanningClient for AgentTask {
    fn ledger(&mut self) -> Result<&mut Ledger> {
        self.usage_mut()
    }
    fn checkpoint(&self) -> Option<(Arc<Lease>, Record)> {
        self.planning_checkpoint()
    }
}

async fn planning_peers<T: PlanningClient>(
    this: &WeakEntity<T>,
    cx: &mut AsyncWindowContext,
) -> Result<Totals> {
    if let Some((lease, record)) = this.read_with(cx, |this, _| this.checkpoint())? {
        cx.background_spawn(async move {
            lease.save(&record).context("Saving planning usage")?;
            lease.store.peers(&record)
        })
        .await
    } else {
        Ok(Totals::default())
    }
}

pub(super) async fn planning_turn<T: PlanningClient>(
    this: &WeakEntity<T>,
    owner: WeakEntity<Workspace>,
    root: PathBuf,
    provider: (&'static str, &'static str),
    stage: Stage,
    title: String,
    prompt: String,
    connected: fn(&mut T, WeakEntity<Workspace>, Entity<ConversationView>),
    cx: &mut AsyncWindowContext,
) -> Result<String> {
    let mut peers = planning_peers(this, cx).await?;
    let mut checked = Instant::now();
    let (sender, receiver) = async_channel::bounded(1);
    let (view, _watch) = this.update_in(cx, |this, window, cx| {
        this.ledger()?.check(&peers)?;
        let (_, workspace) = owner_in_window(&owner, window, cx)?;
        ensure!(
            checked_root(&owner, window, cx)? == root,
            "Planning checkout changed"
        );
        let agent = adapter(&owner, provider, window, cx)?;
        let panel = workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .context("Agent panel unavailable")?;
        let view = panel
            .update(cx, |panel, cx| {
                let id = panel.create_thread_with_options(
                    CreateThreadOptions {
                        title: Some(title.into()),
                        agent: Some(agent.into()),
                        work_dirs: Some(PathList::new(&[root])),
                        initial_content: Some(AgentInitialContent::ContentBlock {
                            blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(prompt))],
                            auto_submit: true,
                        }),
                        ..Default::default()
                    },
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
                cx.notify();
                panel.retained_threads().get(&id).cloned()
            })
            .context("Could not open a planning session")?;
        let watch = cx.observe(&view, move |_, _, cx| {
            if let Err(async_channel::TrySendError::Closed(())) = sender.try_send(()) {
                log::debug!("Planner stopped waiting");
            }
            cx.notify();
        });
        let mut run = Run::new(provider.0, stage.clone());
        run.view = Some(view.downgrade());
        this.ledger()?.runs.push(run);
        connected(this, owner, view.clone());
        cx.notify();
        anyhow::Ok((view, watch))
    })??;
    loop {
        let state = this.update(cx, |this, cx| {
            let usage = this.ledger()?;
            let state = progress(view.read(cx), cx);
            let done = matches!(state, Progress::Done | Progress::Failed | Progress::Stopped);
            usage.refresh(cx);
            if stage != Stage::Plan {
                usage.mark();
            }
            cx.notify();
            if (!done || stage != Stage::Plan)
                && let Err(error) = usage.check(&peers)
            {
                if !done {
                    view.update(cx, |view, cx| view.cancel_task_turn(cx));
                }
                usage.interrupted();
                return Err(error.context("Budget paused planning"));
            }
            anyhow::Ok(state)
        })??;
        let response = view.read_with(cx, |view, cx| match state {
            Progress::Failed => {
                anyhow::bail!("Planner failed. Open its conversation for details.")
            }
            Progress::Stopped if view.status(cx) == ConversationStatus::RegionBlocked => {
                anyhow::bail!(
                    "The planning agent's API is unavailable in this region. Choose another agent."
                )
            }
            Progress::Stopped => {
                anyhow::bail!("Planner stopped before returning a complete plan.")
            }
            Progress::Done => {
                let thread = view.root_thread(cx).context("Planner disconnected")?;
                Ok(Some(task_plan::reply(thread.read(cx))?))
            }
            _ => Ok(None),
        })?;
        if let Some(response) = response {
            return Ok(response);
        }
        let timer = cx.background_executor().timer(Duration::from_secs(1));
        let event = receiver.recv();
        futures::pin_mut!(event, timer);
        if let futures::future::Either::Right((result, _)) =
            futures::future::select(timer, event).await
        {
            result?;
        }
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            match planning_peers(this, cx).await {
                Ok(latest) => peers = latest,
                Err(error) => {
                    view.update(cx, |view, cx| view.cancel_task_turn(cx));
                    this.update(cx, |this, _| this.ledger().map(Ledger::interrupted))??;
                    return Err(error);
                }
            }
        }
    }
}

#[derive(Clone)]
struct Source {
    owner: WeakEntity<Workspace>,
    root: PathBuf,
    branch: String,
    agents: Vec<&'static str>,
}

impl Source {
    fn collect(workspace: &Entity<Workspace>, cx: &App) -> Option<Self> {
        let project = workspace.read(cx).project().read(cx);
        let repository = source_repository(project, cx).ok()?;
        let repository = repository.read(cx);
        let servers = project.agent_server_store().read(cx);
        let agents = PROVIDERS
            .into_iter()
            .filter_map(|(provider, name)| {
                installed_provider(servers.external_agents(), provider, name).map(|_| name)
            })
            .collect();
        Some(Self {
            owner: workspace.downgrade(),
            root: repository.work_directory_abs_path.to_path_buf(),
            branch: repository.branch.as_ref()?.name().to_string(),
            agents,
        })
    }

    async fn capture(&self, cx: &mut AsyncWindowContext) -> Result<Destination> {
        let binary = cx
            .update(|window, cx| {
                ensure!(
                    checked_root(&self.owner, window, cx)? == self.root,
                    "Repository changed"
                );
                ensure!(
                    !self.agents.is_empty(),
                    "Install an agent for {} in Workbench",
                    self.root.display()
                );
                let (_, workspace) = owner_in_window(&self.owner, window, cx)?;
                let repository = source_repository(workspace.read(cx).project().read(cx), cx)?;
                anyhow::Ok(repository.read(cx).git_binary_path(cx))
            })??
            .await
            .unwrap_or_else(|| "git".into());
        let root = self.root.clone();
        let target = cx
            .background_spawn(async move { Target::capture(binary, root) })
            .await?;
        ensure!(
            target.branch == self.branch,
            "Branch changed. Generate a new plan."
        );
        Ok(Destination {
            target,
            agents: self.agents.clone(),
        })
    }
}

fn repo_name(root: &Path) -> String {
    root.file_name()
        .unwrap_or(root.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub(super) fn conversation_button(
    id: String,
    label: &'static str,
    color: Color,
    owner: WeakEntity<Workspace>,
    view: &Entity<ConversationView>,
) -> Button {
    let conversation = view.downgrade();
    Button::new(id, label)
        .label_size(LabelSize::Small)
        .color(color)
        .tooltip(Tooltip::text("Open the agent conversation"))
        .on_click(move |_, window, cx| {
            visit_conversation(&owner, &conversation, false, window, cx).notify_app_err(cx);
        })
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Page {
    Latest,
    New,
    Plan(Uuid),
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Operation {
    Generate,
    Start,
}

pub(super) struct AgentPlan {
    focus: FocusHandle,
    requirement: Entity<Editor>,
    repositories: Option<Vec<PathBuf>>,
    planner: Option<&'static str>,
    excluded: HashSet<&'static str>,
    retries: u8,
    budget: BudgetFields,
    usage: Ledger,
    mode: Mode,
    commands: Vec<(PathBuf, Entity<Editor>)>,
    conversation: Option<(WeakEntity<Workspace>, Entity<ConversationView>)>,
    proposal: Vec<Record>,
    busy: Option<Operation>,
    job: Option<Task<()>>,
    error: Option<String>,
    page: Page,
    observers: HashMap<EntityId, Subscription>,
}

impl AgentPlan {
    pub(super) fn open_here(plan: Option<Uuid>, window: &mut Window, cx: &mut App) {
        if let Some(projects) = window.root::<MultiWorkspace>().flatten() {
            let workspace = projects.read(cx).workspace().clone();
            workspace.update(cx, |workspace, cx| {
                Self::open(workspace, window, cx);
                if let Some(id) = plan
                    && let Some(planner) = workspace.item_of_type::<Self>(cx)
                {
                    planner.update(cx, |planner, cx| {
                        planner.page = Page::Plan(id);
                        cx.notify();
                    });
                }
            });
        }
    }

    pub(super) fn open(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing = workspace.items_of_type::<Self>(cx).next();
        if let Some(view) = existing {
            workspace.activate_item(&view, true, true, window, cx);
            return;
        }
        let view = cx.new(|cx| Self {
            focus: cx.focus_handle(),
            requirement: input("Describe what you want to build, including any constraints or acceptance criteria…", 8, window, cx),
            repositories: None,
            planner: None,
            excluded: HashSet::default(),
            retries: 0,
            budget: BudgetFields::new(window, cx),
            usage: Ledger::default(),
            mode: Mode::Manual,
            commands: Vec::new(),
            conversation: None,
            proposal: Vec::new(),
            job: None,
            busy: None,
            error: None,
            page: Page::Latest,
            observers: HashMap::default(),
        });
        workspace.add_item_to_center(Box::new(view), window, cx);
    }

    fn tasks(
        &mut self,
        projects: &Entity<MultiWorkspace>,
        cx: &mut Context<Self>,
    ) -> HashMap<Uuid, Entity<AgentTask>> {
        let mut previous = std::mem::take(&mut self.observers);
        let mut observe = |id, subscribe: &mut dyn FnMut() -> Subscription| {
            self.observers
                .insert(id, previous.remove(&id).unwrap_or_else(subscribe));
        };
        let mut tasks = HashMap::default();
        observe(projects.entity_id(), &mut || {
            cx.observe(projects, |_, _, cx| cx.notify())
        });
        let workspaces = projects.read(cx).workspaces().cloned().collect::<Vec<_>>();
        for workspace in workspaces {
            let project = workspace.read(cx).project().read(cx);
            let store = project.git_store().clone();
            let agents = project.agent_server_store().clone();
            observe(store.entity_id(), &mut || {
                cx.subscribe(&store, |_, _, _: &GitStoreEvent, cx| cx.notify())
            });
            observe(agents.entity_id(), &mut || {
                cx.observe(&agents, |_, _, cx| cx.notify())
            });
            if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                observe(panel.entity_id(), &mut || {
                    cx.subscribe(&panel, |_, _, _: &AgentPanelEvent, cx| cx.notify())
                });
                for task in panel.read(cx).relay_tasks.clone() {
                    if let Some(id) = task
                        .read(cx)
                        .record()
                        .filter(|record| record.plan.is_some())
                        .map(|record| record.id)
                    {
                        observe(task.entity_id(), &mut || {
                            cx.observe(&task, |_, _, cx| cx.notify())
                        });
                        tasks.insert(id, task);
                    }
                }
            }
        }
        tasks
    }

    fn lock(&self, locked: bool, cx: &mut App) {
        self.requirement
            .update(cx, |editor, _| editor.set_read_only(locked));
    }

    fn edit(&mut self, cx: &mut Context<Self>) {
        self.proposal.clear();
        self.mode = Mode::Manual;
        self.commands.clear();
        self.error = None;
        self.lock(false, cx);
        cx.notify();
    }

    fn check_budget(&mut self, cx: &App) -> Result<()> {
        self.usage.refresh(cx);
        self.usage.budget = self.budget.read(cx)?;
        self.usage.check(&Totals::default())
    }

    fn generate(
        &mut self,
        sources: Vec<Source>,
        planner: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy.is_some() || !self.proposal.is_empty() {
            return;
        }
        if let Err(error) = self.check_budget(cx) {
            self.error = Some(error.to_string());
            cx.notify();
            return;
        }
        self.budget.lock(true, cx);
        let requirement = self.requirement.read(cx).text(cx).trim().to_owned();
        self.repositories = Some(sources.iter().map(|source| source.root.clone()).collect());
        self.planner = Some(planner);
        self.page = Page::New;
        self.busy = Some(Operation::Generate);
        self.error = None;
        self.conversation = None;
        self.lock(true, cx);
        self.job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = Self::request_plan(&this, sources, requirement, planner, cx).await;
            this.update_in(cx, |this, window, cx| {
                this.busy = None;
                this.budget.lock(false, cx);
                match result {
                    Ok(records) => {
                        for record in &records {
                            if this
                                .commands
                                .iter()
                                .any(|(root, _)| *root == record.target.root)
                            {
                                continue;
                            }
                            let field = input("Enter a trusted test command", 1, window, cx);
                            field.update(cx, |field, cx| {
                                field.set_text(record.command.clone(), window, cx)
                            });
                            this.commands.push((record.target.root.clone(), field));
                        }
                        this.proposal = records;
                    }
                    Err(error) => {
                        this.error = Some(format!("{error:#}"));
                        this.lock(false, cx);
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    async fn request_plan(
        this: &WeakEntity<Self>,
        sources: Vec<Source>,
        requirement: String,
        planner: &'static str,
        cx: &mut AsyncWindowContext,
    ) -> Result<Vec<Record>> {
        let first = sources.first().context("Select a repository")?;
        let (provider, _) = PROVIDERS
            .into_iter()
            .find(|(_, name)| *name == planner && first.agents.contains(name))
            .context("Select an installed planning agent")?;
        let mut destinations = Vec::new();
        for source in &sources {
            destinations.push(source.capture(cx).await?);
        }
        let prompt = task_plan::prompt(&requirement, &destinations)?;
        let workspace = create_isolated_workspace(first.owner.clone(), "planner", cx).await?;
        let owner = workspace.downgrade();
        let root = cx.update(|window, cx| checked_root(&owner, window, cx))??;
        let target = destinations
            .first()
            .context("Missing planner repository")?
            .target
            .clone();
        let checkout = root.clone();
        cx.background_spawn(async move {
            let worker = super::task_merge::Worker {
                name: "Planner".into(),
                root: checkout,
                repair: None,
            };
            ensure!(
                target.verify_worker(&worker)? == target.base,
                "Planner checkout changed"
            );
            anyhow::Ok(())
        })
        .await?;
        let response = planning_turn(
            this,
            owner,
            root,
            (provider, planner),
            Stage::Plan,
            format!("Plan · {}", truncate_and_trailoff(&requirement, 50)),
            prompt,
            |this, owner, view| this.conversation = Some((owner, view)),
            cx,
        )
        .await?;
        let mut records = task_plan::parse(&requirement, &destinations, &response)?;
        Ok(cx
            .background_spawn(async move {
                let mut commands = HashMap::default();
                for record in &mut records {
                    let suggestion =
                        commands
                            .entry(record.target.root.clone())
                            .or_insert_with(|| {
                                record
                                    .target
                                    .suggested_tests()
                                    .log_err()
                                    .unwrap_or_default()
                            });
                    record.command = suggestion.clone();
                }
                records
            })
            .await)
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.busy != Some(Operation::Generate) {
            return;
        }
        self.job = None;
        self.busy = None;
        if let Some((_, view)) = &self.conversation {
            view.update(cx, |view, cx| view.cancel_task_turn(cx));
        }
        self.usage.refresh(cx);
        self.usage.interrupted();
        self.budget.lock(false, cx);
        self.lock(false, cx);
        self.error = Some("Stopped waiting for the plan. No assignments dispatched.".into());
        cx.notify();
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.proposal.is_empty() {
            return;
        }
        if let Err(error) = self.check_budget(cx) {
            self.error = Some(format!("{error}. Review the plan budget before starting."));
            self.budget.visible = true;
            cx.notify();
            return;
        }
        let mut records = self.proposal.clone();
        // Attach planning sessions once so reopening any part of the plan
        // cannot multiply its planning cost by the number of tasks.
        if let Some(first) = records.first_mut() {
            first.usage = self.usage.clone();
        }
        self.budget.lock(true, cx);
        let mode = self.mode;
        for record in &mut records {
            record.usage.budget = self.usage.budget.clone();
            record.retry_limit = self.retries;
            record.command = self
                .commands
                .iter()
                .find(|(root, _)| mode != Mode::Manual && *root == record.target.root)
                .map(|(_, field)| field.read(cx).text(cx).trim().to_string())
                .unwrap_or_default();
        }
        for (_, command) in &self.commands {
            command.update(cx, |editor, _| editor.set_read_only(true));
        }
        self.error = None;
        self.busy = Some(Operation::Start);
        self.job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = Self::dispatch(records, mode, cx).await;
            this.update_in(cx, |this, window, cx| {
                this.busy = None;
                this.budget.lock(false, cx);
                for (_, command) in &this.commands {
                    command.update(cx, |editor, _| editor.set_read_only(false));
                }
                match result {
                    Ok(None) => {}
                    Ok(Some(id)) => {
                        this.edit(cx);
                        this.conversation = None;
                        this.repositories = None;
                        this.retries = 0;
                        this.usage = Ledger::default();
                        this.page = Page::Plan(id);
                        this.requirement
                            .update(cx, |editor, cx| editor.set_text("", window, cx));
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    async fn dispatch(
        records: Vec<Record>,
        mode: Mode,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<Uuid>> {
        if !mode.confirm(&records, cx).await? {
            return Ok(None);
        }
        let id = records.first().context("Empty plan")?.id;
        let owners = cx.update(|window, cx| {
            let projects = window
                .root::<MultiWorkspace>()
                .flatten()
                .context("Project window closed")?;
            let mut owners = HashMap::default();
            for record in &records {
                let source = projects
                    .read(cx)
                    .workspaces()
                    .find_map(|workspace| {
                        let source = Source::collect(workspace, cx)?;
                        (source.root == record.target.root).then_some(source)
                    })
                    .with_context(|| {
                        format!(
                            "Reopen {} and check project trust",
                            record.target.root.display()
                        )
                    })?;
                checked_root(&source.owner, window, cx)?;
                for role in &record.roles {
                    adapter(&source.owner, role.provider()?, window, cx)?;
                }
                let panel = source
                    .owner
                    .upgrade()
                    .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
                    .context("Enable the Agent Panel first")?;
                owners.insert(record.id, (source.owner, panel));
            }
            anyhow::Ok(owners)
        })??;
        let saved = cx
            .background_spawn(async move {
                let mut verified = HashSet::default();
                for record in &records {
                    if verified.insert(&record.target.root) {
                        record.target.verify()?;
                    }
                }
                TaskStore::local().publish(records)
            })
            .await?;
        cx.update(|window, cx| {
            for (record, lease) in saved {
                let (owner, panel) = owners.get(&record.id).context("Missing task owner")?;
                AgentTask::start_planned(owner.clone(), panel, record, lease, mode, window, cx);
            }
            anyhow::Ok(Some(id))
        })?
    }

    fn render_composer(&self, projects: &MultiWorkspace, cx: &Context<Self>) -> AnyElement {
        let mut sources = projects
            .workspaces()
            .filter_map(|owner| Source::collect(owner, cx))
            .collect::<Vec<_>>();
        let active = projects.workspace().downgrade();
        sources.sort_by_key(|source| source.owner != active);
        let mut roots = HashSet::default();
        sources.retain(|source| roots.insert(source.root.clone()));
        let selection = self.repositories.clone().unwrap_or_else(|| {
            sources
                .first()
                .filter(|source| source.owner == active)
                .map(|source| vec![source.root.clone()])
                .unwrap_or_default()
        });
        let mut chosen = selection
            .iter()
            .filter_map(|root| sources.iter().find(|source| source.root == *root).cloned())
            .collect::<Vec<_>>();
        let available = PROVIDERS
            .into_iter()
            .map(|(_, name)| name)
            .filter(|name| chosen.iter().any(|source| source.agents.contains(name)))
            .collect::<Vec<_>>();
        for source in &mut chosen {
            source.agents.retain(|name| !self.excluded.contains(name));
        }
        let candidates = chosen
            .first()
            .map(|source| source.agents.as_slice())
            .unwrap_or_default();
        let planner = self
            .planner
            .filter(|name| candidates.contains(name))
            .or_else(|| candidates.first().copied());
        let locked = self.busy.is_some() || !self.proposal.is_empty();
        let unavailable = chosen.iter().find(|source| source.agents.is_empty());
        let problem = if sources.is_empty() {
            Some("Open a trusted local Git repository on a branch in Workbench.".to_owned())
        } else if chosen.len() != selection.len() {
            Some("A selected project was closed or changed. Reset the repository selection.".into())
        } else if chosen.is_empty() {
            Some("Select at least one repository.".into())
        } else {
            unavailable.map(|source| {
                format!(
                    "Enable at least one agent for {}. Install missing agents in Workbench.",
                    repo_name(&source.root)
                )
            })
        };
        let repositories = h_flex()
            .gap_1()
            .flex_wrap()
            .children(sources.iter().map(|source| {
                let root = source.root.clone();
                let selected = selection.contains(&root);
                let mut next = selection.clone();
                if selected {
                    next.retain(|path| path != &root);
                } else {
                    next.push(root.clone());
                }
                let name = repo_name(&root);
                let caption = if selection.first() == Some(&root) {
                    format!("Primary · {name}")
                } else {
                    name
                };
                Button::new(format!("repo-{}", source.owner.entity_id()), caption)
                    .toggle_state(selected)
                    .disabled(locked)
                    .tooltip(Tooltip::text(format!(
                        "{} · {} · {}",
                        root.display(),
                        source.branch,
                        source.agents.join(", ")
                    )))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.repositories = Some(next.clone());
                        this.error = None;
                        cx.notify();
                    }))
            }));
        let allowed = h_flex()
            .flex_wrap()
            .gap_1()
            .child(
                Label::new("Allowed agents")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .children(available.into_iter().map(|name| {
                let allowed = !self.excluded.contains(name);
                Button::new(format!("allow-{name}"), name)
                    .toggle_state(allowed)
                    .disabled(locked)
                    .tooltip(Tooltip::text(
                        "Only selected agents may plan, work on assignments and repair failures.",
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.excluded.remove(name) {
                            this.excluded.insert(name);
                        }
                        this.error = None;
                        cx.notify();
                    }))
            }));
        let options = h_flex()
            .flex_wrap()
            .gap_1()
            .child(
                Label::new("Plan with")
                    .color(Color::Muted)
                    .size(LabelSize::Small),
            )
            .children(candidates.iter().copied().map(|name| {
                Button::new(format!("planner-{name}"), name)
                    .disabled(locked)
                    .toggle_state(planner == Some(name))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.planner = Some(name);
                        cx.notify();
                    }))
            }));
        let mut actions = h_flex().flex_wrap().gap_2();
        if let Some((owner, view)) = &self.conversation {
            let status = view.read(cx).status(cx);
            let (label, color) = status.label();
            actions = actions.child(conversation_button(
                "planner-thread".into(),
                if status.needs_input() {
                    label
                } else {
                    "Open planner chat"
                },
                color,
                owner.clone(),
                view,
            ));
        }
        if self.busy == Some(Operation::Generate) {
            let label = self
                .conversation
                .as_ref()
                .map(|(_, view)| view.read(cx).status(cx).label().0)
                .unwrap_or("Preparing worktree…");
            actions = actions
                .child(Label::new(format!("Planning · {label}")).color(Color::Accent))
                .child(
                    Button::new("stop-planning", "Stop")
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                );
        } else if self.proposal.is_empty() {
            let enabled = problem.is_none() && planner.is_some();
            actions = actions.child(
                div().debug_selector(|| "plan-generate".into()).child(
                    Button::new("plan-generate", "Generate plan")
                        .style(ButtonStyle::Filled)
                        .color(Color::Accent)
                        .disabled(!enabled)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(planner) = planner {
                                this.generate(chosen.clone(), planner, window, cx);
                            }
                        })),
                ),
            );
        } else {
            actions = actions.child(
                Button::new("edit-requirement", "Change requirement")
                    .disabled(self.busy.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.edit(cx))),
            );
        }
        let budget_toggle = Button::new("plan-budget", "Budget & rates")
            .toggle_state(self.budget.visible)
            .on_click(cx.listener(|this, _, _, cx| {
                this.budget.visible = !this.budget.visible;
                if !this.budget.visible && !this.proposal.is_empty() && this.busy.is_none() {
                    this.error = this.check_budget(cx).err().map(|error| error.to_string());
                }
                cx.notify();
            }));
        let budget = h_flex()
            .gap_2()
            .flex_wrap()
            .child(budget_toggle)
            .when(!self.budget.visible, |row| {
                row.child(self.budget.summary(cx))
            });
        let mut body = v_flex().gap_2()
            .child(Label::new("Requirement").color(Color::Accent))
            .child(AgentTask::field(&self.requirement, cx))
            .child(repositories)
            .child(allowed)
            .child(options)
            .child(budget)
            .when(self.budget.visible, |body| body
                .child(Label::new("Shared across planning and all tasks in this plan").size(LabelSize::Small).color(Color::Accent))
                .child(self.budget.render(cx)))
            .when(!self.usage.runs.is_empty(), |body| {
                body.child(Label::new(format!("Planning  ·  {}", self.usage.total().label())).size(LabelSize::Small))
            })
            .when_some(problem, |body, problem| body.child(h_flex().flex_wrap().gap_2()
                .child(Label::new(problem).size(LabelSize::Small).color(Color::Warning))
                .child(Button::new("reset-projects", "Reset selection").disabled(locked)
                    .on_click(cx.listener(|this, _, _, cx| { this.repositories = None; cx.notify(); })))))
            .when(self.proposal.is_empty(), |body| body.child(Label::new(
                "The planner gets your requirement, selected repository names, branches and agent names. It works in a separate checkout of the primary repo. Review the plan before starting workers."
            ).color(Color::Muted).size(LabelSize::Small)))
            .child(actions)
            .when_some(self.error.as_ref(), |body, error| body.child(Label::new(error.clone()).color(Color::Error)));
        if let Some(plan) = self
            .proposal
            .first()
            .and_then(|record| record.plan.as_ref())
        {
            let count = self
                .proposal
                .iter()
                .map(|task| task.roles.len())
                .sum::<usize>();
            let busy = self.busy.is_some();
            let tasks = plan.steps.len();
            let task_label = if tasks == 1 { "task" } else { "tasks" };
            let assignment_label = if count == 1 {
                "assignment"
            } else {
                "assignments"
            };
            body = body.child(Label::new(format!("Review plan  ·  {tasks} {task_label}  ·  {count} {assignment_label}")).color(Color::Accent))
                .children(self.proposal.iter().enumerate().map(|(index, record)| {
                    Self::render_step(index, plan, record, None, cx)
                }))
                .child(h_flex().gap_1().flex_wrap()
                    .child(Label::new("Execution").size(LabelSize::Small))
                    .children([Mode::Manual, Mode::Verify, Mode::Merge].into_iter().map(|mode| {
                        Button::new(format!("execution-{}", mode.label()), mode.label())
                            .disabled(busy).toggle_state(self.mode == mode)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.mode = mode;
                                this.error = None;
                                cx.notify();
                            }))
                    })))
                .when(self.mode != Mode::Manual, |body| {
                    body.child(Label::new("Review each local command. The first agent on each task can revise downstream work and diagnose failed tests. Conflicts and approvals pause execution.")
                        .size(LabelSize::Small).color(Color::Muted))
                    .children(self.commands.iter().map(|(root, field)| {
                        v_flex().gap_1().child(Label::new(format!("Test command · {}", root.display())).size(LabelSize::Small))
                            .child(AgentTask::field(field, cx))
                    }))
                })
                .child(h_flex().gap_1().flex_wrap()
                    .child(Label::new("Automatic retries per agent").size(LabelSize::Small))
                    .children([0,1,2].into_iter().map(|limit| {
                        Button::new(format!("plan-retries-{limit}"), if limit == 0 { "Off".into() } else { limit.to_string() })
                            .disabled(busy).toggle_state(self.retries == limit)
                            .on_click(cx.listener(move |this, _, _, cx| { this.retries = limit; cx.notify(); }))
                    })))
                .child(Label::new("Each worker gets its task title, assignment and merged prerequisite references. Waiting tasks start after all required merges. Agent usage may incur charges.")
                    .size(LabelSize::Small).color(Color::Muted))
                .child(h_flex().child(div().debug_selector(|| "plan-start".into()).child(
                    Button::new("plan-start", if busy { "Saving plan…" } else { "Start plan" })
                        .disabled(busy).style(ButtonStyle::Filled).color(Color::Accent)
                        .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))))));
        }
        body.into_any_element()
    }

    fn render_step(
        index: usize,
        plan: &Plan,
        record: &Record,
        task: Option<&Entity<AgentTask>>,
        cx: &App,
    ) -> AnyElement {
        let id = record.id;
        let dependencies = record
            .dependencies
            .iter()
            .filter_map(|parent| {
                plan.steps
                    .iter()
                    .position(|step| step.id == parent.id)
                    .map(|number| format!("#{}", number + 1))
            })
            .collect::<Vec<_>>();
        let schedule = if dependencies.is_empty() {
            "No prerequisites".to_owned()
        } else {
            format!("Depends on {}", dependencies.join(", "))
        };
        let target = format!(
            "{} / {}    ·    {schedule}",
            repo_name(&record.target.root),
            record.target.branch
        );
        let mut header = h_flex()
            .gap_2()
            .child(Label::new(format!("{:02}", index + 1)).color(Color::Accent))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(record.goal.clone())),
            );
        if let Some(task) = task.cloned() {
            header = header.child(
                Button::new(format!("open-step-{id}"), "Open task")
                    .label_size(LabelSize::Small)
                    .on_click(move |_, window, cx| {
                        if let Some(projects) = window.root::<MultiWorkspace>().flatten() {
                            let active = projects.read(cx).workspace().clone();
                            active.update(cx, |workspace, cx| {
                                AgentTask::show(workspace, task.clone(), window, cx)
                            });
                        }
                    }),
            );
        }
        let status = task.map(|task| task.read(cx).status(cx));
        let assignments = record.roles.iter().enumerate().map(|(role_index, role)| {
            let name = role.provider().map(|(_, name)| name).unwrap_or("Unknown");
            let is_repair = role
                .worker
                .as_ref()
                .is_some_and(|worker| worker.repair.is_some());
            let mut row = h_flex()
                .gap_2()
                .child(Label::new(name).color(Color::Accent).size(LabelSize::Small))
                .when(is_repair, |row| {
                    row.child(
                        Label::new("Repair")
                            .color(Color::Warning)
                            .size(LabelSize::Small),
                    )
                });
            if let Some(task) = task {
                let view = task.read(cx).role_view(role_index);
                if role.attempts > 0 {
                    row = row.child(
                        Label::new(format!("Attempt {}", role.attempts))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    );
                }
                if let Some((owner, view)) = view {
                    let status = view.read(cx).status(cx);
                    let (label, color) = match (status, role.progress) {
                        (ConversationStatus::Idle, Progress::Done) => ("Done", Color::Success),
                        (ConversationStatus::Idle, Progress::Stopped) => {
                            ("Stopped", Color::Warning)
                        }
                        _ => status.label(),
                    };
                    row = row.child(conversation_button(
                        format!("plan-role-{id}-{role_index}"),
                        label,
                        color,
                        owner,
                        &view,
                    ));
                } else {
                    let (label, color) = match role.progress {
                        Progress::Done => ("Done", Color::Success),
                        Progress::Running if task.read(cx).can_resume() => {
                            ("Interrupted", Color::Warning)
                        }
                        Progress::Running => ("Starting…", Color::Accent),
                        Progress::Failed => ("Failed", Color::Error),
                        Progress::Stopped => ("Stopped", Color::Warning),
                        Progress::Pending => ("Queued", Color::Muted),
                    };
                    row = row.child(Label::new(label).color(color).size(LabelSize::Small));
                }
            }
            let text = Label::new(role.instructions.clone()).size(LabelSize::Small);
            if task.is_some() {
                v_flex()
                    .gap_0p5()
                    .child(
                        row.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .id(format!("brief-{id}-{role_index}"))
                                .tooltip(Tooltip::text(role.instructions.clone()))
                                .child(text.truncate()),
                        ),
                    )
                    .when(role.attempts > 0, |role| {
                        role.child(
                            Label::new(record.usage.role(role_index))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .into_any_element()
            } else {
                v_flex().gap_0p5().child(row).child(text).into_any_element()
            }
        });
        v_flex()
            .gap_1()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().panel_background)
            .child(header)
            .child(
                div()
                    .id(format!("target-{id}"))
                    .tooltip(Tooltip::text(record.target.root.display().to_string()))
                    .child(
                        Label::new(target)
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    ),
            )
            .when_some(status, |card, (label, color)| {
                card.child(Label::new(label).color(color))
            })
            .when_some(task, |card, task| {
                card.child(
                    Label::new(format!(
                        "Elapsed {}  ·  Agent time {}",
                        record.usage.elapsed(),
                        record.usage.total().label()
                    ))
                    .size(LabelSize::Small),
                )
                .child(
                    Label::new(format!("Budget  ·  {}", record.usage.budget.label()))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(task.read(cx).automation_controls(task.downgrade(), cx))
            })
            .child(AgentTask::decisions(record))
            .children(assignments)
            .into_any_element()
    }

    fn meter(id: &'static str, label: &str, done: usize, total: usize, cx: &App) -> AnyElement {
        let background = cx.theme().colors().border_variant;
        let (fill, color) = if done == 0 {
            (background, Color::Muted)
        } else if done == total {
            (cx.theme().status().success, Color::Success)
        } else {
            (cx.theme().status().info, Color::Accent)
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .child(Label::new(format!("{done}/{total} {label}")).color(color))
            .child(
                ProgressBar::new(id, done as f32, total as f32, cx)
                    .bg_color(background)
                    .fg_color(fill),
            )
            .into_any_element()
    }

    fn render_progress(
        plan: &Plan,
        tasks: &HashMap<Uuid, Entity<AgentTask>>,
        cx: &App,
    ) -> AnyElement {
        let mut totals = Totals::default();
        let mut providers = PROVIDERS.map(|(id, name)| (id, name, Totals::default()));
        let mut assignments = 0;
        let mut finished = 0;
        let mut merged = 0;
        let mut resume = Vec::new();
        let mut automated = Vec::new();
        let mut cards = Vec::new();
        let mut missing = 0;
        for (index, step) in plan.steps.iter().enumerate() {
            if let Some(task) = tasks.get(&step.id)
                && let Some(record) = task.read(cx).record()
                && record.plan.as_ref() == Some(plan)
            {
                totals.combine(&record.usage.total());
                for (id, _, usage) in &mut providers {
                    usage.combine(&record.usage.select(|run| run.provider == *id));
                }
                assignments += record.roles.len();
                finished += record
                    .roles
                    .iter()
                    .filter(|role| role.progress == Progress::Done)
                    .count();
                merged += usize::from(record.merged.is_some());
                if task.read(cx).automation_mode().is_some() {
                    automated.push(task.downgrade());
                }
                if task.read(cx).can_resume() {
                    resume.push(task.downgrade());
                }
                cards.push(Self::render_step(index, plan, record, Some(task), cx));
            } else {
                missing += 1;
                let path = step.root.clone();
                cards.push(
                    v_flex()
                        .gap_1()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().colors().border)
                        .child(Label::new(format!(
                            "{:02}  {} · {}",
                            index + 1,
                            step.title,
                            path.display()
                        )))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Label::new("Task unavailable").color(Color::Warning))
                                .child(
                                    Button::new(format!("reopen-{}", step.id), "Open repository")
                                        .on_click(move |_, window, cx| {
                                            if let Some(projects) =
                                                window.root::<MultiWorkspace>().flatten()
                                            {
                                                let owner =
                                                    projects.read(cx).workspace().downgrade();
                                                let projects = projects.downgrade();
                                                let path = path.clone();
                                                window
                                                    .spawn(cx, async move |cx| {
                                                        add_repository(&projects, path, cx).await
                                                    })
                                                    .detach_and_notify_err(owner, window, cx);
                                            }
                                        }),
                                ),
                        )
                        .into_any_element(),
                );
            }
        }
        let total = plan.steps.len();
        let time_label = if missing == 0 {
            "Plan agent time"
        } else {
            "Loaded agent time"
        };
        let usage_hint = "Planning is included once in the first task. A dash means usage is unavailable. Estimates use your rates.";
        let summary = v_flex()
            .gap_1()
            .p_2()
            .rounded_md()
            .bg(cx.theme().colors().panel_background)
            .child(Label::new(format!("{time_label}  ·  {}", totals.label())).color(Color::Accent))
            .children(
                providers
                    .into_iter()
                    .filter(|(_, _, usage)| !usage.empty())
                    .map(|(_, name, usage)| {
                        Label::new(format!("{name}  ·  {}", usage.label())).size(LabelSize::Small)
                    }),
            )
            .child(
                Label::new(usage_hint)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        v_flex().gap_2().child(Label::new(plan.requirement.clone()))
            .child(h_flex().flex_wrap().gap_3()
                .when(missing == 0, |row| row
                    .child(Self::meter("assignments-done", "assignments done", finished, assignments, cx))
                    .child(Self::meter("plan-merged", "tasks merged", merged, total, cx)))
                .when(missing > 0, |row| row.child(Label::new(format!("{} of {total} tasks loaded. Open missing repositories to see full progress.", total - missing)).color(Color::Warning)))
                .when(automated.len() > 1, |row| {
                    row.child(Button::new("stop-plan-automation", "Stop all automation")
                        .tooltip(Tooltip::text("Stop automatic planning, tests and merges for this plan. Assigned workers and merges in progress keep running."))
                        .on_click(move |_, window, cx| {
                            for task in &automated {
                                task.update(cx, |task, cx| task.stop_automation(window, cx)).log_err();
                            }
                        }))
                })
                .when(!resume.is_empty() && missing == 0, |row| {
                    row.child(Button::new("resume-plan", format!("Resume plan ({})", resume.len()))
                        .style(ButtonStyle::Filled)
                        .tooltip(Tooltip::text("Continue all paused and interrupted tasks. New sessions may incur charges. Failed or stopped agents require Retry."))
                        .on_click(move |_, window, cx| {
                            for task in &resume {
                                task.update(cx, |task, cx| task.resume(window, cx)).notify_app_err(cx);
                            }
                        }))
                }))
            .child(summary)
            .when(merged < total, |body| body.child(Label::new("Select an agent's status to review requests. Open a task to inspect test output, resolve conflicts or merge manually.")
                .color(Color::Muted).size(LabelSize::Small)))
            .children(cards).into_any_element()
    }
}

impl EventEmitter<ItemEvent> for AgentPlan {}

impl Focusable for AgentPlan {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Item for AgentPlan {
    type Event = ItemEvent;
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        "Task Planner".into()
    }
    fn show_toolbar(&self) -> bool {
        false
    }
    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        emit(*event);
    }
}

impl Render for AgentPlan {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(projects) = window.root::<MultiWorkspace>().flatten() else {
            return div()
                .child("Open a project to plan a task")
                .into_any_element();
        };
        let tasks = self.tasks(&projects, cx);
        let mut plans = HashMap::default();
        for task in tasks.values() {
            if let Some(record) = task.read(cx).record()
                && let Some(plan) = &record.plan
                && let Some(id) = plan.id()
            {
                plans
                    .entry(id)
                    .or_insert_with(|| (record.created, plan.clone()));
            }
        }
        let mut plans = plans.into_iter().collect::<Vec<_>>();
        plans.sort_by_key(|(id, (created, _))| std::cmp::Reverse((*created, *id)));
        if self.page == Page::Latest {
            self.page = plans
                .first()
                .map(|(id, _)| Page::Plan(*id))
                .unwrap_or(Page::New);
        }
        let active = projects.read(cx).workspace().downgrade();
        let header = h_flex()
            .gap_2()
            .p_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Label::new("Task Planner").color(Color::Accent))
            .child(div().flex_1())
            .child(
                Button::new(
                    "plan-new",
                    if self.proposal.is_empty() {
                        "New plan"
                    } else {
                        "Draft plan"
                    },
                )
                .toggle_state(self.page == Page::New)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.page = Page::New;
                    cx.notify();
                })),
            )
            .child(
                Button::new("plan-workbench", "Workbench").on_click(move |_, window, cx| {
                    active
                        .update(cx, |workspace, cx| {
                            AgentWorkbench::open(workspace, Some(false), window, cx)
                        })
                        .notify_app_err(cx);
                }),
            );
        let history = h_flex()
            .flex_wrap()
            .gap_1()
            .children(plans.iter().map(|(id, (_, plan))| {
                let id = *id;
                let title =
                    truncate_and_trailoff(plan.requirement.lines().next().unwrap_or_default(), 34);
                Button::new(format!("select-plan-{id}"), title.to_string())
                    .label_size(LabelSize::Small)
                    .toggle_state(self.page == Page::Plan(id))
                    .tooltip(Tooltip::text(plan.requirement.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.page = Page::Plan(id);
                        cx.notify();
                    }))
            }));
        let body = match self.page {
            Page::Plan(id) => plans
                .iter()
                .find(|(key, _)| *key == id)
                .map(|(_, (_, plan))| Self::render_progress(plan, &tasks, cx))
                .unwrap_or_else(|| {
                    Label::new("Reopen one of this plan’s repositories to see progress.")
                        .into_any_element()
                }),
            _ => self.render_composer(projects.read(cx), cx),
        };
        v_flex()
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(header)
            .child(
                v_flex()
                    .id("plan-body")
                    .min_h_0()
                    .flex_1()
                    .overflow_y_scroll()
                    .p_3()
                    .gap_3()
                    .when(!plans.is_empty(), |body| body.child(history))
                    .child(body),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_panel::tests::{setup_visible_panel, setup_workspaces},
        test_support::{active_session_id, open_thread_with_custom_connection, send_message},
    };
    use acp_thread::StubAgentConnection;
    use agent_client_protocol::v1::schema as acp_v1;
    use gpui::{Modifiers, TestAppContext, size};

    #[gpui::test]
    async fn planner_reads_only_the_latest_visible_assistant_reply(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let connection = StubAgentConnection::new().with_agent_id("codex-acp".into());
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        for text in ["stale plan", r#"{"tasks":[]}"#] {
            send_message(&panel, &mut cx);
            let session = active_session_id(&panel, &cx);
            cx.update(|_, cx| {
                connection.send_update(
                    session.clone(),
                    acp_v1::SessionUpdate::AgentThoughtChunk(acp_v1::ContentChunk::new(
                        "unrelated context".into(),
                    )),
                    cx,
                );
                for piece in [text, "\n"] {
                    connection.send_update(
                        session.clone(),
                        acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                            piece.to_owned().into(),
                        )),
                        cx,
                    );
                }
            });
            connection.end_turn(session, acp_v1::StopReason::EndTurn);
            cx.run_until_parked();
            panel.read_with(&cx, |panel, cx| {
                let thread = panel.active_agent_thread(cx).expect("thread");
                assert_eq!(
                    task_plan::reply(thread.read(cx)).expect("reply").trim(),
                    text
                );
            });
        }
    }

    #[gpui::test]
    async fn planner_keeps_draft_and_requires_a_trusted_git_repository(cx: &mut TestAppContext) {
        let (_, workspace, mut cx) = setup_workspaces(cx).await;
        cx.simulate_resize(size(px(1200.), px(850.)));
        workspace.update_in(&mut cx, |workspace, window, cx| {
            AgentPlan::open(workspace, window, cx)
        });
        cx.run_until_parked();
        let view = workspace.read_with(&cx, |workspace, cx| {
            workspace.item_of_type::<AgentPlan>(cx).expect("planner")
        });
        view.update_in(&mut cx, |view, window, cx| {
            view.requirement.update(cx, |field, cx| {
                field.set_text("Implement export", window, cx)
            });
        });
        workspace.update_in(&mut cx, |workspace, window, cx| {
            AgentPlan::open(workspace, window, cx)
        });
        cx.run_until_parked();
        let bounds = cx.debug_bounds("plan-generate").expect("generate plan");
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(&cx, |view, cx| {
            assert_eq!(view.requirement.read(cx).text(cx), "Implement export");
            assert!(view.busy.is_none() && view.conversation.is_none() && view.proposal.is_empty());
        });
        workspace.read_with(&cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<AgentPlan>(cx).count(), 1)
        });
    }
}
