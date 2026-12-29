use acp_thread::{AcpThread, AgentThreadEntry, AssistantMessageChunk};
use agent_client_protocol::v2::schema as acp;
use gpui::{Entity, SharedString, Window};
use project::AgentId;
use ui::{IconButton, Tooltip, prelude::*};
use util::{ResultExt as _, truncate_and_trailoff};

use super::AgentPanel;
use crate::{
    AgentRegistryPage, AgentThreadSource, ConversationView, NewExternalAgentThread, ThreadId,
    conversation_view::ConversationStatus,
};

pub(super) const PROVIDERS: [(&str, &str); 3] = [
    (agent_servers::CODEX_ID, "Codex"),
    (agent_servers::CLAUDE_AGENT_ID, "Claude Code"),
    ("antigravity-acp", "Antigravity"),
];

pub(super) fn installed_provider<'a>(
    agents: impl Iterator<Item = &'a AgentId>,
    registry_id: &str,
    name: &str,
) -> Option<AgentId> {
    agents
        .filter(|id| id.as_ref() == registry_id || id.as_ref().eq_ignore_ascii_case(name))
        .min_by_key(|id| (id.as_ref() != registry_id, *id))
        .cloned()
}

impl ConversationStatus {
    pub(super) fn needs_input(self) -> bool {
        matches!(self, Self::Approval | Self::Question | Self::SignIn)
    }

    pub(super) fn label(self) -> (&'static str, Color) {
        match self {
            Self::Connecting => ("Connecting", Color::Muted),
            Self::SignIn => ("Sign in", Color::Warning),
            Self::Ready => ("Ready", Color::Muted),
            Self::Running => ("Running", Color::Accent),
            Self::Approval => ("Review request", Color::Warning),
            Self::Question => ("Reply needed", Color::Warning),
            Self::Idle => ("Idle", Color::Success),
            Self::Unconfirmed => ("Unknown", Color::Muted),
            Self::RegionBlocked => ("Region unsupported", Color::Error),
            Self::Error => ("Error", Color::Error),
        }
    }
}

// Antigravity can send an API rejection as an ordinary assistant message
// followed by EndTurn. Retrying the assignment or diagnosing code cannot fix it.
fn region_rejection(provider: &str, reply: &str) -> bool {
    (provider == "antigravity-acp" || provider.eq_ignore_ascii_case("Antigravity"))
        && reply
            .trim()
            .trim_start_matches(['⚠', '\u{fe0f}'])
            .trim_start()
            .trim_end_matches('.')
            == "FAILED_PRECONDITION (code 400): User location is not supported for the API use"
}

impl ConversationView {
    pub(crate) fn region_blocked(&self, thread: &AcpThread) -> bool {
        let provider = self.agent_key().id();
        if provider.as_ref() != "antigravity-acp"
            && !provider.as_ref().eq_ignore_ascii_case("Antigravity")
        {
            return false;
        }
        let Some(AgentThreadEntry::AssistantMessage(message)) =
            thread.entries().iter().rev().find(|entry| {
                matches!(
                    entry,
                    AgentThreadEntry::AssistantMessage(_)
                        | AgentThreadEntry::UserMessage(_)
                        | AgentThreadEntry::ToolCall(_)
                )
            })
        else {
            return false;
        };
        let mut reply = String::new();
        for chunk in &message.chunks {
            if let AssistantMessageChunk::Message { block, .. } = chunk {
                for source in block.source_blocks() {
                    let acp::ContentBlock::Text(text) = source else {
                        return false;
                    };
                    if reply.len().saturating_add(text.text.len()) > 256 {
                        return false;
                    }
                    reply.push_str(&text.text);
                }
            }
        }
        region_rejection(provider.as_ref(), &reply)
    }
}

fn message_preview(thread: &AcpThread) -> Option<SharedString> {
    thread.entries().iter().rev().find_map(|entry| {
        let (prefix, content) = match entry {
            AgentThreadEntry::UserMessage(message) => ("You: ", &message.content),
            AgentThreadEntry::AssistantMessage(message) => {
                let block = message.chunks.iter().rev().find_map(|chunk| match chunk {
                    AssistantMessageChunk::Message { block, .. } => Some(block),
                    AssistantMessageChunk::Thought { .. } => None,
                })?;
                ("", block)
            }
            _ => return None,
        };
        let text = content
            .source_blocks()
            .iter()
            .find_map(|block| match block {
                acp::ContentBlock::Text(text) => text.text.trim_start().lines().next(),
                _ => None,
            })?;
        Some(format!("{prefix}{}", truncate_and_trailoff(text, 100)).into())
    })
}

