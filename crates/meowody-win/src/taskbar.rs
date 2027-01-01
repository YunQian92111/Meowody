// SPDX-License-Identifier: GPL-3.0-only
//! 任务栏发现与几何（§8.4）。
//!
//! # 结构
//!
//! 本模块刻意分成两半，以满足 **AC-NF6.2**（「Win32 调用必须可注入替身，
//! 单测里不出现 `unsafe` 调用」）：
//!
//! - **纯函数半段**：[`TaskbarGeometry`]、[`Edge`]、[`TaskbarGeometry::edge`]、
//!   [`TaskbarGeometry::strip_rect`]、[`Px`] —— 输入全是普通数据，无 IO、无 unsafe，
//!   可以直接 `cargo test`（`meowody-core` 的测试也是这个口径）。
//! - **Win32 半段**：[`find_all`]、[`TaskbarGeometry::query`]、[`device_id_of`] ——
//!   全部 `unsafe`，只在真实进程里跑，不被单测覆盖。
//!
//! # 实测事实
//!
//! - 主任务栏类名 `Shell_TrayWnd`，副任务栏 `Shell_SecondaryTrayWnd`。
//! - **主栏与副栏结构不同构**：主栏有 `TrayNotifyWnd` 与 `ReBarWindow32`，
//!   本机副栏两者都没有（只有 `DesktopWindowContentBridge` / `Start` / `WorkerW`）。
//! - **两条任务栏都是左侧竖排**（客户区 48×1440 @96dpi、72×1600 @144dpi）。
//! - `GetDC(NULL)+GetDeviceCaps(LOGPIXELSX)` 在 144 dpi 屏的任务栏上返回 96，**不能用**。

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICEW, EnumDisplayDevicesW, GetMonitorInfoW,
    MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, FindWindowExW, GetClientRect, IsWindow, IsWindowVisible};
#[cfg(test)]
use windows::Win32::UI::WindowsAndMessaging::{WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW};

/// 任务栏贴在哪条边（§5.1 四向布局矩阵）。
///
/// 与 `meowody_core::TaskbarEdge` 一一对应；本层用它自己的类型是因为 core 不认识 Win32，
/// 而这里要跟 `RECT`/几何运算贴得更近。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edge {
    Bottom,
    Top,
    Left,
    Right,
}

impl Edge {
    /// 是否为竖排（任务栏沿屏幕纵向延伸）。
    pub const fn is_vertical(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    /// 换成 `meowody-core` 的方位类型（布局用）。
    pub const fn to_core(self) -> meowody_core::TaskbarEdge {
        match self {
            Self::Bottom => meowody_core::TaskbarEdge::Bottom,
            Self::Top => meowody_core::TaskbarEdge::Top,
            Self::Left => meowody_core::TaskbarEdge::Left,
            Self::Right => meowody_core::TaskbarEdge::Right,
        }
    }
}

/// 屏幕上一个矩形（物理像素、屏幕坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Px {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Px {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(&self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }

    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
}

/// 任务栏的几何事实：客户区尺寸、屏幕位置、所在显示器的工作区、DPI。
///
/// 全部是**物理像素**。`client` 是**任务栏客户区**（不含边框），尺寸即「厚度 × 长度」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarGeometry {
    /// 任务栏客户区在屏幕坐标里的矩形（`w` 是厚度或长度）。
    pub client: Px,
    /// 所在显示器的工作区（屏幕坐标）。
    pub work_area: Px,
    /// 所在显示器的 DPI（96 基准，已确认 >0）。
    pub dpi: u32,
    /// 是不是主任务栏（`Shell_TrayWnd`）。
    pub primary: bool,
}

impl TaskbarGeometry {
    /// 竖排判定：**客户区高 > 宽**（§8.4 原文「客户区高 > 宽 → 竖」）。
    ///
    /// 判据只依赖客户区形状，不依赖「任务栏贴哪条边」——因为贴边要靠与工作区比较才准。
    pub fn is_vertical(&self) -> bool {
        self.client.h > self.client.w
    }

