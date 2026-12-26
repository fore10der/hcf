#![cfg(target_os = "linux")]

use std::process::{Command, Output};

use factory::secrets::{CredentialStore, NativeCredentialStore, SecretError};

const TEST_VALUE: &str = "synthetic-test-credential-value";

fn require_linux_integrations() -> bool {
    std::env::var("FACTORY_REQUIRE_LINUX_INTEGRATIONS")
        .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
}

fn handle_unavailable_prerequisite(detail: &str) {
    if require_linux_integrations() {
        panic!(
            "required Linux credential integration prerequisite unavailable: {detail}. \
             Provision a D-Bus session bus with an unlocked Secret Service (gnome-keyring) \
             and export DBUS_SESSION_BUS_ADDRESS, or unset \
             FACTORY_REQUIRE_LINUX_INTEGRATIONS to allow an explicit local skip."
        );
    }
    eprintln!("SKIP (prerequisite unavailable): {detail}");
}

/// Exercises the real native Linux credential store only when explicitly
/// requested with `FACTORY_REQUIRE_LINUX_INTEGRATIONS=1` (or another accepted
/// true value). Ordinary test runs do not access the native credential store.
/// Required mode fails when prerequisites are unavailable; local mode retains
/// an explicit skip diagnostic.
#[test]
fn linux_native_credential_round_trip_when_store_available() {
    if !require_linux_integrations() {
        if std::env::var_os("FACTORY_TEST_FORCE_CREDENTIAL_UNAVAILABLE").is_some() {
            handle_unavailable_prerequisite(
                "native Linux credential store unavailable: forced for regression test",
            );
        } else {
            eprintln!("SKIP: real native credential integration is opt-in; set FACTORY_REQUIRE_LINUX_INTEGRATIONS=1 to run it");
        }
        return;
    }
    if std::env::var_os("FACTORY_TEST_FORCE_CREDENTIAL_UNAVAILABLE").is_some() {
        handle_unavailable_prerequisite(
            "native Linux credential store unavailable: forced for regression test",
        );
        return;
    }
    let name = format!("FACTORY_TEST_LINUX_CREDENTIAL_{}", std::process::id());
    let store = NativeCredentialStore;
    match store.set(&name, TEST_VALUE) {
        Ok(()) => {}
        Err(err @ SecretError::Unavailable { .. }) => {
            let _ = store.delete(&name);
            handle_unavailable_prerequisite(&format!(
                "native Linux credential store unavailable: {err}"
            ));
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
        .env("FACTORY_REQUIRE_LINUX_INTEGRATIONS", "1")
        .env("FACTORY_CREDENTIAL_TEST_MODE", "get")
        .env("FACTORY_CREDENTIAL_TEST_NAME", &name)
        .output()
        .unwrap();
    assert!(
        child.status.success()
            && String::from_utf8_lossy(&child.stdout).contains("credential child verified"),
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
    println!("completed native credential round trip and cleanup");
}

/// Child helper for cross-process retrieval. Runs as a no-op unless invoked
/// by the round-trip test above.
#[test]
fn linux_credential_process_child() {
    if !require_linux_integrations() {
        return;
    }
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
            println!("credential child verified");
        }
        other => panic!("unknown credential child mode {other}"),
    }
}

#[test]
fn native_fallback_guard_negative_control_child() {
    if std::env::var_os("FACTORY_NATIVE_GUARD_CHILD").is_none() {
        return;
    }
    std::env::remove_var("FACTORY_REQUIRE_LINUX_INTEGRATIONS");
    let name = std::env::var("FACTORY_NATIVE_GUARD_NAME").unwrap();
    let operation = std::env::var("FACTORY_NATIVE_GUARD_OPERATION").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let task = tokio::spawn(async move {
            let store = NativeCredentialStore;
            let result = match operation.as_str() {
                "set" => store.set(&name, TEST_VALUE),
                "get" => store.get(&name).map(|_| ()),
                "delete" => store.delete(&name).map(|_| ()),
                _ => return,
            };
            let _ = result;
            println!("native error was ignored after guard returned");
        });
        let _ = task.await;
    });
}

#[test]
fn native_fallback_guard_negative_control_detects_ignored_errors() {
    for operation in ["get", "set", "delete"] {
        let exe = std::env::current_exe().unwrap();
        let child = Command::new(exe)
            .args([
                "--exact",
                "native_fallback_guard_negative_control_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FACTORY_NATIVE_GUARD_CHILD", "1")
            .env("FACTORY_NATIVE_GUARD_OPERATION", operation)
            .env("FACTORY_NATIVE_GUARD_NAME", "synthetic-native-guard-probe")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(
            !child.status.success(),
            "{operation} must stop before native OS access:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("FACTORY_TEST_NATIVE_CREDENTIAL_ACCESS")
                && stderr.contains(operation)
                && stderr.contains("synthetic-native-guard-probe"),
            "missing pre-OS guard marker for {operation}:\n{stderr}"
        );
        assert!(
            !stdout.contains("native error was ignored after guard returned"),
            "the native operation continued after the guard marker: {stdout}"
        );
    }
}

fn spawn_credential_test(required: bool) -> Output {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        "linux_native_credential_round_trip_when_store_available",
        "--nocapture",
    ])
    .env("FACTORY_TEST_FORCE_CREDENTIAL_UNAVAILABLE", "1");
    if required {
        cmd.env("FACTORY_REQUIRE_LINUX_INTEGRATIONS", "1");
    } else {
        cmd.env_remove("FACTORY_REQUIRE_LINUX_INTEGRATIONS");
    }
    cmd.output().unwrap()
}

#[test]
fn credential_integration_required_mode_fails_and_local_mode_skips_explicitly() {
    let required = spawn_credential_test(true);
    assert!(
        !required.status.success(),
        "required mode must fail when the credential store is unavailable:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&required.stdout),
        String::from_utf8_lossy(&required.stderr)
    );
    let required_stderr = String::from_utf8_lossy(&required.stderr);
    assert!(
        required_stderr.contains("required Linux credential integration prerequisite unavailable"),
        "diagnostic:\n{required_stderr}"
    );
    assert!(
        required_stderr.contains("Secret Service") && required_stderr.contains("DBUS_SESSION_BUS_ADDRESS"),
        "diagnostic:\n{required_stderr}"
    );

    let local = spawn_credential_test(false);
    assert!(
        local.status.success(),
        "local mode must keep an explicit skip:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&local.stdout),
        String::from_utf8_lossy(&local.stderr)
    );
    let local_stderr = String::from_utf8_lossy(&local.stderr);
    assert!(
        local_stderr.contains("SKIP (prerequisite unavailable)")
            && local_stderr.contains("native Linux credential store unavailable"),
        "skip diagnostic:\n{local_stderr}"
    );
}
