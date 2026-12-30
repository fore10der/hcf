use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::error::{FactoryError, Result};
use crate::task_lock::TaskLock;

/// Thin wrapper over the Git CLI (technical decision: Git CLI, not libgit2).
///
/// All repository mutations performed here are factory-owned; the executor
/// never runs Git lifecycle commands itself (R25/R29).
pub struct Git {
    bin: String,
}

struct CommandOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Default for Git {
    fn default() -> Self {
        Self::new()
    }
}

/// Lock-contention retry schedule (R11): at most `LOCK_RETRY_ATTEMPTS`
/// invocations, waiting `LOCK_RETRY_BASE_DELAY` and then twice that between
/// them. Git lock files are held for milliseconds, so a short bounded window
/// clears genuine contention without pinning a concurrency slot; contention
/// that outlasts the window is a real failure and propagates.
const LOCK_RETRY_ATTEMPTS: usize = 3;
const LOCK_RETRY_BASE_DELAY: Duration = Duration::from_millis(25);

/// Kills a factory-owned Git process group when its future is cancelled
/// (for example on worker shutdown), leaving unrelated Git processes alone
/// (R3). Disarmed after a normal wait.
#[cfg(unix)]
struct GitProcessGuard {
    pgid: Option<i32>,
}

#[cfg(unix)]
impl GitProcessGuard {
    fn new(pgid: Option<i32>) -> Self {
        Self { pgid }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

#[cfg(unix)]
impl Drop for GitProcessGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(not(unix))]
struct GitProcessGuard;

#[cfg(not(unix))]
impl GitProcessGuard {
    fn new(_pgid: Option<i32>) -> Self {
        Self
    }

    fn disarm(&mut self) {}
}

impl Git {
    pub fn new() -> Self {
        Self {
            bin: std::env::var("FACTORY_GIT").unwrap_or_else(|_| "git".to_string()),
        }
    }

    /// Use an explicit Git binary (tests inject a scripted fake through it).
    pub fn with_bin(bin: impl Into<String>) -> Self {
        Self { bin: bin.into() }
    }

    async fn run(&self, dir: Option<&Path>, args: &[&str]) -> Result<String> {
        let out = self.run_output(dir, args, None).await?;
        if !out.success {
            return Err(FactoryError::Git {
                args: args.join(" "),
                stderr: out.stderr.trim().to_string(),
            });
        }
        Ok(out.stdout.trim().to_string())
    }

    async fn run_locked(
        &self,
        lock: &TaskLock,
        dir: Option<&Path>,
        args: &[&str],
    ) -> Result<String> {
        let out = self.run_output(dir, args, Some(lock)).await?;
        if !out.success {
            return Err(FactoryError::Git {
                args: args.join(" "),
                stderr: out.stderr.trim().to_string(),
            });
        }
        Ok(out.stdout.trim().to_string())
    }

