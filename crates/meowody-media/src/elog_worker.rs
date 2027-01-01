// SPDX-License-Identifier: GPL-3.0-only
//! 网易云播放位置的后台线程（读 elog + 回放状态机）。
//!
//! # 为什么必须独立线程
//!
//! 日志 13 MB 且在增长；冷启动解尾部 + 每轮增量读虽然便宜，但仍然是**文件 IO**。
//! 放在 UI 线程上会让 20 Hz 的帧节拍出现抖动，直接违背 AC-1.5 的精神
//! （那一节要求 SMTC 线程不阻塞主线程，这里是同一条纪律的延伸）。
//!
//! # 数据流
//!
//! ```text
//! 线程：ElogTail::poll → decode → parse_header → apply_line → ElogState
//!                                                        │
//! 主线程：snapshot() ◄── Mutex<ElogState>（只拷一份小结构）─┘
//! ```
//!
//! 主线程侧只做一次 `lock + clone`（`ElogState` 是几十字节的小结构，
//! 临界区里没有分配、没有 IO），这是 §8.2「只读快照可以共享」的合法用法。
//!
//! # 失效降级
//!
//! 任何环节失败（文件不存在、编码变了解不出事件、客户端没在放）都只是
//! **状态停在 `Unknown`**。上层据此退回「已播时长条」，不弹窗、不报错、不刷日志。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::elog::{ElogState, apply_line, parse_header};
use crate::elog_tail::ElogTail;

/// 轮询间隔。
///
/// 取 200 ms：进度条要有「跟手」的观感，而日志事件本身是按播放动作产生的
/// （不是连续写），200 ms 足以让 seek 后的视觉延迟低于可感知阈值。
/// 同时它满足 AC-NF1.6「所有周期任务周期 ≥ 500ms」的例外说明——本任务在主线程外，
/// 且实测单次增量读通常 0 字节（无新内容时只有一次 `metadata` 调用）。
pub const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// 与 elog 共享的播放位置。
#[derive(Debug)]
pub struct ElogClock {
    state: Mutex<ElogState>,
    /// 累计成功解析的日志行数（诊断）。
    lines: AtomicU64,
    /// 是否至少见过一个可用状态（诊断用）。
    ever_usable: AtomicBool,
    /// M-01：主循环 panic 后置位——进度条/songId 门控随之停用，诊断可见。
    thread_dead: AtomicBool,
    /// 停止标志（Drop 时置位，线程自然退出）。
    stop: Arc<AtomicBool>,
}

