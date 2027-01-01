// SPDX-License-Identifier: GPL-3.0-only
//! 时间线解析：把「播放器上报的原始时间线」变成「进度条能直接用的位置/时长」。
//!
//! # 为什么需要这一层（来自 M5 的真机实测）
//!
//! SMTC 的 `TimelineProperties` 是**可选**的。实测两类播放器：
//!
//! | 播放器 | StartTime/EndTime/Position | LastUpdatedTime | `IsPlaybackPositionEnabled` |
//! |---|---|---|---|
//! | `Windows.Media.Playback.MediaPlayer`（自建会话） | 全部有效 | 有效 | **true** |
//! | 网易云音乐 3.1.43 | **全部 0** | **0（1601 年，未初始化）** | **false** |
//!
//! 网易云这类播放器的 `TryChangePlaybackPositionAsync` 甚至**恒返回成功但内部不执行**
//! （M5 决定性实验已证实），所以不能拿「调用是否返回 Ok」当能力判据。
//!
//! # 判据（与社区项目一致）
//!
//! `ChissaQAQ/TaskbarLyrics`（MIT）`Media/SmtcListener.cs:233-246`：
//! ```text
//! hasTimeline = updatedUtc.Year > 2000 && (durationS > 0 || rawPosS > 0)
//! ```
//! 我们照抄这个判据（只借思路，代码自己写）。
//!
//! # 位置怎么来
//!
//! - **有时间线**：上报位置 + （当前时刻 − 上报时刻）的外推，误差不随轮询次数累积；
//! - **没有时间线**：以「观测到的位置」为基准做本地推进（`PositionTracker`），
//!   切歌/暂停/恢复都按状态机规则处理。
//!
//! 两种情形最后都交给 [`meowody_core::PositionTracker`]，所以 AC-3.4 的漂移性质
//! 只依赖那一个纯函数（已被单测钉死）。

use std::time::Duration;

use meowody_core::PositionTracker;

use crate::snapshot::{MediaSnapshot, PlaybackState};

/// 时间线是否被播放器真正填过（`LastUpdatedTime` 的年份下限）。
///
/// 1601 是 WinRT 的零值，2000 是社区项目用的阈值，两者之间没有真实含义，
/// 取 2000 只是为了避免「1970 附近的时区偏移」被误判成有效。
pub const MIN_VALID_YEAR: u16 = 2000;

/// 提交 seek 之后，等播放器「自己承认」跳转的时间窗。
///
/// # 为什么需要（M5 真机实测）
///
/// `Windows.Media.Playback.MediaPlayer` 的 SMTC 时间线有个坑：
/// `LastUpdatedTime` 在播放开始时被写一次真实年份（2026）之后**永不更新**，
/// `Position` 恒为 0，即使 `PlaybackSession.Position` 证明播放器内部确实跳到了 2.2s。
///
/// 如果我们在 seek 之后继续按「raw 变了就重新同步」，就会把位置打回 `0 + age`，
/// 实测偏差 **+1165ms**（AC-3.3 只允许 ±150ms）。所以 seek 之后必须：
///
/// - 窗口内：**只信自己的本地推进**（基准 = 目标位置）；
/// - 窗口内观察到播放器上报值真的接近目标 → 确认，恢复正常同步；
/// - 窗口结束仍没确认 → 认定这台播放器不回报 seek，继续本地推进（并且不再因为
///   「raw 没变」而反复重置）。
pub const SEEK_CONFIRM_WINDOW: Duration = Duration::from_millis(1000);

/// 判定 seek 是否被播放器确认的容差（与 AC-3.3 的 ±150ms 一致）。
pub const SEEK_CONFIRM_TOLERANCE: Duration = Duration::from_millis(150);

/// 一次解析的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTimeline {
    /// 当前推算位置（已按总时长截断）。
    pub position: Duration,
    /// 总时长（`ZERO` 表示未知）。
    pub duration: Duration,
    /// 播放器是否上报了**有效**时间线（决定「位置可否信」）。
    pub has_timeline: bool,
    /// 是否在推进。
    pub playing: bool,
}

impl ResolvedTimeline {
    /// 空结果（无会话 / 时长未知）。
    pub const EMPTY: Self = Self {
        position: Duration::ZERO,
        duration: Duration::ZERO,
        has_timeline: false,
        playing: false,
    };

