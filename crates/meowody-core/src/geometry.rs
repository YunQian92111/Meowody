// SPDX-License-Identifier: GPL-3.0-only
//! 纯几何：矩形、任务栏方位、旋转。
//!
//! 这一层不含任何 Win32 概念，只描述「屏幕上的一个矩形」与「任务栏贴在哪条边」。
//! 所有坐标都是**物理像素（Px）**，且是 host 客户区坐标系（左上为原点，X 向右，Y 向下）。

use crate::{BASE_DPI, SHORT_EDGE_EPX};

/// 轴对齐矩形，单位 Px。`x`/`y` 是左上角，`w`/`h` 非负。
///
/// 之所以不用现成的 `euclid` / `kurbo`：本项目只需要这一个结构，引入一个带泛型单位
/// 系统的 crate 换来的是编译期类型噪音，而 AC-NF6.1 只要求「纯函数、可单测」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    /// 全零矩形。
    pub const ZERO: Self = Self { x: 0, y: 0, w: 0, h: 0 };

    /// 由左上角与宽高构造。宽高为负时归一化为 0（不做镜像）。
    pub const fn from_xywh(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            x,
            y,
            w: if w < 0 { 0 } else { w },
            h: if h < 0 { 0 } else { h },
        }
    }

    /// 由左上角与右下角构造（右/下为开区间，与 Windows 的 `RECT` 一致）。
    pub const fn from_xyxy(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self::from_xywh(x0, y0, x1 - x0, y1 - y0)
    }

    /// 右边界（开区间）。
    pub const fn right(&self) -> i32 {
        self.x + self.w
    }

    /// 下边界（开区间）。
    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }

    /// 是否为空（宽或高为 0）。
    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    /// 面积（Px²）。
    pub const fn area(&self) -> i64 {
        self.w as i64 * self.h as i64
    }

    /// 点是否在矩形内（左闭右开）。
    pub const fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// 平移。
    pub const fn translate(&self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            w: self.w,
            h: self.h,
        }
    }

    /// 四边内缩（结果为空则宽高归 0）。
    pub const fn inset(&self, d: i32) -> Self {
        Self::from_xyxy(self.x + d, self.y + d, self.right() - d, self.bottom() - d)
    }

    /// 两个矩形的交集；不相交则为空矩形。
    pub fn intersection(&self, other: &Self) -> Self {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 <= x0 || y1 <= y0 {
            Self::ZERO
        } else {
            Self::from_xyxy(x0, y0, x1, y1)
        }
    }

    /// `self` 是否完全落在 `bounds` 之内。
    pub fn is_within(&self, bounds: &Self) -> bool {
        self.x >= bounds.x && self.y >= bounds.y && self.right() <= bounds.right() && self.bottom() <= bounds.bottom()
    }

    /// 把矩形夹进 `bounds`（用于「不出现超出任务栏矩形的窗口」这类硬约束）。
    pub fn clamp_within(&self, bounds: &Self) -> Self {
        self.intersection(bounds)
    }

    /// 换算成 Epx 的四元组 `(x, y, w, h)`，用于和需求 §5.2 的表比对。
    pub fn as_epx(&self, dpi: u32) -> (i32, i32, i32, i32) {
        (
            crate::units::epx_from_px(self.x, dpi),
            crate::units::epx_from_px(self.y, dpi),
            crate::units::epx_from_px(self.w, dpi),
            crate::units::epx_from_px(self.h, dpi),
        )
    }
}

/// 任务栏贴在屏幕的哪条边（§5.1 四向布局矩阵的行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TaskbarEdge {
    /// 底部任务栏（最常见）。
    #[default]
    Bottom,
    /// 顶部任务栏。
    Top,
    /// 左侧任务栏（竖排，内容顺时针转 90°）。
    Left,
    /// 右侧任务栏（竖排，内容逆时针转 90°）。
    Right,
}

impl TaskbarEdge {
    /// host 是横条还是竖条。
    pub const fn orientation(self) -> Orientation {
        match self {
            Self::Bottom | Self::Top => Orientation::Horizontal,
            Self::Left | Self::Right => Orientation::Vertical,
        }
    }

    /// 内容需要旋转的角度（§5.3 写死：左侧顺时针 90，右侧逆时针 90）。
    pub const fn rotation(self) -> Rotation {
        match self {
            Self::Bottom | Self::Top => Rotation::None,
            Self::Left => Rotation::Cw90,
            Self::Right => Rotation::Ccw90,
        }
    }

    /// 进度条应贴近的**物理屏幕边界**（§5.1「进度条贴边」列）。
    ///
    /// 这个值与歌词下一行的外侧方向必须是同一个（§5.3），所以两者都从这里取，
    /// 不允许各算各的。
    pub const fn physical_edge(self) -> PhysicalEdge {
        match self {
            Self::Bottom => PhysicalEdge::Bottom,
            Self::Top => PhysicalEdge::Top,
            Self::Left => PhysicalEdge::Left,
            Self::Right => PhysicalEdge::Right,
        }
    }

