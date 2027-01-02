// SPDX-License-Identifier: GPL-3.0-only
//! 主进程 `SessionWorker` 端到端冒烟：真实子进程、健康快照与崩溃后自动重启。
//!
//! 调试构建下通过 `MEOWODY_SMTC_WORKER_EXE` 把测试里的 current_exe（测试驱动）
//! 替换成同一次 Cargo 构建出的 `meowody.exe`；发布构建忽略该测试钩子。

#![cfg(windows)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use meowody_media::{SessionWorker, WorkerHealth};

fn wait_for_health(
    worker: &SessionWorker,
    timeout: Duration,
    mut predicate: impl FnMut(&WorkerHealth) -> bool,
) -> WorkerHealth {
    let deadline = Instant::now() + timeout;
    loop {
        let health = worker.health();
        if predicate(&health) {
            return health;
        }
        if Instant::now() >= deadline {
            panic!("等待 SMTC worker 健康条件超时；最后状态：{health:?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn session_worker_publishes_health_restarts_after_crash_and_stops_cleanly() {
    // SAFETY: 本集成测试文件只有一个测试，测试驱动进程内没有其它线程并发读写环境变量。
    unsafe {
        std::env::set_var("MEOWODY_SMTC_WORKER_EXE", env!("CARGO_BIN_EXE_meowody"));
    }
    let worker = SessionWorker::spawn().expect("spawn supervisor");

    let first = wait_for_health(&worker, Duration::from_secs(12), |health| {
        health.alive && health.epoch >= 1 && health.last_success_tick.is_some()
    });
    assert_eq!(first.epoch, 1);
    assert_eq!(first.restarts, 0);
    assert!(!first.circuit_open);
    assert!(first.pid.is_some());
    assert!(first.last_error.is_none(), "健康后 last_error 应清空：{first:?}");
    assert!(first.last_error_code.is_none(), "健康后事件码应清空：{first:?}");

    let snapshot = worker.snapshot().expect("成功取回会话后应发布快照（无会话时为空快照）");
    if snapshot.has_session {
        assert!(snapshot.generation > 0);
        assert!(!snapshot.title.is_empty() || !snapshot.artist.is_empty() || !snapshot.album.is_empty());
    }

    // 崩溃注入：直接强杀子进程，验证 JobObject/看门在退避后自动拉起新 epoch。
    let first_pid = first.pid.expect("first worker pid");
    let status = Command::new("taskkill")
        .args(["/F", "/PID", &first_pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run taskkill");
    assert!(status.success(), "taskkill failed for pid {first_pid}");

    let restarted = wait_for_health(&worker, Duration::from_secs(12), |health| {
        health.alive && health.epoch > first.epoch && health.last_success_tick.is_some()
    });
    assert!(restarted.restarts >= 1, "restarts={}", restarted.restarts);
    assert_ne!(restarted.pid, Some(first_pid), "重启后应换成新的子进程");
    assert!(!restarted.circuit_open);
    assert!(
        restarted.last_error.is_none(),
        "恢复后 last_error 应清空：{restarted:?}"
    );

    let started_drop = Instant::now();
    drop(worker);
    assert!(
        started_drop.elapsed() < Duration::from_secs(4),
        "SessionWorker Drop 应在有界时间内完成，实际 {:?}",
        started_drop.elapsed()
    );
}
