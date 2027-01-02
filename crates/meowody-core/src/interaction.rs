// SPDX-License-Identifier: GPL-3.0-only
//! 交互状态机：把鼠标事件流变成「要做什么」（AC-2.1、AC-2.4）。
//!
//! # 为什么单独一层
//!
//! 「按下一个按钮并松手 → 恰好发一次媒体命令」这类规格可以直接断言，
//! 放进 `wndproc` 就只能靠真机点击验证。这里做成纯状态机之后，
//! 「一次且仅一次」可以用单测钉死（AC-NF6.2）。
//!
//! # 事件模型
//!
//! 只有四个入口：[`Interaction::pointer_down`]、[`pointer_move`]、[`pointer_up`]、
//! [`pointer_leave`]。调用方从 `WM_LBUTTONDOWN` / `WM_MOUSEMOVE` / `WM_LBUTTONUP` /
//! `WM_MOUSELEAVE`（或 `SetCapture` 丢失）翻译过来。
//!
//! # 规则
//!
//! 1. **封面要「按下与松手在同一目标内」才算点击**——沿用 Windows 的按钮语义，
//!    避免「按下后拖出去松手」误触发（AC-2.4 的「一次且仅一次」）。
//! 2. 进度条只展示，不接受拖拽或点击跳转；封面上按下与松手产生播放/暂停。

use crate::input::{HitMap, HitTarget};

/// 界面要执行的动作用。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiAction {
    /// 上一首。
    Previous,
    /// 播放/暂停。
    TogglePlayPause,
    /// 下一首。
    Next,
    /// 什么也不做。
    None,
}

impl UiAction {
    /// 是否是「真的要做点什么」（诊断/测试用）。
    pub const fn is_action(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// 指针按下时压在哪个按钮上（用于「松手必须在同一个按钮上」的判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Press {
    /// 没有按着任何东西。
    #[default]
    None,
    /// 按在封面上（v0.4：封面就是播放/暂停键）。
    Cover,
}

/// 交互状态机。
#[derive(Debug, Clone, Default)]
pub struct Interaction {
    press: Press,
    /// 当前指针是否在 host 内（`WM_MOUSELEAVE` 后置 false）。
    pointer_inside: bool,
    /// 当前悬停目标（渲染层可以据此做 hover 高亮，M9 用）。
    hover: Option<HitTarget>,
}

impl Interaction {
    /// 新建。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前悬停目标。
    pub fn hover(&self) -> Option<HitTarget> {
        self.hover
    }

    /// v2.1 B4 §3.5：封面是否处于「按下未松手」状态（按压即时反馈用）。
    ///
    /// 与 `pointer_up` 的 `UiAction::TogglePlayPause` 判定独立：视觉按压反馈在
    /// `pointer_down` 命中封面时就立刻成立，拖离/失焦/松手才结束。
    pub fn pressed_cover(&self) -> bool {
        matches!(self.press, Press::Cover)
    }

    /// 指针是否在 host 内。
    pub const fn pointer_inside(&self) -> bool {
        self.pointer_inside
    }

    /// 清空状态（进度条被隐藏、窗口失焦、切换会话时调用）。
    ///
    /// 清除按压、悬停与「指针在 host 内」标记，**不产生动作**。
    pub fn reset(&mut self) {
        self.press = Press::None;
        self.pointer_inside = false;
        self.hover = None;
    }

    /// 左键按下。
    pub fn pointer_down(&mut self, map: &HitMap, x: i32, y: i32) -> UiAction {
        self.pointer_inside = true;
        let target = Self::resolve(map, x, y);
        self.hover = Some(target);

        match target {
            HitTarget::Cover => {
                self.press = Press::Cover;
                UiAction::None
            }
            _ => {
                self.press = Press::None;
                UiAction::None
            }
        }
    }

    /// 指针移动：更新 hover，不产生动作。
    pub fn pointer_move(&mut self, map: &HitMap, x: i32, y: i32) -> UiAction {
        self.pointer_inside = true;
        self.hover = Some(Self::resolve(map, x, y));
        UiAction::None
    }

    /// 左键松开：这里才可能产出动作。
    pub fn pointer_up(&mut self, map: &HitMap, x: i32, y: i32) -> UiAction {
        let target = Self::resolve(map, x, y);
        let press = std::mem::take(&mut self.press);

        match (press, target) {
            // 按下与松手都在封面上 ⇒ 恰好一次播放/暂停（AC-2.4）。
            (Press::Cover, HitTarget::Cover) => UiAction::TogglePlayPause,
            // 跨目标松手什么都不做（沿用 v0.3 的按钮语义）。
            _ => UiAction::None,
        }
    }

