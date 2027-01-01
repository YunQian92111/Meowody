// SPDX-License-Identifier: GPL-3.0-only
//! v2.4.0 真透明：Windows.UI.Composition 合成底图（路线 A）+ `SetWindowCompositionAttribute` Accent（路线 B）。
//!
//! # 背景（Windows 11 26H2 实测）
//!
//! - 本机（Win11 26H2 build 26300，150%）`Compositor::CreateHostBackdropBrush` 返回的是**系统已模糊**
//!   的宿主背景（σ≈28px 物理像素 ≈ 19 DIP）。所以路线 A 只有两种真实可用的底图：
//!   - **零模糊透明**（玻璃档）：`SpriteVisual` 用全透明色刷，窗口直接透出后面的桌面（边缘锐利、零延迟）；
//!   - **宿主背景**（磨砂档）：`SpriteVisual` 用 `CreateHostBackdropBrush()` 的 `CompositionBrush`（系统模糊）。
//!     不透明档用 `CompositionColorBrush` 主题实色。档位切换只换画刷，不重建窗口 / WebView2。
//! - 必需的先决条件（缺一个底图就是黑屏 / 错位）：
//!   1. 进程 Per-Monitor V2（否则合成坐标被 DPI 虚拟化，只盖住左上角一块）；
//!   2. 窗口 `WS_EX_NOREDIRECTIONBITMAP`；
//!   3. `DwmSetWindowAttribute(DWMWA_USE_HOSTBACKDROPBRUSH, TRUE)`（不设时宿主背景刷返回全黑）；
//!   4. `CreateDesktopWindowTarget(hwnd, isTopmost=false)`——即使窗口本身是 TOPMOST 也必须传 false；
//!   5. `SpriteVisual::SetSize` = 客户区**物理像素**（该 target 的合成坐标 1 单位 = 1 物理像素）；
//!   6. UI 线程 STA + 当前线程有 `DispatcherQueueController`（`Compositor::new` 需要）。
//!
//! 路线 B（`SetWindowCompositionAttribute` Accent，未文档化，仅作路线 A 不可用时的保底）：
//!   - 磨砂：`ACCENT_ENABLE_ACRYLICBLURBEHIND(4)` + ABGR 浅染色；
//!   - 玻璃：`ACCENT_ENABLE_TRANSPARENTGRADIENT(2)` + 透明渐变（Win10 上为透明，部分 Win11 上可能退化为实色）；
//!   - 不透明：`ACCENT_DISABLED(0)`，实色由窗口类背景刷 / 页面给出。

use std::cell::OnceCell;
use std::ffi::c_void;

use meowody_core::config::SettingsBackdrop;
use windows::System::DispatcherQueueController;
use windows::UI::Color;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{CompositionBrush, Compositor, ContainerVisual, SpriteVisual, Visual};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{BOOL, Interface, PCSTR, w};
use windows_numerics::Vector2;

/// 主题实色（与页面 `--win-bg` 不透明档一致）：深 #1C1C20 / 浅 #F7F7F9。
const THEME_DARK_RGB: (u8, u8, u8) = (0x1C, 0x1C, 0x20);
const THEME_LIGHT_RGB: (u8, u8, u8) = (0xF7, 0xF7, 0xF9);

thread_local! {
    /// 每个 UI 线程只能创建一个 DispatcherQueueController（`DQTYPE_THREAD_CURRENT` 再调会失败）。
    /// v2.4.0：设置窗、右键菜单底板窗、托盘菜单底板窗都在这一个线程上，必须共享同一个控制器。
    static THREAD_DISPATCHER: OnceCell<DispatcherQueueController> = const { OnceCell::new() };
}

/// 当前线程的 DispatcherQueue 控制器。必须比 Compositor 活得久（同线程）。
fn ensure_dispatcher() -> Result<DispatcherQueueController, String> {
    THREAD_DISPATCHER.with(|cell| {
        if let Some(existing) = cell.get() {
            return Ok(existing.clone());
        }
        let created = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_STA,
            })
        }
        .map_err(|e| format!("CreateDispatcherQueueController: {e}"))?;
        let _ = cell.set(created.clone());
        Ok(created)
    })
}

/// 路线 A：Windows.UI.Composition 合成底图。字段保持存活到窗口销毁（Drop 时由 COM 释放）。
pub struct CompositionBackdrop {
    /// 当前线程的 DispatcherQueue 控制器。必须比 Compositor 活得久（同线程）。
    _dispatcher: DispatcherQueueController,
    compositor: Compositor,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    _brush: CompositionBrush,
    sprite: SpriteVisual,
    last_size: (i32, i32),
}

