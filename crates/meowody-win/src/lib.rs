// SPDX-License-Identifier: GPL-3.0-only
//! meowody-win —— Win32 平台层。
//!
//! # 范围
//!
//! - [`layered`]：`CreateDIBSection` + `UpdateLayeredWindow`（预乘 BGRA）—— R-1 方案 (a)
//! - [`host`]：host 窗口的创建 / 内嵌 / 定位 / 脱离 / 呈现 / **鼠标事件采集**
//! - [`taskbar`]：任务栏发现、几何、贴边判定、DeviceID（M3）
//! - [`instance`]：单实例互斥体（M3）
//! - [`tray`]：托盘图标与右键菜单（M3）
//! - [`dpi`]：进程级 Per-Monitor V2 感知 + Epx→Px 换算（M8）
//! - [`broadcast`]：`TaskbarCreated` / `WM_DISPLAYCHANGE` 等**广播**的唯一接收者（M8）
//! - [`hotkeys`]：全局快捷键（批次 6；`RegisterHotKey(NULL, ...)` 线程热键，由主线程消息泵截获 `WM_HOTKEY`）
//! - [`exit_request`]：优雅退出请求协议（批次 6；`--exit` / `WM_QUERYENDSESSION` / `WM_ENDSESSION` / `WM_CLOSE`）
//! - [`recovery_choice`]：多任务栏时选哪一条（M8）
//! - [`settings`]：设置窗口与关于窗口（M9，原生控件，非模态）
//! - [`system`]：系统主题查询、版本号、打开文件夹（M9）
//!
//! # 线程约束
//!
//! 本层的所有窗口与 GDI 对象都**只在创建它们的线程上使用**（§8.2 的 main 线程）。
//! 结构体故意不实现 `Send`（含裸指针），编译器会阻止跨线程搬运。
//!
//! host 窗口的鼠标事件经进程级队列 [`host::drain_events`] 交给会话层——
//! `wndproc` 因此**不持有任何 Rust 引用**，只有 `Copy` 的小结构进出，避免别名 UB。

pub mod appicon;
pub mod broadcast;
pub mod composition;
pub mod dpi;
pub mod exit_request;
pub mod glass_menu;
pub mod host;
pub mod hotkeys;
pub mod instance;
pub mod layered;
pub mod memory;
pub(crate) mod menu_common;
pub mod menu_theme;
pub mod occupancy;
pub mod occupancy_uia;
pub mod recovery_choice;
pub mod settings;
pub mod system;
pub mod taskbar;
pub mod taskbar_tools;
pub mod tray;
pub mod tray_menu;
pub mod wait;
pub mod web_settings;

pub use broadcast::{BroadcastError, BroadcastSink, Broadcasts};
pub use dpi::{Awareness, DpiError, current_awareness, enable_per_monitor_v2, epx_to_px, scale_of};
pub use exit_request::{CliCommand, ExitRequestOutcome, ExitSource, ExitState};
pub use host::{HostError, HostEvent, LayeredHost, clear_events, drain_events};
pub use instance::{MUTEX_NAME, SingleInstance, SingleInstanceError};
pub use layered::{LayeredSurface, PresentError};
pub use menu_theme::apply_menu_theme;
pub use settings::{
    MediaSourcesUiMeta, SaveState, SettingsAction, SettingsError, SettingsShared, SettingsUiMeta, SettingsWindow,
    SourceUiCandidate, about_text,
};
pub use system::{
    integrity_level_label, is_dark_theme, is_high_contrast, open_folder, show_fatal_error, show_info,
    system_reduced_motion, system_reduced_transparency, system_uses_light_theme, version_string,
};
pub use taskbar::{Edge, Px, Taskbar, TaskbarGeometry, device_id_of, find_all};
pub use taskbar_tools::{detect_taskbar_tinting_tools, display_names_for_processes, match_taskbar_tinting_tool};
pub use tray::{Tray, TrayAction, TrayError, TrayIconRect};
pub use tray_menu::{TrayMenuAction, TrayMenuHost, TrayMenuModel};
pub use wait::{FrameClock, FrameTimer, RefreshSource, wait_for_work};

use meowody_core::SHORT_EDGE_EPX;

/// 取本层领到的基准值：必须是 `SHORT_EDGE_EPX`，供 `meowody-app` 的
/// `check_layers()` 校验「没有模块自己另写一份 48」。
pub fn self_check_value() -> i32 {
    SHORT_EDGE_EPX
}
