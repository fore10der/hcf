//! Machine-wide secrets: allowlist and backend selection in
//! `$FACTORY_HOME/config.toml`. Values come from the operating system's
//! native credential store (default) or, when selected, the process
//! environment and an optional user-managed plaintext env file.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{ExecutorSection, PermissionSection};
use crate::error::{FactoryError, Result};
use crate::paths;

/// Native credential service name shared by every managed entry.
pub const KEYRING_SERVICE: &str = "com.codefactory.secrets";

/// Machine-local configuration stored at `$FACTORY_HOME/config.toml`.
///
/// Holds the worker concurrency limit, the secret backend/allowlist and
/// notification settings. Missing file means defaults everywhere and no
/// secrets configured.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineConfig {
    #[serde(default)]
    pub execution: ExecutionSection,
    #[serde(default)]
    pub executors: BTreeMap<String, ExecutorSection>,
    /// Optional machine-wide Advisor review configuration inherited by
    /// projects unless overridden field-by-field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor: Option<crate::config::AdvisorSection>,
    /// Optional machine-wide permissions. Projects replace these as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<PermissionSection>,
    #[serde(default)]
    pub secrets: SecretsSection,
    #[serde(default)]
    pub notifications: NotificationsSection,
    #[serde(default)]
    pub worker: WorkerSection,
}

/// Machine-wide execution selection defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSection {
    /// Named executor selected when the project has no default and no
    /// compatibility `[executor]` section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_executor: Option<String>,
}

/// Where secret values are resolved from for runtime consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SecretBackend {
    /// OS native credential storage (macOS Keychain, Linux keyring/Secret
    /// Service, Windows Credential Manager). Default when omitted.
    #[default]
    Native,
    /// Process environment first, then the optional configured `env_file`.
    /// The native credential store is never consulted.
    Env,
}

impl SecretBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            SecretBackend::Native => "native",
            SecretBackend::Env => "env",
        }
    }
}

impl fmt::Display for SecretBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for SecretBackend {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SecretBackend {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "native" => Ok(SecretBackend::Native),
            "env" => Ok(SecretBackend::Env),
            other => Err(serde::de::Error::custom(format!(
                "unknown secrets backend '{other}'; expected 'native' (OS credential store) or 'env' (process environment and optional secrets env_file)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsSection {
    /// Secret value backend. Omitted or `"native"` preserves OS credential
    /// store behavior; `"env"` selects process environment plus `env_file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<SecretBackend>,
    /// Optional plaintext `KEY=VALUE` file for the `env` backend. `~` is
    /// expanded to the current user's home directory. The file is treated
    /// as read-only data and must be owned by the current user with 0600
    /// permissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<String>,
    /// Environment variable names injected into every Factory executor.
    #[serde(default)]
    pub inject: Vec<String>,
}

impl SecretsSection {
    pub fn backend(&self) -> SecretBackend {
        self.backend.unwrap_or_default()
    }

    pub fn is_env(&self) -> bool {
        self.backend() == SecretBackend::Env
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSection {
    /// Maximum tasks the worker executes at the same time across all
    /// projects. Positive integers only; read once at worker startup.
    #[serde(default = "default_max_concurrent_tasks")]
    pub max_concurrent_tasks: u32,
}

impl Default for WorkerSection {
    fn default() -> Self {
        Self {
            max_concurrent_tasks: default_max_concurrent_tasks(),
        }
    }
}

fn default_max_concurrent_tasks() -> u32 {
    1
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationsSection {
    #[serde(default)]
    pub telegram: TelegramConfig,
}

pub const DEFAULT_TELEGRAM_EVENTS: [&str; 7] = [
    "running",
    "completed",
    "failed",
    "interrupted",
    "paused",
    "resumed",
    "retried",
];

fn default_telegram_events() -> Vec<String> {
    DEFAULT_TELEGRAM_EVENTS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn deserialize_chat_id<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ChatId {
        Text(String),
        Number(i64),
    }
    let value = Option::<ChatId>::deserialize(deserializer)?;
    Ok(value.map(|id| match id {
        ChatId::Text(text) => text,
        ChatId::Number(number) => number.to_string(),
    }))
}

/// Machine-wide Telegram notification settings.
///
/// Disabled by default; missing sections or files leave notifications off.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, deserialize_with = "deserialize_chat_id")]
    pub chat_id: Option<String>,
    #[serde(default = "default_telegram_events")]
    pub events: Vec<String>,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            chat_id: None,
            events: default_telegram_events(),
        }
    }
}

impl TelegramConfig {
    /// Whether a task lifecycle event matches the configured event list.
    pub fn event_enabled(&self, event: &str) -> bool {
        self.events
            .iter()
            .any(|configured| configured.trim().eq_ignore_ascii_case(event))
    }
}

impl MachineConfig {
    pub fn load() -> Result<Self> {
        Self::load_from(&paths::machine_config_path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let cfg: MachineConfig = match read_config_text(path)? {
            Some(text) => {
                let document: toml::Table =
                    text.parse().map_err(|e: toml::de::Error| FactoryError::InvalidConfig {
                        path: path.display().to_string(),
                        message: e.to_string(),
                    })?;
                crate::config::validate_permission_list_shape(&document, "global", path)?;
                toml::from_str(&text).map_err(|e: toml::de::Error| FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: e.to_string(),
                })?
            }
            None => return Ok(Self::default()),
        };
        cfg.validate(path)?;
        Ok(cfg)
    }

    /// Load the machine configuration for *runtime* consumers (secret
    /// resolution, notifications, redaction). The startup-only `[worker]`
    /// section is dropped before parsing so a concurrency value edited while
    /// the worker runs cannot fail unrelated operations (R10); strict
    /// validation of `[worker]` stays on `load()` at worker startup.
    /// Unknown fields in every other section are still rejected.
    pub fn load_runtime() -> Result<Self> {
        Self::load_runtime_from(&paths::machine_config_path()?)
    }

    /// Runtime load using the explicit override path when present, otherwise
    /// the standard `FACTORY_HOME` location.
    pub fn load_runtime_at(path: Option<&Path>) -> Result<Self> {
        match path {
            Some(path) => Self::load_runtime_from(path),
            None => Self::load_runtime(),
        }
    }

    pub fn load_runtime_from(path: &Path) -> Result<Self> {
        let cfg: MachineConfig = match read_config_text(path)? {
            Some(text) => {
                // Parse the complete document first so startup-only worker
                // settings can be ignored without weakening other sections.
                let mut document: toml::Table =
                    text.parse().map_err(|e: toml::de::Error| FactoryError::InvalidConfig {
                        path: path.display().to_string(),
                        message: e.to_string(),
                    })?;
                document.remove("worker");
                crate::config::validate_permission_list_shape(&document, "global", path)?;
                document.try_into().map_err(|e: toml::de::Error| FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: e.to_string(),
                })?
            }
            None => return Ok(Self::default()),
        };
        cfg.validate(path)?;
        Ok(cfg)
    }

    pub fn validate(&self, path: &Path) -> Result<()> {
        if let Some(permissions) = &self.permissions {
            permissions.validate_at("global", path)?;
        }
        for name in &self.secrets.inject {
            if let Some(reason) = invalid_name_reason(name) {
                return Err(FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: format!("invalid secret name '{name}': {reason}"),
                });
            }
        }
        if let Some(env_file) = &self.secrets.env_file {
            if env_file.trim().is_empty() {
                return Err(FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: "secrets.env_file must not be empty; set a file path or omit env_file to use the process environment only".to_string(),
                });
            }
        }
        if self.worker.max_concurrent_tasks == 0 {
            return Err(FactoryError::InvalidConfig {
                path: path.display().to_string(),
                message: "worker.max_concurrent_tasks must be a positive integer, found 0"
                    .to_string(),
            });
        }
        if let Some(default) = &self.execution.default_executor {
            if default.trim().is_empty() {
                return Err(FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: "execution.default_executor must not be empty".to_string(),
                });
            }
        }
        if let Some(advisor) = &self.advisor {
            if advisor.max_rounds == Some(0) {
                return Err(FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: "advisor.max_rounds must be greater than 0".to_string(),
                });
            }
            if let Some(executor) = &advisor.executor {
                if executor.trim().is_empty() {
                    return Err(FactoryError::InvalidConfig {
                        path: path.display().to_string(),
                        message: "advisor.executor must not be empty".to_string(),
                    });
                }
            }
        }
        for (alias, definition) in &self.executors {
            if alias.trim().is_empty() {
                return Err(FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: "executor alias must not be empty".to_string(),
                });
            }
            if alias == "legacy" {
                return Err(FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: "executor alias 'legacy' is reserved for project compatibility; define [executor] or [executors.legacy] in the project configuration".to_string(),
                });
            }
            definition
                .validate_named(&format!("executors.{alias}"))
                .map_err(|e| FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: e.to_string(),
                })?;
        }
        Ok(())
    }

    /// Configured names in declaration order, without duplicates.
    pub fn unique_names(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.secrets
            .inject
            .iter()
            .filter(|name| seen.insert(name.as_str()))
            .cloned()
            .collect()
    }
}

