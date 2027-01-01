// SPDX-License-Identifier: GPL-3.0-only
//! 批次 5：静水柔光（封面背光）—— 状态机 + 椭圆柔光网格渲染（`MEDIA_BAR_SPEC` §3）。
//!
//! 柔光画在**封面贴图之下**、任务栏背景之上（`session::build_scene` 的 ② 与 ③ 之间），
//! 是一块从封面后方向外晕开的封面派生渐变色椭圆（三色：主色 → 水光蓝 → 暖杏）。
//!
//! # 状态机（全部纯逻辑，可单测）
//!
//! - **呼吸**：`7.2s` 正弦周期，不透明度 `0.86 ↔ 1.00`（±7%）、尺度 `0.97 ↔ 1.03`（±3%）
//!   （`MEDIA_BAR_SPEC` §3.3）；减少动效时关闭（静态 1.0/1.0）。
//! - **低频共振**：播放时随低频能量平滑抬升（亮度最多 +18%、尺寸 +5%），
//!   起振 `90ms`、回落 `480ms`；暂停时目标归零。悬停时呼吸振幅最多 +3%。
//! - **暂停收拢**：暂停时 `320ms` ease-out 收拢到 scale `0.94`、opacity `0.56` 并停掉呼吸；
//!   恢复播放 `360ms` 从当前值展开（可中断、不跳）。
//! - **切歌换色**：`160ms` 交叉（封面贴图交叉 + 柔光/声波颜色渐变交叉，同为 160ms）。
//!
//! # 渲染
//!
//! 一个以封面为锚点的椭圆网格：极角 24 段、径向 9 环，每顶点逐顶点颜色
//! （沿 x 取三色渐变、alpha 取高斯径向衰减，边缘恰好为 0）。网格尺寸取设计稿
//! `.mb-aura`：`left:-36, top:-30, width:186, height:108`（Epx，随 DPI 缩放）。
//! 全部走 `Scene::push_triangle_f32_premul` 的同一条纯色管线，不新增纹理/管线。

use meowody_core::cover_palette::CoverPalette;
use meowody_core::{Rect, dpi_or_base};
use meowody_render::{Scene, Theme};

/// v2.1 B4 实验 E2 的环境变量（默认关；设 `1`/`true`/`on`/`yes` 时仅换色中间帧改用 OKLab）。
pub const ENV_OKLAB_EXPERIMENT: &str = "MEOWODY_EXPERIMENT_OKLAB";

/// 解析 E2 开关（纯函数便于单测）。
pub fn oklab_enabled_from(value: Option<&str>) -> bool {
    value
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
        .unwrap_or(false)
}

fn oklab_experiment_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| oklab_enabled_from(std::env::var(ENV_OKLAB_EXPERIMENT).ok().as_deref()))
}

/// 切歌时柔光/底边声波颜色渐变交叉的时长（ms）。与封面交叉同为 160ms。
pub const AURA_SWAP_MS: f32 = 160.0;
/// 静息呼吸周期（ms）。
pub const AURA_BREATH_MS: f32 = 7200.0;
/// 静息呼吸的 alpha 基线（0.93 ± 0.07 → 0.86..1.00）。
pub const AURA_ALPHA_BASE: f32 = 0.93;
/// 静息呼吸的 alpha 振幅（±0.07）。
pub const AURA_BREATH_ALPHA: f32 = 0.07;
/// 静息呼吸的尺寸振幅（±3%）。
pub const AURA_BREATH_SCALE: f32 = 0.03;
/// 暂停收拢时长（ms）。
pub const AURA_GATHER_MS: f32 = 320.0;
/// 暂停恢复展开时长（ms）。
pub const AURA_RESTORE_MS: f32 = 360.0;
/// 收拢后的尺寸倍率（0.94）。
pub const AURA_GATHER_SCALE: f32 = 0.94;
/// 收拢后的不透明度（0.56）。
pub const AURA_PAUSE_ALPHA: f32 = 0.56;
/// 悬停时呼吸振幅的最大增益（+3%）。
pub const AURA_HOVER_GAIN: f32 = 0.03;
/// 低频共振起振时长（ms）。
pub const AURA_RESONANCE_ATTACK_MS: f32 = 90.0;
/// 低频共振回落时长（ms）。
pub const AURA_RESONANCE_RELEASE_MS: f32 = 480.0;
/// 暂停时低频共振随收拢一起落回 0 的时长（与 `AURA_GATHER_MS` 同档，保证暂停后及时停帧）。
pub const AURA_PAUSE_RESONANCE_MS: f32 = 320.0;
/// 低频共振的最大亮度增益（+18%）。
pub const AURA_RESONANCE_ALPHA_GAIN: f32 = 0.18;
/// 低频共振的最大尺寸增益（+5%）。
pub const AURA_RESONANCE_SCALE_GAIN: f32 = 0.05;
/// 设计稿 `.mb-aura` 相对封面矩形的左/上扩展（Epx）。
pub const AURA_LEFT_EPX: f32 = -36.0;
pub const AURA_TOP_EPX: f32 = -30.0;
/// 设计稿 `.mb-aura` 的宽高（Epx）。
pub const AURA_W_EPX: f32 = 186.0;
pub const AURA_H_EPX: f32 = 108.0;
/// 径向网格：环数（不含圆心）与极角段数。
const RING_COUNT: usize = 9;
const SEGMENT_COUNT: usize = 24;

