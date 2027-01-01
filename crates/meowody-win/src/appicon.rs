// SPDX-License-Identifier: GPL-3.0-only
//! 从进程可执行文件提取应用图标（抖音 / B站 适配，v0.4.x）。
//!
//! # 要解决什么
//!
//! 抖音 / B站是**视频类**应用：没有歌词、没有进度条，但用户要「暂停 + 频谱」，
//! 且**封面位置显示应用自己的 logo**（用户 2026-12-10 裁决）。
//! SMTC 对它们不给缩略图（`artwork` 为 `None`），所以不能走
//! `Session::sync_cover` 的常规路径 —— 那会显示一个占位音符。
//!
//! # 怎么拿到 logo
//!
//! SMTC 只给 **AUMID**（如 `electron.app.douyin`），不给进程路径。所以：
//!
//! 1. 用 `CreateToolhelp32Snapshot` 枚举进程，按 **exe 文件名**匹配 AUMID 的最后一段；
//! 2. 拿到 PID 后 `QueryFullProcessImageNameW` 取完整路径；
//! 3. `ExtractIconExW` 取大图标 → `GetIconInfo` 拿 `hbmColor` → `GetDIBits` 读成 RGBA。
//!
//! # 为什么先试 `ExtractIconExW` 而不是 `IImageList`
//!
//! 曾有方案建议「首选 `SHGetFileInfo(SHGFI_SYSICONINDEX)` + `IImageList::GetIcon`
//! （系统大图标 48×48），因为 `ExtractIconExW` 的 32×32 放大到 48 会糊」。
//!
//! **但 `IImageList` 拿的是「系统给这个文件类型画的图标」，不是应用自己的 logo** ——
//! 用户要的是「抖音/B站自己的 logo」。`SHGetFileInfo` 对 `.exe` 会返回它注册在系统里的
//! 默认图标，那通常**就是** exe 的第一个图标资源，但它是系统图标缓存里可能已被
//! 重新渲染过的那一份；`ExtractIconExW` 直接从 exe 资源里取，语义上更接近
//! 「应用自己的 logo」。
//!
//! 所以本模块**先用 `ExtractIconExW`**（拿大图标 `niconindex = 0`），并且**如实暴露
//! 拿到的原始尺寸** —— 调用方按封面边长缩放时若发现源图偏小（32×32），可以退到
//! `IImageList`。**糊不糊必须真机看过才算数**，这条留给真机阶段。
//!
//! # 为什么不缓存
//!
//! 一次提取约几毫秒到几十毫秒（要打开 exe 读资源）。但它**只在换应用时**发生
//! （`source_app_id` 变了才重提），不是每帧 —— 与 `sync_cover` 的指纹策略一致。
//! 调用方自己记 key，本模块不持有任何状态。

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GetDIBits, GetObjectW, HBITMAP, HDC,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::PCWSTR;

/// 提取出来的一张图标（RGBA8，**直通、非预乘**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedIcon {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// RGBA8，长度 = `width * height * 4`。
    pub rgba: Vec<u8>,
}

impl ExtractedIcon {
    /// 字节长度与宽高是否自洽（调用方上传 GPU 前必须查）。
    pub fn is_consistent(&self) -> bool {
        self.rgba.len() == (self.width as usize) * (self.height as usize) * 4
    }
}

/// 从 AUMID 猜出可能的 exe 文件名（**不含扩展名**，小写）。
///
/// AUMID 形如 `electron.app.douyin` / `cloudmusic.exe` / `com.tencent.qqmusic`。
/// SMTC 不给进程路径，所以只能按名字匹配 —— 命不中就返回 `None`，
/// 调用方退回占位图（**不许猜路径**）。
///
/// # 规则
///
/// 取最后一段（按 `.` 切），去掉 `.exe` 后缀。
/// `electron.app.douyin` ⇒ `douyin`；`cloudmusic.exe` ⇒ `cloudmusic`；
/// `com.tencent.qqmusic` ⇒ `qqmusic`。
///
/// # 为什么只取最后一段
///
/// AUMID 的前缀是打包框架（`electron.app` / `com.tencent`），不是可执行文件名。
/// 取整串去匹配进程名必然命不中。
pub fn exe_stem_from_aumid(aumid: &str) -> Option<String> {
    let trimmed = aumid.trim();
    if trimmed.is_empty() {
        return None;
    }
    // **先剥 `.exe` 再取最后一段**。反过来会错：`cloudmusic.exe` 按 `.` 切完
    // 最后一段是 `exe`，把扩展名当成了进程名（写第一版时就是这样，被
    // `aumid_last_segment_is_the_exe_stem` 抓到）。
    let without_ext = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed);
    let last = without_ext.rsplit('.').next()?;
    let stem = last.to_ascii_lowercase();
    // 只有扩展名的退化输入（`.exe` / `.`）切完是空串 —— 不能拿空 stem 去匹配所有进程。
    if stem.is_empty() { None } else { Some(stem) }
}

