// SPDX-License-Identifier: GPL-3.0-only
//! 设置窗口 + 关于窗口（§8.7 / AC-4.7 / AC-6.4 / AC-6.5 / AC-NF1.6 / AC-NF5.1 / AC-NF7.4 / AC-L3）。
//!
//! # 为什么是原生 Win32 控件而不是自绘
//!
//! 媒体条本身必须自绘（它在任务栏里，用不了 Win32 控件）。**设置窗口不需要**：
//! 它不常开、不影响占用（关掉即销毁），而自绘一个带下拉框/复选框/多行文本的
//! 窗口要多写几百行布局与命中代码，还要自己处理键盘焦点与输入法。
//! 用系统控件还能免费得到高对比度模式、读屏器、DPI 缩放与中文输入法的正确行为。
//!
//! # 为什么是非模态
//!
//! 模态窗口会阻塞主循环里的消息派发（`DispatchMessageW` 不到设置窗口以外的地方），
//! 媒体条就不再刷新——而 AC-6.4 要求「切换方向后进度条位置连续、封面不重载」，
//! 那只有在主循环继续跑的前提下才能观察。所以设置窗口是**非模态**的：
//! 主循环照常 20 Hz 渲染，设置改动通过 [`SettingsShared`] 立即被会话看到。
//!
//! # 独占模式的说明（AC-4.7）
//!
//! 关于窗口里那句「独占模式不可捕获」不是免责文案，是有技术依据的：
//! `wasapi` 对「独占模式 + loopback」显式返回 `LoopbackWithExclusiveMode`
//! （M6 实测）。所以那句说明写的是事实。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use meowody_core::config::{
    BACKGROUND_STRENGTH_MAX_PERCENT, BACKGROUND_STRENGTH_MIN_PERCENT, BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT,
    BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT, BackgroundMaterial, BackgroundStyle, COVER_MARGIN_MAX_EPX,
    COVER_MARGIN_MIN_EPX, COVER_SPECTRUM_GAP_MAX_EPX, COVER_SPECTRUM_GAP_MIN_EPX, KARAOKE_FEATHER_MAX_PERCENT,
    KARAOKE_FEATHER_MIN_PERCENT, LYRIC_BOX_WIDTH_AUTO_EPX, LYRIC_BOX_WIDTH_MAX_EPX, LYRIC_BOX_WIDTH_MIN_EPX,
    LYRIC_EDGE_FADE_MAX_EPX, LYRIC_EDGE_FADE_MIN_EPX, LyricAlignment, LyricColorPreset, LyricMotionDuration,
    LyricSpacingPreset, NEXT_LINE_OFFSET_MAX_EPX, NEXT_LINE_OFFSET_MIN_EPX, SPECTRUM_LYRICS_GAP_MAX_EPX,
    SPECTRUM_LYRICS_GAP_MIN_EPX,
};
use meowody_core::{
    BAND_COUNT_MAX, BAND_COUNT_MIN, Config, ConversionMode, LYRIC_CUR_EPX_MAX, LYRIC_CUR_EPX_MIN,
    SPECTRUM_HEIGHT_MAX_PERCENT, SPECTRUM_HEIGHT_MIN_PERCENT, SPECTRUM_SAMPLE_HZ_MAX, SPECTRUM_SAMPLE_HZ_MIN,
    SPECTRUM_SENSITIVITY_MAX_PERCENT, SPECTRUM_SENSITIVITY_MIN_PERCENT, SpectrumCaptureSource, SpectrumColorSource,
    SpectrumStyle, ThemeMode,
};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, CreateFontW, DeleteObject, DrawTextW, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION,
    FONT_QUALITY, GetDC, HFONT, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::UI::Controls::SetScrollInfo;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_GROUPBOX, BS_PUSHBUTTON, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL,
    CBS_DROPDOWNLIST, CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, ES_AUTOVSCROLL, ES_MULTILINE,
    ES_READONLY, EnumChildWindows, GWLP_USERDATA, GetPropW, GetWindowLongPtrW, HMENU, IsWindowVisible, RegisterClassW,
    RemovePropW, SB_VERT, SCROLLINFO, SIF_PAGE, SIF_POS, SIF_RANGE, SW_ERASE, SW_HIDE, SW_INVALIDATE,
    SW_SCROLLCHILDREN, SW_SHOW, SW_SHOWNORMAL, ScrollWindowEx, SendMessageW, SetPropW, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED, WM_MOUSEWHEEL,
    WM_SETFONT, WM_SETTEXT, WM_SIZE, WM_VSCROLL, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_DLGMODALFRAME,
    WS_EX_TOOLWINDOW, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

/// 设置窗口里一次性的动作（不是配置项）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsAction {
    /// 把完整诊断写进日志（AC-NF5.1）。
    ExportDiagnostics,
    /// 打开日志所在文件夹。
    OpenLogFolder,
    /// 打开关于窗口。
    ShowAbout,
    /// v2.1 B3：快捷键页「重新尝试注册」—— 注销后重新注册全部固定热键。
    RetryHotkeys,
}

/// 自动保存状态（批次 3）：设置页右上角的保存胶囊据此显示「保存中 / 已自动保存 / 保存失败」。
///
/// 写入磁盘由主循环（`apply_settings` → `poll_save`）完成，UI 线程只读；失败时保留错误文案，
/// 用户点「重试」会调用 [`SettingsShared::request_retry_save`] 让主循环立刻再试一次。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SaveState {
    #[default]
    Saved,
    Saving,
    Failed(String),
}

impl SaveState {
    /// 协议里的状态名（`saved` / `saving` / `failed`）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Saving => "saving",
            Self::Failed(_) => "failed",
        }
    }

    /// 失败原因（只有 `Failed` 才有）。
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Failed(msg) => Some(msg.as_str()),
            _ => None,
        }
    }
}

/// 设置窗口与主循环共享的状态。
///
/// 主循环每次醒来调 [`SettingsShared::take_dirty`]，拿到新配置就应用并写盘；
/// 设置窗口在控件事件里调 [`SettingsShared::update`]，只改内存 + 置脏标记。
/// **写盘不在 UI 线程做**：`toml` 序列化 + 文件 IO 可能几十毫秒，
/// 那是渲染节拍的预算（AC-NF1.1）。
/// 设置页「播放来源」的一个当前候选（由会话层从 SMTC 快照生成）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SourceUiCandidate {
    pub key: String,
    pub source_id: String,
    pub source_app_id: String,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub recovering: bool,
    /// 当前白名单策略是否允许该来源。
    pub allowed: bool,
    /// 当前会话是否正选中它。
    pub selected: bool,
}

/// 设置页「播放来源」的实时只读状态（候选列表与手选状态）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaSourcesUiMeta {
    pub candidates: Vec<SourceUiCandidate>,
    pub selected_key: Option<String>,
    pub manual: bool,
    /// 已持久化的手选目标（归一化后的 `source_id`）。
    pub manual_source: Option<String>,
    /// 手选目标已配置但当前没有可用（未被白名单拦下）的匹配来源。
    pub waiting_manual: bool,
}

/// v2.1 U11：Rust 下发给设置页的真实 meta（方向 / 动效 / 高对比 / 热键状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsUiMeta {
    pub edge: String,
    pub direction_label: String,
    pub vertical: bool,
    pub reduce_motion: bool,
    pub high_contrast: bool,
    pub hotkey_status: String,
    /// v2.1 B3：快捷键页真实注册状态（已注册数 / 固定热键总数）。
    pub hotkeys_registered: u8,
    pub hotkeys_total: u8,
    /// S6：播放来源页的当前候选与手选状态。
    pub media_sources: MediaSourcesUiMeta,
}

impl Default for SettingsUiMeta {
    fn default() -> Self {
        Self {
            edge: "bottom".to_string(),
            direction_label: "自动 · 横排（底部）".to_string(),
            vertical: false,
            reduce_motion: false,
            high_contrast: false,
            hotkey_status: "已关闭（默认关闭）".to_string(),
            hotkeys_registered: 0,
            hotkeys_total: 5,
            media_sources: MediaSourcesUiMeta::default(),
        }
    }
}

#[derive(Debug)]
pub struct SettingsShared {
    config: Mutex<Config>,
    dirty: AtomicBool,
    /// 配置修订号：每次真的改了就 +1。WebView 设置窗用它判断要不要重新拉一份状态。
    revision: AtomicU64,
    /// 批次 3：自动保存状态（`Saved` / `Saving` / `Failed`）。
    save_state: Mutex<SaveState>,
    /// 用户点了「重试」：主循环下一拍立刻重新写盘，不等防抖。
    retry_save: AtomicBool,
    actions: Mutex<Vec<SettingsAction>>,
    /// 诊断文本（由会话在窗口可见时刷新，AC-NF1.6：窗口关着就完全不产生开销）。
    diagnostics: Mutex<String>,
    /// 日志目录（由会话写入真实路径；WebView 诊断页只读展示用，不进日志）。
    log_dir: Mutex<PathBuf>,
    /// 设置窗口内容区的竖向滚动偏移（物理像素）。批次 4 设置项较多，窗口本身不加高。
    scroll: AtomicI32,
    /// v2.1 U11：真实 meta（会话在主循环同步；设置页随 state 消费）。
    ui_meta: Mutex<SettingsUiMeta>,
}

impl SettingsShared {
    /// 用初始配置建共享状态。
    pub fn new(config: Config) -> Arc<Self> {
        Arc::new(Self {
            config: Mutex::new(config),
            dirty: AtomicBool::new(false),
            revision: AtomicU64::new(0),
            save_state: Mutex::new(SaveState::Saved),
            retry_save: AtomicBool::new(false),
            actions: Mutex::new(Vec::new()),
            diagnostics: Mutex::new(String::new()),
            log_dir: Mutex::new(default_log_dir()),
            scroll: AtomicI32::new(0),
            ui_meta: Mutex::new(SettingsUiMeta::default()),
        })
    }

    /// v2.1 U11：写入真实 meta；有变化才递增 revision 让设置页 500ms 轮询刷新。
    pub fn set_ui_meta(&self, meta: SettingsUiMeta) {
        let changed = match self.ui_meta.lock() {
            Ok(mut m) => {
                if *m == meta {
                    false
                } else {
                    *m = meta;
                    true
                }
            }
            Err(p) => {
                let mut m = p.into_inner();
                if *m == meta {
                    false
                } else {
                    *m = meta;
                    true
                }
            }
        };
        if changed {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn ui_meta(&self) -> SettingsUiMeta {
        self.ui_meta.lock().map(|m| m.clone()).unwrap_or_default()
    }

    /// 取一份配置副本。
    ///
    /// 锁中毒时用 `into_inner()` 恢复真实数据，与 `with()`/`update()` 一致（M-16）：
    /// 绝不能 `unwrap_or_default()` 返回默认配置——否则下一次 `save_config`
    /// （含退出保存）会把用户 `config.toml` 整份覆盖成默认值。
    pub fn config(&self) -> Config {
        match self.config.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// 读一个字段（不克隆整个配置）。
    pub fn with<R>(&self, f: impl FnOnce(&Config) -> R) -> R {
        let guard = match self.config.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        f(&guard)
    }

    /// 改配置并置脏。
    ///
    /// 返回是否真的变了（没变就不置脏，避免用户点一下下拉框但选的是同一项时白写盘）。
    pub fn update(&self, f: impl FnOnce(&mut Config)) -> bool {
        let mut guard = match self.config.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let before = guard.clone();
        f(&mut guard);
        if *guard == before {
            return false;
        }
        drop(guard);
        self.set_save_state(SaveState::Saving);
        self.dirty.store(true, Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// 取出「需要写盘」的配置（没有改动时返回 `None` 并清掉脏标记）。
    pub fn take_dirty(&self) -> Option<Config> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        Some(self.config())
    }

    /// 是否有未写盘的改动（用于退出前强制保存）。
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// 配置修订号（只增不减）。
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// 读当前自动保存状态。
    pub fn save_state(&self) -> SaveState {
        self.save_state.lock().map(|s| s.clone()).unwrap_or(SaveState::Saved)
    }

    /// 更新自动保存状态（由主循环在开始写盘 / 写完 / 失败时调用）。
    pub fn set_save_state(&self, state: SaveState) {
        let changed = match self.save_state.lock() {
            Ok(mut s) => {
                if *s == state {
                    false
                } else {
                    *s = state;
                    true
                }
            }
            Err(p) => {
                let mut s = p.into_inner();
                if *s == state {
                    false
                } else {
                    *s = state;
                    true
                }
            }
        };
        // 修订号也随保存状态递增：WebView 设置页的 500 ms 轮询据此重新拉一份状态。
        if changed {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// 请求主循环立刻重试一次写盘。
    pub fn request_retry_save(&self) {
        self.retry_save.store(true, Ordering::Release);
    }

    /// 取走「重试写盘」请求。
    pub fn take_retry_save(&self) -> bool {
        self.retry_save.swap(false, Ordering::AcqRel)
    }

    /// 记一个一次性动作。
    pub fn push_action(&self, action: SettingsAction) {
        if let Ok(mut v) = self.actions.lock() {
            v.push(action);
        }
    }

    /// 取走全部动作。
    pub fn take_actions(&self) -> Vec<SettingsAction> {
        self.actions
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }

    /// 更新诊断文本（只在设置窗口可见时调用）。
    pub fn set_diagnostics(&self, text: String) {
        if let Ok(mut d) = self.diagnostics.lock() {
            *d = text;
        }
    }

    /// 读诊断文本。
    pub fn diagnostics(&self) -> String {
        self.diagnostics.lock().map(|d| d.clone()).unwrap_or_default()
    }

    pub fn set_log_dir(&self, dir: PathBuf) {
        if let Ok(mut d) = self.log_dir.lock() {
            *d = dir;
        }
    }

    pub fn log_dir(&self) -> PathBuf {
        self.log_dir
            .lock()
            .map(|d| d.clone())
            .unwrap_or_else(|_| default_log_dir())
    }

    /// 当前滚动偏移（物理像素，非负）。
    pub fn scroll_offset(&self) -> i32 {
        self.scroll.load(Ordering::Acquire).max(0)
    }

    /// 记录滚动偏移。
    pub fn set_scroll_offset(&self, offset: i32) {
        self.scroll.store(offset.max(0), Ordering::Release);
    }
}

fn default_log_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Meowody")
        .join("logs")
}

/// 设置界面错误。
#[derive(Debug, Clone)]
pub struct SettingsError(pub String);

impl SettingsError {
    /// 窗口已打开（WM_CLOSE 只隐藏不销毁，再次打开应聚焦刷新，而不是报「失败」）。
    pub const ALREADY_OPEN: &'static str = "设置窗口已经打开";

    /// 判断是否是「已打开」变体（P2-25）。
    pub fn is_already_open(&self) -> bool {
        self.0 == Self::ALREADY_OPEN
    }
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "设置窗口：{}", self.0)
    }
}

impl std::error::Error for SettingsError {}

// ---- 控件 ID ----
const ID_THEME: i32 = 1002;
const ID_SPECTRUM_ON: i32 = 1003;
const ID_BANDS: i32 = 1004;
const ID_LYRICS_ON: i32 = 1005;
const ID_OFFLINE: i32 = 1006;
const ID_CONVERSION: i32 = 1007;
const ID_DIAG_TEXT: i32 = 1008;
const ID_EXPORT: i32 = 1009;
const ID_OPEN_LOG: i32 = 1010;
const ID_ABOUT: i32 = 1011;
const ID_CLOSE: i32 = 1012;
/// 「诊断采集」开关（AC-NF1.6「诊断页可分别关闭」）。
const ID_DIAG_ON: i32 = 1013;
/// A-6 外观可调项。ID 接在 1013 之后，不占用 2000+ 的静态文本段。
const ID_LYRIC_FONT: i32 = 1014;
const ID_AVOID_ICONS: i32 = 1015;
/// 批次 4：间距档位（复用历史圆盘转速控件号 1016）。1017（原快进步长）已随右键前进/后退菜单退役，号段留空不复用。
const ID_SPACING_PRESET: i32 = 1016;
/// 批次 1 文本处理开关。
const ID_FILTER_CREDITS: i32 = 1018;
const ID_FILTER_PLACEHOLDERS: i32 = 1019;
const ID_HIDE_KANA: i32 = 1020;
const ID_HIDE_BRACKETS: i32 = 1021;
/// 批次 2 频谱分组：样式、显示高度、灵敏度、采样频率、相对增益、取色来源、采集源。
/// 从 1022 起连续分配，避开静态文本段（2000+）与关于窗口按钮（3001）。
const ID_SPECTRUM_STYLE: i32 = 1022;
const ID_SPECTRUM_HEIGHT: i32 = 1023;
const ID_SPECTRUM_SENSITIVITY: i32 = 1024;
const ID_SPECTRUM_SAMPLE_HZ: i32 = 1025;
const ID_SPECTRUM_RELATIVE_GAIN: i32 = 1026;
const ID_SPECTRUM_COLOR_SOURCE: i32 = 1027;
const ID_SPECTRUM_CAPTURE_SOURCE: i32 = 1028;
/// 批次 3 歌词：逐字擦亮（开关 / 过渡带 / 双色 / 双层不透明度）与对齐居中。
/// 从 1029 起连续分配，避开静态文本段（2000+）与关于窗口按钮（3001）。
const ID_KARAOKE_ON: i32 = 1029;
const ID_KARAOKE_FEATHER: i32 = 1030;
const ID_KARAOKE_LIT_COLOR: i32 = 1031;
const ID_KARAOKE_REST_COLOR: i32 = 1032;
const ID_KARAOKE_LIT_OPACITY: i32 = 1033;
const ID_KARAOKE_REST_OPACITY: i32 = 1034;
const ID_LYRIC_ALIGNMENT: i32 = 1035;
const ID_LYRIC_CENTER_LAST_ONLY: i32 = 1036;
const ID_LYRIC_ANIMATE_CENTERING: i32 = 1037;
/// 批次 4：组件间距（6 个微调）+ 整列过渡（开关 / 时长）。接在批次 3 之后连续分配。
const ID_COVER_SPECTRUM_GAP: i32 = 1038;
const ID_SPECTRUM_LYRICS_GAP: i32 = 1039;
const ID_LYRIC_BOX_WIDTH: i32 = 1040;
const ID_NEXT_LINE_OFFSET: i32 = 1041;
const ID_COVER_MARGIN: i32 = 1042;
const ID_LYRIC_EDGE_FADE: i32 = 1043;
const ID_MOTION_TRANSITION: i32 = 1044;
const ID_MOTION_DURATION: i32 = 1045;
/// 批次 5：任务栏磨砂背景（材质 / 空闲显示 / 底色层 / 封面纹理层 / 纹理透明度 / 背景浓度 / 风格）。
/// 接在批次 4 之后连续分配，避开静态文本段（2000+）与关于窗口按钮（3001）。
const ID_BG_MATERIAL: i32 = 1046;
const ID_BG_KEEP_IDLE: i32 = 1047;
const ID_BG_BASE_LAYER: i32 = 1048;
const ID_BG_COVER_TEXTURE: i32 = 1049;
const ID_BG_TEXTURE_OPACITY: i32 = 1050;
const ID_BG_STRENGTH: i32 = 1051;
const ID_BG_STYLE: i32 = 1052;
/// 批次 6：附加项开关（全局快捷键 / 无歌词结果缓存）。
/// 接在批次 5 之后连续分配（1053 / 1056）；1054–1055 原两个取色开关已删除，号段留空不复用。
/// 避开静态文本段（2000+）与关于窗口按钮（3001）。
const ID_HOTKEYS_ENABLED: i32 = 1053;
const ID_CACHE_NO_LYRICS: i32 = 1056;
/// 「全局快捷键」开关下方的可见说明（两行，放在滚动内容末端）。
///
/// 必须与热键实现（`sync_hotkeys` 注册的组合键）保持一致：全局快捷键默认关闭，开启后
/// 这 5 个组合键全部生效（Ctrl+Alt+H 显隐整个歌词浮窗；Ctrl+Alt+L 等同设置里「显示歌词」）。
const HOTKEY_NOTE_TEXT: &str = "默认热键：Ctrl+Alt+Space 播放/暂停；Ctrl+Alt+←/→ 上一首/下一首\r\n　　　　　Ctrl+Alt+H 显示/隐藏歌词窗口；Ctrl+Alt+L 歌词开/关";
/// 静态文本（只需要显示，不回应通知）。
const ID_STATIC_BASE: i32 = 2000;

/// 关于窗口的「确定」按钮。
const ID_ABOUT_OK: i32 = 3001;

/// 窗口类名。
const SETTINGS_CLASS: &str = "Meowody.Settings";
const ABOUT_CLASS: &str = "Meowody.About";

// ---- 关于窗口的版式（Epx，实际用时过 `scaled`）----
// 这些数字只描述**相对关系**，绝对尺寸由 `about_layout` 按文字实测高度算出。
/// 四周留白。
const ABOUT_PAD: i32 = 16;
/// 正文宽度。
const ABOUT_TEXT_W: i32 = 452;
/// 正文与按钮之间的间隙。
const ABOUT_GAP: i32 = 14;
/// 按钮尺寸。
const ABOUT_BTN_W: i32 = 96;
const ABOUT_BTN_H: i32 = 26;

/// 量出关于窗口正文的实际高度（Px）。
///
/// 公共给 `show_about` 定窗口尺寸、给 `build_about_controls` 定标签尺寸，
/// 两处用同一个数才不会「窗口比内容矮」。
fn about_label_height(dpi: u32) -> i32 {
    // SAFETY: 只建一个临时字体量一下，量完立刻删。
    unsafe {
        let font = create_ui_font(dpi);
        let h = measure_text_height(&about_text(env!("CARGO_PKG_VERSION")), font, dpi, ABOUT_TEXT_W);
        let _ = DeleteObject(HGDIOBJ(font.0));
        // 至少给一行的高度，否则量失败时窗口会塌成一条缝。
        h.max(scaled(20, dpi))
    }
}

/// 设计稿尺寸（96 dpi 下的 Px，即 Epx）。
const DESIGN_W: i32 = 470;
/// 布局（96 dpi）：
/// - 外观 y=8..208（200）
/// - 音频频谱 y=214..374（160，两列 5 行）
/// - 歌词 y=382..616（234，两列最多 8 行，行距 26；批次 3 新增 3 个复选框 + 6 个下拉框）
/// - 诊断 y=626..830（204）
/// - 批次 4「间距与滚动」y=836..1124，位于初始可视区下方，通过右侧滚动条 / 滚轮查看。
/// - 批次 5「任务栏磨砂背景」y=1136..1384，同样位于初始可视区下方，通过右侧滚动条 / 滚轮查看。
/// - 批次 6「附加项」y=1396..1542（146：2 个开关 + 2 行热键说明），同样滚动查看。
///
/// 客户区高保持 842（不超过 850 预算）；底部「关于 / 关闭」条固定不随内容滚动。
const DESIGN_H: i32 = 842;
/// 底部固定按钮条高度（含 12 Px 底边距）：滚动视口止于按钮上方。
const BOTTOM_BAR_H: i32 = 36;
/// 可滚动内容区总高（96 dpi）。批次 6 分组底部 1542 + 12 底边距。
const DESIGN_CONTENT_H: i32 = 1554;

/// 把 96 dpi 的设计坐标换算到当前 dpi。
///
/// **必须过 [`meowody_core::dpi_or_base`]**：`GetDpiForWindow` 在窗口尚未
/// 完全就绪（或跨会话查询失败）时返回 0，而 `px_from_epx(v, 0)` 恒为 0，
/// 会把每个控件都建成 0×0 —— 用户看到的是一个空窗口。
fn scaled(v: i32, dpi: u32) -> i32 {
    meowody_core::px_from_epx(v, meowody_core::dpi_or_base(dpi))
}

/// 转为宽字符串（带结尾 NUL）。
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A-6：下拉框第 `idx` 项对应的配置值（带夹取，防止越界项写出非法配置）。
///
/// 四个可调项都是「从 MIN 开始的连续整数」，映射规则相同，抽一个通用函数：
/// `value = MIN + idx`，再夹回 `[MIN, MAX]`。
/// 抽成纯函数是为了单测夹取——下拉框被自动化/输入法塞进一个越界 index 时，
/// 不能把 255 这样的值写进配置（那会在渲染时溢出）。
fn combo_value(idx: usize, min: u8, max: u8) -> u8 {
    (min as usize).saturating_add(idx).min(max as usize) as u8
}

/// A-6：配置值对应的下拉框 index（构建与同步共用，保证两处措辞一致）。
fn combo_index_for(value: u8, min: u8, max: u8) -> usize {
    (value.clamp(min, max) - min) as usize
}

/// 枚举值在 `ALL` 里的位置（构建/同步共用，保证选项顺序与配置值一一对应）。
fn enum_index<T: PartialEq>(all: &[T], value: &T) -> Option<usize> {
    all.iter().position(|item| item == value)
}

/// 下拉第 `idx` 项对应的枚举值；越界 index 返回 `None`，事件里直接忽略，
/// 不会把非法值写进配置。
fn enum_at<T: Copy>(all: &[T], idx: usize) -> Option<T> {
    all.get(idx).copied()
}

/// 频谱显示高度（%）的档位步长。
const SPECTRUM_HEIGHT_STEP: u8 = 5;
/// 频谱灵敏度（%）的档位步长（10% 一档：10..=150 共 15 档）。
const SPECTRUM_SENSITIVITY_STEP: u8 = 10;
/// 采样频率（Hz）的档位步长。
const SPECTRUM_SAMPLE_HZ_STEP: u8 = 1;

/// 离散档位下拉第 `idx` 项对应的配置值。
///
/// 从 `min` 起按 `step` 递增，结果夹在 `[min, max]`；`idx` 越界（含 `usize::MAX`）
/// 时返回 `max`，不会因算术溢出写出范围外的值。
fn stepped_value(idx: usize, min: u8, max: u8, step: u8) -> u8 {
    if step == 0 {
        return min.min(max);
    }
    let raw = (min as usize).saturating_add(idx.saturating_mul(step as usize));
    raw.min(max as usize) as u8
}

/// 配置值对应的离散档位 index。
///
/// 先把 `value` 夹到 `[min, max]`，再四舍五入到最近的档位（不越出最后一档）。
/// 与 [`stepped_value`] 在所有合法档位值上互逆；配置里出现非整档值或越界值时
/// 仍能选中最近的可显示档位。
fn stepped_index_for(value: u8, min: u8, max: u8, step: u8) -> usize {
    if step == 0 || max <= min {
        return 0;
    }
    let v = value.clamp(min, max);
    let offset = (v - min) as usize;
    let step = step as usize;
    let last = ((max - min) as usize) / step;
    ((offset + step / 2) / step).min(last)
}

/// 批次 3：擦亮过渡带宽度档位（%，0 = 整字硬切）。全部落在配置合法区间 0..=50% 内。
const KARAOKE_FEATHER_OPTIONS: [u8; 7] = [0, 5, 10, 15, 20, 30, 50];

/// 批次 3：已唱 / 未唱层不透明度档位（批次 8 解耦后为绝对百分比，无「跟随主题」）。
const KARAOKE_OPACITY_OPTIONS: [u8; 7] = [100, 90, 80, 70, 60, 50, 30];

/// 过渡带宽度下拉第 `idx` 项对应的配置值；越界 index 返回 `None`，事件里忽略。
fn feather_value(idx: usize) -> Option<u8> {
    KARAOKE_FEATHER_OPTIONS.get(idx).copied()
}

/// 过渡带宽度配置值对应的下拉 index（最近档位，先夹在合法区间内）。
///
/// 与 [`feather_value`] 在所有档位值上互逆；配置里出现非整档值时选最近档位
/// （距离相同取较小档），越界值先夹到 `[KARAOKE_FEATHER_MIN_PERCENT, KARAOKE_FEATHER_MAX_PERCENT]`。
fn feather_index_for(value: u8) -> usize {
    let v = value.clamp(KARAOKE_FEATHER_MIN_PERCENT, KARAOKE_FEATHER_MAX_PERCENT);
    let mut best = 0usize;
    let mut best_diff = u8::MAX;
    for (i, &opt) in KARAOKE_FEATHER_OPTIONS.iter().enumerate() {
        let diff = opt.abs_diff(v);
        if diff < best_diff {
            best_diff = diff;
            best = i;
        }
    }
    best
}

/// 不透明度下拉第 `idx` 项对应的配置值；越界 index 返回 `None`，事件里忽略。
fn opacity_value(idx: usize) -> Option<u8> {
    KARAOKE_OPACITY_OPTIONS.get(idx).copied()
}

/// 不透明度配置值对应的下拉 index：优先精确档位，非整档值时选最接近的
/// 百分比档位（距离相同取较高档），越界值自然落到最近档。
fn opacity_index_for(value: u8) -> usize {
    let mut best: Option<usize> = None;
    let mut best_diff = u8::MAX;
    for (i, &p) in KARAOKE_OPACITY_OPTIONS.iter().enumerate() {
        let diff = p.abs_diff(value);
        if diff < best_diff {
            best_diff = diff;
            best = Some(i);
        }
    }
    best.unwrap_or(0)
}

/// 过渡带宽度下拉的显示文字：0 明确写「关闭（整字硬切）」，其余显示百分比。
fn feather_label(value: u8) -> String {
    if value == 0 {
        "关闭（整字硬切）".to_owned()
    } else {
        format!("{value}%")
    }
}

/// 不透明度下拉的显示文字：百分比。
fn opacity_label(value: u8) -> String {
    format!("{value}%")
}

// ---- 批次 4：间距与整列过渡选项 ----

/// 固定歌词框宽度的档位步长（Epx）。0 表示「自动」（不固定框宽）。
const LYRIC_BOX_WIDTH_STEP: u16 = 16;
/// 固定宽度档位数量：1 个「自动」+ 15 个固定宽度（96..=320 每 16 Epx 一档）。
const LYRIC_BOX_WIDTH_OPTIONS: usize = 16;

/// 歌词框宽度下拉第 `idx` 项对应的配置值；`idx` 越界返回 `None`。
fn lyric_box_width_value(idx: usize) -> Option<u16> {
    if idx >= LYRIC_BOX_WIDTH_OPTIONS {
        return None;
    }
    if idx == 0 {
        return Some(LYRIC_BOX_WIDTH_AUTO_EPX);
    }
    Some(
        LYRIC_BOX_WIDTH_MIN_EPX
            .saturating_add((idx as u16 - 1).saturating_mul(LYRIC_BOX_WIDTH_STEP))
            .min(LYRIC_BOX_WIDTH_MAX_EPX),
    )
}

/// 歌词框宽度配置值对应的下拉 index：0 或越界到自动档，否则选最近的固定档。
fn lyric_box_width_index_for(value: u16) -> usize {
    if value == LYRIC_BOX_WIDTH_AUTO_EPX || value < LYRIC_BOX_WIDTH_MIN_EPX {
        return 0;
    }
    let clamped = value.min(LYRIC_BOX_WIDTH_MAX_EPX);
    // 宽度上限 320 Epx 超过 u8，不能复用 u8 版 stepped_index_for（会溢出成 64）。
    let last = ((LYRIC_BOX_WIDTH_MAX_EPX - LYRIC_BOX_WIDTH_MIN_EPX) / LYRIC_BOX_WIDTH_STEP) as usize;
    let offset = clamped - LYRIC_BOX_WIDTH_MIN_EPX;
    1 + (((offset + LYRIC_BOX_WIDTH_STEP / 2) / LYRIC_BOX_WIDTH_STEP) as usize).min(last)
}

/// 歌词框宽度下拉的显示文字。
fn lyric_box_width_label(value: u16) -> String {
    if value == LYRIC_BOX_WIDTH_AUTO_EPX {
        "自动（随布局）".to_owned()
    } else {
        format!("{value} Epx")
    }
}

// ---- 批次 5：任务栏磨砂背景选项 ----

/// 纹理透明度 / 背景浓度下拉的档位步长（%）。
///
/// 0..=100 每 5% 一档，共 21 档；`stepped_value` / `stepped_index_for` 负责夹取与取整。
const BACKGROUND_PERCENT_STEP: u8 = 5;

/// 设置窗口可滚动内容区总高（96 dpi）。
fn scroll_content_height() -> i32 {
    DESIGN_CONTENT_H
}

/// 设置窗口滚动视口高度（96 dpi）：客户区减去底部固定的按钮条。
fn scroll_viewport_height() -> i32 {
    DESIGN_H - BOTTOM_BAR_H
}

/// 滚动上限（96 dpi 设计单位）。内容不超过视口时为 0。
fn scroll_max_epx() -> i32 {
    (scroll_content_height() - scroll_viewport_height()).max(0)
}

/// 窗口实例。
pub struct SettingsWindow {
    hwnd: HWND,
    dpi: u32,
    shared: Arc<SettingsShared>,
}

impl std::fmt::Debug for SettingsWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsWindow")
            .field("visible", &self.is_visible())
            .field("dpi", &self.dpi)
            .finish_non_exhaustive()
    }
}

/// 创建窗口时通过 `CREATESTRUCTW::lpCreateParams` 传进去的上下文。
struct CreateCtx {
    shared: Arc<SettingsShared>,
}

impl SettingsWindow {
    /// 创建（并显示）设置窗口。已存在则只把它提到前台。
    pub fn show(shared: Arc<SettingsShared>) -> Result<Self, SettingsError> {
        // 已经有一个就激活它，不要再建第二个。
        if let Some(h) = find_existing(SETTINGS_CLASS) {
            // SAFETY: 句柄来自 FindWindowW，窗口存在期间有效；ShowWindow 不转移所有权。
            unsafe {
                let _ = ShowWindow(h, SW_SHOWNORMAL);
            }
            return Err(SettingsError(SettingsError::ALREADY_OPEN.into()));
        }

        let hinstance = module_instance()?;
        register_class(SETTINGS_CLASS, settings_wndproc, hinstance)?;

        let ctx = Box::into_raw(Box::new(CreateCtx {
            shared: Arc::clone(&shared),
        }));
        let class = wide(SETTINGS_CLASS);
        let title = wide("Meowody 设置");
        let dpi = system_dpi();
        // WS_VSCROLL：批次 4 起内容区高于窗口，右侧滚动条由 update_scrollbar 维护。
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VSCROLL;
        // 设计尺寸是**客户区**尺寸，换算出窗口尺寸再建窗口。
        let (w, h) = client_to_window_size(DESIGN_W, DESIGN_H, style, dpi);

        // SAFETY: 全部参数都是本进程持有的有效指针/句柄；窗口销毁前 ctx 由 WM_DESTROY 释放。
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_DLGMODALFRAME,
                windows::core::PCWSTR(class.as_ptr()),
                windows::core::PCWSTR(title.as_ptr()),
                style,
                CW_USEDEFAULT_I32,
                CW_USEDEFAULT_I32,
                w,
                h,
                None,
                None,
                Some(hinstance),
                Some(ctx.cast()),
            )
        };
        let hwnd = match hwnd {
            Ok(h) => h,
            Err(e) => {
                // 建窗口失败：ctx 没有被任何人接管，必须自己收回。
                // SAFETY: ctx 是上面 Box::into_raw 出来、还没有被 WM_CREATE 取走的指针。
                unsafe { drop(Box::from_raw(ctx)) };
                return Err(SettingsError(format!("创建窗口失败：{e}")));
            }
        };