    /// 任务栏贴在哪条边（§5.1）。
    ///
    /// # 算法（M1 踩过的坑，§13 v2.1.6）
    ///
    /// **必须先判横竖，再在同方向的两条边里比留白。**
    /// 只比四边留白会把「48×1440 贴左边」误判成 Bottom——因为竖排任务栏的上下边留白
    /// 都是 0（它从屏幕顶端铺到底端），最小值并列时按枚举顺序先命中 Bottom。
    ///
    /// 留白 = 任务栏到工作区对应边的距离；工作区已排除任务栏本身，
    /// 所以「贴左边」时 `client.x == work_area.x`。
    ///
    /// 并列时：横向取 Top 优先、竖向取 Left 优先（与 M1 的 `TaskbarEdge::nearest` 一致）。
    pub fn edge(&self) -> Edge {
        let c = self.client;
        let w = self.work_area;
        if self.is_vertical() {
            let to_left = (c.x - w.x).abs();
            let to_right = (w.right() - c.right()).abs();
            if to_left <= to_right { Edge::Left } else { Edge::Right }
        } else {
            let to_top = (c.y - w.y).abs();
            let to_bottom = (w.bottom() - c.bottom()).abs();
            if to_top <= to_bottom { Edge::Top } else { Edge::Bottom }
        }
    }

    /// 任务栏厚度（短边，物理像素）。
    pub fn thickness_px(&self) -> i32 {
        if self.is_vertical() {
            self.client.w
        } else {
            self.client.h
        }
    }

    /// 任务栏沿轴长度（长边，物理像素）。
    pub fn length_px(&self) -> i32 {
        if self.is_vertical() {
            self.client.h
        } else {
            self.client.w
        }
    }

    /// 宿主窗口应放置的矩形（**任务栏客户区坐标**，不是屏幕坐标）。
    ///
    /// # 为什么用客户区坐标
    ///
    /// `SetWindowPos` 对 `WS_CHILD` 子窗口的 `x/y` 就是父窗口客户区坐标
    /// （M0 的 `probe-attach6` 实测确认）。§8.4 也明写「只用任务栏客户区坐标」。
    ///
    /// `along` 是沿任务栏长边的起点（由 `meowody_core::strip::strip_start` 算出），
    /// `len` 是 host 沿长边的长度。厚度方向永远铺满整个客户区厚度。
    ///
    /// 返回 `None` 表示参数非法（`len <= 0` 或客户区为空）——调用方必须
    /// `restore()` + `SW_HIDE`，**绝不让窗口溢出**（§8.4 / AC-8.3）。
    pub fn strip_rect(&self, along: i32, len: i32) -> Option<Px> {
        if len <= 0 || self.client.is_empty() {
            return None;
        }
        let thickness = self.thickness_px();
        if thickness <= 0 {
            return None;
        }
        let (x, y) = if self.is_vertical() { (0, along) } else { (along, 0) };
        // 不越出客户区（AC-8.3：不出现超出任务栏矩形的窗口）
        Some(Px::new(
            x,
            y,
            if self.is_vertical() { thickness } else { len },
            if self.is_vertical() { len } else { thickness },
        ))
    }
}

/// 一块任务栏（被发现的一个 `Shell_TrayWnd` 或 `Shell_SecondaryTrayWnd`）。
#[derive(Debug, Clone, Copy)]
pub struct Taskbar {
    pub hwnd: HWND,
    pub geometry: TaskbarGeometry,
}

impl Taskbar {
    /// 是否仍然有效（Explorer 重启后原 hwnd 会失效）。
    pub fn alive(&self) -> bool {
        // SAFETY: IsWindow 只读查询。
        unsafe { IsWindow(Some(self.hwnd)).as_bool() }
    }

    /// 发现时缓存的任务栏客户区尺寸（本轮内不变；DPI 变化后由上层重新发现重建）。
    pub fn client_size(&self) -> (i32, i32) {
        (self.geometry.client.w, self.geometry.client.h)
    }
}

impl crate::recovery_choice::HasPrimary for Taskbar {
    fn is_primary(&self) -> bool {
        self.geometry.primary
    }
}

