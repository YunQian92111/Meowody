// SPDX-License-Identifier: GPL-3.0-only
//! 频谱分析的纯数学部分：频段边界、FFT 尺寸、窗函数、倾斜补偿、dB 归一化。
//!
//! 本模块**不含任何 IO / 设备 / 线程**，全部是纯函数，单测可以直接钉死数值
//! （NF-6.1「布局计算、DPI 换算…必须是纯函数」的同类要求，AC-NF6.2 的
//! 「单测里不出现 `unsafe` 调用」）。
//!
//! 全部公式来自需求 §4 FR-4，这里只实现、不发明。

/// 最低频段边界（Hz）。§FR-4 写死。
pub const FIRST_BAND_EDGE_HZ: f64 = 45.0;
/// 最高频段边界（Hz）。§FR-4 写死。
pub const LAST_BAND_EDGE_HZ: f64 = 20_000.0;
/// 目标频点宽度（Hz）：`fft_size ≈ sample_rate / 40`。
pub const TARGET_BIN_WIDTH_HZ: f64 = 40.0;
/// FFT 尺寸下限。§FR-4 写死。
pub const FFT_SIZE_MIN: usize = 1024;
/// FFT 尺寸上限。§FR-4 写死。
pub const FFT_SIZE_MAX: usize = 8192;

/// 倾斜补偿的参考频率（Hz）。§FR-4 写死。
pub const TILT_REFERENCE_HZ: f64 = 1000.0;
/// 倾斜补偿斜率（dB / 倍频程）。§FR-4 写死，**方向见 [`tilt_gain_db`]**。
pub const TILT_DB_PER_OCTAVE: f64 = 3.0;

/// 归一化的下限 dB（映射到 0.0）。低于此值的频段视为静音。
pub const DB_FLOOR: f32 = -60.0;
/// 归一化的上限 dB（映射到 1.0）。0 dBFS = 满幅正弦。
pub const DB_CEIL: f32 = 0.0;

/// 柱数下限（C-11 裁决）。
pub const BAND_COUNT_MIN: usize = 9;
/// 柱数上限（C-11 裁决）。
pub const BAND_COUNT_MAX: usize = 32;
/// 默认柱数（C-11 裁决）。
pub const BAND_COUNT_DEFAULT: usize = 14;

/// `BarState::levels` 的槽位数（与 `meowody_render::BarState` 对齐）。
pub const MAX_BANDS: usize = 32;

/// 峰值帽：峰值**保持**帧数。`0.45s @ 20 Hz`。
pub const PEAK_HOLD_FRAMES: u32 = 9;
/// 峰值帽：保持结束后**每帧**下落量。`PeakFallPerSecond 0.8 / 20`（同上）。
pub const PEAK_FALL_PER_FRAME: f32 = 0.04;

/// 幅度下限：避免 `log10(0)` 产生 `-inf`（会让下游 `NaN`/`-inf` 传染）。
const AMP_EPS: f32 = 1e-9;

/// 把任意柱数夹到 `[9, 32]`。
///
/// 需求 C-11 要求「越界夹取，不 panic」——所以这里**不允许**返回 `Result`。
///
/// ```
/// # use meowody_audio::bands::clamp_band_count;
/// assert_eq!(clamp_band_count(0), 9);
/// assert_eq!(clamp_band_count(8), 9);
/// assert_eq!(clamp_band_count(14), 14);
/// assert_eq!(clamp_band_count(33), 32);
/// ```
pub fn clamp_band_count(count: usize) -> usize {
    count.clamp(BAND_COUNT_MIN, BAND_COUNT_MAX)
}

/// 生成 `count + 1` 个**等比（对数）**频段边界（Hz）。
///
/// `edge[k] = 45 * (20000 / 45)^(k / count)`，`k = 0 ..= count`。
///
/// `count` 先经 [`clamp_band_count`] 夹取，因此返回值长度恒在 `[10, 33]`。
///
/// **为什么是等比而不是线性**：14 段线性（45→20000，步长 1425 Hz）会让第 0 段覆盖
/// 45–1470 Hz，整首歌的基频与主要能量全挤进一根柱子，而 15–20 kHz 那几段几乎没有内容。
///
/// ```
/// # use meowody_audio::bands::band_edges;
/// let e = band_edges(14);
/// assert_eq!(e.len(), 15);
/// assert_eq!(e[0], 45.0);
/// assert_eq!(*e.last().unwrap(), 20_000.0);
/// ```
pub fn band_edges(count: usize) -> Vec<f32> {
    let count = clamp_band_count(count);
    // f64 计算再转 f32：保证 edge[count] 精确落在 20000.0（f32 能精确表示）。
    let ratio = LAST_BAND_EDGE_HZ / FIRST_BAND_EDGE_HZ;
    let mut out = Vec::with_capacity(count + 1);
    for k in 0..=count {
        let f = FIRST_BAND_EDGE_HZ * ratio.powf(k as f64 / count as f64);
        out.push(f as f32);
    }
    // 掐掉浮点误差：首尾必须是需求写死的整数。
    out[0] = FIRST_BAND_EDGE_HZ as f32;
    out[count] = LAST_BAND_EDGE_HZ as f32;
    out
}

