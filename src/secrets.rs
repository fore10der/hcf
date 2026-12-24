//! Machine-wide secrets: allowlist in `$FACTORY_HOME/config.toml`, values in
//! the operating system's native credential store.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::ExecutorSection;
use crate::error::{FactoryError, Result};
use crate::paths;

/// Native credential service name shared by every managed entry.
pub const KEYRING_SERVICE: &str = "com.codefactory.secrets";

/// Machine-local configuration stored at `$FACTORY_HOME/config.toml`.
///
/// Holds the worker concurrency limit and the secret allowlist; secret
/// values are always held by the OS credential store. Missing file means
/// defaults everywhere and no secrets configured.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineConfig {
    #[serde(default)]
    pub execution: ExecutionSection,
    #[serde(default)]
    pub executors: BTreeMap<String, ExecutorSection>,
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsSection {
    /// Environment variable names injected into every Factory executor.
    #[serde(default)]
    pub inject: Vec<String>,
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
            Some(text) => toml::from_str(&text).map_err(|e| FactoryError::InvalidConfig {
                path: path.display().to_string(),
                message: e.to_string(),
            })?,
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
                // `toml::Table` parses a whole document (`[worker]` tables);
                // `toml::Value::from_str` parses only an inline value.
                let mut document: toml::Table =
                    text.parse().map_err(|e: toml::de::Error| FactoryError::InvalidConfig {
                        path: path.display().to_string(),
                        message: e.to_string(),
                    })?;
                document.remove("worker");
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
        for name in &self.secrets.inject {
            if let Some(reason) = invalid_name_reason(name) {
                return Err(FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: format!("invalid secret name '{name}': {reason}"),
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

/// Failures from the native credential store, always naming the secret and
/// never carrying its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretError {
    NotFound { name: String },
    Unavailable { name: String, message: String },
    Failure { name: String, message: String },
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

impl NativeCredentialStore {
    fn entry(name: &str) -> std::result::Result<keyring::Entry, SecretError> {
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
}