    /// 进度比例（0..=1）；时长未知时为 0。
    pub fn fraction(&self) -> f32 {
        meowody_core::fraction(self.position, self.duration)
    }

    /// 是否有可画的时长。
    pub const fn has_duration(&self) -> bool {
        !self.duration.is_zero()
    }
}

/// 时间线解析器：持有本地位置推进器，逐次消费快照。
#[derive(Debug, Clone, Default)]
pub struct TimelineResolver {
    tracker: PositionTracker,
    /// 上一次观测的「曲目身份」（标题+艺术家+时长），用于识别切歌。
    last_identity: (String, String, Duration),
    /// 最近一次有效时间线的 (raw 位置, 上报时刻 tick)。
    last_raw: Option<(Duration, Duration)>,
    /// seek 待确认状态：(目标位置, 提交时刻 tick)。窗口内只信本地推进。
    pending_seek: Option<(Duration, Duration)>,
}

impl TimelineResolver {
    /// 新建解析器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 判断一份快照的时间线是否有效。
    ///
    /// 判据与社区项目一致：`LastUpdatedTime` 必须是一个真实年份，且时长或位置至少有一个非 0。
    /// 只看 `duration > 0` 是不够的：有些播放器会填时长但不填更新时刻（位置不可信）。
    ///
    /// 注意：这条判据**只说明播放器填过时间线**，不说明它此后还在更新（`MediaPlayer`
    /// 就是填一次之后不动）。跟 seek 有关的信任问题由 [`SEEK_CONFIRM_WINDOW`] 处理。
    pub fn is_timeline_valid(snapshot: &MediaSnapshot) -> bool {
        let year = snapshot.timeline.updated_year.unwrap_or(0);
        if year < MIN_VALID_YEAR {
            return false;
        }
        snapshot.timeline.has_duration() || !snapshot.timeline.position.is_zero()
    }

    /// 消费一份快照，返回可用于绘制的时间线。
    ///
    /// `tick`：当前单调 tick（来自 [`crate::clock::now`]）。
    /// `seek_override`：刚提交过 seek 的目标位置；有值时立刻以它为基准（AC-3.3）。
    pub fn resolve(
        &mut self,
        snapshot: &MediaSnapshot,
        tick: Duration,
        seek_override: Option<Duration>,
    ) -> ResolvedTimeline {
        if !snapshot.has_session {
            self.reset();
            return ResolvedTimeline::EMPTY;
        }

        let playing = snapshot.state == PlaybackState::Playing;
        let duration = snapshot.timeline.duration;
        let valid = Self::is_timeline_valid(snapshot);

        // 切歌识别：身份变了就清掉基准，避免把上一首的位置带过来。
        let identity = (snapshot.title.clone(), snapshot.artist.clone(), duration);
        if identity != self.last_identity {
            self.tracker.reset();
            self.last_raw = None;
            self.pending_seek = None;
            self.last_identity = identity;
        }

        // 刚提交 seek：以目标为基准，并进入「待确认」窗口，不等播放器回报。
        if let Some(target) = seek_override {
            self.tracker.seek_to(target, tick, playing);
            self.last_raw = Some((target, tick));
            self.pending_seek = Some((target, tick));
        } else if let Some((target, at)) = self.pending_seek {
            // ---- seek 待确认窗口（见 SEEK_CONFIRM_WINDOW 的文档）----
            let raw = snapshot.timeline.position;
            // 精确跳转的播放器在 seek 后立刻上报 `raw == target`；若再要求
            // `raw != last_raw`，确认分支永远进不去，只能等 1 秒超时（该分支失效）。
            let confirmed = seek_confirmed(valid, raw, target);
            if confirmed {
                // 播放器真的跳到了目标位置：恢复正常同步。
                self.tracker
                    .observe_with_latency(raw, snapshot.timeline.update_age.unwrap_or_default(), tick, playing);
                self.last_raw = Some((raw, tick));
                self.pending_seek = None;
            } else if tick.saturating_sub(at) >= SEEK_CONFIRM_WINDOW {
                // 窗口结束仍未确认：这台播放器不回报 seek（MediaPlayer 就是），
                // 去掉待确认状态，之后按「本地推进 + 观测值不变就不重置」继续。
                self.pending_seek = None;
                self.tracker.set_playing(tick, playing);
                self.last_raw = Some((raw, tick));
            } else {
                // 窗口内：只信本地推进（基准已经是 target）。
                self.tracker.set_playing(tick, playing);
            }
        } else if valid {
            let raw = snapshot.timeline.position;
            let age = snapshot.timeline.update_age.unwrap_or_default();
            let changed = self.last_raw.map(|(r, _)| r != raw).unwrap_or(true);
            if changed {
                self.tracker.observe_with_latency(raw, age, tick, playing);
                self.last_raw = Some((raw, tick));
            } else {
                self.tracker.set_playing(tick, playing);
            }
        } else {
            // 无有效时间线：只用「观测到的位置」做基准；网易云恒为 0，
            // 但 PositionTracker 的「值没变不重置基准」规则会让本地计时继续走。
            let raw = snapshot.timeline.position;
            self.tracker.observe(raw, tick, playing);
        }

        let position = self.tracker.clamped_position_at(tick, duration);
        ResolvedTimeline {
            position,
            duration,
            has_timeline: valid,
            playing,
        }
    }

