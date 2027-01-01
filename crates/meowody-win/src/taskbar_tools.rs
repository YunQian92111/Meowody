// SPDX-License-Identifier: GPL-3.0-only
//! 检测其它任务栏染色 / 定制工具（批次 5，共存提示用）。
//!
//! # 要解决什么
//!
//! 批次 5 的磨砂背景是**我们自己画在任务栏上的一层**。如果用户同时开着 TranslucentTB、
//! StartAllBack、ExplorerPatcher、Windhawk 这类同样会改任务栏外观的工具，两边可能互相
//! 覆盖或叠色，观感异常却很难排查。所以会话层在启动时（或首次切到磨砂时）探测一次，
//! 命中就弹**一次**信息提示（由配置里的一次性提示标记控制）——只告知、不阻止。
//!
//! # 怎么检测
//!
//! 只枚举**当前进程列表**（ToolHelp32 `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)`），
//! 按可执行文件名（剥掉 `.exe`、转小写）**精确匹配**已知工具表。
//!
//! - 不查注册表 / 服务 / 安装目录：卸载残留会误报，而且慢；进程在跑才说明它真的可能
//!   正在与我们同时改任务栏。
//! - 精确匹配 stem 而不是 `contains`：`transparent.exe` 不该被当成 TranslucentTB；
//!   `appicon::find_processes_by_stem` 的包含匹配是为 AUMID 猜进程服务的，这里不复用。
//! - 只枚举一次：`detect_taskbar_tinting_tools` 只建一个快照，把进程名交给纯函数
//!   [`display_names_for_processes`] 映射 + 排序 + 去重。
//!
//! # 结果
//!
//! 返回的是**给用户看的显示名**（如 `"TranslucentTB"`），不是进程名——提示文案直接
//! 把它们列出来即可。同一工具的多个进程（如 `StartIsBack.exe` 与 `StartIsBack64.exe`
//! 同时在跑）只出现一次。快照失败返回空 `Vec`，绝不 panic——探测只是「顺手提示」，
//! 失败不能影响启动。

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

/// 已知任务栏染色 / 定制工具表：`(exe stem（小写、不含 .exe）, 给用户看的显示名)`。
///
/// 同一工具可能有多个进程名：StartIsBack 分 32/64 位两个 exe，ExplorerPatcher 的安装器
/// 叫 `ep_setup`。它们分别列出、映射到同一个显示名，由 [`display_names_for_processes`]
/// 按显示名去重。
///
/// 最后三项是在既定表之外补的几个同类知名工具（同样会接管任务栏外观）：
/// `Taskbar11`、`Start11`，以及 7+ Taskbar Tweaker 的**真实**进程名
/// `7+ Taskbar Tweaker.exe`（既定表里的 `taskbartweaker` 是简化 stem，真实 exe 带
/// `7+ ` 前缀和空格，只留简化名会漏检；两个都映射到 `"Taskbar Tweaker"`）。
const KNOWN_TASKBAR_TINTING_TOOLS: &[(&str, &str)] = &[
    ("translucenttb", "TranslucentTB"),
    ("startallback", "StartAllBack"),
    ("startisback", "StartIsBack"),
    ("startisback64", "StartIsBack"),
    ("explorerpatcher", "ExplorerPatcher"),
    ("ep_setup", "ExplorerPatcher"),
    ("windhawk", "Windhawk"),
    ("taskbarx", "TaskbarX"),
    ("roundedtb", "RoundedTB"),
    ("taskbartweaker", "Taskbar Tweaker"),
    ("7+ taskbar tweaker", "Taskbar Tweaker"),
    ("taskbar11", "Taskbar11"),
    ("start11", "Start11"),
];