impl CompositionBackdrop {
    /// 在窗口创建后、`ShowWindow` 之前调用（PMv2 进程 + `WS_EX_NOREDIRECTIONBITMAP` 窗口）。
    pub fn attach(hwnd: HWND, mode: SettingsBackdrop, theme_dark: bool) -> Result<Self, String> {
        // 1) 宿主背景刷需要 DWM 属性允许；不设时 CreateHostBackdropBrush 采到全黑。
        let allow: BOOL = BOOL(1);
        if let Err(error) = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                &allow as *const BOOL as *const c_void,
                std::mem::size_of::<BOOL>() as u32,
            )
        } {
            return Err(format!("DWMWA_USE_HOSTBACKDROPBRUSH: {error}"));
        }
        // 2) 当前线程的 DispatcherQueue（Compositor::new 需要；COM STA 已在 show() 里初始化）。
        //    同一线程可能先后挂多个底板（设置窗、菜单底板窗），控制器全局共享。
        let dispatcher = ensure_dispatcher()?;
        // 3) 合成器 + 桌面窗目标。isTopmost 必须 false（见模块文档）。
        let compositor = Compositor::new().map_err(|e| format!("Compositor::new: {e}"))?;
        let interop: ICompositorDesktopInterop = compositor.cast().map_err(|e| format!("cast interop: {e}"))?;
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, false) }
            .map_err(|e| format!("CreateDesktopWindowTarget: {e}"))?;
        let root = compositor
            .CreateContainerVisual()
            .map_err(|e| format!("CreateContainerVisual: {e}"))?;
        let root_visual: Visual = root.cast().map_err(|e| format!("root cast: {e}"))?;
        target.SetRoot(&root_visual).map_err(|e| format!("SetRoot: {e}"))?;
        // 4) 底板 SpriteVisual：尺寸 = 客户区物理像素；画刷按档位。
        let sprite = compositor
            .CreateSpriteVisual()
            .map_err(|e| format!("CreateSpriteVisual: {e}"))?;
        let size = client_size(hwnd).ok_or_else(|| "GetClientRect failed".to_string())?;
        sprite
            .SetSize(Vector2 {
                X: size.0.max(1) as f32,
                Y: size.1.max(1) as f32,
            })
            .map_err(|e| format!("SetSize: {e}"))?;
        let brush = brush_for(&compositor, mode, theme_dark).map_err(|e| format!("create brush: {e}"))?;
        sprite.SetBrush(&brush).map_err(|e| format!("SetBrush: {e}"))?;
        let sprite_visual: Visual = sprite.cast().map_err(|e| format!("sprite cast: {e}"))?;
        root.Children()
            .map_err(|e| format!("Children: {e}"))?
            .InsertAtTop(&sprite_visual)
            .map_err(|e| format!("InsertAtTop: {e}"))?;
        Ok(Self {
            _dispatcher: dispatcher,
            compositor,
            _target: target,
            _root: root,
            _brush: brush,
            sprite,
            last_size: size,
        })
    }

    /// 切档 / 切主题：只换 SpriteVisual 的画刷（不重建窗口 / WebView2）。
    pub fn set_mode(&mut self, mode: SettingsBackdrop, theme_dark: bool) -> bool {
        match brush_for(&self.compositor, mode, theme_dark) {
            Ok(brush) => match self.sprite.SetBrush(&brush) {
                Ok(()) => {
                    self._brush = brush;
                    true
                }
                Err(error) => {
                    tracing::warn!("web_settings composition_set_brush_failed error={error}");
                    false
                }
            },
            Err(error) => {
                tracing::warn!("web_settings composition_brush_failed error={error}");
                false
            }
        }
    }

    /// `WM_SIZE` / `WM_DPICHANGED`：底板尺寸跟随客户区物理像素。
    pub fn resize(&mut self, hwnd: HWND) {
        let Some(size) = client_size(hwnd) else {
            return;
        };
        if size != self.last_size && size.0 > 0 && size.1 > 0 {
            match self.sprite.SetSize(Vector2 {
                X: size.0 as f32,
                Y: size.1 as f32,
            }) {
                Ok(()) => self.last_size = size,
                Err(error) => tracing::warn!("web_settings composition_resize_failed error={error}"),
            }
        }
    }
}

fn client_size(hwnd: HWND) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) }.ok()?;
    Some((rect.right - rect.left, rect.bottom - rect.top))
}

/// 按档位构造底板画刷：
/// - 玻璃：全透明色刷 → 窗口透出未模糊的真实桌面（最通透、最清晰）；
/// - 磨砂：`CreateHostBackdropBrush()` → 系统已模糊的宿主背景（σ≈28px@150%）；
/// - 不透明：主题实色 `CompositionColorBrush`。
fn brush_for(
    compositor: &Compositor,
    mode: SettingsBackdrop,
    theme_dark: bool,
) -> windows::core::Result<CompositionBrush> {
    match mode {
        SettingsBackdrop::Glass => {
            let brush = compositor.CreateColorBrushWithColor(Color { A: 0, R: 0, G: 0, B: 0 })?;
            brush.cast::<CompositionBrush>()
        }
        SettingsBackdrop::Frosted => {
            let brush = compositor.CreateHostBackdropBrush()?;
            brush.cast::<CompositionBrush>()
        }
        SettingsBackdrop::Opaque => {
            let (r, g, b) = if theme_dark { THEME_DARK_RGB } else { THEME_LIGHT_RGB };
            let brush = compositor.CreateColorBrushWithColor(Color {
                A: 0xFF,
                R: r,
                G: g,
                B: b,
            })?;
            brush.cast::<CompositionBrush>()
        }
    }
}

