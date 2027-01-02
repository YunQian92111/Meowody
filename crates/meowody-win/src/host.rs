// SPDX-License-Identifier: GPL-3.0-only
//! host 窗口：嵌进任务栏的那个分层子窗口（§8.4）。
//!
//! # 生命周期
//!
//! ```text
//! LayeredHost::create()   —— WS_POPUP + WS_EX_LAYERED|TOOLWINDOW|NOACTIVATE（顶层，暂不可见）
//!        │
//! LayeredHost::attach(tray) —— 清 WS_POPUP、加 WS_CHILD|WS_VISIBLE|WS_CLIPSIBLINGS，SetParent
//!        │
//! LayeredHost::place(rect)  —— SetWindowPos（屏幕坐标，Px）
//!        │
//! LayeredHost::present(frame) —— memcpy 进 DIB + UpdateLayeredWindow
//!        │
//! LayeredHost::detach()   —— SetParent(None) + 还原 WS_POPUP（Explorer 重启 / 退出时）
//! ```
//!
//! # 两条必须写死的纪律（M0 实测教训，§13 v2.1.4）
//!
//! 1. **`WS_POPUP`(0x80000000) 与 `WS_CHILD`(0x40000000) 互斥**。只 `|= WS_CHILD` 而不清
//!    `WS_POPUP` 时，系统按 popup 处理，`SetParent` 只设 owner——窗口会"看起来"盖在任务栏上，
//!    但**不是**子窗口（`GetParent` 为空、不被父窗口裁剪）。必须先 `&= !WS_POPUP`。
//! 2. **`SetParent` 的返回值与 `GetLastError()` 都不能作为成功判据**（实测出现
//!    `err=None` 但 `GetLastError()=5` 的陈旧值）。判据只能是 `IsChild(tray, host)`。
//!
//! # 为什么先建 popup 再 SetParent
//!
//! `CreateWindowExW` 直接把 `Shell_TrayWnd` 当作 `hWndParent` 传会因为跨进程父窗口被拒
//! （`0x80070005`）。必须先建成无父的顶层窗口，再 `SetParent` 迁进去。

use windows::Win32::Foundation::{ERROR_SUCCESS, GetLastError, HWND, POINT, RECT, SetLastError};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GWL_STYLE, GetClientRect, GetCursorPos,
    GetWindowLongPtrW, HWND_TOP, IsChild, IsWindow, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetParent, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, WINDOW_EX_STYLE, WM_CAPTURECHANGED, WM_CONTEXTMENU, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_RBUTTONUP, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

use crate::layered::{LayeredSurface, PresentError};

/// 窗口类名（进程内唯一）。
const HOST_CLASS: windows::core::PCWSTR = w!("Meowody.Host");

/// `WM_MOUSELEAVE`（0x02A3）。
///
/// **不能从 `windows` crate 导入**：它被生成在 `Win32::UI::Controls` 模块下
/// （需 `Win32_UI_Controls` feature），而那个 feature 只为这一条常量引入会拖进
/// 整个 `Win32_UI_Controls` 的绑定。这里只是转发一个窗口消息，直接写死更省。
/// 值取自 WinUser.h，有单测守住（见 `tests::mouse_leave_constant`）。
const WM_MOUSELEAVE_LOCAL: u32 = 0x02A3;

