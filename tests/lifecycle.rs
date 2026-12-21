//! Integration coverage for owner-driven task lifecycle operations
//! (pause / resume / retry / discard): state transitions, scheduler
//! skipping, stale-attempt cleanup, durable local logging and the
//! transactional deletion performed by discard.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use factory::error::FactoryError;
use factory::lifecycle;
use factory::storage::{NewTask, Store, TaskEvidence};
use factory::task::{Stage, TaskState};

#[path = "../src/executor_group.rs"]
mod executor_group;

/// One shared FACTORY_HOME for the whole test binary: lifecycle logging
/// and pid files resolve through `paths::factory_home()`.
static FACTORY_HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = std::env::temp_dir().join(format!("factory-lifecycle-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("FACTORY_HOME", &dir);
    dir
});

fn lifecycle_log_lines(task_id: &str) -> Vec<String> {
    let path = factory::paths::lifecycle_log_path().unwrap();
    match std::fs::read_to_string(&path) {
        Ok(text) => text
            .lines()
            .filter(|line| line.split_whitespace().nth(1) == Some(task_id))
            .map(str::to_string)
            .collect(),
        Err(_) => Vec::new(),
    }
}

async fn open_store(dir: &Path, telegram_enabled: bool) -> Store {
    let _ = &*FACTORY_HOME;
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[notifications.telegram]\nenabled = {telegram_enabled}\nchat_id = \"123\"\n"
        ),
    )
    .unwrap();
    let store = Store::open(&dir.join("factory.db")).await.unwrap();
    store.with_machine_config_path(config)
}

async fn seed_task(store: &Store, project_id: &str, task_id: &str) {
    store
        .register_project(project_id, &format!("/tmp/repo-{project_id}"), "alpha", "main")
        .await
        .unwrap();
    store
        .insert_task(&NewTask {
            id: task_id.to_string(),
            project_id: project_id.to_string(),
            title: format!("Task {task_id}"),
            specification: "# spec\n".to_string(),
        })
        .await
        .unwrap();
}

async fn drive_to_failed(store: &Store, task_id: &str) {
    store
        .transition(task_id, TaskState::Queued, TaskState::Running, None)
        .await
        .unwrap();
    store
        .finish(
            task_id,
            TaskState::Failed,
            Some("failed"),
            Some((Stage::Execution, "boom")),
            Some(&TaskEvidence {
                branch: Some(format!("factory/{task_id}-fix")),
                commit: Some("deadbeef".to_string()),
                workspace_path: Some(format!("/tmp/ws/{task_id}")),
                validation_json: Some("{\"gates\":[]}".to_string()),
                executor_output_tail: Some("tail".to_string()),
            }),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn pause_stops_scheduling_and_resume_requeues() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), false).await;
    seed_task(&store, "p1", "TASK-L1").await;

    let record = lifecycle::pause(&store, "TASK-L1").await.unwrap();
    assert_eq!(record.state, TaskState::Paused);

    // The scheduler must skip the paused task (also across a fresh store
    // handle, proving the state is durable, not in-memory).
    let reopened = Store::open(&tmp.path().join("factory.db")).await.unwrap();
    assert!(reopened.claim_next_task().await.unwrap().is_none());

    let record = lifecycle::resume(&store, "TASK-L1").await.unwrap();
    assert_eq!(record.state, TaskState::Queued);
    let claimed = reopened.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, "TASK-L1");

    let lines = lifecycle_log_lines("TASK-L1");
    assert!(lines.iter().any(|l| l.contains("paused queued -> paused")), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("resumed paused -> queued")), "{lines:?}");
}

#[tokio::test]
async fn pause_accepts_running_tasks() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), false).await;
    seed_task(&store, "p2", "TASK-L2").await;
    store
        .transition("TASK-L2", TaskState::Queued, TaskState::Running, None)
        .await
        .unwrap();
    let record = lifecycle::pause(&store, "TASK-L2").await.unwrap();
    assert_eq!(record.state, TaskState::Paused);
}

