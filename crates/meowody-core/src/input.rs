// SPDX-License-Identifier: GPL-3.0-only
//! 鼠标命中：把「host 客户区里的一个点」映射成界面元素（AC-2.1、AC-2.2、AC-3.2）。
//!
//! # 为什么是纯函数
//!
//! AC-NF6.1/6.2 要求「不依赖真实任务栏」「Win32 调用可注入替身」。命中测试如果
//! 写在 `wndproc` 里就没法单测了，所以这里只做「矩形 + 点 → 元素」的纯映射，
//! `meowody-win` 只负责把 `WM_MOUSEMOVE`/`WM_LBUTTONDOWN`/`WM_LBUTTONUP` 的坐标喂进来。
//!
//! # 判定顺序（v0.4 起大幅简化）
//!
//! 控制区（三个按钮 + 直线进度条）整个删掉之后，主轴只剩三段且互不重叠，
//! 判定顺序就是它们的空间顺序：
//!
//! `Outside → 封面（含环）→ 频谱 → 歌词 → 背景`
//!
//! # 为什么封面必须最优先
//!
//! 环画在封面那一块里（`ring == cover`），但环**不交互**（用户 m03093
//! 「进度条不交互」）。所以命中把整块 48×48 判给 `Cover`：点环 = 点封面 = 暂停。
//!
//! 用户已裁决「环上的点击算暂停」，理由是整块 48 方块作为一个点击目标，
//! 语义完整、没有「看着能点但点不动」的死区 —— 那种死区比误触更让人困惑。
//!
//! 三段互不重叠由 `layout` 的单测保证（`main_axis_has_three_segments_with_no_holes`），
//! 所以这里不需要再做「重叠时谁优先」的处理。

#[cfg(test)]
use crate::geometry::Orientation;
use crate::geometry::Rect;
use crate::layout::{LayoutInput, LayoutOutput};

/// 一个点落在哪个元素上。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HitTarget {
    /// 封面整块（含环）。点击 = 播放/暂停（AC-2.4）。
    Cover,
    /// 频谱。
    Spectrum,
    /// 歌词当前行。
    LyricsCurrent,
    /// 歌词下一行。
    LyricsNext,
    /// 背景（host 内但不在任何元素上）。
    Background,
    /// 完全在 host 之外。
    Outside,
}

impl HitTarget {
    /// 是否需要持续跟踪指针（按下后要 `SetCapture`）。
    ///
    /// # v0.4：从 `Progress` 改成 `Cover`
    ///
    /// 直线进度条删掉之后，需要 capture 的只剩封面。**这条不是可选项**：
    /// 没有 capture 的话，「在封面上按下 → 拖出窗口 → 松手」这一串事件里
    /// 我们收不到 `WM_LBUTTONUP`，却会收到 `WM_CAPTURECHANGED`——
    /// 状态机因此把 `Press::Cover` 留到下一次点击，表现为「点一下没反应，
    /// 再点一下才暂停」，而且那一次的暂停其实是上上次的。
    ///
    /// 有了 capture，拖出窗口仍能收到 up（`pointer_up` 里跨目标 ⇒ 不触发），
    /// 或者收到 `WM_CAPTURECHANGED`（`capture_lost` 清状态 ⇒ 也不触发）。
    /// 两条路都不会漏出一次虚假的 play/pause。
    pub const fn needs_capture(self) -> bool {
        matches!(self, Self::Cover)
    }
}

/// 一张「本次布局下各元素在哪」的命中表。
///
/// 由 [`HitMap::new`] 从布局结果构造一次，之后每帧只做点查询（`O(1)`，无分配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitMap {
    /// 完整 host 客户区。
    pub bounds: Rect,
    /// 封面整块（含环）。
    pub cover: Rect,
    /// 频谱。
    pub spectrum: Rect,
    /// 歌词当前行。
    pub lyrics_cur: Rect,
    /// 歌词下一行。
    pub lyrics_next: Rect,
}

impl HitMap {
    /// 从布局结果构造命中表。
    pub fn new(_input: &LayoutInput, layout: &LayoutOutput, bounds: Rect) -> Self {
        Self {
            bounds,
            cover: layout.cover,
            spectrum: layout.spectrum,
            lyrics_cur: layout.lyrics_cur,
            lyrics_next: layout.lyrics_next,
        }
    }

