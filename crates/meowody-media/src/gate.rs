// SPDX-License-Identifier: GPL-3.0-only
//! 命令与回执（§8.2 的「单一操作闸门」）。
//!
//! # 设计
//!
//! 所有 SMTC 调用都从**一个** `crossbeam_channel` 有界队列进 `smtc` 线程，
//! 每个命令带一个回执发送端（[`Reply`]）。调用方**自己保留接收端**（[`Waiter`]），
//! 这样「发送命令」与「等待结果」是两件独立的事：
//!
//! ```text
//! let (reply, waiter) = reply_pair::<bool>();
//! gate.sender.try_send(Command::Play(reply))?;
//! match waiter.wait() {           // 最多等 500 ms
//!     Some(ok) => { /* SMTC 完成了 */ }
//!     None     => { /* 超时：放弃等待，沿用旧快照 */ }
//! }
//! ```
//!
//! # 为什么把发送端与接收端拆开
//!
//! 命令拥有回执的**发送**端（`smtc` 线程用它送回结果），而**接收**端必须留在调用方。
//! 若把两端打包在一个结构里，把命令 `move` 进队列后就再也拿不到接收端了。
//!
//! # 为什么用 `crossbeam_channel`
//!
//! §8.2 原文指定。有界队列是「不无限增长」的前提（AC-NF1.5 的 4 小时增长 <20%）。

use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded};

use crate::snapshot::MediaSnapshot;

/// 操作闸门的队列深度。
///
/// 20 Hz 刷新下，主线程最多每 50 ms 发一次快照查询；30 的深度足够吸收
/// 一次短暂卡顿（1.5 秒的积压），再多就说明 SMTC 已经卡死，回执超时机制会接管。
pub const GATE_DEPTH: usize = 30;

/// 单次 SMTC 调用的超时（§8.2 / AC-1.5）。
pub const CALL_TIMEOUT: Duration = Duration::from_millis(500);

/// 发给 `smtc` 线程的命令。
#[derive(Debug)]
pub enum Command {
    /// 请求一份新快照。
    Refresh(Reply<MediaSnapshot>),
    /// 播放。
    Play(Reply<bool>),
    /// 暂停。
    Pause(Reply<bool>),
    /// 播放/暂停切换。
    TogglePlayPause(Reply<bool>),
    /// 上一首。
    Previous(Reply<bool>),
    /// 下一首。
    Next(Reply<bool>),
    /// seek 到指定位置。
    Seek { position: Duration, reply: Reply<bool> },
    /// 让线程退出。
    Shutdown,
}

/// 命令回执的**发送端**（跟着命令进队列，由 `smtc` 线程使用）。
#[derive(Debug)]
pub struct Reply<T> {
    tx: Sender<T>,
}

impl<T> Reply<T> {
    /// `smtc` 线程侧：送回结果。接收端已放弃等待时静默丢弃。
    pub fn send(self, value: T) {
        // 有界容量 1，正常情况下不会阻塞；调用方放弃等待后 send 会失败，忽略即可。
        let _ = self.tx.try_send(value);
    }
}

/// 命令回执的**接收端**（调用方持有）。
#[derive(Debug)]
pub struct Waiter<T> {
    rx: Receiver<T>,
}

impl<T> Waiter<T> {
    /// 等结果，最多 [`CALL_TIMEOUT`]。
    ///
    /// `None` = 超时或通道断开。**调用方必须把它当作「这次调用没有完成」**，
    /// 而不是「调用失败」——前者要放弃等待并保留旧快照，后者可能要提示用户。
    pub fn wait(self) -> Option<T> {
        self.rx.recv_timeout(CALL_TIMEOUT).ok()
    }

    /// 用指定超时等结果。
    pub fn wait_timeout(self, timeout: Duration) -> Option<T> {
        self.rx.recv_timeout(timeout).ok()
    }
}

/// 建一对回执端点：发送端进命令，接收端留给调用方。
pub fn reply_pair<T>() -> (Reply<T>, Waiter<T>) {
    let (tx, rx) = bounded(1);
    (Reply { tx }, Waiter { rx })
}

/// 闸门的两端。
pub struct Gate {
    /// 调用方侧（main / app 持有）。
    pub sender: Sender<Command>,
    /// `smtc` 线程侧（线程持有）。
    pub receiver: Receiver<Command>,
}

impl Gate {
    /// 建一条深度 `GATE_DEPTH` 的闸门。
    pub fn new() -> Self {
        let (sender, receiver) = bounded(GATE_DEPTH);
        Self { sender, receiver }
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn reply_and_waiter_roundtrip() {
        let (reply, waiter) = reply_pair::<u32>();
        std::thread::spawn(move || reply.send(7u32));
        assert_eq!(waiter.wait(), Some(7));
    }

    #[test]
    fn waiter_times_out_when_nothing_sent() {
        let (_reply, waiter) = reply_pair::<u32>();
        let start = Instant::now();
        let got = waiter.wait_timeout(Duration::from_millis(50));
        assert_eq!(got, None);
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(40), "应真的等过：{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "不该等太久：{elapsed:?}");
    }

    /// 调用方放弃等待后 `send` 不能 panic（进度条/快照这种「迟到的结果」很常见）。
    #[test]
    fn late_reply_does_not_panic_after_waiter_dropped() {
        let (reply, waiter) = reply_pair::<u32>();
        drop(waiter);
        reply.send(1); // 不应 panic
    }

    #[test]
    fn gate_has_bounded_depth() {
        let gate = Gate::new();
        for i in 0..GATE_DEPTH {
            assert!(gate.sender.try_send(Command::Shutdown).is_ok(), "第 {i} 条应成功");
        }
        assert!(
            gate.sender.try_send(Command::Shutdown).is_err(),
            "超过深度应失败（有界）"
        );
    }

    #[test]
    fn constants_match_spec() {
        assert_eq!(CALL_TIMEOUT, Duration::from_millis(500));
        assert_eq!(GATE_DEPTH, 30);
    }
}
