// SPDX-License-Identifier: GPL-3.0-only
//! 批次 6：安装 / 更新时的「优雅退出」请求协议（`meowody.exe --exit` / `--quit`，以及
//! 系统会话结束 `WM_QUERYENDSESSION` / `WM_ENDSESSION`、显式 `WM_CLOSE`）。
//!
//! # 为什么不用单实例互斥体 / 命名事件
//!
//! 单实例互斥体（[`crate::instance::MUTEX_NAME`]）只能回答「有没有实例在跑」，没有
//! 「请退出」的语义；新增命名事件 / 管道 / socket 都要对外暴露新名字并处理 ACL。
//! 而运行中的实例本来就有一个隐藏的顶层窗口 —— [`crate::broadcast::BroadcastSink`]
//! （类名 [`crate::broadcast::SINK_CLASS_NAME`]），它就是现成的、跨进程可达的
//! 「收件箱」。于是沿用与 `TaskbarCreated` / `WM_SETTINGCHANGE` 完全相同的思路：
//!
//! 1. `--exit` 进程用 `FindWindowW(SINK_CLASS_NAME, NULL)` 定位运行实例的广播窗口；
//! 2. 用 `RegisterWindowMessageW("Meowody.ExitRequest.v1")` 取一个**跨进程一致**的
//!    已注册消息号，`SendMessageTimeoutW(..., SMTO_ABORTIFHUNG, 2000)` 发过去；
//! 3. 运行实例的 `sink_wndproc` 收到后只写一个进程级原子量（不碰任何 Rust 引用，
//!    与广播同一条纪律），并回 `LRESULT(1)` 作为 ACK；主循环下一轮用
//!    [`take_requested`] 取走，走与托盘「退出」相同的收尾路径
//!    （`Session::shutdown()` → 写盘 / 注销热键 / 结束主循环 → Drop 释放）；
//! 4. `--exit` 进程轮询「广播窗口消失 **且** 单实例互斥体已释放」来确认运行实例
//!    真的退出（而不是只收到消息），超时返回非 0；成功返回 0；
//! 5. 没有窗口也没有互斥体 ⇒ 没有实例在跑 ⇒ 立即返回 0（幂等，安装脚本可放心调）。
//!
//! # 旧版本（<= 1.5.1）怎么办
//!
//! 旧版 `meowody.exe` 根本不认识 `--exit`（把它当普通启动参数 → 发现已有实例后立刻
//! 返回 0），也不会 ACK `Meowody.ExitRequest.v1`（`DefWindowProc` 对未知注册消息返回
//! 0）。因此安装脚本**不能只看 `--exit` 的退出码**：必须再确认进程 / 互斥体真的没了，
//! 超时后回退到 `taskkill /F /IM meowody.exe`。本模块的 [`ExitRequestOutcome`] 也把
//! 「没人可通知」与「通知了但没退」分开报，方便上层给不同退出码与日志。
//!
//! # 测试钩子
//!
//! [`request_exit_default`] 支持用环境变量 `MEOWODY_EXIT_WINDOW_CLASS` /
//! `MEOWODY_EXIT_MUTEX` 覆盖目标窗口类名与互斥体名（**只给测试与探针**）。这样在
//! 用户机器上还跑着真实旧实例时，也能用「不存在的类名 + 不存在的互斥体」实测
//! `meowody.exe --exit` 的「无实例立即返回 0」分支而不会打扰真实实例。

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SMTO_ABORTIFHUNG, SendMessageTimeoutW};

/// 已注册的退出请求消息名（所有进程必须用同一字符串才能拿到同一个消息号）。
pub const EXIT_MESSAGE_NAME: &str = "Meowody.ExitRequest.v1";
/// `--exit` 等待运行实例退出的默认总超时（含定位、送达、确认退出）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// 单次 `SendMessageTimeoutW` 的等待上限：目标线程若卡死，不能把 `--exit` 也拖死。
pub const SEND_TIMEOUT_MS: u32 = 2_000;
/// 轮询窗口 / 互斥体的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// 广播窗口 wndproc 对退出消息的确认值（`LRESULT(1)` = 已收到并已登记）。
pub const EXIT_ACK: usize = 1;

