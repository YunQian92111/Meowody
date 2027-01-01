// SPDX-License-Identifier: GPL-3.0-only
//! GPU 设备丢失的检测与重建（AC-NF2.4）。
//!
//! # 为什么这个模块必须存在
//!
//! 走 wgpu 路线就一定会遇到 `DEVICE_LOST`：驱动更新、TDR（Windows 的
//! 「显示驱动已停止响应并已恢复」）、休眠唤醒、远程桌面切换 GPU、拔掉 eGPU。
//! v1 是纯 GDI，没有这个失败模式；**这是 Rust + wgpu 独有的新增风险**，
//! 所以需求把它单列为 AC-NF2.4（3 秒内重建 `wgpu::Device` 并恢复画面，不崩溃）。
//!
//! # 为什么要「退避」而不是「立刻重试」
//!
//! 设备丢失常常是**持续性**的（驱动崩了、eGPU 拔了）。无退避的重建会变成
//! 每秒几十次 `request_adapter` + `request_device`，每次都失败，CPU 打满。
//! 退避序列按「1, 2, 4, 8 秒」翻倍，封顶 8 秒——这样持续故障时平均开销可以忽略，
//! 而瞬时故障（TDR、休眠唤醒）第一档 1 秒就能恢复，落在 AC-NF2.4 的 3 秒内。
//!
//! # 为什么「连续成功」才归零重试计数
//!
//! 刚重建成功的设备可能在几帧后又丢（驱动没真正恢复）。如果重建成功就立刻把
//! 退避归零，就会退化成「丢了就重试」的死循环。所以只有**稳定运行满
//! [`STABLE_RESET`] 之后**才认为真的好了。

use std::time::{Duration, Instant};

/// 重建退避序列（AC-NF2.4：第一档必须让恢复落在 3 秒内）。
pub const BACKOFF_STEPS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// 稳定运行多久之后把退避计数归零。
pub const STABLE_RESET: Duration = Duration::from_secs(30);

/// 设备状态机。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuState {
    /// 正常。
    Healthy,
    /// 已丢失，等到 `retry_at` 再重建。
    Lost {
        /// 累计丢失次数（诊断用）。
        count: u32,
        /// 下一次尝试重建的时刻。
        retry_at: Instant,
        /// 最近一次的错误说明（**不含路径**，AC-NF5.3）。
        reason: String,
    },
}

impl GpuState {
    /// 是否处于丢失状态。
    pub fn is_lost(&self) -> bool {
        matches!(self, Self::Lost { .. })
    }

    /// 丢失次数。
    pub fn count(&self) -> u32 {
        match self {
            Self::Healthy => 0,
            Self::Lost { count, .. } => *count,
        }
    }
}

/// 设备健康度跟踪器（纯逻辑，可穷举单测）。
#[derive(Debug)]
pub struct DeviceWatch {
    state: GpuState,
    /// 累计丢失次数。
    ///
    /// **必须独立于 `state`**：重建成功后 `state` 回到 `Healthy`，
    /// 而 `GpuState::Healthy.count()` 恒为 0。若退避档位从 `state` 取，
    /// 「重建成功 → 立刻又丢」会永远停在 1 秒档，退化成无退避的死循环。
    lost_count: u32,
    /// 最近一次重建成功的时刻（用于判断「稳定运行」）。
    healed_at: Option<Instant>,
    /// 重建总次数（诊断）。
    rebuilds: u32,
}

impl Default for DeviceWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceWatch {
    /// 新建（健康）。
    pub fn new() -> Self {
        Self {
            state: GpuState::Healthy,
            lost_count: 0,
            healed_at: None,
            rebuilds: 0,
        }
    }

    /// 当前状态。
    pub fn state(&self) -> &GpuState {
        &self.state
    }

    /// 已重建次数。
    pub fn rebuilds(&self) -> u32 {
        self.rebuilds
    }

