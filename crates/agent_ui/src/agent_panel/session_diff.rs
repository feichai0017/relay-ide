use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use acp_thread::{
    AcpThread, AcpThreadEvent, AgentThreadEntry, ThreadStatus, ToolCallContent, ToolCallStatus,
};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, ensure};
use editor::{Editor, RowHighlightOptions};
use gpui::{
    AppContext as _, AsyncWindowContext, Entity, EventEmitter, FocusHandle, Focusable, PromptLevel,
    Subscription, Task, WeakEntity,
};
use itertools::Itertools as _;
use language::Buffer;
use multi_buffer::MultiBufferOffset;
use project::{Project, ProjectPath};
use text::LineEnding;
use ui::{Tooltip, prelude::*};
use util::{ResultExt as _, truncate_and_trailoff};
use workspace::{
    MultiWorkspace, Workspace,
    item::{Item, ItemEvent},
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileEdit {
    path: PathBuf,
    before: Option<Arc<str>>,
    after: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Change {
    File(FileEdit),
    Patch { label: String, text: Arc<str> },
}

impl Change {
    fn label(&self) -> String {
        match self {
            Self::File(edit) => edit.path.to_string_lossy().into_owned(),
            Self::Patch { label, .. } => label.clone(),
        }
    }

    fn preview(&self) -> String {
        match self {
            Self::File(edit) => {
                let before = edit.before.as_deref().unwrap_or_default();
                let mut patch = language::unified_diff(before, &edit.after);
                if edit.before.is_none() && edit.after.is_empty() {
                    return "Created an empty file".into();
                }
                if !before.is_empty()
                    && !edit.after.is_empty()
                    && before.ends_with('\n') != edit.after.ends_with('\n')
                {
                    patch.push_str(if edit.after.ends_with('\n') {
                        "\\ Final newline added\n"
                    } else {
                        "\\ Final newline removed\n"
                    });
                }
                patch
            }
            Self::Patch { text, .. } => text.to_string(),
        }
    }

    fn reversible_edit(&self) -> Option<&FileEdit> {
        match self {
            Self::File(edit) if edit.before.is_some() => Some(edit),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Turn {
    prompt: String,
    changes: Vec<Change>,
}

#[derive(Default)]
struct History {
    turns: Vec<Turn>,
    session: Vec<Change>,
}

fn combine(changes: impl IntoIterator<Item = Change>) -> Vec<Change> {
    let mut combined: Vec<Change> = Vec::new();
    let mut last = HashMap::<PathBuf, usize>::new();
    for change in changes {
        if let Change::File(edit) = &change {
            // A gap can be a user or another session editing the same file.
            if let Some(Change::File(previous)) = last
                .get(&edit.path)
                .and_then(|index| combined.get_mut(*index))
            {
                // An adapter can both write via ACP and report that write as a tool diff.
                if previous == edit {
                    continue;
                }
                if edit.before.as_ref() == Some(&previous.after) {
                    previous.after = edit.after.clone();
                    continue;
                }
            }
            last.insert(edit.path.clone(), combined.len());
        } else {
            last.clear();
        }
        combined.push(change);
    }
    combined.retain(
        |change| !matches!(change, Change::File(edit) if edit.before.as_ref() == Some(&edit.after)),
    );
    combined
}

impl History {
    fn collect(thread: &AcpThread, cx: &App) -> Self {
        let mut turns = Vec::<Turn>::new();
        let mut initial = Turn {
            prompt: "Before the first message".into(),
            ..Default::default()
        };
        let mut writes = thread.file_edits().iter().peekable();
        for index in 0..=thread.entries().len() {
            while let Some(edit) = writes.next_if(|edit| edit.entry_count == index) {
                let turn = turns.last_mut().unwrap_or(&mut initial);
                turn.changes.push(Change::File(FileEdit {
                    path: edit.path.clone(),
                    before: edit.before.as_ref().map(|text| text.to_string().into()),
                    after: edit.after.to_string().into(),
                }));
            }
            match thread.entries().get(index) {
                Some(AgentThreadEntry::UserMessage(message)) => {
                    let prompt = message
                        .content
                        .source_blocks()
                        .iter()
                        .find_map(|block| match block {
                            acp::ContentBlock::Text(text) => text.text.trim().lines().next(),
                            _ => None,
                        })
                        .unwrap_or("User message");
                    turns.push(Turn {
                        prompt: truncate_and_trailoff(prompt, 120),
                        changes: Vec::new(),
                    });
                }
                Some(AgentThreadEntry::ToolCall(tool))
                    if tool.status() == ToolCallStatus::Completed =>
                {
                    for content in tool.content() {
                        let change = match content {
                            ToolCallContent::Diff(diff)
                            | ToolCallContent::LegacyDiff { diff, .. } => {
                                let diff = diff.read(cx);
                                let Some(path) = diff.file_path(cx).map(PathBuf::from) else {
                                    continue;
                                };
                                let Some((before, after)) = diff.finalized_text() else {
                                    continue;
                                };
                                Change::File(FileEdit {
                                    path,
                                    before: before.map(LineEnding::normalize_arc),
                                    after: LineEnding::normalize_arc(after.into()),
                                })
                            }
                            ToolCallContent::DiffPatch { source, .. } => {
                                let label = source
                                    .changes
                                    .iter()
                                    .map(acp_thread::diff_change_label)
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                let text = source
                                    .patch
                                    .as_ref()
                                    .map(|patch| patch.text.as_str())
                                    .unwrap_or(
                                        "This agent reported file changes without a text patch.",
                                    );
                                Change::Patch {
                                    label: if label.is_empty() {
                                        "Agent patch".into()
                                    } else {
                                        label
                                    },
                                    text: text.into(),
                                }
                            }
                            _ => continue,
                        };
                        turns
                            .last_mut()
                            .unwrap_or(&mut initial)
                            .changes
                            .push(change);
                    }
                }
                _ => {}
            }
        }
        if !initial.changes.is_empty() {
            turns.insert(0, initial);
        }
        for turn in &mut turns {
            turn.changes = combine(std::mem::take(&mut turn.changes));
        }
        let session = combine(turns.iter().flat_map(|turn| turn.changes.iter().cloned()));
        Self { turns, session }
    }

    fn changes(&self, selected: Option<usize>) -> &[Change] {
        selected
            .and_then(|index| self.turns.get(index))
            .map(|turn| turn.changes.as_slice())
            .unwrap_or(&self.session)
    }
}

fn restore_target(project: &Project, path: &Path, cx: &App) -> Result<(ProjectPath, PathBuf)> {
    ensure!(
        project.is_local(),
        "Restore is available in local projects only"
    );
    ensure!(
        !path
            .components()
            .any(|component| component == Component::ParentDir),
        "Invalid file path"
    );
    ensure!(
        path.is_absolute() || project.visible_worktrees(cx).count() == 1,
        "A relative path is ambiguous in a project with multiple roots"
    );
    let target = project
        .find_project_path(path, cx)
        .context("File is outside this project")?;
    let worktree = project
        .worktree_for_id(target.worktree_id, cx)
        .context("Project folder closed")?;
    let worktree = worktree.read(cx);
    let entry = worktree
        .entry_for_path(&target.path)
        .context("File no longer exists")?;
    ensure!(
        entry.is_file() && !entry.is_external && !entry.is_fifo && entry.canonical_path.is_none(),
        "Only regular project files can be restored"
    );
    let absolute = project
        .absolute_path(&target, cx)
        .context("Missing file path")?;
    Ok((target, absolute))
}

struct RestoreTarget {
    buffer: Entity<Buffer>,
    path: PathBuf,
    before: Arc<str>,
    after: Arc<str>,
}

fn validate_buffer(buffer: &Buffer, path: &Path, expected: &str, cx: &App) -> Result<()> {
    let file = buffer.file().context("No file backing this editor")?;
    ensure!(
        file.disk_state().exists()
            && file
                .as_local()
                .is_some_and(|local| local.abs_path(cx) == path),
        "The file was moved or deleted"
    );
    ensure!(
        !buffer.read_only() && !buffer.has_conflict() && !buffer.is_dirty(),
        "The file is read-only, conflicted or has unsaved edits"
    );
    ensure!(
        buffer.as_rope().chunks().equals_str(expected),
        "The file has changed since this edit"
    );
    Ok(())
}

async fn restore_files(
    thread: Entity<AcpThread>,
    workspace: WeakEntity<Workspace>,
    edits: Vec<FileEdit>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let project = thread.read_with(cx, |thread, _| thread.project().clone());
    let mut targets = Vec::new();
    let mut paths = HashSet::new();
    for edit in edits {
        let before = edit.before.context("No original file contents")?;
        let (target, path) = project
            .read_with(cx, |project, cx| restore_target(project, &edit.path, cx))
            .with_context(|| edit.path.display().to_string())?;
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        ensure!(
            fs.canonicalize(&path).await? == path,
            "Cannot restore through a symbolic link"
        );
        ensure!(
            paths.insert(path.clone()),
            "Multiple independent edits to the same file. Review them separately."
        );
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(target, cx))
            .await?;
        let mut disk_text = fs.load(&path).await?;
        LineEnding::normalize(&mut disk_text);
        ensure!(
            disk_text == edit.after.as_ref(),
            "{} changed on disk",
            path.display()
        );
        targets.push(RestoreTarget {
            buffer,
            path,
            before,
            after: edit.after,
        });
    }
    let workspace = workspace
        .upgrade()
        .context("The source project was closed")?;
    cx.update(|window, cx| {
        let projects = window
            .root::<MultiWorkspace>()
            .flatten()
            .context("The window was closed")?;
        ensure!(
            projects
                .read(cx)
                .workspaces()
                .any(|candidate| candidate == &workspace)
                && workspace.read(cx).project() == &project,
            "The source project was closed or changed"
        );
        ensure!(
            thread.read(cx).status() == ThreadStatus::Idle,
            "Wait for this session to finish"
        );
        // Validate the entire selection before editing any buffer. No intervening awaits.
        for target in &targets {
            validate_buffer(target.buffer.read(cx), &target.path, &target.after, cx)
                .with_context(|| target.path.display().to_string())?;
        }
        if projects.read(cx).workspace() != &workspace {
            projects.update(cx, |projects, cx| {
                projects.retain_active_workspace(cx);
                projects.activate(workspace.clone(), None, window, cx);
            });
        }
        workspace.update(cx, |workspace, cx| {
            for target in targets {
                workspace.open_project_item::<Editor>(
                    None,
                    target.buffer.clone(),
                    true,
                    true,
                    false,
                    false,
                    window,
                    cx,
                );
                target.buffer.update(cx, |buffer, cx| {
                    buffer.finalize_last_transaction();
                    buffer.set_text(target.before, cx);
                    buffer.finalize_last_transaction();
                });
            }
        });
        anyhow::Ok(())
    })?
}

pub(crate) struct SessionDiff {
    workspace: WeakEntity<Workspace>,
    thread: Entity<AcpThread>,
    agent: SharedString,
    history: History,
    turn: Option<usize>,
    selected: usize,
    preview: Option<Entity<Editor>>,
    loading: Option<Task<()>>,
    restoring: bool,
    error: Option<String>,
    focus: FocusHandle,
    _subscription: Subscription,
}

impl SessionDiff {
    pub(crate) fn open(
        workspace: &mut Workspace,
        thread: Entity<AcpThread>,
        agent: SharedString,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        Self::open_for_project(
            workspace,
            workspace.weak_handle(),
            thread,
            agent,
            window,
            cx,
        );
    }

    pub(super) fn open_for_project(
        workspace: &mut Workspace,
        source: WeakEntity<Workspace>,
        thread: Entity<AcpThread>,
        agent: SharedString,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing = workspace
            .items_of_type::<Self>(cx)
            .find(|view| view.read(cx).thread == thread && view.read(cx).workspace == source);
        if let Some(view) = existing {
            view.update(cx, |view, cx| view.refresh(window, cx));
            workspace.activate_item(&view, true, true, window, cx);
            return;
        }
        let view = cx.new(|cx| {
            let subscription =
                cx.subscribe_in(&thread, window, |this: &mut Self, _, event, window, cx| {
                    if matches!(
                        event,
                        AcpThreadEvent::Stopped { .. }
                            | AcpThreadEvent::EntriesRemoved(_)
                            | AcpThreadEvent::ActivityConfirmedIdle
                    ) {
                        this.refresh(window, cx);
                    } else if matches!(
                        event,
                        AcpThreadEvent::StatusChanged | AcpThreadEvent::TitleUpdated
                    ) {
                        cx.notify();
                    }
                });
            let mut view = Self {
                workspace: source,
                thread,
                agent,
                history: History::default(),
                turn: None,
                selected: 0,
                preview: None,
                loading: None,
                restoring: false,
                error: None,
                focus: cx.focus_handle(),
                _subscription: subscription,
            };
            view.refresh(window, cx);
            view
        });
        workspace.add_item_to_center(Box::new(view), window, cx);
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let previous = self
            .history
            .changes(self.turn)
            .get(self.selected)
            .map(Change::label);
        self.history = History::collect(self.thread.read(cx), cx);
        self.turn = self.turn.filter(|index| *index < self.history.turns.len());
        let index = self
            .history
            .changes(self.turn)
            .iter()
            .position(|change| Some(change.label()) == previous)
            .unwrap_or_default();
        self.select(self.turn, index, window, cx);
    }

    fn select(
        &mut self,
        turn: Option<usize>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.turn = turn;
        self.selected = index;
        self.error = None;
        self.preview = None;
        self.loading = self
            .history
            .changes(turn)
            .get(index)
            .cloned()
            .map(|change| {
                let preview = cx.background_spawn(async move { change.preview() });
                cx.spawn_in(window, async move |this, cx| {
                    let text = preview.await;
                    this.update_in(cx, |this, window, cx| {
                        this.preview = Some(cx.new(|cx| preview_editor(text, window, cx)));
                        cx.notify();
                    })
                    .log_err();
                })
            });
        cx.notify();
    }

    fn restore(&mut self, edits: Vec<FileEdit>, window: &mut Window, cx: &mut Context<Self>) {
        if self.restoring || edits.is_empty() {
            return;
        }
        let names = edits
            .iter()
            .map(|edit| edit.path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let detail = format!(
            "Restore the earlier contents of these files as undoable editor changes? Your autosave settings apply.\n\n{names}"
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            "Restore files from Session Diff?",
            Some(&detail),
            &["Restore", "Cancel"],
            cx,
        );
        let workspace = self.workspace.clone();
        let thread = self.thread.clone();
        self.error = None;
        self.restoring = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = match answer.await {
                Ok(0) => restore_files(thread, workspace, edits, cx).await,
                _ => Ok(()),
            };
            this.update(cx, |this, cx| {
                this.restoring = false;
                this.error = result
                    .err()
                    .map(|error| format!("Could not restore files. {error:#}"));
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }
}

pub(super) fn preview_editor(
    text: String,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> Editor {
    struct Addition;
    struct Deletion;
    struct Header;

    let buffer = cx.new(|cx| Buffer::local(text, cx));
    let mut editor = Editor::for_buffer(buffer, None, window, cx);
    editor.set_read_only(true);
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let text = snapshot.text();
    let mut offset = 0;
    let groups = text.split_inclusive('\n').chunk_by(|line| {
        if line.starts_with('+') && !line.starts_with("+++ ") {
            Some('+')
        } else if line.starts_with('-') && !line.starts_with("--- ") {
            Some('-')
        } else if line.starts_with("@@") {
            Some('@')
        } else {
            None
        }
    });
    for (kind, lines) in &groups {
        let start = offset;
        offset += lines.map(str::len).sum::<usize>();
        let Some(kind) = kind else { continue };
        let range = snapshot.anchor_before(MultiBufferOffset(start))
            ..snapshot.anchor_after(MultiBufferOffset(offset));
        let options = RowHighlightOptions::default();
        if kind == '+' {
            editor.highlight_rows::<Addition>(
                range,
                |cx| cx.theme().status().created_background,
                options,
                cx,
            );
        } else if kind == '-' {
            editor.highlight_rows::<Deletion>(
                range,
                |cx| cx.theme().status().deleted_background,
                options,
                cx,
            );
        } else {
            editor.highlight_rows::<Header>(
                range,
                |cx| cx.theme().colors().element_selected,
                options,
                cx,
            );
        }
    }
    editor
}

impl EventEmitter<ItemEvent> for SessionDiff {}

impl Focusable for SessionDiff {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Item for SessionDiff {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        let title = self
            .thread
            .read(cx)
            .title()
            .unwrap_or_else(|| "New session".into());
        format!(
            "{} · Diff · {}",
            self.agent,
            truncate_and_trailoff(&title, 32)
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

impl SessionDiff {
    fn render_turns(&self, cx: &Context<Self>) -> impl IntoElement {
        let session = Button::new(
            "all-turns",
            format!("Session ({})", self.history.session.len()),
        )
        .toggle_state(self.turn.is_none())
        .on_click(cx.listener(|this, _, window, cx| this.select(None, 0, window, cx)));
        let turns = self.history.turns.iter().enumerate().map(|(index, turn)| {
            Button::new(
                ("diff-turn", index),
                format!("Turn {} ({})", index + 1, turn.changes.len()),
            )
            .tooltip(Tooltip::text(turn.prompt.clone()))
            .toggle_state(self.turn == Some(index))
            .on_click(
                cx.listener(move |this, _, window, cx| this.select(Some(index), 0, window, cx)),
            )
        });
        h_flex()
            .id("session-turns")
            .overflow_x_scroll()
            .flex_none()
            .gap_1()
            .p_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(session)
            .children(turns)
    }

    fn render_file_list(&self, changes: &[Change], cx: &Context<Self>) -> impl IntoElement {
        let selected_background = cx.theme().colors().element_selected;
        let hover = cx.theme().colors().element_hover;
        let files =
            changes.iter().enumerate().map(|(index, change)| {
                let path = change.label();
                let name = Path::new(&path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(&path);
                let status = match change {
                    Change::File(edit) if edit.before.is_none() => "Added",
                    Change::File(_) => "Modified",
                    Change::Patch { .. } => "Reported patch",
                };
                v_flex()
                    .id(("session-file", index))
                    .px_2()
                    .py_1p5()
                    .flex_none()
                    .cursor_pointer()
                    .when(index == self.selected, |row| row.bg(selected_background))
                    .hover(move |row| row.bg(hover))
                    .child(
                        Label::new(name.to_string())
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .child(
                        Label::new(status)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .tooltip(Tooltip::text(path))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(this.turn, index, window, cx)
                    }))
            });
        v_flex()
            .id("diff-files")
            .h_full()
            .w(rems(12.))
            .flex_none()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(cx.theme().colors().border)
            .children(files)
    }

    fn render_file_actions(
        &self,
        selected: &Change,
        changes: &[Change],
        disabled: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let mut paths = HashSet::new();
        let can_restore_all = changes.len() > 1
            && changes.iter().all(|change| {
                change
                    .reversible_edit()
                    .is_some_and(|edit| paths.insert(&edit.path))
            });
        h_flex()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                div().min_w_0().flex_1().child(
                    Label::new(selected.label())
                        .size(LabelSize::Small)
                        .truncate(),
                ),
            )
            .when_some(selected.reversible_edit().cloned(), |row, edit| {
                row.child(
                    div().debug_selector(|| "restore-file".to_string()).child(
                        Button::new("restore-file", "Restore file")
                            .disabled(disabled)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.restore(vec![edit.clone()], window, cx)
                            })),
                    ),
                )
            })
            .when(can_restore_all, |row| {
                let label = if self.turn.is_some() {
                    "Restore turn"
                } else {
                    "Restore session"
                };
                row.child(
                    Button::new("restore-scope", label)
                        .disabled(disabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let edits = this
                                .history
                                .changes(this.turn)
                                .iter()
                                .filter_map(Change::reversible_edit)
                                .cloned()
                                .collect();
                            this.restore(edits, window, cx);
                        })),
                )
            })
    }
}

impl Render for SessionDiff {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let thread = self.thread.read(cx);
        let title = thread.title().unwrap_or_else(|| "New session".into());
        let idle = thread.status() == ThreadStatus::Idle;
        let changes = self.history.changes(self.turn);
        let restore_disabled = self.restoring || !idle || !thread.project().read(cx).is_local();
        let scope = self.turn.and_then(|index| self.history.turns.get(index));
        let header = h_flex()
            .p_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Label::new(self.agent.clone()).color(Color::Accent))
            .child(div().flex_1().min_w_0().child(Label::new(title).truncate()))
            .when(!idle, |row| {
                row.child(
                    Label::new("In progress")
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
            })
            .child(
                Button::new("refresh-session-diff", "Refresh")
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            );
        let view = v_flex()
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(header)
            .child(self.render_turns(cx))
            .when_some(scope, |parent, turn| {
                parent.child(
                    div()
                        .px_3()
                        .py_1()
                        .child(Label::new(turn.prompt.clone()).truncate()),
                )
            })
            .when_some(self.error.clone(), |parent, message| {
                parent.child(div().p_2().child(Label::new(message).color(Color::Error)))
            });

        if let Some(change) = changes.get(self.selected) {
            view.child(self.render_file_actions(change, changes, restore_disabled, cx))
                .child(
                    h_flex()
                        .min_h_0()
                        .flex_1()
                        .items_start()
                        .child(self.render_file_list(changes, cx))
                        .child(div().size_full().min_w_0().children(self.preview.clone())),
                )
                .when(change.reversible_edit().is_none(), |parent| {
                    let message = "Preview only. No complete original file was recorded.";
                    parent.child(
                        div().p_2().child(
                            Label::new(message)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    )
                })
        } else {
            let message = "Relay shows completed tool diffs and direct ACP file writes. Shell edits may only appear in Git.";
            view.child(
                v_flex()
                    .p_4()
                    .gap_2()
                    .child(Label::new("No recorded changes"))
                    .child(Label::new(message).color(Color::Muted)),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_panel::tests::setup_visible_panel,
        test_support::{open_thread_with_custom_connection, send_message},
    };
    use acp_thread::StubAgentConnection;
    use agent_client_protocol::v1::schema as acp_v1;
    use gpui::{TestAppContext, VisualTestContext, size};

    fn modified(path: &str, before: &str, after: &str) -> Change {
        Change::File(FileEdit {
            path: path.into(),
            before: Some(before.into()),
            after: after.into(),
        })
    }

    #[test]
    fn folds_contiguous_edits_without_claiming_intervening_work() {
        let edits = vec![
            modified("main.rs", "one", "two"),
            modified("file.py", "old", "new"),
            modified("main.rs", "two", "three"),
            modified("main.rs", "someone else's work", "four"),
            modified("file.py", "new", "old"),
        ];
        assert_eq!(
            combine(edits),
            vec![
                modified("main.rs", "one", "three"),
                modified("main.rs", "someone else's work", "four"),
            ]
        );
    }

    #[test]
    fn missing_base_and_patch_only_reports_are_preview_only() {
        let created = Change::File(FileEdit {
            path: "new.go".into(),
            before: None,
            after: "package main".into(),
        });
        assert!(created.reversible_edit().is_none());
        assert!(created.preview().contains("+package main"));
        let patch = Change::Patch {
            label: "x.cpp".into(),
            text: "@@ -1 +1 @@\n-1\n+2".into(),
        };
        assert!(patch.reversible_edit().is_none());
        assert!(patch.preview().contains("-1\n+2"));
    }

    fn tool(
        id: &'static str,
        before: &str,
        after: &str,
        status: acp_v1::ToolCallStatus,
    ) -> acp_v1::SessionUpdate {
        acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new(id, "Change file")
                .kind(acp_v1::ToolKind::Edit)
                .status(status)
                .content(vec![acp_v1::ToolCallContent::Diff(
                    acp_v1::Diff::new("/project/file.txt", after).old_text(before),
                )]),
        )
    }

    async fn setup(
        cx: &mut TestAppContext,
    ) -> (
        Entity<AcpThread>,
        Entity<Workspace>,
        StubAgentConnection,
        VisualTestContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        cx.simulate_resize(size(px(1600.), px(1000.)));
        let connection = StubAgentConnection::new().with_agent_id("codex-acp".into());
        connection.set_next_prompt_updates(vec![tool(
            "first",
            "",
            "one\n",
            acp_v1::ToolCallStatus::Completed,
        )]);
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let (thread, workspace) = panel.read_with(&cx, |panel, cx| {
            (
                panel.active_agent_thread(cx).expect("active thread"),
                panel.workspace.upgrade().expect("test workspace"),
            )
        });
        (thread, workspace, connection, cx)
    }

    fn open_diff(
        thread: &Entity<AcpThread>,
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<SessionDiff> {
        workspace.update_in(cx, |workspace, window, cx| {
            SessionDiff::open(workspace, thread.clone(), "Codex".into(), window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .items_of_type::<SessionDiff>(cx)
                .next()
                .expect("review tab")
        })
    }

    #[gpui::test]
    async fn session_and_turn_previews_exclude_failed_tools(cx: &mut TestAppContext) {
        let (thread, workspace, connection, mut cx) = setup(cx).await;
        let view = open_diff(&thread, &workspace, &mut cx);
        connection.set_next_prompt_updates(vec![
            tool(
                "ignored",
                "one\n",
                "not applied\n",
                acp_v1::ToolCallStatus::Failed,
            ),
            tool(
                "second",
                "one\n",
                "two\n",
                acp_v1::ToolCallStatus::Completed,
            ),
        ]);
        thread
            .update(&mut cx, |thread, cx| thread.send_raw("Second turn", cx))
            .await
            .expect("second turn");
        cx.run_until_parked();
        view.read_with(&cx, |view, cx| {
            assert_eq!(view.history.turns.len(), 2);
            assert_eq!(
                view.history.session,
                [modified("/project/file.txt", "", "two\n")]
            );
            assert_eq!(
                view.history.changes(Some(0)),
                [modified("/project/file.txt", "", "one\n")]
            );
            let editor = view.preview.as_ref().expect("session preview").read(cx);
            assert!(editor.text(cx).contains("+two"));
        });
        view.update_in(&mut cx, |view, window, cx| {
            view.select(Some(1), 0, window, cx)
        });
        cx.run_until_parked();
        view.read_with(&cx, |view, cx| {
            let text = view
                .preview
                .as_ref()
                .expect("turn preview")
                .read(cx)
                .text(cx);
            assert!(text.contains("-one") && text.contains("+two"));
            assert!(!text.contains("not applied"));
        });
        assert_eq!(view, open_diff(&thread, &workspace, &mut cx));
    }

    #[gpui::test]
    async fn restoring_a_session_checks_every_file_before_making_changes(cx: &mut TestAppContext) {
        let (thread, workspace, _, mut cx) = setup(cx).await;
        let project = thread.read_with(&cx, |thread, _| thread.project().clone());
        let fs = project.read_with(&cx, |project, _| project.fs().clone());
        let second_path = Path::new("/project/other.go");
        fs.write(second_path, b"package original\n")
            .await
            .expect("second file");
        cx.run_until_parked();
        let mut buffers = Vec::new();
        for (path, new_text) in [
            (Path::new("/project/file.txt"), "one\n"),
            (second_path, "package changed\n"),
        ] {
            thread
                .update(&mut cx, |thread, cx| {
                    thread.write_text_file(path.to_owned(), new_text.into(), cx)
                })
                .await
                .expect("write via ACP");
            cx.run_until_parked();
            let target = project.read_with(&cx, |project, cx| {
                restore_target(project, path, cx).expect("project file").0
            });
            buffers.push(
                project
                    .update(&mut cx, |project, cx| project.open_buffer(target, cx))
                    .await
                    .expect("open file"),
            );
        }
        let view = open_diff(&thread, &workspace, &mut cx);
        let edits = view.read_with(&cx, |view, _| {
            view.history
                .session
                .iter()
                .filter_map(Change::reversible_edit)
                .cloned()
                .collect::<Vec<_>>()
        });
        assert_eq!(edits.len(), 2);
        let first = buffers.first().expect("first file");
        let second = buffers.last().expect("second file");
        view.update_in(&mut cx, |view, window, cx| {
            view.restore(edits.clone(), window, cx)
        });
        second.update(&mut cx, |buffer, cx| buffer.set_text("unsaved", cx));
        cx.simulate_prompt_answer("Restore");
        cx.run_until_parked();
        view.read_with(&cx, |view, _| assert!(view.error.is_some()));
        first.read_with(&cx, |buffer, _| assert_eq!(buffer.text(), "one\n"));
        second.update(&mut cx, |buffer, cx| {
            assert_eq!(buffer.text(), "unsaved");
            buffer.undo(cx);
        });
        cx.run_until_parked();
        view.update_in(&mut cx, |view, window, cx| view.restore(edits, window, cx));
        cx.simulate_prompt_answer("Restore");
        cx.run_until_parked();
        view.read_with(&cx, |view, _| assert_eq!(view.error, None));
        first.read_with(&cx, |buffer, _| assert_eq!(buffer.text(), ""));
        second.read_with(&cx, |buffer, _| {
            assert_eq!(buffer.text(), "package original\n")
        });
    }

    #[gpui::test]
    async fn direct_writes_restore_only_matching_files_and_can_be_undone(cx: &mut TestAppContext) {
        let (thread, workspace, _, mut cx) = setup(cx).await;
        let path = PathBuf::from("/project/file.txt");
        thread
            .update(&mut cx, |thread, cx| {
                thread.write_text_file(path.clone(), "one\n".into(), cx)
            })
            .await
            .expect("write via ACP");
        cx.run_until_parked();
        let project = thread.read_with(&cx, |thread, _| thread.project().clone());
        let target = project.read_with(&cx, |project, cx| {
            assert!(restore_target(project, Path::new("/outside.txt"), cx).is_err());
            assert!(restore_target(project, Path::new("/project/../outside.txt"), cx).is_err());
            restore_target(project, &path, cx).expect("real file").0
        });
        let buffer = project
            .update(&mut cx, |project, cx| project.open_buffer(target, cx))
            .await
            .expect("existing buffer");
        let view = open_diff(&thread, &workspace, &mut cx);
        let edit = view.read_with(&cx, |view, _| {
            assert_eq!(
                view.history.session,
                [modified("/project/file.txt", "", "one\n")]
            );
            view.history
                .session
                .first()
                .and_then(Change::reversible_edit)
                .expect("full contents")
                .clone()
        });
        view.update_in(&mut cx, |view, window, cx| {
            view.restore(vec![edit.clone()], window, cx)
        });
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        buffer.read_with(&cx, |buffer, _| assert_eq!(buffer.text(), "one\n"));
        view.update_in(&mut cx, |view, window, cx| {
            view.restore(vec![edit.clone()], window, cx)
        });
        buffer.update(&mut cx, |buffer, cx| buffer.set_text("manual edit", cx));
        cx.simulate_prompt_answer("Restore");
        cx.run_until_parked();
        buffer.read_with(&cx, |buffer, _| assert_eq!(buffer.text(), "manual edit"));
        view.read_with(&cx, |view, _| assert!(view.error.is_some()));
        buffer.update(&mut cx, |buffer, cx| buffer.undo(cx));
        cx.run_until_parked();
        view.update_in(&mut cx, |view, window, cx| {
            view.restore(vec![edit], window, cx)
        });
        cx.simulate_prompt_answer("Restore");
        cx.run_until_parked();
        view.read_with(&cx, |view, _| assert_eq!(view.error, None));
        buffer.update(&mut cx, |buffer, cx| {
            assert_eq!(buffer.text(), "");
            buffer.undo(cx);
            assert_eq!(buffer.text(), "one\n");
        });
    }
}
