use std::{
    fs::{self, File},
    io::Write as _,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    agent_hub::PROVIDERS,
    task_merge::{Target, Worker},
    task_usage::{Ledger, Totals},
};

pub(super) const MAX_REPAIRS: usize = 2;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Dependency {
    pub id: Uuid,
    pub root: PathBuf,
    pub branch: String,
    pub title: String,
}

impl Dependency {
    pub fn label(&self) -> String {
        let name = self.root.file_name().unwrap_or(self.root.as_os_str());
        format!(
            "{} · {} · {:.8}",
            name.to_string_lossy(),
            self.title,
            self.id.to_string()
        )
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum Progress {
    Pending,
    Running,
    Failed,
    Stopped,
    Done,
}

impl Progress {
    pub fn resumable(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Role {
    pub provider: String,
    pub instructions: String,
    pub worker: Option<Worker>,
    pub attempts: u32,
    pub retries: u8,
    pub progress: Progress,
    pub session: Option<String>,
}

impl Role {
    pub fn new(provider: &str, instructions: String) -> Self {
        Self {
            provider: provider.into(),
            instructions,
            worker: None,
            attempts: 0,
            retries: 0,
            progress: Progress::Pending,
            session: None,
        }
    }

    pub fn provider(&self) -> Result<(&'static str, &'static str)> {
        PROVIDERS
            .into_iter()
            .find(|(id, _)| *id == self.provider)
            .context("Unknown agent in saved task")
    }

    pub fn retry_delay(&self, limit: u8) -> Option<Duration> {
        (self.progress == Progress::Failed && self.retries < limit)
            .then(|| Duration::from_secs(2 << self.retries.min(2)))
    }

    pub fn start(&mut self, automatic: bool) -> Result<()> {
        ensure!(
            self.progress != Progress::Done,
            "Completed assignment cannot be replayed"
        );
        if automatic {
            ensure!(
                self.progress == Progress::Failed,
                "Only failures can be retried automatically"
            );
            self.retries = self.retries.saturating_add(1);
        }
        self.attempts = self.attempts.saturating_add(1);
        self.progress = Progress::Running;
        self.session = None;
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Plan {
    pub requirement: String,
    pub steps: Vec<Dependency>,
}

impl Plan {
    pub fn id(&self) -> Option<Uuid> {
        self.steps.first().map(|step| step.id)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Record {
    pub version: u8,
    pub id: Uuid,
    pub created: i64,
    pub target: Target,
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjustment: Option<String>,
    #[serde(default, skip_serializing_if = "Ledger::is_empty")]
    pub usage: Ledger,
    pub command: String,
    pub dependencies: Vec<Dependency>,
    pub roles: Vec<Role>,
    pub retry_limit: u8,
    pub handoff: Option<String>,
    pub merging: Option<String>,
    pub merged: Option<String>,
}

impl Record {
    pub fn new(target: Target, goal: String, roles: Vec<Role>) -> Self {
        Self {
            id: Uuid::new_v4(),
            version: 1,
            created: chrono::Utc::now().timestamp_millis(),
            target,
            roles,
            goal,
            plan: None,
            adjustment: None,
            usage: Ledger::default(),
            command: String::new(),
            retry_limit: 0,
            dependencies: Vec::new(),
            handoff: None,
            merging: None,
            merged: None,
        }
    }

    pub fn repair_count(&self) -> usize {
        self.roles
            .iter()
            .filter(|role| {
                role.worker
                    .as_ref()
                    .is_some_and(|worker| worker.repair.is_some())
            })
            .count()
    }

    pub fn dependency(&self) -> Dependency {
        Dependency {
            id: self.id,
            root: self.target.root.clone(),
            branch: self.target.branch.clone(),
            title: util::truncate_and_trailoff(self.goal.lines().next().unwrap_or_default(), 46)
                .into(),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && self.target.root.is_absolute(),
            "Invalid task version or target"
        );
        ensure!(
            !self.roles.is_empty() && self.retry_limit <= 2,
            "Invalid assignments or retry limit"
        );
        let mut providers = collections::HashSet::default();
        let mut paths = collections::HashSet::default();
        let mut repairs = 0;
        for role in &self.roles {
            let (id, name) = role.provider()?;
            if let Some(repair) = role
                .worker
                .as_ref()
                .and_then(|worker| worker.repair.as_ref())
            {
                repairs += 1;
                ensure!(
                    providers.contains(id)
                        && repairs <= MAX_REPAIRS
                        && !repair.reason.trim().is_empty(),
                    "Invalid repair assignment"
                );
            } else {
                ensure!(
                    repairs == 0 && providers.insert(id),
                    "Duplicate or misplaced provider in task"
                );
            }
            if let Some(worker) = &role.worker {
                ensure!(
                    worker.root.is_absolute() && worker.name == name && paths.insert(&worker.root),
                    "Invalid or duplicate agent worktree"
                );
            } else {
                ensure!(role.progress == Progress::Pending, "Missing saved worktree");
            }
        }
        let mut dependencies = collections::HashSet::default();
        for parent in &self.dependencies {
            ensure!(
                self.id != parent.id && dependencies.insert(parent.id),
                "Invalid task dependency"
            );
        }
        if let Some(plan) = &self.plan {
            let index = plan
                .steps
                .iter()
                .position(|step| step == &self.dependency())
                .context("Missing step in saved plan")?;
            ensure!(
                self.dependencies
                    .iter()
                    .all(|parent| { plan.steps.iter().take(index).any(|step| step == parent) }),
                "Invalid plan dependency"
            );
        }
        Ok(())
    }

    pub fn recover_merge(&mut self) -> Result<()> {
        if let Some(commit) = self.merging.clone() {
            let mut expected = self.target.clone();
            expected.base = commit.clone();
            if expected.verify().is_ok() {
                self.merged = Some(commit);
            } else {
                self.target
                    .verify()
                    .context("Merge interrupted. Verify the target branch before resuming")?;
            }
            self.merging = None;
        }
        Ok(())
    }

    pub fn merged_changes(&self, store: &TaskStore) -> Result<Vec<String>> {
        let mut changes = Vec::new();
        for dependency in &self.dependencies {
            let mut parent = store.read(dependency.id)?;
            ensure!(
                parent.dependency() == *dependency
                    && self.plan.is_some()
                    && parent.plan == self.plan,
                "Upstream plan changed"
            );
            let commit = parent.merged.context("Upstream task has not merged")?;
            parent.target.git = self.target.git.clone();
            let stat = parent.target.change_summary(&commit)?;
            changes.push(format!("{} at {commit}\n{stat}", dependency.label()));
        }
        Ok(changes)
    }

    pub fn release(&mut self, store: &TaskStore) -> Result<bool> {
        if self.handoff.is_some() {
            self.target.verify()?;
            return Ok(true);
        }
        let mut local = Vec::new();
        let mut handoff = Vec::new();
        for dependency in &self.dependencies {
            let parent = store.read(dependency.id)?;
            ensure!(parent.dependency() == *dependency, "Upstream task changed");
            let Some(commit) = &parent.merged else {
                return Ok(false);
            };
            ensure!(
                [40, 64].contains(&commit.len())
                    && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "Invalid upstream commit"
            );
            if dependency.root == self.target.root {
                ensure!(
                    dependency.branch == self.target.branch,
                    "Select dependencies on the same target branch"
                );
                local.push(commit.clone());
            }
            // A dependency can use a different provider. Keep its prompts and filesystem paths private.
            handoff.push(format!(
                "{} on {} at {commit} (tests passed, repair count {})",
                dependency.label(),
                dependency.branch,
                parent.repair_count()
            ));
        }
        self.target.follow(&local)?;
        self.handoff = Some(handoff.join("\n"));
        Ok(true)
    }
}

#[derive(Clone)]
pub(super) struct TaskStore {
    directory: PathBuf,
}

impl TaskStore {
    pub fn local() -> Self {
        Self {
            directory: paths::data_dir().join("relay-tasks"),
        }
    }

    fn path(&self, id: Uuid) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }

    fn read(&self, id: Uuid) -> Result<Record> {
        let record: Record = serde_json::from_reader(
            File::open(self.path(id)).with_context(|| format!("Cannot open saved task {id}"))?,
        )
        .with_context(|| format!("Cannot read saved task {id}"))?;
        ensure!(record.id == id, "Saved task ID mismatch");
        record.validate()?;
        if let Some(first) = record.plan.as_ref().and_then(Plan::id) {
            ensure!(self.path(first).try_exists()?, "Incomplete plan");
        }
        Ok(record)
    }

    pub fn peers(&self, record: &Record) -> Result<Totals> {
        let mut total = Totals::default();
        if let Some(plan) = &record.plan
            && record.usage.budget.limited()
        {
            for step in &plan.steps {
                if step.id == record.id {
                    continue;
                }
                let peer = self
                    .read(step.id)
                    .context("Cannot verify the shared plan budget")?;
                ensure!(
                    peer.plan.as_ref() == Some(plan) && peer.dependency() == *step,
                    "Budget belongs to a different plan"
                );
                total.combine(&peer.usage.total());
            }
        }
        Ok(total)
    }

    pub fn list(&self, root: &Path) -> Result<Vec<Record>> {
        if !self.directory.try_exists()? {
            return Ok(Vec::new());
        }
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| Uuid::parse_str(stem).ok())
            else {
                continue;
            };
            match self.read(id) {
                Ok(record) if record.target.root == root => records.push(record),
                Ok(_) => {}
                Err(error) => log::error!("Skipping invalid task {id}: {error:#}"),
            }
        }
        records.sort_by_key(|task| task.created);
        Ok(records)
    }

    pub fn publish(&self, mut records: Vec<Record>) -> Result<Vec<(Record, Lease)>> {
        let plan = records
            .first()
            .and_then(|record| record.plan.as_ref())
            .context("Empty plan")?;
        ensure!(
            plan.steps
                .iter()
                .cloned()
                .eq(records.iter().map(Record::dependency))
                && records
                    .iter()
                    .all(|record| record.plan.as_ref() == Some(plan)),
            "Incomplete plan"
        );
        // The first step doubles as the publication marker. A crash partway through
        // creation must never expose a runnable prefix of an uncommitted plan.
        let mut saved: Vec<(Record, Lease)> = Vec::new();
        while let Some(mut record) = records.pop() {
            match self.acquire(&mut record, false) {
                Ok(lease) => saved.push((record, lease)),
                Err(error) => {
                    for (task, _lease) in saved {
                        if let Err(cleanup) = fs::remove_file(self.path(task.id)) {
                            log::error!("Cleaning up unpublished step {}: {cleanup}", task.id);
                        }
                    }
                    return Err(error);
                }
            }
        }
        saved.reverse();
        Ok(saved)
    }

    pub fn acquire(&self, record: &mut Record, resume: bool) -> Result<Lease> {
        record.validate()?;
        fs::create_dir_all(&self.directory)?;
        // Lock a stable sidecar. The JSON inode changes on every atomic replacement.
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path(record.id).with_extension("lock"))?;
        lock.try_lock()
            .context("This task is active in another window")?;
        if resume {
            let mut saved = self.read(record.id)?;
            ensure!(
                saved.target.root == record.target.root,
                "Saved task target changed"
            );
            saved.target.git = record.target.git.clone();
            saved.recover_merge()?;
            saved.usage.interrupted();
            *record = saved;
        } else {
            ensure!(!self.path(record.id).try_exists()?, "Task already exists");
        }
        let lease = Lease {
            store: self.clone(),
            id: record.id,
            _lock: lock,
        };
        lease.save(record)?;
        Ok(lease)
    }
}

pub(super) struct Lease {
    pub store: TaskStore,
    id: Uuid,
    _lock: File,
}

impl Lease {
    pub fn save(&self, record: &Record) -> Result<()> {
        ensure!(self.id == record.id, "Cannot write another task");
        record.validate()?;
        let mut file = tempfile::NamedTempFile::new_in(&self.store.directory)?;
        serde_json::to_writer_pretty(&mut file, record)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(self.store.path(self.id))
            .context("Could not replace saved task")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use util::command::new_std_command;

    use super::super::task_plan::{Destination, parse, prompt};
    use serde_json::json;

    #[test]
    fn replan_preserves_the_contract_and_only_revises_pending_assignments() -> Result<()> {
        use super::super::task_plan::adjust;

        let directory = tempfile::tempdir()?;
        let mut records = parse("导入", &catalog(directory.path())?, &proposal().to_string())?;
        let mut task = records.pop().context("pending step")?;
        let original = task.clone();
        for invalid in [
            json!({"action":"revise","reason":"new","assignments":[]}),
            json!({"action":"revise","reason":"new","assignments":[{"agent":"Codex","instructions":"install"}]}),
            json!({"action":"keep","reason":"ok","command":"echo changed"}),
            json!({"action":"pause","reason":"Need approval"}),
        ] {
            assert!(adjust(&mut task, &invalid.to_string()).is_err());
            assert_eq!(task, original);
        }
        let reply = json!({"action":"revise","reason":"接口返回了空数组","assignments":[{"agent":"Claude Code","instructions":"补充空数组测试"}]}).to_string();
        adjust(&mut task, &reply)?;
        assert_eq!(task.dependencies, original.dependencies);
        assert_eq!(task.target, original.target);
        assert!(
            task.adjustment
                .as_deref()
                .is_some_and(|reason| reason.contains("空数组"))
        );
        let role = task.roles.first_mut().context("missing agent")?;
        assert_eq!(role.instructions, "补充空数组测试");
        role.start(false)?;
        assert!(adjust(&mut task, &reply).is_err());
        assert!(adjust(records.first_mut().context("root")?, &reply).is_err());
        Ok(())
    }

    #[test]
    fn diagnosis_filters_output_and_can_only_append_bounded_repairs_to_the_team() -> Result<()> {
        use super::super::{
            task_merge::Repair,
            task_plan::{Feedback, feedback_prompt, repair},
        };

        let directory = tempfile::tempdir()?;
        let mut record = task(&directory.path().join("main"), "Export")?;
        record.command = "echo private-command".into();
        let output = format!(
            "{}\nAPI_KEY=private-value\nAuthorization: Bearer private-value\nmissing header",
            "出错\n".repeat(3000)
        );
        let prompt = feedback_prompt(&record, Feedback::Failure(&output))?;
        assert!(prompt.contains("missing header") && prompt.contains("[redacted]"));
        assert!(!prompt.contains("private-value") && !prompt.contains("private-command"));
        assert!(prompt.len() < 9000);
        for invalid in [
            json!({"action":"repair","reason":"test","agent":"Antigravity","instructions":"fix"}),
            json!({"action":"repair","reason":"test","agent":"Codex","instructions":"fix","command":"true"}),
            json!({"action":"pause","reason":"Credentials required"}),
            json!({"action":"keep","reason":"ok"}),
        ] {
            assert!(repair(&record, &invalid.to_string()).is_err());
        }
        let legacy = serde_json::to_string(&record)?;
        assert!(!legacy.contains("adjustment") && !legacy.contains("automation"));
        let restored: Record = serde_json::from_str(&legacy)?;
        restored.validate()?;
        assert!(restored.adjustment.is_none() && restored.repair_count() == 0);
        let decision = json!({"action":"repair","reason":"missing header","agent":"Codex","instructions":"Add the header."});
        for attempt in 1..=MAX_REPAIRS + 1 {
            let (mut fix, reason) = repair(&record, &decision.to_string())?;
            assert!(fix.instructions.contains("Add the header."));
            fix.worker = Some(Worker {
                root: directory.path().join(attempt.to_string()),
                name: "Codex".into(),
                repair: Some(Repair {
                    commit: record.target.base.clone(),
                    tree: "a".repeat(40),
                    reason,
                }),
            });
            record.roles.push(fix);
            assert_eq!(record.repair_count(), attempt);
            assert_eq!(record.validate().is_ok(), attempt <= MAX_REPAIRS);
        }
        Ok(())
    }

    fn proposal() -> serde_json::Value {
        json!({"tasks":[
            {"id":3,"repo":1,"title":"集成测试","after":[2],
             "assignments":[{"agent":"Claude Code","instructions":"覆盖空输入用例"}]},
            {"id":1,"repo":1,"title":"导入接口","after":[],
             "assignments":[{"agent":"Codex","instructions":"解析请求"},
                            {"agent":"Claude Code","instructions":"添加路由"}]},
            {"id":2,"repo":2,"title":"客户端","after":[],
             "assignments":[{"agent":"Antigravity","instructions":"实现客户端接口"}]}
        ]})
    }

    fn catalog(root: &Path) -> Result<Vec<Destination>> {
        Ok(vec![
            Destination {
                target: task(&root.join("api"), "API")?.target,
                agents: vec!["Codex", "Claude Code"],
            },
            Destination {
                target: task(&root.join("client"), "Client")?.target,
                agents: vec!["Antigravity"],
            },
        ])
    }

    #[test]
    fn plan_sorts_branches_links_same_target_and_recovers_after_restart() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = TaskStore {
            directory: directory.path().join("tasks"),
        };
        let catalog = catalog(directory.path())?;
        let goal = "增加批量导入";
        let message = prompt(goal, &catalog)?;
        assert!(message.contains(goal) && message.contains("Antigravity"));
        assert!(!message.contains(&directory.path().display().to_string()));
        let json = format!("计划已生成。\n```json\n{}\n```", proposal());
        let records = parse(goal, &catalog, &json)?;
        let [api, client, tests] = records.as_slice() else {
            anyhow::bail!("expected three tasks");
        };
        assert_eq!(api.goal, "导入接口");
        assert_eq!(api.roles.len(), 2);
        assert!(api.dependencies.is_empty() && client.dependencies.is_empty());
        assert_eq!(tests.dependencies, [client.dependency(), api.dependency()]);
        assert_eq!(
            tests.roles.first().context("role")?.provider,
            agent_servers::CLAUDE_AGENT_ID
        );
        assert!(
            records
                .iter()
                .all(|record| record.command.is_empty() && record.retry_limit == 0)
        );
        let mut pending = tests.clone();
        let mut saved = store.publish(records)?;
        assert!(!pending.release(&store)?);
        for (record, lease) in saved.iter_mut().take(2) {
            assert!(record.release(&store)?);
            fs::write(
                record.target.root.join("contract.json"),
                "private file contents",
            )?;
            git(&record.target.root, &["add", "contract.json"])?;
            git(&record.target.root, &["commit", "-m", &record.goal])?;
            record.merged = Some(git(&record.target.root, &["rev-parse", "HEAD"])?);
            lease.save(record)?;
        }
        drop(saved);
        let _lease = store.acquire(&mut pending, true)?;
        assert!(pending.release(&store)?);
        assert_eq!(
            pending.target.base,
            git(&pending.target.root, &["rev-parse", "HEAD"])?
        );
        assert_eq!(pending.plan.as_ref().context("plan")?.requirement, goal);
        let summaries = pending.merged_changes(&store)?;
        assert_eq!(summaries.len(), 2);
        for summary in &summaries {
            assert!(summary.contains("contract.json"));
            assert!(!summary.contains("private file contents"));
            assert!(!summary.contains(&directory.path().display().to_string()));
        }
        let handoff = pending.handoff.context("handoff")?;
        assert!(!handoff.contains("contract.json"));
        assert!(
            handoff.contains("导入接口") && handoff.contains("客户端") && !handoff.contains(goal)
        );
        Ok(())
    }

    #[test]
    fn shared_budget_counts_other_repositories_once_and_survives_reopening() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = TaskStore {
            directory: directory.path().join("tasks"),
        };
        let mut records = parse("Plan", &catalog(directory.path())?, &proposal().to_string())?;
        for record in &mut records {
            record.usage.budget = serde_json::from_value(json!({"tokens":100}))?;
        }
        let mut saved = store.publish(records)?;
        let [(first, lease), (second, _), ..] = saved.as_mut_slice() else {
            anyhow::bail!("expected parallel tasks")
        };
        assert_ne!(first.target.root, second.target.root);
        first.usage.runs.push(serde_json::from_value(json!({
            "provider":"codex-acp", "stage":"Plan","started":42, "finished":true,"milliseconds":1500,"tokens":60
        }))?);
        lease.save(first)?;
        second.usage.check(&store.peers(second)?)?;
        first.usage.check(&store.peers(first)?)?;
        first.usage.runs.push(serde_json::from_value(json!({
            "provider":"antigravity-acp", "stage":"Revise","started":2000, "finished":false,"milliseconds":900,"tokens":40
        }))?);
        lease.save(first)?;
        assert!(second.usage.check(&store.peers(second)?).is_err());
        let mut resumed = first.clone();
        drop(saved);
        let _lease = store.acquire(&mut resumed, true)?;
        assert!(resumed.usage.runs.iter().all(|run| run.finished));
        assert!(resumed.usage.check(&store.peers(&resumed)?).is_err());
        Ok(())
    }

    #[test]
    fn plan_rejects_cycles_unauthorized_targets_agents_or_shell_commands() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let catalog = catalog(directory.path())?;
        for (path, value) in [
            ("/tasks/0/after", json!([3])),
            ("/tasks/0/after", json!([1, 1])),
            ("/tasks/0/after", json!([99])),
            ("/tasks/2/after", json!([3])),
            ("/tasks/2/id", json!(1)),
            ("/tasks/0/repo", json!(3)),
            ("/tasks/0/repo", json!(0)),
            ("/tasks/0/title", json!("   ")),
            ("/tasks/1/assignments/0/agent", json!("Claude Code")),
            ("/tasks/1/assignments/0/instructions", json!("")),
            ("/tasks/2/assignments/0/agent", json!("Codex")),
            ("/tasks/2/assignments/0/agent", json!("Custom")),
            ("/tasks/2/assignments", json!([])),
        ] {
            let mut invalid = proposal();
            *invalid.pointer_mut(path).context("proposal field")? = value;
            assert!(
                parse("goal", &catalog, &invalid.to_string()).is_err(),
                "{path}"
            );
        }
        let mut invalid = proposal();
        invalid
            .pointer_mut("/tasks/1")
            .context("step")?
            .as_object_mut()
            .context("object")?
            .insert("command".into(), json!("echo unexpected"));
        for bad in [
            invalid.to_string(),
            "bad reply".into(),
            json!({"tasks":[]}).to_string(),
            "x".repeat(150_000),
        ] {
            assert!(parse("goal", &catalog, &bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn unpublished_steps_are_hidden_and_batch_failure_rolls_back() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = TaskStore {
            directory: directory.path().join("tasks"),
        };
        let catalog = catalog(directory.path())?;
        let mut records = parse("Goal", &catalog, &proposal().to_string())?;
        let mut interrupted = records.last().context("task")?.clone();
        let lease = store.acquire(&mut interrupted, false)?;
        assert!(store.read(interrupted.id).is_err());
        assert!(store.list(&interrupted.target.root)?.is_empty());
        drop(lease);
        let mut batch = parse("Different goal", &catalog, &proposal().to_string())?;
        batch.first_mut().context("first")?.roles.clear();
        let paths = batch
            .iter()
            .map(|record| store.path(record.id))
            .collect::<Vec<_>>();
        assert!(store.publish(batch).is_err());
        assert!(paths.iter().all(|path| !path.exists()));
        records.pop();
        assert!(store.publish(records).is_err());
        Ok(())
    }

    fn git(root: &Path, arguments: &[&str]) -> Result<String> {
        let result = new_std_command("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Relay Test",
                "-c",
                "user.email=test@relay.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(arguments)
            .output()?;
        ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(String::from_utf8(result.stdout)?.trim().to_owned())
    }

    fn role() -> Role {
        Role {
            provider: agent_servers::CODEX_ID.into(),
            instructions: "Implement API".into(),
            worker: None,
            attempts: 0,
            retries: 0,
            progress: Progress::Pending,
            session: None,
        }
    }

    fn task(root: &Path, goal: &str) -> Result<Record> {
        if !root.exists() {
            fs::create_dir(root)?;
            git(root, &["init", "-b", "main"])?;
            git(root, &["commit", "--allow-empty", "-m", "Base"])?;
        }
        Ok(Record {
            version: 1,
            id: Uuid::new_v4(),
            created: 0,
            target: Target::capture("git".into(), root.to_owned())?,
            goal: goal.into(),
            plan: None,
            adjustment: None,
            usage: Ledger::default(),
            command: "echo passed".into(),
            dependencies: Vec::new(),
            roles: vec![role()],
            retry_limit: 1,
            handoff: None,
            merging: None,
            merged: None,
        })
    }

    #[test]
    fn retries_are_bounded_and_never_replay_completed_or_stopped_work() -> Result<()> {
        let mut role = role();
        role.start(false)?;
        assert_eq!(role.retry_delay(2), None);
        role.progress = Progress::Failed;
        assert_eq!(role.retry_delay(0), None);
        assert_eq!(role.retry_delay(2), Some(Duration::from_secs(2)));
        role.start(true)?;
        role.progress = Progress::Failed;
        assert_eq!(role.retry_delay(1), None);
        assert_eq!(role.retry_delay(2), Some(Duration::from_secs(4)));
        role.start(true)?;
        role.progress = Progress::Failed;
        assert_eq!(role.retry_delay(2), None);
        assert_eq!(role.attempts, 3);
        for progress in [Progress::Stopped, Progress::Done] {
            role.progress = progress;
            assert_eq!(role.retry_delay(2), None);
            assert!(role.start(true).is_err());
        }
        assert!(role.start(false).is_err());
        Ok(())
    }

    #[test]
    fn restart_preserves_attempts_and_worktrees_and_excludes_a_second_runner() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("root");
        let store = TaskStore {
            directory: directory.path().join("tasks"),
        };
        let mut record = task(&root, "Ship feature")?;
        let lease = store.acquire(&mut record, false)?;
        let mut stale = record.clone();
        let role = record.roles.first_mut().context("assignment")?;
        role.worker = Some(Worker {
            name: "Codex".into(),
            root: directory.path().join("worker"),
            repair: None,
        });
        role.start(false)?;
        role.session = Some("session-id".into());
        role.progress = Progress::Done;
        lease.save(&record)?;
        assert!(store.acquire(&mut stale, true).is_err());
        drop(lease);
        let loaded = store.list(&root)?;
        assert_eq!(loaded.len(), 1);
        assert!(
            loaded
                .first()
                .context("task")?
                .target
                .git
                .as_os_str()
                .is_empty()
        );
        assert!(store.list(directory.path())?.is_empty());
        let _lease = store.acquire(&mut stale, true)?;
        assert_eq!(stale, record);
        assert!(
            stale
                .roles
                .first_mut()
                .context("assignment")?
                .start(false)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn release_waits_for_all_repositories_and_follows_only_the_expected_local_merge() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("app");
        let store = TaskStore {
            directory: directory.path().join("tasks"),
        };
        let mut local = task(&root, "Add UI")?;
        let mut remote = task(&directory.path().join("service"), "API contract")?;
        let mut queued = task(&root, "Integration")?;
        let local_lease = store.acquire(&mut local, false)?;
        let remote_lease = store.acquire(&mut remote, false)?;
        queued.dependencies = vec![local.dependency(), remote.dependency()];
        assert!(!queued.release(&store)?);
        git(&root, &["commit", "--allow-empty", "-m", "UI"])?;
        let commit = git(&root, &["rev-parse", "HEAD"])?;
        local.merged = Some(commit.clone());
        local_lease.save(&local)?;
        assert!(!queued.release(&store)?);
        git(
            &remote.target.root,
            &["commit", "--allow-empty", "-m", "Service"],
        )?;
        remote.merged = Some(git(&remote.target.root, &["rev-parse", "HEAD"])?);
        remote_lease.save(&remote)?;
        let mut stale = queued.clone();
        assert!(queued.release(&store)?);
        assert_eq!(queued.target.base, commit);
        let handoff = queued.handoff.context("handoff")?;
        assert!(handoff.contains("API contract") && handoff.contains(&commit));
        assert!(!handoff.contains("Implement API") && !handoff.contains("echo passed"));
        git(&root, &["commit", "--allow-empty", "-m", "Unrelated"])?;
        assert!(stale.release(&store).is_err());
        Ok(())
    }

    #[test]
    fn interrupted_merge_is_reconciled_only_at_the_exact_recorded_commit() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut record = task(&directory.path().join("project"), "Finish")?;
        let root = record.target.root.clone();
        record.merging = Some("a".repeat(40));
        record.recover_merge()?;
        assert!(record.merged.is_none() && record.merging.is_none());
        git(&root, &["commit", "--allow-empty", "-m", "Approved"])?;
        record.merging = Some("b".repeat(40));
        assert!(record.recover_merge().is_err());
        let commit = git(&root, &["rev-parse", "HEAD"])?;
        record.merging = Some(commit.clone());
        record.recover_merge()?;
        assert_eq!(record.merged, Some(commit));
        Ok(())
    }

    #[test]
    fn missing_corrupt_or_self_dependencies_cannot_release_a_task() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = TaskStore {
            directory: directory.path().join("tasks"),
        };
        let mut record = task(&directory.path().join("project"), "Feature")?;
        record.dependencies.push(record.dependency());
        assert!(store.acquire(&mut record, false).is_err());
        let parent = task(&directory.path().join("parent"), "Service")?;
        record.dependencies = vec![parent.dependency()];
        let _lease = store.acquire(&mut record, false)?;
        assert!(record.release(&store).is_err());
        fs::write(store.path(parent.id), "{")?;
        assert!(record.release(&store).is_err());
        assert_eq!(store.list(&record.target.root)?.len(), 1);
        Ok(())
    }
}