    /// 指针离开 host（`WM_MOUSELEAVE`）。
    ///
    pub fn pointer_leave(&mut self) {
        self.pointer_inside = false;
        self.hover = None;
    }

    /// 捕获丢失（`WM_CAPTURECHANGED`）：清除按压与悬停且不产生动作。
    pub fn capture_lost(&mut self) {
        self.press = Press::None;
        self.hover = None;
    }

    /// 把点解析成命中目标。
    fn resolve(map: &HitMap, x: i32, y: i32) -> HitTarget {
        map.hit(x, y)
    }
}

#[cfg(test)]
mod tests {
    //! 这里测的是 `Interaction` 的封面按压、hover 与指针进出状态机。

    use super::*;
    use crate::geometry::{Orientation, Rect, TaskbarEdge};
    use crate::input::HitMap;
    use crate::layout::{LayoutInput, compute_layout};
    use crate::units::{HOST_LEN_EPX, SHORT_EDGE_EPX};

    fn setup(edge: TaskbarEdge, dpi: u32, len: i32, thick: i32) -> (HitMap, Interaction) {
        let input = LayoutInput {
            edge,
            dpi,
            host_len_px: len,
            host_thickness_px: thick,
            lyrics_visible: true,
            ..LayoutInput::default()
        };
        let layout = compute_layout(&input);
        let bounds = if edge.orientation() == Orientation::Horizontal {
            Rect::from_xywh(0, 0, len, thick)
        } else {
            Rect::from_xywh(0, 0, thick, len)
        };
        (HitMap::new(&input, &layout, bounds), Interaction::new())
    }

    fn full(edge: TaskbarEdge, dpi: u32) -> (HitMap, Interaction) {
        setup(
            edge,
            dpi,
            crate::px_from_epx(HOST_LEN_EPX, dpi),
            crate::px_from_epx(SHORT_EDGE_EPX, dpi),
        )
    }

    fn center(r: Rect) -> (i32, i32) {
        (r.x + r.w / 2, r.y + r.h / 2)
    }

    /// AC-2.4：点封面 → **恰好一次**播放/暂停。
    ///
    /// 这条替代了 v0.3 的 `ac_2_1_click_emits_exactly_one_action`（三个按钮各一次）。
    /// 判据从「三个按钮各产出自己的动作」变成「同一个目标反复点击各产出一次」。
    #[test]
    fn cover_click_toggles_play_pause() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        let (x, y) = center(map.cover);
        for n in 0..5 {
            assert_eq!(it.pointer_down(&map, x, y), UiAction::None);
            assert_eq!(it.pointer_up(&map, x, y), UiAction::TogglePlayPause, "第 {n} 次点击");
        }
    }