/// 从进程名 / 路径里取出小写 stem；空串或只有扩展名时返回 `None`。
///
/// 兼容调用方可能传来的各种形态：`TranslucentTB.exe`、`C:\...\TranslucentTB.exe`、
/// `C:/.../TranslucentTB.EXE`、带引号的命令行风格路径、不带扩展名的裸 stem。
/// 只剥 `.exe` 后缀（大小写不敏感），其它后缀原样保留（`translucenttb.bak` 不命中）。
fn process_stem(process_name: &str) -> Option<String> {
    // 进程名可能带引号（命令行风格）或首尾空白。
    let trimmed = process_name.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return None;
    }
    // 同时认 `\` 与 `/`：调用方可能传完整路径，也可能只传文件名。
    let file_name = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    if file_name.is_empty() {
        return None;
    }
    // 逐字节比较末 4 字节是否 `.exe`（大小写不敏感）。只有确认是 ASCII `.exe` 才切片，
    // 所以 `file_name.len() - 4` 必定是字符边界——中文 / 多字节进程名不会切到半个字符。
    let bytes = file_name.as_bytes();
    let stem = if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &file_name[..file_name.len() - 4]
    } else {
        file_name
    };
    let stem = stem.trim().to_ascii_lowercase();
    if stem.is_empty() { None } else { Some(stem) }
}

/// 已知工具表里按 stem 精确查显示名（表是 `&[(&str, &str)]`，线性扫十几项足够）。
fn display_name_for_stem(stem: &str) -> Option<&'static str> {
    KNOWN_TASKBAR_TINTING_TOOLS
        .iter()
        .find_map(|&(known, display)| (known == stem).then_some(display))
}

/// 判断一个进程名是否属于已知任务栏染色 / 定制工具；命中返回给用户看的显示名。
///
/// 纯函数（不碰系统），便于单测。入参可以是裸进程名或完整路径，大小写、`.exe` 后缀
/// 都可带可不带；**精确匹配 stem**：`explorer.exe`、`meowody.exe`、`transparent.exe`、
/// `TranslucentTB_old.exe` 一律 `None`。
pub fn match_taskbar_tinting_tool(process_name: &str) -> Option<&'static str> {
    display_name_for_stem(&process_stem(process_name)?)
}

/// [`match_taskbar_tinting_tool`] 的别名：进程名 → 显示名（仅测试使用的断言名）。
#[cfg(test)]
pub fn tool_display_name_for_process(process_name: &str) -> Option<&'static str> {
    match_taskbar_tinting_tool(process_name)
}

