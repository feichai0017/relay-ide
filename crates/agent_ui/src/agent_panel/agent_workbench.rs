use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use git_ui_core::worktree_service::{classify_worktrees, create_worktree_workspace};
use gpui::{
    AppContext as _, AsyncWindowContext, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    PathPromptOptions, Subscription, WeakEntity,
};
use project::{
    AgentId, Project,
    git_store::{GitStoreEvent, Repository, RepositoryEvent},
    trusted_worktrees::TrustedWorktrees,
};
use ui::{Tooltip, prelude::*};
use workspace::{
    MultiWorkspace, OpenMode, PathList, Workspace,
    item::{Item, ItemEvent},
    notifications::{NotifyResultExt as _, NotifyTaskExt as _},
};

use super::{
    AgentPanel, AgentPanelEvent,
    agent_hub::{PROVIDERS, installed_provider, thread_summary},
    agent_plan::AgentPlan,
    agent_task::AgentTask,
    session_diff::SessionDiff,
};
use crate::{
    AgentRegistryPage, ConversationView, NewExternalAgentThread,
    conversation_view::ConversationStatus,
};

pub(super) struct AgentWorkbench {
    focus: FocusHandle,
    inbox: bool,
    subscriptions: HashMap<EntityId, Subscription>,
}

struct ProjectRow {
    workspace: Entity<Workspace>,
    name: String,
    path: String,
    branch: Option<SharedString>,
    linked: bool,
    changes: usize,
    threads: Vec<(Entity<ConversationView>, ConversationStatus)>,
}

impl ProjectRow {
    fn collect(workspace: &Entity<Workspace>, cx: &App) -> Option<Self> {
        let source = workspace.read(cx);
        let project = source.project().read(cx);
        let paths = source.root_paths(cx);
        let threads = source
            .panel::<AgentPanel>(cx)
            .map(|panel| panel.read(cx).hub_threads(false, cx))
            .unwrap_or_default();
        if paths.is_empty() && threads.is_empty() {
            return None;
        }
        let mut name = paths
            .iter()
            .map(|path| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
            })
            .collect::<Vec<_>>()
            .join(", ");
        let path = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let (repositories, _) = classify_worktrees(project, cx);
        let changes = repositories
            .iter()
            .map(|repo| repo.read(cx).status_summary().count)
            .sum();
        let mut linked = false;
        let branch = match repositories.as_slice() {
            [repository] => {
                let repository = repository.read(cx);
                linked = repository.is_linked_worktree();
                if linked
                    && let Some(folder) = repository
                        .work_directory_abs_path
                        .parent()
                        .and_then(Path::file_name)
                {
                    name = format!("{name} / {}", folder.to_string_lossy());
                }
                Some(match &repository.branch {
                    Some(branch) => branch.name().to_owned().into(),
                    None if repository.head_commit.is_some() || linked => "Detached HEAD".into(),
                    None if repository.scan_id == 0 => "Scanning…".into(),
                    None => "No branch".into(),
                })
            }
            [] => None,
            repositories => Some(format!("{} repositories", repositories.len()).into()),
        };
        Some(Self {
            workspace: workspace.clone(),
            name: if name.is_empty() {
                "Untitled".into()
            } else {
                name
            },
            path,
            branch,
            linked,
            changes,
            threads,
        })
    }
}

pub(super) fn source_repository(project: &Project, cx: &App) -> Result<Entity<Repository>> {
    ensure!(
        project.is_local(),
        "New agent worktrees require a local repository"
    );
    ensure!(
        project.visible_worktrees(cx).count() == 1,
        "Add each repository separately to isolate an agent"
    );
    let (repositories, _) = classify_worktrees(project, cx);
    let [repository] = repositories.as_slice() else {
        anyhow::bail!("Open a Git repository to create a worktree");
    };
    ensure!(
        project
            .visible_worktrees(cx)
            .any(|root| root.read(cx).abs_path() == repository.read(cx).work_directory_abs_path),
        "Add the repository root to create an isolated worktree"
    );
    ensure!(
        !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx),
        "Open this project and review its trust settings before starting an agent"
    );
    Ok(repository.clone())
}

pub(super) fn owner_in_window(
    owner: &WeakEntity<Workspace>,
    window: &Window,
    cx: &App,
) -> Result<(Entity<MultiWorkspace>, Entity<Workspace>)> {
    let projects = window
        .root::<MultiWorkspace>()
        .flatten()
        .context("The window was closed")?;
    let workspace = owner.upgrade().context("The project was closed")?;
    ensure!(
        projects
            .read(cx)
            .workspaces()
            .any(|entry| entry == &workspace),
        "This project is no longer in the window"
    );
    Ok((projects, workspace))
}

