use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use factory::secrets::{CredentialStore, MachineConfig, SecretError};
use factory::notifications::{TELEGRAM_SECRET_NAME, TELEGRAM_TOKEN_ENV_NAME};
use factory::storage::{NewTask, Store};

fn write_secret_file(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    path
}

fn factory(home: &Path, extra_env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_factory"));
    cmd.args(args)
        .env("FACTORY_HOME", home)
        .env_remove("FACTORY_SANDBOX");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

#[cfg(unix)]
#[test]
fn cli_env_backend_lists_availability_and_rejects_mutations_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let pid = std::process::id();
    let file_key = format!("FACTORY_TEST_FILE_{pid}_KEY");
    let process_key = format!("FACTORY_TEST_PROCESS_{pid}_KEY");
    let absent_key = format!("FACTORY_TEST_ABSENT_{pid}_KEY");
    let unrelated_key = format!("FACTORY_TEST_UNRELATED_{pid}_KEY");
    let secret_file = write_secret_file(
        &home,
        "secrets.env",
        &format!(
            "{file_key}=file-api-secret\n{unrelated_key}=unrelated-secret-value\n"
        ),
    );
    let config_path = home.join("config.toml");
    let config_text = format!(
        "[secrets]\nbackend = \"env\"\nenv_file = {:?}\ninject = [{file_key:?}, {process_key:?}, {absent_key:?}]\n",
        secret_file.display().to_string()
    );
    std::fs::write(&config_path, &config_text).unwrap();
    let file_before = std::fs::read_to_string(&secret_file).unwrap();

    let list = factory(
        &home,
        &[(process_key.as_str(), "process-secret-value")],
        &["secrets", "list"],
    );
    assert!(
        list.status.success(),
        "secrets list failed: {}",
        String::from_utf8_lossy(&list.stderr)
    );
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(stdout.contains(&file_key) && stdout.contains("available"), "{stdout}");
    assert!(stdout.contains(&process_key) && stdout.contains("available"), "{stdout}");
    assert!(stdout.contains(&absent_key) && stdout.contains("missing"), "{stdout}");
    assert!(!stdout.contains("file-api-secret"), "{stdout}");
    assert!(!stdout.contains("process-secret-value"), "{stdout}");
    assert!(!stdout.contains("unrelated-secret-value"), "{stdout}");

    for action in ["set", "remove"] {
        let out = factory(&home, &[], &["secrets", action, file_key.as_str()]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{action} must exit nonzero: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("env"), "{stderr}");
        assert!(
            stderr.contains("read-only") || stderr.contains("externally managed"),
            "{stderr}"
        );
        assert!(!stderr.contains("file-api-secret"), "{stderr}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("Enter value"), "{action} prompted");
    }
    assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), file_before);
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), config_text);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&secret_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // A broken env file reports unavailable with a sanitized warning, without
    // values and without failing the list command.
    let broken_home = tmp.path().join("broken-home");
    std::fs::create_dir_all(&broken_home).unwrap();
    let broken_key = format!("FACTORY_TEST_BROKEN_{pid}_KEY");
    let broken_file = write_secret_file(
        &broken_home,
        "secrets.env",
        &format!("{broken_key}=broken-secret-value\n"),
    );
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&broken_file).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&broken_file, perms).unwrap();
    }
    std::fs::write(
        broken_home.join("config.toml"),
        format!(
            "[secrets]\nbackend = \"env\"\nenv_file = {:?}\ninject = [{broken_key:?}]\n",
            broken_file.display().to_string()
        ),
    )
    .unwrap();
    let list = factory(&broken_home, &[], &["secrets", "list"]);
    assert!(list.status.success());
    let stdout = String::from_utf8_lossy(&list.stdout);
    let stderr = String::from_utf8_lossy(&list.stderr);
    assert!(stdout.contains("unavailable"), "{stdout}");
    assert!(stderr.contains("0600"), "{stderr}");
    assert!(!stdout.contains("broken-secret-value"), "{stdout}");
    assert!(!stderr.contains("broken-secret-value"), "{stderr}");
}

