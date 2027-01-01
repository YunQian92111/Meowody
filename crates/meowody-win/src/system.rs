// SPDX-License-Identifier: GPL-3.0-only
//! 系统级查询与小动作：主题、版本、打开文件夹。
//!
//! # 为什么单独一个模块
//!
//! 这三个函数都属于「问系统一句话」或「让系统做一件事」，不持有任何窗口、
//! 不参与消息循环，也不该和 `host` / `tray` / `settings` 混在一起。

use std::path::Path;

/// 系统「应用」是否为浅色主题（`None` = 注册表读不到）。
///
/// 读的是 `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`
/// 下的 `AppsUseLightTheme`。这是系统设置里「选择默认应用模式」写的那一项，
/// 与任务栏底色一致。
///
/// 注意：`AppsUseLightTheme` 管的是应用窗口，`SystemUsesLightTheme` 管的是
/// 任务栏 / 开始菜单本身；两者可以不同（例如「应用浅色 + 任务栏深色」）。
/// 我们的媒体条画在任务栏上，所以代码读的是 `SystemUsesLightTheme`（P2-23）。
pub fn system_uses_light_theme() -> Option<bool> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::w;
    // SAFETY: 注册表 API 的标准用法；句柄在作用域末尾强制关闭。
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            Some(0),
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return None;
        }
        let mut kind = REG_DWORD;
        let mut data: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            key,
            w!("SystemUsesLightTheme"),
            None,
            Some(&mut kind),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        if ok.is_err() || kind != REG_DWORD {
            return None;
        }
        Some(data != 0)
    }
}

/// 是否该用深色主题（读不到时按深色——深色任务栏是 Windows 11 默认）。
pub fn is_dark_theme() -> bool {
    !system_uses_light_theme().unwrap_or(false)
}

/// 把 `SPI_GETCLIENTAREAANIMATION` 读回的 Win32 BOOL 转成「减少动效」。
///
/// 动画开（enabled != 0）⇒ 未要求减少（false）；动画关 ⇒ 要求减少（true）。
/// 抽成纯函数是为了可证伪（Win32 调用本身没法注入失败）。
fn reduced_motion_from_animation_enabled(enabled: i32) -> bool {
    enabled == 0
}

/// 系统是否要求「减少动效」（读不到时按 false）。
///
/// 判定源：Win32 `SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &BOOL, 0)`，
/// 对应「设置 → 辅助功能 → 视觉效果 → 动画效果」开关。关掉时返回 FALSE。
/// 这是「减少动效」在 Windows 上最接近的单一开关（等价于 UWP 的
/// `UISettings.AnimationsEnabled`）；`motion_tier_for` 用它把动效降到 Reduced。
pub fn system_reduced_motion() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW};
    // SAFETY: 标准 SystemParametersInfoW 用法，pvParam 指向一个合法的 BOOL 槽
    // （Win32 BOOL 是 i32）。uiParam=0、fWinIni=0：只查询不修改系统设置。
    unsafe {
        let mut enabled: i32 = 0;
        let ok = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut enabled as *mut _ as *mut std::ffi::c_void),
            windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        // 读不到时按「未要求减少」（false），与 is_high_contrast 的兜底一致。
        if ok.is_err() {
            return false;
        }
        reduced_motion_from_animation_enabled(enabled)
    }
}

/// 解析 HighContrast `Flags` 文本，判断是否开启高对比度。
///
/// Windows 把 `HKCU\Control Panel\Accessibility\HighContrast` 的 `Flags` 存成
/// 十进制串（`"0"` 关 / `"127"` 开），也见过 `"0x..."` 形式。bit 0
/// （`HCF_HIGHCONTRASTON = 0x1`）置位即开启。解析失败（非数字）按未开启。
///
/// 抽成纯函数是为了可证伪（[`is_high_contrast`] 只读真实注册表，没法做失败注入）。
fn high_contrast_flags_on(text: &str) -> bool {
    let text = text.trim().trim_end_matches('\0');
    let flags = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).unwrap_or(0)
    } else {
        text.parse::<u32>().unwrap_or(0)
    };
    flags & 0x1 != 0
}

