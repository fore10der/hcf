use std::path::Path;

use crate::config::{ExecutorCatalog, ProjectConfig};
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
            let machine = self.store.load_machine_config()?;
            std::fs::create_dir_all(config_path.parent().unwrap())?;
            std::fs::write(
                &config_path,
                ProjectConfig::template_for(&default_id, &machine),
            )?;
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
        self.submit_with_executor(project_id, title, specification, None)
            .await
    }

    /// Persist a submitted task with an explicit executor alias or the
    /// configuration's default selection. Selection is validated before the
    /// task row is inserted.
    pub async fn submit_with_executor(
        &self,
        project_id: &str,
        title: &str,
        specification: &str,
        executor: Option<&str>,
    ) -> Result<TaskRecord> {
        let Some(project) = self.store.get_project(project_id).await? else {
            let projects = self.store.list_projects().await?;
            return Err(FactoryError::UnknownProject {
                name: project_id.to_string(),
                available: projects.into_iter().map(|p| p.id).collect(),
            });
        };
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err(FactoryError::user("task title must not be empty"));
        }
        if specification.trim().is_empty() {
            return Err(FactoryError::user("specification must not be empty"));
        }
        let alias = self
            .resolve_submission_executor(project_id, &project.repo_path, executor)
            .await?;
        self.store
            .insert_standalone_with_executor(project_id, &title, specification, alias.as_deref())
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
        self.submit_follow_up_with_executor(
            project_id,
            title,
            specification,
            follow_up_to,
            position,
            None,
        )
        .await
    }

    /// Submit a follow-up with an explicit executor alias or the
    /// configuration's default selection. Validation happens before any
    /// queue or chain mutation.
    pub async fn submit_follow_up_with_executor(
        &self,
        project_id: &str,
        title: &str,
        specification: &str,
        follow_up_to: &str,
        position: Option<&str>,
        executor: Option<&str>,
    ) -> Result<TaskRecord> {
        let position = match position {
            None => crate::storage::InsertPosition::Append,
            Some(p) => crate::storage::InsertPosition::parse(p)?,
        };
        let Some(project) = self.store.get_project(project_id).await? else {
            let projects = self.store.list_projects().await?;
            return Err(FactoryError::UnknownProject {
                name: project_id.to_string(),
                available: projects.into_iter().map(|p| p.id).collect(),
            });
        };
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err(FactoryError::user("task title must not be empty"));
        }
        if specification.trim().is_empty() {
            return Err(FactoryError::user("specification must not be empty"));
        }
        let alias = self
            .resolve_submission_executor(project_id, &project.repo_path, executor)
            .await?;
        self.store
            .submit_follow_up_with_executor(
                project_id,
                &title,
                specification,
                follow_up_to,
                position,
                alias.as_deref(),
            )
            .await
    }

    async fn resolve_submission_executor(
        &self,
        project_id: &str,
        repo_path: &str,
        explicit: Option<&str>,
    ) -> Result<Option<String>> {
        let repo = Path::new(repo_path);
        let config_path = ProjectConfig::config_path(repo);
        if !config_path.exists() {
            if let Some(alias) = explicit {
                let machine = self.store.load_machine_config()?;
                let catalog = ExecutorCatalog::global(&machine)?;
                return Err(FactoryError::UnknownExecutor {
                    alias: alias.to_string(),
                    project: project_id.to_string(),
                    available: catalog.aliases(),
                    default: catalog.default_alias().map(str::to_string),
                });
            }
            // Historical/test projects registered without a configuration
            // keep their legacy unassigned submission behavior.
            return Ok(None);
        }
        let config = ProjectConfig::load(repo)?;
        let machine = self.store.load_machine_config()?;
        let catalog = ExecutorCatalog::new(&config, &machine)?;
        let resolved = match catalog.resolve(explicit) {
            Ok(resolved) => resolved,
            Err(err) => {
                let selected = explicit
                    .map(str::to_string)
                    .or_else(|| catalog.default_alias().map(str::to_string));
                if let Some(alias) = selected {
                    if !catalog.aliases().contains(&alias) {
                        return Err(FactoryError::UnknownExecutor {
                            alias,
                            project: project_id.to_string(),
                            available: catalog.aliases(),
                            default: catalog.default_alias().map(str::to_string),
                        });
                    }
                }
                return Err(err);
            }
        };
        Ok(Some(resolved.alias))
    }
}
