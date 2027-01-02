// SPDX-License-Identifier: GPL-3.0-only
//! 歌词请求调度（FR-1 快照去抖 + 同曲重试退避 + 单在途超时兜底）。
//!
//! 这里把原先埋在 `Session::poll_lyrics` 里的三段状态合并成一个可单测的纯状态机：
//!
//! 1. **新曲去抖**：`track_changed` 时只对“这首待定曲目”重置一次观测，之后同一 key
//!    的轮询继续 `observe`，直到时长稳定 ≥200ms（与上一首相同 ≥500ms）或满 1s 硬上限；
//! 2. **同曲重试**：去抖只在“新 key 的第一发”生效；已提交过的 key 失败后走原有退避
//!    （失败不足 3 次在结果回来后立即重试，满 3 次后每 5 秒一次），不再经过时长去抖；
//! 3. **单在途 + 超时兜底**：提交 `SubmitNewTrack` / `SubmitRetry` 后记录在途请求
//!    （key + 提交时刻），同一 key 在结果回来前不再重复提交；`record_result` 收到属于
//!    当前 key 的结果后清除在途。若在途超过 [`LYRICS_IN_FLIGHT_TIMEOUT`] 仍无结果，
//!    计一次失败并允许重新提交（连续失败满 3 次后按 5 秒退避），避免 worker 长时间
//!    不返回导致永久卡死；
//! 4. **结果记账**：只有当前曲目的结果到达时才更新连续失败计数；成功 / 定性无歌词清零。
//!
//! 原实现把 `Debouncer::reset_for_new_track()` 放在每轮 `track_changed` 分支里，而
//! `last_lyrics_key` 要等到请求真正提交后才写入。于是去抖未完成时每轮都被判成“换歌”，
//! 每轮清空 `track_first_seen`，阈值永远等不满，`poll_lyrics` 永远提前返回。
//!
//! 修复的关键是：**去抖 pending key 必须独立于“已提交 key”记录**。同一 key 后续轮询
//! 不再 reset；只有新 key、配置/开关/会话重置时才重新起算。

use std::time::{Duration, Instant};

use meowody_lyrics::LyricsBundle;
use meowody_media::debounce::{Debouncer, Observation};

/// 同一首歌最多尝试次数（歌词升级 L3，对应 AF `retrieval.rs` 的 `MAX_ATTEMPTS = 10`）。
pub const LYRICS_MAX_ATTEMPTS: u32 = 10;

/// 在途请求的兜底超时：超过该时长仍没有结果，就计一次失败并允许重新提交。
///
/// 取 8 秒：正常检索（网易云单次约 0.3~3 秒）留足余量；worker 卡死时也只会每 8 秒
/// 重提一次，不会永久停在“在途等待结果”。连续超时达到 [`LYRICS_RETRY_BACKOFF_AFTER`]
/// 后同样降到每 5 秒一次。
pub const LYRICS_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(8);

/// 当前连续失败次数下应当等待多久再重试。
///
/// 歌词升级 L3：由「3 次内立刻重试、之后固定 5 秒」改为 AF `retrieval.rs` 的指数退避
/// `retry_delay_ms`：第一次失败 2 秒，之后 4 / 8 / 16 秒，第 5 次起 30 秒封顶；
/// 连续失败达到 [`LYRICS_MAX_ATTEMPTS`] 次后不再重试（`decide` 返回 `Idle`）。
pub fn retry_wait(fail_streak: u32) -> Duration {
    if fail_streak == 0 {
        Duration::ZERO
    } else {
        Duration::from_millis(meowody_lyrics::retry_delay_ms(
            fail_streak.min(LYRICS_MAX_ATTEMPTS) as u8
        ))
    }
}

/// 歌词检索的去重键：有 `songId` 时第一项是强主键、第二项留空；
/// 没有 `songId` 时第一项为 `None`、第二项为归一化后的「标题 + 艺术家」弱主键。
pub type LyricsKey = (Option<String>, String);

