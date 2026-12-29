use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::agent_panel) enum Mode {
    Manual,
    Verify,
    Merge,
}

impl Mode {
    pub(in crate::agent_panel) fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Verify => "Test & repair",
            Self::Merge => "Test, repair & merge",
        }
    }

    pub(super) fn approval(self, record: &Record) -> Option<Automation> {
        (self != Self::Manual).then(|| Automation {
            mode: self,
            command: record.command.clone(),
        })
    }

    pub(in crate::agent_panel) async fn confirm(
        self,
        records: &[Record],
        cx: &mut AsyncWindowContext,
    ) -> Result<bool> {
        if self == Self::Manual {
            return Ok(true);
        }
        let mut targets = Vec::new();
        for record in records {
            ensure!(
                !record.command.trim().is_empty() && !record.command.contains(['\0', '\n', '\r']),
                "Enter one trusted test command for {}",
                record.target.root.display()
            );
            let target = format!(
                "{} · {} at {:.10}\n$ {}",
                record.target.root.display(),
                record.target.branch,
                record.target.base,
                record.command
            );
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        let merge = if self == Self::Merge {
            "Each passing result will merge locally without another prompt, including on the branches below. This skips commit hooks and never pushes."
        } else {
            "Each merge still requires your confirmation."
        };
        let message = format!(
            "Run these commands on agent-written code with your local permissions. Only approve trusted projects and commands. Each task's first agent can review its team's instructions, upstream file names and change counts across repositories, and a filtered excerpt of failing output. It can revise unstarted assignments and schedule up to {MAX_REPAIRS} fixes per task. Logs may contain secrets. Extra sessions can incur charges.\n\n{merge}\n\n{}",
            targets.join("\n\n")
        );
        let choice = cx.update(|window, cx| {
            window.prompt(
                PromptLevel::Warning,
                "Approve automation for this run?",
                Some(&message),
                &["Cancel", self.label()],
                cx,
            )
        })?;
        Ok(choice.await? == 1)
    }
}

// Approval is scoped to a live task. Deserializing saved commands must never authorize execution.
pub(super) struct Automation {
    pub mode: Mode,
    pub command: String,
}

impl Automation {
    fn next(
        &self,
        command: &str,
        preview: Option<&Preview>,
        report: Option<&TestReport>,
        repairs: usize,
    ) -> Result<Option<Operation>> {
        ensure!(
            self.command == command && !command.trim().is_empty(),
            "Test command changed. Approve automation again."
        );
        let Some(preview) = preview else {
            return Ok(Some(Operation::Check));
        };
        let Some(report) = report else {
            return Ok(Some(Operation::Test));
        };
        ensure!(report.command == command, "Stale test report");
        if report.passed {
            return Ok((self.mode == Mode::Merge).then_some(Operation::AutoMerge));
        }
        ensure!(
            report.failure.is_some(),
            "Test environment or files changed. Review the output."
        );
        ensure!(
            repairs < MAX_REPAIRS,
            "Repair limit reached. Review the failing tests."
        );
        ensure!(
            preview.made_progress(),
            "Repair left the same failing code. Review the output."
        );
        Ok(Some(Operation::Diagnose))
    }
}

impl AgentTask {
    pub(in crate::agent_panel) fn decisions(record: &Record) -> impl IntoElement {
        v_flex()
            .gap_1()
            .when_some(record.adjustment.as_ref(), |body, reason| {
                body.child(
                    Label::new(reason.clone())
                        .color(Color::Accent)
                        .size(LabelSize::Small),
                )
            })
            .children(record.roles.iter().filter_map(|role| {
                let worker = role.worker.as_ref()?;
                let repair = worker.repair.as_ref()?;
                Some(
                    Label::new(format!("Repair · {} · {}", worker.name, repair.reason))
                        .size(LabelSize::Small)
                        .color(Color::Warning),
                )
            }))
    }

    pub(in crate::agent_panel) fn automation_controls(
        &self,
        task: WeakEntity<Self>,
        cx: &App,
    ) -> impl IntoElement {
        let id = task.entity_id();
        h_flex().flex_wrap().gap_1()
            .when_some(self.automation_mode(), |bar, mode| {
                bar.child(Label::new(mode.label()).size(LabelSize::Small).color(Color::Accent))
                    .child(Button::new(format!("stop-automation-{id}"), "Stop automation")
                        .label_size(LabelSize::Small)
                        .disabled(self.busy == Some(Operation::AutoMerge))
                        .tooltip(Tooltip::text("Stop automated decisions and tests for this task. Assigned workers keep running."))
                        .on_click(move |_, window, cx| {
                            task.update(cx, |task, cx| task.stop_automation(window, cx)).log_err();
                        }))
            })
            .when_some(self.analysis_view(), |bar, (owner, view)| {
                let status = view.read(cx).status(cx);
                let (label, color) = status.label();
                bar.child(conversation_button(format!("analysis-{id}"), if status.needs_input() { label } else { "Open analysis" }, color, owner.clone(), view))
            })
    }