    /// 由「显示器矩形 + 任务栏矩形」推断贴边方向。
    ///
    /// 这是纯几何、可单测的，M3 只负责把两个矩形喂进来（任务栏矩形来自
    /// `GetMonitorInfoW` 的 `MONITORINFO::rcMonitor` 与 `GetWindowRect`，
    /// 二者都已按 PMv2 取到物理值）。
    ///
    /// **必须先判横竖，再比留白。** 只比四条边的留白是不够的：一条贴满屏幕高度的
    /// 左侧任务栏（本机主栏 48×1440）到上边和下边的留白**都是 0**，比留白会误判成
    /// 底部任务栏。所以先按「任务栏高 > 宽 ⇒ 竖排」定方向，再只在同方向的两条边里
    /// 选留白小的那条。并列时按 `Bottom → Top` / `Left → Right` 的固定顺序决出，
    /// 保证同一输入永远同一输出。
    pub fn nearest(monitor: &Rect, taskbar: &Rect) -> Self {
        if taskbar.h > taskbar.w {
            // 竖排：只在 Left / Right 里选
            let gap_left = (taskbar.x - monitor.x) as i64;
            let gap_right = (monitor.right() - taskbar.right()) as i64;
            if gap_right < gap_left { Self::Right } else { Self::Left }
        } else {
            // 横排：只在 Top / Bottom 里选
            let gap_top = (taskbar.y - monitor.y) as i64;
            let gap_bottom = (monitor.bottom() - taskbar.bottom()) as i64;
            if gap_top < gap_bottom { Self::Top } else { Self::Bottom }
        }
    }

    /// 所有四向，供测试与遍历使用。
    pub const ALL: [Self; 4] = [Self::Bottom, Self::Top, Self::Left, Self::Right];
}

/// 横排 / 竖排。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Orientation {
    #[default]
    Horizontal,
    Vertical,
}

/// 物理屏幕边界。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PhysicalEdge {
    Top,
    #[default]
    Bottom,
    Left,
    Right,
}

impl PhysicalEdge {
    /// 对边。
    pub const fn opposite(self) -> Self {
        match self {
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }

    /// 是否是水平边（上/下）。水平边的「贴边方向」沿 Y 轴。
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Top | Self::Bottom)
    }
}

/// 内容旋转。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Rotation {
    /// 不旋转（底部 / 顶部任务栏）。
    #[default]
    None,
    /// 顺时针 90°（左侧任务栏）。
    Cw90,
    /// 逆时针 90°（右侧任务栏）。
    Ccw90,
}

impl Rotation {
    /// 供 `LayoutOutput::rotation_deg` 使用的角度值：0 / 90 / -90。
    pub const fn degrees(self) -> i32 {
        match self {
            Self::None => 0,
            Self::Cw90 => 90,
            Self::Ccw90 => -90,
        }
    }

