// SPDX-License-Identifier: GPL-3.0-only
//! 快照去抖（§FR-1 的「快照稳定性」，踩过的坑）。
//!
//! # 需求原文
//!
//! > 快照稳定性：新曲目首个快照的时长可能不准。**必须等同一时长持续 ≥200ms
//! > （等于上一首时 ≥500ms）或到 1 秒上限**再取词——这是踩过的坑。
//!
//! # 为什么必须去抖
//!
//! 播放器切歌时会先发一个「新曲目」的 SMTC 事件，但此时 `TimelineProperties`
//! 里的时长还是**上一首的**（或 0）。如果立刻拿这个时长去算歌词时间轴，
//! 歌词会整体错位，或者检索到错误的歌（同名不同版本）。
//!
//! # 算法（可单测的纯函数）
//!
//! 输入是一串「候选时长」与到达时刻，输出「什么时候可以定稿」。规则：
//!
//! 1. 记下第一次见到的时长与时刻；
//! 2. 只要后续时长和它**相同**（容差 ±100 ms，SMTC 的 TimeSpan 有抖动），
//!    就一直等，直到持续时长 ≥ 阈值；
//! 3. 时长**变了**：重置计时，但如果是「和上一首的时长相同」，
//!    阈值提到 500 ms（这种情况最可疑——多半是切歌瞬间读到了旧值）；
//! 4. 无论怎么抖，**从第一次见到这个时长起最多等 1 秒**就定稿。

use std::time::{Duration, Instant};

/// 去抖阈值：同一时长持续多久才算稳定。
pub const STABLE_THRESHOLD: Duration = Duration::from_millis(200);

/// 「与上一首时长相同」时的更高阈值（更可疑，等久一点）。
pub const SAME_AS_PREVIOUS_THRESHOLD: Duration = Duration::from_millis(500);

/// 硬上限：从第一次见到某个时长起最多等这么久。
pub const MAX_WAIT: Duration = Duration::from_secs(1);

/// 判定「两个时长算同一个」的容差。
pub const DURATION_TOLERANCE: Duration = Duration::from_millis(100);

/// 一次候选观测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    /// 观测到的时长。
    pub duration: Duration,
    /// 观测时刻。
    pub at: Instant,
}

/// 去抖器：喂观测，问「现在能定稿了吗」。
#[derive(Debug, Clone, Default)]
pub struct Debouncer {
    /// 当前正在跟踪的时长。
    current: Option<Duration>,
    /// 第一次见到 `current` 的时刻。
    first_seen: Option<Instant>,
    /// 本首歌**第一次**被观测的时刻（M-04）。
    ///
    /// `MAX_WAIT` 的语义是「从这首歌的快照开始到达起最多等 1 秒」——它**不能**
    /// 随时长变化重置。原先挂在 `first_seen` 上，时长抖动一次就重置一次，
    /// 持续抖动时永远等不满 1 秒。
    track_first_seen: Option<Instant>,
    /// 上一首已定稿的时长（用于「同上首」的判定）。
    previous_settled: Option<Duration>,
    /// 阈值是否因为「同上首」而被提高。
    escalated: bool,
}

impl Debouncer {
    /// 新的一首开始（切歌时调用）：清掉跟踪状态，但保留 `previous_settled`。
    pub fn reset_for_new_track(&mut self) {
        self.current = None;
        self.first_seen = None;
        self.track_first_seen = None;
        self.escalated = false;
    }

    /// 已完成一次定稿后调用：把当前时长记为「上一首」。
    pub fn mark_settled(&mut self) {
        self.previous_settled = self.current;
        self.current = None;
        self.first_seen = None;
        self.escalated = false;
    }

    /// 喂一个观测，返回是否已可以定稿。
    pub fn observe(&mut self, obs: Observation) -> bool {
        match (self.current, self.first_seen) {
            (Some(cur), Some(first)) if same_duration(cur, obs.duration) => {
                // 时长没变，继续等
                let elapsed = obs.at.saturating_duration_since(first);
                elapsed >= self.threshold()
            }
            _ => {
                // 时长变了（或第一次观测）：重置
                self.current = Some(obs.duration);
                self.first_seen = Some(obs.at);
                // 本首歌的第一次观测：记下 `MAX_WAIT` 的起点（此后不随时长变化重置）。
                if self.track_first_seen.is_none() {
                    self.track_first_seen = Some(obs.at);
                }
                // 如果和上一首定稿的时长相同，提高阈值
                self.escalated = match (self.previous_settled, self.current) {
                    (Some(prev), Some(now)) => same_duration(prev, now),
                    _ => false,
                };
                // 第一次观测不可能已经满足阈值（除非阈值为 0），但仍检查硬上限
                let elapsed = obs.at.saturating_duration_since(obs.at);
                elapsed >= self.threshold()
            }
        }
    }

