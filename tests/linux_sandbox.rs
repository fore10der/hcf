#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use factory::config::{
    ExecutorSection, PermissionSection, ProjectConfig, ProjectSection, SessionMode, SessionSection,
};
use factory::error::{FactoryError, Result};
use factory::executor::{CommandExecutor, ExecutionOutcome, ExecutionRequest, Executor};
use factory::secrets::{CredentialStore, SecretError};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct NoCreds;

impl CredentialStore for NoCreds {
    fn set(&self, _name: &str, _value: &str) -> std::result::Result<(), SecretError> {
        Ok(())
    }
    fn get(&self, _name: &str) -> std::result::Result<Option<String>, SecretError> {
        Ok(None)
    }
    fn delete(&self, _name: &str) -> std::result::Result<bool, SecretError> {
        Ok(false)
    }
}

fn require_bwrap() {
    let ok = Command::new("bwrap")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    assert!(
        ok,
        "Linux sandbox tests require bubblewrap (`bwrap`); install it (Ubuntu/Debian: `sudo apt install bubblewrap`; Fedora: `sudo dnf install bubblewrap`). Security tests never pass without enforcement."
    );
}

fn write_executable(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

fn config(command: &str, allow: &[&str]) -> ProjectConfig {
    ProjectConfig {
        project: ProjectSection {
            name: "p".into(),
            base_branch: "main".into(),
            default_executor: None,
        },
        executor: Some(ExecutorSection {
            description: None,
            command: command.into(),
            timeout_seconds: 20,
            max_attempts: 10,
            env: BTreeMap::new(),
            session: SessionSection::default(),
        }),
        executors: Default::default(),
        validation: Default::default(),
        advisor: None,
        permissions: Some(PermissionSection {
            allow: allow.iter().map(|s| s.to_string()).collect(),
        }),
        logging: Default::default(),
    }
}

fn executor(tmp: &Path) -> CommandExecutor {
    CommandExecutor::with_machine_config(Arc::new(NoCreds), tmp.join("absent-machine.toml"))
        .with_task_logs_dir(tmp.join("task-logs"))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_linked_worktree(root: &Path) -> (PathBuf, PathBuf) {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "a@b"]);
    git(&repo, &["config", "user.name", "a"]);
    std::fs::write(repo.join("f"), "hi\n").unwrap();
    git(&repo, &["add", "f"]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["branch", "feat"]);
    let wt = root.join("wt");
    git(&repo, &["worktree", "add", "-q", wt.to_str().unwrap(), "feat"]);
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    std::fs::write(repo.join(".factory/config.toml"), "owner = true\n").unwrap();
    assert!(!wt.join(".factory").exists());
    (repo, wt)
}

async fn run_command(
    executor: &CommandExecutor,
    tmp: &Path,
    worktree: &Path,
    command: &str,
    allow: &[&str],
) -> Result<ExecutionOutcome> {
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let project = config(command, allow);
    let request = ExecutionRequest::new(
        format!("TASK-LINUX-{id}"),
        worktree.to_path_buf(),
        "spec".into(),
        tmp.join("spec.md"),
        project,
        &tmp.join(".factory/config.toml"),
        &factory::secrets::MachineConfig::default(),
        &tmp.join("absent-machine-config.toml"),
        1,
        10,
        factory::executor::SessionRequest {
            mode: SessionMode::Stateless,
            session_dir: tmp.join("session"),
            session_id: None,
        },
    )
    .unwrap();
    executor.execute(request).await
}