/// 一个由 host 窗口收到的鼠标事件（已翻译成客户区坐标）。
///
/// # 为什么用一个进程级队列而不是 `GWLP_USERDATA` 指针
///
/// 每个进程只创建一个 host 窗口（单实例 + 主栏），用 `static` 队列可以把 `wndproc`
/// 保持成**不持有任何 Rust 引用**的纯函数——这是 M0 那个「`SetParent` 假成功」教训的延伸：
/// `wndproc` 里拿裸指针做别名是最容易出 UB 的地方。队列的做法是：
///
/// ```text
/// wndproc  ──push──►  static Mutex<Vec<HostEvent>>  ──drain──►  Session::pump_messages
/// ```
///
/// 代价是 host 窗口必须在同一进程内（本来就是），以及事件最多积压一帧（每帧 drain 一次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostEvent {
    /// 左键按下，客户区坐标（Px）。
    LeftDown(i32, i32),
    /// 指针移动，客户区坐标（Px）。
    MouseMove(i32, i32),
    /// 左键松开，客户区坐标（Px）。
    LeftUp(i32, i32),
    /// 指针离开客户区。
    MouseLeave,
    /// 鼠标捕获被别的窗口抢走（`WM_CAPTURECHANGED`）。
    CaptureLost,
    /// 右键松开（`WM_RBUTTONUP`），客户区坐标（Px）。
    ///
    /// 用 **UP** 而不是 DOWN：Windows 的惯例是菜单在按钮抬起时弹出
    /// （`WM_CONTEXTMENU` 也是这么合成的）。在 DOWN 时弹菜单会让「按下拖走」
    /// 也触发菜单，和资源管理器的手感不一致。
    RightUp(i32, i32),
}

/// 事件队列（进程级，单 host 窗口）。
static EVENT_QUEUE: std::sync::Mutex<Vec<HostEvent>> = std::sync::Mutex::new(Vec::new());

/// 取出全部待处理事件（按到达顺序）。
pub fn drain_events() -> Vec<HostEvent> {
    let mut q = match EVENT_QUEUE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    std::mem::take(&mut *q)
}

/// 清空事件队列（重建 host / 切换任务栏时调用，避免旧坐标被误用）。
pub fn clear_events() {
    let _ = drain_events();
}

fn push_event(e: HostEvent) {
    let mut q = match EVENT_QUEUE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    // 上限保护：卡顿时不要无限增长（AC-NF1.5）。
    if q.len() < 256 {
        q.push(e);
    }
}

/// 从 `lparam` 里取客户区坐标（有符号 16 位）。
fn unpack_xy(lparam: windows::Win32::Foundation::LPARAM) -> (i32, i32) {
    let v = lparam.0 as u32;
    let x = (v & 0xFFFF) as u16 as i16 as i32;
    let y = ((v >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// host 错误。
#[derive(Debug)]
pub enum HostError {
    /// 注册窗口类失败（`RegisterClassExW` 返回 0 且类确实不存在）。
    RegisterClass(String),
    /// 创建窗口失败。
    CreateWindow(String),
    /// `SetParent` 之后 `IsChild` 仍为 false —— 内嵌失败。
    NotEmbedded,
    /// 呈现失败。
    Present(PresentError),
    /// 窗口已销毁，但调用方仍在使用。
    Destroyed,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RegisterClass(m) => write!(f, "注册 host 窗口类失败：{m}"),
            Self::CreateWindow(m) => write!(f, "创建 host 窗口失败：{m}"),
            Self::NotEmbedded => write!(f, "SetParent 之后 IsChild 仍为 false（未真正内嵌）"),
            Self::Present(p) => write!(f, "呈现失败：{p}"),
            Self::Destroyed => write!(f, "host 窗口已销毁"),
        }
    }
}

impl std::error::Error for HostError {}

impl From<PresentError> for HostError {
    fn from(e: PresentError) -> Self {
        Self::Present(e)
    }
}

/// 一个嵌在任务栏里的分层子窗口。
pub struct LayeredHost {
    hwnd: HWND,
    surface: LayeredSurface,
    attached_to: Option<HWND>,
}

impl std::fmt::Debug for LayeredHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayeredHost")
            .field("hwnd", &format_args!("0x{:x}", self.hwnd.0 as usize))
            .field(
                "attached_to",
                &self.attached_to.map(|h| format!("0x{:x}", h.0 as usize)),
            )
            .field("surface", &self.surface)
            .finish()
    }
}

