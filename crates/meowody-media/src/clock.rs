// SPDX-License-Identifier: GPL-3.0-only
//! 单调时钟：AC-3.4 的时间源。
//!
//! # 为什么不用 `std::time::Instant`
//!
//! `Instant` 底层是 QPC。微软文档写明 QPC **会把系统睡眠、休眠、connected standby
//! 的时间算进去**——用户合盖一晚醒来，进度条会凭空多出几小时（社区项目
//! `ChissaQAQ/TaskbarLyrics`（MIT）在注释里明确记录过这个 bug，并改用
//! `QueryUnbiasedInterruptTime` 规避）。
//!
//! # 实现
//!
//! 优先 `kernel32!QueryUnbiasedInterruptTime`（单位 100 ns，只在系统处于工作状态时走）；
//! 调用失败才退回 `Instant`（此时睡眠会被计入，但至少不会 panic/返回 0）。
//!
//! 返回的是「相对进程首次调用」的时长，不是绝对开机时长——避免 u64 大到丢精度。

use std::sync::OnceLock;
use std::time::Duration;

/// 进程级的时间原点（首次调用时的 `QueryUnbiasedInterruptTime` 值，100 ns 单位）。
static ORIGIN: OnceLock<Option<u64>> = OnceLock::new();
/// 退路：`Instant` 原点。
static FALLBACK_ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();

/// 读一次裸的 unbiased interrupt time（100 ns）。
#[cfg(windows)]
fn raw_unbiased() -> Option<u64> {
    use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;
    let mut value: u64 = 0;
    // SAFETY: 传的是本栈上 u64 的有效指针；函数只写这一个值。
    let ok = unsafe { QueryUnbiasedInterruptTime(&mut value) };
    ok.as_bool().then_some(value)
}

#[cfg(not(windows))]
fn raw_unbiased() -> Option<u64> {
    None
}

/// 当前单调 tick。
///
/// 单位 `Duration`，语义是「自进程内第一次调用起流逝的时间（不含系统睡眠）」。
/// 只保证单调递增与单位一致，绝对值没有跨进程意义。
pub fn now() -> Duration {
    let origin = ORIGIN.get_or_init(raw_unbiased);
    match (*origin, raw_unbiased()) {
        (Some(base), Some(now)) => {
            let delta = now.saturating_sub(base);
            // 100 ns → Duration
            Duration::from_nanos(delta.saturating_mul(100))
        }
        _ => {
            // 退路：Instant 差值（睡眠会计入，但可用）
            let base = FALLBACK_ORIGIN.get_or_init(std::time::Instant::now);
            base.elapsed()
        }
    }
}

/// 当前用的是不是 `Instant` 退路（诊断用）。
///
/// `true` 表示 `QueryUnbiasedInterruptTime` 不可用，此时系统睡眠会被计入进度——
/// 诊断页（AC-NF5.1）应当把这一条显示出来。
pub fn is_fallback() -> bool {
    ORIGIN.get_or_init(raw_unbiased).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_monotonic() {
        let a = now();
        let b = now();
        assert!(b >= a, "单调时钟必须不倒退：{a:?} → {b:?}");
    }

    #[test]
    fn now_advances_within_reasonable_bounds() {
        let a = now();
        std::thread::sleep(Duration::from_millis(20));
        let b = now();
        let delta = b - a;
        // 允许调度误差，但必须落在合理区间（不能是 0，也不能是几秒）
        assert!(delta >= Duration::from_millis(5), "delta={delta:?} 太小");
        assert!(delta <= Duration::from_secs(2), "delta={delta:?} 太大");
    }

    #[test]
    fn fallback_flag_is_consistent() {
        let fallback = is_fallback();
        // 同一次运行里两次调用必须一致（原点只初始化一次）
        assert_eq!(fallback, is_fallback());
    }
}