    pub(in crate::agent_panel) fn analysis_view(
        &self,
    ) -> Option<&(WeakEntity<Workspace>, Entity<ConversationView>)> {
        matches!(self.busy, Some(Operation::Adapt | Operation::Diagnose))
            .then_some(self.analysis.as_ref())
            .flatten()
    }

    pub(in crate::agent_panel) fn automation_mode(&self) -> Option<Mode> {
        self.automation.as_ref().map(|approval| approval.mode)
    }

    pub(in crate::agent_panel) fn stop_automation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.automation.is_none() || self.busy == Some(Operation::AutoMerge) {
            return;
        }
        if let Some((_, view)) = self.analysis_view() {
            view.update(cx, |view, cx| view.cancel_task_turn(cx));
        }
        if self.busy == Some(Operation::Adapt) {
            self.scheduler = None;
            self.lease = None;
            self.wake = None;
            self.saving = false;
        }
        self.job = None;
        self.finish(Ok(Outcome::Cancelled), window, cx);
    }

    pub(super) async fn authorize(
        this: &WeakEntity<Self>,
        mode: Mode,
        cx: &mut AsyncWindowContext,
    ) -> Result<Outcome> {
        let record = this.read_with(cx, |this, cx| {
            let mut record = this.record.clone().context("Dispatch this task first")?;
            record.command = this.command.read(cx).text(cx);
            anyhow::Ok(record)
        })??;
        if mode.confirm(std::slice::from_ref(&record), cx).await?
            && let Some(approval) = mode.approval(&record)
        {
            return Ok(Outcome::Approved(approval));
        }
        Ok(Outcome::Cancelled)
    }

    pub(super) fn advance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(approval), Some(record), Some(team)) =
            (&self.automation, &self.record, &self.team)
        else {
            return;
        };
        if self.busy.is_some() || self.saving || self.merged.is_some() || self.budget_hold.is_some()
        {
            return;
        }
        if record
            .roles
            .iter()
            .zip(&team.assignments)
            .any(|(role, assignment)| {
                matches!(role.progress, Progress::Stopped | Progress::Failed)
                    && assignment.retry_at.is_none()
            })
        {
            self.automation = None;
            self.lock_fields(false, cx);
            cx.notify();
            return;
        }
        if record
            .roles
            .iter()
            .any(|role| role.progress != Progress::Done)
        {
            return;
        }
        let next = approval.next(
            &self.command.read(cx).text(cx),
            self.preview.as_deref(),
            self.report.as_deref(),
            record.repair_count(),
        );
        match next {
            Ok(Some(operation)) => self.execute(operation, window, cx),
            Ok(None) => {
                self.automation = None;
                self.lock_fields(false, cx);
                cx.notify();
            }
            Err(error) => {
                self.automation = None;
                self.error = Some(error.to_string());
                self.lock_fields(false, cx);
                cx.notify();
            }
        }
    }

    fn connected(&mut self, owner: WeakEntity<Workspace>, view: Entity<ConversationView>) {
        self.analysis = Some((owner, view));
    }

    pub(super) async fn adapt(
        this: &WeakEntity<Self>,
        record: &mut Record,
        team: &mut Team,
        store: TaskStore,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let first = team
            .assignments
            .first()
            .context("No agent to replan this task")?;
        let provider = record
            .roles
            .first()
            .context("Missing planning agent")?
            .provider()?;
        let target = record.target.clone();
        let worker = first.worker.clone();
        let verify = || {
            let target = target.clone();
            let worker = worker.clone();
            async move {
                target.verify()?;
                target.verify_clean(&worker, &target.base)
            }
        };
        this.update(cx, |this, cx| {
            this.busy = Some(Operation::Adapt);
            this.analysis = None;
            cx.notify();
        })?;
        cx.background_spawn(verify()).await?;
        let changes = cx
            .background_spawn({
                let record = record.clone();
                async move { record.merged_changes(&store) }
            })
            .await?;
        let response = planning_turn(
            this,
            first.workspace.clone(),
            worker.root.clone(),
            provider,
            Stage::Revise,
            format!("Revise · {}", record.goal),
            task_plan::feedback_prompt(record, task_plan::Feedback::Merged(&changes))?,
            Self::connected,
            cx,
        )
        .await?;
        cx.background_spawn(verify()).await?;
        task_plan::adjust(record, &response)?;
        for (assignment, role) in team.assignments.iter_mut().zip(&record.roles) {
            assignment.instructions = role.instructions.clone();
        }
        Ok(())
    }

    pub(super) async fn diagnose(
        this: &WeakEntity<Self>,
        cx: &mut AsyncWindowContext,
    ) -> Result<Outcome> {
        let (source, record, preview, prompt) = this.update_in(cx, |this, window, cx| {
            this.ready(window, cx)?;
            let record = this.record.clone().context("Missing task")?;
            ensure!(record.repair_count() < MAX_REPAIRS, "Repair limit reached");
            let failure = this
                .report
                .as_ref()
                .and_then(|report| report.failure.as_deref())
                .context("No failing test output")?;
            let prompt =
                task_plan::feedback_prompt(&record, task_plan::Feedback::Failure(failure))?;
            let preview = this.preview.clone().context("Missing failed preview")?;
            this.analysis = None;
            anyhow::Ok((this.source.clone(), record, preview, prompt))
        })??;
        let provider = record
            .roles
            .first()
            .context("No agent to diagnose the failure")?
            .provider()?;
        let workspace = create_isolated_workspace(source, "repair", cx).await?;
        let owner = workspace.downgrade();
        let root = cx.update(|window, cx| checked_root(&owner, window, cx))??;
        let mut worker = cx
            .background_spawn({
                let preview = preview.clone();
                async move { preview.prepare_repair(root) }
            })
            .await?;
        let response = planning_turn(
            this,
            owner.clone(),
            worker.root.clone(),
            provider,
            Stage::Diagnose,
            format!("Diagnose · {}", record.goal),
            prompt,
            Self::connected,
            cx,
        )
        .await?;
        let (mut role, reason) = task_plan::repair(&record, &response)?;
        worker.name = role.provider()?.1.into();
        worker
            .repair
            .as_mut()
            .context("Missing repair base")?
            .reason = reason;
        cx.background_spawn({
            let worker = worker.clone();
            async move {
                preview.verify()?;
                let repair = worker.repair.as_ref().context("Missing repair base")?;
                record.target.verify_clean(&worker, &repair.commit)
            }
        })
        .await?;
        this.update_in(cx, |this, window, cx| {
            this.ready(window, cx)?;
            adapter(&owner, role.provider()?, window, cx)?;
            ensure!(
                checked_root(&owner, window, cx)? == worker.root,
                "Repair workspace changed"
            );
            anyhow::Ok(())
        })??;
        role.worker = Some(worker.clone());
        let assignment = Assignment {
            worker,
            workspace: owner,
            instructions: role.instructions.clone(),
            conversation: None,
            retry_at: None,
            retry_requested: false,
        };
        Ok(Outcome::Repair(role, assignment))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approved_command_drives_check_repair_and_only_opted_in_merges() -> Result<()> {
        let fixture = crate::agent_panel::task_merge::tests::fixture()?;
        let [worker, _] = &fixture.workers;
        std::fs::write(worker.root.join("shared"), "edited\n")?;
        let preview = fixture.target.preview(&fixture.workers)?;
        let command = "echo test";
        let mut record = Record::new(fixture.target.clone(), "Export".into(), Vec::new());
        record.command = command.into();
        assert!(Mode::Manual.approval(&record).is_none());
        let approval = Mode::Verify.approval(&record).context("verification")?;
        assert!(matches!(
            approval.next(command, None, None, 0)?,
            Some(Operation::Check)
        ));
        assert!(matches!(
            approval.next(command, Some(&preview), None, 0)?,
            Some(Operation::Test)
        ));
        assert!(
            approval
                .next("another command", Some(&preview), None, 0)
                .is_err()
        );
        let mut report = gpui::block_on(preview.test(command.into()))?;
        assert!(report.passed);
        assert!(
            approval
                .next(command, Some(&preview), Some(&report), 0)?
                .is_none()
        );
        let approval = Mode::Merge.approval(&record).context("merge")?;
        assert!(matches!(
            approval.next(command, Some(&preview), Some(&report), 0)?,
            Some(Operation::AutoMerge)
        ));
        report.passed = false;
        assert!(
            approval
                .next(command, Some(&preview), Some(&report), 0)
                .is_err()
        );
        report.failure = Some("test failed".into());
        assert!(matches!(
            approval.next(command, Some(&preview), Some(&report), 0)?,
            Some(Operation::Diagnose)
        ));
        assert!(
            approval
                .next(command, Some(&preview), Some(&report), MAX_REPAIRS)
                .is_err()
        );
        Ok(())
    }
}
