// SPDX-License-Identifier: GPL-3.0-only
//! 频谱分析：单声道样本 → FFT → 对数频段 → 0..1 柱高。
//!
//! 本模块是**纯计算**（NF-6.1）：不含设备、不含线程。`Analyzer` 里唯一的状态是
//! 「上一次的平滑结果」与「窗口缓冲」，两者都可以用固定输入完全复现。
//!
//! 数据流：
//!
//! ```text
//! mono f32  ──► 滑动窗口（fft_size 个样本）
//!           ──► × Blackman 窗
//!           ──► realfft 正变换
//!           ──► 单边幅度谱（按窗相干增益归一化）
//!           ──► 对数频段聚合（每段取 max）
//!           ──► tilt 补偿 + dB → 0..1
//!           ──► 灵敏度 + 相对增益（dB）
//!           ──► attack=1 / 时间基 decay（50 ms 节拍下 = 0.8）平滑
//!           ──► BarState
//! ```

use std::time::Duration;

use meowody_core::{
    SPECTRUM_SAMPLE_HZ_DEFAULT, SPECTRUM_SAMPLE_HZ_MAX, SPECTRUM_SAMPLE_HZ_MIN, SPECTRUM_SENSITIVITY_DEFAULT_PERCENT,
    SPECTRUM_SENSITIVITY_MAX_PERCENT, SPECTRUM_SENSITIVITY_MIN_PERCENT, SpectrumConfig,
};
use realfft::RealFftPlanner;
use realfft::num_complex::Complex32;

use crate::bands::{
    BAND_COUNT_DEFAULT, DB_FLOOR, MAX_BANDS, PEAK_FALL_PER_FRAME, PEAK_HOLD_FRAMES, amplitude_to_db, band_center_hz,
    band_edges, blackman_window, clamp_band_count, fft_size_for, level_from_db, normalized_magnitude, peak_hold_levels,
    smooth_levels, tilt_gain_db,
};

/// 下降平滑系数（借鉴 FluentFlyout 的 `decay = 0.8`）。
/// 2026-12-14 曾调到 0.88，但用户 2026-12-15 反馈「回落太黏、跟不上音乐」，
/// 调回 0.8（既有手感）。「卡/抽动」的根因是单频带瞬态尖峰，交由 pipeline 里的
/// `spatial_smooth_levels` 空间卷积抹平，不改 attack=1 的既有语义。
pub const DECAY: f32 = 0.8;

/// 衰减时间基的参考节拍：旧默认 20 Hz（50 ms/帧）。
///
/// 在这个节拍下每帧衰减系数恰为 [`DECAY`]；其它 `sample_hz`（5–30 Hz）按
/// 实际帧间隔 `dt` 做指数换算，保证「同样的回落手感」不随采样频率变快变慢。
pub const REFERENCE_SAMPLE_HZ: u8 = SPECTRUM_SAMPLE_HZ_DEFAULT;

/// 活动状态下超过这么久没有任何**新**样本，`analyze` 就认为音频已停止：
/// 不再拿环形缓冲里的旧数据重算 FFT，而是直接按时间基把平滑状态衰减到零。
///
/// 200 ms 足以吸收事件抖动（20 Hz 下是 4 帧），又不会让静音后的柱子长期挂住。
pub const STALE_SILENCE_TIMEOUT: Duration = Duration::from_millis(200);

/// 相对增益：开启后把「近期峰值」抬到最多这个 dBFS（-6 dB → 柱高 0.9）。
pub const RELATIVE_GAIN_TARGET_DB: f32 = -6.0;

/// 相对增益的最大提升量（dB）。再安静的信号也不无限抬高：
/// 低于 -48 dBFS 的曲目开始抬不满，低于门限（-66 dBFS）的内容完全不参与。
pub const RELATIVE_GAIN_MAX_BOOST_DB: f32 = 42.0;

/// 相对增益的启用门限（dBFS）：一帧内所有频段都低于它时当作静音——
/// 不更新参考峰值、不施加提升，避免把底噪放大成满屏柱子。
pub const RELATIVE_GAIN_GATE_DB: f32 = DB_FLOOR - 6.0;

/// 相对增益参考峰值的回落速度（dB/秒）。参考「快抬升、慢回落」：
/// 响度变大时立即跟上（增益立刻收小），安静下来时慢慢放开（约 5 秒回落 40 dB），
/// 避免两拍之间增益来回拉风箱。
pub const RELATIVE_GAIN_RELEASE_DB_PER_SEC: f32 = 8.0;

/// 平滑衰减到这个量以下就直接归零（只用于「陈旧无样本」分支，避免 0.8^n 尾巴悬挂）。
const STALE_SNAP_EPS: f32 = 0.002;

/// 把灵敏度百分比夹到 `[SPECTRUM_SENSITIVITY_MIN_PERCENT, SPECTRUM_SENSITIVITY_MAX_PERCENT]`。
pub fn clamp_sensitivity_percent(percent: u8) -> u8 {
    percent.clamp(SPECTRUM_SENSITIVITY_MIN_PERCENT, SPECTRUM_SENSITIVITY_MAX_PERCENT)
}

/// 把分析节拍夹到 `[SPECTRUM_SAMPLE_HZ_MIN, SPECTRUM_SAMPLE_HZ_MAX]`。
pub fn clamp_sample_hz(hz: u8) -> u8 {
    hz.clamp(SPECTRUM_SAMPLE_HZ_MIN, SPECTRUM_SAMPLE_HZ_MAX)
}

/// 采样节拍（Hz）→ 名义帧间隔。5 Hz = 200 ms，20 Hz = 50 ms，30 Hz ≈ 33.33 ms。
pub fn sample_interval(sample_hz: u8) -> Duration {
    let hz = clamp_sample_hz(sample_hz) as u64;
    Duration::from_nanos(1_000_000_000 / hz)
}

/// 灵敏度百分比 → 加到 dB 域的增益。
///
/// 100% = 0 dB（旧行为）；50% ≈ -6 dB；10% ≈ -20 dB；110% ≈ +0.83 dB；
/// 150% ≈ +3.52 dB。线性百分比换算成幅度增益后再转 dB，保证「100% 完全不变、
/// 越往左越安静、越往右越响（101–150% 为单调递增的正增益）」且不改变 0..1 的柱高语义。
pub fn sensitivity_gain_db(percent: u8) -> f32 {
    let p = clamp_sensitivity_percent(percent) as f32;
    // 以 100%（而不是上限）为 0 dB 基准：上限提到 150 后，101–150% 必须真实抬升。
    if p == 100.0 {
        return 0.0;
    }
    20.0 * (p / 100.0).log10()
}

/// 相对增益的参考状态更新（纯函数，便于钉死「快抬升慢回落」）：
/// `reference` 是当前参考峰值 dBFS（`None`/非有限 = 尚未建立），返回新的参考峰值。
/// 当前帧峰值高于参考 → 立即跟上；低于参考 → 每秒最多回落 `release_db_per_sec`。
pub fn track_reference_peak(reference: Option<f32>, frame_peak_db: f32, dt_secs: f32, release_db_per_sec: f32) -> f32 {
    if !frame_peak_db.is_finite() {
        return reference.filter(|r| r.is_finite()).unwrap_or(f32::NEG_INFINITY);
    }
    match reference.filter(|r| r.is_finite()) {
        None => frame_peak_db,
        Some(r) if frame_peak_db >= r => frame_peak_db,
        Some(r) => (r - release_db_per_sec * dt_secs.max(0.0)).max(frame_peak_db),
    }
}

/// 给定参考峰值 dBFS 时相对增益的抬升量（dB）。
/// 参考高于目标峰值时不压低（0 dB）；提升量夹在 `[0, RELATIVE_GAIN_MAX_BOOST_DB]`。
pub fn relative_boost_for_reference(reference_peak_db: f32) -> f32 {
    if !reference_peak_db.is_finite() {
        return 0.0;
    }
    (RELATIVE_GAIN_TARGET_DB - reference_peak_db).clamp(0.0, RELATIVE_GAIN_MAX_BOOST_DB)
}

/// 时间基衰减系数：一帧间隔 `dt` 后旧值应乘的系数。
///
/// `dt = 50 ms` → 恰为 [`DECAY`]（0.8）；`dt = 100 ms` → 0.64；与 `sample_hz` 无关。
/// 对 `dt` 做夹取（0.5 ms .. 10 s 的时间基范围），避免零间隔/极端停顿产生 NaN 或 `u32` 溢出。
pub fn decay_factor_for_dt(dt: Duration) -> f32 {
    let scale = time_scale(dt);
    if (scale - 1.0).abs() < 1e-4 {
        DECAY
    } else {
        DECAY.powf(scale)
    }
}

/// 一帧间隔 `dt` 对应的峰值保持帧数与每帧下落量（换算到与 20 Hz 相同的时间基）。
///
/// 20 Hz 下严格等于 `(PEAK_HOLD_FRAMES, PEAK_FALL_PER_FRAME)`（旧行为逐位不变）；
/// 30 Hz 下保持帧数变多、每帧下落变小；5 Hz 下保持帧数变少、每帧下落变大。
fn peak_layout_for_dt(dt: Duration) -> (u32, f32) {
    let scale = time_scale(dt);
    if (scale - 1.0).abs() < 1e-4 {
        (PEAK_HOLD_FRAMES, PEAK_FALL_PER_FRAME)
    } else {
        let hold = ((PEAK_HOLD_FRAMES as f32) / scale).round().max(0.0) as u32;
        (hold, PEAK_FALL_PER_FRAME * scale)
    }
}

/// `dt` 折算成 20 Hz 帧数（夹到 0.01..=200 帧，即 0.5 ms..=10 s）。
fn time_scale(dt: Duration) -> f32 {
    (dt.as_secs_f32() * REFERENCE_SAMPLE_HZ as f32).clamp(0.01, 200.0)
}

