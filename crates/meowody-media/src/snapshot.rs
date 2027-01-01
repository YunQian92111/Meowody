// SPDX-License-Identifier: GPL-3.0-only
//! 媒体快照类型（AC-1.* / AC-2.* 的数据契约）。
//!
//! # 为什么单独一个模块
//!
//! 这些类型是 `smtc` 线程（写快照）与 `main`/`render` 线程（读快照）之间**唯一**的
//! 契约，也是 AC-1.* 全部验收的判定对象。它们必须是纯数据、可 `Clone`、可单测，
//! 不携带任何 COM 对象，否则会破坏「`arc-swap` 只读快照」的设计（§8.2）。

use std::time::Duration;

/// 播放状态（对齐 SMTC 的 `GlobalSystemMediaTransportControlsSessionPlaybackStatus`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PlaybackState {
    /// 未知 / 无会话。
    #[default]
    Closed,
    /// 打开但暂停。
    Paused,
    /// 播放中。
    Playing,
}

impl PlaybackState {
    /// 是否正在播放。
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Playing)
    }

    /// 播放/暂停按钮此刻该画「暂停」图标（意味着正在播放）。
    pub const fn shows_pause_icon(self) -> bool {
        self.is_active()
    }
}

/// 播放器的三个可用性标志（AC-2.4 / AC-3.6 依赖它们）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    /// 可以播放。
    pub can_play: bool,
    /// 可以暂停。
    pub can_pause: bool,
    /// 可以上一首。
    pub can_previous: bool,
    /// 可以下一首。
    pub can_next: bool,
    /// **可以 seek**（AC-3.6 的判据）。
    pub can_seek: bool,
}

impl Capabilities {
    /// 无会话时的全 false 能力。
    pub const NONE: Self = Self {
        can_play: false,
        can_pause: false,
        can_previous: false,
        can_next: false,
        can_seek: false,
    };

    /// 「播放/暂停」按钮是否可点（任一方向可用即可）。
    pub const fn toggle_enabled(&self) -> bool {
        self.can_play || self.can_pause
    }
}

/// 时间线（进度条用，AC-3.*）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timeline {
    /// 当前播放位置。
    pub position: Duration,
    /// 总时长。
    pub duration: Duration,
    /// 可 seek 的起点。
    pub min_seek: Duration,
    /// 可 seek 的终点。
    pub max_seek: Duration,
    /// 这份位置数据是什么时候采的（用来做播放中的外推）。
    pub captured_at: Option<std::time::Instant>,
    /// 播放器上报的 `LastUpdatedTime` 距今多久（`None` = 未上报）。
    ///
    /// **这是位置外推的关键**：SMTC 的 `Position` 是与 `LastUpdatedTime` 对齐的旧值，
    /// 直接当基准会让进度条永久落后一个上报周期。用「上报了多久」把它补到当前时刻，
    /// 每次轮询都重新算一遍，误差不会累积（AC-3.4）。
    pub update_age: Option<Duration>,
    /// 播放器上报的 `LastUpdatedTime` 年份；`None` 或 `< 2000` 表示**时间线未初始化**。
    ///
    /// 这是「这份位置可不可信」的唯一判据（见 [`crate::timeline`]）。网易云音乐
    /// 3.1.43 实测恒为 0（WinRT 零值 = 1601 年），因此它走本地计时路径。
    pub updated_year: Option<u16>,
}

impl Timeline {
    /// 两份时间线的**内容**是否相同（忽略采样时刻与新鲜度）。
    ///
    /// # 为什么要单独一个方法
    ///
    /// `captured_at` 是「这份数据什么时候采的」，`update_age` 是「上报距今多久」，
    /// 两者**每次构建快照都会变**（20 Hz 下差几毫秒）。它们参与相等性判断的后果是
    /// `snap != 上一份` 恒为真 ⇒ 界面每 50 ms 无条件重绘（实测日志 17 条/秒的空转）。
    ///
    /// 真正影响画面的只有位置与时长：位置推进该重绘，其余噪声不该。
    pub fn same_content(&self, other: &Self) -> bool {
        self.position == other.position
            && self.duration == other.duration
            && self.min_seek == other.min_seek
            && self.max_seek == other.max_seek
            && self.updated_year == other.updated_year
    }

    /// 进度比例（0..=1）。时长未知或为 0 时返回 0。
    pub fn progress(&self) -> f32 {
        let total = self.duration.as_secs_f64();
        if total <= 0.0 {
            return 0.0;
        }
        (self.position.as_secs_f64() / total).clamp(0.0, 1.0) as f32
    }