    /// 是否旋转。
    pub const fn is_rotated(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// 常量自检：短边基准必须与 `units` 一致，避免两处各写一份 48。
const _: () = {
    assert!(SHORT_EDGE_EPX == 48);
    assert!(BASE_DPI == 96);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_basics() {
        let r = Rect::from_xywh(10, 20, 30, 40);
        assert_eq!(r.right(), 40);
        assert_eq!(r.bottom(), 60);
        assert_eq!(r.area(), 1200);
        assert!(!r.is_empty());
        assert!(r.contains(10, 20));
        assert!(r.contains(39, 59));
        assert!(!r.contains(40, 60)); // 右/下开区间
        assert!(!r.contains(9, 20));
    }

    #[test]
    fn negative_size_normalizes_to_zero() {
        let r = Rect::from_xywh(5, 5, -10, -10);
        assert_eq!(r.w, 0);
        assert_eq!(r.h, 0);
        assert!(r.is_empty());
    }

    #[test]
    fn from_xyxy_matches_windows_rect_convention() {
        assert_eq!(Rect::from_xyxy(0, 0, 48, 360), Rect::from_xywh(0, 0, 48, 360));
    }

    #[test]
    fn intersection_and_within() {
        let a = Rect::from_xywh(0, 0, 100, 100);
        let b = Rect::from_xywh(50, 50, 100, 100);
        assert_eq!(a.intersection(&b), Rect::from_xywh(50, 50, 50, 50));
        assert!(a.intersection(&Rect::from_xywh(200, 200, 10, 10)).is_empty());
        assert!(Rect::from_xywh(10, 10, 20, 20).is_within(&a));
        assert!(!Rect::from_xywh(90, 90, 20, 20).is_within(&a));
    }

    #[test]
    fn inset_and_translate() {
        let r = Rect::from_xywh(10, 20, 100, 60);
        assert_eq!(r.inset(5), Rect::from_xywh(15, 25, 90, 50));
        assert_eq!(r.translate(3, -4), Rect::from_xywh(13, 16, 100, 60));
    }

    /// §5.3：左侧顺时针 90，右侧逆时针 90，上下不旋转。
    #[test]
    fn rotation_degrees_match_spec() {
        assert_eq!(TaskbarEdge::Bottom.rotation().degrees(), 0);
        assert_eq!(TaskbarEdge::Top.rotation().degrees(), 0);
        assert_eq!(TaskbarEdge::Left.rotation().degrees(), 90);
        assert_eq!(TaskbarEdge::Right.rotation().degrees(), -90);
    }

    /// §5.3：进度条贴边方向与歌词下一行外侧方向共用同一个 `PhysicalEdge`。
    #[test]
    fn physical_edge_is_shared_source_of_truth() {
        assert_eq!(TaskbarEdge::Bottom.physical_edge(), PhysicalEdge::Bottom);
        assert_eq!(TaskbarEdge::Top.physical_edge(), PhysicalEdge::Top);
        assert_eq!(TaskbarEdge::Left.physical_edge(), PhysicalEdge::Left);
        assert_eq!(TaskbarEdge::Right.physical_edge(), PhysicalEdge::Right);
        // 四向的物理边必须两两不同，否则「贴边方向」无法区分方位。
        let mut edges: Vec<PhysicalEdge> = TaskbarEdge::ALL.iter().map(|e| e.physical_edge()).collect();
        edges.sort_by_key(|e| format!("{e:?}"));
        edges.dedup();
        assert_eq!(edges.len(), 4);
    }

    #[test]
    fn orientation_matches_matrix() {
        assert_eq!(TaskbarEdge::Bottom.orientation(), Orientation::Horizontal);
        assert_eq!(TaskbarEdge::Top.orientation(), Orientation::Horizontal);
        assert_eq!(TaskbarEdge::Left.orientation(), Orientation::Vertical);
        assert_eq!(TaskbarEdge::Right.orientation(), Orientation::Vertical);
    }

    /// 本机真实场景：左侧竖排任务栏，显示器 2560×1600，任务栏 72 宽贴左边。
    #[test]
    fn nearest_detects_left_docked_vertical_taskbar() {
        let monitor = Rect::from_xywh(-2560, 0, 2560, 1600);
        let taskbar = Rect::from_xywh(-2560, 0, 72, 1600);
        assert_eq!(TaskbarEdge::nearest(&monitor, &taskbar), TaskbarEdge::Left);
    }

    /// 本机主屏：左侧竖排，96dpi，48 宽。
    #[test]
    fn nearest_detects_left_docked_main_taskbar() {
        let monitor = Rect::from_xywh(0, 0, 2560, 1440);
        let taskbar = Rect::from_xywh(0, 0, 48, 1440);
        assert_eq!(TaskbarEdge::nearest(&monitor, &taskbar), TaskbarEdge::Left);
    }

    #[test]
    fn nearest_detects_bottom_and_top() {
        let monitor = Rect::from_xywh(0, 0, 1920, 1080);
        let bottom = Rect::from_xywh(0, 1040, 1920, 40);
        let top = Rect::from_xywh(0, 0, 1920, 40);
        let right = Rect::from_xywh(1880, 0, 40, 1080);
        assert_eq!(TaskbarEdge::nearest(&monitor, &bottom), TaskbarEdge::Bottom);
        assert_eq!(TaskbarEdge::nearest(&monitor, &top), TaskbarEdge::Top);
        assert_eq!(TaskbarEdge::nearest(&monitor, &right), TaskbarEdge::Right);
    }

    /// 并列时必须有确定结果（不能靠遍历顺序的偶然）。
    #[test]
    fn nearest_is_deterministic_on_ties() {
        let monitor = Rect::from_xywh(0, 0, 100, 100);
        let full = Rect::from_xywh(0, 0, 100, 100); // 四边 gap 都是 0
        assert_eq!(TaskbarEdge::nearest(&monitor, &full), TaskbarEdge::Bottom);
        // 重复调用必须稳定
        for _ in 0..8 {
            assert_eq!(TaskbarEdge::nearest(&monitor, &full), TaskbarEdge::Bottom);
        }
    }

    #[test]
    fn physical_edge_opposite_round_trips() {
        for e in [
            PhysicalEdge::Top,
            PhysicalEdge::Bottom,
            PhysicalEdge::Left,
            PhysicalEdge::Right,
        ] {
            assert_eq!(e.opposite().opposite(), e);
        }
        assert!(PhysicalEdge::Top.is_horizontal());
        assert!(!PhysicalEdge::Left.is_horizontal());
    }

    #[test]
    fn as_epx_uses_single_conversion() {
        let r = Rect::from_xywh(72, 108, 540, 72);
        assert_eq!(r.as_epx(144), (48, 72, 360, 48));
        assert_eq!(r.as_epx(96), (72, 108, 540, 72));
    }
}