/// 分析器运行参数（从 [`SpectrumConfig`] 派生；与渲染无关）。
///
/// 默认值等于旧行为：灵敏度 100%、20 Hz、相对增益关闭。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnalyzerConfig {
    /// 灵敏度 10–150（夹取；100 = 旧观感 0 dB，101–150 抬升）。
    pub sensitivity_percent: u8,
    /// 分析/输出节拍 5–30 Hz（夹取）。
    pub sample_hz: u8,
    /// 相对增益（安静曲目自动抬升）。
    pub relative_gain: bool,
}

impl Default for AnalyzerConfig {
    fn default() -> Self {
        Self {
            sensitivity_percent: SPECTRUM_SENSITIVITY_DEFAULT_PERCENT,
            sample_hz: SPECTRUM_SAMPLE_HZ_DEFAULT,
            relative_gain: false,
        }
    }
}

impl AnalyzerConfig {
    /// 从界面/配置契约派生；只取本模块用到的三项。
    pub fn from_spectrum(config: &SpectrumConfig) -> Self {
        Self {
            sensitivity_percent: config.sensitivity_percent,
            sample_hz: config.sample_hz,
            relative_gain: config.relative_gain,
        }
        .clamped()
    }

    /// 把越界值夹回合法范围。
    pub fn clamped(self) -> Self {
        Self {
            sensitivity_percent: clamp_sensitivity_percent(self.sensitivity_percent),
            sample_hz: clamp_sample_hz(self.sample_hz),
            relative_gain: self.relative_gain,
        }
    }
}

/// 频谱柱的显示状态。
///
/// 与 `meowody_render::BarState` 字段一一对应（`meowody-audio` 不依赖 `meowody-render`，
/// 见 §8.1 的单向依赖约束），由 `meowody-app` 做一次转换。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bars {
    /// 柱数（已夹到 `9..=32`）。
    pub count: u32,
    /// 每根柱子的高度（0..1），只用前 `count` 个。
    pub levels: [f32; MAX_BANDS],
    /// 每根柱子的**峰值**（0..1，peak-hold 输出），只用前 `count` 个。
    ///
    /// 由 [`peak_hold_levels`] 维护，恒满足 `peaks[i] >= levels[i]` —— 即「峰值帽」。
    pub peaks: [f32; MAX_BANDS],
}

impl Default for Bars {
    fn default() -> Self {
        Self {
            count: BAND_COUNT_DEFAULT as u32,
            levels: [0.0; MAX_BANDS],
            peaks: [0.0; MAX_BANDS],
        }
    }
}

impl Bars {
    /// 全零（静音 / 无设备）。
    pub fn silent(count: usize) -> Self {
        Self {
            count: clamp_band_count(count) as u32,
            levels: [0.0; MAX_BANDS],
            peaks: [0.0; MAX_BANDS],
        }
    }

    /// 取第 `i` 根（越界返回 0，与 `meowody_render::BarState::level` 同口径）。
    pub fn level(&self, i: usize) -> f32 {
        self.levels.get(i).copied().unwrap_or(0.0)
    }

    /// 取第 `i` 根的峰值（越界返回 0）。
    pub fn peak(&self, i: usize) -> f32 {
        self.peaks.get(i).copied().unwrap_or(0.0)
    }

    /// 是否全零。
    pub fn is_silent(&self) -> bool {
        self.levels[..self.count as usize].iter().all(|&v| v == 0.0)
    }

    /// 是否还有**未落回**的峰值（settled 判定的另一半）。
    ///
    /// 峰值在下落途中时，频谱仍需继续出帧，否则帽的下落会被提前掐断、
    /// 变成「啪」地消失。柱高归零但峰值还在时，本函数返回 `true`。
    pub fn has_active_peaks(&self) -> bool {
        self.peaks[..self.count as usize].iter().any(|&v| v > 0.0)
    }
}

/// 频谱分析器。
///
/// 一次 `push` 一棵样本流，`analyze` 拿一帧柱子。**不是每来一个包就算一次** ——
/// 由调用方按 `sample_hz`（默认 20 Hz）节拍调用 `analyze`（或带真实间隔的
/// [`Analyzer::analyze_with_dt`]）。
///
/// 参数走 [`AnalyzerConfig`]（灵敏度 / 采样节拍 / 相对增益）；`Analyzer::new`
/// 建的仍是旧默认（100% / 20 Hz / 相对增益关），所以既有调用与旧测试输出不变。
///
/// **没有新样本时不会拿旧环形缓冲反复算同一帧**：累计超过
/// [`STALE_SILENCE_TIMEOUT`] 后 `analyze`/`analyze_with_dt` 改为按时间基推进衰减，
/// 静音后柱高与峰值会自动落到零（调用方继续调用即可持续产出衰减帧）。
pub struct Analyzer {
    /// 采样率（决定 FFT 尺寸与频率轴）。
    sample_rate: u32,
    /// FFT 尺寸（2 的幂，1024..=8192）。
    fft_size: usize,
    /// Blackman 窗（与 `fft_size` 等长）。
    window: Vec<f32>,
    /// 窗的相干增益 Σw（归一化分母）。
    window_sum: f32,
    /// 最近 `fft_size` 个单声道样本（环形，`write_pos` 指向下一个写入位置）。
    ring: Vec<f32>,
    /// 环形缓冲的写入位置。
    write_pos: usize,
    /// 已写入的样本数（< `fft_size` 时说明还没攒够一窗）。
    filled: usize,
    /// realfft 的正变换计划。
    plan: std::sync::Arc<dyn realfft::RealToComplex<f32>>,
    /// 实数输入缓冲（长度 `fft_size`）。
    fft_in: Vec<f32>,
    /// 复数输出缓冲（长度 `fft_size / 2 + 1`）。
    fft_out: Vec<Complex32>,
    /// 频段数（已夹取）。
    count: usize,
    /// 频段边界（`count + 1` 个）。
    edges: Vec<f32>,
    /// 每个频段对应的 bin 上界下标（`count` 个，含）。
    band_bin_hi: Vec<usize>,
    /// 上一次的平滑结果。
    smoothed: Vec<f32>,
    /// 每根柱子的峰值（peak-hold 输出，与 `smoothed` 同长）。
    peaks: Vec<f32>,
    /// 每根柱子峰值的剩余保持帧数。
    peak_holds: Vec<u32>,
    /// 灵敏度（10..=150）。
    sensitivity_percent: u8,
    /// 分析节拍（5..=30 Hz）。
    sample_hz: u8,
    /// 相对增益开关。
    relative_gain: bool,
    /// 相对增益参考峰值 dBFS（`NEG_INFINITY` = 尚未建立）。
    ref_peak_db: f32,
    /// 最近一帧实际施加的相对增益（dB；0 = 未抬升，诊断/测试用）。
    relative_boost_db: f32,
    /// 自上次真正参与 FFT 以来，没有新样本的累计时长。
    stale_for: Duration,
    /// 累计喂入的样本数（判断「自上次 analyze 后有没有新样本」）。
    fed_total: u64,
    /// 上一次真正计算 FFT 时已经消费到的 `fed_total`。
    analyzed_fed: u64,
    /// 已分析帧数（诊断用）。
    frames: u64,
}

impl std::fmt::Debug for Analyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Analyzer")
            .field("sample_rate", &self.sample_rate)
            .field("fft_size", &self.fft_size)
            .field("count", &self.count)
            .field("frames", &self.frames)
            .finish_non_exhaustive()
    }
}

impl Analyzer {
    /// 按采样率与柱数建一个分析器。
    ///
    /// `sample_rate == 0` 时用 48000 兜底（设备刚拔掉时的瞬时状态，不能 panic）。
    pub fn new(sample_rate: u32, band_count: usize) -> Self {
        let sample_rate = if sample_rate == 0 { 48_000 } else { sample_rate };
        let fft_size = fft_size_for(sample_rate);
        let window = blackman_window(fft_size);
        let window_sum: f32 = window.iter().sum();
        let count = clamp_band_count(band_count);
        let edges = band_edges(count);

        let mut planner = RealFftPlanner::<f32>::new();
        let plan = planner.plan_fft_forward(fft_size);
        let fft_out = plan.make_output_vec();

        let bin_hz = sample_rate as f32 / fft_size as f32;
        // 每个频段覆盖到哪个 bin（含）。至少 1 个 bin，避免低段落空。
        let band_bin_hi: Vec<usize> = (0..count)
            .map(|k| {
                let hi_hz = edges[k + 1];
                let hi_bin = (hi_hz / bin_hz).floor() as usize;
                hi_bin.min(fft_size / 2)
            })
            .collect();

        Self {
            sample_rate,
            fft_size,
            window,
            window_sum,
            ring: vec![0.0; fft_size],
            write_pos: 0,
            filled: 0,
            plan,
            fft_in: vec![0.0; fft_size],
            fft_out,
            count,
            edges,
            band_bin_hi,
            smoothed: vec![0.0; count],
            peaks: vec![0.0; count],
            peak_holds: vec![0u32; count],
            sensitivity_percent: SPECTRUM_SENSITIVITY_DEFAULT_PERCENT,
            sample_hz: SPECTRUM_SAMPLE_HZ_DEFAULT,
            relative_gain: false,
            ref_peak_db: f32::NEG_INFINITY,
            relative_boost_db: 0.0,
            stale_for: Duration::ZERO,
            fed_total: 0,
            analyzed_fed: 0,
            frames: 0,
        }
    }

    /// 带参数建一个分析器（等价于 `Analyzer::new` 后再 `set_config`）。
    pub fn new_with_config(sample_rate: u32, band_count: usize, config: AnalyzerConfig) -> Self {
        let mut analyzer = Self::new(sample_rate, band_count);
        analyzer.set_config(config);
        analyzer
    }

