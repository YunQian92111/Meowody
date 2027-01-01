// SPDX-License-Identifier: GPL-3.0-only
//! 最小缓动函数集（U4）。
//!
//! 只收 `out_cubic` / `in_quad` / `in_out_sine` 三个纯函数：
//! - 非有限输入（NaN / ±∞）→ `0.0`；
//! - 其它输入先 clamp 到 `0.0..=1.0`；
//! - 端点 `0 → 0`、`1 → 1`，全程单调。
//!
//! 不收 `out_back` / `cubic_bezier`；歌词换句 / 切歌的弹簧（允许克制过冲）
//! 由单独的 `spring` 模块解析求解，本模块的缓动保持单调、供其它 UI 使用。

/// ease-out cubic：`1 - (1 - t)^3`。
///
/// 精确按 `1 - inv * inv * inv` 计算，保持与旧 `cover_fade_ease` 逐位一致（ULP 锁点）。
#[inline]
pub fn out_cubic(t: f32) -> f32 {
    if !t.is_finite() {
        return 0.0;
    }
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

/// ease-in quad：`t^2`。
#[inline]
pub fn in_quad(t: f32) -> f32 {
    if !t.is_finite() {
        return 0.0;
    }
    let t = t.clamp(0.0, 1.0);
    t * t
}

/// ease-in-out sine：`0.5 - 0.5 * cos(pi * t)`。
#[inline]
pub fn in_out_sine(t: f32) -> f32 {
    if !t.is_finite() {
        return 0.0;
    }
    let t = t.clamp(0.0, 1.0);
    0.5 - 0.5 * (std::f32::consts::PI * t).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_and_anchors_match_spec() {
        assert_eq!(out_cubic(0.0), 0.0);
        assert_eq!(out_cubic(1.0), 1.0);
        assert!((out_cubic(0.5) - 0.875).abs() < 1e-6);
        assert!((out_cubic(0.25) - 0.578125).abs() < 1e-6);
        assert!((out_cubic(0.75) - 0.984375).abs() < 1e-6);

        assert_eq!(in_quad(0.0), 0.0);
        assert_eq!(in_quad(1.0), 1.0);
        assert!((in_quad(0.5) - 0.25).abs() < 1e-6);

        assert_eq!(in_out_sine(0.0), 0.0);
        assert!((in_out_sine(1.0) - 1.0).abs() < 1e-6);
        assert!((in_out_sine(0.5) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn non_finite_and_out_of_range_are_safe() {
        for f in [out_cubic as fn(f32) -> f32, in_quad, in_out_sine] {
            assert_eq!(f(f32::NAN), 0.0);
            assert_eq!(f(f32::INFINITY), 0.0);
            assert_eq!(f(f32::NEG_INFINITY), 0.0);
            assert_eq!(f(-1.0), 0.0);
            assert!((f(2.0) - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn all_three_are_monotonic() {
        for f in [out_cubic as fn(f32) -> f32, in_quad, in_out_sine] {
            let mut prev = f(0.0);
            for i in 1..=200 {
                let cur = f(i as f32 / 200.0);
                assert!(cur + 1e-6 >= prev, "非单调：i={i} prev={prev} cur={cur}");
                prev = cur;
            }
        }
    }

    #[test]
    fn out_cubic_matches_artwork_ulp_lock_values() {
        // 与 artwork.rs 既有锁点相同的算式：inv*inv*inv（不能换 powi(3)，ULP 可能不同）。
        for bits in 0..=1000u32 {
            let t = bits as f32 / 1000.0;
            let inv = 1.0 - t;
            let want = 1.0 - inv * inv * inv;
            assert_eq!(out_cubic(t).to_bits(), want.to_bits(), "t={t}");
        }
    }
}