    /// 按下与松手必须在**同一目标**：按下封面、松手在频谱 ⇒ 不触发。
    ///
    /// 沿用 v0.3 `ac_2_1_press_and_release_on_different_button_does_nothing` 的语义，
    /// 这条是它在 v0.4 的对应物（唯一可交互目标从按钮换成了封面）。
    #[test]
    fn press_on_cover_release_elsewhere_does_nothing() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        let (cx, cy) = center(map.cover);
        let (sx, sy) = center(map.spectrum);
        it.pointer_down(&map, cx, cy);
        assert_eq!(it.pointer_up(&map, sx, sy), UiAction::None, "松手在频谱");
        // 状态已清，下一次完整点击仍然只产一次
        assert_eq!(it.pointer_down(&map, cx, cy), UiAction::None);
        assert_eq!(it.pointer_up(&map, cx, cy), UiAction::TogglePlayPause);
    }

    /// 按下后松在 host 之外（拖出窗口）⇒ 不触发。
    #[test]
    fn press_then_release_outside_does_nothing() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        let (x, y) = center(map.cover);
        it.pointer_down(&map, x, y);
        assert_eq!(it.pointer_up(&map, -10, -10), UiAction::None);
    }

    /// 非交互目标只更新 hover，不产生动作。
    ///
    /// v0.3 这条把 `Cover` 也算作「点了没动作」的目标；v0.4 封面成了暂停键，
    /// 所以目标集合收窄到 `Spectrum` / `LyricsCurrent` / `LyricsNext`。
    #[test]
    fn non_interactive_targets_only_update_hover() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        for (target, (x, y)) in [
            (HitTarget::Spectrum, center(map.spectrum)),
            (HitTarget::LyricsCurrent, center(map.lyrics_cur)),
            (HitTarget::LyricsNext, center(map.lyrics_next)),
        ] {
            assert_eq!(it.pointer_down(&map, x, y), UiAction::None);
            assert_eq!(it.hover(), Some(target), "按下 {target:?} 应更新 hover");
            assert_eq!(it.pointer_up(&map, x, y), UiAction::None, "{target:?} 不该产生动作");
        }
    }

    /// `capture_lost` 必须把按压态一起清掉，且不产生动作。
    ///
    /// 这是「按下封面 → 拖出窗口 → capture 被抢走」那条路上的防守：
    /// 不清 `Press::Cover` 的话，下一次 `pointer_up` 会拿旧的按压态去比对，
    /// 产出一次用户根本没做的 play/pause。
    #[test]
    fn capture_lost_clears_press_without_action() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        let (x, y) = center(map.cover);
        it.pointer_down(&map, x, y);
        it.capture_lost();
        assert_eq!(it.hover(), None, "capture 丢失后 hover 应清空");
        // 直接松手（没有任何按下）⇒ 不触发
        assert_eq!(it.pointer_up(&map, x, y), UiAction::None);
    }

    /// 环上的像素点在状态机层面也会产生「恰好一次播放/暂停」。
    ///
    /// 用户裁决「环上的点击算暂停」。命中层已经保证环像素判 `Cover`，
    /// 这条从状态机这一侧再验一遍端到端行为。
    #[test]
    fn ring_click_toggles_play_pause() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        // 取封面块的左上角（最外圈 = 环），不是中心（中心是盘面）
        let (x, y) = (map.cover.x + 1, map.cover.y + 1);
        assert_eq!(map.hit(x, y), HitTarget::Cover, "前提：这个点属于环/封面块");
        assert_eq!(it.pointer_down(&map, x, y), UiAction::None);
        assert_eq!(it.pointer_up(&map, x, y), UiAction::TogglePlayPause);
    }

    /// hover 在四向 × 四档 DPI 下都指向正确的目标。
    #[test]
    fn hover_tracks_targets_in_all_directions() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let (map, mut it) = full(edge, dpi);
                let (cx, cy) = center(map.cover);
                it.pointer_move(&map, cx, cy);
                assert_eq!(it.hover(), Some(HitTarget::Cover), "{edge:?}@{dpi}");
                let (sx, sy) = center(map.spectrum);
                it.pointer_move(&map, sx, sy);
                assert_eq!(it.hover(), Some(HitTarget::Spectrum), "{edge:?}@{dpi}");
            }
        }
    }

    #[test]
    fn ui_action_predicate() {
        assert!(!UiAction::None.is_action());
        assert!(UiAction::Next.is_action());
        assert!(UiAction::Previous.is_action());
        assert!(UiAction::TogglePlayPause.is_action());
    }

    #[test]
    fn v21_pressed_cover_tracks_pointer_down_and_release_lifecycles() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        let (cx, cy) = center(map.cover);
        let (sx, sy) = center(map.spectrum);
        assert!(!it.pressed_cover());
        // 按下封面立刻进入按压态（视觉按压反馈不等松手）。
        assert_eq!(it.pointer_down(&map, cx, cy), UiAction::None);
        assert!(it.pressed_cover(), "pointer_down 命中封面必须立即 pressed_cover=true");
        // 拖离仍保持按下态（滞回/取消由松手决定）；松手在别处才清。
        it.pointer_move(&map, sx, sy);
        assert!(it.pressed_cover(), "按住拖离不应提前清按压态");
        assert_eq!(it.pointer_up(&map, sx, sy), UiAction::None);
        assert!(!it.pressed_cover());
        // 捕获丢失 / reset 同样清除按压态。
        it.pointer_down(&map, cx, cy);
        assert!(it.pressed_cover());
        it.capture_lost();
        assert!(!it.pressed_cover(), "capture_lost 必须清按压态");
        it.pointer_down(&map, cx, cy);
        it.reset();
        assert!(!it.pressed_cover(), "reset 必须清按压态");
        assert!(!it.pointer_inside(), "reset 必须清 pointer_inside");
        // 非封面目标不进入按压态。
        it.pointer_down(&map, sx, sy);
        assert!(!it.pressed_cover());
    }

    #[test]
    fn reset_clears_pointer_inside_and_hover() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        let (cx, cy) = center(map.cover);
        it.pointer_move(&map, cx, cy);
        assert!(it.pointer_inside());
        assert_eq!(it.hover(), Some(HitTarget::Cover));
        it.reset();
        assert!(!it.pointer_inside(), "reset 后 pointer_inside 必须为 false");
        assert_eq!(it.hover(), None, "reset 后 hover 必须为 None");
    }
}