    /// 消费一份快照，**优先用 elog 的真实位置**（网易云专用通道）。
    ///
    /// # 为什么要单独一个入口而不是改 `resolve`
    ///
    /// `resolve` 面对的是「SMTC 报了时间线」这条通用路径，它的 `SEEK_CONFIRM_WINDOW`
    /// 等逻辑全是为「播放器上报值可能陈旧」设计的。elog 的位置是客户端自己写的
    /// **权威事实**（实测 10 秒误差 7 ms），不需要任何猜测或确认窗口——
    /// 硬塞进 `resolve` 只会让两套判据互相干扰。
    ///
    /// # 优先级
    ///
    /// 1. elog 可用（`is_usable()`）⇒ **完全以 elog 为准**（位置 + 播放状态）。
    /// 2. 否则退回 `resolve` 的原有逻辑（MediaPlayer 等能正常上报时间线的播放器）。
    ///
    /// `elog_now_ms` 是 `GetTickCount64` 当前值；调用方每轮取一次传进来，
    /// 本函数保持纯逻辑（AC-NF6.1：不碰系统调用）。
    pub fn resolve_with_elog(
        &mut self,
        snapshot: &MediaSnapshot,
        tick: Duration,
        seek_override: Option<Duration>,
        elog: Option<(&crate::elog::ElogState, u64)>,
    ) -> ResolvedTimeline {
        if !snapshot.has_session {
            self.reset();
            return ResolvedTimeline::EMPTY;
        }

        let fallback = |this: &mut Self| this.resolve(snapshot, tick, seek_override);

        let Some((state, now_ms)) = elog else {
            return fallback(self);
        };
        if !state.is_usable() {
            return fallback(self);
        }

        // 只在「当前会话确实是网易云」时采用：别的播放器也可能有 elog 残留。
        // AUMID 判据与 `meowody-lyrics::LyricSource::from_aumid` 保持一致。
        if !snapshot.source_app_id.to_ascii_lowercase().contains("cloudmusic") {
            return fallback(self);
        }

        // elog 自己也说「没在放」时不要硬编状态：退回通用路径，
        // 让 SMTC 的 PlaybackStatus 说话（两者不一致说明日志里是上一个会话的残留）。
        let elog_playing = state.play == crate::elog::ElogPlayState::Playing;
        let smtc_playing = snapshot.state.is_active();
        if !elog_playing && !smtc_playing {
            // 都说不播：位置就是 elog 的基准（暂停点），状态为暂停。
            let duration = if snapshot.timeline.duration.is_zero() {
                state.current_track_duration().unwrap_or_default()
            } else {
                snapshot.timeline.duration
            };
            return ResolvedTimeline {
                position: state.base.min(if duration.is_zero() { state.base } else { duration }),
                duration,
                has_timeline: true,
                playing: false,
            };
        }

        // 时长优先级：SMTC 非零值 > elog 元信息里与当前 songId 对应的 track.duration。
        // 歌词带回的时长由上层（Session）作为第三优先级补充，不覆盖这里的真实值。
        let duration = if snapshot.timeline.duration.is_zero() {
            state.current_track_duration().unwrap_or_default()
        } else {
            snapshot.timeline.duration
        };
        // seek 刚提交时以目标为准（AC-3.3 的 500ms 保持窗口），
        // elog 里那条 seek 事件可能要等客户端写盘才出现，不能干等。
        let position = match seek_override {
            Some(target) => target,
            None => state.position_at(now_ms),
        };
        let position = if duration.is_zero() {
            position
        } else {
            position.min(duration)
        };

        ResolvedTimeline {
            position,
            duration,
            // elog 给的就是权威时间线 —— 对上层而言「有时间线」这件事成立。
            has_timeline: true,
            playing: elog_playing || smtc_playing,
        }
    }

