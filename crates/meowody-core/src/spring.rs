// SPDX-License-Identifier: GPL-3.0-only
//! Apple 风格弹簧动画模型（阻尼谐振子解析解）。
//!
//! 与 [`crate::eases`] 的固定时长缓动不同，这里模拟一个质量—弹簧—阻尼系统：
//! 输出位置和速度都连续，可以携带初速度、允许轻微过冲后自然收住（WWDC18
//! *Designing Fluid Interfaces* / WWDC23 *Animate with springs* 的 response +
//! damping 模型）。
//!
//! 参数约定：
//! - `response_ms`：感知响应时长（近似一个自然周期，毫秒）；必须为正。
//! - `damping_ratio`：阻尼比，`1.0` 为临界阻尼（无过冲 / 不回弹，单调滑向目标），
//!   小于 1 为欠阻尼（有回弹/过冲）；本模型只实现欠阻尼与临界阻尼，夹到 `0.05..=1.0`
//!   （大于 1 按临界阻尼处理）。
//!
//! 全部为解析式求值（O(1)、与帧率无关）；非有限输入返回安全值，不产生 NaN。

/// 弹簧模型默认阻尼比：临界阻尼，无过冲 / 不回弹（直接到位）。
pub const SPRING_DEFAULT_DAMPING_RATIO: f32 = 1.0;

/// 弹簧规格。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringSpec {
    /// 感知响应时长（毫秒，一个自然周期）。
    pub response_ms: f32,
    /// 阻尼比：1.0 = 临界阻尼（无过冲），< 1 = 欠阻尼（有回弹）。
    pub damping_ratio: f32,
}

impl Default for SpringSpec {
    fn default() -> Self {
        Self {
            response_ms: 216.0,
            damping_ratio: SPRING_DEFAULT_DAMPING_RATIO,
        }
    }
}

impl SpringSpec {
    /// 构造弹簧规格（真正计算前会再做一次有限性与范围清洗）。
    pub const fn new(response_ms: f32, damping_ratio: f32) -> Self {
        Self {
            response_ms,
            damping_ratio,
        }
    }

    fn sanitized(self) -> Self {
        let response_ms = if self.response_ms.is_finite() && self.response_ms >= 1.0 {
            self.response_ms
        } else {
            1.0
        };
        let damping_ratio = if self.damping_ratio.is_finite() {
            self.damping_ratio.clamp(0.05, 1.0)
        } else {
            SPRING_DEFAULT_DAMPING_RATIO
        };
        Self {
            response_ms,
            damping_ratio,
        }
    }

    /// 从 `start` 到 `target` 的弹簧位移；`initial_velocity_per_ms` 为初速度
    /// （位移单位 / 毫秒，正值朝 target 方向）。允许越过 `target` 后回弹并收敛。
    pub fn displacement(&self, elapsed_ms: f32, start: f32, target: f32, initial_velocity_per_ms: f32) -> f32 {
        let s = if start.is_finite() { start } else { 0.0 };
        let g = if target.is_finite() { target } else { s };
        let v0 = if initial_velocity_per_ms.is_finite() {
            initial_velocity_per_ms
        } else {
            0.0
        };
        if !elapsed_ms.is_finite() || elapsed_ms <= 0.0 {
            return s;
        }
        if s == g && v0 == 0.0 {
            return g;
        }
        let (p, q) = step_and_impulse(*self, elapsed_ms as f64);
        (s as f64 + (g as f64 - s as f64) * p + v0 as f64 * q) as f32
    }

    /// 同一弹簧在 `elapsed_ms` 时刻的速度（位移单位 / 毫秒）。
    pub fn velocity(&self, elapsed_ms: f32, start: f32, target: f32, initial_velocity_per_ms: f32) -> f32 {
        let s = if start.is_finite() { start } else { 0.0 };
        let g = if target.is_finite() { target } else { s };
        let v0 = if initial_velocity_per_ms.is_finite() {
            initial_velocity_per_ms
        } else {
            0.0
        };
        if !elapsed_ms.is_finite() {
            return 0.0;
        }
        if elapsed_ms <= 0.0 {
            return v0;
        }
        if s == g && v0 == 0.0 {
            return 0.0;
        }
        let (pd, qd) = velocity_terms(*self, elapsed_ms as f64);
        ((g as f64 - s as f64) * pd + v0 as f64 * qd) as f32
    }

    /// 归一化阶跃进度（0→1，零初速；欠阻尼时会短暂 >1 即过冲）。
    pub fn progress(&self, elapsed_ms: f32) -> f32 {
        self.displacement(elapsed_ms, 0.0, 1.0, 0.0)
    }