#[cfg(unix)]
#[test]
fn stop_executor_terminates_descendants_after_leader_exits() {
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};

    let _ = &*FACTORY_HOME;
    let task_id = format!("TASK-STOP-{}", std::process::id());
    let logs = factory::paths::task_logs_dir().unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    let pid_path = factory::paths::task_pid_path(&task_id).unwrap();
    let child_pid_path = logs.join(format!("{task_id}.child.pid"));
    let script = format!(
        "trap 'exit 0' TERM; (trap '' TERM; sleep 30) & echo $! > {}; wait",
        factory::executor::shell_quote(&child_pid_path.to_string_lossy())
    );
    let meta = factory::paths::task_pid_meta_path(&task_id).unwrap();
    let mut leader = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id() as i32;
    let _group =
        executor_group::ExecutorGroup::publish(pgid, pid_path.clone(), meta.clone()).unwrap();
    assert!(executor_group::verified(pgid, &meta).is_some());

    let started = Instant::now();
    let descendant_pid: i32 = loop {
        if let Ok(text) = std::fs::read_to_string(&child_pid_path) {
            if let Ok(pid) = text.trim().parse() {
                break pid;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "descendant pid file was not created"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let waiter = std::thread::spawn(move || {
        assert!(
            leader.wait().unwrap().success(),
            "leader did not handle SIGTERM"
        );
    });
    lifecycle::stop_executor(&task_id);
    waiter.join().unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(descendant_pid, 0) } == 0 {
        assert!(
            Instant::now() < deadline,
            "descendant {descendant_pid} survived executor cancellation"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!pid_path.exists());
    assert!(!meta.exists());
    let _ = std::fs::remove_file(&child_pid_path);
}

#[cfg(unix)]
#[test]
fn stop_executor_verifies_group_after_leader_already_reaped() {
    use std::os::unix::process::CommandExt;
    let _ = &*FACTORY_HOME;
    let task = "TASK-REAPED";
    let pid = factory::paths::task_pid_path(task).unwrap();
    let meta = factory::paths::task_pid_meta_path(task).unwrap();
    std::fs::create_dir_all(pid.parent().unwrap()).unwrap();
    let mut leader = std::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id() as i32;
    let _group = executor_group::ExecutorGroup::publish(pgid, pid.clone(), meta.clone()).unwrap();
    let mut survivor = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(pgid)
        .spawn()
        .unwrap();
    assert!(leader.wait().unwrap().success());
    assert!(survivor.try_wait().unwrap().is_none());
    lifecycle::stop_executor(task);
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(survivor.wait().unwrap().signal(), Some(libc::SIGTERM));
    assert!(!pid.exists() && !meta.exists());
}

#[cfg(unix)]
#[test]
fn stop_executor_rechecks_identity_before_escalating() {
    use std::os::unix::process::CommandExt;
    let _ = &*FACTORY_HOME;
    let task = "TASK-REVOKED";
    let pid = factory::paths::task_pid_path(task).unwrap();
    let meta = factory::paths::task_pid_meta_path(task).unwrap();
    std::fs::create_dir_all(pid.parent().unwrap()).unwrap();
    let mut leader = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "trap 'echo revoked > \"$1\"' TERM; echo ready; while :; do :; done",
            "sh",
        ])
        .arg(&meta)
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id() as i32;
    let group = executor_group::ExecutorGroup::publish(pgid, pid.clone(), meta.clone()).unwrap();
    use std::io::BufRead;
    let mut line = String::new();
    std::io::BufReader::new(leader.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");
    lifecycle::stop_executor(task);
    assert!(leader.try_wait().unwrap().is_none());
    assert!(!pid.exists() && !meta.exists());
    drop(group);
    leader.wait().unwrap();
}

#[cfg(unix)]
#[test]
fn dead_witness_cannot_authorize_group_termination() {
    use std::os::unix::process::CommandExt;
    let _ = &*FACTORY_HOME;
    let task = "TASK-DEAD-WITNESS";
    let pid = factory::paths::task_pid_path(task).unwrap();
    let meta = factory::paths::task_pid_meta_path(task).unwrap();
    std::fs::create_dir_all(pid.parent().unwrap()).unwrap();
    let mut leader = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = leader.id() as i32;
    let group = executor_group::ExecutorGroup::publish(pgid, pid.clone(), meta.clone()).unwrap();
    assert!(executor_group::verified(pgid, &meta).is_some());
    let identity = std::fs::read_to_string(&meta).unwrap();
    let witness = identity
        .split_whitespace()
        .last()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    assert_eq!(unsafe { libc::getpgid(witness) }, pgid);
    assert_ne!(witness, pgid);
    assert_eq!(unsafe { libc::kill(witness, libc::SIGKILL) }, 0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while executor_group::verified(pgid, &meta).is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "lock survived witness death"
        );
        std::thread::yield_now();
    }
    assert_eq!(std::fs::read_to_string(&meta).unwrap(), identity);
    lifecycle::stop_executor(task);
    assert!(!pid.exists() && !meta.exists());
    assert!(
        leader.try_wait().unwrap().is_none(),
        "stale identity signalled leader"
    );
    drop(group);
    let _ = leader.kill();
    leader.wait().unwrap();
}

