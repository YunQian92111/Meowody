// SPDX-License-Identifier: GPL-3.0-only
//! 系统广播监听（AC-7.1 / AC-7.2 / AC-7.3 的**唯一可靠触发源**）。
//!
//! # 为什么需要单独一个窗口
//!
//! `TaskbarCreated`（`RegisterWindowMessageW("TaskbarCreated")`）、
//! `WM_DISPLAYCHANGE`、`WM_SETTINGCHANGE`、`WM_THEMECHANGED` 都是**广播**消息。
//! 广播只投递给**顶层窗口**，而且**跳过消息专用窗口**（`HWND_MESSAGE`）：
//!
//! > A message-only window ... does not receive broadcast messages.
//!
//! 我们的 host 窗口是任务栏的**子窗口**（`SetParent(tray)`），它永远收不到这些
//! 消息。托盘图标的隐藏窗口虽然是本进程的顶层窗口，但 `tray-icon` 不处理
//! `TaskbarCreated`（见 [`crate::tray`] 的模块注释）——Explorer 重启后图标会消失。
//!
//! 所以必须自己建一个**不可见的顶层窗口**专收广播。它在屏幕外、零尺寸、
//! 永不 `ShowWindow`，不进 Alt-Tab（`WS_EX_TOOLWINDOW`），不吃焦点
//! （`WS_EX_NOACTIVATE`）。
//!
//! # 为什么不让 wndproc 直接改状态
//!
//! 与 [`crate::host`] 同一条纪律：`wndproc` 里只写**进程级原子量**，
//! 不持有任何 Rust 引用。会话层用 [`BroadcastSink::take`] 取走并清零，
//! 这样事件不会重复处理，也不会有别名 UB。

use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, RegisterClassExW, RegisterWindowMessageW, WINDOW_EX_STYLE, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_QUERYENDSESSION, WM_SETTINGCHANGE, WM_THEMECHANGED, WNDCLASSEXW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

/// 广播接收窗口的类名（诊断时能在 Spy++ 里认出来；`--exit` 进程也用
/// `FindWindowW(SINK_CLASS_NAME, NULL)` 定位运行实例的广播接收窗口，见
/// [`crate::exit_request`]）。
pub const SINK_CLASS_NAME: &str = "Meowody.BroadcastSink";

/// `TaskbarCreated` 的消息号（`RegisterWindowMessageW` 的结果，进程内唯一）。
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// 批次 6：`--exit` 退出请求的已注册消息号（`Meowody.ExitRequest.v1`；`create` 时登记）。
static EXIT_REQUEST_MSG: AtomicU32 = AtomicU32::new(0);
/// 位集合：收到过的广播。
static FLAGS: AtomicU32 = AtomicU32::new(0);

const F_TASKBAR_CREATED: u32 = 1 << 0;
const F_DISPLAY_CHANGE: u32 = 1 << 1;
const F_SETTING_CHANGE: u32 = 1 << 2;
const F_THEME_CHANGE: u32 = 1 << 3;
const F_DPI_CHANGED: u32 = 1 << 4;

/// 一次 `take` 取到的广播集合。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Broadcasts {
    /// Explorer 重启（`TaskbarCreated`）：任务栏窗口换了、托盘图标要重加。
    pub taskbar_created: bool,
    /// 屏幕分辨率 / 显示器拓扑变化（拔插、切单屏）。
    pub display_change: bool,
    /// 系统设置变化（含 DPI 缩放比例）。
    pub setting_change: bool,
    /// 主题变化（深/浅色切换，M9 用）。
    pub theme_change: bool,
    /// 窗口被移到别的 DPI（只有顶层窗口会收到，通常为空，靠轮询兜底）。
    pub dpi_changed: bool,
}

impl Broadcasts {
    /// 是否需要重建 host（任务栏换了 / 屏幕拓扑变了）。
    pub fn needs_rebuild(self) -> bool {
        self.taskbar_created || self.display_change
    }

    /// 是否需要按新 DPI 重排（不必重建窗口）。
    pub fn needs_relayout(self) -> bool {
        self.setting_change || self.dpi_changed
    }

    /// 是否有任何事件。
    pub fn is_empty(self) -> bool {
        !(self.taskbar_created || self.display_change || self.setting_change || self.theme_change || self.dpi_changed)
    }

