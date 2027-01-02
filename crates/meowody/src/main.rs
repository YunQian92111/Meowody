// SPDX-License-Identifier: GPL-3.0-only
#![windows_subsystem = "windows"]
//! Meowody —— 任务栏内嵌媒体条。本文件只做 wiring，不含业务逻辑（§8.1）。
//!
//! 顶部 `#![windows_subsystem = "windows"]` 让 PE 的子系统是 **GUI** 而不是 console：
//! 否则用户双击 `meowody.exe` 时系统会先弹一个控制台窗口，程序一退出窗口随之消失，
//! 表现为「PowerShell 一闪而过、什么都没打开」。

use std::process::ExitCode;

use meowody_app::session::Session;

fn main() -> ExitCode {
    // 路线 C：`--smtc-worker` 必须在 `--exit` 之前分发，且**不**初始化日志 / DPI /
    // GUI / 托盘 / 单实例互斥体——它只连接父进程命名管道并独占 WinRT。
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = meowody_app::smtc_worker_entry::maybe_run_worker(&args) {
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }

    // 批次 6：`meowody.exe --exit`（或 `--quit`）是安装 / 更新前让运行中实例优雅退出的
    // 命令行入口：只做「定位 → 送达 → 等退出」，不初始化日志 / DPI / GUI / 托盘 / 音频，
    // 也不碰单实例互斥体（那会把「请求退出」误当成一次正常启动，见 `exit_request` 模块文档）。
    // P2-25：用 `args_os()` 避免非 UTF-16 参数时 `std::env::args()` panic。
    if meowody_win::exit_request::parse_command(args.iter()) == meowody_win::exit_request::CliCommand::Exit {
        return exit_running_instance();
    }

    // 日志必须在**所有**其他事情之前起来：AC-NF5.2 要求按 5 MiB × 5 滚动、
    // 有界队列不阻塞渲染线程；AC-NF5.3 要求日志里不出现用户路径。
    // `guard` 必须活到 main 结束，drop 它会把队列里剩下的日志刷盘。
    let _logging = init_logging();

    // 第一件事：把进程设成 Per-Monitor V2（AC-MD1.1/1.2/7.2 的**前提**）。
    // 必须在创建任何窗口之前——之后调用会返回 ERROR_ACCESS_DENIED。
    //
    // 没有这一步的后果（M8 开局实测）：进程是 DPI UNAWARE，Windows 把它当成
    // 96 dpi 的位图整体拉伸，`GetDpiForWindow` 恒返回 96，
    // 144 dpi 的任务栏上会得到 2/3 尺寸的窗口。
    match meowody_win::enable_per_monitor_v2() {
        Ok(meowody_win::Awareness::PerMonitorV2) => {
            tracing::info!("DPI 感知已设为 Per-Monitor V2");
        }
        Ok(level) if level.is_per_monitor() => {
            tracing::warn!(
                awareness = level.name(),
                "DPI 感知为 Per-Monitor V1（不是 V2），跨屏/改缩放时可能不会收到正确的建议矩形"
            );
        }
        Ok(level) => {
            // 进程已被 manifest 或更早的调用固定成别的级别：能跑但会缩水。
            tracing::warn!(
                awareness = level.name(),
                "DPI 感知不是 Per-Monitor V2，跨屏/改缩放时不会重排（AC-MD1.2 会失败）"
            );
        }
        Err(e) => {
            tracing::error!("{e}；跨屏与缩放变化将无法正确处理");
        }
    }

    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Meowody 启动");
    println!("meowody v{} 启动中…", env!("CARGO_PKG_VERSION"));

    let mut session: Session = match Session::start() {
        Ok(s) => s,
        Err(meowody_app::session::SessionError::AlreadyRunning) => {
            println!("已有 Meowody 实例在运行，本次退出。");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            report_fatal(&format!("启动失败：{e}"));
            return ExitCode::FAILURE;
        }
    };

    let p = session.placement();
    println!("已内嵌：{}", p.summary());
    println!("右键托盘图标可查看诊断 / 退出。");

    match session.run() {
        Ok(()) => {
            println!("Meowody 退出（已渲染 {} 帧）", session.frames());
            ExitCode::SUCCESS
        }
        Err(e) => {
            report_fatal(&format!("运行出错：{e}"));
            ExitCode::FAILURE
        }
    }
}