#[cfg(unix)]
#[test]
fn stop_and_old_guard_spare_replacement_during_term_grace_period() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    let _ = &*FACTORY_HOME;
    let task = "TASK-REPLACEMENT";
    let pid = factory::paths::task_pid_path(task).unwrap();
    let meta = factory::paths::task_pid_meta_path(task).unwrap();
    std::fs::create_dir_all(pid.parent().unwrap()).unwrap();
    let mut original = std::process::Command::new("/bin/sh")
        .args(["-c", "trap 'echo term; exit 0' TERM; echo ready; read line"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let old =
        executor_group::ExecutorGroup::publish(original.id() as i32, pid.clone(), meta.clone())
            .unwrap();
    let mut events = BufReader::new(original.stdout.take().unwrap()).lines();
    assert_eq!(events.next().unwrap().unwrap(), "ready");
    let stop = std::thread::spawn(move || lifecycle::stop_executor(task));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while original.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "original missed SIGTERM");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(events.next().unwrap().unwrap(), "term");
    assert!(original.wait().unwrap().success());
    let mut next = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = next.id() as i32;
    let replacement =
        executor_group::ExecutorGroup::publish(pgid, pid.clone(), meta.clone()).unwrap();
    stop.join().unwrap();
    drop(old);
    assert!(next.try_wait().unwrap().is_none());
    assert_eq!(std::fs::read_to_string(&pid).unwrap(), pgid.to_string());
    assert!(executor_group::verified(pgid, &meta).is_some());
    drop(replacement);
    next.wait().unwrap();
    assert!(!pid.exists() && !meta.exists());
}