fn read_config_text(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(FactoryError::InvalidConfig {
            path: path.display().to_string(),
            message: e.to_string(),
        }),
    }
}

fn invalid_name_reason(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("name must not be empty")
    } else if name.contains('=') || name.contains('\0') {
        Some("name must not contain '=' or NUL")
    } else {
        None
    }
}

pub fn validate_secret_name(name: &str) -> Result<()> {
    match invalid_name_reason(name) {
        Some(reason) => Err(FactoryError::user(format!(
            "invalid secret name '{name}': {reason}"
        ))),
        None => Ok(()),
    }
}

/// Failures resolving credentials, always naming the secret or file and
/// never carrying a value or raw sensitive file content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretError {
    NotFound { name: String },
    Unavailable { name: String, message: String },
    Failure { name: String, message: String },
    /// The configured env file is missing, unreadable, malformed, or insecure.
    EnvFile { path: String, message: String },
    /// An env-mode credential is absent from the allowed sources.
    EnvMissing { name: String, file: Option<String> },
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretError::NotFound { name } => write!(
                f,
                "secret '{name}' is not available in native credential storage; run `factory secrets set {name}`"
            ),
            SecretError::Unavailable { name, message } => write!(
                f,
                "native credential storage is unavailable while accessing secret '{name}': {message}; unlock or start the OS credential store and retry (on Linux ensure the Secret Service/keyring daemon is running and DBUS_SESSION_BUS_ADDRESS is set)"
            ),
            SecretError::Failure { name, message } => {
                write!(f, "native credential store failed for secret '{name}': {message}")
            }
            SecretError::EnvFile { path, message } => {
                write!(f, "secrets env file '{path}' cannot be used: {message}")
            }
            SecretError::EnvMissing { name, file } => match file {
                Some(path) => write!(
                    f,
                    "secret '{name}' is not available in the process environment or secrets env file '{path}'; add '{name}' to the env file (owned by you, permissions 0600) or export it"
                ),
                None => write!(
                    f,
                    "secret '{name}' is not available in the process environment; configure secrets.env_file in the machine config or export '{name}'"
                ),
            },
        }
    }
}

impl std::error::Error for SecretError {}

/// Platform-independent native credential storage interface.
pub trait CredentialStore: Send + Sync {
    /// Create or replace the named entry.
    fn set(&self, name: &str, value: &str) -> std::result::Result<(), SecretError>;
    /// Return the named entry, or `Ok(None)` when it does not exist.
    fn get(&self, name: &str) -> std::result::Result<Option<String>, SecretError>;
    /// Delete the named entry. Returns `Ok(false)` when it did not exist.
    fn delete(&self, name: &str) -> std::result::Result<bool, SecretError>;
}

/// Native OS credential store (macOS Keychain, Windows Credential Manager,
/// Linux keyutils/Secret Service). No fallback stores exist.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeCredentialStore;

#[cfg(any(test, feature = "factory_test_isolation"))]
mod test_isolation {
    use std::io::Write;

    fn record(variable: &str, operation: &str, name: &str) {
        let Some(path) = std::env::var_os(variable) else {
            return;
        };
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
        {
            let _ = writeln!(file, "{operation} {name}");
        }
    }

    pub fn violation(operation: &str, name: &str) {
        record(
            "FACTORY_TEST_CREDENTIAL_VIOLATION_LOG",
            operation,
            name,
        );
        eprintln!(
            "FACTORY_TEST_NATIVE_CREDENTIAL_ACCESS: {operation} '{name}'; \
             ordinary tests must use an injected credential provider"
        );
    }

    pub fn native_attempt(operation: &str, name: &str) {
        record(
            "FACTORY_TEST_NATIVE_CALL_LOG",
            operation,
            name,
        );
        eprintln!(
            "FACTORY_TEST_NATIVE_CREDENTIAL_BACKEND: {operation} '{name}'; \
             synthetic test backend was reached"
        );
    }

    /// Regression backstop: if the pre-construction guard is removed, this
    /// synthetic credential records the attempt without touching an OS store.
    #[derive(Debug)]
    pub struct TestCredential {
        name: String,
    }

    impl TestCredential {
        pub fn new(name: &str) -> Self {
            Self {
                name: name.to_string(),
            }
        }

        fn fail(&self, operation: &str) -> keyring::Error {
            native_attempt(operation, &self.name);
            keyring::Error::Invalid(
                "synthetic-test-backend".to_string(),
                "the test credential boundary regressed".to_string(),
            )
        }
    }

    impl keyring::credential::CredentialApi for TestCredential {
        fn set_secret(&self, _secret: &[u8]) -> keyring::Result<()> {
            Err(self.fail("set"))
        }

        fn get_secret(&self) -> keyring::Result<Vec<u8>> {
            Err(self.fail("get"))
        }

        fn delete_credential(&self) -> keyring::Result<()> {
            Err(self.fail("delete"))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    pub fn entry(name: &str) -> keyring::Entry {
        keyring::Entry::new_with_credential(Box::new(TestCredential::new(name)))
    }
}

impl NativeCredentialStore {
    #[cfg(any(test, feature = "factory_test_isolation"))]
    pub(crate) fn guard_test_access(
        operation: &str,
        name: &str,
    ) -> std::result::Result<(), SecretError> {
        test_isolation::violation(operation, name);
        Err(blocked_test_access(operation, name))
    }

    #[cfg(not(any(test, feature = "factory_test_isolation")))]
    pub(crate) fn guard_test_access(
        _operation: &str,
        _name: &str,
    ) -> std::result::Result<(), SecretError> {
        Ok(())
    }