/// 查询一个任务栏窗口的几何。
///
/// # 失败回退
///
/// DPI 取不到时按 §8.4 的回退链：`GetDpiForWindow` → `GetDpiForMonitor(MDT_EFFECTIVE_DPI)`
/// → `GetDpiForSystem()` → 96。
pub fn query(hwnd: HWND, primary: bool) -> Option<TaskbarGeometry> {
    if hwnd.is_invalid() {
        return None;
    }
    // SAFETY: 全部是只读查询；返回值逐个检查。
    unsafe {
        let mut client = RECT::default();
        if GetClientRect(hwnd, &mut client).is_err() {
            return None;
        }
        let w = client.right - client.left;
        let h = client.bottom - client.top;
        if w <= 0 || h <= 0 {
            return None;
        }
        // 客户区 -> 屏幕坐标
        let mut top_left = windows::Win32::Foundation::POINT { x: 0, y: 0 };
        if !ClientToScreen(hwnd, &mut top_left).as_bool() {
            return None;
        }
        let client_px = Px::new(top_left.x, top_left.y, w, h);

        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let work_area = if GetMonitorInfoW(mon, &mut mi as *mut MONITORINFOEXW as *mut _).as_bool() {
            let r = mi.monitorInfo.rcWork;
            Px::new(r.left, r.top, r.right - r.left, r.bottom - r.top)
        } else {
            // 拿不到工作区就退回客户区形状推导（仍然能判横竖，贴边只能按默认）。
            Px::new(0, 0, 0, 0)
        };

        let dpi = dpi_of(hwnd, mon);
        Some(TaskbarGeometry {
            client: client_px,
            work_area,
            dpi,
            primary,
        })
    }
}

/// §8.4 的 DPI 回退链。
fn dpi_of(hwnd: HWND, mon: windows::Win32::Graphics::Gdi::HMONITOR) -> u32 {
    // SAFETY: 只读。
    unsafe {
        let d = GetDpiForWindow(hwnd);
        if d > 0 {
            return d;
        }
        let mut dx = 0u32;
        let mut dy = 0u32;
        if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
            return dx;
        }
        let sys = GetDpiForSystem();
        if sys > 0 { sys } else { 96 }
    }
}

/// 枚举全部任务栏（主栏在前，副栏按系统枚举顺序在后）。
///
/// 只看**可见**的窗口：Explorer 重启过程中会短暂出现不可见的残留窗口。
pub fn find_all() -> Vec<Taskbar> {
    let mut out = Vec::new();
    // SAFETY: 只读枚举。
    unsafe {
        if let Ok(primary) = FindWindowExW(None, None, windows::core::w!("Shell_TrayWnd"), None)
            && !primary.is_invalid()
            && IsWindowVisible(primary).as_bool()
            && let Some(g) = query(primary, true)
        {
            out.push(Taskbar {
                hwnd: primary,
                geometry: g,
            });
        }
        let mut secondaries: Vec<HWND> = Vec::new();
        let _ = EnumWindows(Some(collect_secondary), super::taskbar::lparam_of(&mut secondaries));
        for hwnd in secondaries {
            if let Some(g) = query(hwnd, false) {
                out.push(Taskbar { hwnd, geometry: g });
            }
        }
    }
    out
}

/// 把可变引用打包成 `LPARAM`（`EnumWindows` 回调只能收 isize）。
pub(crate) fn lparam_of<T>(v: &mut T) -> windows::Win32::Foundation::LPARAM {
    windows::Win32::Foundation::LPARAM(v as *mut T as isize)
}

unsafe extern "system" fn collect_secondary(
    hwnd: HWND,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::core::BOOL {
    // SAFETY: lparam 由 find_all 传入 &mut Vec<HWND>。
    unsafe {
        let list = &mut *(lparam.0 as *mut Vec<HWND>);
        let mut class = [0u16; 64];
        let n = windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut class);
        if n > 0 {
            let name = String::from_utf16_lossy(&class[..n as usize]);
            if name == "Shell_SecondaryTrayWnd" && IsWindowVisible(hwnd).as_bool() {
                list.push(hwnd);
            }
        }
    }
    true.into()
}

/// [`device_id_of`] 的 `&Taskbar` 版本，给 `recovery_choice::choose` 当读取器用。
///
/// 单列出来是为了让 `choose(&taskbars, .., device_id_of_taskbar)` 读起来像一个
/// 普通函数指针，不必在调用处写闭包。
pub fn device_id_of_taskbar(t: &Taskbar) -> Option<String> {
    device_id_of(t.hwnd)
}