#[cfg(unix)]
#[test]
fn stale_identity_spares_live_group_with_matching_member_ids() {
    use std::os::unix::process::CommandExt;
    let _ = &*FACTORY_HOME;
    let task = "TASK-RECYCLED";
    let pid = factory::paths::task_pid_path(task).unwrap();
    let meta = factory::paths::task_pid_meta_path(task).unwrap();
    std::fs::create_dir_all(pid.parent().unwrap()).unwrap();
    let spawn = |pgid| {
        std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(pgid)
            .spawn()
            .unwrap()
    };
    let mut first = spawn(0);
    let original =
        executor_group::ExecutorGroup::publish(first.id() as i32, pid.clone(), meta.clone())
            .unwrap();
    let record = std::fs::read_to_string(&meta).unwrap();
    let witness: i32 = record.split_whitespace().last().unwrap().parse().unwrap();
    drop(original);
    first.wait().unwrap();

    // Dedicated Ubuntu CI runs this test as PID 1 in a private PID namespace.
    // Never adjust PID allocation in the host namespace.
    #[cfg(target_os = "linux")]
    let reuse = std::env::var_os("FACTORY_TEST_PID_NAMESPACE").is_some();
    #[cfg(not(target_os = "linux"))]
    let reuse = false;
    let allocate = |id: i32| {
        if reuse {
            assert_eq!(std::process::id(), 1);
            std::fs::write("/proc/sys/kernel/ns_last_pid", (id - 1).to_string()).unwrap();
        }
    };
    allocate(first.id() as i32);
    let mut unrelated = spawn(0);
    allocate(witness);
    let mut member = spawn(unrelated.id() as i32);
    let current = format!("group {} witness {}\n", unrelated.id(), member.id());
    if reuse {
        assert_eq!(record, current, "both numeric IDs must actually be reused");
        println!("verified kernel reuse of group and witness PIDs");
    }
    // On ordinary hosts model the same collision without cycling system PIDs.
    std::fs::write(&pid, unrelated.id().to_string()).unwrap();
    std::fs::write(&meta, current).unwrap();
    lifecycle::stop_executor(task);
    assert!(!pid.exists() && !meta.exists());
    assert!(unrelated.try_wait().unwrap().is_none());
    assert!(member.try_wait().unwrap().is_none());
    unrelated.kill().unwrap();
    member.kill().unwrap();
    unrelated.wait().unwrap();
    member.wait().unwrap();
}

#[cfg(unix)]
#[test]
fn stop_executor_rejects_invalid_pid_files_without_signalling() {
    let _ = &*FACTORY_HOME;
    let logs = factory::paths::task_logs_dir().unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    let mut unrelated = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let live_pid = unrelated.id();
    let task_id = format!("TASK-BADPID-{}", std::process::id());
    let pid_path = factory::paths::task_pid_path(&task_id).unwrap();
    let meta_path = factory::paths::task_pid_meta_path(&task_id).unwrap();
    let negative = format!("-{live_pid}");
    let plus = format!("+{live_pid}");
    let extra = format!("{live_pid} extra");
    for value in [
        "",
        " ",
        "garbage",
        "0",
        "-1",
        "1",
        negative.as_str(),
        plus.as_str(),
        extra.as_str(),
        "99999999999999999999",
        "12.5",
    ] {
        std::fs::write(&pid_path, value).unwrap();
        let _ = std::fs::remove_file(&meta_path);
        lifecycle::stop_executor(&task_id);
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "invalid pid file {value:?} signalled an unrelated process"
        );
        assert!(!pid_path.exists(), "invalid pid file was not removed");
    }
    // A malformed identity sidecar fails closed even for a live group leader.
    let mut leader = {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap()
    };
    let leader_pid = leader.id();
    std::fs::write(&pid_path, leader_pid.to_string()).unwrap();
    std::fs::write(&meta_path, "not-a-metadata-record").unwrap();
    lifecycle::stop_executor(&task_id);
    assert!(
        leader.try_wait().unwrap().is_none(),
        "malformed pid metadata signalled its group leader"
    );
    assert!(!pid_path.exists());
    assert!(!meta_path.exists());
    // Even a syntactically current record needs the kernel lock.
    std::fs::write(&pid_path, leader_pid.to_string()).unwrap();
    std::fs::write(
        &meta_path,
        format!("group {leader_pid} witness {leader_pid}\n"),
    )
    .unwrap();
    lifecycle::stop_executor(&task_id);
    assert!(leader.try_wait().unwrap().is_none());
    assert!(!pid_path.exists() && !meta_path.exists());
    let _ = leader.kill();
    let _ = leader.wait();
    let _ = unrelated.kill();
    let _ = unrelated.wait();
}