#[tokio::test]
async fn sandbox_allows_writes_but_protects_git_factory_and_read_only_git() {
    require_bwrap();
    let tmp = tempfile::tempdir().unwrap();
    let (repo, wt) = init_linked_worktree(tmp.path());
    let executor = executor(tmp.path());
    let allow = ["file_write", "network", "subprocess", "git_read"];

    // Ordinary writes inside and outside the assigned worktree succeed.
    let out = run_command(
        &executor,
        tmp.path(),
        &wt,
        "printf 'new\\n' > created.txt && printf 'changed\\n' > f && rm created.txt",
        &allow,
    )
    .await
    .unwrap();
    assert!(out.success, "worktree edits failed: {}", out.output);

    let outside = tmp.path().join("outside.txt");
    let script = format!(
        "printf 'outside\\n' > {}",
        factory::executor::shell_quote(&outside.to_string_lossy())
    );
    let out = run_command(&executor, tmp.path(), &wt, &script, &allow)
        .await
        .unwrap();
    assert!(out.success, "outside write failed: {}", out.output);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");

    // Read-only Git operations remain functional, including ambient invocation
    // without GIT_OPTIONAL_LOCKS.
    for script in [
        "git status --porcelain",
        "git diff",
        "git log --oneline -1",
        "env -u GIT_OPTIONAL_LOCKS git status --porcelain",
    ] {
        let out = run_command(&executor, tmp.path(), &wt, script, &allow)
            .await
            .unwrap();
        assert!(out.success, "{script} failed: {}", out.output);
    }

    let head_before = git(&wt, &["rev-parse", "HEAD"]);
    let gitdir_text = std::fs::read_to_string(wt.join(".git")).unwrap();
    let gitdir = PathBuf::from(gitdir_text.trim().strip_prefix("gitdir:").unwrap().trim());
    let shared = gitdir.parent().unwrap().parent().unwrap().to_path_buf();
    let primary_factory = repo.join(".factory/config.toml");

    // Symlinks pointing at protected Git metadata must not bypass protection.
    std::os::unix::fs::symlink(gitdir.join("HEAD"), wt.join("head-link")).unwrap();
    std::os::unix::fs::symlink(wt.join(".git"), wt.join("dotgit-link")).unwrap();

    let scripts = vec![
        "printf 'evil\\n' >> .git".to_string(),
        format!(
            "printf 'evil\\n' > {}",
            factory::executor::shell_quote(&gitdir.join("HEAD").to_string_lossy())
        ),
        format!(
            "printf 'evil\\n' > {}",
            factory::executor::shell_quote(&shared.join("refs/heads/evil").to_string_lossy())
        ),
        format!(
            "printf 'evil\\n' > {}",
            factory::executor::shell_quote(&shared.join("config").to_string_lossy())
        ),
        "printf 'evil\\n' > .factory/config.toml".to_string(),
        format!(
            "printf 'evil\\n' > {}",
            factory::executor::shell_quote(&primary_factory.to_string_lossy())
        ),
        "printf 'evil\\n' > head-link".to_string(),
        "printf 'evil\\n' > dotgit-link".to_string(),
    ];
    for script in scripts {
        let out = run_command(&executor, tmp.path(), &wt, &script, &allow)
            .await
            .unwrap();
        assert!(
            !out.success,
            "{script} unexpectedly succeeded: {}",
            out.output
        );
    }

    assert_eq!(std::fs::read_to_string(&primary_factory).unwrap(), "owner = true\n");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(git(&wt, &["branch", "--list", "evil"]), "");
    assert_eq!(git(&wt, &["diff", "--name-only"]), "f");
}

#[tokio::test]
async fn sandbox_denies_writes_without_file_write_and_starts_without_subprocess() {
    require_bwrap();
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("worktree");
    std::fs::create_dir_all(&wt).unwrap();
    let executor = executor(tmp.path());

    // Executor startup works with both file_write and subprocess disabled.
    let out = run_command(&executor, tmp.path(), &wt, "printf ok", &[])
        .await
        .unwrap();
    assert!(out.success, "printf failed: {}", out.output);
    assert_eq!(out.output.trim(), "ok");

    let out = run_command(
        &executor,
        tmp.path(),
        &wt,
        "printf 'x\\n' > blocked.txt",
        &[],
    )
    .await
    .unwrap();
    assert!(!out.success, "write unexpectedly succeeded: {}", out.output);
    assert!(!wt.join("blocked.txt").exists());

    // Writes outside the worktree are denied too.
    let outside = tmp.path().join("outside-blocked.txt");
    let script = format!(
        "printf 'x\\n' > {}",
        factory::executor::shell_quote(&outside.to_string_lossy())
    );
    let out = run_command(&executor, tmp.path(), &wt, &script, &[])
        .await
        .unwrap();
    assert!(!out.success, "outside write unexpectedly succeeded");
    assert!(!outside.exists());
}