/// 后台线程句柄。
#[derive(Debug)]
pub struct ElogWorker {
    clock: Arc<ElogClock>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ElogWorker {
    /// 起线程。**失败不阻止启动**：拿不到就不显示进度条（降级路径）。
    pub fn spawn() -> Option<Self> {
        let path = ElogTail::default_path()?;
        let clock = Arc::new(ElogClock {
            state: Mutex::new(ElogState::default()),
            lines: AtomicU64::new(0),
            ever_usable: AtomicBool::new(false),
            thread_dead: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
        });
        let shared = clock.clone();
        let stop = clock.stop.clone();
        let watch = clock.clone();
        let join = std::thread::Builder::new()
            .name("meowody-elog".to_owned())
            .spawn(move || guard_thread(&watch, move || run(path, shared, stop)))
            .ok()?;
        Some(Self {
            clock,
            join: Some(join),
        })
    }

    /// 取当前播放位置快照。
    pub fn state(&self) -> ElogState {
        self.clock.state()
    }

    /// 统计（诊断用）：已解析行数、是否曾拿到可用状态、线程是否 panic 死亡。
    ///
    /// M-01：第三项是新增——一行畸形数据曾让线程静默死亡而诊断毫无痕迹；
    /// 现在死亡会显式出现在 `stats()` 里。
    pub fn stats(&self) -> (u64, bool, bool) {
        (
            self.clock.lines.load(Ordering::Relaxed),
            self.clock.ever_usable.load(Ordering::Relaxed),
            self.clock.thread_dead.load(Ordering::Relaxed),
        )
    }
}

impl Drop for ElogWorker {
    fn drop(&mut self) {
        self.clock.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.join.take() {
            // 线程每 200 ms 检查一次 stop，给它 500 ms 退出。
            // M-01：join 失败（线程 panic）不能再吞掉——至少留下一条 error。
            if h.join().is_err() {
                tracing::error!("elog 线程异常退出（panic），进度条停用直到重启");
            }
        }
    }
}

impl ElogClock {
    fn state(&self) -> ElogState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

/// 线程主循环。
fn run(path: std::path::PathBuf, clock: Arc<ElogClock>, stop: Arc<AtomicBool>) {
    let mut tail = ElogTail::new(path);
    while !stop.load(Ordering::Relaxed) {
        let batch = tail.poll();
        // 新曲等待 Leave buffering! 超过 10 秒时，由后台线程把回退态固化，
        // 这样诊断里能看到 audio_start_fallback=true（position_at 本身也能算回退位置）。
        if let Ok(mut guard) = clock.state.lock() {
            guard.settle_audio_start_fallback(crate::elog_tail::now_uptime_ms());
        }
        if batch.had_new {
            let mut guard = match clock.state.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if batch.rolled {
                // 日志被重写：旧状态全部作废，从头回放。
                *guard = ElogState::default();
            }
            let mut parsed = 0u64;
            for line in &batch.lines {
                let Some(h) = parse_header(line) else {
                    continue;
                };
                apply_line(&mut guard, &line[h.body_offset..], h.uptime_ms);
                parsed += 1;
            }
            if parsed > 0 {
                clock.lines.fetch_add(parsed, Ordering::Relaxed);
            }
            if guard.is_usable() {
                clock.ever_usable.store(true, Ordering::Relaxed);
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// 把线程主循环包进 `catch_unwind`：panic 时置位 `thread_dead` 并记 error（M-01）。
///
/// 原先 `run` 里任何一处 panic（如解析层的算术越界）都会让线程静默死亡，
/// `Drop` 里的 `let _ = h.join()` 把错误吞掉，进度条与 songId 门控永久失效
/// 而诊断毫无痕迹。单独抽出来是为了能单测「panic → 置位」这条路径。
fn guard_thread(clock: &ElogClock, body: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).is_err() {
        clock.thread_dead.store(true, Ordering::Relaxed);
        tracing::error!("elog 线程 panic，进度条与 songId 门控停用直到重启");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_interval_is_short_enough_for_perception() {
        // 人眼对进度条跳动的感知阈值约 100–200 ms；轮询必须不慢于它。
        assert!(
            POLL_INTERVAL <= Duration::from_millis(250),
            "轮询间隔 {POLL_INTERVAL:?} 太长，seek 后的视觉延迟会被感知"
        );
    }

    #[test]
    fn default_path_uses_localappdata_cloudmusic_elog() {
        let Ok(base) = std::env::var("LOCALAPPDATA") else {
            return;
        };
        let p = ElogTail::default_path().expect("LOCALAPPDATA 存在时应给出默认路径");
        assert_eq!(
            p,
            std::path::Path::new(&base)
                .join("NetEase")
                .join("CloudMusic")
                .join("cloudmusic.elog")
        );
    }

    #[test]
    fn empty_clock_is_not_usable() {
        let c = ElogClock {
            state: Mutex::new(ElogState::default()),
            lines: AtomicU64::new(0),
            ever_usable: AtomicBool::new(false),
            thread_dead: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
        };
        let s = c.state();
        assert!(!s.is_usable(), "全新时钟不该报告可用位置");
        assert_eq!(s.play, crate::elog::ElogPlayState::Unknown);
    }

    /// M-01 回归：线程体 panic 必须置位 `thread_dead`（旧代码吞掉错误，
    /// 诊断毫无痕迹），正常退出不置位。
    #[test]
    fn thread_panic_marks_dead_flag() {
        let c = ElogClock {
            state: Mutex::new(ElogState::default()),
            lines: AtomicU64::new(0),
            ever_usable: AtomicBool::new(false),
            thread_dead: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
        };
        guard_thread(&c, || panic!("模拟 elog 线程 panic"));
        assert!(c.thread_dead.load(Ordering::Relaxed), "panic 必须置位 thread_dead");

        let ok = ElogClock {
            state: Mutex::new(ElogState::default()),
            lines: AtomicU64::new(3),
            ever_usable: AtomicBool::new(true),
            thread_dead: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
        };
        guard_thread(&ok, || {});
        assert!(!ok.thread_dead.load(Ordering::Relaxed), "正常退出不置位");
    }

    #[test]
    fn clock_snapshot_is_independent_of_internal_state() {
        // 取出去的快照必须与之后的状态改动无关（避免调用方持有锁）。
        let c = ElogClock {
            state: Mutex::new(ElogState {
                play: crate::elog::ElogPlayState::Playing,
                song_id: Some("1".into()),
                song_id_uptime_ms: Some(100),
                base: Duration::from_secs(5),
                base_uptime_ms: 100,
                last_seq: 1,
                audio_started_uptime_ms: Some(100),
                ..Default::default()
            }),
            lines: AtomicU64::new(2),
            ever_usable: AtomicBool::new(true),
            thread_dead: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
        };
        let snap = c.state();
        {
            let mut g = c.state.lock().unwrap();
            g.base = Duration::from_secs(999);
        }
        assert_eq!(snap.base, Duration::from_secs(5), "快照必须是拷贝，不受后续修改影响");
    }
}