        // SAFETY: hwnd 有效。
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        }

        Ok(Self { hwnd, dpi, shared })
    }

    /// 窗口是否可见。
    pub fn is_visible(&self) -> bool {
        // SAFETY: 只读查询，窗口句柄由 self 持有。
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    /// 把窗口提到前台。
    pub fn focus(&self) {
        // SAFETY: 句柄有效；ShowWindow 不转移所有权。
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNORMAL);
        }
    }

    /// 从共享状态刷新控件（外部改了配置时调用）。
    pub fn refresh(&self) {
        sync_controls(self.hwnd, &self.shared);
    }

    /// 把诊断文本推进控件。
    pub fn update_diagnostics(&self) {
        let text = self.shared.diagnostics();
        if text.is_empty() {
            return;
        }
        let p = match text_box_ptr(self.hwnd) {
            Some(p) => p,
            None => return,
        };
        let buf = wide(&text);
        // SAFETY: 控件句柄在本窗口生命周期内有效；buf 是本地 Vec，调用期间存活。
        unsafe {
            SendMessageW(p, WM_SETTEXT, Some(WPARAM(0)), Some(LPARAM(buf.as_ptr() as isize)));
        }
    }

    /// 关闭并销毁。
    pub fn destroy(&mut self) {
        if !self.hwnd.is_invalid() {
            // SAFETY: 句柄由 self 独占持有，销毁后立刻置空。
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND::default();
        }
    }
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// `CW_USEDEFAULT` 的 i32 形式（windows crate 里是 u16 常量，建窗口的参数是 i32）。
const CW_USEDEFAULT_I32: i32 = 0x8000_0000u32 as i32;

/// 取本模块的实例句柄。
fn module_instance() -> Result<HINSTANCE, SettingsError> {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    // SAFETY: 传 None 取本进程主模块，无前置条件。
    let h = unsafe { GetModuleHandleW(None) }.map_err(|e| SettingsError(format!("取模块句柄失败：{e}")))?;
    Ok(h.into())
}

/// 系统 dpi（窗口创建前的初值；之后以 `GetDpiForWindow` 为准）。
fn system_dpi() -> u32 {
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    // SAFETY: 无参数查询。
    let d = unsafe { GetDpiForSystem() };
    meowody_core::dpi_or_base(d)
}

/// 按 dpi 建一套界面字体。
///
/// # Safety
///
/// 返回的 `HFONT` 由调用方负责 `DeleteObject`。
unsafe fn create_ui_font(dpi: u32) -> HFONT {
    let height = -scaled(12, dpi); // 9pt ≈ 12px @96dpi
    let face = wide("Microsoft YaHei UI");
    // SAFETY: face 是有效宽字符串；CreateFontW 复制所需内容，不保留指针。
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            FONT_CHARSET(1), // DEFAULT_CHARSET：按系统默认字符集，中文环境下是 GB2312
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(0),
            0,
            windows::core::PCWSTR(face.as_ptr()),
        )
    }
}

/// 量出这段文字用这个字体排版后需要多高（逻辑像素）。
///
/// # 为什么必须量而不是估
///
/// 关于窗口的正文是 20 行、每行长度不一的中文。第一版把标签高度写死 300，
/// 实际需要约 336，最后一行被裁成半截（当时截图可见）。
/// 换字体、换字号、换 DPI、改一个字的文案都会让「写死的数」失效，
/// 所以这里用 `DrawTextW` + `DT_CALCRECT` 让系统按**当前字体**算真实高度。
///
/// # Safety
///
/// 标准 GDI 测量；`font` 必须有效，句柄在本函数内选回并释放 DC。
unsafe fn measure_text_height(text: &str, font: HFONT, dpi: u32, width: i32) -> i32 {
    let work = wide(text);
    // SAFETY: 取屏幕 DC 只为测量，用完立刻 Release。
    unsafe {
        let screen = GetDC(None);
        let old = SelectObject(screen, HGDIOBJ(font.0));
        let mut rect = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: scaled(width, dpi),
            bottom: 0,
        };
        // DT_CALCRECT(0x400) 只算不画；DT_WORDBREAK(0x10) 允许按宽度折行。
        // 类型在 Graphics::Gdi 下（不是 WindowsAndMessaging）。
        let flags = windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(0x400 | 0x10);
        let _ = DrawTextW(screen, &mut work.clone(), &mut rect, flags);
        SelectObject(screen, old);
        ReleaseDC(None, screen);
        // 折行后 rect 的 bottom 就是需要的行高；再留一行余量给不同 DPI 的取整。
        rect.bottom - rect.top
    }
}

/// 把一个**客户区**尺寸换算成**窗口**尺寸。
///
/// # 为什么必须换算
///
/// `CreateWindowExW` 的 `nWidth`/`nHeight` 是**窗口**尺寸，包含标题栏和边框；
/// 而所有控件坐标是相对**客户区**的。直接拿客户区尺寸去建窗口，标题栏
/// 会吃掉几十像素——关于窗口第一版就是这样把「确定」按钮挤出可见区域的
/// （按钮在 y=320，客户区实际只有 356-39=317 高）。设置窗口只是碰巧
/// 还放得下，属于同一个 bug 的运气版本，一起修。
///
/// # Safety
///
/// 纯计算，无副作用。
fn client_to_window_size(
    w: i32,
    h: i32,
    style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
    dpi: u32,
) -> (i32, i32) {
    let mut r = windows::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: scaled(w, dpi),
        bottom: scaled(h, dpi),
    };
    // SAFETY: 纯计算；失败时 r 不变。
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::AdjustWindowRectEx(&mut r, style, false, WS_EX_DLGMODALFRAME);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// 注册窗口类（重复注册返回失败，忽略即可）。
fn register_class(
    name: &str,
    proc_: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    hinstance: HINSTANCE,
) -> Result<(), SettingsError> {
    let cls = wide(name);
    let wc = WNDCLASSW {
        style: Default::default(),
        lpfnWndProc: Some(proc_),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: Default::default(),
        hCursor: Default::default(),
        // COLOR_BTNFACE(15) 是对话框的标准底色。
        // **不能留默认值**：那等于「本类没有背景画刷」，窗口永远不擦除自己，
        // 先把屏幕上的历史像素露出来（实测截图里透出了后面的编辑器窗口）。
        // 系统画刷不需要释放。
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(
            ((COLOR_BTNFACE.0 as usize) + 1) as *mut core::ffi::c_void,
        ),
        lpszMenuName: windows::core::PCWSTR::null(),
        lpszClassName: windows::core::PCWSTR(cls.as_ptr()),
    };
    // SAFETY: wc 里的字符串指针在调用期间有效；RegisterClassW 会复制类名。
    let atom = unsafe { RegisterClassW(&wc) };
    if atom == 0 {
        // 已经注册过（重复打开设置窗口）时也会返回 0，不是错误。
        return Ok(());
    }
    Ok(())
}

/// 找已存在的同类窗口。
fn find_existing(class: &str) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    let c = wide(class);
    // SAFETY: 只读查询；返回的句柄在窗口存活期间有效。
    unsafe { FindWindowW(windows::core::PCWSTR(c.as_ptr()), None).ok() }
}

// ---- 窗口过程 ----

/// 设置窗口一行滚动的设计高度（Epx）。
const SCROLL_LINE_EPX: i32 = 28;

/// 按当前 DPI 把滚动条范围和位置同步到窗口。内容不溢出时范围退化为 0，滚动条隐藏。
///
/// # Safety
///
/// `hwnd` 必须是本模块创建且尚未销毁的窗口。
unsafe fn update_scrollbar(hwnd: HWND) {
    // SAFETY: 只读查询本窗口的 dpi。
    let dpi = meowody_core::dpi_or_base(unsafe { GetDpiForWindow(hwnd) });
    let max = scaled(scroll_max_epx(), dpi).max(0);
    let view = scaled(scroll_viewport_height(), dpi).max(1);
    let content = scaled(scroll_content_height(), dpi).max(1);
    let shared = unsafe { window_shared(hwnd) };
    let current = shared.as_ref().map(|s| s.scroll_offset().min(max)).unwrap_or(0);
    if let Some(s) = &shared {
        s.set_scroll_offset(current);
    }
    let si = SCROLLINFO {
        cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
        fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
        nMin: 0,
        nMax: content - 1,
        nPage: view as u32,
        nPos: current,
        nTrackPos: 0,
    };
    // SAFETY: si 是本地初始化完整的 SCROLLINFO；窗口句柄有效。
    unsafe {
        SetScrollInfo(hwnd, SB_VERT, &si, true);
    }
}

/// 把内容滚动到绝对偏移 `target`（物理像素，自动夹在 `[0, max]`）。
///
/// 只移动滚动视口内的子控件；底部固定的「关于 / 关闭」按钮在视口之外，保持不动。
///
/// # Safety
///
/// `hwnd` 必须是本模块创建且尚未销毁的窗口。
unsafe fn scroll_to(hwnd: HWND, target: i32) {
    let Some(shared) = (unsafe { window_shared(hwnd) }) else {
        return;
    };
    // SAFETY: 只读查询本窗口的 dpi。
    let dpi = meowody_core::dpi_or_base(unsafe { GetDpiForWindow(hwnd) });
    let max = scaled(scroll_max_epx(), dpi).max(0);
    let current = shared.scroll_offset().min(max);
    let target = target.clamp(0, max);
    if target == current {
        return;
    }
    let dy = target - current;
    // 视口矩形：`SW_SCROLLCHILDREN` 滚动的是与 **prcScroll** 相交的子窗口；
    // prcScroll=None 即整个客户区，会把底部固定的「关于 / 关闭」按钮条
    // （设计 y=806 起，在视口 0..806 之外）一起移走，而 prcClip 只裁剪受影响的
    // 设备位、挡不住子窗口滚动（M-13）。因此把视口传给 prcScroll、prcClip 置 None。
    let viewport = windows::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: scaled(DESIGN_W, dpi),
        bottom: scaled(scroll_viewport_height(), dpi),
    };
    // 向下滚动 target > current 时，内容需上移（dy 为负），因此传入 -dy。
    // SAFETY: viewport 是本地有效矩形；hwnd 有效。
    unsafe {
        let _ = ScrollWindowEx(
            hwnd,
            0,
            -dy,
            Some(&viewport),
            None,
            None,
            None,
            SW_SCROLLCHILDREN | SW_INVALIDATE | SW_ERASE,
        );
    }
    shared.set_scroll_offset(target);
    // SAFETY: hwnd 有效。
    unsafe {
        update_scrollbar(hwnd);
    }
}

/// 按鼠标滚轮 delta 滚动若干行（正 delta 向上）。
///
/// # Safety
///
/// `hwnd` 必须是本模块创建且尚未销毁的窗口。
unsafe fn scroll_wheel(hwnd: HWND, wheel_delta: i32) {
    if wheel_delta == 0 {
        return;
    }
    // SAFETY: 只读查询本窗口的 dpi。
    let dpi = meowody_core::dpi_or_base(unsafe { GetDpiForWindow(hwnd) });
    let line = scaled(SCROLL_LINE_EPX, dpi).max(1);
    // 标准滚轮一格 120；高精度滚轮按比例换算并保留整数像素。
    let pixels = (wheel_delta as f32 / 120.0 * 3.0 * line as f32).round() as i32;
    let Some(shared) = (unsafe { window_shared(hwnd) }) else {
        return;
    };
    let target = shared.scroll_offset().saturating_sub(pixels);
    // SAFETY: hwnd 有效。
    unsafe {
        scroll_to(hwnd, target);
    }
}