#[cfg(unix)]
#[test]
fn stop_executor_ignores_stale_pid_for_live_unrelated_process() {
    let _ = &*FACTORY_HOME;
    let logs = factory::paths::task_logs_dir().unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    let mut unrelated = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let task_id = format!("TASK-STALEPID-{}", std::process::id());
    let pid_path = factory::paths::task_pid_path(&task_id).unwrap();
    std::fs::write(&pid_path, unrelated.id().to_string()).unwrap();
    lifecycle::stop_executor(&task_id);
    assert!(
        unrelated.try_wait().unwrap().is_none(),
        "stale pid file killed an unrelated process"
    );
    assert!(!pid_path.exists());
    let _ = unrelated.kill();
    let _ = unrelated.wait();
}

#[test]
fn stop_executor_spares_unrelated_group_without_pid_metadata() {
    use std::os::unix::process::CommandExt;

    let _ = &*FACTORY_HOME;
    std::fs::create_dir_all(factory::paths::task_logs_dir().unwrap()).unwrap();
    let task_id = format!("TASK-NOMETA-{}", std::process::id());
    let pid_path = factory::paths::task_pid_path(&task_id).unwrap();
    assert!(!factory::paths::task_pid_meta_path(&task_id).unwrap().exists());
    let mut leader = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    std::fs::write(&pid_path, leader.id().to_string()).unwrap();
    lifecycle::stop_executor(&task_id);

    let status = leader.try_wait().unwrap();
    if status.is_none() {
        let _ = leader.kill();
        leader.wait().unwrap();
    }
    assert!(status.is_none(), "unrelated group leader exited: {status:?}");
    assert!(!pid_path.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn stop_executor_ignores_reused_group_leader_pid_with_stale_identity() {
    use std::os::unix::process::CommandExt;

    let _ = &*FACTORY_HOME;
    let logs = factory::paths::task_logs_dir().unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    let mut leader = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = leader.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let idx = stat.rfind(") ").unwrap();
    let ticks: u64 = stat[idx + 2..]
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let task_id = format!("TASK-REUSEPID-{}", std::process::id());
    let pid_path = factory::paths::task_pid_path(&task_id).unwrap();
    let meta_path = factory::paths::task_pid_meta_path(&task_id).unwrap();
    std::fs::write(&pid_path, pid.to_string()).unwrap();
    std::fs::write(&meta_path, format!("{pid} {}\n", ticks.saturating_add(1))).unwrap();
    lifecycle::stop_executor(&task_id);
    assert!(
        leader.try_wait().unwrap().is_none(),
        "stale pid metadata allowed a reused pid group leader to be killed"
    );
    assert!(!pid_path.exists());
    assert!(!meta_path.exists());
    let _ = leader.kill();
    let _ = leader.wait();
}

#[tokio::test]
async fn lifecycle_actions_reject_wrong_states() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), false).await;
    seed_task(&store, "p3", "TASK-L3").await;

    // resume on a queued task, retry on a queued task.
    let e = lifecycle::resume(&store, "TASK-L3").await.unwrap_err();
    assert!(matches!(e, FactoryError::TaskActionRejected { .. }), "{e:?}");
    let e = lifecycle::retry(&store, "TASK-L3").await.unwrap_err();
    assert!(matches!(e, FactoryError::TaskActionRejected { .. }), "{e:?}");

    drive_to_failed(&store, "TASK-L3").await;
    let e = lifecycle::pause(&store, "TASK-L3").await.unwrap_err();
    assert!(matches!(e, FactoryError::TaskActionRejected { .. }), "{e:?}");
}