/// 把一组进程名映射成**按显示名字典序排好、去重**的列表。
///
/// 纯函数（不碰系统），便于单测。同一工具的多个进程名只保留一个显示名
/// （`StartIsBack.exe` + `StartIsBack64.exe` ⇒ 一个 `"StartIsBack"`）；未命中的进程
/// 忽略。排序让提示文案与测试都稳定。
pub fn display_names_for_processes(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = names
        .into_iter()
        .filter_map(|name| match_taskbar_tinting_tool(&name))
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// 枚举当前正在运行的进程，返回命中的任务栏染色 / 定制工具显示名（排序、去重）。
///
/// 只建一次 ToolHelp 快照、只按 exe 文件名精确匹配（详见模块文档）；快照失败或拿不到
/// 进程名时返回空 `Vec`，**绝不 panic**。调用方应在启动时或首次切到磨砂背景时调用
/// 一次，不要每帧轮询。
pub fn detect_taskbar_tinting_tools() -> Vec<String> {
    display_names_for_processes(running_process_names())
}

/// 枚举当前所有进程的 exe 文件名（`PROCESSENTRY32W.szExeFile`）。
///
/// 与 `appicon::find_processes_by_stem` 同一套 ToolHelp32 用法；区别是这里**不需要**
/// `OpenProcess` 取完整路径——只看文件名，`szExeFile` 来自快照本身，本来就不要求
/// 打开目标进程（系统 / 其它用户的进程也能读到名字）。
fn running_process_names() -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: ToolHelp 快照的标准用法；快照句柄在函数末尾关闭。
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return names;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let name = wide_to_string(&entry.szExeFile);
            if !name.is_empty() {
                names.push(name);
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    names
}

/// 从 NUL 结尾的宽字符缓冲（`szExeFile`）读出 `String`。
fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 既定工具表的每一个 stem 都必须能命中，并给出约定的显示名。
    #[test]
    fn required_known_tools_are_in_table() {
        for (stem, display) in [
            ("translucenttb", "TranslucentTB"),
            ("startallback", "StartAllBack"),
            ("startisback", "StartIsBack"),
            ("startisback64", "StartIsBack"),
            ("explorerpatcher", "ExplorerPatcher"),
            ("ep_setup", "ExplorerPatcher"),
            ("windhawk", "Windhawk"),
            ("taskbarx", "TaskbarX"),
            ("roundedtb", "RoundedTB"),
            ("taskbartweaker", "Taskbar Tweaker"),
        ] {
            assert_eq!(
                match_taskbar_tinting_tool(&format!("{stem}.exe")),
                Some(display),
                "stem={stem}"
            );
            // 不带 `.exe` 的裸 stem 也要命中（快照里是 exe 名，但纯函数两种都收）。
            assert_eq!(match_taskbar_tinting_tool(stem), Some(display), "stem={stem}");
        }
    }

    /// 每个已知 stem 的各种写法：大小写、`.EXE`、带路径、带引号，都要剥干净后命中。
    #[test]
    fn known_stems_match_regardless_of_case_path_and_extension() {
        // 逐项扫整张表：`{stem}.exe`、大写、Windows 路径、正斜杠路径、带引号路径。
        for &(stem, display) in KNOWN_TASKBAR_TINTING_TOOLS {
            let exe = format!("{stem}.exe");
            let upper = format!("{}.EXE", stem.to_ascii_uppercase());
            let win_path = format!(r"C:\Program Files\SomeTool\{exe}");
            let fwd_path = format!("/usr/local/bin/{exe}");
            let quoted = format!(r#""C:\Program Files\SomeTool\{exe}""#);
            for input in [&exe, &upper, &win_path, &fwd_path, &quoted] {
                assert_eq!(match_taskbar_tinting_tool(input), Some(display), "输入：{input}");
            }
        }

        // 几个具体例子（含混合大小写扩展名 `.Exe`、首尾空白）。
        for (input, expected) in [
            ("TranslucentTB.exe", "TranslucentTB"),
            ("TRANSLUCENTTB.EXE", "TranslucentTB"),
            ("TranslucentTB.Exe", "TranslucentTB"),
            ("  translucenttb.exe  ", "TranslucentTB"),
            (r"C:\Program Files\TranslucentTB\TranslucentTB.exe", "TranslucentTB"),
            (r"D:\Tools\StartAllBack\StartAllBack.exe", "StartAllBack"),
            ("StartIsBack.exe", "StartIsBack"),
            ("StartIsBack64.exe", "StartIsBack"),
            (r"C:\Program Files\ExplorerPatcher\ep_setup.exe", "ExplorerPatcher"),
            ("ExplorerPatcher.exe", "ExplorerPatcher"),
            (r"C:\Program Files\Windhawk\Windhawk.exe", "Windhawk"),
            ("TaskbarX.exe", "TaskbarX"),
            ("RoundedTB.exe", "RoundedTB"),
            ("TaskbarTweaker.exe", "Taskbar Tweaker"),
            ("7+ Taskbar Tweaker.exe", "Taskbar Tweaker"),
            ("Taskbar11.exe", "Taskbar11"),
            ("Start11.exe", "Start11"),
        ] {
            assert_eq!(match_taskbar_tinting_tool(input), Some(expected), "输入：{input}");
            // 别名与主函数结果一致。
            assert_eq!(tool_display_name_for_process(input), Some(expected), "输入：{input}");
        }
    }

    /// 不相关进程 / 只是名字相似的文件名不得误命中（精确 stem 匹配）。
    #[test]
    fn unrelated_processes_do_not_match() {
        for input in [
            "",
            "   ",
            "\"\"",
            ".exe",
            ".EXE",
            "explorer.exe",
            "explorer",
            "meowody.exe",
            "notepad.exe",
            "transparent.exe",
            "translucenttb_old.exe",
            "translucenttb.bak",
            "translucenttb.exe.bak",
            "my-translucenttb.exe",
            "startallback_helper.exe",
            "windhawk.exe.bak",
            r"C:\Windows\explorer.exe",
            r"C:\Users\me\AppData\Local\Programs\meowody\meowody.exe",
            r"C:\Program Files\Notepad++\notepad++.exe",
            r"C:\SomeDir\",
            // 多字节进程名不得 panic，也不得误命中。
            "哔哩.exe",
            "哔哩",
            "哔",
            "notepad哔.exe",
        ] {
            assert_eq!(match_taskbar_tinting_tool(input), None, "不该命中：{input}");
            assert_eq!(tool_display_name_for_process(input), None, "不该命中：{input}");
        }
    }

    /// `display_names_for_processes`：映射显示名 + 按显示名排序 + 去重 + 忽略未命中。
    #[test]
    fn display_names_are_sorted_and_deduped() {
        let names = vec![
            "Windhawk.exe".to_string(),
            "StartIsBack64.exe".to_string(),
            "explorer.exe".to_string(),
            "TranslucentTB.exe".to_string(),
            "StartIsBack.exe".to_string(),
            "translucenttb.exe".to_string(),
            "notepad.exe".to_string(),
            "Windhawk.exe".to_string(),
        ];
        assert_eq!(
            display_names_for_processes(names),
            vec![
                "StartIsBack".to_string(),
                "TranslucentTB".to_string(),
                "Windhawk".to_string()
            ],
            "按显示名排序、同工具多进程去重"
        );

        // 输入无序时也要排好（`TaskbarX` < `TranslucentTB` < `Windhawk`）。
        let shuffled = vec![
            "Windhawk.exe".to_string(),
            r"C:\Tools\TaskbarX\TaskbarX.exe".to_string(),
            "TranslucentTB.exe".to_string(),
        ];
        assert_eq!(
            display_names_for_processes(shuffled),
            vec![
                "TaskbarX".to_string(),
                "TranslucentTB".to_string(),
                "Windhawk".to_string()
            ]
        );

        // 空输入 / 全未命中 ⇒ 空 Vec。
        assert!(display_names_for_processes(Vec::<String>::new()).is_empty());
        assert!(display_names_for_processes(["explorer.exe".to_string(), "meowody.exe".to_string()]).is_empty());
    }

    /// 表本身必须干净：stem 小写、不带 `.exe`、不重复，显示名非空。
    #[test]
    fn known_table_is_well_formed() {
        let mut stems: Vec<&str> = Vec::new();
        for &(stem, display) in KNOWN_TASKBAR_TINTING_TOOLS {
            assert!(!stem.is_empty(), "stem 不能为空");
            assert_eq!(stem, stem.to_ascii_lowercase(), "stem 必须小写：{stem}");
            assert!(!stem.ends_with(".exe"), "stem 不带 .exe：{stem}");
            assert_eq!(stem, stem.trim(), "stem 不能有首尾空白：{stem:?}");
            assert!(!display.is_empty(), "显示名不能为空：{stem}");
            assert!(!stems.contains(&stem), "重复 stem：{stem}");
            stems.push(stem);
        }
        // 既定表必须全部在场。
        for required in [
            "translucenttb",
            "startallback",
            "startisback",
            "startisback64",
            "explorerpatcher",
            "ep_setup",
            "windhawk",
            "taskbarx",
            "roundedtb",
            "taskbartweaker",
        ] {
            assert!(stems.contains(&required), "缺少既定工具：{required}");
        }
    }

    /// 真机枚举：不 panic、结果已排序去重、每个名字都来自已知工具表。
    ///
    /// 不断言「一定找到」——这台机器上没装 / 没开这些工具时返回空 `Vec` 是合法结果。
    #[test]
    fn detect_on_this_machine_is_sorted_deduped_and_known() {
        let found = detect_taskbar_tinting_tools();
        println!("detect_taskbar_tinting_tools() on this machine => {found:?}");

        let mut expected = found.clone();
        expected.sort();
        expected.dedup();
        assert_eq!(found, expected, "detect_taskbar_tinting_tools 必须已排序去重");

        let known: Vec<&str> = KNOWN_TASKBAR_TINTING_TOOLS.iter().map(|&(_, d)| d).collect();
        for name in &found {
            assert!(known.contains(&name.as_str()), "返回了未知显示名：{name}");
        }
    }
}