/// 系统是否开启「高对比度模式」（读不到时按未开启）。
///
/// # 为什么必须单独判定（P1-10）
///
/// [`is_dark_theme`] 只读 `SystemUsesLightTheme`，**完全不覆盖高对比度**：
/// 高对比度下系统可能对任务栏强制黑底白字（或白底黑字），主题枚举与真实底色
/// 脱节。动效与颜色兜底在 HighContrast 下要额外降级（至少 Reduced、不做颜色过渡），
/// 因此必须有独立判定源。
///
/// # 判定源
///
/// 读 `HKCU\Control Panel\Accessibility\HighContrast` 的 `Flags`（REG_SZ，十六进制
/// 文本如 `"127"`）：bit 0（HCF_HIGHCONTRASTON = 0x1）置位即开启。
/// 与 [`system_uses_light_theme`] 同风格——读不到返回 `None`，由本函数兜底为 false。
pub fn is_high_contrast() -> bool {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::w;
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Accessibility\\HighContrast"),
            Some(0),
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        // Flags 是 REG_SZ（文本），典型值 "0"（关）/"127"（开，含 bit0）。
        let mut buf = [0u16; 32];
        let mut kind = REG_SZ;
        let mut size = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            key,
            w!("Flags"),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        if ok.is_err() || kind != REG_SZ {
            return false;
        }
        // REG_SZ 数据是宽字符文本；`size` 是读回的字节数（含结尾 NUL）。
        let count = (size / 2).min(buf.len() as u32) as usize;
        let text = String::from_utf16_lossy(&buf[..count]);
        high_contrast_flags_on(&text)
    }
}

/// 把注册表 `EnableTransparency`（DWORD）转成「减少透明度」。
///
/// 0 = 用户在「设置 → 个性化 → 颜色 → 透明效果」关掉了透明 → 要求减少（true）；
/// 非零 = 开着 → 未要求减少（false）。抽成纯函数以便做失败注入测试。
fn reduced_transparency_from_enable_transparency(enabled: i32) -> bool {
    enabled == 0
}

/// 系统是否要求「减少透明度」（读不到时按 false，即不减少）。
///
/// 判定源：`HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced`
/// 的 `EnableTransparency`（REG_DWORD）。与 `glass_menu` 的 `transparency_enabled`
/// 读同一个值（那边是「透明开着吗」，这里是它的反义）。
/// 批次 6 用它把静水护罩的 α ×1.8（`.18→.33 / .25→.42`，`MEDIA_BAR_SPEC` §6.3）。
pub fn system_reduced_transparency() -> bool {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::w;
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced"),
            Some(0),
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            // 读不到 → 按「未要求减少」。
            return false;
        }
        let mut kind = REG_VALUE_TYPE::default();
        let mut data: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let res = RegQueryValueExW(
            key,
            w!("EnableTransparency"),
            None,
            Some(&mut kind),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        if res.is_err() || kind != REG_DWORD {
            return false;
        }
        reduced_transparency_from_enable_transparency(data as i32)
    }
}

/// 用资源管理器打开一个文件夹。
///
/// 用 `ShellExecuteW` 的 `open` 动词，而不是 `explorer.exe <路径>`：
/// 前者由 shell 决定用什么打开（资源管理器、第三方文件管理器都能接）。
pub fn open_folder(path: &Path) -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::HSTRING;

    if !path.is_dir() {
        return Err(format!("不是文件夹或不存在：{}", path.display()));
    }
    let op = HSTRING::from("open");
    let file = HSTRING::from(path.as_os_str().to_string_lossy().as_ref());
    // SAFETY: 四个字符串都在本调用期间存活；SW_SHOWNORMAL 是枚举值。
    let r = unsafe {
        ShellExecuteW(
            None,
            &op,
            &file,
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW 的返回值 > 32 才算成功（Win32 文档的老式约定）。
    let code = r.0 as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW 返回 {code}（≤32 表示失败）"))
    }
}