/// 测试钩子：覆盖目标窗口类名（只给测试/探针用）。
pub const EXIT_CLASS_ENV: &str = "MEOWODY_EXIT_WINDOW_CLASS";
/// 测试钩子：覆盖目标单实例互斥体名（只给测试/探针用）。
pub const EXIT_MUTEX_ENV: &str = "MEOWODY_EXIT_MUTEX";

// ============================================================================
// 命令行
// ============================================================================

/// `meowody` 的命令行模式（批次 6 只加了一个「让运行中的实例退出」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliCommand {
    /// 正常启动（默认：无参数、或只有不认识的参数 —— 保持旧行为）。
    Run,
    /// `--exit` / `--quit`：通知运行中的实例优雅退出并等它退出。
    Exit,
}

/// 解析命令行参数（**不含** argv[0]）。
///
/// 规则：只要出现 `--exit` 或 `--quit`（ASCII 大小写不敏感）就走退出；其它参数一律
/// 忽略 —— 这样安装脚本即使在旧版客户端上传了别的参数也不会误触正常启动。
/// 不做「未知参数报错」：保持 v1.5.1 之前的宽松行为，避免升级时新旧入口不兼容。
pub fn parse_command<I, S>(args: I) -> CliCommand
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    for arg in args {
        let a = arg.as_ref().to_string_lossy();
        if a.eq_ignore_ascii_case("--exit") || a.eq_ignore_ascii_case("--quit") {
            return CliCommand::Exit;
        }
    }
    CliCommand::Run
}

// ============================================================================
// 进程级退出请求标志（wndproc 写，会话主循环取）
// ============================================================================

/// 退出请求的来源（只用于日志 / 诊断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitSource {
    /// 托盘菜单「退出」。
    Tray,
    /// `meowody.exe --exit`（已注册消息 `Meowody.ExitRequest.v1`）。
    External,
    /// 系统会话结束（`WM_ENDSESSION` wParam=TRUE）。
    SessionEnd,
    /// 显式 `WM_CLOSE`（例如 `taskkill` 不带 `/F` 发的关闭消息）。
    Close,
}

impl ExitSource {
    /// 稳定短名，用于日志与证据（不含空格，便于 grep）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tray => "tray",
            Self::External => "exit_arg",
            Self::SessionEnd => "session_end",
            Self::Close => "wm_close",
        }
    }

    /// 原子量里存的编码；`0` 表示「没有请求」。
    fn code(self) -> u8 {
        match self {
            Self::External => 1,
            Self::SessionEnd => 2,
            Self::Close => 3,
            Self::Tray => 4,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::External),
            2 => Some(Self::SessionEnd),
            3 => Some(Self::Close),
            4 => Some(Self::Tray),
            _ => None,
        }
    }
}

/// 待处理的退出请求来源；`0` = 无。
static PENDING_SOURCE: AtomicU8 = AtomicU8::new(0);

/// 由 wndproc / 消息处理路径调用：登记一个退出请求（只写原子量，不碰 Rust 引用）。
///
/// 幂等：已有待处理请求时保留先到的那个（日志更准确），不覆盖。
pub fn note_requested(source: ExitSource) {
    let _ = PENDING_SOURCE.compare_exchange(0, source.code(), Ordering::AcqRel, Ordering::Acquire);
}

/// 会话主循环调用：取走待处理的退出请求（取走后清零，只返回一次 `Some`）。
pub fn take_requested() -> Option<ExitSource> {
    ExitSource::from_code(PENDING_SOURCE.swap(0, Ordering::AcqRel))
}

// ============================================================================
// 退出状态机（纯逻辑，可单测）
// ============================================================================

/// 会话级退出状态：把「收到请求 → 进入收尾 → 收尾完成」显式记下来，保证：
/// - 无论来自托盘、`--exit`、`WM_ENDSESSION` 还是 `WM_CLOSE`，都走**同一个**收尾入口；
/// - 收尾只会真正执行一次（重复请求 / 重复调用 `shutdown()` 不会重复写盘、重复注销）；
/// - 托盘「退出」与外部退出请求在状态上可区分（日志能说清是谁要退的）。
///
/// 批次 6 之前托盘退出是 `Session::run()` 里直接 `return Ok(())`，没有任何显式
/// 收尾；现在统一为 `exit_state.request(...)` → 跳出主循环 → `shutdown()`。
#[derive(Debug, Default)]
pub struct ExitState {
    requested: Option<ExitSource>,
    shutdown_started: bool,
    shutdown_done: bool,
}

