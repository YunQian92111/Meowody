// SPDX-License-Identifier: GPL-3.0-only
//! 批次 3：让托盘 / 原生菜单跟随 Meowody 的「配色主题」（浅色 / 深色）。
//!
//! Win32 的 `HMENU` 没有公开的暗色 API。Windows 10 1809+ 的 `uxtheme.dll` 导出了两个
//! 未公开的序数：135 `SetPreferredAppMode` 与 136 `FlushMenuThemes`。在弹菜单前调用它们，
//! 系统菜单（托盘右键菜单）就会按暗色绘制。
//!
//! 这两个函数是「尽力而为」：老系统 / 未来版本取不到导出时静默忽略，菜单退回系统默认样式，
//! **不会**影响任何功能。`MEOWODY_MENU_THEME=dark|light` 可覆盖（仅诊断 / 截图用）。

use std::sync::OnceLock;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::core::{PCSTR, w};

/// `PreferredAppMode` 枚举（uxtheme 序数 135 的参数）。
const APPMODE_FORCE_DARK: i32 = 2;
const APPMODE_FORCE_LIGHT: i32 = 3;

type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
type FlushMenuThemesFn = unsafe extern "system" fn();

struct ThemeFns {
    set_preferred_app_mode: SetPreferredAppModeFn,
    flush_menu_themes: FlushMenuThemesFn,
}

/// 取一次 uxtheme 的两个未公开导出；失败后缓存 `None`（以后不再重复加载）。
fn theme_fns() -> Option<&'static ThemeFns> {
    static FNS: OnceLock<Option<ThemeFns>> = OnceLock::new();
    FNS.get_or_init(|| unsafe {
        // 先试已加载的 uxtheme，没有再 LoadLibraryW。
        let module: HMODULE = match GetModuleHandleW(w!("uxtheme.dll")) {
            Ok(m) if !m.0.is_null() => m,
            _ => match LoadLibraryW(w!("uxtheme.dll")) {
                Ok(m) if !m.0.is_null() => m,
                _ => return None,
            },
        };
        let set_raw = GetProcAddress(module, PCSTR(135usize as *const u8))?;
        let flush_raw = GetProcAddress(module, PCSTR(136usize as *const u8))?;
        // SAFETY: 这两个序数在支持的 Windows 上就是上述签名；取不到则上面已经返回 None。
        let set_preferred_app_mode: SetPreferredAppModeFn = std::mem::transmute(set_raw);
        let flush_menu_themes: FlushMenuThemesFn = std::mem::transmute(flush_raw);
        Some(ThemeFns {
            set_preferred_app_mode,
            flush_menu_themes,
        })
    })
    .as_ref()
}

/// 把系统菜单 / 弹出菜单的主题设为深色或浅色（批次 3）。
///
/// `dark=true` → `ForceDark`；`false` → `ForceLight`。调用后立刻 `FlushMenuThemes`，
/// 让已创建的托盘菜单也重新取色。失败时静默返回。
pub fn apply_menu_theme(dark: bool) {
    let Some(fns) = theme_fns() else {
        tracing::debug!("uxtheme 未公开菜单主题导出不可用，菜单保持系统默认样式");
        return;
    };
    // 诊断覆盖（仅截图 / 排查用）。
    let dark = match std::env::var("MEOWODY_MENU_THEME").ok().as_deref() {
        Some("dark") => true,
        Some("light") => false,
        _ => dark,
    };
    let mode = if dark { APPMODE_FORCE_DARK } else { APPMODE_FORCE_LIGHT };
    unsafe {
        let before = (fns.set_preferred_app_mode)(mode);
        (fns.flush_menu_themes)();
        tracing::debug!(before, mode, "已应用原生菜单主题（uxtheme 135/136）");
    }
}

/// 当前是否能用 uxtheme 控制菜单主题（仅测试使用；生产只调 [`apply_menu_theme`]）。
#[cfg(test)]
pub fn menu_theme_available() -> bool {
    theme_fns().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_theme_probe_does_not_panic() {
        // 取不到导出也应安全返回 false，而不是 panic。
        let _ = menu_theme_available();
        // apply 是幂等的；在测试里也调一次，确认不会崩。
        apply_menu_theme(true);
    }
}
