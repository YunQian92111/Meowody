// SPDX-License-Identifier: GPL-3.0-only
//! meowody-media —— SMTC 媒体会话 + 封面 + 快照去抖。
//!
//! # 范围（M4）
//!
//! - **读取**：当前系统媒体会话的标题/艺术家/专辑/播放状态/时间线/封面（FR-1）
//! - **控制**：播放/暂停/上一首/下一首/seek（FR-2、FR-3 的 seek 部分）
//! - **去抖**：新曲目首个快照的时长可能不准，按 §FR-1 的 ≥200ms / ≥500ms / 1s 上限定稿
//! - **缓存**：封面 LRU（AC-1.3）
//!
//! # 线程模型（§8.2）
//!
//! 所有 WinRT 调用都在**专用的 MTA 线程**上，通过 [`gate::Gate`] 的单一命令队列
//! 串行进入。主线程侧每次调用最多等 [`gate::CALL_TIMEOUT`]（500 ms），
//! **超时即放弃等待并沿用旧快照** —— 这是 AC-1.5「SMTC 线程不阻塞主线程」的实现。
//!
//! # 依赖边界（AC-NF7.6）
//!
//! 本 crate **不依赖** `reqwest`（那是 M7 的 `meowody-lyrics` 的事），
//! 也不依赖 `meowody-render` / `meowody-win`。它只吐纯数据快照。

pub mod artwork;
pub mod cache;
pub mod clock;
pub mod debounce;
pub mod elog;
pub mod elog_tail;
pub mod elog_worker;
pub mod gate;
pub mod smtc;
pub mod snapshot;
pub mod timeline;

pub use cache::{ArtworkCache, ArtworkKey, MAX_ENTRIES};
pub use debounce::{Debouncer, MAX_WAIT, SAME_AS_PREVIOUS_THRESHOLD, STABLE_THRESHOLD};
pub use elog::{ElogPlayState, ElogState};
pub use elog_worker::ElogWorker;
pub use gate::{CALL_TIMEOUT, Command, GATE_DEPTH, Gate, Reply, Waiter, reply_pair};
pub use smtc::{ARTWORK_SIZE, SessionWorker, WorkerError};
pub use snapshot::{Artwork, Capabilities, MediaSnapshot, PlaybackState, Timeline};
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