    /// 采样率。
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// FFT 尺寸（AC-NF5.1 的诊断项之一）。
    pub fn fft_size(&self) -> usize {
        self.fft_size
    }

    /// 柱数。
    pub fn band_count(&self) -> usize {
        self.count
    }

    /// 已分析帧数。
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// 频段边界（`count + 1` 个，Hz）。
    pub fn edges(&self) -> &[f32] {
        &self.edges
    }

    /// 当前分析参数。
    pub fn config(&self) -> AnalyzerConfig {
        AnalyzerConfig {
            sensitivity_percent: self.sensitivity_percent,
            sample_hz: self.sample_hz,
            relative_gain: self.relative_gain,
        }
    }

    /// 灵敏度百分比（10..=150）。
    pub fn sensitivity_percent(&self) -> u8 {
        self.sensitivity_percent
    }

    /// 分析节拍（5..=30 Hz）。
    pub fn sample_hz(&self) -> u8 {
        self.sample_hz
    }

    /// 相对增益是否开启。
    pub fn relative_gain(&self) -> bool {
        self.relative_gain
    }

    /// 最近一帧实际施加的相对增益（dB）。
    pub fn relative_boost_db(&self) -> f32 {
        self.relative_boost_db
    }

    /// 当前节拍对应的名义帧间隔。
    pub fn nominal_interval(&self) -> Duration {
        sample_interval(self.sample_hz)
    }

    /// 一次性应用分析参数（热更新）。越界值自动夹取。
    ///
    /// 切换相对增益开关时清空参考峰值与当前增益，下一次 `analyze` 重新锚定；
    /// 只改灵敏度或节拍时保留参考峰值（避免调整过程中柱高跳变）。
    pub fn set_config(&mut self, config: AnalyzerConfig) {
        let cfg = config.clamped();
        let relative_changed = cfg.relative_gain != self.relative_gain;
        self.sensitivity_percent = cfg.sensitivity_percent;
        self.sample_hz = cfg.sample_hz;
        self.relative_gain = cfg.relative_gain;
        if relative_changed {
            self.ref_peak_db = f32::NEG_INFINITY;
            self.relative_boost_db = 0.0;
        }
    }

    /// 设置灵敏度百分比（夹到 10..=150；100 = 0 dB 旧观感，101–150 逐步抬升）。
    pub fn set_sensitivity_percent(&mut self, percent: u8) {
        self.sensitivity_percent = clamp_sensitivity_percent(percent);
    }

    /// 设置分析节拍（夹到 5..=30 Hz）。
    pub fn set_sample_hz(&mut self, sample_hz: u8) {
        self.sample_hz = clamp_sample_hz(sample_hz);
    }

    /// 开关相对增益（切换时重置参考峰值）。
    pub fn set_relative_gain(&mut self, enabled: bool) {
        if enabled != self.relative_gain {
            self.relative_gain = enabled;
            self.ref_peak_db = f32::NEG_INFINITY;
            self.relative_boost_db = 0.0;
        }
    }

    /// 喂入单声道样本（可能很多个，也可能 0 个）。
    ///
    /// 环形缓冲满了就覆盖最旧的样本 —— 采集永远不等待分析。
    pub fn push(&mut self, mono: &[f32]) {
        for &s in mono {
            self.ring[self.write_pos] = if s.is_finite() { s } else { 0.0 };
            self.write_pos = (self.write_pos + 1) % self.fft_size;
            if self.filled < self.fft_size {
                self.filled += 1;
            }
        }
        self.fed_total = self.fed_total.wrapping_add(mono.len() as u64);
    }

