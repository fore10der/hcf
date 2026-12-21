#![cfg(target_os = "linux")]

use std::process::Command;

use factory::secrets::{CredentialStore, NativeCredentialStore, SecretError};

const TEST_VALUE: &str = "synthetic-test-credential-value";

/// Exercises the real native Linux credential store when Secret Service and
/// the kernel keyring are available. When the prerequisite is unavailable
/// the test reports an explicit SKIP with the diagnostic instead of silently
/// claiming a successful round-trip.
#[test]
fn linux_native_credential_round_trip_when_store_available() {
    let name = format!("FACTORY_TEST_LINUX_CREDENTIAL_{}", std::process::id());
    let store = NativeCredentialStore;
    match store.set(&name, TEST_VALUE) {
        Ok(()) => {}
        Err(err @ SecretError::Unavailable { .. }) => {
            eprintln!(
                "SKIP (prerequisite unavailable): native Linux credential store unavailable: {err}"
            );
            let _ = store.delete(&name);
            return;
        }
        Err(err) => panic!("native Linux credential store failed: {err}"),
    }

    let retrieved = store
        .get(&name)
        .expect("stored credential must be retrievable");
    assert_eq!(retrieved.as_deref(), Some(TEST_VALUE));

    // A separate process (the systemd worker runs as its own process) must
    // retrieve the persisted credential through the same native store.
    let exe = std::env::current_exe().unwrap();
    let child = Command::new(exe)
        .args(["--exact", "linux_credential_process_child", "--nocapture"])
        .env("FACTORY_CREDENTIAL_TEST_MODE", "get")
        .env("FACTORY_CREDENTIAL_TEST_NAME", &name)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "cross-process credential retrieval failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );

    // The interactive CLI resolves the same native credential store.
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!("[secrets]\ninject = [\"{name}\"]\n"),
    )
    .unwrap();
    let cli = Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(["secrets", "list"])
        .env("FACTORY_HOME", home.path())
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "factory secrets list failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&cli.stdout),
        String::from_utf8_lossy(&cli.stderr)
    );
    let stdout = String::from_utf8_lossy(&cli.stdout);
    assert!(
        stdout.contains(&name) && stdout.contains("available"),
        "CLI did not report stored credential as available:\n{stdout}\n{}",
        String::from_utf8_lossy(&cli.stderr)
    );

    assert!(store.delete(&name).unwrap());
    assert_eq!(store.get(&name).unwrap(), None);
}

/// Child helper for cross-process retrieval. Runs as a no-op unless invoked
/// by the round-trip test above.
#[test]
fn linux_credential_process_child() {
    let Ok(mode) = std::env::var("FACTORY_CREDENTIAL_TEST_MODE") else {
        return;
    };
    let name = std::env::var("FACTORY_CREDENTIAL_TEST_NAME").unwrap();
    let store = NativeCredentialStore;
    match mode.as_str() {
        "get" => {
            let retrieved = store
                .get(&name)
                .expect("stored credential must be retrievable from another process");
            assert_eq!(retrieved.as_deref(), Some(TEST_VALUE));
        }
        other => panic!("unknown credential child mode {other}"),
    }
}