#[tokio::test]
async fn default_permissions_start_external_executable_with_stdin() {
    check_external_executor("").await;
}

#[tokio::test]
async fn default_permissions_start_external_executable_with_stderr_redirect() {
    check_external_executor(" 2>&1").await;
}

async fn check_external_executor(redirection: &str) {
    require_bwrap();
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("worktree");
    std::fs::create_dir_all(&wt).unwrap();
    let script = tmp.path().join("external-agent.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
IFS= read -r first_line
printf '%s' "$first_line" > first-line.txt
printf 'started\n' > ran.txt
"#,
    );
    let executor = executor(tmp.path());
    let executable = factory::executor::shell_quote(&script.to_string_lossy());
    let command = format!("{executable}{redirection}");
    let out = run_command(
        &executor,
        tmp.path(),
        &wt,
        &command,
        &["file_write", "network"],
    )
    .await
    .unwrap();
    assert!(
        out.success,
        "external executable failed under default permissions: {}",
        out.output
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("ran.txt")).unwrap(),
        "started\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("first-line.txt")).unwrap(),
        "# Code Factory Git ownership rules (mandatory)"
    );
}

#[tokio::test]
async fn default_permissions_persistent_executor_handles_quoted_space_paths() {
    require_bwrap();
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("worktree");
    std::fs::create_dir_all(&wt).unwrap();
    let agent_dir = tmp.path().join("agent dir");
    let script = agent_dir.join("mock agent.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
[ "$TEST_ASSIGNMENT" = 'a b' ] || exit 10
while IFS= read -r _line; do :; done
case "$1" in
  --session-dir=*)
    printf 'INITIAL\n' > "$FACTORY_SESSION_DIR/mock.session"
    printf '%s' "$1" > args.txt
    ;;
  --resume=*)
    [ -f "$FACTORY_SESSION_PATH" ] || exit 9
    printf 'REPAIR\n' >> "$FACTORY_SESSION_PATH"
    printf '%s' "$1" > args.txt
    ;;
  *)
    exit 8
    ;;
