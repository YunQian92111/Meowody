// SPDX-License-Identifier: GPL-3.0-only
//! `web_settings_demo` — WebView2 设置窗（UI 重设计 · 批次 1 技术验证）的独立演示 / 验收入口。
//!
//! 它复刻真实宿主对 `meowody_win::web_settings` 的最小接线：
//!   `SettingsShared::new(Config::default())` → `web_settings::show(shared.clone())` → 跑消息循环 →
//!   观察 `shared.config()` 是否被页面上的真实控件改写（`avoid_icons` / `hover_time`）。
//!
//! ## 运行
//! ```text
//! cargo run -p meowody-win --example web_settings_demo
//! ```
//! 可选参数：
//!   `--auto-close-ms <ms>`   N 毫秒后主动关闭窗口（无人值守烟测；默认不自动关闭）
//!   `--avoid-icons <on|off>` 初始 avoid_icons（默认 on）
//!   `--help`                 打印用法
//!
//! 环境变量：
//!   `MEOWODY_WEBVIEW_DEBUG_PORT=9222` 打开 WebView2 远程调试端口（CDP）
//!   `MEOWODY_WEBVIEW_FORCE_MISSING=1` 模拟 Runtime 缺失（应返回 `RuntimeUnavailable`）
//!   `RUST_LOG=info`                   日志级别（默认 info）
//!
//! 退出码：0 正常关闭；2 RuntimeUnavailable（含强制缺失钩子）；3 窗口创建失败；64 参数错误。
//!
//! 说明：本 demo 只把 `shared.config()` 的变化打印出来（等价于宿主主循环里的 `take_dirty()` 落盘），
//! 不写任何用户配置文件；数据目录沿用真实模块的 `%LOCALAPPDATA%\Meowody\webview2`。

use std::sync::Arc;
use std::time::{Duration, Instant};

use meowody_core::config::Config;
use meowody_win::settings::{SaveState, SettingsAction, SettingsShared};
use meowody_win::web_settings::{self, WebSettingsError, WebSettingsWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_QUIT,
};

const EXIT_OK: i32 = 0;
const EXIT_RUNTIME_UNAVAILABLE: i32 = 2;
const EXIT_CREATE_FAILED: i32 = 3;
const EXIT_USAGE: i32 = 64;

#[derive(Debug)]
struct Options {
    auto_close_ms: Option<u64>,
    avoid_icons: bool,
    help: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            auto_close_ms: None,
            avoid_icons: true,
            help: false,
        }
    }
}

fn usage() -> &'static str {
    "用法: web_settings_demo [--auto-close-ms <ms>] [--avoid-icons <on|off>] [--help]\n\
     \n\
     环境变量:\n\
       MEOWODY_WEBVIEW_DEBUG_PORT=9222  打开 WebView2 远程调试端口 (CDP)\n\
       MEOWODY_WEBVIEW_FORCE_MISSING=1  强制模拟 Runtime 缺失（应返回 RuntimeUnavailable）\n\
       RUST_LOG=info                    日志级别（默认 info）\n\
     \n\
     页面交互（真实控件，写入 SettingsShared）:\n\
       #avoid-icons 开关 -> avoid_icons\n\
       [data-key=\"hover_time\"] 开关（外观页「媒体条与布局」卡片）-> lyrics.hover_time\n\
       Esc 或标题栏 X 关闭窗口。"
}

fn parse_args() -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => options.help = true,
            "--auto-close-ms" => {
                let raw = args.next().ok_or("--auto-close-ms 缺少毫秒数")?;
                options.auto_close_ms = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("--auto-close-ms 需要非负整数，得到 {raw:?}"))?,
                );
            }
            "--avoid-icons" => {
                let raw = args.next().ok_or("--avoid-icons 缺少 on|off")?;
                options.avoid_icons = match raw.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => true,
                    "off" | "false" | "0" => false,
                    _ => return Err(format!("--avoid-icons 需要 on|off，得到 {raw:?}")),
                };
            }
            other => return Err(format!("未知参数：{other}（--help 查看用法）")),
        }
    }
    Ok(options)
}

fn init_tracing() {
    // 与宿主一致：RUST_LOG 可调；demo 默认 info，输出到 stdout，方便重定向成验证日志。
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .with_writer(std::io::stdout)
        .try_init();
}

/// 派发线程里当前已排队的消息（非阻塞）。
fn pump_messages() -> bool {
    let mut msg = MSG::default();
    loop {
        let has = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() };
        if !has {
            return true;
        }
        if msg.message == WM_QUIT {
            return false;
        }
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe { DispatchMessageW(&msg) };
    }
}