/// 一次性推进所需的上下文（便于纯函数测试）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlowDrive {
    /// 是否处于播放暂停态（含「未播放」——播放器没在播时也收拢）。
    pub paused: bool,
    /// 当前低频能量（0..=1，由调用方从 `Bars` 低段均值给出）。
    pub low_energy: f32,
    /// 是否减少动效。
    pub reduced_motion: bool,
}

/// 静水柔光的跨帧状态。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CoverGlow {
    /// 当前显示的调色板（交叉过程中的中间值）。
    pub current: CoverPalette,
    /// 交叉起点（上一次的显示色）。
    from: CoverPalette,
    /// 交叉目标（本次封面派生色）。
    to: CoverPalette,
    /// 交叉进度 0..=1（1 = 已停在 `to`）。
    swap: f32,
    /// 呼吸时钟（ms，0..AURA_BREATH_MS）。
    phase_ms: f32,
    /// 收拢进度 0..=1（1 = 完全收拢）。
    gather: f32,
    /// 平滑后的低频共振 0..=1。
    resonance: f32,
}

impl CoverGlow {
    /// 以给定调色板起步（已稳定，无交叉；从展开态开始，暂停时按 320ms 收拢）。
    /// `phase_ms` 为呼吸时钟初相。
    pub fn new(palette: CoverPalette, phase_ms: f32) -> Self {
        let phase = if phase_ms.is_finite() {
            phase_ms.rem_euclid(AURA_BREATH_MS)
        } else {
            0.0
        };
        Self {
            current: palette,
            from: palette,
            to: palette,
            swap: 1.0,
            phase_ms: phase,
            gather: 0.0,
            resonance: 0.0,
        }
    }

    /// 换色目标：与当前目标不同才启动 160ms 交叉；从**当前显示色**出发。
    pub fn set_palette(&mut self, target: CoverPalette) -> bool {
        if target.main == self.to.main && target.accent == self.to.accent {
            return false;
        }
        self.from = self.current;
        self.to = target;
        self.swap = 0.0;
        true
    }

    /// 立即切到某调色板（无过渡；用于关闭后重开/初始化）。
    pub fn snap_palette(&mut self, target: CoverPalette) {
        self.from = target;
        self.to = target;
        self.current = target;
        self.swap = 1.0;
    }

    /// 目标调色板（交叉终点）。
    pub fn target(&self) -> CoverPalette {
        self.to
    }