    /// 当前要求的「持续时长」阈值。
    pub fn threshold(&self) -> Duration {
        if self.escalated {
            SAME_AS_PREVIOUS_THRESHOLD
        } else {
            STABLE_THRESHOLD
        }
    }

    /// 是否已超过硬上限（调用方应强制定稿）。
    ///
    /// 这条独立于 `observe`：即使时长一直在变，从**本首歌第一次观测**起满 1 秒
    /// 也必须定稿（M-04：起点不随时长变化重置）。
    pub fn past_max_wait(&self, now: Instant) -> bool {
        match self.track_first_seen {
            Some(t) => now.saturating_duration_since(t) >= MAX_WAIT,
            None => false,
        }
    }

    /// 当前跟踪的时长。
    pub fn current(&self) -> Option<Duration> {
        self.current
    }

    /// 是否处于「同上首」的加严状态。
    pub fn is_escalated(&self) -> bool {
        self.escalated
    }
}

/// 两个时长是否算「同一个」（容差 ±100 ms）。
pub fn same_duration(a: Duration, b: Duration) -> bool {
    a.abs_diff(b) <= DURATION_TOLERANCE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(ms: u64, at_ms: u64, base: Instant) -> Observation {
        Observation {
            duration: Duration::from_millis(ms),
            at: base + Duration::from_millis(at_ms),
        }
    }

    /// 时长稳定 200 ms 后定稿。
    #[test]
    fn settles_after_200ms_of_same_duration() {
        let base = Instant::now();
        let mut d = Debouncer::default();
        assert!(!d.observe(obs(200_000, 0, base)), "第一次观测不能定稿");
        assert!(!d.observe(obs(200_000, 100, base)), "100ms 还不够");
        assert!(d.observe(obs(200_000, 200, base)), "200ms 应当定稿");
    }

    /// 时长一直在变：200 ms 后不定稿，但到 1 秒硬上限必须定稿。
    #[test]
    fn changing_duration_settles_at_max_wait() {
        let base = Instant::now();
        let mut d = Debouncer::default();
        // 每次时长都不同（差异超出容差）
        for (i, ms) in [(0u64, 100_000u64), (100, 200_000), (200, 300_000), (300, 400_000)] {
            assert!(!d.observe(obs(ms, i, base)), "时长一直在变，不该定稿（i={i}）");
        }
        // M-04：`past_max_wait` 从**本首歌第一次观测**起算，不随时长变化重置。
        // 第一次观测在 0ms，所以 400ms 时还没到 1 秒上限，但 1 秒后必须到。
        assert!(!d.past_max_wait(base + Duration::from_millis(400)));
        assert!(
            d.past_max_wait(base + Duration::from_millis(1400)),
            "从第一次观测起满 1 秒应强制定稿（即使时长一直在抖）"
        );
    }

    /// M-04 回归：时长持续抖动时 `past_max_wait` 不能被反复重置。
    ///
    /// 原先 `past_max_wait` 挂在被时长变化重置的 `first_seen` 上——持续抖动时
    /// 「最多等 1 秒」的硬上限永不触发。现在锚在 `track_first_seen` 上。
    #[test]
    fn max_wait_survives_duration_churn() {
        let base = Instant::now();
        let mut d = Debouncer::default();
        // 前 1 秒内每 100ms 换一个时长（10 次抖动）。
        for i in 0..10u64 {
            let ms = 100_000u64 + i * 10_000;
            assert!(!d.past_max_wait(base + Duration::from_millis(i * 100)));
            let _ = d.observe(obs(ms, i * 100, base));
        }
        // 1 秒上限按第一次观测（0ms）起算：1200ms 时必须到。
        assert!(
            d.past_max_wait(base + Duration::from_millis(1200)),
            "抖动 1 秒后硬上限必须触发（不能被时长变化重置）"
        );
    }

    /// M-04：切歌会重置硬上限的起点（新歌重新等 1 秒）。
    #[test]
    fn reset_for_new_track_restarts_max_wait() {
        let base = Instant::now();
        let mut d = Debouncer::default();
        let _ = d.observe(obs(100_000, 0, base));
        assert!(
            d.past_max_wait(base + Duration::from_millis(1100)),
            "第一首等满 1 秒后应到硬上限"
        );
        d.reset_for_new_track();
        assert!(
            !d.past_max_wait(base + Duration::from_millis(1200)),
            "切歌后硬上限必须重新起算"
        );
        let _ = d.observe(obs(200_000, 1200, base));
        assert!(
            !d.past_max_wait(base + Duration::from_millis(2100)),
            "新歌观测 900ms 还不到 1 秒"
        );
        assert!(d.past_max_wait(base + Duration::from_millis(2300)));
    }

    /// 「与上一首时长相同」时阈值提到 500 ms。
    #[test]
    fn same_as_previous_escalates_threshold() {
        let base = Instant::now();
        let mut d = Debouncer::default();
        // 第一首：200_000ms，稳定 200ms 后定稿
        assert!(!d.observe(obs(200_000, 0, base)));
        assert!(d.observe(obs(200_000, 200, base)));
        d.mark_settled();
        assert_eq!(d.previous_settled, Some(Duration::from_millis(200_000)));

        // 切歌，又读到同样的时长 → 加严
        d.reset_for_new_track();
        assert!(!d.observe(obs(200_000, 300, base)));
        assert!(d.is_escalated(), "同上首时长应进入加严状态");
        assert_eq!(d.threshold(), SAME_AS_PREVIOUS_THRESHOLD);
        // 200 ms 时还不够
        assert!(!d.observe(obs(200_000, 500, base)), "加严后 200ms 不够");
        // 500 ms 才够
        assert!(d.observe(obs(200_000, 800, base)), "加严后 500ms 应定稿");
    }

    /// 不同时长不触发加严。
    #[test]
    fn different_duration_does_not_escalate() {
        let base = Instant::now();
        let mut d = Debouncer::default();
        d.observe(obs(200_000, 0, base));
        d.mark_settled();
        d.reset_for_new_track();
        d.observe(obs(180_000, 300, base));
        assert!(!d.is_escalated());
        assert_eq!(d.threshold(), STABLE_THRESHOLD);
    }

    /// 容差 ±100 ms：差 99ms 算同一个，差 101ms 算不同。
    #[test]
    fn duration_tolerance_boundaries() {
        assert!(same_duration(Duration::from_millis(1000), Duration::from_millis(1099)));
        assert!(same_duration(Duration::from_millis(1000), Duration::from_millis(901)));
        assert!(!same_duration(Duration::from_millis(1000), Duration::from_millis(1101)));
    }

    /// 时长在容差内抖动时，不能重置计时。
    #[test]
    fn jitter_within_tolerance_does_not_reset() {
        let base = Instant::now();
        let mut d = Debouncer::default();
        assert!(!d.observe(obs(200_000, 0, base)));
        // 抖到 200_050（差 50ms，仍在容差内）
        assert!(!d.observe(obs(200_050, 120, base)));
        // 再回 200_000，累计 200ms
        assert!(d.observe(obs(200_000, 200, base)), "容差内抖动不应重置计时");
    }

    #[test]
    fn reset_for_new_track_clears_tracking_but_keeps_previous() {
        let base = Instant::now();
        let mut d = Debouncer::default();
        d.observe(obs(100_000, 0, base));
        d.mark_settled();
        d.observe(obs(120_000, 300, base));
        assert_eq!(d.current(), Some(Duration::from_millis(120_000)));
        d.reset_for_new_track();
        assert_eq!(d.current(), None);
        assert_eq!(d.previous_settled, Some(Duration::from_millis(100_000)));
    }

    #[test]
    fn constants_match_spec() {
        assert_eq!(STABLE_THRESHOLD, Duration::from_millis(200));
        assert_eq!(SAME_AS_PREVIOUS_THRESHOLD, Duration::from_millis(500));
        assert_eq!(MAX_WAIT, Duration::from_secs(1));
    }
}