    fn entry(name: &str) -> std::result::Result<keyring::Entry, SecretError> {
        #[cfg(any(test, feature = "factory_test_isolation"))]
        {
            return Ok(test_isolation::entry(name));
        }
        #[cfg(not(any(test, feature = "factory_test_isolation")))]
        {
            Self::production_entry(name)
        }
    }

    #[cfg(not(any(test, feature = "factory_test_isolation")))]
    fn production_entry(name: &str) -> std::result::Result<keyring::Entry, SecretError> {
        #[cfg(target_os = "linux")]
        {
            // Use the explicit persistent kernel-keyring cache + Secret
            // Service credential from the existing keyring configuration
            // (`linux-native-sync-persistent` + `crypto-rust`). Keyutils
            // serves headless/systemd workers; Secret Service backs
            // persistence across reboots.
            let credential = keyring::keyutils_persistent::KeyutilsPersistentCredential::new_with_target(
                None,
                KEYRING_SERVICE,
                name,
            )
            .map_err(|e| map_error(name, e))?;
            return Ok(keyring::Entry::new_with_credential(Box::new(credential)));
        }
        #[cfg(not(target_os = "linux"))]
        {
            keyring::Entry::new(KEYRING_SERVICE, name).map_err(|e| map_error(name, e))
        }
    }
}

/// Explicit real native integration used only by the opted-in Linux test.
/// Ordinary test-built `NativeCredentialStore` values never select this backend.
#[cfg(all(target_os = "linux", any(test, feature = "factory_test_isolation")))]
#[doc(hidden)]
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxIntegrationCredentialStore;

#[cfg(all(target_os = "linux", any(test, feature = "factory_test_isolation")))]
impl LinuxIntegrationCredentialStore {
    fn entry(name: &str) -> std::result::Result<keyring::Entry, SecretError> {
        if !matches!(
            std::env::var("FACTORY_REQUIRE_LINUX_INTEGRATIONS").as_deref(),
            Ok("1" | "true" | "TRUE" | "yes")
        ) {
            return Err(SecretError::Failure {
                name: name.to_string(),
                message: "Linux credential integration is opt-in; set FACTORY_REQUIRE_LINUX_INTEGRATIONS=1".to_string(),
            });
        }
        let credential = keyring::keyutils_persistent::KeyutilsPersistentCredential::new_with_target(
            None,
            KEYRING_SERVICE,
            name,
        )
        .map_err(|e| map_error(name, e))?;
        Ok(keyring::Entry::new_with_credential(Box::new(credential)))
    }
}

#[cfg(all(target_os = "linux", any(test, feature = "factory_test_isolation")))]
impl CredentialStore for LinuxIntegrationCredentialStore {
    fn set(&self, name: &str, value: &str) -> std::result::Result<(), SecretError> {
        let entry = Self::entry(name)?;
        entry.set_password(value).map_err(|e| map_error(name, e))
    }

    fn get(&self, name: &str) -> std::result::Result<Option<String>, SecretError> {
        let entry = Self::entry(name)?;
        match entry.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(map_error(name, e)),
        }
    }

    fn delete(&self, name: &str) -> std::result::Result<bool, SecretError> {
        let entry = Self::entry(name)?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(map_error(name, e)),
        }
    }
}

#[cfg(any(test, feature = "factory_test_isolation"))]
fn blocked_test_access(operation: &str, name: &str) -> SecretError {
    SecretError::Failure {
        name: name.to_string(),
        message: format!(
            "ordinary test native credential {operation} was blocked before OS access; inject CredentialStore"
        ),
    }
}

fn map_error(name: &str, err: keyring::Error) -> SecretError {
    match err {
        keyring::Error::NoEntry => SecretError::NotFound {
            name: name.to_string(),
        },
        keyring::Error::NoStorageAccess(inner) => SecretError::Unavailable {
            name: name.to_string(),
            message: inner.to_string(),
        },
        keyring::Error::PlatformFailure(inner) => SecretError::Unavailable {
            name: name.to_string(),
            message: inner.to_string(),
        },
        keyring::Error::BadEncoding(_) => SecretError::Failure {
            name: name.to_string(),
            message: "stored credential is not valid UTF-8".to_string(),
        },
        keyring::Error::TooLong(attr, limit) => SecretError::Failure {
            name: name.to_string(),
            message: format!("attribute '{attr}' exceeds the platform limit of {limit}"),
        },
        keyring::Error::Invalid(attr, reason) => SecretError::Failure {
            name: name.to_string(),
            message: format!("attribute '{attr}' is invalid: {reason}"),
        },
        keyring::Error::Ambiguous(_) => SecretError::Failure {
            name: name.to_string(),
            message: "multiple native credential entries match".to_string(),
        },
        other => SecretError::Failure {
            name: name.to_string(),
            message: other.to_string(),
        },
    }
}

impl CredentialStore for NativeCredentialStore {
    fn set(&self, name: &str, value: &str) -> std::result::Result<(), SecretError> {
        Self::guard_test_access("set", name)?;
        let entry = Self::entry(name)?;
        entry.set_password(value).map_err(|e| map_error(name, e))
    }

    fn get(&self, name: &str) -> std::result::Result<Option<String>, SecretError> {
        Self::guard_test_access("get", name)?;
        let entry = Self::entry(name)?;
        match entry.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(map_error(name, e)),
        }
    }

    fn delete(&self, name: &str) -> std::result::Result<bool, SecretError> {
        Self::guard_test_access("delete", name)?;
        let entry = Self::entry(name)?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(map_error(name, e)),
        }
    }
}

/// Retrieve every configured secret from native storage. Only the given
/// allowlisted names are requested; environment variables are never consulted.
pub fn resolve_secrets(
    names: &[String],
    store: &dyn CredentialStore,
) -> std::result::Result<Vec<(String, String)>, SecretError> {
    let mut resolved = Vec::with_capacity(names.len());
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name.as_str()) {
            continue;
        }
        match store.get(name)? {
            Some(value) => resolved.push((name.clone(), value)),
            None => return Err(SecretError::NotFound { name: name.clone() }),
        }
    }
    Ok(resolved)
}

/// Production process-environment lookup for env-mode credential resolution.
/// Values are returned verbatim; callers treat empty values as absent.
pub fn system_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Resolution result for one consumer (executors, notifications, redaction,
/// CLI availability). `env_file_keys` lists every key present in a parsed env
/// file so executors can scrub non-allowlisted inherited entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSecrets {
    pub backend: SecretBackend,
    pub values: Vec<(String, String)>,
    pub env_file_keys: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct EnvFileData {
    path: PathBuf,
    keys: BTreeSet<String>,
    values: BTreeMap<String, String>,
}

fn env_file_error(path: &Path, message: impl Into<String>) -> SecretError {
    SecretError::EnvFile {
        path: path.display().to_string(),
        message: message.into(),
    }
}

fn expand_env_file_path(raw: &str) -> std::result::Result<PathBuf, SecretError> {
    let raw_path = Path::new(raw);
    if raw == "~" {
        return dirs::home_dir().map(PathBuf::from).ok_or_else(|| {
            env_file_error(raw_path, "cannot expand '~' because the current home directory is unknown")
        });
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return dirs::home_dir().map(|home| home.join(rest)).ok_or_else(|| {
            env_file_error(raw_path, "cannot expand '~' because the current home directory is unknown")
        });
    }
    Ok(PathBuf::from(raw))
}

fn configured_env_file(config: &SecretsSection) -> std::result::Result<Option<EnvFileData>, SecretError> {
    let Some(raw) = config.env_file.as_deref() else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Err(env_file_error(
            Path::new(raw),
            "secrets.env_file is empty; set a file path or omit env_file to use the process environment only",
        ));
    }
    let path = expand_env_file_path(raw)?;
    load_env_file(&path).map(Some)
}