pub(super) fn thread_summary(
    view: &ConversationView,
    cx: &App,
) -> (SharedString, SharedString, Option<SharedString>) {
    let agent_id = view.agent_key().id();
    let agent_name = PROVIDERS
        .iter()
        .find(|(id, _)| *id == agent_id.as_ref())
        .map(|(_, name)| SharedString::from(*name))
        .unwrap_or_else(|| view.agent_key().label());
    let title = view
        .title_override(cx)
        .or_else(|| {
            view.root_thread(cx)
                .and_then(|thread| thread.read(cx).title())
        })
        .unwrap_or_else(|| view.title(cx));
    let preview = view
        .pending_input_description(cx)
        .and_then(|description| description.trim_start().lines().next())
        .map(|description| truncate_and_trailoff(description, 100).into())
        .or_else(|| {
            view.root_thread(cx)
                .and_then(|thread| message_preview(thread.read(cx)))
        });
    (agent_name, title, preview)
}

impl AgentPanel {
    fn hub_conversation_views(&self) -> Vec<Entity<ConversationView>> {
        let mut views = self.conversation_views();
        // An empty draft can stay connected in its own slot when another thread is active.
        if let Some(draft) = &self.draft_thread
            && !views.contains(draft)
        {
            views.push(draft.clone());
        }
        views
    }