// ---------------------------------------------------------------------------
// 路线 B（保底）：SetWindowCompositionAttribute 的 Accent 策略（未文档化，Win10 1803+ 常用）
// ---------------------------------------------------------------------------

#[repr(C)]
struct AccentPolicy {
    accent_state: i32,
    accent_flags: i32,
    gradient_color: u32,
    animation_id: i32,
}

#[repr(C)]
struct WindowCompositionAttributeData {
    attribute: i32,
    data: *mut c_void,
    size_of_data: usize,
}

const WCA_ACCENT_POLICY: i32 = 19;
const ACCENT_DISABLED: i32 = 0;
const ACCENT_ENABLE_TRANSPARENTGRADIENT: i32 = 2;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: i32 = 4;

/// v2.4.0：动态 `GetProcAddress` 取 `SetWindowCompositionAttribute`，不静态导入 user32，
/// 这样任何没链接 user32 的示例/宿主都能正常构建，未导出时也能优雅返回 false。
type SetWindowCompositionAttributeFn = unsafe extern "system" fn(HWND, *mut WindowCompositionAttributeData) -> i32;

/// 路线 B 的玻璃档（Accent 2）在 Win11 22H2+ 实测是均匀不透明灰蓝，不能当透明保底。
/// Win10 1803+ 仍保留尝试；Win11 上直接跳过，让调用方降到实色并明示。
fn accent_glass_supported(build: Option<u32>) -> bool {
    build.is_none_or(|build| build < 22000)
}

/// 路线 B：通过 Accent 让 DWM 在窗口后面画透明 / 亚克力。
///
/// 返回该档位是否“认为”应用成功；`SetWindowCompositionAttribute` 未导出时返回 false。
pub fn apply_accent(hwnd: HWND, mode: SettingsBackdrop, theme_dark: bool) -> bool {
    if mode == SettingsBackdrop::Glass && !accent_glass_supported(crate::web_settings::os_build_number()) {
        return false;
    }
    // 与 Step 0 探针路线 B 一致：先让 DWM 把客户区当透明框架（透明档 / 亚克力档都需要）。
    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    if let Err(error) = unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) } {
        tracing::warn!("web_settings accent_extend_frame_failed error={error}");
    }
    let Ok(user32) = (unsafe { GetModuleHandleW(w!("user32.dll")) }) else {
        return false;
    };
    let Some(proc) = (unsafe { GetProcAddress(user32, PCSTR(c"SetWindowCompositionAttribute".as_ptr().cast())) })
    else {
        return false;
    };
    let set_window_composition_attribute: SetWindowCompositionAttributeFn = unsafe { std::mem::transmute(proc) };
    let (state, gradient) = match mode {
        SettingsBackdrop::Glass => (ACCENT_ENABLE_TRANSPARENTGRADIENT, 0u32),
        SettingsBackdrop::Frosted => {
            // ABGR（0xAABBGGRR）：浅染色 alpha 0x20。
            let (r, g, b) = if theme_dark {
                (0x18u32, 0x18u32, 0x1Cu32)
            } else {
                (0xF5, 0xF5, 0xF8)
            };
            (
                ACCENT_ENABLE_ACRYLICBLURBEHIND,
                (0x20u32 << 24) | (b << 16) | (g << 8) | r,
            )
        }
        SettingsBackdrop::Opaque => (ACCENT_DISABLED, 0u32),
    };
    let mut policy = AccentPolicy {
        accent_state: state,
        accent_flags: 2, // ACCENT_FLAG_DRAW_ALL
        gradient_color: gradient,
        animation_id: 0,
    };
    let mut data = WindowCompositionAttributeData {
        attribute: WCA_ACCENT_POLICY,
        data: &mut policy as *mut AccentPolicy as *mut c_void,
        size_of_data: std::mem::size_of::<AccentPolicy>(),
    };
    // SAFETY: 窗口存活、结构体按 ABI 布局；函数指针来自 user32 导出，签名与探针一致。
    unsafe { set_window_composition_attribute(hwnd, &mut data) != 0 }
}

#[cfg(test)]
mod tests {
    use super::accent_glass_supported;

    #[test]
    fn v24_accent_glass_is_skipped_on_win11_only() {
        assert!(accent_glass_supported(Some(19045)), "Win10 22H2 仍可尝试 Accent 2");
        assert!(accent_glass_supported(Some(21999)), "Win10 边界仍走路线 B");
        assert!(
            !accent_glass_supported(Some(22000)),
            "Win11 21H2 起玻璃档不再走 Accent 2"
        );
        assert!(!accent_glass_supported(Some(26300)), "本机 Win11 26H2 必须跳过");
        assert!(accent_glass_supported(None), "读不到 build 时保留保守回退尝试");
    }
}