#[tokio::test]
async fn retry_clears_stale_attempt_and_keeps_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), false).await;
    seed_task(&store, "p4", "TASK-L4").await;
    drive_to_failed(&store, "TASK-L4").await;

    let record = lifecycle::retry(&store, "TASK-L4").await.unwrap();
    assert_eq!(record.state, TaskState::Queued);
    // Stale attempt results cleared...
    assert!(record.outcome.is_none());
    assert!(record.failure_stage.is_none());
    assert!(record.failure_detail.is_none());
    assert!(record.started_at.is_none());
    assert!(record.finished_at.is_none());
    assert!(record.validation_json.is_none());
    assert!(record.executor_output_tail.is_none());
    // ...identity and workspace shared with resume kept.
    assert_eq!(record.branch.as_deref(), Some("factory/TASK-L4-fix"));
    assert_eq!(record.commit.as_deref(), Some("deadbeef"));
    assert_eq!(record.workspace_path.as_deref(), Some("/tmp/ws/TASK-L4"));

    // A worker finalization for the previous attempt must not clobber the
    // requeued task (finish on queued succeeds; on paused it is skipped).
    store
        .finish("TASK-L4", TaskState::Failed, None, Some((Stage::Execution, "late")), None)
        .await
        .unwrap();

    let lines = lifecycle_log_lines("TASK-L4");
    assert!(lines.iter().any(|l| l.contains("retried failed -> queued")), "{lines:?}");
}

#[tokio::test]
async fn finish_is_skipped_for_paused_tasks() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), false).await;
    seed_task(&store, "p5", "TASK-L5").await;
    store
        .transition("TASK-L5", TaskState::Queued, TaskState::Running, None)
        .await
        .unwrap();
    lifecycle::pause(&store, "TASK-L5").await.unwrap();
    // The killed worker reports failure after the pause landed.
    store
        .finish("TASK-L5", TaskState::Failed, None, Some((Stage::Execution, "killed")), None)
        .await
        .unwrap();
    let t = store.get_task("TASK-L5").await.unwrap().unwrap();
    assert_eq!(t.state, TaskState::Paused);
    assert!(t.failure_detail.is_none());
}

#[tokio::test]
async fn discard_deletes_task_events_and_notifications() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), true).await;
    seed_task(&store, "p6", "TASK-L6").await;

    // Pause first so the outbox holds a pending 'paused' notification.
    lifecycle::pause(&store, "TASK-L6").await.unwrap();
    assert!(store
        .list_notifications()
        .await
        .unwrap()
        .iter()
        .any(|n| n.task_id == "TASK-L6" && n.event == "paused"));

    let record = lifecycle::discard(&store, "TASK-L6").await.unwrap();
    assert_eq!(record.state, TaskState::Paused);
    assert!(store.get_task("TASK-L6").await.unwrap().is_none());
    assert!(store.task_events("TASK-L6").await.unwrap().is_empty());
    assert!(store
        .list_notifications()
        .await
        .unwrap()
        .iter()
        .all(|n| n.task_id != "TASK-L6"));

    // Discard never notifies: the deletion left no new notification rows.
    let lines = lifecycle_log_lines("TASK-L6");
    assert!(lines.iter().any(|l| l.contains("discarded paused -> deleted")), "{lines:?}");

    let e = lifecycle::discard(&store, "TASK-L6").await.unwrap_err();
    assert!(matches!(e, FactoryError::UnknownTask(_)), "{e:?}");
}

#[tokio::test]
async fn discard_conflict_restores_state() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), false).await;
    seed_task(&store, "p7", "TASK-L7").await;

    // A concurrent worker completion between the read and the claim.
    let stale = store.get_task("TASK-L7").await.unwrap().unwrap();
    assert_eq!(stale.state, TaskState::Queued);
    store
        .transition("TASK-L7", TaskState::Queued, TaskState::Running, None)
        .await
        .unwrap();
    let e = store.begin_discard("TASK-L7", stale.state).await.unwrap_err();
    assert!(matches!(e, FactoryError::TaskConflict { .. }), "{e:?}");
    store.restore_state("TASK-L7", TaskState::Running).await.unwrap();
    let t = store.get_task("TASK-L7").await.unwrap().unwrap();
    assert_eq!(t.state, TaskState::Running);
}

