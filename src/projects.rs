use std::path::Path;

use crate::config::ProjectConfig;
use crate::error::{FactoryError, Result};
use crate::git::Git;
use crate::storage::{Store, TaskRecord};

/// Project management: registration and submission entry points shared by
/// CLI and MCP (R7-R9, R15-R16).
pub struct Projects<'a> {
    store: &'a Store,
    git: Git,
}

impl<'a> Projects<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self {
            store,
            git: Git::new(),
        }
    }

    /// Register the repository containing `cwd` (R7).
    ///
    /// Creates `.factory/config.toml` from the template when absent; never
    /// overwrites an existing configuration (R7).
    pub async fn init(&self, cwd: &Path) -> Result<(ProjectConfig, bool)> {
        if !self.git.is_repo(cwd).await {
            return Err(FactoryError::user(format!(
                "{} is not inside a Git repository; run `factory init` inside one",
                cwd.display()
            )));
        }
        let repo = self.git.toplevel(cwd).await?;
        let repo_name = repo
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "project".to_string());
        let default_id = slug::slugify(&repo_name);

        let config_path = ProjectConfig::config_path(&repo);
        let (config, created) = if config_path.exists() {
            (ProjectConfig::load(&repo)?, false)
        } else {
            std::fs::create_dir_all(config_path.parent().unwrap())?;
            std::fs::write(&config_path, ProjectConfig::template(&default_id))?;
            (ProjectConfig::load(&repo)?, true)
        };

        let id = slug::slugify(&config.project.name);
        // Reject a name collision with a different repository.
        if let Some(existing) = self.store.get_project(&id).await? {
            if existing.repo_path != repo.to_string_lossy() {
                return Err(FactoryError::user(format!(
                    "project id '{id}' is already registered for {}; choose a different project.name",
                    existing.repo_path
                )));
            }
        }
        let existing_tasks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tasks WHERE project_id = ? AND state NOT IN ('completed','failed','withdrawn','terminal')",
        )
        .bind(&id)
        .fetch_one(self.store.pool())
        .await?;
        if existing_tasks > 0 {
            tracing::info!("project {id} re-registered with {existing_tasks} active tasks preserved");
        }
        self.store
            .register_project(&id, &repo.to_string_lossy(), &config.project.name, &config.project.base_branch)
            .await?;
        Ok((config, created))
    }

    /// Resolve the registered project for `cwd` (used by `submit` without
    /// `--project`, R16).
    pub async fn resolve_cwd_project(&self, cwd: &Path) -> Result<crate::storage::ProjectRecord> {
        if !self.git.is_repo(cwd).await {
            return Err(FactoryError::user(format!(
                "{} is not inside a Git repository; pass --project explicitly",
                cwd.display()
            )));
        }
        let repo = self.git.toplevel(cwd).await?;
        self.store
            .project_by_path(&repo.to_string_lossy())
            .await?
            .ok_or_else(|| {
                FactoryError::user(format!(
                    "repository {} is not registered; run `factory init` here first",
                    repo.display()
                ))
            })
    }

    /// Persist a submitted task and return its record (R15).
    pub async fn submit(
        &self,
        project_id: &str,
        title: &str,
        specification: &str,
    ) -> Result<TaskRecord> {
        if self.store.get_project(project_id).await?.is_none() {
            let projects = self.store.list_projects().await?;
            return Err(FactoryError::UnknownProject {
                name: project_id.to_string(),
                available: projects.into_iter().map(|p| p.id).collect(),
            });
        }
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err(FactoryError::user("task title must not be empty"));
        }
        if specification.trim().is_empty() {
            return Err(FactoryError::user("specification must not be empty"));
        }
        self.store
            .insert_standalone(project_id, &title, specification)
            .await
    }

    /// Submit a follow-up task into the linear dependency chain of
    /// `follow_up_to`. Position is `append` (default) or `next`.
    pub async fn submit_follow_up(
        &self,
        project_id: &str,
        title: &str,
        specification: &str,
        follow_up_to: &str,
        position: Option<&str>,
    ) -> Result<TaskRecord> {
        let position = match position {
            None => crate::storage::InsertPosition::Append,
            Some(p) => crate::storage::InsertPosition::parse(p)?,
        };
        if self.store.get_project(project_id).await?.is_none() {
            let projects = self.store.list_projects().await?;
            return Err(FactoryError::UnknownProject {
                name: project_id.to_string(),
                available: projects.into_iter().map(|p| p.id).collect(),
            });
        }
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err(FactoryError::user("task title must not be empty"));
        }
        if specification.trim().is_empty() {
            return Err(FactoryError::user("specification must not be empty"));
        }
        self.store
            .submit_follow_up(
                project_id,
                &title,
                specification,
                follow_up_to,
                position,
            )
            .await
    }
}