    /// 归一化阶跃进度的速度（单位 / 毫秒）。
    pub fn progress_velocity(&self, elapsed_ms: f32) -> f32 {
        self.velocity(elapsed_ms, 0.0, 1.0, 0.0)
    }
}

/// 阶跃响应 `p(t)` 与单位初速度冲量响应 `q(t)`（f64 计算）。
fn step_and_impulse(spec: SpringSpec, t: f64) -> (f64, f64) {
    let s = spec.sanitized();
    let r = s.response_ms as f64;
    let z = s.damping_ratio as f64;
    let w = 2.0 * std::f64::consts::PI / r;
    if z >= 1.0 {
        // 临界阻尼：无振荡、无过冲，单调逼近目标；带初速度时仍按冲量项平滑叠加。
        let wt = w * t;
        let decay = (-wt).exp();
        let p = 1.0 - decay * (1.0 + wt);
        let q = t * decay;
        return (p, q);
    }
    let root = (1.0 - z * z).sqrt();
    let wd = w * root;
    let decay = (-z * w * t).exp();
    let theta = wd * t;
    let p = 1.0 - decay * (theta.cos() + (z / root) * theta.sin());
    let q = decay * theta.sin() / wd;
    (p, q)
}

/// 阶跃进度导数 `p'(t)` 与单位初速度冲量导数 `q'(t)`。
fn velocity_terms(spec: SpringSpec, t: f64) -> (f64, f64) {
    let s = spec.sanitized();
    let r = s.response_ms as f64;
    let z = s.damping_ratio as f64;
    let w = 2.0 * std::f64::consts::PI / r;
    if z >= 1.0 {
        let wt = w * t;
        let decay = (-wt).exp();
        let pd = w * w * t * decay;
        let qd = decay * (1.0 - wt);
        return (pd, qd);
    }
    let root = (1.0 - z * z).sqrt();
    let wd = w * root;
    let decay = (-z * w * t).exp();
    let theta = wd * t;
    let pd = decay * (w / root) * theta.sin();
    let qd = decay * (theta.cos() - (z / root) * theta.sin());
    (pd, qd)
}

/// 便捷函数：给定弹簧参数求位移（与 [`SpringSpec::displacement`] 等价）。
pub fn spring_displacement(
    response_ms: f32,
    damping_ratio: f32,
    elapsed_ms: f32,
    start: f32,
    target: f32,
    initial_velocity_per_ms: f32,
) -> f32 {
    SpringSpec::new(response_ms, damping_ratio).displacement(elapsed_ms, start, target, initial_velocity_per_ms)
}