#[tokio::test]
async fn enqueue_alert_honors_enabled_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let off = open_store(tmp.path(), false).await;
    seed_task(&off, "p8", "TASK-L8").await;
    off.enqueue_alert("TASK-L8", "pause_failed", "boom").await.unwrap();
    assert!(off.list_notifications().await.unwrap().is_empty());

    let on = open_store(tmp.path(), true).await;
    on.enqueue_alert("TASK-L8", "pause_failed", "boom").await.unwrap();
    let notes = on.list_notifications().await.unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].event, "pause_failed");
    assert_eq!(notes[0].project_id.as_deref(), Some("p8"));

    // Alerts for unknown tasks are dropped, not errors.
    on.enqueue_alert("TASK-NOPE", "retry_failed", "gone").await.unwrap();
    assert_eq!(on.list_notifications().await.unwrap().len(), 1);
}

#[tokio::test]
async fn discard_prompt_asks_confirmation() {
    let task = factory::storage::TaskRecord {
        id: "TASK-L9".to_string(),
        project_id: "p9".to_string(),
        title: "Wire discard".to_string(),
        specification: String::new(),
        state: TaskState::Queued,
        submitted_at: String::new(),
        started_at: None,
        finished_at: None,
        outcome: None,
        failure_stage: None,
        failure_detail: None,
        branch: Some("factory/TASK-L9-wire".to_string()),
        commit: None,
        workspace_path: Some("/tmp/ws/TASK-L9".to_string()),
        validation_json: None,
        executor_output_tail: None,
        attempts_used: 0,
        max_attempts: Some(10),
        session_id: None,
        claim_generation: 0,
    };
    let prompt = lifecycle::discard_prompt(&task);
    assert!(prompt.contains("TASK-L9"), "{prompt}");
    assert!(prompt.contains("Wire discard"), "{prompt}");
    assert!(prompt.contains("factory/TASK-L9-wire"), "{prompt}");
    assert!(prompt.ends_with("Confirm discard? [y/N]: "), "{prompt}");
}

#[tokio::test]
async fn stale_and_owner_raced_finalization_are_rejected_atomically() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), true).await;
    seed_task(&store, "p10", "TASK-L10").await;
    let first = store.claim_next_task().await.unwrap().unwrap();

    // Owner pause wins over an in-flight worker finalization (R7).
    lifecycle::pause(&store, &first.id).await.unwrap();
    let events_before = store.task_events(&first.id).await.unwrap().len();
    let notes_before = store.list_notifications().await.unwrap().len();
    store
        .finish_owned(
            &first.id,
            first.claim_generation,
            TaskState::Failed,
            Some("ERROR"),
            Some((Stage::Execution, "late")),
            None,
        )
        .await
        .unwrap();
    let paused = store.get_task(&first.id).await.unwrap().unwrap();
    assert_eq!(paused.state, TaskState::Paused);
    assert_eq!(paused.failure_detail, None);
    assert_eq!(store.task_events(&first.id).await.unwrap().len(), events_before);
    assert_eq!(store.list_notifications().await.unwrap().len(), notes_before);

    // Resume + newer claim: the previous execution's delayed failure is
    // rejected without writing events or notifications (R8).
    lifecycle::resume(&store, &first.id).await.unwrap();
    let second = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(second.id, first.id);
    assert!(second.claim_generation > first.claim_generation);
    let events_before = store.task_events(&first.id).await.unwrap().len();
    let notes_before = store.list_notifications().await.unwrap().len();
    store
        .finish_owned(
            &first.id,
            first.claim_generation,
            TaskState::Failed,
            Some("ERROR"),
            Some((Stage::Execution, "stale")),
            None,
        )
        .await
        .unwrap();
    let still_running = store.get_task(&first.id).await.unwrap().unwrap();
    assert_eq!(still_running.state, TaskState::Running);
    assert_eq!(still_running.claim_generation, second.claim_generation);
    assert_eq!(still_running.failure_detail, None);
    assert_eq!(store.task_events(&first.id).await.unwrap().len(), events_before);
    assert_eq!(store.list_notifications().await.unwrap().len(), notes_before);

    let evidence = TaskEvidence {
        branch: Some(format!("factory/{}-fix", first.id)),
        commit: Some("deadbeef".to_string()),
        workspace_path: Some("/tmp/ws".to_string()),
        validation_json: None,
        executor_output_tail: None,
    };
    store
        .finish_owned(
            &second.id,
            second.claim_generation,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&evidence),
        )
        .await
        .unwrap();
    let done = store.get_task(&first.id).await.unwrap().unwrap();
    assert_eq!(done.state, TaskState::Terminal);
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.commit.as_deref(), Some("deadbeef"));
}