/// 显示器身份：`DeviceID` 字符串（AC-MD2.3 要求**不得用序号**）。
///
/// # 完整流程（§8.4，M0 已实测走通）
///
/// ```text
/// MonitorFromWindow(tray, MONITOR_DEFAULTTONEAREST)
///   → GetMonitorInfoW(MONITORINFOEXW) 取 szDevice（如 "\\.\DISPLAY1"）
///   → EnumDisplayDevicesW(szDevice, i, ..., EDD_GET_DEVICE_INTERFACE_NAME) 循环
///   → 取第一个 StateFlags 含 DISPLAY_DEVICE_ACTIVE 的 → DeviceID
/// ```
///
/// **坑（M0 实测）**：
/// - `EDD_GET_DEVICE_INTERFACE_NAME` 在 `Win32::UI::WindowsAndMessaging`，**不在** `Graphics::Gdi`。
/// - `StateFlags` 是 newtype，必须 `.contains(...)`。
/// - 适配器级的 `DeviceID` 是**空串**，必须用监视器级枚举（`lpdevice` 传 `szDevice`）。
pub fn device_id_of(hwnd: HWND) -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME;
    if hwnd.is_invalid() {
        return None;
    }
    // SAFETY: 只读查询链，每步检查返回值。
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(mon, &mut mi as *mut MONITORINFOEXW as *mut _).as_bool() {
            return None;
        }
        let mut i = 0u32;
        loop {
            let mut dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            let ok = EnumDisplayDevicesW(
                windows::core::PCWSTR(mi.szDevice.as_ptr()),
                i,
                &mut dd,
                EDD_GET_DEVICE_INTERFACE_NAME,
            );
            if !ok.as_bool() {
                return None;
            }
            if dd.StateFlags.contains(DISPLAY_DEVICE_ACTIVE) {
                let id = String::from_utf16_lossy(&dd.DeviceID)
                    .trim_end_matches('\0')
                    .to_string();
                if !id.is_empty() {
                    return Some(id);
                }
            }
            i += 1;
            if i > 16 {
                return None;
            }
        }
    }
}

/// host 窗口应带的扩展样式（分层 + 工具窗 + 不激活）。
///
/// 抽成常量便于单测断言（`WS_EX_TOOLWINDOW` 让它不出现在 Alt+Tab，
/// `WS_EX_NOACTIVATE` 让它不被点击激活）。
#[cfg(test)]
pub const HOST_EX_STYLE_BITS: (u32, u32) = (WS_EX_TOOLWINDOW.0, WS_EX_NOACTIVATE.0);

#[cfg(test)]
mod tests {
    use super::*;

    fn geo(client: Px, work: Px) -> TaskbarGeometry {
        TaskbarGeometry {
            client,
            work_area: work,
            dpi: 144,
            primary: false,
        }
    }

    /// 本机副栏的真实数据：\\.\DISPLAY1 2560×1600 工作区 (0,0,2560,1600)，
    /// 任务栏客户区 (0,0,72,1600)。
    #[test]
    fn real_secondary_left_vertical_taskbar() {
        let g = geo(Px::new(0, 0, 72, 1600), Px::new(0, 0, 2560, 1600));
        assert!(g.is_vertical());
        assert_eq!(g.edge(), Edge::Left);
        assert_eq!(g.thickness_px(), 72);
        assert_eq!(g.length_px(), 1600);
    }