    /// 当前（外推后）的位置：播放中按 `captured_at` 起算的流逝时间补齐。
    ///
    /// 这是 AC-3.4「播放中每秒推进像素数与环境时钟一致」的实现基础：
    /// SMTC 的 `Position` 只在事件到来时更新，两次事件之间必须自己外推，
    /// 否则进度条会「一秒一跳」而不是平滑推进。
    pub fn position_at(&self, now: std::time::Instant, playing: bool) -> Duration {
        let base = self.position;
        if !playing {
            return base;
        }
        let Some(captured) = self.captured_at else {
            return base;
        };
        let elapsed = now.saturating_duration_since(captured);
        let advanced = base.saturating_add(elapsed);
        // 不要外推超过总时长
        if self.duration > Duration::ZERO {
            advanced.min(self.duration)
        } else {
            advanced
        }
    }

    /// 是否有时长信息（没有就不显示进度条内容）。
    pub const fn has_duration(&self) -> bool {
        !self.duration.is_zero()
    }
}

/// 封面缩略图（已解码的 RGBA）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artwork {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// RGBA8，长度 = width * height * 4。
    pub rgba: Vec<u8>,
    /// 由封面提取的强调色（AC-1.* 的取色，M7 用于主题）。
    pub accent: [u8; 3],
}

impl Artwork {
    /// 空封面（占位符状态）。
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.rgba.is_empty()
    }

    /// 字节长度校验（防外部数据损坏）。
    pub fn is_consistent(&self) -> bool {
        self.rgba.len() == (self.width as usize) * (self.height as usize) * 4
    }
}

/// 一次快照：界面上所有媒体相关信息的只读副本。
///
/// 由 `smtc` 线程构造，经 `arc_swap` 发布给其他线程。
#[derive(Debug, Clone, Default)]
pub struct MediaSnapshot {
    /// 是否有活动会话。
    pub has_session: bool,
    /// 播放状态。
    pub state: PlaybackState,
    /// 标题（可能为空）。
    pub title: String,
    /// 艺术家（可能为空）。
    pub artist: String,
    /// 专辑名（可能为空）。
    pub album: String,
    /// 来源应用的 AUMID（用于判断是不是网易云/QQ，§FR-5）。
    pub source_app_id: String,
    /// 能力标志。
    pub caps: Capabilities,
    /// 时间线。
    pub timeline: Timeline,
    /// 封面（`None` = 还没取到 / 没有）。
    pub artwork: Option<Artwork>,
    /// 快照版本号（单调递增，用于「快照是否变化」判定）。
    pub generation: u64,
}

/// # 为什么手写 `PartialEq`（而不是派生）
///
/// `generation` 每构建一次快照就 +1，**它记录的是「构建了几次」，不是「内容变没变」**。
/// 派生 `PartialEq` 会把它算进比较 ⇒ `snap != 上一份` 恒为真 ⇒
/// `Session::poll_media` 每 50 ms 都判定「快照变化」并置 `needs_redraw`，
/// 界面在什么都没变的时候也一直重绘（实测日志里 20 Hz 刷「媒体快照变化」）。
/// 所以相等性只看内容，`generation` 单独留给需要「是不是新对象」的调用方。
impl PartialEq for MediaSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.has_session == other.has_session
            && self.state == other.state
            && self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.source_app_id == other.source_app_id
            && self.caps == other.caps
            && self.timeline.same_content(&other.timeline)
            && self.artwork == other.artwork
    }
}

impl MediaSnapshot {
    /// 无会话的空快照。
    pub fn empty() -> Self {
        Self::default()
    }

    /// 进度条是否应该**整体隐藏**（AC-3.6）。
    ///
    /// # 判定口径
    ///
    /// 三条件同时满足才显示：
    /// 1. 有活动会话；
    /// 2. 该会话声明可以 seek（`caps.can_seek`）；
    /// 3. 有时长信息。
    ///
    /// 只要有一条不满足就**整体隐藏**——需求原文：「不显示、不可拖、不置灰、不报错、
    /// 不写错误日志」。这个函数是 AC-3.6 的唯一判定点，纯函数、可注入假快照单测。
    pub fn progress_visible(&self) -> bool {
        self.has_session && self.caps.can_seek && self.timeline.has_duration()
    }

    /// 是否有可显示的封面。
    pub fn has_artwork(&self) -> bool {
        self.artwork.as_ref().map(|a| !a.is_empty()).unwrap_or(false)
    }