    /// 推进 `dt_ms`（夹到 0..=250ms，防休眠后跳变）。返回本拍状态是否发生变化。
    pub fn advance(&mut self, dt_ms: f32, drive: GlowDrive) -> bool {
        let dt = if dt_ms.is_finite() {
            dt_ms.clamp(0.0, 250.0)
        } else {
            0.0
        };
        let mut changed = false;

        // 0) 减少动效：换色即时（≤1 帧），不做 160ms 交叉。
        if drive.reduced_motion && self.swap < 1.0 {
            self.current = self.to;
            self.swap = 1.0;
            changed = true;
        }
        // 1) 颜色交叉（正常动效 160ms）。
        if self.swap < 1.0 {
            self.swap = (self.swap + dt / AURA_SWAP_MS).min(1.0);
            let t = ease_out_cubic(self.swap);
            // v2.1 B4 实验 E2（U9）：默认 sRGB 线性；env 打开时仅中间帧改用 OKLab。
            self.current = if oklab_experiment_enabled() {
                CoverPalette::lerp_oklab(&self.from, &self.to, t)
            } else {
                CoverPalette::lerp(&self.from, &self.to, t)
            };
            changed = true;
        } else if self.current.main != self.to.main || self.current.accent != self.to.accent {
            self.current = self.to;
            changed = true;
        }

        // 2) 收拢 / 共振 / 呼吸：减少动效时全部直通静态。
        if drive.reduced_motion {
            let g = if drive.paused { 1.0 } else { 0.0 };
            if (self.gather - g).abs() > 1e-6 {
                self.gather = g;
                changed = true;
            }
            if self.resonance != 0.0 {
                self.resonance = 0.0;
                changed = true;
            }
            self.phase_ms = 0.0;
            return changed;
        }

        let g_target = if drive.paused { 1.0 } else { 0.0 };
        if (self.gather - g_target).abs() > 1e-6 {
            let dur = if g_target > self.gather {
                AURA_GATHER_MS
            } else {
                AURA_RESTORE_MS
            };
            self.gather = approach_linear(self.gather, g_target, dt, dur);
            changed = true;
        } else if self.gather != g_target {
            self.gather = g_target;
            changed = true;
        }

        let r_target = if drive.paused {
            0.0
        } else {
            resonance_target(drive.low_energy)
        };
        if (self.resonance - r_target).abs() > 1e-5 {
            if drive.paused {
                // 暂停：共振随收拢一起快速落回，线性收尾到 0 —— 指数尾巴会让
                // `animating` 多拖好几秒，暂停后无法准时停帧（AC-4.5 / AC-NF1.1）。
                self.resonance = approach_linear(self.resonance, 0.0, dt, AURA_PAUSE_RESONANCE_MS);
                if self.resonance < 1e-3 {
                    self.resonance = 0.0;
                }
            } else {
                let dur = if r_target > self.resonance {
                    AURA_RESONANCE_ATTACK_MS
                } else {
                    AURA_RESONANCE_RELEASE_MS
                };
                let k = 1.0 - (-dt / dur).exp();
                self.resonance = (self.resonance + (r_target - self.resonance) * k).clamp(0.0, 1.0);
                if (self.resonance - r_target).abs() < 1e-4 {
                    self.resonance = r_target;
                }
            }
            changed = true;
        }

        // 暂停时呼吸时钟冻结：收拢完成后相位不再推进，`advance` 返回 `false`，
        // 主循环据此停帧；恢复播放从原相位自然接上（不跳、不重新从 0 起）。
        if !drive.paused {
            let next_phase = (self.phase_ms + dt).rem_euclid(AURA_BREATH_MS);
            if (next_phase - self.phase_ms).abs() > 1e-5 {
                self.phase_ms = next_phase;
                changed = true;
            }
        }
        changed
    }

    /// 呼吸相位 `-1..=1`（减少动效恒 0）。
    pub fn breath(&self, reduced_motion: bool) -> f32 {
        if reduced_motion {
            return 0.0;
        }
        (self.phase_ms / AURA_BREATH_MS * std::f32::consts::TAU).sin()
    }

    /// 收拢进度 0..=1。
    #[cfg(test)]
    pub fn gather(&self) -> f32 {
        self.gather
    }

    /// 低频共振 0..=1。
    #[cfg(test)]
    pub fn resonance(&self) -> f32 {
        self.resonance
    }

    /// 仅测试：不带悬停增益的尺寸倍率。
    #[cfg(test)]
    pub fn scale(&self, reduced_motion: bool) -> f32 {
        self.scale_with_hover(reduced_motion, 0.0)
    }

    /// 仅测试：不带悬停增益的不透明度。
    #[cfg(test)]
    pub fn alpha(&self, reduced_motion: bool) -> f32 {
        self.alpha_with_hover(reduced_motion, 0.0)
    }

    /// 带悬停增益的尺寸倍率；减少动效：1.0（暂停 0.94）。
    pub fn scale_with_hover(&self, reduced_motion: bool, hover: f32) -> f32 {
        if reduced_motion {
            return lerp_f32(1.0, AURA_GATHER_SCALE, self.gather);
        }
        let hover = if hover.is_finite() { hover.clamp(0.0, 1.0) } else { 0.0 };
        let breath = self.breath(false);
        let s_live = 1.0
            + AURA_BREATH_SCALE * (1.0 + AURA_HOVER_GAIN * hover) * breath
            + AURA_RESONANCE_SCALE_GAIN * self.resonance;
        // gather: 0 = 展开（播放），1 = 收拢（暂停）。
        lerp_f32(s_live, AURA_GATHER_SCALE, self.gather)
    }