/// 设置窗口的窗口过程。
///
/// # Safety
///
/// 由系统在窗口消息里调用，参数按 Win32 约定。
unsafe extern "system" fn settings_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            // SAFETY: lparam 指向 CREATESTRUCTW；lpCreateParams 是 show() 里 Box::into_raw 的 ctx。
            let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            let ctx = cs.lpCreateParams as *mut CreateCtx;
            if !ctx.is_null() {
                // SAFETY: ctx 是 show() 里泄漏出来的唯一指针，这里接管所有权。
                let ctx = unsafe { Box::from_raw(ctx) };
                let shared = Arc::clone(&ctx.shared);
                // 把 Arc 存进窗口，窗口销毁时由 WM_DESTROY 取回。
                let leaked = Arc::into_raw(shared);
                // SAFETY: 存到 GWLP_USERDATA，只在本窗口的 wndproc 里读回。
                unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, leaked as isize) };
                // SAFETY: hwnd 正在 WM_CREATE 中，句柄有效。
                let st = build_state(hwnd);
                // P1-19：把 `BuildState.font` 挂在窗口属性上，WM_DESTROY 时统一
                // DeleteObject（WM_SETFONT 不转移 HFONT 所有权，原先从未释放）。
                unsafe {
                    let prop = windows::core::w!("MeowodyBuildStateFont");
                    let _ = SetPropW(hwnd, prop, Some(windows::Win32::Foundation::HANDLE(st.font.0)));
                }
                unsafe { build_controls(hwnd, &st) };
                // SAFETY: 控件已建好，按当前客户区初始化滚动条范围。
                unsafe { update_scrollbar(hwnd) };
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // SAFETY: lparam 指向建议的新矩形（4 个 i32）。
            let r = unsafe { &*(lparam.0 as *const [i32; 4]) };
            let dpi = (wparam.0 & 0xFFFF) as u32;
            // SAFETY: 句柄有效；矩形来自系统建议。
            unsafe {
                let _ = SetWindowPos(hwnd, None, r[0], r[1], r[2] - r[0], r[3] - r[1], Default::default());
                relayout_controls(hwnd, dpi);
                if let Some(shared) = window_shared(hwnd) {
                    shared.set_scroll_offset(0);
                }
                update_scrollbar(hwnd);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            // SAFETY: hwnd 有效；客户区变化时刷新滚动条页面大小。
            unsafe { update_scrollbar(hwnd) };
            LRESULT(0)
        }
        WM_VSCROLL => {
            let code = (wparam.0 & 0xFFFF) as i32;
            // 不依赖 SB_* 常量的具体整数类型：这些值由 Win32 文档固定。
            const SB_LINEUP: i32 = 0;
            const SB_LINEDOWN: i32 = 1;
            const SB_PAGEUP: i32 = 2;
            const SB_PAGEDOWN: i32 = 3;
            const SB_THUMBPOSITION: i32 = 4;
            const SB_THUMBTRACK: i32 = 5;
            const SB_TOP: i32 = 6;
            const SB_BOTTOM: i32 = 7;
            // SAFETY: 只读查询本窗口 dpi 与共享状态。
            let dpi = meowody_core::dpi_or_base(unsafe { GetDpiForWindow(hwnd) });
            let line = scaled(SCROLL_LINE_EPX, dpi).max(1);
            let view = scaled(scroll_viewport_height(), dpi).max(1);
            let page = (view - line).max(line);
            let max = scaled(scroll_max_epx(), dpi).max(0);
            let current = unsafe { window_shared(hwnd) }
                .map(|s| s.scroll_offset().min(max))
                .unwrap_or(0);
            let target = match code {
                SB_LINEUP => current - line,
                SB_LINEDOWN => current + line,
                SB_PAGEUP => current - page,
                SB_PAGEDOWN => current + page,
                SB_THUMBPOSITION | SB_THUMBTRACK => ((wparam.0 >> 16) & 0xFFFF) as i32,
                SB_TOP => 0,
                SB_BOTTOM => max,
                _ => current,
            };
            // SAFETY: hwnd 有效。
            unsafe { scroll_to(hwnd, target) };
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // wParam 高 16 位是带符号的滚轮增量（一格 120）。
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
            // SAFETY: hwnd 有效。
            unsafe { scroll_wheel(hwnd, delta) };
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            let ctl = HWND(lparam.0 as *mut core::ffi::c_void);
            // 下拉框的「选中项改变」是 CBN_SELCHANGE(1)，复选/单选是 BN_CLICKED(0)。
            // SAFETY: 下面这些调用只读写本窗口的控件。
            unsafe {
                handle_control_event(hwnd, id, code, ctl);
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => {
            // 静态文本与编辑框用窗口默认底色，不做自定义（跟随系统主题）。
            // SAFETY: 交给 DefWindowProc 处理是安全的默认行为。
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            // 关窗只隐藏：下次打开时保留用户刚才的浏览位置，且不丢控件状态。
            // SAFETY: 句柄有效；隐藏不销毁。
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // P1-19：释放挂在窗口属性上的 BuildState.font（WM_SETFONT 不转移所有权）。
            unsafe {
                let prop = windows::core::w!("MeowodyBuildStateFont");
                let old = GetPropW(hwnd, prop);
                if !old.is_invalid() {
                    let _ = RemovePropW(hwnd, prop);
                    let _ = DeleteObject(windows::Win32::Graphics::Gdi::HGDIOBJ(old.0));
                }
            }
            // SAFETY: 取回 WM_CREATE 里存的 Arc 并释放引用计数。
            let p = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
            if p != 0 {
                // SAFETY: p 是 WM_CREATE 里 Arc::into_raw 的指针，只释放一次。
                unsafe { drop(Arc::from_raw(p as *const SettingsShared)) };
                // SAFETY: 清空避免二次释放。
                unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: 默认处理。
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// 建控件时需要的上下文。
struct BuildState {
    dpi: u32,
    font: HFONT,
}

fn build_state(hwnd: HWND) -> BuildState {
    // SAFETY: 只读查询本窗口的 dpi。
    let dpi = meowody_core::dpi_or_base(unsafe { GetDpiForWindow(hwnd) });
    // SAFETY: 创建本窗口所有控件共用的字体；由窗口销毁时统一释放。
    let font = unsafe { create_ui_font(dpi) };
    BuildState { dpi, font }
}

/// 建全部子控件。
///
/// # Safety
///
/// `hwnd` 必须正在 `WM_CREATE` 中且有效。
unsafe fn build_controls(hwnd: HWND, st: &BuildState) {
    let shared = unsafe { window_shared(hwnd) };
    let config = match &shared {
        Some(s) => s.config(),
        None => Config::default(),
    };

    let y = |v: i32| scaled(v, st.dpi);
    let x = |v: i32| scaled(v, st.dpi);

    // ---- 分组框 + 标签 ----
    let groups = [
        (x(10), y(8), x(446), y(200), "外观"),
        (x(10), y(214), x(446), y(160), "音频频谱"),
        (x(10), y(382), x(446), y(234), "歌词"),
        (x(10), y(626), x(446), y(204), "诊断"),
        (x(10), y(836), x(446), y(288), "间距与滚动"),
        (x(10), y(1136), x(446), y(248), "任务栏磨砂背景"),
        (x(10), y(1396), x(446), y(146), "附加项"),
    ];
    for (i, (gx, gy, gw, gh, text)) in groups.iter().enumerate() {
        unsafe {
            create_ctl(
                hwnd,
                "BUTTON",
                BS_GROUPBOX,
                (*gx, *gy, *gw, *gh),
                text,
                ID_STATIC_BASE + i as i32,
                st,
            );
        }
    }

    // ---- 外观 ----
    unsafe {
        // 外观页不再展示已删除项，配色主题上移到分组首行（与其它分组首行留白一致）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(34), x(90), y(20)),
            "配色主题",
            ID_STATIC_BASE + 11,
            st,
        );
        create_combo(hwnd, (x(116), y(28), x(140), y(160)), ID_THEME, st);
        for m in ThemeMode::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_THEME),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = ThemeMode::ALL.iter().position(|m| *m == config.theme).unwrap_or(0);
        SendMessageW(combo(hwnd, ID_THEME), CB_SETCURSEL, Some(WPARAM(idx)), Some(LPARAM(0)));

        // A-6 四个可调项（2026-12-11 用户裁决）：
        // 每一项都直接改 Config 字段，会话层 take_dirty 后应用到渲染/行为。
        // ① 歌词字号：只调当前行，下一行恒 −3（Config::lyric_next_epx；v1.11.1 用户反馈）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(92), x(90), y(20)),
            "歌词字号",
            ID_STATIC_BASE + 20,
            st,
        );
        create_combo(hwnd, (x(116), y(86), x(90), y(100)), ID_LYRIC_FONT, st);
        for n in LYRIC_CUR_EPX_MIN..=LYRIC_CUR_EPX_MAX {
            let t = wide(&n.to_string());
            SendMessageW(
                combo(hwnd, ID_LYRIC_FONT),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(t.as_ptr() as isize)),
            );
        }
        let idx = combo_index_for(config.lyric_cur_epx, LYRIC_CUR_EPX_MIN, LYRIC_CUR_EPX_MAX);
        SendMessageW(
            combo(hwnd, ID_LYRIC_FONT),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(214), y(92), x(230), y(20)),
            "下一行恒小 3；范围 15–23",
            ID_STATIC_BASE + 21,
            st,
        );

        // ② 图标避让开关：关掉后 host 恒用 480 档，不随任务栏图标占用缩放。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(120), x(300), y(20)),
            "图标避让（关掉后恒用最长档）",
            ID_AVOID_ICONS,
            st,
        );
        check(hwnd, ID_AVOID_ICONS, config.avoid_icons);
    }

    // ---- 频谱 ----
    //
    // 批次 2：频谱分组所有用户可见项都在这里暴露。布局为两列紧凑 5 行
    // （96 dpi 下 y=232,258,284,310,336，行距 26；控件高 20，下拉框 rect 高度
    // 是下拉列表最大高度，沿用既有约定）。顺序按阅读顺序先行后列，
    // WS_TABSTOP 下拉框的创建顺序即 Tab 顺序。
    unsafe {
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(232), x(150), y(20)),
            "显示频谱",
            ID_SPECTRUM_ON,
            st,
        );
        check(hwnd, ID_SPECTRUM_ON, config.spectrum.enabled);

        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(220), y(232), x(224), y(20)),
            "相对增益（自动抬升安静曲目）",
            ID_SPECTRUM_RELATIVE_GAIN,
            st,
        );
        check(hwnd, ID_SPECTRUM_RELATIVE_GAIN, config.spectrum.relative_gain);

        // 第 2 行：样式 | 取色来源
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(264), x(90), y(20)),
            "样式",
            ID_STATIC_BASE + 25,
            st,
        );
        create_combo(hwnd, (x(116), y(258), x(90), y(140)), ID_SPECTRUM_STYLE, st);
        for m in SpectrumStyle::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_SPECTRUM_STYLE),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&SpectrumStyle::ALL, &config.spectrum.style).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_SPECTRUM_STYLE),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(220), y(264), x(78), y(20)),
            "取色来源",
            ID_STATIC_BASE + 29,
            st,
        );
        create_combo(hwnd, (x(302), y(258), x(142), y(100)), ID_SPECTRUM_COLOR_SOURCE, st);
        for m in SpectrumColorSource::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_SPECTRUM_COLOR_SOURCE),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&SpectrumColorSource::ALL, &config.spectrum.color_source).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_SPECTRUM_COLOR_SOURCE),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 3 行：频谱柱数 | 采样频率
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(290), x(90), y(20)),
            "频谱柱数",
            ID_STATIC_BASE + 13,
            st,
        );
        create_combo(hwnd, (x(116), y(284), x(90), y(200)), ID_BANDS, st);
        for n in BAND_COUNT_MIN..=BAND_COUNT_MAX {
            let s = wide(&n.to_string());
            SendMessageW(
                combo(hwnd, ID_BANDS),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = (config.spectrum.band_count.clamp(BAND_COUNT_MIN, BAND_COUNT_MAX) - BAND_COUNT_MIN) as usize;
        SendMessageW(combo(hwnd, ID_BANDS), CB_SETCURSEL, Some(WPARAM(idx)), Some(LPARAM(0)));

        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(220), y(290), x(78), y(20)),
            "采样频率",
            ID_STATIC_BASE + 28,
            st,
        );
        create_combo(hwnd, (x(302), y(284), x(142), y(240)), ID_SPECTRUM_SAMPLE_HZ, st);
        for n in (SPECTRUM_SAMPLE_HZ_MIN..=SPECTRUM_SAMPLE_HZ_MAX).step_by(SPECTRUM_SAMPLE_HZ_STEP as usize) {
            let s = wide(&format!("{n} Hz"));
            SendMessageW(
                combo(hwnd, ID_SPECTRUM_SAMPLE_HZ),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = stepped_index_for(
            config.spectrum.sample_hz,
            SPECTRUM_SAMPLE_HZ_MIN,
            SPECTRUM_SAMPLE_HZ_MAX,
            SPECTRUM_SAMPLE_HZ_STEP,
        );
        SendMessageW(
            combo(hwnd, ID_SPECTRUM_SAMPLE_HZ),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 4 行：显示高度 | 灵敏度
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(316), x(90), y(20)),
            "显示高度",
            ID_STATIC_BASE + 26,
            st,
        );
        create_combo(hwnd, (x(116), y(310), x(90), y(240)), ID_SPECTRUM_HEIGHT, st);
        for n in (SPECTRUM_HEIGHT_MIN_PERCENT..=SPECTRUM_HEIGHT_MAX_PERCENT).step_by(SPECTRUM_HEIGHT_STEP as usize) {
            let s = wide(&format!("{n}%"));
            SendMessageW(
                combo(hwnd, ID_SPECTRUM_HEIGHT),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = stepped_index_for(
            config.spectrum.height_percent,
            SPECTRUM_HEIGHT_MIN_PERCENT,
            SPECTRUM_HEIGHT_MAX_PERCENT,
            SPECTRUM_HEIGHT_STEP,
        );
        SendMessageW(
            combo(hwnd, ID_SPECTRUM_HEIGHT),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(220), y(316), x(78), y(20)),
            "灵敏度",
            ID_STATIC_BASE + 27,
            st,
        );
        create_combo(hwnd, (x(302), y(310), x(142), y(260)), ID_SPECTRUM_SENSITIVITY, st);
        for n in (SPECTRUM_SENSITIVITY_MIN_PERCENT..=SPECTRUM_SENSITIVITY_MAX_PERCENT)
            .step_by(SPECTRUM_SENSITIVITY_STEP as usize)
        {
            let s = wide(&format!("{n}%"));
            SendMessageW(
                combo(hwnd, ID_SPECTRUM_SENSITIVITY),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = stepped_index_for(
            config.spectrum.sensitivity_percent,
            SPECTRUM_SENSITIVITY_MIN_PERCENT,
            SPECTRUM_SENSITIVITY_MAX_PERCENT,
            SPECTRUM_SENSITIVITY_STEP,
        );
        SendMessageW(
            combo(hwnd, ID_SPECTRUM_SENSITIVITY),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 5 行：采集源（整行，选项文案较长）+ 实验回落提示
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(342), x(90), y(20)),
            "采集源",
            ID_STATIC_BASE + 30,
            st,
        );
        create_combo(hwnd, (x(116), y(336), x(210), y(100)), ID_SPECTRUM_CAPTURE_SOURCE, st);
        for m in SpectrumCaptureSource::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_SPECTRUM_CAPTURE_SOURCE),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&SpectrumCaptureSource::ALL, &config.spectrum.capture_source).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_SPECTRUM_CAPTURE_SOURCE),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(332), y(342), x(112), y(20)),
            "实验失败自动回落",
            ID_STATIC_BASE + 31,
            st,
        );
    }

    // ---- 歌词 ----
    //
    // 批次 3：歌词区改为两列紧凑 8 行（96 dpi 行距 26，与频谱页一致）。
    // 批次 0/1 的控件全部保留，只重排坐标，给逐字擦亮与对齐居中腾出位置：
    // 行 y = 398,424,450,476 是复选框，y = 502,528,554,580 是下拉框（标签 +6）。
    // WS_TABSTOP 控件的创建顺序即 Tab 顺序，按行从上到下、从左到右。
    unsafe {
        // 第 1 行：显示歌词 | 逐字擦亮 | 居中柔和过渡
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(398), x(124), y(20)),
            "显示歌词",
            ID_LYRICS_ON,
            st,
        );
        check(hwnd, ID_LYRICS_ON, config.lyrics.enabled);
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(152), y(398), x(124), y(20)),
            "逐字擦亮",
            ID_KARAOKE_ON,
            st,
        );
        check(hwnd, ID_KARAOKE_ON, config.lyrics.karaoke.enabled);
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(282), y(398), x(164), y(20)),
            "居中柔和过渡",
            ID_LYRIC_ANIMATE_CENTERING,
            st,
        );
        check(hwnd, ID_LYRIC_ANIMATE_CENTERING, config.lyrics.layout.animate_centering);

        // 第 2 行：完全离线模式（长文案，独占一行）。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(424), x(420), y(20)),
            "完全离线模式（不检索网络歌词）",
            ID_OFFLINE,
            st,
        );
        check(hwnd, ID_OFFLINE, config.lyrics.offline);

        // 第 3 行：批次 1 文本过滤开关（默认值与既有观感一致）。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(450), x(204), y(20)),
            "过滤署名信息（总开关）",
            ID_FILTER_CREDITS,
            st,
        );
        check(hwnd, ID_FILTER_CREDITS, config.lyrics.text.filter_credits);
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(234), y(450), x(212), y(20)),
            "过滤占位文本",
            ID_FILTER_PLACEHOLDERS,
            st,
        );
        check(hwnd, ID_FILTER_PLACEHOLDERS, config.lyrics.text.filter_placeholders);

        // 第 4 行：批次 1 注音 / 括号隐藏开关。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(476), x(204), y(20)),
            "隐藏假名注音",
            ID_HIDE_KANA,
            st,
        );
        check(hwnd, ID_HIDE_KANA, config.lyrics.text.hide_kana_annotations);
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(234), y(476), x(212), y(20)),
            "隐藏所有括号标注",
            ID_HIDE_BRACKETS,
            st,
        );
        check(hwnd, ID_HIDE_BRACKETS, config.lyrics.text.hide_bracket_annotations);

        // 第 5 行：繁简转换 | 歌词对齐（批次 3b）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(508), x(60), y(20)),
            "繁简转换",
            ID_STATIC_BASE + 15,
            st,
        );
        create_combo(hwnd, (x(86), y(502), x(140), y(160)), ID_CONVERSION, st);
        for m in ConversionMode::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_CONVERSION),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&ConversionMode::ALL, &config.lyrics.conversion).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_CONVERSION),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(234), y(508), x(64), y(20)),
            "歌词对齐",
            ID_STATIC_BASE + 36,
            st,
        );
        create_combo(hwnd, (x(302), y(502), x(142), y(100)), ID_LYRIC_ALIGNMENT, st);
        for m in LyricAlignment::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_LYRIC_ALIGNMENT),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&LyricAlignment::ALL, &config.lyrics.layout.alignment).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_LYRIC_ALIGNMENT),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 6 行：已唱颜色 | 未唱颜色（批次 3a；12 个颜色预设：原 6 项 + 新增 6 项，
        // 下拉高度按 12 项放大，保证全部颜色无需滚动即可看到）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(534), x(60), y(20)),
            "已唱颜色",
            ID_STATIC_BASE + 32,
            st,
        );
        create_combo(hwnd, (x(86), y(528), x(140), y(240)), ID_KARAOKE_LIT_COLOR, st);
        for m in LyricColorPreset::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_KARAOKE_LIT_COLOR),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&LyricColorPreset::ALL, &config.lyrics.karaoke.lit_color).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_KARAOKE_LIT_COLOR),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(234), y(534), x(64), y(20)),
            "未唱颜色",
            ID_STATIC_BASE + 33,
            st,
        );
        create_combo(hwnd, (x(302), y(528), x(142), y(240)), ID_KARAOKE_REST_COLOR, st);
        for m in LyricColorPreset::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_KARAOKE_REST_COLOR),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&LyricColorPreset::ALL, &config.lyrics.karaoke.rest_color).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_KARAOKE_REST_COLOR),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 7 行：已唱不透明度 | 未唱不透明度（批次 8 解耦：绝对百分比，无「跟随主题」）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(560), x(82), y(20)),
            "已唱不透明度",
            ID_STATIC_BASE + 34,
            st,
        );
        create_combo(hwnd, (x(108), y(554), x(118), y(200)), ID_KARAOKE_LIT_OPACITY, st);
        for o in KARAOKE_OPACITY_OPTIONS.iter() {
            let s = wide(&opacity_label(*o));
            SendMessageW(
                combo(hwnd, ID_KARAOKE_LIT_OPACITY),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = opacity_index_for(config.lyrics.karaoke.lit_opacity);
        SendMessageW(
            combo(hwnd, ID_KARAOKE_LIT_OPACITY),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(234), y(560), x(94), y(20)),
            "未唱不透明度",
            ID_STATIC_BASE + 35,
            st,
        );
        create_combo(hwnd, (x(332), y(554), x(112), y(200)), ID_KARAOKE_REST_OPACITY, st);
        for o in KARAOKE_OPACITY_OPTIONS.iter() {
            let s = wide(&opacity_label(*o));
            SendMessageW(
                combo(hwnd, ID_KARAOKE_REST_OPACITY),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = opacity_index_for(config.lyrics.karaoke.rest_opacity);
        SendMessageW(
            combo(hwnd, ID_KARAOKE_REST_OPACITY),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 8 行：过渡带宽度 | 只在最后一句居中（批次 3b）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(586), x(64), y(20)),
            "过渡带宽度",
            ID_STATIC_BASE + 37,
            st,
        );
        create_combo(hwnd, (x(86), y(580), x(140), y(160)), ID_KARAOKE_FEATHER, st);
        for f in KARAOKE_FEATHER_OPTIONS.iter() {
            let s = wide(&feather_label(*f));
            SendMessageW(
                combo(hwnd, ID_KARAOKE_FEATHER),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = feather_index_for(config.lyrics.karaoke.feather_percent);
        SendMessageW(
            combo(hwnd, ID_KARAOKE_FEATHER),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(234), y(580), x(212), y(20)),
            "只在最后一句居中",
            ID_LYRIC_CENTER_LAST_ONLY,
            st,
        );
        check(hwnd, ID_LYRIC_CENTER_LAST_ONLY, config.lyrics.layout.center_last_only);
    }

    // ---- 诊断 ----
    //
    // AC-NF1.6 要求「诊断页可分别关闭」。原生回退窗只有一个复选框
    // 「采集诊断信息」，它**同时**写 `diagnostics.enabled` 与 `diagnostics.to_log`
    // （关掉采集时也停止写日志，避免半开状态）；Web 设置页才提供两个独立开关。
    // 因此在 Web 页只关其中一个后再打开原生窗并点这个复选框，会把两个标志一起改写——
    // 这是有意的简化（原生窗只是 WebView2 不可用时的回退），行为在此记录避免误改。
    unsafe {
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(644), x(200), y(20)),
            "采集诊断信息",
            ID_DIAG_ON,
            st,
        );
        check(hwnd, ID_DIAG_ON, config.diagnostics.enabled);
        let edit = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            windows::core::w!("EDIT"),
            windows::core::w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | WS_BORDER
                | WS_TABSTOP
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(edit_style() as u32),
            x(22),
            y(668),
            x(422),
            y(96),
            Some(hwnd),
            Some(HMENU(ID_DIAG_TEXT as isize as *mut core::ffi::c_void)),
            None,
            None,
        );
        if let Ok(h) = edit {
            SendMessageW(h, WM_SETFONT, Some(WPARAM(st.font.0 as usize)), Some(LPARAM(1)));
        }

        create_ctl(
            hwnd,
            "BUTTON",
            BS_PUSHBUTTON,
            (x(22), y(776), x(130), y(24)),
            "导出诊断到日志",
            ID_EXPORT,
            st,
        );
        create_ctl(
            hwnd,
            "BUTTON",
            BS_PUSHBUTTON,
            (x(160), y(776), x(130), y(24)),
            "打开日志文件夹",
            ID_OPEN_LOG,
            st,
        );
        create_ctl(
            hwnd,
            "BUTTON",
            BS_PUSHBUTTON,
            (x(22), y(806), x(96), y(24)),
            "关于",
            ID_ABOUT,
            st,
        );
        create_ctl(
            hwnd,
            "BUTTON",
            BS_PUSHBUTTON,
            (x(348), y(806), x(96), y(24)),
            "关闭",
            ID_CLOSE,
            st,
        );
    }

    // ---- 批次 4：组件间距与整列过渡 ----
    //
    // 这一组位于初始视口下方（y=836..1124），通过设置窗口右侧滚动条或滚轮查看；
    // 底部「关于 / 关闭」条固定。所有数值改动经 SettingsShared::update 写回
    // Config，Config::validate 负责把越界值自动夹回安全范围。
    unsafe {
        // 第 1 行：间距档位（紧凑 / 均衡 / 信息丰富）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(858), x(90), y(20)),
            "间距档位",
            ID_STATIC_BASE + 22,
            st,
        );
        create_combo(hwnd, (x(116), y(852), x(120), y(140)), ID_SPACING_PRESET, st);
        for p in LyricSpacingPreset::ALL.iter() {
            let s = wide(p.label());
            SendMessageW(
                combo(hwnd, ID_SPACING_PRESET),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&LyricSpacingPreset::ALL, &config.lyrics.spacing.preset).unwrap_or(1);
        SendMessageW(
            combo(hwnd, ID_SPACING_PRESET),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 2 行：封面 ↔ 频谱的微调间距（叠加在档位之上）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(884), x(90), y(20)),
            "封面–频谱",
            ID_STATIC_BASE + 38,
            st,
        );
        create_combo(hwnd, (x(116), y(878), x(120), y(140)), ID_COVER_SPECTRUM_GAP, st);
        for n in COVER_SPECTRUM_GAP_MIN_EPX..=COVER_SPECTRUM_GAP_MAX_EPX {
            let t = wide(&format!("{n} Epx"));
            SendMessageW(
                combo(hwnd, ID_COVER_SPECTRUM_GAP),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(t.as_ptr() as isize)),
            );
        }
        let idx = combo_index_for(
            config.lyrics.spacing.cover_spectrum_gap_epx,
            COVER_SPECTRUM_GAP_MIN_EPX,
            COVER_SPECTRUM_GAP_MAX_EPX,
        );
        SendMessageW(
            combo(hwnd, ID_COVER_SPECTRUM_GAP),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 3 行：频谱 ↔ 歌词的微调间距。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(910), x(90), y(20)),
            "频谱–歌词",
            ID_STATIC_BASE + 39,
            st,
        );
        create_combo(hwnd, (x(116), y(904), x(120), y(140)), ID_SPECTRUM_LYRICS_GAP, st);
        for n in SPECTRUM_LYRICS_GAP_MIN_EPX..=SPECTRUM_LYRICS_GAP_MAX_EPX {
            let t = wide(&format!("{n} Epx"));
            SendMessageW(
                combo(hwnd, ID_SPECTRUM_LYRICS_GAP),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(t.as_ptr() as isize)),
            );
        }
        let idx = combo_index_for(
            config.lyrics.spacing.spectrum_lyrics_gap_epx,
            SPECTRUM_LYRICS_GAP_MIN_EPX,
            SPECTRUM_LYRICS_GAP_MAX_EPX,
        );
        SendMessageW(
            combo(hwnd, ID_SPECTRUM_LYRICS_GAP),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 4 行：固定歌词框宽度（0 = 自动随布局）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(936), x(90), y(20)),
            "歌词框宽度",
            ID_STATIC_BASE + 40,
            st,
        );
        create_combo(hwnd, (x(116), y(930), x(120), y(200)), ID_LYRIC_BOX_WIDTH, st);
        for i in 0..LYRIC_BOX_WIDTH_OPTIONS {
            let Some(v) = lyric_box_width_value(i) else { continue };
            let t = wide(&lyric_box_width_label(v));
            SendMessageW(
                combo(hwnd, ID_LYRIC_BOX_WIDTH),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(t.as_ptr() as isize)),
            );
        }
        let idx = lyric_box_width_index_for(config.lyrics.spacing.lyric_box_width_epx);
        SendMessageW(
            combo(hwnd, ID_LYRIC_BOX_WIDTH),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 5 行：下一行相对当前行的错开量。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(962), x(90), y(20)),
            "下一行错开",
            ID_STATIC_BASE + 41,
            st,
        );
        create_combo(hwnd, (x(116), y(956), x(120), y(140)), ID_NEXT_LINE_OFFSET, st);
        for n in NEXT_LINE_OFFSET_MIN_EPX..=NEXT_LINE_OFFSET_MAX_EPX {
            let t = wide(&format!("{n} Epx"));
            SendMessageW(
                combo(hwnd, ID_NEXT_LINE_OFFSET),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(t.as_ptr() as isize)),
            );
        }
        let idx = combo_index_for(
            config.lyrics.spacing.next_line_offset_epx,
            NEXT_LINE_OFFSET_MIN_EPX,
            NEXT_LINE_OFFSET_MAX_EPX,
        );
        SendMessageW(
            combo(hwnd, ID_NEXT_LINE_OFFSET),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 6 行：封面四周留白。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(988), x(90), y(20)),
            "封面四周留白",
            ID_STATIC_BASE + 42,
            st,
        );
        create_combo(hwnd, (x(116), y(982), x(120), y(140)), ID_COVER_MARGIN, st);
        for n in COVER_MARGIN_MIN_EPX..=COVER_MARGIN_MAX_EPX {
            let t = wide(&format!("{n} Epx"));
            SendMessageW(
                combo(hwnd, ID_COVER_MARGIN),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(t.as_ptr() as isize)),
            );
        }
        let idx = combo_index_for(
            config.lyrics.spacing.cover_margin_epx,
            COVER_MARGIN_MIN_EPX,
            COVER_MARGIN_MAX_EPX,
        );
        SendMessageW(
            combo(hwnd, ID_COVER_MARGIN),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 7 行：歌词槽末端渐隐带长度。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(1014), x(90), y(20)),
            "末端渐隐带",
            ID_STATIC_BASE + 43,
            st,
        );
        create_combo(hwnd, (x(116), y(1008), x(120), y(180)), ID_LYRIC_EDGE_FADE, st);
        // 0、8、16、...、64：步长 8 Epx，共 9 档。
        for i in 0..=8usize {
            let v = stepped_value(i, LYRIC_EDGE_FADE_MIN_EPX, LYRIC_EDGE_FADE_MAX_EPX, 8);
            let t = wide(&format!("{v} Epx"));
            SendMessageW(
                combo(hwnd, ID_LYRIC_EDGE_FADE),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(t.as_ptr() as isize)),
            );
        }
        let idx = stepped_index_for(
            config.lyrics.spacing.lyric_edge_fade_epx,
            LYRIC_EDGE_FADE_MIN_EPX,
            LYRIC_EDGE_FADE_MAX_EPX,
            8,
        );
        SendMessageW(
            combo(hwnd, ID_LYRIC_EDGE_FADE),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 8 行：整列平滑过渡开关。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(1040), x(300), y(20)),
            "换行时整列平滑滚动",
            ID_MOTION_TRANSITION,
            st,
        );
        check(hwnd, ID_MOTION_TRANSITION, config.lyrics.motion.transition_enabled);

        // 第 9 行：过渡时长档位（短 / 标准 / 长）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(1066), x(90), y(20)),
            "动画时长",
            ID_STATIC_BASE + 44,
            st,
        );
        create_combo(hwnd, (x(116), y(1060), x(120), y(120)), ID_MOTION_DURATION, st);
        for d in LyricMotionDuration::ALL.iter() {
            let s = wide(d.label());
            SendMessageW(
                combo(hwnd, ID_MOTION_DURATION),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&LyricMotionDuration::ALL, &config.lyrics.motion.duration).unwrap_or(1);
        SendMessageW(
            combo(hwnd, ID_MOTION_DURATION),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 底部说明文字：位于滚动内容末端。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(1094), x(422), y(22)),
            "间距单位为 Epx；越界值自动夹回安全范围，滚轮或右侧滚动条可查看本组。",
            ID_STATIC_BASE + 45,
            st,
        );
    }

    // ---- 批次 5：任务栏磨砂背景 ----
    //
    // 这一组位于初始视口下方（y=1136..1384），与批次 4 一样通过设置窗口右侧滚动条
    // 或滚轮查看。所有改动经 SettingsShared::update 写回 Config，Config::validate
    // 负责把越界百分比夹回 0..=100、把非法风格回落为中性。
    // 行 y：1152（材质）/ 1180、1206、1232（三个复选框）/ 1258（纹理透明度）/
    // 1284（背景浓度）/ 1310（风格）/ 1344（说明）；行距 26 与前面各页一致。
    unsafe {
        // 第 1 行：背景材质（透明 / 磨砂）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(1158), x(90), y(20)),
            "背景材质",
            ID_STATIC_BASE + 46,
            st,
        );
        create_combo(hwnd, (x(116), y(1152), x(140), y(120)), ID_BG_MATERIAL, st);
        for m in BackgroundMaterial::ALL.iter() {
            let s = wide(m.label());
            SendMessageW(
                combo(hwnd, ID_BG_MATERIAL),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&BackgroundMaterial::ALL, &config.background.material).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_BG_MATERIAL),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 2 行：空闲时也显示背景。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(1180), x(200), y(20)),
            "空闲时也显示背景",
            ID_BG_KEEP_IDLE,
            st,
        );
        check(hwnd, ID_BG_KEEP_IDLE, config.background.keep_when_idle);

        // 第 3 行：半透明底色层。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(1206), x(200), y(20)),
            "半透明底色层",
            ID_BG_BASE_LAYER,
            st,
        );
        check(hwnd, ID_BG_BASE_LAYER, config.background.base_layer);

        // 第 4 行：封面模糊纹理层。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(1232), x(240), y(20)),
            "封面模糊纹理层",
            ID_BG_COVER_TEXTURE,
            st,
        );
        check(hwnd, ID_BG_COVER_TEXTURE, config.background.cover_texture);

        // 第 5 行：纹理透明度（0–100%，每 5% 一档）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(1264), x(90), y(20)),
            "纹理透明度",
            ID_STATIC_BASE + 47,
            st,
        );
        create_combo(hwnd, (x(116), y(1258), x(120), y(240)), ID_BG_TEXTURE_OPACITY, st);
        for n in (BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT..=BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT)
            .step_by(BACKGROUND_PERCENT_STEP as usize)
        {
            let s = wide(&format!("{n}%"));
            SendMessageW(
                combo(hwnd, ID_BG_TEXTURE_OPACITY),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = stepped_index_for(
            config.background.texture_opacity,
            BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT,
            BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT,
            BACKGROUND_PERCENT_STEP,
        );
        SendMessageW(
            combo(hwnd, ID_BG_TEXTURE_OPACITY),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 6 行：背景浓度（0–100%，每 5% 一档）。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(1290), x(90), y(20)),
            "背景浓度",
            ID_STATIC_BASE + 48,
            st,
        );
        create_combo(hwnd, (x(116), y(1284), x(120), y(240)), ID_BG_STRENGTH, st);
        for n in (BACKGROUND_STRENGTH_MIN_PERCENT..=BACKGROUND_STRENGTH_MAX_PERCENT)
            .step_by(BACKGROUND_PERCENT_STEP as usize)
        {
            let s = wide(&format!("{n}%"));
            SendMessageW(
                combo(hwnd, ID_BG_STRENGTH),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(s.as_ptr() as isize)),
            );
        }
        let idx = stepped_index_for(
            config.background.strength,
            BACKGROUND_STRENGTH_MIN_PERCENT,
            BACKGROUND_STRENGTH_MAX_PERCENT,
            BACKGROUND_PERCENT_STEP,
        );
        SendMessageW(
            combo(hwnd, ID_BG_STRENGTH),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 第 7 行：风格（中性 / 冷色 / 暖色 / 封面色）；Invalid 不在可选列表里，回落中性。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(1316), x(90), y(20)),
            "风格",
            ID_STATIC_BASE + 49,
            st,
        );
        create_combo(hwnd, (x(116), y(1310), x(140), y(120)), ID_BG_STYLE, st);
        for s in BackgroundStyle::ALL.iter() {
            let text = wide(s.label());
            SendMessageW(
                combo(hwnd, ID_BG_STYLE),
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(text.as_ptr() as isize)),
            );
        }
        let idx = enum_index(&BackgroundStyle::ALL, &config.background.style).unwrap_or(0);
        SendMessageW(
            combo(hwnd, ID_BG_STYLE),
            CB_SETCURSEL,
            Some(WPARAM(idx)),
            Some(LPARAM(0)),
        );

        // 底部说明文字：位于滚动内容末端。
        create_ctl(
            hwnd,
            "STATIC",
            0,
            (x(22), y(1344), x(422), y(22)),
            "磨砂背景仅在任务栏上可见；空闲隐藏、风格异常回落中性。",
            ID_STATIC_BASE + 50,
            st,
        );
    }

    // ---- 批次 6：附加项（全局快捷键 / 无歌词结果缓存）----
    //
    // 放在滚动内容末端（y=1396..1542），初始视口下方，滚轮或右侧滚动条查看。
    // 两个开关与其它复选框同理：只把勾选状态写回 Config 对应字段并置脏，
    // 真正生效（注册热键 / 无歌词缓存）由会话层 take_dirty 后完成。
    // 行 y：1412 全局快捷键 / 1438 热键说明（两行，高 40）/ 1484 无歌词结果缓存；
    // 行距 26 与前面各页一致。
    unsafe {
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(1412), x(300), y(20)),
            "全局快捷键",
            ID_HOTKEYS_ENABLED,
            st,
        );
        check(hwnd, ID_HOTKEYS_ENABLED, config.hotkeys.enabled);

        // 热键说明：两行静态文本，用户不用开热键也能先看到默认组合键。
        create_ctl(
            hwnd,
            "STATIC",
            static_wrap(),
            (x(22), y(1438), x(422), y(40)),
            HOTKEY_NOTE_TEXT,
            ID_STATIC_BASE + 51,
            st,
        );

        // 第 3 行：无歌词结果缓存（默认开）。
        create_ctl(
            hwnd,
            "BUTTON",
            BS_AUTOCHECKBOX,
            (x(22), y(1484), x(300), y(20)),
            "无歌词结果缓存",
            ID_CACHE_NO_LYRICS,
            st,
        );
        check(hwnd, ID_CACHE_NO_LYRICS, config.lyrics.cache_no_lyrics);
    }
}