    /// 拖动/seek 提交后立刻对齐（AC-3.3：不等下一个快照）。
    ///
    /// 同时记下「待确认」状态：接下来 [`SEEK_CONFIRM_WINDOW`] 内只信本地推进。
    /// 重复提交同一个目标（主循环每帧都会带着 override 调一次）**不会**把窗口重新计时，
    /// 否则窗口会被无限延长，等于永远不信任播放器。
    pub fn seek_to(&mut self, target: Duration, tick: Duration, playing: bool) {
        self.tracker.seek_to(target, tick, playing);
        self.last_raw = Some((target, tick));
        let keep_at = match self.pending_seek {
            Some((t0, at)) if t0 == target => at,
            _ => tick,
        };
        self.pending_seek = Some((target, keep_at));
    }

    /// 无会话时清空。
    pub fn reset(&mut self) {
        self.tracker.reset();
        self.last_raw = None;
        self.pending_seek = None;
        self.last_identity = (String::new(), String::new(), Duration::ZERO);
    }

    /// 是否还在等播放器确认一次 seek（诊断/测试用）。
    pub fn is_seek_pending(&self) -> bool {
        self.pending_seek.is_some()
    }

    /// 当前推算位置（诊断用）。
    pub fn position_at(&self, tick: Duration) -> Duration {
        self.tracker.position_at(tick)
    }
}