    /// 带悬停增益的不透明度；减少动效：1.0（暂停 0.56）。
    pub fn alpha_with_hover(&self, reduced_motion: bool, hover: f32) -> f32 {
        if reduced_motion {
            return lerp_f32(1.0, AURA_PAUSE_ALPHA, self.gather);
        }
        let hover = if hover.is_finite() { hover.clamp(0.0, 1.0) } else { 0.0 };
        let breath = self.breath(false);
        let a_live = (AURA_ALPHA_BASE + AURA_BREATH_ALPHA * (1.0 + AURA_HOVER_GAIN * hover) * breath)
            * (1.0 + AURA_RESONANCE_ALPHA_GAIN * self.resonance);
        lerp_f32(a_live, AURA_PAUSE_ALPHA, self.gather).clamp(0.0, 1.0)
    }

    /// 是否还需要继续出帧（决定 `Session` 的 busy 判定）。
    ///
    /// 减少动效：只有颜色交叉未完成时需要；正常：呼吸在可见且启用时永远需要。
    pub fn animating(&self, drive: GlowDrive) -> bool {
        if self.swap < 1.0 {
            return true;
        }
        if drive.paused {
            // 暂停收拢完成后静止（呼吸停、共振归零）。
            return (self.gather - 1.0).abs() > 1e-4 || self.resonance > 1e-4;
        }
        // 播放中：正常动效持续呼吸；减少动效只有换色（已即时完成）时才停帧。
        if drive.reduced_motion {
            // 减少动效下 gather 直通：播放 0、暂停 1；到目标即静止。
            return self.gather.abs() > 1e-4 || self.resonance > 1e-4;
        }
        true
    }
}

/// 低频能量 → 共振目标（0..=1）。低阈值以下不振，超过 0.75 饱和。
pub fn resonance_target(low_energy: f32) -> f32 {
    let e = if low_energy.is_finite() {
        low_energy.clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((e - 0.10) / 0.65).clamp(0.0, 1.0)
}

/// 线性趋近：`dt_ms` 内走完 `dur_ms` 的全程，到达即精确落在目标上。
fn approach_linear(current: f32, target: f32, dt_ms: f32, dur_ms: f32) -> f32 {
    if dur_ms <= 0.0 || !dur_ms.is_finite() {
        return target;
    }
    let step = dt_ms / dur_ms;
    let delta = target - current;
    if delta.abs() <= step {
        target
    } else {
        current + delta.signum() * step
    }
}

fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    a + (b - a) * t
}

/// `1 - (1 - t)^3`：切歌换色的缓出曲线（统一走 core eases）。
pub fn ease_out_cubic(t: f32) -> f32 {
    meowody_core::out_cubic(t)
}

/// 从 `Bars` 取低频能量（前 1/4 频带均值，夹 0..=1）。
pub fn low_band_energy(levels: &[f32]) -> f32 {
    if levels.is_empty() {
        return 0.0;
    }
    let n = (levels.len() / 4).max(1).min(levels.len());
    let sum: f32 = levels[..n]
        .iter()
        .map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 })
        .sum();
    (sum / n as f32).clamp(0.0, 1.0)
}

/// 柔光三色渐变（sRGB 0..=255）：取封面调色板的 `wave_stops`（深/浅各一套）。
pub fn aura_stops(palette: &CoverPalette, dark: bool) -> [[u8; 3]; 3] {
    palette.wave_stops(dark)
}

/// 一次柔光绘制所需输入（一次性快照）。
#[derive(Debug, Clone, Copy)]
pub struct AuraPaint<'a> {
    /// 封面绘制矩形（`cover_draw_rect` 的结果，物理像素）。
    pub cover: Rect,
    /// 当前主题（只用 `dark`）。
    pub theme: &'a Theme,
    /// 当前调色板（交叉中的中间值）。
    pub palette: CoverPalette,
    /// 当前柔光状态。
    pub glow: &'a CoverGlow,
    /// 是否减少动效。
    pub reduced_motion: bool,
    /// 当前 DPI。
    pub dpi: u32,
    /// 悬停缓动进度 0..=1（`Session::hover_progress`，用于呼吸振幅 +3% 的微增）。
    pub hover: f32,
}