impl ExitState {
    /// 新建（尚未收到任何退出请求）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记退出请求。**首次**登记返回 `true`，重复登记返回 `false` 且保留先到的来源。
    pub fn request(&mut self, source: ExitSource) -> bool {
        if self.requested.is_some() {
            return false;
        }
        self.requested = Some(source);
        true
    }

    /// 当前已登记的退出请求来源（没收到请求时为 `None`）。
    pub fn requested(&self) -> Option<ExitSource> {
        self.requested
    }

    /// 是否已收到退出请求（主循环据此决定是否结束）。
    pub fn is_requested(&self) -> bool {
        self.requested.is_some()
    }

    /// 进入收尾：只有**第一次**调用返回 `true`（`Session::shutdown()` 用它做幂等闸门）。
    pub fn begin_shutdown(&mut self) -> bool {
        if self.shutdown_started {
            return false;
        }
        self.shutdown_started = true;
        true
    }

    /// 收尾已完成（资源已释放 / 已写盘）。
    pub fn mark_done(&mut self) {
        self.shutdown_done = true;
    }

    /// 是否已经开始收尾。
    pub fn is_shutdown_started(&self) -> bool {
        self.shutdown_started
    }

    /// 收尾是否已完成。
    pub fn is_done(&self) -> bool {
        self.shutdown_done
    }
}

// ============================================================================
// `--exit` 请求端：定位 → 送达 → 等退出
// ============================================================================

/// `meowody.exe --exit` 的最终结果；[`Self::exit_code`] 是 `main` 返回的进程退出码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitRequestOutcome {
    /// 没有找到运行中的实例（窗口与单实例互斥体都不存在）：无事可做，算成功。
    NoInstance,
    /// 运行实例已确认退出（广播窗口消失且单实例互斥体已释放）。
    Exited,
    /// 找到了实例（或它有残留互斥体）但没能把请求送到 / 没被确认。
    NotDelivered(String),
    /// 请求已被运行实例确认收到，但在超时内没有看到它退出（含互斥体仍被占用）。
    TimedOut {
        /// 从确认送达到超时的等待时长。
        waited: Duration,
    },
}

impl ExitRequestOutcome {
    /// 进程退出码：`0` = 没有实例或已确认退出；`2` = 无法送达；`3` = 送达后等待超时。
    ///
    /// 安装脚本对非 0 应该走「等不到进程消失 → 回退强制结束」路径，而不是直接失败。
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NoInstance | Self::Exited => 0,
            Self::NotDelivered(_) => 2,
            Self::TimedOut { .. } => 3,
        }
    }

    /// 是否算成功（退出码 0）。
    pub fn is_success(&self) -> bool {
        self.exit_code() == 0
    }

    /// 给用户 / 安装日志看的一行中文说明。
    pub fn describe(&self) -> String {
        match self {
            Self::NoInstance => "没有正在运行的 Meowody 实例，无需退出。".to_string(),
            Self::Exited => "已通知正在运行的 Meowody 实例并确认其退出。".to_string(),
            Self::NotDelivered(why) => format!("找到了 Meowody 实例，但无法送达退出请求：{why}"),
            Self::TimedOut { waited } => format!(
                "已通知正在运行的 Meowody 实例，但等待 {:.1} 秒后仍未确认其退出（可能卡在收尾或版本不支持）。",
                waited.as_secs_f32()
            ),
        }
    }
}

/// 把 Rust 字符串转成以 NUL 结尾的 UTF-16（Win32 W 系列 API 用）。
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 取退出请求的已注册消息号（`RegisterWindowMessageW` 幂等；0 表示注册失败）。
pub fn exit_request_message() -> u32 {
    // SAFETY: 纯注册调用，无指针 / 生命周期问题。
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(windows::core::w!("Meowody.ExitRequest.v1"))
    }
}