/// 多行只读编辑框的样式位。
fn edit_style() -> i32 {
    ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL
}

/// 建一个静态/按钮控件。
///
/// # Safety
///
/// `hwnd` 必须是有效的父窗口句柄，且 `st.font` 有效。
unsafe fn create_ctl(
    hwnd: HWND,
    class: &str,
    style: i32,
    rect: (i32, i32, i32, i32),
    text: &str,
    id: i32,
    st: &BuildState,
) {
    let cls = wide(class);
    let txt = wide(text);
    // SAFETY: 参数都是本进程持有的有效指针/句柄；系统会复制类名与文本。
    let h = unsafe {
        CreateWindowExW(
            Default::default(),
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR(txt.as_ptr()),
            WS_CHILD | WS_VISIBLE | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(style as u32),
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            Some(hwnd),
            Some(HMENU(id as isize as *mut core::ffi::c_void)),
            None,
            None,
        )
    };
    if let Ok(h) = h {
        // SAFETY: h 是本窗口的子控件；WM_SETFONT 只记下字体句柄。
        unsafe {
            SendMessageW(h, WM_SETFONT, Some(WPARAM(st.font.0 as usize)), Some(LPARAM(1)));
        }
    }
}

/// 建一个下拉框。
///
/// # Safety
///
/// 同 [`create_ctl`]。
unsafe fn create_combo(hwnd: HWND, rect: (i32, i32, i32, i32), id: i32, st: &BuildState) {
    let cls = wide("COMBOBOX");
    // SAFETY: 参数有效；系统复制类名。
    let h = unsafe {
        CreateWindowExW(
            Default::default(),
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WS_VSCROLL
                | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(combo_style() as u32),
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            Some(hwnd),
            Some(HMENU(id as isize as *mut core::ffi::c_void)),
            None,
            None,
        )
    };
    if let Ok(h) = h {
        // SAFETY: 只记下字体句柄。
        unsafe {
            SendMessageW(h, WM_SETFONT, Some(WPARAM(st.font.0 as usize)), Some(LPARAM(1)));
        }
    }
}

/// 下拉列表样式。
fn combo_style() -> i32 {
    CBS_DROPDOWNLIST
}

/// 取子控件句柄。
fn child(hwnd: HWND, id: i32) -> HWND {
    use windows::Win32::UI::WindowsAndMessaging::GetDlgItem;
    // SAFETY: 只读查询本窗口的子控件。
    unsafe { GetDlgItem(Some(hwnd), id).unwrap_or_default() }
}

/// 取下拉框句柄。
fn combo(hwnd: HWND, id: i32) -> HWND {
    child(hwnd, id)
}

/// 取诊断文本框句柄。
fn text_box_ptr(hwnd: HWND) -> Option<HWND> {
    let h = child(hwnd, ID_DIAG_TEXT);
    (!h.is_invalid()).then_some(h)
}

/// 设置复选框状态。
fn check(hwnd: HWND, id: i32, on: bool) {
    let h = child(hwnd, id);
    if h.is_invalid() {
        return;
    }
    // SAFETY: 句柄是本窗口的子控件。
    unsafe {
        SendMessageW(h, BM_SETCHECK, Some(WPARAM(usize::from(on))), Some(LPARAM(0)));
    }
}

/// 读复选框状态。
fn is_checked(hwnd: HWND, id: i32) -> bool {
    let h = child(hwnd, id);
    if h.is_invalid() {
        return false;
    }
    // SAFETY: 句柄是本窗口的子控件。
    (unsafe { SendMessageW(h, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))) }.0 & 0xFF) != 0
}

/// 读下拉框选中项。
fn combo_index(hwnd: HWND, id: i32) -> Option<usize> {
    let h = combo(hwnd, id);
    if h.is_invalid() {
        return None;
    }
    // SAFETY: 句柄是本窗口的子控件。
    let r = unsafe { SendMessageW(h, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))) }.0;
    (r >= 0).then_some(r as usize)
}

/// 从窗口取回共享状态。
///
/// # Safety
///
/// `hwnd` 必须是本模块创建且尚未销毁的窗口。
unsafe fn window_shared(hwnd: HWND) -> Option<Arc<SettingsShared>> {
    // SAFETY: GWLP_USERDATA 里的指针只由本模块写入，写入时已经 Arc::into_raw。
    let p = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if p == 0 {
        return None;
    }
    // 借用而不接管：用 from_raw 拿到引用后立刻 forget，避免减引用计数。
    // SAFETY: p 来自 Arc::into_raw，在 WM_DESTROY 之前一直有效。
    let arc = unsafe { Arc::from_raw(p as *const SettingsShared) };
    let cloned = Arc::clone(&arc);
    std::mem::forget(arc);
    Some(cloned)
}

/// 处理控件事件。
///
/// # Safety
///
/// `hwnd` 必须是本模块创建且尚未销毁的窗口。
unsafe fn handle_control_event(hwnd: HWND, id: i32, code: u32, _ctl: HWND) {
    const BN_CLICKED: u32 = 0;
    const CBN_SELCHANGE: u32 = 1;

    let Some(shared) = (unsafe { window_shared(hwnd) }) else {
        return;
    };

    match id {
        ID_THEME if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_THEME)
                && let Some(m) = ThemeMode::ALL.get(i)
            {
                shared.update(|c| c.theme = *m);
            }
        }
        ID_BANDS if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_BANDS) {
                let n = combo_value(i, BAND_COUNT_MIN, BAND_COUNT_MAX);
                shared.update(|c| c.spectrum.band_count = n);
            }
        }
        ID_CONVERSION if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_CONVERSION)
                && let Some(m) = ConversionMode::ALL.get(i)
            {
                shared.update(|c| c.lyrics.conversion = *m);
            }
        }
        ID_SPECTRUM_ON if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_SPECTRUM_ON);
            shared.update(|c| c.spectrum.enabled = on);
        }
        // 批次 2 频谱项：全部只改 Config 字段 + 置脏，会话层 take_dirty 后热生效。
        ID_SPECTRUM_STYLE if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_SPECTRUM_STYLE)
                && let Some(m) = enum_at(&SpectrumStyle::ALL, i)
            {
                shared.update(|c| c.spectrum.style = m);
            }
        }
        ID_SPECTRUM_HEIGHT if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_SPECTRUM_HEIGHT) {
                let v = stepped_value(
                    i,
                    SPECTRUM_HEIGHT_MIN_PERCENT,
                    SPECTRUM_HEIGHT_MAX_PERCENT,
                    SPECTRUM_HEIGHT_STEP,
                );
                shared.update(|c| c.spectrum.height_percent = v);
            }
        }
        ID_SPECTRUM_SENSITIVITY if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_SPECTRUM_SENSITIVITY) {
                let v = stepped_value(
                    i,
                    SPECTRUM_SENSITIVITY_MIN_PERCENT,
                    SPECTRUM_SENSITIVITY_MAX_PERCENT,
                    SPECTRUM_SENSITIVITY_STEP,
                );
                shared.update(|c| c.spectrum.sensitivity_percent = v);
            }
        }
        ID_SPECTRUM_SAMPLE_HZ if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_SPECTRUM_SAMPLE_HZ) {
                let v = stepped_value(
                    i,
                    SPECTRUM_SAMPLE_HZ_MIN,
                    SPECTRUM_SAMPLE_HZ_MAX,
                    SPECTRUM_SAMPLE_HZ_STEP,
                );
                shared.update(|c| c.spectrum.sample_hz = v);
            }
        }
        ID_SPECTRUM_RELATIVE_GAIN if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_SPECTRUM_RELATIVE_GAIN);
            shared.update(|c| c.spectrum.relative_gain = on);
        }
        ID_SPECTRUM_COLOR_SOURCE if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_SPECTRUM_COLOR_SOURCE)
                && let Some(m) = enum_at(&SpectrumColorSource::ALL, i)
            {
                shared.update(|c| c.spectrum.color_source = m);
            }
        }
        ID_SPECTRUM_CAPTURE_SOURCE if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_SPECTRUM_CAPTURE_SOURCE)
                && let Some(m) = enum_at(&SpectrumCaptureSource::ALL, i)
            {
                shared.update(|c| c.spectrum.capture_source = m);
            }
        }
        ID_LYRICS_ON if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_LYRICS_ON);
            shared.update(|c| c.lyrics.enabled = on);
        }
        ID_OFFLINE if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_OFFLINE);
            shared.update(|c| c.lyrics.offline = on);
        }
        ID_FILTER_CREDITS if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_FILTER_CREDITS);
            shared.update(|c| c.lyrics.text.filter_credits = on);
        }
        ID_FILTER_PLACEHOLDERS if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_FILTER_PLACEHOLDERS);
            shared.update(|c| c.lyrics.text.filter_placeholders = on);
        }
        ID_HIDE_KANA if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_HIDE_KANA);
            shared.update(|c| c.lyrics.text.hide_kana_annotations = on);
        }
        ID_HIDE_BRACKETS if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_HIDE_BRACKETS);
            shared.update(|c| c.lyrics.text.hide_bracket_annotations = on);
        }
        // 批次 3 歌词：逐字擦亮、双色、双层不透明度、对齐与居中。
        // 与其他项一样只改 Config 字段 + 置脏，会话层 take_dirty 后立即应用到渲染。
        // 下拉 index 越界（自动化/异常消息）时返回 None 直接忽略，不写坏配置。
        ID_KARAOKE_ON if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_KARAOKE_ON);
            shared.update(|c| c.lyrics.karaoke.enabled = on);
        }
        ID_KARAOKE_FEATHER if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_KARAOKE_FEATHER)
                && let Some(v) = feather_value(i)
            {
                shared.update(|c| c.lyrics.karaoke.feather_percent = v);
            }
        }
        ID_KARAOKE_LIT_COLOR if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_KARAOKE_LIT_COLOR)
                && let Some(m) = enum_at(&LyricColorPreset::ALL, i)
            {
                shared.update(|c| c.lyrics.karaoke.lit_color = m);
            }
        }
        ID_KARAOKE_REST_COLOR if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_KARAOKE_REST_COLOR)
                && let Some(m) = enum_at(&LyricColorPreset::ALL, i)
            {
                shared.update(|c| c.lyrics.karaoke.rest_color = m);
            }
        }
        ID_KARAOKE_LIT_OPACITY if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_KARAOKE_LIT_OPACITY)
                && let Some(v) = opacity_value(i)
            {
                shared.update(|c| c.lyrics.karaoke.lit_opacity = v);
            }
        }
        ID_KARAOKE_REST_OPACITY if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_KARAOKE_REST_OPACITY)
                && let Some(v) = opacity_value(i)
            {
                shared.update(|c| c.lyrics.karaoke.rest_opacity = v);
            }
        }
        ID_LYRIC_ALIGNMENT if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_LYRIC_ALIGNMENT)
                && let Some(m) = enum_at(&LyricAlignment::ALL, i)
            {
                shared.update(|c| c.lyrics.layout.alignment = m);
            }
        }
        ID_LYRIC_CENTER_LAST_ONLY if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_LYRIC_CENTER_LAST_ONLY);
            shared.update(|c| c.lyrics.layout.center_last_only = on);
        }
        ID_LYRIC_ANIMATE_CENTERING if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_LYRIC_ANIMATE_CENTERING);
            shared.update(|c| c.lyrics.layout.animate_centering = on);
        }
        // 批次 4：组件间距与整列过渡。所有值经 Config::validate 夹回安全范围。
        ID_SPACING_PRESET if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_SPACING_PRESET)
                && let Some(p) = LyricSpacingPreset::ALL.get(i)
            {
                shared.update(|c| c.lyrics.spacing.preset = *p);
            }
        }
        ID_COVER_SPECTRUM_GAP if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_COVER_SPECTRUM_GAP) {
                let v = combo_value(i, COVER_SPECTRUM_GAP_MIN_EPX, COVER_SPECTRUM_GAP_MAX_EPX);
                shared.update(|c| c.lyrics.spacing.cover_spectrum_gap_epx = v);
            }
        }
        ID_SPECTRUM_LYRICS_GAP if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_SPECTRUM_LYRICS_GAP) {
                let v = combo_value(i, SPECTRUM_LYRICS_GAP_MIN_EPX, SPECTRUM_LYRICS_GAP_MAX_EPX);
                shared.update(|c| c.lyrics.spacing.spectrum_lyrics_gap_epx = v);
            }
        }
        ID_LYRIC_BOX_WIDTH if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_LYRIC_BOX_WIDTH)
                && let Some(v) = lyric_box_width_value(i)
            {
                shared.update(|c| c.lyrics.spacing.lyric_box_width_epx = v);
            }
        }
        ID_NEXT_LINE_OFFSET if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_NEXT_LINE_OFFSET) {
                let v = combo_value(i, NEXT_LINE_OFFSET_MIN_EPX, NEXT_LINE_OFFSET_MAX_EPX);
                shared.update(|c| c.lyrics.spacing.next_line_offset_epx = v);
            }
        }
        ID_COVER_MARGIN if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_COVER_MARGIN) {
                let v = combo_value(i, COVER_MARGIN_MIN_EPX, COVER_MARGIN_MAX_EPX);
                shared.update(|c| c.lyrics.spacing.cover_margin_epx = v);
            }
        }
        ID_LYRIC_EDGE_FADE if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_LYRIC_EDGE_FADE) {
                let v = stepped_value(i, LYRIC_EDGE_FADE_MIN_EPX, LYRIC_EDGE_FADE_MAX_EPX, 8);
                shared.update(|c| c.lyrics.spacing.lyric_edge_fade_epx = v);
            }
        }
        ID_MOTION_TRANSITION if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_MOTION_TRANSITION);
            shared.update(|c| c.lyrics.motion.transition_enabled = on);
        }
        ID_MOTION_DURATION if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_MOTION_DURATION)
                && let Some(d) = enum_at(&LyricMotionDuration::ALL, i)
            {
                shared.update(|c| c.lyrics.motion.duration = d);
            }
        }
        // 批次 5：任务栏磨砂背景。复选框读实际勾选状态，下拉读当前 index 再折算成
        // 配置值；真正的夹取与 Invalid 回落由 Config::validate 统一完成。
        ID_BG_MATERIAL if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_BG_MATERIAL)
                && let Some(m) = enum_at(&BackgroundMaterial::ALL, i)
            {
                shared.update(|c| c.background.material = m);
            }
        }
        ID_BG_KEEP_IDLE if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_BG_KEEP_IDLE);
            shared.update(|c| c.background.keep_when_idle = on);
        }
        ID_BG_BASE_LAYER if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_BG_BASE_LAYER);
            shared.update(|c| c.background.base_layer = on);
        }
        ID_BG_COVER_TEXTURE if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_BG_COVER_TEXTURE);
            shared.update(|c| c.background.cover_texture = on);
        }
        ID_BG_TEXTURE_OPACITY if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_BG_TEXTURE_OPACITY) {
                let v = stepped_value(
                    i,
                    BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT,
                    BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT,
                    BACKGROUND_PERCENT_STEP,
                );
                shared.update(|c| c.background.texture_opacity = v);
            }
        }
        ID_BG_STRENGTH if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_BG_STRENGTH) {
                let v = stepped_value(
                    i,
                    BACKGROUND_STRENGTH_MIN_PERCENT,
                    BACKGROUND_STRENGTH_MAX_PERCENT,
                    BACKGROUND_PERCENT_STEP,
                );
                shared.update(|c| c.background.strength = v);
            }
        }
        ID_BG_STYLE if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_BG_STYLE) {
                let style = enum_at(&BackgroundStyle::ALL, i).unwrap_or(BackgroundStyle::Neutral);
                shared.update(|c| c.background.style = style);
            }
        }
        // 批次 6：附加项两个开关。与批次 5 的复选框同范式：读实际勾选状态写回 Config
        // 并置脏；热键注册与无歌词缓存生效都在会话层 take_dirty 后做。
        ID_HOTKEYS_ENABLED if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_HOTKEYS_ENABLED);
            shared.update(|c| c.hotkeys.enabled = on);
        }
        ID_CACHE_NO_LYRICS if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_CACHE_NO_LYRICS);
            shared.update(|c| c.lyrics.cache_no_lyrics = on);
        }
        // A-6 外观可调项：只改 Config 字段并置脏，会话层 take_dirty 后应用。
        // 原 seek 步长项已随进度条拖拽/点击跳转能力一并移除。
        ID_LYRIC_FONT if code == CBN_SELCHANGE => {
            if let Some(i) = combo_index(hwnd, ID_LYRIC_FONT) {
                let ep = combo_value(i, LYRIC_CUR_EPX_MIN, LYRIC_CUR_EPX_MAX);
                shared.update(|c| c.lyric_cur_epx = ep);
            }
        }
        ID_AVOID_ICONS if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_AVOID_ICONS);
            shared.update(|c| c.avoid_icons = on);
        }
        ID_DIAG_ON if code == BN_CLICKED => {
            let on = is_checked(hwnd, ID_DIAG_ON);
            // 关掉采集时也关掉写日志：一个开关对用户更清楚（两个开关容易配成
            // 「关了采集但还在写日志」这种半开状态，比不提供更糟）。
            shared.update(|c| {
                c.diagnostics.enabled = on;
                c.diagnostics.to_log = on;
            });
        }
        ID_EXPORT if code == BN_CLICKED => shared.push_action(SettingsAction::ExportDiagnostics),
        ID_OPEN_LOG if code == BN_CLICKED => shared.push_action(SettingsAction::OpenLogFolder),
        ID_ABOUT if code == BN_CLICKED => shared.push_action(SettingsAction::ShowAbout),
        ID_CLOSE if code == BN_CLICKED => {
            // SAFETY: 句柄有效；隐藏而不销毁。
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        _ => {}
    }
}