#[test]
fn env_backend_config_loads_without_changing_native_defaults() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    std::fs::write(
        &path,
        "[secrets]\nbackend = \"env\"\nenv_file = \"~/.factory/secrets.env\"\ninject = [\"API_KEY\"]\n",
    )
    .unwrap();
    let cfg = MachineConfig::load_from(&path).unwrap();
    assert_eq!(
        cfg.secrets.backend,
        Some(factory::secrets::SecretBackend::Env)
    );
    assert_eq!(
        cfg.secrets.env_file.as_deref(),
        Some("~/.factory/secrets.env")
    );

    std::fs::write(&path, "[secrets]\ninject = [\"API_KEY\"]\n").unwrap();
    let default_cfg = MachineConfig::load_from(&path).unwrap();
    assert_eq!(
        default_cfg.secrets.backend(),
        factory::secrets::SecretBackend::Native
    );
    assert!(default_cfg.secrets.env_file.is_none());
}

#[derive(Default)]
struct TrackingCreds {
    values: Mutex<BTreeMap<String, String>>,
    requested: Mutex<Vec<String>>,
}

impl TrackingCreds {
    fn new(entries: &[(&str, &str)]) -> Self {
        let creds = Self::default();
        {
            let mut values = creds.values.lock().unwrap();
            for (name, value) in entries {
                values.insert((*name).to_string(), (*value).to_string());
            }
        }
        creds
    }

    fn requested(&self) -> Vec<String> {
        self.requested.lock().unwrap().clone()
    }
}

impl CredentialStore for TrackingCreds {
    fn set(&self, name: &str, value: &str) -> Result<(), SecretError> {
        self.values
            .lock()
            .unwrap()
            .insert(name.to_string(), value.to_string());
        Ok(())
    }

    fn get(&self, name: &str) -> Result<Option<String>, SecretError> {
        self.requested.lock().unwrap().push(name.to_string());
        Ok(self.values.lock().unwrap().get(name).cloned())
    }

    fn delete(&self, name: &str) -> Result<bool, SecretError> {
        self.requested.lock().unwrap().push(name.to_string());
        Ok(self.values.lock().unwrap().remove(name).is_some())
    }
}

#[derive(Default)]
struct TrackingEnv {
    values: Mutex<BTreeMap<String, String>>,
    requested: Mutex<Vec<String>>,
}

impl TrackingEnv {
    fn new(entries: &[(&str, &str)]) -> Self {
        let env = Self::default();
        {
            let mut values = env.values.lock().unwrap();
            for (name, value) in entries {
                values.insert((*name).to_string(), (*value).to_string());
            }
        }
        env
    }

    fn requested(&self) -> Vec<String> {
        self.requested.lock().unwrap().clone()
    }

    fn provider(
        self: &Arc<Self>,
    ) -> Arc<dyn Fn(&str) -> Option<String> + Send + Sync> {
        let this = self.clone();
        Arc::new(move |name| {
            this.requested.lock().unwrap().push(name.to_string());
            this.values.lock().unwrap().get(name).cloned()
        })
    }
}