/// 一轮 `poll_lyrics` 的提交判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricsPollDecision {
    /// 新 key 的时长还没稳定：本轮不提交，下一轮继续观测。
    WaitForDuration,
    /// 同 key 已有可用结果（或有定性无歌词结论）：不需要提交。
    Idle,
    /// 同 key 本轮不提交：请求仍在途等结果，或还在失败退避窗口内。
    ///
    /// `wait` 是当前连续失败次数对应的退避间隔（不足 3 次为 `ZERO`），`streak` 是
    /// 当前连续失败次数。注意在途时即使 `wait == ZERO` 也不会重复提交，必须等结果
    /// 到达或超过 [`LYRICS_IN_FLIGHT_TIMEOUT`] 的兜底超时。
    WaitForRetry { wait: Duration, streak: u32 },
    /// 新 key 已定稿：本轮提交第一发，清空失败计数并记录一个在途请求。
    SubmitNewTrack,
    /// 同 key 失败后的重试：本轮提交，不再经过去抖，并记录一个在途请求。
    SubmitRetry { wait: Duration, streak: u32 },
}

/// 一次已经提交、正在等待结果的请求（在途标记）。
#[derive(Debug, Clone)]
struct InFlight {
    /// 这次请求对应的去重键；只允许属于同一 key 的请求挡住重复提交。
    key: LyricsKey,
    /// 这次请求实际提交的时刻（用于超时兜底；重新提交会重置）。
    submitted_at: Instant,
}

/// 歌词请求调度状态机。
///
/// 时间全部由调用方传入（`Instant`），因此测试可以直接驱动多轮轮询，不依赖睡眠或网络。
#[derive(Debug, Default)]
pub struct LyricsRequestGate {
    /// 已经真正提交过请求的 key（原 `Session::last_lyrics_key`）。
    last_submitted_key: Option<LyricsKey>,
    /// 当前正在去抖的待定 key（独立于已提交 key，这是本次 P0 的关键）。
    pending_key: Option<LyricsKey>,
    /// 已经完成去抖定稿的 key；同一 key 再次进入决策时不重复观测。
    settled_key: Option<LyricsKey>,
    /// FR-1 去抖器：负责阈值与硬上限，调用方式由本状态机保证正确。
    debouncer: Debouncer,
    /// 上一次提交请求的时刻（用于同曲重试退避；超时判定时对齐到判定时刻）。
    last_request_at: Option<Instant>,
    /// 在途请求：同一 key 至多一个，收到结果或超时后清除。
    in_flight: Option<InFlight>,
    /// 当前曲目连续失败次数（成功 / 定性无歌词 / 换歌时清零）。
    fail_streak: u32,
    /// 失败尝试上限（歌词升级 L3：来自配置 `[lyrics].retry_budget`；0 = 默认 10）。
    max_attempts: u32,
}

impl LyricsRequestGate {
    /// 丢弃全部调度状态：用于规则变化、歌词开关 / 离线模式变化、缓存开关变化、会话消失。
    ///
    /// 连 `previous_settled` 也一起清掉，避免上一规则 / 上一会话的时长影响新判定。
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// 是否已经为某个 key 提交过请求（用于会话消失时决定是否清空旧歌词包）。
    pub fn has_submission(&self) -> bool {
        self.last_submitted_key.is_some()
    }

    /// 当前连续失败次数（日志与测试用）。
    pub fn fail_streak(&self) -> u32 {
        self.fail_streak
    }

    /// 设置失败尝试上限（0 = 默认 [`LYRICS_MAX_ATTEMPTS`]；>10 夹到 10）。
    pub fn set_retry_budget(&mut self, budget: u8) {
        self.max_attempts = if budget == 0 {
            LYRICS_MAX_ATTEMPTS
        } else {
            u32::from(budget).min(LYRICS_MAX_ATTEMPTS)
        };
    }