/// 每个频段的中心频率（几何平均），用于倾斜补偿。
pub fn band_center_hz(edges: &[f32], k: usize) -> f32 {
    let lo = edges[k] as f64;
    let hi = edges[k + 1] as f64;
    (lo * hi).sqrt() as f32
}

/// 按采样率算 FFT 尺寸：`sample_rate / 40` 向上取 2 的幂，夹 `[1024, 8192]`。
///
/// | sample_rate | rate/40 | next_pow2 | 结果 |
/// |---|---|---|---|
/// | 8000 | 200 | 256 | **1024**（下夹） |
/// | 44100 | 1102.5 | 2048 | **2048** |
/// | 48000 | 1200 | 2048 | **2048** |
/// | 96000 | 2400 | 4096 | **4096** |
/// | 384000 | 9600 | 16384 | **8192**（上夹） |
///
/// `sample_rate == 0` 时返回 [`FFT_SIZE_MIN`]（不 panic，也不做除零）。
pub fn fft_size_for(sample_rate: u32) -> usize {
    if sample_rate == 0 {
        return FFT_SIZE_MIN;
    }
    let target = (sample_rate as f64 / TARGET_BIN_WIDTH_HZ).ceil().max(1.0);
    // target 一定 <= u32::MAX，转 usize 安全；next_power_of_two 在极大值上可能溢出，
    // 但 target 最大 384000/40 = 9600，远未到溢出区间。
    let pow2 = (target as usize).next_power_of_two();
    pow2.clamp(FFT_SIZE_MIN, FFT_SIZE_MAX)
}

/// Blackman 窗：`w[i] = 0.42 - 0.5*cos(2πi/(N-1)) + 0.08*cos(4πi/(N-1))`。
///
/// **分母是 `N-1` 不是 `N`**：用 `N-1` 时首尾严格为 0（`0.42 - 0.5 + 0.08 = 0`），
/// 用 `N` 时末尾不为 0，等效于在窗边缘引入一个矩形跳变。
///
/// **为什么是 Blackman 而不是 Hann**：Hann 第一旁瓣 −31.5 dB，Blackman −58.1 dB。
/// 14 个对数频段在低频区每段只差 20–30 Hz，Hann 的旁瓣会让低频糊成一片。
///
/// `n < 2` 时返回全零（只有 1 个点的窗没有意义，但也不能除零）。
pub fn blackman_window(n: usize) -> Vec<f32> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![0.0];
    }
    let denom = (n - 1) as f64;
    (0..n)
        .map(|i| {
            let x = std::f64::consts::TAU * i as f64 / denom;
            (0.42 - 0.5 * x.cos() + 0.08 * (2.0 * x).cos()) as f32
        })
        .collect()
}

/// 倾斜补偿增益（dB），`3 * log2(f / 1000)`。
///
/// # 方向
///
/// 真实音乐/粉红噪声的功率谱在 1 kHz 以上约按 **−3 dB/倍频程**衰减。
/// 若不做补偿，对数频段越高柱子越矮，14 根柱子会呈一个从左上到右下的斜坡，
/// 看起来像「高频没内容」，其实是坐标轴问题。
///
/// 所以本函数**给高频正增益、给低频负增益**，把这条瀑布抬平：
///
/// - `f = 1000` → `0.0` dB（参考点）
/// - `f = 2000` → `+3.0` dB
/// - `f = 500` → `-3.0` dB
/// - `f = 45` ≈ `-13.4` dB
/// - `f = 20000` ≈ `+12.9` dB
///
/// 非法频率（`<= 0` 或非有限）返回 `0.0`（不产生 `NaN`）。
pub fn tilt_gain_db(f: f32) -> f32 {
    if !f.is_finite() || f <= 0.0 {
        return 0.0;
    }
    let octaves = (f as f64 / TILT_REFERENCE_HZ).log2();
    (TILT_DB_PER_OCTAVE * octaves) as f32
}