/// 按 dpi 重排全部子控件（`WM_DPICHANGED` 时调用）。
///
/// # Safety
///
/// `hwnd` 必须是本模块创建且尚未销毁的窗口。
unsafe fn relayout_controls(hwnd: HWND, dpi: u32) {
    let dpi = meowody_core::dpi_or_base(dpi);
    // P1-19：DPI 变化时按新 DPI 重建字体，WM_SETFONT 重新发给全部子控件，
    // 并释放旧字体——原先字号停留在旧 DPI，且 BuildState.font 从不 DeleteObject。
    let new_font = unsafe { create_ui_font(dpi) };
    let prop = windows::core::w!("MeowodyBuildStateFont");
    let old = unsafe {
        let old = GetPropW(hwnd, prop);
        let _ = SetPropW(hwnd, prop, Some(windows::Win32::Foundation::HANDLE(new_font.0)));
        old
    };
    unsafe extern "system" fn apply_font(child: HWND, lparam: LPARAM) -> windows::core::BOOL {
        unsafe {
            SendMessageW(child, WM_SETFONT, Some(WPARAM(lparam.0 as usize)), Some(LPARAM(1)));
        }
        windows::core::BOOL(1)
    }
    unsafe {
        let _ = EnumChildWindows(Some(hwnd), Some(apply_font), LPARAM(new_font.0 as isize));
        if !old.is_invalid() {
            let _ = DeleteObject(windows::Win32::Graphics::Gdi::HGDIOBJ(old.0));
        }
    }
    let x = |v: i32| scaled(v, dpi);
    let y = |v: i32| scaled(v, dpi);
    let move_to = |id: i32, rect: (i32, i32, i32, i32)| {
        let h = child(hwnd, id);
        if h.is_invalid() {
            return;
        }
        // SAFETY: 句柄是本窗口的子控件；SWP_NOZORDER 不改层级。
        unsafe {
            let _ = SetWindowPos(
                h,
                None,
                rect.0,
                rect.1,
                rect.2,
                rect.3,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
            );
        }
    };
    // 七个分组框（ID_STATIC_BASE + 0..6）。
    for (i, r) in [
        (0, (x(10), y(8), x(446), y(200))),
        (1, (x(10), y(214), x(446), y(160))),
        (2, (x(10), y(382), x(446), y(234))),
        (3, (x(10), y(626), x(446), y(204))),
        (4, (x(10), y(836), x(446), y(288))),
        (5, (x(10), y(1136), x(446), y(248))),
        (6, (x(10), y(1396), x(446), y(146))),
    ] {
        move_to(ID_STATIC_BASE + i, r);
    }
    // 外观页静态标签。
    move_to(ID_STATIC_BASE + 11, (x(22), y(34), x(90), y(20)));
    move_to(ID_THEME, (x(116), y(28), x(140), y(160)));
    // A-6 四个可调项
    move_to(ID_STATIC_BASE + 20, (x(22), y(92), x(90), y(20)));
    move_to(ID_LYRIC_FONT, (x(116), y(86), x(90), y(100)));
    move_to(ID_STATIC_BASE + 21, (x(214), y(92), x(230), y(20)));
    move_to(ID_AVOID_ICONS, (x(22), y(120), x(300), y(20)));
    // 频谱页（两列 5 行，坐标必须与 build_controls 完全一致）
    move_to(ID_SPECTRUM_ON, (x(22), y(232), x(150), y(20)));
    move_to(ID_SPECTRUM_RELATIVE_GAIN, (x(220), y(232), x(224), y(20)));
    move_to(ID_STATIC_BASE + 25, (x(22), y(264), x(90), y(20)));
    move_to(ID_SPECTRUM_STYLE, (x(116), y(258), x(90), y(140)));
    move_to(ID_STATIC_BASE + 29, (x(220), y(264), x(78), y(20)));
    move_to(ID_SPECTRUM_COLOR_SOURCE, (x(302), y(258), x(142), y(100)));
    move_to(ID_STATIC_BASE + 13, (x(22), y(290), x(90), y(20)));
    move_to(ID_BANDS, (x(116), y(284), x(90), y(200)));
    move_to(ID_STATIC_BASE + 28, (x(220), y(290), x(78), y(20)));
    move_to(ID_SPECTRUM_SAMPLE_HZ, (x(302), y(284), x(142), y(240)));
    move_to(ID_STATIC_BASE + 26, (x(22), y(316), x(90), y(20)));
    move_to(ID_SPECTRUM_HEIGHT, (x(116), y(310), x(90), y(240)));
    move_to(ID_STATIC_BASE + 27, (x(220), y(316), x(78), y(20)));
    move_to(ID_SPECTRUM_SENSITIVITY, (x(302), y(310), x(142), y(260)));
    move_to(ID_STATIC_BASE + 30, (x(22), y(342), x(90), y(20)));
    move_to(ID_SPECTRUM_CAPTURE_SOURCE, (x(116), y(336), x(210), y(100)));
    move_to(ID_STATIC_BASE + 31, (x(332), y(342), x(112), y(20)));
    // 歌词页（两列 8 行，坐标必须与 build_controls 完全一致）
    // 第 1 行：显示歌词 | 逐字擦亮 | 居中柔和过渡
    move_to(ID_LYRICS_ON, (x(22), y(398), x(124), y(20)));
    move_to(ID_KARAOKE_ON, (x(152), y(398), x(124), y(20)));
    move_to(ID_LYRIC_ANIMATE_CENTERING, (x(282), y(398), x(164), y(20)));
    // 第 2 行：完全离线模式
    move_to(ID_OFFLINE, (x(22), y(424), x(420), y(20)));
    // 第 3 行：文本过滤
    move_to(ID_FILTER_CREDITS, (x(22), y(450), x(204), y(20)));
    move_to(ID_FILTER_PLACEHOLDERS, (x(234), y(450), x(212), y(20)));
    // 第 4 行：注音 / 括号隐藏
    move_to(ID_HIDE_KANA, (x(22), y(476), x(204), y(20)));
    move_to(ID_HIDE_BRACKETS, (x(234), y(476), x(212), y(20)));
    // 第 5 行：繁简转换 | 歌词对齐
    move_to(ID_STATIC_BASE + 15, (x(22), y(508), x(60), y(20)));
    move_to(ID_CONVERSION, (x(86), y(502), x(140), y(160)));
    move_to(ID_STATIC_BASE + 36, (x(234), y(508), x(64), y(20)));
    move_to(ID_LYRIC_ALIGNMENT, (x(302), y(502), x(142), y(100)));
    // 第 6 行：已唱颜色 | 未唱颜色
    move_to(ID_STATIC_BASE + 32, (x(22), y(534), x(60), y(20)));
    move_to(ID_KARAOKE_LIT_COLOR, (x(86), y(528), x(140), y(240)));
    move_to(ID_STATIC_BASE + 33, (x(234), y(534), x(64), y(20)));
    move_to(ID_KARAOKE_REST_COLOR, (x(302), y(528), x(142), y(240)));
    // 第 7 行：已唱不透明度 | 未唱不透明度
    move_to(ID_STATIC_BASE + 34, (x(22), y(560), x(82), y(20)));
    move_to(ID_KARAOKE_LIT_OPACITY, (x(108), y(554), x(118), y(200)));
    move_to(ID_STATIC_BASE + 35, (x(234), y(560), x(94), y(20)));
    move_to(ID_KARAOKE_REST_OPACITY, (x(332), y(554), x(112), y(200)));
    // 第 8 行：过渡带宽度 | 只在最后一句居中
    move_to(ID_STATIC_BASE + 37, (x(22), y(586), x(64), y(20)));
    move_to(ID_KARAOKE_FEATHER, (x(86), y(580), x(140), y(160)));
    move_to(ID_LYRIC_CENTER_LAST_ONLY, (x(234), y(580), x(212), y(20)));
    // 诊断页（批次 3 歌词区加高后整体下移 88 Epx）
    move_to(ID_DIAG_ON, (x(22), y(644), x(200), y(20)));
    move_to(ID_DIAG_TEXT, (x(22), y(668), x(422), y(96)));
    move_to(ID_EXPORT, (x(22), y(776), x(130), y(24)));
    move_to(ID_OPEN_LOG, (x(160), y(776), x(130), y(24)));
    move_to(ID_ABOUT, (x(22), y(806), x(96), y(24)));
    move_to(ID_CLOSE, (x(348), y(806), x(96), y(24)));
    // 批次 4「间距与滚动」页（位于初始视口下方，滚动查看）。
    move_to(ID_STATIC_BASE + 22, (x(22), y(858), x(90), y(20)));
    move_to(ID_SPACING_PRESET, (x(116), y(852), x(120), y(140)));
    move_to(ID_STATIC_BASE + 38, (x(22), y(884), x(90), y(20)));
    move_to(ID_COVER_SPECTRUM_GAP, (x(116), y(878), x(120), y(140)));
    move_to(ID_STATIC_BASE + 39, (x(22), y(910), x(90), y(20)));
    move_to(ID_SPECTRUM_LYRICS_GAP, (x(116), y(904), x(120), y(140)));
    move_to(ID_STATIC_BASE + 40, (x(22), y(936), x(90), y(20)));
    move_to(ID_LYRIC_BOX_WIDTH, (x(116), y(930), x(120), y(200)));
    move_to(ID_STATIC_BASE + 41, (x(22), y(962), x(90), y(20)));
    move_to(ID_NEXT_LINE_OFFSET, (x(116), y(956), x(120), y(140)));
    move_to(ID_STATIC_BASE + 42, (x(22), y(988), x(90), y(20)));
    move_to(ID_COVER_MARGIN, (x(116), y(982), x(120), y(140)));
    move_to(ID_STATIC_BASE + 43, (x(22), y(1014), x(90), y(20)));
    move_to(ID_LYRIC_EDGE_FADE, (x(116), y(1008), x(120), y(180)));
    move_to(ID_MOTION_TRANSITION, (x(22), y(1040), x(300), y(20)));
    move_to(ID_STATIC_BASE + 44, (x(22), y(1066), x(90), y(20)));
    move_to(ID_MOTION_DURATION, (x(116), y(1060), x(120), y(120)));
    move_to(ID_STATIC_BASE + 45, (x(22), y(1094), x(422), y(22)));
    // 批次 5「任务栏磨砂背景」页（位于初始视口下方，滚动查看）。
    move_to(ID_STATIC_BASE + 46, (x(22), y(1158), x(90), y(20)));
    move_to(ID_BG_MATERIAL, (x(116), y(1152), x(140), y(120)));
    move_to(ID_BG_KEEP_IDLE, (x(22), y(1180), x(200), y(20)));
    move_to(ID_BG_BASE_LAYER, (x(22), y(1206), x(200), y(20)));
    move_to(ID_BG_COVER_TEXTURE, (x(22), y(1232), x(240), y(20)));
    move_to(ID_STATIC_BASE + 47, (x(22), y(1264), x(90), y(20)));
    move_to(ID_BG_TEXTURE_OPACITY, (x(116), y(1258), x(120), y(240)));
    move_to(ID_STATIC_BASE + 48, (x(22), y(1290), x(90), y(20)));
    move_to(ID_BG_STRENGTH, (x(116), y(1284), x(120), y(240)));
    move_to(ID_STATIC_BASE + 49, (x(22), y(1316), x(90), y(20)));
    move_to(ID_BG_STYLE, (x(116), y(1310), x(140), y(120)));
    move_to(ID_STATIC_BASE + 50, (x(22), y(1344), x(422), y(22)));
    // 批次 6「附加项」页（位于初始视口下方，滚动查看）。
    move_to(ID_HOTKEYS_ENABLED, (x(22), y(1412), x(300), y(20)));
    move_to(ID_STATIC_BASE + 51, (x(22), y(1438), x(422), y(40)));
    move_to(ID_CACHE_NO_LYRICS, (x(22), y(1484), x(300), y(20)));
}

/// 把全部控件同步到配置（外部改了配置时用）。
fn sync_controls(hwnd: HWND, shared: &SettingsShared) {
    let c = shared.config();
    let set_combo = |id: i32, idx: Option<usize>| {
        if let Some(i) = idx {
            let h = combo(hwnd, id);
            if !h.is_invalid() {
                // SAFETY: 句柄是本窗口的子控件。
                unsafe {
                    SendMessageW(h, CB_SETCURSEL, Some(WPARAM(i)), Some(LPARAM(0)));
                }
            }
        }
    };
    set_combo(ID_THEME, ThemeMode::ALL.iter().position(|m| *m == c.theme));
    set_combo(
        ID_CONVERSION,
        ConversionMode::ALL.iter().position(|m| *m == c.lyrics.conversion),
    );
    set_combo(ID_SPECTRUM_STYLE, enum_index(&SpectrumStyle::ALL, &c.spectrum.style));
    set_combo(
        ID_SPECTRUM_COLOR_SOURCE,
        enum_index(&SpectrumColorSource::ALL, &c.spectrum.color_source),
    );
    set_combo(
        ID_BANDS,
        Some((c.spectrum.band_count.clamp(BAND_COUNT_MIN, BAND_COUNT_MAX) - BAND_COUNT_MIN) as usize),
    );
    set_combo(
        ID_SPECTRUM_SAMPLE_HZ,
        Some(stepped_index_for(
            c.spectrum.sample_hz,
            SPECTRUM_SAMPLE_HZ_MIN,
            SPECTRUM_SAMPLE_HZ_MAX,
            SPECTRUM_SAMPLE_HZ_STEP,
        )),
    );
    set_combo(
        ID_SPECTRUM_HEIGHT,
        Some(stepped_index_for(
            c.spectrum.height_percent,
            SPECTRUM_HEIGHT_MIN_PERCENT,
            SPECTRUM_HEIGHT_MAX_PERCENT,
            SPECTRUM_HEIGHT_STEP,
        )),
    );
    set_combo(
        ID_SPECTRUM_SENSITIVITY,
        Some(stepped_index_for(
            c.spectrum.sensitivity_percent,
            SPECTRUM_SENSITIVITY_MIN_PERCENT,
            SPECTRUM_SENSITIVITY_MAX_PERCENT,
            SPECTRUM_SENSITIVITY_STEP,
        )),
    );
    set_combo(
        ID_SPECTRUM_CAPTURE_SOURCE,
        enum_index(&SpectrumCaptureSource::ALL, &c.spectrum.capture_source),
    );
    set_combo(
        ID_LYRIC_FONT,
        Some(combo_index_for(c.lyric_cur_epx, LYRIC_CUR_EPX_MIN, LYRIC_CUR_EPX_MAX)),
    );
    // 批次 3：逐字擦亮（过渡带 / 双色 / 双层不透明度）与对齐居中。
    set_combo(
        ID_KARAOKE_FEATHER,
        Some(feather_index_for(c.lyrics.karaoke.feather_percent)),
    );
    set_combo(
        ID_KARAOKE_LIT_COLOR,
        enum_index(&LyricColorPreset::ALL, &c.lyrics.karaoke.lit_color),
    );
    set_combo(
        ID_KARAOKE_REST_COLOR,
        enum_index(&LyricColorPreset::ALL, &c.lyrics.karaoke.rest_color),
    );
    set_combo(
        ID_KARAOKE_LIT_OPACITY,
        Some(opacity_index_for(c.lyrics.karaoke.lit_opacity)),
    );
    set_combo(
        ID_KARAOKE_REST_OPACITY,
        Some(opacity_index_for(c.lyrics.karaoke.rest_opacity)),
    );
    set_combo(
        ID_LYRIC_ALIGNMENT,
        enum_index(&LyricAlignment::ALL, &c.lyrics.layout.alignment),
    );
    // 批次 4：间距与整列过渡。
    set_combo(
        ID_SPACING_PRESET,
        enum_index(&LyricSpacingPreset::ALL, &c.lyrics.spacing.preset),
    );
    set_combo(
        ID_COVER_SPECTRUM_GAP,
        Some(combo_index_for(
            c.lyrics.spacing.cover_spectrum_gap_epx,
            COVER_SPECTRUM_GAP_MIN_EPX,
            COVER_SPECTRUM_GAP_MAX_EPX,
        )),
    );
    set_combo(
        ID_SPECTRUM_LYRICS_GAP,
        Some(combo_index_for(
            c.lyrics.spacing.spectrum_lyrics_gap_epx,
            SPECTRUM_LYRICS_GAP_MIN_EPX,
            SPECTRUM_LYRICS_GAP_MAX_EPX,
        )),
    );
    set_combo(
        ID_LYRIC_BOX_WIDTH,
        Some(lyric_box_width_index_for(c.lyrics.spacing.lyric_box_width_epx)),
    );
    set_combo(
        ID_NEXT_LINE_OFFSET,
        Some(combo_index_for(
            c.lyrics.spacing.next_line_offset_epx,
            NEXT_LINE_OFFSET_MIN_EPX,
            NEXT_LINE_OFFSET_MAX_EPX,
        )),
    );
    set_combo(
        ID_COVER_MARGIN,
        Some(combo_index_for(
            c.lyrics.spacing.cover_margin_epx,
            COVER_MARGIN_MIN_EPX,
            COVER_MARGIN_MAX_EPX,
        )),
    );
    set_combo(
        ID_LYRIC_EDGE_FADE,
        Some(stepped_index_for(
            c.lyrics.spacing.lyric_edge_fade_epx,
            LYRIC_EDGE_FADE_MIN_EPX,
            LYRIC_EDGE_FADE_MAX_EPX,
            8,
        )),
    );
    set_combo(
        ID_MOTION_DURATION,
        enum_index(&LyricMotionDuration::ALL, &c.lyrics.motion.duration),
    );
    // 批次 5：任务栏磨砂背景。未知 / Invalid 风格一律定位到首项（中性）；
    // 百分比按 5% 档位就近定位，与 build_controls 的初始选择一致。
    set_combo(
        ID_BG_MATERIAL,
        Some(enum_index(&BackgroundMaterial::ALL, &c.background.material).unwrap_or(0)),
    );
    set_combo(
        ID_BG_TEXTURE_OPACITY,
        Some(stepped_index_for(
            c.background.texture_opacity,
            BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT,
            BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT,
            BACKGROUND_PERCENT_STEP,
        )),
    );
    set_combo(
        ID_BG_STRENGTH,
        Some(stepped_index_for(
            c.background.strength,
            BACKGROUND_STRENGTH_MIN_PERCENT,
            BACKGROUND_STRENGTH_MAX_PERCENT,
            BACKGROUND_PERCENT_STEP,
        )),
    );
    set_combo(
        ID_BG_STYLE,
        Some(enum_index(&BackgroundStyle::ALL, &c.background.style).unwrap_or(0)),
    );
    check(hwnd, ID_SPECTRUM_ON, c.spectrum.enabled);
    check(hwnd, ID_SPECTRUM_RELATIVE_GAIN, c.spectrum.relative_gain);
    check(hwnd, ID_LYRICS_ON, c.lyrics.enabled);
    check(hwnd, ID_OFFLINE, c.lyrics.offline);
    check(hwnd, ID_AVOID_ICONS, c.avoid_icons);
    check(hwnd, ID_FILTER_CREDITS, c.lyrics.text.filter_credits);
    check(hwnd, ID_FILTER_PLACEHOLDERS, c.lyrics.text.filter_placeholders);
    check(hwnd, ID_HIDE_KANA, c.lyrics.text.hide_kana_annotations);
    check(hwnd, ID_HIDE_BRACKETS, c.lyrics.text.hide_bracket_annotations);
    check(hwnd, ID_KARAOKE_ON, c.lyrics.karaoke.enabled);
    check(hwnd, ID_LYRIC_CENTER_LAST_ONLY, c.lyrics.layout.center_last_only);
    check(hwnd, ID_LYRIC_ANIMATE_CENTERING, c.lyrics.layout.animate_centering);
    check(hwnd, ID_MOTION_TRANSITION, c.lyrics.motion.transition_enabled);
    check(hwnd, ID_BG_KEEP_IDLE, c.background.keep_when_idle);
    check(hwnd, ID_BG_BASE_LAYER, c.background.base_layer);
    check(hwnd, ID_BG_COVER_TEXTURE, c.background.cover_texture);
    check(hwnd, ID_HOTKEYS_ENABLED, c.hotkeys.enabled);
    check(hwnd, ID_CACHE_NO_LYRICS, c.lyrics.cache_no_lyrics);
    // 与 build_controls 的初值一致：外部改了配置再 refresh() 也要同步诊断复选框。
    check(hwnd, ID_DIAG_ON, c.diagnostics.enabled);
}

// ---- 关于窗口 ----

/// 关于窗口的内容（AC-4.7 / AC-NF7.5）。
///
/// 这些文字是**产品的一部分**：独占模式不可捕获那句必须有技术依据，
/// 联网边界那句必须与实际联网行为一致。
pub fn about_text(version: &str) -> String {
    format!(
        "Meowody {version}\r\n\
         任务栏内嵌媒体条\r\n\
         \r\n\
         许可证：MIT\r\n\
         项目主页：github.com/meowody/meowody\r\n\
         \r\n\
         【关于音频频谱】\r\n\
         频谱通过 WASAPI 环回采集系统正在播放的声音。\r\n\
          播放器使用“独占模式”输出时，音频不经过系统混音器，\r\n\
          环回捕获不到，此时频谱会保持静止——这不是故障。\r\n\
          改用播放器的“共享模式”输出即可正常显示。\r\n\
          采集源选“当前媒体应用（实验）”失败时会自动回落当前设备。\r\n\
         \r\n\
         【关于联网】\r\n\
         本软件不联网。唯一下载行为是歌词检索（可在设置里关闭），\r\n\
         只访问音乐平台的公开歌词接口，不上传任何数据。\r\n\
         开启“完全离线模式”后，程序对外连接数恒为 0。\r\n\
         \r\n\
         本程序不收集使用统计、不上报崩溃、不自动更新。\r\n"
    )
}

