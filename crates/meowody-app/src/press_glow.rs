// SPDX-License-Identifier: GPL-3.0-only
//! 实验 E1（U10）：封面保亮度按压光 `press_glow_lift`（默认关，env 开关）。
//!
//! 仅在 `MEOWODY_EXPERIMENT_PRESS_GLOW=1` 时启用，把按压中的封面区域亮度按
//! `L' = L^(1 / (1 + amount))` 幂次抬升（黑仍黑、白仍白、不涂白），叠加在基础
//! 压暗层之上做 A/B；默认关闭时零开销、零行为变化。
//!
//! 处理对象是 `meowody_render::Frame` 的**预乘 BGRA** 像素；只动不透明像素
//! （`alpha == 255`）的 B/G/R 通道，避免破坏圆角软边的预乘约束。
//! LUT 摊开 `powf`：每次调用只构造 256 项映射表一次。

use std::sync::OnceLock;

/// 开启实验 E1 的环境变量（`1` / `true` / `on` / `yes`）。
pub const ENV_ENABLED: &str = "MEOWODY_EXPERIMENT_PRESS_GLOW";
/// 可选强度环境变量（夹到 1.2..=2.0；默认 1.6）。
pub const ENV_AMOUNT: &str = "MEOWODY_PRESS_GLOW_AMOUNT";
/// 默认 amount（落在 U10 规定的 1.2–2.0 区间内）。
pub const DEFAULT_AMOUNT: f32 = 1.6;
/// amount 下限 / 上限（规格：1.2–2.0 起调）。
pub const AMOUNT_MIN: f32 = 1.2;
pub const AMOUNT_MAX: f32 = 2.0;

/// 解析 env 开关与强度（纯函数，便于单测）。
pub fn amount_from_env(enabled: Option<&str>, amount: Option<&str>) -> f32 {
    let on = enabled
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
        .unwrap_or(false);
    if !on {
        return 0.0;
    }
    let parsed = amount.and_then(|s| s.trim().parse::<f32>().ok());
    match parsed {
        Some(v) if v.is_finite() => v.clamp(AMOUNT_MIN, AMOUNT_MAX),
        _ => DEFAULT_AMOUNT,
    }
}

/// 当前进程的实验强度（0.0 = 关闭）；只读一次环境变量并缓存。
pub fn experiment_amount() -> f32 {
    static AMOUNT: OnceLock<f32> = OnceLock::new();
    *AMOUNT.get_or_init(|| {
        let enabled = std::env::var(ENV_ENABLED).ok();
        let amount = std::env::var(ENV_AMOUNT).ok();
        let v = amount_from_env(enabled.as_deref(), amount.as_deref());
        if v > 0.0 {
            tracing::info!(amount = v, "实验 E1 press_glow_lift 已启用（默认关）");
        }
        v
    })
}