/// Read and validate the env file as data. Opens the file first and validates
/// ownership/permissions on that exact descriptor before consuming its bytes.
fn load_env_file(path: &Path) -> std::result::Result<EnvFileData, SecretError> {
    let mut file = std::fs::File::open(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => env_file_error(
            path,
            "file does not exist; create it as a plaintext KEY=VALUE file owned by the current user with permissions 0600, or remove secrets.env_file to use the process environment only",
        ),
        std::io::ErrorKind::PermissionDenied => {
            env_file_error(path, format!("file is not readable: {e}"))
        }
        _ => env_file_error(path, format!("file is not readable: {e}")),
    })?;
    let meta = file
        .metadata()
        .map_err(|e| env_file_error(path, format!("cannot inspect file metadata: {e}")))?;
    if !meta.is_file() {
        return Err(env_file_error(path, "path is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let current_uid = unsafe { libc::geteuid() } as u32;
        if meta.uid() != current_uid {
            return Err(env_file_error(
                path,
                format!(
                    "file must be owned by the current user (uid {current_uid}), found uid {}",
                    meta.uid()
                ),
            ));
        }
        let mode = meta.mode() & 0o7777;
        if mode != 0o600 {
            return Err(env_file_error(
                path,
                format!(
                    "file must have owner-only permissions 0600, found {mode:04o}; run `chmod 600 {}`",
                    path.display()
                ),
            ));
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| env_file_error(path, format!("file is not readable: {e}")))?;
    parse_env_file(path, &bytes)
}

fn valid_env_file_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse_env_file(
    path: &Path,
    bytes: &[u8],
) -> std::result::Result<EnvFileData, SecretError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| env_file_error(path, "file is malformed: content is not valid UTF-8"))?;
    let mut values = BTreeMap::new();
    let mut keys = BTreeSet::new();
    for (index, raw_line) in text.split('\n').enumerate() {
        let line_no = index + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed_start = line.trim_start_matches(|c| c == ' ' || c == '\t');
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(env_file_error(
                path,
                format!("file is malformed at line {line_no}: expected a plaintext KEY=VALUE line"),
            ));
        };
        if !valid_env_file_key(key) {
            return Err(env_file_error(
                path,
                format!(
                    "file is malformed at line {line_no}: invalid key name; expected letters, digits and underscores, not starting with a digit"
                ),
            ));
        }
        if values.contains_key(key) {
            return Err(env_file_error(
                path,
                format!("file is malformed at line {line_no}: duplicate key '{key}'"),
            ));
        }
        keys.insert(key.to_string());
        values.insert(key.to_string(), value.to_string());
    }
    Ok(EnvFileData {
        path: path.to_path_buf(),
        keys,
        values,
    })
}

/// Resolve requested credentials through the configured backend. Native mode
/// consults only the OS credential store; env mode consults the process
/// environment first, then the optional env file, and never touches `store`.
/// Duplicate names are resolved once in declaration order.
pub fn resolve_secrets_for_config(
    config: &SecretsSection,
    names: &[String],
    store: &dyn CredentialStore,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<ResolvedSecrets, SecretError> {
    if config.backend() == SecretBackend::Native {
        let values = resolve_secrets(names, store)?;
        return Ok(ResolvedSecrets {
            backend: SecretBackend::Native,
            values,
            env_file_keys: BTreeSet::new(),
        });
    }

    let mut resolved = Vec::with_capacity(names.len());
    let mut seen = BTreeSet::new();
    let mut file: Option<EnvFileData> = None;
    let mut file_attempted = false;
    let mut file_error: Option<SecretError> = None;
    for name in names {
        if !seen.insert(name.as_str()) {
            continue;
        }
        if let Some(value) = get_env(name).filter(|value| !value.is_empty()) {
            resolved.push((name.clone(), value));
            continue;
        }
        if !file_attempted {
            file_attempted = true;
            match configured_env_file(config) {
                Ok(Some(data)) => file = Some(data),
                Ok(None) => {}
                Err(e) => file_error = Some(e),
            }
        }
        if let Some(err) = &file_error {
            return Err(err.clone());
        }
        let Some(data) = &file else {
            return Err(SecretError::EnvMissing {
                name: name.clone(),
                file: None,
            });
        };
        match data.values.get(name).filter(|value| !value.is_empty()) {
            Some(value) => resolved.push((name.clone(), value.clone())),
            None => {
                return Err(SecretError::EnvMissing {
                    name: name.clone(),
                    file: Some(data.path.display().to_string()),
                });
            }
        }
    }

    // Collect all env-file keys for child-environment scrubbing. If every
    // requested credential came from the process environment the file was not
    // needed for resolution; load it best-effort so unrelated file entries can
    // still be removed from inherited executor environments.
    let env_file_keys = if let Some(data) = &file {
        data.keys.clone()
    } else if config.env_file.is_some() {
        match configured_env_file(config) {
            Ok(Some(data)) => data.keys,
            Ok(None) => BTreeSet::new(),
            Err(_) => BTreeSet::new(),
        }
    } else {
        BTreeSet::new()
    };

    Ok(ResolvedSecrets {
        backend: SecretBackend::Env,
        values: resolved,
        env_file_keys,
    })
}

/// Best-effort resolution for redaction: returns every available requested
/// credential, skipping missing names and unusable env files so one absent
/// credential cannot disable redaction of others. Native mode reads only the
/// store; env mode reads process environment first, then only the env file,
/// and never touches `store`.
pub fn resolve_available_secrets_for_config(
    config: &SecretsSection,
    names: &[String],
    store: &dyn CredentialStore,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut resolved = Vec::new();
    let mut seen = BTreeSet::new();
    if config.backend() == SecretBackend::Native {
        for name in names {
            if !seen.insert(name.as_str()) {
                continue;
            }
            if let Ok(Some(value)) = store.get(name) {
                if !value.is_empty() {
                    resolved.push((name.clone(), value));
                }
            }
        }
        return resolved;
    }

    let mut file: Option<EnvFileData> = None;
    let mut file_loaded = false;
    for name in names {
        if !seen.insert(name.as_str()) {
            continue;
        }
        if let Some(value) = get_env(name).filter(|value| !value.is_empty()) {
            resolved.push((name.clone(), value));
            continue;
        }
        if !file_loaded {
            file = configured_env_file(config).ok().flatten();
            file_loaded = true;
        }
        if let Some(data) = &file {
            if let Some(value) = data.values.get(name).filter(|value| !value.is_empty()) {
                resolved.push((name.clone(), value.clone()));
            }
        }
    }
    resolved
}

/// Resolve one credential through the configured backend without exposing its
/// value in errors. `Ok(None)` means absent; env-file problems are `Err`.
pub fn resolve_one_secret(
    config: &SecretsSection,
    name: &str,
    store: &dyn CredentialStore,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<Option<String>, SecretError> {
    match config.backend() {
        SecretBackend::Native => match store.get(name) {
            Ok(Some(value)) if !value.is_empty() => Ok(Some(value)),
            Ok(_) | Err(SecretError::NotFound { .. }) => Ok(None),
            Err(e) => Err(e),
        },
        SecretBackend::Env => {
            if let Some(value) = get_env(name).filter(|value| !value.is_empty()) {
                return Ok(Some(value));
            }
            match configured_env_file(config)? {
                Some(data) => Ok(data
                    .values
                    .get(name)
                    .filter(|value| !value.is_empty())
                    .cloned()),
                None => Ok(None),
            }
        }
    }
}

/// Whether an environment variable name looks like a credential that must not
/// be inherited by executors in env mode unless explicitly allowlisted.
pub fn is_credential_like_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "PASSCODE"]
        .iter()
        .any(|marker| upper.contains(marker))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    Missing,
    Unavailable,
}