/// 弹一个模态错误框，把启动/运行失败的原因送到用户眼前。
///
/// # 为什么需要它
///
/// 主程序是 **GUI 子系统**（`#![windows_subsystem = "windows"]`），双击时**没有**
/// 控制台，`eprintln!` 的输出无处可去——用户只看到「闪一下、什么都没打开」，
/// 真正的失败原因（如 `SetParent 之后 IsChild 仍为 false`）完全消失。
/// 只有 MessageBox 能把原因直接交给用户，这是双击场景下唯一可靠的报错通道。
pub fn show_fatal_error(title: &str, message: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::HSTRING;

    // SAFETY: 两个 HSTRING 都活到本次调用结束；hwnd 传 `None`（桌面）。
    unsafe {
        let title_h = HSTRING::from(title);
        let msg_h = HSTRING::from(message);
        let _ = MessageBoxW(None, &msg_h, &title_h, MB_OK | MB_ICONERROR);
    }
}

/// 弹一个模态信息框，用于一次性的背景共存提示（批次 5）。
///
/// 与 [`show_fatal_error`] 同一条通道：同样的 `HSTRING` 宽字符转换、
/// `MessageBoxW` + 单个「确定」按钮（`MB_OK`），只是图标换成信息图标
/// （`MB_ICONINFORMATION`），返回值直接忽略。
///
/// **只在 UI 线程调用**（与 `show_fatal_error` 一致，`MessageBoxW` 是模态的，会阻塞到
/// 用户点「确定」）。「只提示一次」由调用方负责——会话层看配置里的一次性提示标记，
/// 在启动时或首次切到磨砂背景时最多弹一次。
pub fn show_info(title: &str, message: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
    use windows::core::HSTRING;

    // SAFETY: 两个 HSTRING 都活到本次调用结束；hwnd 传 `None`（桌面）。
    unsafe {
        let title_h = HSTRING::from(title);
        let msg_h = HSTRING::from(message);
        let _ = MessageBoxW(None, &msg_h, &title_h, MB_OK | MB_ICONINFORMATION);
    }
}

/// 当前进程完整性级别标签。
///
/// 用 `GetTokenInformation(TokenIntegrityLevel)` 读回 `TOKEN_MANDATORY_LABEL`，
/// 取 SID 的第一个 subauthority 映射成人类可读级别。
///
/// 返回 `Some("Low" | "Medium" | "High" | "System")`，读不到返回 `None`。
///
/// # 用途
///
/// 从带 Low 完整性标签的目录启动时，
/// UIPI 会拦截 LOW→MEDIUM 的窗口操作，`SetParent` 之后 `IsChild` 仍为 false，
/// 程序无法内嵌任务栏。主程序失败提示据此引导用户把程序放到用户目录。
pub fn integrity_level_label() -> Option<&'static str> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, SID, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: 标准 token 查询；句柄在本作用域内关闭，缓冲区是合法的
    // TOKEN_MANDATORY_LABEL（结构体大小即查询长度），无悬垂引用。
    unsafe {
        let mut token: HANDLE = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        // GetTokenInformation 把 SID 内联写进同一块缓冲区：`Label.Sid` 只是指向
        // 缓冲区内部某个偏移的指针。只给 `size_of::<TOKEN_MANDATORY_LABEL>()`（16 字节）
        // 装不下完整 SID（12 + 4×N 字节），查询必然因缓冲区不足而失败，
        // 本函数就永远返回 None —— 这正是低完整性提示始终不出现的原因。
        // 256 字节足够放下任何 integrity SID，并让返回的指针对齐到 4 字节。
        let mut buf = [0u64; 32];
        let mut returned: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            (buf.len() * core::mem::size_of::<u64>()) as u32,
            &mut returned,
        );
        let _ = CloseHandle(token);
        if ok.is_err() {
            return None;
        }
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid_ptr = label.Label.Sid.0 as *const SID;
        if sid_ptr.is_null() {
            return None;
        }
        // SAFETY: 令牌完整性级别查询成功时，`TOKEN_MANDATORY_LABEL.Sid` 指向
        // 系统在查询期间填写的合法 SID；本函数不再持有 token，但查询已结束，
        // 读取 SID 的 subauthority 字段是安全的。
        let sub = (*sid_ptr).SubAuthority[0];
        Some(match sub {
            0x0000_1000 => "Low",
            0x0000_2000 => "Medium",
            0x0000_4000 => "High",
            0x0001_0000 => "System",
            _ => "Unknown",
        })
    }
}