/// 批次 6：执行 `--exit` 请求并返回进程退出码。
///
/// 退出码（[`meowody_win::exit_request::ExitRequestOutcome::exit_code`]）：
/// - `0`：没有实例在跑（幂等，安装脚本可直接继续），或已确认运行实例退出；
/// - `2`：找到实例但退出请求无法送达 / 未被确认（多半是不支持 `--exit` 的旧版本）；
/// - `3`：请求已送达，但超时内没等到实例退出。
///
/// 安装脚本只有在「运行实例确实消失」时才继续；非 0 时回退到强制结束，见
/// `installer/meowody.iss` 的 `StopRunningMeowody`。整个过程不创建任何窗口，
/// 也不初始化日志（`#![windows_subsystem = "windows"]` 下 stdout 只在终端里可见）。
fn exit_running_instance() -> ExitCode {
    use meowody_win::exit_request::ExitRequestOutcome;

    let outcome = meowody_win::exit_request::request_exit_default();
    match &outcome {
        ExitRequestOutcome::NoInstance | ExitRequestOutcome::Exited => println!("{}", outcome.describe()),
        _ => eprintln!("{}", outcome.describe()),
    }
    ExitCode::from(outcome.exit_code())
}

/// 把致命错误送到用户眼前。
///
/// 主程序是 GUI 子系统，双击时**没有**控制台，`eprintln!` 的输出无处可去，
/// 用户只会看到「闪一下、什么都没打开」。所以失败时必须用消息框（`MessageBoxW`）
/// 把原因交出去。
///
/// Low 完整性级别时给出「换目录」的具体建议：这类进程被 UIPI 拦住，无法把窗口
/// 内嵌进 MEDIUM 级别的任务栏，换到用户目录或使用安装版才能正常内嵌。
fn report_fatal(message: &str) {
    eprintln!("{message}");
    let body = match meowody_win::integrity_level_label() {
        Some("Low") => format!(
            "{message}\r\n\r\n\
             检测到当前进程的完整性级别为 Low，无法内嵌到任务栏。\r\n\
             请把 meowody.exe 移到用户目录（如 %LOCALAPPDATA%\\Meowody），\
             或直接使用安装版启动，然后重试。"
        ),
        _ => message.to_string(),
    };
    meowody_win::show_fatal_error("Meowody 无法启动", &body);
}

/// 日志初始化：写 `<配置目录>\\logs\\meowody-v2.log`，按 5 MiB × 5 滚动。
///
/// 级别用 `MEOWODY_LOG` 覆盖（`RUST_LOG` 是 tracing 生态的习惯写法，
/// 但本项目同时要读 `MEOWODY_*` 一族开关，统一前缀更好记）。
///
/// 日志起不来**不能**阻止程序启动：退回只写 stderr 的模式，
/// 用户至少还能从终端看到东西（安装版没有终端，那就只剩窗口本身）。
fn init_logging() -> Option<meowody_app::logging::Logging> {
    let dir = meowody_app::logging::logs_dir();
    match meowody_app::logging::init(&dir, "info") {
        Ok(l) => Some(l),
        Err(e) => {
            // 此时 tracing 还没起来，只能用 eprintln。
            eprintln!("日志初始化失败（{e}），改为只输出到 stderr");
            use tracing_subscriber::EnvFilter;
            let filter = EnvFilter::try_from_env("MEOWODY_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_writer(std::io::stderr)
                .try_init();
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 批次 6：没有实例运行时 `--exit` 必须**立即**返回 0（安装脚本据此直接继续安装）。
    ///
    /// 用环境变量把窗口类名 / 互斥体名换成绝不可能存在的测试名：既不会命中本机正在运行的
    /// Meowody（哪怕旧版），也不会被其它并行测试 / 进程干扰。
    #[test]
    fn exit_without_running_instance_returns_zero_immediately() {
        // SAFETY: 本测试二进制里只有这一个测试，且在同一线程里设置后立刻读取；没有其它线程
        // 并发读写环境变量（edition 2024 起 `set_var` 是 unsafe）。
        unsafe {
            std::env::set_var(
                meowody_win::exit_request::EXIT_CLASS_ENV,
                "Meowody.ExitTest.NoSuchClass",
            );
            std::env::set_var(
                meowody_win::exit_request::EXIT_MUTEX_ENV,
                "Local\\Meowody.ExitTest.NoSuchMutex",
            );
        }
        let started = std::time::Instant::now();
        let code = exit_running_instance();
        assert_eq!(code, ExitCode::from(0), "没有实例时 `--exit` 必须返回 0");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "没有实例时应立即返回，不能等满超时（实际 {:?}）",
            started.elapsed()
        );
    }
}