/// 把 dB 映射到 `0..1`：`(db - (-60)) / 60`，夹取。
///
/// `-inf` / `NaN` 一律映射到 `0.0`（静音），绝不传染到下游。
pub fn level_from_db(db: f32) -> f32 {
    if !db.is_finite() {
        return 0.0;
    }
    ((db - DB_FLOOR) / (DB_CEIL - DB_FLOOR)).clamp(0.0, 1.0)
}

/// 单边幅度谱的一个 bin 对应的归一化幅度（0 dBFS = 1.0）。
///
/// `|X_k|` 按窗的相干增益 `sum_w` 归一化；除 DC（`k == 0`）与 Nyquist 外，
/// 单边谱要把双边能量乘 2。
///
/// 这样「满幅正弦 ⇒ 它所在的 bin 得到 1.0」与 FFT 尺寸无关，
/// 这是「固定输入 → 固定输出」的前提。
pub fn normalized_magnitude(mag: f32, window_sum: f32, k: usize, spectrum_len: usize) -> f32 {
    let wsum = if window_sum > 0.0 { window_sum } else { 1.0 };
    let one_sided = if k == 0 || k + 1 == spectrum_len { 1.0 } else { 2.0 };
    let m = mag * one_sided / wsum;
    if m.is_finite() { m.max(0.0) } else { 0.0 }
}

/// 线性幅度 → dB（带下限保护，绝不返回 `-inf`）。
pub fn amplitude_to_db(mag: f32) -> f32 {
    let m = if mag.is_finite() { mag.max(AMP_EPS) } else { AMP_EPS };
    20.0 * m.log10()
}

/// 把一帧 `count` 个目标电平套上「上升立即、下降回落」的平滑。
///
/// `smoothed[i] = if new >= old { new } else { decay*old + (1-decay)*new }`
///
/// 「上升立即跟随」是刻意的 AC 语义（attack=1，瞬态要立刻点亮）。**频域孤立尖峰
/// 造成的「一顿一顿抽动」不在这一层处理**，而是由 pipeline 里紧邻其前的
/// [`spatial_smooth_levels`]（3-tap 空间卷积抹平单频带突跳）解决 —— 这样既不破坏
/// attack=1 的层级语义，又消除了抽动的根因（用户 2026-12-15「频谱卡卡的」）。
///
/// 输入 `new` 长度不足时按 0 补齐；`smoothed` 会被原地更新到新的 `count` 长度。
pub fn smooth_levels(smoothed: &mut Vec<f32>, new: &[f32], count: usize, decay: f32) {
    let decay = if decay.is_finite() { decay.clamp(0.0, 1.0) } else { 0.8 };
    smoothed.resize(count, 0.0);
    for (i, slot) in smoothed.iter_mut().enumerate() {
        let target = new.get(i).copied().unwrap_or(0.0);
        let target = if target.is_finite() {
            target.clamp(0.0, 1.0)
        } else {
            0.0
        };
        *slot = if target >= *slot {
            target
        } else {
            decay * *slot + (1.0 - decay) * target
        };
    }
}

/// 对一帧频带电平做 **3-tap 空间平滑**（`[1,2,1]/4`，端点复制），原地更新（用户
/// 2026-12-15「频谱毛刺/锯齿」）。
///
/// 相邻频带电平跳变大会让 Catmull-Rom 插值后的 crest 出现局部尖角；先做一次轻量
/// 空间卷积再插值，轮廓更连贯。非有限值按 0 处理，输出恒在 0..=1。
pub fn spatial_smooth_levels(levels: &mut [f32]) {
    if levels.len() < 3 {
        return;
    }
    let src = levels.to_vec();
    let n = src.len();
    let at = |i: usize| -> f32 {
        let v = src[i.min(n - 1)];
        if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
    };
    for (i, slot) in levels.iter_mut().enumerate() {
        *slot = (at(i.saturating_sub(1)) + 2.0 * at(i) + at(i + 1)) * 0.25;
    }
}