/// 构造 256 项亮度抬升 LUT：`L' = L^(1 / (1 + amount))`。
///
/// 端点固定：`0 → 0`、`255 → 255`（黑仍黑、白仍白）；`amount <= 0` / 非有限 → 恒等表。
pub fn lift_lut(amount: f32) -> [u8; 256] {
    let mut lut = [0u8; 256];
    if !amount.is_finite() || amount <= 0.0 {
        for (i, slot) in lut.iter_mut().enumerate() {
            *slot = i as u8;
        }
        return lut;
    }
    let exponent = 1.0 / (1.0 + amount);
    for (i, slot) in lut.iter_mut().enumerate() {
        let l = i as f32 / 255.0;
        *slot = (l.powf(exponent) * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    lut[0] = 0;
    lut[255] = 255;
    lut
}

/// 对帧内 `rect`（`x, y, w, h`，物理像素）的预乘 BGRA 像素应用 LUT 抬升。
///
/// - `amount <= 0` / 非有限、矩形为空或越界到帧外部分一律裁剪后处理；
/// - 只处理 `alpha == 255` 的不透明像素（圆角软边保持原样）。
pub fn apply_bgra_lift(
    pixels: &mut [u8],
    stride: usize,
    frame_w: u32,
    frame_h: u32,
    rect: (i32, i32, i32, i32),
    amount: f32,
) {
    if !amount.is_finite() || amount <= 0.0 || frame_w == 0 || frame_h == 0 || stride < frame_w as usize * 4 {
        return;
    }
    let (rx, ry, rw, rh) = rect;
    if rw <= 0 || rh <= 0 {
        return;
    }
    let x0 = rx.max(0).min(frame_w as i32);
    let y0 = ry.max(0).min(frame_h as i32);
    let x1 = rx.saturating_add(rw).max(0).min(frame_w as i32);
    let y1 = ry.saturating_add(rh).max(0).min(frame_h as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let lut = lift_lut(amount);
    for y in y0..y1 {
        let row = y as usize * stride;
        for x in x0..x1 {
            let off = row + x as usize * 4;
            if off + 3 >= pixels.len() {
                continue;
            }
            let a = pixels[off + 3];
            if a != 255 {
                continue;
            }
            pixels[off] = lut[pixels[off] as usize]; // B
            pixels[off + 1] = lut[pixels[off + 1] as usize]; // G
            pixels[off + 2] = lut[pixels[off + 2] as usize]; // R
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v21_press_glow_env_parsing_is_default_off_and_clamps() {
        assert_eq!(amount_from_env(None, None), 0.0);
        assert_eq!(amount_from_env(Some("0"), Some("1.6")), 0.0);
        assert_eq!(amount_from_env(Some("false"), None), 0.0);
        assert_eq!(amount_from_env(Some("1"), None), DEFAULT_AMOUNT);
        assert_eq!(amount_from_env(Some("true"), Some("bogus")), DEFAULT_AMOUNT);
        assert_eq!(amount_from_env(Some("on"), Some("1.0")), AMOUNT_MIN);
        assert_eq!(amount_from_env(Some("yes"), Some("9.0")), AMOUNT_MAX);
        assert_eq!(amount_from_env(Some("1"), Some("1.4")), 1.4);
    }

    #[test]
    fn v21_press_glow_lut_endpoints_preserved_and_midtone_lifted() {
        let lut = lift_lut(1.6);
        assert_eq!(lut[0], 0, "黑仍黑");
        assert_eq!(lut[255], 255, "白仍白");
        assert!(lut[64] > 64 && lut[128] > 128 && lut[200] > 200, "中间调必须抬亮");
        for w in lut.windows(2) {
            assert!(w[0] <= w[1], "LUT 必须单调不减");
        }
        // 恒等表：amount<=0 或 NaN
        for amount in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let id = lift_lut(amount);
            assert!(id.iter().enumerate().all(|(i, &v)| v == i as u8), "{amount}");
        }
    }

    #[test]
    fn v21_press_glow_apply_only_touches_opaque_pixels_inside_rect() {
        // 4×3 帧，stride = 4*4 字节。
        let w = 4u32;
        let h = 3u32;
        let stride = w as usize * 4;
        let mut px = vec![100u8; stride * h as usize];
        // 把每个像素设为 BGRA=(100,120,140,255)
        for p in px.as_chunks_mut::<4>().0 {
            p[0] = 100;
            p[1] = 120;
            p[2] = 140;
            p[3] = 255;
        }
        // 一个圆角软边像素（alpha=128）在 rect 内。
        px[stride + 4 + 3] = 128;
        let orig_soft = px[stride + 4..stride + 8].to_vec();
        let orig_outside = px[0..4].to_vec();
        apply_bgra_lift(&mut px, stride, w, h, (1, 1, 2, 2), 1.6);
        // (0,0) 矩形外：不变
        assert_eq!(&px[0..4], &orig_outside[..]);
        // 软边像素 alpha=128：不变（保护预乘不变量）
        assert_eq!(&px[stride + 4..stride + 8], &orig_soft[..]);
        // rect 内不透明像素 (2,1)：三通道抬亮、alpha 不变
        let off = stride + 2 * 4;
        assert!(px[off] > 100 && px[off + 1] > 120 && px[off + 2] > 140);
        assert_eq!(px[off + 3], 255);
        // rect 边界裁剪：越界矩形不 panic
        apply_bgra_lift(&mut px, stride, w, h, (-5, -5, 100, 100), 1.6);
        apply_bgra_lift(&mut px, stride, w, h, (10, 10, 2, 2), 1.6);
        let mut none = vec![100u8; 16];
        apply_bgra_lift(&mut none, 16, 4, 1, (0, 0, 4, 1), f32::NAN);
        assert!(none.iter().all(|&v| v == 100));
    }
}