async fn seed_task(store: &Store, id: &str) {
    let _ = store
        .register_project("p", "/tmp/repo", "p", "main")
        .await;
    store
        .insert_task(&NewTask {
            id: id.to_string(),
            project_id: "p".to_string(),
            title: "legacy".to_string(),
            specification: "spec".to_string(),
        })
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_log_migration_is_lazy_and_uses_env_backend_for_redaction() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let config_path = home.join("config.toml");
    std::fs::write(&config_path, "[secrets]\ninject = [\"API_KEY\"]\n").unwrap();
    let creds = Arc::new(TrackingCreds::new(&[("API_KEY", "native-secret-value")]));
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(&config_path)
        .with_credentials(creds.clone());
    seed_task(&store, "TASK-001").await;
    let logs_dir = home.join("logs/tasks");
    std::fs::create_dir_all(&logs_dir).unwrap();

    // Missing directory, unknown task, empty file and already-migrated scans
    // never consult credentials.
    assert_eq!(
        store
            .migrate_legacy_logs(&home.join("absent-logs"))
            .await
            .unwrap(),
        0
    );
    assert!(creds.requested().is_empty());
    std::fs::write(logs_dir.join("UNKNOWN.log"), "secret\n").unwrap();
    assert_eq!(store.migrate_legacy_logs(&logs_dir).await.unwrap(), 0);
    assert!(creds.requested().is_empty());
    std::fs::write(logs_dir.join("TASK-001.log"), "").unwrap();
    assert_eq!(store.migrate_legacy_logs(&logs_dir).await.unwrap(), 0);
    assert!(
        creds.requested().is_empty(),
        "zero-byte legacy logs must not resolve credentials"
    );
    assert_eq!(store.migrate_legacy_logs(&logs_dir).await.unwrap(), 0);
    assert!(creds.requested().is_empty());

    // New nonempty legacy text resolves credentials once and is redacted.
    seed_task(&store, "TASK-002").await;
    let legacy_content = "before native-secret-value after\n";
    std::fs::write(logs_dir.join("TASK-002.log"), legacy_content).unwrap();
    assert_eq!(store.migrate_legacy_logs(&logs_dir).await.unwrap(), 1);
    assert_eq!(creds.requested(), vec!["API_KEY".to_string()]);
    let events = store
        .query_task_logs("TASK-002", &Default::default())
        .await
        .unwrap();
    let serialized = events
        .iter()
        .map(|event| event.payload.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!serialized.contains("native-secret-value"), "{serialized}");
    assert!(serialized.contains("[REDACTED]"), "{serialized}");
    assert_eq!(
        std::fs::read_to_string(logs_dir.join("TASK-002.log")).unwrap(),
        legacy_content,
        "legacy log file must not be modified"
    );

    // Env backend legacy import reads the configured file and never touches
    // the native store.
    let env_home = tmp.path().join("env-home");
    std::fs::create_dir_all(&env_home).unwrap();
    let env_key = format!("FACTORY_TEST_LEGACY_{}_KEY", std::process::id());
    let env_secret_value = "legacy-secret-value";
    let secret_file = write_secret_file(
        &env_home,
        "secrets.env",
        &format!("{env_key}={env_secret_value}\n"),
    );
    let env_config = env_home.join("config.toml");
    let token_key = TELEGRAM_TOKEN_ENV_NAME;
    std::fs::write(
        &env_config,
        format!(
            "[secrets]\nbackend = \"env\"\nenv_file = {:?}\ninject = [{env_key:?}, {token_key:?}]\n",
            secret_file.display().to_string()
        ),
    )
    .unwrap();
    let env_creds = Arc::new(TrackingCreds::new(&[(env_key.as_str(), "native-value")]));
    let env = Arc::new(TrackingEnv::new(&[(
        token_key,
        "synthetic-env-redaction-token",
    )]));
    let env_store = Store::open(&env_home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(&env_config)
        .with_credentials(env_creds.clone())
        .with_env_provider(env.provider());
    seed_task(&env_store, "TASK-001").await;
    let env_logs = env_home.join("logs/tasks");
    std::fs::create_dir_all(&env_logs).unwrap();
    let env_legacy = format!("before {env_secret_value} and synthetic-env-redaction-token after\n");
    std::fs::write(env_logs.join("TASK-001.log"), &env_legacy).unwrap();
    assert_eq!(
        env_store.migrate_legacy_logs(&env_logs).await.unwrap(),
        1
    );
    assert!(
        env_creds.requested().is_empty(),
        "env backend migration must not touch native storage"
    );
    assert_eq!(
        env.requested(),
        vec![env_key.clone(), token_key.to_string()],
        "only explicitly configured environment names may be read"
    );
    let events = env_store
        .query_task_logs("TASK-001", &Default::default())
        .await
        .unwrap();
    let serialized = events
        .iter()
        .map(|event| event.payload.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!serialized.contains(env_secret_value), "{serialized}");
    assert!(!serialized.contains("synthetic-env-redaction-token"), "{serialized}");
    assert!(serialized.contains("[REDACTED]"), "{serialized}");
    assert_eq!(
        std::fs::read_to_string(&secret_file).unwrap(),
        format!("{env_key}={env_secret_value}\n")
    );
}

#[tokio::test]
async fn legacy_log_migration_with_empty_injection_performs_no_lookups() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let config_path = home.join("config.toml");
    std::fs::write(&config_path, "[secrets]\ninject = []\n").unwrap();
    let creds = Arc::new(TrackingCreds::new(&[(
        TELEGRAM_SECRET_NAME,
        "synthetic-telegram-redaction-token",
    )]));
    let env = Arc::new(TrackingEnv::new(&[(
        TELEGRAM_TOKEN_ENV_NAME,
        "synthetic-telegram-redaction-token",
    )]));
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(&config_path)
        .with_credentials(creds.clone())
        .with_env_provider(env.provider());
    assert_eq!(
        store.machine_config_path(),
        Some(config_path.as_path()),
        "integration callers must retain public config-path access"
    );
    seed_task(&store, "TASK-001").await;
    let logs_dir = home.join("logs/tasks");
    std::fs::create_dir_all(&logs_dir).unwrap();
    let legacy = "before synthetic-telegram-redaction-token after\n";
    std::fs::write(logs_dir.join("TASK-001.log"), legacy).unwrap();

    assert_eq!(store.migrate_legacy_logs(&logs_dir).await.unwrap(), 1);
    assert!(
        creds.requested().is_empty(),
        "empty injection must not trigger native credential lookups"
    );
    assert!(
        env.requested().is_empty(),
        "empty injection must not trigger environment lookups"
    );
    let events = store
        .query_task_logs("TASK-001", &Default::default())
        .await
        .unwrap();
    let serialized = events
        .iter()
        .map(|event| event.payload.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        serialized.contains("synthetic-telegram-redaction-token"),
        "unconfigured values must remain unchanged: {serialized}"
    );
    assert!(!serialized.contains("[REDACTED]"), "{serialized}");
    assert_eq!(
        std::fs::read_to_string(logs_dir.join("TASK-001.log")).unwrap(),
        legacy,
        "legacy log file must remain unchanged"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_log_migration_redacts_available_env_secret_when_another_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("partial-home");
    std::fs::create_dir_all(&home).unwrap();
    let pid = std::process::id();
    let present_key = format!("FACTORY_TEST_PARTIAL_PRESENT_{pid}_KEY");
    let missing_key = format!("FACTORY_TEST_PARTIAL_MISSING_{pid}_KEY");
    let present_value = "available-env-secret-value";
    let native_value = "native-must-not-be-used";
    let secret_file = write_secret_file(
        &home,
        "secrets.env",
        &format!("{present_key}={present_value}\n"),
    );
    let config_path = home.join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[secrets]\nbackend = \"env\"\nenv_file = {:?}\ninject = [{present_key:?}, {missing_key:?}]\n",
            secret_file.display().to_string()
        ),
    )
    .unwrap();
    let creds = Arc::new(TrackingCreds::new(&[
        (present_key.as_str(), "native-present-value"),
        (missing_key.as_str(), native_value),
    ]));
    let env = Arc::new(TrackingEnv::new(&[]));
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(&config_path)
        .with_credentials(creds.clone())
        .with_env_provider(env.provider());
    seed_task(&store, "TASK-001").await;
    let logs_dir = home.join("logs/tasks");
    std::fs::create_dir_all(&logs_dir).unwrap();
    let legacy = format!("before {present_value} after\n");
    std::fs::write(logs_dir.join("TASK-001.log"), &legacy).unwrap();

    assert_eq!(
        store.migrate_legacy_logs(&logs_dir).await.unwrap(),
        1
    );
    assert!(
        creds.requested().is_empty(),
        "env backend migration must not touch native storage"
    );
    assert_eq!(
        env.requested(),
        vec![present_key.clone(), missing_key.clone()],
        "partial availability must check exactly the configured names"
    );
    let events = store
        .query_task_logs("TASK-001", &Default::default())
        .await
        .unwrap();
    let serialized = events
        .iter()
        .map(|event| event.payload.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!serialized.contains(present_value), "{serialized}");
    assert!(!serialized.contains(native_value), "{serialized}");
    assert!(serialized.contains("[REDACTED]"), "{serialized}");
    assert_eq!(
        std::fs::read_to_string(&secret_file).unwrap(),
        format!("{present_key}={present_value}\n")
    );
    assert_eq!(
        std::fs::read_to_string(logs_dir.join("TASK-001.log")).unwrap(),
        legacy
    );
}