/// 关于窗口的窗口过程。
///
/// # Safety
///
/// 由系统在窗口消息里调用。
unsafe extern "system" fn about_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let dpi = meowody_core::dpi_or_base(unsafe { GetDpiForWindow(hwnd) });
            // SAFETY: 创建本窗口的子控件。
            unsafe { build_about_controls(hwnd, dpi) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // P1-19：`WM_SETFONT` 不转移 HFONT 所有权；关于框上次打开泄漏的
            // 字体句柄在这里统一释放（原先注释称「随控件一起回收」是错的）。
            unsafe {
                let prop = windows::core::w!("MeowodyAboutFont");
                let font = GetPropW(hwnd, prop);
                if !font.is_invalid() {
                    let _ = RemovePropW(hwnd, prop);
                    let _ = DeleteObject(windows::Win32::Graphics::Gdi::HGDIOBJ(font.0));
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            if id == ID_ABOUT_OK {
                // SAFETY: 句柄有效；销毁本窗口。
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: 句柄有效。
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: 默认处理。
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// 建关于窗口的子控件。
///
/// # Safety
///
/// `hwnd` 必须正在 `WM_CREATE` 中且有效。
unsafe fn build_about_controls(hwnd: HWND, dpi: u32) {
    let x = |v: i32| scaled(v, dpi);
    let y = |v: i32| scaled(v, dpi);
    // SAFETY: 创建字体并挂到窗口属性；关于窗 WM_DESTROY 时 DeleteObject（P1-19）。
    let font = unsafe { create_ui_font(dpi) };
    unsafe {
        let prop = windows::core::w!("MeowodyAboutFont");
        let _ = SetPropW(hwnd, prop, Some(windows::Win32::Foundation::HANDLE(font.0)));
    }
    let st = BuildState { dpi, font };

    let text = wide(&about_text(env!("CARGO_PKG_VERSION")));
    let label_h = about_label_height(dpi);
    // SAFETY: 参数有效；系统复制文本。
    let label = unsafe {
        CreateWindowExW(
            Default::default(),
            windows::core::w!("STATIC"),
            windows::core::PCWSTR(text.as_ptr()),
            WS_CHILD | WS_VISIBLE | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(static_wrap() as u32),
            x(ABOUT_PAD),
            y(ABOUT_PAD),
            x(ABOUT_TEXT_W),
            label_h,
            Some(hwnd),
            Some(HMENU(ID_STATIC_BASE as isize as *mut core::ffi::c_void)),
            None,
            None,
        )
    };
    if let Ok(h) = label {
        // SAFETY: 只记下字体句柄。
        unsafe {
            SendMessageW(h, WM_SETFONT, Some(WPARAM(st.font.0 as usize)), Some(LPARAM(1)));
        }
    }
    // SAFETY: 创建「确定」按钮。
    unsafe {
        create_ctl(
            hwnd,
            "BUTTON",
            BS_PUSHBUTTON,
            (
                x(ABOUT_TEXT_W + ABOUT_PAD - ABOUT_BTN_W),
                y(ABOUT_PAD + label_h + ABOUT_GAP),
                x(ABOUT_BTN_W),
                y(ABOUT_BTN_H),
            ),
            "确定",
            ID_ABOUT_OK,
            &st,
        );
    }
}

/// 静态文本的自动换行样式（`SS_LEFT` = 0，多行靠 `\r\n`）。
fn static_wrap() -> i32 {
    // SS_EDITCONTROL = 0x2000：让 STATIC 按编辑框的方式换行，行距更紧凑、末尾不吞行。
    0x2000
}

/// 显示关于窗口（模态式的独立窗口，但消息仍由主循环派发）。
///
/// 关于窗只显示版本与静态说明，不读取共享配置；`_shared` 仅为保持既有调用方签名。
pub fn show_about() -> Result<HWND, SettingsError> {
    if let Some(h) = find_existing(ABOUT_CLASS) {
        // SAFETY: 句柄有效。
        unsafe {
            let _ = ShowWindow(h, SW_SHOWNORMAL);
        }
        return Ok(h);
    }
    let hinstance = module_instance()?;
    register_class(ABOUT_CLASS, about_wndproc, hinstance)?;
    let class = wide(ABOUT_CLASS);
    let title = wide("关于 Meowody");
    let dpi = system_dpi();
    // SAFETY: 参数有效；无 lpCreateParams。
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            windows::core::PCWSTR(class.as_ptr()),
            windows::core::PCWSTR(title.as_ptr()),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT_I32,
            CW_USEDEFAULT_I32,
            {
                let (w, _) = client_to_window_size(
                    ABOUT_TEXT_W + ABOUT_PAD * 2,
                    ABOUT_PAD * 2 + ABOUT_BTN_H + ABOUT_GAP,
                    WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
                    dpi,
                );
                w
            },
            {
                let label_h = about_label_height(dpi);
                let (_, h) = client_to_window_size(
                    ABOUT_TEXT_W + ABOUT_PAD * 2,
                    ABOUT_PAD * 2 + ABOUT_BTN_H + ABOUT_GAP + label_h,
                    WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
                    dpi,
                );
                h
            },
            None,
            None,
            Some(hinstance),
            None,
        )
    };
    let hwnd = hwnd.map_err(|e| SettingsError(format!("创建关于窗口失败：{e}")))?;
    // SAFETY: 句柄有效。
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    Ok(hwnd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch9_shared_log_dir_can_be_overridden_by_session() {
        let s = SettingsShared::new(meowody_core::Config::default());
        assert!(
            s.log_dir().ends_with("logs"),
            "默认日志目录应指向 logs：{:?}",
            s.log_dir()
        );
        let custom = std::path::PathBuf::from(r"C:\Temp\MeowodyTestLogs");
        s.set_log_dir(custom.clone());
        assert_eq!(s.log_dir(), custom);
    }

    /// M-16：设置互斥量中毒后 `config()` 必须恢复真实配置（`into_inner`），
    /// 不能返回默认值——否则下一次 `save_config`（含退出保存）会把用户
    /// `config.toml` 覆盖成默认配置。
    #[test]
    fn config_recovers_real_values_from_poisoned_lock() {
        let s = SettingsShared::new(meowody_core::Config::default());
        assert!(s.update(|c| c.spectrum.band_count = 20), "预置一个非默认值");
        let original = s.config();
        assert_eq!(original.spectrum.band_count, 20);

        // 锁内 panic → 互斥量中毒（设置窗口的 update 闭包就在锁内运行）。
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = s.config.lock().expect("测试自证：此时锁未被占用");
            panic!("毒化设置互斥量");
        }));

        let after = s.config();
        assert_eq!(
            after.spectrum.band_count, 20,
            "中毒后 config() 必须返回真实配置而不是默认值"
        );
        assert_eq!(after, original);
        // 中毒后 with()/update() 也要继续可用（与本修复前的行为一致）。
        assert!(s.update(|c| c.lyrics.offline = true), "中毒后 update 仍应生效");
        assert!(s.with(|c| c.lyrics.offline));
    }

    /// 原生设置窗的 `sync_controls` 必须同步诊断复选框（原先遗漏 ID_DIAG_ON，
    /// Web 页改了 `diagnostics.enabled` 后回到原生窗会显示旧勾选态）。
    #[test]
    fn sync_controls_syncs_diagnostics_checkbox() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let src = std::fs::read_to_string(format!("{manifest}/src/settings.rs")).expect("读 settings.rs");
        let cut = src.rfind("#[cfg(test)]").expect("测试模块标记");
        let production = &src[..cut];
        let start = production.find("fn sync_controls(").expect("sync_controls 定义");
        let tail = &production[start..];
        let end = tail.find("// ---- 关于窗口 ----").expect("关于窗口分节");
        let body = &tail[..end];
        assert!(
            body.contains("check(hwnd, ID_DIAG_ON, c.diagnostics.enabled)"),
            "sync_controls 必须同步诊断复选框"
        );
    }

    #[test]
    fn about_text_states_exclusive_mode_limitation() {
        // AC-4.7：关于页必须有一句独占模式不可捕获的说明（中文、无 TODO/FIXME）。
        let t = about_text("0.1.0");
        assert!(t.contains("独占模式"), "必须提到独占模式：\n{t}");
        assert!(
            t.contains("环回捕获不到") || t.contains("捕获不到"),
            "必须说明捕获不到：\n{t}"
        );
        assert!(t.contains("共享模式"), "必须给出解决办法：\n{t}");
        assert!(!t.contains("TODO"), "不能留 TODO：\n{t}");
        assert!(!t.contains("FIXME"), "不能留 FIXME：\n{t}");
    }

    #[test]
    fn about_text_states_network_boundary() {
        // AC-NF7.5：关于页的联网口径必须与实际行为一致。
        let t = about_text("0.1.0");
        assert!(t.contains("本软件不联网"), "必须写明不联网：\n{t}");
        assert!(t.contains("歌词检索"), "必须写明唯一下载行为：\n{t}");
        assert!(t.contains("完全离线模式"), "必须提到离线开关：\n{t}");
        assert!(t.contains("MIT"), "必须写明许可证");
        assert!(t.contains("不收集使用统计") && t.contains("不自动更新"));
    }

    #[test]
    fn about_text_contains_version() {
        assert!(about_text("9.9.9").contains("Meowody 9.9.9"));
    }

    #[test]
    fn shared_starts_clean_and_becomes_dirty_only_on_change() {
        let s = SettingsShared::new(Config::default());
        assert!(!s.is_dirty());
        assert_eq!(s.take_dirty(), None);

        // 改成同一个值不算改动（用户点开下拉框又选回原值）。
        assert!(!s.update(|c| c.spectrum.band_count = meowody_core::BAND_COUNT_DEFAULT));
        assert!(!s.is_dirty(), "没变就不该置脏");

        assert!(s.update(|c| c.spectrum.band_count = 20));
        assert!(s.is_dirty());
        assert_eq!(
            s.save_state(),
            SaveState::Saving,
            "批次 10：改动一旦写入内存就应立即反映为保存中，不等主循环下一拍"
        );
        let taken = s.take_dirty().expect("有改动就该拿出配置");
        assert_eq!(taken.spectrum.band_count, 20);
        assert!(!s.is_dirty(), "取走后脏标记必须清掉");
        assert_eq!(s.take_dirty(), None, "不能重复取");
    }

    #[test]
    fn shared_actions_are_drained_once() {
        let s = SettingsShared::new(Config::default());
        assert!(s.take_actions().is_empty());
        s.push_action(SettingsAction::ExportDiagnostics);
        s.push_action(SettingsAction::ShowAbout);
        assert_eq!(
            s.take_actions(),
            vec![SettingsAction::ExportDiagnostics, SettingsAction::ShowAbout]
        );
        assert!(s.take_actions().is_empty());
    }

    #[test]
    fn diagnostics_round_trip() {
        let s = SettingsShared::new(Config::default());
        assert_eq!(s.diagnostics(), "");
        s.set_diagnostics("edge=Left dpi=96".into());
        assert_eq!(s.diagnostics(), "edge=Left dpi=96");
    }

    #[test]
    fn scaled_coordinates_follow_dpi() {
        // 96 dpi 下设计坐标就是 Px；144 dpi 下按 1.5 倍。
        assert_eq!(scaled(96, 96), 96);
        assert_eq!(scaled(96, 144), 144);
        assert_eq!(scaled(10, 144), 15);
        // 0 dpi（查询失败）必须退回 96，不能算出 0 尺寸的控件。
        assert_eq!(scaled(96, 0), 96);
    }

    #[test]
    fn wide_strings_are_nul_terminated() {
        let w = wide("abc");
        assert_eq!(w, vec![97, 98, 99, 0]);
        assert_eq!(wide("").last(), Some(&0));
    }

    #[test]
    fn band_combo_index_maps_back_to_count() {
        // 下拉框第 i 项对应柱数 BAND_COUNT_MIN + i。
        for n in BAND_COUNT_MIN..=BAND_COUNT_MAX {
            let idx = (n - BAND_COUNT_MIN) as usize;
            assert_eq!(BAND_COUNT_MIN + idx as u8, n);
        }
        assert_eq!((BAND_COUNT_MAX - BAND_COUNT_MIN) + 1, 24, "9..=32 共 24 项");
    }

    /// A-6：combo index ↔ 配置值必须互逆，且越界 index 被夹回而不是写坏配置。
    ///
    /// 证伪要点：把 `combo_value` 的 `.min(max)` 去掉，越界 index 那条会红；
    /// 把 `combo_index_for` 的 clamp 去掉，越界值那条会红。
    #[test]
    fn a6_combo_value_round_trip_and_clamp() {
        // 字号 15..=23
        for v in LYRIC_CUR_EPX_MIN..=LYRIC_CUR_EPX_MAX {
            assert_eq!(
                combo_value(
                    combo_index_for(v, LYRIC_CUR_EPX_MIN, LYRIC_CUR_EPX_MAX),
                    LYRIC_CUR_EPX_MIN,
                    LYRIC_CUR_EPX_MAX
                ),
                v,
                "字号往返"
            );
        }
        // 越界 index：夹到 max，不能写出 255
        assert_eq!(
            combo_value(usize::MAX, LYRIC_CUR_EPX_MIN, LYRIC_CUR_EPX_MAX),
            LYRIC_CUR_EPX_MAX
        );
    }

    /// 批次 2：频谱数值下拉的档位映射。合法档位必须往返一致；
    /// 越界 index / 越界配置值都夹回范围内；非整档配置值四舍五入到最近档位。
    ///
    /// 证伪要点：去掉 `stepped_value` 的 `.min(max)` 或把 `saturating_*` 换回普通算术，
    /// 越界与 `usize::MAX` 断言会红；把 `step/2` 去掉，非整档取整断言会红。
    #[test]
    fn spectrum_stepped_combo_round_trip_and_clamp() {
        let height = |idx: usize| {
            stepped_value(
                idx,
                SPECTRUM_HEIGHT_MIN_PERCENT,
                SPECTRUM_HEIGHT_MAX_PERCENT,
                SPECTRUM_HEIGHT_STEP,
            )
        };
        let height_idx = |v: u8| {
            stepped_index_for(
                v,
                SPECTRUM_HEIGHT_MIN_PERCENT,
                SPECTRUM_HEIGHT_MAX_PERCENT,
                SPECTRUM_HEIGHT_STEP,
            )
        };
        let sens = |idx: usize| {
            stepped_value(
                idx,
                SPECTRUM_SENSITIVITY_MIN_PERCENT,
                SPECTRUM_SENSITIVITY_MAX_PERCENT,
                SPECTRUM_SENSITIVITY_STEP,
            )
        };
        let sens_idx = |v: u8| {
            stepped_index_for(
                v,
                SPECTRUM_SENSITIVITY_MIN_PERCENT,
                SPECTRUM_SENSITIVITY_MAX_PERCENT,
                SPECTRUM_SENSITIVITY_STEP,
            )
        };
        let hz = |idx: usize| {
            stepped_value(
                idx,
                SPECTRUM_SAMPLE_HZ_MIN,
                SPECTRUM_SAMPLE_HZ_MAX,
                SPECTRUM_SAMPLE_HZ_STEP,
            )
        };
        let hz_idx = |v: u8| {
            stepped_index_for(
                v,
                SPECTRUM_SAMPLE_HZ_MIN,
                SPECTRUM_SAMPLE_HZ_MAX,
                SPECTRUM_SAMPLE_HZ_STEP,
            )
        };

        // 显示高度：30..=100%，每 5% 一档，共 15 档。
        let mut count = 0usize;
        for v in (SPECTRUM_HEIGHT_MIN_PERCENT..=SPECTRUM_HEIGHT_MAX_PERCENT).step_by(SPECTRUM_HEIGHT_STEP as usize) {
            assert_eq!(height(height_idx(v)), v, "高度档位往返 {v}%");
            assert_eq!(height(count), v, "高度第 {count} 档应映射到 {v}%");
            count += 1;
        }
        assert_eq!(count, 15, "30–100% 每 5% 共 15 档");

        // 灵敏度：10..=150%，每 10% 一档，共 15 档。
        let mut count = 0usize;
        for v in (SPECTRUM_SENSITIVITY_MIN_PERCENT..=SPECTRUM_SENSITIVITY_MAX_PERCENT)
            .step_by(SPECTRUM_SENSITIVITY_STEP as usize)
        {
            assert_eq!(sens(sens_idx(v)), v, "灵敏度档位往返 {v}%");
            assert_eq!(sens(count), v, "灵敏度第 {count} 档应映射到 {v}%");
            count += 1;
        }
        assert_eq!(count, 15, "10–150% 每 10% 共 15 档");
        assert_eq!(count, 15, "用户要求灵敏度档位 10,20,...,150 共 15 档");

        // 采样频率：5..=30 Hz，每 1 Hz 一档，共 26 档。
        let mut count = 0usize;
        for v in (SPECTRUM_SAMPLE_HZ_MIN..=SPECTRUM_SAMPLE_HZ_MAX).step_by(SPECTRUM_SAMPLE_HZ_STEP as usize) {
            assert_eq!(hz(hz_idx(v)), v, "采样频率档位往返 {v} Hz");
            count += 1;
        }
        assert_eq!(count, 26, "5–30 Hz 每 1 Hz 共 26 档");

        // 越界 index：夹到 max，不能算术回绕或写出 255。
        assert_eq!(height(usize::MAX), SPECTRUM_HEIGHT_MAX_PERCENT);
        assert_eq!(sens(1_000), SPECTRUM_SENSITIVITY_MAX_PERCENT);
        assert_eq!(sens(count - 1), SPECTRUM_SENSITIVITY_MAX_PERCENT);
        assert_eq!(sens(count), SPECTRUM_SENSITIVITY_MAX_PERCENT, "越界 index 夹到 150%");
        assert_eq!(hz(1_000), SPECTRUM_SAMPLE_HZ_MAX);

        // 越界配置值：同步下拉时夹到合法档位（末档 index）。
        assert_eq!(height_idx(0), 0);
        assert_eq!(height_idx(255), 14);
        assert_eq!(sens_idx(255), 14);
        assert_eq!(hz_idx(255), 25);

        // 非整档配置值：四舍五入到最近档位（32→30%，33→35%）。
        assert_eq!(height_idx(32), 0);
        assert_eq!(height_idx(33), 1);
        assert_eq!(height(1), 35);

        // 灵敏度非整档配置值：就近吸附到 10% 的合法档位（14→10%，15→20%，以旧 5% 档位
        // 配置值 15% 为例，仍能落到可显示档位而不是越界）。
        assert_eq!(sens_idx(10), 0);
        assert_eq!(sens_idx(14), 0, "14% 吸附到 10%");
        assert_eq!(sens_idx(15), 1, "15% 与 10/20 等距，四舍五入到 20%");
        assert_eq!(sens_idx(105), 10, "105% 与 100/110 等距，四舍五入到 110%");
        assert_eq!(sens_idx(104), 9, "104% 吸附到 100%");
        assert_eq!(sens(1), 20);
        assert_eq!(sens(10), 110);

        // 防御：step=0 不除零、不 panic。
        assert_eq!(stepped_value(7, 30, 100, 0), 30);
        assert_eq!(stepped_index_for(50, 30, 100, 0), 0);

        // 默认配置必须落在合法档位上（默认 100% / 100% / 20 Hz），灵敏度默认 100% = 第 9 档。
        let d = Config::default().spectrum;
        assert_eq!(height(height_idx(d.height_percent)), d.height_percent);
        assert_eq!(sens(sens_idx(d.sensitivity_percent)), d.sensitivity_percent);
        assert_eq!(d.sensitivity_percent, 100);
        assert_eq!(sens_idx(d.sensitivity_percent), 9, "默认 100% 是合法档位（10+9×10）");
        assert_eq!(hz(hz_idx(d.sample_hz)), d.sample_hz);
    }

    /// 批次 2：三个新枚举的下拉 index ↔ 配置值映射；越界 index 必须返回 None。
    #[test]
    fn spectrum_enum_index_round_trip_with_all() {
        // v11：原有六种主频谱样式全部保留且顺序不变；底边声波改为独立叠加开关，不再是下拉选项。
        assert_eq!(SpectrumStyle::ALL.len(), 6, "六种主频谱样式");
        assert_eq!(SpectrumStyle::ALL[5], SpectrumStyle::Area);
        assert_eq!(SpectrumStyle::ALL[5].label(), "面积");
        for (i, m) in SpectrumStyle::ALL.iter().enumerate() {
            assert_eq!(enum_index(&SpectrumStyle::ALL, m), Some(i), "样式 {m:?} 的 index");
            assert_eq!(enum_at(&SpectrumStyle::ALL, i), Some(*m), "样式第 {i} 项");
        }
        assert_eq!(enum_at(&SpectrumStyle::ALL, 6), None);
        assert_eq!(enum_at(&SpectrumStyle::ALL, 7), None);
        assert_eq!(enum_at(&SpectrumStyle::ALL, usize::MAX), None);

        assert_eq!(SpectrumColorSource::ALL.len(), 2, "两种取色来源");
        for (i, m) in SpectrumColorSource::ALL.iter().enumerate() {
            assert_eq!(enum_index(&SpectrumColorSource::ALL, m), Some(i), "取色来源 {m:?}");
            assert_eq!(enum_at(&SpectrumColorSource::ALL, i), Some(*m));
        }
        assert_eq!(enum_at(&SpectrumColorSource::ALL, 2), None);
        assert_eq!(enum_at(&SpectrumColorSource::ALL, usize::MAX), None);

        assert_eq!(SpectrumCaptureSource::ALL.len(), 3, "三种采集源");
        for (i, m) in SpectrumCaptureSource::ALL.iter().enumerate() {
            assert_eq!(enum_index(&SpectrumCaptureSource::ALL, m), Some(i), "采集源 {m:?}");
            assert_eq!(enum_at(&SpectrumCaptureSource::ALL, i), Some(*m));
        }
        assert_eq!(enum_at(&SpectrumCaptureSource::ALL, 3), None);
        assert_eq!(enum_at(&SpectrumCaptureSource::ALL, usize::MAX), None);

        // 默认配置必须能被定位到合法项（构建/同步不会落到 unwrap_or(0) 的兜底）。
        let c = Config::default();
        assert!(enum_index(&SpectrumStyle::ALL, &c.spectrum.style).is_some());
        assert!(enum_index(&SpectrumColorSource::ALL, &c.spectrum.color_source).is_some());
        assert!(enum_index(&SpectrumCaptureSource::ALL, &c.spectrum.capture_source).is_some());
    }

    /// 批次 3：歌词颜色 / 对齐枚举的下拉 index ↔ 配置值映射；越界 index 必须返回 None。
    #[test]
    fn karaoke_and_layout_enum_index_round_trip_with_all() {
        assert_eq!(
            LyricColorPreset::ALL.len(),
            12,
            "十二种歌词颜色预设（原六项 + 新增六项：暖橙/珊瑚/薰衣草/青柠/奶油/雾蓝）"
        );
        for (i, m) in LyricColorPreset::ALL.iter().enumerate() {
            assert_eq!(enum_index(&LyricColorPreset::ALL, m), Some(i), "颜色 {m:?} 的 index");
            assert_eq!(enum_at(&LyricColorPreset::ALL, i), Some(*m), "颜色第 {i} 项");
            assert_eq!(
                LyricColorPreset::parse(m.as_str()),
                Some(*m),
                "序列化字符串可解析回原枚举"
            );
            assert!(!m.label().is_empty(), "每种颜色必须有中文标签");
        }
        assert_eq!(LyricColorPreset::ALL[0], LyricColorPreset::White, "首项必须是白色");
        // 新增六项紧接原六项之后，顺序固定；旧窗口中通过通用 enum_index/enum_at 下拉
        // 选择与保存，不依赖固定 6 项数组长度。
        assert_eq!(LyricColorPreset::ALL[6], LyricColorPreset::WarmOrange, "第 7 项为暖橙");
        assert_eq!(enum_at(&LyricColorPreset::ALL, 6), Some(LyricColorPreset::WarmOrange));
        assert_eq!(LyricColorPreset::ALL[7], LyricColorPreset::Coral, "第 8 项为珊瑚");
        assert_eq!(enum_at(&LyricColorPreset::ALL, 7), Some(LyricColorPreset::Coral));
        assert_eq!(
            enum_at(&LyricColorPreset::ALL, 11),
            Some(LyricColorPreset::MistBlue),
            "末项为雾蓝"
        );
        assert_eq!(enum_at(&LyricColorPreset::ALL, 12), None);
        assert_eq!(enum_at(&LyricColorPreset::ALL, usize::MAX), None);

        assert_eq!(LyricAlignment::ALL.len(), 3, "三种对齐方式");
        for (i, m) in LyricAlignment::ALL.iter().enumerate() {
            assert_eq!(enum_index(&LyricAlignment::ALL, m), Some(i), "对齐 {m:?} 的 index");
            assert_eq!(enum_at(&LyricAlignment::ALL, i), Some(*m), "对齐第 {i} 项");
            assert!(!m.label().is_empty(), "每种对齐必须有中文标签");
        }
        assert_eq!(enum_at(&LyricAlignment::ALL, 3), None);
        assert_eq!(enum_at(&LyricAlignment::ALL, usize::MAX), None);

        // 默认配置必须能定位到合法项：颜色 White→0，对齐 Left→1（顺序：居中/左对齐/右对齐）。
        let c = Config::default();
        assert_eq!(enum_index(&LyricColorPreset::ALL, &c.lyrics.karaoke.lit_color), Some(0));
        assert_eq!(
            enum_index(&LyricColorPreset::ALL, &c.lyrics.karaoke.rest_color),
            Some(0)
        );
        assert_eq!(enum_index(&LyricAlignment::ALL, &c.lyrics.layout.alignment), Some(1));
        assert_eq!(LyricAlignment::ALL[1], LyricAlignment::Left);
    }

    /// 批次 3：过渡带宽度下拉的档位映射。合法档位往返一致，越界 index 返回 None，
    /// 非整档配置值取最近档位，越界配置值先夹到 0..=50。
    #[test]
    fn karaoke_feather_combo_round_trip_and_clamp() {
        assert_eq!(KARAOKE_FEATHER_OPTIONS, [0, 5, 10, 15, 20, 30, 50]);
        assert_eq!(KARAOKE_FEATHER_OPTIONS.len(), 7, "0/5/10/15/20/30/50 共 7 档");
        for (i, &v) in KARAOKE_FEATHER_OPTIONS.iter().enumerate() {
            assert_eq!(feather_value(i), Some(v), "第 {i} 档应为 {v}%");
            assert_eq!(feather_index_for(v), i, "{v}% 应回到第 {i} 档");
        }
        // 越界 index：None（事件忽略），不能 panic。
        assert_eq!(feather_value(KARAOKE_FEATHER_OPTIONS.len()), None);
        assert_eq!(feather_value(usize::MAX), None);

        // 0 = 整字硬切，文案单独标明；其余显示百分比。
        assert_eq!(feather_label(0), "关闭（整字硬切）");
        assert_eq!(feather_label(5), "5%");
        assert_eq!(feather_label(50), "50%");

        // 非整档配置值：取最近档位（距离相同取较小档）。
        assert_eq!(feather_index_for(1), 0);
        assert_eq!(feather_index_for(12), 2, "12% 最近 10%");
        assert_eq!(feather_index_for(13), 3, "13% 最近 15%");
        assert_eq!(feather_index_for(25), 4, "25% 与 20/30 等距，取较小档 20%");
        assert_eq!(feather_index_for(49), 6);
        // 越界配置值：先夹到 [0, 50] 再选档（50% 为末档）。
        assert_eq!(feather_index_for(51), 6);
        assert_eq!(feather_index_for(255), 6);

        // 默认值 10% 必须落在合法档位（index 2）。
        assert_eq!(
            feather_index_for(Config::default().lyrics.karaoke.feather_percent),
            2,
            "默认 10% 应对应第 2 档"
        );
        // 任意 u8 配置值都不 panic，且选出的档位自身合法。
        for v in 0..=u8::MAX {
            let idx = feather_index_for(v);
            let picked = feather_value(idx).expect("index 必须来自档位表");
            assert!((KARAOKE_FEATHER_MIN_PERCENT..=KARAOKE_FEATHER_MAX_PERCENT).contains(&picked));
        }
    }

    /// 批次 3：已唱 / 未唱不透明度下拉的档位映射（批次 8 解耦：绝对百分比，
    /// 无「跟随主题」）。合法档位往返一致，越界 index 返回 None，非整档配置值取最近百分比档。
    #[test]
    fn karaoke_opacity_combo_round_trip_and_clamp() {
        assert_eq!(KARAOKE_OPACITY_OPTIONS, [100, 90, 80, 70, 60, 50, 30]);
        assert_eq!(KARAOKE_OPACITY_OPTIONS.len(), 7, "7 个百分比档，无「跟随主题」");
        for (i, &opt) in KARAOKE_OPACITY_OPTIONS.iter().enumerate() {
            assert_eq!(opacity_value(i), Some(opt), "第 {i} 档应为 {opt:?}");
            assert_eq!(opacity_index_for(opt), i, "{opt:?} 应回到第 {i} 档");
        }
        // 越界 index：None（事件忽略），不能 panic。
        assert_eq!(opacity_value(KARAOKE_OPACITY_OPTIONS.len()), None);
        assert_eq!(opacity_value(usize::MAX), None);

        // 文案：百分比。
        assert_eq!(opacity_label(100), "100%");
        assert_eq!(opacity_label(30), "30%");

        // 非整档配置值：取最近百分比档；等距时取较高档（数组里靠前）。
        assert_eq!(opacity_index_for(75), 2, "75% 与 80/70 等距，取 80%");
        assert_eq!(opacity_index_for(65), 3, "65% 与 70/60 等距，取 70%");
        assert_eq!(opacity_index_for(45), 5, "45% 最近 50%");
        assert_eq!(opacity_index_for(35), 6, "35% 最近 30%");
        // 越界配置值：自然落到最近的 100% / 30%。
        assert_eq!(opacity_index_for(255), 0);
        assert_eq!(opacity_index_for(0), 6);

        // 默认配置：lit 100% → 首档，rest 80% → 第 2 档。
        let d = Config::default().lyrics.karaoke;
        assert_eq!(opacity_index_for(d.lit_opacity), 0);
        assert_eq!(opacity_index_for(d.rest_opacity), 2);
        // 任意 u8 配置值都不 panic，且选出的档位自身合法。
        for v in 0..=u8::MAX {
            let idx = opacity_index_for(v);
            let picked = opacity_value(idx).expect("index 必须来自档位表");
            assert!(picked <= 100, "选出的不透明度不能超过 100%");
        }
    }

    /// 批次 3：九个新设置都通过 SettingsShared::update 立即进入内存配置并置脏；
    /// 重复写同一个值不置脏（与其他设置项一致），未触碰的旧设置保持不变。
    #[test]
    fn batch3_settings_update_takes_effect_and_marks_dirty() {
        let s = SettingsShared::new(Config::default());
        let before = s.config();
        assert!(s.update(|c| c.lyrics.karaoke.enabled = false));
        assert!(!s.update(|c| c.lyrics.karaoke.enabled = false), "同值不置脏");
        assert!(s.update(|c| c.lyrics.karaoke.feather_percent = 30));
        assert!(s.update(|c| c.lyrics.karaoke.lit_color = LyricColorPreset::WarmGold));
        assert!(s.update(|c| c.lyrics.karaoke.rest_color = LyricColorPreset::SkyBlue));
        assert!(s.update(|c| c.lyrics.karaoke.lit_opacity = 70));
        assert!(s.update(|c| c.lyrics.karaoke.rest_opacity = 50));
        assert!(s.update(|c| c.lyrics.layout.alignment = LyricAlignment::Right));
        assert!(s.update(|c| c.lyrics.layout.center_last_only = true));
        assert!(s.update(|c| c.lyrics.layout.animate_centering = false));
        assert!(s.is_dirty());
        let after = s.take_dirty().expect("改动后应取出新配置");
        assert!(!s.is_dirty(), "取走后脏标记清空");
        assert!(!after.lyrics.karaoke.enabled);
        assert_eq!(after.lyrics.karaoke.feather_percent, 30);
        assert_eq!(after.lyrics.karaoke.lit_color, LyricColorPreset::WarmGold);
        assert_eq!(after.lyrics.karaoke.rest_color, LyricColorPreset::SkyBlue);
        assert_eq!(after.lyrics.karaoke.lit_opacity, 70);
        assert_eq!(after.lyrics.karaoke.rest_opacity, 50);
        assert_eq!(after.lyrics.layout.alignment, LyricAlignment::Right);
        assert!(after.lyrics.layout.center_last_only);
        assert!(!after.lyrics.layout.animate_centering);
        // 未触碰的旧设置保持不变。
        assert_eq!(after.lyrics.enabled, before.lyrics.enabled);
        assert_eq!(after.lyrics.text, before.lyrics.text);
        assert_eq!(after.spectrum, before.spectrum);
        assert_eq!(after.theme, before.theme);
    }

    /// 控件 ID 唯一性：1022+ 新控件延续 1002 号段且完整连续；静态文本无重复并与控件号段隔离。
    #[test]
    fn control_and_static_ids_are_unique_and_continuous() {
        let controls = [
            ID_THEME,
            ID_SPECTRUM_ON,
            ID_BANDS,
            ID_LYRICS_ON,
            ID_OFFLINE,
            ID_CONVERSION,
            ID_DIAG_TEXT,
            ID_EXPORT,
            ID_OPEN_LOG,
            ID_ABOUT,
            ID_CLOSE,
            ID_DIAG_ON,
            ID_LYRIC_FONT,
            ID_AVOID_ICONS,
            ID_SPACING_PRESET,
            ID_FILTER_CREDITS,
            ID_FILTER_PLACEHOLDERS,
            ID_HIDE_KANA,
            ID_HIDE_BRACKETS,
            ID_SPECTRUM_STYLE,
            ID_SPECTRUM_HEIGHT,
            ID_SPECTRUM_SENSITIVITY,
            ID_SPECTRUM_SAMPLE_HZ,
            ID_SPECTRUM_RELATIVE_GAIN,
            ID_SPECTRUM_COLOR_SOURCE,
            ID_SPECTRUM_CAPTURE_SOURCE,
            ID_KARAOKE_ON,
            ID_KARAOKE_FEATHER,
            ID_KARAOKE_LIT_COLOR,
            ID_KARAOKE_REST_COLOR,
            ID_KARAOKE_LIT_OPACITY,
            ID_KARAOKE_REST_OPACITY,
            ID_LYRIC_ALIGNMENT,
            ID_LYRIC_CENTER_LAST_ONLY,
            ID_LYRIC_ANIMATE_CENTERING,
            ID_COVER_SPECTRUM_GAP,
            ID_SPECTRUM_LYRICS_GAP,
            ID_LYRIC_BOX_WIDTH,
            ID_NEXT_LINE_OFFSET,
            ID_COVER_MARGIN,
            ID_LYRIC_EDGE_FADE,
            ID_MOTION_TRANSITION,
            ID_MOTION_DURATION,
            ID_BG_MATERIAL,
            ID_BG_KEEP_IDLE,
            ID_BG_BASE_LAYER,
            ID_BG_COVER_TEXTURE,
            ID_BG_TEXTURE_OPACITY,
            ID_BG_STRENGTH,
            ID_BG_STYLE,
            ID_HOTKEYS_ENABLED,
            ID_CACHE_NO_LYRICS,
        ];
        assert_eq!(
            controls.len(),
            52,
            "1002..=1056 中 1017（原快进步长）与 1054/1055（原两个取色开关）已退役，共 52 个控件 ID"
        );
        assert_eq!(
            ID_SPECTRUM_STYLE,
            ID_HIDE_BRACKETS + 1,
            "新控件从批次 1 最大值 1021 延续"
        );
        assert_eq!(ID_SPECTRUM_CAPTURE_SOURCE, 1028, "批次 2 控件分配 1022..=1028 连续");
        assert_eq!(
            ID_KARAOKE_ON,
            ID_SPECTRUM_CAPTURE_SOURCE + 1,
            "批次 3 控件从批次 2 最大值 1028 之后延续"
        );
        assert_eq!(ID_LYRIC_ANIMATE_CENTERING, 1037, "批次 3 控件分配 1029..=1037 连续");
        assert_eq!(
            ID_COVER_SPECTRUM_GAP,
            ID_LYRIC_ANIMATE_CENTERING + 1,
            "批次 4 控件从批次 3 最大值 1037 之后延续"
        );
        assert_eq!(ID_MOTION_DURATION, 1045, "批次 4 控件分配 1038..=1045 连续");
        assert_eq!(
            ID_BG_MATERIAL,
            ID_MOTION_DURATION + 1,
            "批次 5 控件从批次 4 最大值 1045 之后延续"
        );
        assert_eq!(ID_BG_STYLE, 1052, "批次 5 控件分配 1046..=1052 连续");
        assert_eq!(
            ID_HOTKEYS_ENABLED,
            ID_BG_STYLE + 1,
            "批次 6 控件从批次 5 最大值 1052 之后延续"
        );
        assert_eq!(ID_CACHE_NO_LYRICS, 1056, "保留的缓存开关号段不变；1054/1055 留空不复用");
        assert_eq!(
            ID_CACHE_NO_LYRICS,
            ID_HOTKEYS_ENABLED + 3,
            "1053 与 1056 之间留出退役号段"
        );
        let mut sorted = controls.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), controls.len(), "控件 ID 不能重复");
        let expected: Vec<i32> = (1002..=1056).filter(|id| !matches!(*id, 1017 | 1054 | 1055)).collect();
        assert_eq!(sorted, expected, "除退役的 1017/1054/1055 外控件 ID 必须连续且唯一");

        let statics = [
            ID_STATIC_BASE,
            ID_STATIC_BASE + 1,
            ID_STATIC_BASE + 2,
            ID_STATIC_BASE + 3,
            ID_STATIC_BASE + 4,
            ID_STATIC_BASE + 11,
            ID_STATIC_BASE + 13,
            ID_STATIC_BASE + 15,
            ID_STATIC_BASE + 20,
            ID_STATIC_BASE + 21,
            ID_STATIC_BASE + 22,
            ID_STATIC_BASE + 25,
            ID_STATIC_BASE + 26,
            ID_STATIC_BASE + 27,
            ID_STATIC_BASE + 28,
            ID_STATIC_BASE + 29,
            ID_STATIC_BASE + 30,
            ID_STATIC_BASE + 31,
            ID_STATIC_BASE + 32,
            ID_STATIC_BASE + 33,
            ID_STATIC_BASE + 34,
            ID_STATIC_BASE + 35,
            ID_STATIC_BASE + 36,
            ID_STATIC_BASE + 37,
            ID_STATIC_BASE + 38,
            ID_STATIC_BASE + 39,
            ID_STATIC_BASE + 40,
            ID_STATIC_BASE + 41,
            ID_STATIC_BASE + 42,
            ID_STATIC_BASE + 43,
            ID_STATIC_BASE + 44,
            ID_STATIC_BASE + 45,
            ID_STATIC_BASE + 5,
            ID_STATIC_BASE + 46,
            ID_STATIC_BASE + 47,
            ID_STATIC_BASE + 48,
            ID_STATIC_BASE + 49,
            ID_STATIC_BASE + 50,
            ID_STATIC_BASE + 6,
            ID_STATIC_BASE + 51,
        ];
        assert_eq!(
            statics.len(),
            40,
            "七个分组框 + 33 个静态标签（含批次 5 / 6 各 1 个说明；原快进步长两个标签与外观方向说明已删除）"
        );
        let mut static_sorted = statics.to_vec();
        static_sorted.sort_unstable();
        static_sorted.dedup();
        assert_eq!(static_sorted.len(), statics.len(), "静态文本 ID 不能重复");
        assert_eq!(
            static_sorted.last().copied(),
            Some(ID_STATIC_BASE + 51),
            "批次 6 静态标签延续到 +51（+6 为分组框，+51 为两行热键说明；+22 复用为间距档位标签）"
        );
        assert!(
            !statics.contains(&(ID_STATIC_BASE + 10)),
            "外观方向说明（+10）已删除，号段留空不复用"
        );
        assert_eq!(
            ID_STATIC_BASE + 5,
            2005,
            "批次 5 分组框沿用 groups 循环的 ID_STATIC_BASE + i"
        );
        assert_eq!(ID_STATIC_BASE + 46, 2046, "批次 5 首个标签紧接批次 4 的 +45");
        assert_eq!(
            ID_STATIC_BASE + 6,
            2006,
            "批次 6 分组框沿用 groups 循环的 ID_STATIC_BASE + i"
        );
        assert_eq!(ID_STATIC_BASE + 51, 2051, "批次 6 热键说明紧接批次 5 的 +50");
        for id in &controls {
            assert!(!statics.contains(id), "控件 ID {id} 与静态 ID 冲突");
            assert_ne!(*id, ID_ABOUT_OK, "设置控件与关于窗口按钮 ID 冲突");
        }
        assert!(
            statics
                .iter()
                .all(|id| (ID_STATIC_BASE..ID_STATIC_BASE + 100).contains(id)),
            "静态 ID 全部留在 2000 号段"
        );
        assert!(ID_ABOUT_OK > *static_sorted.last().unwrap());
    }

    /// 布局预算：96 dpi 客户区高 <= 850；批次 3 歌词区两列 8 行后底部「关于/关闭」仍可见。
    #[test]
    fn settings_layout_fits_height_budget_and_bottom_buttons_visible() {
        const { assert!(DESIGN_H <= 850, "DESIGN_H 超出 850 预算") };
        const { assert!(DESIGN_H >= 842, "至少容纳批次 3 的 842 设计高度") };
        assert_eq!(DESIGN_W, 470);
        // 歌词分组 382..616（234 高）：8 行行距 26，首行 y=398，末行 y=580（标签底 606）。
        let lyric_rows = [398, 424, 450, 476, 502, 528, 554, 580];
        assert_eq!(lyric_rows.len(), 8);
        for pair in lyric_rows.windows(2) {
            assert_eq!(pair[1] - pair[0], 26, "歌词页行距必须与频谱页一致为 26");
        }
        assert_eq!(lyric_rows[0], 398, "歌词首行位置");
        assert!(
            lyric_rows[7] + 6 + 20 <= 616,
            "歌词末行标签必须落在歌词分组 382..616 内"
        );
        // 诊断分组 626..830（204 高），底部按钮 806..830，留 12 Px 底边距。
        assert_eq!(382 + 234, 616, "歌词分组底部");
        assert_eq!(616 + 10 + 204, 830, "诊断分组底部");
        assert_eq!(806 + 24 + 12, DESIGN_H, "底部按钮需在客户区内并留 12 Px 边距");
    }

    /// 批次 4：内容区高于固定 842 客户区，滚动范围覆盖新分组；底部按钮不滚出视口。
    #[test]
    fn batch4_scroll_viewport_reaches_spacing_group_and_keeps_bottom_bar_fixed() {
        assert_eq!(scroll_viewport_height(), DESIGN_H - BOTTOM_BAR_H);
        assert_eq!(scroll_viewport_height(), 806);
        assert_eq!(BOTTOM_BAR_H, 36);
        // 批次 4 分组 836..1124，底部说明到 1116；内容区已因批次 5 / 6 加高到 1554，
        // 滚动上限相应变为 1554 - 806 = 748（批次 4 分组仍整组可达，见 batch5 测试）。
        assert!(836 >= scroll_viewport_height(), "新分组位于初始视口下方");
        assert_eq!(836 + 288, 1124, "间距与滚动分组底部");
        assert!(1094 + 22 <= scroll_content_height(), "末端说明落在可滚动内容内");
        assert_eq!(scroll_max_epx(), 748);
        assert_eq!(scroll_max_epx(), scroll_content_height() - scroll_viewport_height());
        assert_eq!(scroll_viewport_height() + scroll_max_epx(), scroll_content_height());
        // 滚到最底：底部按钮 y=806..830 仍在视口 0..806 之外固定不动。
        assert!(806 >= scroll_viewport_height() - 1, "底部按钮条不参与滚动");
        assert_eq!(806 + 24 + 12, DESIGN_H);
    }

    /// M-13：固定按钮条（设计 y=806..830）必须整体位于滚动视口（0..806）之外，
    /// 这样「视口作 prcScroll」的滚动方案才不会移动它们（按钮与视口不相交）。
    #[test]
    fn m13_fixed_buttons_do_not_intersect_scroll_viewport() {
        let viewport_bottom = scroll_viewport_height();
        // relayout_controls 的固定按钮：move_to(ID_ABOUT/ID_CLOSE, (…, y(806), …, y(24)))。
        let button_top = 806;
        let button_bottom = button_top + 24;
        assert!(
            button_top >= viewport_bottom,
            "按钮条不得与滚动视口相交（按 Win32 语义，与 prcScroll 相交的子窗口会被滚走）"
        );
        assert!(button_bottom <= DESIGN_H, "按钮条需在客户区内");
    }

    /// M-13 回归：`scroll_to` 的 `ScrollWindowEx` 必须以视口矩形作 `prcScroll`、
    /// `prcClip=None`。`prcScroll=None`（整个客户区）会连固定按钮一起滚走；
    /// `prcClip` 只裁剪设备位，挡不住 `SW_SCROLLCHILDREN`。
    #[test]
    fn m13_scroll_to_uses_viewport_as_prc_scroll() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let src = std::fs::read_to_string(format!("{manifest}/src/settings.rs")).expect("读 settings.rs");
        let cut = src.rfind("#[cfg(test)]").expect("测试模块标记");
        let production = &src[..cut];
        let start = production.find("unsafe fn scroll_to(").expect("scroll_to 定义");
        let rest = &production[start..];
        let end = rest.find("\n///").expect("scroll_to 之后应有下一个函数的文档注释");
        let body = &rest[..end];
        let viewport = body
            .find("let viewport = ")
            .expect("必须构造视口矩形（原 clip 裁剪方案已废弃）");
        let call = body.find("ScrollWindowEx(").expect("必须调用 ScrollWindowEx");
        assert!(viewport < call, "视口矩形必须先于调用构造");
        let prc_scroll = body.find("Some(&viewport)").expect("prcScroll 必须是视口矩形");
        assert!(!body.contains("Some(&clip)"), "不得再用 prcClip 挡子窗口滚动");
        let flags = body[prc_scroll..]
            .find("SW_SCROLLCHILDREN")
            .map(|i| prc_scroll + i)
            .expect("滚动标记必须在调用参数里");
        let prc_clip_none = body[prc_scroll..flags]
            .find("None")
            .expect("prcClip 参数必须为 None（紧跟 prcScroll 之后）");
        assert!(prc_clip_none > 0, "prcScroll 之后、标记之前应只有 None（prcClip）");
    }

    /// 批次 4：歌词框宽度下拉 0=自动 + 96..=320 每 16 Epx 一档，往返一致。
    #[test]
    fn batch4_box_width_options_round_trip() {
        assert_eq!(lyric_box_width_value(0), Some(LYRIC_BOX_WIDTH_AUTO_EPX));
        assert_eq!(lyric_box_width_value(LYRIC_BOX_WIDTH_OPTIONS), None);
        assert_eq!(lyric_box_width_index_for(LYRIC_BOX_WIDTH_AUTO_EPX), 0);
        for idx in 1..LYRIC_BOX_WIDTH_OPTIONS {
            let v = lyric_box_width_value(idx).expect("档位内");
            assert_eq!(lyric_box_width_index_for(v), idx, "宽度往返 idx={idx}");
            assert!((LYRIC_BOX_WIDTH_MIN_EPX..=LYRIC_BOX_WIDTH_MAX_EPX).contains(&v));
        }
        assert_eq!(lyric_box_width_value(1), Some(LYRIC_BOX_WIDTH_MIN_EPX));
        assert_eq!(
            lyric_box_width_value(LYRIC_BOX_WIDTH_OPTIONS - 1),
            Some(LYRIC_BOX_WIDTH_MAX_EPX)
        );
        // 越界值回退到自动；非整档值选最近固定档并保持合法。
        assert_eq!(lyric_box_width_index_for(50), 0);
        assert_eq!(lyric_box_width_index_for(9999), LYRIC_BOX_WIDTH_OPTIONS - 1);
        let snapped = lyric_box_width_value(lyric_box_width_index_for(130)).unwrap();
        assert!(snapped == 128 || snapped == 144);
    }

    /// 批次 4：间隔档位与微调写入共享配置并置脏，取值自动夹回；整列过渡开关/时长可写。
    #[test]
    fn batch4_spacing_and_motion_updates_are_clamped_and_dirty() {
        let s = SettingsShared::new(Config::default());
        assert!(s.update(|c| c.lyrics.spacing.preset = LyricSpacingPreset::Rich));
        assert!(s.update(|c| c.lyrics.spacing.cover_spectrum_gap_epx = 255));
        assert!(s.update(|c| c.lyrics.spacing.spectrum_lyrics_gap_epx = 255));
        assert!(s.update(|c| c.lyrics.spacing.next_line_offset_epx = 255));
        assert!(s.update(|c| c.lyrics.spacing.cover_margin_epx = 255));
        assert!(s.update(|c| c.lyrics.spacing.lyric_edge_fade_epx = 255));
        assert!(s.update(|c| c.lyrics.spacing.lyric_box_width_epx = 9999));
        assert!(s.update(|c| c.lyrics.motion.transition_enabled = false));
        assert!(s.update(|c| c.lyrics.motion.duration = LyricMotionDuration::Long));
        let mut got = s.take_dirty().expect("改动应置脏");
        meowody_core::Config::validate(&mut got);
        assert_eq!(got.lyrics.spacing.preset, LyricSpacingPreset::Rich);
        assert_eq!(got.lyrics.spacing.cover_spectrum_gap_epx, COVER_SPECTRUM_GAP_MAX_EPX);
        assert_eq!(got.lyrics.spacing.spectrum_lyrics_gap_epx, SPECTRUM_LYRICS_GAP_MAX_EPX);
        assert_eq!(got.lyrics.spacing.next_line_offset_epx, NEXT_LINE_OFFSET_MAX_EPX);
        assert_eq!(got.lyrics.spacing.cover_margin_epx, COVER_MARGIN_MAX_EPX);
        assert_eq!(got.lyrics.spacing.lyric_edge_fade_epx, LYRIC_EDGE_FADE_MAX_EPX);
        assert_eq!(got.lyrics.spacing.lyric_box_width_epx, LYRIC_BOX_WIDTH_MAX_EPX);
        assert!(!got.lyrics.motion.transition_enabled);
        assert_eq!(got.lyrics.motion.duration, LyricMotionDuration::Long);
    }

    /// 批次 4：超范围 index 经选项函数夹回合法值，不写出非法配置。
    #[test]
    fn batch4_index_helpers_clamp_out_of_range() {
        assert_eq!(
            combo_value(usize::MAX, COVER_SPECTRUM_GAP_MIN_EPX, COVER_SPECTRUM_GAP_MAX_EPX),
            COVER_SPECTRUM_GAP_MAX_EPX
        );
        assert_eq!(
            combo_value(usize::MAX, NEXT_LINE_OFFSET_MIN_EPX, NEXT_LINE_OFFSET_MAX_EPX),
            NEXT_LINE_OFFSET_MAX_EPX
        );
        assert_eq!(
            stepped_value(usize::MAX, LYRIC_EDGE_FADE_MIN_EPX, LYRIC_EDGE_FADE_MAX_EPX, 8),
            LYRIC_EDGE_FADE_MAX_EPX
        );
        assert_eq!(
            stepped_index_for(255, LYRIC_EDGE_FADE_MIN_EPX, LYRIC_EDGE_FADE_MAX_EPX, 8),
            8
        );
        assert_eq!(lyric_box_width_value(usize::MAX), None);
    }

    /// 批次 5：背景分组 1136..1384 位于滚动内容内（内容区后续因批次 6 加高到 1554），
    /// 视口仍为 806，滚动上限 = 内容高 - 视口高 = 748；背景分组底部落在可滚动内容内，
    /// 控件不越出分组框，各行不重叠，滚到最底时背景分组与底部说明完整可见。
    #[test]
    fn batch5_background_group_layout_and_scroll_range() {
        assert_eq!(DESIGN_W, 470);
        assert_eq!(DESIGN_H, 842);
        assert_eq!(BOTTOM_BAR_H, 36);
        assert_eq!(scroll_viewport_height(), DESIGN_H - BOTTOM_BAR_H);
        assert_eq!(scroll_viewport_height(), 806, "视口高不随新分组改变");
        assert_eq!(DESIGN_CONTENT_H, 1554, "内容区总高（批次 6 追加后）");
        assert_eq!(scroll_content_height(), 1554);
        assert_eq!(scroll_max_epx(), scroll_content_height() - 806);
        assert_eq!(scroll_max_epx(), 748);
        assert_eq!(scroll_viewport_height() + scroll_max_epx(), scroll_content_height());

        // 新分组 1136..1384（高 248），位于批次 4 分组 836..1124 下方 12 Epx，不重叠。
        let group_top = 1136;
        let group_height = 248;
        let group_bottom = group_top + group_height;
        assert_eq!(group_bottom, 1384, "任务栏磨砂背景分组底部");
        assert!(group_top >= 836 + 288 + 12, "批次 5 分组与批次 4 分组至少隔 12 Epx");
        assert!(
            group_bottom <= scroll_content_height(),
            "新分组底部必须落在可滚动内容内：{group_bottom} <= {}",
            scroll_content_height()
        );
        // 背景分组之后还有批次 6「附加项」分组 1396..1542；内容区 = 批次 6 分组底部 + 12 底边距。
        assert_eq!(1396, group_bottom + 12, "批次 6 分组紧接背景分组，间隔 12 Epx");
        assert_eq!(
            DESIGN_CONTENT_H,
            1396 + 146 + 12,
            "内容区 = 批次 6 分组底部 1542 + 12 Epx 底边距"
        );

        // 滚到最底（偏移 748）时，内容坐标 y 映射到视口 y - 748。
        // 背景分组 1136..1384 → 视口 388..636，底部说明 1344..1366 → 视口 596..618，都在 0..806 内。
        assert!(group_top - scroll_max_epx() >= 0, "滚到底时背景分组顶部已进入视口");
        assert!(
            group_bottom - scroll_max_epx() <= scroll_viewport_height(),
            "滚到底时背景分组底部不越过视口"
        );
        assert_eq!(group_bottom - scroll_max_epx(), 636, "滚到底时背景分组底部在视口中部");
        assert!(
            group_top >= scroll_viewport_height(),
            "背景分组位于初始视口（0..806）下方，需滚动才能看到"
        );

        // 底部说明（ID_STATIC_BASE + 50）(22, 1344, 422, 22)，落在分组框与内容区内。
        let note_top = 1344;
        let note_bottom = note_top + 22;
        assert!(note_bottom <= group_bottom, "说明文字在分组框内");
        assert!(note_bottom <= scroll_content_height(), "说明文字在可滚动内容内");
        assert!(note_top - scroll_max_epx() >= 0);
        assert!(note_bottom - scroll_max_epx() <= scroll_viewport_height());

        // 行 y 区间（96 dpi）：每个控件实际可见高度（标签 / 复选框 20，说明 22）。
        // 下拉框 rect 高度是下拉列表最大高度（120 / 240），关闭时只有一行高，
        // 因此这里用所在行的顶部（combo y）到标签底部作为该行的占用范围。
        let rows: [(i32, i32); 8] = [
            (1152, 1158 + 20),       // 背景材质：下拉 y=1152，标签 1158..1178
            (1180, 1180 + 20),       // 空闲时也显示背景
            (1206, 1206 + 20),       // 半透明底色层
            (1232, 1232 + 20),       // 封面模糊纹理层
            (1258, 1264 + 20),       // 纹理透明度：下拉 y=1258，标签 1264..1284
            (1284, 1290 + 20),       // 背景浓度：下拉 y=1284，标签 1290..1310
            (1310, 1316 + 20),       // 风格：下拉 y=1310，标签 1316..1336
            (note_top, note_bottom), // 底部说明 1344..1366
        ];
        for pair in rows.windows(2) {
            assert!(
                pair[0].1 <= pair[1].0,
                "批次 5 相邻行不能重叠：{:?} 与 {:?}",
                pair[0],
                pair[1]
            );
        }
        assert!(rows[0].0 >= group_top + 12, "首行在分组框标题下方");
        assert!(rows[7].1 <= group_bottom, "末行在分组框内");

        // 所有新控件的水平范围必须落在分组框 10..456 内（标签 x=22，下拉 x=116）。
        let extents: [(i32, i32); 12] = [
            (22, 90),   // 背景材质标签
            (116, 140), // 背景材质下拉
            (22, 200),  // 空闲时也显示背景
            (22, 200),  // 半透明底色层
            (22, 240),  // 封面模糊纹理层
            (22, 90),   // 纹理透明度标签
            (116, 120), // 纹理透明度下拉
            (22, 90),   // 背景浓度标签
            (116, 120), // 背景浓度下拉
            (22, 90),   // 风格标签
            (116, 140), // 风格下拉
            (22, 422),  // 底部说明
        ];
        assert_eq!(
            extents.len(),
            12,
            "批次 5 共 12 个子控件（标签 / 复选框 / 下拉 / 说明）"
        );
        for (left, width) in extents {
            assert!(left >= 10, "控件左缘不能越出分组框：left={left}");
            assert!(left + width <= 456, "控件右缘不能越出分组框：left={left} width={width}");
        }
        // 下拉宽度与已有页一致：材质 / 风格 140，百分比 120。
        assert_eq!(extents[1], (116, 140));
        assert_eq!(extents[10], (116, 140));
        assert_eq!(extents[6], (116, 120));
        assert_eq!(extents[8], (116, 120));
    }

    /// 批次 5：背景材质 / 风格枚举与下拉 index 互逆；ALL 顺序与中文标签固定，
    /// Invalid 不在可选列表里（下拉定位与事件均回落中性 index 0）。
    #[test]
    fn batch5_background_enum_options_round_trip() {
        assert_eq!(BackgroundMaterial::ALL.len(), 2, "透明 / 磨砂两种材质");
        assert_eq!(BackgroundMaterial::ALL[0], BackgroundMaterial::Transparent);
        assert_eq!(BackgroundMaterial::ALL[1], BackgroundMaterial::Frosted);
        assert_eq!(BackgroundMaterial::ALL[0].label(), "透明");
        assert_eq!(BackgroundMaterial::ALL[1].label(), "磨砂");
        for (i, m) in BackgroundMaterial::ALL.iter().enumerate() {
            assert_eq!(enum_index(&BackgroundMaterial::ALL, m), Some(i), "材质 {m:?} 的 index");
            assert_eq!(enum_at(&BackgroundMaterial::ALL, i), Some(*m));
            assert_eq!(BackgroundMaterial::parse(m.as_str()), Some(*m), "材质字符串往返");
        }
        assert_eq!(enum_at(&BackgroundMaterial::ALL, 2), None);
        assert_eq!(enum_at(&BackgroundMaterial::ALL, usize::MAX), None);

        assert_eq!(BackgroundStyle::ALL.len(), 4, "中性 / 冷色 / 暖色 / 封面色四种风格");
        assert_eq!(BackgroundStyle::ALL[0], BackgroundStyle::Neutral, "首项必须中性");
        assert_eq!(BackgroundStyle::ALL[1], BackgroundStyle::Cool);
        assert_eq!(BackgroundStyle::ALL[2], BackgroundStyle::Warm);
        assert_eq!(BackgroundStyle::ALL[3], BackgroundStyle::Cover);
        let labels: Vec<&str> = BackgroundStyle::ALL.iter().map(|s| s.label()).collect();
        assert_eq!(labels, ["中性", "冷色", "暖色", "封面色"]);
        for (i, s) in BackgroundStyle::ALL.iter().enumerate() {
            assert_eq!(enum_index(&BackgroundStyle::ALL, s), Some(i), "风格 {s:?} 的 index");
            assert_eq!(enum_at(&BackgroundStyle::ALL, i), Some(*s));
            assert_eq!(BackgroundStyle::parse(s.as_str()), Some(*s), "风格字符串往返");
        }
        assert_eq!(enum_at(&BackgroundStyle::ALL, 4), None);
        assert_eq!(enum_at(&BackgroundStyle::ALL, usize::MAX), None);
        // Invalid 不在可选列表里：下拉定位回落中性 index 0，事件也不会写回 Invalid。
        assert!(
            BackgroundStyle::ALL.iter().all(|s| *s != BackgroundStyle::Invalid),
            "Invalid 不能出现在设置下拉里"
        );
        assert_eq!(enum_index(&BackgroundStyle::ALL, &BackgroundStyle::Invalid), None);
        assert_eq!(
            enum_index(&BackgroundStyle::ALL, &BackgroundStyle::Invalid).unwrap_or(0),
            0,
            "Invalid / 未知风格必须回落到中性 index 0"
        );
        assert_eq!(BackgroundStyle::parse("invalid"), Some(BackgroundStyle::Invalid));
        assert_eq!(BackgroundStyle::parse("neon-rainbow"), None);

        // 默认配置必须能定位到合法项：透明 + 中性。
        let c = Config::default();
        assert_eq!(c.background.material, BackgroundMaterial::Transparent);
        assert_eq!(
            enum_index(&BackgroundMaterial::ALL, &c.background.material),
            Some(0),
            "默认材质定位到「透明」"
        );
        assert_eq!(c.background.style, BackgroundStyle::Neutral);
        assert_eq!(
            enum_index(&BackgroundStyle::ALL, &c.background.style),
            Some(0),
            "默认风格定位到「中性」"
        );
    }

    /// 批次 5：纹理透明度 / 背景浓度下拉 0..=100 每 5% 一档，共 21 档；整档往返一致，
    /// 非整档配置值四舍五入到最近档（默认 42→40、32→30），越界值夹回 100%。
    #[test]
    fn batch5_background_percent_options_round_trip() {
        assert_eq!(BACKGROUND_STRENGTH_MIN_PERCENT, 0, "背景浓度下限");
        assert_eq!(BACKGROUND_STRENGTH_MAX_PERCENT, 100, "背景浓度上限");
        assert_eq!(
            meowody_core::config::BACKGROUND_STRENGTH_DEFAULT_PERCENT,
            32,
            "默认背景浓度"
        );
        assert_eq!(BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT, 0, "纹理透明度下限");
        assert_eq!(BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT, 100, "纹理透明度上限");
        assert_eq!(
            meowody_core::config::BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT,
            42,
            "默认纹理透明度"
        );
        assert_eq!(BACKGROUND_PERCENT_STEP, 5, "百分比下拉档位步长 5%");

        for (min, max) in [
            (
                BACKGROUND_TEXTURE_OPACITY_MIN_PERCENT,
                BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT,
            ),
            (BACKGROUND_STRENGTH_MIN_PERCENT, BACKGROUND_STRENGTH_MAX_PERCENT),
        ] {
            assert_eq!((min, max), (0, 100), "百分比配置区间 0..=100");
            let mut count = 0usize;
            for v in (min..=max).step_by(BACKGROUND_PERCENT_STEP as usize) {
                let idx = stepped_index_for(v, min, max, BACKGROUND_PERCENT_STEP);
                assert_eq!(idx, count, "档位 {v}% 的 index");
                assert_eq!(
                    stepped_value(idx, min, max, BACKGROUND_PERCENT_STEP),
                    v,
                    "档位 {v}% 往返"
                );
                count += 1;
            }
            assert_eq!(count, 21, "0–100% 每 5% 一档，共 21 档");
            assert_eq!(stepped_value(20, min, max, BACKGROUND_PERCENT_STEP), 100);
            // 越界 index 夹到 100%，不会写出 255。
            assert_eq!(stepped_value(usize::MAX, min, max, BACKGROUND_PERCENT_STEP), max);
            assert_eq!(stepped_value(1_000, min, max, BACKGROUND_PERCENT_STEP), max);
            // 越界配置值落到末档。
            assert_eq!(stepped_index_for(255, min, max, BACKGROUND_PERCENT_STEP), 20);
            // 任意 u8：选出的值必为整档且不超过 100，并且与夹取后的值相差不超过半档。
            for v in 0..=u8::MAX {
                let idx = stepped_index_for(v, min, max, BACKGROUND_PERCENT_STEP);
                let picked = stepped_value(idx, min, max, BACKGROUND_PERCENT_STEP);
                assert_eq!(picked % BACKGROUND_PERCENT_STEP, 0, "必须是整档：{v} → {picked}");
                assert!(picked <= max);
                assert!(
                    picked.abs_diff(v.min(max)) <= BACKGROUND_PERCENT_STEP / 2,
                    "{v}% 应吸附到最近档，实际 {picked}%"
                );
            }
        }

        // 默认 42% / 32% 不是整档：分别吸附到 40%（第 8 档）与 30%（第 6 档）。
        let d = Config::default().background;
        assert_eq!(d.texture_opacity, 42, "默认纹理透明度 42%");
        assert_eq!(d.strength, 32, "默认背景浓度 32%");
        let op_idx = stepped_index_for(d.texture_opacity, 0, 100, BACKGROUND_PERCENT_STEP);
        let st_idx = stepped_index_for(d.strength, 0, 100, BACKGROUND_PERCENT_STEP);
        assert_eq!(op_idx, 8, "默认 42% 吸附到 40%（第 8 档）");
        assert_eq!(st_idx, 6, "默认 32% 吸附到 30%（第 6 档）");
        assert_eq!(stepped_value(op_idx, 0, 100, BACKGROUND_PERCENT_STEP), 40);
        assert_eq!(stepped_value(st_idx, 0, 100, BACKGROUND_PERCENT_STEP), 30);
        // 42 → 40 与 32 → 30 都只是吸附显示，不改写配置值本身。
        assert_eq!(d.texture_opacity, 42);
        assert_eq!(d.strength, 32);
    }

    /// 批次 5：七个背景字段都经 SettingsShared::update 写入并置脏；同值不置脏；
    /// 越界数值与 Invalid 风格经 Config::validate 夹回合法值；默认值符合契约。
    #[test]
    fn batch5_background_updates_are_clamped_and_dirty() {
        let s = SettingsShared::new(Config::default());
        let before = s.config();
        // 默认背景值：透明 / 不空闲常驻 / 底色层与封面纹理层开 / 42% / 32% / 中性。
        assert_eq!(before.background.material, BackgroundMaterial::Transparent);
        assert!(!before.background.keep_when_idle);
        assert!(before.background.base_layer);
        assert!(before.background.cover_texture);
        assert_eq!(
            before.background.texture_opacity,
            meowody_core::config::BACKGROUND_TEXTURE_OPACITY_DEFAULT_PERCENT
        );
        assert_eq!(
            before.background.strength,
            meowody_core::config::BACKGROUND_STRENGTH_DEFAULT_PERCENT
        );
        assert_eq!(before.background.style, BackgroundStyle::Neutral);
        assert!(!before.background.coexist_hint_shown);

        // 同值不置脏。
        assert!(!s.update(|c| c.background.keep_when_idle = before.background.keep_when_idle));
        assert!(!s.is_dirty());

        // 1) 背景材质 → 磨砂。
        assert!(s.update(|c| c.background.material = BackgroundMaterial::Frosted));
        assert!(s.is_dirty(), "材质改动应置脏");
        assert_eq!(
            s.take_dirty().expect("材质改动应取出配置").background.material,
            BackgroundMaterial::Frosted
        );
        assert!(!s.is_dirty(), "取走后脏标记清空");

        // 2) 三个复选框字段逐一可写并各自置脏。
        assert!(s.update(|c| c.background.keep_when_idle = !before.background.keep_when_idle));
        assert_eq!(
            s.take_dirty().expect("空闲显示改动应置脏").background.keep_when_idle,
            !before.background.keep_when_idle
        );
        assert!(s.update(|c| c.background.base_layer = !before.background.base_layer));
        assert_eq!(
            s.take_dirty().expect("底色层改动应置脏").background.base_layer,
            !before.background.base_layer
        );
        assert!(s.update(|c| c.background.cover_texture = !before.background.cover_texture));
        assert_eq!(
            s.take_dirty().expect("封面纹理层改动应置脏").background.cover_texture,
            !before.background.cover_texture
        );
        assert!(!s.is_dirty(), "每项取走后脏标记清空");

        // 3) 纹理透明度 / 背景浓度 / 风格。
        assert!(s.update(|c| c.background.texture_opacity = 65));
        assert!(s.update(|c| c.background.strength = 75));
        assert!(s.update(|c| c.background.style = BackgroundStyle::Cover));
        let after = s.take_dirty().expect("改动后应取出新配置");
        assert_eq!(after.background.texture_opacity, 65);
        assert_eq!(after.background.strength, 75);
        assert_eq!(after.background.style, BackgroundStyle::Cover);
        // 未触碰的旧设置保持不变（不会通过 update 误改其它批次）。
        assert_eq!(after.theme, before.theme);
        assert_eq!(after.spectrum, before.spectrum);
        assert_eq!(after.lyrics, before.lyrics);
        assert_eq!(after.background.material, BackgroundMaterial::Frosted);
        assert_eq!(after.background.keep_when_idle, !before.background.keep_when_idle);
        assert_eq!(after.background.base_layer, !before.background.base_layer);
        assert_eq!(after.background.cover_texture, !before.background.cover_texture);

        // 4) 越界写入：在 validate 之前照常置脏，validate 后夹回 0..=100 与中性。
        assert!(s.update(|c| c.background.strength = 255));
        assert!(s.update(|c| c.background.texture_opacity = 255));
        assert!(s.update(|c| c.background.style = BackgroundStyle::Invalid));
        let mut got = s.take_dirty().expect("越界写入同样置脏");
        assert_eq!(got.background.strength, 255, "update 只写值，夹取统一交给 validate");
        let fixes = meowody_core::Config::validate(&mut got);
        assert_eq!(got.background.strength, BACKGROUND_STRENGTH_MAX_PERCENT);
        assert_eq!(got.background.strength, 100);
        assert_eq!(got.background.texture_opacity, BACKGROUND_TEXTURE_OPACITY_MAX_PERCENT);
        assert_eq!(got.background.texture_opacity, 100);
        assert_eq!(
            got.background.style,
            BackgroundStyle::Neutral,
            "Invalid 风格必须回落中性"
        );
        assert!(
            fixes.iter().any(|m| m.contains("背景风格无效")),
            "validate 应记录背景风格回落：{fixes:?}"
        );
        assert!(
            fixes.iter().any(|m| m.contains("背景浓度越界")),
            "validate 应记录背景浓度夹取：{fixes:?}"
        );
        assert!(
            fixes.iter().any(|m| m.contains("背景纹理透明度越界")),
            "validate 应记录纹理透明度夹取：{fixes:?}"
        );
        // 再校验一次不再产生修正（幂等）；其它字段未被这批写入影响。
        assert!(
            meowody_core::Config::validate(&mut got).is_empty(),
            "夹取后再校验应无修正"
        );
        assert_eq!(got.theme, before.theme);
        assert_eq!(got.lyrics, before.lyrics);
        assert_eq!(got.background.material, BackgroundMaterial::Frosted);
    }

    /// 批次 6：在滚动内容末端新增「附加项」分组（1396..1542，高 146），内容区加高到 1554，
    /// 视口仍 806，滚动上限 748；两个开关 + 两行热键说明都落在分组框内、互不重叠，
    /// 滚到最底时整组完整可见。原两个取色开关已删除，无歌词结果缓存上移到原第 3 行。
    #[test]
    fn batch6_extra_switches_layout_and_scroll_range() {
        assert_eq!(DESIGN_W, 470);
        assert_eq!(DESIGN_H, 842);
        assert_eq!(scroll_viewport_height(), 806, "视口高不随新分组改变");
        assert_eq!(DESIGN_CONTENT_H, 1554, "批次 6 内容区总高");
        assert_eq!(scroll_content_height(), 1554);
        assert_eq!(scroll_max_epx(), 748);
        assert_eq!(scroll_max_epx(), scroll_content_height() - scroll_viewport_height());
        assert_eq!(scroll_viewport_height() + scroll_max_epx(), scroll_content_height());

        // 新分组 1396..1542（高 146），位于批次 5 分组 1136..1384 下方 12 Epx，不重叠。
        let group_top = 1396;
        let group_height = 146;
        let group_bottom = group_top + group_height;
        assert_eq!(group_bottom, 1542, "附加项分组底部");
        assert!(group_top >= 1136 + 248 + 12, "批次 6 分组与批次 5 分组至少隔 12 Epx");
        assert!(
            group_bottom <= scroll_content_height(),
            "新分组底部必须落在可滚动内容内：{group_bottom} <= {}",
            scroll_content_height()
        );
        assert_eq!(
            DESIGN_CONTENT_H,
            group_bottom + 12,
            "内容区 = 新分组底部 + 12 Epx 底边距"
        );

        // 初始视口 0..806 看不到新分组；滚到最底（偏移 748）时内容 y → 视口 y - 748：
        // 1396..1542 → 648..794（底边距 12），整组完整可见且不越过视口。
        assert!(group_top >= scroll_viewport_height(), "新分组位于初始视口下方");
        assert!(group_top - scroll_max_epx() >= 0, "滚到底时新分组顶部已进入视口");
        assert!(
            group_bottom - scroll_max_epx() <= scroll_viewport_height(),
            "滚到底时新分组底部不越过视口"
        );
        assert_eq!(group_bottom - scroll_max_epx(), scroll_viewport_height() - 12);

        // 行 y 区间（96 dpi）：复选框可见高 20，热键说明（两行）高 40。
        let rows: [(i32, i32); 3] = [
            (1412, 1412 + 20), // 全局快捷键
            (1438, 1438 + 40), // 热键说明（两行）
            (1484, 1484 + 20), // 无歌词结果缓存（原第 3 行，紧接热键说明）
        ];
        for pair in rows.windows(2) {
            assert!(
                pair[0].1 <= pair[1].0,
                "批次 6 相邻行不能重叠：{:?} 与 {:?}",
                pair[0],
                pair[1]
            );
        }
        assert!(rows[0].0 >= group_top + 12, "首行在分组框标题下方");
        assert!(rows[2].1 <= group_bottom, "末行在分组框内");
        assert!(rows[2].1 + 12 <= group_bottom, "末行与分组框底边至少留 12 Epx 底边距");

        // 所有新控件水平范围必须落在分组框 10..456 内。
        let extents: [(i32, i32); 3] = [
            (22, 300), // 全局快捷键
            (22, 422), // 热键说明
            (22, 300), // 无歌词结果缓存
        ];
        for (left, width) in extents {
            assert!(left >= 10, "控件左缘不能越出分组框：left={left}");
            assert!(left + width <= 456, "控件右缘不能越出分组框：left={left} width={width}");
        }

        // 底部 36 Px 按钮条固定：视口 806 + 按钮条 36 = 客户区 842；内容 1554 全部可滚达。
        assert_eq!(scroll_viewport_height() + BOTTOM_BAR_H, DESIGN_H);
        assert!(group_bottom <= scroll_content_height());
    }

    /// 批次 6：保留的两个开关（全局快捷键 / 无歌词结果缓存）默认值符合契约；
    /// 经 SettingsShared::update 写回对应 Config 字段并置脏，同值不置脏，
    /// take_dirty 后清空；未触碰的字段保持不变。
    #[test]
    fn batch6_extra_switch_defaults_and_dirty_round_trip() {
        let s = SettingsShared::new(Config::default());
        let before = s.config();
        // 默认：全局快捷键关、无歌词结果缓存开。
        assert!(!before.hotkeys.enabled, "全局快捷键默认关闭");
        assert!(before.lyrics.cache_no_lyrics, "无歌词结果缓存默认开启");
        assert!(!s.is_dirty());

        // 同值写入不置脏。
        assert!(!s.update(|c| c.hotkeys.enabled = before.hotkeys.enabled));
        assert!(!s.update(|c| c.lyrics.cache_no_lyrics = before.lyrics.cache_no_lyrics));
        assert!(!s.is_dirty());

        // 1) 全局快捷键：开 → 置脏，取出的正是新值。
        assert!(s.update(|c| c.hotkeys.enabled = true));
        assert!(s.is_dirty(), "全局快捷键改动应置脏");
        let got = s.take_dirty().expect("全局快捷键改动应取出配置");
        assert!(got.hotkeys.enabled, "全局快捷键应写回 true");
        assert!(got.lyrics.cache_no_lyrics, "其余批次 6 开关不受影响");
        assert!(!s.is_dirty(), "取走后脏标记清空");

        // 2) 无歌词结果缓存：关。
        assert!(s.update(|c| c.lyrics.cache_no_lyrics = false));
        let got = s.take_dirty().expect("无歌词结果缓存改动应置脏");
        assert!(!got.lyrics.cache_no_lyrics);
        assert!(!s.is_dirty(), "取走后脏标记清空");

        // 未触碰的其它字段保持不变（不会误改其它批次）。
        assert_eq!(got.theme, before.theme);
        assert_eq!(got.spectrum, before.spectrum);
        assert_eq!(got.background, before.background);
        assert!(got.hotkeys.enabled);
        assert!(!got.lyrics.cache_no_lyrics);
        // 只动了热键与缓存两个布尔字段：歌词其余字段与默认一致。
        let mut expect_lyrics = before.lyrics.clone();
        expect_lyrics.cache_no_lyrics = false;
        assert_eq!(
            got.lyrics, expect_lyrics,
            "只应改动无歌词缓存开关，其余歌词配置保持不变"
        );
    }

    /// 旧原生设置窗删除项回归：生产代码中不得再创建「封面取色染色 / 歌词当前行染封面色」
    /// 两个开关，也不得再显示「媒体条方向」说明；保留的全局快捷键、无歌词结果缓存与
    /// 热键说明必须仍在。
    #[test]
    fn legacy_window_omits_removed_controls_and_keeps_remaining_extra_switches() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let src = std::fs::read_to_string(format!("{manifest}/src/settings.rs")).expect("读 settings.rs");
        let cut = src
            .find("#[cfg(test)]\nmod tests")
            .expect("测试模块标记（生产代码里没有 cfg(test)）");
        let production = &src[..cut];
        for needle in [
            "ID_COVER_TINT",
            "ID_LYRIC_COVER_TINT",
            "cover_tint",
            "current_line_cover_tint",
            "封面取色染色",
            "歌词当前行染封面色",
            "媒体条方向",
        ] {
            assert!(
                !production.contains(needle),
                "旧设置窗生产代码不应再出现已删项：{needle}"
            );
        }
        for kept in ["ID_HOTKEYS_ENABLED", "ID_CACHE_NO_LYRICS", "HOTKEY_NOTE_TEXT"] {
            assert!(production.contains(kept), "旧设置窗必须保留附加项：{kept}");
        }
    }

    /// 批次 6：热键说明必须列出热键实现注册的 5 个默认组合键与对应动作，
    /// 两行排版与布局高 40 匹配（文案与 hotkeys 模块保持一致）。
    #[test]
    fn batch6_hotkey_note_documents_default_shortcuts() {
        let note = HOTKEY_NOTE_TEXT;
        for key in ["Ctrl+Alt+Space", "Ctrl+Alt+←/→", "Ctrl+Alt+H", "Ctrl+Alt+L"] {
            assert!(note.contains(key), "热键说明缺少组合键 {key}：{note}");
        }
        for word in ["播放/暂停", "上一首", "下一首", "显示/隐藏歌词窗口", "歌词开/关"] {
            assert!(note.contains(word), "热键说明缺少动作说明 {word}：{note}");
        }
        assert_eq!(note.lines().count(), 2, "热键说明固定两行，与布局高 40 匹配");
        assert!(note.lines().all(|l| !l.trim().is_empty()));
    }
}
