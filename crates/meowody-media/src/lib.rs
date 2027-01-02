// SPDX-License-Identifier: GPL-3.0-only
//! meowody-media —— SMTC 媒体会话 + 封面 + 快照去抖。
//!
//! # 范围（M4）
//!
//! - **读取**：当前系统媒体会话的标题/艺术家/专辑/播放状态/时间线/封面（FR-1）
//! - **控制**：播放/暂停/上一首/下一首（FR-2；进度条只读，不支持跳转）
//! - **去抖**：新曲目首个快照的时长可能不准，按 §FR-1 的 ≥200ms / ≥500ms / 1s 上限定稿
//! - **缓存**：封面 LRU（AC-1.3）
//!
//! # 线程模型（路线 C：SMTC 子进程隔离）
//!
//! 所有 WinRT 调用都在 `meowody.exe --smtc-worker` 子进程的 MTA 线程上执行，
//! 主进程只通过带 ACL 的异步命名管道与子进程通信（[`smtc_client::SessionWorker`]）。
//! 主线程侧读取的是子进程发布的只读快照，SMTC / WinRT 卡死或崩溃不会阻塞主进程；
//! 子进程异常退出由看门线程按 [`recovery::RecoveryPolicy`] 退避重启。
//!
//! # 依赖边界（AC-NF7.6）
//!
//! 本 crate **不依赖** `reqwest`（那是 M7 的 `meowody-lyrics` 的事），
//! 也不依赖 `meowody-render` / `meowody-win`。它只吐纯数据快照。

pub mod artwork;
pub mod cache;
pub mod clock;
pub mod debounce;
pub mod diagnostic_gate;
pub mod directory;
pub mod elog;
pub mod elog_tail;
pub mod elog_worker;
pub mod gate;
pub mod kugou;
pub mod recovery;
pub mod smtc;
pub mod smtc_client;
pub mod smtc_ipc;
pub mod smtc_protocol;
pub mod smtc_worker;
pub mod snapshot;
pub mod timeline;

pub use cache::{ArtworkCache, ArtworkKey, MAX_ENTRIES};
pub use debounce::{Debouncer, MAX_WAIT, SAME_AS_PREVIOUS_THRESHOLD, STABLE_THRESHOLD};
pub use elog::{ElogPlayState, ElogState};
pub use elog_worker::ElogWorker;
pub use gate::{CALL_TIMEOUT, Command, GATE_DEPTH, Gate, Reply, Waiter, reply_pair};
pub use recovery::{RecoveryDecision, RecoveryPolicy};
pub use smtc::ARTWORK_SIZE;
pub use smtc_client::{SessionWorker, WorkerError, WorkerHealth};
pub use snapshot::{Artwork, Capabilities, MediaSnapshot, PlaybackState, SourceCandidate, Timeline};
pub use timeline::{ResolvedTimeline, TimelineResolver};

/// 媒体层自检值：必须是 `meowody-core` 的唯一定义（`SHORT_EDGE_EPX`）。
pub fn media_layer_ready() -> i32 {
    meowody_core::SHORT_EDGE_EPX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_layer_uses_core_constants() {
        assert_eq!(media_layer_ready(), meowody_core::SHORT_EDGE_EPX);
    }
}