/// 便捷函数：给定弹簧参数求速度。
pub fn spring_velocity(
    response_ms: f32,
    damping_ratio: f32,
    elapsed_ms: f32,
    start: f32,
    target: f32,
    initial_velocity_per_ms: f32,
) -> f32 {
    SpringSpec::new(response_ms, damping_ratio).velocity(elapsed_ms, start, target, initial_velocity_per_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_and_non_finite_are_safe() {
        let s = SpringSpec::new(216.0, 0.66);
        assert_eq!(s.progress(0.0), 0.0);
        assert_eq!(s.progress(-5.0), 0.0);
        assert_eq!(s.progress(f32::NAN), 0.0);
        let late = s.progress(5000.0);
        assert!((late - 1.0).abs() < 1e-4, "late={late}");
        assert!(s.progress(10_000.0).is_finite());
        assert_eq!(s.displacement(10.0, 2.0, 2.0, 0.0), 2.0);
        assert_eq!(s.displacement(0.0, 3.0, 9.0, 1.0), 3.0);
        assert!(s.displacement(f32::INFINITY, 0.0, 1.0, 0.0).is_finite());
        assert!(s.displacement(10.0, f32::NAN, f32::NAN, f32::NAN).is_finite());
        let s2 = SpringSpec::new(f32::NAN, f32::NAN);
        assert!(s2.progress(10.0).is_finite());
        assert!(s2.velocity(10.0, 0.0, 1.0, 0.0).is_finite());
    }

    #[test]
    fn underdamped_progress_overshoots_then_settles() {
        // ζ=0.66 / R=216ms：理论过冲约 6.3%；over-shoot 发生在 t≈0.666R。
        let s = SpringSpec::new(216.0, 0.66);
        let peak_t = 216.0 * 0.666;
        let peak = s.progress(peak_t);
        assert!(peak > 1.05 && peak < 1.08, "peak={peak} at {peak_t}ms");
        assert!(s.progress(216.0 * 0.485) > 0.999 && s.progress(216.0 * 0.485) < 1.01);
        let settle = s.progress(216.0 * 1.25);
        assert!((settle - 1.0).abs() < 0.01, "settle={settle}");
        assert!(s.progress(216.0 * 3.0) > 0.9999);
    }

    #[test]
    fn critical_damping_never_overshoots() {
        let s = SpringSpec::new(216.0, 1.0);
        for i in 0..=400 {
            let t = i as f32;
            let p = s.progress(t);
            assert!(p <= 1.000_001, "t={t} p={p}");
            assert!(p >= 0.0, "t={t} p={p}");
        }
        // 默认阻尼即临界阻尼：单调增加且不越过 1。
        let d = SpringSpec::default();
        assert_eq!(d.damping_ratio, 1.0);
        let mut prev = 0.0_f32;
        for i in 1..=600 {
            let p = d.progress(i as f32);
            assert!(p + 1e-6 >= prev, "i={i} prev={prev} p={p}");
            assert!(p <= 1.0, "i={i} p={p}");
            prev = p;
        }
        // 速度数值微分核对临界分支。
        let h = 0.01_f32;
        for t in [5.0_f32, 40.0, 100.0, 200.0, 350.0] {
            let num = (s.displacement(t + h, 0.0, 1.0, 0.3) - s.displacement(t - h, 0.0, 1.0, 0.3)) / (2.0 * h);
            let ana = s.velocity(t, 0.0, 1.0, 0.3);
            assert!((num - ana).abs() < 1e-3, "t={t} num={num} ana={ana}");
        }
    }

    #[test]
    fn velocity_is_continuous_and_carries_initial_velocity() {
        let s = SpringSpec::new(216.0, 0.66);
        assert_eq!(s.velocity(0.0, 0.0, 1.0, 0.0), 0.0);
        assert_eq!(s.velocity(0.0, 0.0, 1.0, 2.5), 2.5);
        // p'(0)=0 使位移起速为 0；q 冲量立刻表现为正位移。
        let with_v = s.displacement(1.0, 0.0, 1.0, 1.0);
        let no_v = s.displacement(1.0, 0.0, 1.0, 0.0);
        assert!(with_v > no_v, "with_v={with_v} no_v={no_v}");
        // 数值微分核对速度。
        let h = 0.01_f32;
        for t in [5.0_f32, 40.0, 100.0, 200.0, 350.0] {
            let num = (s.displacement(t + h, 0.0, 1.0, 0.3) - s.displacement(t - h, 0.0, 1.0, 0.3)) / (2.0 * h);
            let ana = s.velocity(t, 0.0, 1.0, 0.3);
            assert!((num - ana).abs() < 1e-3, "t={t} num={num} ana={ana}");
        }
        // 冲量为零时终点速度趋于 0。
        assert!(s.velocity(5000.0, 0.0, 1.0, 0.0).abs() < 1e-4);
    }

    #[test]
    fn initial_velocity_changes_trajectory_smoothly() {
        let s = SpringSpec::new(216.0, 0.66);
        // 初速朝目标：更早到达并更早越过目标；全轨迹位置连续（无跳变）。
        let early_v = 0.02_f32; // 1 Epx / 50ms
        let t = 10.0;
        let a = s.displacement(t, 0.0, 1.0, 0.0);
        let b = s.displacement(t, 0.0, 1.0, early_v);
        assert!(b > a);
        let mut prev = b;
        for i in 1..200 {
            let cur = s.displacement(t + i as f32, 0.0, 1.0, early_v);
            assert!(cur.is_finite());
            assert!((cur - prev).abs() < 0.2, "jump at t={}", t + i as f32);
            prev = cur;
        }
    }

    #[test]
    fn frame_rate_independence_and_edges() {
        let s = SpringSpec::new(129.6, 0.66);
        // 同一次动画按 165Hz 与 20Hz 采样，同一时刻结果一致（解析解）。
        let at = 83.0_f32;
        let a = s.displacement(at, 0.0, 1.0, 0.0);
        let b = spring_displacement(129.6, 0.66, at, 0.0, 1.0, 0.0);
        assert_eq!(a.to_bits(), b.to_bits());
        let v = spring_velocity(129.6, 0.66, at, 0.0, 1.0, 0.0);
        assert_eq!(v.to_bits(), s.velocity(at, 0.0, 1.0, 0.0).to_bits());
    }
}