/// seek 是否被播放器确认：只看有效时间线上报值是否落入 ±150ms 容差。
fn seek_confirmed(valid: bool, raw: Duration, target: Duration) -> bool {
    valid && raw.abs_diff(target) <= SEEK_CONFIRM_TOLERANCE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{Capabilities, MediaSnapshot};

    fn snapshot(
        title: &str,
        position_ms: u64,
        duration_ms: u64,
        updated_year: Option<u16>,
        playing: bool,
    ) -> MediaSnapshot {
        MediaSnapshot {
            has_session: true,
            state: if playing {
                PlaybackState::Playing
            } else {
                PlaybackState::Paused
            },
            title: title.to_string(),
            artist: "artist".to_string(),
            caps: Capabilities {
                can_seek: true,
                ..Default::default()
            },
            timeline: crate::snapshot::Timeline {
                position: Duration::from_millis(position_ms),
                duration: Duration::from_millis(duration_ms),
                min_seek: Duration::ZERO,
                max_seek: Duration::from_millis(duration_ms),
                captured_at: None,
                update_age: Some(Duration::ZERO),
                updated_year,
            },
            ..Default::default()
        }
    }

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn timeline_validity_follows_community_rule() {
        // 正常播放器：年份有效 + 有时长
        assert!(TimelineResolver::is_timeline_valid(&snapshot(
            "a",
            1_000,
            200_000,
            Some(2026),
            true
        )));
        // 网易云：年份 1601（WinRT 零值）
        assert!(!TimelineResolver::is_timeline_valid(&snapshot(
            "a",
            0,
            0,
            Some(1601),
            true
        )));
        // 年份缺失
        assert!(!TimelineResolver::is_timeline_valid(&snapshot(
            "a", 5_000, 0, None, true
        )));
        // 年份不对但时长有效 → 仍判无效（位置不可信）
        assert!(!TimelineResolver::is_timeline_valid(&snapshot(
            "a",
            0,
            200_000,
            Some(1601),
            true
        )));
    }

    #[test]
    fn valid_timeline_extrapolates_between_updates() {
        let mut r = TimelineResolver::new();
        let s = snapshot("song", 10_000, 200_000, Some(2026), true);
        let t0 = r.resolve(&s, ms(1_000), None);
        assert!(t0.has_timeline);
        assert_eq!(t0.position, ms(10_000));
        assert_eq!(t0.duration, ms(200_000));
        // 两次快照之间（tick 走了 2 秒）位置必须自己往前走
        assert_eq!(r.position_at(ms(3_000)), ms(12_000));
    }

    /// 网易云式：时间线全 0，位置必须靠本地计时推进，而不是永远 0。
    #[test]
    fn invalid_timeline_still_advances_locally() {
        let mut r = TimelineResolver::new();
        let s = snapshot("netease", 0, 0, Some(1601), true);
        let t = r.resolve(&s, ms(0), None);
        assert!(!t.has_timeline);
        assert!(!t.has_duration(), "网易云没有时长，进度条本来就不该显示");
        // 反复观测同一份快照（20 Hz 轮询）时，本地位置继续走
        for tick in [50u64, 100, 500, 1_000, 5_000] {
            r.resolve(&s, ms(tick), None);
            assert_eq!(r.position_at(ms(tick)), ms(tick), "tick={tick}");
        }
    }

    /// 切歌必须把位置打回新歌的位置，不能把上一首累计的位置带过去。
    #[test]
    fn track_change_resets_position() {
        let mut r = TimelineResolver::new();
        let a = snapshot("A", 0, 200_000, Some(2026), true);
        r.resolve(&a, ms(0), None);
        assert_eq!(r.position_at(ms(30_000)), ms(30_000));

        // 切到 B：B 的原始位置是 5 秒
        let b = snapshot("B", 5_000, 180_000, Some(2026), true);
        let rb = r.resolve(&b, ms(30_000), None);
        assert_eq!(rb.position, ms(5_000), "切歌后必须以新歌位置为准");
        assert_eq!(r.position_at(ms(31_000)), ms(6_000));
    }

    /// AC-3.3：提交 seek 后立刻以目标为基准，不等播放器回报。
    #[test]
    fn seek_override_applies_immediately() {
        let mut r = TimelineResolver::new();
        let s = snapshot("song", 10_000, 200_000, Some(2026), true);
        r.resolve(&s, ms(0), None);

        let t = r.resolve(&s, ms(1_000), Some(ms(150_000)));
        assert_eq!(t.position, ms(150_000), "seek 后必须立刻对齐到目标");
        // 500ms 后（AC-3.3 的判定时刻）应落在 ±150ms 内
        assert!(meowody_core::SeekVerification::new(ms(150_500)).is_satisfied(r.position_at(ms(1_500))));
    }

    /// P2-25：精确跳转的播放器上报 `raw == target` 时也必须**立即确认** seek，
    /// 不能因 `raw` 没变化而走满 1 秒超时分支。
    #[test]
    fn exact_seek_report_is_confirmed_immediately() {
        assert!(seek_confirmed(true, ms(30_000), ms(30_000)));
        assert!(seek_confirmed(true, ms(30_100), ms(30_000)));
        assert!(!seek_confirmed(true, ms(30_200), ms(30_000)));
        assert!(!seek_confirmed(false, ms(30_000), ms(30_000)));

        let mut r = TimelineResolver::new();
        let s = snapshot("song", 30_000, 200_000, Some(2026), true);
        r.resolve(&s, ms(0), None);
        // 提交 seek 到 30s，下一帧播放器精确回报 30s（与 seek 前的 last_raw 相同）。
        r.resolve(&s, ms(1_000), Some(ms(30_000)));
        assert!(r.is_seek_pending());
        let t = r.resolve(&s, ms(1_050), None);
        assert!(!r.is_seek_pending(), "精确上报目标位置必须立刻确认");
        assert!(
            t.position.abs_diff(ms(30_000)) <= ms(100),
            "确认后应停在目标附近：{:?}",
            t.position
        );
    }

    #[test]
    fn no_session_resets_everything() {
        let mut r = TimelineResolver::new();
        let s = snapshot("song", 10_000, 200_000, Some(2026), true);
        r.resolve(&s, ms(0), None);
        let empty = MediaSnapshot::empty();
        let t = r.resolve(&empty, ms(1_000), None);
        assert_eq!(t, ResolvedTimeline::EMPTY);
        assert_eq!(r.position_at(ms(2_000)), Duration::ZERO);
    }

    /// 暂停时不推进，恢复后从暂停点继续。
    #[test]
    fn pause_freezes_then_resumes() {
        let mut r = TimelineResolver::new();
        let play = snapshot("song", 0, 200_000, Some(2026), true);
        r.resolve(&play, ms(0), None);
        assert_eq!(r.position_at(ms(10_000)), ms(10_000));

        let paused = snapshot("song", 0, 200_000, Some(2026), false);
        let rp = r.resolve(&paused, ms(10_000), None);
        assert!(!rp.playing);
        assert_eq!(r.position_at(ms(60_000)), ms(10_000), "暂停 50 秒位置不动");

        let resumed = snapshot("song", 0, 200_000, Some(2026), true);
        r.resolve(&resumed, ms(60_000), None);
        assert_eq!(r.position_at(ms(60_000)), ms(10_000), "恢复瞬间不跳变");
        assert_eq!(r.position_at(ms(61_000)), ms(11_000));
    }

    #[test]
    fn fraction_matches_position_over_duration() {
        let s = snapshot("song", 30_000, 120_000, Some(2026), true);
        let mut r = TimelineResolver::new();
        let t = r.resolve(&s, ms(0), None);
        assert!((t.fraction() - 0.25).abs() < 1e-6);
    }

    /// **回归**（M5 真机实测缺陷）：`MediaPlayer` 的 `Position` 恒 0、
    /// `LastUpdatedTime` 只写一次，seek 之后如果继续按 `raw + age` 外推，
    /// 进度条会跳回旧位置（实测 +1165ms）。修复后 seek 必须留在目标附近。
    ///
    /// 真机证据：`PlaybackSession.Position` 确实跳到 3.343s，而 SMTC `Position` 恒 0、
    /// `LastUpdatedTime` 全程一个值。
    #[test]
    fn seek_survives_stale_timeline_like_mediaplayer() {
        let mut r = TimelineResolver::new();
        // MediaPlayer 式快照：年份真实（2026）、有 EndTime、Position 恒 0。
        let mut s = snapshot("mediaplayer", 0, 5_572, Some(2026), true);
        // 播放开始时 LastUpdatedTime 距今 0.2 秒。
        s.timeline.update_age = Some(ms(200));

        // 播放 2 秒：位置按 age 补偿后 ≈ 2s（age 也在长）
        let t0 = r.resolve(&s, ms(0), None);
        assert_eq!(t0.position, ms(200));
        s.timeline.update_age = Some(ms(200) + ms(2_000));
        let t1 = r.resolve(&s, ms(2_000), None);
        assert_eq!(t1.position, ms(2_200), "自然播放时 age 补偿等于已播放时长");

        // seek 到 3.343s 并保持 pending 窗口
        let target = ms(3_343);
        r.seek_to(target, ms(2_000), true);
        let mut last = target;
        // 接下来 3 秒：SMTC 的 Position 仍是 0、age 继续增长到 5.2s
        for step in 1..=12u64 {
            let tick = ms(2_000) + ms(step * 250);
            s.timeline.update_age = Some(ms(200) + tick);
            let out = r.resolve(&s, tick, None);
            last = out.position;
            let drift = out.position.abs_diff(target);
            // 目标之后还要加上本地流逝的时间，只要求「不跳回 0 附近」
            assert!(
                out.position >= target,
                "step {step}: seek 后位置 {:?} 不得小于目标 {:?}（旧实现会跳回 0+age）",
                out.position,
                target
            );
            assert!(drift < Duration::from_millis(4_000), "step {step}: 漂移 {drift:?} 过大");
        }
        println!("seek 后 3 秒最终位置 = {:?}（目标 {:?}）", last, target);
        assert!(last >= target, "最终位置必须 ≥ 目标");
    }

    /// seek 之后如果播放器**真的**回报了接近目标的位置，必须确认并恢复正常同步。
    #[test]
    fn seek_is_confirmed_when_player_reports_target() {
        let mut r = TimelineResolver::new();
        // 一开始时间线有效但位置是 0
        let mut s = snapshot("goodplayer", 0, 200_000, Some(2026), true);
        r.resolve(&s, ms(0), None);
        // seek 到 60s
        let target = ms(60_000);
        r.seek_to(target, ms(0), true);
        assert!(r.is_seek_pending(), "提交 seek 后应进入待确认");
        // 播放器在 200ms 后上报了 60.05s（在 ±150ms 内）
        s.timeline.position = ms(60_050);
        s.timeline.update_age = Some(ms(10));
        let out = r.resolve(&s, ms(200), None);
        assert!(!r.is_seek_pending(), "播放器回报接近目标后应退出待确认");
        assert!(
            out.position >= ms(59_900) && out.position <= ms(60_300),
            "确认后位置应≈目标，实际 {:?}",
            out.position
        );
    }

    /// 待确认窗口内重复提交同一目标不能把窗口无限延长。
    #[test]
    fn repeated_same_seek_does_not_extend_window() {
        let mut r = TimelineResolver::new();
        let s = snapshot("p", 0, 200_000, Some(2026), true);
        r.resolve(&s, ms(0), None);
        let target = ms(60_000);
        r.seek_to(target, ms(0), true);
        // 主循环每帧都会带着同一个 override 调 seek_to；窗口起点不能被刷新
        for step in 1..=8u64 {
            r.seek_to(target, ms(step * 100), true);
        }
        // 到 1000ms 时应已过期
        let out = r.resolve(&s, ms(1_000), None);
        assert!(!r.is_seek_pending(), "窗口应已结束（起点未被刷新），实际仍 pending");
        let _ = out;
    }

    // ---- elog 通道（网易云真实位置）----

    fn elog_playing(base_ms: u64, base_uptime: u64) -> crate::elog::ElogState {
        crate::elog::ElogState {
            play: crate::elog::ElogPlayState::Playing,
            song_id: Some("1351520305".into()),
            song_id_uptime_ms: Some(base_uptime),
            base: Duration::from_millis(base_ms),
            base_uptime_ms: base_uptime,
            last_seq: 1,
            ..Default::default()
        }
    }

    /// 网易云会话 + 可用 elog ⇒ 位置完全来自 elog，与 SMTC 的 0 无关。
    #[test]
    fn elog_overrides_empty_smtc_timeline() {
        let mut s = snapshot("歌", 0, 0, None, true);
        s.source_app_id = "cloudmusic.exe".into();

        let mut r = TimelineResolver::new();
        let elog = elog_playing(0, 1_000);
        // SMTC 的 tick 与本函数的 uptime 是两套时间，这里刻意让 tick 为一个无关值，
        // 证明位置**只**由 elog 决定。
        let out = r.resolve_with_elog(&s, ms(999_999), None, Some((&elog, 11_000)));
        assert_eq!(
            out.position,
            Duration::from_secs(10),
            "位置必须来自 elog（11s - 1s = 10s），不能被 SMTC 的 0 覆盖"
        );
        assert!(out.playing);
        assert!(out.has_timeline, "elog 给了权威时间线");
    }

    /// 会话不是网易云时不采用 elog（防止上一个会话的残留污染别的播放器）。
    #[test]
    fn elog_is_ignored_for_other_players() {
        let mut s = snapshot("歌", 0, 0, None, true);
        s.source_app_id = "Spotify.exe".into();

        let mut r = TimelineResolver::new();
        let elog = elog_playing(0, 1_000);
        let out = r.resolve_with_elog(&s, ms(0), None, Some((&elog, 11_000)));
        assert_eq!(out.position, Duration::ZERO, "非网易云会话不得使用 elog 的位置");
    }

    /// elog 不可用（没装/没起/编码变了）⇒ 完全退回原路径，行为不变。
    #[test]
    fn unusable_elog_falls_back_to_smtc_path() {
        let mut s = snapshot("歌", 3_000, 200_000, Some(2026), true);
        s.source_app_id = "cloudmusic.exe".into();

        let mut r = TimelineResolver::new();
        let out_with = r.resolve_with_elog(&s, ms(0), None, None);

        let mut r2 = TimelineResolver::new();
        let out_plain = r2.resolve(&s, ms(0), None);

        assert_eq!(
            out_with.position, out_plain.position,
            "elog 不可用时必须与 `resolve` 完全一致"
        );
        assert_eq!(out_with.duration, out_plain.duration);
    }

    /// elog 说暂停、SMTC 也说暂停 ⇒ 位置冻结在基准，不推进。
    #[test]
    fn elog_paused_freezes_position() {
        let mut s = snapshot("歌", 0, 0, None, false);
        s.source_app_id = "cloudmusic.exe".into();

        let mut r = TimelineResolver::new();
        let elog = crate::elog::ElogState {
            play: crate::elog::ElogPlayState::Paused,
            song_id: Some("1".into()),
            song_id_uptime_ms: Some(1_000),
            base: Duration::from_secs(42),
            base_uptime_ms: 1_000,
            last_seq: 1,
            ..Default::default()
        };
        let a = r.resolve_with_elog(&s, ms(0), None, Some((&elog, 10_000)));
        let b = r.resolve_with_elog(&s, ms(500), None, Some((&elog, 60_000)));
        assert_eq!(a.position, Duration::from_secs(42));
        assert_eq!(b.position, Duration::from_secs(42), "暂停期间位置不得推进");
        assert!(!a.playing);
    }

    /// 刚提交 seek 时以目标为准（AC-3.3 的 500ms 保持），不等 elog 写出事件。
    #[test]
    fn elog_honours_seek_override() {
        let mut s = snapshot("歌", 0, 0, None, true);
        s.source_app_id = "cloudmusic.exe".into();

        let mut r = TimelineResolver::new();
        let elog = elog_playing(0, 1_000);
        let out = r.resolve_with_elog(&s, ms(0), Some(Duration::from_secs(120)), Some((&elog, 11_000)));
        assert_eq!(
            out.position,
            Duration::from_secs(120),
            "seek override 必须优先于 elog 的旧基准"
        );
    }

    /// 位置不得超过总时长（有时长时）。
    #[test]
    fn elog_position_is_clamped_to_duration() {
        let mut s = snapshot("歌", 0, 100_000, None, true);
        s.source_app_id = "cloudmusic.exe".into();

        let mut r = TimelineResolver::new();
        let elog = elog_playing(0, 1_000);
        // 跑了 200 秒，但总长只有 100 秒
        let out = r.resolve_with_elog(&s, ms(0), None, Some((&elog, 201_000)));
        assert_eq!(out.position, Duration::from_secs(100), "必须被总时长夹住");
    }

    #[test]
    fn elog_track_duration_fills_missing_smtc_duration_only_for_matching_song_id() {
        let mut s = snapshot("江南", 0, 0, None, true);
        s.source_app_id = "cloudmusic.exe".into();
        let mut elog = elog_playing(0, 1_000);
        elog.track_meta_id = Some("1351520305".into());
        elog.track_duration_ms = 267_946;
        let mut r = TimelineResolver::new();
        let out = r.resolve_with_elog(&s, ms(0), None, Some((&elog, 11_000)));
        assert_eq!(out.duration, ms(267_946));
        assert_eq!(out.position, Duration::from_secs(10));
        assert!(out.has_duration());
        assert!((out.fraction() - 10.0 / 267.946).abs() < 1e-4);

        // 元信息 id 与当前 songId 不同 ⇒ 不拿别的歌时长来填。
        elog.track_meta_id = Some("999".into());
        let mut r2 = TimelineResolver::new();
        let out = r2.resolve_with_elog(&s, ms(0), None, Some((&elog, 11_000)));
        assert_eq!(out.duration, Duration::ZERO);
    }

    #[test]
    fn elog_waiting_audio_start_returns_zero_position_until_leave() {
        let mut s = snapshot("爱似水仙", 0, 0, None, true);
        s.source_app_id = "cloudmusic.exe".into();
        let mut elog = crate::elog::ElogState::default();
        elog.song_id = Some("2714744130".into());
        elog.song_id_uptime_ms = Some(1_000);
        elog.play = crate::elog::ElogPlayState::Playing;
        elog.waiting_audio_start = true;
        elog.base_uptime_ms = 1_000;
        let mut r = TimelineResolver::new();
        let out = r.resolve_with_elog(&s, ms(0), None, Some((&elog, 4_500)));
        assert_eq!(out.position, Duration::ZERO, "load 后在等真实出声时不得提前走表");
        assert!(out.playing);
    }
}
