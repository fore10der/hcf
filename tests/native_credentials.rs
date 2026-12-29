use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use factory::secrets::{CredentialStore, NativeCredentialStore};

const TEST_VALUE: &str = "synthetic-test-credential-value";
const CHILD: &str = "FACTORY_NATIVE_GUARD_CHILD";
const OPERATION: &str = "FACTORY_NATIVE_GUARD_OPERATION";
const NAME: &str = "FACTORY_NATIVE_GUARD_NAME";
const COMPLETION: &str = "FACTORY_NATIVE_GUARD_COMPLETION";
const VIOLATION_LOG: &str = "FACTORY_TEST_CREDENTIAL_VIOLATION_LOG";
const NATIVE_CALL_LOG: &str = "FACTORY_TEST_NATIVE_CALL_LOG";
const NAME_VALUE: &str = "synthetic-native-guard-probe";

fn sanitized_command(exe: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .env_clear()
        .env(CHILD, "1")
        .env(OPERATION, "get")
        .env(NAME, NAME_VALUE)
        .env_remove("CARGO_BIN_EXE_factory")
        .env_remove("FACTORY_REQUIRE_LINUX_INTEGRATIONS");
    command
}

fn run_controlled_child(
    exe: &Path,
    operation: &str,
    dir: &Path,
    sanitized: bool,
) -> (Output, PathBuf, PathBuf, PathBuf) {
    let violation = dir.join("violations");
    let native_calls = dir.join("native-calls");
    let completion = dir.join("completion");
    let mut command = if sanitized {
        sanitized_command(exe)
    } else {
        let mut command = Command::new(exe);
        command
            .env(CHILD, "1")
            .env_remove("CARGO_BIN_EXE_factory")
            .env_remove("FACTORY_REQUIRE_LINUX_INTEGRATIONS");
        command
    };
    command
        .args([
            "--exact",
            "native_credential_guard_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(OPERATION, operation)
        .env(NAME, NAME_VALUE)
        .env(VIOLATION_LOG, &violation)
        .env(NATIVE_CALL_LOG, &native_calls)
        .env(COMPLETION, &completion);
    let output = command.output().unwrap();
    (output, violation, native_calls, completion)
}

fn assert_controlled_child(
    operation: &str,
    child: &Output,
    violation: &Path,
    native_calls: &Path,
    completion: &Path,
) {
    let stdout = String::from_utf8_lossy(&child.stdout);
    let stderr = String::from_utf8_lossy(&child.stderr);
    assert!(
        child.status.success(),
        "child helper must complete deterministically for {operation}:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(completion).unwrap(),
        "completed\n",
        "parent did not observe deterministic {operation} completion"
    );
    assert!(
        stdout.contains("native error was ignored after guard returned"),
        "the ignored-error background task did not finish for {operation}:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("FACTORY_TEST_NATIVE_CREDENTIAL_ACCESS")
            && stderr.contains(operation)
            && stderr.contains(NAME_VALUE),
        "missing pre-OS guard marker for {operation}:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(violation).unwrap(),
        format!("{operation} {NAME_VALUE}\n"),
        "parent did not observe exactly one {operation} violation"
    );
    assert!(
        !stderr.contains("FACTORY_TEST_NATIVE_CREDENTIAL_BACKEND"),
        "the synthetic native backend was reached for {operation}:\n{stderr}"
    );
    assert!(
        !native_calls.exists(),
        "the synthetic native backend was reached for {operation}; the pre-construction guard regressed"
    );
}

#[test]
fn native_credential_guard_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    assert!(
        std::env::var_os("CARGO_BIN_EXE_factory").is_none(),
        "the direct-execution control must exercise the absent-runtime-variable case"
    );
    let name = std::env::var(NAME).unwrap();
    let operation = std::env::var(OPERATION).unwrap();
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
                _ => panic!("unknown credential operation {operation}"),
            };
            let _ = result;
            println!("native error was ignored after guard returned");
        });
        task.await.unwrap();
    });
    let completion = std::env::var_os(COMPLETION).unwrap();
    std::fs::write(completion, "completed\n").unwrap();
}

#[test]
fn ignored_errors_in_background_tasks_are_blocked_before_native_access() {
    let exe = std::env::current_exe().unwrap();
    for operation in ["get", "set", "delete"] {
        let dir = tempfile::tempdir().unwrap();
        let (child, violation, native_calls, completion) =
            run_controlled_child(&exe, operation, dir.path(), false);
        assert_controlled_child(
            operation,
            &child,
            &violation,
            &native_calls,
            &completion,
        );
    }
}

#[test]
fn directly_executed_sanitized_children_use_the_same_boundary() {
    let exe = std::env::current_exe().unwrap();
    for operation in ["get", "set", "delete"] {
        let dir = tempfile::tempdir().unwrap();
        let (child, violation, native_calls, completion) =
            run_controlled_child(&exe, operation, dir.path(), true);
        assert_controlled_child(
            operation,
            &child,
            &violation,
            &native_calls,
            &completion,
        );
    }
}

#[test]
fn test_launched_cli_paths_use_the_same_safe_boundary() {
    let exe = env!("CARGO_BIN_EXE_factory");
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        format!("[secrets]\ninject = [\"{NAME_VALUE}\"]\n"),
    )
    .unwrap();

    for (operation, args) in [
        ("get", vec!["secrets", "list"]),
        ("set", vec!["secrets", "set", NAME_VALUE]),
        ("delete", vec!["secrets", "remove", NAME_VALUE]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let violation = dir.path().join("violations");
        let native_calls = dir.path().join("native-calls");
        let mut child = Command::new(exe);
        child
            .args(args)
            .env("FACTORY_HOME", home.path())
            .env(VIOLATION_LOG, &violation)
            .env(NATIVE_CALL_LOG, &native_calls)
            .env_remove("CARGO_BIN_EXE_factory")
            .env_remove("FACTORY_REQUIRE_LINUX_INTEGRATIONS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("FACTORY_TEST_NATIVE_CREDENTIAL_ACCESS")
                && stderr.contains(operation)
                && stderr.contains(NAME_VALUE),
            "CLI did not report the pre-OS {operation} violation:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(&violation).unwrap(),
            format!("{operation} {NAME_VALUE}\n"),
            "parent did not observe exactly one CLI {operation} violation"
        );
        assert!(
            !stderr.contains("FACTORY_TEST_NATIVE_CREDENTIAL_BACKEND"),
            "the CLI synthetic native backend was reached for {operation}:\n{stderr}"
        );
        assert!(
            !native_calls.exists(),
            "the CLI synthetic native backend was reached for {operation}; the guard regressed"
        );
        match operation {
            "set" => assert!(
                !output.status.success()
                    && stderr.contains("ordinary test native credential set was blocked"),
                "CLI set must fail at the guard without native access:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ),
            "delete" => assert!(
                !output.status.success()
                    && stderr.contains("ordinary test native credential delete was blocked"),
                "CLI delete must fail at the guard without native access:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ),
            "get" => assert!(
                output.status.success()
                    && stdout.contains("unavailable"),
                "CLI list must report the blocked credential unavailable:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ),
            _ => unreachable!(),
        }
    }
}