    /// 累计丢失次数（**健康状态下也不清零**，直到稳定满 `STABLE_RESET`）。
    ///
    /// 与 [`GpuState::count`] 的区别：那是「当前这次丢失是第几次」，
    /// 重建成功后会跟着状态一起变成 0；这个是诊断用的累计值。
    pub fn count(&self) -> u32 {
        self.lost_count
    }

    /// 当前这一档的退避时长（按已丢失次数取）。
    fn backoff(count: u32) -> Duration {
        let idx = (count.saturating_sub(1) as usize).min(BACKOFF_STEPS.len() - 1);
        BACKOFF_STEPS[idx]
    }

    /// 报告一次设备丢失。
    ///
    /// 记录一次设备丢失并进入退避状态；返回 `true` 表示应触发一次 GPU 重建检查。
    pub fn report_lost(&mut self, reason: &str, now: Instant) -> bool {
        self.lost_count = self.lost_count.saturating_add(1);
        let count = self.lost_count;
        let retry_at = now + Self::backoff(count);
        self.state = GpuState::Lost {
            count,
            retry_at,
            reason: reason.to_string(),
        };
        self.healed_at = None;
        true
    }

    /// 到了该重建的时刻吗？
    pub fn should_rebuild(&self, now: Instant) -> bool {
        match &self.state {
            GpuState::Healthy => false,
            GpuState::Lost { retry_at, .. } => now >= *retry_at,
        }
    }

    /// 报告一次重建成功。
    ///
    /// 注意：**不把 count 归零**——只有稳定运行满 [`STABLE_RESET`] 才归零
    /// （见模块文档「为什么连续成功才归零」）。
    pub fn report_healed(&mut self, now: Instant) {
        self.state = GpuState::Healthy;
        self.healed_at = Some(now);
        self.rebuilds = self.rebuilds.saturating_add(1);
    }

    /// 每帧/每次心跳调用：稳定运行够久就把退避计数归零。
    ///
    /// 返回 true 表示刚归零（调用方可以记一条 info）。
    pub fn settle(&mut self, now: Instant) -> bool {
        if let Some(t) = self.healed_at
            && now.duration_since(t) >= STABLE_RESET
        {
            self.healed_at = None;
            self.lost_count = 0;
            return true;
        }
        false
    }

    /// **当前这一档**的退避时长（= 最近一次丢失实际用掉的时长）。
    ///
    /// 语义是「`report_lost` 会给它多少时间」，不是「下一次会翻到多少」——
    /// 后者要靠再丢一次才能观察到，那样单测就得写两次丢失，反而绕。
    pub fn next_backoff(&self) -> Duration {
        Self::backoff(self.lost_count)
    }
}