/// 按窗口类名查找运行实例的广播接收窗口（找不到返回 `None`）。
pub fn find_sink_window(class_name: &str) -> Option<HWND> {
    let class = wide(class_name);
    // SAFETY: `class` 是 NUL 结尾的 UTF-16 且在本调用期间存活；窗口名传 NULL。
    let hwnd = unsafe { FindWindowW(windows::core::PCWSTR(class.as_ptr()), windows::core::PCWSTR::null()) }.ok()?;
    if hwnd.0.is_null() { None } else { Some(hwnd) }
}

/// 单实例互斥体当前是否存在（= 是否有实例在跑）。
///
/// `OpenMutexW(SYNCHRONIZE)` 只旁路检查、不夺取所有权；拿到句柄后立即关闭。
/// 互斥体是内核对象，进程一退出（哪怕崩溃）由系统自动释放，不会留下「僵尸锁」。
pub fn mutex_exists(mutex_name: &str) -> bool {
    let name = wide(mutex_name);
    // SAFETY: `name` 在调用期间存活且 NUL 结尾；返回的句柄立即关闭。
    unsafe {
        match OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, windows::core::PCWSTR(name.as_ptr())) {
            Ok(handle) => {
                let _ = CloseHandle(handle);
                true
            }
            Err(_) => false,
        }
    }
}

/// 把已注册的退出消息同步送达 `hwnd`，并检查广播窗口是否回 ACK（`LRESULT(1)`）。
///
/// 用 `SendMessageTimeoutW` + `SMTO_ABORTIFHUNG` 而不是 `PostMessageW`：
/// - 同步返回 ACK 才能区分「新版已收到」与「旧版不认识这条消息（`DefWindowProc` 回 0）」；
/// - 目标线程卡死时最多等 `timeout_ms` 就返回 `false`，`--exit` 不会无限挂起。
pub fn send_exit_message(hwnd: HWND, msg: u32, timeout_ms: u32) -> bool {
    let mut result: usize = 0;
    // SAFETY: 只发消息；`result` 是本栈上的可写 usize，调用期间存活。
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            timeout_ms,
            Some(&mut result as *mut usize),
        )
    };
    ok.0 != 0 && result == EXIT_ACK
}