#[tokio::test]
async fn interrupted_result_finalization_recovers_without_duplicates() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_store(tmp.path(), true).await;
    seed_task(&store, "p11", "TASK-L11").await;
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    let evidence = TaskEvidence {
        branch: Some(format!("factory/{}-done", claimed.id)),
        commit: Some("deadbeef".to_string()),
        workspace_path: Some("/tmp/ws".to_string()),
        validation_json: Some("{\"verdict\":\"PASS\"}".to_string()),
        executor_output_tail: None,
    };
    store
        .finish(
            &claimed.id,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&evidence),
        )
        .await
        .unwrap();
    // Simulate cancellation between the result write and the Terminal
    // transition (the result event/notification already committed).
    sqlx::query("UPDATE tasks SET state = 'completed' WHERE id = ?")
        .bind(&claimed.id)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM task_events WHERE task_id = ? AND kind = 'state_terminal'")
        .bind(&claimed.id)
        .execute(store.pool())
        .await
        .unwrap();
    let events_before = store.task_events(&claimed.id).await.unwrap();
    assert_eq!(
        events_before.iter().filter(|e| e.kind == "result_completed").count(),
        1
    );
    assert_eq!(
        events_before.iter().filter(|e| e.kind == "state_terminal").count(),
        0
    );

    let recovered = store.reconcile_interrupted().await.unwrap();
    assert!(recovered.is_empty(), "stranded result must not be reported as running");
    let done = store.get_task(&claimed.id).await.unwrap().unwrap();
    assert_eq!(done.state, TaskState::Terminal);
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.commit.as_deref(), Some("deadbeef"));
    assert_eq!(done.validation_json.as_deref(), Some("{\"verdict\":\"PASS\"}"));
    let events_after = store.task_events(&claimed.id).await.unwrap();
    assert_eq!(
        events_after.iter().filter(|e| e.kind == "result_completed").count(),
        1
    );
    assert_eq!(
        events_after.iter().filter(|e| e.kind == "state_terminal").count(),
        1
    );
    assert_eq!(events_after.len(), events_before.len() + 1);
    let completed_notes = |notes: Vec<factory::storage::NotificationRecord>| {
        notes
            .into_iter()
            .filter(|n| n.task_id == claimed.id && n.event == "completed")
            .count()
    };
    assert_eq!(completed_notes(store.list_notifications().await.unwrap()), 1);

    // Idempotent on a second worker startup.
    let recovered = store.reconcile_interrupted().await.unwrap();
    assert!(recovered.is_empty());
    let events_again = store.task_events(&claimed.id).await.unwrap();
    assert_eq!(events_again.len(), events_after.len());
    assert_eq!(
        events_again.iter().filter(|e| e.kind == "state_terminal").count(),
        1
    );
    assert_eq!(completed_notes(store.list_notifications().await.unwrap()), 1);
}