    /// 稳定的短名，用于日志与证据（不含空格，便于 grep）。
    pub fn summary(self) -> String {
        let mut parts = Vec::new();
        if self.taskbar_created {
            parts.push("TaskbarCreated");
        }
        if self.display_change {
            parts.push("DisplayChange");
        }
        if self.setting_change {
            parts.push("SettingChange");
        }
        if self.theme_change {
            parts.push("ThemeChange");
        }
        if self.dpi_changed {
            parts.push("DpiChanged");
        }
        if parts.is_empty() {
            "<none>".to_string()
        } else {
            parts.join("+")
        }
    }
}

/// 广播接收窗口。
///
/// 生命周期：`create` 之后一直存在，`Drop` 时 `DestroyWindow`。
/// 不允许跨线程搬运（窗口有线程归属）。
pub struct BroadcastSink {
    hwnd: HWND,
}

impl std::fmt::Debug for BroadcastSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BroadcastSink")
            .field("hwnd", &format_args!("0x{:x}", self.hwnd.0 as usize))
            .finish()
    }
}

impl BroadcastSink {
    /// 创建接收窗口。必须在**主线程**、消息循环开始之前调用。
    pub fn create() -> Result<Self, BroadcastError> {
        Self::create_with_class(SINK_CLASS_NAME)
    }

    /// 用指定窗口类名创建接收窗口（`create()` 的通用形式）。
    ///
    /// 批次 6：`--exit` 协议的进程内测试用它开一个**独立类名**的 sink，这样
    /// `FindWindowW` 不会误命中用户机器上真实运行的 Meowody 实例（旧版也共用
    /// `Meowody.BroadcastSink` 这个类名）。生产代码只走 `create()`。
    #[doc(hidden)]
    pub fn create_with_class(class_name: &str) -> Result<Self, BroadcastError> {
        let class_wide: Vec<u16> = class_name.encode_utf16().chain(std::iter::once(0)).collect();
        let title_wide: Vec<u16> = class_name.encode_utf16().chain(std::iter::once(0)).collect();
        let class_pc = windows::core::PCWSTR(class_wide.as_ptr());
        let title_pc = windows::core::PCWSTR(title_wide.as_ptr());
        // SAFETY: 每个 Win32 调用都检查返回值；窗口在 Drop 里销毁。
        unsafe {
            // 先把消息号注册好：`RegisterWindowMessageW` 幂等，重复调用返回同值。
            let msg = RegisterWindowMessageW(windows::core::w!("TaskbarCreated"));
            if msg == 0 {
                return Err(BroadcastError::Register(
                    "RegisterWindowMessageW(\"TaskbarCreated\") 返回 0".into(),
                ));
            }
            TASKBAR_CREATED.store(msg, Ordering::Relaxed);
            // 批次 6：退出请求消息号同样幂等；注册失败（返回 0）时保持 0 ⇒ 不匹配，
            // wndproc 只是不认这条消息，`--exit` 端会因等不到 ACK 而报 NotDelivered。
            let exit_msg = crate::exit_request::exit_request_message();
            if exit_msg != 0 {
                EXIT_REQUEST_MSG.store(exit_msg, Ordering::Release);
            }

            let hinstance =
                GetModuleHandleW(None).map_err(|e| BroadcastError::CreateWindow(format!("GetModuleHandleW: {e}")))?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(sink_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: class_pc,
                ..Default::default()
            };
            // 类已存在（同进程第二次 create）不算错。
            RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0),
                class_pc,
                title_pc,
                // WS_POPUP 且**从不 ShowWindow**：不可见、不进 Alt-Tab、
                // 但因为不是 HWND_MESSAGE 所以能收到广播。
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .map_err(|e| BroadcastError::CreateWindow(format!("CreateWindowExW: {e}")))?;

            Ok(Self { hwnd })
        }
    }

    /// 有没有待处理的广播（**只读**，不清零）。
    ///
    /// 消息循环用它决定「要不要立刻跑一次恢复检查」，避免为了一个原子量
    /// 去调 `find_all()`（那要 `EnumWindows` 一遍）。
    pub fn has_pending(&self) -> bool {
        FLAGS.load(Ordering::Acquire) != 0
    }

    /// 取走并清零所有待处理广播。
    pub fn take(&self) -> Broadcasts {
        let f = FLAGS.swap(0, Ordering::AcqRel);
        Broadcasts {
            taskbar_created: f & F_TASKBAR_CREATED != 0,
            display_change: f & F_DISPLAY_CHANGE != 0,
            setting_change: f & F_SETTING_CHANGE != 0,
            theme_change: f & F_THEME_CHANGE != 0,
            dpi_changed: f & F_DPI_CHANGED != 0,
        }
    }

    /// 窗口句柄（诊断用）。
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// 显式投递一个事件（生产自愈路径与测试探针共用同一入口）。
    ///
    /// 真机上广播由系统投递，但单测里没法让 Explorer 真的重启一次，
    /// 所以留一个显式入口让「收到广播之后的重建逻辑」可以被验证。
    pub fn inject_for_test(&self, what: Broadcasts) {
        let mut f = 0u32;
        if what.taskbar_created {
            f |= F_TASKBAR_CREATED;
        }
        if what.display_change {
            f |= F_DISPLAY_CHANGE;
        }
        if what.setting_change {
            f |= F_SETTING_CHANGE;
        }
        if what.theme_change {
            f |= F_THEME_CHANGE;
        }
        if what.dpi_changed {
            f |= F_DPI_CHANGED;
        }
        FLAGS.fetch_or(f, Ordering::AcqRel);
    }

    /// 显式投递一个事件（生产用别名，见 [`Self::inject_for_test`]）。
    pub fn inject(&self, what: Broadcasts) {
        self.inject_for_test(what);
    }
}