    /// 本机主栏：2560×1440，任务栏客户区 (0,0,48,1440)。
    #[test]
    fn real_primary_left_vertical_taskbar() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440));
        assert!(g.is_vertical());
        assert_eq!(g.edge(), Edge::Left);
        assert_eq!(g.thickness_px(), 48);
    }

    /// 左侧任务栏的上下留白**都是 0**——这是 M1 初版把竖排误判成 Bottom 的原因。
    /// 本测试把它钉住：即便上下留白并列，也必须判成 Left。
    #[test]
    fn vertical_taskbar_with_zero_top_and_bottom_margins_is_left() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440));
        // 上边留白 = 0，下边留白 = 0
        assert_eq!((g.client.y - g.work_area.y), 0);
        assert_eq!((g.work_area.bottom() - g.client.bottom()), 0);
        assert_eq!(g.edge(), Edge::Left, "不能用「四边留白最小值」来判边");
    }

    #[test]
    fn right_side_vertical_taskbar() {
        let g = geo(Px::new(2560 - 72, 0, 72, 1600), Px::new(0, 0, 2560, 1600));
        assert!(g.is_vertical());
        assert_eq!(g.edge(), Edge::Right);
    }

    #[test]
    fn bottom_horizontal_taskbar() {
        let g = geo(Px::new(0, 1440 - 48, 2560, 48), Px::new(0, 0, 2560, 1440));
        assert!(!g.is_vertical());
        assert_eq!(g.edge(), Edge::Bottom);
        assert_eq!(g.thickness_px(), 48);
        assert_eq!(g.length_px(), 2560);
    }

    #[test]
    fn top_horizontal_taskbar() {
        let g = geo(Px::new(0, 0, 2560, 48), Px::new(0, 0, 2560, 1440));
        assert_eq!(g.edge(), Edge::Top);
    }

    /// §5.3：竖排任务栏的 host 是「厚度 × 长度」。
    #[test]
    fn vertical_strip_rect_is_thickness_by_len() {
        let g = geo(Px::new(0, 0, 72, 1600), Px::new(0, 0, 2560, 1600));
        let r = g.strip_rect(100, 540).unwrap();
        assert_eq!(r, Px::new(0, 100, 72, 540));
    }

    /// 横排任务栏的 host 是「长度 × 厚度」。
    #[test]
    fn horizontal_strip_rect_is_len_by_thickness() {
        let g = geo(Px::new(0, 1392, 2560, 48), Px::new(0, 0, 2560, 1440));
        let r = g.strip_rect(300, 360).unwrap();
        assert_eq!(r, Px::new(300, 0, 360, 48));
    }

    /// AC-8.3：`len <= 0` 必须返回 None（调用方据此隐藏窗口，绝不让窗口溢出）。
    #[test]
    fn non_positive_len_yields_none() {
        let g = geo(Px::new(0, 0, 72, 1600), Px::new(0, 0, 2560, 1600));
        assert_eq!(g.strip_rect(0, 0), None);
        assert_eq!(g.strip_rect(0, -1), None);
    }

    /// 客户区为空时也不放置。
    #[test]
    fn empty_client_yields_none() {
        let g = geo(Px::new(0, 0, 0, 0), Px::new(0, 0, 2560, 1600));
        assert_eq!(g.strip_rect(0, 100), None);
    }

    /// 竖排时 strip_rect 的 y 就是 along，不受屏幕绝对坐标影响（**客户区坐标**）。
    #[test]
    fn strip_rect_is_in_client_coordinates_not_screen() {
        // 副屏在左侧，屏幕原点是 (-2560,0)，任务栏客户区屏幕矩形 (-2560,0,72,1600)
        let g = geo(Px::new(-2560, 0, 72, 1600), Px::new(-2560, 0, 2560, 1600));
        let r = g.strip_rect(50, 540).unwrap();
        assert_eq!(r, Px::new(0, 50, 72, 540), "必须是客户区坐标，不能带屏幕偏移");
    }

    #[test]
    fn edge_maps_to_core_taskbar_edge() {
        assert_eq!(Edge::Bottom.to_core(), meowody_core::TaskbarEdge::Bottom);
        assert_eq!(Edge::Top.to_core(), meowody_core::TaskbarEdge::Top);
        assert_eq!(Edge::Left.to_core(), meowody_core::TaskbarEdge::Left);
        assert_eq!(Edge::Right.to_core(), meowody_core::TaskbarEdge::Right);
    }

    #[test]
    fn vertical_flag_matches_edges() {
        assert!(Edge::Left.is_vertical());
        assert!(Edge::Right.is_vertical());
        assert!(!Edge::Top.is_vertical());
        assert!(!Edge::Bottom.is_vertical());
    }

    /// 扩展样式常量必须是 Win32 的真值（防止手抄错）。
    #[test]
    fn host_ex_style_bits_are_correct() {
        assert_eq!(HOST_EX_STYLE_BITS.0, 0x0000_0080); // WS_EX_TOOLWINDOW
        assert_eq!(HOST_EX_STYLE_BITS.1, 0x0800_0000); // WS_EX_NOACTIVATE
    }

    #[test]
    fn px_helpers() {
        let r = Px::new(10, 20, 30, 40);
        assert_eq!(r.right(), 40);
        assert_eq!(r.bottom(), 60);
        assert!(!r.is_empty());
        assert!(Px::new(0, 0, 0, 5).is_empty());
    }
}