/// 枚举当前所有进程，返回 `pid -> exe 完整路径` 里**名字匹配 `stem`** 的那些。
///
/// 匹配是「exe 文件名（不含扩展名、小写）**包含** `stem`」，因为：
/// - 抖音的 exe 可能是 `douyin.exe` / `douyin_launcher.exe`；
/// - B站是 `哔哩哔哩.exe`（中文名，AUMID 却是 `bilibili`）—— 这条**命不中**，
///   只能靠 AUMID 里的其它片段，**真机阶段必须确认**。
///
/// 返回**全部**命中者（不只第一个）：同名多进程时调用方自己挑。
pub fn find_processes_by_stem(stem: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    // SAFETY: ToolHelp 快照的标准用法；快照句柄在函数末尾关闭。
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let name = wide_to_string(&entry.szExeFile);
            let name_stem = name
                .rsplit_once('.')
                .map(|(s, _)| s)
                .unwrap_or(&name)
                .to_ascii_lowercase();
            if !name_stem.is_empty()
                && name_stem.contains(stem)
                && let Some(path) = process_image_path(entry.th32ProcessID)
            {
                out.push((entry.th32ProcessID, path));
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    out
}

/// 取进程的完整可执行文件路径（`QueryFullProcessImageNameW`）。
///
/// 权限不够（别的用户 / 系统进程）时返回 `None` —— **不报错**，
/// 调用方退回占位图即可。
pub fn process_image_path(pid: u32) -> Option<String> {
    // SAFETY: 句柄在作用域末尾关闭；缓冲区长度按返回的所需长度分配。
    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            Default::default(),
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        if ok.is_err() || len == 0 {
            return None;
        }
        buf.truncate(len as usize);
        Some(String::from_utf16_lossy(&buf))
    }
}

/// 从一个 exe 路径提取它的第一个大图标。
///
/// 返回 `None` 的三种情况（**都是正常的**，调用方退回占位图）：
/// 1. 该 exe 没有图标资源；
/// 2. `GetIconInfo` / `GetDIBits` 失败（权限、句柄失效）；
/// 3. 图标是**纯掩码**图标（`hbmColor` 为空，只有 1 位 `hbmMask`）——
///    这种图标没有彩色位图，直接读会拿到全 0。
///
/// # 尺寸
///
/// **如实返回图标资源的原始尺寸**，不做任何缩放。调用方（`meowody-media::artwork`
/// 的解码路径）按封面边长缩放 —— 若源图比封面小，放大会糊，
/// **这一点必须真机确认**（即上面提到的放大糊风险）。
pub fn extract_icon_from_exe(path: &str) -> Option<ExtractedIcon> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: 下面每个句柄都在作用域内释放；DIB 缓冲区由 `GetDIBits` 填充。
    unsafe {
        let mut large: HICON = HICON::default();
        let mut small: HICON = HICON::default();
        let count = ExtractIconExW(PCWSTR(wide.as_ptr()), 0, Some(&mut large), Some(&mut small), 1);
        if count == 0 || large.is_invalid() {
            if !small.is_invalid() {
                let _ = DestroyIcon(small);
            }
            return None;
        }
        // 小图标用不上，一并释放。
        if !small.is_invalid() {
            let _ = DestroyIcon(small);
        }

        let mut info = ICONINFO::default();
        if GetIconInfo(large, &mut info).is_err() {
            let _ = DestroyIcon(large);
            return None;
        }
        // `GetIconInfo` 成功时 `hbmMask` / `hbmColor` 都由调用方负责释放。
        let hbm_mask = info.hbmMask;
        let hbm_color = info.hbmColor;
        let _ = DestroyIcon(large);

        if hbm_color.is_invalid() {
            // 纯掩码图标：没有彩色位图可读。
            if !hbm_mask.is_invalid() {
                let _ = DeleteObject(hbm_mask.into());
            }
            return None;
        }

        let result = read_bitmap_rgba(hbm_color);

        let _ = DeleteObject(hbm_color.into());
        if !hbm_mask.is_invalid() {
            let _ = DeleteObject(hbm_mask.into());
        }
        result
    }
}