esac
"#,
    );
    let mut cfg = config(
        &format!("TEST_ASSIGNMENT='a b' {} 2>&1", factory::executor::shell_quote(&script.to_string_lossy())),
        &["file_write", "network"],
    );
    cfg.executor.as_mut().unwrap().session = SessionSection {
        mode: SessionMode::Persistent,
        start_args: Some(r#"--session-dir="$FACTORY_SESSION_DIR""#.into()),
        resume_args: Some(r#"--resume="$FACTORY_SESSION_PATH""#.into()),
    };
    let session_dir = tmp.path().join("session dir");
    let executor = executor(tmp.path());
    let initial = executor
        .execute(
            ExecutionRequest::new(
                "TASK-LINUX-PERSIST".into(),
                wt.clone(),
                "Initial prompt".into(),
                tmp.path().join("spec.md"),
                cfg.clone(),
                &tmp.path().join(".factory/config.toml"),
                &factory::secrets::MachineConfig::default(),
                &tmp.path().join("absent-machine-config.toml"),
                1,
                10,
                factory::executor::SessionRequest {
                    mode: SessionMode::Persistent,
                    session_dir: session_dir.clone(),
                    session_id: None,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        initial.success,
        "persistent start failed under default permissions: {}",
        initial.output
    );
    let session_path = initial.session_id.expect("session discovered");
    assert_eq!(
        std::fs::read_to_string(wt.join("args.txt")).unwrap(),
        format!("--session-dir={}", session_dir.display())
    );
    let repair = executor
        .execute(
            ExecutionRequest::new(
                "TASK-LINUX-PERSIST".into(),
                wt.clone(),
                "Repair prompt".into(),
                tmp.path().join("spec.md"),
                cfg,
                &tmp.path().join(".factory/config.toml"),
                &factory::secrets::MachineConfig::default(),
                &tmp.path().join("absent-machine-config.toml"),
                2,
                10,
                factory::executor::SessionRequest {
                    mode: SessionMode::Persistent,
                    session_dir,
                    session_id: Some(session_path.clone()),
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        repair.success,
        "persistent resume failed under default permissions: {}",
        repair.output
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("args.txt")).unwrap(),
        format!("--resume={session_path}")
    );
    let content = std::fs::read_to_string(&session_path).unwrap();
    assert!(content.contains("INITIAL"));
    assert!(content.contains("REPAIR"));
}

#[tokio::test]
async fn sandbox_enforces_subprocess_permission() {
    require_bwrap();
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("worktree");
    std::fs::create_dir_all(&wt).unwrap();
    let executor = executor(tmp.path());

    let out = run_command(
        &executor,
        tmp.path(),
        &wt,
        "/bin/true && /bin/true",
        &["file_write", "network", "subprocess"],
    )
    .await
    .unwrap();
    assert!(out.success, "subprocess permitted failed: {}", out.output);

    let out = run_command(
        &executor,
        tmp.path(),
        &wt,
        "/bin/true && /bin/true",
        &["file_write", "network"],
    )
    .await
    .unwrap();
    assert!(!out.success, "subprocess unexpectedly permitted: {}", out.output);
}

fn process_running(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(pos) = stat.rfind(") ") {
            if stat[pos + 2..].chars().next() == Some('Z') {
                return false;
            }
        }
    }
    true
}

#[tokio::test]
async fn sandbox_timeout_terminates_descendants() {
    require_bwrap();
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("worktree");
    std::fs::create_dir_all(&wt).unwrap();
    let executor = executor(tmp.path());
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let mut cfg = config(
        "sleep 30 & echo $! > child.pid; wait",
        &["file_write", "network", "subprocess"],
    );
    cfg.executor.as_mut().unwrap().timeout_seconds = 1;
    let outcome = executor
        .execute(
            ExecutionRequest::new(
                format!("TASK-LINUX-TIMEOUT-{id}"),
                wt.clone(),
                "spec".into(),
                tmp.path().join("spec.md"),
                cfg,
                &tmp.path().join(".factory/config.toml"),
                &factory::secrets::MachineConfig::default(),
                &tmp.path().join("absent-machine-config.toml"),
                1,
                10,
                factory::executor::SessionRequest {
                    mode: SessionMode::Stateless,
                    session_dir: tmp.path().join("session"),
                    session_id: None,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert!(outcome.timed_out, "expected timeout: {}", outcome.output);
    let pid_text = std::fs::read_to_string(wt.join("child.pid")).unwrap();
    let child_pid: i32 = pid_text.trim().parse().unwrap();
    let mut gone = false;
    for _ in 0..60 {
        if !process_running(child_pid) {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(gone, "descendant {child_pid} survived executor timeout");
}

#[tokio::test]
async fn sandbox_enforces_network_permission() {
    require_bwrap();
    let curl_ok = Command::new("curl")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    assert!(
        curl_ok,
        "curl is required for the Linux network sandbox test; install curl"
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let server = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("worktree");
    std::fs::create_dir_all(&wt).unwrap();
    let executor = executor(tmp.path());
    let script = format!("curl -sS --max-time 3 http://{addr}/");

    let allowed = run_command(
        &executor,
        tmp.path(),
        &wt,
        &script,
        &["file_write", "network", "subprocess"],
    )
    .await
    .unwrap();
    assert!(
        allowed.success && allowed.output.contains("ok"),
        "network permitted failed: {}",
        allowed.output
    );

    let denied = run_command(
        &executor,
        tmp.path(),
        &wt,
        &script,
        &["file_write", "subprocess"],
    )
    .await
    .unwrap();
    assert!(!denied.success, "network unexpectedly permitted: {}", denied.output);

    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
}

fn spawn_child(mode: &str, envs: &[(&str, &str)]) -> Output {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        "linux_sandbox_env_child",
        "--nocapture",
    ]);
    for &(key, value) in envs {
        cmd.env(key, value);
    }
    cmd.env("FACTORY_TEST_MODE", mode);
    cmd.output().unwrap()
}

fn assert_child_ok(out: &Output, context: &str) {
    assert!(
        out.status.success(),
        "{context} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn sandbox_denies_reads_of_protected_credentials_including_symlinks() {
    require_bwrap();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let real_ssh = tmp.path().join("real-ssh");
    std::fs::create_dir_all(&real_ssh).unwrap();
    std::fs::write(real_ssh.join("id_rsa"), "SYNTHETIC-SSH-SECRET").unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::os::unix::fs::symlink(&real_ssh, home.join(".ssh")).unwrap();
    std::fs::create_dir_all(home.join(".aws")).unwrap();
    std::fs::write(home.join(".aws/credentials"), "SYNTHETIC-AWS-SECRET").unwrap();
    std::fs::create_dir_all(home.join(".gnupg")).unwrap();
    std::fs::write(home.join(".gnupg/private"), "SYNTHETIC-GPG-SECRET").unwrap();
    std::fs::write(
        home.join(".netrc"),
        "machine example.invalid login synthetic password SYNTHETIC-NETRC-SECRET",
    )
    .unwrap();

    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let home_s = home.to_string_lossy().to_string();
    let work_s = work.to_string_lossy().to_string();
    let out = spawn_child(
        "deny_credentials",
        &[
            ("HOME", home_s.as_str()),
            ("FACTORY_TEST_CHILD_WORK", work_s.as_str()),
        ],
    );
    assert_child_ok(&out, "credential read denial");
}

#[test]
fn sandbox_refuses_startup_without_bubblewrap_or_seccomp_or_namespaces() {
    // FACTORY_SANDBOX=0 blocks startup.
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work-zero");
    std::fs::create_dir_all(&work).unwrap();
    let work_s = work.to_string_lossy().to_string();
    let out = spawn_child(
        "sandbox_zero",
        &[
            ("FACTORY_SANDBOX", "0"),
            ("FACTORY_TEST_CHILD_WORK", work_s.as_str()),
        ],
    );
    assert_child_ok(&out, "FACTORY_SANDBOX=0 refusal");

    // Missing bwrap blocks startup even though other PATH tools exist.
    let empty = tmp.path().join("empty-bin");
    std::fs::create_dir_all(&empty).unwrap();
    let work = tmp.path().join("work-missing");
    std::fs::create_dir_all(&work).unwrap();
    let empty_s = empty.to_string_lossy().to_string();
    let work_s = work.to_string_lossy().to_string();
    let out = spawn_child(
        "missing_bwrap",
        &[
            ("PATH", empty_s.as_str()),
            ("FACTORY_TEST_CHILD_WORK", work_s.as_str()),
        ],
    );
    assert_child_ok(&out, "missing bubblewrap refusal");

    // A bwrap binary that exists but cannot create required namespaces is
    // refused (binary presence alone is insufficient).
    let fake_ns = tmp.path().join("fake-ns-bin");
    std::fs::create_dir_all(&fake_ns).unwrap();
    let script = "#!/bin/sh\necho \"bwrap: Creating new namespace failed: Operation not permitted\" >&2\nexit 1\n";
    let bwrap_path = fake_ns.join("bwrap");
    std::fs::write(&bwrap_path, script).unwrap();
    let mut perms = std::fs::metadata(&bwrap_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bwrap_path, perms).unwrap();
    let work = tmp.path().join("work-ns");
    std::fs::create_dir_all(&work).unwrap();
    let empty_s = fake_ns.to_string_lossy().to_string();
    let work_s = work.to_string_lossy().to_string();
    let out = spawn_child(
        "namespace_failure",
        &[
            ("PATH", empty_s.as_str()),
            ("FACTORY_TEST_CHILD_WORK", work_s.as_str()),
        ],
    );
    assert_child_ok(&out, "namespace failure refusal");

    // A bwrap binary that cannot install the seccomp filter is refused.
    let fake_sc = tmp.path().join("fake-sc-bin");
    std::fs::create_dir_all(&fake_sc).unwrap();
    let script = "#!/bin/sh\necho \"bwrap: prctl(PR_SET_SECCOMP) failed: Invalid argument\" >&2\nexit 1\n";
    let bwrap_path = fake_sc.join("bwrap");
    std::fs::write(&bwrap_path, script).unwrap();
    let mut perms = std::fs::metadata(&bwrap_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bwrap_path, perms).unwrap();
    let work = tmp.path().join("work-sc");
    std::fs::create_dir_all(&work).unwrap();
    let sc_s = fake_sc.to_string_lossy().to_string();
    let work_s = work.to_string_lossy().to_string();
    let out = spawn_child(
        "seccomp_failure",
        &[
            ("PATH", sc_s.as_str()),
            ("FACTORY_TEST_CHILD_WORK", work_s.as_str()),
        ],
    );
    assert_child_ok(&out, "seccomp failure refusal");
}

/// Child test process helper for cases needing an isolated HOME/PATH.
/// Invoked by the parent tests above with FACTORY_TEST_MODE set; running it
/// without that environment is a no-op.
#[tokio::test]
async fn linux_sandbox_env_child() {
    let Ok(mode) = std::env::var("FACTORY_TEST_MODE") else {
        return;
    };
    let work = PathBuf::from(std::env::var("FACTORY_TEST_CHILD_WORK").unwrap());
    let wt = work.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let executor = executor(&work);
    let marker = wt.join("should-not-run");

    match mode.as_str() {
        "deny_credentials" => {
            require_bwrap();
            let script = r#"set -e
for f in "$HOME/.ssh/id_rsa" "$HOME/.aws/credentials" "$HOME/.gnupg/private"; do
  if [ -e "$f" ]; then echo "READABLE:$f"; exit 11; fi
done
if [ -s "$HOME/.netrc" ]; then echo "READABLE-NETRC"; exit 12; fi
if IFS= read -r _line 2>/dev/null < "$HOME/.netrc"; then echo "READABLE-NETRC-CONTENT"; exit 13; fi
printf blocked
"#;
            let out = run_command(
                &executor,
                &work,
                &wt,
                script,
                &["file_write", "network"],
            )
            .await
            .unwrap_or_else(|e| panic!("executor error: {e}"));
            assert!(out.success, "credential read test failed: {}", out.output);
            assert_eq!(out.output.trim(), "blocked", "output: {}", out.output);
        }
        "sandbox_zero" => {
            let err = run_command(
                &executor,
                &work,
                &wt,
                &format!(
                    "printf ran > {}",
                    factory::executor::shell_quote(&marker.to_string_lossy())
                ),
                &["file_write", "network"],
            )
            .await
            .expect_err("FACTORY_SANDBOX=0 must refuse startup");
            assert!(matches!(err, FactoryError::SandboxUnavailable { .. }), "{err}");
            let msg = err.to_string().to_lowercase();
            assert!(msg.contains("factory_sandbox"), "{msg}");
            assert!(msg.contains("sandbox"), "{msg}");
            assert!(!marker.exists());
        }
        "missing_bwrap" => {
            let err = run_command(
                &executor,
                &work,
                &wt,
                &format!(
                    "printf ran > {}",
                    factory::executor::shell_quote(&marker.to_string_lossy())
                ),
                &["file_write", "network"],
            )
            .await
            .expect_err("missing bubblewrap must refuse startup");
            assert!(matches!(err, FactoryError::SandboxUnavailable { .. }), "{err}");
            let msg = err.to_string().to_lowercase();
            assert!(msg.contains("bubblewrap") || msg.contains("bwrap"), "{msg}");
            assert!(!marker.exists());
        }
        "namespace_failure" => {
            let err = run_command(
                &executor,
                &work,
                &wt,
                &format!(
                    "printf ran > {}",
                    factory::executor::shell_quote(&marker.to_string_lossy())
                ),
                &["file_write", "network"],
            )
            .await
            .expect_err("namespace failure must refuse startup");
            assert!(matches!(err, FactoryError::SandboxUnavailable { .. }), "{err}");
            let msg = err.to_string().to_lowercase();
            assert!(msg.contains("namespace"), "{msg}");
            assert!(msg.contains("operation not permitted"), "{msg}");
            assert!(!marker.exists());
        }
        "seccomp_failure" => {
            let err = run_command(
                &executor,
                &work,
                &wt,
                &format!(
                    "printf ran > {}",
                    factory::executor::shell_quote(&marker.to_string_lossy())
                ),
                &["file_write", "network"],
            )
            .await
            .expect_err("seccomp failure must refuse startup");
            assert!(matches!(err, FactoryError::SandboxUnavailable { .. }), "{err}");
            let msg = err.to_string().to_lowercase();
            assert!(msg.contains("seccomp"), "{msg}");
            assert!(!marker.exists());
        }
        other => panic!("unknown child mode {other}"),
    }
}
