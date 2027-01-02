// SPDX-License-Identifier: GPL-3.0-only
//! 按阶段限频的诊断门控：同阶段 60 秒内仅上报一次，恢复时补一条记录。
//!
//! 改编自 af-desktop/AF-Desktop commit 4551aff
//! （`apps/af-runtime/src/media/independent.rs` 中的 `DiagnosticGate`），
//! 版权归 AmorFate 及贡献者，依 GPL-3.0-only 许可使用。
//!
//! 只移植 `DiagnosticGate` 与冷却常量；同文件的进程内存/连续性采样不在此列。
//! 纯 `std` 实现，时间由调用方传入 [`Instant`]，便于单测与统一时钟源。

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 同一阶段两次上报之间的最短间隔。
pub const DIAGNOSTIC_COOLDOWN: Duration = Duration::from_secs(60);

/// 按阶段限频的读取失败门控；同阶段 60 秒内仅上报一次，恢复时补一条记录。
#[derive(Default)]
pub struct DiagnosticGate {
    reported_at: HashMap<&'static str, Instant>,
}

impl DiagnosticGate {
    /// 判断该阶段此刻是否应上报；首次或距上次上报已满 [`DIAGNOSTIC_COOLDOWN`] 时
    /// 返回 `true` 并记录时间点，否则返回 `false` 且不刷新窗口。
    pub fn should_report(&mut self, stage: &'static str, now: Instant) -> bool {
        if let Some(&last) = self.reported_at.get(stage)
            && now.saturating_duration_since(last) < DIAGNOSTIC_COOLDOWN
        {
            return false;
        }
        self.reported_at.insert(stage, now);
        true
    }

    /// 该阶段此前上报过未恢复的失败时，取走记录并返回 `true`（用于补记一条恢复日志）；
    /// 再次调用或该阶段从未上报过时返回 `false`。取走后该阶段的限频窗口也随之清空。
    pub fn take_recovery(&mut self, stage: &'static str) -> bool {
        self.reported_at.remove(stage).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_report_is_allowed_and_same_stage_is_throttled_within_cooldown() {
        let mut gate = DiagnosticGate::default();
        let t0 = Instant::now();

        assert!(gate.should_report("smtc.read", t0));
        assert!(!gate.should_report("smtc.read", t0));
        assert!(!gate.should_report("smtc.read", t0 + Duration::from_secs(59)));
        assert!(!gate.should_report("smtc.read", t0 + DIAGNOSTIC_COOLDOWN - Duration::from_millis(1)));
        assert!(gate.should_report("smtc.read", t0 + DIAGNOSTIC_COOLDOWN));
        assert!(!gate.should_report("smtc.read", t0 + DIAGNOSTIC_COOLDOWN + Duration::from_millis(1)));
    }

    #[test]
    fn different_stages_are_throttled_independently() {
        let mut gate = DiagnosticGate::default();
        let t0 = Instant::now();

        assert!(gate.should_report("smtc.read", t0));
        assert!(gate.should_report("smtc.artwork", t0));
        assert!(gate.should_report("smtc.control", t0));

        assert!(!gate.should_report("smtc.read", t0 + Duration::from_secs(30)));
        assert!(!gate.should_report("smtc.artwork", t0 + Duration::from_secs(30)));
        assert!(!gate.should_report("smtc.control", t0 + Duration::from_secs(30)));

        // 每个阶段各自从自己的上报时间点起算 60 秒。
        let later = t0 + Duration::from_secs(60);
        assert!(gate.should_report("smtc.read", later));
        assert!(gate.should_report("smtc.artwork", later));
        assert!(gate.should_report("smtc.control", later));
    }

    #[test]
    fn recovery_is_recorded_at_most_once_and_clears_the_stage_window() {
        let mut gate = DiagnosticGate::default();
        let t0 = Instant::now();

        // 从未上报过的阶段不补记恢复。
        assert!(!gate.take_recovery("smtc.read"));

        assert!(gate.should_report("smtc.read", t0));
        assert!(gate.take_recovery("smtc.read"));
        assert!(!gate.take_recovery("smtc.read"));
        assert!(!gate.take_recovery("smtc.artwork"));

        // 恢复补记取走了限频记录：即使还在 60 秒窗口内，再次失败也可立即上报。
        assert!(gate.should_report("smtc.read", t0 + Duration::from_secs(1)));
        assert!(!gate.should_report("smtc.read", t0 + Duration::from_secs(2)));
        assert!(gate.take_recovery("smtc.read"));
        assert!(!gate.take_recovery("smtc.read"));
    }
}