    /// 收到一份属于当前曲目的歌词结果后：清除在途标记并更新连续失败计数。
    ///
    /// 调用方只在收到属于当前 key 的新结果时调用（每个请求的结果只调用一次；迟到的
    /// 旧曲结果应在调用方按身份丢弃，不要传进来）。判据必须看**新到达的结果**：
    /// `wants_retry()` 为真说明这一轮仍然没有可显示歌词（且不是定性无歌词），继续
    /// 累加；成功拿到歌词或确认无歌词都算有结论，清零。
    pub fn record_result(&mut self, bundle: &LyricsBundle) {
        // 渐进发布的临时结果（provisional）不结算本轮请求：不结束在途、不累计失败。
        if bundle.provisional {
            return;
        }
        // 无论成功失败，这次请求都已有了结论，不再算在途。
        self.in_flight = None;
        if bundle.wants_retry() {
            self.fail_streak = self.fail_streak.saturating_add(1);
        } else {
            self.fail_streak = 0;
        }
    }

    /// 决策本轮是否提交歌词请求。
    ///
    /// `duration` 是当前 SMTC 快照里的时长；`wants_retry` 是当前歌词包是否仍值得重试。
    ///
    /// 只有返回 `SubmitNewTrack` / `SubmitRetry` 时调用方才会真正提交请求，本状态机
    /// 会同时记录在途请求；其余决策都应按非提交处理，让调用方本轮早退。
    pub fn decide(
        &mut self,
        key: &LyricsKey,
        duration: Duration,
        now: Instant,
        wants_retry: bool,
    ) -> LyricsPollDecision {
        let track_changed = self.last_submitted_key.as_ref() != Some(key);
        if track_changed {
            // 只在“待定 key 第一次出现”时 reset；同一 key 的后续轮询继续 observe。
            // `settled_key` 防止同一 key 在已定稿后再次被重复观测（正常 Session 流程里
            // 下一轮 last_submitted_key 已经写入，不会走到这里）。
            if self.settled_key.as_ref() != Some(key) {
                if self.pending_key.as_ref() != Some(key) {
                    self.debouncer.reset_for_new_track();
                    self.pending_key = Some(key.clone());
                }
                let obs = Observation { duration, at: now };
                let settled = self.debouncer.observe(obs) || self.debouncer.past_max_wait(now);
                if !settled {
                    return LyricsPollDecision::WaitForDuration;
                }
                self.debouncer.mark_settled();
                self.settled_key = Some(key.clone());
            }

            self.last_submitted_key = Some(key.clone());
            self.last_request_at = Some(now);
            self.fail_streak = 0;
            self.begin_in_flight(key, now);
            return LyricsPollDecision::SubmitNewTrack;
        }

        // 同一首歌：有可用结果 / 定性无歌词 ⇒ 不再请求。
        if !wants_retry {
            return LyricsPollDecision::Idle;
        }

        // 同一 key 至多一个在途请求：结果未回之前只等待，不重复提交。
        let in_flight_elapsed = self
            .in_flight
            .as_ref()
            .filter(|in_flight| in_flight.key == *key)
            .map(|in_flight| now.saturating_duration_since(in_flight.submitted_at));
        if let Some(elapsed) = in_flight_elapsed {
            if elapsed < LYRICS_IN_FLIGHT_TIMEOUT {
                return LyricsPollDecision::WaitForRetry {
                    wait: retry_wait(self.fail_streak),
                    streak: self.fail_streak,
                };
            }
            // 超时兜底：计一次失败并清掉在途，由下面的退避判断决定何时重提。
            // `last_request_at` 必须对齐到超时判定时刻：旧的提交时刻早已超过 5 秒，
            // 若沿用旧锚点，失败满 3 次后的 5 秒退避会被直接跳过、立刻重提。
            self.in_flight = None;
            self.fail_streak = self.fail_streak.saturating_add(1);
            self.last_request_at = Some(now);
        }

        // 同一首歌失败后的重试走原退避，不再经过时长去抖。
        // 歌词升级 L3：达到尝试上限后彻底停止重试，不再形成任何请求风暴。
        let max_attempts = if self.max_attempts == 0 {
            LYRICS_MAX_ATTEMPTS
        } else {
            self.max_attempts
        };
        if self.fail_streak >= max_attempts {
            return LyricsPollDecision::Idle;
        }
        let wait = retry_wait(self.fail_streak);
        if self
            .last_request_at
            .is_some_and(|t| now.saturating_duration_since(t) < wait)
        {
            return LyricsPollDecision::WaitForRetry {
                wait,
                streak: self.fail_streak,
            };
        }
        self.last_request_at = Some(now);
        self.begin_in_flight(key, now);
        LyricsPollDecision::SubmitRetry {
            wait,
            streak: self.fail_streak,
        }
    }