/// 窗口过程：把鼠标事件推进进程级队列，其余交给 `DefWindowProcW`。
///
/// 只有 `WM_MOUSEMOVE` 需要额外发一次 `TrackMouseEvent(TME_LEAVE)` 才能收到 `WM_MOUSELEAVE`
/// ——这是 Win32 的老规矩（每次收到 move 都要重新申请一次，否则只发一次之后就没了）。
unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    // SAFETY: 只读 lparam、只写进程级队列；TrackMouseEvent 只操作本窗口。
    unsafe {
        match msg {
            WM_LBUTTONDOWN => {
                let (x, y) = unpack_xy(lparam);
                push_event(HostEvent::LeftDown(x, y));
                // 按下即要求 capture：在封面上按下后拖出窗口，松手仍能收到 up，
                // 由交互状态机判定「按下与松手不在同一目标」而不触发播放/暂停。
                let _ = SetCapture(hwnd);
            }
            WM_MOUSEMOVE => {
                let (x, y) = unpack_xy(lparam);
                push_event(HostEvent::MouseMove(x, y));
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            WM_LBUTTONUP => {
                let (x, y) = unpack_xy(lparam);
                push_event(HostEvent::LeftUp(x, y));
                let _ = ReleaseCapture();
            }
            WM_MOUSELEAVE_LOCAL => push_event(HostEvent::MouseLeave),
            WM_CAPTURECHANGED => push_event(HostEvent::CaptureLost),
            WM_RBUTTONUP => {
                // P1-21：右键弹起**只**走 `WM_CONTEXTMENU` 一条路。
                //
                // `DefWindowProcW` 会把每个 `WM_RBUTTONUP` 合成 `WM_CONTEXTMENU`
                // （lParam 是**屏幕**坐标）。原先两个分支都推 `RightUp`，第二次
                // 把屏幕坐标当客户区坐标用——原生菜单回退路径（`tray.rs` 文档
                // 称客户区坐标）在底部 / 右侧 / 副屏任务栏上会偏移一个任务栏原点。
                // 这里不推送事件，让消息落到 `DefWindowProcW` 合成 `WM_CONTEXTMENU`。
            }
            // v2.1 §4.4：键盘菜单键（VK_APPS / Shift+F10）由系统转成 WM_CONTEXTMENU。
            WM_CONTEXTMENU => {
                // P1-21：`WM_CONTEXTMENU` 的鼠标分支 lParam 是**屏幕**坐标，
                // 必须 `ScreenToClient` 转成客户区坐标再用（键盘分支 lParam == -1
                // 用光标位置转客户区，原本就正确）。
                let (x, y) = if lparam.0 == -1 {
                    let mut pt = POINT::default();
                    if GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool() {
                        (pt.x, pt.y)
                    } else {
                        (0, 0)
                    }
                } else {
                    let (sx, sy) = unpack_xy(lparam);
                    let mut pt = POINT { x: sx, y: sy };
                    if ScreenToClient(hwnd, &mut pt).as_bool() {
                        (pt.x, pt.y)
                    } else {
                        (sx, sy)
                    }
                };
                push_event(HostEvent::RightUp(x, y));
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

impl LayeredHost {
    /// 创建 host 窗口（尚未内嵌，尺寸 1×1、不可见）。
    pub fn create() -> Result<Self, HostError> {
        // SAFETY: 下面每个 Win32 调用的返回值都检查了；窗口句柄在 Drop 里 DestroyWindow。
        unsafe {
            let hinstance =
                GetModuleHandleW(None).map_err(|e| HostError::CreateWindow(format!("GetModuleHandleW: {e}")))?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(host_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: HOST_CLASS,
                ..Default::default()
            };
            // P2-25：区分「类已存在」（正常）与真正的注册失败（用 GetLastError 判定）。
            const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
            if RegisterClassExW(&wc) == 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
                if err != ERROR_CLASS_ALREADY_EXISTS {
                    return Err(HostError::RegisterClass(format!("RegisterClassExW: {err}")));
                }
            }

            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_LAYERED.0 | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
                HOST_CLASS,
                w!("Meowody"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .map_err(|e| HostError::CreateWindow(format!("CreateWindowExW: {e}")))?;

            let surface = LayeredSurface::new(1, 1)?;
            Ok(Self {
                hwnd,
                surface,
                attached_to: None,
            })
        }
    }

    /// 原生窗口句柄（键盘/鼠标命中测试与诊断用）。
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// 当前内嵌到的任务栏（未内嵌为 None）。
    pub fn attached_to(&self) -> Option<HWND> {
        self.attached_to
    }

    /// 窗口是否还活着。
    ///
    /// # 为什么需要它（AC-7.1 的核心陷阱）
    ///
    /// host 是任务栏的**子窗口**。Explorer 退出时任务栏被销毁，系统会
    /// 连带销毁它的子窗口——**我们的 host 一起没了**。此后
    /// `SetParent(host, 新tray)` 永远失败（`IsChild` 为 false），
    /// 但 `self.hwnd` 这个数还在手里，看上去「我们还有一个窗口」。
    ///
    /// M8 实测：不检查这一条，重建会每 2 秒重试一次并永远失败，
    /// AC-7.1 表现为「host 再也不出现」。
    pub fn is_alive(&self) -> bool {
        // SAFETY: IsWindow 只读查询，对无效句柄返回 false。
        unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(self.hwnd)).as_bool() }
    }

    /// 丢弃已失效的窗口并**重新创建一个**（Explorer 重启后必须走这条路）。
    ///
    /// 与 [`Self::create`] 的唯一区别：这里先把旧窗口可能残留的状态清掉。
    /// 旧窗口若已被系统销毁，`DestroyWindow` 会安全地失败。
    pub fn recreate(&mut self) -> Result<(), HostError> {
        // 先把旧窗口彻底清掉（旧句柄可能早已被系统销毁，DestroyWindow 会安全失败）。
        // SAFETY: 只清理自己的窗口。
        unsafe {
            if !self.hwnd.is_invalid() {
                let _ = SetParent(self.hwnd, None);
                let _ = DestroyWindow(self.hwnd);
            }
        }
        self.attached_to = None;

        // 复用 create 的窗口类注册与创建逻辑，不复制一份；
        // 用一个临时值接住再**整个搬进 self**，不 forget（surface 的 DIB 会跟着搬）。
        let mut fresh = Self::create()?;
        std::mem::swap(self, &mut fresh);
        // P2-25：旧 hwnd 已在上方 DestroyWindow，不能让它进 Drop 再销毁一次——
        // 若系统把同一个句柄值复用在刚创建的新窗口上，二次 DestroyWindow 会误杀新窗口。
        // 清空句柄后 fresh 只保留旧 surface，Drop 正确释放它。
        fresh.hwnd = HWND::default();
        drop(fresh);
        Ok(())
    }

    /// 把窗口变成 `tray` 的真子窗口。
    ///
    /// 返回 `Ok(())` 的唯一判据是 `IsChild(tray, self.hwnd) == true`。
    pub fn attach(&mut self, tray: HWND) -> Result<(), HostError> {
        // SAFETY: 失败路径只返回错误，不泄漏句柄（窗口由 self 持有）。
        unsafe {
            let mut style = GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32;
            style &= !WS_POPUP.0; // ← 必须先清，否则 WS_CHILD 不生效（M0 教训）
            style |= WS_CHILD.0 | WS_VISIBLE.0 | WS_CLIPSIBLINGS.0;
            SetWindowLongPtrW(self.hwnd, GWL_STYLE, style as isize);

            // 分层样式保留（子窗口的 WS_EX_LAYERED 在 Win8+ 受支持）。
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32;
            if ex & WS_EX_LAYERED.0 == 0 {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED.0) as isize);
            }

            // 返回值与 GetLastError 都不可信，只判 IsChild。
            //
            // 但失败时要留下现场：`SetParent` 对顶层窗口成功时也返回 NULL（原父窗口为空），
            // 所以先 `SetLastError(ERROR_SUCCESS)` 再调用，用之后的 `GetLastError` 记录真错误码。
            // 2026-12-20 22:25（1.8.1 安装后首次启动）出现过一次此失败但当时没有现场日志。
            SetLastError(ERROR_SUCCESS);
            let _ = SetParent(self.hwnd, Some(tray));
            let set_parent_err = GetLastError();
            if !IsChild(tray, self.hwnd).as_bool() {
                tracing::warn!(
                    set_parent_err = set_parent_err.0,
                    tray = format_args!("0x{:x}", tray.0 as usize),
                    tray_alive = IsWindow(Some(tray)).as_bool(),
                    host = format_args!("0x{:x}", self.hwnd.0 as usize),
                    host_alive = IsWindow(Some(self.hwnd)).as_bool(),
                    style = format_args!("0x{style:08x}"),
                    "host 内嵌失败：SetParent 之后 IsChild 仍为 false"
                );
                // 失败时必须把自己恢复成**独立顶层窗口**，否则会留在
                // WS_CHILD|WS_VISIBLE 却没有父窗口的畸形状态：窗口不可见、
                // 后续 `SetParent` 全部失败、`IsWindow` 却说它好得很。
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = SetParent(self.hwnd, None);
                let mut back = GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32;
                back &= !(WS_CHILD.0 | WS_CLIPSIBLINGS.0 | WS_VISIBLE.0);
                back |= WS_POPUP.0;
                SetWindowLongPtrW(self.hwnd, GWL_STYLE, back as isize);
                return Err(HostError::NotEmbedded);
            }
            // 提到父窗口子级最前：任务栏内部还会创建/重建自己的兄弟子窗口，
            // 谁后画谁在上。不抢层级的话，任务栏重绘时会把我们盖住。
            // `SWP_NOACTIVATE` 保证不抢焦点（`WS_EX_NOACTIVATE` 的意图）。
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            tracing::info!(
                tray = format_args!("0x{:x}", tray.0 as usize),
                host = format_args!("0x{:x}", self.hwnd.0 as usize),
                "host 已内嵌到任务栏"
            );
            self.attached_to = Some(tray);
        }
        Ok(())
    }

    /// **真实的**内嵌状态：当前父窗口仍是活着的任务栏，且 `IsChild` 为真。
    ///
    /// # 为什么必须现查而不是看 `attached_to`
    ///
    /// `attached_to` 是**簿记**，它只知道「上次 `attach` 成功了」。
    /// 但窗口可能在之后被系统脱离父窗口（Explorer 重启、任务栏重建、
    /// 我们的 `detach` 中途失败）。簿记说「嵌着」，现实是「浮在桌面上」——
    /// 于是一个 `WS_POPUP | WS_VISIBLE` 的 48×360 顶层窗口留在屏幕 (0,0)，
    /// **被最顶层的任务栏整个盖住**（用户看到的就是「播放器跑任务栏下面去了」）。
    ///
    /// 唯一可信的判据是 `IsChild(父, 子)`。
    pub fn is_embedded(&self) -> bool {
        let Some(tray) = self.attached_to else {
            return false;
        };
        if self.hwnd.is_invalid() {
            return false;
        }
        // SAFETY: 只读查询。
        // `IsWindow` 在 windows 0.62 里没有顶层再导出，必须全限定。
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(self.hwnd)).as_bool()
                && IsChild(tray, self.hwnd).as_bool()
        }
    }

    /// 从任务栏脱离（Explorer 重启前 / 退出时），并隐藏窗口。
    ///
    /// 顺序照 `CodeZeno/Claude-Code-Usage-Main`（MIT）总结的规则：
    /// 先 `SetParent(None)`（此时坐标临时变成屏幕坐标），**再**清 `WS_CHILD` 加回 `WS_POPUP`，
    /// 否则窗口会以错误的位置留在屏幕上。
    pub fn detach(&mut self) -> Result<(), HostError> {
        // SAFETY: 只操作自己持有的窗口。
        unsafe {
            if self.hwnd.is_invalid() {
                return Err(HostError::Destroyed);
            }
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            let _ = SetParent(self.hwnd, None);
            let mut style = GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32;
            style &= !(WS_CHILD.0 | WS_CLIPSIBLINGS.0);
            style |= WS_POPUP.0;
            SetWindowLongPtrW(self.hwnd, GWL_STYLE, style as isize);
        }
        self.attached_to = None;
        Ok(())
    }

    /// 把窗口放到**任务栏客户区坐标** `(x, y, w, h)`（Px）。
    ///
    /// # 坐标语义（实测确认）
    ///
    /// `SetWindowPos` 对子窗口用的是**父客户区坐标**——正好等于 §8.4 要求的
    /// 「只用任务栏客户区坐标」。
    pub fn place_in_tray_sized(&mut self, x: i32, y: i32, w: i32, h: i32) -> Result<(), HostError> {
        if self.hwnd.is_invalid() {
            return Err(HostError::Destroyed);
        }
        if w <= 0 || h <= 0 {
            // 不放置；隐藏窗口（§8.4：strip_start 返回 None → 隐藏，绝不让窗口溢出）。
            // SAFETY: 只隐藏自己的窗口。
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            return Ok(());
        }
        // SAFETY: 只操作自己的窗口。
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOZORDER,
            );
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        Ok(())
    }

    /// 把帧推到屏幕上。`position` 为 None 时只更新内容（窗口已就位）。
    pub fn present(&mut self, pixels: &[u8], stride: u32, width: u32, height: u32) -> Result<(), HostError> {
        if self.hwnd.is_invalid() {
            return Err(HostError::Destroyed);
        }
        self.surface.ensure_size(width, height)?;
        self.surface.copy_frame(pixels, stride)?;
        self.surface.present(self.hwnd, None)?;
        Ok(())
    }

    /// 诊断用：窗口的屏幕矩形（`GetWindowRect`）。
    pub fn screen_rect(&self) -> Option<RECT> {
        let mut rect = RECT::default();
        // SAFETY: 自己的窗口。
        let ok = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(self.hwnd, &mut rect) }.is_ok();
        ok.then_some(rect)
    }

    /// 诊断用：把任务栏客户区里的点转成屏幕坐标。
    pub fn tray_client_to_screen(tray: HWND, x: i32, y: i32) -> Option<(i32, i32)> {
        let mut p = windows::Win32::Foundation::POINT { x, y };
        // SAFETY: 只是纯坐标变换。
        let ok = unsafe { ClientToScreen(tray, &mut p) }.as_bool();
        ok.then_some((p.x, p.y))
    }

    /// 诊断用：任务栏客户区尺寸。
    pub fn tray_client_size(tray: HWND) -> Option<(i32, i32)> {
        let mut rc = RECT::default();
        // SAFETY: 只读。
        let ok = unsafe { GetClientRect(tray, &mut rc) }.is_ok();
        ok.then_some((rc.right - rc.left, rc.bottom - rc.top))
    }
}