impl Drop for BroadcastSink {
    fn drop(&mut self) {
        // SAFETY: 只销毁自己创建的窗口。
        unsafe {
            if !self.hwnd.is_invalid() {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
            }
        }
    }
}

/// 广播接收窗口的消息过程：只写进程级原子量，不碰任何 Rust 引用。
unsafe extern "system" fn sink_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: 只读全局原子量、只写全局原子量；`DefWindowProcW` 是标准收尾。
    unsafe {
        // 批次 6：`meowody.exe --exit` 发来的退出请求（已注册消息）。只登记进程级
        // 原子量（不碰任何 Rust 引用），并回 `LRESULT(1)` 作为 ACK —— 请求端据此
        // 区分「新版收到」与「旧版 DefWindowProc 回 0」；真正的收尾由会话主循环做。
        let exit_msg = EXIT_REQUEST_MSG.load(Ordering::Acquire);
        if exit_msg != 0 && msg == exit_msg {
            crate::exit_request::note_requested(crate::exit_request::ExitSource::External);
            return LRESULT(1);
        }
        let created = TASKBAR_CREATED.load(Ordering::Relaxed);
        if created != 0 && msg == created {
            FLAGS.fetch_or(F_TASKBAR_CREATED, Ordering::AcqRel);
            return LRESULT(0);
        }
        match msg {
            // 批次 6：系统会话结束（注销 / 关机 / 重启）。
            // `WM_QUERYENDSESSION` 一律允许（返回 TRUE），不在这里登记退出 ——
            // 系统可能随后取消本次结束，此时应继续运行。
            WM_QUERYENDSESSION => return LRESULT(1),
            // 只有 wParam=TRUE（会话结束已确认、马上就要收尾）才登记退出请求，
            // 让主循环尽快走 `Session::shutdown()`（写盘 / 注销热键 / Drop）。
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    crate::exit_request::note_requested(crate::exit_request::ExitSource::SessionEnd);
                }
                return LRESULT(0);
            }
            // 批次 6：显式 `WM_CLOSE`（例如不带 /F 的 taskkill / 外部 CloseMainWindow）。
            // 不直接销毁这个隐藏窗口（窗口归 `BroadcastSink::drop` 管），只登记退出请求，
            // 走与托盘「退出」/ `--exit` 相同的优雅收尾。
            WM_CLOSE => {
                crate::exit_request::note_requested(crate::exit_request::ExitSource::Close);
                return LRESULT(0);
            }
            WM_DISPLAYCHANGE => {
                FLAGS.fetch_or(F_DISPLAY_CHANGE, Ordering::AcqRel);
            }
            WM_SETTINGCHANGE => {
                FLAGS.fetch_or(F_SETTING_CHANGE, Ordering::AcqRel);
            }
            WM_THEMECHANGED => {
                FLAGS.fetch_or(F_THEME_CHANGE, Ordering::AcqRel);
            }
            WM_DPICHANGED => {
                FLAGS.fetch_or(F_DPI_CHANGED, Ordering::AcqRel);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// 广播窗口错误。
#[derive(Debug, Clone)]
pub enum BroadcastError {
    Register(String),
    CreateWindow(String),
}

impl std::fmt::Display for BroadcastError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Register(m) => write!(f, "注册 TaskbarCreated 消息失败：{m}"),
            Self::CreateWindow(m) => write!(f, "创建广播接收窗口失败：{m}"),
        }
    }
}