/// 把 `wgpu` 的丢失原因压成一句**不含用户路径**的话（AC-NF5.3）。
///
/// `wgpu` 的 `DeviceLostReason` 只有 `Unknown` / `Destroyed` 两档，
/// 但错误消息里可能带驱动路径或设备路径，这里只保留首行并截断。
pub fn sanitize_reason(msg: &str) -> String {
    let first = msg.lines().next().unwrap_or("").trim();
    // 去掉常见的绝对路径片段（`C:\...`、`\\?\...`）。
    let cleaned: String = first
        .split_whitespace()
        .map(|w| {
            if w.contains(":\\") || w.starts_with("\\\\?\\") {
                "<路径>"
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.chars().count() > 120 {
        let s: String = cleaned.chars().take(120).collect();
        format!("{s}…")
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn healthy_device_never_rebuilds() {
        let w = DeviceWatch::new();
        assert!(!w.state().is_lost());
        assert!(!w.should_rebuild(t0() + Duration::from_secs(3600)));
        assert_eq!(w.rebuilds(), 0);
    }

    #[test]
    fn first_loss_retries_within_the_ac_budget() {
        // AC-NF2.4：3 秒内恢复。第一档退避是 1 秒，留 2 秒给重建本身。
        let now = t0();
        let mut w = DeviceWatch::new();
        assert!(w.report_lost("device lost", now));
        assert!(w.state().is_lost());
        assert!(!w.should_rebuild(now), "刚丢失时不该立刻重建（要先退避）");
        assert!(
            w.should_rebuild(now + Duration::from_secs(1)),
            "1 秒后必须允许重建，否则 AC-NF2.4 的 3 秒预算不够"
        );
        assert_eq!(w.next_backoff(), Duration::from_secs(1));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let now = t0();
        let mut w = DeviceWatch::new();
        let mut seen = Vec::new();
        for _ in 0..5 {
            w.report_lost("again", now);
            seen.push(w.next_backoff());
        }
        assert_eq!(
            seen,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(8),
            ],
            "退避必须翻倍并封顶 8 秒"
        );
        assert_eq!(w.state().count(), 5);
    }

    #[test]
    fn healed_state_is_healthy_but_count_is_kept() {
        let now = t0();
        let mut w = DeviceWatch::new();
        w.report_lost("lost", now);
        w.report_healed(now);
        assert!(!w.state().is_lost());
        assert_eq!(w.rebuilds(), 1);
        // 立刻又丢：退避必须从第二档继续，而不是回到 1 秒
        // （`Healthy.count()` 恒为 0，所以累计次数必须独立保存）。
        w.report_lost("lost again", now);
        assert_eq!(w.next_backoff(), Duration::from_secs(2));
    }

    #[test]
    fn stable_run_resets_the_counter() {
        let now = t0();
        let mut w = DeviceWatch::new();
        w.report_lost("lost", now);
        w.report_healed(now);

        // 还没稳定够久：计数不能归零 —— 立刻再丢必须进第二档（2 秒），
        // 否则「重建成功几帧后又丢」会退化成无退避的死循环。
        assert!(!w.settle(now + Duration::from_secs(10)));
        w.report_lost("lost again", now + Duration::from_secs(10));
        assert_eq!(
            w.next_backoff(),
            Duration::from_secs(2),
            "稳定不足 {STABLE_RESET:?} 就归零的话，这里会是 1 秒"
        );

        // 稳定满 30 秒：归零，下次丢又是 1 秒（快速恢复优先）。
        w.report_healed(now + Duration::from_secs(10));
        assert!(w.settle(now + Duration::from_secs(10) + STABLE_RESET));
        assert!(
            !w.settle(now + Duration::from_secs(10) + STABLE_RESET + Duration::from_secs(1)),
            "只归零一次"
        );
        w.report_lost("lost after stable", now + Duration::from_secs(10) + STABLE_RESET);
        assert_eq!(w.next_backoff(), Duration::from_secs(1), "归零后应从第一档重新开始");
    }

    #[test]
    fn reason_never_leaks_paths() {
        // AC-NF5.3：日志里不出现用户的文件路径。
        let r = sanitize_reason(r"device lost: C:\Users\Alice\drivers\nvldumd.dll crashed");
        assert!(!r.contains("Alice"), "泄漏了用户名：{r}");
        assert!(!r.contains(":\\"), "泄漏了路径：{r}");
        assert!(r.contains("<路径>"));
        // 多行只取第一行。
        let r = sanitize_reason("first line\nsecond line");
        assert_eq!(r, "first line");
        // 过长要截断（避免日志被驱动回显刷爆）。
        let long = "x".repeat(500);
        assert!(sanitize_reason(&long).chars().count() <= 121);
    }

    #[test]
    fn sanitize_marks_unc_paths_too() {
        let r = sanitize_reason(r"fail \\?\DISPLAY#X#abc");
        assert!(!r.contains("DISPLAY#X"), "UNC 路径也要去掉：{r}");
    }

    #[test]
    fn repeated_reports_keep_increasing_count() {
        let now = t0();
        let mut w = DeviceWatch::new();
        w.report_lost("a", now);
        w.report_lost("b", now);
        assert_eq!(w.state().count(), 2, "重复报告不能让计数归零");
        match w.state() {
            GpuState::Lost { reason, .. } => assert_eq!(reason, "b", "应保留最近一次原因"),
            _ => panic!("应为 Lost"),
        }
    }
}
