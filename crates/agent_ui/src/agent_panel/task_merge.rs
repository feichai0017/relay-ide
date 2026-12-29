use std::{
    io::{Read as _, Seek as _},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context as _, Result, bail, ensure};
use futures::io::{AsyncRead, AsyncReadExt as _};
use util::command::{Stdio, new_command, new_std_command};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Target {
    pub root: PathBuf,
    pub branch: String,
    pub base: String,
    #[serde(skip)]
    pub(super) git: PathBuf,
    common: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Worker {
    pub name: String,
    pub root: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    worker: Worker,
    head: String,
    tree: String,
}

#[derive(Debug)]
pub(super) struct Preview {
    target: Target,
    inputs: Vec<Snapshot>,
    tree: String,
    commit: String,
    pub patch: String,
}

#[derive(Debug)]
pub(super) struct TestReport {
    tested_tree: String,
    pub command: String,
    pub passed: bool,
    pub log: String,
}

const GIT_ENVIRONMENT: [&str; 6] = [
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn command(binary: &Path, directory: &Path) -> Command {
    let mut command = new_std_command(binary);
    for key in GIT_ENVIRONMENT {
        command.env_remove(key);
    }
    command
        .current_dir(directory)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("--no-pager");
    command
}

fn checked(output: Output) -> Result<String> {
    ensure!(
        output.status.success(),
        "Git failed ({})\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

fn git(binary: &Path, path: &Path, arguments: &[&str]) -> Result<String> {
    checked(command(binary, path).args(arguments).output()?).with_context(|| {
        format!(
            "git {} in {}",
            arguments.first().copied().unwrap_or_default(),
            path.display()
        )
    })
}

fn ensure_normal_checkout(binary: &Path, path: &Path) -> Result<PathBuf> {
    let read = |arguments: &[&str]| git(binary, path, arguments);
    let root = read(&["rev-parse", "--show-toplevel"])?;
    ensure!(
        Path::new(&root).canonicalize()? == path.canonicalize()?,
        "The repository root changed"
    );
    let directory = PathBuf::from(read(&["rev-parse", "--absolute-git-dir"])?);
    for marker in [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "REVERT_HEAD",
        "CHERRY_PICK_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "index.lock",
    ] {
        ensure!(
            !directory.join(marker).try_exists()?,
            "Finish the current Git operation in {}",
            path.display()
        );
    }
    ensure!(
        read(&["ls-files", "-u"])?.is_empty(),
        "Resolve unmerged files in {}",
        path.display()
    );
    Ok(PathBuf::from(read(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
    ])?)
    .canonicalize()?)
}

impl Target {
    pub fn capture(git_binary: PathBuf, root: PathBuf) -> Result<Self> {
        let common = ensure_normal_checkout(&git_binary, &root)?;
        let branch = git(&git_binary, &root, &["symbolic-ref", "-q", "HEAD"])
            .context("Select a local target branch before dispatching a task")?;
        let branch = branch
            .strip_prefix("refs/heads/")
            .context("Select a local branch")?
            .to_owned();
        let base = git(
            &git_binary,
            &root,
            &["rev-parse", "--verify", "HEAD^{commit}"],
        )
        .context("Create the first commit before dispatching a task")?;
        Ok(Self {
            root,
            branch,
            base,
            git: git_binary,
            common,
        })
    }

    fn run(&self, arguments: &[&str]) -> Result<String> {
        git(&self.git, &self.root, arguments)
    }

    pub fn verify(&self) -> Result<()> {
        ensure!(
            &Self::capture(self.git.clone(), self.root.clone())? == self,
            "The target branch or commit changed. Return to {} at {:.10} or create a new task.",
            self.branch,
            self.base
        );
        Ok(())
    }

    pub fn follow(&mut self, commits: &[String]) -> Result<()> {
        let current = Self::capture(self.git.clone(), self.root.clone())?;
        ensure!(
            current.common == self.common && current.branch == self.branch,
            "The target repository or branch changed while queued"
        );
        if current.base != self.base {
            ensure!(
                commits.contains(&current.base),
                "Target HEAD moved outside this task's dependencies"
            );
            current.run(&["merge-base", "--is-ancestor", &self.base, &current.base])?;
        }
        for commit in commits {
            current
                .run(&["merge-base", "--is-ancestor", commit, &current.base])
                .context("A required commit is missing from the target branch")?;
        }
        *self = current;
        Ok(())
    }

    pub fn verify_worker(&self, worker: &Worker) -> Result<String> {
        let directory = &worker.root;
        ensure!(
            directory.canonicalize()? != self.root.canonicalize()?
                && directory.join(".git").is_file()
                && ensure_normal_checkout(&self.git, directory)? == self.common,
            "{} is no longer an isolated worktree of this repository",
            worker.name
        );
        let head = git(
            &self.git,
            directory,
            &["rev-parse", "--verify", "HEAD^{commit}"],
        )?;
        self.run(&["merge-base", "--is-ancestor", &self.base, &head])
            .with_context(|| format!("{} no longer starts from the task base", worker.name))?;
        Ok(head)
    }

    fn snapshot(&self, worker: &Worker) -> Result<Snapshot> {
        let head = self.verify_worker(worker)?;
        // Each contributor's saved files must be included without staging anything in their index.
        let directory = tempfile::tempdir()?;
        let index = directory.path().join("index");
        let staged = |arguments: &[&str]| {
            checked(
                command(&self.git, &worker.root)
                    .env("GIT_INDEX_FILE", &index)
                    .args(arguments)
                    .output()?,
            )
        };
        staged(&["read-tree", &head])?;
        staged(&["add", "-A", "--", "."])?;
        let tree = staged(&["write-tree"])?;
        Ok(Snapshot {
            worker: worker.clone(),
            head,
            tree,
        })
    }

    fn preview_commit(&self, tree: &str) -> Result<String> {
        self.run(&[
            "-c",
            "user.name=Relay Preview",
            "-c",
            "user.email=preview@relay.invalid",
            "commit-tree",
            tree,
            "-p",
            &self.base,
            "-m",
            "Relay task preview",
        ])
    }

    pub fn preview(&self, workers: &[Worker]) -> Result<Preview> {
        self.verify()?;
        ensure!(!workers.is_empty(), "No agents assigned");
        let mut inputs = Vec::new();
        let base_tree = self.run(&["rev-parse", "HEAD^{tree}"])?;
        let mut tree = base_tree.clone();
        let mut commit = self.base.clone();
        for worker in workers {
            let input = self
                .snapshot(worker)
                .with_context(|| format!("Reading {}", worker.name))?;
            let contributor = self.preview_commit(&input.tree)?;
            // Synthetic siblings force a three-way merge against the original task base,
            // even when a provider has committed some or all of its work.
            let output = command(&self.git, &self.root)
                .args([
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    &commit,
                    &contributor,
                ])
                .output()?;
            if output.status.code() == Some(1) {
                let message = String::from_utf8_lossy(&output.stdout);
                let conflicts = message.lines().skip(1).collect::<Vec<_>>().join("\n");
                bail!(
                    "Conflict adding {}. Resolve in the agent worktrees and check again.\n{conflicts}",
                    worker.name
                );
            }
            let merged =
                checked(output).context("Conflict detection requires Git 2.38 or newer")?;
            tree = merged
                .lines()
                .next()
                .context("Git returned no merge tree")?
                .to_owned();
            commit = self.preview_commit(&tree)?;
            inputs.push(input);
        }
        ensure!(tree != base_tree, "No net changes to merge");
        // Don't load an unbounded generated diff into the editor or allow a partial review.
        let mut patch_file = tempfile::tempfile()?;
        checked(
            command(&self.git, &self.root)
                .args([
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--stat",
                    "--patch",
                    &self.base,
                    &commit,
                    "--",
                ])
                .stdout(patch_file.try_clone()?)
                .output()?,
        )?;
        ensure!(
            patch_file.metadata()?.len() <= 8 * 1024 * 1024,
            "Combined diff exceeds 8 MiB. Remove generated files or split this task and check again."
        );
        patch_file.rewind()?;
        let mut bytes = Vec::new();
        patch_file.read_to_end(&mut bytes)?;
        let patch = String::from_utf8_lossy(&bytes).into_owned();
        let preview = Preview {
            target: self.clone(),
            inputs,
            tree,
            commit,
            patch,
        };
        preview.verify()?;
        Ok(preview)
    }
}

impl Preview {
    fn verify(&self) -> Result<()> {
        self.target.verify()?;
        for snapshot in &self.inputs {
            ensure!(
                &self.target.snapshot(&snapshot.worker)? == snapshot,
                "{} changed after the preview. Check conflicts and test again.",
                snapshot.worker.name
            );
        }
        Ok(())
    }

    pub async fn test(&self, script: String) -> Result<TestReport> {
        ensure!(!script.trim().is_empty(), "Enter a test command");
        self.verify()?;
        // A local clone can read the unreferenced preview commit through its alternates
        // while keeping the test runner's index, branches and hooks separate.
        let temporary = tempfile::tempdir()?;
        let checkout = temporary.path().join("checkout");
        checked(
            command(&self.target.git, &self.target.root)
                .args(["clone", "--local", "--shared", "--no-checkout", "--", "."])
                .arg(&checkout)
                .output()?,
        )?;
        let run = |arguments: &[&str]| git(&self.target.git, &checkout, arguments);
        run(&["checkout", "--detach", &self.commit])?;

        #[cfg(windows)]
        let mut process = new_command("cmd.exe");
        #[cfg(windows)]
        process.args(["/D", "/C"]);
        #[cfg(not(windows))]
        let mut process = new_command("/bin/sh");
        #[cfg(not(windows))]
        process.arg("-c");
        for key in GIT_ENVIRONMENT {
            process.env_remove(key);
        }
        let mut child = process
            .arg(&script)
            .current_dir(&checkout)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("Could not launch the test command")?;
        let stdout = child.stdout.take().context("No test output pipe")?;
        let stderr = child.stderr.take().context("No test error pipe")?;
        let (status, stdout, stderr) =
            futures::try_join!(child.status(), tail(stdout), tail(stderr))?;
        let mut log = format!("$ {script}\n{status}\n\n{stdout}\n{stderr}");
        let mut passed = status.success();
        if passed {
            if run(&["rev-parse", "HEAD"])? != self.commit
                || !run(&["status", "--porcelain", "--untracked-files=no"])?.is_empty()
            {
                log.push_str(
                    "\nTests changed tracked files or HEAD in the test checkout. Merge blocked.",
                );
                passed = false;
            }
            if let Err(error) = self.verify() {
                log.push_str(&format!("\n{error:#}"));
                passed = false;
            }
        }
        temporary
            .close()
            .context("Could not remove the temporary test checkout")?;
        Ok(TestReport {
            tested_tree: self.tree.clone(),
            command: script,
            passed,
            log,
        })
    }

    #[cfg(test)]
    fn merge(&self, goal: &str, report: &TestReport, script: &str) -> Result<String> {
        self.merge_with_checkpoint(goal, report, script, |_| Ok(()))
    }

    pub fn merge_with_checkpoint(
        &self,
        goal: &str,
        report: &TestReport,
        script: &str,
        checkpoint: impl FnOnce(&str) -> Result<()>,
    ) -> Result<String> {
        ensure!(
            report.passed && report.command == script && report.tested_tree == self.tree,
            "Run the current test command successfully first"
        );
        self.verify()?;
        let target = &self.target;
        ensure!(
            target
                .run(&[
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                    "--ignore-submodules=none"
                ])?
                .is_empty(),
            "The target has local changes. Commit or move them before merging."
        );
        let commit = target.run(&["commit-tree", &self.tree, "-p", &target.base, "-m", goal])?;
        checkpoint(&commit)?;
        target.verify()?;
        target.run(&[
            "merge",
            "--ff-only",
            "--no-autostash",
            "--no-overwrite-ignore",
            &commit,
        ])?;
        ensure!(
            target.run(&["rev-parse", "HEAD"])? == commit,
            "Unexpected target HEAD. Inspect the Git log."
        );
        Ok(commit)
    }
}

async fn tail(mut reader: impl AsyncRead + Unpin) -> std::io::Result<String> {
    const LIMIT: usize = 64 * 1024;
    let mut buffer = [0; 8192];
    let mut bytes = Vec::new();
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
        if bytes.len() > LIMIT {
            truncated = true;
            bytes.drain(..bytes.len() - LIMIT);
        }
    }
    let prefix = if truncated {
        "[Earlier output omitted]\n"
    } else {
        ""
    };
    Ok(format!("{prefix}{}", String::from_utf8_lossy(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Fixture {
        _directory: tempfile::TempDir,
        target: Target,
        workers: [Worker; 2],
    }

    fn fixture() -> Result<Fixture> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("root with spaces");
        fs::create_dir(&root)?;
        let binary = Path::new("git");
        let run = |arguments: &[&str]| git(binary, &root, arguments);
        run(&["init", "-b", "main"])?;
        run(&["config", "user.name", "Relay Test"])?;
        run(&["config", "user.email", "test@relay.invalid"])?;
        run(&["config", "commit.gpgSign", "false"])?;
        fs::write(root.join("shared"), "base\n")?;
        fs::write(root.join(".gitignore"), "ignored\n")?;
        run(&["add", "."])?;
        run(&["commit", "-m", "Base"])?;
        let workers = ["Codex", "Claude"].map(|name| Worker {
            root: directory.path().join(name),
            name: name.into(),
        });
        for worker in &workers {
            checked(
                command(binary, &root)
                    .args(["worktree", "add", "--detach"])
                    .arg(&worker.root)
                    .output()?,
            )?;
        }
        let target = Target::capture(binary.into(), root)?;
        Ok(Fixture {
            _directory: directory,
            target,
            workers,
        })
    }

    #[test]
    fn combines_committed_staged_and_new_files_without_touching_indexes() -> Result<()> {
        let fixture = fixture()?;
        let target = &fixture.target;
        let [first, second] = &fixture.workers;
        fs::write(first.root.join("shared"), "Codex\n")?;
        git(&target.git, &first.root, &["commit", "-am", "Agent commit"])?;
        fs::write(second.root.join("new file"), "staged\n")?;
        git(&target.git, &second.root, &["add", "new file"])?;
        fs::write(second.root.join("new file"), "final\n")?;
        fs::write(second.root.join("extra"), "Claude\n")?;
        fs::write(second.root.join("ignored"), "local\n")?;
        let preview = target.preview(&fixture.workers)?;
        assert!(preview.patch.contains("+final"));
        assert!(!preview.patch.contains("+local"));
        assert_eq!(target.run(&["rev-parse", "HEAD"])?, target.base);
        assert_eq!(
            git(&target.git, &second.root, &["show", ":new file"])?,
            "staged"
        );
        #[cfg(unix)]
        let script = "grep -q Codex shared && grep -q Claude extra && grep -q final 'new file' && test ! -e ignored && echo success && touch test-artifact";
        #[cfg(windows)]
        let script = "findstr Codex shared && findstr Claude extra && echo success";
        let report = gpui::block_on(preview.test(script.into()))?;
        assert!(
            report.passed && report.log.contains("success"),
            "{}",
            report.log
        );
        assert!(!target.root.join("test-artifact").exists());
        let merged = preview.merge("Implement task", &report, script)?;
        assert_eq!(target.run(&["rev-parse", "HEAD"])?, merged);
        assert_eq!(target.run(&["rev-parse", "HEAD^"])?, target.base);
        assert_eq!(fs::read_to_string(target.root.join("new file"))?, "final\n");
        assert!(target.run(&["status", "--porcelain"])?.is_empty());
        assert!(preview.merge("Repeat", &report, script).is_err());
        Ok(())
    }

    #[test]
    fn combines_independent_edits_to_the_same_file() -> Result<()> {
        let fixture = fixture()?;
        let [first, second] = &fixture.workers;
        fs::write(first.root.join("shared"), "prefix\nbase\n")?;
        fs::write(second.root.join("shared"), "base\nsuffix\n")?;
        let preview = fixture.target.preview(&fixture.workers)?;
        let merged = fixture
            .target
            .run(&["show", &format!("{}:shared", preview.commit)])?;
        assert_eq!(merged, "prefix\nbase\nsuffix");
        assert_eq!(
            fs::read_to_string(fixture.target.root.join("shared"))?,
            "base\n"
        );
        Ok(())
    }

    #[test]
    fn conflicts_name_the_path_and_leave_the_target_clean() -> Result<()> {
        let fixture = fixture()?;
        for worker in &fixture.workers {
            fs::write(worker.root.join("shared"), &worker.name)?;
        }
        let error = fixture
            .target
            .preview(&fixture.workers)
            .expect_err("conflict");
        assert!(error.to_string().contains("shared"), "{error:#}");
        assert_eq!(
            fixture.target.run(&["rev-parse", "HEAD"])?,
            fixture.target.base
        );
        assert!(fixture.target.run(&["status", "--porcelain"])?.is_empty());
        Ok(())
    }

    #[test]
    fn blocks_failed_tests_stale_results_and_dirty_targets() -> Result<()> {
        let fixture = fixture()?;
        let target = &fixture.target;
        let [first, second] = &fixture.workers;
        fs::write(first.root.join("shared"), "update\n")?;
        let preview = target.preview(&fixture.workers)?;
        let failed = gpui::block_on(preview.test("exit 7".into()))?;
        assert!(!failed.passed);
        assert!(preview.merge("Task", &failed, "exit 7").is_err());
        let modified = gpui::block_on(preview.test("echo change > shared".into()))?;
        assert!(!modified.passed);
        let script = "echo passed";
        let report = gpui::block_on(preview.test(script.into()))?;
        assert!(report.passed);
        assert!(preview.merge("Task", &report, "echo other").is_err());
        fs::write(target.root.join("shared"), "user edit\n")?;
        assert!(preview.merge("Task", &report, script).is_err());
        assert_eq!(
            fs::read_to_string(target.root.join("shared"))?,
            "user edit\n"
        );
        fs::write(target.root.join("shared"), "base\n")?;
        fs::write(second.root.join("late"), "late change\n")?;
        assert!(preview.merge("Task", &report, script).is_err());
        let updated = target.preview(&fixture.workers)?;
        assert!(updated.merge("New result", &report, script).is_err());
        target.run(&["switch", "-c", "other"])?;
        assert!(target.verify().is_err());
        assert_eq!(target.run(&["rev-parse", "HEAD"])?, target.base);
        Ok(())
    }
}