    /// 记录一次实际提交：保存 key 与提交时刻，重置超时计时。
    fn begin_in_flight(&mut self, key: &LyricsKey, now: Instant) {
        self.in_flight = Some(InFlight {
            key: key.clone(),
            submitted_at: now,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowody_lyrics::{Line, Lyrics};

    fn key(id: Option<&str>, title: &str) -> LyricsKey {
        (id.map(str::to_owned), title.to_owned())
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn failure_bundle() -> LyricsBundle {
        LyricsBundle::default()
    }

    fn success_bundle() -> LyricsBundle {
        LyricsBundle {
            lyrics: Lyrics {
                lines: vec![Line {
                    start: Duration::ZERO,
                    end: Duration::from_secs(1),
                    text: "测试歌词".to_owned(),
                    words: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn no_lyrics_bundle() -> LyricsBundle {
        LyricsBundle {
            no_lyrics_confirmed: true,
            ..Default::default()
        }
    }

    /// P0 回归：新 key 首轮不 settled；后续轮询不能被反复 reset。
    ///
    /// 旧实现每轮 `track_changed` 都 reset，所以第二轮（100ms）与第三轮（200ms）
    /// 都会返回未定稿，永远不会提交请求。本测试直接驱动多轮决策。
    #[test]
    fn new_key_waits_for_200ms_without_resetting_each_poll() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");

        assert_eq!(
            gate.decide(&a, Duration::from_millis(200_000), base, false),
            LyricsPollDecision::WaitForDuration,
            "新 key 首轮不能定稿"
        );
        assert_eq!(
            gate.decide(&a, Duration::from_millis(200_000), at(base, 100), false),
            LyricsPollDecision::WaitForDuration,
            "同一 key 的 100ms 轮询不能被 reset"
        );
        assert_eq!(
            gate.decide(&a, Duration::from_millis(200_000), at(base, 200), false),
            LyricsPollDecision::SubmitNewTrack,
            "同一时长累计满 200ms 应恰好定稿并提交一次"
        );
        assert_eq!(
            gate.decide(&a, Duration::from_millis(200_000), at(base, 250), false),
            LyricsPollDecision::Idle,
            "已提交且无需重试的 key 不应重复提交"
        );
    }

    /// FR-1：与上一首定稿时长相同，阈值提高到 500ms。
    #[test]
    fn same_duration_as_previous_waits_500ms() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let b = key(Some("2"), "B");
        let duration = Duration::from_millis(200_000);

        assert_eq!(
            gate.decide(&a, duration, base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 200), false),
            LyricsPollDecision::SubmitNewTrack
        );

        let b_start = at(base, 300);
        assert_eq!(
            gate.decide(&b, duration, b_start, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&b, duration, b_start + Duration::from_millis(200), false),
            LyricsPollDecision::WaitForDuration,
            "同上首 200ms 还不够，必须等 500ms"
        );
        assert_eq!(
            gate.decide(&b, duration, b_start + Duration::from_millis(499), false),
            LyricsPollDecision::WaitForDuration,
            "499ms 仍不能定稿"
        );
        assert_eq!(
            gate.decide(&b, duration, b_start + Duration::from_millis(500), false),
            LyricsPollDecision::SubmitNewTrack,
            "同上首累计满 500ms 应定稿"
        );
    }

    /// FR-1：时长持续抖动时，从新曲第一次观测起满 1s 必须强制定稿。
    #[test]
    fn changing_duration_settles_at_one_second_hard_limit() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");

        assert_eq!(
            gate.decide(&a, Duration::from_millis(100_000), base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, Duration::from_millis(200_000), at(base, 100), false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, Duration::from_millis(300_000), at(base, 200), false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, Duration::from_millis(400_000), at(base, 999), false),
            LyricsPollDecision::WaitForDuration,
            "999ms 还没到硬上限"
        );
        assert_eq!(
            gate.decide(&a, Duration::from_millis(500_000), at(base, 1000), false),
            LyricsPollDecision::SubmitNewTrack,
            "满 1s 硬上限必须定稿，不能因时长继续抖动而卡死"
        );
    }

    /// 快速切歌 A→B：A 未定稿时切到 B，必须为 B 重新计时，不能把 A 的观测算给 B。
    #[test]
    fn switching_from_unsettled_a_to_b_restarts_timer_for_b() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let b = key(Some("2"), "B");

        assert_eq!(
            gate.decide(&a, Duration::from_millis(200_000), base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, Duration::from_millis(200_000), at(base, 150), false),
            LyricsPollDecision::WaitForDuration
        );

        let b_start = at(base, 150);
        assert_eq!(
            gate.decide(&b, Duration::from_millis(180_000), b_start, false),
            LyricsPollDecision::WaitForDuration,
            "切到 B 必须重新开始观测"
        );
        assert_eq!(
            gate.decide(&b, Duration::from_millis(180_000), at(base, 250), false),
            LyricsPollDecision::WaitForDuration,
            "B 只观测了 100ms；不能沿用 A 已累计的 150ms"
        );
        assert_eq!(
            gate.decide(&b, Duration::from_millis(180_000), at(base, 350), false),
            LyricsPollDecision::SubmitNewTrack,
            "B 自己累计满 200ms 才提交"
        );
    }

    /// 去抖只在“新 key 第一发”生效：同曲失败后按 2→4→8→16→30s 指数退避重试；
    /// 换歌清零并重新走新歌去抖。
    #[test]
    fn settled_track_retries_use_backoff_without_debounce() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let b = key(Some("2"), "B");
        let duration = Duration::from_millis(200_000);

        assert_eq!(
            gate.decide(&a, duration, base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 200), false),
            LyricsPollDecision::SubmitNewTrack
        );

        // 第 1 次失败 → streak=1，等 2 秒（从提交时刻 base+200 起算）。
        gate.record_result(&failure_bundle());
        assert_eq!(gate.fail_streak(), 1);
        assert!(gate.in_flight.is_none(), "结果到达必须清除在途标记");
        assert_eq!(
            gate.decide(&a, duration, at(base, 210), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(2),
                streak: 1
            },
            "失败后必须等 2 秒，不能立刻重试，也不能再去等 200ms 去抖"
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 2_199), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 2_200), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert!(gate.in_flight.is_some(), "重试提交后重新进入在途");
        // 第二次请求在途期间，即使每 50ms 轮询也不能再提交。
        for ms in [2_250, 2_300] {
            assert_eq!(
                gate.decide(&a, duration, at(base, ms), true),
                LyricsPollDecision::WaitForRetry {
                    wait: Duration::from_secs(2),
                    streak: 1
                },
                "在途期间不能重复提交"
            );
        }

        // 第 2 次失败 → streak=2，等 4 秒（从第二次提交时刻 2200ms 起算）。
        gate.record_result(&failure_bundle());
        assert_eq!(gate.fail_streak(), 2);
        assert!(gate.in_flight.is_none());
        assert_eq!(
            gate.decide(&a, duration, at(base, 6_199), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(4),
                streak: 2
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 6_200), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(4),
                streak: 2
            },
        );
        assert!(gate.in_flight.is_some(), "重试提交后重新进入在途");

        // 第 3 次失败 → streak=3，等 8 秒（从第三次提交时刻 6200ms 起算）。
        gate.record_result(&failure_bundle());
        assert_eq!(gate.fail_streak(), 3);
        assert_eq!(
            gate.decide(&a, duration, at(base, 6_300), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(8),
                streak: 3
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 14_199), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(8),
                streak: 3
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 14_200), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(8),
                streak: 3
            }
        );
        assert!(gate.in_flight.is_some(), "重试提交后重新进入在途");

        // 切歌 B：旧曲在途不影响新曲，但新曲仍必须重新去抖；换歌清零失败计数。
        let b_start = at(base, 15_000);
        let b_duration = Duration::from_millis(180_000);
        assert_eq!(
            gate.decide(&b, b_duration, b_start, false),
            LyricsPollDecision::WaitForDuration,
            "新歌必须重新去抖，不能直接提交"
        );
        assert_eq!(
            gate.decide(&b, b_duration, b_start + Duration::from_millis(100), false),
            LyricsPollDecision::WaitForDuration,
            "新歌累计 100ms 还不能提交"
        );
        assert_eq!(
            gate.decide(&b, b_duration, b_start + Duration::from_millis(200), false),
            LyricsPollDecision::SubmitNewTrack
        );
        assert_eq!(gate.fail_streak(), 0, "换歌必须清零失败计数");
        assert_eq!(
            gate.in_flight.as_ref().map(|in_flight| &in_flight.key),
            Some(&b),
            "提交新歌后在途标记切换到新 key，并重置超时计时"
        );
    }

    /// 定性无歌词不重试。
    #[test]
    fn confirmed_no_lyrics_never_retries() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let duration = Duration::from_millis(200_000);

        assert_eq!(
            gate.decide(&a, duration, base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 200), false),
            LyricsPollDecision::SubmitNewTrack
        );
        let confirmed = no_lyrics_bundle();
        assert!(!confirmed.wants_retry());
        gate.record_result(&confirmed);
        assert_eq!(gate.fail_streak(), 0, "定性无歌词必须清零失败计数");
        assert!(gate.in_flight.is_none(), "定性无歌词也是结果，必须清除在途标记");
        for ms in [250, 1_000, 10_000, 60_000] {
            assert_eq!(
                gate.decide(&a, duration, at(base, ms), confirmed.wants_retry()),
                LyricsPollDecision::Idle,
                "no_lyrics_confirmed=true 时任何时刻都不应重试"
            );
        }
    }

    /// 规则 / 开关 / 会话重置：旧观测与旧 key 全部丢弃，同曲重新取词且不会卡住。
    #[test]
    fn reset_discards_old_observations_and_allows_fresh_refetch() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let duration = Duration::from_millis(200_000);

        // 先让 A 进入待定去抖，累计一半后重置（模拟规则/开关/会话变化）。
        assert_eq!(
            gate.decide(&a, duration, base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 100), false),
            LyricsPollDecision::WaitForDuration
        );
        gate.reset();
        assert!(!gate.has_submission());
        assert_eq!(
            gate.decide(&a, duration, at(base, 100), false),
            LyricsPollDecision::WaitForDuration,
            "重置后旧观测不能沿用"
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 250), false),
            LyricsPollDecision::WaitForDuration,
            "重置后只过了 150ms，不能沿用重置前的 100ms"
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 300), false),
            LyricsPollDecision::SubmitNewTrack,
            "重置后累计满 200ms 应重新提交"
        );

        // 已提交并成功后，再重置（同曲切规则/切开关）也必须重新去抖并再次提交。
        gate.record_result(&success_bundle());
        gate.reset();
        let refetch_at = at(base, 1_000);
        assert_eq!(
            gate.decide(&a, duration, refetch_at, false),
            LyricsPollDecision::WaitForDuration,
            "重置后即使同一首、同一时长，也必须重新开始去抖"
        );
        assert_eq!(
            gate.decide(&a, duration, refetch_at + Duration::from_millis(200), false),
            LyricsPollDecision::SubmitNewTrack,
            "重置不能保留上一规则的 previous_settled 导致 500ms 加严或永久卡住"
        );
    }

    /// P1 回归：结果一直没回时每 50ms 轮询 20 次，只允许第一次提交，不能变成请求风暴。
    #[test]
    fn in_flight_polls_every_50ms_submit_only_once() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let duration = Duration::from_millis(200_000);

        assert_eq!(
            gate.decide(&a, duration, base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 200), false),
            LyricsPollDecision::SubmitNewTrack
        );

        // 接下来 20 次轮询（200+50 ... 200+1000ms）结果都还没回来：全部是非提交决策。
        for tick in 1..=20u64 {
            let now = at(base, 200 + tick * 50);
            assert_eq!(
                gate.decide(&a, duration, now, true),
                LyricsPollDecision::WaitForRetry {
                    wait: Duration::ZERO,
                    streak: 0
                },
                "第 {tick} 次 50ms 轮询时在途未超时，不能重复提交"
            );
        }
        assert_eq!(gate.fail_streak(), 0, "结果未回且未超时不应计失败");
        assert_eq!(
            gate.in_flight.as_ref().map(|in_flight| &in_flight.key),
            Some(&a),
            "在途请求仍是第一次提交的那一个"
        );
    }

    /// 超时兜底 + 歌词升级 L3 退避：在途满 8 秒仍无结果 → 计一次失败，按
    /// 2→4→8→16→30 秒指数退避重试；连续 10 次失败后彻底停止（Idle），不再形成重试风暴。
    #[test]
    fn in_flight_timeout_resubmits_once_and_counts_failure() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let duration = Duration::from_millis(200_000);
        let submitted = at(base, 200);

        assert_eq!(
            gate.decide(&a, duration, base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, duration, submitted, false),
            LyricsPollDecision::SubmitNewTrack
        );

        // 7.999s：还在途，不重提、不计失败。
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 7_999), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::ZERO,
                streak: 0
            }
        );
        assert_eq!(gate.fail_streak(), 0);

        // 满 8s：超时计一次失败（streak=1）→ 等 2 秒（从超时判定时刻起算）。
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 8_000), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert_eq!(gate.fail_streak(), 1);
        assert!(gate.in_flight.is_none(), "超时且进入退避后不应继续留在在途状态");
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 9_999), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 10_000), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert!(gate.in_flight.is_some());

        // 第二次超时：streak=2 → 等 4 秒 → 满 4 秒重提。
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 18_000), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(4),
                streak: 2
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 21_999), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(4),
                streak: 2
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 22_000), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(4),
                streak: 2
            }
        );

        // 第三次超时：streak=3 → 等 8 秒。
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 30_000), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(8),
                streak: 3
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 38_000), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(8),
                streak: 3
            }
        );

        // 第四次超时：streak=4 → 等 16 秒。
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 46_000), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(16),
                streak: 4
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(submitted, 62_000), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(16),
                streak: 4
            }
        );

        // 第五次起 30 秒封顶，持续到第 10 次失败后 Exhausted（Idle）。
        let mut t = 70_000u64;
        assert_eq!(
            gate.decide(&a, duration, at(submitted, t), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(30),
                streak: 5
            }
        );
        let mut streak = 5u32;
        while streak < 10 {
            t += 30_000;
            assert_eq!(
                gate.decide(&a, duration, at(submitted, t), true),
                LyricsPollDecision::SubmitRetry {
                    wait: Duration::from_secs(30),
                    streak
                }
            );
            t += 8_000;
            streak += 1;
            let decision = gate.decide(&a, duration, at(submitted, t), true);
            if streak >= 10 {
                assert_eq!(decision, LyricsPollDecision::Idle, "第 10 次失败后不再重试");
            } else {
                assert_eq!(
                    decision,
                    LyricsPollDecision::WaitForRetry {
                        wait: Duration::from_secs(30),
                        streak
                    }
                );
            }
        }
        assert_eq!(gate.fail_streak(), 10);
        for extra in [1_000u64, 60_000, 600_000] {
            assert_eq!(
                gate.decide(&a, duration, at(submitted, t + extra), true),
                LyricsPollDecision::Idle,
                "尝试上限用尽后永远不再提交"
            );
        }
    }

    /// 成功结果：清除在途、清零失败计数，之后一直 Idle 不再提交。
    #[test]
    fn success_result_clears_in_flight_and_stays_idle() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let duration = Duration::from_millis(200_000);

        assert_eq!(
            gate.decide(&a, duration, base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 200), false),
            LyricsPollDecision::SubmitNewTrack
        );
        // 失败一次后重试请求处于在途（streak=1）。
        gate.record_result(&failure_bundle());
        assert_eq!(
            gate.decide(&a, duration, at(base, 250), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 2_200), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert!(gate.in_flight.is_some());

        // 重试结果成功：清除在途、streak 清零；之后一直是 Idle。
        gate.record_result(&success_bundle());
        assert_eq!(gate.fail_streak(), 0, "成功必须清零失败计数");
        assert!(gate.in_flight.is_none(), "成功结果必须清除在途标记");
        for ms in [300, 1_000, 10_000, 60_000] {
            assert_eq!(
                gate.decide(&a, duration, at(base, ms), false),
                LyricsPollDecision::Idle,
                "成功拿到歌词后任何时刻都不应再提交"
            );
        }
    }

    /// reset（规则 / 开关 / 会话变化）清空全部状态：在途、失败计数、已提交 key 与去抖观测。
    #[test]
    fn reset_clears_in_flight_failure_streak_and_allows_fresh_refetch() {
        let base = Instant::now();
        let mut gate = LyricsRequestGate::default();
        let a = key(Some("1"), "A");
        let duration = Duration::from_millis(200_000);

        assert_eq!(
            gate.decide(&a, duration, base, false),
            LyricsPollDecision::WaitForDuration
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 200), false),
            LyricsPollDecision::SubmitNewTrack
        );
        gate.record_result(&failure_bundle());
        assert_eq!(
            gate.decide(&a, duration, at(base, 250), true),
            LyricsPollDecision::WaitForRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 2_200), true),
            LyricsPollDecision::SubmitRetry {
                wait: Duration::from_secs(2),
                streak: 1
            }
        );
        assert!(gate.in_flight.is_some());
        assert_eq!(gate.fail_streak(), 1);

        gate.reset();
        assert!(gate.in_flight.is_none(), "reset 必须清空在途请求");
        assert_eq!(gate.fail_streak(), 0, "reset 必须清零失败计数");
        assert!(!gate.has_submission(), "reset 必须清空已提交 key");

        // reset 后同一首必须重新走完整 200ms 去抖，并从干净状态提交。
        assert_eq!(
            gate.decide(&a, duration, at(base, 3_000), true),
            LyricsPollDecision::WaitForDuration,
            "reset 后必须重新开始去抖，不能沿用旧观测"
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 3_199), true),
            LyricsPollDecision::WaitForDuration,
            "reset 后只累计了 199ms，不能提交"
        );
        assert_eq!(
            gate.decide(&a, duration, at(base, 3_200), true),
            LyricsPollDecision::SubmitNewTrack,
            "reset 后满 200ms 应重新提交新曲第一发"
        );
        assert_eq!(gate.fail_streak(), 0);
    }
}