/// 版本字符串（写进关于页与诊断）。
pub fn version_string() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_theme_query_does_not_panic() {
        // 这台机器上一定有值，但没有也不许 panic —— 只要求两条路都能返回。
        let _ = system_uses_light_theme();
        let dark = is_dark_theme();
        assert!(dark || !dark, "只要求不 panic");
    }

    #[test]
    fn high_contrast_query_does_not_panic() {
        // 注册表读不到也要返回 false，不许 panic。
        let hc = is_high_contrast();
        assert!(hc || !hc, "只要求不 panic");
    }

    #[test]
    fn reduced_motion_query_does_not_panic() {
        // SystemParametersInfoW 读不到也要返回 false，不许 panic。
        let rm = system_reduced_motion();
        assert!(rm || !rm, "只要求不 panic");
    }

    #[test]
    fn reduced_motion_from_animation_enabled_inverts_correctly() {
        // 动画开 ⇒ 未要求减少；动画关 ⇒ 要求减少。
        assert!(!reduced_motion_from_animation_enabled(1));
        assert!(!reduced_motion_from_animation_enabled(-7)); // 非零即真
        assert!(reduced_motion_from_animation_enabled(0));
    }

    /// `high_contrast_flags_on` 的纯函数语义（P1-10 判定源的可证伪部分）。
    ///
    /// 读真实注册表的 `is_high_contrast` 没法做失败注入，所以把解析逻辑抽出来，
    /// 用单元测试钉住位判定：bit0 置位 ⇒ true，其余 ⇒ false。
    #[test]
    fn high_contrast_flags_parses_bit0() {
        // 0（关）、0x0（关）、空串、非数字 ⇒ 都不开。
        assert!(!high_contrast_flags_on("0"));
        assert!(!high_contrast_flags_on("0x0"));
        assert!(!high_contrast_flags_on(""));
        assert!(!high_contrast_flags_on("abc"));
        // bit0 置位即开（十进制 / 十六进制 / 带 0x 前缀 / 带尾随空格）。
        assert!(high_contrast_flags_on("1"));
        assert!(high_contrast_flags_on("127"));
        assert!(high_contrast_flags_on("0x1"));
        assert!(high_contrast_flags_on("0xFF"));
        assert!(high_contrast_flags_on(" 3 "));
        // 只读 bit0：0x2（bit1 置位、bit0 清）仍判关。
        assert!(!high_contrast_flags_on("0x2"));
        assert!(!high_contrast_flags_on("2"));
    }

    #[test]
    fn reduced_transparency_from_enable_transparency_inverts_correctly() {
        // 0 = 透明效果关 → 要求减少透明度（true）；非零（含任意非零值）→ false。
        assert!(reduced_transparency_from_enable_transparency(0));
        assert!(!reduced_transparency_from_enable_transparency(1));
        assert!(!reduced_transparency_from_enable_transparency(-7));
        // 读真实注册表的 `system_reduced_transparency` 只验证不 panic。
        let _ = system_reduced_transparency();
    }

    #[test]
    fn open_folder_rejects_missing_path() {
        // 不真打开窗口：只验证「路径不存在时直接报错，不会去调 shell」。
        let e = open_folder(Path::new("Z:\\绝对不存在的目录\\meowody"));
        assert!(e.is_err(), "不存在的路径必须返回 Err");
        let msg = e.unwrap_err();
        assert!(msg.contains("不是文件夹"), "错误信息要说清楚：{msg}");
    }

    #[test]
    fn version_string_is_not_empty() {
        let v = version_string();
        assert!(!v.is_empty());
        assert!(v.split('.').count() >= 2, "版本号至少两段：{v}");
    }

    #[test]
    fn integrity_level_label_does_not_panic() {
        // 读不到返回 None，读到返回已知标签之一——无论如何都不许 panic。
        let label = integrity_level_label();
        if let Some(l) = label {
            assert!(
                matches!(l, "Low" | "Medium" | "High" | "System" | "Unknown"),
                "未知的完整性级别标签：{l}"
            );
        }
    }
}