fn activate(
    owner: &WeakEntity<Workspace>,
    inbox: bool,
    window: &mut Window,
    cx: &mut App,
) -> Result<Entity<Workspace>> {
    let (projects, workspace) = owner_in_window(owner, window, cx)?;
    if projects.read(cx).workspace() != &workspace {
        projects.update(cx, |projects, cx| {
            projects.retain_active_workspace(cx);
            projects.activate(workspace.clone(), None, window, cx);
        });
        workspace.update(cx, |workspace, cx| {
            AgentWorkbench::open(workspace, Some(inbox), window, cx);
        });
    }
    Ok(workspace)
}

pub(super) fn visit_conversation(
    owner: &WeakEntity<Workspace>,
    conversation: &WeakEntity<ConversationView>,
    inbox: bool,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    let (_, workspace) = owner_in_window(owner, window, cx)?;
    let panel = workspace
        .read(cx)
        .panel::<AgentPanel>(cx)
        .context("Agent panel unavailable")?;
    let view = conversation
        .upgrade()
        .context("The conversation was closed")?;
    let thread_id = view.read(cx).parent_id();
    ensure!(
        panel
            .read(cx)
            .hub_threads(false, cx)
            .iter()
            .any(|(candidate, _)| candidate == &view),
        "The conversation has moved or closed"
    );
    activate(owner, inbox, window, cx)?;
    workspace.update(cx, |workspace, cx| {
        workspace.focus_panel::<AgentPanel>(window, cx);
    });
    panel.update(cx, |panel, cx| {
        panel.activate_hub_thread(thread_id, window, cx);
    });
    Ok(())
}

pub(super) fn review(
    owner: &WeakEntity<Workspace>,
    conversation: &WeakEntity<ConversationView>,
    label: SharedString,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    let (projects, source) = owner_in_window(owner, window, cx)?;
    let view = conversation
        .upgrade()
        .context("The conversation was closed")?;
    let thread = view
        .read(cx)
        .root_thread(cx)
        .context("The agent is not connected")?;
    ensure!(
        thread.read(cx).project() == source.read(cx).project(),
        "The conversation changed projects"
    );
    let active = projects.read(cx).workspace().clone();
    active.update(cx, |workspace, cx| {
        SessionDiff::open_for_project(workspace, owner.clone(), thread, label, window, cx);
    });
    Ok(())
}

pub(super) async fn add_repository(
    projects: &WeakEntity<MultiWorkspace>,
    path: PathBuf,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let fs = cx.update(|_, cx| <dyn fs::Fs>::global(cx))?;
    let path = fs.canonicalize(&path).await?;
    let paths = PathList::new(&[path]);
    let task = projects.update_in(cx, |projects, window, cx| {
        projects.retain_active_workspace(cx);
        if projects.workspace_for_paths(&paths, None, cx).is_some() {
            return None;
        }
        Some(projects.find_or_create_local_workspace(
            paths,
            None,
            None,
            OpenMode::Add,
            None,
            window,
            cx,
        ))
    })?;
    if let Some(task) = task {
        let workspace = task.await?;
        let panels = workspace.update(cx, |workspace, _| workspace.take_panels_task());
        if let Some(panels) = panels {
            panels.await?;
        }
        workspace
            .update(cx, |workspace, cx| {
                workspace.project().read(cx).wait_for_initial_scan(cx)
            })
            .await;
        projects.update(cx, |projects, cx| {
            projects.serialize(cx);
            cx.notify();
        })?;
    }
    Ok(())
}

pub(super) async fn create_isolated_workspace(
    source: WeakEntity<Workspace>,
    provider: &'static str,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<Workspace>> {
    let (creation, common_directory, original_path) = cx.update(|window, cx| {
        let (projects, workspace) = owner_in_window(&source, window, cx)?;
        let repository = source_repository(workspace.read(cx).project().read(cx), cx)?;
        let repository = repository.read(cx);
        let common_directory = repository.common_dir_abs_path.clone();
        let original_path = repository.work_directory_abs_path.clone();
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let action = zed_actions::CreateWorktree {
            worktree_name: Some(format!(
                "relay-{}-{suffix:.8}",
                provider.trim_end_matches("-acp")
            )),
            branch_target: zed_actions::NewWorktreeBranchTarget::CurrentBranch,
        };
        projects.update(cx, |projects, cx| projects.retain_active_workspace(cx));
        let creation = workspace.update(cx, |workspace, cx| {
            create_worktree_workspace(workspace, &action, window, None, cx)
        });
        anyhow::Ok((creation, common_directory, original_path))
    })??;
    let created = creation.await?.workspace;
    created.read_with(cx, |workspace, cx| {
        let repository = source_repository(workspace.project().read(cx), cx)?;
        let repository = repository.read(cx);
        ensure!(
            repository.is_linked_worktree()
                && repository.common_dir_abs_path == common_directory
                && repository.work_directory_abs_path != original_path,
            "Could not verify the new Git worktree. No agent was started."
        );
        anyhow::Ok(())
    })?;
    Ok(created)
}