impl std::error::Error for BroadcastError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// 探针：真广播能不能到？用 `SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE)`
    /// —— 这正是 `setx` 干的事，对系统无副作用（没有程序会因为「环境变量变了」
    /// 而做破坏性动作，最多重读一遍环境）。
    #[test]
    fn real_broadcast_reaches_the_sink() {
        let sink = BroadcastSink::create().expect("创建广播接收窗口");
        // 先清掉可能残留的位（其它测试/启动过程可能已经置过）。
        let _ = sink.take();

        let ok = unsafe {
            windows::Win32::UI::WindowsAndMessaging::SendMessageTimeoutW(
                windows::Win32::UI::WindowsAndMessaging::HWND_BROADCAST,
                WM_SETTINGCHANGE,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(windows::core::w!("Environment").as_ptr() as isize),
                windows::Win32::UI::WindowsAndMessaging::SMTO_ABORTIFHUNG,
                2000,
                None,
            )
        };
        // 返回值是收到的响应数：0 表示没有窗口响应，但**广播本身成功了**
        // （我们自己的 sink 是 `WM_SETTINGCHANGE` 直接返回，不算响应）。
        // 这里只断言调用没有 panic；真正的判据是下面的 `got.setting_change`。
        let _ = ok;

        // 广播是同步投递到同线程的，但要给别的窗口一点时间跑完 wndproc。
        let mut got = Broadcasts::default();
        for _ in 0..20 {
            got = sink.take();
            if got.setting_change {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            got.setting_change,
            "WM_SETTINGCHANGE 广播没到我们自己建的不可见顶层窗口（收到：{}）",
            got.summary()
        );
    }

    #[test]
    fn take_clears_the_flags() {
        let sink = BroadcastSink::create().expect("创建广播接收窗口");
        let _ = sink.take();
        sink.inject_for_test(Broadcasts {
            taskbar_created: true,
            ..Default::default()
        });
        let first = sink.take();
        assert!(first.taskbar_created);
        let second = sink.take();
        assert!(second.is_empty(), "take 之后必须清零，但拿到了 {}", second.summary());
    }

    #[test]
    fn rebuild_and_relayout_classification() {
        // AC-7.1：Explorer 重启 ⇒ 必须重建。
        assert!(
            Broadcasts {
                taskbar_created: true,
                ..Default::default()
            }
            .needs_rebuild()
        );
        // AC-7.3：显示器拓扑变化 ⇒ 必须重建（任务栏可能整条换了）。
        assert!(
            Broadcasts {
                display_change: true,
                ..Default::default()
            }
            .needs_rebuild()
        );
        // AC-7.2：DPI 变化 ⇒ 重排即可，不必销毁窗口。
        assert!(
            Broadcasts {
                setting_change: true,
                ..Default::default()
            }
            .needs_relayout()
        );
        // 分类互不串门。
        assert!(
            !Broadcasts {
                setting_change: true,
                ..Default::default()
            }
            .needs_rebuild()
        );
        assert!(
            !Broadcasts {
                display_change: true,
                ..Default::default()
            }
            .needs_relayout()
        );
    }

    #[test]
    fn summary_is_greppable() {
        let b = Broadcasts {
            taskbar_created: true,
            display_change: true,
            ..Default::default()
        };
        assert_eq!(b.summary(), "TaskbarCreated+DisplayChange");
        assert_eq!(Broadcasts::default().summary(), "<none>");
    }

    #[test]
    fn sink_is_invisible_and_not_message_only() {
        // 关键约束：不能是 HWND_MESSAGE（那样收不到广播），
        // 也不能可见（那样会出现一个空窗口）。
        let sink = BroadcastSink::create().expect("创建广播接收窗口");
        unsafe {
            assert!(
                !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(sink.hwnd()).as_bool(),
                "广播接收窗口必须不可见"
            );
            let ex = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                sink.hwnd(),
                windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
            ) as u32;
            assert!(
                ex & WS_EX_TOOLWINDOW.0 != 0,
                "广播接收窗口必须带 WS_EX_TOOLWINDOW（不进 Alt-Tab）"
            );
        }
    }
}