    /// 是不是「有会话但暂停」。
    pub fn is_paused(&self) -> bool {
        self.has_session && self.state == PlaybackState::Paused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 采样时刻与新鲜度不能参与相等性判断。
    ///
    /// # 这个 bug 长什么样
    ///
    /// `captured_at` / `update_age` 每次构建都变 ⇒ 快照恒不相等 ⇒ 界面按轮询频率
    /// 无条件重绘（实测修 `generation` 之后仍有 17 条/秒）。
    ///
    /// 证伪过：把比较改回 `self.timeline == other.timeline`（派生比较），即 FAIL。
    #[test]
    fn timeline_sampling_noise_does_not_affect_equality() {
        let pos = Duration::from_secs(30);
        let a = Timeline {
            position: pos,
            duration: Duration::from_secs(200),
            captured_at: Some(std::time::Instant::now()),
            update_age: Some(Duration::from_millis(10)),
            ..Default::default()
        };
        let b = Timeline {
            position: pos,
            duration: Duration::from_secs(200),
            captured_at: Some(std::time::Instant::now()),
            update_age: Some(Duration::from_millis(60)),
            ..Default::default()
        };
        assert!(a.same_content(&b), "位置没动就不该因为采样时刻不同而判为内容不同");

        // 通过快照比较才是产品实际走的路：界面据此决定要不要重绘。
        let sa = MediaSnapshot {
            timeline: a,
            ..Default::default()
        };
        let sb = MediaSnapshot {
            timeline: b,
            ..Default::default()
        };
        assert_eq!(sa, sb, "快照相等性必须忽略采样时刻，否则界面按轮询频率空转重绘");
    }

    /// 位置真的推进了必须判为不同 —— 否则进度条不刷新。
    #[test]
    fn timeline_position_change_is_detected() {
        let a = Timeline {
            position: Duration::from_secs(30),
            ..Default::default()
        };
        let b = Timeline {
            position: Duration::from_secs(31),
            ..Default::default()
        };
        assert!(!a.same_content(&b));
        let sa = MediaSnapshot {
            timeline: a,
            ..Default::default()
        };
        let sb = MediaSnapshot {
            timeline: b,
            ..Default::default()
        };
        assert_ne!(sa, sb, "位置推进必须触发重绘");
    }

    /// **本缺陷的回归测试**：`generation` 递增不能让两份内容相同的快照判为不等。
    ///
    /// # 这个 bug 长什么样
    ///
    /// `generation` 每构建一次快照就 +1。派生 `PartialEq` 会把它算进去，
    /// 于是 `snap != 上一份` 恒为真 ⇒ 界面每 50 ms 无条件重绘一次，
    /// 日志里 20 Hz 刷「媒体快照变化」（实测：0.06 s 一条，内容完全没变）。
    ///
    /// 证伪过：把 `PartialEq` 改回派生（或把 `generation` 加进比较），即 FAIL。
    #[test]
    fn generation_does_not_affect_equality() {
        let a = MediaSnapshot {
            has_session: true,
            title: "歌".into(),
            generation: 1,
            ..Default::default()
        };
        let b = MediaSnapshot {
            generation: 2,
            ..a.clone()
        };
        assert_eq!(a, b, "generation 只是构建计数，不能参与相等性判断");
    }

    /// 内容真的变了就必须判为不等 —— 否则界面永远不重绘。
    #[test]
    fn content_change_is_detected() {
        let a = MediaSnapshot {
            title: "A".into(),
            ..Default::default()
        };
        let b = MediaSnapshot {
            title: "B".into(),
            ..a.clone()
        };
        assert_ne!(a, b);
    }

    #[test]
    fn empty_snapshot_has_no_session_and_hides_progress() {
        let s = MediaSnapshot::empty();
        assert!(!s.has_session);
        assert!(!s.progress_visible());
        assert!(!s.has_artwork());
        assert_eq!(s.state, PlaybackState::Closed);
    }

    /// AC-3.6 的核心：`can_seek == false` 时必须整体隐藏。
    #[test]
    fn ac_3_6_progress_hidden_when_cannot_seek() {
        let s = MediaSnapshot {
            has_session: true,
            caps: Capabilities {
                can_seek: false,
                can_play: true,
                ..Default::default()
            },
            timeline: Timeline {
                duration: Duration::from_secs(200),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(!s.progress_visible(), "can_seek=false 必须隐藏进度条");
    }

    /// 能 seek 但没时长：同样隐藏（没东西可画）。
    #[test]
    fn progress_hidden_without_duration() {
        let s = MediaSnapshot {
            has_session: true,
            caps: Capabilities {
                can_seek: true,
                ..Default::default()
            },
            timeline: Timeline::default(),
            ..Default::default()
        };
        assert!(!s.progress_visible());
    }

    /// 三个条件都满足才显示。
    #[test]
    fn progress_visible_when_all_conditions_met() {
        let s = MediaSnapshot {
            has_session: true,
            caps: Capabilities {
                can_seek: true,
                ..Default::default()
            },
            timeline: Timeline {
                duration: Duration::from_secs(200),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(s.progress_visible());
    }

    /// 切到能 seek 的会话后必须自动重新出现（AC-3.6 后半句）。
    #[test]
    fn ac_3_6_progress_reappears_after_capability_change() {
        let mut s = MediaSnapshot {
            has_session: true,
            caps: Capabilities {
                can_seek: false,
                ..Default::default()
            },
            timeline: Timeline {
                duration: Duration::from_secs(100),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(!s.progress_visible());
        s.caps.can_seek = true;
        assert!(s.progress_visible(), "能力恢复后必须自动重新出现");
    }

    #[test]
    fn progress_ratio_is_clamped() {
        let t = Timeline {
            position: Duration::from_secs(300),
            duration: Duration::from_secs(200),
            ..Default::default()
        };
        assert_eq!(t.progress(), 1.0);
        let t2 = Timeline {
            position: Duration::from_secs(50),
            duration: Duration::from_secs(200),
            ..Default::default()
        };
        assert!((t2.progress() - 0.25).abs() < 1e-6);
        let t3 = Timeline {
            position: Duration::from_secs(50),
            duration: Duration::ZERO,
            ..Default::default()
        };
        assert_eq!(t3.progress(), 0.0);
    }

    /// AC-3.4 的外推：暂停不外推，播放按墙钟推进，且不超过时长。
    #[test]
    fn timeline_extrapolation() {
        let now = std::time::Instant::now();
        let t = Timeline {
            position: Duration::from_secs(10),
            duration: Duration::from_secs(20),
            captured_at: Some(now - Duration::from_millis(500)),
            ..Default::default()
        };
        // 暂停：位置不动
        assert_eq!(t.position_at(now, false), Duration::from_secs(10));
        // 播放：0.5 秒过去 → 10.5 秒
        let p = t.position_at(now, true);
        assert!(
            p >= Duration::from_millis(10_400) && p <= Duration::from_millis(10_600),
            "p={p:?}"
        );
        // 外推不会超过总时长
        let t2 = Timeline {
            position: Duration::from_millis(19_900),
            duration: Duration::from_secs(20),
            captured_at: Some(now - Duration::from_secs(3)),
            ..Default::default()
        };
        assert_eq!(t2.position_at(now, true), Duration::from_secs(20));
    }

    #[test]
    fn playback_state_icon_logic() {
        assert!(PlaybackState::Playing.shows_pause_icon());
        assert!(!PlaybackState::Paused.shows_pause_icon());
        assert!(!PlaybackState::Closed.shows_pause_icon());
        assert!(PlaybackState::Playing.is_active());
        assert!(!PlaybackState::Paused.is_active());
    }

    #[test]
    fn capabilities_toggle_needs_either_direction() {
        assert!(!Capabilities::NONE.toggle_enabled());
        assert!(
            Capabilities {
                can_play: true,
                ..Capabilities::NONE
            }
            .toggle_enabled()
        );
        assert!(
            Capabilities {
                can_pause: true,
                ..Capabilities::NONE
            }
            .toggle_enabled()
        );
    }

    #[test]
    fn artwork_consistency_check() {
        let a = Artwork {
            width: 2,
            height: 2,
            rgba: vec![0; 16],
            accent: [1, 2, 3],
        };
        assert!(a.is_consistent());
        assert!(!a.is_empty());
        let bad = Artwork {
            width: 2,
            height: 2,
            rgba: vec![0; 15],
            accent: [0; 3],
        };
        assert!(!bad.is_consistent());
        let empty = Artwork {
            width: 0,
            height: 0,
            rgba: vec![],
            accent: [0; 3],
        };
        assert!(empty.is_empty());
    }

    #[test]
    fn paused_state_detection() {
        let s = MediaSnapshot {
            has_session: true,
            state: PlaybackState::Paused,
            ..Default::default()
        };
        assert!(s.is_paused());
        let s2 = MediaSnapshot {
            has_session: false,
            state: PlaybackState::Paused,
            ..Default::default()
        };
        assert!(!s2.is_paused(), "无会话时不算暂停");
    }
}