/// 把柔光椭圆推进场景（画在封面之下）。返回写入的顶点数。
pub fn draw_cover_glow(scene: &mut Scene, paint: &AuraPaint<'_>) -> usize {
    if scene.width == 0 || scene.height == 0 {
        return 0;
    }
    let dpi = dpi_or_base(paint.dpi);
    let epx = dpi as f32 / 96.0;
    let cover = paint.cover;
    if cover.w <= 0 || cover.h <= 0 {
        return 0;
    }
    let alpha = paint.glow.alpha_with_hover(paint.reduced_motion, paint.hover);
    if alpha <= 0.0 {
        return 0;
    }
    let scale = paint.glow.scale_with_hover(paint.reduced_motion, paint.hover).max(0.05);
    let stops = aura_stops(&paint.palette, paint.theme.dark);
    // 网格框：设计稿 .mb-aura 相对封面左上角 (-36, -30)、186×108 Epx。
    let box_w = AURA_W_EPX * epx;
    let box_h = AURA_H_EPX * epx;
    let cx = cover.x as f32 + (AURA_LEFT_EPX + AURA_W_EPX * 0.5) * epx;
    let cy = cover.y as f32 + (AURA_TOP_EPX + AURA_H_EPX * 0.5) * epx;
    let rx = (box_w * 0.5 * scale).max(0.5);
    let ry = (box_h * 0.5 * scale).max(0.5);
    push_glow_mesh(scene, cx, cy, rx, ry, &stops, alpha)
}

fn push_glow_mesh(scene: &mut Scene, cx: f32, cy: f32, rx: f32, ry: f32, stops: &[[u8; 3]; 3], alpha: f32) -> usize {
    let before = scene.vertices.len();
    let base_alpha = alpha.clamp(0.0, 1.0);
    // 径向衰减：中心 1，边缘 0（(e^{-3r²} - e^{-3}) / (1 - e^{-3})）。
    let edge = (-3.0f32).exp();
    let radial = |r: f32| -> f32 {
        if r >= 1.0 {
            0.0
        } else {
            let g = ((-3.0 * r * r).exp() - edge) / (1.0 - edge);
            g.clamp(0.0, 1.0)
        }
    };
    let point = |r: f32, theta: f32| -> ((f32, f32), [f32; 4]) {
        let (s, c) = theta.sin_cos();
        let px = cx + rx * r * c;
        let py = cy + ry * r * s;
        let t = (0.5 + 0.5 * r * c).clamp(0.0, 1.0);
        let rgb = gradient3(stops, t);
        let a = base_alpha * radial(r);
        // 预乘：颜色 × alpha。
        let col = [rgb[0] / 255.0 * a, rgb[1] / 255.0 * a, rgb[2] / 255.0 * a, a];
        ((px, py), col)
    };
    let center = point(0.0, 0.0);
    for ring in 0..RING_COUNT {
        let r0 = ring as f32 / RING_COUNT as f32;
        let r1 = (ring + 1) as f32 / RING_COUNT as f32;
        for seg in 0..SEGMENT_COUNT {
            let t0 = seg as f32 / SEGMENT_COUNT as f32 * std::f32::consts::TAU;
            let t1 = (seg + 1) as f32 / SEGMENT_COUNT as f32 * std::f32::consts::TAU;
            if ring == 0 {
                let p1 = point(r1, t0);
                let p2 = point(r1, t1);
                scene.push_triangle_f32_premul(center.0, p1.0, p2.0, [center.1, p1.1, p2.1]);
            } else {
                let p00 = point(r0, t0);
                let p01 = point(r0, t1);
                let p10 = point(r1, t0);
                let p11 = point(r1, t1);
                scene.push_triangle_f32_premul(p00.0, p10.0, p11.0, [p00.1, p10.1, p11.1]);
                scene.push_triangle_f32_premul(p00.0, p11.0, p01.0, [p00.1, p11.1, p01.1]);
            }
        }
    }
    scene.vertices.len() - before
}

