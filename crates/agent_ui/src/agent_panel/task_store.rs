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
};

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
pub(super) struct Record {
    pub version: u8,
    pub id: Uuid,
    pub created: i64,
    pub target: Target,
    pub goal: String,
    pub command: String,
    pub dependencies: Vec<Dependency>,
    pub roles: Vec<Role>,
    pub retry_limit: u8,
    pub handoff: Option<String>,
    pub merging: Option<String>,
    pub merged: Option<String>,
}

impl Record {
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
        for role in &self.roles {
            let (id, name) = role.provider()?;
            ensure!(providers.insert(id), "Duplicate provider in task");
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
            let Some(commit) = parent.merged else {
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
                "{} on {} at {commit}",
                dependency.label(),
                dependency.branch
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
        Ok(record)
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
