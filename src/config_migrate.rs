//! Optional, explicit conversion of a project's legacy `[executor]` section
//! to the named `[executors.legacy]` form.
//!
//! Runtime support for `[executor]` is unchanged. This module only
//! transforms one project configuration file after validating both the
//! original and proposed settings and proving effective executor
//! equivalence. It never touches tasks, the database or the global machine
//! configuration, and it never invents commands or credentials.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::{ExecutorCatalog, ProjectConfig};
use crate::error::{FactoryError, Result};
use crate::secrets::MachineConfig;

const MAX_BACKUP_ATTEMPTS: u32 = 1_000;
const MAX_TEMP_ATTEMPTS: u32 = 1_000;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnchangedReason {
    AlreadyConverted,
    NamedExecutorsOnly,
}

impl UnchangedReason {
    pub fn as_str(self) -> &'static str {
        match self {
            UnchangedReason::AlreadyConverted => "already uses [executors.legacy]",
            UnchangedReason::NamedExecutorsOnly => "no legacy [executor] section",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationAction {
    Convert { proposed: String },
    Unchanged { reason: UnchangedReason },
}

/// Validated description of one optional project configuration migration.
#[derive(Debug, Clone)]
pub struct ConfigMigrationPlan {
    config_path: PathBuf,
    original_bytes: Vec<u8>,
    original_permissions: fs::Permissions,
    action: MigrationAction,
    proposed_alias: Option<String>,
    effective_default: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MigrationOutcome {
    pub config_path: PathBuf,
    pub backup: Option<PathBuf>,
    pub proposed_alias: Option<String>,
    pub effective_default: Option<String>,
}

impl ConfigMigrationPlan {
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn is_noop(&self) -> bool {
        matches!(self.action, MigrationAction::Unchanged { .. })
    }

    pub fn unchanged_reason(&self) -> Option<UnchangedReason> {
        match self.action {
            MigrationAction::Unchanged { reason } => Some(reason),
            MigrationAction::Convert { .. } => None,
        }
    }

    pub fn proposed_alias(&self) -> Option<&str> {
        self.proposed_alias.as_deref()
    }

    pub fn effective_default(&self) -> Option<&str> {
        self.effective_default.as_deref()
    }

    /// Conflicts are rejected during planning; a successful plan has none.
    pub fn conflicts(&self) -> &[String] {
        &[]
    }

    pub fn proposed_text(&self) -> Option<&str> {
        match &self.action {
            MigrationAction::Convert { proposed } => Some(proposed),
            MigrationAction::Unchanged { .. } => None,
        }
    }

    /// Next backup path that would be used, without creating anything.
    pub fn next_backup_path(&self) -> Option<PathBuf> {
        if self.is_noop() {
            return None;
        }
        for index in 0..MAX_BACKUP_ATTEMPTS {
            let candidate = backup_path(&self.config_path, index);
            if !candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    /// Validate and plan conversion for a project repository.
    pub fn plan_project(repo: &Path, machine: &MachineConfig) -> Result<Self> {
        Self::plan_path(&ProjectConfig::config_path(repo), machine)
    }

    /// Validate and plan conversion for an explicit project configuration.
    pub fn plan_path(config_path: &Path, machine: &MachineConfig) -> Result<Self> {
        let metadata = fs::metadata(config_path).map_err(|e| source_error(config_path, &e))?;
        if !metadata.is_file() {
            return Err(FactoryError::user(format!(
                "configuration {} is not a regular file; no changes were made",
                config_path.display()
            )));
        }
        let original_permissions = metadata.permissions();
        let original_bytes = fs::read(config_path).map_err(|e| source_error(config_path, &e))?;
        let text = std::str::from_utf8(&original_bytes).map_err(|_| {
            FactoryError::user(format!(
                "configuration {} is not valid UTF-8; no changes were made",
                config_path.display()
            ))
        })?;
        let original: ProjectConfig = toml::from_str(text)
            .map_err(|e| toml_error(config_path, "invalid TOML configuration", &e, text))?;
        if original.executor.is_some() && original.executors.contains_key("legacy") {
            return Err(conflict_error(config_path));
        }
        original
            .validate()
            .map_err(|e| invalid_settings_error(config_path, &e))?;
        let original_catalog = ExecutorCatalog::new(&original, machine)
            .map_err(|e| invalid_settings_error(config_path, &e))?;
        let original_default = effective_default(&original_catalog)
            .map_err(|e| invalid_settings_error(config_path, &e))?;

        let Some(legacy) = original.executor.as_ref() else {
            let reason = if original.executors.contains_key("legacy") {
                UnchangedReason::AlreadyConverted
            } else {
                UnchangedReason::NamedExecutorsOnly
            };
            let proposed_alias = (reason == UnchangedReason::AlreadyConverted)
                .then(|| "legacy".to_string());
            return Ok(ConfigMigrationPlan {
                config_path: config_path.to_path_buf(),
                original_bytes,
                original_permissions,
                action: MigrationAction::Unchanged { reason },
                proposed_alias,
                effective_default: original_default,
            });
        };

        let proposed_text = convert_table(config_path, text)?;
        let proposed: ProjectConfig = toml::from_str(&proposed_text).map_err(|e| {
            toml_error(
                config_path,
                "unsafe conversion (proposed configuration is invalid)",
                &e,
                &proposed_text,
            )
        })?;
        proposed
            .validate()
            .map_err(|e| invalid_settings_error(config_path, &e))?;
        let proposed_catalog = ExecutorCatalog::new(&proposed, machine)
            .map_err(|e| invalid_settings_error(config_path, &e))?;
        let proposed_default = effective_default(&proposed_catalog)
            .map_err(|e| invalid_settings_error(config_path, &e))?;
        verify_equivalence(
            config_path,
            &original,
            &proposed,
            legacy,
            &original_catalog,
            &proposed_catalog,
            original_default.as_deref(),
            proposed_default.as_deref(),
        )?;
        Ok(ConfigMigrationPlan {
            config_path: config_path.to_path_buf(),
            original_bytes,
            original_permissions,
            action: MigrationAction::Convert {
                proposed: proposed_text,
            },
            proposed_alias: Some("legacy".to_string()),
            effective_default: proposed_default,
        })
    }

    /// Apply the validated plan. Unchanged plans perform no I/O.
    pub fn apply(self) -> Result<MigrationOutcome> {
        self.apply_with(&RealMigrationIo)
    }

    fn apply_with(self, io: &dyn MigrationIo) -> Result<MigrationOutcome> {
        let ConfigMigrationPlan {
            config_path,
            original_bytes,
            original_permissions,
            action,
            proposed_alias,
            effective_default,
        } = self;
        let proposed = match action {
            MigrationAction::Unchanged { .. } => {
                return Ok(MigrationOutcome {
                    config_path,
                    backup: None,
                    proposed_alias,
                    effective_default,
                });
            }
            MigrationAction::Convert { proposed } => proposed,
        };

        ensure_unchanged(io, &config_path, &original_bytes, None)?;
        let backup = io
            .create_backup(&config_path, &original_bytes, &original_permissions)
            .map_err(|e| {
                FactoryError::user(format!(
                    "cannot create backup for {}: {e}; configuration was not modified",
                    config_path.display()
                ))
            })?;

        let temp = match io.write_temp(
            &config_path,
            proposed.as_bytes(),
            &original_permissions,
        ) {
            Ok(path) => path,
            Err(e) => {
                return Err(FactoryError::user(format!(
                    "cannot write validated replacement for {}: {e}; original configuration left in place; backup at {}",
                    config_path.display(),
                    backup.display()
                )));
            }
        };

        if let Err(e) = ensure_unchanged(io, &config_path, &original_bytes, Some(&backup)) {
            io.remove(&temp);
            return Err(e);
        }
        if let Err(e) = io.rename(&temp, &config_path) {
            io.remove(&temp);
            return Err(FactoryError::user(format!(
                "cannot install validated replacement for {}: {e}; original configuration left in place; backup at {}",
                config_path.display(),
                backup.display()
            )));
        }
        io.sync_dir(config_path.parent());
        Ok(MigrationOutcome {
            config_path,
            backup: Some(backup),
            proposed_alias,
            effective_default,
        })
    }
}

fn effective_default(catalog: &ExecutorCatalog) -> Result<Option<String>> {
    match catalog.default_alias() {
        None => Ok(None),
        Some(alias) => {
            let resolved = catalog.resolve(Some(alias))?;
            Ok(Some(resolved.alias))
        }
    }
}

fn convert_table(config_path: &Path, text: &str) -> Result<String> {
    let mut table: toml::Table = text
        .parse()
        .map_err(|e| toml_error(config_path, "invalid TOML configuration", &e, text))?;
    let executor = table
        .remove("executor")
        .ok_or_else(|| unsafe_conversion(config_path, "missing [executor] section"))?;
    if !executor.is_table() {
        return Err(unsafe_conversion(
            config_path,
            "[executor] is not a table; edit the file manually",
        ));
    }
    if !table.contains_key("executors") {
        table.insert(
            "executors".to_string(),
            toml::Value::Table(toml::Table::new()),
        );
    }
    let executors = table
        .get_mut("executors")
        .and_then(|value| value.as_table_mut())
        .ok_or_else(|| unsafe_conversion(config_path, "'executors' is not a table"))?;
    if executors.contains_key("legacy") {
        return Err(conflict_error(config_path));
    }
    executors.insert("legacy".to_string(), executor);
    let project = table
        .get_mut("project")
        .and_then(|value| value.as_table_mut())
        .ok_or_else(|| unsafe_conversion(config_path, "[project] is not a table"))?;
    if !project.contains_key("default_executor") {
        project.insert(
            "default_executor".to_string(),
            toml::Value::String("legacy".to_string()),
        );
    }
    toml::to_string(&table).map_err(|e| {
        unsafe_conversion(
            config_path,
            &format!(
                "cannot serialize proposed configuration ({})",
                sanitize_diagnostic(&e.to_string())
            ),
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn verify_equivalence(
    config_path: &Path,
    original: &ProjectConfig,
    proposed: &ProjectConfig,
    legacy: &crate::config::ExecutorSection,
    original_catalog: &ExecutorCatalog,
    proposed_catalog: &ExecutorCatalog,
    original_default: Option<&str>,
    proposed_default: Option<&str>,
) -> Result<()> {
    if proposed.executor.is_some() {
        return Err(unsafe_conversion(
            config_path,
            "proposed configuration still defines [executor]",
        ));
    }
    if proposed.executors.get("legacy") != Some(legacy) {
        return Err(unsafe_conversion(
            config_path,
            "legacy executor settings would change",
        ));
    }
    match original.project.default_executor.as_deref() {
        Some(expected) if proposed.project.default_executor.as_deref() != Some(expected) => {
            return Err(unsafe_conversion(
                config_path,
                "explicit project default_executor would change",
            ));
        }
        None if proposed.project.default_executor.as_deref() != Some("legacy") => {
            return Err(unsafe_conversion(
                config_path,
                "project default_executor would not pin 'legacy'",
            ));
        }
        _ => {}
    }
    if original_default != proposed_default {
        return Err(unsafe_conversion(
            config_path,
            "effective default executor would change",
        ));
    }
    if original.project.name != proposed.project.name
        || original.project.base_branch != proposed.project.base_branch
    {
        return Err(unsafe_conversion(
            config_path,
            "project settings would change",
        ));
    }
    if original.validation != proposed.validation {
        return Err(unsafe_conversion(
            config_path,
            "validation settings would change",
        ));
    }
    if original.permissions != proposed.permissions {
        return Err(unsafe_conversion(
            config_path,
            "permission settings would change",
        ));
    }
    if original.logging != proposed.logging {
        return Err(unsafe_conversion(
            config_path,
            "logging settings would change",
        ));
    }
    let original_named: BTreeMap<_, _> = original
        .executors
        .iter()
        .filter(|(alias, _)| alias.as_str() != "legacy")
        .collect();
    let proposed_named: BTreeMap<_, _> = proposed
        .executors
        .iter()
        .filter(|(alias, _)| alias.as_str() != "legacy")
        .collect();
    if original_named != proposed_named {
        return Err(unsafe_conversion(
            config_path,
            "named executor settings would change",
        ));
    }
    if original_catalog.metadata() != proposed_catalog.metadata() {
        return Err(unsafe_conversion(
            config_path,
            "effective executor resolution would change",
        ));
    }
    Ok(())
}

fn conflict_error(config_path: &Path) -> FactoryError {
    FactoryError::user(format!(
        "conflicting executor definitions in {}: project defines both [executor] and [executors.legacy]; remove one definition and retry; no changes were made",
        config_path.display()
    ))
}

fn source_error(config_path: &Path, error: &io::Error) -> FactoryError {
    if error.kind() == io::ErrorKind::NotFound {
        FactoryError::user(format!(
            "configuration {} not found; run `factory init` in this repository first",
            config_path.display()
        ))
    } else {
        FactoryError::user(format!(
            "cannot read configuration {}: {error}; no changes were made",
            config_path.display()
        ))
    }
}

fn unsafe_conversion(config_path: &Path, detail: &str) -> FactoryError {
    FactoryError::user(format!(
        "unsafe conversion for {}: {detail}; no changes were written. Edit the configuration manually or keep the legacy [executor] section.",
        config_path.display()
    ))
}

fn invalid_settings_error(config_path: &Path, error: &FactoryError) -> FactoryError {
    FactoryError::user(format!(
        "invalid configuration in {}: {}; no changes were made",
        config_path.display(),
        sanitize_diagnostic(&error.to_string())
    ))
}

fn toml_error(
    config_path: &Path,
    context: &str,
    error: &toml::de::Error,
    text: &str,
) -> FactoryError {
    let mut detail = sanitize_diagnostic(error.message());
    if let Some(span) = error.span() {
        let (line, column) = line_column(text, span.start);
        detail.push_str(&format!(" at line {line}, column {column}"));
    }
    FactoryError::user(format!(
        "{context} in {}: {detail}; no changes were made",
        config_path.display()
    ))
}

fn line_column(text: &str, index: usize) -> (usize, usize) {
    let mut safe = index.min(text.len());
    while safe > 0 && !text.is_char_boundary(safe) {
        safe -= 1;
    }
    let prefix = &text[..safe];
    let line = prefix.matches('\n').count() + 1;
    let column = prefix
        .rsplit('\n')
        .next()
        .map(|line| line.chars().count())
        .unwrap_or(0)
        + 1;
    (line, column)
}

/// Redact double-quoted values from parser or settings diagnostics so
/// command and environment contents can never be echoed back to the owner.
/// Single-quoted identifiers (such as an unknown alias) remain actionable.
pub fn sanitize_diagnostic(message: &str) -> String {
    // TOML `Display` errors include the offending source line and caret
    // gutter. Drop those lines so raw configuration content cannot leak.
    let message = message
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            if !trimmed.is_empty()
                && trimmed
                    .chars()
                    .all(|c| c == '|' || c == '^' || c == ' ')
            {
                return false;
            }
            if let Some((gutter, _)) = line.split_once('|') {
                let gutter = gutter.trim();
                if !gutter.is_empty() && gutter.chars().all(|c| c.is_ascii_digit()) {
                    return false;
                }
            }
            true
        })
        .collect::<Vec<_>>()
        .join("\n");
    let chars: Vec<char> = message.chars().collect();
    let mut out = String::with_capacity(message.len());
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if current == '"' {
            out.push('"');
            out.push_str("<redacted>");
            index += 1;
            let mut escaped = false;
            while index < chars.len() {
                let next = chars[index];
                index += 1;
                if escaped {
                    escaped = false;
                    continue;
                }
                if next == '\\' {
                    escaped = true;
                    continue;
                }
                if next == '"' {
                    break;
                }
            }
            out.push('"');
        } else {
            out.push(current);
            index += 1;
        }
    }
    out
}

fn ensure_unchanged(
    io: &dyn MigrationIo,
    config_path: &Path,
    original_bytes: &[u8],
    backup: Option<&Path>,
) -> Result<()> {
    match io.read(config_path) {
        Ok(current) if current == original_bytes => Ok(()),
        Ok(_) => Err(concurrent_edit_error(config_path, backup)),
        Err(e) => Err(FactoryError::user(format!(
            "configuration {} became unreadable during migration ({e}); refusing to overwrite{}; no replacement was installed",
            config_path.display(),
            backup
                .map(|path| format!("; backup at {}", path.display()))
                .unwrap_or_default()
        ))),
    }
}

fn concurrent_edit_error(config_path: &Path, backup: Option<&Path>) -> FactoryError {
    let backup = backup
        .map(|path| format!("; backup of the earlier content is at {}", path.display()))
        .unwrap_or_default();
    FactoryError::user(format!(
        "configuration {} changed concurrently; refusing to overwrite user edits{backup}; no replacement was installed",
        config_path.display()
    ))
}

fn backup_path(config_path: &Path, index: u32) -> PathBuf {
    let mut name = config_path.as_os_str().to_os_string();
    if index == 0 {
        name.push(".backup");
    } else {
        name.push(format!(".backup.{index}"));
    }
    PathBuf::from(name)
}

fn open_new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn write_new_file(
    path: &Path,
    bytes: &[u8],
    permissions: &fs::Permissions,
) -> io::Result<()> {
    let mut file = open_new_file(path)?;
    let write_result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(e) = write_result {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    if let Err(e) = fs::set_permissions(path, permissions.clone()) {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

fn sync_dir_path(dir: Option<&Path>) {
    if let Some(dir) = dir {
        if let Ok(handle) = File::open(dir) {
            let _ = handle.sync_all();
        }
    }
}

trait MigrationIo {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    fn create_backup(
        &self,
        path: &Path,
        bytes: &[u8],
        permissions: &fs::Permissions,
    ) -> io::Result<PathBuf>;
    fn write_temp(
        &self,
        path: &Path,
        bytes: &[u8],
        permissions: &fs::Permissions,
    ) -> io::Result<PathBuf>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&self, path: &Path);
    fn sync_dir(&self, dir: Option<&Path>);
}

struct RealMigrationIo;

impl MigrationIo for RealMigrationIo {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        fs::read(path)
    }

    fn create_backup(
        &self,
        path: &Path,
        bytes: &[u8],
        permissions: &fs::Permissions,
    ) -> io::Result<PathBuf> {
        for index in 0..MAX_BACKUP_ATTEMPTS {
            let candidate = backup_path(path, index);
            match write_new_file(&candidate, bytes, permissions) {
                Ok(()) => {
                    sync_dir_path(path.parent());
                    return Ok(candidate);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no unused backup filename is available",
        ))
    }

    fn write_temp(
        &self,
        path: &Path,
        bytes: &[u8],
        permissions: &fs::Permissions,
    ) -> io::Result<PathBuf> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "config.toml".to_string());
        for _ in 0..MAX_TEMP_ATTEMPTS {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(
                ".{file_name}.tmp.{}.{}",
                std::process::id(),
                counter
            ));
            match write_new_file(&candidate, bytes, permissions) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no unused temporary filename is available",
        ))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&self, path: &Path) {
        let _ = fs::remove_file(path);
    }

    fn sync_dir(&self, dir: Option<&Path>) {
        sync_dir_path(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        repo: PathBuf,
        config_path: PathBuf,
        machine: MachineConfig,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(repo.join(".factory")).unwrap();
            let config_path = repo.join(".factory").join("config.toml");
            std::fs::write(
                &config_path,
                r#"[project]
name = "demo"

[executor]
command = "agent --run"
timeout_seconds = 42
max_attempts = 3
"#,
            )
            .unwrap();
            let machine: MachineConfig = toml::from_str(
                r#"[execution]
default_executor = "global"
[executors.global]
command = "global-agent"
"#,
            )
            .unwrap();
            machine.validate(Path::new("machine.toml")).unwrap();
            Self {
                _tmp: tmp,
                repo,
                config_path,
                machine,
            }
        }
    }

    struct FailingIo {
        fail_backup: bool,
        fail_temp: bool,
        fail_rename: bool,
    }

    impl MigrationIo for FailingIo {
        fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
            RealMigrationIo.read(path)
        }

        fn create_backup(
            &self,
            path: &Path,
            bytes: &[u8],
            permissions: &fs::Permissions,
        ) -> io::Result<PathBuf> {
            if self.fail_backup {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected backup failure",
                ));
            }
            RealMigrationIo.create_backup(path, bytes, permissions)
        }

        fn write_temp(
            &self,
            path: &Path,
            bytes: &[u8],
            permissions: &fs::Permissions,
        ) -> io::Result<PathBuf> {
            if self.fail_temp {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected install failure",
                ));
            }
            RealMigrationIo.write_temp(path, bytes, permissions)
        }

        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if self.fail_rename {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected rename failure",
                ));
            }
            RealMigrationIo.rename(from, to)
        }

        fn remove(&self, path: &Path) {
            RealMigrationIo.remove(path);
        }

        fn sync_dir(&self, dir: Option<&Path>) {
            RealMigrationIo.sync_dir(dir);
        }
    }

    fn backup_entries(dir: &Path) -> Vec<PathBuf> {
        let mut entries = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.to_string_lossy().contains(".backup"))
            .collect::<Vec<_>>();
        entries.sort();
        entries
    }

    fn temp_entries(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.to_string_lossy().contains(".tmp."))
            .collect()
    }

    #[test]
    fn backup_failure_aborts_before_replacement() {
        let fx = Fixture::new();
        let original = std::fs::read(&fx.config_path).unwrap();
        let plan = ConfigMigrationPlan::plan_path(&fx.config_path, &fx.machine).unwrap();
        let err = plan
            .apply_with(&FailingIo {
                fail_backup: true,
                fail_temp: false,
                fail_rename: false,
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot create backup"), "{err}");
        assert_eq!(std::fs::read(&fx.config_path).unwrap(), original);
        assert!(backup_entries(fx.config_path.parent().unwrap()).is_empty());
        assert!(temp_entries(fx.config_path.parent().unwrap()).is_empty());
    }

    #[test]
    fn install_failure_preserves_original_backup_and_cleans_temp() {
        for fail_temp in [true, false] {
            let fx = Fixture::new();
            let original = std::fs::read(&fx.config_path).unwrap();
            let plan = ConfigMigrationPlan::plan_path(&fx.config_path, &fx.machine).unwrap();
            let err = plan
                .apply_with(&FailingIo {
                    fail_backup: false,
                    fail_temp,
                    fail_rename: !fail_temp,
                })
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("backup at") && err.contains("original"),
                "unexpected diagnostic: {err}"
            );
            assert_eq!(std::fs::read(&fx.config_path).unwrap(), original);
            let backups = backup_entries(fx.config_path.parent().unwrap());
            assert_eq!(backups.len(), 1, "{backups:?}");
            assert_eq!(std::fs::read(&backups[0]).unwrap(), original);
            assert!(temp_entries(fx.config_path.parent().unwrap()).is_empty());
        }
    }

    #[test]
    fn existing_backups_are_never_overwritten() {
        let fx = Fixture::new();
        let dir = fx.config_path.parent().unwrap();
        let first = backup_path(&fx.config_path, 0);
        std::fs::write(&first, "older backup\n").unwrap();
        let original = std::fs::read(&fx.config_path).unwrap();
        let plan = ConfigMigrationPlan::plan_path(&fx.config_path, &fx.machine).unwrap();
        let outcome = plan.apply().unwrap();
        let backup = outcome.backup.unwrap();
        assert_eq!(backup, backup_path(&fx.config_path, 1));
        assert_eq!(std::fs::read(&first).unwrap(), b"older backup\n");
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        assert!(backup_entries(dir).contains(&first));
    }

    #[test]
    fn quoted_diagnostic_values_are_redacted() {
        let out = sanitize_diagnostic(
            "invalid type: string \"SYNTHETIC_CREDENTIAL_MARKER\", expected u64 in 'other \"marker\"'",
        );
        assert!(!out.contains("SYNTHETIC_CREDENTIAL_MARKER"));
        assert!(!out.contains("other \"marker\""));
        assert!(out.contains("invalid type"));
    }

    #[test]
    fn plan_does_not_write_anything() {
        let fx = Fixture::new();
        let original = std::fs::read(&fx.config_path).unwrap();
        let plan = ConfigMigrationPlan::plan_path(&fx.config_path, &fx.machine).unwrap();
        assert!(!plan.is_noop());
        assert_eq!(plan.proposed_alias(), Some("legacy"));
        assert_eq!(plan.effective_default(), Some("legacy"));
        assert_eq!(std::fs::read(&fx.config_path).unwrap(), original);
        assert!(backup_entries(fx.config_path.parent().unwrap()).is_empty());
        let _ = &fx.repo;
    }

    #[test]
    fn migration_preserves_permission_section_presence_distinctions() {
        for permission_section in [
            "",
            "[permissions]\nallow = []\n",
            "[permissions]\n",
        ] {
            let fx = Fixture::new();
            let text = format!(
                "[project]\nname = \"demo\"\n\n[executor]\ncommand = \"agent --run\"\ntimeout_seconds = 42\nmax_attempts = 3\n\n{permission_section}"
            );
            std::fs::write(&fx.config_path, &text).unwrap();
            let original: ProjectConfig = toml::from_str(&text).unwrap();
            let plan = ConfigMigrationPlan::plan_path(&fx.config_path, &fx.machine).unwrap();
            let proposed = plan.proposed_text().unwrap();
            let migrated: ProjectConfig = toml::from_str(proposed).unwrap();
            assert_eq!(migrated.permissions, original.permissions, "{permission_section}");
            assert!(plan.apply().is_ok());
            let after = std::fs::read_to_string(&fx.config_path).unwrap();
            let parsed: ProjectConfig = toml::from_str(&after).unwrap();
            assert_eq!(parsed.permissions, original.permissions, "{permission_section}");
        }
    }
}
