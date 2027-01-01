// SPDX-License-Identifier: GPL-3.0-only
//! 交互状态机：把鼠标事件流变成「要做什么」（AC-2.1、AC-2.4、AC-3.2、AC-3.6）。
//!
//! # 为什么单独一层
//!
//! 「按下一个按钮并松手 → 恰好发一次媒体命令」「拖进度条 → 松手才提交一次 seek」
//! 「进度条隐藏时任何操作都不产生 seek」这些是**可以直接断言的规格**，
//! 放进 `wndproc` 就只能靠真机点击验证。这里做成纯状态机之后，
//! AC-2.1 的「一次且仅一次」与 AC-3.2 的「松手才提交」都能用单测钉死（AC-NF6.2）。
//!
//! # 事件模型
//!
//! 只有四个入口：[`Interaction::pointer_down`]、[`pointer_move`]、[`pointer_up`]、
//! [`pointer_leave`]。调用方从 `WM_LBUTTONDOWN` / `WM_MOUSEMOVE` / `WM_LBUTTONUP` /
//! `WM_MOUSELEAVE`（或 `SetCapture` 丢失）翻译过来。
//!
//! # v0.4 的两条硬规则
//!
//! 1. **封面要「按下与松手在同一目标内」才算点击**——沿用 Windows 的按钮语义，
//!    避免「按下后拖出去松手」误触发（AC-2.4 的「一次且仅一次」）。
//! 2. **`progress_visible == false` 时环不参与任何动作**。
//!
//! 直线进度条删掉之后，`Seek` 不再由鼠标产生 —— 用户裁决把 seek 放进了右键菜单
//! （时间轴拖动即由本模块产出 `Seek`，宿主直接写入播放位置）。
//! 因此 [`Interaction`] 里不再保留永不激活的 `drag` 字段与常量访问器；
//! `DragTracker` 与 `SeekVerification` 仍由 [`crate::progress`] 保留并单测覆盖
//! （`SeekVerification` 是 AC-3.3 的判据，与入口无关）。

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
    ///
    /// `progress_visible`：环的显示状态。false 时环那块不产生任何动作。
    ///
    /// # 为什么 `progress_visible` 现在几乎不起作用
    ///
    /// 环在几何上就在封面块里，而封面块无论环画不画都是「暂停键」。
    /// 所以这个参数现在只在 `resolve()` 里留着一个语义出口，
    /// 真正的「环不交互」由「整块判给 Cover、Cover 只切换播放」这条链保证。
    pub fn pointer_down(&mut self, map: &HitMap, x: i32, y: i32, progress_visible: bool) -> UiAction {
        self.pointer_inside = true;
        let target = Self::resolve(map, x, y, progress_visible);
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

    /// 指针移动。
    ///
    /// 拖动中只更新比例（**不提交**）；不在拖动时只更新 hover。
    pub fn pointer_move(&mut self, map: &HitMap, x: i32, y: i32, progress_visible: bool) -> UiAction {
        self.pointer_inside = true;
        self.hover = Some(Self::resolve(map, x, y, progress_visible));
        UiAction::None
    }

    /// 左键松开：这里才可能产出动作。
    pub fn pointer_up(&mut self, map: &HitMap, x: i32, y: i32, progress_visible: bool) -> UiAction {
        let target = Self::resolve(map, x, y, progress_visible);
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
    ///
    /// 环隐藏时**不改判**：环在封面块里，而封面块不管环画不画都是暂停键
    /// （点击目标是整块 48×48，不是环本身）。所以这里只是把 `map.hit` 透传，
    /// `progress_visible` 保留在签名里是为了让调用方不必区分
    /// 「环显示中 / 隐藏中」两种分支。
    fn resolve(map: &HitMap, x: i32, y: i32, _progress_visible: bool) -> HitTarget {
        map.hit(x, y)
    }
}

#[cfg(test)]
mod tests {
    //! 拖动语义由 `crate::progress::DragTracker` 的单元测试覆盖；
    //! 这里测的是 `Interaction` 的封面按压、hover 与指针进出状态机。

    use super::*;
    use crate::geometry::{Orientation, Rect, TaskbarEdge};
    use crate::input::HitMap;
    use crate::layout::{LayoutInput, compute_layout};
    use crate::progress::DragTracker;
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
            assert_eq!(it.pointer_down(&map, x, y, true), UiAction::None);
            assert_eq!(
                it.pointer_up(&map, x, y, true),
                UiAction::TogglePlayPause,
                "第 {n} 次点击"
            );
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
        it.pointer_down(&map, cx, cy, true);
        assert_eq!(it.pointer_up(&map, sx, sy, true), UiAction::None, "松手在频谱");
        // 状态已清，下一次完整点击仍然只产一次
        assert_eq!(it.pointer_down(&map, cx, cy, true), UiAction::None);
        assert_eq!(it.pointer_up(&map, cx, cy, true), UiAction::TogglePlayPause);
    }

    /// 按下后松在 host 之外（拖出窗口）⇒ 不触发。
    #[test]
    fn press_then_release_outside_does_nothing() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        let (x, y) = center(map.cover);
        it.pointer_down(&map, x, y, true);
        assert_eq!(it.pointer_up(&map, -10, -10, true), UiAction::None);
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
            assert_eq!(it.pointer_down(&map, x, y, true), UiAction::None);
            assert_eq!(it.hover(), Some(target), "按下 {target:?} 应更新 hover");
            assert_eq!(
                it.pointer_up(&map, x, y, true),
                UiAction::None,
                "{target:?} 不该产生动作"
            );
        }
    }

    /// 前提：这三条拖动测试确实跑在 `DragTracker` 上（不是 v0.4 的死路径）。
    ///
    /// 用 `DragTracker` 直接驱动 —— 没有鼠标入口了，但语义仍是 AC-3.2 的载体。
    #[test]
    fn ac_3_2_drag_submits_once_on_release() {
        let mut tracker = DragTracker::default();
        tracker.begin(0.1);
        // 中途更新很多次
        for f in [0.2, 0.35, 0.5, 0.72, 0.9] {
            tracker.update(f);
            assert_eq!(tracker.commits(), 0, "拖动过程中不得提交");
        }
        assert_eq!(tracker.finish(), Some(0.9), "松手提交最终比例");
        assert_eq!(tracker.commits(), 1, "整段拖动恰好提交一次");
        assert_eq!(tracker.finish(), None, "再松一次不重复提交");
    }

    /// 中途取消（capture lost / 窗口失焦）⇒ 不提交。
    #[test]
    fn ac_3_2_cancel_does_not_submit() {
        let mut tracker = DragTracker::default();
        tracker.begin(0.1);
        tracker.update(0.5);
        tracker.cancel();
        assert_eq!(tracker.commits(), 0);
        assert_eq!(tracker.finish(), None);
        assert!(!tracker.is_active());
    }

    /// 出界仍跟手：比例被夹到 [0,1] 而不是产生越界值。
    ///
    /// 右键菜单的 seek 也依赖这条 —— 「跳转到 120%」这种请求必须被夹住。
    #[test]
    fn drag_clamps_out_of_range_fraction() {
        let mut tracker = DragTracker::default();
        tracker.begin(0.5);
        tracker.update(-0.4);
        assert_eq!(tracker.fraction(), 0.0);
        tracker.update(1.7);
        assert_eq!(tracker.fraction(), 1.0);
        assert_eq!(tracker.finish(), Some(1.0));
        assert_eq!(tracker.commits(), 1);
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
        it.pointer_down(&map, x, y, true);
        it.capture_lost();
        assert_eq!(it.hover(), None, "capture 丢失后 hover 应清空");
        // 直接松手（没有任何按下）⇒ 不触发
        assert_eq!(it.pointer_up(&map, x, y, true), UiAction::None);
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
        assert_eq!(it.pointer_down(&map, x, y, true), UiAction::None);
        assert_eq!(it.pointer_up(&map, x, y, true), UiAction::TogglePlayPause);
    }

    /// hover 在四向 × 四档 DPI 下都指向正确的目标。
    #[test]
    fn hover_tracks_targets_in_all_directions() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let (map, mut it) = full(edge, dpi);
                let (cx, cy) = center(map.cover);
                it.pointer_move(&map, cx, cy, true);
                assert_eq!(it.hover(), Some(HitTarget::Cover), "{edge:?}@{dpi}");
                let (sx, sy) = center(map.spectrum);
                it.pointer_move(&map, sx, sy, true);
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
        assert_eq!(it.pointer_down(&map, cx, cy, true), UiAction::None);
        assert!(it.pressed_cover(), "pointer_down 命中封面必须立即 pressed_cover=true");
        // 拖离仍保持按下态（滞回/取消由松手决定）；松手在别处才清。
        it.pointer_move(&map, sx, sy, true);
        assert!(it.pressed_cover(), "按住拖离不应提前清按压态");
        assert_eq!(it.pointer_up(&map, sx, sy, true), UiAction::None);
        assert!(!it.pressed_cover());
        // 捕获丢失 / reset 同样清除按压态。
        it.pointer_down(&map, cx, cy, true);
        assert!(it.pressed_cover());
        it.capture_lost();
        assert!(!it.pressed_cover(), "capture_lost 必须清按压态");
        it.pointer_down(&map, cx, cy, true);
        it.reset();
        assert!(!it.pressed_cover(), "reset 必须清按压态");
        assert!(!it.pointer_inside(), "reset 必须清 pointer_inside");
        // 非封面目标不进入按压态。
        it.pointer_down(&map, sx, sy, true);
        assert!(!it.pressed_cover());
    }

    #[test]
    fn reset_clears_pointer_inside_and_hover() {
        let (map, mut it) = full(TaskbarEdge::Bottom, 96);
        let (cx, cy) = center(map.cover);
        it.pointer_move(&map, cx, cy, true);
        assert!(it.pointer_inside());
        assert_eq!(it.hover(), Some(HitTarget::Cover));
        it.reset();
        assert!(!it.pointer_inside(), "reset 后 pointer_inside 必须为 false");
        assert_eq!(it.hover(), None, "reset 后 hover 必须为 None");
    }
}