/// 三停靠点线性渐变：`t ∈ [0,0.5]` 在 0→1 之间，`[0.5,1]` 在 1→2 之间。
pub fn gradient3(stops: &[[u8; 3]; 3], t: f32) -> [f32; 3] {
    let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    let (a, b, u) = if t <= 0.5 {
        (stops[0], stops[1], t * 2.0)
    } else {
        (stops[1], stops[2], (t - 0.5) * 2.0)
    };
    let mix = |i: usize| -> f32 { a[i] as f32 + (b[i] as f32 - a[i] as f32) * u };
    [mix(0), mix(1), mix(2)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pal(r: u8, g: u8, b: u8) -> CoverPalette {
        CoverPalette {
            main: [r, g, b],
            accent: [250, 200, 150],
            from_cover: true,
        }
    }

    #[test]
    fn aura_animates_while_playing_normal_motion() {
        let mut g = CoverGlow::new(CoverPalette::fallback(), 0.0);
        let drive = GlowDrive {
            paused: false,
            low_energy: 0.0,
            reduced_motion: false,
        };
        assert!(g.animating(drive), "正常动效播放中应持续呼吸");
        let a0 = g.alpha(false);
        g.advance(1300.0, drive);
        let a1 = g.alpha(false);
        assert!((a0 - a1).abs() > 0.01, "呼吸应改变亮度: {a0} -> {a1}");
    }

    #[test]
    fn reduced_motion_is_static_and_settles() {
        let mut g = CoverGlow::new(CoverPalette::fallback(), 0.0);
        let drive = GlowDrive {
            paused: false,
            low_energy: 0.8,
            reduced_motion: true,
        };
        let a0 = g.alpha(true);
        g.advance(100.0, drive);
        assert_eq!(a0, g.alpha(true));
        assert_eq!(g.breath(true), 0.0);
        assert_eq!(g.resonance(), 0.0);
        assert!(!g.animating(drive), "减少动效且无交叉时不应继续出帧");
        assert!((g.alpha(true) - 1.0).abs() < 1e-6, "减少动效播放中应为静态 1.0");
        assert!((g.scale(true) - 1.0).abs() < 1e-6, "减少动效播放中尺度应为 1.0");
    }

    #[test]
    fn pause_gathers_to_094_scale_and_056_opacity() {
        let mut g = CoverGlow::new(CoverPalette::fallback(), 0.25 * AURA_BREATH_MS);
        let playing = GlowDrive {
            paused: false,
            low_energy: 0.0,
            reduced_motion: false,
        };
        g.advance(16.0, playing);
        let s_before = g.scale(false);
        let a_before = g.alpha(false);
        assert!(a_before > 0.9, "播放中亮度应接近 0.9+: {a_before}");
        g.advance(
            160.0,
            GlowDrive {
                paused: true,
                ..playing
            },
        );
        assert!(
            g.animating(GlowDrive {
                paused: true,
                ..playing
            }),
            "收拢中应继续出帧"
        );
        assert!(
            g.scale(false) < s_before && g.scale(false) > 0.94,
            "收拢应平滑进行: {}",
            g.scale(false)
        );
        g.advance(
            200.0,
            GlowDrive {
                paused: true,
                ..playing
            },
        );
        let s_paused = g.scale(false);
        assert!((s_paused - 0.94).abs() < 1e-4, "暂停后尺寸应收拢到 0.94: {s_paused}");
        assert!(
            (g.alpha(false) - 0.56).abs() < 1e-4,
            "暂停后不透明度应为 0.56: {}",
            g.alpha(false)
        );
        // 收拢完成后静止：不再呼吸、不再出帧。
        let s1 = g.scale(false);
        let a1 = g.alpha(false);
        assert!(
            !g.animating(GlowDrive {
                paused: true,
                ..playing
            }),
            "暂停收拢完成后应停帧"
        );
        g.advance(
            900.0,
            GlowDrive {
                paused: true,
                ..playing
            },
        );
        assert_eq!(s1, g.scale(false));
        assert_eq!(a1, g.alpha(false));
        // 恢复播放 360ms 内从当前值展开（可中断、不跳）。
        g.advance(180.0, playing);
        let mid = g.scale(false);
        assert!(mid > 0.94 && mid < 1.04, "恢复中途应在端点之间: {mid}");
        assert!(g.animating(playing));
        g.advance(190.0, playing);
        assert!(g.gather() < 1e-6, "恢复播放后应完全展开: gather={}", g.gather());
    }

    #[test]
    fn low_frequency_resonance_attacks_and_releases() {
        let drive = GlowDrive {
            paused: false,
            low_energy: 0.75,
            reduced_motion: false,
        };
        let mut g = CoverGlow::new(CoverPalette::fallback(), 0.0);
        g.advance(90.0, drive);
        let up = g.resonance();
        assert!(up > 0.6, "90ms 起振后共振应明显: {up}");
        assert!(g.alpha(false) > AURA_ALPHA_BASE + 0.06, "共振应提亮");
        // 按真实帧推进（单拍 dt 被夹到 250ms）：约 1s 后回落到 0.1 以下。
        let quiet = GlowDrive {
            paused: false,
            low_energy: 0.0,
            reduced_motion: false,
        };
        for _ in 0..3 {
            g.advance(250.0, quiet);
            assert!(g.resonance() > 0.0, "低频消失后应平滑回落而非瞬跳");
        }
        g.advance(250.0, quiet);
        assert!(g.resonance() < 0.1, "低频消失约 1s 后应回落: {}", g.resonance());
    }

    #[test]
    fn resonance_threshold_deadband() {
        assert_eq!(resonance_target(0.0), 0.0);
        assert_eq!(resonance_target(0.08), 0.0);
        assert!(resonance_target(0.4) > 0.3);
        assert_eq!(resonance_target(1.0), 1.0);
        assert_eq!(resonance_target(f32::NAN), 0.0);
    }

    #[test]
    fn palette_swap_crossfades_in_160ms_and_is_lerped() {
        let mut g = CoverGlow::new(pal(20, 200, 200), 0.0);
        let target = pal(240, 100, 60);
        assert!(g.set_palette(target));
        assert!(g.animating(GlowDrive {
            paused: false,
            low_energy: 0.0,
            reduced_motion: true
        }));
        g.advance(
            80.0,
            GlowDrive {
                paused: false,
                low_energy: 0.0,
                reduced_motion: true,
            },
        );
        let mid = g.current.main;
        // 减少动效时换色是即时的（≤1 帧）。
        assert_eq!(mid, [240, 100, 60], "减少动效换色应即时完成");
        assert!(!g.animating(GlowDrive {
            paused: false,
            low_energy: 0.0,
            reduced_motion: true
        }));
        // 正常动效：80ms 中途应为中间色，160ms 到终点。
        let mut g = CoverGlow::new(pal(20, 200, 200), 0.0);
        g.set_palette(target);
        let drive = GlowDrive {
            paused: false,
            low_energy: 0.0,
            reduced_motion: false,
        };
        g.advance(80.0, drive);
        let mid = g.current.main;
        assert!(mid[0] > 20 && mid[0] < 240, "中途应为主色之间: {mid:?}");
        g.advance(120.0, drive);
        assert_eq!(g.current.main, [240, 100, 60]);
        // 再设同一目标不重复启动。
        assert!(!g.set_palette(target));
    }

    #[test]
    fn mid_swap_new_target_starts_from_current_display_color() {
        let mut g = CoverGlow::new(pal(0, 0, 0), 0.0);
        g.set_palette(pal(200, 0, 0));
        g.advance(
            80.0,
            GlowDrive {
                paused: false,
                low_energy: 0.0,
                reduced_motion: false,
            },
        );
        let before = g.current.main;
        g.set_palette(pal(0, 0, 200));
        assert_eq!(g.current.main, before, "起点应保持当前显示色，不跳回旧端点");
        assert!(before[0] > 0, "此时应已离开纯黑");
    }

    #[test]
    fn low_band_energy_is_bounded_and_nan_safe() {
        assert_eq!(low_band_energy(&[]), 0.0);
        assert_eq!(low_band_energy(&[f32::NAN]), 0.0);
        // 非有限值按「无能量」处理（0）；低段均值夹到 0..=1。
        assert_eq!(low_band_energy(&[f32::INFINITY, f32::NEG_INFINITY, 2.0, -3.0]), 0.0);
        assert_eq!(low_band_energy(&[2.0, 3.0, 4.0, 5.0]), 1.0);
        let e = low_band_energy(&[0.8, 0.6, 0.4, 0.2, 0.0, 0.0, 0.0, 0.0]);
        assert!((e - 0.7).abs() < 1e-6, "前 1/4（2 个）均值应为 0.7，实得 {e}");
    }

    #[test]
    fn gradient3_hits_stops_and_midpoint() {
        let stops = [[10, 20, 30], [110, 120, 130], [210, 220, 230]];
        assert_eq!(gradient3(&stops, 0.0), [10.0, 20.0, 30.0]);
        assert_eq!(gradient3(&stops, 0.5), [110.0, 120.0, 130.0]);
        assert_eq!(gradient3(&stops, 1.0), [210.0, 220.0, 230.0]);
        assert_eq!(gradient3(&stops, -5.0), [10.0, 20.0, 30.0]);
        assert_eq!(gradient3(&stops, f32::NAN), [10.0, 20.0, 30.0]);
        let q = gradient3(&stops, 0.25);
        assert_eq!(q, [60.0, 70.0, 80.0]);
    }

    #[test]
    fn glow_draws_inside_expected_ellipse_box_and_respects_dpi() {
        let theme = Theme::DARK;
        let glow = CoverGlow::new(CoverPalette::fallback(), 0.0);
        let cover = Rect::from_xywh(100, 100, 72, 72);
        let mut scene = Scene::new(480, 480);
        let n = draw_cover_glow(
            &mut scene,
            &AuraPaint {
                cover,
                theme: &theme,
                palette: CoverPalette::fallback(),
                glow: &glow,
                reduced_motion: false,
                dpi: 144,
                hover: 0.0,
            },
        );
        assert!(n > 0);
        assert_eq!(n % 3, 0);
        // 半透明顶点：alpha 在 (0,1] 之间，且颜色为预乘（RGB <= A）。
        let mut nonzero = 0;
        for v in &scene.vertices {
            assert!(v.color.iter().all(|c| c.is_finite()));
            if v.color[3] > 0.01 {
                nonzero += 1;
                assert!(
                    v.color[0] <= v.color[3] + 1e-5
                        && v.color[1] <= v.color[3] + 1e-5
                        && v.color[2] <= v.color[3] + 1e-5
                );
            }
        }
        assert!(nonzero > 100, "应有大量可见顶点");
        // 顶点全部落在设计稿椭圆外接框内（含呼吸/共振余量）。
        let dpi = 144;
        let epx = 2.0;
        let cx = cover.x as f32 + (AURA_LEFT_EPX + AURA_W_EPX * 0.5) * epx;
        let cy = cover.y as f32 + (AURA_TOP_EPX + AURA_H_EPX * 0.5) * epx;
        let rx_max = AURA_W_EPX * 0.5 * epx * 1.12;
        let ry_max = AURA_H_EPX * 0.5 * epx * 1.12;
        for v in &scene.vertices {
            let x = (v.ndc[0] + 1.0) * 0.5 * scene.width as f32;
            let y = (1.0 - v.ndc[1]) * 0.5 * scene.height as f32;
            assert!(x >= cx - rx_max - 0.01 && x <= cx + rx_max + 0.01, "x={x} 越界");
            assert!(y >= cy - ry_max - 0.01 && y <= cy + ry_max + 0.01, "y={y} 越界");
        }
        let _ = dpi;
    }

    #[test]
    fn glow_soft_edge_is_transparent_and_center_is_stronger() {
        let theme = Theme::DARK;
        let glow = CoverGlow::new(CoverPalette::fallback(), 0.0);
        let cover = Rect::from_xywh(100, 100, 72, 72);
        let mut scene = Scene::new(480, 480);
        draw_cover_glow(
            &mut scene,
            &AuraPaint {
                cover,
                theme: &theme,
                palette: CoverPalette::fallback(),
                glow: &glow,
                reduced_motion: true,
                dpi: 96,
                hover: 0.0,
            },
        );
        let max_a = scene.vertices.iter().map(|v| v.color[3]).fold(0.0f32, f32::max);
        let min_a = scene.vertices.iter().map(|v| v.color[3]).fold(1.0f32, f32::min);
        assert!(max_a > 0.8, "中心亮度应接近基线: {max_a}");
        assert!(min_a < 0.01, "最外环应透明: {min_a}");
    }

    #[test]
    fn glow_draw_is_safe_for_degenerate_input() {
        let theme = Theme::LIGHT;
        let glow = CoverGlow::new(CoverPalette::fallback(), 0.0);
        let mut scene = Scene::new(0, 0);
        assert_eq!(
            draw_cover_glow(
                &mut scene,
                &AuraPaint {
                    cover: Rect::from_xywh(0, 0, 10, 10),
                    theme: &theme,
                    palette: CoverPalette::fallback(),
                    glow: &glow,
                    reduced_motion: false,
                    dpi: 0,
                    hover: 0.0
                }
            ),
            0
        );
        let mut scene = Scene::new(100, 100);
        assert_eq!(
            draw_cover_glow(
                &mut scene,
                &AuraPaint {
                    cover: Rect::ZERO,
                    theme: &theme,
                    palette: CoverPalette::fallback(),
                    glow: &glow,
                    reduced_motion: false,
                    dpi: 0,
                    hover: 0.0
                }
            ),
            0
        );
    }

    #[test]
    fn v21_oklab_experiment_env_parsing_is_default_off() {
        assert!(!oklab_enabled_from(None));
        assert!(!oklab_enabled_from(Some("0")));
        assert!(!oklab_enabled_from(Some("false")));
        assert!(!oklab_enabled_from(Some("")));
        assert!(oklab_enabled_from(Some("1")));
        assert!(oklab_enabled_from(Some("true")));
        assert!(oklab_enabled_from(Some(" ON ")));
        assert!(oklab_enabled_from(Some("yes")));
    }
}