fn describe_error(error: &WebSettingsError) -> (&'static str, String) {
    match error {
        WebSettingsError::RuntimeUnavailable(detail) => ("RuntimeUnavailable", detail.clone()),
        WebSettingsError::Create(detail) => ("Create", detail.clone()),
    }
}

fn main() {
    let options = match parse_args() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("[demo] 参数错误：{message}");
            eprintln!("{}", usage());
            std::process::exit(EXIT_USAGE);
        }
    };
    if options.help {
        println!("{}", usage());
        return;
    }

    init_tracing();
    // 与真实宿主一致：`crates/meowody/src/main.rs` 启动第一件事就是设 Per-Monitor V2。
    // 这样非 100% 缩放下窗口尺寸与 WebView2 的 devicePixelRatio 和真实 app 同口径。
    match meowody_win::enable_per_monitor_v2() {
        Ok(level) => println!("[demo] dpi_awareness={}", level.name()),
        Err(error) => println!("[demo] dpi_awareness_failed: {error}"),
    }
    println!("=== Meowody · WebView2 设置窗技术验证 demo ===");
    println!("[demo] pid={}", std::process::id());
    match web_settings::runtime_version() {
        Some(version) => println!("[demo] runtime_version={version}"),
        None => println!("[demo] runtime_version=<未检测到>"),
    }
    if let Ok(port) = std::env::var("MEOWODY_WEBVIEW_DEBUG_PORT") {
        println!("[demo] debug_port={port} (CDP: http://127.0.0.1:{port}/json)");
    }

    // 等效于宿主启动时从 config.toml 解析出的 Config（这里用默认值 + 可选命令行覆盖）。
    let config = Config {
        avoid_icons: options.avoid_icons,
        ..Default::default()
    };
    let shared: Arc<SettingsShared> = SettingsShared::new(config);
    let initial = shared.config();
    println!(
        "[demo] initial_config avoid_icons={} hover_time={}",
        initial.avoid_icons, initial.lyrics.hover_time
    );

    let started = Instant::now();
    let mut window: WebSettingsWindow = match web_settings::show(Arc::clone(&shared)) {
        Ok(window) => window,
        Err(error) => {
            let (kind, detail) = describe_error(&error);
            eprintln!(
                "[demo] show_failed kind={kind} elapsed_ms={} detail={detail}",
                started.elapsed().as_millis()
            );
            let code = match error {
                WebSettingsError::RuntimeUnavailable(_) => EXIT_RUNTIME_UNAVAILABLE,
                WebSettingsError::Create(_) => EXIT_CREATE_FAILED,
            };
            std::process::exit(code);
        }
    };
    println!(
        "[demo] show_ok hwnd={:?} show_ms={} visible={} (窗口在页面 ready 后才 ShowWindow)",
        window.hwnd(),
        started.elapsed().as_millis(),
        window.is_visible()
    );

    let mut last = shared.config();
    let mut was_visible = window.is_visible();
    let mut visible_at: Option<Instant> = None;
    let mut change_count: u32 = 0;
    let mut quit = false;
    let mut diag_tick: u64 = 0;
    let mut last_diag_at = Instant::now() - Duration::from_secs(2);
    let mut action_counts = [0u64; 4];
    let save_path = std::env::var_os("MEOWODY_DEMO_SAVE_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("meowody-web-settings-demo-{}.json", std::process::id())));
    let _ = std::fs::remove_file(&save_path);
    println!("[demo] demo_save_path={}", save_path.display());
    let mut demo_save_pending = false;
    let mut last_dirty_at = Instant::now();

    while window.is_alive() && !quit {
        if let Some(_dirty) = shared.take_dirty() {
            demo_save_pending = true;
            last_dirty_at = Instant::now();
            shared.set_save_state(SaveState::Saving);
        }
        if shared.take_retry_save() {
            demo_save_pending = true;
            last_dirty_at = Instant::now() - Duration::from_millis(500);
            shared.set_save_state(SaveState::Saving);
        }
        if demo_save_pending && last_dirty_at.elapsed() >= Duration::from_millis(400) {
            let result = serde_json::to_vec_pretty(&shared.config())
                .map_err(|e| e.to_string())
                .and_then(|bytes| std::fs::write(&save_path, bytes).map_err(|e| e.to_string()));
            match result {
                Ok(()) => {
                    demo_save_pending = false;
                    shared.set_save_state(SaveState::Saved);
                    println!("[demo] demo_save_ok path={}", save_path.display());
                }
                Err(error) => {
                    last_dirty_at = Instant::now();
                    println!("[demo] demo_save_failed error={error}");
                    shared.set_save_state(SaveState::Failed(error));
                }
            }
        }
        for action in shared.take_actions() {
            let idx = match action {
                SettingsAction::ExportDiagnostics => 0,
                SettingsAction::OpenLogFolder => 1,
                SettingsAction::ShowAbout => 2,
                SettingsAction::RetryHotkeys => 3,
            };
            action_counts[idx] += 1;
            println!(
                "[demo] diagnostic_action action={action:?} total={} (demo 仅消费队列并回写摘要，不弹窗/不开资源管理器)",
                action_counts[idx]
            );
            last_diag_at = Instant::now() - Duration::from_secs(2);
        }

        if window.is_visible() && last_diag_at.elapsed() >= Duration::from_secs(1) {
            last_diag_at = Instant::now();
            diag_tick += 1;
            let c = shared.config();
            let customized = !c.media_bar.cover_glow;
            let custom_text = if customized {
                format!("已自定义 · 基于{}", c.media_bar.scene.label())
            } else {
                "未自定义".to_owned()
            };
            let diag_enabled = c.diagnostics.enabled;
            let text = format!(
                "Meowody {}（web_settings_demo 运行时摘要）\r\n媒体条风格：{}（{}）\r\n场景自定义状态：{}\r\n频谱样式：{}（{}）\r\n频谱采集：请求={}（demo 模拟，无真实采集线程）\r\n诊断采集开关：{}\r\n动作回执计数 export={} open_logs={} about={}\r\n摘要序号：tick={}（每 1 秒刷新）\r\n",
                env!("CARGO_PKG_VERSION"),
                c.media_bar.scene.label(),
                c.media_bar.scene.as_str(),
                custom_text,
                c.spectrum.style.label(),
                c.spectrum.style.as_str(),
                c.spectrum.capture_source.label(),
                diag_enabled,
                action_counts[0],
                action_counts[1],
                action_counts[2],
                diag_tick,
            );
            shared.set_diagnostics(text);
        }
        quit = !pump_messages();

        let visible = window.is_visible();
        if visible != was_visible {
            was_visible = visible;
            if visible {
                visible_at = Some(Instant::now());
                println!(
                    "[demo] window_visible at_ms={} (自 show() 起)",
                    started.elapsed().as_millis()
                );
            } else {
                println!("[demo] window_hidden at_ms={}", started.elapsed().as_millis());
            }
        }

        let current = shared.config();
        if current.avoid_icons != last.avoid_icons || current.lyrics.hover_time != last.lyrics.hover_time {
            change_count += 1;
            println!(
                "[demo] config_changed #{change_count} at_ms={} avoid_icons: {} -> {} | hover_time: {} -> {}",
                started.elapsed().as_millis(),
                last.avoid_icons,
                current.avoid_icons,
                last.lyrics.hover_time,
                current.lyrics.hover_time
            );
            last = current;
        }

        if let Some(limit) = options.auto_close_ms
            && started.elapsed().as_millis() >= u128::from(limit)
        {
            println!(
                "[demo] auto_close at_ms={} (--auto-close-ms {limit})",
                started.elapsed().as_millis()
            );
            window.destroy();
            break;
        }

        std::thread::sleep(Duration::from_millis(8));
    }

    // 正常关闭路径（标题栏 X / Esc）：窗口已由 WM_CLOSE→DestroyWindow 销毁，这里只做收尾确认。
    if window.is_alive() {
        println!("[demo] loop_exit reason=wm_quit still_alive=true");
        window.destroy();
    } else {
        println!(
            "[demo] loop_exit reason=window_closed at_ms={}",
            started.elapsed().as_millis()
        );
    }
    drop(window);

    if save_path.is_dir() {
        let _ = std::fs::remove_dir(&save_path);
    } else {
        let _ = std::fs::remove_file(&save_path);
    }
    let final_config = shared.config();
    println!(
        "[demo] final_config avoid_icons={} hover_time={} changes={} visible_at_ms={} exit={EXIT_OK}",
        final_config.avoid_icons,
        final_config.lyrics.hover_time,
        change_count,
        visible_at
            .map(|at| at.duration_since(started).as_millis().to_string())
            .unwrap_or_else(|| "none".to_string())
    );
}