impl Drop for LayeredHost {
    fn drop(&mut self) {
        // SAFETY: 句柄由 create() 成功创建；这里先脱离再销毁。
        unsafe {
            if !self.hwnd.is_invalid() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = SetParent(self.hwnd, None);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M0 教训的回归测试：`WS_POPUP` 与 `WS_CHILD` 的位必须互斥。
    /// 这里只验证我们用的常量确实是那两位（防手抄错），不创建窗口（AC-NF6.2）。
    #[test]
    fn style_bits_match_win32_contract() {
        assert_eq!(WS_POPUP.0, 0x8000_0000);
        assert_eq!(WS_CHILD.0, 0x4000_0000);
        assert_eq!(WS_VISIBLE.0, 0x1000_0000);
        assert_eq!(WS_CLIPSIBLINGS.0, 0x0400_0000);
        // 清掉 POPUP、加上其余三位后的结果必须与 M0 实测的 0x54000000 一致。
        let mut style = 0x8400_0000u32; // WS_POPUP | WS_VISIBLE
        style &= !WS_POPUP.0;
        style |= WS_CHILD.0 | WS_VISIBLE.0 | WS_CLIPSIBLINGS.0;
        assert_eq!(style, 0x5400_0000);
        assert_eq!(style & WS_POPUP.0, 0);
        assert_eq!(style & WS_CHILD.0, WS_CHILD.0);
    }

    #[test]
    fn extended_style_bits() {
        assert_eq!(WS_EX_LAYERED.0, 0x0008_0000);
        assert_eq!(WS_EX_TOOLWINDOW.0, 0x0000_0080);
        assert_eq!(WS_EX_NOACTIVATE.0, 0x0800_0000);
    }

    /// `WM_MOUSELEAVE` 的本地常量必须与 WinUser.h 一致。
    #[test]
    fn mouse_leave_constant() {
        assert_eq!(WM_MOUSELEAVE_LOCAL, 0x02A3);
    }

    /// P1-21 回归：右键弹起只从 `WM_CONTEXTMENU` 推一次 `RightUp`，
    /// 且鼠标分支必须把屏幕坐标转成客户区坐标。
    #[test]
    fn right_up_pushed_once_from_context_menu_with_client_coords() {
        let src = include_str!("host.rs");
        let start = src.find("fn host_wndproc").expect("host_wndproc 定义");
        let tail = &src[start..];
        let end = tail.find("\nfn ").or(tail.find("\nunsafe fn ")).unwrap_or(tail.len());
        let body = &tail[..end];
        // WM_RBUTTONUP 分支不得推送事件（交给 DefWindowProc 合成 WM_CONTEXTMENU）。
        let rb_up = body.find("WM_RBUTTONUP => {").expect("WM_RBUTTONUP 分支");
        let rb_end = body[rb_up..]
            .find("WM_CONTEXTMENU => {")
            .map(|i| rb_up + i)
            .expect("紧随的 WM_CONTEXTMENU 分支");
        let rb_body = &body[rb_up..rb_end];
        assert!(
            !rb_body.contains("push_event"),
            "WM_RBUTTONUP 分支不得再推 RightUp（P1-21：双事件 + 屏幕坐标误用）"
        );
        // WM_CONTEXTMENU 的鼠标分支必须 ScreenToClient。
        let ctx_body = &body[rb_end..rb_end + 1400];
        assert!(
            ctx_body.contains("ScreenToClient"),
            "WM_CONTEXTMENU 鼠标分支必须把屏幕坐标转客户区（P1-21）"
        );
    }

    /// 客户区坐标解包：低 16 位是 X、高 16 位是 Y，且为**有符号**。
    #[test]
    fn unpack_xy_handles_signs() {
        use windows::Win32::Foundation::LPARAM;
        // (10, 20)
        let lp = LPARAM(((20i32 << 16) | 10i32) as isize);
        assert_eq!(unpack_xy(lp), (10, 20));
        // (-5, -7)
        let lp = LPARAM((((-7i32) << 16) | ((-5i32) & 0xFFFF)) as isize);
        assert_eq!(unpack_xy(lp), (-5, -7));
        // (0, 0)
        assert_eq!(unpack_xy(LPARAM(0)), (0, 0));
    }

    /// P2-25：`recreate()` 在 swap 之后、drop(fresh) 之前必须清空旧 hwnd，
    /// 否则旧句柄被二次 DestroyWindow（句柄值复用时会误杀刚创建的新窗口）。
    #[test]
    fn recreate_clears_destroyed_handle_before_drop() {
        let src = include_str!("host.rs");
        let start = src.find("pub fn recreate(&mut self)").expect("recreate 定义");
        let tail = &src[start..];
        let end = tail.find("\nfn ").or(tail.find("\n    /// ")).unwrap_or(tail.len());
        let body = &tail[..end];
        let swap = body.find("std::mem::swap(self, &mut fresh)").expect("swap");
        let clear = body
            .find("fresh.hwnd = HWND::default();")
            .expect("swap 后必须清空旧句柄");
        let drop_fresh = body.find("drop(fresh)").expect("drop(fresh)");
        assert!(
            swap < clear && clear < drop_fresh,
            "清空旧句柄必须在 swap 之后、drop 之前"
        );
    }

    /// 事件队列不无限增长（AC-NF1.5 的前提）。
    #[test]
    fn event_queue_is_bounded() {
        clear_events();
        for i in 0..1000 {
            push_event(HostEvent::MouseMove(i, i));
        }
        let drained = drain_events();
        assert!(drained.len() <= 256, "队列长度 {} 超过上限", drained.len());
        assert!(drain_events().is_empty(), "drain 之后必须清空");
    }
}