impl Availability {
    pub fn label(self) -> &'static str {
        match self {
            Availability::Available => "available",
            Availability::Missing => "missing",
            Availability::Unavailable => "unavailable",
        }
    }
}

/// Check whether a configured secret is present without exposing its value.
pub fn availability(store: &dyn CredentialStore, name: &str) -> (Availability, Option<String>) {
    match store.get(name) {
        Ok(Some(_)) => (Availability::Available, None),
        Ok(None) => (Availability::Missing, None),
        Err(SecretError::NotFound { .. }) => (Availability::Missing, None),
        Err(e) => (Availability::Unavailable, Some(e.to_string())),
    }
}

/// Backend-aware availability check. Env mode never probes the native store;
/// file errors are reported as `unavailable` with a sanitized diagnostic.
pub fn availability_for_config(
    config: &SecretsSection,
    store: &dyn CredentialStore,
    name: &str,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> (Availability, Option<String>) {
    match config.backend() {
        SecretBackend::Native => availability(store, name),
        SecretBackend::Env => {
            if get_env(name).filter(|value| !value.is_empty()).is_some() {
                return (Availability::Available, None);
            }
            match configured_env_file(config) {
                Ok(Some(data)) => {
                    if data
                        .values
                        .get(name)
                        .filter(|value| !value.is_empty())
                        .is_some()
                    {
                        (Availability::Available, None)
                    } else {
                        (Availability::Missing, None)
                    }
                }
                Ok(None) => (Availability::Missing, None),
                Err(e) => (Availability::Unavailable, Some(e.to_string())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeStore {
        values: Mutex<BTreeMap<String, String>>,
        inaccessible: bool,
        requested: Mutex<Vec<String>>,
    }

    impl FakeStore {
        fn new(entries: &[(&str, &str)]) -> Self {
            let store = Self::default();
            {
                let mut values = store.values.lock().unwrap();
                for (k, v) in entries {
                    values.insert((*k).to_string(), (*v).to_string());
                }
            }
            store
        }

        fn requested(&self) -> Vec<String> {
            self.requested.lock().unwrap().clone()
        }
    }

    impl CredentialStore for FakeStore {
        fn set(&self, name: &str, value: &str) -> std::result::Result<(), SecretError> {
            if self.inaccessible {
                return Err(SecretError::Unavailable {
                    name: name.to_string(),
                    message: "keychain locked".to_string(),
                });
            }
            self.values
                .lock()
                .unwrap()
                .insert(name.to_string(), value.to_string());
            Ok(())
        }

        fn get(&self, name: &str) -> std::result::Result<Option<String>, SecretError> {
            self.requested.lock().unwrap().push(name.to_string());
            if self.inaccessible {
                return Err(SecretError::Unavailable {
                    name: name.to_string(),
                    message: "no session bus".to_string(),
                });
            }
            Ok(self.values.lock().unwrap().get(name).cloned())
        }

        fn delete(&self, name: &str) -> std::result::Result<bool, SecretError> {
            if self.inaccessible {
                return Err(SecretError::Unavailable {
                    name: name.to_string(),
                    message: "no session bus".to_string(),
                });
            }
            Ok(self.values.lock().unwrap().remove(name).is_some())
        }
    }

    #[test]
    fn missing_machine_config_means_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = MachineConfig::load_from(&tmp.path().join("config.toml")).unwrap();
        assert!(cfg.secrets.inject.is_empty());
        assert!(cfg.unique_names().is_empty());
    }

    #[test]
    fn machine_permissions_preserve_section_presence_and_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for (text, expected) in [
            ("[permissions]\nallow = [\"file_write\", \"network\"]\n", vec!["file_write".to_string(), "network".to_string()]),
            ("[permissions]\nallow = []\n", Vec::<String>::new()),
            ("[permissions]\n", vec!["file_write".to_string(), "network".to_string()]),
        ] {
            std::fs::write(&path, text).unwrap();
            let cfg = MachineConfig::load_from(&path).unwrap();
            assert_eq!(cfg.permissions.as_ref().unwrap().allow, expected);
            let serialized = toml::to_string(&cfg).unwrap();
            let roundtrip: MachineConfig = toml::from_str(&serialized).unwrap();
            assert_eq!(roundtrip.permissions, cfg.permissions);
            let runtime = MachineConfig::load_runtime_from(&path).unwrap();
            assert_eq!(runtime.permissions, cfg.permissions);
        }

        std::fs::write(&path, "[secrets]\ninject = []\n").unwrap();
        assert!(MachineConfig::load_from(&path).unwrap().permissions.is_none());
        assert!(!toml::to_string(&MachineConfig::default()).unwrap().contains("[permissions]"));
    }

    #[test]
    fn machine_permissions_reject_unknown_names_and_malformed_lists_with_source_path() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for (text, marker) in [
            ("[permissions]\nallow = [\"unknown_operation\"]\n", "unknown_operation"),
            ("[permissions]\nallow = \"file_write\"\n", "file_write"),
            ("[permissions]\nallow = [1]\n", "allow[0]"),
        ] {
            std::fs::write(&path, text).unwrap();
            for error in [
                MachineConfig::load_from(&path).unwrap_err().to_string(),
                MachineConfig::load_runtime_from(&path).unwrap_err().to_string(),
            ] {
                assert!(error.contains(&path.display().to_string()), "{error}");
                assert!(error.contains("global.permissions.allow"), "{error}");
                assert!(error.contains(marker), "{error}");
            }
        }
    }

    #[test]
    fn machine_config_parses_and_dedupes_inject_list() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[secrets]\ninject = [\"TYPESAFE_API_KEY\", \"CUSTOM_TOKEN\", \"TYPESAFE_API_KEY\"]\n",
        )
        .unwrap();
        let cfg = MachineConfig::load_from(&path).unwrap();
        assert_eq!(cfg.unique_names(), vec!["TYPESAFE_API_KEY", "CUSTOM_TOKEN"]);
    }

    #[test]
    fn machine_config_rejects_invalid_names_and_unknown_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[secrets]\ninject = [\"A=B\"]\n").unwrap();
        assert!(matches!(
            MachineConfig::load_from(&path),
            Err(FactoryError::InvalidConfig { .. })
        ));
        std::fs::write(&path, "[secrets]\ninject = [\"A\"]\nkeychain = \"login\"\n").unwrap();
        assert!(matches!(
            MachineConfig::load_from(&path),
            Err(FactoryError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn worker_limit_defaults_to_one() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let cfg = MachineConfig::load_from(&tmp.path().join("absent.toml")).unwrap();
        assert_eq!(cfg.worker.max_concurrent_tasks, 1);
        std::fs::write(&path, "[worker]\n").unwrap();
        let cfg = MachineConfig::load_from(&path).unwrap();
        assert_eq!(cfg.worker.max_concurrent_tasks, 1);
        std::fs::write(&path, "[worker]\nmax_concurrent_tasks = 4\n").unwrap();
        let cfg = MachineConfig::load_from(&path).unwrap();
        assert_eq!(cfg.worker.max_concurrent_tasks, 4);
    }

    #[test]
    fn worker_limit_rejects_non_positive_values() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for value in ["0", "-1", "3.5", "\"3\"", ""] {
            std::fs::write(&path, &format!("[worker]\nmax_concurrent_tasks = {value}\n")).unwrap();
            assert!(
                matches!(
                    MachineConfig::load_from(&path),
                    Err(FactoryError::InvalidConfig { .. })
                ),
                "value {value} must be rejected"
            );
        }
        std::fs::write(&path, "[worker]\nmax_concurrent_tasks = 0\n").unwrap();
        let err = MachineConfig::load_from(&path).unwrap_err();
        assert!(
            err.to_string().contains("worker.max_concurrent_tasks"),
            "error must name the key: {err}"
        );
    }

    #[test]
    fn worker_section_rejects_unknown_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[worker]\nparallel = 2\n").unwrap();
        assert!(matches!(
            MachineConfig::load_from(&path),
            Err(FactoryError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn runtime_load_ignores_invalid_worker_values() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        // Valid TOML, invalid concurrency values: startup refuses, runtime
        // consumers keep working with the default.
        for value in ["0", "-1", "3.5", "\"3\""] {
            std::fs::write(&path, &format!("[worker]\nmax_concurrent_tasks = {value}\n")).unwrap();
            assert!(
                matches!(
                    MachineConfig::load_from(&path),
                    Err(FactoryError::InvalidConfig { .. })
                ),
                "startup load must still reject {value}"
            );
            let runtime = MachineConfig::load_runtime_from(&path)
                .unwrap_or_else(|e| panic!("runtime load must accept {value}: {e}"));
            assert_eq!(runtime.worker.max_concurrent_tasks, 1);
        }
        // A syntactically broken file is still a configuration error for
        // every consumer.
        std::fs::write(&path, "[worker]\nmax_concurrent_tasks = nope\n").unwrap();
        assert!(matches!(
            MachineConfig::load_runtime_from(&path),
            Err(FactoryError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn runtime_load_keeps_strict_validation_outside_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[secrets]\ninject = [\"TYPESAFE_API_KEY\"]\n\n[notifications.telegram]\nenabled = true\nchat_id = \"42\"\n",
        )
        .unwrap();
        let runtime = MachineConfig::load_runtime_from(&path).unwrap();
        assert_eq!(runtime.unique_names(), vec!["TYPESAFE_API_KEY"]);
        assert!(runtime.notifications.telegram.enabled);
        assert_eq!(runtime.notifications.telegram.chat_id.as_deref(), Some("42"));
        std::fs::write(&path, "[notifications.telegram]\nenabled = true\nchat_is = \"42\"\n").unwrap();
        assert!(matches!(
            MachineConfig::load_runtime_from(&path),
            Err(FactoryError::InvalidConfig { .. })
        ));
        std::fs::write(&path, "[secrets]\ninject = [\"A=B\"]\n").unwrap();
        assert!(matches!(
            MachineConfig::load_runtime_from(&path),
            Err(FactoryError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn resolves_only_allowlisted_names() {
        let store = FakeStore::new(&[
            ("TYPESAFE_API_KEY", "secret-one"),
            ("ARBITRARY_NAME", "secret-two"),
            ("OTHER", "not-requested"),
        ]);
        let names = vec!["TYPESAFE_API_KEY".to_string(), "ARBITRARY_NAME".to_string()];
        let resolved = resolve_secrets(&names, &store).unwrap();
        assert_eq!(
            resolved,
            vec![
                ("TYPESAFE_API_KEY".to_string(), "secret-one".to_string()),
                ("ARBITRARY_NAME".to_string(), "secret-two".to_string()),
            ]
        );
        assert_eq!(
            store.requested(),
            vec!["TYPESAFE_API_KEY", "ARBITRARY_NAME"]
        );
    }

    #[test]
    fn missing_secret_names_the_secret_without_value() {
        let store = FakeStore::new(&[("PRESENT", "super-secret-value")]);
        let err = resolve_secrets(&["PRESENT".to_string(), "MISSING_KEY".to_string()], &store)
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("MISSING_KEY"));
        assert!(msg.contains("factory secrets set MISSING_KEY"));
        assert!(!msg.contains("super-secret-value"));
    }

    #[test]
    fn unavailable_store_reports_error_without_fallback() {
        let store = FakeStore::new(&[("TYPESAFE_API_KEY", "native-value")]);
        let store = FakeStore {
            inaccessible: true,
            ..store
        };
        let err = resolve_secrets(&["TYPESAFE_API_KEY".to_string()], &store).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("TYPESAFE_API_KEY"));
        assert!(msg.contains("unavailable"));
        assert!(!msg.contains("native-value"));
    }

    #[test]
    fn availability_reports_without_exposing_values() {
        let mut store = FakeStore::new(&[("PRESENT", "secret-value")]);
        assert_eq!(availability(&store, "PRESENT").0, Availability::Available);
        assert_eq!(availability(&store, "ABSENT").0, Availability::Missing);
        store.inaccessible = true;
        let (avail, detail) = availability(&store, "PRESENT");
        assert_eq!(avail, Availability::Unavailable);
        assert!(detail.unwrap().contains("PRESENT"));
    }

    #[test]
    fn telegram_notifications_default_disabled_with_default_events() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = MachineConfig::load_from(&tmp.path().join("config.toml")).unwrap();
        let telegram = cfg.notifications.telegram;
        assert!(!telegram.enabled);
        assert!(telegram.chat_id.is_none());
        assert_eq!(
            telegram.events,
            vec![
                "running",
                "completed",
                "failed",
                "interrupted",
                "paused",
                "resumed",
                "retried"
            ]
        );
        for event in DEFAULT_TELEGRAM_EVENTS {
            assert!(telegram.event_enabled(event));
        }
    }

    #[test]
    fn telegram_section_parses_and_event_filter_defaults_when_omitted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[notifications.telegram]\nenabled = true\nchat_id = \"123456789\"\n",
        )
        .unwrap();
        let cfg = MachineConfig::load_from(&path).unwrap();
        let telegram = cfg.notifications.telegram;
        assert!(telegram.enabled);
        assert_eq!(telegram.chat_id.as_deref(), Some("123456789"));
        assert!(telegram.event_enabled("running"));
        assert!(telegram.event_enabled("interrupted"));

        std::fs::write(
            &path,
            "[notifications.telegram]\nenabled = true\nchat_id = -100123\nevents = [\"failed\"]\n",
        )
        .unwrap();
        let cfg = MachineConfig::load_from(&path).unwrap();
        let telegram = cfg.notifications.telegram;
        assert_eq!(telegram.chat_id.as_deref(), Some("-100123"));
        assert!(telegram.event_enabled("failed"));
        assert!(!telegram.event_enabled("completed"));
    }

    #[test]
    fn global_executor_settings_round_trip_with_existing_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[worker]
max_concurrent_tasks = 3

[secrets]
inject = ["API_KEY"]

[notifications.telegram]
enabled = true
chat_id = "99"

[execution]
default_executor = "deepseek"

[executors.deepseek]
description = "DeepSeek backend"
command = "deepseek-agent --run"
timeout_seconds = 120
max_attempts = 4
env = { MODE = "fast" }
[executors.deepseek.session]
mode = "persistent"
start_args = "--start"
resume_args = "--resume"

[executors.local]
command = "local-agent"
"#,
        )
        .unwrap();
        let cfg = MachineConfig::load_from(&path).unwrap();
        assert_eq!(cfg.worker.max_concurrent_tasks, 3);
        assert_eq!(cfg.unique_names(), vec!["API_KEY"]);
        assert!(cfg.notifications.telegram.enabled);
        assert_eq!(cfg.notifications.telegram.chat_id.as_deref(), Some("99"));
        assert_eq!(cfg.execution.default_executor.as_deref(), Some("deepseek"));
        assert_eq!(cfg.executors.len(), 2);
        let deepseek = cfg.executors.get("deepseek").unwrap();
        assert_eq!(deepseek.description.as_deref(), Some("DeepSeek backend"));
        assert_eq!(deepseek.command, "deepseek-agent --run");
        assert_eq!(deepseek.timeout_seconds, 120);
        assert_eq!(deepseek.max_attempts, 4);
        assert_eq!(deepseek.env.get("MODE").map(String::as_str), Some("fast"));
        assert!(deepseek.session.is_persistent());
        assert_eq!(deepseek.session.start_args(), "--start");
        assert_eq!(deepseek.session.resume_args(), "--resume");
        let local = cfg.executors.get("local").unwrap();
        assert_eq!(local.command, "local-agent");
        assert_eq!(local.timeout_seconds, 28_800);
        assert_eq!(local.max_attempts, 10);
        assert!(local.env.is_empty());
        assert!(!local.session.is_persistent());

        let serialized = toml::to_string(&cfg).unwrap();
        let roundtrip_path = tmp.path().join("roundtrip.toml");
        std::fs::write(&roundtrip_path, &serialized).unwrap();
        let roundtrip = MachineConfig::load_from(&roundtrip_path).unwrap();
        assert_eq!(roundtrip.worker.max_concurrent_tasks, 3);
        assert_eq!(roundtrip.unique_names(), vec!["API_KEY"]);
        assert!(roundtrip.notifications.telegram.enabled);
        assert_eq!(roundtrip.notifications.telegram.chat_id.as_deref(), Some("99"));
        assert_eq!(roundtrip.execution.default_executor.as_deref(), Some("deepseek"));
        assert_eq!(roundtrip.executors, cfg.executors);

        let runtime = MachineConfig::load_runtime_from(&roundtrip_path).unwrap();
        assert_eq!(runtime.execution.default_executor.as_deref(), Some("deepseek"));
        assert_eq!(runtime.executors, cfg.executors);
        assert_eq!(runtime.unique_names(), vec!["API_KEY"]);
    }

    #[test]
    fn global_executor_settings_validate_alias_reservation_and_required_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for body in [
            "[execution]\ndefault_executor = \"\"\n",
            "[executors.legacy]\ncommand = \"x\"\n",
            "[executors.deepseek]\ndescription = \"missing command\"\n",
            "[executors.deepseek]\ncommand = \"x\"\nmax_attempts = 0\n",
            "[executors.deepseek]\ncommand = \"x\"\ntimeout_seconds = 0\n",
            "[executors.deepseek]\ncommand = \"x\"\nunknown = true\n",
        ] {
            std::fs::write(&path, body).unwrap();
            let err = MachineConfig::load_from(&path).unwrap_err();
            assert!(
                matches!(err, FactoryError::InvalidConfig { .. }),
                "expected InvalidConfig for {body:?}, got {err:?}"
            );
        }
        std::fs::write(&path, "[executors.deepseek]\ncommand = \"x\"\ntimeout_seconds = 5\n").unwrap();
        let cfg = MachineConfig::load_from(&path).unwrap();
        assert_eq!(cfg.executors["deepseek"].timeout_seconds, 5);
        assert_eq!(cfg.executors["deepseek"].max_attempts, 10);
    }

    #[test]
    fn secrets_backend_config_defaults_to_native_and_rejects_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        for (body, expected_env) in [
            ("[secrets]\ninject = [\"API_KEY\"]\n", false),
            ("[secrets]\nbackend = \"native\"\ninject = [\"API_KEY\"]\n", false),
            (
                "[secrets]\nbackend = \"env\"\nenv_file = \"~/.factory/secrets.env\"\ninject = [\"API_KEY\"]\n",
                true,
            ),
        ] {
            std::fs::write(&path, body).unwrap();
            let cfg = MachineConfig::load_from(&path).unwrap();
            assert_eq!(cfg.secrets.is_env(), expected_env, "{body}");
            if expected_env {
                assert_eq!(
                    cfg.secrets.env_file.as_deref(),
                    Some("~/.factory/secrets.env")
                );
            }
            let runtime = MachineConfig::load_runtime_from(&path).unwrap();
            assert_eq!(runtime.secrets.is_env(), expected_env, "{body}");
        }
        std::fs::write(&path, "[secrets]\nbackend = \"vault\"\n").unwrap();
        let err = MachineConfig::load_from(&path).unwrap_err().to_string();
        assert!(err.contains("unknown secrets backend"), "{err}");
        assert!(err.contains("native") && err.contains("env"), "{err}");
        let err = MachineConfig::load_runtime_from(&path)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown secrets backend"), "{err}");
        std::fs::write(&path, "[secrets]\nbackend = \"env\"\nenv_file = \"\"\n").unwrap();
        assert!(matches!(
            MachineConfig::load_from(&path),
            Err(FactoryError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn env_file_tilde_expansion_uses_home_directory() {
        if let Some(home) = dirs::home_dir() {
            assert_eq!(expand_env_file_path("~").unwrap(), home);
            assert_eq!(
                expand_env_file_path("~/secrets.env").unwrap(),
                home.join("secrets.env")
            );
        }
        assert_eq!(
            expand_env_file_path("/abs/secrets.env").unwrap(),
            PathBuf::from("/abs/secrets.env")
        );
    }

    #[cfg(unix)]
    fn write_private_env_file(path: &Path, content: &str) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        drop(file);
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn env_backend_prefers_environment_then_file_and_never_touches_native_store() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_file = tmp.path().join("secrets.env");
        let original = "# comment\n\nAPI_KEY=file-api-value\nSECOND_KEY=file-second-value\nTELEGRAM_BOT_TOKEN=file-tg\n";
        write_private_env_file(&secret_file, original);
        let section = SecretsSection {
            backend: Some(SecretBackend::Env),
            env_file: Some(secret_file.display().to_string()),
            inject: vec!["API_KEY".into(), "SECOND_KEY".into()],
        };
        let store = FakeStore::new(&[
            ("API_KEY", "native-api-value"),
            ("SECOND_KEY", "native-second-value"),
        ]);
        let env = BTreeMap::from([("API_KEY".to_string(), "env-api-value".to_string())]);
        let lookup = |name: &str| env.get(name).cloned();
        let resolved =
            resolve_secrets_for_config(&section, &section.inject, &store, &lookup).unwrap();
        assert_eq!(resolved.backend, SecretBackend::Env);
        assert_eq!(
            resolved.values,
            vec![
                ("API_KEY".to_string(), "env-api-value".to_string()),
                ("SECOND_KEY".to_string(), "file-second-value".to_string()),
            ]
        );
        assert!(resolved.env_file_keys.contains("TELEGRAM_BOT_TOKEN"));
        assert!(
            store.requested().is_empty(),
            "native store must not be consulted in env mode"
        );

        let env_only = SecretsSection {
            backend: Some(SecretBackend::Env),
            env_file: None,
            inject: vec!["API_KEY".into()],
        };
        let resolved = resolve_secrets_for_config(&env_only, &env_only.inject, &store, &lookup)
            .unwrap();
        assert_eq!(
            resolved.values,
            vec![("API_KEY".to_string(), "env-api-value".to_string())]
        );
        let err = resolve_secrets_for_config(
            &env_only,
            &["MISSING_KEY".to_string()],
            &store,
            &lookup,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("MISSING_KEY"), "{err}");
        assert!(err.contains("process environment"), "{err}");
        assert!(!err.contains("env-api-value"), "{err}");
        assert!(store.requested().is_empty());

        // Switching env -> native -> env preserves native entries and file.
        let mut native_section = section.clone();
        native_section.backend = Some(SecretBackend::Native);
        let native =
            resolve_secrets_for_config(&native_section, &native_section.inject, &store, &lookup)
                .unwrap();
        assert_eq!(native.backend, SecretBackend::Native);
        assert_eq!(
            native.values,
            vec![
                ("API_KEY".to_string(), "native-api-value".to_string()),
                ("SECOND_KEY".to_string(), "native-second-value".to_string()),
            ]
        );
        assert_eq!(store.requested(), vec!["API_KEY", "SECOND_KEY"]);
        let again = resolve_secrets_for_config(&section, &section.inject, &store, &lookup).unwrap();
        assert_eq!(
            again.values,
            vec![
                ("API_KEY".to_string(), "env-api-value".to_string()),
                ("SECOND_KEY".to_string(), "file-second-value".to_string()),
            ]
        );
        assert_eq!(
            store.requested(),
            vec!["API_KEY", "SECOND_KEY"],
            "env resolution must not add native store reads"
        );
        assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), original);
        assert_eq!(store.values.lock().unwrap().len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn env_file_parses_plaintext_as_data_and_keeps_file_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("should-not-exist");
        let secret_file = tmp.path().join("secrets.env");
        let content = format!(
            "# comment\r\n\r\nAPI_KEY=literal-value#not-a-comment\r\nCMD=$(touch {})\r\nBACKTICK=`touch {}`\r\nQUOTED=\"literal\"\r\n",
            marker.display(),
            marker.display()
        );
        write_private_env_file(&secret_file, &content);
        let section = SecretsSection {
            backend: Some(SecretBackend::Env),
            env_file: Some(secret_file.display().to_string()),
            inject: vec![
                "API_KEY".into(),
                "CMD".into(),
                "BACKTICK".into(),
                "QUOTED".into(),
            ],
        };
        let store = FakeStore::default();
        let none = |_: &str| -> Option<String> { None };
        let resolved =
            resolve_secrets_for_config(&section, &section.inject, &store, &none).unwrap();
        let values: BTreeMap<String, String> = resolved.values.into_iter().collect();
        assert_eq!(values["API_KEY"].as_str(), "literal-value#not-a-comment");
        assert_eq!(values["QUOTED"].as_str(), "\"literal\"");
        assert!(values["CMD"].starts_with("$(touch "));
        assert!(values["BACKTICK"].starts_with('`'));
        assert!(!marker.exists(), "shell syntax must not be evaluated");
        assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), content);
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&secret_file).unwrap();
            assert_eq!(meta.mode() & 0o777, 0o600);
        }
        assert!(store.requested().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn env_file_rejects_insecure_and_malformed_files_without_leaking_content() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let secret_file = tmp.path().join("secrets.env");
        let secret_value = "super-sensitive-value-123";
        let section = SecretsSection {
            backend: Some(SecretBackend::Env),
            env_file: Some(secret_file.display().to_string()),
            inject: vec!["API_KEY".into()],
        };
        let store = FakeStore::default();
        let none = |_: &str| -> Option<String> { None };
        write_private_env_file(&secret_file, &format!("API_KEY={secret_value}\n"));
        {
            let mut perms = std::fs::metadata(&secret_file).unwrap().permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&secret_file, perms).unwrap();
        }
        let err = resolve_secrets_for_config(&section, &section.inject, &store, &none)
            .unwrap_err()
            .to_string();
        assert!(err.contains("0600"), "{err}");
        assert!(!err.contains(secret_value), "{err}");
        assert_eq!(
            std::fs::metadata(&secret_file).unwrap().permissions().mode() & 0o777,
            0o644,
            "Factory must not modify user-managed file permissions"
        );
        let mut perms = std::fs::metadata(&secret_file).unwrap().permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&secret_file, perms).unwrap();

        for bad in [
            format!("{secret_value}\n"),
            format!("BAD KEY={secret_value}\n"),
            format!("API_KEY={secret_value}\nAPI_KEY=other-secret-value\n"),
        ] {
            write_private_env_file(&secret_file, &bad);
            let err = resolve_secrets_for_config(&section, &section.inject, &store, &none)
                .unwrap_err()
                .to_string();
            assert!(err.contains("malformed"), "{err}");
            assert!(err.contains("line"), "{err}");
            assert!(!err.contains(secret_value), "{err}");
            assert!(!err.contains("other-secret-value"), "{err}");
        }

        // Insecure ownership when running privileged enough to change it.
        if unsafe { libc::geteuid() } == 0 {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            write_private_env_file(&secret_file, &format!("API_KEY={secret_value}\n"));
            let path = CString::new(secret_file.as_os_str().as_bytes()).unwrap();
            let rc = unsafe { libc::chown(path.as_ptr(), 65534, u32::MAX) };
            if rc == 0 {
                let err = resolve_secrets_for_config(&section, &section.inject, &store, &none)
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("owned by the current user"), "{err}");
                assert!(!err.contains(secret_value), "{err}");
            }
        }

        std::fs::remove_file(&secret_file).unwrap();
        let err = resolve_secrets_for_config(&section, &section.inject, &store, &none)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");
        let (availability, detail) =
            availability_for_config(&section, &store, "API_KEY", &none);
        assert_eq!(availability, Availability::Unavailable);
        assert!(detail.unwrap().contains("does not exist"));
        assert!(store.requested().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn env_availability_reports_states_without_native_access() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_file = tmp.path().join("secrets.env");
        write_private_env_file(&secret_file, "API_KEY=file-value\n");
        let section = SecretsSection {
            backend: Some(SecretBackend::Env),
            env_file: Some(secret_file.display().to_string()),
            inject: vec!["API_KEY".into()],
        };
        let store = FakeStore::new(&[("API_KEY", "native-value")]);
        let env = BTreeMap::from([("FROM_ENV".to_string(), "env-value".to_string())]);
        let lookup = |name: &str| env.get(name).cloned();
        assert_eq!(
            availability_for_config(&section, &store, "API_KEY", &lookup),
            (Availability::Available, None)
        );
        assert_eq!(
            availability_for_config(&section, &store, "FROM_ENV", &lookup),
            (Availability::Available, None)
        );
        assert_eq!(
            availability_for_config(&section, &store, "ABSENT", &lookup),
            (Availability::Missing, None)
        );
        assert!(store.requested().is_empty());
        std::fs::remove_file(&secret_file).unwrap();
        let (availability, detail) =
            availability_for_config(&section, &store, "API_KEY", &lookup);
        assert_eq!(availability, Availability::Unavailable);
        assert!(detail.unwrap().contains("does not exist"));
        assert!(store.requested().is_empty());
    }
}