    /// 重置内部状态（换设备 / 恢复后调用，避免拿旧数据算出一帧假波形）。
    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.write_pos = 0;
        self.filled = 0;
        self.smoothed.fill(0.0);
        self.peaks.fill(0.0);
        self.peak_holds.fill(0);
        self.ref_peak_db = f32::NEG_INFINITY;
        self.relative_boost_db = 0.0;
        self.stale_for = Duration::ZERO;
        self.fed_total = 0;
        self.analyzed_fed = 0;
    }

    /// 换柱数（设置变更时调用）。
    ///
    /// 不重建 FFT；只重算边界与 bin 映射，并把平滑状态缩放到新长度。
    pub fn set_band_count(&mut self, band_count: usize) {
        let count = clamp_band_count(band_count);
        if count == self.count {
            return;
        }
        self.count = count;
        self.edges = band_edges(count);
        let bin_hz = self.sample_rate as f32 / self.fft_size as f32;
        self.band_bin_hi = (0..count)
            .map(|k| (self.edges[k + 1] / bin_hz).floor() as usize)
            .map(|b| b.min(self.fft_size / 2))
            .collect();
        self.smoothed.resize(count, 0.0);
        self.peaks.resize(count, 0.0);
        self.peak_holds.resize(count, 0);
        // 频段映射变了：参考峰值/提升量重新锚定，避免拿旧频段的峰值错误抬升。
        self.ref_peak_db = f32::NEG_INFINITY;
        self.relative_boost_db = 0.0;
    }

    /// 算一帧柱子（按当前 `sample_hz` 的名义帧间隔推进）。
    ///
    /// 还没攒够一窗时返回**当前平滑状态**（不是全零）——
    /// 否则启动瞬间会闪一下黑，随后才亮起来。
    pub fn analyze(&mut self) -> Bars {
        let dt = self.nominal_interval();
        self.analyze_with_dt(dt)
    }

    /// 按真实帧间隔 `dt` 算一帧柱子。
    ///
    /// 旧 [`Analyzer::analyze`] 等价于 `analyze_with_dt(nominal_interval())`。
    /// 采集线程应传入真实流逝时间：5–30 Hz 任意节拍下的回落速度与真实时间成比例；
    /// `dt = 50 ms` 时衰减系数恰为 [`DECAY`]，与旧默认完全一致。
    ///
    /// 没有新样本时：
    /// - 还没出过第一帧 → 返回当前（零）状态；
    /// - 陈旧累计 ≤ [`STALE_SILENCE_TIMEOUT`] → 保持当前状态（吸收抖动）；
    /// - 超过后 → **不重算环形缓冲里的旧音频**，直接按时间基衰减平滑与峰值到零。
    pub fn analyze_with_dt(&mut self, dt: Duration) -> Bars {
        if !self.has_fresh_window() {
            return self.analyze_stale(dt);
        }
        self.stale_for = Duration::ZERO;
        self.analyzed_fed = self.fed_total;

        // 1) 按时间顺序把环形缓冲摊平成 fft_in（最旧 → 最新）
        let n = self.fft_size;
        let start = self.write_pos; // write_pos 指向最旧的元素
        for i in 0..n {
            self.fft_in[i] = self.ring[(start + i) % n];
        }
        // 2) Blackman 窗
        let target = &mut self.fft_in;
        for (s, w) in target.iter_mut().zip(self.window.iter()) {
            *s *= *w;
        }
        // 3) 正变换（就地复用输出缓冲，避免每帧分配）
        if self.plan.process(&mut self.fft_in, &mut self.fft_out).is_err() {
            // 只有在缓冲长度不匹配时才会失败——那是构造期就错了，这里兜底不 panic。
            return self.snapshot();
        }
        // 4) 每个频段取 bin 上界以内的**最大**幅度（保留 dB 值，便于叠加增益）
        //
        // 用固定长度栈数组而不是每帧 `vec!`：20–30 Hz 下缓冲分配也是可省的。
        let count = self.count;
        let spec_len = self.fft_out.len();
        let mut raw_db = [f32::NEG_INFINITY; MAX_BANDS];
        let mut frame_peak_db = f32::NEG_INFINITY;
        // 灵敏度在 dB 域先叠加；relative_gain 的参考峰值必须基于叠加后的峰值统计，
        // 否则 sensitivity=10 时满幅输入被误判为已达参考 → boost=0 → 整体被压掉 20 dB。
        let sens_gain_db = sensitivity_gain_db(self.sensitivity_percent);
        let mut lo_bin = 0usize;
        for k in 0..count {
            let hi_bin = self.band_bin_hi[k].max(lo_bin);
            // M-06：倾斜补偿取频段**中心频率**（几何平均），而不是下边缘。
            // 原先 `f = edges[k]`，最低频带（45 Hz 起）补偿为 −13.4 dB，
            // 而设计意图是在中心频率处 −11.5 dB 左右——低频视觉能量系统性偏低。
            // 每个频段算一次（与段内 bin 无关），不再放进 bin 循环。
            let tilt_db = tilt_gain_db(band_center_hz(&self.edges, k).max(1.0));
            // 从 -inf 起算：0 dB 是上限，若所有 bin 都低于 0 dB（绝大多数情况），
            // 用 0.0 起算会让整段恒等于满刻度（这正是第一版单测抓到的缺陷）。
            let mut peak = f32::NEG_INFINITY;
            // 频段聚合用 max：低频段只有 2–3 个 bin，
            // 均值会把窄带强音平均成 1/3。
            for b in lo_bin..=hi_bin.min(spec_len - 1) {
                let mag = self.fft_out[b].norm();
                let norm = normalized_magnitude(mag, self.window_sum, b, spec_len);
                let db = amplitude_to_db(norm);
                let tilted = db + tilt_db;
                if tilted > peak {
                    peak = tilted;
                }
            }
            raw_db[k] = peak;
            let ref_peak = if self.relative_gain { peak + sens_gain_db } else { peak };
            if ref_peak > frame_peak_db {
                frame_peak_db = ref_peak;
            }
            lo_bin = hi_bin.saturating_add(1);
            if lo_bin >= spec_len {
                lo_bin = spec_len - 1;
            }
        }
        // 5) 灵敏度与相对增益（都在 dB 域叠加；100% + 关闭时两项都是 0 dB）
        let boost_db = self.update_relative_boost(frame_peak_db, dt);
        let mut raw = [0.0f32; MAX_BANDS];
        for k in 0..count {
            let db = raw_db[k];
            raw[k] = if db.is_finite() {
                level_from_db(db + sens_gain_db + boost_db)
            } else {
                0.0
            };
        }

        // 6) 时间基平滑（上升立即 / 下降按 `decay_factor_for_dt(dt)` 回落）
        let decay = decay_factor_for_dt(dt);
        smooth_levels(&mut self.smoothed, &raw[..count], count, decay);
        // 7) 峰值帽（peak-hold：上升立即跟随，保持时间与下落速度同按时间基换算）
        //    空间去毛刺在渲染层 draw_bars_area 的采样序列上做——不改这里 0..1 的物理电平语义。
        let (hold_frames, fall_per_frame) = peak_layout_for_dt(dt);
        peak_hold_levels(
            &mut self.peaks,
            &mut self.peak_holds,
            &self.smoothed,
            count,
            hold_frames,
            fall_per_frame,
        );
        self.frames = self.frames.wrapping_add(1);
        self.snapshot()
    }

    /// 环形缓冲里是否有一窗「自上次 FFT 后新喂入」的样本。
    fn has_fresh_window(&self) -> bool {
        self.filled >= self.fft_size && self.fed_total > self.analyzed_fed
    }

    /// 没有新样本时的推进：先保持，超过 [`STALE_SILENCE_TIMEOUT`] 后按时间基衰减到零。
    fn analyze_stale(&mut self, dt: Duration) -> Bars {
        // 还没出过第一帧（或刚 reset）：返回当前（零）状态，不推进衰减——
        // 与旧行为一致：启动瞬间不该闪黑，重置后也不该留任何残影。
        if self.analyzed_fed == 0 {
            return self.snapshot();
        }
        self.stale_for = self.stale_for.saturating_add(dt);
        if self.stale_for <= STALE_SILENCE_TIMEOUT {
            return self.snapshot();
        }
        // 环形缓冲里是早已过期的音频：不再重算 FFT，直接对平滑状态做时间基衰减。
        let decay = decay_factor_for_dt(dt);
        for v in self.smoothed.iter_mut() {
            *v *= decay;
            if *v < STALE_SNAP_EPS {
                *v = 0.0;
            }
        }
        // 静音后下一次出声重新按峰值锚定相对增益。
        self.relative_boost_db = 0.0;
        self.ref_peak_db = f32::NEG_INFINITY;
        let (hold_frames, fall_per_frame) = peak_layout_for_dt(dt);
        peak_hold_levels(
            &mut self.peaks,
            &mut self.peak_holds,
            &self.smoothed,
            self.count,
            hold_frames,
            fall_per_frame,
        );
        self.frames = self.frames.wrapping_add(1);
        self.snapshot()
    }

    /// 更新相对增益的参考峰值并返回本帧应叠加的 boost（dB）。关闭时恒为 0。
    fn update_relative_boost(&mut self, frame_peak_db: f32, dt: Duration) -> f32 {
        if !self.relative_gain {
            self.relative_boost_db = 0.0;
            return 0.0;
        }
        // 近静音帧：不参与参考，也不抬升（否则底噪会被放大成柱子）；
        // 同时重新锚定，下一段音频/下一首歌按自己的峰值起算。
        if !frame_peak_db.is_finite() || frame_peak_db < RELATIVE_GAIN_GATE_DB {
            self.ref_peak_db = f32::NEG_INFINITY;
            self.relative_boost_db = 0.0;
            return 0.0;
        }
        let reference = self.ref_peak_db.is_finite().then_some(self.ref_peak_db);
        let next = track_reference_peak(
            reference,
            frame_peak_db,
            dt.as_secs_f32(),
            RELATIVE_GAIN_RELEASE_DB_PER_SEC,
        );
        self.ref_peak_db = next;
        let boost = relative_boost_for_reference(next);
        self.relative_boost_db = boost;
        boost
    }

    /// 用当前平滑状态打包成 [`Bars`]。
    fn snapshot(&self) -> Bars {
        let mut levels = [0.0f32; MAX_BANDS];
        for (i, &v) in self.smoothed.iter().take(MAX_BANDS).enumerate() {
            levels[i] = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        }
        let mut peaks = [0.0f32; MAX_BANDS];
        for (i, &v) in self.peaks.iter().take(MAX_BANDS).enumerate() {
            peaks[i] = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        }
        Bars {
            count: self.count as u32,
            levels,
            peaks,
        }
    }

    /// 静音快照（设备消失 / 隐藏时用）。
    pub fn silent(&self) -> Bars {
        Bars::silent(self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M-06 回归：倾斜补偿必须按频段**中心频率**计算。
    ///
    /// 原先在 bin 循环里取 `edges[k]`（下边缘），最低频带的补偿比设计意图
    /// 更负，低频视觉能量系统性偏低（审计：约 45 Hz 处 −13.4 dB，设计意图
    /// 在中心频率处约 −11.5 dB）。
    #[test]
    fn tilt_compensation_uses_band_center() {
        let edges = band_edges(BAND_COUNT_DEFAULT);
        let edge0 = edges[0];
        let center0 = band_center_hz(&edges, 0);
        // 中心频率必须落在频段内且高于下边缘。
        assert!(center0 > edge0 && center0 < edges[1], "中心频率应落在第一频段内");
        // 14 频带：45→69.6 Hz，中心 ≈56 Hz，补偿差 = 3·log2(中心/下边缘) > 0
        // （数值由常量推导，不写死）。
        let expected_diff = tilt_gain_db(center0) - tilt_gain_db(edge0);
        assert!(
            expected_diff > 0.5,
            "最低频带的补偿差应显著大于 0，实际 {expected_diff}"
        );
        // 接线锁：bin 循环必须用频段中心的补偿，不得再按下边缘逐 bin 计算。
        let src = include_str!("analyze.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        assert!(
            prod.contains("tilt_gain_db(band_center_hz(&self.edges, k)"),
            "倾斜补偿必须取 band_center_hz（M-06）"
        );
        assert!(
            !prod.contains("let tilted = db + tilt_gain_db(f)"),
            "不得再在 bin 循环里按下边缘计算补偿（M-06）"
        );
    }

    /// 造一个满幅正弦（用于固定输入的钉死测试）。
    fn sine(freq: f32, sample_rate: f32, n: usize, amp: f32) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (std::f32::consts::TAU * freq * i as f32 / sample_rate).sin())
            .collect()
    }

    /// 找最高柱的下标。
    fn argmax(b: &Bars) -> usize {
        let mut best = 0;
        let mut bi = 0.0f32;
        for (i, &v) in b.levels.iter().enumerate().take(b.count as usize) {
            if v > bi {
                bi = v;
                best = i;
            }
        }
        best
    }

    // ---- 构造 ----

    #[test]
    fn analyzer_uses_spec_fft_sizes() {
        assert_eq!(Analyzer::new(44_100, 14).fft_size(), 2048);
        assert_eq!(Analyzer::new(48_000, 14).fft_size(), 2048);
        assert_eq!(Analyzer::new(96_000, 14).fft_size(), 4096);
        assert_eq!(Analyzer::new(8_000, 14).fft_size(), 1024);
        assert_eq!(Analyzer::new(384_000, 14).fft_size(), 8192);
    }

    #[test]
    fn analyzer_clamps_band_count() {
        assert_eq!(Analyzer::new(48000, 0).band_count(), 9);
        assert_eq!(Analyzer::new(48000, 8).band_count(), 9);
        assert_eq!(Analyzer::new(48000, 14).band_count(), 14);
        assert_eq!(Analyzer::new(48000, 33).band_count(), 32);
    }

    #[test]
    fn analyzer_handles_zero_sample_rate() {
        let a = Analyzer::new(0, 14);
        assert_eq!(a.sample_rate(), 48_000, "0 采样率应兜底到 48000");
    }

    // ---- 静音 ----

    /// 全零输入 → 全零柱，不 NaN、不 panic（任务书点名要求）。
    #[test]
    fn silence_yields_zero_bars_without_nan() {
        for (sr, count) in [(44_100u32, 14usize), (48_000, 9), (96_000, 32)] {
            let mut a = Analyzer::new(sr, count);
            // 喂满两窗的零
            a.push(&vec![0.0f32; a.fft_size() * 2]);
            let b = a.analyze();
            assert_eq!(b.count, count as u32);
            for (i, &v) in b.levels.iter().enumerate().take(count) {
                assert_eq!(v, 0.0, "sr={sr} 静音第 {i} 根应为 0，实际 {v}");
                assert!(!v.is_nan());
            }
            assert!(b.is_silent());
        }
    }

    /// 还没攒够一窗时不能 panic，也不能给出 NaN。
    #[test]
    fn short_input_returns_finite_state() {
        let mut a = Analyzer::new(48000, 14);
        a.push(&[0.5, -0.5, 0.1]);
        let b = a.analyze();
        assert!(b.levels.iter().all(|v| v.is_finite()));
    }

    // ---- 固定输入 → 固定输出（钉死数值）----

    /// 1 kHz 满幅正弦：能量应集中在覆盖 1 kHz 的那一段。
    ///
    /// 这是「固定输入 → 固定输出」的核心用例。14 段等比时 1 kHz 落在哪一段由边界决定，
    /// 这里不写死下标（边界改变会让断言无意义），而是断言「投到正确的频率区间」。
    #[test]
    fn full_scale_1khz_sine_lands_in_the_band_covering_1khz() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        let sig = sine(1000.0, sr as f32, a.fft_size() * 4, 1.0);
        a.push(&sig);
        let b = a.analyze();

        // 找到包含 1 kHz 的段
        let want = a
            .edges()
            .windows(2)
            .position(|w| w[0] <= 1000.0 && 1000.0 < w[1])
            .expect("1 kHz 必须落在某个频段里");

        assert_eq!(
            argmax(&b),
            want,
            "峰值应落在覆盖 1 kHz 的段 {want}，实际 {}",
            argmax(&b)
        );
        assert!(
            b.levels[want] > 0.9,
            "满幅正弦的峰值段应接近 1.0，实际 {}",
            b.levels[want]
        );
        // 对侧的高频段应该接近 0（Blackman 的旁瓣压得住）。
        let far = b.count as usize - 1;
        assert!(
            b.levels[far] < 0.2,
            "20 kHz 段不该被 1 kHz 的旁瓣点亮，实际 {}",
            b.levels[far]
        );
    }

    /// 幅度减半 → 峰值段下降约 6 dB（0.8997），而不是减半到 0.5。
    #[test]
    fn half_amplitude_is_minus_6db() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        let sig = sine(1000.0, sr as f32, a.fft_size() * 4, 0.5);
        a.push(&sig);
        let b = a.analyze();
        let want = a
            .edges()
            .windows(2)
            .position(|w| w[0] <= 1000.0 && 1000.0 < w[1])
            .unwrap();
        // 半幅 = -6.0206 dB ⇒ (60-6.0206)/60 = 0.89966
        assert!(
            (b.levels[want] - 0.899_66).abs() < 0.02,
            "半幅正弦的段应约 0.8997（即 -6 dB，不是 0.5），实际 {}",
            b.levels[want]
        );
    }

    /// 同样的输入跑两次 → 完全相同（确定性）。
    #[test]
    fn analysis_is_deterministic() {
        let sig = sine(440.0, 48_000.0, 8192, 0.7);
        let mut a1 = Analyzer::new(48000, 14);
        let mut a2 = Analyzer::new(48000, 14);
        a1.push(&sig);
        a2.push(&sig);
        let b1 = a1.analyze();
        let b2 = a2.analyze();
        assert_eq!(b1, b2, "相同输入必须得到完全相同的结果");
    }

    /// 频段顺序必须与频率一致：低频正弦点在低频段，高频正弦点在高频段。
    #[test]
    fn band_order_follows_frequency() {
        let sr = 48_000u32;
        let mut low = Analyzer::new(sr, 14);
        let mut high = Analyzer::new(sr, 14);
        // 100 Hz（第 0..2 段）与 10 kHz（靠后的段）
        low.push(&sine(100.0, sr as f32, low.fft_size() * 4, 1.0));
        high.push(&sine(10_000.0, sr as f32, high.fft_size() * 4, 1.0));
        let bl = low.analyze();
        let bh = high.analyze();
        assert!(argmax(&bl) < 3, "100 Hz 应落在前几段，实际 {}", argmax(&bl));
        assert!(argmax(&bh) > 10, "10 kHz 应落在后几段，实际 {}", argmax(&bh));
    }

    /// 白噪声应该让多根柱子都亮起来（不是只有一根）。
    #[test]
    fn broadband_noise_lights_multiple_bars() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        // 简单的 LCG 伪随机，避免引 rand
        let mut seed = 0x1234_5678u32;
        let n = a.fft_size() * 4;
        let sig: Vec<f32> = (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as f32 / u32::MAX as f32 - 0.5) * 0.5
            })
            .collect();
        a.push(&sig);
        let b = a.analyze();
        let lit = (0..b.count as usize).filter(|&i| b.levels[i] > 0.2).count();
        assert!(lit >= 8, "白噪声应点亮至少 8 根柱子，实际 {lit}");
    }

    // ---- 平滑 ----

    /// 输入突然归零后，柱子必须**逐帧回落**而不是立刻消失。
    #[test]
    fn bars_decay_after_input_stops() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        a.push(&sine(1000.0, sr as f32, a.fft_size() * 4, 1.0));
        let first = a.analyze();
        let peak_idx = argmax(&first);
        let peak0 = first.levels[peak_idx];
        assert!(peak0 > 0.9);

        // 再喂一窗零
        a.push(&vec![0.0f32; a.fft_size()]);
        let second = a.analyze();
        let peak1 = second.levels[peak_idx];
        assert!(peak1 < peak0, "停顿后必须回落");
        assert!(
            peak1 > 0.5 * peak0,
            "但只回落到约 0.8 倍，不能一步归零：{peak1} vs {peak0}"
        );
    }

    /// 回落系数锁定为 0.8（用户 2026-12-15 反馈 0.88 太黏，调回原值）。
    /// 喂满幅后喂零一帧，peak 应精确回落到 `DECAY` 倍（上升立即、下降按系数）。
    /// 把 `DECAY` 改回 0.88 ⇒ 比值变 0.88 ⇒ 红。
    #[test]
    fn decay_ratio_is_locked_at_08() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        a.push(&sine(1000.0, sr as f32, a.fft_size() * 4, 1.0));
        let first = a.analyze();
        let idx = argmax(&first);
        let peak0 = first.levels[idx];
        assert!(peak0 > 0.9, "首帧应接近满幅：{peak0}");

        a.push(&vec![0.0f32; a.fft_size()]);
        let second = a.analyze();
        let ratio = second.levels[idx] / peak0;
        assert!(
            (ratio - 0.8).abs() < 0.02,
            "回落比值应≈0.8（设计值），实际 {ratio}（若改成 0.88 会是 0.88）"
        );
    }

    /// `reset` 之后必须是全零状态。
    #[test]
    fn reset_clears_state() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        a.push(&sine(1000.0, sr as f32, a.fft_size() * 4, 1.0));
        let b = a.analyze();
        assert!(!b.is_silent());
        a.reset();
        let b = a.analyze();
        assert!(b.is_silent(), "reset 后必须静音");
    }

    // ---- 柱数切换 ----

    #[test]
    fn set_band_count_rebuilds_mapping() {
        let mut a = Analyzer::new(48000, 14);
        assert_eq!(a.band_count(), 14);
        a.set_band_count(9);
        assert_eq!(a.band_count(), 9);
        assert_eq!(a.edges().len(), 10);
        a.set_band_count(1000);
        assert_eq!(a.band_count(), 32);
        // 切换后分析仍能跑
        a.push(&vec![0.1f32; a.fft_size()]);
        let b = a.analyze();
        assert_eq!(b.count, 32);
        assert!(b.levels.iter().all(|v| v.is_finite()));
    }

    // ---- Bars 本身 ----

    #[test]
    fn bars_default_is_14_bands() {
        let b = Bars::default();
        assert_eq!(b.count, 14);
        assert!(b.is_silent());
        assert_eq!(b.level(0), 0.0);
        assert_eq!(b.level(999), 0.0, "越界取 0，不 panic");
    }

    #[test]
    fn bars_silent_clamps_count() {
        assert_eq!(Bars::silent(0).count, 9);
        assert_eq!(Bars::silent(33).count, 32);
    }

    /// 满幅正弦在多个 FFT 尺寸下都必须给出接近 1.0 的峰值
    /// （证明归一化与 FFT 尺寸无关）。
    #[test]
    fn peak_level_is_fft_size_independent() {
        let mut peaks = Vec::new();
        for sr in [8_000u32, 44_100, 48_000, 96_000] {
            let mut a = Analyzer::new(sr, 14);
            // 用 1 kHz（在所有采样率下都远低于 Nyquist）
            a.push(&sine(1000.0, sr as f32, a.fft_size() * 4, 1.0));
            let b = a.analyze();
            peaks.push((sr, b.levels[argmax(&b)]));
        }
        for (sr, p) in peaks {
            assert!(p > 0.85 && p <= 1.0, "sr={sr} 的满幅峰值 {p} 应接近 1.0");
        }
    }

    // ---- 峰值帽（peak hold）----

    /// 峰值必须**不低于**当前柱电平，且攻击后 `has_active_peaks()` 为真。
    #[test]
    fn bars_peak_tracks_level_and_is_active() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        a.push(&sine(1000.0, sr as f32, a.fft_size() * 4, 1.0));
        let b = a.analyze();
        let idx = argmax(&b);
        for i in 0..b.count as usize {
            assert!(
                b.peaks[i] >= b.levels[i] - 1e-6,
                "第 {i} 根峰值 {} 不应低于电平 {}",
                b.peaks[i],
                b.levels[i]
            );
        }
        assert!(b.has_active_peaks(), "有声时必须有活跃峰值");
        assert!(b.peak(idx) > 0.9, "攻击应立即到达满幅");
    }

    /// 输入停止后：峰值先保持 9 帧不回落，再每帧降 0.04。
    #[test]
    fn bars_peak_holds_then_decays_after_input_stops() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        a.push(&sine(1000.0, sr as f32, a.fft_size() * 4, 1.0));
        let b0 = a.analyze();
        let idx = argmax(&b0);
        let peak0 = b0.peaks[idx];
        assert!(peak0 > 0.9);

        // 喂零，走完 9 帧保持期：峰值必须不动。
        for i in 0..9 {
            a.push(&vec![0.0f32; a.fft_size()]);
            let b = a.analyze();
            assert!(
                b.peaks[idx] >= peak0 - 1e-6,
                "第 {i} 帧保持期内峰值应不动，实际 {}",
                b.peaks[idx]
            );
        }

        // 再喂若干零：峰值按 0.04/帧 回落，且不能降到低于当前电平。
        let mut prev = peak0;
        for i in 0..5 {
            a.push(&vec![0.0f32; a.fft_size()]);
            let b = a.analyze();
            let p = b.peaks[idx];
            assert!(p <= prev + 1e-6, "第 {i} 帧回落期峰值应下降");
            assert!(p >= b.levels[idx], "峰值不得低于当前电平");
            prev = p;
        }
        assert!(prev < peak0, "回落期结束后峰值必须明显下降");
    }

    /// `reset` 必须清掉峰值（否则换曲后旧帽会残留）。
    #[test]
    fn reset_clears_peaks() {
        let sr = 48_000u32;
        let mut a = Analyzer::new(sr, 14);
        a.push(&sine(1000.0, sr as f32, a.fft_size() * 4, 1.0));
        let b = a.analyze();
        assert!(b.has_active_peaks());
        a.reset();
        let b = a.analyze();
        assert!(!b.has_active_peaks(), "reset 后峰值必须归零");
    }

    /// `set_band_count` 改变柱数后，峰值数组必须随柱数重建。
    #[test]
    fn set_band_count_resizes_peaks() {
        let mut a = Analyzer::new(48_000, 14);
        a.push(&sine(1000.0, 48_000.0, a.fft_size() * 4, 1.0));
        assert!(a.analyze().has_active_peaks());
        a.set_band_count(9);
        a.push(&vec![0.0f32; a.fft_size()]);
        let b = a.analyze();
        assert_eq!(b.count, 9);
        assert!(b.peaks.iter().all(|v| v.is_finite()), "重建后峰值必须有效");
        // 静音后峰值也该归零（重置过的柱没有新攻击）。
        assert!(b.peaks.iter().all(|v| *v <= 1.0));
    }

    // ---- 批次 2：灵敏度 / 采样频率 / 相对增益 / 时间基 / 陈旧静音 ----

    fn peak_of(b: &Bars) -> f32 {
        b.levels[..b.count as usize].iter().copied().fold(0.0f32, f32::max)
    }

    /// 灵敏度夹到 10–150；dB 增益单调、100% 严格 0 dB、101–150% 为正增益。
    #[test]
    fn sensitivity_is_clamped_and_gain_is_monotonic() {
        assert_eq!(clamp_sensitivity_percent(0), 10);
        assert_eq!(clamp_sensitivity_percent(9), 10);
        assert_eq!(clamp_sensitivity_percent(10), 10);
        assert_eq!(clamp_sensitivity_percent(55), 55);
        assert_eq!(clamp_sensitivity_percent(100), 100);
        assert_eq!(clamp_sensitivity_percent(101), 101, "101% 在 10–150 范围内应被接受");
        assert_eq!(clamp_sensitivity_percent(149), 149);
        assert_eq!(clamp_sensitivity_percent(150), 150, "150% 是新的合法上限");
        assert_eq!(clamp_sensitivity_percent(151), 150, "151% 应夹到 150");
        assert_eq!(clamp_sensitivity_percent(255), 150, "更大越界值应夹到 150");

        assert_eq!(sensitivity_gain_db(100), 0.0, "100% 必须严格 0 dB、逐位保持旧观感");
        assert!((sensitivity_gain_db(50) - (-6.0206)).abs() < 0.01);
        assert!((sensitivity_gain_db(10) - (-20.0)).abs() < 0.01);
        // 101–150%：真实的正增益，不再是 0 dB。
        for p in [101u8, 110, 120, 130, 140, 150] {
            assert!(sensitivity_gain_db(p) > 0.0, "灵敏度 {p}% 必须产生正增益");
        }
        assert!((sensitivity_gain_db(150) - 3.5218).abs() < 0.01, "150% ≈ +3.52 dB");
        // 越界值按夹取后的 150% 计算。
        assert_eq!(sensitivity_gain_db(151), sensitivity_gain_db(150));
        assert_eq!(sensitivity_gain_db(255), sensitivity_gain_db(150));

        let mut previous = f32::NEG_INFINITY;
        for p in [10u8, 20, 35, 50, 65, 80, 90, 100, 101, 110, 120, 130, 140, 150] {
            let g = sensitivity_gain_db(p);
            assert!(g > previous, "灵敏度 {p}% 的增益应随百分比严格递增");
            previous = g;
        }
    }

    /// 100% → 150%：实际柱高随灵敏度单调递增（同一输入、同频段落点），
    /// 100% 仍是旧观感，150% 不静音、不越界、不产生 NaN。
    #[test]
    fn sensitivity_above_100_raises_levels_monotonically() {
        let sr = 48_000u32;
        let dt = Duration::from_millis(50);
        // 用中等幅度（-20 dBFS）留出余量：150% 抬升约 3.52 dB 不会顶到 1.0 饱和。
        let sig = sine(1000.0, sr as f32, 2048, 0.1);
        let cfg = |p: u8| AnalyzerConfig {
            sensitivity_percent: p,
            ..Default::default()
        };
        let mut base = Analyzer::new_with_config(sr, 14, cfg(100));
        base.push(&sig);
        let reference = base.analyze_with_dt(dt);
        let reference_peak = peak_of(&reference);
        assert!(
            reference_peak > 0.0 && reference_peak < 0.95,
            "基准电平应在中段，留出抬升余量：{reference_peak}"
        );

        let mut previous_peak = reference_peak;
        for p in [101u8, 110, 120, 130, 140, 150] {
            let mut a = Analyzer::new_with_config(sr, 14, cfg(p));
            assert_eq!(a.sensitivity_percent(), p, "灵敏度 {p}% 应被接受");
            assert_eq!(a.config().sensitivity_percent, p);
            a.push(&sig);
            let b = a.analyze_with_dt(dt);
            assert_eq!(argmax(&b), argmax(&reference), "灵敏度 {p}% 不应改变频段落点");
            assert!(
                b.levels.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)),
                "灵敏度 {p}% 的柱高必须有限且在 0..=1 内"
            );
            let peak = peak_of(&b);
            assert!(
                peak > previous_peak,
                "灵敏度 {p}% 应比前一档更高：{peak} vs {previous_peak}"
            );
            previous_peak = peak;
        }
        assert!(previous_peak > reference_peak, "150% 必须严格高于 100%");
        assert!(
            previous_peak < 1.0,
            "150% 在中幅输入下不应顶到饱和，实际 {previous_peak}"
        );

        // 150% 相对 100% 的提升量应等于 +3.5218 dB 在 60 dB 柱高量程上的折算（≈0.0587）。
        let expected_delta = sensitivity_gain_db(150) / 60.0;
        assert!(
            ((previous_peak - reference_peak) - expected_delta).abs() < 0.01,
            "150% 的柱高提升应约为 {expected_delta}，实际 {}",
            previous_peak - reference_peak
        );
        // 越界值在构造时夹到 150%，不再夹到 100%。
        let over = Analyzer::new_with_config(
            sr,
            14,
            AnalyzerConfig {
                sensitivity_percent: 151,
                ..Default::default()
            },
        );
        assert_eq!(over.sensitivity_percent(), 150);
        assert_eq!(over.config().sensitivity_percent, 150);
        let max = Analyzer::new_with_config(
            sr,
            14,
            AnalyzerConfig {
                sensitivity_percent: 255,
                ..Default::default()
            },
        );
        assert_eq!(max.sensitivity_percent(), 150);
        // setter 也走同一夹取规则。
        let mut setter = Analyzer::new(sr, 14);
        setter.set_sensitivity_percent(150);
        assert_eq!(setter.sensitivity_percent(), 150);
        setter.set_sensitivity_percent(151);
        assert_eq!(setter.sensitivity_percent(), 150);
        setter.set_sensitivity_percent(100);
        assert_eq!(setter.sensitivity_percent(), 100);
    }

    /// 灵敏度只缩放柱高（dB 域），不改变落点，也不会把声音静音成 0。
    #[test]
    fn lower_sensitivity_lowers_levels_but_preserves_shape() {
        let sr = 48_000u32;
        let sig = sine(1000.0, sr as f32, 2048, 1.0);
        let dt = Duration::from_millis(50);
        let cfg = |p: u8| AnalyzerConfig {
            sensitivity_percent: p,
            ..Default::default()
        };
        let mut loud = Analyzer::new_with_config(sr, 14, cfg(100));
        let mut soft = Analyzer::new_with_config(sr, 14, cfg(10));
        assert_eq!(soft.sensitivity_percent(), 10);
        loud.push(&sig);
        soft.push(&sig);
        let lb = loud.analyze_with_dt(dt);
        let sb = soft.analyze_with_dt(dt);

        assert_eq!(argmax(&lb), argmax(&sb), "灵敏度不应改变频段落点");
        assert!(peak_of(&lb) > 0.9, "100% 满幅仍是旧观感");
        assert!(peak_of(&sb) > 0.0, "10% 只是压低，不是静音");
        assert!(peak_of(&sb) < peak_of(&lb) * 0.8, "10% 应明显更低");
        for i in 0..lb.count as usize {
            assert!(sb.levels[i] <= lb.levels[i] + 1e-6, "任何柱子都不应被灵敏度调高");
        }

        // 越界值在构造时夹取。
        let c = AnalyzerConfig {
            sensitivity_percent: 1,
            sample_hz: 3,
            relative_gain: true,
        };
        let a = Analyzer::new_with_config(sr, 14, c);
        assert_eq!(
            a.config(),
            AnalyzerConfig {
                sensitivity_percent: 10,
                sample_hz: 5,
                relative_gain: true
            }
        );
        assert_eq!(a.sensitivity_percent(), 10);
    }

    /// 采样频率夹到 5–30；名义间隔与默认配置保持旧行为。
    #[test]
    fn sample_hz_is_clamped_and_intervals_follow_time() {
        assert_eq!(clamp_sample_hz(0), 5);
        assert_eq!(clamp_sample_hz(4), 5);
        assert_eq!(clamp_sample_hz(5), 5);
        assert_eq!(clamp_sample_hz(20), 20);
        assert_eq!(clamp_sample_hz(30), 30);
        assert_eq!(clamp_sample_hz(31), 30);
        assert_eq!(clamp_sample_hz(255), 30);

        assert_eq!(sample_interval(5), Duration::from_millis(200));
        assert_eq!(sample_interval(10), Duration::from_millis(100));
        assert_eq!(sample_interval(20), Duration::from_millis(50));
        assert_eq!(sample_interval(30), Duration::from_nanos(33_333_333));

        assert_eq!(Analyzer::new(48_000, 14).nominal_interval(), Duration::from_millis(50));
        assert_eq!(Analyzer::new(48_000, 14).config(), AnalyzerConfig::default());
        let slow = Analyzer::new_with_config(
            48_000,
            14,
            AnalyzerConfig {
                sample_hz: 5,
                ..Default::default()
            },
        );
        let fast = Analyzer::new_with_config(
            48_000,
            14,
            AnalyzerConfig {
                sample_hz: 30,
                ..Default::default()
            },
        );
        assert_eq!(slow.nominal_interval(), Duration::from_millis(200));
        assert_eq!(fast.nominal_interval(), Duration::from_nanos(33_333_333));

        // 从 SpectrumConfig 派生：越界字段被夹取，band_count / 样式等与音频无关的字段不参与。
        let from_cfg = AnalyzerConfig::from_spectrum(&SpectrumConfig {
            band_count: 14,
            sensitivity_percent: 255,
            sample_hz: 3,
            relative_gain: true,
            ..Default::default()
        });
        assert_eq!(
            from_cfg,
            AnalyzerConfig {
                sensitivity_percent: 150,
                sample_hz: 5,
                relative_gain: true
            }
        );
    }

    /// 默认 `analyze()` 等价于 `analyze_with_dt(50 ms)`（旧测试/输出逐位不变）。
    #[test]
    fn analyze_matches_dt_path_at_default_tempo() {
        let sr = 48_000u32;
        let sig = sine(440.0, sr as f32, 2048 * 2, 0.6);
        let mut a = Analyzer::new(sr, 14);
        let mut b = Analyzer::new(sr, 14);
        a.push(&sig);
        b.push(&sig);
        let ba = a.analyze();
        let bb = b.analyze_with_dt(Duration::from_millis(50));
        assert_eq!(ba, bb);
    }

    /// 衰减是时间基的：5/20/30 Hz 下同样的真实时间衰减到同样的程度。
    #[test]
    fn decay_factor_and_peak_hold_are_time_based() {
        let d50 = decay_factor_for_dt(Duration::from_millis(50));
        let d25 = decay_factor_for_dt(Duration::from_millis(25));
        let d100 = decay_factor_for_dt(Duration::from_millis(100));
        let d200 = decay_factor_for_dt(Duration::from_millis(200));
        assert!((d50 - 0.8).abs() < 1e-6, "50 ms 必须恰为旧 DECAY=0.8，实际 {d50}");
        assert!((d100 - 0.64).abs() < 1e-4, "100 ms 应等于两帧衰减 0.8^2");
        assert!((d200 - 0.4096).abs() < 1e-4, "200 ms 应等于四帧衰减 0.8^4");
        assert!((d25 - 0.8f32.sqrt()).abs() < 1e-4, "25 ms 应是半帧衰减");
        assert!(d25 > d50 && d50 > d100 && d100 > d200);
        // 极端 dt 不得 NaN（时间基被夹到 0.01..=200 帧）。
        assert!(decay_factor_for_dt(Duration::ZERO).is_finite());
        assert!(decay_factor_for_dt(Duration::from_secs(3600)).is_finite());

        // 峰值保持：20 Hz 下严格等于旧常量；更快的节拍保持更多帧、每帧下落更小，反之亦然。
        assert_eq!(
            peak_layout_for_dt(Duration::from_millis(50)),
            (PEAK_HOLD_FRAMES, PEAK_FALL_PER_FRAME)
        );
        let (h25, f25) = peak_layout_for_dt(Duration::from_millis(25));
        let (h50, f50) = peak_layout_for_dt(Duration::from_millis(50));
        let (h100, f100) = peak_layout_for_dt(Duration::from_millis(100));
        let (h200, f200) = peak_layout_for_dt(Duration::from_millis(200));
        assert!(
            h25 > h50 && h50 > h100 && h100 > h200,
            "更高采样频率应保持更多帧：{h25},{h50},{h100},{h200}"
        );
        assert!(f25 < f50 && f50 < f100 && f100 < f200, "更高采样频率应每帧下落更少");
        assert!((f50 - 0.04).abs() < 1e-6);
        // 保持时长（帧数 × 帧间隔）在各节拍下大致相同（9×50 ms = 450 ms）。
        for (hold, dt_ms) in [(h25, 25.0f32), (h50, 50.0), (h100, 100.0), (h200, 200.0)] {
            let held_ms = hold as f32 * dt_ms;
            assert!(
                (350.0..=550.0).contains(&held_ms),
                "保持时长应约为 450 ms，实际 {held_ms} ms"
            );
        }
    }

    /// 5 Hz 下每帧按 200 ms 衰减（0.8^4），20 Hz 下按 50 ms（0.8）；30 Hz 介于其間。
    #[test]
    fn analyzer_slow_tempo_decays_more_per_frame_but_same_per_second() {
        let sr = 48_000u32;
        let run = |cfg: AnalyzerConfig| -> (f32, f32) {
            let mut a = Analyzer::new_with_config(sr, 14, cfg);
            a.push(&sine(1000.0, sr as f32, 2048, 1.0));
            let first = a.analyze();
            assert!(peak_of(&first) > 0.9, "满幅输入首帧应接近 1.0");
            a.push(&vec![0.0f32; 2048]);
            let second = a.analyze();
            (peak_of(&first), peak_of(&second))
        };
        let (p0_20, p1_20) = run(AnalyzerConfig::default());
        let (p0_5, p1_5) = run(AnalyzerConfig {
            sample_hz: 5,
            ..Default::default()
        });
        let (p0_30, p1_30) = run(AnalyzerConfig {
            sample_hz: 30,
            ..Default::default()
        });
        assert!((p1_20 / p0_20 - 0.8).abs() < 1e-3, "20 Hz 每帧应回落到 0.8");
        assert!(
            (p1_5 / p0_5 - 0.4096).abs() < 2e-3,
            "5 Hz 每帧（200 ms）应回落到 0.8^4 ≈ 0.4096，实际 {}",
            p1_5 / p0_5
        );
        let ratio_30 = p1_30 / p0_30;
        assert!(
            ratio_30 > p1_20 / p0_20 && ratio_30 < 1.0,
            "30 Hz 每帧应比 20 Hz 回落得少（但仍在回落），实际 {ratio_30}"
        );
        assert!((ratio_30 - 0.8f32.powf(33_333_333.0 / 50_000_000.0)).abs() < 5e-3);
    }

    /// 相对增益纯函数：参考峰值快抬升（立即跟上）、慢回落（每秒 8 dB）。
    #[test]
    fn reference_peak_tracking_is_fast_up_slow_down() {
        assert_eq!(track_reference_peak(None, -40.0, 0.05, 8.0), -40.0);
        // 更大声：立刻跟到新峰值
        assert_eq!(track_reference_peak(Some(-40.0), -20.0, 0.05, 8.0), -20.0);
        // 更小声：一帧（50 ms）只回落 8 dB/s × 0.05 s = 0.4 dB
        let down = track_reference_peak(Some(-40.0), -50.0, 0.05, 8.0);
        assert!((down - (-40.4)).abs() < 1e-4, "慢回落应为 -40.4，实际 {down}");
        // 一秒后回落 8 dB
        let down1s = track_reference_peak(Some(-40.0), -60.0, 1.0, 8.0);
        assert!((down1s - (-48.0)).abs() < 1e-4);
        // 不得落到当前帧峰值以下
        let floor = track_reference_peak(Some(-40.0), -40.1, 0.05, 8.0);
        assert!((floor - (-40.1)).abs() < 1e-4);
        // 非有限输入不污染参考
        assert_eq!(track_reference_peak(Some(-40.0), f32::NEG_INFINITY, 0.05, 8.0), -40.0);
        assert_eq!(track_reference_peak(None, f32::NAN, 0.05, 8.0), f32::NEG_INFINITY);
    }

    /// 相对增益提升量：安静参考最多抬 42 dB；够响的参考不压低（0 dB）。
    #[test]
    fn relative_boost_is_clamped_and_never_cuts() {
        assert_eq!(relative_boost_for_reference(0.0), 0.0, "满幅曲目不压低");
        assert_eq!(relative_boost_for_reference(-6.0), 0.0, "正好在目标峰值时不抬升");
        assert_eq!(relative_boost_for_reference(-12.0), 6.0);
        assert_eq!(relative_boost_for_reference(-30.0), 24.0);
        assert_eq!(relative_boost_for_reference(-60.0), RELATIVE_GAIN_MAX_BOOST_DB);
        assert_eq!(relative_boost_for_reference(-120.0), RELATIVE_GAIN_MAX_BOOST_DB);
        assert_eq!(relative_boost_for_reference(f32::NEG_INFINITY), 0.0);
        assert_eq!(relative_boost_for_reference(f32::NAN), 0.0);
    }

    /// 安静曲目：关闭相对增益时几乎贴地/低于可见阈值；开启后抬到可见范围且保留起伏。
    #[test]
    fn relative_gain_lifts_quiet_track_but_keeps_ripple() {
        let sr = 48_000u32;
        let dt = Duration::from_millis(50);
        let n = Analyzer::new(sr, 14).fft_size();
        // -58 dBFS / -46 dBFS：绝对映射下几乎贴地（0.03 / 0.22 的柱高）。
        let quiet_low = 0.0012f32;
        let quiet_high = 0.003f32;
        let mut absolute = Analyzer::new(sr, 14); // 默认：相对增益关、100%、20 Hz
        let mut relative = Analyzer::new_with_config(
            sr,
            14,
            AnalyzerConfig {
                relative_gain: true,
                ..Default::default()
            },
        );
        assert!(!absolute.relative_gain());
        assert!(
            !AnalyzerConfig::default().relative_gain,
            "相对增益默认必须关闭（新效果默认保持现在观感）"
        );

        let mut abs_peaks = Vec::new();
        let mut rel_low = Vec::new();
        let mut rel_high = Vec::new();
        // 前 6 帧是较轻的安静段，后 6 帧是同一首安静曲目里稍响的段落：
        // 用持续段落而不是逐帧交替，避免 0.8 的回落下探把段内起伏抹平（真实音乐也是持续段落）。
        for frame in 0..12 {
            let is_low = frame < 6;
            let amp = if is_low { quiet_low } else { quiet_high };
            let sig = sine(1000.0, sr as f32, n, amp);
            absolute.push(&sig);
            relative.push(&sig);
            let a = absolute.analyze_with_dt(dt);
            let r = relative.analyze_with_dt(dt);
            let ap = peak_of(&a);
            let rp = peak_of(&r);
            assert!(ap < 0.30, "安静输入在绝对映射下应贴地，实际 {ap}");
            assert!(rp > ap + 0.25, "相对增益应显著抬升：rel={rp} abs={ap}");
            assert!(rp > 0.5, "安静曲目开启相对增益后应明显可见，实际 {rp}");
            assert!(rp < 0.99, "抬升后仍是 0..1 内，不越界");
            // 上升立即：峰值帽不低于柱高。
            for i in 0..r.count as usize {
                assert!(r.peaks[i] >= r.levels[i] - 1e-6);
            }
            abs_peaks.push(ap);
            if is_low {
                rel_low.push(rp);
            } else {
                rel_high.push(rp);
            }
        }
        assert!(
            relative.relative_boost_db() > 20.0,
            "安静参考应触发大幅提升，实际 {}",
            relative.relative_boost_db()
        );
        // 起伏保留：更响的安静帧仍明显高于更轻的安静帧。
        let low_max = rel_low.iter().copied().fold(0.0f32, f32::max);
        let high_min = rel_high.iter().copied().fold(1.0f32, f32::min);
        assert!(
            high_min > low_max + 0.05,
            "开启相对增益后安静曲目内部的起伏应保留：low_max={low_max} high_min={high_min}（绝对峰值 {abs_peaks:?}）"
        );
    }

    /// v2.1 §3.3：relative_gain 开启时参考峰值基于 `raw_db + sens_gain_db` 统计。
    /// 灵敏度 10% 的满幅输入不应被误判为「已达参考」而整体压掉 20 dB。
    #[test]
    fn relative_gain_reference_peak_includes_sensitivity_gain() {
        let sr = 48_000u32;
        let n = Analyzer::new(sr, 14).fft_size();
        let sig = sine(1000.0, sr as f32, n, 1.0);
        let dt = Duration::from_millis(50);
        let mut with_rel = Analyzer::new_with_config(
            sr,
            14,
            AnalyzerConfig {
                sensitivity_percent: 10,
                relative_gain: true,
                ..Default::default()
            },
        );
        let mut without_rel = Analyzer::new_with_config(
            sr,
            14,
            AnalyzerConfig {
                sensitivity_percent: 10,
                relative_gain: false,
                ..Default::default()
            },
        );
        with_rel.push(&sig);
        without_rel.push(&sig);
        let a = with_rel.analyze_with_dt(dt);
        let b = without_rel.analyze_with_dt(dt);
        let pa = peak_of(&a);
        let pb = peak_of(&b);
        assert!(
            with_rel.relative_boost_db() > 10.0,
            "参考峰值应含 -20 dB 灵敏度增益，实际 boost={}",
            with_rel.relative_boost_db()
        );
        assert!(
            pa > pb + 0.15,
            "relative_gain 应把被灵敏度压低的满幅音频抬回：rel={pa} abs={pb}"
        );
        assert!(pa > 0.5, "满幅输入 + 灵敏度 10 + 相对增益应接近可见满幅：{pa}");
    }

    /// 近静音帧不参与参考、不抬底噪：喂一段极低电平后 boost 归零。
    #[test]
    fn relative_gain_does_not_lift_near_silence_floor() {
        let sr = 48_000u32;
        let dt = Duration::from_millis(50);
        let mut a = Analyzer::new_with_config(
            sr,
            14,
            AnalyzerConfig {
                relative_gain: true,
                ..Default::default()
            },
        );
        a.push(&sine(1000.0, sr as f32, 2048, 0.0012));
        let loud = a.analyze_with_dt(dt);
        assert!(a.relative_boost_db() > 20.0);
        assert!(peak_of(&loud) > 0.5);
        // -80 dBFS 的底噪：低于 gate（DB_FLOOR-6 = -66 dBFS），不抬升（参考重置、boost=0）。
        a.push(&sine(1000.0, sr as f32, 2048, 0.0001));
        let floor = a.analyze_with_dt(dt);
        assert_eq!(a.relative_boost_db(), 0.0, "近静音帧不得被相对增益放大");
        // 底噪帧的「原始目标电平」不参与抬升；已有的平滑柱高只会按旧的 0.8 系数回落
        // （不因相对增益而重新点亮），再喂一帧底噪应继续下降。
        let floor_peak = peak_of(&floor);
        a.push(&sine(1000.0, sr as f32, 2048, 0.0001));
        let floor2 = a.analyze_with_dt(dt);
        assert_eq!(a.relative_boost_db(), 0.0, "连续底噪仍不得被相对增益放大");
        assert!(
            peak_of(&floor2) < floor_peak * 0.85,
            "底噪阶段柱高应继续回落而不是被抬住：第一帧 {floor_peak}，第二帧 {}",
            peak_of(&floor2)
        );
        // 参考被重置后，下一段更响的音频按自己的峰值重新起算。
        a.push(&sine(1000.0, sr as f32, 2048, 0.01));
        let next = a.analyze_with_dt(dt);
        assert!(a.relative_boost_db() <= RELATIVE_GAIN_MAX_BOOST_DB);
        assert!(peak_of(&next) > 0.5);
    }

    /// 没有新样本：前 200 ms 保持（吸收抖动），之后按时间基自动衰减到全零（含峰值帽）。
    #[test]
    fn analyzer_produces_decayed_silence_without_new_samples() {
        let sr = 48_000u32;
        let dt = Duration::from_millis(50);
        let mut a = Analyzer::new_with_config(
            sr,
            14,
            AnalyzerConfig {
                relative_gain: true,
                ..Default::default()
            },
        );
        a.push(&sine(1000.0, sr as f32, 2048, 1.0));
        let first = a.analyze_with_dt(dt);
        let peak0 = peak_of(&first);
        assert!(peak0 > 0.9);
        assert!(first.has_active_peaks());
        let frames_after_first = a.frames();
        assert_eq!(frames_after_first, 1);

        // 不再 push 任何样本。前 4 次（累计 200 ms）保持当前状态。
        let mut held = first;
        for step in 0..4 {
            held = a.analyze_with_dt(dt);
            assert_eq!(held, first, "200 ms 静默容忍期内应保持（step {step}）");
        }
        assert_eq!(a.frames(), 1, "容忍期内不推进衰减帧计数");

        // 超过 200 ms 后开始按时间基衰减：第 5 次（累计 250 ms）应比原值低。
        let mut last = held;
        let mut decayed_frames = 0u32;
        for _ in 0..80 {
            last = a.analyze_with_dt(dt);
            if peak_of(&last) < peak0 {
                decayed_frames += 1;
            }
        }
        assert!(
            decayed_frames > 20,
            "超过容忍期后应持续产出衰减帧（实际 {decayed_frames} 帧低于原值）"
        );
        assert!(a.frames() > frames_after_first + 20);
        assert!(
            last.is_silent(),
            "长时间无新样本后柱高应衰减到 0，实际峰值 {}",
            peak_of(&last)
        );
        assert!(!last.has_active_peaks(), "峰值帽也应落回 0（不能永久悬停）");
        assert_eq!(a.relative_boost_db(), 0.0, "静音后相对增益参考应重置");

        // 重新喂入真实音频后能立即恢复（不是永久静音）。
        a.push(&sine(1000.0, sr as f32, 2048, 1.0));
        let again = a.analyze_with_dt(dt);
        assert!(peak_of(&again) > 0.9, "新音频应立刻点亮，实际 {}", peak_of(&again));
    }

    /// reset 之后不残留：boost/峰值/平滑都清零，且喂新样本可从零正常重新起算。
    #[test]
    fn reset_clears_relative_gain_and_time_state() {
        let sr = 48_000u32;
        let mut a = Analyzer::new_with_config(
            sr,
            14,
            AnalyzerConfig {
                relative_gain: true,
                ..Default::default()
            },
        );
        a.push(&sine(1000.0, sr as f32, 2048, 0.0012));
        let lit = a.analyze();
        assert!(peak_of(&lit) > 0.5);
        assert!(a.relative_boost_db() > 0.0);
        a.reset();
        assert_eq!(a.relative_boost_db(), 0.0);
        let after = a.analyze();
        assert!(after.is_silent(), "reset 后首帧必须全零，不残留旧柱高");
        assert!(!after.has_active_peaks(), "reset 后不得残留峰值帽");
        // reset 后首次分析不会因为“陈旧”而误衰减；喂入新信号立即出现。
        a.push(&sine(1000.0, sr as f32, 2048, 0.0012));
        let again = a.analyze();
        assert!(peak_of(&again) > 0.5);
    }
}