fn start_agent(
    source: WeakEntity<Workspace>,
    provider: &'static str,
    agent: AgentId,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(projects) = window.root::<MultiWorkspace>().flatten() else {
        return;
    };
    let current = projects.read(cx).workspace().downgrade();
    window
        .spawn(cx, async move |cx| {
            let target = create_isolated_workspace(source, provider, cx).await?;
            cx.update(|window, cx| {
                let panel = target
                    .read(cx)
                    .panel::<AgentPanel>(cx)
                    .context("Worktree opened without an agent panel")?;
                let project = target.read(cx).project().read(cx);
                ensure!(
                    project
                        .agent_server_store()
                        .read(cx)
                        .external_agents()
                        .any(|id| id == &agent),
                    "The selected agent is not configured for this worktree"
                );
                let workspace = activate(&target.downgrade(), false, window, cx)?;
                panel.update(cx, |panel, cx| {
                    panel.new_external_agent_thread(&NewExternalAgentThread { agent }, window, cx);
                });
                workspace.update(cx, |workspace, cx| {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                });
                anyhow::Ok(())
            })?
        })
        .detach_and_notify_err(current, window, cx);
}

impl AgentWorkbench {
    pub(super) fn open(
        workspace: &mut Workspace,
        inbox: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing = workspace.items_of_type::<Self>(cx).next();
        if let Some(view) = existing {
            if let Some(inbox) = inbox {
                view.update(cx, |view, cx| {
                    view.inbox = inbox;
                    cx.notify();
                });
            }
            workspace.activate_item(&view, true, true, window, cx);
        } else {
            let view = cx.new(|cx| Self {
                focus: cx.focus_handle(),
                inbox: inbox.unwrap_or_default(),
                subscriptions: HashMap::default(),
            });
            workspace.add_item_to_center(Box::new(view), window, cx);
        }
    }

    fn track_updates(&mut self, rows: &[ProjectRow], cx: &mut Context<Self>) {
        // Inactive workspaces don't render their panels, and an empty Inbox has no visible threads.
        let mut previous = std::mem::take(&mut self.subscriptions);
        let mut track = |id, subscribe: &mut dyn FnMut() -> Subscription| {
            let subscription = previous.remove(&id).unwrap_or_else(subscribe);
            self.subscriptions.insert(id, subscription);
        };
        for row in rows {
            if let Some(panel) = row.workspace.read(cx).panel::<AgentPanel>(cx) {
                track(panel.entity_id(), &mut || {
                    cx.subscribe(&panel, |_, _, _: &AgentPanelEvent, cx| cx.notify())
                });
                let tasks = panel.read(cx).relay_tasks.clone();
                for task in &tasks {
                    track(task.entity_id(), &mut || {
                        cx.observe(task, |_, _, cx| cx.notify())
                    });
                }
            }
            for (conversation, _) in &row.threads {
                track(conversation.entity_id(), &mut || {
                    cx.observe(conversation, |_, _, cx| cx.notify())
                });
            }
            let store = row
                .workspace
                .read(cx)
                .project()
                .read(cx)
                .git_store()
                .clone();
            track(store.entity_id(), &mut || {
                cx.subscribe(&store, |_, _, event, cx| {
                    if matches!(
                        event,
                        GitStoreEvent::RepositoryAdded
                            | GitStoreEvent::RepositoryRemoved(_)
                            | GitStoreEvent::RepositoryUpdated(
                                _,
                                RepositoryEvent::HeadChanged
                                    | RepositoryEvent::StatusesChanged
                                    | RepositoryEvent::BranchListChanged,
                                _,
                            )
                    ) {
                        cx.notify();
                    }
                })
            });
        }
    }