/// 通知运行中的实例优雅退出并等它退出（可注入窗口类名 / 互斥体名 / 超时，供测试用）。
///
/// 流程：
/// 1. 无窗口且无互斥体 → [`ExitRequestOutcome::NoInstance`]（立即，不等待）；
/// 2. 互斥体在但窗口还没建好（实例刚启动）→ 在超时内短轮询，等窗口出现；
/// 3. `SendMessageTimeoutW` 送达退出消息并等 ACK；失败 → [`ExitRequestOutcome::NotDelivered`]；
/// 4. 轮询直到「窗口消失 且 互斥体释放」→ [`ExitRequestOutcome::Exited`]；超时 → `TimedOut`。
pub fn request_exit_to(class_name: &str, mutex_name: &str, timeout: Duration) -> ExitRequestOutcome {
    let started = Instant::now();
    let deadline = started + timeout;
    let msg = exit_request_message();
    if msg == 0 {
        return ExitRequestOutcome::NotDelivered("RegisterWindowMessageW 失败，无法构造退出消息".into());
    }

    // 阶段 1：定位。先看窗口（正常路径），没有再看互斥体区分「无实例」与「正在启动」。
    let mut target = find_sink_window(class_name);
    if target.is_none() {
        if !mutex_exists(mutex_name) {
            return ExitRequestOutcome::NoInstance;
        }
        loop {
            if !mutex_exists(mutex_name) {
                // 互斥体在等待期间消失：那个实例已经退出了（或启动失败），没有可通知的对象。
                return ExitRequestOutcome::NoInstance;
            }
            if let Some(hwnd) = find_sink_window(class_name) {
                target = Some(hwnd);
                break;
            }
            if Instant::now() >= deadline {
                return ExitRequestOutcome::NotDelivered(
                    "单实例互斥体存在，但在超时内找不到广播接收窗口（可能是不支持 --exit 的旧版本，或实例卡在启动阶段）"
                        .into(),
                );
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
    let hwnd = target.expect("阶段 1 保证 target 为 Some");

    // 阶段 2：送达并等 ACK。
    if !send_exit_message(hwnd, msg, SEND_TIMEOUT_MS) {
        return ExitRequestOutcome::NotDelivered(format!(
            "广播窗口（0x{:x}）未确认退出消息（可能是不支持 --exit 的旧版本，或目标线程无响应）",
            hwnd.0 as usize
        ));
    }

    // 阶段 3：等它真的退出。窗口销毁 + 互斥体释放两个条件都满足才算数：广播窗口在
    // `Session` 析构时销毁，互斥体也在同一轮析构里释放；只看到窗口没了但互斥体还在，
    // 说明进程还活着，不能算成功。
    let confirmed_at = Instant::now();
    loop {
        if find_sink_window(class_name).is_none() && !mutex_exists(mutex_name) {
            return ExitRequestOutcome::Exited;
        }
        let now = Instant::now();
        if now >= deadline {
            return ExitRequestOutcome::TimedOut {
                waited: confirmed_at.elapsed(),
            };
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline - now));
    }
}

/// 生产入口：按真实窗口类名 / 单实例互斥体名（或测试环境变量覆盖值）发送退出请求。
pub fn request_exit_default() -> ExitRequestOutcome {
    let class = std::env::var(EXIT_CLASS_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::broadcast::SINK_CLASS_NAME.to_string());
    let mutex = std::env::var(EXIT_MUTEX_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::instance::MUTEX_NAME.to_string());
    request_exit_to(&class, &mutex, DEFAULT_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// `PENDING_SOURCE` 是进程级原子量，而 cargo 默认多线程并行跑测试：下面两个用到它的
    /// 用例（`sink_wndproc_...` 和 `request_exit_to_running_sink_...`）必须互斥。
    ///
    /// 不互斥时（真机实测过的两种竞态）：
    /// - `request_exit_to_running_sink_...` 的泵消息循环会把 `sink_wndproc_...` 刚登记的
    ///   `External` 请求 `take_requested()` 偷走 → 前者 `assert_eq!(..., Some(External))` 得到 None；
    /// - 反过来，前者收到「别人的」退出请求就 `drop(sink)`，自己的请求线程此时刚定位到已销毁的
    ///   窗口 → `send_exit_message` 失败 → `NotDelivered("...未确认退出消息...")`。
    static PENDING_SOURCE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_pending_source() -> std::sync::MutexGuard<'static, ()> {
        PENDING_SOURCE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn parse_command_recognizes_exit_and_quit() {
        assert_eq!(parse_command(["--exit"]), CliCommand::Exit);
        assert_eq!(parse_command(["--quit"]), CliCommand::Exit);
        assert_eq!(
            parse_command(["--EXIT"]),
            CliCommand::Exit,
            "Windows 命令行习惯大小写不敏感"
        );
        assert_eq!(parse_command(["--exit", "--minimized"]), CliCommand::Exit);
        assert_eq!(parse_command(Vec::<&str>::new()), CliCommand::Run);
        assert_eq!(parse_command(["--minimized"]), CliCommand::Run);
        assert_eq!(parse_command(["meowody.exe", "--help"]), CliCommand::Run);
    }

    #[test]
    fn exit_state_is_idempotent_and_keeps_first_source() {
        let mut st = ExitState::new();
        assert!(!st.is_requested());
        assert_eq!(st.requested(), None);

        assert!(st.request(ExitSource::External), "首次请求应返回 true");
        assert!(!st.request(ExitSource::Tray), "重复请求不得覆盖来源");
        assert_eq!(st.requested(), Some(ExitSource::External));
        assert!(st.is_requested());

        assert!(!st.is_shutdown_started());
        assert!(st.begin_shutdown(), "第一次进入收尾");
        assert!(!st.begin_shutdown(), "收尾只能真正执行一次");
        assert!(st.is_shutdown_started());
        assert!(!st.is_done());
        st.mark_done();
        assert!(st.is_done());
    }

    #[test]
    fn exit_state_begin_shutdown_without_request_is_allowed_once() {
        // 兜底路径（例如主循环因不可恢复错误跳出）也应能收尾，但同样只跑一次。
        let mut st = ExitState::new();
        assert!(st.begin_shutdown());
        assert!(!st.begin_shutdown());
        assert!(!st.is_requested());
    }

    #[test]
    fn outcome_exit_codes_match_contract() {
        assert_eq!(ExitRequestOutcome::NoInstance.exit_code(), 0);
        assert_eq!(ExitRequestOutcome::Exited.exit_code(), 0);
        assert_eq!(ExitRequestOutcome::NotDelivered("x".into()).exit_code(), 2);
        assert_eq!(
            ExitRequestOutcome::TimedOut {
                waited: Duration::from_secs(1)
            }
            .exit_code(),
            3
        );
        assert!(ExitRequestOutcome::Exited.is_success());
        assert!(!ExitRequestOutcome::NotDelivered("x".into()).is_success());
        // 说明文字不为空，安装日志可直接打印。
        for outcome in [
            ExitRequestOutcome::NoInstance,
            ExitRequestOutcome::Exited,
            ExitRequestOutcome::NotDelivered("x".into()),
            ExitRequestOutcome::TimedOut {
                waited: Duration::from_millis(500),
            },
        ] {
            assert!(!outcome.describe().is_empty());
        }
    }

    #[test]
    fn wide_is_nul_terminated() {
        let w = wide("Meowody.Exit");
        assert_eq!(*w.last().unwrap(), 0);
        assert_eq!(w.len(), "Meowody.Exit".encode_utf16().count() + 1);
    }

    #[test]
    fn exit_source_round_trips_through_code() {
        for src in [
            ExitSource::Tray,
            ExitSource::External,
            ExitSource::SessionEnd,
            ExitSource::Close,
        ] {
            assert_eq!(ExitSource::from_code(src.code()), Some(src));
            assert!(!src.as_str().is_empty());
        }
        assert_eq!(ExitSource::from_code(0), None);
        assert_eq!(ExitSource::from_code(255), None);
    }

    #[test]
    fn no_instance_returns_success_immediately() {
        // 用不存在的窗口类名 + 不存在的互斥体名模拟「没有实例在跑」，不打扰真实实例。
        let pid = std::process::id();
        let class = format!("Meowody.ExitTest.NoSuchClass.{pid}.{:?}", std::thread::current().id());
        let mutex = format!("Local\\Meowody.ExitTest.NoSuchMutex.{pid}");
        let t0 = Instant::now();
        let outcome = request_exit_to(&class, &mutex, Duration::from_secs(5));
        let elapsed = t0.elapsed();
        assert_eq!(outcome, ExitRequestOutcome::NoInstance, "详情：{}", outcome.describe());
        assert_eq!(outcome.exit_code(), 0);
        assert!(
            elapsed < Duration::from_millis(500),
            "无实例必须立即返回，实际等了 {elapsed:?}"
        );
        // 互斥体探测本身也应是 false。
        assert!(!mutex_exists(&mutex));
    }

    /// 旧版（≤1.5.1）只持有单实例互斥体、没有 `Meowody.BroadcastSink` 窗口：`--exit` 在超时内
    /// 找不到接收窗口时必须返回非 0（`NotDelivered`），**不能**假装成功 —— 安装脚本据此
    /// 等 2 秒兜底后回退到 `taskkill`。
    #[test]
    fn mutex_without_sink_window_reports_not_delivered() {
        let pid = std::process::id();
        let class = format!("Meowody.ExitTest.NoSuchClass.{pid}");
        let mutex = format!("Local\\Meowody.ExitTest.LegacyOnly.{pid}");
        // 只占住互斥体、不建任何窗口，等价于「旧版实例正在运行、但收不到 --exit」。
        let _legacy = crate::instance::SingleInstance::acquire_named(&mutex).expect("占住测试互斥体");
        let t0 = Instant::now();
        let outcome = request_exit_to(&class, &mutex, Duration::from_millis(400));
        let elapsed = t0.elapsed();
        assert!(
            matches!(outcome, ExitRequestOutcome::NotDelivered(_)),
            "详情：{}",
            outcome.describe()
        );
        assert_ne!(outcome.exit_code(), 0, "旧版无法通知时必须返回非 0");
        assert!(
            elapsed >= Duration::from_millis(350),
            "应等满超时再放弃，实际 {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "超时应按传入的短超时生效，实际 {elapsed:?}"
        );
        // 测试的互斥体在 Drop 后应释放（不影响后续测试）。
        drop(_legacy);
        assert!(!mutex_exists(&mutex));
    }

    #[test]
    fn exit_request_message_is_stable_and_nonzero() {
        let first = exit_request_message();
        let second = exit_request_message();
        assert_ne!(first, 0, "RegisterWindowMessageW 应成功");
        assert_eq!(first, second, "同一消息名必须返回同一个消息号");
    }

    /// 广播窗口 wndproc：自定义退出消息、`WM_QUERYENDSESSION`、`WM_ENDSESSION`、`WM_CLOSE`
    /// 都要按契约转成进程级退出请求。合并成一个用例串行断言，避免共享全局原子量的竞态。
    #[test]
    fn sink_wndproc_turns_exit_messages_into_pending_request() {
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_CLOSE, WM_ENDSESSION, WM_QUERYENDSESSION};

        let _guard = lock_pending_source();
        let sink = crate::broadcast::BroadcastSink::create().expect("创建广播接收窗口");
        let hwnd = sink.hwnd();
        let _ = take_requested(); // 清掉可能残留的请求

        // 1) `--exit` 的已注册消息：ACK 为 1，标志只取走一次。
        let msg = exit_request_message();
        assert_ne!(msg, 0);
        assert!(send_exit_message(hwnd, msg, 1000), "广播窗口应确认退出消息");
        assert_eq!(take_requested(), Some(ExitSource::External));
        assert_eq!(take_requested(), None, "取走后必须清零，只返回一次 Some");

        // 2) WM_QUERYENDSESSION：允许会话结束（返回 TRUE=1），但此时还不登记退出（可能被取消）。
        let r = unsafe { SendMessageW(hwnd, WM_QUERYENDSESSION, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(r.0, 1, "WM_QUERYENDSESSION 必须返回 TRUE 允许系统结束会话");
        assert_eq!(take_requested(), None, "WM_QUERYENDSESSION 阶段不应置退出请求");

        // 3) WM_ENDSESSION wParam=0（结束被取消）：不登记退出。
        let r = unsafe { SendMessageW(hwnd, WM_ENDSESSION, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(r.0, 0);
        assert_eq!(take_requested(), None, "wParam=0 表示会话结束被取消，不应退出");

        // 4) WM_ENDSESSION wParam=1（结束已确认）：登记为系统会话结束。
        let r = unsafe { SendMessageW(hwnd, WM_ENDSESSION, Some(WPARAM(1)), Some(LPARAM(0))) };
        assert_eq!(r.0, 0);
        assert_eq!(take_requested(), Some(ExitSource::SessionEnd));

        // 5) WM_CLOSE：登记为显式关闭，且不在这里销毁窗口（留给 Session Drop 统一释放）。
        let r = unsafe { SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(r.0, 0);
        assert_eq!(take_requested(), Some(ExitSource::Close));
        assert!(!hwnd.0.is_null(), "广播窗口句柄仍应有效（由 Drop 销毁）");
    }

    /// 端到端（进程内）：`--exit` 请求端对「正在运行的 sink」完整走一遍
    /// 定位 → ACK → 等窗口销毁 → `Exited`。请求端在子线程，sink 的创建线程（本线程）
    /// 泵消息并在收到请求后 Drop sink，模拟 Session 主循环退出后的析构。
    #[test]
    fn request_exit_to_running_sink_acknowledges_and_waits_for_exit() {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
        };

        let _guard = lock_pending_source();
        let pid = std::process::id();
        let class = format!("Meowody.ExitTest.Sink.{pid}");
        let mutex = format!("Local\\Meowody.ExitTest.Mutex.{pid}");
        let mut sink = Some(crate::broadcast::BroadcastSink::create_with_class(&class).expect("创建测试用广播窗口"));
        let _ = take_requested();

        let request_thread = std::thread::spawn({
            let class = class.clone();
            let mutex = mutex.clone();
            move || request_exit_to(&class, &mutex, Duration::from_secs(5))
        });

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut dropped = false;
        while !request_thread.is_finished() && Instant::now() < deadline {
            let mut msg = MSG::default();
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if !dropped && take_requested().is_some() {
                drop(sink.take());
                dropped = true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(sink);
        let outcome = request_thread.join().expect("请求线程不应 panic");
        assert!(dropped, "sink 应收到退出请求并被销毁");
        assert_eq!(outcome, ExitRequestOutcome::Exited, "详情：{}", outcome.describe());
        assert_eq!(outcome.exit_code(), 0);
    }
}