/// 把一个 `HBITMAP` 的彩色位读成 RGBA8（直通 alpha）。
///
/// `GetDIBits` 给的是 **BGRA 且自下而上**，这里翻转成自上而下并换通道。
/// alpha 由图标资源自带（32 位图标有 alpha 通道）。
///
/// # SAFETY
///
/// `hbm` 必须是有效的彩色位图句柄，且调用方负责它的生命周期。
unsafe fn read_bitmap_rgba(hbm: HBITMAP) -> Option<ExtractedIcon> {
    unsafe {
        let mut bmp = BITMAP::default();
        // `GetObjectW` 返回写入的字节数；0 表示失败。
        let written = GetObjectW(
            hbm.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut BITMAP as *mut core::ffi::c_void),
        );
        if written == 0 {
            return None;
        }
        let (w, h) = (bmp.bmWidth, bmp.bmHeight.abs());
        if w <= 0 || h <= 0 {
            return None;
        }
        let (w, h) = (w as u32, h as u32);

        let dc: HDC = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                // 负高度 = 自上而下（DIB 的 top-down）。`GetDIBits` 会按这个方向填。
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            dc,
            hbm,
            0,
            h,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(dc);

        if lines == 0 {
            return None;
        }

        // BGRA → RGBA（原地换通道）。
        for px in buf.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }

        Some(ExtractedIcon {
            width: w,
            height: h,
            rgba: buf,
        })
    }
}

/// 按 AUMID 找进程并提取图标 —— 给上层用的**唯一**入口。
///
/// 命不中进程 / 提取失败一律返回 `None`（**不 panic、不猜路径**），
/// 调用方退回占位图。
pub fn icon_for_aumid(aumid: &str) -> Option<ExtractedIcon> {
    let stem = exe_stem_from_aumid(aumid)?;
    let candidates = find_processes_by_stem(&stem);
    // 多个同名进程时逐个试，第一个能提出图标的就算。
    for (_pid, path) in candidates {
        if let Some(icon) = extract_icon_from_exe(&path) {
            return Some(icon);
        }
    }
    None
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AUMID 的最后一段才是 exe 名 —— 前缀是打包框架。
    #[test]
    fn aumid_last_segment_is_the_exe_stem() {
        assert_eq!(exe_stem_from_aumid("electron.app.douyin").as_deref(), Some("douyin"));
        assert_eq!(exe_stem_from_aumid("cloudmusic.exe").as_deref(), Some("cloudmusic"));
        assert_eq!(exe_stem_from_aumid("com.tencent.qqmusic").as_deref(), Some("qqmusic"));
        assert_eq!(exe_stem_from_aumid("bilibili").as_deref(), Some("bilibili"));
        // 大小写不敏感
        assert_eq!(exe_stem_from_aumid("Electron.App.DouYin").as_deref(), Some("douyin"));
    }

    /// 空串 / 只有点 / 只有扩展名 ⇒ `None`（不许返回空 stem 去匹配所有进程）。
    #[test]
    fn degenerate_aumid_yields_none() {
        assert_eq!(exe_stem_from_aumid(""), None);
        assert_eq!(exe_stem_from_aumid("   "), None);
        assert_eq!(exe_stem_from_aumid("."), None);
        assert_eq!(exe_stem_from_aumid(".exe"), None);
    }

    /// 不存在的 AUMID 必须安全返回 `None`，不 panic。
    ///
    /// 这条挡住「拿一个不可能存在的 stem 去枚举全部进程」——
    /// 真机上枚举一定能跑完，但**必须证明它不会因为空结果而崩**。
    #[test]
    fn unknown_aumid_returns_none_without_panicking() {
        assert!(
            icon_for_aumid("this.aumid.does.not.exist.zzzqqq12345").is_none(),
            "不存在的应用必须返回 None，调用方退回占位图"
        );
    }

    /// 宽高与字节数必须自洽 —— 调用方上传 GPU 前会查这一条。
    #[test]
    fn extracted_icon_consistency_is_checked() {
        let good = ExtractedIcon {
            width: 2,
            height: 2,
            rgba: vec![0u8; 16],
        };
        assert!(good.is_consistent());

        let bad = ExtractedIcon {
            width: 2,
            height: 2,
            rgba: vec![0u8; 15],
        };
        assert!(!bad.is_consistent(), "字节数对不上宽高必须判不自洽");
    }

    /// 从一个**一定存在**的 exe 提取图标：至少不 panic，且产物自洽。
    ///
    /// 用 `C:\Windows\System32\notepad.exe`（Win11 也有图标资源）。
    /// 若这台机器上它没有图标，`None` 也是允许的 —— 所以只断言「不 panic + 自洽」。
    #[test]
    fn extracting_a_real_exe_is_consistent() {
        let Some(icon) = extract_icon_from_exe(r"C:\Windows\System32\notepad.exe") else {
            return; // 该 exe 无图标资源：合法结果
        };
        assert!(icon.is_consistent(), "提取出的图标必须自洽");
        assert!(icon.width > 0 && icon.height > 0, "尺寸必须为正");
    }
}