    pub(super) fn activate_hub_thread(
        &mut self,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self
            .hub_conversation_views()
            .into_iter()
            .find(|view| view.read(cx).parent_id() == thread_id)
        else {
            return;
        };
        let agent = view.read(cx).agent_key().clone();
        self.load_agent_thread(
            agent,
            thread_id,
            None,
            None,
            false,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        view.update(cx, |view, cx| view.focus_inbox_entry(window, cx));
        cx.notify();
    }

    fn render_hub_launchers(&self, cx: &Context<Self>) -> impl IntoElement {
        let project = self.project.read(cx);
        let servers = project.agent_server_store().read(cx);
        h_flex()
            .flex_wrap()
            .gap_1()
            .px_1()
            .pb_1()
            .child(
                Button::new("agent-workbench", "Workbench")
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::GitWorktree).size(IconSize::XSmall))
                    .tooltip(Tooltip::text(
                        "Open all projects, worktrees and requests in this window",
                    ))
                    .on_click({
                        let workspace = self.workspace.clone();
                        move |_, window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    super::agent_workbench::AgentWorkbench::open(
                                        workspace, None, window, cx,
                                    );
                                })
                                .log_err();
                        }
                    }),
            )
            .children(PROVIDERS.map(|(registry_id, name)| {
                let installed = installed_provider(servers.external_agents(), registry_id, name);
                let button = Button::new(format!("hub-new-{registry_id}"), name)
                    .label_size(LabelSize::Small)
                    .disabled(project.is_via_collab());
                if let Some(agent) = installed {
                    button
                        .start_icon(Icon::new(IconName::Plus).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(format!("New {name} thread ({agent})")))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.hub_inbox_only = false;
                            this.new_external_agent_thread(
                                &NewExternalAgentThread {
                                    agent: agent.clone(),
                                },
                                window,
                                cx,
                            );
                            cx.notify();
                        }))
                } else {
                    let workspace = self.workspace.clone();
                    button
                        .start_icon(Icon::new(IconName::Download).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(format!("Find {name} in the ACP Registry")))
                        .on_click(move |_, window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    AgentRegistryPage::open(
                                        workspace,
                                        Some(registry_id),
                                        window,
                                        cx,
                                    );
                                })
                                .log_err();
                        })
                }
            }))
    }

    fn render_hub_thread(
        &self,
        view: &Entity<ConversationView>,
        status: ConversationStatus,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let active = self.active_conversation_view() == Some(view);
        let view = view.read(cx);
        let thread_id = view.parent_id();
        let (agent_name, title, preview) = thread_summary(view, cx);
        let (label, color) = status.label();
        h_flex()
            .flex_none()
            .w_full()
            .pr_1()
            .when(active, |row| row.bg(cx.theme().colors().element_selected))
            .child(
                v_flex()
                    .id(format!("hub-thread-{}", thread_id.to_key_string()))
                    .debug_selector(|| format!("hub-thread-{}", thread_id.to_key_string()))
                    .flex_1()
                    .min_w_0()
                    .py_1()
                    .px_2()
                    .cursor_pointer()
                    .hover(|row| row.bg(cx.theme().colors().element_hover))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(Label::new(agent_name.clone()).size(LabelSize::Small).color(
                                if active {
                                    Color::Accent
                                } else {
                                    Color::Default
                                },
                            ))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Label::new(title)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                            )
                            .child(Label::new(label).size(LabelSize::Small).color(color)),
                    )
                    .when_some(preview, |row, preview| {
                        row.child(Label::new(preview).size(LabelSize::Small).truncate())
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_hub_thread(thread_id, window, cx);
                    })),
            )
            .when_some(view.root_thread(cx), |row, thread| {
                let workspace = self.workspace.clone();
                row.child(
                    Button::new(format!("hub-diff-{}", thread_id.to_key_string()), "Diff")
                        .label_size(LabelSize::Small)
                        .tooltip(Tooltip::text("Review changes by session or turn"))
                        .on_click(move |_, window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    super::session_diff::SessionDiff::open(
                                        workspace,
                                        thread.clone(),
                                        agent_name.clone(),
                                        window,
                                        cx,
                                    );
                                })
                                .log_err();
                        }),
                )
            })
            .when(status == ConversationStatus::Running, |row| {
                row.child(
                    IconButton::new(
                        format!("hub-stop-{}", thread_id.to_key_string()),
                        IconName::Stop,
                    )
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Stop this thread"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cancel_thread(&thread_id, cx);
                    })),
                )
            })
    }

    pub(super) fn hub_threads(
        &self,
        include_active_draft: bool,
        cx: &App,
    ) -> Vec<(Entity<ConversationView>, ConversationStatus)> {
        let mut threads = self
            .hub_conversation_views()
            .into_iter()
            .filter_map(|view| {
                let status = view.read(cx).status(cx);
                if status == ConversationStatus::Ready
                    && view.read(cx).agent_key().is_native()
                    && (!include_active_draft || self.active_conversation_view() != Some(&view))
                    && !self.draft_has_content(&view, cx)
                {
                    return None;
                }
                Some((view, status))
            })
            .collect::<Vec<_>>();
        threads.sort_by_key(|(view, status)| (!status.needs_input(), view.entity_id()));
        threads
    }

    pub(super) fn render_agent_hub(&self, cx: &Context<Self>) -> impl IntoElement {
        let threads = self.hub_threads(true, cx);
        let waiting = threads
            .iter()
            .filter(|(_, status)| status.needs_input())
            .count();
        let running = threads
            .iter()
            .filter(|(_, status)| *status == ConversationStatus::Running)
            .count();
        let expanded = self.hub_expanded;
        let inbox = self.hub_inbox_only;
        let chevron = if expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        v_flex()
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .p_1()
                    .gap_1()
                    .child(
                        Button::new("toggle-agent-hub", "Agent Hub")
                            .start_icon(Icon::new(chevron).size(IconSize::XSmall))
                            .aria_expanded(expanded)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.hub_expanded = !this.hub_expanded;
                                cx.notify();
                            })),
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
                        Button::new("agent-inbox", format!("Inbox ({waiting})"))
                            .label_size(LabelSize::Small)
                            .color(if waiting > 0 {
                                Color::Warning
                            } else {
                                Color::Muted
                            })
                            .toggle_state(inbox && expanded)
                            .tooltip(Tooltip::text(
                                "Show threads waiting for approval, input or sign-in",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.hub_inbox_only = !this.hub_expanded || !this.hub_inbox_only;
                                this.hub_expanded = true;
                                cx.notify();
                            })),
                    ),
            )
            .when(expanded, |hub| {
                hub.child(self.render_hub_launchers(cx)).child(
                    v_flex()
                        .id("agent-hub-threads")
                        .max_h(rems(10.))
                        .overflow_y_scroll()
                        .when(inbox && waiting == 0, |list| {
                            list.child(
                                div().px_2().pb_1().child(
                                    Label::new("No requests waiting")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                        })
                        .children(
                            threads
                                .iter()
                                .filter(|(_, status)| !inbox || status.needs_input())
                                .map(|(view, status)| self.render_hub_thread(view, *status, cx)),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_panel::tests::setup_visible_panel,
        test_support::{
            active_session_id, active_thread_id, open_thread_with_custom_connection, send_message,
        },
    };
    use acp_thread::StubAgentConnection;
    use agent_client_protocol::v1::schema as acp_v1;
    use gpui::{Modifiers, TestAppContext, VisualTestContext, size};

    #[test]
    fn relay_usage_handles_antigravity_rejection_without_matching_a_discussion() {
        let reply =
            "⚠ FAILED_PRECONDITION (code 400): User location is not supported for the API use.";
        assert!(region_rejection("antigravity-acp", reply));
        assert!(!region_rejection("codex-acp", reply));
        assert!(!region_rejection(
            "Antigravity",
            &format!("The error was {reply}")
        ));
    }

    #[gpui::test]
    async fn relay_usage_stops_on_antigravity_rejection_even_with_end_turn(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let connection = StubAgentConnection::new().with_agent_id("antigravity-acp".into());
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        send_message(&panel, &mut cx);
        let session = active_session_id(&panel, &cx);
        let id = active_thread_id(&panel, &cx);
        cx.update(|_, cx| {
            for text in [
                "⚠ FAILED_PRECONDITION (code 400): ",
                "User location is not supported for the API use.",
            ] {
                connection.send_update(
                    session.clone(),
                    acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                        text.into(),
                    )),
                    cx,
                );
            }
        });
        connection.end_turn(session, acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            let view = panel
                .conversation_view_for_id(&id, cx)
                .expect("retained session")
                .read(cx);
            assert_eq!(view.status(cx), ConversationStatus::RegionBlocked);
            assert_eq!(
                super::super::agent_task::progress(view, cx),
                super::super::task_store::Progress::Stopped
            );
        });
    }

    #[test]
    fn prefers_registry_identity_over_display_name() {
        let agents: Vec<AgentId> = vec!["Codex".into(), "codex-acp".into(), "claude code".into()];
        assert_eq!(
            installed_provider(agents.iter(), "codex-acp", "Codex"),
            Some("codex-acp".into())
        );
        assert_eq!(
            installed_provider(agents.iter(), "claude-acp", "Claude Code"),
            Some("claude code".into())
        );
        assert_eq!(
            installed_provider(agents.iter(), "antigravity-acp", "Antigravity"),
            None
        );
    }

    fn click_control(selector: String, cx: &mut VisualTestContext) {
        let bounds = cx.debug_bounds(selector.leak()).expect("visible control");
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn switches_between_live_providers_and_stops_only_one(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        cx.simulate_resize(size(px(1280.), px(1000.)));
        let sessions = PROVIDERS.map(|(id, name)| {
            let connection = StubAgentConnection::new().with_agent_id(id.into());
            open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
            send_message(&panel, &mut cx);
            let session = active_session_id(&panel, &cx);
            cx.update(|_, cx| {
                connection.send_update(
                    session.clone(),
                    acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                        format!("{name} reply\nsecond line").into(),
                    )),
                    cx,
                );
            });
            cx.run_until_parked();
            (active_thread_id(&panel, &cx), name)
        });
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.conversation_views().len(), 3);
            for (id, name) in sessions {
                let view = panel
                    .conversation_view_for_id(&id, cx)
                    .expect("running view")
                    .read(cx);
                assert_eq!(view.status(cx), ConversationStatus::Running);
                let thread = view.root_thread(cx).expect("running thread");
                assert_eq!(
                    message_preview(thread.read(cx)),
                    Some(format!("{name} reply").into())
                );
            }
        });
        let [(first, _), (second, _), (third, _)] = sessions;
        click_control(format!("hub-thread-{}", first.to_key_string()), &mut cx);
        assert_eq!(active_thread_id(&panel, &cx), first);
        panel.update(&mut cx, |panel, cx| {
            assert!(panel.cancel_thread(&second, cx))
        });
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            let status = |id| {
                panel
                    .conversation_view_for_id(&id, cx)
                    .expect("live view")
                    .read(cx)
                    .status(cx)
            };
            assert_eq!(status(first), ConversationStatus::Running);
            assert_eq!(status(second), ConversationStatus::Idle);
            assert_eq!(status(third), ConversationStatus::Running);
        });
    }

    #[gpui::test]
    async fn keeps_a_connected_draft_accessible_while_reviewing_another_thread(
        cx: &mut TestAppContext,
    ) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let connection = StubAgentConnection::new().with_agent_id("codex-acp".into());
        open_thread_with_custom_connection(&panel, connection, &mut cx);
        send_message(&panel, &mut cx);
        let running = active_thread_id(&panel, &cx);
        let connection = StubAgentConnection::new().with_agent_id("antigravity-acp".into());
        panel.update_in(&mut cx, |panel, window, cx| {
            let server =
                crate::test_support::StubAgentServer::new(connection).with_connection_agent_id();
            panel.open_draft_with_server(std::rc::Rc::new(server), window, cx);
        });
        cx.run_until_parked();
        let draft = active_thread_id(&panel, &cx);
        click_control(format!("hub-thread-{}", running.to_key_string()), &mut cx);
        assert_eq!(active_thread_id(&panel, &cx), running);
        click_control(format!("hub-thread-{}", draft.to_key_string()), &mut cx);
        assert_eq!(active_thread_id(&panel, &cx), draft);
        panel.read_with(&cx, |panel, _| {
            assert_eq!(panel.hub_conversation_views().len(), 2)
        });
    }

    #[gpui::test]
    async fn surfaces_legacy_tool_requests_from_a_background_thread(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let connection = StubAgentConnection::new()
            .with_agent_id("antigravity-acp".into())
            .with_permission_requests(collections::HashMap::from_iter([(
                acp::ToolCallId::new("edit"),
                acp_thread::PermissionOptions::Flat(vec![acp::PermissionOption::new(
                    "once",
                    "Allow once",
                    acp::PermissionOptionKind::AllowOnce,
                )]),
            )]));
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new(acp_v1::ToolCallId::new("edit"), "Update file")
                .kind(acp_v1::ToolKind::Edit),
        )]);
        open_thread_with_custom_connection(&panel, connection, &mut cx);
        send_message(&panel, &mut cx);
        let id = active_thread_id(&panel, &cx);
        open_thread_with_custom_connection(
            &panel,
            StubAgentConnection::new().with_agent_id("codex-acp".into()),
            &mut cx,
        );
        panel.read_with(&cx, |panel, cx| {
            let view = panel
                .conversation_view_for_id(&id, cx)
                .expect("waiting thread")
                .read(cx);
            assert_eq!(view.status(cx), ConversationStatus::Approval);
            assert_eq!(view.pending_input_description(cx), Some("Update file"));
        });
        click_control(format!("hub-thread-{}", id.to_key_string()), &mut cx);
        assert_eq!(active_thread_id(&panel, &cx), id);
        panel.read_with(&cx, |panel, cx| {
            let view = panel
                .active_conversation_view()
                .expect("selected thread")
                .read(cx);
            assert!(view.pending_tool_call(cx).is_some());
        });
    }

    #[gpui::test]
    async fn inbox_routes_permission_to_the_selected_conversation(cx: &mut TestAppContext) {
        let (panel, mut cx) = setup_visible_panel(cx).await;
        cx.simulate_resize(size(px(1280.), px(1000.)));
        let [
            (first, first_request, first_response),
            (second, second_request, second_response),
        ] = ["codex-acp", "claude-acp"].map(|id| {
            let connection = StubAgentConnection::new().with_agent_id(id.into());
            open_thread_with_custom_connection(&panel, connection, &mut cx);
            send_message(&panel, &mut cx);
            let thread = panel
                .read_with(&cx, |panel, cx| panel.active_agent_thread(cx))
                .expect("agent thread");
            let (request, response) = thread.update(&mut cx, |thread, cx| {
                let request = acp::RequestPermissionRequest::new(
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
                );
                thread
                    .request_permission(request, cx)
                    .expect("valid request")
            });
            cx.run_until_parked();
            (active_thread_id(&panel, &cx), request, response)
        });
        panel.update(&mut cx, |panel, cx| {
            panel.hub_inbox_only = true;
            cx.notify();
        });
        cx.run_until_parked();
        click_control(format!("hub-thread-{}", first.to_key_string()), &mut cx);
        assert_eq!(active_thread_id(&panel, &cx), first);
        click_control(
            format!("generic-permission-option-{first_request:?}-reject"),
            &mut cx,
        );
        assert_eq!(
            first_response.await,
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new("reject"))
        );
        panel.read_with(&cx, |panel, cx| {
            let view = panel
                .conversation_view_for_id(&second, cx)
                .expect("second session")
                .read(cx);
            assert_eq!(view.status(cx), ConversationStatus::Approval);
            assert_eq!(view.pending_input_description(cx), Some("Run tests"));
        });
        assert!(
            cx.debug_bounds(format!("hub-thread-{}", first.to_key_string()).leak())
                .is_none()
        );
        click_control(format!("hub-thread-{}", second.to_key_string()), &mut cx);
        click_control(
            format!("generic-permission-option-{second_request:?}-once"),
            &mut cx,
        );
        assert_eq!(
            second_response.await,
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new("once"))
        );
    }
}