/// 峰值帽的 peak-hold **纯函数**。
///
/// 与 [`smooth_levels`] 同口径：只吃一帧柱电平，原地更新峰值与保持计数，
/// 不碰 IO / 设备 / 线程。规则：
/// - **上升立即跟随**：`level > peak` 时 `peak = level`，并把该柱保持计数重置为满；
/// - **保持**：计数未耗尽前 `peak` 不动（这就是「0.45s 保持」）；
/// - **下落**：计数耗尽后每帧 `peak = max(peak - fall, level)`，**永不低于当前柱高**
///   —— 否则帽会沉到柱里，看着像没帽。
///
/// `peaks` / `holds` 会被 resize 到 `count`；`new` 长度不足时按 0 补齐。
pub fn peak_hold_levels(
    peaks: &mut Vec<f32>,
    holds: &mut Vec<u32>,
    new: &[f32],
    count: usize,
    hold_frames: u32,
    fall_per_frame: f32,
) {
    peaks.resize(count, 0.0);
    holds.resize(count, 0u32);
    let fall = if fall_per_frame.is_finite() {
        fall_per_frame.max(0.0)
    } else {
        0.0
    };
    for i in 0..count {
        let target = new.get(i).copied().unwrap_or(0.0);
        let target = if target.is_finite() {
            target.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if target > peaks[i] {
            peaks[i] = target;
            holds[i] = hold_frames;
        } else if holds[i] > 0 {
            holds[i] -= 1;
        } else {
            peaks[i] = (peaks[i] - fall).max(target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 频段边界 ----

    /// AC-4.x / §FR-4：9 / 14 / 32 段的边界必须**严格递增**、首 45、末 20000。
    #[test]
    fn band_edges_are_strictly_increasing_with_fixed_endpoints() {
        for count in [9usize, 14, 32] {
            let e = band_edges(count);
            assert_eq!(e.len(), count + 1, "count={count} 应有 count+1 个边界");
            assert_eq!(e[0], 45.0, "count={count} 首边界必须是 45");
            assert_eq!(e[count], 20_000.0, "count={count} 末边界必须是 20000");
            for k in 0..count {
                assert!(
                    e[k] < e[k + 1],
                    "count={count} 边界必须严格递增，但 edge[{k}]={} >= edge[{}]={}",
                    e[k],
                    k + 1,
                    e[k + 1]
                );
            }
        }
    }

    /// 非整数幂次会让「末边界」有浮点误差，必须被掐掉。
    #[test]
    fn band_edges_endpoints_are_exact_for_every_valid_count() {
        for count in BAND_COUNT_MIN..=BAND_COUNT_MAX {
            let e = band_edges(count);
            assert_eq!(e[0], 45.0);
            assert_eq!(e[count], 20_000.0);
        }
    }

    /// §3.3 的示例：14 段时每段的频率比恒定（等比数列的判据）。
    #[test]
    fn band_edges_are_geometric_not_linear() {
        let e = band_edges(14);
        let r0 = e[1] / e[0];
        for k in 1..14 {
            let r = e[k + 1] / e[k];
            assert!(
                (r - r0).abs() <= r0 * 1e-4,
                "第 {k} 段的比值 {r} 与第 0 段 {r0} 不等，说明不是等比数列"
            );
        }
        // 线性分段的第 0 段会覆盖 45..1470，这里必须是 45..75 量级。
        assert!(
            e[1] < 80.0,
            "14 段等比时第 1 个边界应远小于线性分段的 1470，实际 {}",
            e[1]
        );
    }

    /// 柱数越界必须夹取，不能 panic（C-11「越界夹取，不 panic」）。
    #[test]
    fn invalid_band_counts_are_clamped() {
        assert_eq!(clamp_band_count(0), 9);
        assert_eq!(clamp_band_count(8), 9);
        assert_eq!(clamp_band_count(9), 9);
        assert_eq!(clamp_band_count(32), 32);
        assert_eq!(clamp_band_count(33), 32);
        assert_eq!(clamp_band_count(1_000_000), 32);
        // 边界函数本身也必须能用这些非法值而不 panic。
        assert_eq!(band_edges(0).len(), 10);
        assert_eq!(band_edges(33).len(), 33);
    }

    // ---- FFT 尺寸 ----

    /// 需求点名的五个采样率必须命中这张表。
    #[test]
    fn fft_size_matches_the_spec_table() {
        assert_eq!(fft_size_for(44_100), 2048);
        assert_eq!(fft_size_for(48_000), 2048);
        assert_eq!(fft_size_for(96_000), 4096);
        assert_eq!(fft_size_for(8_000), 1024);
        assert_eq!(fft_size_for(384_000), 8192);
    }

    /// 更多采样率：结果必须始终是 2 的幂且落在 [1024, 8192]。
    #[test]
    fn fft_size_is_always_pow2_in_range() {
        for rate in [
            1u32, 100, 500, 8_000, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 384_000,
        ] {
            let n = fft_size_for(rate);
            assert!(n.is_power_of_two(), "rate={rate} 得到非 2 的幂 {n}");
            assert!((FFT_SIZE_MIN..=FFT_SIZE_MAX).contains(&n), "rate={rate} 得到越界值 {n}");
        }
    }

    /// 0 采样率不能除零（设备刚拔掉时可能上报 0）。
    #[test]
    fn fft_size_handles_zero_sample_rate() {
        assert_eq!(fft_size_for(0), FFT_SIZE_MIN);
    }

    // ---- Blackman 窗 ----

    /// N=1024：首尾≈0、中心≈1、关于中心对称。
    #[test]
    fn blackman_window_endpoints_center_and_symmetry() {
        let n = 1024usize;
        let w = blackman_window(n);
        assert_eq!(w.len(), n);
        assert!(w[0].abs() < 1e-6, "首点应≈0，实际 {}", w[0]);
        assert!(w[n - 1].abs() < 1e-6, "末点应≈0，实际 {}", w[n - 1]);
        let mid = n / 2;
        assert!((w[mid] - 1.0).abs() < 1e-3, "中心应≈1，实际 {}", w[mid]);
        for i in 0..n / 2 {
            let a = w[i];
            let b = w[n - 1 - i];
            assert!((a - b).abs() < 1e-6, "窗不对称：w[{i}]={a} vs w[{}]={b}", n - 1 - i);
        }
        // 必须单调上升到中点（Blackman 的形状判据）。
        for i in 0..mid {
            assert!(w[i] <= w[i + 1] + 1e-7, "w[{i}] > w[{}]，不是单峰", i + 1);
        }
    }

    /// 分母必须是 N-1 而不是 N：用 N 时末点不为 0，这里挡住这个退化。
    #[test]
    fn blackman_window_denominator_is_n_minus_1() {
        let n = 64usize;
        let w = blackman_window(n);
        assert!(w[n - 1].abs() < 1e-6);
        // 若误用 N 作分母，末点会是 0.42-0.5*cos(2π*63/64)+0.08*cos(4π*63/64) ≈ 1.1e-4，
        // 这个值虽然也小，但对称性会被破坏——用对称性做二次判据。
        for i in 0..n / 2 {
            assert!((w[i] - w[n - 1 - i]).abs() < 1e-6);
        }
    }

    /// 退化尺寸不能 panic。
    #[test]
    fn blackman_window_handles_degenerate_sizes() {
        assert!(blackman_window(0).is_empty());
        assert_eq!(blackman_window(1), vec![0.0]);
        assert_eq!(blackman_window(2).len(), 2);
    }

    /// 相干增益 `sum(w)` 必须能算出来且为正（归一化的分母）。
    #[test]
    fn blackman_window_coherent_gain_is_positive() {
        let w = blackman_window(2048);
        let sum: f32 = w.iter().sum();
        // Blackman 的相干增益理论值 ≈ 0.42*N = 860.16
        assert!((sum - 860.16).abs() < 1.0, "sum(w)={sum}，应约为 0.42*2048=860.16");
    }

    // ---- 倾斜补偿 ----

    /// 方向必须正确：1 kHz 为 0，高频为正，低频为负。
    #[test]
    fn tilt_has_correct_direction() {
        assert!(tilt_gain_db(1000.0).abs() < 1e-6, "1 kHz 必须是 0 dB");
        assert!((tilt_gain_db(2000.0) - 3.0).abs() < 1e-5, "2 kHz 应是 +3 dB");
        assert!((tilt_gain_db(4000.0) - 6.0).abs() < 1e-5, "4 kHz 应是 +6 dB");
        assert!((tilt_gain_db(500.0) + 3.0).abs() < 1e-5, "500 Hz 应是 -3 dB");
        assert!((tilt_gain_db(250.0) + 6.0).abs() < 1e-5, "250 Hz 应是 -6 dB");
        assert!(tilt_gain_db(20_000.0) > 12.0, "20 kHz 应是显著正增益");
        assert!(tilt_gain_db(45.0) < -13.0, "45 Hz 应是显著负增益");
    }

    /// 非法频率不能产生 NaN。
    #[test]
    fn tilt_rejects_invalid_frequencies() {
        assert_eq!(tilt_gain_db(0.0), 0.0);
        assert_eq!(tilt_gain_db(-100.0), 0.0);
        assert_eq!(tilt_gain_db(f32::NAN), 0.0);
        assert_eq!(tilt_gain_db(f32::INFINITY), 0.0);
    }

    // ---- dB 归一化 ----

    /// 固定值 → 固定输出，钉死。
    #[test]
    fn level_from_db_is_pinned() {
        assert_eq!(level_from_db(0.0), 1.0);
        assert_eq!(level_from_db(-60.0), 0.0);
        assert_eq!(level_from_db(-120.0), 0.0, "低于下限夹到 0");
        assert_eq!(level_from_db(10.0), 1.0, "高于上限夹到 1");
        // -6.0206 dB（半幅正弦）→ 53.9794/60
        let l = level_from_db(-6.020_6);
        assert!((l - 0.899_657).abs() < 1e-5, "实际 {l}");
        // -30 dB → 0.5
        assert!((level_from_db(-30.0) - 0.5).abs() < 1e-6);
    }

    /// `-inf`（全零输入）必须是 0，不能是 NaN。
    #[test]
    fn level_from_db_handles_neg_inf_and_nan() {
        assert_eq!(level_from_db(f32::NEG_INFINITY), 0.0);
        assert_eq!(level_from_db(f32::NAN), 0.0);
        assert!(!level_from_db(f32::NAN).is_nan());
    }

    /// 幅度归一化：满幅正弦 → 0 dBFS，与 FFT 尺寸无关。
    #[test]
    fn normalized_magnitude_is_fft_size_independent() {
        // 长度为 N 的满幅正弦，加 Blackman 窗后，其峰值 bin 的 |X| ≈ sum(w)/2。
        // 单边谱再 ×2、除以 sum(w) ⇒ 1.0。
        for n in [1024usize, 2048, 4096] {
            let w = blackman_window(n);
            let sum: f32 = w.iter().sum();
            let mag = sum / 2.0;
            let spec_len = n / 2 + 1;
            let got = normalized_magnitude(mag, sum, 100, spec_len);
            assert!((got - 1.0).abs() < 1e-4, "n={n} 得到 {got}，应为 1.0");
            // DC 与 Nyquist 不折半。
            let dc = normalized_magnitude(sum, sum, 0, spec_len);
            assert!((dc - 1.0).abs() < 1e-4, "DC 得到 {dc}");
            let nyq = normalized_magnitude(sum, sum, spec_len - 1, spec_len);
            assert!((nyq - 1.0).abs() < 1e-4, "Nyquist 得到 {nyq}");
        }
    }

    #[test]
    fn amplitude_to_db_never_returns_inf() {
        assert!(amplitude_to_db(0.0).is_finite());
        assert!(amplitude_to_db(f32::NAN).is_finite());
        assert!((amplitude_to_db(1.0) - 0.0).abs() < 1e-5);
        assert!((amplitude_to_db(0.5) + 6.020_6).abs() < 1e-3);
    }

    // ---- 平滑 ----

    /// 上升立即到位、下降按 0.8 回落（FluentFlyout 的 attack=1/decay=0.8）。
    #[test]
    fn smoothing_attacks_immediately_and_decays_slowly() {
        let mut s = vec![0.0f32; 2];
        smooth_levels(&mut s, &[1.0, 0.8], 2, 0.8);
        assert_eq!(s, vec![1.0, 0.8], "上升必须立即到位");

        // 输入归零：0.8*old + 0.2*0
        smooth_levels(&mut s, &[0.0, 0.0], 2, 0.8);
        assert!((s[0] - 0.8).abs() < 1e-6, "实际 {}", s[0]);
        assert!((s[1] - 0.64).abs() < 1e-6);
    }

    /// 同样的输入序列 → 同样的输出（确定性，可当回归基线）。
    #[test]
    fn smoothing_is_deterministic_for_a_fixed_sequence() {
        let input = [0.3f32, 0.9, 0.1, 0.0, 0.5];
        let mut s = vec![0.0f32; 1];
        let mut trace = Vec::new();
        for v in input {
            smooth_levels(&mut s, &[v], 1, 0.8);
            trace.push(s[0]);
        }
        // 手算：0.3 → 0.9(跳) → 0.8*0.9+0.2*0.1=0.74 → 0.8*0.74=0.592 → 0.592(跳? 0.5<0.592)
        // 最后一步 0.5 < 0.592 ⇒ 0.8*0.592+0.2*0.5 = 0.5736
        let want = [0.3f32, 0.9, 0.74, 0.592, 0.573_6];
        for (i, (got, w)) in trace.iter().zip(want.iter()).enumerate() {
            assert!((got - w).abs() < 1e-5, "第 {i} 步 {got} != {w}");
        }
    }

    /// 长度变化与非法值不能 panic。
    #[test]
    fn smoothing_handles_length_changes_and_garbage() {
        let mut s = vec![0.5f32; 3];
        smooth_levels(&mut s, &[f32::NAN, 2.0], 4, 0.8);
        assert_eq!(s.len(), 4);
        // NaN 按 0 处理：0 < 0.5 ⇒ 走回落分支 0.8*0.5 + 0.2*0 = 0.4
        assert!((s[0] - 0.4).abs() < 1e-6, "实际 {}", s[0]);
        assert_eq!(s[1], 1.0, "2.0 被夹到 1.0 且上升跳");
        assert_eq!(s[3], 0.0, "不足的按 0 补齐");
        // 非法 decay 回退到 0.8，不 panic。
        smooth_levels(&mut s, &[0.0, 0.0, 0.0, 0.0], 4, f32::NAN);
        assert!(s.iter().all(|v| v.is_finite()));
    }

    /// 3-tap 空间平滑必须抹平孤立尖峰、端点复制、非有限值按 0。
    /// 证伪：把卷积换成「原样复制」（`*slot = src[i]`）⇒ 尖峰不被抹平、邻点不被抬高 ⇒ 红。
    #[test]
    fn spatial_smooth_flattens_spike_and_copies_edges() {
        let mut levels = vec![0.0f32, 0.0, 1.0, 0.0, 0.0];
        spatial_smooth_levels(&mut levels);
        // [1,2,1]/4：尖峰 1.0 → 中心 0.5，两个邻点各被抬到 0.25，端点不动。
        assert!((levels[2] - 0.5).abs() < 1e-6, "尖峰应降到 0.5：{}", levels[2]);
        assert!((levels[1] - 0.25).abs() < 1e-6, "邻点应抬到 0.25：{}", levels[1]);
        assert!((levels[3] - 0.25).abs() < 1e-6, "邻点应抬到 0.25：{}", levels[3]);
        assert_eq!(levels[0], 0.0, "端点应复制原值");
        assert_eq!(levels[4], 0.0, "端点应复制原值");
    }

    /// 中心频率是几何平均（不是算术平均）。
    #[test]
    fn band_center_is_geometric_mean() {
        let e = band_edges(14);
        let c = band_center_hz(&e, 0);
        let want = ((45.0f64) * (e[1] as f64)).sqrt();
        assert!((c as f64 - want).abs() < 1e-3);
        // 几何平均一定小于算术平均（除非两端相等）。
        assert!((c as f64) < (e[0] as f64 + e[1] as f64) / 2.0);
    }

    // ---- 峰值帽（peak hold / decay）----

    /// 上升立即到位（attack 无延迟），之后保持 9 帧、再以每帧 0.04 回落。
    #[test]
    fn peak_holds_then_decays_at_the_specified_rate() {
        let mut peaks = vec![0.0f32; 1];
        let mut holds = vec![0u32; 1];

        // 一次 0.8 的攻击：峰值立即 0.8，保持 9 帧。
        peak_hold_levels(&mut peaks, &mut holds, &[0.8], 1, 9, 0.04);
        assert_eq!(peaks[0], 0.8, "攻击必须立即到位");
        assert_eq!(holds[0], 9, "保持计数必须置满");

        // 输入连续为 0：保持计数逐帧减，9 帧内峰值不动。
        for i in 0..9 {
            peak_hold_levels(&mut peaks, &mut holds, &[0.0], 1, 9, 0.04);
            assert_eq!(peaks[0], 0.8, "第 {i} 帧（保持期内）峰值不该动");
        }
        assert_eq!(holds[0], 0, "保持期结束时计数归零");

        // 之后每帧降 0.04：0.8 → 0.76 → 0.72 …
        peak_hold_levels(&mut peaks, &mut holds, &[0.0], 1, 9, 0.04);
        assert!((peaks[0] - 0.76).abs() < 1e-6, "实际 {}", peaks[0]);
        peak_hold_levels(&mut peaks, &mut holds, &[0.0], 1, 9, 0.04);
        assert!((peaks[0] - 0.72).abs() < 1e-6, "实际 {}", peaks[0]);
    }

    /// 回落不得低于输入电平（0.5 < 0.64 时峰值应降到 0.5 而不是更低）。
    #[test]
    fn peak_never_falls_below_the_current_level() {
        let mut peaks = vec![0.0f32; 1];
        let mut holds = vec![0u32; 1];
        peak_hold_levels(&mut peaks, &mut holds, &[0.8], 1, 9, 0.04);
        // 走完保持期。
        for _ in 0..9 {
            peak_hold_levels(&mut peaks, &mut holds, &[0.0], 1, 9, 0.04);
        }
        // 连续喂 0.5，峰值应被下限抬到 0.5，不会继续 0.04 掉到 0.5 以下。
        for _ in 0..20 {
            peak_hold_levels(&mut peaks, &mut holds, &[0.5], 1, 9, 0.04);
        }
        assert!((peaks[0] - 0.5).abs() < 1e-6, "实际 {}", peaks[0]);
    }

    /// 回落过程中来一个更高的电平 → 立即跳上去并重新进入保持期。
    #[test]
    fn peak_re_attacks_when_a_higher_level_arrives() {
        let mut peaks = vec![0.0f32; 1];
        let mut holds = vec![0u32; 1];
        peak_hold_levels(&mut peaks, &mut holds, &[0.8], 1, 9, 0.04);
        // 走完 9 帧保持期 + 2 帧回落，峰值此时已低于 0.8。
        for _ in 0..9 {
            peak_hold_levels(&mut peaks, &mut holds, &[0.0], 1, 9, 0.04);
        }
        for _ in 0..2 {
            peak_hold_levels(&mut peaks, &mut holds, &[0.0], 1, 9, 0.04);
        }
        let before = peaks[0];
        assert!(before < 0.8, "回落 2 帧后应低于 0.8，实际 {before}");
        // 0.9 > 当前峰值 ⇒ 立即跳到 0.9，hold 重置。
        peak_hold_levels(&mut peaks, &mut holds, &[0.9], 1, 9, 0.04);
        assert_eq!(peaks[0], 0.9);
        assert_eq!(holds[0], 9);
    }

    /// 回落途中来一个**更低但非零**的电平（未触发保持）：峰值仍走 0.04 回落，
    /// 但不被抬过该电平（与 0.5 用例一致的下界语义）。
    #[test]
    fn peak_does_not_rise_for_a_lower_input() {
        let mut peaks = vec![0.0f32; 1];
        let mut holds = vec![0u32; 1];
        peak_hold_levels(&mut peaks, &mut holds, &[1.0], 1, 9, 0.04);
        for _ in 0..9 {
            peak_hold_levels(&mut peaks, &mut holds, &[0.0], 1, 9, 0.04);
        }
        let p0 = peaks[0];
        // 喂 0.1：不触发保持，峰值只能回落或停在 0.1。
        peak_hold_levels(&mut peaks, &mut holds, &[0.1], 1, 9, 0.04);
        assert!(peaks[0] <= p0, "低输入不该把峰值抬上去");
        assert!(peaks[0] >= 0.1, "峰值不得低于输入电平");
    }

    /// 长度变化（count 变）与非法 fall 不 panic，NaN 输入按 0。
    #[test]
    fn peak_hold_handles_length_changes_and_garbage() {
        let mut peaks = vec![0.5f32; 3];
        let mut holds = vec![0u32; 3];
        peak_hold_levels(&mut peaks, &mut holds, &[f32::NAN, 2.0], 4, 9, 0.04);
        assert_eq!(peaks.len(), 4);
        assert_eq!(holds.len(), 4);
        // NaN→0，未触发攻击；2.0 被夹到 1.0 并攻击。
        assert_eq!(peaks[1], 1.0, "2.0 夹到 1.0 且立即跳");
        assert_eq!(holds[1], 9);
        // 非法 fall 回退到 0，不 panic。
        peak_hold_levels(&mut peaks, &mut holds, &[0.0; 4], 4, 9, f32::NAN);
        assert!(peaks.iter().all(|v| v.is_finite()));
    }

    /// 同样的输入序列 → 同样的峰值轨迹（确定性，可当回归基线）。
    #[test]
    fn peak_hold_is_deterministic() {
        // 12 步输入：0.3 → 0.9（重新攻击）→ 保持 9 帧（期间低电平被忽略）→ 第 12 步回落 0.04。
        let input = [0.3f32, 0.9, 0.1, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let want = [0.3f32, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.86];
        let mut peaks = vec![0.0f32; 1];
        let mut holds = vec![0u32; 1];
        let mut trace = Vec::new();
        for v in input {
            peak_hold_levels(&mut peaks, &mut holds, &[v], 1, 9, 0.04);
            trace.push(peaks[0]);
        }
        assert_eq!(trace.len(), want.len());
        for (i, (got, w)) in trace.iter().zip(want.iter()).enumerate() {
            assert!((got - w).abs() < 1e-5, "第 {i} 步 {got} != {w}");
        }
    }
}
