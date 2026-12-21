use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::error::{FactoryError, Result};

/// Thin wrapper over the Git CLI (technical decision: Git CLI, not libgit2).
///
/// All repository mutations performed here are factory-owned; the executor
/// never runs Git lifecycle commands itself (R25/R29).
pub struct Git {
    bin: String,
}

impl Default for Git {
    fn default() -> Self {
        Self::new()
    }
}

impl Git {
    pub fn new() -> Self {
        Self {
            bin: std::env::var("FACTORY_GIT").unwrap_or_else(|_| "git".to_string()),
        }
    }

    async fn run(&self, dir: Option<&Path>, args: &[&str]) -> Result<String> {
        let mut cmd = tokio::process::Command::new(&self.bin);
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        // Never prompt interactively and keep user config out of the way.
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("GCM_INTERACTIVE", "never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = cmd.args(args).output().await?;
        if !out.status.success() {
            return Err(FactoryError::Git {
                args: args.join(" "),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Run a repository-level mutation, retrying briefly when it fails on a
    /// Git lock file. Concurrent tasks on the same repository share refs and
    /// worktree metadata, so short-lived `*.lock` races are expected.
    async fn run_shared(&self, dir: Option<&Path>, args: &[&str]) -> Result<String> {
        let mut delay = Duration::from_millis(100);
        loop {
            match self.run(dir, args).await {
                Err(e) if Self::is_lock_contention(&e) && delay < Duration::from_millis(400) => {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                result => return result,
            }
        }
    }

    /// True when a failed Git command reports lock-file contention.
    fn is_lock_contention(error: &FactoryError) -> bool {
        matches!(error, FactoryError::Git { stderr, .. } if stderr.contains("lock"))
    }

    /// Absolute path of the top-level of the repository containing `path`.
    pub async fn toplevel(&self, path: &Path) -> Result<PathBuf> {
        let out = self.run(Some(path), &["rev-parse", "--show-toplevel"]).await?;
        Ok(PathBuf::from(out))
    }

    pub async fn is_repo(&self, path: &Path) -> bool {
        self.toplevel(path).await.is_ok()
    }

    /// True when the local branch exists.
    pub async fn branch_exists(&self, repo: &Path, branch: &str) -> Result<bool> {
        let r = self
            .run(
                Some(repo),
                &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")],
            )
            .await;
        match r {
            Ok(_) => Ok(true),
            Err(FactoryError::Git { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Resolve a revision (used to verify worktree base revision).
    pub async fn rev_parse(&self, repo: &Path, rev: &str) -> Result<String> {
        self.run(Some(repo), &["rev-parse", rev]).await
    }

    /// Create `branch` pointing at the configured local base branch revision.
    /// No remote fetch is performed (R24).
    pub async fn create_branch(&self, repo: &Path, branch: &str, base: &str) -> Result<String> {
        let base_rev = self.rev_parse(repo, base).await.map_err(|_| {
            FactoryError::user(format!(
                "local base branch '{base}' not found in {}; create it or set project.base_branch",
                repo.display()
            ))
        })?;
        self.run_shared(Some(repo), &["branch", branch, &base_rev]).await?;
        Ok(base_rev)
    }

    /// `git worktree add <path> <branch>` (R24).
    pub async fn add_worktree(&self, repo: &Path, worktree: &Path, branch: &str) -> Result<()> {
        if let Some(parent) = worktree.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.run_shared(
            Some(repo),
            &["worktree", "add", &worktree.to_string_lossy(), branch],
        )
        .await?;
        Ok(())
    }

    /// Remove a worktree (success path, R26).
    pub async fn remove_worktree(&self, repo: &Path, worktree: &Path) -> Result<()> {
        self.run_shared(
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
    pub async fn prune_worktrees(&self, repo: &Path) -> Result<()> {
        self.run(Some(repo), &["worktree", "prune"]).await?;
        Ok(())
    }

    /// Force-delete a local branch (discard).
    pub async fn delete_branch(&self, repo: &Path, branch: &str) -> Result<()> {
        self.run_shared(Some(repo), &["branch", "-D", branch]).await?;
        Ok(())
    }

    /// List porcelain worktree entries (for diagnostics).
    pub async fn list_worktrees(&self, repo: &Path) -> Result<String> {
        self.run(Some(repo), &["worktree", "list", "--porcelain"]).await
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
    pub async fn commit_all(&self, worktree: &Path, message: &str) -> Result<String> {
        self.run(Some(worktree), &["add", "-A"]).await?;
        let staged = self
            .run(Some(worktree), &["diff", "--cached", "--name-only"])
            .await?;
        if staged.is_empty() {
            return Err(FactoryError::user("no implementation changes to commit"));
        }
        self.run(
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
