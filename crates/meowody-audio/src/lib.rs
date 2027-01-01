// SPDX-License-Identifier: GPL-3.0-only
//! meowody-audio —— 系统混音 loopback 采集与频谱分析（M6）。
//!
//! # 范围（M6，需求 §4 FR-4）
//!
//! - **采集**：WASAPI loopback（渲染端点 + `AUDCLNT_STREAMFLAGS_LOOPBACK`），
//!   运行时读 `GetMixFormat` 适配采样率/声道/位深（AC-4.2）
//! - **下混**：多声道 → 单声道（平均，见 [`format::downmix`]）
//! - **分析**：Blackman 窗 → `realfft` → 对数频段（45–20000 Hz）→ tilt 补偿 → 0..1
//! - **输出**：[`analyze::Bars`]，由 `meowody-app` 转成 `meowody_render::BarState`
//!
//! # 分层（NF-6.1 / NF-6.2）
//!
//! | 模块 | 内容 | 能否单测 |
//! |---|---|---|
//! | [`bands`] | 频段边界、FFT 尺寸、窗、tilt、dB 归一化 | ✅ 纯函数，无 `unsafe` |
//! | [`format`] | 采样格式解码、下混 | ✅ 纯函数，无 `unsafe` |
//! | [`analyze`] | 窗 → FFT → 频段 → 平滑 | ✅ 固定输入 → 固定输出 |
//! | [`capture`] | 设备、`GetMixFormat`、`unsafe` | ❌ 真实设备（M6 真机验收） |
//! | [`worker`] | 线程编排 | ⚠️ 只测「不阻塞 / 不 panic」 |
//!
//! **单测里没有 `unsafe`，也不依赖真实设备** —— 这是 AC-NF6.2 的硬要求。
//!
//! # 依赖边界（§8.1 单向依赖）
//!
//! 本 crate **不依赖** `meowody-render`。`Bars` 与 `meowody_render::BarState` 字段一一对应，
//! 转换发生在 `meowody-app`（组合根）。这样音频层不会因为渲染层换实现而受影响。
//!
//! 也**不依赖** `reqwest`（AC-NF7.6 的架构约束）。

#![forbid(unsafe_op_in_unsafe_fn)]

pub mod analyze;
pub mod bands;
pub mod capture;
pub mod format;
pub mod worker;

pub use analyze::{Analyzer, Bars, DECAY};
pub use bands::{
    BAND_COUNT_DEFAULT, BAND_COUNT_MAX, BAND_COUNT_MIN, DB_CEIL, DB_FLOOR, FIRST_BAND_EDGE_HZ, LAST_BAND_EDGE_HZ,
    MAX_BANDS, band_edges, clamp_band_count, fft_size_for, spatial_smooth_levels,
};
pub use capture::{CaptureError, CaptureSession, boost_thread_priority};
pub use format::{MixFormat, downmix};
pub use worker::{AudioWorker, RING_CAPACITY, WorkerError};

use meowody_core::SHORT_EDGE_EPX;

/// 音频层领到的基准值：必须是 `meowody-core` 的唯一定义（`SHORT_EDGE_EPX`）。
pub fn audio_layer_ready() -> i32 {
    SHORT_EDGE_EPX
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M0 起的 wiring 自检，保留以免上层断链。
    #[test]
    fn audio_layer_uses_core_constants() {
        assert_eq!(audio_layer_ready(), meowody_core::SHORT_EDGE_EPX);
    }

    /// 分层不变量：`Bars` 的容量必须等于 `MAX_BANDS`，与 `meowody_render::BarState` 对齐。
    #[test]
    fn bars_storage_matches_render_bar_state() {
        let b = Bars::default();
        assert_eq!(b.levels.len(), MAX_BANDS);
        assert_eq!(MAX_BANDS, 32);
    }
}