    fn add_repositories(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(projects) = window.root::<MultiWorkspace>().flatten() else {
            return;
        };
        let owner = projects.read(cx).workspace().downgrade();
        let projects = projects.downgrade();
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add repositories".into()),
        });
        window
            .spawn(cx, async move |cx| {
                if let Some(paths) = paths.await?? {
                    let mut failures = Vec::new();
                    for path in paths {
                        if let Err(error) = add_repository(&projects, path.clone(), cx).await {
                            failures.push(format!("{} — {error:#}", path.display()));
                        }
                    }
                    ensure!(
                        failures.is_empty(),
                        "Could not open projects\n{}",
                        failures.join("\n")
                    );
                }
                anyhow::Ok(())
            })
            .detach_and_notify_err(owner, window, cx);
    }

    fn render_launchers(&self, row: &ProjectRow, cx: &App) -> AnyElement {
        let workspace = row.workspace.read(cx);
        let project = workspace.project().read(cx);
        let hint = |message: String| {
            Label::new(message)
                .color(Color::Muted)
                .size(LabelSize::Small)
                .into_any_element()
        };
        if let Some(label) = &workspace.active_worktree_creation().label {
            return hint(format!("Creating {label}…"));
        }
        let repository = match source_repository(project, cx) {
            Ok(repository) => repository,
            Err(error) => return hint(error.to_string()),
        };
        let has_branch = repository.read(cx).branch.is_some();
        let servers = project.agent_server_store().read(cx);
        let owner = row.workspace.downgrade();
        let id = row.workspace.entity_id();
        h_flex().flex_wrap().gap_1()
            .child(
                Button::new(format!("new-task-{id}"), "New task")
                    .label_size(LabelSize::Small)
                    .color(Color::Accent)
                    .disabled(!has_branch)
                    .when(!has_branch, |button| {
                        button.tooltip(Tooltip::text("Select a local branch to receive the merged task"))
                    })
                    .on_click(move |_, window, cx| {
                        if let Some(workspace) = activate(&owner, false, window, cx).notify_app_err(cx) {
                            workspace.update(cx, |workspace, cx| AgentTask::open(workspace, true, window, cx));
                        }
                    }),
            )
            .child(Label::new("New worktree").size(LabelSize::Small).color(Color::Muted))
            .children(PROVIDERS.map(|(provider, name)| {
                let id = format!("worktree-{}-{provider}", row.workspace.entity_id());
                let owner = row.workspace.downgrade();
                let button = Button::new(id, name).label_size(LabelSize::Small);
                if let Some(agent) = installed_provider(servers.external_agents(), provider, name) {
                    button
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(format!("Start {name} in a fresh worktree at HEAD. Uncommitted changes stay here.")))
                        .on_click(move |_, window, cx| {
                            start_agent(owner.clone(), provider, agent.clone(), window, cx);
                        })
                } else {
                    button
                        .start_icon(Icon::new(IconName::Download).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(format!("Find {name} in the ACP Registry")))
                        .on_click(move |_, window, cx| {
                            if let Some(workspace) = activate(&owner, false, window, cx).notify_app_err(cx) {
                                workspace.update(cx, |workspace, cx| {
                                    AgentRegistryPage::open(workspace, Some(provider), window, cx);
                                });
                            }
                        })
                }
            })).into_any_element()
    }

    fn render_thread(
        &self,
        row: &ProjectRow,
        conversation: &Entity<ConversationView>,
        status: ConversationStatus,
        cx: &App,
    ) -> impl IntoElement {
        let (agent, title, preview) = thread_summary(conversation.read(cx), cx);
        let (state, color) = status.label();
        let inbox = self.inbox;
        let owner = row.workspace.downgrade();
        let view = conversation.downgrade();
        let id = conversation.entity_id();
        let label = format!("{} · {agent}", row.name);
        let summary = v_flex()
            .id(format!("workbench-conversation-{id}"))
            .debug_selector(move || format!("workbench-conversation-{id}"))
            .flex_1()
            .min_w_0()
            .cursor_pointer()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Label::new(agent)
                            .size(LabelSize::Small)
                            .color(Color::Accent),
                    )
                    .child(div().flex_1().min_w_0().child(Label::new(title).truncate())),
            )
            .when_some(preview, |element, preview| {
                element.child(
                    Label::new(preview)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
            })
            .on_click({
                let owner = owner.clone();
                let view = view.clone();
                move |_, window, cx| {
                    visit_conversation(&owner, &view, inbox, window, cx).notify_app_err(cx);
                }
            });
        h_flex()
            .px_2()
            .py_1p5()
            .gap_1()
            .flex_none()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .hover(|element| element.bg(cx.theme().colors().element_hover))
            .child(summary)
            .child(
                Button::new(format!("workbench-status-{id}"), state)
                    .label_size(LabelSize::Small)
                    .color(color)
                    .tooltip(Tooltip::text(
                        "Go to this conversation and inspect the full request",
                    ))
                    .on_click({
                        let owner = owner.clone();
                        let view = view.clone();
                        move |_, window, cx| {
                            visit_conversation(&owner, &view, inbox, window, cx).notify_app_err(cx);
                        }
                    }),
            )
            .when(conversation.read(cx).root_thread(cx).is_some(), |element| {
                element.child(
                    div()
                        .debug_selector(move || format!("workbench-diff-{id}"))
                        .child(
                            Button::new(format!("review-session-{id}"), "Diff")
                                .label_size(LabelSize::Small)
                                .tooltip(Tooltip::text(
                                    "Review this session here, alongside other repositories",
                                ))
                                .on_click(move |_, window, cx| {
                                    review(&owner, &view, label.clone().into(), window, cx)
                                        .notify_app_err(cx);
                                }),
                        ),
                )
            })
    }

    fn render_project(&self, row: &ProjectRow, active: bool, cx: &App) -> impl IntoElement {
        let owner = row.workspace.downgrade();
        let id = row.workspace.entity_id();
        let inbox = self.inbox;
        let icon = if row.linked {
            IconName::GitWorktree
        } else {
            IconName::Folder
        };
        let changes = row.changes;
        let header = h_flex()
            .debug_selector(move || format!("workbench-changes-{id}-{changes}"))
            .gap_1()
            .child(Icon::new(icon).size(IconSize::Small).color(if active {
                Color::Accent
            } else {
                Color::Muted
            }))
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(row.name.clone())
                        .color(if active {
                            Color::Accent
                        } else {
                            Color::Default
                        })
                        .truncate(),
                ),
            )
            .when(row.branch.is_some(), |header| {
                let owner = owner.clone();
                let button = Button::new(
                    format!("git-diff-{id}"),
                    format!("Git diff ({})", row.changes),
                )
                .label_size(LabelSize::Small)
                .tooltip(Tooltip::text(
                    "Review uncommitted Git changes in this project",
                ))
                .on_click(move |_, window, cx| {
                    if let Some(workspace) = activate(&owner, inbox, window, cx).notify_app_err(cx)
                    {
                        workspace
                            .update(cx, |workspace, cx| {
                                git_ui_core::open_project_diff(workspace, window, cx)
                            })
                            .notify_app_err(cx);
                    }
                });
                header.child(
                    div()
                        .debug_selector(move || format!("workbench-git-diff-{id}"))
                        .child(button),
                )
            })
            .child(
                Button::new(
                    format!("open-project-{id}"),
                    if active { "Current" } else { "Open" },
                )
                .disabled(active)
                .label_size(LabelSize::Small)
                .on_click(move |_, window, cx| {
                    activate(&owner, inbox, window, cx).notify_app_err(cx);
                }),
            );
        let details = h_flex()
            .gap_2()
            .when_some(row.branch.clone(), |details, branch| {
                details
                    .child(
                        Icon::new(IconName::GitBranch)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(branch)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
            })
            .child(
                div()
                    .id(format!("project-path-{id}"))
                    .flex_1()
                    .min_w_0()
                    .child(
                        Label::new(row.path.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .tooltip(Tooltip::text(row.path.clone())),
            );
        v_flex()
            .flex_none()
            .min_w_0()
            .border_1()
            .rounded_md()
            .border_color(if active {
                cx.theme().colors().border_focused
            } else {
                cx.theme().colors().border
            })
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .bg(cx.theme().colors().panel_background)
                    .child(header)
                    .child(details)
                    .when(!inbox, |project| {
                        let tasks = row
                            .workspace
                            .read(cx)
                            .panel::<AgentPanel>(cx)
                            .map(|panel| panel.read(cx).relay_tasks.clone())
                            .unwrap_or_default();
                        project.child(self.render_launchers(row, cx)).children(
                            tasks.into_iter().map(|task| {
                                let owner = row.workspace.downgrade();
                                Button::new(
                                    format!("task-{}", task.entity_id()),
                                    task.read(cx).summary(cx),
                                )
                                .label_size(LabelSize::Small)
                                .on_click(move |_, window, cx| {
                                    if let Some(workspace) =
                                        activate(&owner, false, window, cx).notify_app_err(cx)
                                    {
                                        workspace.update(cx, |workspace, cx| {
                                            AgentTask::show(workspace, task.clone(), window, cx);
                                        });
                                    }
                                })
                            }),
                        )
                    }),
            )
            .children(
                row.threads
                    .iter()
                    .filter(|(_, status)| !inbox || status.needs_input())
                    .map(|(conversation, status)| {
                        self.render_thread(row, conversation, *status, cx)
                    }),
            )
    }
}