    async fn run_output(
        &self,
        dir: Option<&Path>,
        args: &[&str],
        lock: Option<&TaskLock>,
    ) -> Result<CommandOutput> {
        let mut cmd = tokio::process::Command::new(&self.bin);
        cmd.args(args);
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        // Never prompt interactively and keep user config out of the way.
        // C locale makes Git lock diagnostics deterministic across systems
        // (R16).
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("GCM_INTERACTIVE", "never")
            .env("LC_ALL", "C")
            .env("LC_MESSAGES", "C")
            .env("LANG", "C")
            .env_remove("LANGUAGE")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Own process group so cancellation kills Git and every descendant
        // without touching unrelated Git processes (R3).
        #[cfg(unix)]
        cmd.process_group(0);
        // Mutation-capable Git commands carry a live mutation-lock descriptor
        // into the child process group. Clearing close-on-exec in the child
        // (after fork, before exec) makes the kernel maintain the lock for
        // the entire Git process tree, including after abrupt worker death.
        let mutation_lease = match lock {
            Some(lock) => Some(lock.acquire_mutation().await?),
            None => None,
        };
        #[cfg(unix)]
        if let Some(lease) = &mutation_lease {
            use std::os::unix::process::CommandExt;
            let fd = lease.raw_fd();
            unsafe {
                cmd.as_std_mut().pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = cmd.spawn()?;
        // The child inherited the descriptor at fork. Closing the parent's
        // copy leaves the lock held solely by the Git process tree.
        drop(mutation_lease);
        let mut guard = GitProcessGuard::new(child.id().map(|p| p as i32));
        let out = child.wait_with_output().await?;
        guard.disarm();
        if let Some(lock) = lock {
            // Direct command exit is not enough: a wrapper may have spawned a
            // mutation-capable descendant that still inherited the lock.
            // Re-acquiring the lease proves every such process has exited.
            let quiescent = lock.acquire_mutation().await?;
            drop(quiescent);
        }
        Ok(CommandOutput {
            success: out.status.success(),
            exit_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// Run a repository-level mutation, retrying briefly when it fails on a
    /// Git lock file. Concurrent tasks on the same repository share refs and
    /// worktree metadata, so short-lived `*.lock` races are expected.
    async fn run_shared_locked(
        &self,
        lock: &TaskLock,
        dir: Option<&Path>,
        args: &[&str],
    ) -> Result<String> {
        let mut attempts = 0usize;
        let mut delay = LOCK_RETRY_BASE_DELAY;
        loop {
            attempts += 1;
            match self.run_locked(lock, dir, args).await {
                Err(e) if attempts < LOCK_RETRY_ATTEMPTS && Self::is_lock_contention(&e) => {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                result => return result,
            }
        }
    }

    /// True only for genuine transient lock-file contention (R14):
    /// `Unable to create '<path>.lock': File exists`,
    /// `could not lock config file ...: File exists`, and a ref update race
    /// (`cannot lock ref ...: is at ... but expected ...`). Permission,
    /// read-only filesystem and ref-exists failures are permanent and must
    /// propagate immediately; diagnostics that merely mention `lock` in an
    /// unrelated path or branch name are not contention.
    fn is_lock_contention(error: &FactoryError) -> bool {
        let FactoryError::Git { stderr, .. } = error else {
            return false;
        };
        stderr.lines().any(|line| {
            let lower = line.trim().to_ascii_lowercase();
            let permanent = lower.contains("permission denied")
                || lower.contains("operation not permitted")
                || lower.contains("read-only file system")
                || lower.contains("read only file system");
            if permanent {
                return false;
            }
            let create_lock_file_exists = lower.contains(".lock")
                && (lower.contains("unable to create") || lower.contains("could not create"))
                && lower.contains("file exists");
            let config_lock_file_exists = lower.contains("could not lock")
                && lower.contains("file exists");
            let ref_update_race = lower.contains("cannot lock ref")
                && lower.contains("is at")
                && lower.contains("but expected");
            create_lock_file_exists || config_lock_file_exists || ref_update_race
        })
    }

    /// Absolute path of the top-level of the repository containing `path`.
    pub async fn toplevel(&self, path: &Path) -> Result<PathBuf> {
        let out = self.run(Some(path), &["rev-parse", "--show-toplevel"]).await?;
        Ok(PathBuf::from(out))
    }

    pub async fn is_repo(&self, path: &Path) -> bool {
        self.toplevel(path).await.is_ok()
    }

    /// True when the local branch exists, false only when Git confirms its
    /// absence. Permission, corruption, invalid-repository and other Git or
    /// infrastructure failures propagate instead of being mistaken for an
    /// absent branch.
    pub async fn branch_exists(&self, repo: &Path, branch: &str) -> Result<bool> {
        let target = format!("refs/heads/{branch}");
        let out = self
            .run_output(Some(repo), &["rev-parse", "--verify", "--quiet", &target], None)
            .await?;
        if out.success {
            return Ok(true);
        }
        if out.exit_code == Some(1) && out.stderr.trim().is_empty() {
            return Ok(false);
        }
        Err(FactoryError::Git {
            args: format!("rev-parse --verify --quiet {target}"),
            stderr: out.stderr.trim().to_string(),
        })
    }

    /// Resolve a revision (used to verify worktree base revision).
    pub async fn rev_parse(&self, repo: &Path, rev: &str) -> Result<String> {
        self.run(Some(repo), &["rev-parse", rev]).await
    }

    /// Absolute path of the shared Git directory for `path` (repository or
    /// linked worktree), used to verify a registered worktree still belongs
    /// to the expected repository.
    pub async fn common_git_dir(&self, path: &Path) -> Result<PathBuf> {
        let out = self
            .run(Some(path), &["rev-parse", "--git-common-dir"])
            .await?;
        let dir = PathBuf::from(out);
        Ok(if dir.is_absolute() {
            dir
        } else {
            path.join(dir)
        })
    }

    /// Create `branch` pointing at the configured local base branch revision.
    /// No remote fetch is performed (R24).
    pub async fn create_branch(
        &self,
        repo: &Path,
        branch: &str,
        base: &str,
        lock: &TaskLock,
    ) -> Result<String> {
        let base_rev = self.rev_parse(repo, base).await.map_err(|_| {
            FactoryError::user(format!(
                "local base branch '{base}' not found in {}; create it or set project.base_branch",
                repo.display()
            ))
        })?;
        self.run_shared_locked(lock, Some(repo), &["branch", branch, &base_rev])
            .await?;
        Ok(base_rev)
    }

    /// `git worktree add <path> <branch>` (R24).
    pub async fn add_worktree(
        &self,
        repo: &Path,
        worktree: &Path,
        branch: &str,
        lock: &TaskLock,
    ) -> Result<()> {
        if let Some(parent) = worktree.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.run_shared_locked(
            lock,
            Some(repo),
            &["worktree", "add", &worktree.to_string_lossy(), branch],
        )
        .await?;
        Ok(())
    }

    /// Remove a worktree (success path, R26).
    pub async fn remove_worktree(
        &self,
        repo: &Path,
        worktree: &Path,
        lock: &TaskLock,
    ) -> Result<()> {
        self.run_shared_locked(
            lock,
            Some(repo),
            &["worktree", "remove", "--force", &worktree.to_string_lossy()],
        )
        .await?;
        Ok(())
    }

    /// True when `path` is a registered worktree of the repository.
    pub async fn worktree_registered(&self, repo: &Path, worktree: &Path) -> Result<bool> {
        let out = self.list_worktrees(repo).await?;
        let target = worktree.to_string_lossy().trim_end_matches('/').to_string();
        let target_canonical = worktree
            .canonicalize()
            .ok()
            .map(|p| p.to_string_lossy().trim_end_matches('/').to_string());
        Ok(out.lines().any(|line| {
            let Some(listed) = line.strip_prefix("worktree ") else {
                return false;
            };
            let listed = listed.trim().trim_end_matches('/');
            if listed == target {
                return true;
            }
            match (
                &target_canonical,
                Path::new(listed).canonicalize().ok().map(|p| {
                    p.to_string_lossy().trim_end_matches('/').to_string()
                }),
            ) {
                (Some(a), Some(b)) => *a == b,
                _ => false,
            }
        }))
    }

    /// Drop stale worktree registrations whose directories are gone.
    pub async fn prune_worktrees(&self, repo: &Path, lock: &TaskLock) -> Result<()> {
        self.run_locked(lock, Some(repo), &["worktree", "prune"])
            .await?;
        Ok(())
    }

    /// Force-delete a local branch (discard).
    pub async fn delete_branch(&self, repo: &Path, branch: &str, lock: &TaskLock) -> Result<()> {
        self.run_shared_locked(lock, Some(repo), &["branch", "-D", branch])
            .await?;
        Ok(())
    }

    /// List porcelain worktree entries (for diagnostics).
    pub async fn list_worktrees(&self, repo: &Path) -> Result<String> {
        self.run(Some(repo), &["worktree", "list", "--porcelain"]).await
    }

    /// Registered worktree paths currently holding `branch` checked out.
    pub async fn worktrees_on_branch(&self, repo: &Path, branch: &str) -> Result<Vec<PathBuf>> {
        let out = self.list_worktrees(repo).await?;
        let target = format!("branch refs/heads/{branch}");
        let mut result = Vec::new();
        let mut path: Option<PathBuf> = None;
        let mut matched = false;
        for line in out.lines().chain(std::iter::once("")) {
            if line.trim().is_empty() {
                if matched {
                    if let Some(path) = path.take() {
                        result.push(path);
                    }
                }
                path = None;
                matched = false;
            } else if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(rest.trim()));
            } else if line.trim() == target {
                matched = true;
            }
        }
        Ok(result)
    }

    /// Detach a worktree from its branch without touching its working files,
    /// freeing the branch for the next task in the same chain.
    pub async fn detach_worktree(&self, worktree: &Path, lock: &TaskLock) -> Result<()> {
        self.run_shared_locked(lock, Some(worktree), &["checkout", "--detach", "HEAD"])
            .await?;
        Ok(())
    }

    /// Attach a detached worktree back to its branch, fast-forwarding to the
    /// branch's latest commit while preserving non-conflicting local changes.
    pub async fn checkout_branch(
        &self,
        worktree: &Path,
        branch: &str,
        lock: &TaskLock,
    ) -> Result<()> {
        self.run_shared_locked(lock, Some(worktree), &["checkout", branch])
            .await?;
        Ok(())
    }

    /// All files changed relative to `base_rev` in the working tree (tracked
    /// modifications/deletions plus untracked non-ignored files), sorted.
    pub async fn changed_paths(&self, worktree: &Path, base_rev: &str) -> Result<Vec<String>> {
        let out = self
            .run_output(
                Some(worktree),
                &[
                    "diff",
                    "--name-only",
                    "--no-renames",
                    "-z",
                    base_rev,
                    "--",
                ],
                None,
            )
            .await?;
        if !out.success && out.exit_code != Some(1) {
            return Err(FactoryError::Git {
                args: format!("diff --name-only --no-renames -z {base_rev} --"),
                stderr: out.stderr.trim().to_string(),
            });
        }
        let mut paths: Vec<String> = out
            .stdout
            .split('\0')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        paths.extend(self.untracked_paths(worktree).await?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// Untracked non-ignored files in the worktree, sorted.
    pub async fn untracked_paths(&self, worktree: &Path) -> Result<Vec<String>> {
        let out = self
            .run_output(
                Some(worktree),
                &["ls-files", "--others", "--exclude-standard", "-z"],
                None,
            )
            .await?;
        if !out.success {
            return Err(FactoryError::Git {
                args: "ls-files --others --exclude-standard -z".to_string(),
                stderr: out.stderr.trim().to_string(),
            });
        }
        let mut paths: Vec<String> = out
            .stdout
            .split('\0')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// Full unified diff between `base_rev` and the worktree for tracked
    /// files (the task diff against its starting revision).
    pub async fn diff_against(&self, worktree: &Path, base_rev: &str) -> Result<String> {
        let out = self
            .run_output(
                Some(worktree),
                &[
                    "diff",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-renames",
                    base_rev,
                    "--",
                ],
                None,
            )
            .await?;
        if !out.success && out.exit_code != Some(1) {
            return Err(FactoryError::Git {
                args: format!("diff --no-color --no-ext-diff --no-renames {base_rev} --"),
                stderr: out.stderr.trim().to_string(),
            });
        }
        Ok(out.stdout)
    }

    /// Unified diff between two directories or files without requiring a Git
    /// repository. Exit status 1 (differences) is a successful comparison.
    pub async fn diff_no_index(&self, left: &Path, right: &Path) -> Result<String> {
        let left_text = left.to_string_lossy().into_owned();
        let right_text = right.to_string_lossy().into_owned();
        let out = self
            .run_output(
                None,
                &[
                    "diff",
                    "--no-index",
                    "--no-color",
                    "--no-ext-diff",
                    "--",
                    &left_text,
                    &right_text,
                ],
                None,
            )
            .await?;
        if !matches!(out.exit_code, Some(0) | Some(1)) {
            return Err(FactoryError::Git {
                args: format!(
                    "diff --no-index -- {} {}",
                    left.display(),
                    right.display()
                ),
                stderr: out.stderr.trim().to_string(),
            });
        }
        Ok(out.stdout)
    }

    /// True when the worktree has tracked changes, staged changes or new
    /// files (i.e. an implementation exists). Empty implementations must not
    /// produce commits (R32).
    pub async fn has_changes(&self, worktree: &Path) -> Result<bool> {
        let out = self
            .run(
                Some(worktree),
                &["status", "--porcelain", "--untracked-files=all"],
            )
            .await?;
        Ok(!out.is_empty())
    }

    /// Stage everything and create the factory-owned implementation commit.
    /// Returns the new commit hash. Fails when nothing is staged (R32).
    pub async fn commit_all(
        &self,
        worktree: &Path,
        message: &str,
        lock: &TaskLock,
    ) -> Result<String> {
        self.run_locked(lock, Some(worktree), &["add", "-A"])
            .await?;
        let staged = self
            .run(Some(worktree), &["diff", "--cached", "--name-only"])
            .await?;
        if staged.is_empty() {
            return Err(FactoryError::user("no implementation changes to commit"));
        }
        self.run_locked(
            lock,
            Some(worktree),
            &[
                "-c",
                "user.name=Code Factory",
                "-c",
                "user.email=factory@localhost",
                "commit",
                "-m",
                message,
            ],
        )
        .await?;
        self.rev_parse(worktree, "HEAD").await
    }

    /// Current checked-out branch of a repository (for preservation checks).
    pub async fn current_branch(&self, repo: &Path) -> Result<String> {
        self.run(Some(repo), &["rev-parse", "--abbrev-ref", "HEAD"]).await
    }

    /// Short porcelain status (owner-change preservation checks).
    pub async fn status_porcelain(&self, repo: &Path) -> Result<String> {
        self.run(Some(repo), &["status", "--porcelain", "--untracked-files=all"])
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_err(stderr: &str) -> FactoryError {
        FactoryError::Git {
            args: "branch task x".to_string(),
            stderr: stderr.to_string(),
        }
    }

    #[test]
    fn real_lock_diagnostics_are_contention() {
        for stderr in [
            "fatal: cannot lock ref 'refs/heads/task': is at abc but expected def",
            "Unable to create '/repo/.git/HEAD.lock': File exists.",
            "unable to create '/repo/.git/worktrees/x/HEAD.lock': File exists",
            "error: could not lock config file /repo/.git/config: File exists",
            "fatal: Unable to create '/repo/.git/index.lock': File exists.",
        ] {
            assert!(Git::is_lock_contention(&git_err(stderr)), "{stderr}");
        }
    }

    #[test]
    fn incidental_lock_substrings_are_not_contention() {
        for stderr in [
            "fatal: 'blocked' is not a valid branch name",
            "fatal: not a git repository (or any of the parent directories): .git",
            "error: pathspec 'clockwork' did not match any file(s)",
            "fatal: cannot resolve 'unlock-me' as a branch",
            "fatal: Unable to create '/repo/.git/index.lock': Permission denied",
            "error: could not lock config file /repo/.git/config: Read-only file system",
            "fatal: cannot lock ref 'refs/heads/foo/bar': 'refs/heads/foo' exists",
        ] {
            assert!(!Git::is_lock_contention(&git_err(stderr)), "{stderr}");
        }
    }

    #[cfg(unix)]
    fn scripted_git(dir: &std::path::Path, script: &str) -> Git {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-git.sh");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Git::with_bin(path.to_string_lossy().to_string())
    }

    /// First `fail_times` invocations report real lock contention, then the
    /// command succeeds: `run_shared` must retry and return Ok.
    #[cfg(unix)]
    #[tokio::test]
    async fn transient_lock_contention_is_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let counter = tmp.path().join("calls");
        let git = scripted_git(
            tmp.path(),
            &format!(
                "#!/bin/sh\nc=$(cat \"{counter}\" 2>/dev/null || echo 0)\nc=$((c+1))\necho $c > \"{counter}\"\nif [ \"$c\" -le 2 ]; then\n  echo \"fatal: cannot lock ref 'refs/heads/task': is at abc but expected def\" >&2\n  exit 1\nfi\nexit 0\n",
                counter = counter.display()
            ),
        );
        let lock = TaskLock::acquire_at_for_test(&tmp.path().join("task.lock"))
            .await
            .unwrap();
        git.run_shared_locked(&lock, Some(tmp.path()), &["branch", "task", "abc"])
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&counter).unwrap().trim(), "3");
    }

    /// Persistent contention retries are bounded (~3 attempts) and the
    /// failure is propagated, not swallowed.
    #[cfg(unix)]
    #[tokio::test]
    async fn persistent_lock_contention_is_bounded_and_propagated() {
        let tmp = tempfile::tempdir().unwrap();
        let counter = tmp.path().join("calls");
        let git = scripted_git(
            tmp.path(),
            &format!(
                "#!/bin/sh\nc=$(cat \"{counter}\" 2>/dev/null || echo 0)\nc=$((c+1))\necho $c > \"{counter}\"\necho \"fatal: cannot lock ref 'refs/heads/task': is at abc but expected def\" >&2\nexit 1\n",
                counter = counter.display()
            ),
        );
        let lock = TaskLock::acquire_at_for_test(&tmp.path().join("task.lock"))
            .await
            .unwrap();
        let err = git
            .run_shared_locked(&lock, Some(tmp.path()), &["branch", "task", "abc"])
            .await
            .unwrap_err();
        assert!(Git::is_lock_contention(&err));
        assert_eq!(std::fs::read_to_string(&counter).unwrap().trim(), "3");
    }

    /// A non-contention failure whose message merely contains `lock`
    /// (branch named `blocked`) must fail immediately without retries.
    #[cfg(unix)]
    #[tokio::test]
    async fn blocked_branch_failure_is_not_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let counter = tmp.path().join("calls");
        let git = scripted_git(
            tmp.path(),
            &format!(
                "#!/bin/sh\nc=$(cat \"{counter}\" 2>/dev/null || echo 0)\nc=$((c+1))\necho $c > \"{counter}\"\necho \"fatal: 'blocked' is not a valid branch name\" >&2\nexit 1\n",
                counter = counter.display()
            ),
        );
        let lock = TaskLock::acquire_at_for_test(&tmp.path().join("task.lock"))
            .await
            .unwrap();
        let err = git
            .run_shared_locked(&lock, Some(tmp.path()), &["branch", "blocked", "abc"])
            .await
            .unwrap_err();
        assert!(!Git::is_lock_contention(&err));
        assert_eq!(std::fs::read_to_string(&counter).unwrap().trim(), "1");
    }
}