    /// 点查询。`(x, y)` 是 host 客户区坐标（Px）。
    pub fn hit(&self, x: i32, y: i32) -> HitTarget {
        if !self.bounds.contains(x, y) {
            return HitTarget::Outside;
        }
        // 封面最优先：环在封面块里、环不交互 ⇒ 整块判给 Cover（用户裁决「环上点击算暂停」）。
        if self.cover.contains(x, y) {
            return HitTarget::Cover;
        }
        if self.spectrum.contains(x, y) {
            return HitTarget::Spectrum;
        }
        if self.lyrics_cur.contains(x, y) {
            return HitTarget::LyricsCurrent;
        }
        if self.lyrics_next.contains(x, y) {
            return HitTarget::LyricsNext;
        }
        HitTarget::Background
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::TaskbarEdge;
    use crate::layout::compute_layout;
    use crate::units::{HOST_LEN_EPX, SHORT_EDGE_EPX};

    fn input(edge: TaskbarEdge, dpi: u32, len: i32, thick: i32) -> LayoutInput {
        LayoutInput {
            edge,
            dpi,
            host_len_px: len,
            host_thickness_px: thick,
            lyrics_visible: true,
            ..LayoutInput::default()
        }
    }

    fn map_for(edge: TaskbarEdge, dpi: u32, len: i32, thick: i32) -> (LayoutInput, HitMap) {
        let i = input(edge, dpi, len, thick);
        let l = compute_layout(&i);
        let bounds = if i.edge.orientation() == Orientation::Horizontal {
            Rect::from_xywh(0, 0, len, thick)
        } else {
            Rect::from_xywh(0, 0, thick, len)
        };
        (i, HitMap::new(&i, &l, bounds))
    }

    fn full_map(edge: TaskbarEdge, dpi: u32) -> (LayoutInput, HitMap) {
        map_for(
            edge,
            dpi,
            crate::px_from_epx(HOST_LEN_EPX, dpi),
            crate::px_from_epx(SHORT_EDGE_EPX, dpi),
        )
    }

    #[test]
    fn outside_is_outside() {
        let (_, m) = full_map(TaskbarEdge::Bottom, 96);
        assert_eq!(m.hit(-1, 10), HitTarget::Outside);
        assert_eq!(m.hit(10, -1), HitTarget::Outside);
        assert_eq!(m.hit(480, 10), HitTarget::Outside);
        assert_eq!(m.hit(10, 48), HitTarget::Outside);
    }

    #[test]
    fn cover_hit() {
        let (_, m) = full_map(TaskbarEdge::Bottom, 96);
        assert_eq!(m.hit(1, 1), HitTarget::Cover);
        assert_eq!(m.hit(47, 47), HitTarget::Cover);
    }

    /// 整个 48×48 封面块（含环）都是同一种命中：点环 = 点封面。
    ///
    /// 用户裁决「环上的点击算暂停」。判据是穷举块内每个像素都判 `Cover` ——
    /// 环在几何上是封面块最外圈那 4 Px，如果实现里给环单开一个变体或把
    /// 外圈排除掉，这里会立刻红。
    #[test]
    fn ring_pixels_are_cover_not_background() {
        let (_, m) = full_map(TaskbarEdge::Bottom, 96);
        let c = m.cover;
        let mut checked = 0;
        // 只扫外圈 4 Px（环所在的那一圈）就够，不必扫 2304 个点。
        for x in c.x..c.right() {
            for y in [
                c.y,
                c.y + 1,
                c.y + 2,
                c.y + 3,
                c.bottom() - 4,
                c.bottom() - 3,
                c.bottom() - 2,
                c.bottom() - 1,
            ] {
                if c.contains(x, y) {
                    assert_eq!(m.hit(x, y), HitTarget::Cover, "外圈 ({x},{y}) 应判 Cover");
                    checked += 1;
                }
            }
        }
        for y in c.y..c.bottom() {
            for x in [
                c.x,
                c.x + 1,
                c.x + 2,
                c.x + 3,
                c.right() - 4,
                c.right() - 3,
                c.right() - 2,
                c.right() - 1,
            ] {
                if c.contains(x, y) {
                    assert_eq!(m.hit(x, y), HitTarget::Cover, "外圈 ({x},{y}) 应判 Cover");
                    checked += 1;
                }
            }
        }
        assert!(checked > 100, "扫描点太少（{checked}），这条测试没真正覆盖环");
    }

    /// 封面上按下要能收到 `WM_CAPTURECHANGED` ⇒ `needs_capture` 必须为真。
    ///
    /// v0.3 是 `Progress` 需要 capture、`Cover` 不需要。v0.4 反过来：
    /// 封面成了唯一的交互目标，漏掉 capture 会让「按下后拖出窗口再松手」
    /// 把一次 `Press::Cover` 遗留给下一次点击（见 `HitTarget::needs_capture` 的注释）。
    #[test]
    fn cover_needs_capture() {
        assert!(HitTarget::Cover.needs_capture(), "封面必须请求指针捕获");
        // 非交互目标都不需要（它们只更新 hover）。
        assert!(!HitTarget::Spectrum.needs_capture());
        assert!(!HitTarget::LyricsCurrent.needs_capture());
        assert!(!HitTarget::LyricsNext.needs_capture());
        assert!(!HitTarget::Background.needs_capture());
        assert!(!HitTarget::Outside.needs_capture());
    }

    /// 频段与歌词各有命中，且不会互相抢。
    #[test]
    fn spectrum_and_lyrics_are_distinct() {
        let (_, m) = full_map(TaskbarEdge::Bottom, 96);
        let sx = m.spectrum.x + m.spectrum.w / 2;
        let sy = m.spectrum.y + m.spectrum.h / 2;
        assert_eq!(m.hit(sx, sy), HitTarget::Spectrum);
        let lx = m.lyrics_cur.x + m.lyrics_cur.w / 2;
        let ly = m.lyrics_cur.y + m.lyrics_cur.h / 2;
        assert_eq!(m.hit(lx, ly), HitTarget::LyricsCurrent);
        let nx = m.lyrics_next.x + m.lyrics_next.w / 2;
        let ny = m.lyrics_next.y + m.lyrics_next.h / 2;
        assert_eq!(m.hit(nx, ny), HitTarget::LyricsNext);
    }

    /// 四向 × 四档 DPI：封面/频谱/歌词各自中心点必须命中自己，且**互不串味**。
    ///
    /// 这条同时兼作「三段没有重叠」的像素级复核：`layout` 用区间断言证明了
    /// 不重叠，这里用「每个元素中心点命中自己」再验一次实际坐标映射
    /// （`seg()` 在四向上的 x/y 映射写错时，区间断言可能仍然自洽，但中心点会串）。
    #[test]
    fn all_four_directions_hit_their_own_elements() {
        for edge in TaskbarEdge::ALL {
            for dpi in [96u32, 120, 144, 192] {
                let (_, m) = full_map(edge, dpi);
                let center = |r: Rect| (r.x + r.w / 2, r.y + r.h / 2);
                let (cx, cy) = center(m.cover);
                assert_eq!(m.hit(cx, cy), HitTarget::Cover, "{edge:?}@{dpi}");
                let (sx, sy) = center(m.spectrum);
                assert_eq!(m.hit(sx, sy), HitTarget::Spectrum, "{edge:?}@{dpi}");
                let (lx, ly) = center(m.lyrics_cur);
                assert_eq!(m.hit(lx, ly), HitTarget::LyricsCurrent, "{edge:?}@{dpi}");
            }
        }
    }

    /// 左侧竖排：封面在左上（主轴沿 Y），频谱沿 Y 展开。
    ///
    /// 竖排 host 是 48 宽 × 480 高，封面占 y ∈ [0,48)，频谱占 y ∈ [50,146)。
    /// 这条钉住的是「主轴是 Y 而不是 X」——`seg()` 的 `horiz` 分支写反时，
    /// 封面会变成 48 宽 × 48 高的块挤在左上角、频谱变成一条竖条贴在右边。
    #[test]
    fn vertical_layout_follows_the_main_axis() {
        let (_, m) = full_map(TaskbarEdge::Left, 96);
        assert_eq!(m.cover, Rect::from_xywh(0, 0, 48, 48), "竖排封面应在左上角 48×48");
        assert_eq!(m.spectrum.y, 50, "频谱应从 y=50 开始（封面 48 + 间距 2）");
        assert_eq!(m.spectrum.h, 96, "频谱主轴长必须是 96");
        assert_eq!(m.spectrum.w, 48, "频谱应铺满短边");
        assert!(m.lyrics_cur.h > 0);
    }

    /// host 尺寸退化时不得 panic，也不得返回越界的命中。
    #[test]
    fn degenerate_layout_does_not_panic() {
        let (_, m) = map_for(TaskbarEdge::Bottom, 96, 10, 10);
        // 点在 bounds 内 ⇒ 必须落在某个真实元素或背景上，不能是 Outside
        let t = m.hit(5, 5);
        assert_ne!(t, HitTarget::Outside);
        // 越界点仍然判 Outside
        assert_eq!(m.hit(20, 20), HitTarget::Outside);
    }

    /// 极短的 host（比 146 档还短）也不得 panic、不得误判 Outside。
    #[test]
    fn very_short_host_is_safe() {
        for len in [1, 2, 8, 16, 40, 60, 90, 120, 146] {
            let (_, m) = map_for(TaskbarEdge::Bottom, 96, len, 48);
            // 块内每个点都必须有归属（不能是 Outside）
            for x in 0..len {
                for y in 0..48 {
                    assert_ne!(m.hit(x, y), HitTarget::Outside, "len={len} ({x},{y})");
                }
            }
        }
    }
}