impl EventEmitter<ItemEvent> for AgentWorkbench {}

impl Focusable for AgentWorkbench {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Item for AgentWorkbench {
    type Event = ItemEvent;

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        "Agent Workbench".into()
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        emit(*event);
    }
}

impl Render for AgentWorkbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(projects) = window.root::<MultiWorkspace>().flatten() else {
            return div().child("Open a project window to use Agent Workbench");
        };
        let projects = projects.read(cx);
        let active = projects.workspace().entity_id();
        let mut rows = projects
            .workspaces()
            .filter_map(|workspace| ProjectRow::collect(workspace, cx))
            .collect::<Vec<_>>();
        self.track_updates(&rows, cx);
        rows.sort_by_key(|row| !row.threads.iter().any(|(_, status)| status.needs_input()));
        let waiting = rows
            .iter()
            .flat_map(|row| &row.threads)
            .filter(|(_, status)| status.needs_input())
            .count();
        let running = rows
            .iter()
            .flat_map(|row| &row.threads)
            .filter(|(_, status)| *status == ConversationStatus::Running)
            .count();
        let header = h_flex()
            .flex_wrap()
            .p_2()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Button::new("all-projects", format!("All ({})", rows.len()))
                    .toggle_state(!self.inbox)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.inbox = false;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .debug_selector(|| "workbench-inbox".to_string())
                    .child(
                        Button::new("workbench-inbox", format!("Inbox ({waiting})"))
                            .toggle_state(self.inbox)
                            .color(if waiting > 0 {
                                Color::Warning
                            } else {
                                Color::Default
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.inbox = true;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(format!("{running} running"))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .child(
                Button::new("task-planner", "Task Planner")
                    .color(Color::Accent)
                    .on_click(|_, window, cx| AgentPlan::open_here(None, window, cx)),
            )
            .child(
                Button::new("add-repository", "Add repository")
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::XSmall))
                    .on_click(cx.listener(|this, _, window, cx| this.add_repositories(window, cx))),
            );
        let body = v_flex()
            .id("workbench-projects")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap_3()
            .p_3()
            .when(self.inbox && waiting == 0, |body| {
                body.child(Label::new("No requests waiting in this window").color(Color::Muted))
            })
            .when(!self.inbox && rows.is_empty(), |body| {
                body.child(
                    Label::new("Add a local Git repository to start an agent in its own worktree.")
                        .color(Color::Muted),
                )
            })
            .children(
                rows.iter()
                    .filter(|row| {
                        !self.inbox || row.threads.iter().any(|(_, status)| status.needs_input())
                    })
                    .map(|row| self.render_project(row, active == row.workspace.entity_id(), cx)),
            );
        v_flex()
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(header)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_panel::tests::setup_workspaces,
        test_support::{init_test, open_thread_with_custom_connection, send_message},
    };
    use acp_thread::StubAgentConnection;
    use agent_client_protocol::v2::schema as acp;
    use gpui::{Modifiers, TestAppContext, VisualTestContext, size};
    use project::FakeFs;
    use serde_json::json;

    #[track_caller]
    fn click(selector: String, cx: &mut VisualTestContext) {
        let bounds = cx
            .debug_bounds(selector.leak())
            .expect("visible workbench control");
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
    }

    fn connect(
        workspace: &Entity<Workspace>,
        provider: &'static str,
        cx: &mut VisualTestContext,
    ) -> (Entity<ConversationView>, StubAgentConnection) {
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let connection = StubAgentConnection::new().with_agent_id(provider.into());
        open_thread_with_custom_connection(&panel, connection.clone(), cx);
        send_message(&panel, cx);
        let view = panel.read_with(cx, |panel, _| {
            panel
                .active_conversation_view()
                .expect("connected conversation")
                .clone()
        });
        (view, connection)
    }

    fn show(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        workspace.update_in(cx, |workspace, window, cx| {
            AgentWorkbench::open(workspace, None, window, cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn inbox_routes_matching_requests_to_the_owning_repository(cx: &mut TestAppContext) {
        let (first, second, mut cx) = setup_workspaces(cx).await;
        cx.simulate_resize(size(px(1600.), px(1000.)));
        let conversations = [(&first, "codex-acp"), (&second, "claude-acp")]
            .map(|(workspace, provider)| connect(workspace, provider, &mut cx).0);
        show(&second, &mut cx);
        click("workbench-inbox".into(), &mut cx);
        let [
            (first_view, first_request, first_response),
            (second_view, second_request, second_response),
        ] = conversations.map(|view| {
            let thread = view.read_with(&cx, |view, cx| view.root_thread(cx).expect("thread"));
            let (request, response) = thread.update(&mut cx, |thread, cx| {
                thread
                    .request_permission(
                        acp::RequestPermissionRequest::new(
                            thread.session_id().clone(),
                            "Run tests",
                            vec![
                                acp::PermissionOption::new(
                                    "once",
                                    "Allow once",
                                    acp::PermissionOptionKind::AllowOnce,
                                ),
                                acp::PermissionOption::new(
                                    "reject",
                                    "Deny",
                                    acp::PermissionOptionKind::RejectOnce,
                                ),
                            ],
                        ),
                        cx,
                    )
                    .expect("request")
            });
            cx.run_until_parked();
            (view, request, response)
        });
        let first_row = format!("workbench-conversation-{}", first_view.entity_id());
        let second_row = format!("workbench-conversation-{}", second_view.entity_id());
        click(first_row.clone(), &mut cx);
        cx.update(|window, cx| {
            let projects = window.root::<MultiWorkspace>().flatten().expect("window");
            assert_eq!(projects.read(cx).workspace(), &first);
            assert!(
                first
                    .read(cx)
                    .items_of_type::<AgentWorkbench>(cx)
                    .any(|view| view.read(cx).inbox)
            );
        });
        click(
            format!("generic-permission-option-{first_request:?}-reject"),
            &mut cx,
        );
        assert_eq!(
            first_response.await,
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new("reject"))
        );
        assert!(cx.debug_bounds(first_row.leak()).is_none());
        second_view.read_with(&cx, |view, cx| {
            assert_eq!(view.status(cx), ConversationStatus::Approval)
        });
        click(second_row, &mut cx);
        click(
            format!("generic-permission-option-{second_request:?}-once"),
            &mut cx,
        );
        assert_eq!(
            second_response.await,
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new("once"))
        );
    }

    #[gpui::test]
    async fn cross_project_review_restores_only_the_source_buffer(cx: &mut TestAppContext) {
        let (first, second, mut cx) = setup_workspaces(cx).await;
        cx.simulate_resize(size(px(1600.), px(1000.)));
        let mut conversations = Vec::new();
        let mut buffers = Vec::new();
        for (workspace, path) in [
            (&first, "/project_a/file.txt"),
            (&second, "/project_b/file.txt"),
        ] {
            let (conversation, connection) = connect(workspace, "antigravity-acp", &mut cx);
            let thread =
                conversation.read_with(&cx, |view, cx| view.root_thread(cx).expect("thread"));
            thread
                .update(&mut cx, |thread, cx| {
                    thread.write_text_file(path.into(), "same result\n".into(), cx)
                })
                .await
                .expect("write file");
            connection.end_turn(
                thread.read_with(&cx, |thread, _| thread.session_id().clone()),
                agent_client_protocol::v1::schema::StopReason::EndTurn,
            );
            cx.run_until_parked();
            let buffer = workspace
                .update(&mut cx, |workspace, cx| {
                    workspace.project().update(cx, |project, cx| {
                        let target = project.find_project_path(path, cx).expect("file");
                        project.open_buffer(target, cx)
                    })
                })
                .await
                .expect("buffer");
            buffers.push(buffer);
            conversations.push(conversation);
        }
        for conversation in conversations.iter().rev() {
            show(&second, &mut cx);
            click(
                format!("workbench-diff-{}", conversation.entity_id()),
                &mut cx,
            );
        }
        cx.update(|window, cx| {
            let projects = window.root::<MultiWorkspace>().flatten().expect("window");
            assert_eq!(projects.read(cx).workspace(), &second);
            assert_eq!(second.read(cx).items_of_type::<SessionDiff>(cx).count(), 2);
        });
        click("restore-file".into(), &mut cx);
        cx.simulate_prompt_answer("Restore");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let projects = window.root::<MultiWorkspace>().flatten().expect("window");
            assert_eq!(projects.read(cx).workspace(), &first);
            assert_eq!(buffers.first().expect("first").read(cx).text(), "");
            assert_eq!(
                buffers.last().expect("second").read(cx).text(),
                "same result\n"
            );
        });
    }

    async fn setup_repositories(
        cx: &mut TestAppContext,
    ) -> (
        Entity<MultiWorkspace>,
        Entity<Workspace>,
        Entity<Workspace>,
        Entity<Workspace>,
        &mut VisualTestContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree(
            "/repos",
            json!({
                "first": {".git": {}, "main.rs": "first"},
                "second": {".git": {}, "app.py": "second"},
                "plain": {"notes": "no repo"},
            }),
        )
        .await;
        fs.insert_symlink("/repos/alias", "/repos/second".into())
            .await;
        let project = Project::test(fs.clone(), [Path::new("/repos/first")], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let (projects, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let first = projects.read_with(cx, |projects, _| projects.workspace().clone());
        for path in [
            "/repos/second",
            "/repos/alias",
            "/repos/second",
            "/repos/plain",
        ] {
            let projects = projects.downgrade();
            cx.update(|window, cx| {
                window.spawn(cx, async move |cx| {
                    add_repository(&projects, path.into(), cx).await
                })
            })
            .await
            .expect("add project");
            cx.run_until_parked();
        }
        let (second, plain) = projects.read_with(cx, |projects, cx| {
            assert_eq!(projects.workspaces().count(), 3);
            assert_eq!(projects.workspace(), &first);
            let get = |path: &str| {
                projects
                    .workspace_for_paths(&PathList::new(&[PathBuf::from(path)]), None, cx)
                    .expect("project")
            };
            (get("/repos/second"), get("/repos/plain"))
        });
        (projects, first, second, plain, cx)
    }

    #[gpui::test]
    async fn git_changes_refresh_in_the_background_project(cx: &mut TestAppContext) {
        let (projects, first, second, _, cx) = setup_repositories(cx).await;
        cx.simulate_resize(size(px(1600.), px(1000.)));
        let fs = cx.update(|_, cx| <dyn fs::Fs>::global(cx).as_fake());
        let directory = Path::new("/repos/second/.git");
        fs.set_status_for_repo(directory, &[]);
        show(&first, cx);
        let id = second.entity_id();
        let clean = format!("workbench-changes-{id}-0").leak();
        let modified = format!("workbench-changes-{id}-1").leak();
        assert!(cx.debug_bounds(clean).is_some());
        fs.set_status_for_repo(
            directory,
            &[("app.py", git::status::StatusCode::Modified.worktree())],
        );
        cx.run_until_parked();
        assert!(cx.debug_bounds(modified).is_some());
        fs.set_status_for_repo(directory, &[]);
        cx.run_until_parked();
        assert!(cx.debug_bounds(clean).is_some());
        projects.read_with(cx, |projects, _| assert_eq!(projects.workspace(), &first));
    }

    #[gpui::test]
    async fn git_diff_opens_in_the_selected_workspace_on_the_first_click(cx: &mut TestAppContext) {
        let (projects, first, second, _, cx) = setup_repositories(cx).await;
        cx.simulate_resize(size(px(1600.), px(1000.)));
        let opened = std::rc::Rc::new(std::cell::Cell::new(None));
        cx.update(|_, cx| {
            let opened = opened.clone();
            git_ui_core::set_project_diff_opener(
                move |_, _, cx| opened.set(Some(cx.entity_id())),
                cx,
            );
        });
        show(&first, cx);
        for target in [&second, &first, &first] {
            let id = target.entity_id();
            click(format!("workbench-git-diff-{id}"), cx);
            assert_eq!(opened.take(), Some(id));
            projects.read_with(cx, |projects, _| assert_eq!(projects.workspace(), target));
        }
    }

    #[gpui::test]
    async fn add_repositories_and_create_distinct_worktrees_per_agent(cx: &mut TestAppContext) {
        let (projects, first, second, plain, cx) = setup_repositories(cx).await;
        let mut paths = std::collections::HashSet::new();
        for (index, (provider, _)) in PROVIDERS.into_iter().enumerate() {
            let source = if index == 2 { &second } else { &first };
            let owner = source.downgrade();
            let created = cx
                .update(|window, cx| {
                    window.spawn(cx, async move |cx| {
                        create_isolated_workspace(owner, provider, cx).await
                    })
                })
                .await
                .expect("linked agent worktree");
            cx.run_until_parked();
            let root = created.read_with(cx, |target, cx| {
                assert_ne!(target.project(), source.read(cx).project());
                let row = ProjectRow::collect(&created, cx).expect("worktree row");
                assert!(row.linked && row.name.contains(provider.trim_end_matches("-acp")));
                target.root_paths(cx).first().expect("root").clone()
            });
            assert!(paths.insert(root));
        }
        let plain = plain.downgrade();
        let error = cx
            .update(|window, cx| {
                window.spawn(cx, async move |cx| {
                    create_isolated_workspace(plain, "codex-acp", cx).await
                })
            })
            .await;
        assert!(error.is_err());
        projects.read_with(cx, |projects, _| {
            assert_eq!(projects.workspace(), &first);
            assert_eq!(projects.workspaces().count(), 6);
        });
    }
}
