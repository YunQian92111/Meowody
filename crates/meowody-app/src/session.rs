// SPDX-License-Identifier: GPL-3.0-only
//! 会话层：把平台层（`meowody-win`）、渲染层（`meowody-render`）与纯逻辑层（`meowody-core`）
//! 组合成一个能跑起来的整体。
//!
//! # 生命周期
//!
//! ```text
//! Session::start()    单实例 → 托盘 → 建 host → 找任务栏 → 内嵌 → 布局 → 定位
//!        │
//! Session::run()      Win32 消息循环 + 20 Hz 帧调度（只在 dirty 时提交）
//!        └─ 每轮：PeekMessage → 托盘动作 → 任务栏健康检查 → 到点则渲染
//! ```
//!
//! # 线程模型（§8.2）
//!
//! M3 阶段只有一个线程（main）：它拥有窗口、托盘、GDI 与 GPU 资源。
//! M4 起 SMTC 会移到专用 MTA 线程，M6 的 WASAPI 同理；渲染线程的拆分推迟到
//! M9 的性能收口（因为 R-1 实测显示单线程 20 Hz 的 CPU 增量在 1% 量级，
//! 还不到需要拆线程的时候，过早拆线程反而引入同步成本）。
//!
//! # 帧策略（§8.2 的 dirty flag 驱动）
//!
//! 只有三种情况提交帧：
//! 1. 首次显示；
//! 2. 状态快照变了（M4 起才有真实快照，M3 用「占位内容周期性变化」模拟播放中）；
//! 3. 正在播放或频谱在动。
//!
//! 暂停且静止时**完全不提交帧**——这是 AC-NF1.1（暂停 CPU < 0.5%）的实现基础。

use std::time::{Duration, Instant};

use meowody_audio::{AudioWorker, Bars};
#[cfg(test)]
use meowody_core::MediaBarScene;
use meowody_core::backdrop::{ToneGate, background_visible};
use meowody_core::config::BackgroundMaterial;
use meowody_core::{
    Config, HitMap, HitTarget, Interaction, LayoutInput, LayoutOutput, LyricsSpacingConfig, Orientation, Rect,
    SpectrumCaptureSource, SpectrumConfig, TaskbarEdge, ThemeMode, UiAction, compute_layout_with_report, host_len_px,
    px_from_epx,
};
use meowody_lyrics::{LyricsBundle, LyricsRequest, LyricsWorker};
use meowody_media::{
    Artwork, ElogWorker, MediaSnapshot, ResolvedTimeline, SessionWorker, TimelineResolver, WorkerHealth,
    artwork::{COVER_FADE_FRAMES, COVER_MIN_VISIBLE_FRAMES, artwork_from_rgba, blend_cover, cover_fade_ease},
    clock,
    elog_tail::now_uptime_ms,
};
#[cfg(test)]
use meowody_render::BarEnd;
use meowody_render::{Frame, GpuContext, Rgba8, Scene, Theme};
use meowody_win::{
    BroadcastSink, Broadcasts, HostEvent, LayeredHost, SaveState, SettingsAction, SettingsShared, SettingsWindow,
    SingleInstance, Taskbar, TaskbarGeometry, Tray, TrayAction, drain_events, find_all,
};

use crate::cover_glow::{CoverGlow, GlowDrive, low_band_energy};
use crate::lyrics_schedule::{LyricsPollDecision, LyricsRequestGate};

/// 频谱刷新率（§FR-4 / AC-4.5：20 Hz，**不许降到 10 Hz**）。
pub const SPECTRUM_HZ: u64 = 20;

/// 数据轮询节拍（媒体快照 / 频谱取样 20 Hz，**不许降到 10 Hz**；P5 起渲染帧率不再用它，
/// 由 [`meowody_win::wait::FrameClock`] 跟随窗口所在显示器刷新率）。
pub const REFRESH_HZ: u64 = 20;

/// 会话启动失败的原因。
#[derive(Debug)]
pub enum SessionError {
    /// 已有另一个实例在跑。
    AlreadyRunning,
    /// 单实例检查本身失败。
    Instance(String),
    /// 托盘创建失败。
    Tray(String),
    /// host 窗口创建失败。
    Host(String),
    /// 找不到任何任务栏（Explorer 没起来）。
    NoTaskbar,
    /// GPU 初始化失败。
    Gpu(String),
    /// 系统广播接收窗口创建失败（无法感知 Explorer 重启，AC-7.1 会失效）。
    Broadcast(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => write!(f, "已有 Meowody 实例在运行"),
            Self::Instance(m) => write!(f, "单实例检查失败：{m}"),
            Self::Tray(m) => write!(f, "托盘：{m}"),
            Self::Host(m) => write!(f, "host 窗口：{m}"),
            Self::NoTaskbar => write!(f, "找不到任务栏（Explorer 是否在运行？）"),
            Self::Gpu(m) => write!(f, "GPU：{m}"),
            Self::Broadcast(m) => write!(f, "系统广播：{m}"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<meowody_win::HostError> for SessionError {
    fn from(e: meowody_win::HostError) -> Self {
        Self::Host(e.to_string())
    }
}

impl From<meowody_win::TrayError> for SessionError {
    fn from(e: meowody_win::TrayError) -> Self {
        Self::Tray(e.to_string())
    }
}

/// 一次布局的结果与落实到的几何（诊断用，AC-NF5.1）。
#[derive(Debug, Clone)]
pub struct Placement {
    /// 任务栏贴边。
    pub edge: TaskbarEdge,
    /// 任务栏所在显示器 DPI。
    pub dpi: u32,
    /// host 长边（Px）。
    pub host_len_px: i32,
    /// host 厚度（Px）。
    pub host_thickness_px: i32,
    /// 布局输出。
    pub layout: LayoutOutput,
    /// 是否因为间隙不足而降级（AC-8.3）。
    pub degraded: bool,
    /// 理想 host 长边（Px），`degraded` 时 > `host_len_px`。
    pub ideal_main_len_px: i32,
    /// 沿任务栏长边的起点（任务栏客户区坐标）。
    pub along: i32,
    /// 当前槽位长度（Px）。
    pub slot_len: i32,
    /// 任务栏客户区（屏幕坐标）。
    pub tray_client: meowody_win::Px,
    /// 歌词当前行字号（Epx，96dpi 基准）。A-6 字号设置的落位快照：
    /// 布局带宽与渲染字号都从这里取，避免「算的时候一个值、画的时候另一个值」。
    pub lyric_cur_epx: i32,
    /// 歌词下一行字号（Epx，96dpi 基准）。
    pub lyric_next_epx: i32,
    /// 组件间距设置快照（4a）：计算布局、绘制封面留白/渐隐带与命中表必须同源。
    pub spacing: LyricsSpacingConfig,
}

impl Placement {
    /// 一行诊断字符串（AC-NF5.1 要求的内容）。
    pub fn summary(&self) -> String {
        format!(
            "edge={:?} dpi={} host={}x{}px along={} slot={} degraded={} (ideal={})",
            self.edge,
            self.dpi,
            self.host_len_px,
            self.host_thickness_px,
            self.along,
            self.slot_len,
            self.degraded,
            self.ideal_main_len_px
        )
    }
}

/// M5 起媒体轮询间隔：20 Hz（与 `REFRESH_HZ` 对齐，AC-NF1.6 要求周期任务 ≥ 500ms 的是
/// **后台**任务；这里轮询的是内存里的快照，不产生跨线程 IO，属于渲染节拍的一部分）。
const MEDIA_POLL_INTERVAL: Duration = Duration::from_millis(50);

// 歌词请求去抖与重试退避统一由 `crates/meowody-app/src/lyrics_schedule.rs` 的
// `LyricsRequestGate` 负责；常量与 `retry_wait` 在上面 `use` 引入（兼容既有测试引用）。

/// 恢复检查的最低频率（AC-7.1 要求 5 秒内、AC-7.2 要求 3 秒内，取 2 秒留余量）。
///
/// 正常情况下由系统广播**立即**触发（广播到达时 `wait_for_work` 会被叫醒），
/// 这个 2 秒只是兜底：广播可能因为消息队列满、优先级、或 UIPI 被丢弃。
/// 它同时满足 AC-NF1.6「周期任务 ≥500 ms」。
const RECOVERY_INTERVAL: Duration = Duration::from_secs(2);

/// 连续多少帧渲染失败才认定「设备真的死了」（AC-NF2.4 的兜底路径）。
///
/// 为什么需要这个数：`GpuError::MapFailed` 这类错误在队列瞬时繁忙时也会出现，
/// 偶尔一次不代表设备坏了。真丢了的话**每一帧都失败**，所以连续计数一定能分开。
///
/// 取 3 而不是 1：既能让真正的丢失在 ~50 ms 内被识别（60 fps 下 3 帧），
/// 又不会因为一次抖动就把好好的设备拆掉重建（重建要 150 ms 且会闪一下）。
const RENDER_FAILURES_BEFORE_GIVE_UP: u32 = 3;

/// 连续多少次**呈现**失败才强制重建 host（真机缺陷自愈，用户 2026-12-11）。
///
/// # 为什么需要它
///
/// 全屏独占游戏退出后，`UpdateLayeredWindow` 可能持续失败：GPU 出帧完全正常
/// （帧数照涨），但屏幕一个像素都不更新 —— 用户看到的就是「host 消失了」。
/// 而窗口的一切可查状态（可见、父子、矩形、样式）都完全正常，
/// 从外面查窗口属性**查不出来**。
///
/// 这类失败是 DWM/合成器侧的，等它自己好不可靠；重建 host 窗口会重新走一遍
/// `SetParent` + `UpdateLayeredWindow`，实测能恢复。
///
/// 取 20（20 Hz 下约 1 秒）：比渲染失败的 3 宽松得多 —— 呈现偶发失败
/// （比如切换全屏的那一瞬间）会自己好，不该立刻拆窗口。1 秒还不好才重建。
const PRESENT_FAILURES_BEFORE_REBUILD: u32 = 20;

/// 一次 present 失败后的计数推进 + 是否应触发 host 重建自愈。
///
/// 从 `tick()` 的失败分支抽出的纯逻辑，让「连续计数 → 恰好到阈值触发一次」
/// 这条自愈契约可单测（真机端到端需独占全屏打断桌面，故不做）。
///
/// - `saturating_add`：计数到 `u32::MAX` 也不能回绕成 0，否则会漏触发。
/// - `==` 而非 `>=`：只在**恰好**到达阈值那一次返回 true，之后每帧都是 false，
///   避免连续失败时每帧都重建（重建要 150 ms 且闪一下）。
fn present_failure_tick(consecutive: u32) -> (u32, bool) {
    let next = consecutive.saturating_add(1);
    (next, next == PRESENT_FAILURES_BEFORE_REBUILD)
}

/// 一次 present 调用后的**完整调度决策**（纯函数，供 `tick` 与单测共用）。
///
/// # 为什么失败必须 `needs_redraw = true`
///
/// 主循环 `busy = needs_redraw || playing || spectrum_animating() || ...`（`Session::run`）。
/// 暂停态且频谱/遮罩静止时 `busy=false`，tick 不再跑。present 失败若不置回
/// `needs_redraw`，`consecutive_present_failures` 就停在 1，永远攒不到阈值 20，
/// 自愈失效——这正是注释承诺「失败时置 needs_redraw 让下一轮重试」却漏实现的地方。
struct PresentOutcome {
    consecutive: u32,
    needs_redraw: bool,
    rebuild: bool,
}

fn decide_present_outcome(consecutive: u32, failed: bool) -> PresentOutcome {
    if failed {
        let (n, rebuild) = present_failure_tick(consecutive);
        PresentOutcome {
            consecutive: n,
            needs_redraw: true,
            rebuild,
        }
    } else {
        PresentOutcome {
            consecutive: 0,
            needs_redraw: false,
            rebuild: false,
        }
    }
}

/// 暂停 / 无声时频谱复位的衰减系数（每 50ms 乘一次）。
///
/// 用户 2026-12-14 裁决「应该复位而不是暂停」。取 0.5：从满刻度 1.0 落回
/// 可忽略值 <0.01 只要 7 拍 ≈ 350 ms，远短于 AC-4.5 要求的「2 秒内停帧」。
/// 再用 `SPECTRUM_RESET_EPS` 钳零，保证精确到达 `is_silent()` 的 `== 0.0`。
const SPECTRUM_RESET_DECAY: f32 = 0.5;
/// 复位衰减到该阈值以下直接钳到 0（避免渐近永远到不了精确零）。
const SPECTRUM_RESET_EPS: f32 = 0.004;
/// 暂停时保留的可见柱脚电平（约满幅的 6%：100 Px 高的频谱约留 6 Px）。
///
/// 这是批次 2「暂停时保留一小截可见柱脚」：暂停不再把最后一点频谱完全擦掉，
/// 而是让柱体衰减到这一截低低的「脚」、峰值帽全部落回；到脚后主循环停止出帧，
/// 仍然满足暂停后的省电要求。
const SPECTRUM_PAUSE_FOOT: f32 = 0.06;

/// 静止且暂停时的唤醒间隔。
///
/// AC-NF1.6「所有周期任务周期 ≥500 ms」正好是这一档。忙时的 20 Hz 是渲染节拍，
/// 不属于「后台周期任务」，因此不冲突。
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// v2.1 §2.3：busy 纯函数（可单测）。隐藏时视觉项不保活，仅清脏/写盘保活。
fn busy_now(
    visible: bool,
    needs_redraw: bool,
    playing: bool,
    visual_animating: bool,
    tone_pending: bool,
    save_pending: bool,
) -> bool {
    needs_redraw || save_pending || (visible && (playing || visual_animating || tone_pending))
}

/// 封面换曲交叉淡入的一次过渡（P1-5，§4）。
///
/// CPU 侧混合：`from`（开过渡时屏上显示的那一帧）按 `ease(frames/total)`
/// 渐变到 `to`。每帧上传混合结果，`frames` 到 [`COVER_FADE_FRAMES`] 后收敛为 `to`。
#[derive(Debug, Clone)]
struct CoverFade {
    /// 淡入的旧图（开过渡时屏上显示的那一帧）。
    from: Artwork,
    /// 淡入的新图。
    to: Artwork,
    /// 新图的指纹。过渡期间 `from` 不再是 `cover_key`，用它判重。
    to_key: u64,
    /// 已过的帧数（0..COVER_FADE_FRAMES）。
    frames: u32,
    /// 开这个过渡时的代际。推进时对不上 `Session::cover_gen` 就丢弃。
    generation: u64,
    /// 开过渡时的全局帧号（最短可见帧数判定用）。
    started_frame: u64,
}

/// 封面提交的**决策**（P1-5）。抽成纯函数是为了在没有 GPU 的单测里
/// 把六种情形全部覆盖到，避开「字段设了 ≠ 真的生效」的坑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoverCommit {
    /// 同一张（`key` 没变）：什么都不做。
    Same,
    /// 过渡中、目标就是这个 `key`：不重开，继续推进。
    Cont,
    /// 过渡中、目标变了、还没到最短可见帧数：只换目标图。
    SwapTarget,
    /// 过渡中、目标变了、已够长：以当前混合为起点重开。
    Restart,
    /// 没有过渡但有过上屏封面：开新过渡。
    StartFade,
    /// 没有过渡也没有上屏封面（启动首帧）：直接上传（AC-1.4）。
    DirectUpload,
}

/// 这个封面 key 是不是「占位符」（切歌加载态，`0xFFFF` 高 16 位标记）。
///
/// 三类特殊 key 用高 16 位区分：占位符 `0xFFFF`、应用图标 `0xFFFE`、
/// 淡入每一帧的上传 key `0xFFFD`；真实封面是 FNV hash（高位不是 `0xFFxx`）。
/// 见 `placeholder_fingerprint` / `app_icon_fingerprint` / `cover_fade_upload_key`。
fn is_placeholder_cover_key(key: u64) -> bool {
    key & 0xFFFF_0000_0000_0000 == 0xFFFF_0000_0000_0000
}

/// [`CoverCommit`] 的判定（P1-5）。纯函数，见 [`CoverCommit`]。
fn decide_cover_commit(
    cover_key: u64,
    key: u64,
    fade: Option<&CoverFade>,
    has_shown: bool,
    frames: u64,
) -> CoverCommit {
    if cover_key == key {
        return CoverCommit::Same;
    }
    match fade {
        Some(f) => {
            if f.to_key == key {
                CoverCommit::Cont
            } else if is_placeholder_cover_key(f.to_key) && !is_placeholder_cover_key(key) {
                // 占位符（切歌时的加载态）被**真封面**替换：必须重开一个完整淡入周期。
                //
                // 真机坑（2026-12-13，DX_COVER 日志定位）：切歌时 SMTC 先清空 artwork ⇒
                // StartFade 淡入占位符（48×48），约 180 ms 后真封面才到。若沿用
                // SwapTarget 保留快结束的 frames（如 3），下一帧 mix=1.0 ⇒ 真封面
                // 瞬间硬切，观感仍是「切歌闪一下」。Restart 以「此刻屏上混合」
                // （此时几乎纯占位符）为起点向真封面淡入 4 帧：既不残留上一首的图
                // （P2 护栏），又给足平滑过渡。
                CoverCommit::Restart
            } else if frames.saturating_sub(f.started_frame) < COVER_MIN_VISIBLE_FRAMES as u64 {
                CoverCommit::SwapTarget
            } else {
                CoverCommit::Restart
            }
        }
        None => {
            if has_shown {
                CoverCommit::StartFade
            } else {
                CoverCommit::DirectUpload
            }
        }
    }
}

/// 第 `frames` 帧的混合比例（P1-5）。纯函数。
fn cover_fade_mix(frames: u32) -> f32 {
    cover_fade_ease(frames as f32 / COVER_FADE_FRAMES as f32)
}

/// 推进封面过渡一帧的**纯决策**（P1-5）。抽出来是为了让「代际过期要丢弃」
/// 「到帧收敛」这两条在没有 GPU 的单测里也能覆盖到。
#[derive(Debug, Clone, PartialEq)]
enum CoverFadeStep {
    /// 代际过期：丢弃，不上传。
    Stale,
    /// 还差：上传混合像素，继续过渡。
    Cont { frames: u32, key: u64, pixels: Vec<u8> },
    /// 到帧：上传目标图，收敛。
    Finish { key: u64, pixels: Vec<u8> },
}

/// 淡入每一帧的 **GPU 上传 key**（P1-5 真机修复，2026-12-13）。
///
/// # 为什么每帧必须不同（真机抓到的坑）
///
/// `GpuContext::set_cover` 用 `key == cover_key` 去重（一首歌只传一次），
/// 而淡入的每一帧像素都不同。若把同一个 `to_key` 传给每一帧，第一帧上传后
/// GPU 的 `cover_key` 就锁死，后续所有混合帧与 Finish 帧**全被去重丢弃** ——
/// 淡入退化成「灰占位符 → 新封面」硬切（burst 抓图实测：d=308 单帧跳变）。
/// 因此过渡帧必须用**每帧唯一**的 key 让 GPU 重新上传。
///
/// # 为什么用 0xFFFD 前缀
///
/// 真实封面 key 是 FNV hash（`artwork_fingerprint`），占位图是 `0xFFFF` 前缀，
/// 应用图标是 `0xFFFE` 前缀。取 `0xFFFD` 前缀 + 低 48 位混入 `to_key` 与帧号，
/// 既避开这三类静态 key，又保证不同封面 / 不同帧都不撞车。
fn cover_fade_upload_key(to_key: u64, frames: u32) -> u64 {
    0xFFFD_0000_0000_0000 | ((to_key & 0x0000_FFFF_FFFF_FFFF) ^ u64::from(frames))
}

/// 淡入混合：先把 `from` 归一到 `to` 的纹理尺寸，再逐通道混合（P1-5 真机修复 2026-12-13 第二环）。
///
/// # 为什么必须归一尺寸（诊断日志铁证）
/// 真实封面按 `ARTWORK_SIZE = 96` 解码（96×96 = 36864 B），而占位符 / 应用图标
/// 按**显示边长**生成（左侧竖排任务栏 48×48 = 9216 B）。两者字节数不等，而
/// [`blend_cover`] 在长度不等时直接返回纯 `to`（artwork.rs:214-216）——于是
/// 每一帧混合都退化成硬切。诊断日志铁证：切歌时 `StartFade` 目标 len=9216，
/// 之后 3 帧全 9216（纯占位符），新封面 `SwapTarget` 后 `Finish` len=36864
/// （纯新封面），中间 0 个混合帧。GPU 最终按 `to` 尺寸采样，所以这里把 `from`
/// 缩放成 `to` 尺寸再混合，输出即与 `to` 等长。
fn blend_cover_scaled(from: &Artwork, to: &Artwork, mix: f32) -> Vec<u8> {
    if from.width == to.width && from.height == to.height {
        return blend_cover(&from.rgba, &to.rgba, mix);
    }
    let edge = to.width.min(to.height);
    let from_scaled = resize_rgba_nearest(&from.rgba, from.width, from.height, edge);
    blend_cover(&from_scaled, &to.rgba, mix)
}

fn step_cover_fade(fade: &CoverFade, cover_gen: u64) -> CoverFadeStep {
    if fade.generation != cover_gen {
        return CoverFadeStep::Stale;
    }
    let next = fade.frames.saturating_add(1);
    // 每帧一个独立 key：混合像素必须真正上传，不能被 GPU 的去重挡掉。
    let key = cover_fade_upload_key(fade.to_key, next);
    if next >= COVER_FADE_FRAMES {
        CoverFadeStep::Finish {
            key,
            pixels: fade.to.rgba.clone(),
        }
    } else {
        let mix = cover_fade_mix(next);
        CoverFadeStep::Cont {
            frames: next,
            key,
            pixels: blend_cover_scaled(&fade.from, &fade.to, mix),
        }
    }
}

// ---- P1-6 暂停 scrim ----

/// 暂停遮罩的过渡帧数（淡入 / 淡出各 2 帧，方案 §5）。
const SCRIM_FADE_FRAMES: u32 = 2;
/// 遮罩满浓度（深色/浅色主题统一，颜色取 `theme.surface` 的 RGB）。
const SCRIM_ALPHA: u8 = 60;

/// 暂停 scrim 状态机。
///
/// # 为什么不是「暂停即画、恢复即不画」
///
/// 直接按 `paused` 布尔值画/不画会在恢复瞬间「啪」地一下消失。方案要求
/// 恢复有 2 帧淡出；淡入同样给 2 帧更顺。但**静止暂停必须能停帧**
/// （AC-NF1.1），所以淡入淡出收敛后进入 `Dimmed`/`Clear` 静止态，
/// `scrim_animating()` 为假 ⇒ 主循环回到 500 ms 空闲节拍。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrimState {
    /// 播放中 / 无会话：无遮罩。
    Clear,
    /// 暂停遮罩淡入中，剩余帧数（含本帧）。
    FadingIn(u32),
    /// 暂停遮罩静态保持（满浓度，0 帧成本）。
    Dimmed,
    /// 暂停遮罩淡出中，剩余帧数（含本帧）。
    FadingOut(u32),
}

impl ScrimState {
    /// 当前遮罩 alpha（0 = 不画）。
    fn alpha(self) -> u8 {
        match self {
            ScrimState::Clear => 0,
            ScrimState::Dimmed => SCRIM_ALPHA,
            ScrimState::FadingIn(n) => Self::ramp(SCRIM_FADE_FRAMES + 1 - n),
            ScrimState::FadingOut(n) => Self::ramp(n),
        }
    }

    /// 第 `step` 档的浓度：`step/(frames+1)` 线性刻度。
    /// FadingIn(2)→step1→20，FadingIn(1)→step2→40，Dimmed 直接满 60。
    fn ramp(step: u32) -> u8 {
        let frames = SCRIM_FADE_FRAMES + 1;
        (SCRIM_ALPHA as u32 * step.min(frames) / frames) as u8
    }

    /// 是否在过渡中（过渡期间主循环要保持 20 Hz 出帧）。
    fn animating(self) -> bool {
        matches!(self, ScrimState::FadingIn(_) | ScrimState::FadingOut(_))
    }

    /// 推进一帧：`paused` 是这一帧的目标状态。
    ///
    /// 目标翻转（淡入途中恢复 / 淡出途中再暂停）时从头开始反向过渡 ——
    /// 简化状态且不会留下半浓度冻住；2 帧很短，看不出跳变。
    fn step(self, paused: bool) -> Self {
        match (self, paused) {
            (ScrimState::Clear, false) => ScrimState::Clear,
            (ScrimState::Clear, true) => ScrimState::FadingIn(SCRIM_FADE_FRAMES),
            (ScrimState::FadingIn(n), true) => {
                if n <= 1 {
                    ScrimState::Dimmed
                } else {
                    ScrimState::FadingIn(n - 1)
                }
            }
            // v2.1：目标翻转从**当前 level** 连续趋近（不再跳回满浓度/从头算）。
            (ScrimState::FadingIn(n), false) => ScrimState::FadingOut(SCRIM_FADE_FRAMES + 1 - n),
            (ScrimState::Dimmed, true) => ScrimState::Dimmed,
            (ScrimState::Dimmed, false) => ScrimState::FadingOut(SCRIM_FADE_FRAMES),
            (ScrimState::FadingOut(n), false) => {
                if n <= 1 {
                    ScrimState::Clear
                } else {
                    ScrimState::FadingOut(n - 1)
                }
            }
            (ScrimState::FadingOut(n), true) => ScrimState::FadingIn(SCRIM_FADE_FRAMES + 1 - n),
        }
    }
}

/// 会话：一个运行中的 Meowody 实例。
pub struct Session {
    _instance: SingleInstance,
    tray: Tray,
    host: LayeredHost,
    gpu: GpuContext,
    scene: Scene,
    frame: Frame,
    taskbar: Taskbar,
    /// 图标占用探测的状态机（v0.4 §3.9）。
    ///
    /// 它自己的 `FailureTracker` 负责「失败沿用旧值」；这里只负责
    /// **什么时候去扫**（扫描 211 ms，不能每帧扫）。
    occupancy: meowody_win::occupancy::FailureTracker,
    /// 异步图标占用探测器（v0.4 缺陷修复）。
    ///
    /// 主循环只 `request` / `poll`，**绝不等待** —— 真机实测一次 UIA 扫描要
    /// 44–61 秒，旧实现在主线程 `join()` 直接把帧率拖到 0.1 fps。
    probe: meowody_win::occupancy_uia::AsyncProbe,
    /// 上一次真正发起 UIA 扫描的时刻（节流用）。
    last_occupancy_probe: Option<Instant>,
    /// 上一次探测得到的「图标区上沿」（客户区主轴坐标）。
    ///
    /// 传 None 表示「不知道 / 没有图标」⇒ 只用通知区锚点约束。
    occupied_start: Option<i32>,
    placement: Placement,
    /// 当前布局的命中表（M5 的鼠标交互用）。
    hitmap: HitMap,
    /// 系统广播接收窗口（`TaskbarCreated` / `WM_DISPLAYCHANGE` / `WM_SETTINGCHANGE`）。
    ///
    /// **必须是独立的不可见顶层窗口**：host 是任务栏的子窗口，收不到广播；
    /// `tray-icon` 的内部窗口不处理 `TaskbarCreated`。详见 [`meowody_win::broadcast`]。
    sink: BroadcastSink,
    /// 当前内嵌的任务栏身份（用于判断「换屏了没有」，AC-MD2.3）。
    ///
    /// **这是「我现在在哪」，不是「我想去哪」**。两者必须分开：
    /// 用 `attached` 当偏好就会在拔插后永远留在回退的那块屏上——
    /// 实测就是这么错的（插回副屏后 host 一直留在主屏）。
    attached: crate::recovery::Attached,
    /// 用户偏好的显示器 DeviceID（AC-MD2.4：存 DeviceID，不存序号）。
    ///
    /// 来源是即将在 M9 落地的配置项，目前先用 `MEOWODY_TARGET_DEVICE`。
    /// 它**不随运行时变化**：拔掉副屏时回退主屏，插回时再回到副屏。
    target_device: Option<String>,
    /// 上一次算出来的恢复计划（只在变化时记日志，避免 20 Hz 刷屏）。
    last_plan: crate::recovery::Plan,
    /// 上一次恢复检查的时刻（独立于渲染节拍）。
    last_recovery: Instant,
    /// 上一次渲染结束时刻。
    last_frame_at: Option<Instant>,
    /// 主循环的帧截止点已到（由 `run()` 在等待结束后置位，`step()` 消费）。
    ///
    /// 与 `last_frame_at` 的「距上次出帧是否满一帧」判据不同：主循环按显示刷新节拍
    /// 等到了截止点就必须出帧，不能因为出帧本身耗时 ~1 ms、醒来时距上次**结束**略短于
    /// 一帧而把这一帧吞掉（那会把 165 Hz 直接砍半）。
    frame_due: bool,
    /// P5 显示同步帧时钟（跟随窗口所在显示器刷新率 60 / 165 / 180 / 240…）。
    frame_clock: meowody_win::wait::FrameClock,
    /// 上次重查显示器刷新率的时刻（每秒一次，另在跨屏 / WM_DISPLAYCHANGE 时即时生效）。
    last_refresh_check: Instant,
    /// P5：>60Hz 显示器上是否持有 1ms 定时器精度（退出 / 降回 60Hz 时释放）。
    high_res_timer: bool,
    /// 上一次修剪工作集的时刻（AC-NF1.3）。
    ///
    /// `None` = 从没修剪过。**不是**「立即修剪」——启动后第一次到点才裁，
    /// 这样首帧（AC-NF4.3 的 400 ms 预算）不会被裁剪打断。
    last_trim: Option<Instant>,
    /// 上次修剪把工作集从多少降到多少（诊断 + 日志用）。
    last_trim_report: Option<(u64, u64)>,
    /// 上一首已知的网易云 `songId`（用于识别「切歌了」）。
    ///
    /// # 为什么需要它（用户报的「封面不匹配」）
    ///
    /// 网易云的 SMTC 缩略图**更新得比标题晚**：切歌瞬间 `Title` 已经变了，
    /// `Thumbnail` 还是上一首的。按 `(title, artist, album)` 做缓存键时，
    /// 新歌是缓存 miss ⇒ 去读缩略图 ⇒ 读到的是**上一首的图**，于是画错封面。
    ///
    /// 有了 elog 的 `songId` 就能识别这件事：`songId` 变了就说明真切歌了。
    /// 注：封面归属现由 `meowody-media` 的 `thumb_verdict` 在读到缩略图时判定，
    /// 本字段只用于切歌 debug 日志（P2-23：文档与代码对齐）。
    last_song_id: Option<String>,
    /// 当前 SMTC 曲目（标题 + 歌手）**第一次被观察到**的系统运行时长（毫秒）。
    ///
    /// v2.2 P2-8：elog 的 `songId` 只有「不比它早太多」时才可信 —— 残留的 elog
    /// （上一段网易云会话留下的 songId）会把别的歌的歌词贴到当前曲目上。
    smtc_track_seen_uptime_ms: Option<u64>,
    /// 上一次记账时的 SMTC 曲目（标题, 歌手；已 trim + 小写），用来识别「曲目变了」。
    smtc_track_seen_key: Option<(String, String)>,
    /// 切歌后是否还在等「确认属于新歌」的封面。

    /// 切歌那一刻已知的封面指纹（用来判断「这张图是不是旧的」）。
    /// 从什么时候开始等新封面（超时兜底，避免永久占位符）。

    /// 是否可见（托盘菜单可切换）。
    visible: bool,
    /// 已渲染帧数（诊断）。
    frames: u64,
    /// 最近一个 ≥1 秒统计窗口的实际渲染帧率（诊断：验证是否跟随显示刷新率）。
    measured_fps: f32,
    /// 统计窗口起点。
    fps_window_start: Instant,
    /// 统计窗口内已渲染帧数。
    fps_window_frames: u32,
    /// v2.1 §2.3：主循环唤醒次数（诊断摘要验收口径：隐藏媒体条应降到 ~2 Hz）。
    wake_count: u64,
    /// 连续渲染失败次数。
    ///
    /// 用于把「偶发一次回读失败」和「设备真的死了」区分开：只有连续
    /// [`RENDER_FAILURES_BEFORE_GIVE_UP`] 次失败才升级成设备丢失。
    /// 单次失败（比如队列瞬时忙）不应该把好好的设备拆掉重建。
    consecutive_render_failures: u32,

    /// 连续**呈现**失败次数（`UpdateLayeredWindow` 失败）。
    ///
    /// 与 [`Self::consecutive_render_failures`] 分开记：渲染走 GPU、呈现走
    /// `UpdateLayeredWindow`，两条独立的失败路径。真机缺陷（用户 2026-12-11）：
    /// 全屏独占游戏退出后呈现持续失败，但 GPU 出帧正常 ⇒ 帧数照涨、窗口属性全对、
    /// 屏幕却不更新。原实现把这个错误 `let _ =` 吞掉了，所以完全查不出来。
    consecutive_present_failures: u32,

    // ---- M5：媒体快照 + 进度 + 交互 ----
    /// SMTC 工作线程（`None` = 没起来 / 已关闭，此时界面退化为「无会话」）。
    worker: Option<SessionWorker>,
    /// 最近一次拿到的媒体快照。
    snapshot: MediaSnapshot,
    /// 网易云播放位置（读客户端自己的 `cloudmusic.elog`）。
    ///
    /// `None` = 起不来（客户端没装 / 路径取不到），此时退回「已播时长条」。
    /// **它不是 SMTC 的替代品**：SMTC 仍然提供标题/艺术家/封面/控制能力，
    /// 这里只补它不肯给的**位置**与 **songId**。
    elog: Option<ElogWorker>,
    /// 时间线解析器（把上报时间线 / 本地计时统一成一个位置）。
    resolver: TimelineResolver,
    /// 当前用于绘制的解析后时间线。
    timeline: ResolvedTimeline,
    /// 鼠标交互状态机（封面与按钮的按压判定；进度条只读）。
    interaction: Interaction,
    /// 当前主题。
    theme: Theme,
    /// 系统任务栏是否为深色（`ThemeMode::Auto` 跟它）。
    is_dark: bool,
    /// 上一次媒体轮询的时刻。
    last_media_poll: Instant,
    /// 立刻重绘（状态变了）。
    needs_redraw: bool,

    // ---- M6：音频频谱 ----
    /// 音频工作线程（`None` = 没起来，此时频谱恒为零，其余功能不受影响）。
    audio: Option<AudioWorker>,
    /// 当前用于绘制的一帧频谱柱。
    bars: Bars,
    /// 上一次频谱取样时刻（20 Hz 独立节拍，与渲染节拍解耦）。
    last_spectrum_poll: Instant,

    // ---- M7：歌词 ----
    /// 歌词工作线程（`None` = 没起来，界面无歌词）。
    lyrics: Option<LyricsWorker>,
    /// 当前歌词包（原文 + 译文 + 音译）。
    lyrics_bundle: LyricsBundle,
    /// 歌词请求调度：新曲时长去抖 + 同曲单在途请求 + 失败退避。
    lyrics_request_gate: LyricsRequestGate,
    /// 歌词动效状态（批次 3）：软擦亮平滑进度 + 对齐/居中过渡。
    ///
    /// 只存「动画走到哪了」，所有配置仍逐帧从 `applied_config.lyrics` 现读；
    /// 清空歌词 / 换歌 / 关歌词时显式 `reset()`，下一帧重新 snap。
    lyric_motion: LyricsMotion,
    /// 批次 6：无歌词结果持久缓存（只存「源站确认无歌词」的确定性结论，跨重启复用）。
    ///
    /// 文件与 `config.toml` 同目录（`%LOCALAPPDATA%\Meowody\no-lyrics-cache.json`）；
    /// `lyrics.cache_no_lyrics == false` 时完全不读不写（见 `no_lyrics_cache` 模块文档）。
    no_lyrics_cache: crate::no_lyrics_cache::NoLyricsCache,
    /// 批次 6：最近一次「在途」歌词请求对应的持久缓存键。
    ///
    /// 只有 worker 回传 `no_lyrics_confirmed == true` 的结果、且该结果确实被本轮接收时，
    /// 才用这个键写缓存：避免把旧请求/别的曲目的结论错配到当前结果上（规则或开关变化时清空）。
    pending_no_lyrics_key: Option<crate::no_lyrics_cache::NoLyricsKey>,
    // ---- M9：配置 / 设置窗口 / 设备丢失 ----
    /// 配置文件路径（诊断与写盘用；**不写进日志**，见 AC-NF5.3）。
    config_path: std::path::PathBuf,
    /// 设置窗口与主循环共享的配置副本。
    ///
    /// 设置窗口是**非模态**的，用户改一项就调一次 `update`；主线程每轮
    /// 取 `take_dirty()` 决定要不要写盘（防抖 [`crate::config::SAVE_DEBOUNCE`]）。
    settings: std::sync::Arc<SettingsShared>,
    /// 原生设置窗口（未打开时为 `None`；`WM_CLOSE` 只隐藏、再次打开时 `show` 会聚焦刷新）。
    settings_window: Option<SettingsWindow>,
    /// 批次 11：WebView2 设置窗口（批次 3 起默认使用，`MEOWODY_SETTINGS_WEBVIEW=0` 可回退）。
    ///
    /// 窗口被用户关掉后，下一次 `open_settings` 会发现 `is_alive() == false`
    /// 并丢掉旧句柄重建；回退或未创建时恒为 `None`。
    web_settings_window: Option<meowody_win::web_settings::WebSettingsWindow>,
    /// 批次 11：托盘菜单头部应用图标缓存（首次打开时从当前 exe 资源提取一次，之后复用）。
    tray_app_icon: std::cell::OnceCell<Option<std::sync::Arc<meowody_win::glass_menu::MenuArtwork>>>,
    /// 最近一次 host 重建耗时（毫秒）。AC-NF5.1 的诊断项之一。
    last_rebuild_ms: Option<u64>,
    /// 上一次写盘的时刻（防抖：连点下拉框不要每次都写盘）。
    last_save_at: Option<Instant>,
    /// 批次 3：是否有改动还没落盘（防抖计时到点后由 `poll_save` 写盘）。
    save_pending: bool,
    /// **上一次已经生效**的配置。
    ///
    /// # 为什么必须单独存一份（M9 的真缺陷）
    ///
    /// 第一版 `apply_settings` 拿 `take_dirty()` 的新配置与
    /// `config_snapshot()`（= `settings.config()`）比较。但两者读的是
    /// **同一份已经被改过的配置**，`new == old` 恒成立，于是：
    /// - 用户改方向 → 日志里一条「方向档位生效」都没有；
    /// - 改柱数、改主题、开关歌词，全部静默无效。
    ///
    /// AC-NF2.3 的 200 次切换验收把它暴露了出来（0 条生效日志）。
    /// 现在改为和这个字段比 —— 它是**主线程视角**的「上一版」，
    /// 与设置窗口怎么改无关。
    applied_config: Config,
    /// 已上传到 GPU 的封面标识（`fingerprint`，见 [`Self::sync_cover`]）。
    ///
    /// `0` = 还没有封面。与快照里的 `Artwork` 比对用，避免 20 Hz 重复上传
    /// （一次上传是 96×96×4 = 36 KB，每秒 20 次就是 700 KB/s 的无谓带宽）。
    cover_key: u64,
    /// 封面交叉淡入（P1-5）。`None` = 没有过渡在跑。
    cover_fade: Option<CoverFade>,
    /// 上一次真正上屏（已收敛）的封面像素，淡入的「旧图」来源。
    /// `None` = 启动后还没上过封面（此时换封面不走过渡，AC-1.4 不延迟）。
    cover_shown: Option<Artwork>,
    /// 封面过渡代际。每次开过渡 +1，过渡持有开过渡时的代际。
    cover_gen: u64,
    /// 暂停 scrim 状态（P1-6）。每次 `tick` 前按 `paused` 推进一帧。
    scrim: ScrimState,
    /// GPU 设备丢失标志（回调只置位，重建在主线程做，AC-NF2.4）。
    gpu_lost: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 设备丢失的退避状态机。
    gpu_watch: crate::device_watch::DeviceWatch,
    /// v2.1 U7：本进程是否曾经 GPU device lost（后续重建成功也维持 Reduced）。
    gpu_ever_lost: bool,
    /// 动效能力档（P1-10 接线；v2.1 U7 起在启动 / WM_SETTINGCHANGE / GPU lost 时重算）。
    motion_tier: meowody_core::appearance::MotionTier,
    // ---- 批次 5：任务栏磨砂背景 / 系统明暗迟滞 ----
    /// 磨砂背景的淡入淡出状态（全量动效 8 帧；减弱 / 关闭动效 1 帧到位）。
    backdrop_fade: crate::backdrop_view::BackdropFade,
    /// 磨砂背景的烘焙缓存（配方不变不重烤；GPU 重建后只重传）。
    backdrop_cache: crate::backdrop_view::BackdropCache,
    /// 系统明暗的 180 ms 迟滞闸门（主题 / 壁纸广播不直接翻色）。
    tone_gate: ToneGate,
    /// 迟滞窗口内为 true：主循环据此保持 20 Hz 并持续喂 `tone_gate`。
    tone_pending: bool,
    /// 日志目录（「打开日志文件夹」与诊断用）。
    log_dir: std::path::PathBuf,
    // ---- 批次 6：全局快捷键 ----
    /// 全局快捷键控制器（`RegisterHotKey(NULL, ...)` 线程热键；默认关闭）。
    ///
    /// 线程亲和：构造 / 注册 / 注销 / 收 `WM_HOTKEY` / 析构都必须在当前主线程
    /// （`HotkeyController` 内部是 `!Send`）；`Drop` 时自动注销所有还注册着的热键。
    hotkeys: crate::hotkeys::HotkeyController,
    // ---- 批次 6：优雅退出（托盘 / `--exit` / 系统会话结束共用的收尾状态机）----
    /// 退出请求 → 收尾 → 完成的幂等状态机（见 `meowody_win::exit_request::ExitState`）。
    ///
    /// 托盘「退出」、`--exit` 已注册消息、`WM_ENDSESSION`、`WM_CLOSE` 都归到这里；
    /// 主循环跳出后由 [`Self::shutdown`] 统一收尾（强制写盘 / 注销热键），再靠
    /// `Drop` 释放设置窗口、worker、tray、host、广播窗口与单实例互斥体。
    exit_state: meowody_win::exit_request::ExitState,
    // ---- 批次 5：媒体条美化（一）封面柔光 / 封面 hover ----
    /// 柔光呼吸 + 160 ms 调色板交叉状态机（`cover_glow.rs`）。
    cover_glow: CoverGlow,
    /// 当前柔光调色板对应的封面指纹（0 = 还没有真实封面，取静水兜底色）。
    palette_key: u64,
    /// 封面 hover 缓和进度（0..=1；减少动效时直接 0/1）。
    cover_hover: f32,
    /// v2.1 B4 §3.5：封面按压反馈进度（0..=1）。按下立刻 1.0；松开 Full 档 τ≈40ms 恢复，
    /// Reduced/Instant 立刻归 0（但按下时仍静态叠同额压暗）。
    cover_press: f32,
    /// v2.1 B4：快速点击（按下与松开落在同一批输入事件）仍保证至少 1 帧按压画面。
    press_min_frames: u8,
    /// v2.1 B4：按压沿首帧绕过 `last_frame_at` 50ms 节流（消费一次即清）。
    force_frame: bool,
    /// v2.1 B4 §2.2：主题明暗颜色交叉过渡（`None` = 无过渡；逻辑目标已落到 `theme`）。
    theme_fade: Option<ThemeTransition>,
    /// v2.1 B4 §2.3：过渡代际（每次重开过渡 +1，防旧状态回写）。
    transition_gen: u64,
    /// v2.1 B4 E1：最近一帧封面绘制矩形（物理像素，供按压光实验做局部 LUT）。
    last_cover_draw: Rect,
    /// 动效状态机的上一拍时刻（`None` = 尚未推进，首拍按一个帧间隔计）。
    last_motion_at: Option<Instant>,
    // ---- 批次 6：歌词海报与状态微交互 ----
    /// hover 时间小字状态机（`lyric_poster::HoverTimeState`；`lyrics.hover_time` 默认关）。
    hover_time: crate::lyric_poster::HoverTimeState,
    /// 系统高对比（启动时读一次）：自动柔罩对比度、hover 时间文字纯黑/纯白。
    high_contrast: bool,
    /// 系统「减少透明度」（启动时读一次）：供核心可读性解析消费。
    reduced_transparency: bool,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("placement", &self.placement.summary())
            .field("visible", &self.visible)
            .field("frames", &self.frames)
            .field("title", &self.snapshot.title)
            .field("state", &self.snapshot.state)
            .field("has_session", &self.snapshot.has_session)
            .finish_non_exhaustive()
    }
}

/// 批次 4：媒体条右键菜单（`meowody_win::glass_menu`）的宿主实现。
///
/// 菜单打开时由平台层的消息循环回调；数据与判据仍全部来自会话层这一份
/// `snapshot` / `timeline` / `caps` / 主题，不另存一份可用性状态：
/// * `menu_model` —— 把当前快照映射成菜单模型（与媒体条同一份进度 / 能力口径）；
/// * `menu_tick` —— 菜单 50 ms 节拍里跑一次 `poll_media()`（刷新快照 / 时间线 / 封面）；
/// * `menu_action` —— 走 `handle_glass_menu_action` → 与托盘 / 原生菜单相同的动作路径。
impl meowody_win::glass_menu::MenuHost for Session {
    fn menu_model(&mut self) -> meowody_win::glass_menu::MenuModel {
        use meowody_win::glass_menu::{MenuArtwork, MenuModel};
        let snap = &self.snapshot;
        let timeline = self.timeline;
        let has_session = snap.has_session;
        let has_duration = has_session && timeline.has_duration();
        let artwork = snap
            .artwork
            .as_ref()
            .filter(|a| a.is_consistent())
            .map(|a| MenuArtwork {
                width: a.width,
                height: a.height,
                rgba: a.rgba.clone(),
                accent: a.accent,
            });
        MenuModel {
            has_session,
            playing: timeline.playing,
            title: snap.title.clone(),
            artist: snap.artist.clone(),
            position_ms: timeline.position.as_millis() as u64,
            duration_ms: timeline.duration.as_millis() as u64,
            has_duration,
            can_previous: has_session && snap.caps.can_previous,
            can_toggle: has_session && snap.caps.toggle_enabled(),
            can_next: has_session && snap.caps.can_next,
            artwork,
            hotkeys_enabled: self.applied_config.hotkeys.enabled,
        }
    }

    fn menu_tick(&mut self) {
        self.poll_media();
    }

    fn menu_action(&mut self, action: meowody_win::glass_menu::GlassMenuAction) {
        self.handle_glass_menu_action(action);
    }

    fn menu_reduced_motion(&mut self) -> bool {
        self.motion_tier != meowody_core::appearance::MotionTier::Full
    }

    fn menu_instant(&mut self) -> bool {
        self.motion_tier == meowody_core::appearance::MotionTier::Instant
    }

    fn menu_motion_tier(&mut self) -> meowody_core::appearance::MotionTier {
        self.motion_tier
    }

    fn menu_is_dark(&mut self) -> bool {
        self.theme.dark
    }

    /// v2.4.0：菜单底板档位必须与设置页当前生效值一致，不能回读磁盘上的旧配置。
    fn menu_backdrop_mode(&mut self) -> meowody_core::config::SettingsBackdrop {
        self.applied_config.settings_backdrop
    }

    /// 菜单打开期间每个消息节拍（约 16 ms）回调一次：主循环 `run()` 被 `glass_menu::show`
    /// 的阻塞消息循环占住，这里补上「让媒体条继续活着」的最小集合。
    ///
    /// v1.8.0 真机缺陷（用户 2026-12-20）：右键菜单打开时菜单自己每 50 ms 刷新（`menu_tick`），
    /// 但媒体条一帧都不重绘，看起来「整个媒体条暂停住」。这里按与主循环完全一致的 busy 判据
    /// 与 `REFRESH_HZ` 节拍推进频谱 / 歌词 / 封面并渲染 `tick()`。托盘 / 热键 / 设置 /
    /// 恢复 / GPU 检查不在这里跑：它们要么不紧急，要么会在菜单关闭后的主循环里照常处理。
    fn menu_pump(&mut self) {
        self.poll_spectrum();
        self.poll_lyrics();
        self.sync_cover();
        let now = Instant::now();
        let busy = self.busy();
        if busy
            && now.duration_since(
                self.last_frame_at
                    .unwrap_or(now.checked_sub(Duration::from_secs(1)).unwrap_or(now)),
            ) >= self.frame_clock.frame_interval()
        {
            self.tick();
        }
    }
}

/// 批次 11：托盘玻璃菜单（`meowody_win::tray_menu`）的宿主实现。
///
/// 与右键菜单共用同一份主题 / 减少动效判据与 `menu_pump` 保活逻辑；菜单打开期间每 50 ms
/// 重读一次 `self.visible` 刷新勾选框与头部状态文案，使勾选态始终与媒体条可见性一致。
impl meowody_win::tray_menu::TrayMenuHost for Session {
    fn tray_menu_model(&mut self) -> meowody_win::tray_menu::TrayMenuModel {
        let app_icon = self.tray_app_icon.get_or_init(load_tray_app_icon).clone();
        meowody_win::tray_menu::TrayMenuModel {
            visible: self.visible,
            version: meowody_win::system::version_string(),
            app_icon,
        }
    }

    fn menu_reduced_motion(&mut self) -> bool {
        self.motion_tier != meowody_core::appearance::MotionTier::Full
    }

    fn menu_instant(&mut self) -> bool {
        self.motion_tier == meowody_core::appearance::MotionTier::Instant
    }

    fn menu_motion_tier(&mut self) -> meowody_core::appearance::MotionTier {
        self.motion_tier
    }

    fn tray_menu_action(&mut self, action: meowody_win::tray_menu::TrayMenuAction) {
        // P0：旧实现把 `handle_tray_action` 的返回值丢给 `let _ =`，`Some(true)` 被丢弃，
        // 托盘 6 项菜单的「退出」永远登记不到退出请求。现在与玻璃右键菜单
        // `GlassMenuAction::Quit` 同一条 `note_requested(ExitSource::Tray)` 路径：
        // 模态菜单关闭后主循环下一轮 `poll_exit_request()` 取走 → 统一 `shutdown()`。
        run_tray_menu_action(action, |a| self.handle_tray_action(a));
    }

    fn menu_is_dark(&mut self) -> bool {
        self.theme.dark
    }

    /// v2.4.0：托盘菜单与设置页共用同一份当前生效的底板档位。
    fn menu_backdrop_mode(&mut self) -> meowody_core::config::SettingsBackdrop {
        self.applied_config.settings_backdrop
    }

    fn menu_pump(&mut self) {
        meowody_win::glass_menu::MenuHost::menu_pump(self);
    }
}

impl Session {
    /// 启动会话。
    pub fn start() -> Result<Self, SessionError> {
        let instance = SingleInstance::acquire().map_err(|e| SessionError::Instance(e.to_string()))?;
        if !instance.is_first_instance() {
            return Err(SessionError::AlreadyRunning);
        }

        // 配置：**任何失败都不阻止启动**（读不到就用默认值）。
        // AC-NF7.4 的「完全离线模式」与 AC-6.5 的「三档设置写盘」都靠这里。
        let loaded = crate::config::load();
        if let Some(err) = loaded.broken.as_deref() {
            tracing::warn!(reason = %err, "配置文件无法解析，已用默认值启动（原文件已备份）");
        }
        if let Some(err) = loaded.read_error.as_deref() {
            // 读取 I/O 失败（被占用等）：按默认值跑本会话，不覆盖用户文件（M-19）。
            tracing::warn!(reason = %err, "配置文件读取失败（可能被其他程序占用），本次按默认值运行，未改动原文件");
        }
        for fix in &loaded.fixes {
            tracing::warn!(fix = %fix, "配置项越界，已夹到合法范围");
        }
        if loaded.migration.needs_rewrite() {
            tracing::info!(what = %loaded.migration.summary(), "配置已迁移");
        } else if let meowody_core::Migration::Newer { from } = loaded.migration {
            // 用户降级程序时绝不能覆盖新版本写的文件。
            tracing::warn!(
                file_version = from,
                our_version = meowody_core::CONFIG_VERSION,
                "配置文件版本比本程序新，本次不写盘（只读使用）"
            );
        }
        let config = loaded.config.clone();
        tracing::info!(
            path = %crate::logging::redact_path(&loaded.path.to_string_lossy()),
            created = loaded.created,
            "配置已载入"
        );
        let config_path = loaded.path.clone();
        // 首次运行 / 迁移过 / 修过越界值 / 原文件坏掉 —— 都要把「实际生效的配置」写回盘，
        // 否则用户找不到文件（§8.7 要求手可编辑，文件得先存在）。
        if loaded.should_save() {
            match crate::config::save_to(&config_path, &config) {
                Ok(p) => tracing::info!(
                    path = %crate::logging::redact_path(&p.to_string_lossy()),
                    "已写出配置文件"
                ),
                Err(e) => tracing::warn!("配置文件写出失败（本次运行照常）：{e}"),
            }
        }

        let tray = Tray::new(config.visible)?;

        // 主任务栏优先（AC-6.1 的四向适配在 M8 扩展到副栏）。
        let taskbars = find_all();
        if taskbars.is_empty() {
            return Err(SessionError::NoTaskbar);
        }
        // 选择顺序见 `recovery_choice::choose`：上次那块屏 → 主栏 → 任意一条。
        //
        // AC-MD2.4：偏好存的是 **DeviceID**（不是显示器序号）——两块同型号同分辨率的
        // 屏幕只有 DeviceID 能区分。来源是配置项 `target_device`（M9），
        // `MEOWODY_TARGET_DEVICE` 环境变量可覆盖它（验收脚本用）。
        let preferred = std::env::var("MEOWODY_TARGET_DEVICE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| config.target_device_or_none().map(str::to_string));
        let taskbar = meowody_win::recovery_choice::choose(
            &taskbars,
            preferred.as_deref(),
            meowody_win::taskbar::device_id_of_taskbar,
        )
        .copied()
        .unwrap_or(taskbars[0]);
        if let Some(p) = preferred.as_deref().filter(|s| !s.is_empty()) {
            let got = meowody_win::taskbar::device_id_of(taskbar.hwnd);
            tracing::info!(
                requested = %p,
                got = %got.as_deref().unwrap_or("<none>"),
                "按配置的 target_device 选择任务栏"
            );
        }

        let mut host = LayeredHost::create()?;
        // 初次内嵌任务栏：正常一次就成功（历史日志 68 次成功里 67 次一次成）。但 2026-12-20
        // 22:25（1.8.1 安装后首次启动）出现过一次 `SetParent` 之后 `IsChild` 仍为 false，
        // 进程随即弹「无法启动」退出；约 3 分钟后再启动即正常，之后多轮启动也都一次成功。
        // 现场无法复现（任务栏右键菜单开着时启动也正常），原因未明——所以这里做有限重试，
        // 每次失败后重建 host 窗口再试，避免偶发失败直接打断用户启动。
        embed_startup(EMBED_ATTEMPTS, |attempt| match host.attach(taskbar.hwnd) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(
                    attempt,
                    max = EMBED_ATTEMPTS,
                    error = %e,
                    "初始内嵌任务栏失败，稍后重试"
                );
                if attempt < EMBED_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(embed_retry_delay_ms(attempt)));
                    // 失败路径已把自己还原成顶层窗口；再重建一个全新窗口清掉残留状态
                    //（重建失败就继续用原窗口重试）。
                    if let Err(re) = host.recreate() {
                        tracing::warn!(error = %re, "重试前重建 host 窗口失败，继续用原窗口重试");
                    }
                }
                Err(e)
            }
        })?;

        // AC-NF4.3 首帧时间：**先把背景画上去，再建 GPU**（骨架屏）。
        //
        // 纯逻辑测量过（`m9-mem backendtime`）：DX12 建 adapter 就要 300~480 ms
        // （驱动要加载 206 MB 的 `nvgpucomp64.dll` + `nvwgf2umx.dll`），
        // 这一段是硬下限，任何 CPU 侧优化都碰不到它。
        // 但「用户看到窗口有东西」不需要等 GPU —— 一帧纯色背景只要几百微秒。
        //
        // 于是顺序改成：算布局 → 填一帧单色 → 推到屏幕 → 建 GPU。
        // 用户看到的第一个像素从 ~490 ms 提前到 ~70 ms，
        // 频谱/歌词在 GPU 就绪后覆盖上来（结构不变，只是晚几百毫秒出现）。
        //
        // 这不违反 AC-NF4.3 的字面要求（「进程启动到 host 完成首次绘制 ≤400ms」），
        // 而且贴的是**真实的一帧**：整条本来就要全透明，透明帧就是它的正确外观。
        // 方向**永远按任务栏实际朝向**算（用户裁决：不要让人自己瞎整方向）。
        // 骨架帧也要用同一个结果，否则会先出一块尺寸不对的透明板再被纠正。
        // A-6：必须带配置里的字号/避让——否则用户改过设置后重启，骨架帧用的是
        // 默认值 19/避让开，等 relayout 才纠正（「字段设了 ≠ 真的生效」）。
        let placement = compute_placement_with_config(&taskbar.geometry, None, None, true, &config);
        let (w, h) = target_size(&placement);
        let first_frame_started = Instant::now();
        let mut skeleton_presented = false;
        {
            // 与 `build_scene` 一致：**不铺底色**，整帧透明。
            //
            // 骨架帧的作用是「让 host 先出现」，不是「让 host 变成一块颜色」。
            // 铺 surface 色会让人看到那块 48×480 的深色板闪一下再变成透明，
            // 比晚 400 ms 出现更难接受。全透明帧同样是「host 完成首次绘制」——
            // `UpdateLayeredWindow` 把一张全透明位图贴上去，窗口就绪、后续帧
            // 直接覆盖，AC-NF4.3 的判据是「present 成功」而不是「有多少像素」。
            let skeleton = Frame::new(w, h);
            // **不能静默吞掉失败**：上面那条「首帧时间」日志声称「已呈现」，
            // 如果 `present` 没成功，这个数字就是假的。失败必须留痕。
            match host.present(&skeleton.pixels, skeleton.stride, w, h) {
                Ok(()) => skeleton_presented = true,
                Err(e) => tracing::error!("背景帧呈现失败，首帧时间不成立：{e}"),
            }
        }
        let skeleton_age = meowody_win::memory::process_age();
        tracing::info!(
            skeleton_ms = first_frame_started.elapsed().as_millis() as u64,
            process_age_ms = skeleton_age.map(|a| a.as_millis() as u64).unwrap_or(0),
            budget_ms = 400,
            presented = skeleton_presented,
            within_budget = skeleton_presented && skeleton_age.is_some_and(|a| a.as_millis() < 400),
            w,
            h,
            "AC-NF4.3 首帧时间（进程创建 → 首次呈现完成）"
        );

        // 字体扫描（约 390 ms）与 GPU 设备创建（约 400 ms）互不相干，
        // 让前者在后台线程跑起来，两者并发。见 `FontPreload`。
        let fonts = meowody_render::FontPreload::start();

        let gpu = meowody_render::GpuContext::new_with_preload(fonts).map_err(|e| SessionError::Gpu(e.to_string()))?;
        // AC-NF2.4：设备丢失只在回调里置位，重建留给主线程（回调可能来自驱动线程）。
        let gpu_lost = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        gpu.watch_device_lost(gpu_lost.clone());

        // 布局在 GPU 之前就算好了（见上面的骨架屏），这里复用，不重算。
        let scene = Scene::new(w, h).with_rotation(placement.layout.rotation_deg);
        let frame = Frame::new(w, h);
        let hitmap = hitmap_for(&placement, w, h);

        // SMTC 工作线程：起不来不影响主功能（界面退化成「无会话」状态），只记一条警告。
        let worker = match SessionWorker::spawn() {
            Ok(w) => Some(w),
            Err(e) => {
                tracing::warn!("SMTC 线程启动失败，媒体条将以无会话状态运行：{e}");
                None
            }
        };
        if let Some(w) = worker.as_ref() {
            // S6：把持久化的「播放来源」策略（自动 / 最近会话 / 偏好应用 / 白名单）在启动时下发给看门线程。
            let _ = w.set_policy(crate::media_sources::policy_from_config(&config.media_sources));
        }

        // 音频工作线程（M6）：与 SMTC 同样处理——起不来就只记 warn，频谱恒零，
        // 媒体条其余五类内容照常工作。这是 §8.2「采集线程崩溃不能拖垮主程序」的要求。
        let audio = match AudioWorker::spawn_with_config(&config.spectrum) {
            Ok(w) => Some(w),
            Err(e) => {
                tracing::warn!("音频线程启动失败，频谱将保持静音：{e}");
                None
            }
        };

        // 歌词工作线程（M7）：与 SMTC / 音频同样处理——起不来只记 warn。
        let lyrics = match LyricsWorker::spawn(chinese_conversion(config.lyrics.conversion)) {
            Ok(w) => Some(w),
            Err(e) => {
                tracing::warn!("歌词线程启动失败，界面将不显示歌词：{e}");
                None
            }
        };

        // 批次 6：无歌词结果持久缓存（与 config.toml 同目录）。
        // 构造时按开关决定是否读盘：关闭时连磁盘都不碰（纯现状行为）。
        let no_lyrics_cache = crate::no_lyrics_cache::NoLyricsCache::new(
            crate::no_lyrics_cache::cache_path(&config_path),
            config.lyrics.cache_no_lyrics,
            std::time::SystemTime::now(),
        );

        let host_hwnd = host.hwnd();
        let mut session = Self {
            _instance: instance,
            tray,
            host,
            gpu,
            scene,
            frame,
            taskbar,
            occupancy: meowody_win::occupancy::FailureTracker::new(),
            probe: meowody_win::occupancy_uia::AsyncProbe::new(),
            last_occupancy_probe: None,
            occupied_start: None,
            placement,
            hitmap,
            sink: BroadcastSink::create().map_err(|e| SessionError::Broadcast(e.to_string()))?,
            attached: crate::recovery::Attached::none(),
            target_device: preferred.clone(),
            last_plan: crate::recovery::Plan::Nothing,
            last_recovery: Instant::now(),
            last_song_id: None,
            smtc_track_seen_uptime_ms: None,
            smtc_track_seen_key: None,
            last_trim: None,
            last_trim_report: None,
            last_frame_at: None,
            frame_due: false,
            frame_clock: meowody_win::wait::FrameClock::new(host_hwnd),
            last_refresh_check: Instant::now(),
            high_res_timer: false,
            visible: true,
            frames: 0,
            measured_fps: 0.0,
            fps_window_start: Instant::now(),
            fps_window_frames: 0,
            wake_count: 0,
            consecutive_render_failures: 0,
            consecutive_present_failures: 0,
            worker,
            snapshot: MediaSnapshot::empty(),
            elog: {
                // 起不来不影响任何东西：`progress_display` 会自动落到降级态。
                let w = ElogWorker::spawn();
                if w.is_none() {
                    tracing::debug!("网易云 elog 通道不可用（未安装 / 未启动），进度条走降级显示");
                }
                w
            },
            resolver: TimelineResolver::new(),
            timeline: ResolvedTimeline::EMPTY,
            interaction: Interaction::new(),
            theme: Theme::DARK,
            is_dark: true,
            last_media_poll: Instant::now(),
            needs_redraw: true,
            audio,
            bars: Bars::default(),
            last_spectrum_poll: Instant::now(),
            lyrics,
            lyrics_bundle: LyricsBundle::default(),
            lyrics_request_gate: LyricsRequestGate::default(),
            lyric_motion: LyricsMotion::default(),
            no_lyrics_cache,
            pending_no_lyrics_key: None,
            config_path,
            settings: SettingsShared::new(config.clone()),
            settings_window: None,
            web_settings_window: None,
            tray_app_icon: std::cell::OnceCell::new(),
            last_rebuild_ms: None,
            last_save_at: None,
            save_pending: false,
            applied_config: config.clone(),
            cover_key: 0,
            cover_fade: None,
            cover_shown: None,
            cover_gen: 0,
            scrim: ScrimState::Clear,
            gpu_lost,
            gpu_watch: crate::device_watch::DeviceWatch::new(),
            gpu_ever_lost: false,
            motion_tier: meowody_core::appearance::MotionTier::Full,
            log_dir: crate::logging::logs_dir(),
            backdrop_fade: crate::backdrop_view::BackdropFade::default(),
            backdrop_cache: crate::backdrop_view::BackdropCache::default(),
            tone_gate: ToneGate::new(false),
            tone_pending: false,
            hotkeys: crate::hotkeys::HotkeyController::new(),
            exit_state: meowody_win::exit_request::ExitState::new(),
            cover_glow: CoverGlow::new(meowody_core::cover_palette::fallback_palette(), 0.0),
            palette_key: 0,
            cover_hover: 0.0,
            cover_press: 0.0,
            press_min_frames: 0,
            force_frame: false,
            theme_fade: None,
            transition_gen: 0,
            last_cover_draw: Rect::ZERO,
            last_motion_at: None,
            hover_time: crate::lyric_poster::HoverTimeState::default(),
            high_contrast: false,
            reduced_transparency: false,
        };
        session.settings.set_log_dir(session.log_dir.clone());
        // P5：高刷屏解锁 1ms 定时器精度（否则默认 15.6ms 粒度把 165Hz 拖到 ~65Hz）。
        session.high_res_timer = session.frame_clock.refresh_hz() > 60;
        if session.high_res_timer {
            meowody_win::wait::begin_high_resolution_timers();
        }
        tracing::info!(
            hz = session.frame_clock.refresh_hz(),
            source = ?session.frame_clock.source(),
            high_res_timer = session.high_res_timer,
            "显示同步帧时钟已就绪"
        );
        session.attached = crate::recovery::Attached::of(
            &session.taskbar,
            &session.taskbar.geometry,
            meowody_win::taskbar::device_id_of(session.taskbar.hwnd),
        );
        session.is_dark = meowody_win::is_dark_theme();
        // 批次 5：明暗迟滞闸门以启动时的系统明暗为「已提交」初值。
        session.tone_gate = ToneGate::new(session.is_dark);
        session.theme = session.theme_for_config();
        // 批次 3：原生右键菜单 / 托盘菜单与设置里的「配色主题」同步。
        // （批次 4 的毛玻璃菜单每次打开现读 `self.theme.dark`，不需要单独同步。）
        meowody_win::apply_menu_theme(session.theme.dark);
        session.visible = config.visible;
        session.bars = Bars::silent(config.spectrum.band_count as usize);
        // 批次 2：采集源 / 动态范围 / 采样率一开始就按配置设置；实验性「当前媒体应用」
        // 需要媒体 AUMID 对应的进程 PID，等首份 SMTC 快照进来后由 poll_media 更新。
        session.configure_audio_from_config();
        // 方向不是设置项（v2 起）：落位在上面骨架帧之前就按任务栏真实朝向算好了，
        // 这里只需要把结果落到窗口上。
        session.apply_placement();
        // v2.1 U7：启动初始化统一走 refresh_motion_tier（高对比 / 减少透明 / 动效档同源）。
        session.refresh_motion_tier(true, false);
        if !session.visible {
            session.stop_spectrum_now();
        }
        // 批次 6：启动时按已生效配置同步全局快捷键。默认 `hotkeys.enabled = false`
        // ⇒ `sync` 是空操作，不注册任何热键；用户上次开着才会在这里注册。
        session.sync_hotkeys();
        session.sync_settings_meta();
        Ok(session)
    }

    /// v2.1 U7：运行期重算动效档 / 高对比 / 减少透明度（启动、WM_SETTINGCHANGE、GPU lost）。
    ///
    /// 返回是否发生变化；变化帧置 `needs_redraw = true`，并把正在跑的过渡直接收口，
    /// 避免新档位下出现半截动画。
    fn refresh_motion_tier(&mut self, gpu_ok: bool, gpu_ever_lost: bool) -> bool {
        let reduced_motion = meowody_win::system_reduced_motion();
        let high_contrast = meowody_win::is_high_contrast();
        let reduced_transparency = meowody_win::system_reduced_transparency();
        let tier = meowody_core::appearance::motion_tier_for(gpu_ok, gpu_ever_lost, reduced_motion, high_contrast);
        let changed = tier != self.motion_tier
            || high_contrast != self.high_contrast
            || reduced_transparency != self.reduced_transparency;
        self.motion_tier = tier;
        self.high_contrast = high_contrast;
        self.reduced_transparency = reduced_transparency;
        if changed {
            tracing::info!(
                tier = ?tier,
                reduced_motion,
                high_contrast,
                reduced_transparency,
                "动效档已重算（v2.1 U7）"
            );
            self.needs_redraw = true;
            // v2.1 B4：档位变化时把主题/场景/按压过渡直接收口到终值（不闪半截动画）。
            if tier != meowody_core::appearance::MotionTier::Full {
                self.snap_transitions();
            }
            if tier == meowody_core::appearance::MotionTier::Instant {
                self.cover_fade = None;
                self.lyric_motion.reset();
                self.scrim = ScrimState::Clear;
            }
            self.sync_settings_meta();
        }
        changed
    }

    /// v2.1 U11/B3：把方向 / 减少动效 / 高对比 / 热键真实注册状态同步进 SettingsShared 的 meta。
    fn sync_settings_meta(&self) {
        let mut meta = ui_meta_for(
            self.placement.edge,
            self.motion_tier,
            self.high_contrast,
            self.applied_config.hotkeys.enabled,
            self.hotkeys.registered().len(),
            self.hotkeys.bindings().len(),
        );
        meta.media_sources = crate::media_sources::source_ui_meta(&self.snapshot, &self.applied_config.media_sources);
        self.settings.set_ui_meta(meta);
    }

    /// 把设置页保存的手选来源恢复到当前候选上。
    ///
    /// 手选按 `source_id` 持久化：重启后、来源重新出现或自动策略把手选清掉时，
    /// 只要匹配且未被白名单拦下的候选存在，就重新选中它。没有匹配项时保持现状，
    /// 等下一次媒体快照再试（设置页会显示「等待来源出现」）。
    fn reconcile_manual_source(&mut self) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let config = &self.applied_config.media_sources;
        let Some(candidate) = crate::media_sources::manual_candidate(&self.snapshot, config) else {
            return;
        };
        let key = candidate.key.clone();
        if self.snapshot.selection_manual && self.snapshot.selection_key.as_deref() == Some(key.as_str()) {
            return;
        }
        let accepted = worker.select_source(Some(key.as_str()));
        if accepted {
            tracing::info!(key = %key, source_id = %candidate.source_id, "播放来源：恢复持久化的手选来源");
            // 手选后立刻刷新一次快照（不等 20Hz 轮询），让界面尽快切到所选来源。
            self.last_media_poll = Instant::now() - MEDIA_POLL_INTERVAL;
            self.needs_redraw = true;
        }
    }

    /// 按配置的主题档位选一套配色。
    ///
    /// `ThemeMode::Auto` 跟系统（`SystemUsesLightTheme`，也就是任务栏的深浅），
    /// 强制档位不看系统。M9 之前一律 `Theme::DARK`。
    fn theme_for_config(&self) -> Theme {
        Theme::for_dark(self.effective_dark())
    }

    /// 当前实际生效的深浅色：Auto 跟系统任务栏深浅，强制档位按配置。
    fn effective_dark(&self) -> bool {
        let cfg = self.settings.config();
        match cfg.theme {
            ThemeMode::Auto => self.is_dark,
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
        }
    }

    /// 当前布局结果。
    pub fn placement(&self) -> &Placement {
        &self.placement
    }

    /// 已渲染帧数。
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// 跑消息循环直到收到退出。
    ///
    /// 返回 `Ok(())` 表示正常退出（托盘菜单「退出」）。
    ///
    /// # 为什么是「阻塞等待」而不是「sleep 轮询」
    ///
    /// M3–M5 的写法是 `loop { ...; sleep(1ms) }`，每秒唤醒 1000 次。
    /// 那个**常数开销**让 AC-NF1.1（暂停 CPU < 0.5%）不可能达成，
    /// 也让 AC-4.5（暂停后下降 ≥50%）被稀释成负数（第一次实测暂停 3.08% vs
    /// 播放 2.56%）。
    ///
    /// 现在改成 Windows 的标准模式：`MsgWaitForMultipleObjectsEx` 同时等
    /// 「窗口消息」与「一个可等待定时器」。静止且暂停时线程**真正睡眠**，
    /// 只有这两种事件能把它叫醒（见 [`meowody_win::wait`]）。
    ///
    /// # 节拍
    ///
    /// 定时器按「下一次需要干活」的最早时刻 arm：
    ///
    /// - 需要重绘 / 正在播放 / 频谱在动 ⇒ `REFRESH_HZ`（20 Hz，50 ms）；
    /// - 否则（静止且暂停）⇒ 只等媒体轮询（50 ms），仍不足以降到 0，
    ///   所以再叠加「没有会话时可放宽到 500 ms」—— 见 [`Self::idle_interval`]。
    pub fn run(&mut self) -> Result<(), SessionError> {
        let mut timer = match meowody_win::FrameTimer::new() {
            Ok(t) => t,
            Err(e) => {
                // 定时器建不起来（极罕见）：退化为 M5 的 sleep 轮询，功能不受影响。
                tracing::warn!("可等待定时器创建失败（{e}），退回 sleep 轮询");
                return self.run_polling();
            }
        };

        // 批次 5：启动即检查是否与其它任务栏染色工具共存（只提示一次）。
        self.maybe_show_backdrop_coexist_hint();

        let mut frame_deadline = Instant::now();
        loop {
            self.wake_count = self.wake_count.wrapping_add(1);
            // 批次 6：`--exit` / `WM_ENDSESSION` / `WM_CLOSE` 的退出请求由 wndproc 只写原子量，
            // 这里转成会话级退出状态；已登记（含托盘「退出」）就跳出主循环去统一收尾。
            if self.poll_exit_request() {
                break;
            }
            // 1) 泵消息（非阻塞，泵完就睡）
            self.pump_messages();
            // 批次 6：消息泵期间也可能刚收到退出请求（`--exit` 或 `WM_ENDSESSION` 随消息分发
            // 到达 wndproc），不再跑本轮渲染 / 媒体轮询，直接去收尾。
            if self.poll_exit_request() {
                break;
            }
            // 1b) 批次 6：执行全局快捷键触发的动作（`WM_HOTKEY` 已由 pump_messages 入队）
            self.poll_hotkeys();

            // 2) 托盘动作
            while let Some(action) = self.tray.try_recv().or_else(|| self.tray.poll_tray_event()) {
                if self.handle_tray_action(action) == Some(true) {
                    // 批次 6：托盘「退出」也登记到退出状态机，走与 `--exit` 完全相同的收尾路径。
                    self.exit_state.request(meowody_win::exit_request::ExitSource::Tray);
                    self.shutdown();
                    return Ok(());
                }
            }

            // 3) 本轮公共工作（鼠标、媒体、恢复、渲染）；与 `run_polling` 共用，避免两循环漂移。
            let frames_before_step = self.frames;
            self.step();
            let ticked = self.frames != frames_before_step;

            // 6) 睡到「下一次最早可能需要干活」的时刻（P5：忙时 FrameClock 显示同步，空闲低功耗 500ms）
            //
            // 忙时按 `1 / refresh_hz` 的节拍 arm 定时器阻塞等待（165Hz→6ms、240Hz→4ms），
            // 截止点不因窗口消息提前醒来而漂移；任何窗口消息都会立即叫醒。
            let busy = self.busy();
            let interval = self.next_wake_interval();
            if busy {
                let now = Instant::now();
                if ticked {
                    // 刚出一帧：沿截止点网格推进下一帧（晚超过一帧则从 now 重新起算）。
                    frame_deadline = self.frame_clock.pace_after_tick(now, frame_deadline);
                }
                if !ticked && now >= frame_deadline {
                    // 截止点已到但本轮 step 还没出帧（例如刚从空闲态醒来）：下一轮立即出帧。
                    self.frame_due = true;
                } else {
                    self.frame_clock.wait_until(&mut timer, frame_deadline);
                    if Instant::now() >= frame_deadline {
                        self.frame_due = true;
                    }
                }
            } else {
                self.frame_due = false;
                if let Err(e) = timer.arm(interval.as_micros().div_ceil(1000) as u64) {
                    tracing::warn!("定时器 arm 失败（{e}），退回 50 ms 睡眠");
                    std::thread::sleep(Duration::from_millis(50));
                    frame_deadline = Instant::now();
                    continue;
                }
                let _ = meowody_win::wait_for_work(Some(&timer));
                frame_deadline = Instant::now();
            }
        }
        // 批次 6：托盘退出 / 外部退出请求 / 系统会话结束都从这里离开主循环：统一收尾（幂等）。
        self.shutdown();
        Ok(())
    }

    /// `run` 与 `run_polling` 每轮共享的工作体（文档要求兜底循环与主循环不漂移）。
    fn step(&mut self) {
        // P5：每秒（或跨屏 / WM_DISPLAYCHANGE 广播到达时）重查一次显示器刷新率；
        // 媒体 / 频谱数据频率仍固定在 20Hz，不用显示帧率去空转轮询。
        self.sync_frame_clock(self.sink.has_pending());

        // 3) 鼠标事件（封面按压播放/暂停、按钮点按；进度条不响应点击或拖拽）
        self.handle_input();

        // 4) 媒体快照 + 进度推进（20 Hz）
        let now = Instant::now();
        if now.duration_since(self.last_media_poll) >= MEDIA_POLL_INTERVAL {
            self.last_media_poll = now;
            self.poll_media();
        }

        // 4b) 频谱取样（M6，20 Hz 独立节拍）
        self.poll_spectrum();

        // 4c) 歌词（M7）：换歌才提交检索，结果非阻塞收取
        self.poll_lyrics();

        // 4c-2) 封面（M9）：换歌才重传纹理，指纹相同就完全不碰 GPU
        self.sync_cover();

        // 4d) 设置窗口的改动（M9）：立刻生效 + 防抖写盘
        self.apply_settings();

        // 4d-2) 验收驱动（AC-NF2.3）：`MEOWODY_CYCLE_ORIENTATION=<次数>`
        //
        // 设置窗口是原生 Win32 控件，托盘菜单走 muda 的全局 channel，
        // 两者都**没法从外部脚本点到**。与其为了验收往产品里塞一个假的
        // 自动化接口，不如给一个明确的、只在验收时设置的环境变量：
        // 每 `n` 帧切一次方向档位，切满指定次数就停。
        //
        // 走的路径与用户点设置窗口**完全相同**（改 `SettingsShared` 的配置
        // → `apply_settings` 发现变化 → `apply_orientation` → `rebuild_layout_for`），
        // 不是绕过去的旁路。
        self.poll_orientation_cycle();

        // 4e) GPU 设备丢失检查与退避重建（M9，AC-NF2.4）
        self.poll_gpu();

        // 4f) 工作集修剪（M9，AC-NF1.3）
        self.maybe_trim_working_set();

        // 4g) 诊断导出验收驱动（M9，AC-NF5.1）
        self.poll_dump_diagnostics();

        // 4h) 诊断面板刷新（M9，AC-NF1.6「诊断可分别关闭」）
        self.poll_diagnostics_panel();

        // 5) 到点就渲染（dirty 驱动：只有内容真的变了才提交帧）
        //
        // M8：恢复检查必须**独立于渲染**跑。隐藏状态下不渲染任何帧，
        // 但 Explorer 重启 / 拔插屏仍要重建，所以这里单独一个节拍。
        // 有广播待处理时立刻跑（广播就是被 `wait_for_work` 叫醒的原因），
        // 否则每 RECOVERY_INTERVAL 兜底跑一次。
        if self.sink.has_pending() || self.last_recovery.elapsed() >= RECOVERY_INTERVAL {
            self.last_recovery = Instant::now();
            self.apply_recovery();
        }
        // 批次 5：系统明暗迟滞窗口内每轮喂一次观察值（`tone_pending` 把主循环保在 20 Hz）。
        if self.tone_pending {
            self.poll_tone_gate();
        }
        let now = Instant::now();
        let busy = self.busy();
        // 主循环按显示刷新节拍到了截止点（或“截止点已过、等待下一轮补出帧”）时置位。
        // 消费一次即清；菜单保活 / sleep 兜底循环不置位，仍走下面的 elapsed 判据。
        let frame_due = std::mem::take(&mut self.frame_due);
        // v2.1 B4 §3.5：封面按压沿首帧绕过显示节拍节流（`force_frame` 只消费一次）。
        let force = busy && std::mem::take(&mut self.force_frame);
        if busy
            && (frame_due
                || force
                || now.duration_since(
                    self.last_frame_at
                        .unwrap_or(now.checked_sub(Duration::from_secs(1)).unwrap_or(now)),
                ) >= self.frame_clock.frame_interval())
        {
            self.tick();
        }
    }

    /// P5：跟随窗口所在显示器刷新率；跨屏 / 显示模式变化立即重查，平时每秒一次。
    fn sync_frame_clock(&mut self, force: bool) {
        let now = Instant::now();
        if !force && now.duration_since(self.last_refresh_check) < Duration::from_secs(1) {
            return;
        }
        self.last_refresh_check = now;
        if self.frame_clock.refresh(self.host.hwnd()) {
            tracing::info!(
                hz = self.frame_clock.refresh_hz(),
                source = ?self.frame_clock.source(),
                "显示同步：刷新率已变化"
            );
        }
        let want_hi_res = self.frame_clock.refresh_hz() > 60;
        if want_hi_res != self.high_res_timer {
            self.high_res_timer = want_hi_res;
            if want_hi_res {
                meowody_win::wait::begin_high_resolution_timers();
            } else {
                meowody_win::wait::end_high_resolution_timers();
            }
        }
    }

    /// 批次 6：把 wndproc / `--exit` / 系统会话结束登记的外部退出请求转成会话级退出状态。
    ///
    /// 返回 `true` 表示主循环应结束（外部请求或已登记的托盘退出）。
    /// `take_requested()` 取走即清零，所以同一个请求不会在多轮循环里反复打日志。
    fn poll_exit_request(&mut self) -> bool {
        if let Some(source) = meowody_win::exit_request::take_requested() {
            let first = self.exit_state.request(source);
            tracing::info!(source = source.as_str(), first, "收到退出请求（批次 6）");
        }
        self.exit_state.is_requested()
    }

    /// 批次 6：统一退出收尾（幂等；托盘「退出」/ `--exit` / `WM_ENDSESSION` / `WM_CLOSE` 共用）。
    ///
    /// 在 `run()` / `run_polling()` 结束主循环后调用；也可以在任何需要提前收尾的地方重复调用
    /// （`ExitState::begin_shutdown` 保证真正的收尾只跑一次）。
    ///
    /// 顺序与原因：
    /// 1. **强制写盘**：`apply_settings` 的写盘有 `SAVE_DEBOUNCE` 防抖；退出前最后一轮改的
    ///    设置（或设置窗口里刚改的值）可能还没落盘，这里绕过防抖把 `SettingsShared` 里的
    ///    最新配置直接写一次（`save_config` 内部失败只 warn，不阻断退出）。
    /// 2. **注销全局热键**：`HotkeyController::sync(false)` 幂等；显式做一遍，保证在
    ///    Drop 关闭窗口 / 线程之前 `UnregisterHotKey` 已完成（Drop 里还有一层兜底）。
    /// 3. **不在这里 `process::exit`**：主循环返回后 `main` 正常结束，`Session` 的字段按
    ///    析构顺序释放 —— 设置窗口关闭、各 worker `join`（各自 Drop）、tray 图标移除、
    ///    host / 广播窗口销毁、单实例互斥体关闭（`--exit` 端据此确认退出）、热键兜底注销。
    ///    直接 `exit` 会跳过这些 Drop，正是本批次要避免的。
    fn shutdown(&mut self) {
        if !self.exit_state.begin_shutdown() {
            return;
        }
        tracing::info!(
            source = self.exit_state.requested().map(|s| s.as_str()).unwrap_or("unknown"),
            frames = self.frames,
            "开始退出收尾（批次 6）：强制写盘 → 注销热键 → 结束主循环 → Drop 释放资源"
        );
        // 1) 绕过防抖，强制把最新配置写盘。
        let _ = self.save_config();
        // 2) 注销全局快捷键（幂等；未启用 / 已注销时是 no-op）。
        let _ = self.hotkeys.sync(false);
        // 2b) 释放 P5 高刷屏的 1ms 定时器精度。
        if self.high_res_timer {
            meowody_win::wait::end_high_resolution_timers();
            self.high_res_timer = false;
        }
        // 3) 托盘图标 / 窗口 / worker / 互斥体由 `main` 返回后的 `Session::drop` 统一释放
        //    （`Tray` 的 `TrayIcon`、`LayeredHost`、`BroadcastSink`、`SingleInstance` 各自 Drop）。
        self.exit_state.mark_done();
    }

    /// 处理一个托盘动作。返回 `Some(true)` 表示要退出程序。
    ///
    /// 两个消息循环（定时器版与兜底轮询版）共用这一份，避免两边各写一遍
    /// 导致「托盘里加了项但兜底路径没接」——那种 bug 只在定时器创建失败时
    /// 才出现，几乎不可能被常规测试碰到。
    fn handle_tray_action(&mut self, action: TrayAction) -> Option<bool> {
        match action {
            // v0.4：控制区的三个按钮删掉之后，host 右键菜单成了
            // 「上一首 / 下一首」的**唯一入口**（用户要求的四项之一）。
            // 直接复用 `dispatch_action` —— 它已经把 UiAction 映射到 SMTC 调用，
            // 两条入口（曾有的按钮 / 现在的菜单）走同一条路，不会分叉。
            TrayAction::Previous => {
                self.dispatch_action(UiAction::Previous);
                None
            }
            TrayAction::Next => {
                self.dispatch_action(UiAction::Next);
                None
            }
            TrayAction::ToggleVisible => {
                self.visible = !self.visible;
                self.tray.set_visible_checked(self.visible);
                self.settings.update(|c| c.visible = self.visible);
                self.mark_dirty();
                if self.visible {
                    self.apply_placement();
                    self.needs_redraw = true;
                } else {
                    let _ = self.host.detach();
                    // 批次 2：隐藏窗口立即清空并停下频谱（不等下一拍 poll_spectrum）。
                    self.stop_spectrum_now();
                }
                None
            }
            TrayAction::OpenSettings => {
                self.open_settings();
                None
            }
            TrayAction::OpenLogFolder => {
                if let Err(e) = meowody_win::open_folder(&self.log_dir) {
                    tracing::warn!("打开日志文件夹失败：{e}");
                }
                None
            }
            TrayAction::DumpDiagnostics => {
                // 批次 11 用户裁决：「诊断信息…」改为打开设置窗口并跳到「诊断」页（不再只写日志）。
                // 诊断页内提供实时诊断摘要与「导出诊断」按钮（导出仍走原 `dump_diagnostics`）。
                self.open_diagnostics_settings();
                None
            }
            TrayAction::Quit => Some(true),
            TrayAction::OpenTrayMenu(rect) => {
                if glass_tray_enabled() {
                    self.show_glass_tray_menu(Some(rect))
                } else {
                    // 回退路径（MEOWODY_GLASS_TRAY=0）：手动弹原生 muda 托盘菜单；
                    // 选中项经 `tray-menu-fwd` → `try_recv()` 由主循环下一轮消费。
                    meowody_win::apply_menu_theme(self.theme.dark);
                    self.tray.show_native_tray_menu();
                }
                None
            }
        }
    }

    /// 批次 11：弹出玻璃托盘菜单并执行选中动作。
    ///
    /// 选中动作已在确认瞬间经 `tray_menu_action` 回调执行；退出走 `exit_request`，
    /// 主循环统一 `shutdown()`，因此本函数不需要返回退出信号。
    fn show_glass_tray_menu(&mut self, icon_rect: Option<meowody_win::TrayIconRect>) {
        let t = Instant::now();
        let frames_before = self.frames;
        self.interaction.pointer_leave();
        self.needs_redraw = true;
        let hwnd = self.host.hwnd();
        // taskbar_edge 传 None：由 `place_tray_menu` 按图标所在显示器的最近边缘推断展开方向，
        // 多显示器下不会误用媒体条所在主屏的贴边方向。
        let outcome = meowody_win::tray_menu::show_tray(self, hwnd, icon_rect.and_then(|r| r.to_screen_rect()), None);
        tracing::info!(
            outcome = ?outcome,
            elapsed_ms = t.elapsed().as_millis() as u64,
            bar_frames = self.frames.wrapping_sub(frames_before),
            "托盘玻璃菜单已关闭（批次 11）"
        );
        self.interaction.pointer_leave();
        self.needs_redraw = true;
        // v2.1 U6：只有 Failed 才回退原生菜单；Cancelled（Esc/点外/失焦）绝不误弹原生。
        if let meowody_win::glass_menu::MenuOpenOutcome::Failed(reason) = outcome {
            tracing::warn!(reason, "托盘玻璃菜单失败，回退原生托盘菜单");
            meowody_win::apply_menu_theme(self.theme.dark);
            self.tray.show_native_tray_menu();
        }
        // v2.1 U1：选中动作已在确认瞬间经 `tray_menu_action` 回调执行；这里不再重复执行。
    }

    /// 批次 11：托盘「诊断信息…」→ 打开设置窗口并跳到「诊断」页。
    ///
    /// WebView2 设置窗优先：已打开时 `open_settings` 会 `focus()` 提到前台，`navigate_to`
    /// 立即下发跳转；刚创建尚未 `ready` 时记到 `pending_navigate`，页面 ready 后自动补发。
    fn open_diagnostics_settings(&mut self) {
        self.open_settings();
        if webview_settings_enabled()
            && let Some(w) = &self.web_settings_window
            && w.is_alive()
            && !w.navigate_to("diagnostics")
        {
            tracing::warn!("托盘「诊断信息…」跳转诊断页失败（窗口已失效）");
        }
    }

    /// 打开设置窗口（已开着就提到前台）。
    ///
    /// 窗口是**非模态**的：主循环继续跑，媒体条照常 20 Hz 刷新——
    /// AC-6.4 要求「切方向后进度条位置连续」，只有主循环还在跑才观察得到。
    fn open_settings(&mut self) {
        self.settings.set_diagnostics(self.diagnostics_text());
        self.sync_settings_meta();
        self.poll_web_settings_liveness();
        if webview_settings_enabled() && self.open_web_settings() {
            return;
        }
        self.open_native_settings();
    }

    fn open_native_settings(&mut self) {
        match &self.settings_window {
            Some(w) if w.is_visible() => w.focus(),
            _ => match SettingsWindow::show(self.settings.clone()) {
                Ok(w) => {
                    w.update_diagnostics();
                    self.settings_window = Some(w);
                }
                // P2-25：WM_CLOSE 只隐藏原生设置窗口，再次打开时应聚焦并刷新
                // 诊断文本，而不是记「打开设置窗口失败」并跳过 update_diagnostics。
                Err(e) if e.is_already_open() => {
                    if let Some(w) = &mut self.settings_window {
                        w.focus();
                        w.update_diagnostics();
                    }
                }
                Err(e) => tracing::warn!("打开设置窗口失败：{e}"),
            },
        }
    }

    /// v2.1 U11：WebView2 ProcessFailed 或窗口关闭后的宿主清理；失败走原生设置窗回退。
    fn poll_web_settings_liveness(&mut self) {
        let Some(w) = &self.web_settings_window else {
            return;
        };
        if w.process_failed() {
            tracing::warn!("WebView2 设置窗进程异常退出（ProcessFailed），回退原生设置窗口");
            self.web_settings_window = None;
            self.open_native_settings();
        } else if !w.is_alive() {
            self.web_settings_window = None;
        }
    }

    /// 批次 1 技术验证：尝试用 WebView2 设置窗口打开设置。
    ///
    /// 返回 `false` 表示没开成（运行时缺失 / `CreateCoreWebView2Environment` 失败 /
    /// 导航失败等），调用方回退到原生设置窗口。`MEOWODY_WEBVIEW_FORCE_MISSING=1` 时
    /// `show` 直接返回 `Err`，用来验证「没有 WebView2 运行时 → 旧设置仍能用」。
    fn open_web_settings(&mut self) -> bool {
        self.settings.set_diagnostics(self.diagnostics_text());
        self.sync_settings_meta();
        if let Some(w) = &self.web_settings_window
            && w.is_alive()
        {
            w.focus();
            return true;
        }
        self.web_settings_window = None;
        match meowody_win::web_settings::show(self.settings.clone()) {
            Ok(w) => {
                tracing::info!("WebView2 设置窗口已打开（批次 1 技术验证，MEOWODY_SETTINGS_WEBVIEW）");
                self.web_settings_window = Some(w);
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "WebView2 设置窗口打开失败，回退原生设置窗口（批次 1 技术验证）");
                false
            }
        }
    }

    /// 标记界面需要重绘（配置写盘由 `SettingsShared::update` 的 dirty 状态驱动）。
    fn mark_dirty(&mut self) {
        self.needs_redraw = true;
    }

    /// 当前是否处于「有会话但暂停」的频谱口径（无会话不算暂停）。
    fn spectrum_paused(&self) -> bool {
        self.snapshot.has_session && !self.snapshot.state.is_active()
    }

    /// 批次 2：把已生效的频谱配置与当前媒体应用 PID 同步给音频线程。
    ///
    /// 只更新原子量/配置槽，不阻塞主线程。`apply_config` 由音频线程在下一拍读走；
    /// 采集源变化时它会自行重建会话；实验源打开失败时自动回落当前设备。
    fn configure_audio_from_config(&self) {
        let Some(audio) = &self.audio else { return };
        audio.apply_config(&self.applied_config.spectrum);
        let pid = if self.applied_config.spectrum.capture_source == SpectrumCaptureSource::CurrentMedia {
            media_pid_for_aumid(&self.snapshot.source_app_id)
        } else {
            None
        };
        audio.set_media_pid(pid);
    }

    /// 隐藏 / 关闭频谱时**立即**清空并停下：不等音频线程下一拍，也不等重绘。
    ///
    /// 批次 2「无音频 / 隐藏窗口时立即清空并停下」：隐藏不只是一帧不画——
    /// 采集会话要尽快释放，残留的柱体与峰值帽必须清干净，再显示时不能出现旧画面。
    fn stop_spectrum_now(&mut self) {
        if let Some(audio) = &self.audio {
            audio.set_active(false);
        }
        let count = self.bars.count as usize;
        if !self.bars.is_silent() || self.bars.has_active_peaks() {
            self.bars = Bars::silent(count);
        }
        self.needs_redraw = true;
    }

    /// 把设置窗口的改动应用到运行中的会话，并按防抖写盘。
    ///
    /// 一次调用做三件事：①取走 dirty 配置；②把与「当前运行行为」有关的项
    /// 立刻生效（方向、主题、柱数、歌词开关/离线/繁简）；③到点写盘。
    fn apply_settings(&mut self) {
        // 0) 批次 3：自动保存状态机（重试请求 / 防抖到期写盘）。
        self.poll_save();
        self.poll_web_settings_liveness();

        // 1) 设置窗口里的动作（导出诊断 / 打开日志夹 / 关于）
        for action in self.settings.take_actions() {
            match action {
                SettingsAction::ExportDiagnostics => {
                    self.dump_diagnostics();
                    self.settings.set_diagnostics(self.diagnostics_text());
                }
                SettingsAction::OpenLogFolder => {
                    if let Err(e) = meowody_win::open_folder(&self.log_dir) {
                        tracing::warn!("打开日志文件夹失败：{e}");
                    }
                }
                SettingsAction::ShowAbout => {
                    if let Err(e) = meowody_win::settings::show_about() {
                        tracing::warn!("打开关于窗口失败：{e}");
                    }
                }
                SettingsAction::RetryHotkeys => {
                    // v2.1 B3：设置页快捷键页「重新尝试注册」—— 总开关开启时注销并重注册全部固定热键。
                    if self.applied_config.hotkeys.enabled {
                        let report = self.hotkeys.retry();
                        tracing::info!(
                            registered = report.registered.len(),
                            failed = report.failed.len(),
                            "设置页请求重新注册全局快捷键"
                        );
                    }
                    self.sync_settings_meta();
                }
            }
        }

        // 2) 配置变化
        let Some(new) = self.settings.take_dirty() else {
            return;
        };
        // 与**主线程视角的上一版**比较，不能与 `settings.config()` 比 ——
        // 那是同一份刚被改过的数据，`new == old` 恒成立（见 `applied_config` 的注释）。
        let old = std::mem::replace(&mut self.applied_config, new.clone());
        if new == old {
            if !self.save_pending {
                self.settings.set_save_state(SaveState::Saved);
            }
            return;
        }
        tracing::info!(
            theme = new.theme.as_str(),
            band_count = new.spectrum.band_count,
            spectrum_style = new.spectrum.style.as_str(),
            sample_hz = new.spectrum.sample_hz,
            capture_source = new.spectrum.capture_source.as_str(),
            spectrum = new.spectrum.enabled,
            lyrics = new.lyrics.enabled,
            offline = new.lyrics.offline,
            conversion = new.lyrics.conversion.as_str(),
            "配置变更"
        );

        // 批次 6：全局快捷键总开关。只在真的变化时同步（幂等：内部还会再比对当前
        // 注册状态）；生效后 `hotkeys.enabled` 要等下一轮才写盘，与其它配置共用防抖。
        if new.hotkeys.enabled != old.hotkeys.enabled {
            self.sync_hotkeys();
        }

        // S6：WebView 设置页（或外部配置）改了「播放来源」策略 / 白名单 / 手选目标时同步给 SMTC 看门线程。
        if new.media_sources != old.media_sources {
            if let Some(worker) = self.worker.as_ref() {
                let _ = worker.set_policy(crate::media_sources::policy_from_config(&new.media_sources));
                if new.media_sources.manual_source.is_none() && old.media_sources.manual_source.is_some() {
                    let _ = worker.select_source(None);
                }
            }
            if new.media_sources.manual_source.is_some() {
                self.reconcile_manual_source();
            }
            self.sync_settings_meta();
        }

        // A-6：字号 / 图标避让改了的，必须重算落位与尺寸。
        // 这两个量都进 `LayoutInput`（字号决定交叉轴带宽、避让决定长边档位），
        // 只改配置不重排的话，界面要等到下一次「图标占用变化」才跟上。
        if new.lyric_cur_epx != old.lyric_cur_epx
            || new.avoid_icons != old.avoid_icons
            || new.lyrics.spacing != old.lyrics.spacing
        {
            self.relayout();
        }
        // 批次 2：频谱配置任一项变化都即时下发给音频线程。样式/高度/颜色只影响
        // 绘制（本函数末尾的 needs_redraw 已足够），**不清空 bars、不重建 GPU**——
        // 这是「样式切换即时生效不闪烁」的关键：切换只换下一帧的绘制函数。
        if new.spectrum != old.spectrum {
            if let Some(audio) = &self.audio {
                audio.apply_config(&new.spectrum);
            }
            if old.spectrum.capture_source != new.spectrum.capture_source {
                let pid = if new.spectrum.capture_source == SpectrumCaptureSource::CurrentMedia {
                    media_pid_for_aumid(&self.snapshot.source_app_id)
                } else {
                    None
                };
                if let Some(audio) = &self.audio {
                    audio.set_media_pid(pid);
                }
            }
        }
        // 柱数变化才需要换静态 bars 的长度；样式/高度/颜色等绝不清空当前电平。
        if spectrum_band_count_changed(&old.spectrum, &new.spectrum) {
            self.bars = Bars::silent(new.spectrum.band_count as usize);
        }
        // 频谱总开关 / 显示/隐藏：禁用或隐藏时立即清空并停下。
        // 底边声波已删除；但封面柔光呼吸仍消费 `bars.levels` 的低频能量，所以
        // 「是否需要音频」由 `spectrum_audio_needed` 统一判定：主频谱开启**或**
        // 封面柔光开启（与 `poll_spectrum` / `spectrum_animating` 同一口径）。
        let old_need_audio = spectrum_audio_needed(&old, old.visible);
        let new_need_audio = spectrum_audio_needed(&new, new.visible);
        if !new_need_audio {
            self.stop_spectrum_now();
        } else if (old_need_audio != new_need_audio || old.visible != new.visible)
            && let Some(audio) = &self.audio
        {
            audio.set_active(new_need_audio && new.visible && !self.spectrum_paused());
        }
        // 批次 5：隐藏时立即收线（隐藏后下一拍 `tick` 不会跑，必须在这里把视觉状态归零）。
        if !new.visible {
            self.cover_hover = 0.0;
            // v2.1 B4 §2.3：隐藏时把在跑过渡 snap 到终值，避免恢复显示时闪半截动画。
            self.cover_press = 0.0;
            self.snap_transitions();
        }
        // 歌词：繁简方向与文本规则
        //
        // 规则改动（繁简方向 / 署名过滤 / 占位过滤）会改变解析结果：
        // 必须**清掉主线程缓存与检索键**，让下一次 `poll_lyrics` 重新取词；
        // worker 的去重键也包含这些设置，规则变了不会命中 `ReuseCached`。
        let rules_changed = new.lyrics.conversion != old.lyrics.conversion
            || new.lyrics.text.filter_credits != old.lyrics.text.filter_credits
            || new.lyrics.text.filter_placeholders != old.lyrics.text.filter_placeholders
            || new.lyrics.sources != old.lyrics.sources
            || new.lyrics.local != old.lyrics.local
            || new.lyrics.bilingual != old.lyrics.bilingual
            || new.lyrics.pipeline_v2 != old.lyrics.pipeline_v2
            || new.lyrics.retry_budget != old.lyrics.retry_budget;
        if new.lyrics.conversion != old.lyrics.conversion
            && let Some(worker) = &self.lyrics
            && let Some(handle) = worker.handle()
        {
            handle.set_conversion(chinese_conversion(new.lyrics.conversion));
        }
        if rules_changed {
            self.lyrics_request_gate.reset();
            self.lyrics_bundle = LyricsBundle::default();
            self.lyric_motion.reset();
            self.needs_redraw = true;
            // 批次 6：旧规则下在途请求的「无歌词」结论不能记到新规则的缓存键上。
            self.pending_no_lyrics_key = None;
        }
        // 假名注音 / 括号隐藏是渲染期规则，改完立刻重绘即可。
        if new.lyrics.text.hide_kana_annotations != old.lyrics.text.hide_kana_annotations
            || new.lyrics.text.hide_bracket_annotations != old.lyrics.text.hide_bracket_annotations
        {
            self.needs_redraw = true;
        }
        if new.lyrics.enabled != old.lyrics.enabled || new.lyrics.offline != old.lyrics.offline {
            // 关掉歌词 / 开离线 ⇒ 立即清空（AC-5.1「不残留」；AC-NF7.4 不许再联网）
            self.lyrics_request_gate.reset();
            self.lyrics_bundle = LyricsBundle::default();
            self.lyric_motion.reset();
            // 批次 6：在途请求的结论不再属于当前状态，丢弃待写键。
            self.pending_no_lyrics_key = None;
            if let Some(worker) = &self.lyrics
                && let Some(handle) = worker.handle()
            {
                handle.set_conversion(chinese_conversion(new.lyrics.conversion));
            }
        }
        // 批次 6：无歌词结果持久缓存开关。
        //
        // 开/关都要让当前曲目在下一轮 `poll_lyrics` 重新判定：关 → 不再读缓存、立刻走网络
        // （也给「想强制重查」留了口子）；开 → 先查缓存（含磁盘上旧条目），命中就不联网。
        // 清掉请求门控与歌词包的理由同规则变化：否则旧 key/在途状态会把重判挡住。
        if new.lyrics.cache_no_lyrics != old.lyrics.cache_no_lyrics {
            self.no_lyrics_cache
                .set_enabled(new.lyrics.cache_no_lyrics, std::time::SystemTime::now());
            self.pending_no_lyrics_key = None;
            self.lyrics_request_gate.reset();
            self.lyrics_bundle = LyricsBundle::default();
            self.lyric_motion.reset();
            self.needs_redraw = true;
        }
        // 主题（v2.1 B4：逻辑目标立即生效；视觉按动效档走 200ms/100ms 颜色交叉过渡）
        if new.theme != old.theme {
            let target = self.theme_for_config();
            self.transition_theme_to(target, Instant::now());
            // 批次 3：原生右键菜单 / 托盘菜单也跟设置里的「配色主题」同步。
            meowody_win::apply_menu_theme(self.theme.dark);
        }
        // 批次 5：磨砂背景开启时检查一次「与任务栏染色工具共存」提示（只提示一次）。
        if new.background.material == BackgroundMaterial::Frosted {
            self.maybe_show_backdrop_coexist_hint();
        }
        // 可见性
        if new.visible != old.visible {
            self.visible = new.visible;
            self.tray.set_visible_checked(self.visible);
            if self.visible {
                self.apply_placement();
            } else {
                let _ = self.host.detach();
            }
        }
        self.needs_redraw = true;

        // 3) 批次 3：防抖写盘交给 `poll_save()`（主循环每拍都会推进），
        //    设置页右上角的保存胶囊据此显示「保存中 → 已自动保存 / 保存失败」。
        self.save_pending = true;
        self.last_save_at = Some(Instant::now());
        self.settings.set_save_state(SaveState::Saving);
    }

    /// 批次 3：推进自动保存状态机。
    ///
    /// - 设置页点了「重试」→ 清掉防抖计时并立刻再写一次；
    /// - 有未落盘的改动且距最后一次改动满 [`crate::config::SAVE_DEBOUNCE`] → 写盘；
    /// - 成功 → `Saved`；失败 → `Failed(原因)`，并保留待写标记，按防抖间隔自动重试
    ///   （失败往往是磁盘瞬时问题；不重试的话界面会一直停在「保存失败」）。
    fn poll_save(&mut self) {
        if self.settings.take_retry_save() {
            self.save_pending = true;
            self.last_save_at = None;
            self.settings.set_save_state(SaveState::Saving);
            self.needs_redraw = true;
        }
        if !self.save_pending {
            return;
        }
        let due = self
            .last_save_at
            .is_none_or(|t| Instant::now().duration_since(t) >= crate::config::SAVE_DEBOUNCE);
        if !due {
            return;
        }
        self.save_pending = false;
        self.last_save_at = Some(Instant::now());
        match self.save_config() {
            Ok(()) => self.settings.set_save_state(SaveState::Saved),
            Err(e) => {
                self.settings.set_save_state(SaveState::Failed(e));
                self.save_pending = true;
            }
        }
        self.needs_redraw = true;
    }

    /// 写盘。成功 `Ok(())`；失败返回可展示给用户的原因（批次 3「保存失败」+ 重试）。
    ///
    /// 失败只记 warn：配置写不下去不该让程序崩，AC 也没要求。
    fn save_config(&self) -> Result<(), String> {
        let cfg = self.settings.config();
        match crate::config::save_to(&self.config_path, &cfg) {
            Ok(_) => {
                tracing::debug!("配置已保存");
                Ok(())
            }
            Err(e) => {
                tracing::warn!("配置保存失败：{e}");
                Err(e.to_string())
            }
        }
    }

    /// 任务栏朝向变了（跨屏迁移、任务栏被挪到另一条边）：按新朝向重排。
    ///
    /// v2 起**没有「方向档位」这个概念**（用户裁决：软件自己识别）。
    /// 所以这里不需要判定「用户想横还是想竖」——只按任务栏真实几何算。
    ///
    /// 只改排布，**不动**快照/时间线/歌词包/频谱柱（AC-6.4 要求封面不重载、
    /// 进度条不归零、歌词当前行不变）。
    fn relayout_for_taskbar(&mut self) {
        let keep = (self.placement.along, self.placement.slot_len);
        // A-6：迁移/朝向变化重算落位也要带配置，否则用户字号/避让被默认值抹掉。
        let cfg = self.settings.config();
        let mut p = compute_placement_with_config(&self.taskbar.geometry, None, None, true, &cfg);
        p.slot_len = keep.1.max(p.host_len_px);
        p.along = keep.0.min(p.tray_client.h.max(p.tray_client.w) - p.slot_len).max(0);
        self.placement = p;
        let (w, h) = target_size(&self.placement);
        self.scene = Scene::new(w, h).with_rotation(self.placement.layout.rotation_deg);
        self.frame = Frame::new(w, h);
        self.hitmap = hitmap_for(&self.placement, w, h);
        self.apply_placement();
        self.sync_settings_meta();
        self.needs_redraw = true;
    }

    /// AC-NF2.3 的验收驱动：按 `MEOWODY_CYCLE_ORIENTATION=<次数>` 反复重建布局。
    ///
    /// # 这条 AC 的对象已经变了（v2，方向档位删除）
    ///
    /// AC-NF2.3 原文是「方向切换 200 次（含自动/强制交替）不崩、不黑屏、不残留旧窗口」。
    /// 方向档位已在 v2 删除（用户裁决：软件自己识别任务栏方向），
    /// 所以「切换档位」这个动作不存在了。
    ///
    /// 但这条 AC 要防的东西还在：**反复重排 + 重建客户区**不许崩、不许黑屏、
    /// 不许残留旧窗口。现在驱动的是同一条真实路径（`relayout_for_taskbar`：
    /// 重算落位 → 重建 Scene/Frame/HitMap → 重新摆位 → 重置 dirty），
    /// 只是不再靠篡改配置来触发。
    ///
    /// 横竖真正的翻转要真机改任务栏位置（本机两条任务栏都是左侧竖排，
    /// 物理上做不到），那条仍如实记为「未验证」，见 §13。
    ///
    /// 没设这个变量时是**零开销**（只读一次环境变量并缓存）。
    fn poll_orientation_cycle(&mut self) {
        /// 每重建一次间隔多少帧（15 帧 ≈ 0.75 秒，给渲染留时间）。
        const FRAMES_PER_REBUILD: u64 = 15;

        static INITED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        static LEFT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        static TOTAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

        INITED.get_or_init(|| {
            let total: u32 = std::env::var("MEOWODY_CYCLE_ORIENTATION")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            TOTAL.store(total, std::sync::atomic::Ordering::Relaxed);
            LEFT.store(total, std::sync::atomic::Ordering::Relaxed);
            if total > 0 {
                tracing::info!(total, "AC-NF2.3 布局重建验收模式已启用");
            }
        });

        let left = LEFT.load(std::sync::atomic::Ordering::Relaxed);
        if left == 0 {
            return;
        }
        if !self.frames.is_multiple_of(FRAMES_PER_REBUILD) {
            return;
        }
        self.relayout_for_taskbar();
        let remaining = left - 1;
        LEFT.store(remaining, std::sync::atomic::Ordering::Relaxed);
        if remaining == 0 {
            let total = TOTAL.load(std::sync::atomic::Ordering::Relaxed);
            tracing::info!(total, "AC-NF2.3 布局重建验收完成，共 {total} 次");
        }
    }

    /// 设置窗口开着时，按 AC-NF1.6 的「可分别关闭」刷新诊断面板。
    ///
    /// `diagnostics.enabled` 关掉后**不再刷新**（面板停留在最后一次内容），
    /// 但「导出诊断」按钮仍然有效——关闭采集不等于关闭导出能力。
    /// 周期取 1 秒：AC-NF1.6 的下限是 500 ms，这里留一倍余量。
    fn poll_diagnostics_panel(&mut self) {
        static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        let native_visible = self.settings_window.as_ref().is_some_and(|w| w.is_visible());
        let web_visible = self
            .web_settings_window
            .as_ref()
            .is_some_and(|w| w.is_alive() && w.is_visible());
        let elapsed = {
            let guard = LAST.lock().unwrap_or_else(|e| e.into_inner());
            guard.map(|t| t.elapsed())
        };
        if !should_refresh_diagnostics(
            native_visible,
            web_visible,
            self.applied_config.diagnostics.enabled,
            elapsed,
        ) {
            return;
        }
        if let Ok(mut guard) = LAST.lock() {
            *guard = Some(Instant::now());
        }
        self.settings.set_diagnostics(self.diagnostics_text());
        if let Some(w) = &self.settings_window {
            w.update_diagnostics();
        }
    }

    /// AC-NF5.1 的验收驱动：`MEOWODY_DUMP_DIAGNOSTICS=<秒>` 时，运行到该秒数导出一次诊断。
    ///
    /// 为什么需要它：托盘菜单与设置窗口按钮都能触发 [`Self::dump_diagnostics`]，
    /// 但两者都是原生 Win32 控件 / muda 全局 channel，**无法从脚本驱动**。
    /// 与其为验收造一个假的自动化接口，不如给出一个与「用户点菜单」完全同路的入口——
    /// 它调的就是同一个 `dump_diagnostics`，没有任何旁路。
    ///
    /// 未设置该变量时零开销（只读一次环境变量并缓存）。
    fn poll_dump_diagnostics(&mut self) {
        static AT_SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

        let at = *AT_SECS.get_or_init(|| {
            std::env::var("MEOWODY_DUMP_DIAGNOSTICS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
        });
        if at == 0 || DONE.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Some(age) = meowody_win::memory::process_age() else {
            return;
        };
        if age.as_secs() < at {
            return;
        }
        DONE.store(true, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(at_secs = at, "AC-NF5.1 诊断导出验收触发");
        self.dump_diagnostics();
    }

    /// AC-NF2.4：检查 GPU 设备是否丢了，按退避重建。
    fn poll_gpu(&mut self) {
        use std::sync::atomic::Ordering;
        let now = Instant::now();
        if self.gpu_lost.swap(false, Ordering::SeqCst) {
            let reason = "wgpu 回调报告设备丢失";
            self.gpu_watch.report_lost(reason, now);
            tracing::warn!(
                count = self.gpu_watch.count(),
                backoff_ms = self.gpu_watch.next_backoff().as_millis() as u64,
                "GPU 设备丢失，等待重建"
            );
            // v2.1 U7：GPU 曾丢失 → 运行期重算动效档（降 Reduced）。
            self.gpu_ever_lost = true;
            self.refresh_motion_tier(false, true);
            // 设备已经没了，本帧不能再提交；下一轮按退避重建。
            self.needs_redraw = true;
            return;
        }
        if !self.gpu_watch.state().is_lost() {
            // 稳定满 STABLE_RESET 后把丢失计数归零（不归零会一直停在短退避档）。
            let _ = self.gpu_watch.settle(now);
            return;
        }
        if !self.gpu_watch.should_rebuild(now) {
            return;
        }
        tracing::info!(attempt = self.gpu_watch.rebuilds() + 1, "开始重建 GPU 设备（AC-NF2.4）");
        match GpuContext::new() {
            Ok(gpu) => {
                self.gpu = gpu;
                // 批次 5：烘焙像素还在，但新设备的纹理没了 —— 下一拍重传背景。
                self.backdrop_cache.forget_upload();
                // 批次 6：封面有同样的簿记（cover_key 去重）—— 不清就会以为「同 key 已上传」，
                // 新设备永远收不到图，封面位置画成白块，直到下次换歌才自愈。
                self.forget_cover_upload();
                // 立刻重传当前快照：`poll_gpu` 之后同一轮就可能 `tick()` 出帧，
                // 不能等下一轮主循环的 `sync_cover` —— 否则那一帧 `cover_key == 0`
                // 会拿 1×1 白纹理配占位色画出一个错色方块。
                self.sync_cover();
                self.gpu.watch_device_lost(self.gpu_lost.clone());
                self.gpu_watch.report_healed(now);
                // v2.1 U7：重建后重算动效档（gpu_ever_lost 仍为真 → 维持 Reduced）。
                self.refresh_motion_tier(true, self.gpu_ever_lost);
                // 渲染目标尺寸可能变了（重建前的那一帧状态不可信），强制下一帧重画。
                self.needs_redraw = true;
                tracing::info!(adapter = self.gpu.adapter_name(), "GPU 设备已重建");
            }
            Err(e) => {
                let msg = crate::device_watch::sanitize_reason(&e.to_string());
                self.gpu_ever_lost = true;
                self.gpu_watch.report_lost(&msg, now);
                self.refresh_motion_tier(false, true);
                tracing::warn!(
                    count = self.gpu_watch.count(),
                    backoff_ms = self.gpu_watch.next_backoff().as_millis() as u64,
                    reason = %msg,
                    "GPU 重建失败，继续退避"
                );
            }
        }
    }

    /// 工作集修剪（AC-NF1.3）。
    ///
    /// # 这道工序在解决什么问题
    ///
    /// 本机实测：进程工作集 232 MB 里 **206 MB 是显卡驱动的文件映射**
    /// （`nvgpucomp64.dll` 110.3 MB + `nvwgf2umx.dll` 88.6 MB + `nvppex.dll` 7.2 MB）。
    /// 我们自己的代码加起来不到 1 MB。AC-NF1.3 的 90 MB 预算**光驱动就超了**，
    /// 且只要用 wgpu + DX12 就避不开。
    ///
    /// `EmptyWorkingSet` 把这些页移到备用列表：页仍在物理内存里，
    /// 工作集数字降到 1~2 MB；系统内存紧张时它们最先被丢弃，
    /// 代价是下次触碰时的**软缺页**（从 RAM 恢复，不读盘）。
    ///
    /// # 为什么不是每帧都裁
    ///
    /// 每次裁剪后，下一次触碰被换出的页都要付一次软缺页。60 fps 下每帧都裁
    /// 等于每帧都缺页。所以有三重闸门：
    ///
    /// 1. **间隔**：最多每 [`meowody_win::memory::TRIM_INTERVAL`]（5 秒）裁一次
    ///    （同时满足 AC-NF1.6 的 ≥500 ms 下限）；
    /// 2. **阈值**：工作集本来就低于 [`meowody_win::memory::TRIM_THRESHOLD_BYTES`]
    ///    （80 MiB）时**一次系统调用都不发**；
    /// 3. **不打断首帧**：`last_trim` 初值是 `None`，第一次裁剪发生在启动 5 秒后，
    ///    AC-NF4.3 的 400 ms 首帧预算不受影响。
    ///
    /// 无会话、隐藏、正在播放——**都不影响**是否裁剪：驱动的那 206 MB
    /// 跟有没有媒体无关，一直挂着。
    fn maybe_trim_working_set(&mut self) {
        let now = Instant::now();
        let due = self
            .last_trim
            .is_none_or(|t| now.duration_since(t) >= meowody_win::memory::TRIM_INTERVAL);
        if !due {
            return;
        }
        self.last_trim = Some(now);

        // 阈值判断在 `trim_if_above` 内部：低于阈值时它直接返回 None，
        // 连 EmptyWorkingSet 都不调。这样「静止时 CPU ≈ 0」不会被这道工序破坏。
        let Some((before, after)) = meowody_win::memory::trim_if_above(meowody_win::memory::TRIM_THRESHOLD_BYTES)
        else {
            return;
        };
        self.last_trim_report = Some((before, after));
        tracing::debug!(
            before_mb = %meowody_win::memory::mib_string(before),
            after_mb = %meowody_win::memory::mib_string(after),
            "工作集已修剪（AC-NF1.3）"
        );
    }

    /// 下一次醒来的间隔。
    ///
    /// - 忙（要画 / 播放中 / 频谱在动）⇒ 20 Hz（50 ms）——
    ///   AC-4.5 明确不许降到 10 Hz，所以这就是下限；
    /// - 静止且暂停 ⇒ 500 ms（AC-NF1.6 要求所有周期任务 ≥500 ms，
    ///   这一档正好满足；媒体轮询本身是 50 ms，但它只在有会话时才需要精度）。
    ///
    /// 「静止且暂停」= 无 SMTC 会话，或有会话但已暂停且频谱已衰减归零（复位态）。
    /// 暂停刚开始、柱还在往零落时不算静止（20 Hz 出帧），落完才回 500 ms。
    fn next_wake_interval(&self) -> Duration {
        if self.busy() {
            self.frame_clock.frame_interval()
        } else {
            IDLE_POLL_INTERVAL
        }
    }

    /// v2.1 §2.3：统一的出帧 busy 谓词（run / menu_pump / next_wake_interval 共用）。
    ///
    /// 隐藏时只有 `needs_redraw` / `save_pending` 能保活（清脏后即 idle）；
    /// `timeline.playing` 等视觉项只在可见时驱动（不再让隐藏媒体条 20 Hz 空转）。
    fn busy(&self) -> bool {
        let visual = self.spectrum_animating()
            || self.scrim_animating()
            || self.lyric_motion.animating()
            || self.hover_time.busy()
            || self.backdrop_animating()
            || self.theme_fade.is_some()
            || self.style_animating();
        busy_now(
            self.visible,
            self.needs_redraw,
            self.timeline.playing,
            visual,
            self.tone_pending,
            self.save_pending,
        )
    }

    /// 兜底的 sleep 轮询循环（只在可等待定时器创建失败时用）。
    fn run_polling(&mut self) -> Result<(), SessionError> {
        // 批次 5：启动即检查是否与其它任务栏染色工具共存（只提示一次）。
        self.maybe_show_backdrop_coexist_hint();
        loop {
            self.wake_count = self.wake_count.wrapping_add(1);
            // 批次 6：兜底轮询路径同样先看外部退出请求（`--exit` / 系统会话结束 / `WM_CLOSE`）。
            if self.poll_exit_request() {
                break;
            }
            self.pump_messages();
            // 批次 6：消息泵期间刚收到的退出请求。
            if self.poll_exit_request() {
                break;
            }
            // 批次 6：兜底轮询路径同样要执行全局快捷键触发的动作。
            self.poll_hotkeys();
            while let Some(action) = self.tray.try_recv().or_else(|| self.tray.poll_tray_event()) {
                if self.handle_tray_action(action) == Some(true) {
                    // 批次 6：托盘「退出」→ 登记 + 统一收尾（与 `run()` 里的路径一致）。
                    self.exit_state.request(meowody_win::exit_request::ExitSource::Tray);
                    self.shutdown();
                    return Ok(());
                }
            }
            // 与 `run()` 共享同一轮工作体（恢复 / 诊断 / 方向轮换 / busy 节流均不再漂移）。
            self.step();
            std::thread::sleep(self.next_wake_interval().min(Duration::from_millis(50)));
        }
        // 批次 6：外部退出请求跳出循环后的统一收尾。
        self.shutdown();
        Ok(())
    }

    /// 泵一轮 Win32 消息（退出由 `poll_exit_request` 统一登记，这里不返回退出信号）。
    ///
    /// 广播（`TaskbarCreated` / `WM_DISPLAYCHANGE` / `WM_SETTINGCHANGE`）不在
    /// 这里判定：它们由独立的顶层窗口 [`BroadcastSink`] 接收并写成原子量，
    /// 会话层在 [`Self::apply_recovery`] 里统一取走。原因见 `meowody_win::broadcast`
    /// 的模块文档——host 是任务栏的**子窗口**，根本收不到广播。
    fn pump_messages(&self) {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_HOTKEY,
        };
        let mut msg = MSG::default();
        // SAFETY: 标准消息泵。
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                // 批次 6：全局快捷键是**线程热键**（`RegisterHotKey(None, ...)`），它的
                // `WM_HOTKEY` 是 post 到本线程队列的线程消息（`MSG.hwnd == NULL`）；
                // `DispatchMessageW` 对它什么都不做，所以必须在这里按 `wParam`（热键 id）
                // 截获并交给 `hotkeys` 入队，随后 `poll_hotkeys()` 执行动作。
                // 只认 `hwnd == NULL`：别的模块用窗口注册的热键照常走分发。
                if msg.message == WM_HOTKEY && msg.hwnd.0.is_null() && self.hotkeys.on_hotkey_message(msg.wParam.0) {
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// 取走系统广播并按 [`crate::recovery::decide`] 的结论执行（AC-7.1 ~ AC-7.6）。
    ///
    /// 这是 M8 的核心。每次进入都**重新查询真实状态**（不做假设），
    /// 因为 Explorer 重启、拔插显示器、改 DPI 三件事在系统看来都是
    /// 「窗口没了 / 换了」，唯一可靠的判据是**当场再查一遍**。
    fn apply_recovery(&mut self) -> crate::recovery::Plan {
        let broadcasts: Broadcasts = self.sink.take();
        // 批次 11：Explorer 重启（TaskbarCreated）后 `tray-icon` 内建重加托盘图标；
        // 这里幂等同步一次「显示媒体条」勾选态，确保重建后与媒体条可见性一致。
        if broadcasts.taskbar_created {
            self.tray.set_visible_checked(self.visible);
        }
        if !broadcasts.is_empty() {
            tracing::info!(events = %broadcasts.summary(), "收到系统广播");
        }
        // 批次 5：主题 / 壁纸相关设置变化 ⇒ 进入 180 ms 迟滞窗口（不直接翻明暗）。
        if broadcasts.theme_change || broadcasts.setting_change {
            self.tone_pending = true;
        }
        // v2.1 U7：WM_SETTINGCHANGE 时运行期重算动效档 / 高对比 / 减少透明。
        if broadcasts.setting_change {
            self.refresh_motion_tier(true, self.gpu_ever_lost);
        }

        // 当前持有的身份。
        //
        // **不能只看簿记**：`self.attached` 记的是「上次 attach 成功时嵌在哪」，
        // 窗口之后完全可能被系统脱离父窗口（Explorer 重启、任务栏自重建、
        // detach 中途失败）。那时簿记说「嵌着」而现实是「浮在桌面上」，
        // `decide` 会一直判 Nothing、永不重试 —— 用户看到的就是
        // 「播放器跑到任务栏下面去了」且一直不回来。
        // 所以这里也用 `is_embedded()` 兜一次底，让恢复状态机自己发现。
        let attached = if self.visible && self.host.is_embedded() {
            self.attached.clone()
        } else {
            crate::recovery::Attached::none()
        };

        // 这一轮真实状态：先找**当前该嵌的**任务栏，再问它的几何与身份。
        // AC-MD2.1/MD2.4：按 DeviceID 优先回到上次那块屏，而不是「看见主栏就上」。
        // 两块屏同分辨率同 DPI 时，除了 DeviceID 没有任何字段能区分它们。
        let all = find_all();
        let now_tb = meowody_win::recovery_choice::choose(
            &all,
            self.target_device.as_deref(),
            meowody_win::taskbar::device_id_of_taskbar,
        )
        .copied();
        let chosen_now = now_tb
            .map(|tb| crate::recovery::Attached::of(&tb, &tb.geometry, meowody_win::taskbar::device_id_of(tb.hwnd)));
        // 批次 12 二修（21:20 真机）：判据**不看广播类型**，只看「这一轮 find_all 里有没有当前任务栏」。
        // 合并广播 `events=DisplayChange+SettingChange` 到达时 `needs_rebuild()` 为真，旧判据
        // `!force_rebuild` 失守 → 仍被重建到候选里唯一的副栏（日志
        // `恢复：重建 host before="hwnd=0x2509ec 48x1440@96" after="hwnd=0xf06e6 72x1600@144"`）。
        // 但那一刻主栏客户区照样是瞬时 0：`find_all()` 里 `Shell_TrayWnd` 被 `query()` 跳过，
        // `attached_queried == false` 才是「几何还没查得到」的硬判据。
        let current_alive = self.taskbar.alive();
        let attached_queried = all.iter().any(|tb| tb.hwnd.0 as isize == attached.hwnd);
        let gap = crate::recovery::transient_gap(&attached, current_alive, attached_queried, chosen_now.as_ref());
        if gap {
            tracing::info!(
                events = %broadcasts.summary(),
                force_rebuild = broadcasts.needs_rebuild(),
                "恢复：当前任务栏几何瞬时不可得，本轮不换栏（等下一次广播/轮询）"
            );
        }
        let now = crate::recovery::effective_now(&attached, current_alive, attached_queried, chosen_now);

        let mut input = crate::recovery::RecoveryInput {
            visible: self.visible,
            taskbar_alive: self.taskbar.alive() && now_tb.is_some(),
            force_rebuild: broadcasts.needs_rebuild(),
            force_relayout: broadcasts.needs_relayout(),
        };
        if gap {
            // 二修：缺口这一轮**必须**把 force_rebuild 按掉 —— `decide` 第 3 条无条件按它判 Rebuild，
            // 而 `rebuild_host(now_tb)` 拿的是 `now_tb`（候选里只剩的那条副栏）→ 照样换栏。
            // 改记一次 Relayout：等轮询（RECOVERY_INTERVAL）或下一次广播带来完整几何再重建。
            input.force_rebuild = false;
            input.force_relayout = true;
            input.taskbar_alive = true;
        }
        let plan = crate::recovery::decide(input, &attached, &now);

        // 只在计划变化时记日志：这条路径每帧都会跑，不能 20 Hz 刷屏。
        if plan != self.last_plan {
            match plan {
                crate::recovery::Plan::Nothing | crate::recovery::Plan::Hidden => {
                    tracing::debug!(plan = plan.name(), "恢复检查")
                }
                crate::recovery::Plan::Relayout => {
                    tracing::info!(plan = plan.name(), "恢复：按新几何/DPI 重排")
                }
                crate::recovery::Plan::Rebuild => {
                    tracing::info!(
                        plan = plan.name(),
                        before = format!(
                            "hwnd=0x{:x} {}x{}@{}",
                            attached.hwnd, attached.client.0, attached.client.1, attached.dpi
                        ),
                        after = format!("hwnd=0x{:x} {}x{}@{}", now.hwnd, now.client.0, now.client.1, now.dpi),
                        "恢复：重建 host"
                    )
                }
            }
            self.last_plan = plan;
        }

        match plan {
            crate::recovery::Plan::Nothing | crate::recovery::Plan::Hidden => {}
            crate::recovery::Plan::Relayout => {
                self.needs_redraw = true;
            }
            crate::recovery::Plan::Rebuild => {
                self.rebuild_host(now_tb);
            }
        }
        plan
    }

    /// 重建：detach 旧的 → 重新发现 → attach → 重设 surface/frame/布局。
    ///
    /// AC-7.4「UI 线程不阻塞超过 200 ms」在这里由**不做任何等待**保证：
    /// 全程只有若干次瞬时 Win32 调用，没有轮询、没有 sleep。
    /// AC-7.5 的消失时长就是这一段的时间，必须给实测数字。
    fn rebuild_host(&mut self, now_tb: Option<Taskbar>) {
        // AC-7.5「host 消失时长 ≤500ms，必须给实测数字」的取证点：
        // 这段代码从进入（窗口已被销毁/即将 detach）到重新 attach + 摆位完成，
        // 正好就是 host 不可见的时长。记录它，不要靠估。
        let started = Instant::now();
        let Some(tb) = now_tb else {
            // 一条任务栏都没有（Explorer 还没起来）：保持现状，等下一次广播。
            tracing::warn!("重建时找不到任何任务栏，等待下一次广播");
            return;
        };

        // AC-7.1 的核心陷阱：host 是任务栏的**子窗口**，Explorer 退出时
        // 系统会连带销毁它。句柄还攥在手里，但窗口早就没了，
        // 此后任何 `SetParent` 都失败。必须先查、必要时重建窗口本身。
        //
        // 2026-12-25（批 12 真机缺陷）：**跨 DPI 的 host 窗口即使还活着也要换新窗口**。
        // 实测：系统缩放 100%→150% 后，旧窗口 detach→attach 一切正常（可见、置顶、
        // 非 cloaked、ULW 返回成功），但屏幕上一个像素都不显示；同 DPI 下新进程
        // 新建的同参数窗口显示正常。故 Rebuild 无条件走「销毁旧窗口 → 建新窗口」。
        if self.host.is_alive() {
            let _ = self.host.detach();
        }
        match self.host.recreate() {
            Ok(()) => {}
            Err(e) => {
                tracing::warn!("重建 host 窗口失败（{e}），下一轮重试");
                self.attached = crate::recovery::Attached::none();
                return;
            }
        }
        // 无论 attach 成功与否，都要把「我以为嵌在哪」更新成现实，
        // 否则 `decide` 会一直判 Nothing 而永不重试。
        match self.host.attach(tb.hwnd) {
            Ok(()) => {}
            Err(e) => {
                tracing::warn!("重建时 attach 失败（{e}），下一轮重试");
                self.attached = crate::recovery::Attached::none();
                return;
            }
        }

        self.taskbar = tb;
        // A-6：重建也要按配置里的字号/避让算——否则 Explorer 重启或显示器拔插
        // 会把用户改过的设置抹回默认值。方向仍按任务栏真实几何（v2 无方向档位）。
        // M-14：改走 `relayout()` —— 它带 `occupied_start`（图标避让）与
        // `lyrics_wanted()`（视频类 146 Epx）。原先的
        // `compute_placement_with_config(…, None, None, true, …)` 丢掉这两者，
        // 且注释承诺的「稍后由 relayout 纠正」不会发生（占用快照没变就不触发）。
        self.relayout();
        self.attached = crate::recovery::Attached::of(&tb, &tb.geometry, meowody_win::taskbar::device_id_of(tb.hwnd));
        // AC-7.6：重建后状态一致。会话层持有的那些字段（snapshot / timeline /
        // lyrics_bundle / bars）**一个都没动**，它们不依赖窗口，天然保持。
        // 每次重建都记一行「实际采用的几何」：`恢复：重建 host` 只在计划**变化**时打，
        // 而 DPI 切换瞬间任务栏窗口的尺寸与 `GetDpiForWindow` 会先后更新（实测可差一拍），
        // 紧跟其后的第二次重建不会再打计划行 —— 这一行补上每次重建落到的新几何/新 DPI。
        tracing::info!(
            client = format!("{}x{}@{}", tb.geometry.client.w, tb.geometry.client.h, tb.geometry.dpi),
            host = format_args!("0x{:x}", self.host.hwnd().0 as usize),
            "重建 host：按新几何重排完成"
        );

        let elapsed = started.elapsed();
        self.last_rebuild_ms = Some(elapsed.as_millis() as u64);
        tracing::info!(
            elapsed_ms = elapsed.as_millis() as u64,
            budget_ms = 500,
            within_budget = elapsed.as_millis() < 500,
            "AC-7.5 host 不可见时长（重建耗时）"
        );
    }

    /// AC-NF5.1 要求诊断里带「重建耗时」。`None` 表示本次运行还没重建过。
    ///
    /// 报最近一次而不是累计平均：用户感知的是「刚才那次卡了多久」，
    /// 累计平均会把一次 800 ms 摊薄成 3 ms，反而掩盖问题。
    fn last_rebuild_summary(&self) -> String {
        match self.last_rebuild_ms {
            Some(ms) => format!("{ms} ms"),
            None => "尚未重建".to_owned(),
        }
    }

    /// 按节流**发起**一次图标占用探测，取回已完成的结果，变了才重算落位（v0.4 §3.9）。
    ///
    /// # 为什么不等待
    ///
    /// 真机实测一次 UIA 全量扫描要 **44–61 秒**（不是文档里写的 211 ms）。
    /// 旧实现在这里 `join()` 探测线程，主循环被一起卡死 —— 实测 103 秒只出 10 帧
    /// （≈0.1 fps，设计目标 20 Hz）。现在改成「发请求 + 取已有结果」，**绝不等待**：
    /// UIA 再慢也只影响避让何时更新，不影响帧率。
    ///
    /// # 顺序
    ///
    /// 先 `poll` 再 `request`：先把手头已经完成的结果吃掉，再决定要不要发新的。
    /// 反过来会让刚发出去的请求在本轮拿不到结果时白占单飞槽位。
    ///
    /// # 变了才重算落位
    ///
    /// 重算落位会重建 `Scene`、`Frame`、`HitMap`，还要 `present` 一次 ——
    /// 每帧都做等于自我否定「只在变化时动」。所以只有上沿真的变了才走那一条。
    fn poll_occupancy(&mut self) {
        // A-6 图标避让关掉时，占用探测的结果**不会改变任何布局**
        // （`compute_placement_for` 里 `if !avoid_icons { available = tray_len }`
        // 已经把锚点与占用一起忽略了）。所以这里直接短路：
        // 既省掉每轮的探测投递，也避免「占用变了 → 重排 → 多画一帧」的无谓开销。
        //
        // 用户重新打开避让时不必在这里补探测：设置变更走 `relayout`，
        // 下一轮 `poll_occupancy` 恢复投递，首个样本到达后会再重排一次。
        if !self.settings.config().avoid_icons {
            return;
        }
        // 1) 取**已经完成**的结果（通道空就跳过，不等）。
        if let Some(sample) = self.probe.poll(&self.taskbar) {
            // `FailureTracker` 负责「失败沿用旧值 / 第三次降级」—— 约束 3 的唯一落点。
            let occupied = self.occupancy.observe(sample);
            let start = occupied.map(|o| o.start);

            if start != self.occupied_start {
                tracing::info!(
                    from = ?self.occupied_start,
                    to = ?start,
                    fail_streak = self.occupancy.consecutive_failures(),
                    "图标占用变化，重算落位"
                );
                self.occupied_start = start;
                self.relayout();
            }
        }

        // 2) 到期且无在飞请求就发一次（单飞由 `ProbeGate` 保证）。
        let due = probe_due(self.last_occupancy_probe, Instant::now());
        if self.probe.request(&self.taskbar, due) {
            self.last_occupancy_probe = Some(Instant::now());
        }
    }

    /// 按当前 `occupied_start` 重算落位并重建场景/帧/命中表。
    ///
    /// 抽出来是因为有两个触发点（图标占用变化、任务栏重建），
    /// 它们要做的事完全一样 —— 复制一遍必然分叉。
    fn relayout(&mut self) {
        // **先重算 placement**（它依赖 `occupied_start`），再据它重建尺寸。
        // 顺序反了会「尺寸按旧档位、命中表按新档位」—— 表现为点封面点到空气。
        let lyrics_visible = self.lyrics_wanted();
        let cfg = self.settings.config();
        let lyric_epx = (i32::from(cfg.lyric_cur_epx), i32::from(cfg.lyric_next_epx()));
        let avoid_icons = cfg.avoid_icons;
        self.placement = compute_placement_for_with_spacing(
            &self.taskbar.geometry,
            None,
            self.occupied_start,
            lyrics_visible,
            lyric_epx,
            avoid_icons,
            cfg.lyrics.spacing,
        );
        let (w, h) = target_size(&self.placement);
        self.scene = Scene::new(w, h).with_rotation(self.placement.layout.rotation_deg);
        self.frame.ensure_size(w, h);
        self.apply_placement();
        self.sync_settings_meta();
        self.needs_redraw = true;
    }

    /// 当前应用**要不要歌词区**。
    ///
    /// 音乐类（网易云 / QQ / Apple Music / 酷狗）要；**视频类（抖音 / B站）不要** ——
    /// 它们没有歌词、没有进度条，只要「暂停 + 频谱」（用户 2026-12-10 裁决）。
    ///
    /// 判定用 `meowody_lyrics::sources::LyricSource::lookup_policy`，与
    /// 「该不该去查歌词」是**同一个**判据 —— 两件事必须一致，否则会出现
    /// 「不查歌词但留了一块空白歌词区」或「查了歌词但没地方画」。
    ///
    /// 无会话时（`source_app_id` 为空）按音乐类处理：那是启动最初几帧，
    /// 保持默认 480 而不是先缩到 146 再弹回去。
    fn lyrics_wanted(&self) -> bool {
        lyrics_wanted_for(self.snapshot.has_session, &self.snapshot.source_app_id)
    }

    fn ensure_taskbar(&mut self) -> bool {
        if !self.taskbar.alive() {
            // Explorer 重启/停摆：不在每次 tick（可能 20 Hz）里全量 find_all；
            // 主循环的 `apply_recovery` 每 RECOVERY_INTERVAL 或 TaskbarCreated 广播重试。
            return false;
        }
        let (w, h) = self.taskbar.client_size();
        if w > 0 && h > 0 && w == self.placement.tray_client.w && h == self.placement.tray_client.h {
            return true;
        }
        // 任务栏尺寸变了：重新发现，同样按 DeviceID 优先。
        let all = find_all();
        let Some(tb) = meowody_win::recovery_choice::choose(
            &all,
            self.target_device.as_deref(),
            meowody_win::taskbar::device_id_of_taskbar,
        )
        .copied() else {
            return false;
        };
        let _ = self.host.detach();
        if self.host.attach(tb.hwnd).is_err() {
            return false;
        }
        self.taskbar = tb;
        // 同上：任务栏换了（跨屏迁移）也仍按真实几何算横竖；字号/避让带配置。
        // M-14：同 `rebuild_host` —— 走 `relayout()` 带上图标避让与歌词可见性，
        // 否则跨屏迁移后媒体条按全长覆盖托盘图标。
        self.relayout();
        true
    }

    /// 把当前 placement 落实到窗口。
    ///
    /// # 每次摆位前都重新确认「真的嵌在任务栏里」
    ///
    /// 用户看到的「播放器跑到任务栏下面去了」就是这里缺了这一步：窗口被系统
    /// 脱离父窗口后变成 `WS_POPUP | WS_VISIBLE` 的顶层窗口，停在屏幕 (0,0)，
    /// 被最顶层的任务栏整个盖住——看起来就像「跑到任务栏下面」。
    /// `attached_to` 这个簿记字段看不出来，只有 `IsChild` 知道真相。
    fn apply_placement(&mut self) {
        if !self.visible {
            return;
        }
        if !self.host.is_embedded() && self.host.attach(self.taskbar.hwnd).is_err() {
            // 任务栏本身可能也没了；下一轮 `ensure_taskbar` 会重找。
            tracing::warn!("摆位前发现 host 未嵌在任务栏里，重新内嵌失败，本轮跳过");
            return;
        }
        let p = &self.placement;
        let _ = self.host.place_in_tray_sized(
            0,
            p.along,
            if p.tray_client.w < p.tray_client.h {
                p.tray_client.w
            } else {
                p.slot_len
            },
            if p.tray_client.w < p.tray_client.h {
                p.slot_len
            } else {
                p.tray_client.h
            },
        );
    }

    /// 拉一次媒体快照，并推进时间线（20 Hz）。
    ///
    /// 快照没变也要跑：`TimelineResolver` 需要持续的 tick 才能让「播放中」的
    /// 位置平滑前进（AC-3.4）。`needs_redraw` 只在**内容可能变了**的时候置位。
    fn poll_media(&mut self) {
        let tick = clock::now();

        // 1) 取新快照。取不到（线程没起 / 超时）就沿用旧快照，界面保持上一帧。
        if let Some(worker) = &self.worker
            && let Some(snap) = worker.snapshot()
            && snap != self.snapshot
        {
            tracing::debug!(
                event = "MOW-MEDIA-100",
                result = if snap.has_session { "changed" } else { "empty" },
                title = %snap.title,
                artist = %snap.artist,
                state = ?snap.state,
                has_session = snap.has_session,
                "媒体快照变化"
            );
            // v2.2 P2-8：记下「当前 SMTC 曲目（标题+歌手）是什么时候出现的」——
            // elog 的 songId 只有不比它早太多时才可信，否则就是上一段会话的残留。
            let track_key = (snap.title.trim().to_lowercase(), snap.artist.trim().to_lowercase());
            if self.smtc_track_seen_key.as_ref() != Some(&track_key) {
                self.smtc_track_seen_key = Some(track_key);
                self.smtc_track_seen_uptime_ms = Some(now_uptime_ms());
            }
            // 换应用（音乐 ⇄ 视频）会改「要不要歌词区」，进而改 host 长度 ——
            // 必须重排，否则视频类应用会带着 480 的 host 跑（频谱后面留一大块空白）。
            let lyrics_before = self.lyrics_wanted();
            let source_before = self.snapshot.source_app_id.clone();
            self.snapshot = snap;
            self.reconcile_manual_source();
            self.sync_settings_meta();
            self.needs_redraw = true;
            // 批次 2 实验采集源：当前媒体应用换了（AUMID 变）就重解析对应 PID，
            // 音频线程看到 PID 变化会重建进程环回；解析不到则自动回落当前设备。
            if self.snapshot.source_app_id != source_before {
                self.configure_audio_from_config();
            }
            if self.lyrics_wanted() != lyrics_before {
                tracing::info!(
                    aumid = %self.snapshot.source_app_id,
                    lyrics_visible = !lyrics_before,
                    "应用类型变化（音乐 ⇄ 视频），重排 host"
                );
                self.relayout();
            }
        }

        // 2b) 曲目身份记账：`elog` 的 songId 变了就是真切歌。
        //
        // 这里只做记账（供歌词归属判定用），**不再驱动封面等待**：封面归属
        // 由 `meowody-media` 的 `thumb_verdict` 在读到缩略图的那一刻判定。
        let current_song_id = self.elog_song_id();
        if current_song_id != self.last_song_id {
            if self.last_song_id.is_some() || current_song_id.is_some() {
                tracing::debug!(from = ?self.last_song_id, to = ?current_song_id, "检测到切歌（songId 变化）");
            }
            self.last_song_id = current_song_id;
        }

        // 3) 解析时间线（可能因播放推进而变化 → 需要重绘）。
        //
        // **优先用网易云的 elog 位置**：SMTC 对它恒报 0，只有日志里有真位置。
        // 别的播放器（或 elog 不可用）自动退回通用路径，行为不变。
        let elog_snapshot = self.elog_state();
        let elog_pair = match (&elog_snapshot, self.elog.is_some()) {
            (Some(st), true) => Some((st, now_uptime_ms())),
            _ => None,
        };
        let resolved = self.resolver.resolve_with_elog(&self.snapshot, tick, elog_pair);

        // 网易云不报 `EndTime`（恒 0）。总时长优先级：
        // 1. SMTC 非零值（`resolve_with_elog` 已保留）；
        // 2. elog `playOneTrackInPlayingList` / `checkPlayPrivilege` 里与当前
        //    songId 对应的 `track.duration`（不依赖歌词是否已拿到）；
        // 3. 歌词检索带回的 `LyricsBundle::duration_ms`（按 songId 或匹配候选查回）。
        // 拿到它就把「已播时长条」升级成**真正的完整进度条**，位置按总长 clamp。
        let resolved = match resolved.duration.is_zero() {
            false => resolved,
            true => {
                let is_netease = self.snapshot.source_app_id.to_ascii_lowercase().contains("cloudmusic");
                let elog_ms = if is_netease {
                    elog_snapshot
                        .as_ref()
                        .and_then(|st| st.current_track_duration())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0)
                } else {
                    0
                };
                let ms = if elog_ms != 0 {
                    elog_ms
                } else {
                    self.lyrics_bundle.duration_ms
                };
                if ms == 0 {
                    resolved
                } else {
                    ResolvedTimeline {
                        duration: Duration::from_millis(ms),
                        position: resolved.position.min(Duration::from_millis(ms)),
                        ..resolved
                    }
                }
            }
        };
        if resolved != self.timeline {
            self.timeline = resolved;
            // 播放中每帧都要推进；暂停时只要位置不变就不必重绘。
            self.needs_redraw = true;
        }
    }

    /// 把快照里的封面同步到 GPU 纹理（AC-1.*，M9 补完）。
    ///
    /// # 为什么需要"同步"而不是每帧上传
    ///
    /// `poll_media` 是 20 Hz 跑的，但封面只在**换歌**时才变。
    /// 96×96×4 = 36 KB 一张，20 Hz 重传就是 700 KB/s 的纯浪费
    /// （还会让 `create_texture` 每秒走 20 次驱动分配）。
    ///
    /// 所以这里算一个**指纹**：宽、高、字节数，加首尾与中间各 64 字节的
    /// 滚动哈希。与 `cover_key` 相同就完全不碰 GPU。
    ///
    /// 为什么不用 `Artwork: PartialEq` 做 `!=` 比较：那要**逐字节比 36 KB**，
    /// 20 Hz 下是 720 KB/s 的 CPU 内存带宽，不如 64 字节采样 + 长度。
    /// 采样会不会漏掉"只有中间一像素变化"？会 —— 但封面是解码出来的位图，
    /// 不存在"同一首歌同一张封面只差一个像素"的情况；换歌必然换整张。
    /// 封面在屏幕上的 Px 边长（正方形，取长短边里较小的那个）。
    ///
    /// 竖排时 `l.cover` 是 48 宽 × 48 高，横排时也是正方形，
    /// 但两种朝向的宽高顺序不同（旋转后的坐标系），所以取 `min` 而不是固定取 w。
    fn artwork_edge_px(&self) -> u32 {
        let cover = self.placement.layout.cover;
        (cover.w.min(cover.h).max(1)) as u32
    }

    fn sync_cover(&mut self) {
        // 封面归属由 `meowody-media` 的 `thumb_verdict` 判定（那里才拿得到
        // 原始字节、专辑名、以及「这张图是不是上一张」的比较对象）。
        // 这里**不再重复等待**：曾经的 `cover_switch_state` 会拿「已上屏的封面」
        // 当「上一首的封面」去比对，而 SMTC 换图比 elog 的 songId 事件早
        // 120~180 ms，于是 `new_fp == before_fp` 恒成立，每首歌都空等满 3 秒
        // （实测 3.004~3.013 s，四次切歌全是）。那是纯延迟，没有任何保护价值。

        // **视频类应用（抖音 / B站）走应用图标**（用户 2026-12-10 裁决）：
        // 它们没有 SMTC 缩略图，常规路径只会显示占位音符；用户要的是应用自己的 logo。
        // 提取失败（进程名命不中 / 无图标资源）时**退回占位图**，不猜路径。
        if self.is_video_app() && self.sync_app_icon() {
            return;
        }

        let artwork = self.snapshot.artwork.as_ref().filter(|a| !a.is_empty());
        let Some(art) = artwork else {
            // 没有封面（或封面被清空）⇒ 占位符（AC-1.4：不出现空白方块）。
            self.show_cover_placeholder();
            return;
        };
        if !art.is_consistent() {
            // 解码器给的数据自相矛盾（长度对不上宽高）：宁可不显示，
            // 也不能把越界指针交给 `write_texture`。
            tracing::warn!(
                width = art.width,
                height = art.height,
                len = art.rgba.len(),
                "封面字节数与宽高不一致，跳过上传"
            );
            return;
        }
        let key = artwork_fingerprint(art);
        // `art` 借用自 `self.snapshot`，而 `commit_cover` 要 `&mut self`；
        // 先把整张封面拷出来，结束借用再提交。
        let art_owned = art.clone();
        self.commit_cover(&art_owned, key);
        tracing::debug!(
            width = art_owned.width,
            height = art_owned.height,
            "封面已提交（必要时交叉淡入）"
        );
    }

    /// 当前会话是不是视频类应用（抖音 / B站）。
    ///
    /// 与 [`Self::lyrics_wanted`] 用**同一个**判据（`lookup_policy`），
    /// 避免「不查歌词但显示占位音符」这种两边口径不一致。
    fn is_video_app(&self) -> bool {
        self.snapshot.has_session
            && meowody_lyrics::sources::LyricSource::lookup_policy(&self.snapshot.source_app_id)
                == meowody_lyrics::sources::AppKind::Video
    }

    /// 视频类应用：把**应用自己的 logo** 传到 GPU 当封面。
    ///
    /// 返回 `false` = 没拿到（进程名命不中 / 该 exe 无图标资源 / 权限不够），
    /// 调用方退回占位图 —— **绝不猜路径、绝不 panic**。
    ///
    /// # 为什么只在换应用时提取
    ///
    /// 提取要打开 exe 读资源（几毫秒到几十毫秒），而 `sync_cover` 在 20 Hz 的
    /// 主循环里跑。指纹 `app_icon_fingerprint` 含 **AUMID + 封面边长**，两者都没变
    /// 就完全不碰 —— 与常规封面的指纹策略一致。
    ///
    /// # 尺寸
    ///
    /// `meowody_win::appicon` **如实返回图标资源的原始尺寸、不缩放**。这里按
    /// 封面边长做最近邻放大（封面是 48/72 Px，图标常见 32/48/256）——
    /// **糊不糊必须真机看过才算数**。
    fn sync_app_icon(&mut self) -> bool {
        let edge = self.artwork_edge_px();
        let key = app_icon_fingerprint(&self.snapshot.source_app_id, edge);
        if key == self.cover_key {
            return true; // 已经传过这一张
        }
        let Some(icon) = meowody_win::appicon::icon_for_aumid(&self.snapshot.source_app_id) else {
            return false;
        };
        if !icon.is_consistent() {
            tracing::warn!(
                width = icon.width,
                height = icon.height,
                len = icon.rgba.len(),
                "应用图标字节数与宽高不一致，跳过上传"
            );
            return false;
        }
        let scaled = resize_rgba_nearest(&icon.rgba, icon.width, icon.height, edge);
        // 图标没有强调色，取中性灰占位（accent 只用于主题取色，图标场景不消费）。
        let art = artwork_from_rgba(edge, edge, scaled, [0, 0, 0]);
        self.commit_cover(&art, key);
        tracing::debug!(
            src = format!("{}x{}", icon.width, icon.height),
            dst = edge,
            "应用图标已提交（必要时交叉淡入）"
        );
        true
    }

    /// 上传占位符封面（无封面 / 切歌等待中的统一出口）。
    ///
    /// 占位图按当前封面的 Px 边长生成，DPI 或方向变化时由 `cover_key` 的
    /// 尺寸位自动触发重传（`placeholder_fingerprint` 里含边长）。
    /// 透明底单色图形随当前深浅主题换色（深色任务栏浅银白、浅色任务栏深墨灰），
    /// 主题位同样编进 `cover_key`，切主题时自动重传。
    fn show_cover_placeholder(&mut self) {
        let edge = self.artwork_edge_px();
        let dark = self.effective_dark();
        let key = placeholder_fingerprint(edge, dark);
        if key == self.cover_key {
            return;
        }
        let ph = meowody_media::artwork::placeholder(edge, dark);
        if ph.is_consistent() {
            self.commit_cover(&ph, key);
        }
    }

    /// 把一张新封面提交上屏，需要时开/续交叉淡入（P1-5）。
    ///
    /// 这是**所有**封面来源的统一出口：真实封面、应用图标、占位符。
    /// `key` 是这张图的指纹（含尺寸位）。
    ///
    /// # 四种情形
    ///
    /// 1. `key == cover_key`（同一张）⇒ 什么都不做。
    /// 2. 已有过渡、目标就是这个 key ⇒ 不重开，让 [`Self::advance_cover_fade`] 继续推进。
    /// 3. 已有过渡、目标变了 ⇒ **最短可见帧数**（[`COVER_MIN_VISIBLE_FRAMES`]）内只把
    ///    目标换成新图、保留原节奏；超过则以「当前混合结果」为新起点重开。
    /// 4. 没有过渡 ⇒ 有过上屏封面就开过渡；没有（启动首帧）直接上传（AC-1.4）。
    fn commit_cover(&mut self, art: &Artwork, key: u64) {
        let decision = decide_cover_commit(
            self.cover_key,
            key,
            self.cover_fade.as_ref(),
            self.cover_shown.is_some(),
            self.frames,
        );
        match decision {
            CoverCommit::Same | CoverCommit::Cont => {}
            CoverCommit::SwapTarget => {
                // 只换目标图，保留原过渡节奏（防连切频闪）
                if let Some(f) = &mut self.cover_fade {
                    f.to = art.clone();
                    f.to_key = key;
                }
                self.cover_key = key;
                self.needs_redraw = true;
            }
            CoverCommit::Restart => {
                // 起点取「此刻屏上实际显示的那一帧」= from→to 的当前混合
                let f = self.cover_fade.as_ref().expect("Restart 决策要求存在过渡");
                let blended = blend_cover_scaled(&f.from, &f.to, cover_fade_mix(f.frames));
                let from = artwork_from_rgba(f.to.width, f.to.height, blended, art.accent);
                self.start_cover_fade(from, art.clone(), key);
            }
            CoverCommit::StartFade => {
                // P1-10 接线：只有 Full 档做交叉淡入。
                // 降级档把 `StartFade` 就地降成 `DirectUpload` —— 语义与
                // `cover_fade_frames_for` 一致（Reduced=1 帧、Instant=0 帧都等于直达），
                // 但**不经过过渡状态机**，因此不会有一帧的半混合像素。
                if meowody_core::appearance::cover_fade_frames_for(self.motion_tier, COVER_FADE_FRAMES)
                    == COVER_FADE_FRAMES
                {
                    let prev = self.cover_shown.clone().expect("StartFade 决策要求有过上屏封面");
                    self.start_cover_fade(prev, art.clone(), key);
                } else {
                    self.gpu.set_cover(Some((&art.rgba, art.width, art.height, key)));
                    self.cover_key = key;
                    self.cover_shown = Some(art.clone());
                    self.needs_redraw = true;
                    tracing::debug!(tier = ?self.motion_tier, "降级档：换曲封面直接上屏，不做交叉淡入");
                }
            }
            CoverCommit::DirectUpload => {
                // 启动：还没有过封面 ⇒ 直接上传，不延迟占位符（AC-1.4）
                self.gpu.set_cover(Some((&art.rgba, art.width, art.height, key)));
                self.cover_key = key;
                self.cover_shown = Some(art.clone());
                self.needs_redraw = true;
            }
        }
    }

    /// 批次 6：作废「封面已上传到 GPU」的簿记（GPU 设备重建后必须调用）。
    ///
    /// 新 `GpuContext` 的 `cover_tex` 是 1×1 白图、`cover_key = 0`；但主线程这边
    /// 还留着旧的 `cover_key`。`sync_cover` 拿当前快照算出的 key 与它相等 ⇒
    /// 决策 `Same` ⇒ **永远不再调 `gpu.set_cover`**。于是 `build_scene` 照样按
    /// `cover_key != 0` 用 `NEUTRAL_TINT` 把 1×1 白纹理画进封面矩形 —— 封面位置
    /// 变成一块白色方块（accent 还是旧图算的），直到下一次换歌（key 变）才自愈。
    /// `backdrop_cache.forget_upload()` 在批次 5 已经做了同样的事，封面漏了这一步。
    ///
    /// 连 `cover_shown` / `cover_fade` 一起清掉并推进代际：下一轮 `sync_cover`
    /// 见到 `has_shown == false` 会走 `DirectUpload`，立即把当前快照（真封面 /
    /// 视频应用图标 / 占位符）重新传上去；若正处于交叉淡入，也直接收敛到目标图。
    fn forget_cover_upload(&mut self) {
        self.cover_key = 0;
        self.cover_fade = None;
        self.cover_shown = None;
        self.cover_gen = self.cover_gen.wrapping_add(1);
    }

    /// 开一次交叉淡入过渡（P1-5）。
    fn start_cover_fade(&mut self, from: Artwork, to: Artwork, to_key: u64) {
        self.cover_gen = self.cover_gen.wrapping_add(1);
        let generation = self.cover_gen;
        // 目标 key 立即生效：`cover_key` 先记成新目标，`sync_cover` 的
        // 「key == cover_key」判定才不会在过渡期间反复重开。
        self.cover_key = to_key;
        self.cover_fade = Some(CoverFade {
            from,
            to,
            to_key,
            frames: 0,
            generation,
            started_frame: self.frames,
        });
        self.needs_redraw = true;
    }

    /// 推进封面交叉淡入一帧（P1-5）。在 `build_scene` 之前调用。
    ///
    /// 每帧把 `from` 按 `ease(frames/total)` 混合到 `to` 上传，
    /// 到 [`COVER_FADE_FRAMES`] 帧后收敛为 `to` 并清过渡。
    ///
    /// **代际守卫**：过渡持有开过渡时的 `gen`，若与当前 `cover_gen` 不符，
    /// 说明这个过渡已被重开取代（或来自迟到回调），直接丢弃、不上传。
    fn advance_cover_fade(&mut self) {
        let Some(fade) = self.cover_fade.take() else {
            return;
        };
        match step_cover_fade(&fade, self.cover_gen) {
            CoverFadeStep::Stale => {
                tracing::debug!("封面过渡代际已变，丢弃过期过渡");
            }
            CoverFadeStep::Cont { frames, key, pixels } => {
                self.gpu.set_cover(Some((&pixels, fade.to.width, fade.to.height, key)));
                self.cover_fade = Some(CoverFade {
                    from: fade.from,
                    to: fade.to,
                    to_key: fade.to_key,
                    frames,
                    generation: fade.generation,
                    started_frame: fade.started_frame,
                });
            }
            CoverFadeStep::Finish { key, pixels } => {
                self.gpu.set_cover(Some((&pixels, fade.to.width, fade.to.height, key)));
                self.cover_shown = Some(fade.to.clone());
            }
        }
        self.needs_redraw = true;
    }

    /// 推进暂停遮罩一帧（P1-6）。在 `build_scene` 之前调用，
    /// 让这一帧画的是推进后的浓度。
    fn advance_scrim(&mut self) {
        // 「播放器已暂停」与频谱同一口径：有会话且不在播。无会话不算暂停。
        let paused = self.spectrum_paused();
        // P1-10 接线：帧数按动效档决定（Full=2 / Reduced·Instant=1）。
        //
        // 这里**不直接改 `ScrimState::step` 的签名**：它的 2 帧淡入淡出由
        // §5 方案定死，且现有测试全都按 2 帧断言。降级档的正确语义是
        // 「遮罩照出现，只是不做渐变过程」——所以把帧数压到 1，
        // `step` 下一帧就进 `Dimmed`，视觉上等于直达。
        let frames = meowody_core::appearance::scrim_fade_frames_for(self.motion_tier, SCRIM_FADE_FRAMES);
        let next = if frames >= SCRIM_FADE_FRAMES {
            self.scrim.step(paused)
        } else {
            // 降级档：不用 2 帧状态机，直接落到终态（1 帧到位）。
            if paused { ScrimState::Dimmed } else { ScrimState::Clear }
        };
        if next != self.scrim {
            self.scrim = next;
            self.needs_redraw = true;
        }
    }

    /// 遮罩是否在过渡中（过渡期间主循环保持 20 Hz，收敛后回到空闲节拍）。
    fn scrim_animating(&self) -> bool {
        self.scrim.animating()
    }

    // ---- 批次 5：任务栏磨砂背景 + 系统明暗迟滞 ----

    /// 此刻是否「应该」显示磨砂背景：材质为磨砂，且有媒体会话（或配置了空闲也保留）。
    fn backdrop_wanted(&self) -> bool {
        let bg = self.applied_config.background;
        background_visible(bg.material, self.snapshot.has_session, bg.keep_when_idle)
    }

    /// 背景是否在淡入淡出过渡中（过渡期间主循环保持 20 Hz，收敛后回到空闲节拍）。
    fn backdrop_animating(&self) -> bool {
        self.backdrop_fade.animating(self.backdrop_wanted())
    }

    /// 推进背景淡入淡出一帧（在 `sync_backdrop` / `build_scene` 之前调用）。
    fn advance_backdrop(&mut self) {
        let wanted = self.backdrop_wanted();
        // 全量动效 8 帧；减弱 / 关闭动效 1 帧（变化立即到位，不做过渡动画）。
        let frames = crate::backdrop_view::backdrop_fade_frames(self.motion_tier);
        if self.backdrop_fade.advance(wanted, frames) {
            self.needs_redraw = true;
        }
    }

    /// 按当前状态把磨砂背景烘出来并传到 GPU。
    ///
    /// - 目标可见：拼配方 → 配方变了才 `bake_backdrop` → 没上传过才 `set_backdrop`；
    /// - 目标不可见但还在淡出：保留现有纹理让它淡完，不重烤；
    /// - 完全淡出（或从未显示）：释放 GPU 纹理（下次显示时配方没变就直接重传缓存）。
    fn sync_backdrop(&mut self) {
        let wanted = self.backdrop_wanted();
        if !wanted {
            if self.backdrop_fade.level() <= 0.0 && self.backdrop_cache.uploaded() {
                self.gpu.set_backdrop(None);
                self.backdrop_cache.forget_upload();
            }
            return;
        }
        // 纹理图源 = 当前真正上屏的封面（淡入结束后的新图）；还没上过封面时回退到快照。
        let art = self
            .cover_shown
            .as_ref()
            .or(self.snapshot.artwork.as_ref())
            .filter(|a| !a.is_empty());
        let cover_key = art.map(artwork_fingerprint).unwrap_or(0);
        let recipe = crate::backdrop_view::BackdropRecipe::new(
            self.frame.width,
            self.frame.height,
            self.placement.dpi,
            self.theme.dark,
            &self.applied_config.background,
            art.map(|a| a.accent),
            cover_key,
        );
        if self.backdrop_cache.needs_bake(&recipe) {
            let params = recipe.params();
            let cover = art.map(|a| (a.rgba.as_slice(), a.width, a.height));
            let pixels = meowody_core::backdrop::bake_backdrop(cover, &params);
            let expected = recipe.width as usize * recipe.height as usize * 4;
            if pixels.len() != expected {
                tracing::warn!(
                    got = pixels.len(),
                    expected,
                    "磨砂背景烘焙失败（尺寸异常），本帧跳过背景"
                );
                return;
            }
            self.backdrop_cache.store(recipe, pixels);
        }
        if !self.backdrop_cache.uploaded() {
            let key = recipe.key();
            self.gpu
                .set_backdrop(Some((self.backdrop_cache.pixels(), recipe.width, recipe.height, key)));
            self.backdrop_cache.mark_uploaded();
        }
    }

    /// 把当前系统明暗喂给迟滞闸门（`ToneGate`）；到点才提交翻转。
    ///
    /// 系统切主题 / 壁纸时可能连发多条广播，`is_dark_theme()` 短时间内会来回跳；
    /// 只有同一方向稳定满 `TONE_GATE_HOLD_MS`（180 ms）才真正改 `is_dark` 与自动主题。
    /// 窗口内主循环被 `tone_pending` 保在 20 Hz，直到翻转提交或方向回到已提交值。
    fn poll_tone_gate(&mut self) {
        let desired = meowody_win::is_dark_theme();
        if self.tone_gate.update(desired, now_uptime_ms()) {
            self.is_dark = self.tone_gate.committed();
            if self.applied_config.theme == ThemeMode::Auto {
                // v2.1 B4 §2.2：迟滞提交后走 200ms(Full)/100ms(Reduced) 颜色交叉，消除明暗硬跳。
                let target = self.theme_for_config();
                self.transition_theme_to(target, Instant::now());
                meowody_win::apply_menu_theme(self.theme.dark);
            }
            self.needs_redraw = true;
            tracing::info!(dark = self.is_dark, "系统明暗已切换（迟滞 180 ms 后提交）");
        }
        self.tone_pending = self.tone_gate.pending();
    }

    /// v2.1 B4：当前应显示的主题（过渡中取 `from→to` 颜色交叉；否则目标主题）。
    fn display_theme(&self, now: Instant) -> Theme {
        match self.theme_fade {
            Some(f) => f.sample(now),
            None => self.theme,
        }
    }

    /// v2.1 B4：切换逻辑目标主题并按 `MotionTier` 启动/收敛颜色交叉过渡。
    ///
    /// - `Full`：200ms（20Hz 下 4 帧）；`Reduced`：100ms（2 帧）纯颜色交叉；`Instant`：直切；
    /// - 逻辑目标 `self.theme` 立即落地，过渡只负责视觉 `from→to`，可重入（新过渡从
    ///   当前采样颜色出发，并推进 `transition_gen` 让旧过渡失效）。
    fn transition_theme_to(&mut self, target: Theme, now: Instant) {
        if target == self.theme && self.theme_fade.is_none() {
            return;
        }
        let from = self.display_theme(now);
        self.theme = target;
        if from == target {
            self.theme_fade = None;
            self.needs_redraw = true;
            return;
        }
        let duration_ms = meowody_core::appearance::color_transition_ms(self.motion_tier);
        if duration_ms == 0 {
            self.theme_fade = None;
            self.needs_redraw = true;
            return;
        }
        self.transition_gen = self.transition_gen.wrapping_add(1);
        let generation = self.transition_gen;
        self.theme_fade = Some(ThemeTransition {
            from,
            to: target,
            started: now,
            duration_ms,
            generation,
        });
        self.needs_redraw = true;
        tracing::info!(duration_ms, generation, "主题颜色过渡开始");
    }

    /// v2.1 B4：推进主题过渡时钟（`tick` 在 `build_scene` 之前调用）。
    ///
    /// 完成或超过 `duration + 150ms` 兜底窗口即清理；代际不匹配的旧过渡直接丢弃。
    fn advance_transitions(&mut self) {
        let now = Instant::now();
        if let Some(f) = self.theme_fade
            && (f.generation != self.transition_gen || f.expired(now) || f.is_done(now))
        {
            self.theme_fade = None;
            tracing::info!(generation = f.generation, "主题颜色过渡完成");
        }
    }

    /// 立即收口所有在跑过渡（动效档降级 / 隐藏 / 降级档直通终值用）。
    fn snap_transitions(&mut self) {
        self.theme_fade = None;
        self.press_min_frames = 0;
        self.force_frame = false;
        if !self.interaction.pressed_cover() {
            self.cover_press = 0.0;
        }
    }

    /// 批次 5：若已开磨砂背景且从未提示过，检测任务栏染色工具；有则提示一次并落盘标记。
    ///
    /// `coexist_hint_shown` 先记进配置并立刻写盘，再弹 MessageBox —— 避免消息框
    /// 还没点掉时主循环再次进来重复弹窗。提示只针对磨砂材质；透明材质不打扰。
    fn maybe_show_backdrop_coexist_hint(&mut self) {
        let bg = self.applied_config.background;
        if bg.material != BackgroundMaterial::Frosted || bg.coexist_hint_shown {
            return;
        }
        let tools = meowody_win::detect_taskbar_tinting_tools();
        if !crate::backdrop_view::should_show_coexist_hint(bg.material, bg.coexist_hint_shown, &tools) {
            return;
        }
        let Some(message) = crate::backdrop_view::coexist_hint_message(&tools) else {
            return;
        };
        tracing::info!(count = tools.len(), "检测到任务栏染色工具，提示共存（只提示一次）");
        self.settings.update(|c| c.background.coexist_hint_shown = true);
        self.applied_config.background.coexist_hint_shown = true;
        match self.save_config() {
            Ok(()) => self.settings.set_save_state(SaveState::Saved),
            Err(e) => self.settings.set_save_state(SaveState::Failed(e)),
        }
        meowody_win::show_info(crate::backdrop_view::BACKDROP_COEXIST_HINT_TITLE, &message);
    }

    /// 取一次频谱（M6，20 Hz 独立节拍）。
    ///
    /// # 什么时候停采集（AC-4.5 / NF-1）
    ///
    /// 两种情况都让音频线程 `set_active(false)`，它会在采集循环里关掉 `AudioClient`
    /// 并停掉 FFT：
    ///
    /// 1. **host 不可见**（托盘隐藏）—— 没有观众就不该耗电；
    /// 2. **播放器已暂停**（有 SMTC 会话且 `!state.is_active()`）—— 这是 AC-4.5
    ///    「暂停后 2 秒内频谱停止刷新，CPU 相对播放中下降 ≥50%」的实现点。
    ///
    /// 注意第 2 条**只在有会话时**成立：没有 SMTC 会话时（例如浏览器在放歌但不上报
    /// SMTC），系统里仍可能有声音，loopback 必须继续采 —— 那正是 FR-4
    /// 「反映系统所有声音的混合」的要求。
    ///
    /// 用户 2026-12-14 裁决：暂停 / 无声时频谱要**复位**（往零收敛），
    /// 而不是冻结在最后一帧。audio worker 在 `set_active(false)` 时已 reset
    /// 并停发数据，这里靠本地衰减把最后那帧画面落到零；归零后不再置
    /// `needs_redraw`，主循环回 500 ms 空闲档，仍满足 AC-4.5 的 CPU 保证。
    fn poll_spectrum(&mut self) {
        let now = Instant::now();
        let interval = spectrum_poll_interval(self.applied_config.spectrum.sample_hz);
        if now.duration_since(self.last_spectrum_poll) < interval {
            return;
        }
        self.last_spectrum_poll = now;

        let Some(audio) = &self.audio else {
            return;
        };

        // 「播放器已暂停」：有会话但不在播。无会话时不算暂停（见文档注释第 2 条）。
        let paused = self.spectrum_paused();
        // **必须乘上设置里的总开关**。
        //
        // 这里原本只有 `visible && !paused`，于是它在 20 Hz 的节拍上把
        // `apply_settings` 刚刚 `set_active(false)` 关掉的采集**又打开**：
        // 用户在设置里关掉「显示频谱」，诊断照样报「活动=true」，
        // WASAPI loopback 一直开着白耗 CPU。开关必须在这一层也生效。
        // 封面柔光开启时，即使「显示频谱」总开关关着也要采能量（主频谱不画，
        // 但柔光呼吸仍用 `bars.levels` 低频能量）；关掉柔光且主频谱也关就不再需要
        // 音频。统一口径见 `spectrum_audio_needed`（与 `apply_settings` /
        // `spectrum_animating` 一致）。
        let need_bars = spectrum_audio_needed(&self.applied_config, self.visible);
        let want_active = spectrum_want_active(self.visible, paused, need_bars);

        let was_active = audio.is_active();
        if was_active != want_active {
            audio.set_active(want_active);
            if !want_active {
                tracing::debug!(
                    reason = if !self.visible {
                        "host 不可见"
                    } else if paused {
                        "播放已暂停"
                    } else {
                        "频谱与封面柔光均未开启"
                    },
                    "频谱采集已停止"
                );
            } else {
                tracing::debug!("频谱采集已恢复");
            }
        }

        // 关掉频谱时把柱形清零并请求重绘一次。
        //
        // 不清零的话画面会永远停在「最后一帧的柱形」上（`needs_redraw` 不再置位，
        // 主循环也就不再提交帧），看起来就像开关没生效。
        if !need_bars {
            if !bars_settled(&self.bars) {
                self.bars = Bars::silent(self.bars.count as usize);
                self.needs_redraw = true;
            }
            return;
        }

        if !self.visible {
            if !bars_settled(&self.bars) {
                self.bars = Bars::silent(self.bars.count as usize);
                self.needs_redraw = true;
            }
            return;
        }

        // 暂停 / 无声：把柱形往零衰减（用户 2026-12-14「复位而不是暂停」）。
        // 不直接 `Bars::silent()` 是为了避免「啪」地一下消失 —— 用与 analyzer
        // 同档的衰减系数平滑落回，归零后自然停帧。
        if paused {
            let next = pause_bars_step(&self.bars, SPECTRUM_RESET_DECAY, SPECTRUM_PAUSE_FOOT);
            if next != self.bars {
                self.bars = next;
                self.needs_redraw = true;
            }
            return;
        }

        // 非阻塞：通道里积压多帧时只保留最后一帧。
        let wanted_count = self.applied_config.spectrum.band_count as usize;
        if let Some(bars) = audio.latest().filter(|b| b.count as usize == wanted_count)
            && bars != self.bars
        {
            self.bars = bars;
            self.needs_redraw = true;
        }
    }

    /// 拉一次歌词（M7）。
    ///
    /// 两件事：
    /// 1. **提交**：快照里的歌变了（标题/艺术家/AUMID 任一变化）就请求一次；
    /// 2. **收取**：非阻塞取回结果，变了就置 `needs_redraw`。
    ///
    /// 提交是 `try_send` 语义（`LyricsWorker` 内部是「最新值槽位」），
    /// 所以切歌比检索快时不会堆积请求 —— AC-5.8 的「检索期间 UI 不阻塞」由此保证。
    fn poll_lyrics(&mut self) {
        let Some(worker) = &self.lyrics else {
            return;
        };
        let Some(handle) = worker.handle() else {
            return;
        };

        // 1) 收取结果 —— **只收属于当前这首歌的**
        //
        // 检索在后台线程跑（实测网易云一次 300 ms ~ 3 s），用户切歌只要一下。
        // 不校验身份就会出现「界面在放上一首的歌词」：实测界面显示 A 的歌词，
        // 而 B 已播了 4 分钟，直到 C 切进来 A 的结果才被换掉。
        if let Some(bundle) = handle.latest() {
            let current = self.current_track_identity();
            if bundle.identity.matches(&current) {
                // 歌词升级 L3：渐进发布的临时结果（先出 LRC、随后原地升级逐字/高分）。
                // 临时结果只负责上屏与原地替换，不结算在途、不计失败、不写无歌词缓存。
                if bundle.provisional {
                    if bundle != self.lyrics_bundle {
                        tracing::debug!(
                            source = bundle.source.map(|s| s.display_name()),
                            has_word_timing = bundle.has_word_timing,
                            lines = bundle.lyrics.lines.len(),
                            "歌词临时结果（渐进发布）"
                        );
                        replace_lyrics_bundle_smart(&mut self.lyric_motion, &mut self.lyrics_bundle, bundle);
                        self.needs_redraw = true;
                    }
                    return;
                }
                // 本次在途请求已经得到结论：清除在途标记并更新连续失败计数
                // （拿到歌词 / 定性无歌词清零；仍不可用则累加，供 5 秒退避使用）。
                // 必须用刚到达的 `bundle` 判断，不能用尚未替换的旧 `self.lyrics_bundle`。
                self.lyrics_request_gate.record_result(&bundle);
                // 批次 6：收到「确认无歌词」的确定性结论 → 写入持久缓存，跨重启复用。
                // 只认本次在途请求的键（pending）：瞬时失败 / NoMatch / 超时 / 未启用
                // 都是 `no_lyrics_confirmed == false`，不写；缓存开关关闭时也不写。
                let pending_key = self.pending_no_lyrics_key.take();
                let cache_enabled = self.no_lyrics_cache.is_enabled();
                if crate::no_lyrics_cache::should_record(&bundle, pending_key.as_ref(), cache_enabled)
                    && let Some(pending_key) = pending_key
                {
                    self.no_lyrics_cache
                        .record(pending_key, bundle.duration_ms, std::time::SystemTime::now());
                    tracing::debug!(
                        duration_ms = bundle.duration_ms,
                        "确认无歌词，已写入持久缓存（重启后同一首不再联网检索）"
                    );
                }
                if bundle != self.lyrics_bundle {
                    tracing::debug!(
                        source = bundle.source.map(|s| s.display_name()),
                        matched = %bundle.matched_title,
                        lines = bundle.lyrics.lines.len(),
                        has = bundle.has_lyrics(),
                        fail_streak = self.lyrics_request_gate.fail_streak(),
                        "歌词包更新"
                    );
                    // P1-4：走统一的「换包」入口（见 `replace_lyrics_bundle`）。
                    replace_lyrics_bundle_smart(&mut self.lyric_motion, &mut self.lyrics_bundle, bundle);
                    self.needs_redraw = true;
                }
            } else {
                // 迟到的旧结果：丢掉，不要贴到当前曲目上。
                tracing::debug!(
                    stale_song = ?bundle.identity.netease_song_id,
                    stale_title = %bundle.identity.title,
                    current_song = ?current.netease_song_id,
                    current_title = %current.title,
                    "丢弃不属于当前曲目的歌词结果"
                );
            }
        }

        // 2) 提交请求（只在「换歌」时）
        if !self.snapshot.has_session {
            // 批次 6：会话消失 ⇒ 在途请求作废（不写缓存、不重试）。
            self.pending_no_lyrics_key = None;
            // 会话消失也必须丢弃正在去抖但尚未提交的 key/观测，否则下次出现会话时
            // 会复用上一次的时长去抖基准；旧歌词同样清空（AC-5.1：不残留）。
            self.lyrics_request_gate.reset();
            self.lyric_motion.reset();
            // 无歌词 / 瞬时失败的 bundle 没有可显示歌词，也带着上一会话的总时长和
            // 身份信息；只要不是默认包就一起清掉，避免下一首解析不到总长时拿它顶数。
            if self.lyrics_bundle != LyricsBundle::default() {
                self.lyrics_bundle = LyricsBundle::default();
                self.needs_redraw = true;
            }
            return;
        }
        // 去重键与结果归属判定（TrackIdentity::matches）同口径：有 songId 时只认
        // songId，没有才用「归一化标题 + 艺术家」作弱主键。
        //
        // - 有 songId 时不能把标题放进 key：切歌瞬间 SMTC 标题可能仍是上一首，
        //   同曲会先出现 `(new_id, old_title)` 再出现 `(new_id, new_title)`，被误判成
        //   两次换歌（重复去抖、清包、提交）；结果归属本来也只比 songId。
        // - 无 songId 时只用标题会让同名的不同歌手碰撞（Adele / Lionel Richie 的
        //   《Hello》）并直接 Idle，必须把艺术家也带进弱主键。
        let current = self.current_track_identity();
        let key = (
            current.netease_song_id.clone(),
            if current.netease_song_id.is_some() {
                String::new()
            } else {
                format!("{}\u{1f}{}", current.title, current.artist)
            },
        );
        if key.0.is_none() && key.1.trim().is_empty() {
            return;
        }
        // 去抖 + 单在途 + 失败退避全部由 `LyricsRequestGate` 统一判定：
        // - 新 key：时长未稳定前只观测，不提交；
        // - 同 key：有在途请求时一律等待结果（不再每 50ms 重提）；
        // - 结果回来且仍不可用：不足 3 次立即重试，满 3 次后 5 秒一次；
        // - 在途超过 8 秒无结果：计一次失败并允许按退避重提，避免永久卡死。
        // 重试预算（配置 v15）：0 = 默认 10 次；主线程门控与 worker 的 AF Retrieval 使用同一口径。
        let retry_budget = self.settings.config().lyrics.retry_budget;
        self.lyrics_request_gate.set_retry_budget(retry_budget);
        let decision = self.lyrics_request_gate.decide(
            &key,
            self.snapshot.timeline.duration,
            Instant::now(),
            self.lyrics_bundle.wants_retry(),
        );
        let track_changed = match decision {
            LyricsPollDecision::SubmitNewTrack => true,
            LyricsPollDecision::SubmitRetry { wait, streak } => {
                // 每次**实际**提交只记一条：日志不再每隔 50ms 刷「立刻重试」。
                if wait.is_zero() {
                    tracing::debug!(streak, "上一次没拿到歌词，重试（结果已回，未到降频阈值）");
                } else {
                    tracing::debug!(
                        streak,
                        backoff_ms = wait.as_millis() as u64,
                        "连续失败已到阈值，降频重试"
                    );
                }
                false
            }
            LyricsPollDecision::WaitForDuration
            | LyricsPollDecision::Idle
            | LyricsPollDecision::WaitForRetry { .. } => {
                return;
            }
        };

        // 换歌：先清空旧歌词（不等新结果回来才清，否则会残留上一首）。
        //
        // P1-4：这里**只在真的换了 key 时**替换 bundle —— 同一首歌的重试必须保留
        // `no_lyrics_confirmed` / `duration_ms`（否则重试判定与「时长升级成完整进度条」会被打断）。
        // 动效状态也走 `replace_lyrics_bundle` 的软重置而不是整体 `reset()`：
        // 整体 reset 会把旧行快照一起清掉，下一帧 `begin_frame` 就再也拍不到旧行、
        // 永远不会启动 `TransitionKind::TrackSwitch`。
        if track_changed
            && replace_lyrics_bundle(&mut self.lyric_motion, &mut self.lyrics_bundle, LyricsBundle::default())
        {
            self.needs_redraw = true;
        }

        // 开关取自设置（AC-NF7.4 的完全离线模式、FR-5 的歌词开关、AC-L3 的繁简转换）。
        // `skip_reason()` 会在 worker 里再判一次：这里传过去是让它有机会记下
        // 「为什么没检索」，而不是让主线程复制一份判定逻辑。
        let (
            enabled,
            offline,
            conversion,
            filter_credits,
            filter_placeholders,
            sources_enabled,
            source_priority,
            online_rule,
            prefer_word_by_word,
            local_dirs,
            local_mode,
            retry_budget,
            pipeline_v2,
            bilingual_coexist,
        ) = {
            let cfg = self.settings.config();
            (
                cfg.lyrics.enabled,
                cfg.lyrics.offline,
                chinese_conversion(cfg.lyrics.conversion),
                cfg.lyrics.text.filter_credits,
                cfg.lyrics.text.filter_placeholders,
                cfg.lyrics.sources.enabled.clone(),
                cfg.lyrics.sources.priority.clone(),
                cfg.lyrics.sources.online_rule,
                cfg.lyrics.sources.prefer_word_by_word,
                cfg.lyrics.local.directories.clone(),
                cfg.lyrics.local.mode,
                cfg.lyrics.retry_budget,
                cfg.lyrics.pipeline_v2,
                cfg.lyrics.bilingual.keep_translation_with_romanization,
            )
        };
        // ---- 批次 6：无歌词结果持久缓存 ----
        //
        // 换歌 / 规则变化后，在向 worker 提交请求前先查「源站确认无歌词」的持久缓存：
        // - 命中且未过期 → 直接还原成等价 bundle（source 按 aumid、duration 取缓存值、
        //   identity=当前曲目、no_lyrics_confirmed=true），**不向 worker 发请求、不联网**。
        //   下一轮门控看到同一 key 且 `wants_retry() == false`，会在这里早退，
        //   所以跨重启同样不会有 10 秒重试风暴。
        // - 未命中 → 照旧发请求；等 worker 回「确认无歌词」时再写入缓存。
        //
        // `offline` 不拦缓存命中：它不联网，只是复用本机已有结论，属「只用本地」的合理延伸。
        // `enabled == false` 不查缓存：关掉歌词的语义是「不显示」，不能拿旧结论顶替。
        let cache_no_lyrics = self.no_lyrics_cache.is_enabled();
        let cache_key = crate::no_lyrics_cache::NoLyricsKey::new(
            &current,
            &self.snapshot.source_app_id,
            conversion,
            filter_credits,
            filter_placeholders,
        )
        .with_sources(&sources_enabled);
        self.pending_no_lyrics_key = None;
        // 命中判定收在 `lookup_for_request` 里：歌词总开关 / 缓存开关 / 过期都在那儿判（可单测）。
        if let Some(bundle) = crate::no_lyrics_cache::lookup_for_request(
            &mut self.no_lyrics_cache,
            enabled,
            &cache_key,
            &current,
            std::time::SystemTime::now(),
        ) {
            // 命中缓存不会向 worker 发请求；但 decide 已记下在途，必须在这里收尾，
            // 否则这个 in-flight 会悬挂到换 key / reset（后续若同 key 又需重试会白等 8s）。
            self.lyrics_request_gate.record_result(&bundle);
            if bundle != self.lyrics_bundle {
                tracing::debug!(
                    source = bundle.source.map(|s| s.display_name()),
                    duration_ms = bundle.duration_ms,
                    "无歌词缓存命中，直接复用（不联网）"
                );
                self.lyrics_bundle = bundle;
                self.needs_redraw = true;
            }
            return;
        }
        // 只有真的会写缓存时（歌词开 + 缓存开）才记下在途键；结果回传时按它落盘。
        self.pending_no_lyrics_key = (enabled && cache_no_lyrics).then_some(cache_key);
        // 网易云的 songId（来自 elog）。有它就不做标题模糊匹配，
        // 从根上消掉「同名不同版本挑错」这一类「歌词对不上」。
        //
        // v2.2 P2-8：先过来源 + 新鲜度门控；被拒绝时记一条 debug 日志说明「elog songId 未采用」。
        let elog_verdict = self.elog_song_id_verdict();
        if let Some(Err(reason)) = &elog_verdict {
            tracing::debug!(
                reason = ?reason,
                aumid = %self.snapshot.source_app_id,
                track_seen_uptime_ms = ?self.smtc_track_seen_uptime_ms,
                "elog songId 未采用（来源 / 新鲜度门控未通过），退回标题+歌手匹配"
            );
        }
        handle.request(LyricsRequest {
            title: self.snapshot.title.clone(),
            artist: self.snapshot.artist.clone(),
            aumid: self.snapshot.source_app_id.clone(),
            duration_ms: self.snapshot.timeline.duration.as_millis() as u64,
            enabled,
            offline,
            conversion,
            filter_credits,
            filter_placeholders,
            netease_song_id: elog_verdict.and_then(Result::ok),
            album: self.snapshot.album.clone(),
            playing: self.snapshot.state.is_active(),
            sources_enabled,
            source_priority,
            online_rule,
            prefer_word_by_word,
            local_dirs,
            local_mode,
            retry_budget,
            pipeline_v2,
            bilingual_coexist,
        });
    }

    /// 频谱是否还要继续提交帧。
    ///
    /// 只有在「活动 + 柱形非零」时才返回 `true`：暂停冻结后主循环完全停止提交帧，
    /// 这是 AC-4.5 的 CPU 侧保证，也是 AC-NF1.1（暂停时 CPU < 0.5%）的基础。
    fn spectrum_animating(&self) -> bool {
        if !self.visible {
            return false;
        }
        // 设置里关掉频谱、且封面柔光也没有在消费能量 ⇒ 柱形不画也不更新，没有理由为它提交帧。
        if !spectrum_audio_needed(&self.applied_config, self.visible) {
            return false;
        }
        // 用户 2026-12-14：暂停时频谱走衰减复位，不再冻结。批次 2 进一步要求
        // 暂停时保留一小截可见柱脚：暂停分支让柱体衰减到 `SPECTRUM_PAUSE_FOOT`，
        // 峰值帽则全部落回零。到脚后必须停帧，否则柱子永远不是全零，
        // 主循环会按 20Hz 空转、违反 AC-4.5 的省电要求。
        let paused = self.spectrum_paused();
        if paused {
            !paused_spectrum_settled(&self.bars, SPECTRUM_PAUSE_FOOT)
        } else {
            // 播放中：峰值帽还在下落时不能提前停帧，否则帽会「啪」地消失。
            !bars_settled(&self.bars)
        }
    }

    // ---- 批次 5：封面柔光 / 封面 hover ----

    /// 柔光口径下的「暂停」：有会话但未播放，或根本没有会话（无曲目兜底为静态收拢）。
    ///
    /// 与 `spectrum_paused`（频谱口径：无会话不算暂停，系统声音仍出柱）刻意区分：
    /// 主频谱在无会话时仍反映系统混音，而封面柔光没有「当前曲目」时应安静下来、准时停帧。
    fn glow_paused(&self) -> bool {
        self.spectrum_paused() || !self.snapshot.has_session
    }

    /// 当前低频能量（前 1/4 频带均值 0..=1），供柔光呼吸共振使用。
    fn current_low_energy(&self) -> f32 {
        let n = (self.bars.count as usize).min(self.bars.levels.len());
        low_band_energy(&self.bars.levels[..n])
    }

    /// 柔光 / hover 是否还需要继续提交帧（并入主循环 busy、wake 与 `menu_pump`）。
    fn style_animating(&self) -> bool {
        if !self.visible {
            return false;
        }
        let reduced = self.motion_tier != meowody_core::appearance::MotionTier::Full;
        let glow_drive = GlowDrive {
            paused: self.glow_paused(),
            low_energy: self.current_low_energy(),
            reduced_motion: reduced,
        };
        // v11：柔光可单独关闭；关闭后不再为呼吸 / 恢复 / 配色交叉请求新帧。
        if self.applied_config.media_bar.cover_glow && self.cover_glow.animating(glow_drive) {
            return true;
        }
        if !reduced && (self.cover_hover - cover_hover_target(self.interaction.hover())).abs() > COVER_HOVER_SETTLE {
            return true;
        }
        // v2.1 B4 §3.5：按压松开后的 τ≈40ms 恢复阶段（或快速点击保留的一帧）需要继续出帧。
        self.press_animating()
    }

    /// v2.1 B4：按压反馈是否还在收敛（按住期间不持续请求帧；松开/保留帧才算）。
    fn press_animating(&self) -> bool {
        self.press_min_frames > 0 || (self.cover_press > COVER_PRESS_SETTLE && !self.interaction.pressed_cover())
    }

    /// 推进柔光呼吸 / 调色板交叉、封面 hover 缓和、hover 时间小字（`tick` 在 `build_scene` 之前调用）。
    fn advance_style_motion(&mut self) {
        let now = Instant::now();
        let raw_dt = self
            .last_motion_at
            .map(|t| now.duration_since(t).as_secs_f32() * 1000.0)
            .unwrap_or(1000.0 / REFRESH_HZ as f32);
        self.last_motion_at = Some(now);
        let dt = if raw_dt.is_finite() {
            raw_dt.clamp(0.0, 250.0)
        } else {
            0.0
        };

        let reduced = self.motion_tier != meowody_core::appearance::MotionTier::Full;
        let paused = self.glow_paused();
        let mut dirty = false;

        // 0) 调色板目标跟随封面（交叉中取淡入目标，稳定后取已上屏封面；都没有 → 静水兜底）。
        //    `SwapTarget` / `Restart` / `DirectUpload` 都只改 `cover_fade.to_key` 或 `cover_key`，
        //    因此这一处 key 比对即可覆盖全部换歌路径，不需要在 commit_cover 里再布线。
        let (key, palette) = if let Some(fade) = &self.cover_fade {
            (
                fade.to_key,
                meowody_core::cover_palette_from_rgba(&fade.to.rgba, fade.to.width, fade.to.height),
            )
        } else if let Some(shown) = &self.cover_shown {
            (
                self.cover_key,
                meowody_core::cover_palette_from_rgba(&shown.rgba, shown.width, shown.height),
            )
        } else {
            (0, meowody_core::cover_palette::fallback_palette())
        };
        if key != self.palette_key {
            let first = self.palette_key == 0;
            self.palette_key = key;
            if first || reduced || !self.applied_config.media_bar.cover_glow {
                self.cover_glow.snap_palette(palette);
            } else {
                self.cover_glow.set_palette(palette);
            }
            dirty = true;
        }

        // 1) 封面 hover 缓和（进入约 140ms、移出约 180ms；减少动效直通 0/1）。
        let hovering = cover_hover_target(self.interaction.hover()) > 0.5;
        let next_hover = cover_hover_step(self.cover_hover, hovering, dt, reduced);
        if (next_hover - self.cover_hover).abs() > 1e-6 {
            self.cover_hover = next_hover;
            dirty = true;
        }

        // 1b) v2.1 B4 §3.5：封面按压反馈（按下在 handle_input 当帧已置 1；松开 τ≈40ms 恢复）。
        let next_press = if self.press_min_frames > 0 {
            self.press_min_frames -= 1;
            1.0
        } else {
            cover_press_step(self.cover_press, self.interaction.pressed_cover(), dt, reduced)
        };
        if (next_press - self.cover_press).abs() > 1e-6 {
            self.cover_press = next_press;
            dirty = true;
        }

        // 2) 柔光呼吸 / 暂停收拢 / 恢复展开 / 换色（`media_bar.cover_glow` 关闭时整段不动）。
        let glow_changed = self.applied_config.media_bar.cover_glow
            && self.cover_glow.advance(
                dt,
                GlowDrive {
                    paused,
                    low_energy: self.current_low_energy(),
                    reduced_motion: reduced,
                },
            );
        if glow_changed {
            dirty = true;
        }

        // 3) 批次 6：hover 时间小字（`lyrics.hover_time`，默认关）。
        //    - dwell 400ms → 160ms 淡入；移出 200ms 淡出（可被再次 hover 打断）；
        //    - 总时长未知 / 无曲目 / 无会话 → 不显示；切歌 → 复位；减少动效 → 即时显隐；
        //    - 文字只在秒变化 / 跳转 / 切歌时更新（`HoverTimeState::update` 返回 changed）。
        let hover_time_enabled = self.applied_config.lyrics.hover_time && self.applied_config.lyrics.enabled;
        let pointer_on_bar = self.interaction.pointer_inside()
            && self
                .interaction
                .hover()
                .is_some_and(|target| target != HitTarget::Outside);
        let hover_track = self.current_track_identity();
        let hover_changed = self.hover_time.update(
            now,
            crate::lyric_poster::HoverTimeInput {
                enabled: hover_time_enabled,
                hovered: pointer_on_bar,
                reduced_motion: reduced,
                position: self.timeline.position,
                duration: self.timeline.duration,
                track: &hover_track,
            },
        );
        if hover_changed {
            dirty = true;
        }

        if dirty {
            self.needs_redraw = true;
        }
    }

    /// 取一份 elog 状态（`None` = 通道不可用）。
    fn elog_state(&self) -> Option<meowody_media::ElogState> {
        self.elog.as_ref().map(|w| w.state())
    }

    /// 当前曲目的网易云 songId 及其门控结论（v2.2 P2-8）。
    ///
    /// `None` = 没有 elog 通道（不是「拒绝」，只是没有）；`Some(Err(_))` = 有 elog 但
    /// songId **不可信**（来源 / 新鲜度门控未通过），调用方必须退回标题+歌手匹配。
    fn elog_song_id_verdict(&self) -> Option<Result<String, ElogSongIdReject>> {
        let state = self.elog_state()?;
        Some(elog_song_id_gate(
            &self.snapshot.source_app_id,
            &state,
            &self.snapshot.title,
            &self.snapshot.artist,
            now_uptime_ms(),
        ))
    }

    /// 当前曲目的网易云 songId（有就用它精确取歌词；不可信时返回 `None`）。
    fn elog_song_id(&self) -> Option<String> {
        self.elog_song_id_verdict().and_then(Result::ok)
    }

    /// 进度条此刻该显示成什么样（用户裁决的方案 A）。
    ///
    /// # 为什么要单独一个方法
    ///
    /// 判定同时看「会话」「播放状态」「时长」三样，绘制只使用这一个结果。
    fn progress_display(&self) -> meowody_core::ProgressDisplay {
        // 视频类应用（抖音 / B站）**没有进度条**（用户 2026-12-10 裁决）——
        // 它们的 SMTC 时间线五项全 0，画出来的环要么是「已播/5 分钟」的假比例，
        // 要么是一整圈不动的东西。直接判 `Hidden`，连轨道环都不画。
        if self.is_video_app() {
            return video_progress_display();
        }
        meowody_core::progress_display(
            self.snapshot.has_session,
            self.timeline.playing,
            self.timeline.has_duration(),
        )
    }

    /// 当前曲目的身份（标题/艺术家/songId 的组合）。
    ///
    /// # 为什么标题优先取 elog 认的那首
    ///
    /// 网易云的 SMTC **标题**在切歌瞬间会短暂停留在上一首（元数据比播放晚一个心跳），
    /// 而 elog 的 `songId` 是播放器自己刚写下的，切歌即刻生效。
    /// 所以 songId 一定用 elog 的；标题在「有 songId」时只是为了日志可读，
    /// 判定本身只看 songId（见 [`TrackIdentity::matches`]）。
    ///
    /// v2.2 P2-8：songId 必须先过 [`elog_song_id_gate`]（来源 + 新鲜度），
    /// 残留 elog 的 songId 不再被当成当前曲目。
    fn current_track_identity(&self) -> meowody_lyrics::TrackIdentity {
        let elog = self.elog_state();
        track_identity_from(
            &self.snapshot.source_app_id,
            elog.as_ref(),
            self.smtc_track_seen_uptime_ms,
            now_uptime_ms(),
            &self.snapshot.title,
            &self.snapshot.artist,
        )
    }

    /// 处理鼠标事件（点击封面播放/暂停、悬停、右键菜单）。
    fn handle_input(&mut self) {
        let events = drain_events();
        if events.is_empty() {
            return;
        }
        let mut action = UiAction::None;
        let mut right_up: Option<(i32, i32)> = None;
        // hover 变化必须触发重绘（UI 美化 P0-1）：否则底板会停在上一帧的
        // 位置/元素上，鼠标移走之后留一块残留。
        let hover_before = self.interaction.hover();
        // v2.1 B4 §3.5：封面按压状态变化检测（按下立即出帧 / 松开进入恢复）。
        let press_before = self.interaction.pressed_cover();
        let mut press_started = false;

        for ev in events {
            action = match ev {
                // capture 由 host 的 wndproc 在 LBUTTONDOWN/LBUTTONUP 里自动做
                // （见 `meowody_win::host::host_wndproc`），会话层不再重复调用。
                HostEvent::LeftDown(x, y) => {
                    let a = self.interaction.pointer_down(&self.hitmap, x, y);
                    if self.interaction.pressed_cover() {
                        press_started = true;
                    }
                    a
                }
                HostEvent::MouseMove(x, y) => self.interaction.pointer_move(&self.hitmap, x, y),
                HostEvent::LeftUp(x, y) => self.interaction.pointer_up(&self.hitmap, x, y),
                HostEvent::MouseLeave => {
                    self.interaction.pointer_leave();
                    UiAction::None
                }
                HostEvent::CaptureLost => {
                    self.interaction.capture_lost();
                    UiAction::None
                }
                // 右键菜单在循环**之后**弹：`TrackPopupMenu` 会阻塞到用户选完，
                // 放在循环里会把同一批已经到达的鼠标事件饿死。
                HostEvent::RightUp(x, y) => {
                    right_up = Some((x, y));
                    UiAction::None
                }
            };
            if action.is_action() {
                break;
            }
        }

        if self.interaction.hover() != hover_before {
            // P0-4 取证：hover 变化真机日志（合成消息撑不住 hover，靠日志确认是否到达）。
            tracing::info!(before = ?hover_before, after = ?self.interaction.hover(), "hover 变化");
            self.needs_redraw = true;
        }

        // v2.1 B4 §3.5：封面按下当帧立即给按压反馈（置脏 + 首帧绕过 50ms 节流）。
        // 快速点击若按下与松开在同一批事件里（`press_started && !press_after`），
        // 仍保留 1 帧按压画面，保证 <100ms 的点击也有明确反馈。
        if press_started {
            self.cover_press = 1.0;
            self.force_frame = true;
            self.needs_redraw = true;
            if !self.interaction.pressed_cover() {
                self.press_min_frames = 1;
            }
            tracing::info!(
                held = self.interaction.pressed_cover(),
                "封面按压：立即反馈并请求首帧（绕过 50ms 节流）"
            );
        } else if press_before && !self.interaction.pressed_cover() {
            // 松开：进入恢复动画（Full τ≈40ms；Reduced/Instant 下一帧直接归 0）。
            self.needs_redraw = true;
        }

        self.dispatch_action(action);

        if let Some((x, y)) = right_up {
            self.show_context_menu(x, y);
        }
    }

    /// 在 host 上弹出右键菜单（批次 4：媒体条右键菜单「正在播放的小控制台」）。
    ///
    /// 用独立分层窗口（抓屏模糊 + 提饱和，无法模糊时自动降级为实底）阻塞到选中 / 取消
    /// （与原生菜单同语义）。打开期间平台层每 50 ms 回调 [`MenuHost::menu_tick`] 刷新
    /// 进度 / 播放态 / 封面、每个消息节拍回调 [`MenuHost::menu_pump`] 让媒体条继续渲染；
    /// 选中的动作已由 `MenuHost::menu_action` → `handle_glass_menu_action`
    /// 执行完毕，这里只清悬停态并请求重绘。
    ///
    /// `MEOWODY_GLASS_MENU=0` 时回退到原生 muda 右键菜单（M10：播放器主界面右键 → 设置中心），
    /// 那条路径的菜单项与托盘菜单**同一批**，选中后的 `MenuEvent` 走同一个转发线程，
    /// 所以这里只管弹出来，动作由主循环下一轮的 `handle_tray_action` 消费。
    fn show_context_menu(&mut self, x: i32, y: i32) {
        if glass_menu_enabled() {
            let t = Instant::now();
            let frames_before = self.frames;
            let hwnd = self.host.hwnd();
            // 菜单打开期间鼠标已不在媒体条上：先清悬停态，菜单开着时媒体条按常态继续渲染。
            self.interaction.pointer_leave();
            self.needs_redraw = true;
            let outcome = meowody_win::glass_menu::show(self, hwnd, x, y);
            tracing::info!(
                outcome = ?outcome,
                elapsed_ms = t.elapsed().as_millis() as u64,
                bar_frames = self.frames.wrapping_sub(frames_before),
                "媒体条右键菜单已关闭（批次 4）"
            );
            // 菜单关闭后鼠标可能已不在 host 上，清掉悬停态避免图标一直高亮。
            self.interaction.pointer_leave();
            self.needs_redraw = true;
            // v2.1 U6：只有 Failed 才回退原生右键菜单；Cancelled/Chosen 都不回退。
            if let meowody_win::glass_menu::MenuOpenOutcome::Failed(reason) = outcome {
                tracing::warn!(reason, "右键玻璃菜单失败，回退原生右键菜单");
                unsafe {
                    meowody_win::apply_menu_theme(self.theme.dark);
                    self.tray.show_context_menu(self.host.hwnd(), x, y);
                }
                self.interaction.pointer_leave();
                self.needs_redraw = true;
            }
            return;
        }
        // 回退路径（`MEOWODY_GLASS_MENU=0`）：原生 muda 菜单。
        // SAFETY: `self.host.hwnd()` 是本进程刚创建并持有所有权的窗口句柄。
        unsafe {
            // 批次 3：托盘 / 右键原生菜单跟随设置里的「配色主题」。
            meowody_win::apply_menu_theme(self.theme.dark);
            self.tray.show_context_menu(self.host.hwnd(), x, y);
        }
        // 菜单关闭后鼠标可能已不在 host 上，清掉悬停态避免图标一直高亮。
        self.interaction.pointer_leave();
        self.needs_redraw = true;
    }

    /// 批次 4：毛玻璃菜单选中项 → 与托盘 / 原生右键菜单相同的动作路径。
    ///
    /// 由 `MenuHost::menu_action` 在菜单窗口收尾之后（或菜单内即时按键 ←/→/Space 时）
    /// 回调。上一首 / 播放暂停 / 下一首复用 `dispatch_action`（同一批 SMTC 调用），
    /// 设置… 复用 `open_settings`，隐藏媒体条复用托盘 `ToggleVisible` 的隐藏分支。
    fn handle_glass_menu_action(&mut self, action: meowody_win::glass_menu::GlassMenuAction) {
        use meowody_win::glass_menu::GlassMenuAction as A;
        match action {
            // 与托盘菜单同一条 `dispatch_action`（SMTC 调用），不另开旁路。
            A::Previous => self.dispatch_action(UiAction::Previous),
            A::TogglePlayPause => self.dispatch_action(UiAction::TogglePlayPause),
            A::Next => self.dispatch_action(UiAction::Next),
            A::OpenSettings => self.open_settings(),
            A::HideMediaBar => {
                // 与托盘「隐藏媒体条」同一实现（隐藏 host + 写配置 + 停频谱）。
                // 菜单只能从可见的媒体条上右键打开，所以这里 ToggleVisible 一定是「隐藏」方向；
                // 仍加 `self.visible` 判断兜底，避免理论上的「已隐藏又收到动作」把它反显出来。
                if self.visible {
                    let _ = self.handle_tray_action(TrayAction::ToggleVisible);
                }
            }
            A::Quit => {
                // 走与「托盘 → 退出」相同的外部退出请求路径：主循环下一轮
                // `poll_exit_request` 取走 → 统一 `shutdown()`（强制写盘 / 注销热键）。
                // `needs_redraw` 已置位，主循环 ≤50 ms 就会醒来处理，不会等空闲档 500 ms。
                meowody_win::exit_request::note_requested(meowody_win::exit_request::ExitSource::Tray);
            }
        }
    }

    /// 执行一个界面动作：转成一次 SMTC 调用。
    ///
    /// 路线 C：控制请求经看门线程送到 SMTC 子进程，有界等待（最多 1.5s）。
    /// `Some(true)` = 已执行；`Some(false)` = 会话拒绝/目标过期；`None` = 无会话、
    /// 子进程不可用或超时。后两种都不再静默——记本地 `warn!`，沿用旧快照。
    fn dispatch_action(&mut self, action: UiAction) {
        let (label, result) = match action {
            UiAction::Previous => ("previous", self.worker.as_ref().and_then(SessionWorker::previous)),
            UiAction::TogglePlayPause => ("toggle", self.worker.as_ref().and_then(SessionWorker::toggle)),
            UiAction::Next => ("next", self.worker.as_ref().and_then(SessionWorker::next)),
            UiAction::None => return,
        };
        match result {
            Some(true) => {
                tracing::info!(action = label, "SMTC 控制成功");
                self.needs_redraw = true;
            }
            Some(false) => {
                tracing::warn!(
                    event = "MOW-MEDIA-104",
                    error_code = "MOW-MEDIA-104",
                    action = label,
                    result = "control_rejected",
                    "SMTC 控制被拒绝或目标已过期"
                );
            }
            None => {
                tracing::warn!(
                    event = "MOW-MEDIA-104",
                    error_code = "MOW-MEDIA-104",
                    action = label,
                    result = "control_failed",
                    "SMTC 控制失败（无会话、工作进程不可用或超时）"
                );
            }
        }
    }

    /// 一帧：渲染 + 呈现。
    ///
    /// 恢复检查**不在**这里：它在主循环里按 [`RECOVERY_INTERVAL`] 独立跑，
    /// 隐藏时也要跑（见 [`Self::apply_recovery`]）。
    fn tick(&mut self) {
        if !self.visible {
            // v2.1 §2.3：隐藏清脏 + 过渡 snap（否则 needs_redraw 永远为真 → 20 Hz 空转）。
            self.needs_redraw = false;
            self.lyric_motion.reset();
            self.hover_time.reset();
            self.cover_press = 0.0;
            self.snap_transitions();
            self.scrim = if self.spectrum_paused() {
                ScrimState::Dimmed
            } else {
                ScrimState::Clear
            };
            return;
        }
        if !self.ensure_taskbar() {
            // 清脏，避免无任务栏时主循环因 needs_redraw 保持 20 Hz 空转；
            // 恢复由 `apply_recovery` 的 RECOVERY_INTERVAL / TaskbarCreated 驱动重绘。
            self.needs_redraw = false;
            return;
        }
        // 图标占用探测（v0.4 §3.9）：内部按 1 秒节流，变了才重算落位。
        // 放在 `build_scene` 之前 —— 它可能改 `placement`，场景必须按新值建。
        self.poll_occupancy();
        // P1-5：过渡推进要在 `build_scene` 之前，让这一帧画的是混合后的新像素。
        self.advance_cover_fade();
        // P1-6：遮罩过渡同样要在 `build_scene` 之前推进。
        self.advance_scrim();
        // 批次 5：磨砂背景的淡入淡出推进 + 按需烘焙 / 上传（都在 `build_scene` 之前）。
        self.advance_backdrop();
        self.sync_backdrop();
        // 批次 5：柔光呼吸 / 换色、封面 hover 缓和、hover 时间小字推进（都在 `build_scene` 之前）。
        self.advance_style_motion();
        // v2.1 B4：主题/场景过渡按单调时钟推进（在 `build_scene` 之前清理到期过渡）。
        self.advance_transitions();
        self.build_scene();
        let render_result = self.gpu.render_into(&mut self.frame, &self.scene);
        match render_result {
            Ok(_stats) => {
                self.consecutive_render_failures = 0;
                // v2.1 B4 E1（默认关）：按压光实验在渲染后 / 导出与呈现前，仅作用于封面矩形。
                let experiment_amount = crate::press_glow::experiment_amount() * self.cover_press.clamp(0.0, 1.0);
                if experiment_amount > 0.0 {
                    let r = self.last_cover_draw;
                    crate::press_glow::apply_bgra_lift(
                        &mut self.frame.pixels,
                        self.frame.stride as usize,
                        self.frame.width,
                        self.frame.height,
                        (r.x, r.y, r.w, r.h),
                        experiment_amount,
                    );
                }
                // 调试/取证用：`MEOWODY_DUMP_FRAME=<路径>` 时把这一帧写成 PNG。
                // 只用于验收（AC-5.3/5.5 的像素判定），不影响正常路径。
                dump_frame_if_requested(&self.frame, self.frames);
                // **呈现失败不能静默吞掉**（真机缺陷，用户 2026-12-11）。
                //
                // 原写法 `let _ = self.host.present(..)` 会把失败丢掉。后果很具体：
                // 全屏独占游戏退出后，DWM 合成状态变化，`UpdateLayeredWindow`
                // 可能持续返回失败 —— GPU 仍在正常出帧（帧数照涨、日志照刷），
                // 但屏幕上**一个像素都不更新**，表现为「host 消失了」。
                // 而窗口本身的一切状态（可见、父子关系、矩形、样式）都完全正常，
                // 所以从外面查窗口属性完全看不出问题。
                //
                // 现在：失败时记 warn（限频）+ 置 `needs_redraw`，让下一轮重试；
                // 连续失败到阈值就按「设备/合成器异常」走重建路径自愈。
                let present_result = self.host.present(
                    &self.frame.pixels,
                    self.frame.stride,
                    self.frame.width,
                    self.frame.height,
                );
                if let Err(ref e) = present_result {
                    // 限频：20 Hz 下不能刷屏，只在第 1 次与每 100 次记一条。
                    let next_n = self.consecutive_present_failures.saturating_add(1);
                    if next_n == 1 || next_n.is_multiple_of(100) {
                        tracing::warn!(consecutive = next_n, "呈现失败：{e}");
                    }
                }
                // 调度决策走同一个纯函数：失败 → needs_redraw=true（否则暂停态
                // 下计数停在 1，自愈永远不触发）+ 到阈值重建；成功 → 计数清零。
                let outcome = decide_present_outcome(self.consecutive_present_failures, present_result.is_err());
                self.consecutive_present_failures = outcome.consecutive;
                if outcome.rebuild {
                    tracing::warn!(
                        consecutive = outcome.consecutive,
                        "呈现连续失败到阈值，按「显示变化」触发 host 重建自愈（全屏/DWM 状态异常的兜底）"
                    );
                    // 复用系统广播的既有通道：`display_change` 会让
                    // `recovery::decide` 判 `Rebuild`，走的就是 Explorer 重启 /
                    // 显示器拔插那条**已被真机验证过**的恢复路径，
                    // 不额外发明一套自愈逻辑。
                    self.sink.inject(Broadcasts {
                        display_change: true,
                        ..Default::default()
                    });
                }
                self.frames = self.frames.wrapping_add(1);
                self.fps_window_frames = self.fps_window_frames.saturating_add(1);
                let fps_elapsed = self.fps_window_start.elapsed();
                if fps_elapsed >= Duration::from_secs(1) {
                    self.measured_fps = self.fps_window_frames as f32 / fps_elapsed.as_secs_f32();
                    self.fps_window_start = Instant::now();
                    self.fps_window_frames = 0;
                }
                // AC-NF4.3 的**完整内容**首帧：歌词/进度条都已就位的那一帧。
                //
                // 与 `Session::start()` 里那条「首帧时间」区分开：
                // 那条量的是**背景帧**（进程创建 → 屏幕上第一次出现我们的像素，
                // 约 70 ms），是 AC-NF4.3 的字面口径；
                // 这条量的是 GPU 就绪后的第一帧完整画面（约 500 ms），
                // 用来记录「用户多久看到真正的内容」，两者都要留证据。
                if self.frames == 1
                    && let Some(age) = meowody_win::memory::process_age()
                {
                    let ms = age.as_millis();
                    tracing::info!(
                        content_frame_ms = ms as u64,
                        "AC-NF4.3 完整内容首帧（背景帧之后的第一个绘制帧）"
                    );
                }
                self.last_frame_at = Some(Instant::now());
                // 成功时 outcome.needs_redraw=false；失败时=true（保留重试节拍）。
                self.needs_redraw = outcome.needs_redraw;
            }
            Err(e) => {
                // **渲染失败也要推一把恢复状态机**。
                //
                // 设备真的丢了时，wgpu 的丢失回调**不是立刻发的**：它只在
                // `maintain`（在 submit 或 poll 时）发现「设备已作废 && 队列已空」
                // 才调用（`wgpu-core-30.0.2/src/device/resource.rs:975`）。
                // 实测：
                // 销毁设备后不 poll，等 3 秒也等不到回调。
                //
                // 正常路径下 `poll_gpu` 每轮都会看回调，回调也总会来（每帧都在 submit）。
                // 但**连续渲染失败的场景**（队列卡死、驱动拒绝提交）里，
                // 如果只靠回调，进程就永久停在「每帧打一条渲染失败」的死状态上。
                // 所以这里再兜一层：坏了就 vote 一次，下一轮 `poll_gpu` 就会开始退避重建。
                self.consecutive_render_failures += 1;
                tracing::warn!(consecutive = self.consecutive_render_failures, "渲染失败：{e}");
                if self.consecutive_render_failures >= RENDER_FAILURES_BEFORE_GIVE_UP {
                    tracing::error!(
                        consecutive = self.consecutive_render_failures,
                        "连续渲染失败达到阈值，按设备丢失处理（AC-NF2.4 兜底）"
                    );
                    self.gpu_lost.store(true, std::sync::atomic::Ordering::SeqCst);
                    self.consecutive_render_failures = 0;
                }
            }
        }
    }

    /// 画一帧真实内容（M5：封面底色 + 三按钮 + 进度条 + 频谱占位 + 歌词占位）。
    ///
    /// 文字（歌词）与真实频谱分别在 M7 / M6 接入；这里**必须仍然使用同一份
    /// `compute_layout` 输出**，否则 AC-6.* 的像素验收没有意义。
    fn build_scene(&mut self) {
        let l = self.placement.layout;
        let now = Instant::now();
        // v2.1 B4 §2.2：主题过渡期间用 from→to 颜色交叉后的主题绘制（逻辑主题已立即落地）。
        let theme = self.display_theme(now);
        // 两个开关先拷出来：下面 `scene` 已经可变借用了 `self.scene`，
        // 再读 `self.applied_config` 就是可变+不可变借用冲突（编译不过）。
        let spectrum_on = self.applied_config.spectrum.enabled;
        // 批次 2：本帧的频谱配置与封面主色在拿到 scene 的可变借用前先拷好。
        // 配置是 Copy；封面主色取「当前真正上屏的那张」（淡入结束时 cover_shown
        // 才是新图），启动还没上过封面时回退到快照，无效色由绘制模块回退前景色。
        let spectrum_config = self.applied_config.spectrum;
        let cover_accent = self
            .cover_shown
            .as_ref()
            .or(self.snapshot.artwork.as_ref())
            .map(|art| art.accent);
        // 批次 3：歌词的全部渲染设置（文本过滤 + 逐字擦亮 + 对齐居中）整份拷出来，
        // 下面 `scene` 已可变借用 `self.scene`。取 `applied_config` 而不是
        // `settings.config()`：设置改动在 `apply_settings` 落到这里后**下一帧立即生效**。
        let lyrics_config = self.applied_config.lyrics.clone();
        let lyrics_on = lyrics_config.enabled;
        // 批次 8 三修复之二：歌词「已唱」配置色的 RGB —— 主频谱的
        // `Foreground` 来源与歌词同色（用户改歌词颜色，频谱同步变）。
        // 不带 alpha：频谱柱有自己的逐图元 alpha 体系（动效档 / 底噪），
        // 这里只取色相。`Cover` 来源不受影响。
        let lyrics_lit_rgb = {
            let lit = resolve_lyric_karaoke_colors(&lyrics_config.karaoke).lit;
            [lit.r, lit.g, lit.b]
        };
        // P1-6：遮罩浓度必须先拷出来（下面 `scene` 可变借用了 `self.scene`）。
        let scrim_alpha = self.scrim.alpha();
        // P1-10：动效档同样先拷出来（`draw_bars` 要读，下面 `scene` 已可变借用）。
        let motion_tier = self.motion_tier;
        let dpi = self.placement.dpi;
        // 批次 12 真机缺陷修复：hover 时间小字在竖排任务栏上要按朝向换算坐标
        // （旋转文字层要的是最终屏幕朝向坐标；见 `orient_hover_time_rect`）。
        let hover_rotation_deg = self.placement.layout.rotation_deg;
        let hover_host_w = self.frame.width as i32;
        let hover_host_h = self.frame.height as i32;
        // 批次 5：媒体条美化（封面柔光 / 悬停上浮与轻微提亮）——状态先拷成快照。
        // 场景只剩静水：绘制几何直接用基础布局（原静水分支，逐字节不变）。
        let media_bar = self.applied_config.media_bar;
        // v2.1 §2.1 单一生效真源：先算 EffectiveRule，后续自动柔罩/字号/过渡消费它。
        let effective_ctx = meowody_core::RenderContext {
            scene: media_bar.scene,
            theme_dark: theme.dark,
            edge: self.placement.edge,
            dpi,
            material: self.applied_config.background.material,
            has_media: self.snapshot.has_session,
            backdrop_alpha: self.backdrop_fade.level(),
            motion_tier: self.motion_tier,
            high_contrast: self.high_contrast,
            reduced_transparency: self.reduced_transparency,
            playing: self.timeline.playing,
        };
        let effective = meowody_core::resolve_lyrics(&self.applied_config, &effective_ctx, &l);
        // 封面显示内缩（用户 2026-12-15「占地不变、显示小一点」）：只缩贴图与 scrim，
        // 布局/命中/hitmap 仍按 l.cover 原始占地矩形算，四周留白。
        // 批次 4a：在固定显示内缩之外，再叠加用户可微调的「封面四周留白」。
        let cover_base = cover_draw_rect(l.cover, dpi, &lyrics_config);
        let reduced_motion = motion_tier != meowody_core::appearance::MotionTier::Full;
        let hover_progress = self.cover_hover.clamp(0.0, 1.0);
        // 悬停上浮 1 Epx：只动绘制矩形（贴图 / scrim），布局与命中区不动；
        // 减少动效时不浮动（即时提亮仍保留）。
        // v2.1 B4 §3.5：`cover_lift` 改为 f32（不再 .round() 提前量化），贴图/遮罩用浮点矩形绘制。
        let cover_lift = if !reduced_motion && hover_progress > 0.0 {
            hover_progress * px_from_epx(1, dpi) as f32
        } else {
            0.0
        };
        let cover_x0 = cover_base.x as f32;
        let cover_y0 = cover_base.y as f32 - cover_lift;
        let cover_x1 = (cover_base.x + cover_base.w) as f32;
        let cover_y1 = (cover_base.y + cover_base.h) as f32 - cover_lift;
        let cover_draw = Rect::from_xywh(
            cover_x0.round() as i32,
            cover_y0.round() as i32,
            cover_base.w,
            cover_base.h,
        );
        // E1 实验与按压层/命中相关逻辑共用本帧真实封面绘制矩形（浮动后的整数包围盒）。
        self.last_cover_draw = cover_draw;
        let palette = self.cover_glow.target();
        // 批次 6：歌词海报所需的当帧快照先拷出来（下面 `scene` 已可变借用 `self.scene`）。
        // - `hover_time_alpha`：hover 时间小字当前不透明度（0..=1；同时驱动长句渐隐带 16→84 Epx）；
        // - `hover_time_text`：已缓存的 `mm:ss / mm:ss` 字符串（`None` = 不显示）；
        // - `poster_fallback`：无歌词兜底用的歌名/歌手（来自媒体快照，保留原始大小写）与
        //   「有没有曲目」判定（无会话时不画「未知歌曲」）。
        let hover_time_alpha = self.hover_time.alpha();
        let hover_time_text = self.hover_time.text().map(str::to_owned);
        let poster_fallback = PosterFallback {
            title: self.snapshot.title.clone(),
            artist: self.snapshot.artist.clone(),
            has_track: self.snapshot.has_session,
        };
        let high_contrast = self.high_contrast;
        // 歌词关闭时显式清掉动效状态：重新打开后从当前行直接 snap，不继承旧进度。
        if !should_draw_lyrics(lyrics_on) {
            self.lyric_motion.reset();
        }
        let scene = &mut self.scene;
        scene.clear();

        // 背景：一层 **alpha = 1** 的不可见底板，不是不透明底色。
        //
        // 用户要求整条浮在任务栏上、视觉上完全透明。但**不能真的 alpha = 0**：
        // `WS_EX_LAYERED` 窗口的命中测试是**逐像素按 alpha** 做的，
        // alpha = 0 的像素会把 `WM_LBUTTONDOWN` 直接放给底下的 `Shell_TrayWnd`
        // （实测 `WindowFromPoint` 在按钮上只命中 8/40 ~ 13/40 列，正是字形笔画本身）。
        //
        // 加了一层不透明底色之前，整块 host 矩形都在接鼠标；去掉底色之后，
        // 就只剩字形的实心像素能点。**这是全透明改造引入的可用性缺陷**（真机实测）。
        //
        // alpha = 1 在 8 位通道里是 1/255 ≈ 0.4%，肉眼与「完全透明」无法区分，
        // 但 DWM 与命中测试都按「非零」处理，鼠标消息就照常落到本窗口。
        // 颜色取 0（纯黑）是因为预乘之后 RGB 必须 ≤ alpha，否则会被 DWM 加亮；
        // 预乘结果下限是整像素的 `(0,0,0,1)`，在任务栏上不可见。
        // P1-7：颜色单点化——语义色收敛到 `Rgba8::HIT_TEST_SHIELD`。
        scene.push_rect(
            0,
            0,
            self.frame.width as i32,
            self.frame.height as i32,
            Rgba8::HIT_TEST_SHIELD,
        );

        // 批次 5：任务栏磨砂背景 —— 整帧预乘位图（已按主题 / 风格 / 封面烘好），
        // 画在命中底板之上、封面与文字之下；`opacity` 是淡入淡出系数。
        let backdrop_alpha = self.backdrop_fade.level();
        if backdrop_alpha > 0.0 {
            scene.push_backdrop(
                Rect::from_xywh(0, 0, self.frame.width as i32, self.frame.height as i32),
                backdrop_alpha,
            );
        }

        // z2 氛围层：封面柔光（画在封面之下）——静水唯一路径，与旧单次绘制路径逐字节一致。
        if media_bar.cover_glow {
            crate::cover_glow::draw_cover_glow(
                scene,
                &crate::cover_glow::AuraPaint {
                    cover: cover_draw,
                    theme: &theme,
                    palette,
                    glow: &self.cover_glow,
                    reduced_motion,
                    dpi,
                    hover: hover_progress,
                },
            );
        }

        // 封面：真实贴图（`sync_cover` 已把像素传到 GPU）。
        //
        // 没封面时 `sync_cover` 上传的是**占位音符图**（AC-1.4），所以有封面/没封面
        // 走的是同一条绘制路径，不写两个分支。
        //
        // 只有「纹理还没建出来」（`cover_key == 0`，启动最初几帧）时才用
        // 半透明占位色：那时 GPU 里是 1×1 白图，如果 tint 也取白色会闪一个
        // 48×48 的纯白方块。
        let tint = if self.cover_key != 0 {
            Rgba8::NEUTRAL_TINT
        } else {
            theme.cover_placeholder
        };
        // 用户 2026-12-14：封面改成**不旋转的圆角矩形**。
        // 纹理在上传时已被 `apply_round_rect_mask` 裁成圆角矩形（软边），
        // 这里直接轴对齐贴图即可 —— 不再 `push_image_rotated`，也不再转位置。
        // 命中测试不受影响：点封面切歌暂停靠的是 hitmap 里的 Cover 命中区，
        // 与绘制方式无关（见 `handle_input` / `ring_click_toggles_playback` 系列测试）。
        // 批次 5 + v2.1 B4 §3.5：悬停上浮 1 Epx 用浮点矩形绘制（不再提前取整成整数像素）。
        // 悬停反馈 = 上浮 + 贴图整体轻微提亮（只乘采样 RGB，透明底占位图的透明区域不受影响）。
        scene.push_image_boost_f32(
            cover_x0,
            cover_y0,
            cover_x1,
            cover_y1,
            tint,
            cover_hover_boost(hover_progress),
        );

        // v2.1 B4 §3.5：封面基础按压反馈 —— 按下即在封面贴图上叠黑 α≈26/255 的均匀压暗层。
        // 按下瞬间 `cover_press=1`（Reduced 也是同一静态压暗）；松开 Full τ≈40ms 指数恢复。
        let press_alpha = (COVER_PRESS_DIM_ALPHA * self.cover_press.clamp(0.0, 1.0))
            .round()
            .clamp(0.0, 255.0) as u8;
        if press_alpha > 0 {
            let radius =
                (cover_base.w.min(cover_base.h) as f32 * meowody_core::appearance::COVER_CORNER_RATIO).max(1.0);
            scene.push_round_rect_f32(
                cover_x0,
                cover_y0,
                cover_x1,
                cover_y1,
                radius,
                Rgba8::BLACK.with_alpha(press_alpha),
            );
        }

        // P1-6 暂停 scrim：盖在封面之上 —— 让暂停态「整体变暗」。
        //
        // 形状与封面一致（圆角矩形，圆角比例同 `COVER_CORNER_RATIO`），
        // 颜色取主题表面色（深色=深灰、浅色=浅白），浓度由状态机给出。
        // alpha=0 时 `push_round_rect` 内部直接返回，静止播放路径零开销。
        if scrim_alpha > 0 {
            let radius =
                (cover_base.w.min(cover_base.h) as f32 * meowody_core::appearance::COVER_CORNER_RATIO).max(1.0);
            scene.push_round_rect_f32(
                cover_x0,
                cover_y0,
                cover_x1,
                cover_y1,
                radius,
                theme.surface.with_alpha(scrim_alpha),
            );
        }

        // v2.2 L0：柔罩矩形只并入「本帧实际可见」的下一行（净化后为空 / 海报缺歌手不算）。
        let scrim_next_visible = lyrics_next_row_visible(
            &self.lyrics_bundle,
            self.timeline.position,
            LyricsDisplayOptions::from(&lyrics_config.text),
            &poster_fallback,
        );
        // v2.2 L0：自动柔罩在频谱与歌词之前；不乘 backdrop_alpha。
        if should_draw_lyrics(lyrics_on) && effective.legibility.scrim.alpha > 0.001 {
            let rect = lyrics_scrim_rect(l, scrim_next_visible);
            crate::lyric_poster::draw_lyric_scrim_dpi(scene, dpi, rect, effective.legibility.scrim, 1.0, 1.0);
        }

        // 进度环已按用户 2026-12-14 裁决**删除**（连同直线进度条一起）。
        // 环不再绘制、也不再交互；点封面任意位置仍是「切歌暂停」。

        // 频谱（M6：真实 WASAPI loopback + FFT 驱动）
        //
        // **必须看配置开关**。关掉「显示频谱」时连柱都不画 —— 之前这里无条件
        // `draw_bars`，设置里关掉之后频谱照样画（诊断还报「活动=true」），
        // 用户看到的开关是假的。
        // v11：主频谱为原有六种样式，照 `spectrum.enabled` 与所选样式独立绘制。
        if should_draw_spectrum(spectrum_on) {
            // 批次 2：六种样式共用这一个无状态入口。样式/高度/取色每帧现读配置，
            // 所以切换只影响下一帧的几何，不丢当前 bars、不重建 GPU、不闪。
            crate::spectrum_view::draw_spectrum(
                scene,
                &crate::spectrum_view::SpectrumPaint {
                    rect: l.spectrum,
                    bars: &self.bars,
                    config: spectrum_config,
                    theme,
                    cover_accent,
                    // 批次 8 三修复之二：`Foreground` 来源改跟歌词「已唱」配置色，
                    // 优先级高于主题前景色；`Cover` 来源仍取封面主色。
                    foreground_rgb: Some(lyrics_lit_rgb),
                    dpi: self.placement.dpi,
                    tier: motion_tier,
                    edge: self.placement.edge,
                },
            );
        }

        // 歌词两行（M7：cosmic-text 排版 + glyphon 上屏）
        if should_draw_lyrics(lyrics_on) {
            let display = LyricsDisplayOptions::from(&lyrics_config.text);
            let mut style = LyricsStyleOptions::from(&lyrics_config);
            // v2.1：横排当前行右缘渐隐统一读取配置 `lyric_edge_fade_epx`（0 生效为 0，
            // 不再被强制 16 Epx）；hover 时间显示时取 max(config, 16→84 Epx 展开)。
            let base_edge_fade_epx = f32::from(lyrics_config.spacing.lyric_edge_fade_epx);
            style.hover_fade_epx = if hover_time_alpha > 0.0 {
                base_edge_fade_epx.max(crate::lyric_poster::hover_band_epx(hover_time_alpha))
            } else {
                base_edge_fade_epx
            };
            // v2.2 L0：自动柔罩主保护，配置来自 EffectiveRule（渲染在 z3）。
            style.scrim = effective.legibility.scrim;
            let font_px = effective.font_px;
            build_lyrics_with_motion(
                scene,
                l,
                theme,
                dpi,
                self.timeline.position,
                &self.lyrics_bundle,
                self.timeline.playing,
                font_px,
                display,
                style,
                &poster_fallback,
                &mut self.lyric_motion,
                Instant::now(),
                motion_tier,
            );
        }

        // 批次 6：hover 时间小字（`lyrics.hover_time`，默认关）—— 指针停在媒体条/封面上
        // 连续 400ms 后淡入、移出 200ms 淡出；只画在歌词右侧、无底板、不拦输入，
        // 不参与歌词两行与对齐/滚动。画在歌词之后、hover 底板之前。
        if let Some(time_text) = hover_time_text.as_deref() {
            crate::lyric_poster::draw_hover_time(
                scene,
                time_text,
                dpi,
                media_bar.scene,
                theme.dark,
                high_contrast,
                hover_time_alpha,
                hover_rotation_deg,
                hover_host_w,
                hover_host_h,
            );
        }
    }

    /// 打印诊断信息（AC-NF5.1）。
    /// 诊断文本（AC-NF5.1 要求的那几项，设置窗口里显示并支持导出）。
    ///
    /// 与 [`Self::dump_diagnostics`] 共用同一份数据，避免「屏幕上写诊断 A、
    /// 导出的文件写诊断 B」这种对不上的情况。
    /// 设置窗口「诊断」多行框里的文本（AC-NF5.1）。
    ///
    /// **必须用 `\r\n` 换行**：Win32 的多行 `EDIT` 控件只把 `\r\n` 当换行，
    /// 单独的 `\n` 会被当成普通字符丢掉换行——实测那样所有行会挤成一行
    /// （第一版就是这样）。
    fn diagnostics_text(&self) -> String {
        let device_id = meowody_win::taskbar::device_id_of(self.taskbar.hwnd).unwrap_or_else(|| "<未知>".into());
        let mut out = String::new();
        out.push_str(&format!("Meowody {}\r\n", meowody_win::version_string()));
        out.push_str(&format!(
            "装配方向：{:?}（旋转 {}°）\r\n",
            self.placement.edge, self.placement.layout.rotation_deg
        ));
        out.push_str(&format!("任务栏 DPI：{}\r\n", self.placement.dpi));
        out.push_str(&format!(
            "任务栏客户区：({},{}) {}x{} Px\r\n",
            self.placement.tray_client.x,
            self.placement.tray_client.y,
            self.placement.tray_client.w,
            self.placement.tray_client.h
        ));
        out.push_str(&format!("任务栏 DeviceID：{device_id}\r\n"));
        out.push_str(&format!(
            "host 尺寸：{}x{} Px（{}x{} Epx）\r\n",
            self.frame.width,
            self.frame.height,
            meowody_core::epx_from_px(self.placement.host_len_px, self.placement.dpi),
            meowody_core::epx_from_px(self.placement.host_thickness_px, self.placement.dpi)
        ));
        out.push_str(&format!("是否降级：{}\r\n", self.placement.degraded));
        out.push_str(&format!("已渲染帧数：{}\r\n", self.frames));
        out.push_str(&format!("唤醒次数：{}\r\n", self.wake_count));
        let refresh_source = match self.frame_clock.source() {
            meowody_win::wait::RefreshSource::Dwm => "DWM 合成时序",
            meowody_win::wait::RefreshSource::DisplaySettings => "显示器设置",
            meowody_win::wait::RefreshSource::Fallback => "回退 60 Hz",
        };
        out.push_str(&format!(
            "显示刷新率：{} Hz（来源：{refresh_source}；高精度定时器：{}）\r\n",
            self.frame_clock.refresh_hz(),
            if self.high_res_timer { "开" } else { "关" }
        ));
        // 当前统计窗口（若刚出过帧不足 1 秒，用已渲染帧数折算；空闲更久则显示 0）。
        let fps_window_secs = self.fps_window_start.elapsed().as_secs_f32();
        let current_fps = if fps_window_secs >= 0.2 {
            self.fps_window_frames as f32 / fps_window_secs
        } else {
            self.measured_fps
        };
        out.push_str(&format!(
            "渲染帧率：{:.1} fps（目标跟随显示刷新率 {} Hz；短窗口 {:.1} fps）\r\n",
            current_fps,
            self.frame_clock.refresh_hz(),
            self.measured_fps
        ));
        out.push_str(&format!("GPU：{}\r\n", self.gpu.adapter_name()));
        out.push_str(&format!(
            "GPU 设备丢失次数：{}（已重建 {} 次）\r\n",
            self.gpu_watch.count(),
            self.gpu_watch.rebuilds()
        ));
        // AC-NF1.3：工作集与私有提交量都要报。
        //
        // 只报工作集是**误导性的**——它被 `EmptyWorkingSet` 修剪过，
        // 显示 1~2 MB 会让人以为进程只占这么点。真正占用的物理内存
        // 要看私有提交量，而它不受修剪影响。两个数字一起给才诚实。
        let ws = meowody_win::memory::working_set_bytes()
            .map_or_else(|| "<读取失败>".to_owned(), meowody_win::memory::mib_string);
        let private = meowody_win::memory::private_bytes()
            .map_or_else(|| "<读取失败>".to_owned(), meowody_win::memory::mib_string);
        out.push_str(&format!("工作集：{ws}（已修剪）\r\n"));
        out.push_str(&format!("私有提交：{private}\r\n"));
        if let Some((before, after)) = self.last_trim_report {
            out.push_str(&format!(
                "上次修剪：{} → {}\r\n",
                meowody_win::memory::mib_string(before),
                meowody_win::memory::mib_string(after)
            ));
        }
        out.push_str(&format!(
            "频谱：{} 柱，活动={}，静音={}\r\n",
            self.bars.count,
            self.audio.as_ref().is_some_and(|a| a.is_active()),
            self.bars.is_silent()
        ));
        // AC-NF5.1 明确要求 FFT 尺寸与采样率。它们不是「内部细节」：
        // 用户报「频谱不对」时，先看这两个数就知道问题出在频段划分还是采集。
        if let Some(audio) = &self.audio {
            out.push_str(&format!(
                "频谱参数：FFT {} 点，采样率 {} Hz，帧数 {}\r\n",
                audio.fft_size(),
                audio.sample_rate(),
                audio.produced()
            ));
            // 批次 2：采集源 / 实际生效源 / 回落原因 / 媒体 PID（独立新增行，兼容旧证据）。
            out.push_str(&format!("频谱采集：{}\r\n", audio.capture_status_line()));
        }
        let (scene_line, custom_line) = scene_look_summary_lines(&self.applied_config.media_bar);
        out.push_str(&scene_line);
        out.push_str("\r\n");
        out.push_str(&custom_line);
        out.push_str("\r\n");
        {
            // 批次 2：新增一行，不改已有「频谱：」/「频谱参数：」格式（旧验收按原样核对）。
            let c = self.applied_config.spectrum;
            out.push_str(&format!(
                "频谱样式：{}（{}），高度 {}%，灵敏度 {}%，采样 {} Hz，相对增益={}，取色={}，采集源={}\r\n",
                c.style.label(),
                c.style.as_str(),
                c.height_percent,
                c.sensitivity_percent,
                c.sample_hz,
                c.relative_gain,
                c.color_source.label(),
                c.capture_source.label(),
            ));
        }
        // AC-NF5.1 要求「重建耗时」。取**最近一次**，而不是累计平均：
        // 用户感知的是「刚才那次卡了多久」，平均值会把一次 800ms 摊薄成 3ms。
        out.push_str(&format!("最近一次重建：{}\r\n", self.last_rebuild_summary()));
        out.push_str(&format!(
            "歌词：有结果={}，行数={}，来源={}\r\n",
            self.lyrics_bundle.has_lyrics(),
            self.lyrics_bundle.lyrics.lines.len(),
            self.lyrics_bundle.source.map(|s| s.display_name()).unwrap_or("<无>")
        ));
        // 「定性无歌词」单独一行，不改上面那行的格式 ——
        // AC-NF5.1 与 AC-6.4 是按原样字符串核对的，
        // 在行尾追加字段会让那些证据对不上。新增信息就新增一行。
        out.push_str(&format!(
            "  定性无歌词：{}（true = 源站明确表示没有，不会再重试）\r\n",
            self.lyrics_bundle.no_lyrics_confirmed
        ));
        {
            let t = &self.settings.config().lyrics.text;
            out.push_str(&format!(
                "  文本规则：署名过滤={} 占位过滤={} 假名注音隐藏={} 括号标注隐藏={}\r\n",
                t.filter_credits, t.filter_placeholders, t.hide_kana_annotations, t.hide_bracket_annotations
            ));
        }
        {
            // 歌词升级 L6：来源/本地库/双语配置摘要（不打印本机目录路径）。
            let l = &self.settings.config().lyrics;
            out.push_str(&format!(
                "  歌词来源：启用={:?} 优先级={:?} 规则={:?} 逐字优先={} v2管线={} 重试预算={}\r\n",
                l.sources.enabled,
                l.sources.priority,
                l.sources.online_rule,
                l.sources.prefer_word_by_word,
                l.pipeline_v2,
                if l.retry_budget == 0 {
                    10
                } else {
                    l.retry_budget.min(10)
                },
            ));
            out.push_str(&format!(
                "  本地歌词库：模式={:?} 目录数={} 译文音译并存={}\r\n",
                l.local.mode,
                l.local.directories.len(),
                l.bilingual.keep_translation_with_romanization,
            ));
        }
        out.push_str(&lyrics_line_diagnostics(&self.lyrics_bundle));
        // 批次 6：无歌词结果持久缓存状态（独立新增行，不改上面已有格式；不打印路径，遵守 AC-NF5.3）。
        out.push_str(&format!(
            "  无歌词缓存：启用={}，条目={}\r\n",
            self.no_lyrics_cache.is_enabled(),
            self.no_lyrics_cache.len()
        ));
        // 歌词升级 L6：worker 健康 / 取词 State / 冷却与重试 / 源站延迟（结构化契约 + 渲染文本）。
        {
            let handle = self.lyrics.as_ref().and_then(|worker| worker.handle());
            let status = handle.map(|handle| handle.status()).unwrap_or_default();
            let state = match status.state.as_str() {
                "取词中" | "在途" | "临时结果" | "旧管线取词中" => {
                    meowody_lyrics::diagnostics::State::Pending
                }
                "冷却中" => meowody_lyrics::diagnostics::State::CoolingDown {
                    remaining_ms: status.cooldown_ms,
                },
                "重试耗尽" => meowody_lyrics::diagnostics::State::Exhausted,
                "已暂停" => meowody_lyrics::diagnostics::State::Paused,
                "跳过" => meowody_lyrics::diagnostics::State::Disabled,
                "完成" | "已缓存" | "旧管线完成" => {
                    if self.lyrics_bundle.has_lyrics() {
                        meowody_lyrics::diagnostics::State::Available {
                            format: self
                                .lyrics_bundle
                                .format
                                .unwrap_or(meowody_lyrics::af_lyrics::Format::Lrc),
                            content: self.lyrics_bundle.content,
                            line_count: self.lyrics_bundle.lyrics.lines.len(),
                        }
                    } else if self.lyrics_bundle.no_lyrics_confirmed {
                        meowody_lyrics::diagnostics::State::ConfirmedNoLyrics
                    } else {
                        meowody_lyrics::diagnostics::State::Idle
                    }
                }
                _ => meowody_lyrics::diagnostics::State::Idle,
            };
            let snapshot = meowody_lyrics::diagnostics::Snapshot {
                track: self.snapshot.has_session.then(|| meowody_lyrics::diagnostics::Target {
                    session_key: format!("{} - {}", self.snapshot.title, self.snapshot.artist),
                    generation: self.snapshot.generation,
                }),
                state,
            };
            let health = meowody_lyrics::diagnostics::WorkerHealth {
                alive: handle.is_some_and(|handle| handle.is_alive()),
                busy: handle.is_some_and(|handle| handle.is_busy()),
                completed: handle.map(|handle| handle.completed()).unwrap_or(0),
                consecutive_failures: self.lyrics_request_gate.fail_streak().min(u8::MAX as u32) as u8,
                skip_reason: None,
                last_error: None,
            };
            let sources: Vec<meowody_lyrics::diagnostics::SourceTestResult> = status
                .sources
                .iter()
                .map(|stat| meowody_lyrics::diagnostics::SourceTestResult {
                    source_id: stat.source.clone(),
                    reachable: stat.last_reachable,
                    used_proxy: false,
                    latency_ms: stat.last_latency_ms,
                    detail: Some(format!(
                        "尝试{} 成功{} 失败{}",
                        stat.attempts, stat.successes, stat.failures
                    )),
                })
                .collect();
            out.push_str("  歌词取词状态：\r\n");
            out.push_str(&meowody_lyrics::diagnostics::render_text(&snapshot, &health, &sources));
            if let Some(handle) = handle {
                out.push_str(&format!("  歌词工作线程摘要：{}\r\n", handle.summary()));
            }
        }
        // M-21：日志丢行计数必须进诊断——「日志里没有线索」不能成为排查死角。
        out.push_str(&format!(
            "  日志：写入失败（丢行）累计={}\r\n",
            crate::logging::write_failures()
        ));
        // 进度条：AC-NF5.1 要求「进度等状态」可导出。
        // 这里把三态的判定输入全部打出来——排查「为什么不显示进度条」时
        // 不用再去猜是哪个条件没满足。
        let (elog_lines, elog_ok, elog_dead) = self.elog.as_ref().map(|w| w.stats()).unwrap_or((0, false, false));
        out.push_str(&format!(
            "进度条：形态={:?} 位置={}.{:03}s 总长={}.{:03}s\r\n",
            self.progress_display(),
            self.timeline.position.as_secs(),
            self.timeline.position.subsec_millis(),
            self.timeline.duration.as_secs(),
            self.timeline.duration.subsec_millis(),
        ));
        out.push_str(&format!(
            "  判定输入：has_session={} playing={} has_duration={}\r\n",
            self.snapshot.has_session,
            self.timeline.playing,
            self.timeline.has_duration(),
        ));
        out.push_str(&format!(
            "  网易云 elog：通道={} 已解析行={} 曾可用={} 线程死亡={} songId={}\r\n",
            if self.elog.is_some() { "可用" } else { "不可用" },
            elog_lines,
            elog_ok,
            elog_dead,
            self.elog_song_id().unwrap_or_else(|| "<无>".into()),
        ));
        if let Some(st) = self.elog_state() {
            let now = now_uptime_ms();
            out.push_str(&format!(
                "  elog 播放时钟：play={:?} waiting_audio_start={} audio_start_fallback={} audio_loaded_uptime_ms={:?} audio_started_uptime_ms={:?} last_leave_buffering_uptime_ms={:?} buffering_since_uptime_ms={:?} pending_audio_start_uptime_ms={:?} position_at_now={}ms\r\n",
                st.play,
                st.waiting_audio_start,
                st.audio_start_fallback,
                st.audio_loaded_uptime_ms,
                st.audio_started_uptime_ms,
                st.last_leave_buffering_uptime_ms,
                st.buffering_since_uptime_ms,
                st.pending_audio_start_uptime_ms,
                st.position_at(now).as_millis(),
            ));
            let verdict = match self.elog_song_id_verdict() {
                Some(Ok(id)) => format!("accepted songId={id}"),
                Some(Err(reason)) => format!("rejected={reason:?}"),
                None => "no-channel".to_owned(),
            };
            out.push_str(&format!(
                "  elog songId 门控：{verdict}（来源AUMID={}，元信息 id={:?} 标题={:?} 歌手={:?} track_duration_ms={}）\r\n",
                self.snapshot.source_app_id,
                st.track_meta_id,
                st.track_title,
                st.track_artists,
                st.track_duration_ms,
            ));
        }
        out.push_str(&format!("  歌词带回时长：{} ms\r\n", self.lyrics_bundle.duration_ms));
        {
            let elog_ms = self
                .elog_state()
                .filter(|_| self.snapshot.source_app_id.to_ascii_lowercase().contains("cloudmusic"))
                .and_then(|st| st.current_track_duration())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let smtc_ms = self.snapshot.timeline.duration.as_millis() as u64;
            let lyrics_ms = self.lyrics_bundle.duration_ms;
            let actual_ms = self.timeline.duration.as_millis() as u64;
            let source = if actual_ms == 0 {
                "none"
            } else if smtc_ms != 0 && actual_ms == smtc_ms {
                "smtc"
            } else if elog_ms != 0 && actual_ms == elog_ms {
                "elog_track"
            } else if lyrics_ms != 0 && actual_ms == lyrics_ms {
                "lyrics"
            } else {
                "unknown"
            };
            out.push_str(&format!(
                "  总时长来源：{source}（SMTC={smtc_ms} ms，elog track={elog_ms} ms，歌词={lyrics_ms} ms，实际={actual_ms} ms）\r\n"
            ));
        }
        out.push_str(&format!(
            "会话：{} / {} / {:?}\r\n",
            self.snapshot.title, self.snapshot.artist, self.snapshot.state
        ));
        let worker_health = self.worker.as_ref().map(SessionWorker::health).unwrap_or_default();
        out.push_str(&smtc_worker_diagnostics_line(&worker_health));
        out.push_str("\r\n");
        out.push_str(&monotonic_clock_diagnostics_line(clock::is_fallback()));
        out.push_str("\r\n");
        // A-6 外观可调项：新增行，不改上面任何已有行的格式
        // （A-6：AC-NF5.1 按原样字符串核对，加字段不许改已有行）。
        {
            let c = self.settings.config();
            out.push_str(&format!(
                "  可调项：字号={}（下一行 {}）图标避让={}\r\n",
                c.lyric_cur_epx,
                c.lyric_next_epx(),
                c.avoid_icons
            ));
        }
        // 批次 6：全局快捷键（新增行，不改上面任何已有行）。总开关状态 + 实际注册成功的
        // 数量 + 未注册的键与原因（被占用 / 错误码）；用户报「按了没反应」时不用翻日志。
        out.push_str(&format!("{}\r\n", self.hotkeys.status_line()));
        out
    }

    fn dump_diagnostics(&self) {
        let device_id = meowody_win::taskbar::device_id_of(self.taskbar.hwnd).unwrap_or_else(|| "<未知>".into());
        // AC-NF1.6「诊断页可分别关闭」：`diagnostics.to_log` 关掉后不再往日志里写。
        // 注意**只关日志，不关导出**——用户手动点「导出诊断」时仍然要拿到内容，
        // 否则关掉开关就再也拿不到诊断，那就不是"可分别关闭"而是"永久失去"。
        if self.applied_config.diagnostics.to_log {
            tracing::info!(
                dpi = self.placement.dpi,
                edge = ?self.placement.edge,
                taskbar_client = format!("({},{}) {}x{}", self.placement.tray_client.x, self.placement.tray_client.y, self.placement.tray_client.w, self.placement.tray_client.h),
                device_id = %device_id,
                host = format!("{}x{}", self.frame.width, self.frame.height),
                host_epx = format!("{}x{}", meowody_core::epx_from_px(self.placement.host_len_px, self.placement.dpi), meowody_core::epx_from_px(self.placement.host_thickness_px, self.placement.dpi)),
                degraded = self.placement.degraded,
                frames = self.frames,
                adapter = self.gpu.adapter_name(),
                "诊断"
            );
        }
        println!(
            "诊断: edge={:?} dpi={} 任务栏=({},{}) {}x{} DeviceID={} host={}x{}px ({}x{} Epx) 降级={} 已渲染 {} 帧 GPU={}",
            self.placement.edge,
            self.placement.dpi,
            self.placement.tray_client.x,
            self.placement.tray_client.y,
            self.placement.tray_client.w,
            self.placement.tray_client.h,
            device_id,
            self.frame.width,
            self.frame.height,
            meowody_core::epx_from_px(self.placement.host_len_px, self.placement.dpi),
            meowody_core::epx_from_px(self.placement.host_thickness_px, self.placement.dpi),
            self.placement.degraded,
            self.frames,
            self.gpu.adapter_name(),
        );

        // AC-NF5.1「诊断**可导出**」：光打日志不叫可导出——用户看不到本进程的日志
        // 文件在哪，也没法把它发给别人。这里写一份独立的文本文件并回报路径。
        match self.write_diagnostics_file() {
            Ok(path) => {
                tracing::info!(path = %crate::logging::RedactedPath(&path), "诊断已导出");
                println!("诊断已导出：{}", path.display());
            }
            Err(e) => {
                // 导出失败不是致命错误：上面那份日志与 stdout 已经写出来了。
                tracing::warn!("诊断导出失败（日志里仍有完整内容）：{e}");
                println!("诊断导出失败：{e}（日志里仍有完整内容）");
            }
        }
    }

    /// 把 [`Self::diagnostics_text`] 写成 `%LOCALAPPDATA%\Meowody\diagnostics-<时间戳>.txt`。
    ///
    /// 文件名带时间戳而不是覆盖同一个文件：用户连按两次「导出诊断」时，
    /// 后一次不该把前一次（可能是出问题那一刻的快照）冲掉。
    ///
    /// v2.2 P2-9：时间戳原来只到**秒**，同秒内连按两次会算出同一个文件名，
    /// `fs::write` 直接把前一份冲掉 —— 与上面这句注释自相矛盾。
    /// 现在时间戳到毫秒，并且落盘用「新建、撞名就换下一个序号」的方式，
    /// **绝不覆盖**任何已有文件（见 [`write_diagnostics_into`]）。
    fn write_diagnostics_file(&self) -> std::io::Result<std::path::PathBuf> {
        let dir = crate::config::config_dir();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        // 前面加一行时间：文件可能事后才被打开，脱离日志上下文时这一行是关键。
        let age = meowody_win::memory::process_age().map(|a| format!("进程已运行 {:.1} 秒", a.as_secs_f64()));
        let mut body = String::new();
        body.push_str("Meowody 诊断信息\r\n");
        body.push_str("================\r\n");
        if let Some(age) = age {
            body.push_str(&age);
            body.push_str("\r\n");
        }
        body.push_str(&self.diagnostics_text());
        write_diagnostics_into(&dir, (now.as_secs(), now.subsec_millis()), body.as_bytes())
    }
}

/// 诊断导出的文件名（v2.2 P2-9）：时间戳到**毫秒**；同毫秒撞名时追加 `-2` / `-3` ……
///
/// 第一次导出保持 `diagnostics-<时间戳>.txt` 的形态（设置页状态文案「已请求导出诊断：
/// 完整快照将写入配置目录下的 diagnostics-<时间戳>.txt。」仍然成立）。
fn diagnostics_file_name(stamp_secs: u64, stamp_millis: u32, seq: u32) -> String {
    if seq <= 1 {
        format!("diagnostics-{stamp_secs}.{stamp_millis:03}.txt")
    } else {
        format!("diagnostics-{stamp_secs}.{stamp_millis:03}-{seq}.txt")
    }
}

/// 在 `dir` 里**新建**一个诊断文件并写入 `body`，绝不覆盖已有文件（v2.2 P2-9）。
///
/// 撞名（`AlreadyExists`）就换下一个序号重试；用 `create_new` 而不是 `fs::write`，
/// 所以「同秒 / 同毫秒连按两次导出」不会把前一份（可能是出问题那一刻的快照）冲掉。
fn write_diagnostics_into(
    dir: &std::path::Path,
    stamp: (u64, u32),
    body: &[u8],
) -> std::io::Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    for seq in 1..=999u32 {
        let path = dir.join(diagnostics_file_name(stamp.0, stamp.1, seq));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                use std::io::Write as _;
                file.write_all(body)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "诊断文件序号用尽（同一毫秒内导出超过 999 次）",
    ))
}

/// [`elog_song_id_gate`] 拒绝采用 elog songId 的原因（供 debug 日志）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElogSongIdReject {
    /// 当前会话的 AUMID 不是网易云源（`netease-synth.exe` 等合成源不算）。
    NotNetease,
    /// elog 里没有 songId / 写入时刻，或没有可用来确认归属的当前曲目元信息。
    Missing,
    /// elog 元信息里的曲目（id / 标题 / 歌手）与 SMTC 当前曲目不一致：
    /// 真正的残留，或切歌瞬间 elog 还停在上一首。
    TrackMismatch,
    /// elog 的 songId 事件发生在「现在」之后 ⇒ 是上一次开机留下的（uptime 不同源）。
    FutureUptime,
    /// elog 没有在播曲目（`play == Unknown`）或 SMTC 还没给出曲目标题/歌手。
    NoTrack,
}

/// elog 的 songId 能不能当作**当前曲目**的强主键（v2.2 P2-8）。
///
/// 判据（任一不满足即拒绝）：
/// 1. 当前会话的 AUMID 必须解析为网易云源（[`meowody_lyrics::source_for_aumid`]）；
/// 2. elog 里必须有 songId、它的写入时刻（`ElogState::song_id_uptime_ms`），
///    以及来自 `playOneTrackInPlayingList` / `checkPlayPrivilege` 的**当前曲目元信息**；
/// 3. 写入时刻不得晚于「现在」（否则是上一次开机留下的，uptime 不同源）；
/// 4. elog 处于在播状态（`play != Unknown`；`exitApp` 会把整份状态清空）；
/// 5. 元信息里的 track id 必须与 songId 相同，标题 / 歌手规范化后必须与 SMTC
///    当前曲目一致（大小写、空白、全半角、括号与常见标点差异不影响比较）。
///
/// # 为什么不再按「早于 SMTC 曲目出现时刻」判残留
///
/// 旧实现要求 `song_uptime + 10s >= track_seen`。Meowody 启动时若网易云早已在播，
/// `track_seen` 是本进程第一次看到标题的时刻，必然比 elog 的 load 晚几分钟，
/// 于是**当前曲目**被误判为残留（songId 永远拿不到，只剩标题搜索：时长缺失、
/// 还可能选中伴奏版）。真实残留（上一次网易云会话写入的旧曲、`exitApp` 之后的旧
/// load）在冷回放时状态与当前 SMTC 标题/歌手对不上，用元信息比对即可可靠拒绝；
/// 「切歌瞬间 SMTC 先变、elog 还停在旧曲」同理会被判 `TrackMismatch`，宁可不带 id
/// 等下一轮，也绝不把旧曲强主键安到新曲上。
///
/// # 已知取舍
///
/// 元信息尚未到达（或该客户端版本不写这两类事件）时无法确认归属，宁可退回
/// 标题+歌手匹配；网易云实际日志里元信息先于 load 到达，冷启动尾部也能回放出来。
fn elog_song_id_gate(
    aumid: &str,
    state: &meowody_media::ElogState,
    title: &str,
    artist: &str,
    now_uptime_ms: u64,
) -> Result<String, ElogSongIdReject> {
    if meowody_lyrics::source_for_aumid(aumid) != Some(meowody_lyrics::LyricSource::Netease) {
        return Err(ElogSongIdReject::NotNetease);
    }
    let Some(song_id) = state.song_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(ElogSongIdReject::Missing);
    };
    let Some(song_uptime) = state.song_id_uptime_ms else {
        return Err(ElogSongIdReject::Missing);
    };
    if song_uptime > now_uptime_ms {
        return Err(ElogSongIdReject::FutureUptime);
    }
    if state.play == meowody_media::ElogPlayState::Unknown {
        return Err(ElogSongIdReject::NoTrack);
    }
    let smtc_title = normalize_track_text(title);
    let smtc_artist = normalize_track_text(artist);
    if smtc_title.is_empty() && smtc_artist.is_empty() {
        return Err(ElogSongIdReject::NoTrack);
    }

    // 归属确认：只认 playOneTrackInPlayingList / checkPlayPrivilege 解析出的、
    // 与当前 songId 对应的元信息；缺失（旧残留 / exitApp / 还没到）一律不放行。
    let Some(meta_id) = state.track_meta_id.as_deref() else {
        return Err(ElogSongIdReject::Missing);
    };
    if meta_id.trim() != song_id {
        return Err(ElogSongIdReject::TrackMismatch);
    }
    if state
        .track_meta_uptime_ms
        .is_some_and(|meta_uptime| meta_uptime > now_uptime_ms)
    {
        return Err(ElogSongIdReject::FutureUptime);
    }
    let elog_title = normalize_track_text(&state.track_title);
    let elog_artists = state.track_artists.as_str();
    if elog_title.is_empty() && normalize_track_text(elog_artists).is_empty() {
        return Err(ElogSongIdReject::Missing);
    }
    if !smtc_title.is_empty() && !elog_title.is_empty() && smtc_title != elog_title {
        return Err(ElogSongIdReject::TrackMismatch);
    }
    if !smtc_artist.is_empty() && !state.track_artists.trim().is_empty() && !artist_matches(artist, elog_artists) {
        return Err(ElogSongIdReject::TrackMismatch);
    }
    Ok(song_id.to_string())
}

/// 曲名 / 歌手比对用的规范化：全半角与大小写归一，去掉空白、括号与标点。
///
/// 只保留字母（含汉字）与数字，因此 `爱似水仙(盛开在冬天的水仙)` 与
/// `爱似水仙（盛开在冬天的水仙）` 等价，但缺少 `伴奏` 的普通版**不会**与
/// 伴奏版等价（版本词是汉字，必须参与比较）。
fn normalize_track_text(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        let half = match ch {
            '\u{3000}' => ' ',
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
            _ => ch,
        };
        if half.is_alphanumeric() {
            for lower in half.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

/// 歌手列表的比对：SMTC 与 elog 可能用不同的分隔符/顺序写多位歌手。
///
/// 先比整串规范化结果；再按常见分隔符拆成单人 token，要求 SMTC 的每一位
/// 都能在 elog 一侧找到（支持 `A / B`、`A、B`、`A_B`、`A & B`、`B feat. A` 等写法）。
fn artist_matches(smtc_artist: &str, elog_artists: &str) -> bool {
    let smtc_whole = normalize_track_text(smtc_artist);
    let elog_whole = normalize_track_text(elog_artists);
    if smtc_whole.is_empty() || elog_whole.is_empty() {
        return true;
    }
    if smtc_whole == elog_whole || elog_whole.contains(&smtc_whole) || smtc_whole.contains(&elog_whole) {
        return true;
    }
    let split = |text: &str| -> Vec<String> {
        text.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '/' | ',' | '，' | '、' | '&' | ';' | '；' | '_' | '·' | '•' | '+' | '×'
                )
        })
        .map(normalize_track_text)
        .filter(|token| !token.is_empty())
        .collect()
    };
    let wanted = split(smtc_artist);
    let have = split(elog_artists);
    !wanted.is_empty()
        && !have.is_empty()
        && wanted.iter().all(|needle| {
            have.iter()
                .any(|token| token.contains(needle.as_str()) || needle.contains(token.as_str()))
        })
}

/// 用门控后的 songId 组装当前曲目身份（v2.2 P2-8；抽成纯函数以便单测「请求不带 songId」）。
fn track_identity_from(
    aumid: &str,
    elog: Option<&meowody_media::ElogState>,
    _track_seen_uptime_ms: Option<u64>,
    now_uptime_ms: u64,
    title: &str,
    artist: &str,
) -> meowody_lyrics::TrackIdentity {
    let song_id = elog.and_then(|state| elog_song_id_gate(aumid, state, title, artist, now_uptime_ms).ok());
    meowody_lyrics::TrackIdentity::new(song_id, title, artist)
}

fn scene_look_summary_lines(media_bar: &meowody_core::config::MediaBarConfig) -> (String, String) {
    let scene = media_bar.scene;
    let customized = !media_bar.cover_glow;
    let custom_text = if customized {
        format!("已自定义 · 基于{}", scene.label())
    } else {
        "未自定义".to_owned()
    };
    (
        format!("媒体条风格：{}（{}）", scene.label(), scene.as_str()),
        format!("场景自定义状态：{custom_text}"),
    )
}

fn should_refresh_diagnostics(
    native_visible: bool,
    web_visible: bool,
    enabled: bool,
    elapsed: Option<Duration>,
) -> bool {
    (native_visible || web_visible) && enabled && elapsed.is_none_or(|t| t >= Duration::from_secs(1))
}

/// 封面指纹：`(宽, 高, 字节数, 首/中/尾各 64 字节的滚动哈希)`。
///
/// # 为什么不是完整哈希
///
/// 完整哈希要扫 36 KB；20 Hz 下是 720 KB/s 的内存带宽，对一个常驻工具不值得。
/// 采样 192 字节足以区分「换了一张封面」——同一首歌的封面不会只差中间几个像素。
///
/// 选 `0` 作为哨兵值：真实指纹几乎不可能为 0，而且 `Session::cover_key`
/// 用 `0` 表示「当前没有封面」，两者语义能对上。万一撞上，代价只是
/// 一次不必要的重传（下一轮就会算出非零），不会画错。
fn artwork_fingerprint(a: &meowody_media::Artwork) -> u64 {
    // FNV-1a 64：常量小、无依赖、够用。
    const OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01B3;
    let mut h = OFFSET;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(PRIME);
        }
    };
    mix(&a.width.to_le_bytes());
    mix(&a.height.to_le_bytes());
    mix(&(a.rgba.len() as u64).to_le_bytes());
    let n = a.rgba.len();
    if n >= 64 {
        mix(&a.rgba[..64]);
        let mid = n / 2 - 32;
        mix(&a.rgba[mid..mid + 64]);
        mix(&a.rgba[n - 64..]);
    } else {
        mix(&a.rgba);
    }
    // 保持非零：0 是「无封面」哨兵。
    if h == 0 { 1 } else { h }
}

/// 占位图的指纹：按边长造一个**不会与真实封面撞车**的 key。
///
/// 真实封面的 key 由 [`artwork_fingerprint`] 算出，值是像素的哈希；
/// 这里用一个固定前缀 `0xFFFF_0000_0000_0000` 加上边长，
/// 保证占位图与任何真实封面的 key 都不同——否则「切到没封面的歌」
/// 会命中旧封面的 key 而不重传，屏幕上继续显示上一首的专辑图。
///
/// 边长为 0（还没布局）时也返回非零，因为 `0` 是「没有封面纹理」的哨兵，
/// 那种状态下 `set_cover(None)` 会回落到 1×1 白图（此时不画封面，符合预期）。
fn placeholder_fingerprint(edge: u32, dark: bool) -> u64 {
    0xFFFF_0000_0000_0000 | (u64::from(dark) << 16) | u64::from(edge.min(0xFFFF))
}

/// 应用图标封面的指纹：**AUMID + 封面边长**。
///
/// # 为什么必须含 AUMID
///
/// 视频类应用的图标只跟「哪个应用」有关，与歌曲无关。但用户会在抖音和 B站之间切换，
/// 只用边长做指纹会让两个应用的图标互相顶掉（第二个应用的图标上传不了）。
///
/// # 为什么必须不与常规封面 / 占位图撞
///
/// 高位打 `0xFFFE`（占位图用 `0xFFFF`，真实封面用哈希）——
/// `placeholder_fingerprint_never_collides_with_real_artwork` 那条测试的口径同样适用于这里。
fn app_icon_fingerprint(aumid: &str, edge: u32) -> u64 {
    // 低 48 位：滚动哈希（AUMID）+ 边长。高 16 位**恒为 `0xFFFE` 标记**。
    let mut h: u64 = 0;
    for b in aumid.as_bytes() {
        h = h.rotate_left(5) ^ u64::from(*b);
    }
    let low = (h ^ u64::from(edge.min(0xFFFF))) & 0x0000_FFFF_FFFF_FFFF;
    0xFFFE_0000_0000_0000 | low
}

/// 最近邻放大/缩小 RGBA（**非预乘**，直通 alpha）。
///
/// # 为什么最近邻而不是双线性
///
/// 应用图标是**小尺寸位图放大**（常见 32×32 → 48×48）。双线性会让边缘发虚、
/// 半透明像素渗进周围的透明区（图标边缘有大量 alpha=0 像素，直通 alpha 下
/// 双线性会把颜色带到透明区，视觉上是「一圈脏边」）。最近邻保持像素边界锐利，
/// 与 `meowody-media::artwork` 对真实封面的处理一致。
///
/// 尺寸相等时原样返回（不做无谓的拷贝）。
fn resize_rgba_nearest(src: &[u8], sw: u32, sh: u32, dst: u32) -> Vec<u8> {
    if sw == 0 || sh == 0 || dst == 0 {
        return Vec::new();
    }
    if sw == dst && sh == dst {
        return src.to_vec();
    }
    let mut out = vec![0u8; (dst as usize) * (dst as usize) * 4];
    for y in 0..dst {
        // 映射到源图中心，避免边缘像素被少采样。
        let sy = ((y as u64 * sh as u64) / dst as u64).min(sh as u64 - 1) as usize;
        for x in 0..dst {
            let sx = ((x as u64 * sw as u64) / dst as u64).min(sw as u64 - 1) as usize;
            let si = (sy * sw as usize + sx) * 4;
            let di = (y as usize * dst as usize + x as usize) * 4;
            if si + 4 <= src.len() && di + 4 <= out.len() {
                out[di..di + 4].copy_from_slice(&src[si..si + 4]);
            }
        }
    }
    out
}

/// 配置里的繁简档位 → 歌词层的转换方向。
///
/// 两个枚举故意分开：`meowody-core::ConversionMode` 是**配置文件格式**的一部分
/// （要稳定、可手写、不能随实现变），`meowody-lyrics::ChineseConversion` 是
/// **歌词层实现**的一部分。让 core 依赖 lyrics 会破坏层间方向（§8.1）。
fn chinese_conversion(mode: meowody_core::ConversionMode) -> meowody_lyrics::ChineseConversion {
    match mode {
        meowody_core::ConversionMode::None => meowody_lyrics::ChineseConversion::None,
        meowody_core::ConversionMode::Simplified => meowody_lyrics::ChineseConversion::Simplified,
        meowody_core::ConversionMode::Traditional => meowody_lyrics::ChineseConversion::Traditional,
    }
}

/// 诊断页里的逐行判定文本（批次 1 第 19 项）。
///
/// 每一行都带 `[保留]` / `[过滤:署名]` / `[过滤:占位]` 等标签；被过滤的行
/// 仍保留原文与时间戳，方便用户定位「为什么这句没显示」。
fn lyrics_line_diagnostics(bundle: &LyricsBundle) -> String {
    let mut out = String::new();
    out.push_str("  歌词逐行判定：\r\n");
    if bundle.line_decisions.is_empty() {
        out.push_str("    <无>\r\n");
        return out;
    }
    for decision in &bundle.line_decisions {
        out.push_str("    ");
        out.push_str(&decision.diagnostic_label());
        out.push_str("\r\n");
    }
    out
}

/// 该不该发起一次 UIA 扫描（节流判据）。
///
/// 抽成纯函数是因为 `poll_occupancy` 需要真机任务栏，测不到；
/// 而「1 秒节流」这个判据本身是**纯时间算术**，必须能反复验。
///
/// `last == None` ⇒ 立刻扫（启动后第一次）。
fn probe_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| {
        now.saturating_duration_since(t).as_millis() >= meowody_win::occupancy::FALLBACK_INTERVAL_MS as u128
    })
}

/// 当前应用**要不要歌词区**（纯函数，抽出是为了能单测）。
///
/// 音乐类（网易云 / QQ / Apple Music / 酷狗）要；**视频类（抖音 / B站）不要** ——
/// 它们没有歌词、没有进度条，只要「暂停 + 频谱」（用户 2026-12-10 裁决）。
///
/// 判定用 `meowody_lyrics::sources::LyricSource::lookup_policy`，与
/// 「该不该去查歌词」是**同一个**判据 —— 两件事必须一致，否则会出现
/// 「不查歌词但留了一块空白歌词区」或「查了歌词但没地方画」。
///
/// # 无会话时为什么按「要」处理
///
/// 启动最初几帧 `has_session` 为 false、**同时** `source_app_id` 也是空的。
/// 那时若判成「不要」，host 会先缩到 146 再弹回 480 —— 一个纯粹由
/// 「还没读到快照」引起的抖动。所以无会话一律按音乐类（默认 480）。
///
/// # 为什么必须是纯函数
///
/// 第一版把它写成 `&self` 方法，测试只能去测 `compute_placement_for`（纯函数），
/// **结果证伪「`relayout` 恒传 true」时测试全绿** —— 接线根本没被覆盖。
fn lyrics_wanted_for(has_session: bool, aumid: &str) -> bool {
    if !has_session {
        return true;
    }
    meowody_lyrics::sources::LyricSource::lookup_policy(aumid) != meowody_lyrics::sources::AppKind::Video
}

/// 视频类应用的进度环恒为 `Hidden`（纯函数，抽出是为了能单测）。
///
/// 用户 2026-12-10 裁决：抖音/B站「没有歌词跟进度条」。它们的 SMTC 时间线五项全 0，
/// 画出来的环要么是「已播 / 5 分钟」的假比例，要么是一整圈不动的东西。
///
/// 所以一律 `Hidden`，不接受时间线参数。
fn video_progress_display() -> meowody_core::ProgressDisplay {
    meowody_core::ProgressDisplay::Hidden
}

/// 诊断页 SMTC worker 行（纯函数，便于单测；不含路径等隐私信息）。
fn smtc_worker_diagnostics_line(health: &WorkerHealth) -> String {
    format!(
        "SMTC worker: alive={} pid={} epoch={} restarts={} failures={} circuit={} last_error={}",
        health.alive,
        health.pid.map(|pid| pid.to_string()).unwrap_or_else(|| "<无>".into()),
        health.epoch,
        health.restarts,
        health.consecutive_failures,
        health.circuit_open,
        health.last_error.as_deref().unwrap_or("<无>"),
    )
}

/// 诊断页单调时钟行：明确显示当前使用 QueryUnbiasedInterruptTime 还是 Instant 退路。
fn monotonic_clock_diagnostics_line(fallback: bool) -> String {
    if fallback {
        "单调时钟: Instant fallback（fallback=true）".to_owned()
    } else {
        "单调时钟: QueryUnbiasedInterruptTime（fallback=false）".to_owned()
    }
}

/// 由任务栏几何计算完整布局与落位。
///
/// `anchor`：通知区在任务栏客户区主轴上的坐标（`None` 表示没有通知区锚点，
/// `strip_start` 会回退到起始端）。
#[cfg(test)]
pub fn compute_placement(geometry: &TaskbarGeometry, anchor: Option<i32>) -> Placement {
    compute_placement_avoiding(geometry, anchor, None)
}

/// A-6 产品侧落位：**带配置里的歌词字号与图标避让开关**。
///
/// 上面的 `compute_placement` 是给测试与「无配置」场景用的瘦包装，内部写死
/// `DEFAULT_LYRIC_EPX` 与 `avoid_icons=true`。**产品路径必须走这里**：
/// `Session::start` 的骨架帧、`rebuild_host`、任务栏迁移若走瘦包装，用户改过的
/// 字号/避让会在重启或重建后被默认值覆盖，直到下一次 `relayout()` 才纠正
/// （这正是「字段设了 ≠ 真的生效」的翻版）。
pub fn compute_placement_with_config(
    geometry: &TaskbarGeometry,
    anchor: Option<i32>,
    occupied_start: Option<i32>,
    lyrics_visible: bool,
    config: &Config,
) -> Placement {
    let lyric_epx = (i32::from(config.lyric_cur_epx), i32::from(config.lyric_next_epx()));
    compute_placement_for_with_spacing(
        geometry,
        anchor,
        occupied_start,
        lyrics_visible,
        lyric_epx,
        config.avoid_icons,
        config.lyrics.spacing,
    )
}

/// A-6：落位用的**默认**歌词字号（Epx，96dpi 基准）。
///
/// 两个包装函数（`compute_placement` / `compute_placement_avoiding`）保持原签名
/// 不对外暴露新参数，内部统一走这个默认值 —— 只有产品侧的落位会带上配置里的真实值。
pub const DEFAULT_LYRIC_EPX: (i32, i32) = (meowody_core::LYRIC_CUR_EPX, meowody_core::LYRIC_NEXT_EPX);

/// 带**图标占用避让**的落位计算（v0.4 §2.2 / §3.9）。
///
/// `occupied_start`：任务栏图标组在主轴上的**上沿**（客户区坐标）。
/// `None` = 不知道（探测层还没就绪 / 任务栏上没有图标）⇒ 整条主轴可用。
///
/// # 两个「可用长度」怎么合
///
/// - `anchor`（通知区起点）给出**远边界**
/// - `occupied_start`（图标上沿）给出**近边界**
///
/// host 贴在近端（屏幕左上），所以真正能用的长度是 `min(两个边界)`。
/// 取 `min` 而不是「去向哪边避让」：通知区在远端、图标在中间，
/// 任何一侧撞上都会让 host 压住别人的东西。
///
/// # 为什么保留 `compute_placement` 这个名字做薄包装
///
/// 二十多个测试与几处产品调用点都只关心「没有占用信息时怎么落位」。
/// 给它们全加一个 `None` 参数是纯噪声（而且是**漏加就编译错**的那种噪声，
/// 不提供任何保护）。真正的避让逻辑集中在这一个函数里，
/// 测试用 `occupied_start = Some(..)` 直接喂它。
#[cfg(test)]
pub fn compute_placement_avoiding(
    geometry: &TaskbarGeometry,
    anchor: Option<i32>,
    occupied_start: Option<i32>,
) -> Placement {
    compute_placement_for(geometry, anchor, occupied_start, true, DEFAULT_LYRIC_EPX, true)
}

/// 同 [`compute_placement_avoiding`]，但可以指定**歌词区是否值得画**。
///
/// # 抖音 / B站（视频类）为什么不需要歌词区
///
/// 用户 2026-12-10 裁决：抖音/B站没有歌词、没有进度条，只要「暂停 + 频谱」，
/// 封面显示应用 logo；host 照常内嵌、**歌词区隐藏、host 缩短**、频谱照常。
///
/// 「缩短」不是「把歌词区留空」—— 那会在频谱后面留一大块空白，像是歌词没加载出来。
/// 所以 host 直接取 [`meowody_core::sizing::NO_LYRICS_HOST_LEN_EPX`]（封面 48 + 间距 2 +
/// 频谱 96 = 146，正好是档位表下限），与图标避让的结果取 `min`。
///
/// # 为什么仍然要过一遍避让
///
/// 146 是**档位表最小档**，图标更多时 `host_len_px` 不会再降（那是硬下限），
/// 但**图标更少时也不该更长** —— 视频类应用不需要那 334 Epx 的歌词区。
/// 所以这里取 `min(避让结果, 146)`，两条约束都生效。
///
/// # 为什么 `degraded` 不因它置位
///
/// 视频类应用**本来就只要这么长**，不是「放不下所以降级」。把 `degraded` 置位会让
/// 诊断面板报「降级」，而它其实是正常状态。
pub fn compute_placement_for(
    geometry: &TaskbarGeometry,
    anchor: Option<i32>,
    occupied_start: Option<i32>,
    lyrics_visible: bool,
    // A-6 歌词字号（Epx）：布局的交叉轴带宽与渲染字号同源，必须一起给。
    lyric_epx: (i32, i32),
    // A-6 图标避让开关。`false` ⇒ 恒用最长档（480 Epx），不随占用收缩。
    avoid_icons: bool,
) -> Placement {
    compute_placement_for_with_spacing(
        geometry,
        anchor,
        occupied_start,
        lyrics_visible,
        lyric_epx,
        avoid_icons,
        LyricsSpacingConfig::default(),
    )
}

/// 同 [`compute_placement_for`]，额外带上 4a 组件间距设置（产品路径使用）。
pub fn compute_placement_for_with_spacing(
    geometry: &TaskbarGeometry,
    anchor: Option<i32>,
    occupied_start: Option<i32>,
    lyrics_visible: bool,
    lyric_epx: (i32, i32),
    avoid_icons: bool,
    spacing: LyricsSpacingConfig,
) -> Placement {
    let dpi = geometry.dpi;
    let edge_win = geometry.edge();
    let edge: TaskbarEdge = edge_win.to_core();
    let thickness = geometry.thickness_px();
    let tray_len = geometry.length_px();

    // AC-8.3：间隙不足时压缩并降级。
    //
    // 「可用间隙」= min(通知区起点, 图标上沿)；两者都没有就用全长。
    //
    // # 为什么要取 min 而不是只看图标
    //
    // 没有通知区锚点时（副栏 / 通知区被隐藏）`anchor` 是 `None`，
    // 那时只有图标上沿能约束；反过来，图标探测失败时 `occupied_start` 是
    // `None`，只有通知区能约束。两个都可能缺席，所以必须各自独立地取 min。
    //
    // # 图标上沿为什么可以直接当长度用
    //
    // 图标组居中摆放，`start` 就是「从任务栏近端到图标组之间的空白」——
    // 这正是 host 能占的那一段。见 `meowody_win::occupancy::Occupied::available_px`。
    let mut available = anchor.map(|a| a.max(0)).unwrap_or(tray_len);
    if let Some(o) = occupied_start {
        // 负值（图标组紧贴近端）必须夹到 0：`host_len_px` 对 ≤0 返回 `(0, true)`，
        // 那是正确的「放不下就不放」，但不能让它算出负数宽度的窗口。
        available = available.min(o.max(0));
    }
    // A-6：图标避让开关关掉时，**通知区锚点与图标占用都不再收缩**媒体条。
    //
    // 用 `tray_len`（任务栏全长）而不是 `i32::MAX` 是刻意的：`host_len_px` 内部会把
    // 可用长度折回 Epx（`epx_from_px` 有乘法），喂超大的数会溢出；而任务栏全长
    // 已经足够让档位查到最高档 480，退化环境（任务栏比 480 还短）也仍能正确夹住。
    if !avoid_icons {
        available = tray_len;
    }
    let (host_len, degraded) = host_len_px(available, dpi);
    // # 不需要额外置 `degraded`
    //
    // 我原本在这里加了一段「因图标避让而降档也置 degraded」——实测是**死代码**：
    // 证伪「删掉它」跑完测试全绿。原因是 `host_len_px` 自己的判据
    // `level_epx < AVOIDANCE_DEFAULT_EPX || len < level_px` 已经覆盖了避让场景：
    // 图标挤到 478 时 `level_fitting(478)` 给出 432，而 432 < 480 ⇒ 自动置位。
    //
    // 留着它只会让后来人以为「这里有个必须维护的条件」。删掉，
    // 并把这件事记在注释里，免得下次读代码时又补一遍。
    let ideal = meowody_core::ideal_host_len_px(dpi);
    // host 长度夹在 0..=tray_len（0 表示没有可放置的长度）
    let mut host_len = host_len.min(tray_len).max(0);
    // 视频类应用：host 只留「封面 + 间距 + 频谱」，与避让结果取 min（见函数注释）。
    if !lyrics_visible {
        let no_lyrics = meowody_core::px_from_epx(meowody_core::sizing::NO_LYRICS_HOST_LEN_EPX, dpi);
        host_len = host_len.min(no_lyrics);
    }

    let input = LayoutInput {
        lyric_cur_epx: lyric_epx.0,
        lyric_next_epx: lyric_epx.1,
        edge,
        dpi,
        host_len_px: host_len,
        host_thickness_px: thickness,
        lyrics_visible,
        spacing,
    };
    let (layout, report) = compute_layout_with_report(&input);

    // 沿长边的起点：贴着通知区放（leading=false 表示从锚点往回收）。
    let along = match anchor {
        Some(a) => meowody_core::strip::strip_start(0, tray_len, Some(a), host_len, false, 0).unwrap_or(0),
        None => 0,
    };

    Placement {
        edge,
        dpi,
        host_len_px: host_len,
        host_thickness_px: thickness,
        layout,
        degraded: degraded || report.degraded,
        ideal_main_len_px: ideal,
        along,
        slot_len: host_len,
        tray_client: geometry.client,
        lyric_cur_epx: lyric_epx.0,
        lyric_next_epx: lyric_epx.1,
        spacing,
    }
}

/// 方向**永远**由任务栏实际朝向决定。
///
/// 用户要求：「能不能自动识别任务栏位置 然后自动匹配 就不要让用户
/// 自己瞎整方向了 软件自动识别一下就行呗」。
///
/// 这推翻了 requirements 里 AC-6.5 的三档设置与 `OrientationMode` 枚举。
/// 之所以是对的：任务栏横幅就嵌在任务栏里，横竖只有一个正确答案；
/// 「强制档位」在方向不匹配时会把 360 Epx 的长边塞进 48 Epx 的厚度方向，
/// 窗口直接越出任务栏被裁掉（实测 `force-horizontal` 在左竖任务栏上
/// 得到 `client=360x48`，而任务栏只有 48 宽）。
#[cfg(test)]
pub fn orientation_for(geometry: &TaskbarGeometry) -> Orientation {
    geometry.edge().to_core().orientation()
}

/// 渲染目标尺寸（host 客户区）。
fn target_size(p: &Placement) -> (u32, u32) {
    if p.edge.orientation() == meowody_core::Orientation::Horizontal {
        (p.host_len_px.max(1) as u32, p.host_thickness_px.max(1) as u32)
    } else {
        (p.host_thickness_px.max(1) as u32, p.host_len_px.max(1) as u32)
    }
}

/// 「这一帧要不要画频谱」。
///
/// 抽成纯函数是为了能被测试证伪：写在 `build_scene` 里就没法在不建 GPU、
/// 不建任务栏窗口的前提下验证「关掉开关之后到底画不画」。
fn should_draw_spectrum(spectrum_enabled: bool) -> bool {
    spectrum_enabled
}

/// 「这一帧要不要画歌词」。
fn should_draw_lyrics(lyrics_enabled: bool) -> bool {
    lyrics_enabled
}

/// 「音频采集要不要开着」（`poll_spectrum` 每 20 Hz 用它决定 `set_active`）。
///
/// # 为什么这个函数必须存在
///
/// 之前这里是 `self.visible && !paused`，没有把设置里的总开关算进去。后果是
/// `apply_settings` 刚刚 `set_active(false)` 关掉的采集，会在 20 Hz 的下一拍
/// 被 `poll_spectrum` **重新打开** —— 用户在设置里关掉「显示频谱」，
/// 诊断照样报「活动=true」，WASAPI loopback 一直白耗 CPU。
fn spectrum_want_active(visible: bool, paused: bool, spectrum_enabled: bool) -> bool {
    visible && !paused && spectrum_enabled
}

/// 这份配置下是否真的需要频谱能量（主频谱开启，或封面柔光呼吸在消费低频能量）。
///
/// 底边声波已删除；封面柔光仍用 `bars.levels` 的 `current_low_energy()` 做呼吸共振，
/// 所以即使「显示频谱」关闭，只要 `media_bar.cover_glow` 开着就必须继续采集音频，
/// 否则封面柔光在频谱关闭时会失去低频能量而不再呼吸。
///
/// `apply_settings`（何时 `set_active`）、`poll_spectrum`（要不要采集 / 清零）、
/// `spectrum_animating`（要不要继续出帧）三处共用同一口径，避免「开关关了又被 20Hz 重新打开」。
fn spectrum_audio_needed(cfg: &Config, visible: bool) -> bool {
    visible && (cfg.spectrum.enabled || cfg.media_bar.cover_glow)
}

/// 封面 hover 进入缓动时间常数（ms）：约 150ms 到位（20Hz 下 3 帧）。
const COVER_HOVER_IN_MS: f32 = 140.0;
/// 封面 hover 移出缓动时间常数（ms）：约 200ms 到位（移出略慢，避免边缘抖动）。
const COVER_HOVER_OUT_MS: f32 = 180.0;
/// 封面 hover 缓动收敛阈值（低于它就精确落到目标并停止出帧）。
const COVER_HOVER_SETTLE: f32 = 0.008;
/// 封面 hover 时的整体提亮幅度（10%）：只乘封面贴图的采样 RGB，不叠底板、不画边框线。
const COVER_HOVER_BRIGHTEN: f32 = 0.10;

/// 封面 hover 提亮系数：`hover = 0` ⇒ `1.0`（原图），`hover = 1` ⇒ `1 + COVER_HOVER_BRIGHTEN`。
///
/// 非有限或越界输入按 `0..=1` 夹取，保证不会把贴图压暗或无限放大。
fn cover_hover_boost(hover: f32) -> f32 {
    let h = if hover.is_finite() { hover.clamp(0.0, 1.0) } else { 0.0 };
    1.0 + COVER_HOVER_BRIGHTEN * h
}
/// v2.1 B4 §3.5：按下封面时叠在封面贴图上的均匀压暗 alpha（黑 α≈26/255，深浅封面通吃）。
const COVER_PRESS_DIM_ALPHA: f32 = 26.0;
/// v2.1 B4 §3.5：松开后的指数恢复时间常数（ms；20Hz 下 3–4 帧收敛到 0）。
const COVER_PRESS_RELEASE_TAU_MS: f32 = 40.0;
/// 按压恢复收敛阈值：≤ 此值精确归 0（保证能停帧）。
const COVER_PRESS_SETTLE: f32 = 0.01;

/// v2.1 B4：封面按压反馈一步（纯函数）。
///
/// - 按住：立刻 1.0（视觉在 pointer_down 当帧由 handle_input 置 1 并强制出帧）；
/// - Reduced / Instant：松开瞬时归 0（不跑曲线，但按下时仍静态叠同额压暗）；
/// - Full：按 `dt_ms` 以 τ≈40ms 指数趋近 0，`|x| ≤ 0.01` 精确归 0；
/// - 非有限输入安全（cur NaN→1 当按住 / 0 当松开；dt 非有限→0）。
fn cover_press_step(current: f32, pressed: bool, dt_ms: f32, reduced_motion: bool) -> f32 {
    if pressed {
        return 1.0;
    }
    if reduced_motion {
        return 0.0;
    }
    let cur = if current.is_finite() {
        current.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if cur <= COVER_PRESS_SETTLE {
        return 0.0;
    }
    let dt = if dt_ms.is_finite() {
        dt_ms.clamp(0.0, 250.0)
    } else {
        0.0
    };
    let next = cur * (-dt / COVER_PRESS_RELEASE_TAU_MS).exp();
    if next <= COVER_PRESS_SETTLE { 0.0 } else { next }
}

/// v2.1 B4 §2.3：单调时钟采样 `progress = clamp((now − start) / duration_ms, 0..=1)`。
///
/// `duration_ms <= 0` / 非有限 ⇒ 直接 1.0（已到终值）；`now` 早于 `start` ⇒ 0.0。
fn progress_between_f32(start: Instant, now: Instant, duration_ms: f32) -> f32 {
    if !duration_ms.is_finite() || duration_ms <= 0.0 {
        return 1.0;
    }
    let elapsed_ms = now.saturating_duration_since(start).as_secs_f32() * 1000.0;
    if !elapsed_ms.is_finite() {
        return 1.0;
    }
    (elapsed_ms / duration_ms).clamp(0.0, 1.0)
}

/// v2.1 B4 §2.2：主题明暗短过渡（Full 200ms / Reduced 100ms 颜色交叉）。
///
/// 逻辑目标在 `set` 时立即落到 `Session::theme`；本结构只负责「视觉上的 from→to 交叉」。
#[derive(Debug, Clone, Copy)]
struct ThemeTransition {
    from: Theme,
    to: Theme,
    started: Instant,
    duration_ms: u64,
    generation: u64,
}

impl ThemeTransition {
    fn progress(&self, now: Instant) -> f32 {
        progress_between_f32(self.started, now, self.duration_ms as f32)
    }

    fn sample(&self, now: Instant) -> Theme {
        Theme::mix(self.from, self.to, self.progress(now))
    }

    fn is_done(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started).as_secs_f32() * 1000.0 >= self.duration_ms as f32
    }

    /// 兜底清理窗口：`duration + 150ms`（GPU lost / 遮挡也能收干净）。
    fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started).as_secs_f32() * 1000.0 >= self.duration_ms as f32 + 150.0
    }
}

/// 封面 hover 目标值：只有悬停在封面命中区（`HitTarget::Cover`）才是 1。
fn cover_hover_target(hover: Option<HitTarget>) -> f32 {
    if hover == Some(HitTarget::Cover) { 1.0 } else { 0.0 }
}

/// 批次 5：封面 hover 缓动一步（指数趋近，天然 ease-out：快进慢收；可中断、可反向）。
///
/// - 减少动效：直通 0/1（不浮动、不做过渡）；
/// - `dt_ms` 夹到 0..=250，NaN 按 0；
/// - 距目标 ≤ [`COVER_HOVER_SETTLE`] 时精确落到目标 —— 这样 `style_animating` 能准时停帧。
fn cover_hover_step(current: f32, hovering: bool, dt_ms: f32, reduced_motion: bool) -> f32 {
    let target = if hovering { 1.0 } else { 0.0 };
    if reduced_motion {
        return target;
    }
    let cur = if current.is_finite() {
        current.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dt = if dt_ms.is_finite() {
        dt_ms.clamp(0.0, 250.0)
    } else {
        0.0
    };
    if (cur - target).abs() <= COVER_HOVER_SETTLE {
        return target;
    }
    // 指数趋近：取 τ = 时长/5，收敛阈值 0.008 下 20Hz 实测：进入 3 帧（150ms）、
    // 移出 4 帧（200ms）精确落到 0/1；进入快于移出，方向可随时中断翻转。
    let tau = if hovering {
        COVER_HOVER_IN_MS / 5.0
    } else {
        COVER_HOVER_OUT_MS / 5.0
    };
    let next = cur + (target - cur) * (1.0 - (-dt / tau).exp());
    if (next - target).abs() <= COVER_HOVER_SETTLE {
        target
    } else {
        next
    }
}

/// 批次 2：只有柱数变化才需要重置主线程的 bars；其余频谱设置（样式、高度、颜色、
/// 灵敏度、采样率、动态、采集源）都只改下一帧的绘制/采集参数，绝不清空当前电平。
///
/// 抽成纯函数并测试：样式切换若顺手 `Bars::silent()` 会闪一下空白，
/// 这正是验收「六种样式切换不闪」要防的。
fn spectrum_band_count_changed(old: &SpectrumConfig, new: &SpectrumConfig) -> bool {
    old.band_count != new.band_count
}

/// 从同名候选进程里挑出最可能的媒体应用主进程（实验采集源用）。
///
/// 优先「exe 文件名主干与 AUMID 推断出的 stem 完全相等」，其次接受包含匹配；
/// 同类多个进程（浏览器/Electron 的子进程）取 PID 最小的那个作为根：
/// ToolHelp 通常按 PID 升序枚举，根进程比子进程先创建，进程树环回再包含其子进程。
fn choose_media_pid(stem: &str, candidates: &[(u32, String)]) -> Option<u32> {
    let stem = stem.trim().to_ascii_lowercase();
    if stem.is_empty() {
        return None;
    }
    let exact = |path: &str| {
        std::path::Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .is_some_and(|s| s == stem)
    };
    candidates
        .iter()
        .filter(|(_, path)| exact(path))
        .map(|(pid, _)| *pid)
        .min()
        .or_else(|| candidates.iter().map(|(pid, _)| *pid).min())
}

/// AUMID → 媒体应用进程 PID。不保证命中（AUMID 不总是 exe 名），
/// 命中不了返回 `None`，音频线程会按实验源失败规则自动回落当前设备。
fn media_pid_for_aumid(aumid: &str) -> Option<u32> {
    let stem = meowody_win::appicon::exe_stem_from_aumid(aumid)?;
    let candidates = meowody_win::appicon::find_processes_by_stem(&stem);
    choose_media_pid(&stem, &candidates)
}

/// 批次 2：主线程取频谱的间隔跟随 `sample_hz`（5–30Hz，非法值夹取）。
///
/// 默认 20Hz 时就是旧的 50ms；高到 30Hz 时更勤、低到 5Hz 时每 200ms 才取一次。
/// `sample_hz == 0` 等未校验输入不能除零，回落到默认 [`SPECTRUM_HZ`]。
fn spectrum_poll_interval(sample_hz: u8) -> Duration {
    let hz = if sample_hz == 0 {
        SPECTRUM_HZ
    } else {
        u64::from(sample_hz.clamp(
            meowody_core::SPECTRUM_SAMPLE_HZ_MIN,
            meowody_core::SPECTRUM_SAMPLE_HZ_MAX,
        ))
    };
    Duration::from_micros(1_000_000 / hz)
}

/// 频谱是否**已静止**（可以停帧）：柱高与**峰值**都进容差才算 settled。
///
/// 这是 settled 判定：只判 `is_silent()`
/// 的话，柱落回零但峰值帽还在下落时会提前掐帧，帽会「啪」地消失而不是自然落回。
fn bars_settled(bars: &Bars) -> bool {
    bars.is_silent() && !bars.has_active_peaks()
}

/// 暂停 / 无声时的频谱复位：把每根柱与峰值各衰减一档，落到阈值以下钳精确零。
///
/// 抽成纯函数是为了能直接单测证伪「复位而不是冻结」——若这里被改成
/// 原样返回 `bars`（冻结），归零测试立刻红。
///
/// 峰值也一起衰减：`bars_settled()` 要求峰值归零才停帧，否则帽会停在半空、
/// 画面永远静止不下来（CPU 无法回到空闲档）。
fn decay_bars_toward_silence(bars: &Bars, decay: f32) -> Bars {
    let mut out = Bars::silent(bars.count as usize);
    for i in 0..bars.count as usize {
        let v = bars.level(i) * decay;
        out.levels[i] = if v < SPECTRUM_RESET_EPS { 0.0 } else { v };
        let p = bars.peak(i) * decay;
        out.peaks[i] = if p < SPECTRUM_RESET_EPS { 0.0 } else { p };
    }
    out
}

/// 暂停时的一拍：柱体向 [`SPECTRUM_PAUSE_FOOT`] 平滑衰减并保留柱脚，峰值帽衰减归零。
///
/// 与 [`decay_bars_toward_silence`] 的区别只在柱高的终点：不落到 0，而是落到
/// `foot`（一个固定、肉眼可见的短柱脚）。衰减用指数趋近 `foot + (v - foot) * decay`，
/// 因此从满幅到脚的过程单调、不会反弹；到达脚后重复调用结果是同一个值（固定点），
/// 上层据此停帧。`foot` 被夹在 0..=1；若小于等于 0 就退化为旧的全零复位。
fn pause_bars_step(bars: &Bars, decay: f32, foot: f32) -> Bars {
    let foot = if foot.is_finite() { foot.clamp(0.0, 1.0) } else { 0.0 };
    if foot <= 0.0 {
        return decay_bars_toward_silence(bars, decay);
    }
    let decay = if decay.is_finite() { decay.clamp(0.0, 1.0) } else { 0.0 };
    let mut out = Bars::silent(bars.count as usize);
    for i in 0..bars.count as usize {
        let v = bars.level(i).clamp(0.0, 1.0);
        let next = if v <= foot {
            foot
        } else {
            let d = (v - foot) * decay;
            if d < SPECTRUM_RESET_EPS { foot } else { foot + d }
        };
        out.levels[i] = next;
        let p = bars.peak(i).clamp(0.0, 1.0) * decay;
        out.peaks[i] = if p < SPECTRUM_RESET_EPS { 0.0 } else { p };
    }
    out
}

/// 暂停态是否已经落稳：所有柱脚都在 `foot`（固定点）且峰值帽已全部落回。
fn paused_spectrum_settled(bars: &Bars, foot: f32) -> bool {
    let foot = if foot.is_finite() { foot.clamp(0.0, 1.0) } else { 0.0 };
    if bars.has_active_peaks() {
        return false;
    }
    (0..bars.count as usize).all(|i| (bars.level(i) - foot).abs() <= 1e-6)
}

/// 由落位结果重建一份 `LayoutInput`（命中测试与按钮分格都要它）。
///
/// **不重新算布局**，只是把 `compute_placement` 当时用的输入按同样口径还原，
/// 保证 `button_rects` / `grab_rect` 与布局用的是同一套 Epx→Px 换算。
fn layout_input(p: &Placement) -> LayoutInput {
    LayoutInput {
        lyric_cur_epx: p.lyric_cur_epx,
        lyric_next_epx: p.lyric_next_epx,
        edge: p.edge,
        dpi: p.dpi,
        host_len_px: p.host_len_px,
        host_thickness_px: p.host_thickness_px,
        spacing: p.spacing,
        // 视频类应用的 host 里**根本没有歌词区**（`layout.lyrics_*` 是 `Rect::ZERO`），
        // 所以命中表也必须按「没有歌词」构造 —— 否则 `LayoutInput` 说「歌词不可见」
        // 而 `HitMap` 仍带着歌词矩形，两边口径不一致。
        lyrics_visible: p.layout.lyrics_cur.w > 0 && p.layout.lyrics_cur.h > 0,
    }
}

/// 为一份落位结果构造命中表。
fn hitmap_for(p: &Placement, w: u32, h: u32) -> HitMap {
    HitMap::new(&layout_input(p), &p.layout, Rect::from_xywh(0, 0, w as i32, h as i32))
}

/// 歌词相对**原始播放位置**的整体延迟：固定为 0。
///
/// 历史：v0.3 曾把它加到 300ms 来补偿「歌词比声音快」。根因其实是 elog 位置基准
/// 取了 `load 完成` 而不是真正出声的 `Leave buffering!`（缓冲歌可早 3.6s）；基线
/// 修正后再保留 300ms 只会让换行恒定晚于真实声音。旧值仅作为历史记录保留在这里，
/// 默认值必须是 0（若将来有实测依据的耳滞后补偿，也须是可测常量并写清数据，
/// 不能用它掩盖位置基线错误）。
const LYRIC_DELAY: Duration = Duration::ZERO;

/// 换行查表的提前量（毫秒）：只影响歌词，**绝不**影响进度条/菜单。
///
/// 弹簧 + 错峰换行（v2.6.1 起全程临界阻尼、无过冲 / 不回弹，`meowody_core::effective::TransitionTiming`）：
/// 新 L1（当前行）要等 `enter_delay = 0.34·D` 才开始显形，透明度按**独立的临界阻尼
/// alpha 弹簧**（响应 = `0.72·response` = 0.5184·D，无过冲 / 回闪）淡入；位移同样用
/// 临界阻尼弹簧（response = 0.72·D、damping = 1.0，单调滑向目标、无过冲）。新 L1 alpha=0.5 发生在
/// `t½ ≈ 0.4784·D`。现行三档 D=180 / 300 / 480ms ⇒ t½ ≈ 86.1 / 143.5 / 229.6ms
/// （Reduced：0.5×100=50ms）。
/// 取提前量 52ms，使 long 档新行 alpha 过半的时刻落在 LRC 时间戳后约 178ms
/// （normal 约 92ms、short 约 34ms；新 L1 在 `0.34·D` 前 alpha=0，不会提前露字）。
/// 提前量只提前 52ms 启动换行：旧 L1 此刻仍按 alpha 弹簧淡出（long 档 alpha≈0.62、
/// normal≈0.38），到 `t = 0.648·D`（long 档约 311ms、normal≈194ms）才完全不可见，
/// 不会让旧句过早切走。
const LYRIC_LOOKUP_LEAD: Duration = Duration::from_millis(52);

/// 歌词查表的**唯一**时间换算：`原始播放位置 − LYRIC_DELAY + 提前量`。
///
/// 三处查表（`build_lyrics_with_motion`、`lyrics_next_row_visible` 与经前者运行的
/// `build_lyrics` 兼容壳）都必须调用本函数，不能各自再减/加时间。
/// 进度条与悬浮时间直接读 `self.timeline.position`，不走这里。
fn lyric_lookup_at(raw_position: Duration) -> Duration {
    raw_position
        .saturating_sub(LYRIC_DELAY)
        .saturating_add(LYRIC_LOOKUP_LEAD)
}

/// 竖排旋转段为字母下行（descender）预留的额外宽度，单位 em。
///
/// # 为什么需要（真机缺陷，用户 2026-12-11）
///
/// 竖排时英文段会整幅转 90°，于是矩形在屏幕 x 方向的宽度对应**字高方向**。
/// `clip_to_slot` 给的宽度恒为一个格子（= 字号），而英文字母的墨迹在字高方向
/// 超过 1em：`g` / `y` / `p` / `q` 的下行部分会伸到基线以下。
///
/// 实测字体 **Microsoft YaHei UI**（`msyh.ttc` 第 1 个 face）的
/// `hhea.descender = 521 / upem 2048 ≈ 0.254 em`。18 px 字号 ⇒ 约 **4.6 px**。
/// 不补这一截的后果：`g` 的下半截被裁掉，看起来像 `o`（用户原话）。
///
/// # 为什么取 0.26 而不是精确 0.254
///
/// 向上取整到 0.26，加上 `.ceil()` 后 18 px 得到 5 px（精确值 4.57）。
/// 多出的 0.4 px 落在 `LYRIC_COLUMN_GAP_EPX = 4` 的列间距里，被下一列的
/// 起笔留白吸收，不会碰到相邻列的墨迹。
///
/// **字体换了就必须重算这个数**（与 `PUNCT_DY_RATIO` 同一个纪律）。
const ROTATED_DESCENDER_EM: f32 = 0.26;

/// 歌词渲染期的文本净化开关（批次 1）。
///
/// `Default` 与既有观感一致：纯假名括号注音默认隐藏，所有括号标注默认保留。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LyricsDisplayOptions {
    hide_kana_annotations: bool,
    hide_bracket_annotations: bool,
}

impl Default for LyricsDisplayOptions {
    fn default() -> Self {
        Self {
            hide_kana_annotations: true,
            hide_bracket_annotations: false,
        }
    }
}

impl From<&meowody_core::LyricsTextConfig> for LyricsDisplayOptions {
    fn from(c: &meowody_core::LyricsTextConfig) -> Self {
        Self {
            hide_kana_annotations: c.hide_kana_annotations,
            hide_bracket_annotations: c.hide_bracket_annotations,
        }
    }
}

/// 歌词样式 / 动效选项（批次 3a 逐字擦亮 + 3b 对齐居中）。
///
/// 与 [`LyricsDisplayOptions`]（批次 1 的文本净化开关）分开：文本净化是
/// 「删哪些字」，这里全是「怎么画」。`Default` 刻意等于**旧基线**：
/// 硬切擦亮（feather=0）、左对齐、不做过渡 —— 既有的 `build_lyrics` 兼容壳
/// 与老测试拿到的是与批次 2 之前完全相同的输出。
#[derive(Debug, Clone, Copy, PartialEq)]
struct LyricsStyleOptions {
    /// 逐字擦亮设置（开关 / 过渡带 / 两色 / 不透明度）。
    karaoke: meowody_core::LyricsKaraokeConfig,
    /// 对齐与居中设置。
    layout: meowody_core::LyricsLayoutConfig,
    /// 批次 4a：组件间距、歌词框宽、字距、留白与渐隐带。
    spacing: meowody_core::LyricsSpacingConfig,
    /// 批次 4b：整列换行动画（时长档位 / 开关）。
    motion: meowody_core::LyricsMotionConfig,
    /// 批次 6：当前行长句右缘渐隐带宽度（Epx；`lyric_poster::HOVER_BAND_EPX`=16 为默认，
    /// hover 时间显示时由 `build_scene` 注入 `hover_band_epx(alpha)` 线性扩到 84）。
    /// 只作用于横排当前行（以及切句过渡里的旧/新当前行）；竖排与下一行不参与。
    hover_fade_epx: f32,
    /// v2.2 L0 自动柔罩：来自 `effective.legibility.scrim`；alpha=0 不绘制。
    scrim: meowody_core::ScrimSpec,
}

impl Default for LyricsStyleOptions {
    fn default() -> Self {
        Self {
            // 旧基线：擦亮开着但**硬切**（feather=0），左对齐、不做过渡。
            karaoke: meowody_core::LyricsKaraokeConfig {
                feather_percent: 0,
                ..Default::default()
            },
            layout: meowody_core::LyricsLayoutConfig {
                alignment: meowody_core::LyricAlignment::Left,
                center_last_only: false,
                animate_centering: false,
            },
            spacing: meowody_core::LyricsSpacingConfig::default(),
            // 旧基线（兼容壳 / 老测试）：不启用整列换行过渡，每次构建都直接到位。
            motion: meowody_core::LyricsMotionConfig {
                transition_enabled: false,
                ..Default::default()
            },
            hover_fade_epx: crate::lyric_poster::HOVER_BAND_EPX,
            scrim: meowody_core::ScrimSpec::default(),
        }
    }
}

impl From<&meowody_core::LyricsConfig> for LyricsStyleOptions {
    fn from(c: &meowody_core::LyricsConfig) -> Self {
        Self {
            karaoke: c.karaoke,
            layout: c.layout,
            spacing: c.spacing,
            motion: c.motion,
            // v2.1：默认读配置 lyric_edge_fade_epx；hover 展开值由 `build_scene` 再注入。
            hover_fade_epx: f32::from(c.spacing.lyric_edge_fade_epx),
            scrim: meowody_core::ScrimSpec::default(),
        }
    }
}

impl LyricsStyleOptions {
    /// 过渡带宽度（em 比例；配置里是百分比 0..=50，这里夹到 0..=100 再除）。
    fn feather_em(&self) -> f32 {
        f32::from(self.karaoke.feather_percent.min(100)) / 100.0
    }
}

/// 解析后的已唱 / 未唱两色（含透明度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LyricKaraokeColors {
    lit: Rgba8,
    rest: Rgba8,
}

/// 不透明度百分比 → 绝对 alpha：`round(255 × p / 100)`（越界夹到 0..=100）。
fn scale_lyric_opacity_alpha(percent: u8) -> u8 {
    (f32::from(percent.min(100)) * 2.55).round() as u8
}

/// 把颜色预设解析成最终 `Rgba8`。
///
/// 批次 8 解耦：预设覆盖 RGB，alpha 就是绝对百分比换算的值 —— 解析结果
/// 与应用主题无关（同样的设置在深浅主题下观感一致）。
fn resolve_lyric_color_preset(preset: meowody_core::LyricColorPreset, pct: u8) -> Rgba8 {
    let [r, g, b] = preset.rgb();
    Rgba8::rgba(r, g, b, scale_lyric_opacity_alpha(pct))
}

/// 解析 `LyricsKaraokeConfig` 的已唱 / 未唱两色（逐帧现算 ⇒ 改设置立即生效）。
fn resolve_lyric_karaoke_colors(karaoke: &meowody_core::LyricsKaraokeConfig) -> LyricKaraokeColors {
    LyricKaraokeColors {
        lit: resolve_lyric_color_preset(karaoke.lit_color, karaoke.lit_opacity),
        rest: resolve_lyric_color_preset(karaoke.rest_color, karaoke.rest_opacity),
    }
}

/// 软擦亮平滑的时间常数（秒）：20 Hz 下约 2–3 帧追平，观感是「软」而不是「拖」。
const KARAOKE_SMOOTH_TAU_SECS: f32 = 0.07;
/// 单帧 dt 上限（秒）：窗口卡顿 / 断点后不能一步跳完，也防指数项数值失控。
const LYRIC_MOTION_MAX_DT_SECS: f32 = 0.25;
/// 暂停恢复后的第一帧最多按一个正常帧（50 ms）推进：暂停期间不累积 dt，
/// 恢复时仍然能看到平滑追赶，而不是被夹到 0.25s 后几乎瞬间跳满。
const LYRIC_MOTION_RESUME_DT_SECS: f32 = 0.05;
/// 往回 seek 的容差：目标比平滑值小超过它 ⇒ 判定为跳转，直接 snap。
const KARAOKE_SEEK_BACK_TOL: f32 = 0.02;
/// 任意方向的大跳容差：`|target − smoothed|` 超过它 ⇒ 判定为 seek，直接 snap。
const KARAOKE_SEEK_JUMP_TOL: f32 = 0.35;
/// 擦亮进度收敛到目标的阈值（之后直接取精确目标，保证末帧不是 0.99998）。
const KARAOKE_SNAP_EPS: f32 = 1e-4;

/// 当前擦亮行的身份（行下标 + 起止时间）：换行 ⇒ 键变 ⇒ 进度 snap。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LyricLineKey {
    index: usize,
    start: Duration,
    end: Duration,
}

// 「是否换了歌」的判据（P1-4 修正）：**只认身份**（songId / 标题+歌手），不再把行数算进去。
//
// 原来还带 `lines`（行数），把「同曲歌词包刷新（行数变化、繁简转换切换）」也算成换歌 ——
// 那会产生假的 120/160ms 淡入淡出，并连带 reset 擦亮 / 落位状态。
// 判据限定为身份后，行数变化交给 `update_line_transition` 按普通换句 / 同行同步处理。
// （`LyricsBundle::default()` 与真实 bundle 的 identity 不同，空 / 非空切换仍必被识别。）

// 切歌不再用独立的 120/160ms 纯 alpha，而是与换句共用 `RowTransitionTiming` 的三档时长
// （短 180 / 标准 300 / 长 480ms）与整列位移效果（Reduced 档仍是 100ms 纯 alpha）。
// 旧的 `TRACK_SWITCH_OUT_MS` / `TRACK_SWITCH_IN_MS` 已删除。

/// 当前行身份（批次 6）：真实歌词行，或海报兜底行（无歌词 / 纯音乐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKey {
    /// 真实歌词行（行下标 + 起止时间）。
    Lyric(LyricLineKey),
    /// 海报兜底行：无歌词时的歌名 / 歌手、纯音乐的 `♪ 纯音乐`。
    Poster,
    /// 无目标（切歌过渡到「无字」时的终点）。
    Empty,
}

/// 换行 / 切歌过渡的类型（换句 / 切歌共用同一套弹簧 + 错峰整列位移效果与三档时长）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransitionKind {
    /// 同一首歌内换句：旧行（L1 + L2）按退场弹簧沿离场方向自当前位移 / 速度移向
    /// `+exit_shift_epx`（L2 晚 `stagger_ms` 错峰）并淡出；新行（L1 + L2）在
    /// `enter_delay_ms`（L2 再加 `stagger_ms`）后自反侧 `-enter_shift_epx` 以 0 初速
    /// 滑向 0，临界阻尼单调减速、直接平滑到位（无过冲、不回弹）。
    /// 位移方向按屏幕朝向：横排自下而上（-y）；竖排左任务栏从左往右（+x）、
    /// 右任务栏从右往左（-x）。
    Line,
    /// 切歌：与换句共用同一套弹簧时间线、位移效果与错峰，只在旧歌快照口径上区分。
    TrackSwitch,
}

/// 一次换行 / 切歌过渡的起点 / 终点快照（批次 6 重写）。
///
/// 渲染是纯函数 + 一份跨帧 `LyricsMotion`；过渡期间不再依赖「上一帧的 Scene」，
/// 而是把旧行 / 新行的文字、擦亮进度、滚动位置在这里记下来，再按同一进度同时画
/// 旧（离场）与新（入场）两行。字号、槽位、排版固定，只沿屏幕上的动画轴加位移与
/// 不透明度变化（横排 y 轴自下而上；竖排 x 轴：左任务栏从左往右、右任务栏从右往左），
/// 因此不横跳、不重排。
#[derive(Debug, Clone, PartialEq)]
struct LyricLineTransition {
    /// 过渡开始时正在显示的旧当前行文字。
    from_current: String,
    /// 过渡开始时的旧第二行文字（若有）。
    from_secondary: Option<String>,
    /// 新当前行文字。
    to_current: String,
    /// 新第二行文字（若有）。
    to_secondary: Option<String>,
    /// 新当前行的身份键：过渡中途再次换行时据此判断目标是否已变。
    to_line: RowKey,
    /// 旧当前行冻结的擦亮进度（不跟新行一起平滑；无擦亮时为 None）。
    from_karaoke: Option<f32>,
    /// 新当前行本帧的擦亮目标（不做平滑，直接取原始值；无擦亮时为 None）。
    to_karaoke: Option<f32>,
    /// 旧当前行冻结的滚动偏移（像素）。
    from_scroll_px: f32,
    /// 离场行起始对齐比例（切歌旧行 / 被打断的入场行用）。
    from_align_ratio: f32,
    /// 离场行起始交叉轴位移（切歌旧行 / 被打断的入场行用）。
    from_cross_shift_px: i32,
    /// 离场旧 L1（当前行）起始不透明度（稳态换行 = 1；打断上一段入场时 = 上一段 L1 实际在屏值）。
    from_alpha: f32,
    /// 离场旧 L2（下一行）起始不透明度（稳态换行 = 1；打断 / 切歌快照 = 旧 L2 实际在屏值）。
    from_secondary_alpha: f32,
    /// 离场旧 L1 起始位移：沿离场方向的有符号 Epx（稳态 0；打断上一段时 = 上一段当前实际位移）。
    from_current_shift_epx: f32,
    /// 离场旧 L1 起始速度（Epx/ms；稳态 0；打断上一段时 = 上一段当前实际速度）。
    from_current_velocity_epx_per_ms: f32,
    /// 离场旧 L2 起始位移（沿离场方向的有符号 Epx；语义同 L1）。
    from_secondary_shift_epx: f32,
    /// 离场旧 L2 起始速度（Epx/ms；语义同 L1）。
    from_secondary_velocity_epx_per_ms: f32,
    /// 过渡开始时刻。
    started: Instant,
    /// 过渡类型：换句 / 切歌（同一套整列位移与三档时长）。
    kind: TransitionKind,
    /// 离场第二行是否是海报歌手行（字重 500，而不是歌词预告的 400）。
    from_medium: bool,
    /// 入场第二行是否是中等字重 500（v2.1：歌词下一行与海报歌手统一 500）。
    to_medium: bool,
    /// 弹簧感知响应时长（ms）：来自 `lyrics.motion.duration.duration_ms(false)`（三档 180 / 300 /
    /// 480ms，换句与切歌共用）的 `0.72·D`；Reduced 档为 100ms（线性 alpha，不用弹簧）。
    response_ms: f32,
    /// 弹簧阻尼比（Full 档 1.0 = 临界阻尼，无过冲 / 不回弹）；Reduced 1.0。
    damping_ratio: f32,
    /// 单行弹簧收敛时长（ms）：`response_ms × 1.25 = 0.9·D`；Reduced 100ms。
    settle_ms: f32,
    /// 透明度专用弹簧（临界阻尼、无过冲 / 回闪）：与位移弹簧解耦，透明度单调收敛；
    /// 响应 = `response_ms × 0.72`（标准档 155.52ms）。
    alpha_spring: meowody_core::SpringSpec,
    /// 单行透明度弹簧收敛时刻（ms，标准档 194.4ms）：`e ≥ 它` 时新行 alpha 精确 1、
    /// 旧行精确 0（不再绘制）。
    alpha_settle_ms: f32,
    /// 新 L1 入场启动延迟（ms）：`0.34·D`（此前新行 alpha 精确为 0）；Reduced 为 0。
    enter_delay_ms: f32,
    /// L2（下一行）相对 L1 的错峰延迟（ms）：`0.12·D`，退场 / 入场共用；Reduced 为 0。
    stagger_ms: f32,
    /// 旧行沿离场方向的目标位移（Epx，6.0）；Reduced 为 0。
    exit_shift_epx: f32,
    /// 新行入场起始偏移（Epx，12.0）：沿离场方向为负（横排下方；竖排按任务栏边分别来自左 / 右）
    /// 滑回 0；Reduced 为 0。
    enter_shift_epx: f32,
    /// Reduced 动效档：100ms 线性纯 alpha、无位移、无延迟、无错峰。
    reduced: bool,
    /// 连切时保留的上一段离场行（最多一层，避免叠成 3 层残影）。
    extra_ghost: Option<LyricGhost>,
}

/// 被打断过渡的额外离场行快照（`extra_ghost` ≤ 1）。
#[derive(Debug, Clone, PartialEq)]
struct LyricGhost {
    from_current: String,
    from_secondary: Option<String>,
    from_karaoke: Option<f32>,
    from_scroll_px: f32,
    /// 被打断过渡里仍可见的旧 L1 在屏实际 alpha（从它继续按新一段退场弹簧淡出）。
    from_alpha: f32,
    /// 旧 L2 在屏实际 alpha。
    from_secondary_alpha: f32,
    /// 旧 L1 在屏实际位移（沿离场方向的有符号 Epx）。
    from_current_shift_epx: f32,
    /// 旧 L2 在屏实际位移。
    from_secondary_shift_epx: f32,
    /// 旧 L1 在屏实际速度（Epx/ms）。
    from_current_velocity_epx_per_ms: f32,
    /// 旧 L2 在屏实际速度（Epx/ms）。
    from_secondary_velocity_epx_per_ms: f32,
}

/// 换行过渡参数（由 `build_lyrics_with_motion` 从配置/动效档解析后传入）。
///
/// 弹簧 + 错峰时间线：字段与 `meowody_core::TransitionTiming`（设置页 JSON 同源）一一对应，
/// 另有 `reduced` 标记。
#[derive(Debug, Clone, Copy, PartialEq)]
struct RowTransitionTiming {
    response_ms: f32,
    damping_ratio: f32,
    settle_ms: f32,
    enter_delay_ms: f32,
    stagger_ms: f32,
    exit_shift_epx: f32,
    enter_shift_epx: f32,
    reduced: bool,
}

impl RowTransitionTiming {
    fn from_style(style: &LyricsStyleOptions, motion_tier: meowody_core::appearance::MotionTier) -> Self {
        if motion_tier == meowody_core::appearance::MotionTier::Reduced {
            return Self {
                response_ms: REDUCED_TRANSITION_MS,
                damping_ratio: 1.0,
                settle_ms: REDUCED_TRANSITION_MS,
                enter_delay_ms: 0.0,
                stagger_ms: 0.0,
                exit_shift_epx: 0.0,
                enter_shift_epx: 0.0,
                reduced: true,
            };
        }
        // v2.6.0：换句与切歌共用三档感知时长 D（现行短 180 / 标准 300 / 长 480 ms），
        // 由 `TransitionTiming::from_total_ms` 派生弹簧（0.72·D / 临界阻尼 1.0）+ 错峰时间线。
        let t = meowody_core::TransitionTiming::from_total_ms(style.motion.duration.duration_ms(false) as f32);
        Self {
            response_ms: t.response_ms,
            damping_ratio: t.damping_ratio,
            settle_ms: t.settle_ms,
            enter_delay_ms: t.enter_delay_ms,
            stagger_ms: t.stagger_ms,
            exit_shift_epx: t.exit_shift_epx,
            enter_shift_epx: t.enter_shift_epx,
            reduced: false,
        }
    }

    /// 透明度专用弹簧：临界阻尼（`damping_ratio = 1.0`，无过冲 / 回闪），
    /// 响应 = `response_ms × HANDOFF_ALPHA_RESPONSE_FACTOR`（与 core `TransitionTiming::alpha_spring` 同口径）。
    fn alpha_spring(&self) -> meowody_core::SpringSpec {
        meowody_core::SpringSpec::new(self.response_ms * meowody_core::HANDOFF_ALPHA_RESPONSE_FACTOR, 1.0)
    }

    /// 单行透明度弹簧收敛时刻（ms）：此后新行 alpha 精确 1、旧行精确 0。
    /// Reduced 档不用弹簧（线性 alpha 走满 `settle_ms` = 100ms）。
    fn alpha_settle_ms(&self) -> f32 {
        if self.reduced {
            self.settle_ms
        } else {
            self.response_ms * meowody_core::HANDOFF_ALPHA_RESPONSE_FACTOR * meowody_core::HANDOFF_SPRING_SETTLE_FACTOR
        }
    }
}

/// Reduced 动效档换行/切歌纯 alpha 时长（2 帧 @20Hz，线性交叉淡化，无位移 / 延迟 / 错峰）。
const REDUCED_TRANSITION_MS: f32 = 100.0;

impl LyricLineTransition {
    fn elapsed_ms(&self, now: Instant) -> f32 {
        now.saturating_duration_since(self.started).as_secs_f32() * 1000.0
    }

    /// 本条过渡使用的弹簧规格（response_ms + damping_ratio）。
    fn spring(&self) -> meowody_core::SpringSpec {
        meowody_core::SpringSpec::new(self.response_ms, self.damping_ratio)
    }

    /// 整段过渡到新 L2 收敛的总时长（ms）= enter_delay + stagger + settle
    /// （Full 标准档 D=300 时为 408ms；Reduced 为 100ms）。
    fn total_ms(&self) -> f32 {
        self.enter_delay_ms + self.stagger_ms + self.settle_ms
    }

    /// 过渡是否已全部走完：`elapsed >= total_ms()`（新 L2 收敛；旧行早已 alpha=0 不绘制）。
    fn finished(&self, now: Instant) -> bool {
        self.elapsed_ms(now) >= self.total_ms()
    }

    /// 单行透明度进度（0..=1，临界阻尼无过冲）：`e ≤ 0` 为 0；`e ≥ alpha_settle_ms` 精确为 1；
    /// 其间取 `alpha_spring.progress(e).clamp(0, 1)`（透明度与位移弹簧解耦、单调收敛）。
    fn alpha_progress(&self, e: f32) -> f32 {
        if e.is_nan() || e <= 0.0 {
            return 0.0;
        }
        if e >= self.alpha_settle_ms {
            return 1.0;
        }
        self.alpha_spring.progress(e).clamp(0.0, 1.0)
    }

    /// 旧行退场弹簧：给定起始位移 / 初速度 / 起始 alpha，返回 `now` 时刻的
    /// `(shift_epx, velocity_epx_per_ms, alpha)`（沿离场方向的有符号 Epx）。
    ///
    /// - Full：`shift = spring.displacement(e, start, exit_shift_epx, v0)`，
    ///   `velocity = spring.velocity(e, start, exit_shift_epx, v0)`，
    ///   `alpha = from_alpha × (1 − alpha_progress(e))`（alpha 走临界阻尼弹簧，无过冲 / 回闪；
    ///   `e ≥ alpha_settle_ms` 时精确为 0，此后不再绘制）；
    ///   L1 的 `e = elapsed`，L2 的 `e = elapsed − stagger_ms`（错峰；此前保持起点不动）；
    /// - Reduced：100ms 线性纯 alpha 离场（无位移、无延迟、无错峰）。
    fn leave_spring_state(
        &self,
        now: Instant,
        secondary: bool,
        start: f32,
        v0: f32,
        from_alpha: f32,
    ) -> (f32, f32, f32) {
        let from_alpha = from_alpha.clamp(0.0, 1.0);
        if self.reduced {
            let t = (self.elapsed_ms(now) / self.settle_ms.max(0.001)).clamp(0.0, 1.0);
            return (0.0, 0.0, from_alpha * (1.0 - t));
        }
        let delay = if secondary { self.stagger_ms } else { 0.0 };
        let e = self.elapsed_ms(now) - delay;
        if e.is_nan() || e <= 0.0 {
            return (start, 0.0, from_alpha);
        }
        let spring = self.spring();
        let shift = spring.displacement(e, start, self.exit_shift_epx, v0);
        let velocity = spring.velocity(e, start, self.exit_shift_epx, v0);
        let alpha = (from_alpha * (1.0 - self.alpha_progress(e))).clamp(0.0, 1.0);
        (shift, velocity, alpha)
    }

    /// 旧主离场行（`secondary = false` 为 L1 当前行，`true` 为 L2 下一行）此刻的
    /// `(shift_epx, velocity_epx_per_ms, alpha)`：从自己快照的位移 / 速度 / alpha 出发。
    fn leave_row_state(&self, now: Instant, secondary: bool) -> (f32, f32, f32) {
        if secondary {
            self.leave_spring_state(
                now,
                true,
                self.from_secondary_shift_epx,
                self.from_secondary_velocity_epx_per_ms,
                self.from_secondary_alpha,
            )
        } else {
            self.leave_spring_state(
                now,
                false,
                self.from_current_shift_epx,
                self.from_current_velocity_epx_per_ms,
                self.from_alpha,
            )
        }
    }

    /// 新入场行（`secondary = false` 为 L1 当前行，`true` 为 L2 下一行）此刻的
    /// `(shift_epx, velocity_epx_per_ms, alpha)`。
    ///
    /// - Full：`e = elapsed − enter_delay_ms − (L2 再加 stagger_ms)`；`e ≤ 0` 时返回起点
    ///   `(-enter_shift_epx, 0, 0)`（alpha=0 不绘制）；否则
    ///   `shift = spring.displacement(e, -enter_shift_epx, 0, 0)`（临界阻尼：从反侧单调滑向 0，
    ///   始终 ≤ 0，不越过目标槽、不回弹）；alpha 走**独立的临界阻尼 `alpha_spring`**
    ///   （`alpha_progress(e)` = `alpha_spring.progress(e).clamp(0, 1)`，`e ≥ alpha_settle_ms`
    ///   后精确为 1）——透明度同样无过冲或回闪；
    /// - Reduced：100ms 线性纯 alpha 入场（无位移、无延迟、无错峰）。
    fn enter_row_state(&self, now: Instant, secondary: bool) -> (f32, f32, f32) {
        if self.reduced {
            let t = (self.elapsed_ms(now) / self.settle_ms.max(0.001)).clamp(0.0, 1.0);
            return (0.0, 0.0, t);
        }
        let delay = self.enter_delay_ms + if secondary { self.stagger_ms } else { 0.0 };
        let e = self.elapsed_ms(now) - delay;
        let start = -self.enter_shift_epx;
        if e.is_nan() || e <= 0.0 {
            return (start, 0.0, 0.0);
        }
        let spring = self.spring();
        let shift = spring.displacement(e, start, 0.0, 0.0);
        let velocity = spring.velocity(e, start, 0.0, 0.0);
        let alpha = self.alpha_progress(e);
        (shift, velocity, alpha)
    }
}

/// 切歌时暂存的「旧歌最后画出的两行」（批次 6）：`begin_frame` 发现曲目变化时拍快照，
/// 随后 `update_line_transition` 用它作为切歌过渡的离场行（与换句同一套整列位移时间线）。
///
/// P1-4：`alpha` / `ghost` 记录「拍快照那一刻屏幕上真正可见的状态」——
/// 上一段过渡还没走完时离场行从**实际在屏不透明度**起步（不硬跳到 1.0），
/// 另一对仍可见的行作为 `extra_ghost` 一起淡出（最多一层，不叠成 3 层残影）。
#[derive(Debug, Clone)]
struct TrackOutgoing {
    current: String,
    secondary: Option<String>,
    karaoke: Option<f32>,
    scroll_px: f32,
    align_ratio: f32,
    cross_shift_px: i32,
    /// 旧第二行是否是海报歌手行（字重 500）。
    medium: bool,
    /// 快照那一刻旧 L1 在屏上的实际不透明度（稳态 = 1.0；打断上一段过渡 = 它的实际 alpha）。
    current_alpha: f32,
    /// 旧 L1 在屏上的实际位移（沿离场方向的有符号 Epx；稳态 = 0）。
    current_shift_epx: f32,
    /// 旧 L1 在屏上的实际速度（Epx/ms；稳态 = 0）。
    current_velocity_epx_per_ms: f32,
    /// 旧 L2 在屏上的实际不透明度（稳态 = 1.0；无可见第二行 = 0）。
    secondary_alpha: f32,
    /// 旧 L2 在屏上的实际位移（沿离场方向的有符号 Epx；稳态 = 0）。
    secondary_shift_epx: f32,
    /// 旧 L2 在屏上的实际速度（Epx/ms；稳态 = 0）。
    secondary_velocity_epx_per_ms: f32,
    /// 上一段过渡里仍可见的另一对行（最多一层）。
    ghost: Option<LyricGhost>,
}

/// 封面实际绘制矩形（批次 4a）：在固定「占地不变、显示内缩」的基础上，
/// 再叠加用户可调的四周留白。只影响绘制，不影响布局与命中区。
pub(crate) fn cover_draw_rect(cover: Rect, dpi: u32, lyrics: &meowody_core::LyricsConfig) -> Rect {
    let inset_px =
        meowody_core::px_from_epx(meowody_core::COVER_DISPLAY_INSET_EPX, dpi) + lyrics.spacing.cover_margin_px(dpi);
    cover.inset(inset_px)
}

/// v2.2 L2「落位」：同一行在场时对齐比例与交叉轴位移的有限时长补间状态。
///
/// 换行 / 切歌 / 暂停 / Reduced / `animate_centering == false` / 布局尺寸变化时直接 snap；
/// 仅同场目标变化时按 `ease_out_cubic`（`t = clamp01(elapsed / D)`，`D = duration_ms`）
/// 从 `from_*` 插值到 `to_*`，`t == 1` 精确写目标并清 `started_at_ms`（无 epsilon 尾巴）。
/// `duration_ms` 由调用方按 `LyricsMotionConfig.duration` 档位（180 / 300 / 480 ms）写入。
#[derive(Debug, Clone, PartialEq)]
struct LayoutMotion {
    from_ratio: f32,
    to_ratio: f32,
    from_shift: f32,
    to_shift: f32,
    started_at_ms: Option<f64>,
    duration_ms: f64,
}

impl Default for LayoutMotion {
    fn default() -> Self {
        Self {
            from_ratio: 0.0,
            to_ratio: 0.0,
            from_shift: 0.0,
            to_shift: 0.0,
            started_at_ms: None,
            duration_ms: 220.0,
        }
    }
}

/// 歌词动效状态（批次 3）。`Session` 持有一份跨帧复用；旧 `build_lyrics`
/// 兼容壳每次用一份临时默认值（等价于永远首帧 ⇒ 永远 snap）。
#[derive(Debug, Clone, Default)]
struct LyricsMotion {
    /// 上一次观察到的曲目身份；变化 ⇒ 拍旧行快照 + 整体重置（P1-4：判据只看身份，不看行数）。
    track: Option<meowody_lyrics::TrackIdentity>,
    /// 当前正在擦亮的行；换行 ⇒ 擦亮进度 snap。
    karaoke_line: Option<LyricLineKey>,
    /// 平滑后的擦亮进度（0..=1）。
    karaoke_progress: f32,
    /// 擦亮进度是否已初始化。
    karaoke_ready: bool,
    /// 上一帧是否在播放（用于识别「暂停 → 恢复」的首帧，不把暂停时长算进 dt）。
    was_playing: bool,
    /// 上一帧的时刻；`None` = 首帧。
    last_frame: Option<Instant>,
    /// 本帧呈现的对齐比例（0 = 左、0.5 = 中、1 = 右）；同场补间期间为插值中间值。
    align_ratio: f32,
    /// 本帧呈现的单行交叉轴像素位移（补间期间为中间值；使用时 round 成整数像素）。
    cross_shift: f32,
    /// 对齐状态是否已初始化。
    layout_ready: bool,
    /// v2.2 L2「落位」：同场目标变化的有限时长补间（取代旧 τ=70ms 指数逼近）。
    layout_motion: LayoutMotion,
    /// `LayoutMotion.started_at_ms` 的单调时钟零点（首帧 `now`）。
    layout_clock_origin: Option<Instant>,
    /// 上次对齐槽位尺寸（`lyrics_cur` / `lyrics_next` 宽高），变化 ⇒ snap。
    layout_slot_size: Option<(i32, i32, i32, i32)>,
    /// 批次 4b / 6：正在进行的换行或切歌过渡（None = 静止在 `shown_*` 的目标行上）。
    line_transition: Option<LyricLineTransition>,
    /// 切歌时拍下的旧歌两行快照，等 `update_line_transition` 消费（批次 6）。
    pending_track_out: Option<TrackOutgoing>,
    /// 是否已经见过至少一帧（首帧不做过场，直接 snap 到首行）。
    lines_seen: bool,
    /// 上一帧 / 当前目标行的身份；用于判断是否换行。
    shown_line: Option<RowKey>,
    /// 上一帧 / 当前目标行的当前行文字（旧行快照的来源）。
    shown_current: String,
    /// 上一帧 / 当前目标行的第二行文字。
    shown_secondary: Option<String>,
    /// 上一帧正常绘制时当前行的滚动偏移（换行过渡的旧行从该位置开始）。
    shown_scroll_px: f32,
    /// 上一帧正常绘制时的主轴对齐比例（换行起点的对齐快照）。
    shown_align_ratio: f32,
    /// 上一帧正常绘制时的交叉轴位移（换行起点的位置快照）。
    shown_cross_shift_px: i32,
}

impl LyricsMotion {
    /// 清空全部动效状态：下一次 `begin_frame` 视作首帧（全部 snap）。
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// 换歌 / 歌词包替换前的**软重置**（P1-4）。
    ///
    /// `poll_lyrics` 换包时走这里，而不是整体 [`Self::reset`]：整体 reset 是
    /// `*self = Self::default()`，会把 `track` / `shown_*` / `lines_seen` / `pending_track_out`
    /// 一起清空；于是下一帧 `begin_frame` 就算判出曲目变化，拍旧行快照的条件
    /// （`track.is_some() && lines_seen && !shown_current.is_empty()`）也已不成立
    /// ⇒ `outgoing = None` ⇒ 永远不会建 `TransitionKind::TrackSwitch`
    /// （v2.2 评审 P1-4：实机 180 fps 抓拍切歌窗口内 0 个过渡帧）。
    ///
    /// 这里**故意保留** `track` / `shown_*` / `lines_seen` / `karaoke_*` / `line_transition`：
    /// - 真的换了歌时，`begin_frame` 先按这些字段拍下「此刻屏幕上真正可见的两行 + 实际 alpha」，
    ///   随后自己整体 `reset()`（快照字段不需要在这里清）；
    /// - 判不出换歌（同一首歌的歌词包刷新）时，保留 `line_transition` / `karaoke_*`
    ///   才不会把进行中的换句过渡硬切成 snap。
    ///
    /// 只清掉与「上一首」绑定的落位补间：换曲后它没有意义，下一帧按 snap 起步。
    fn prepare_track_change(&mut self) {
        self.layout_motion = LayoutMotion::default();
        self.layout_ready = false;
        self.layout_clock_origin = None;
        self.layout_slot_size = None;
    }

    /// 是否有尚未走完的换行 / 切歌 / 落位补间动画。主循环与唤醒间隔必须把它算进 `busy`，
    /// 否则在「暂停瞬间恰好起了一段过渡」等边界场景下，最后一帧不会被调度。
    /// 落位补间在 `t == 1` 精确写目标并清 `started_at_ms`，之后 `animating()` 立即回到 false。
    fn animating(&self) -> bool {
        self.line_transition.is_some() || self.pending_track_out.is_some() || self.layout_motion.started_at_ms.is_some()
    }

    /// 一帧开始：换曲目 ⇒ 拍下旧歌两行快照并整体重置，返回 `track_changed = true`；
    /// 否则返回本帧 dt（秒，已夹取）。
    fn begin_frame(&mut self, bundle: &LyricsBundle, now: Instant) -> (f32, bool) {
        let key = bundle.identity.clone();
        let changed = self.track.as_ref() != Some(&key);
        if changed {
            // 批次 6：切歌只换封面 / 柔光 / 歌词 —— 旧歌两行按整列位移时间线离场，
            // 新歌两行同表入场；因此换曲前先把旧歌最后画出的两行拍下来。
            let outgoing = self.snapshot_outgoing(now);
            self.reset();
            self.track = Some(key);
            self.pending_track_out = outgoing;
        }
        let dt = match self.last_frame {
            Some(prev) => now
                .saturating_duration_since(prev)
                .as_secs_f32()
                .clamp(0.0, LYRIC_MOTION_MAX_DT_SECS),
            None => 0.0,
        };
        self.last_frame = Some(now);
        (dt, changed)
    }

    /// 换曲前拍下「此刻屏幕上真正可见的两行」作为切歌过渡的离场行（P1-4）。
    ///
    /// 没有进行中的过渡时就是 `shown_*` @1.0（shift / 速度 = 0）；上一段过渡（换句 / 上一跳切歌）
    /// 还没走完时取**实际在屏上的那一对行 + 每行自己的位移 / 速度 / 不透明度**（按该行当前
    /// 处于入场还是退场弹簧阶段求值），另一对若仍可见则作为 `extra_ghost` 一起淡出 —— 否则
    /// 「新歌词在上一跳淡入途中到达」会把半透明的行硬跳成 1.0、把移开的行跳回槽位，或一帧消失。
    fn snapshot_outgoing(&self, now: Instant) -> Option<TrackOutgoing> {
        if self.track.is_none() || !self.lines_seen || self.shown_current.is_empty() {
            return None;
        }
        let steady = |current_alpha: f32, secondary_alpha: f32| TrackOutgoing {
            current: self.shown_current.clone(),
            secondary: self.shown_secondary.clone(),
            karaoke: if self.karaoke_ready && self.shown_line == self.karaoke_line.map(RowKey::Lyric) {
                Some(self.karaoke_progress)
            } else {
                None
            },
            scroll_px: self.shown_scroll_px,
            align_ratio: self.shown_align_ratio,
            cross_shift_px: self.shown_cross_shift_px,
            medium: self.shown_secondary.is_some() || self.shown_line == Some(RowKey::Poster),
            current_alpha,
            current_shift_epx: 0.0,
            current_velocity_epx_per_ms: 0.0,
            secondary_alpha,
            secondary_shift_epx: 0.0,
            secondary_velocity_epx_per_ms: 0.0,
            ghost: None,
        };
        let steady_secondary_alpha = if self.shown_secondary.is_some() { 1.0 } else { 0.0 };
        let Some(transition) = self.line_transition.as_ref().filter(|t| !t.finished(now)) else {
            return Some(steady(1.0, steady_secondary_alpha));
        };
        /// 一对在屏旧行的逐行实际状态（L1 / L2 各自处于不同错峰相位，不能共用一个 alpha）。
        #[derive(Clone)]
        struct OnScreenRows {
            current: String,
            secondary: Option<String>,
            karaoke: Option<f32>,
            scroll_px: f32,
            medium: bool,
            current_alpha: f32,
            current_shift_epx: f32,
            current_velocity_epx_per_ms: f32,
            secondary_alpha: f32,
            secondary_shift_epx: f32,
            secondary_velocity_epx_per_ms: f32,
        }
        impl OnScreenRows {
            /// 这一对行的可见度（取两行实际 alpha 的较大者；无第二行时只看 L1）。
            fn visibility(&self) -> f32 {
                if self.secondary.is_some() {
                    self.current_alpha.max(self.secondary_alpha)
                } else {
                    self.current_alpha
                }
            }
        }
        let entering: Option<OnScreenRows> = (!transition.to_current.is_empty()).then(|| {
            let (c_shift, c_vel, c_alpha) = transition.enter_row_state(now, false);
            let (s_shift, s_vel, s_alpha) = transition.enter_row_state(now, true);
            let has_secondary = transition.to_secondary.is_some();
            OnScreenRows {
                current: transition.to_current.clone(),
                secondary: transition.to_secondary.clone(),
                karaoke: transition.to_karaoke,
                scroll_px: 0.0,
                medium: transition.to_medium,
                current_alpha: c_alpha,
                current_shift_epx: c_shift,
                current_velocity_epx_per_ms: c_vel,
                secondary_alpha: if has_secondary { s_alpha } else { 0.0 },
                secondary_shift_epx: if has_secondary { s_shift } else { 0.0 },
                secondary_velocity_epx_per_ms: if has_secondary { s_vel } else { 0.0 },
            }
        });
        let entering = entering.filter(|rows| rows.visibility() > 0.0);
        let leaving: Option<OnScreenRows> = (!transition.from_current.is_empty()).then(|| {
            let (c_shift, c_vel, c_alpha) = transition.leave_row_state(now, false);
            let (s_shift, s_vel, s_alpha) = transition.leave_row_state(now, true);
            let has_secondary = transition.from_secondary.is_some();
            OnScreenRows {
                current: transition.from_current.clone(),
                secondary: transition.from_secondary.clone(),
                karaoke: transition.from_karaoke,
                scroll_px: transition.from_scroll_px,
                medium: transition.from_medium,
                current_alpha: c_alpha,
                current_shift_epx: c_shift,
                current_velocity_epx_per_ms: c_vel,
                secondary_alpha: if has_secondary { s_alpha } else { 0.0 },
                secondary_shift_epx: if has_secondary { s_shift } else { 0.0 },
                secondary_velocity_epx_per_ms: if has_secondary { s_vel } else { 0.0 },
            }
        });
        let leaving = leaving.filter(|rows| rows.visibility() > 0.0);
        let to_outgoing = |rows: OnScreenRows| TrackOutgoing {
            current: rows.current,
            secondary: rows.secondary,
            karaoke: rows.karaoke,
            scroll_px: rows.scroll_px,
            align_ratio: self.shown_align_ratio,
            cross_shift_px: self.shown_cross_shift_px,
            medium: rows.medium,
            current_alpha: rows.current_alpha,
            current_shift_epx: rows.current_shift_epx,
            current_velocity_epx_per_ms: rows.current_velocity_epx_per_ms,
            secondary_alpha: rows.secondary_alpha,
            secondary_shift_epx: rows.secondary_shift_epx,
            secondary_velocity_epx_per_ms: rows.secondary_velocity_epx_per_ms,
            ghost: None,
        };
        let to_ghost = |rows: &OnScreenRows| LyricGhost {
            from_current: rows.current.clone(),
            from_secondary: rows.secondary.clone(),
            from_karaoke: rows.karaoke,
            from_scroll_px: rows.scroll_px,
            from_alpha: rows.current_alpha,
            from_secondary_alpha: rows.secondary_alpha,
            from_current_shift_epx: rows.current_shift_epx,
            from_secondary_shift_epx: rows.secondary_shift_epx,
            from_current_velocity_epx_per_ms: rows.current_velocity_epx_per_ms,
            from_secondary_velocity_epx_per_ms: rows.secondary_velocity_epx_per_ms,
        };
        let (main, ghost) = match (entering, leaving) {
            // 两对都可见：更可见的那对当离场主行，另一对当 ghost（各按自己的实际 alpha 淡出）。
            (Some(e), Some(l)) => {
                if e.visibility() >= l.visibility() {
                    (e, Some(to_ghost(&l)))
                } else {
                    (l, Some(to_ghost(&e)))
                }
            }
            (Some(e), None) => (e, None),
            (None, Some(l)) => (l, None),
            // 两对都已淡到 0：屏幕上没有可见的旧行，离场行按 alpha 0 起步（不产生跳变）。
            (None, None) => return Some(steady(0.0, 0.0)),
        };
        let mut outgoing = to_outgoing(main);
        outgoing.ghost = ghost;
        Some(outgoing)
    }

    /// 清空擦亮进度状态（无逐字数据 / 关闭擦亮 / 非 Full 档）。下次启用时 snap。
    fn clear_karaoke(&mut self) {
        self.karaoke_line = None;
        self.karaoke_progress = 0.0;
        self.karaoke_ready = false;
        self.was_playing = false;
    }

    /// 平滑一帧擦亮进度，返回本帧应交给渲染层的有效进度。
    fn smooth_karaoke(&mut self, line_key: LyricLineKey, target: f32, playing: bool, dt: f32) -> f32 {
        let target = if target.is_finite() {
            target.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let first_observation = !self.karaoke_ready || self.karaoke_line != Some(line_key);
        if first_observation {
            self.karaoke_line = Some(line_key);
            self.karaoke_progress = target;
            self.karaoke_ready = true;
            self.was_playing = playing;
            return target;
        }
        let cur = self.karaoke_progress;
        let seek = target < cur - KARAOKE_SEEK_BACK_TOL || (target - cur).abs() > KARAOKE_SEEK_JUMP_TOL;
        if seek {
            self.karaoke_progress = target;
            self.was_playing = playing;
            return target;
        }
        let resumed = playing && !self.was_playing;
        self.was_playing = playing;
        if !playing {
            // 暂停：冻结（不推进），只把已无限接近目标的值收尾到精确目标。
            if (target - cur).abs() < KARAOKE_SNAP_EPS {
                self.karaoke_progress = target;
                return target;
            }
            return cur;
        }
        let dt = if resumed {
            dt.min(LYRIC_MOTION_RESUME_DT_SECS)
        } else {
            dt
        };
        if dt > 0.0 {
            let alpha = 1.0 - (-dt / KARAOKE_SMOOTH_TAU_SECS).exp();
            let next = cur + (target - cur) * alpha;
            self.karaoke_progress = if (target - next).abs() < KARAOKE_SNAP_EPS {
                target
            } else {
                next
            };
        }
        self.karaoke_progress
    }

    /// v2.2 L2「落位」：设置对齐比例 / 交叉轴位移目标，并推进到 `now_ms` 时刻的呈现值。
    ///
    /// - `snap`（换行 / 切歌 / 布局尺寸变化由调用方并入）或 `!allow_animate`（暂停 / 非 Full 档 /
    ///   `animate_centering == false`）或 `!layout_ready`（首次布局）⇒ 直接取目标并清空补间；
    /// - 同一行在场时目标变化 ⇒ 时长 `layout_motion.duration_ms`（短 180 / 标准 300 / 长 480 ms），
    ///   `ease_out_cubic`（`t = 0.5 → 0.875`），`t == 1` 精确写目标并清 `started_at_ms`；
    /// - 中途打断：以**当前显示值**（按 `now_ms` 精确重算）为新起点、重计时完整 D；
    ///   新目标等于当前补间目标 ⇒ 不重启、不重计时；新目标已等于当前显示值 ⇒ 直接落位不启动。
    fn set_layout_target(
        &mut self,
        target_ratio: f32,
        target_shift: f32,
        allow_animate: bool,
        snap: bool,
        now_ms: f64,
    ) {
        if snap || !allow_animate || !self.layout_ready {
            self.align_ratio = target_ratio;
            self.cross_shift = target_shift;
            self.layout_motion.from_ratio = target_ratio;
            self.layout_motion.to_ratio = target_ratio;
            self.layout_motion.from_shift = target_shift;
            self.layout_motion.to_shift = target_shift;
            self.layout_motion.started_at_ms = None;
            self.layout_ready = true;
            return;
        }

        let duration_ms = self.layout_motion.duration_ms.max(1.0);
        let mut finished = true;
        let (cur_ratio, cur_shift) = match self.layout_motion.started_at_ms {
            Some(started_at) => {
                let t_raw = (now_ms - started_at) / duration_ms;
                if t_raw >= 1.0 {
                    (self.layout_motion.to_ratio, self.layout_motion.to_shift)
                } else {
                    finished = false;
                    let e = lyric_line_ease(t_raw.clamp(0.0, 1.0) as f32);
                    (
                        self.layout_motion.from_ratio
                            + (self.layout_motion.to_ratio - self.layout_motion.from_ratio) * e,
                        self.layout_motion.from_shift
                            + (self.layout_motion.to_shift - self.layout_motion.from_shift) * e,
                    )
                }
            }
            None => (self.align_ratio, self.cross_shift),
        };
        self.align_ratio = cur_ratio;
        self.cross_shift = cur_shift;

        let target_unchanged = target_ratio.to_bits() == self.layout_motion.to_ratio.to_bits()
            && target_shift.to_bits() == self.layout_motion.to_shift.to_bits();
        if self.layout_motion.started_at_ms.is_some() && target_unchanged {
            if finished {
                self.align_ratio = target_ratio;
                self.cross_shift = target_shift;
                self.layout_motion.from_ratio = target_ratio;
                self.layout_motion.from_shift = target_shift;
                self.layout_motion.started_at_ms = None;
            }
            return;
        }

        let already_there =
            target_ratio.to_bits() == cur_ratio.to_bits() && target_shift.to_bits() == cur_shift.to_bits();
        self.layout_motion.from_ratio = cur_ratio;
        self.layout_motion.to_ratio = target_ratio;
        self.layout_motion.from_shift = cur_shift;
        self.layout_motion.to_shift = target_shift;
        if already_there {
            self.layout_motion.started_at_ms = None;
        } else {
            self.layout_motion.started_at_ms = Some(now_ms);
        }
    }

    /// 批次 4b / 6（v2.6.0 弹簧 + 错峰）：推进换行 / 切歌过渡，返回本帧是否需要走过渡绘制。
    ///
    /// 规则（整列位移过渡；旧行与新行沿屏幕动画轴做弹簧运动 + 淡入淡出）：
    /// - `animate == false`（关闭过渡 / 减少动效 / 刚换曲后不播）⇒ 清掉过渡并 snap 到目标行；
    /// - 切歌（`pending_track_out` 非空）⇒ 与换句共用同一套弹簧时间线、同一 D 与 6/12 Epx；
    ///   旧歌两行各自从快照的位移 / 速度 / alpha 退场，新歌两行错峰入场（不串行）；
    /// - 首帧、从「无当前行」进入第一行 ⇒ snap，不做过场；
    /// - 同一行内只同步文字（译文 / 净化开关变化不触发动画）；
    /// - 换行与切歌同效（D = 180 / 300 / 480 ms，单行与成对行同表同参数）⇒
    ///   旧行（L1 + L2）按退场位移弹簧从当前位移 / 速度向 `+exit_shift_epx`（6 Epx）离场，
    ///   透明度走独立的临界阻尼 alpha 弹簧淡出至 0（`from_alpha × (1 − alpha_progress)`）；
    ///   L2 晚 `stagger_ms` 错峰；
    ///   新行（L1 + L2）在 `enter_delay_ms`（L2 再加 `stagger_ms`）后自反侧 `-enter_shift_epx`
    ///   （12 Epx）以 0 初速临界阻尼单调滑向 0，直接平滑到位（无过冲、不回弹），
    ///   alpha = `clamp(alpha_spring.progress, 0, 1)`（无过冲 / 回闪）；
    ///   整段到新 L2 收敛 = `enter_delay_ms + stagger_ms + settle_ms`（1.36·D）；
    ///   动画方向：横排屏幕向上（旧行 -y、新行自 +y）；竖排左任务栏屏幕向右
    ///   （旧行 +x、新行自 -x）、右任务栏屏幕向左（旧行 -x、新行自 +x）；
    /// - 过渡中又换行（快速连切 / 切歌淡入期间换句）⇒ 把上一段的目标行按当前**位移 / 速度 /
    ///   不透明度**当作新起点立刻开始下一段（连续出发，不跳回槽位、不从静止重来），
    ///   上一段离场旧行若仍可见最多保留一层 `extra_ghost`（按自己的在屏状态继续淡出）；
    /// - 新目标行的擦亮目标每帧更新为原始值（过渡期不做平滑，见调用方）。
    ///
    /// 返回 `true` 时调用方跳过普通的当前行 + 第二行绘制，改画过渡快照。
    #[allow(clippy::too_many_arguments)]
    fn update_line_transition(
        &mut self,
        now: Instant,
        animate: bool,
        target_key: Option<RowKey>,
        target_current: Option<&str>,
        target_secondary: Option<&str>,
        karaoke_active: bool,
        karaoke_target: Option<f32>,
        timing: RowTransitionTiming,
    ) -> bool {
        let current = target_current.unwrap_or("");
        let secondary = target_secondary.map(str::to_string);

        // ---- 切歌：与换句共用同一套整列位移时间线（旧歌两行 -y 离场、新歌两行 +y 入场） ----
        if let Some(outgoing) = self.pending_track_out.take() {
            self.line_transition = None;
            self.lines_seen = true;
            self.shown_line = target_key;
            self.shown_current = current.to_string();
            self.shown_secondary = secondary.clone();
            self.shown_scroll_px = 0.0;
            if animate && !outgoing.current.is_empty() {
                self.line_transition = Some(LyricLineTransition {
                    from_current: outgoing.current,
                    from_secondary: outgoing.secondary,
                    to_current: current.to_string(),
                    to_medium: secondary.is_some() || target_key == Some(RowKey::Poster),
                    to_secondary: secondary,
                    to_line: target_key.unwrap_or(RowKey::Empty),
                    // 旧歌擦亮快照在 `begin_frame` 已按「旧歌最后一帧是否在擦亮」拍下，
                    // 这里不再用新歌的 `karaoke_active` 过滤（切到纯音乐 / 无歌词时
                    // 旧行仍应保持原来的已唱 / 未唱两色淡出）。
                    from_karaoke: outgoing.karaoke,
                    to_karaoke: if karaoke_active { karaoke_target } else { None },
                    from_scroll_px: outgoing.scroll_px,
                    from_align_ratio: outgoing.align_ratio,
                    from_cross_shift_px: outgoing.cross_shift_px,
                    // P1-4 / v2.6.0：旧歌两行各自从快照那一刻的**实际在屏位移 / 速度 / alpha**
                    // 起步（稳态 = 0 / 0 / 1.0），不跳回槽位、不从静止重来。
                    from_alpha: outgoing.current_alpha,
                    from_secondary_alpha: outgoing.secondary_alpha,
                    from_current_shift_epx: outgoing.current_shift_epx,
                    from_current_velocity_epx_per_ms: outgoing.current_velocity_epx_per_ms,
                    from_secondary_shift_epx: outgoing.secondary_shift_epx,
                    from_secondary_velocity_epx_per_ms: outgoing.secondary_velocity_epx_per_ms,
                    started: now,
                    kind: TransitionKind::TrackSwitch,
                    from_medium: outgoing.medium,
                    // v2.6.0：切歌与换句同一弹簧时间线 / 同一 D（三档来自配置；Reduced 为 100ms 纯 alpha）。
                    response_ms: timing.response_ms,
                    damping_ratio: timing.damping_ratio,
                    settle_ms: timing.settle_ms,
                    alpha_spring: timing.alpha_spring(),
                    alpha_settle_ms: timing.alpha_settle_ms(),
                    enter_delay_ms: timing.enter_delay_ms,
                    stagger_ms: timing.stagger_ms,
                    exit_shift_epx: timing.exit_shift_epx,
                    enter_shift_epx: timing.enter_shift_epx,
                    reduced: timing.reduced,
                    // P1-4：上一段过渡里仍可见的另一对行（最多一层）跟着一起淡出。
                    extra_ghost: outgoing.ghost,
                });
                return true;
            }
            return false;
        }

        let Some(key) = target_key else {
            // 目标行消失（空档 / 切到无字曲目 / 关歌词）：不掐断进行中的过渡——
            // 让离场旧行按原时长把淡出走完（新行内容清空，不再入场）。
            if let Some(transition) = self.line_transition.as_mut() {
                transition.to_current.clear();
                transition.to_secondary = None;
                transition.to_karaoke = None;
                if !transition.finished(now) {
                    return true;
                }
            }
            self.line_transition = None;
            self.lines_seen = true;
            self.shown_line = None;
            self.shown_current.clear();
            self.shown_secondary = None;
            self.shown_scroll_px = 0.0;
            return false;
        };
        if !animate {
            self.line_transition = None;
            self.lines_seen = true;
            self.shown_line = Some(key);
            self.shown_current = current.to_string();
            self.shown_secondary = secondary;
            return false;
        }

        if let Some(mut transition) = self.line_transition.take() {
            if transition.to_line == key {
                transition.to_current = current.to_string();
                transition.to_secondary = secondary;
                transition.to_karaoke = if karaoke_active { karaoke_target } else { None };
                if transition.finished(now) {
                    self.shown_line = Some(key);
                    self.shown_current = current.to_string();
                    self.shown_secondary = transition.to_secondary.clone();
                    self.line_transition = None;
                    return false;
                }
                self.line_transition = Some(transition);
                return true;
            }
            // 过渡中途又换到另一行（Apple 关键点：位移 / 速度 / alpha 全部连续）：
            // 上一段的目标行此刻在屏上的实际位移 / 速度 / 不透明度 = 新一段离场旧行的起点；
            // 上一段的离场旧行若仍可见，最多保留一层为 `extra_ghost`（同样带自己的在屏状态继续淡出，
            // 不叠成 3 层残影）。两行各自按自己的错峰相位求值。
            let (curr_shift, curr_vel, curr_alpha) = transition.enter_row_state(now, false);
            let (sec_shift, sec_vel, sec_alpha) = transition.enter_row_state(now, true);
            let (ghost_c_shift, ghost_c_vel, ghost_c_alpha) = transition.leave_row_state(now, false);
            let (ghost_s_shift, ghost_s_vel, ghost_s_alpha) = transition.leave_row_state(now, true);
            let ghost_has_secondary = transition.from_secondary.is_some();
            let ghost_visible = !transition.from_current.is_empty()
                && (ghost_c_alpha > 0.001 || (ghost_has_secondary && ghost_s_alpha > 0.001));
            let extra_ghost = if ghost_visible {
                Some(LyricGhost {
                    from_current: transition.from_current.clone(),
                    from_secondary: transition.from_secondary.clone(),
                    from_karaoke: transition.from_karaoke,
                    from_scroll_px: transition.from_scroll_px,
                    from_alpha: ghost_c_alpha,
                    from_secondary_alpha: if ghost_has_secondary { ghost_s_alpha } else { 0.0 },
                    from_current_shift_epx: ghost_c_shift,
                    from_secondary_shift_epx: if ghost_has_secondary { ghost_s_shift } else { 0.0 },
                    from_current_velocity_epx_per_ms: ghost_c_vel,
                    from_secondary_velocity_epx_per_ms: if ghost_has_secondary { ghost_s_vel } else { 0.0 },
                })
            } else {
                None
            };
            let new_transition = LyricLineTransition {
                from_current: transition.to_current,
                from_secondary: transition.to_secondary,
                to_current: current.to_string(),
                to_secondary: secondary.clone(),
                to_line: key,
                from_karaoke: transition.to_karaoke,
                to_karaoke: if karaoke_active { karaoke_target } else { None },
                from_scroll_px: 0.0,
                from_align_ratio: self.shown_align_ratio,
                from_cross_shift_px: self.shown_cross_shift_px,
                from_alpha: curr_alpha,
                from_secondary_alpha: sec_alpha,
                from_current_shift_epx: curr_shift,
                from_current_velocity_epx_per_ms: curr_vel,
                from_secondary_shift_epx: sec_shift,
                from_secondary_velocity_epx_per_ms: sec_vel,
                started: now,
                kind: TransitionKind::Line,
                from_medium: transition.to_medium,
                to_medium: secondary.is_some() || key == RowKey::Poster,
                response_ms: timing.response_ms,
                damping_ratio: timing.damping_ratio,
                settle_ms: timing.settle_ms,
                alpha_spring: timing.alpha_spring(),
                alpha_settle_ms: timing.alpha_settle_ms(),
                enter_delay_ms: timing.enter_delay_ms,
                stagger_ms: timing.stagger_ms,
                exit_shift_epx: timing.exit_shift_epx,
                enter_shift_epx: timing.enter_shift_epx,
                reduced: timing.reduced,
                extra_ghost,
            };
            self.shown_line = Some(key);
            self.shown_current = current.to_string();
            self.shown_secondary = secondary;
            self.shown_scroll_px = 0.0;
            self.line_transition = Some(new_transition);
            return true;
        }

        if !self.lines_seen || self.shown_line.is_none() {
            self.lines_seen = true;
            self.shown_line = Some(key);
            self.shown_current = current.to_string();
            self.shown_secondary = secondary;
            return false;
        }
        if self.shown_line == Some(key) {
            self.shown_current = current.to_string();
            self.shown_secondary = secondary;
            return false;
        }

        // 旧行擦亮：取换行前最后一帧的平滑值；新行有逐字时用原始目标（不叠加平滑）。
        let from_karaoke =
            if karaoke_active && self.karaoke_ready && self.shown_line == self.karaoke_line.map(RowKey::Lyric) {
                Some(self.karaoke_progress)
            } else {
                None
            };
        let transition = LyricLineTransition {
            from_current: self.shown_current.clone(),
            from_secondary: self.shown_secondary.clone(),
            to_current: current.to_string(),
            to_secondary: secondary.clone(),
            to_line: key,
            from_karaoke,
            to_karaoke: if karaoke_active { karaoke_target } else { None },
            from_scroll_px: self.shown_scroll_px,
            from_align_ratio: self.shown_align_ratio,
            from_cross_shift_px: self.shown_cross_shift_px,
            from_alpha: 1.0,
            from_secondary_alpha: if self.shown_secondary.is_some() { 1.0 } else { 0.0 },
            from_current_shift_epx: 0.0,
            from_current_velocity_epx_per_ms: 0.0,
            from_secondary_shift_epx: 0.0,
            from_secondary_velocity_epx_per_ms: 0.0,
            started: now,
            kind: TransitionKind::Line,
            from_medium: self.shown_secondary.is_some() || self.shown_line == Some(RowKey::Poster),
            to_medium: secondary.is_some() || key == RowKey::Poster,
            response_ms: timing.response_ms,
            damping_ratio: timing.damping_ratio,
            settle_ms: timing.settle_ms,
            alpha_spring: timing.alpha_spring(),
            alpha_settle_ms: timing.alpha_settle_ms(),
            enter_delay_ms: timing.enter_delay_ms,
            stagger_ms: timing.stagger_ms,
            exit_shift_epx: timing.exit_shift_epx,
            enter_shift_epx: timing.enter_shift_epx,
            reduced: timing.reduced,
            extra_ghost: None,
        };
        self.shown_line = Some(key);
        self.shown_current = current.to_string();
        self.shown_secondary = secondary;
        self.shown_scroll_px = 0.0;
        self.line_transition = Some(transition);
        true
    }
}

/// 歌词包被替换（换歌清空 / 新结果到达）时同步动效状态（P1-4）。
///
/// `poll_lyrics` 的两处「换包」都走这里，让「换包时动效怎么处理」成为**一个可单测的函数**
/// —— 原来的两处直接 `self.lyric_motion.reset()`，而整体 `reset()` 是 `*self = Self::default()`，
/// 会把 `track` / `shown_*` / `lines_seen` / `pending_track_out` 一起清空；
/// 于是下一帧 `begin_frame` 虽然判出曲目变化，拍旧行快照的条件
/// （`self.track.is_some() && self.lines_seen && !self.shown_current.is_empty()`）却已不成立
/// ⇒ `outgoing = None` ⇒ 永远不会建 `TransitionKind::TrackSwitch`
/// （v2.2 评审 P1-4：实机 180 fps 抓拍切歌窗口内 0 个过渡帧）。
///
/// 返回是否真的换了包（`false` = 内容相同，调用方不必置 `needs_redraw`）。
fn replace_lyrics_bundle(motion: &mut LyricsMotion, bundle: &mut LyricsBundle, next: LyricsBundle) -> bool {
    if *bundle == next {
        return false;
    }
    // P1-4：软重置（保留旧行快照所需的字段），不是整体 reset()。
    motion.prepare_track_change();
    *bundle = next;
    true
}

/// 渐进发布 / 最终结果的原地升级：同一曲目且双方都有歌词时不触发换歌过渡，
/// 避免 1.5s 竞速窗口内 LRC → 逐字 → 高分结果连续触发 `prepare_track_change` 造成「狂闪」。
fn replace_lyrics_bundle_smart(motion: &mut LyricsMotion, bundle: &mut LyricsBundle, next: LyricsBundle) -> bool {
    if *bundle == next {
        return false;
    }
    if bundle.identity == next.identity && bundle.has_lyrics() && next.has_lyrics() {
        *bundle = next;
    } else {
        replace_lyrics_bundle(motion, bundle, next);
    }
    true
}

/// 无歌词 / 纯音乐海报兜底的曲目信息（批次 6）：由 `build_scene` 从当前媒体快照填入。
#[derive(Debug, Clone, Default)]
struct PosterFallback {
    /// 歌名（保留原始大小写；空串 ⇒ 兜底用「未知歌曲」）。
    title: String,
    /// 歌手（空串 ⇒ 无第二行）。
    artist: String,
    /// 当前是否有曲目（无会话时不画「未知歌曲」）。
    has_track: bool,
}

/// 组装两行歌词（M7）。
///
/// # 需求（§FR-5 + §2.4）
///
/// - 当前行大字 + 下一行小字（AC-5.3）：字号来自 `meowody_core::lyric_font_px`，
///   它已经按 Epx→Px 换算过，所以 144dpi 下是 18/15 Px 而不是 12/10 Px；
/// - 第二行按 `secondary_line_order` 取第一个有内容的来源（AC-L1/L2）；
/// - 假名注音 / 括号标注隐藏（可分别开关），**保留时间轴**（只删文本）；
/// - 超长：当前行**滚动**、下一行省略号（AC-5.5）。
///
/// # 没有歌词时
///
/// 什么都不画（AC-5.2：其他来源时歌词区为空）。**不画占位色块** ——
/// 那是 M5 的临时物，留着会让「无歌词」看起来像「有歌词但没渲染」。
// A-6 加了 font_epx 参数（字号可配），到 9 个；这些参数本来就是一组渲染输入，
// 拆包只会让 10 个调用点更啰嗦，按本文件的惯例允许（同 build）。
// 生产路径走 `build_lyrics_with_motion`；这个兼容壳只剩测试（以及旧调用约定）在用，
// 非 test 构建里会报 dead_code —— 保留它是为了老测试不用改签名。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn build_lyrics(
    scene: &mut Scene,
    l: LayoutOutput,
    theme: Theme,
    dpi: u32,
    at: Duration,
    bundle: &LyricsBundle,
    playing: bool,
    font_epx: (i32, i32),
    display: LyricsDisplayOptions,
) {
    // 兼容壳：旧测试 / 旧调用点拿到的是**批次 2 之前的行为**——
    // 硬切擦亮（feather=0）、左对齐、不做过渡；临时 motion 永远首帧 ⇒ 永远 snap。
    // 生产路径（`build_scene`）走 `build_lyrics_with_motion`，传 `Session::lyric_motion`。
    let mut motion = LyricsMotion::default();
    build_lyrics_with_motion(
        scene,
        l,
        theme,
        dpi,
        at,
        bundle,
        playing,
        font_epx,
        display,
        LyricsStyleOptions::default(),
        &PosterFallback::default(),
        &mut motion,
        Instant::now(),
        meowody_core::appearance::MotionTier::Full,
    );
}

/// 组装两行歌词（批次 3 完整版：软擦亮平滑 + 对齐 / 居中过渡）。
///
/// `style` 是逐帧从 `applied_config.lyrics` 现算的样式快照；`motion` 跨帧保存
/// 平滑进度与对齐过渡；`now` / `motion_tier` 决定本帧能不能做动画。
/// v2.2 L0：把 `lyrics_cur` 与「实际可见的」`lyrics_next` 并成柔罩底矩形。
/// 一行也可见时只取当前槽，避免给不画字的下一行槽位凭空铺罩。
fn lyrics_scrim_rect(layout: LayoutOutput, include_next: bool) -> Rect {
    let cur = layout.lyrics_cur;
    if !include_next || layout.lyrics_next.w <= 0 || layout.lyrics_next.h <= 0 {
        return cur;
    }
    let next = layout.lyrics_next;
    let left = cur.x.min(next.x);
    let top = cur.y.min(next.y);
    let right = cur.right().max(next.right());
    let bottom = cur.bottom().max(next.bottom());
    Rect::from_xywh(left, top, (right - left).max(0), (bottom - top).max(0))
}

/// v2.2 L0：与 `build_lyrics_with_motion` 同一判定口径，提前回答本帧
/// 净化后是否存在可见第二行（供 z3 阶段的柔罩矩形决定是否并入下一行槽）。
fn lyrics_next_row_visible(
    bundle: &LyricsBundle,
    at: Duration,
    display: LyricsDisplayOptions,
    fallback: &PosterFallback,
) -> bool {
    let at = lyric_lookup_at(at);
    let variants = bundle.variants_at(at);
    let current_display = variants.current.as_deref().map(|text| {
        meowody_lyrics::filter_display_text(
            text,
            variants.translation.as_deref(),
            display.hide_kana_annotations,
            display.hide_bracket_annotations,
        )
    });
    let has_lyric_current = current_display.as_deref().is_some_and(|t| !t.trim().is_empty());
    if crate::lyric_poster::bundle_is_instrumental(bundle) {
        return false;
    }
    if !has_lyric_current && fallback.has_track && crate::lyric_poster::bundle_has_no_lyrics(bundle) {
        return crate::lyric_poster::fallback_lines(&fallback.title, &fallback.artist)
            .1
            .is_some();
    }
    let order = match current_display.as_deref() {
        Some(cur) => meowody_lyrics::SecondaryOrder::for_text(cur),
        None => meowody_lyrics::SecondaryOrder::default(),
    };
    meowody_lyrics::select_secondary(&variants, &order).is_some_and(|(src, text)| {
        let owned = if src == meowody_lyrics::SecondarySource::NextLine {
            meowody_lyrics::filter_display_text(
                text,
                None,
                display.hide_kana_annotations,
                display.hide_bracket_annotations,
            )
        } else {
            text.to_string()
        };
        !owned.trim().is_empty()
    })
}

#[allow(clippy::too_many_arguments)]
fn build_lyrics_with_motion(
    scene: &mut Scene,
    l: LayoutOutput,
    _theme: Theme,
    dpi: u32,
    at: Duration,
    bundle: &LyricsBundle,
    playing: bool,
    font_epx: (i32, i32),
    display: LyricsDisplayOptions,
    style: LyricsStyleOptions,
    fallback: &PosterFallback,
    motion: &mut LyricsMotion,
    now: Instant,
    motion_tier: meowody_core::appearance::MotionTier,
) {
    // 歌词查表时间统一走 `lyric_lookup_at`（延迟 0 + 换行提前量，见常量注释）。
    //
    // **只作用于歌词，不作用于进度条**：进度条/菜单/hover 时间直接读
    // `self.timeline.position`，保持与真实播放位置一致零漂移。
    let raw_at = at;
    let at = lyric_lookup_at(at);

    let (cur_px, next_px) = font_epx;
    // 歌词三档墨色（UI 美化：强调色派）。
    //
    // # 为什么不再用 theme.text_primary / text_secondary
    //
    // 旧方案三档全靠「白改 alpha」。真机实测（`remeasure.py` 取笔画核心）：
    // 未唱当前行 ≈203、下一行 ≈202 —— **屏幕上分不出这两档**，
    // 整块歌词看着灰蒙蒙没有主次。根因是 18px 字号下笔画最细约 1px，
    // alpha 带来的亮度差被抗锯齿吃掉大半。
    //
    // 批次 3a：已唱 / 未唱两色按配置预设 + 绝对百分比不透明度解析（逐帧现算 ⇒ 改设置立即生效）。
    // 批次 8 解耦：解析不再依赖主题墨色（六个具名色 + 绝对百分比即最终观感）。
    let karaoke_colors = resolve_lyric_karaoke_colors(&style.karaoke);
    // 批次 8 修复（2026-12-24 用户反馈「歌词颜色只对当前句生效，下一句不生效」）：
    // 下一行（含译文 / 音译第二行、换行过渡帧里的旧 / 新第二行、无歌词海报兜底的歌手行）
    // 与当前行的未唱部分同用「未唱颜色 + 未唱不透明度」。之前这里取主题 `ink.next`，
    // 解耦后主题不再参与歌词着色，改歌词颜色时下一行因此纹丝不动。
    let ink_next: Rgba8 = karaoke_colors.rest;
    // 批次 8 三修复之一（2026-12-25 用户反馈「改歌词颜色，当前行主句不跟着变」）：
    // plain（关闭擦亮 / 无逐字数据时的当前行整行入口）改跟「已唱」配置色。主题墨色
    // 至此彻底退出歌词着色 —— 六个具名色 + 两档绝对不透明度就是歌词的全部观感；
    // 批次 7 的胶囊固定墨色注入（`ink_override`）随之删除。
    let ink_plain: Rgba8 = karaoke_colors.lit;
    // 批次 8 三修复之一：plain 与 lit 同源（已唱配置色），主题墨色彻底退出歌词着色。
    // 封面染色已删除：已唱 / 未唱 / plain 只用配置的已唱、未唱颜色与不透明度。
    let ink_lit: Rgba8 = karaoke_colors.lit;
    let ink_rest: Rgba8 = karaoke_colors.rest;
    let feather_em = style.feather_em();
    // 竖排任务栏：歌词必须**真竖排**（字形正立、一字一行），不能靠整幅旋转。
    //
    // 整幅旋转只改坐标系、不改字形朝向，转 90° 之后每个字都是躺着的
    // （用户原话「你这歌词是他们横着的」），要歪头才能读。
    let vertical = l.rotation_deg != 0;
    let variants = bundle.variants_at(at);
    // 当前行先按隐藏开关净化；译文行只作为「假名注音例外」的参考，不参与过滤。
    let current_display = variants.current.as_deref().map(|text| {
        meowody_lyrics::filter_display_text(
            text,
            variants.translation.as_deref(),
            display.hide_kana_annotations,
            display.hide_bracket_annotations,
        )
    });

    // 当前行在**本行内**已经播了多久（跑马灯的计时基准）。
    //
    // 入场动画还要区分「首句预显示」和「正常唱到这一行」：
    // - 正常唱到：at >= 行起点 ⇒ 用本行内已播时长；
    // - 首句预显示：at < 行起点 ⇒ at - start 会被 saturating_sub 夹成 0，
    //   若拿它当入场进度，整段前奏都会停在 alpha=0，首句要等到真正开唱才浮现
    //   （用户反馈「前奏第一句不显示、只显示下一句」的根因）。
    //   预显示阶段改用从歌曲开头起算的 at，150ms 后便稳定淡满；
    //   歌曲中途 seek 回前奏时 at 更大，也会立即满 alpha。
    // 入场 / 跑马灯必须按「当前显示的非空行」起算（`display_index_at`），不能用
    // 原始时间轴 `index_at`：间奏空行开始时 `index_at` 指向空行，会把仍在显示的
    // 上一句 elapsed 重置为 0，导致跑马灯从头滚、入场重放（P2）。
    // - 正常唱到某行：display_index_at 返回该非空行，elapsed = at − line.start；
    // - 首句预显示（at < 首句 start）：display_index_at 为 None，保留既有语义
    //   elapsed=0、enter_elapsed=at（首句从歌曲开头 150ms 内淡入，不前奏空白）。
    let has_displayable_line = bundle.lyrics.lines.iter().any(|line| !line.is_blank());
    let (elapsed_in_line, enter_elapsed) = match bundle
        .lyrics
        .display_index_at(at)
        .and_then(|i| bundle.lyrics.lines.get(i))
    {
        Some(line) => {
            let elapsed = at.saturating_sub(line.start);
            (elapsed, elapsed)
        }
        None if has_displayable_line => (Duration::ZERO, at),
        None => (Duration::ZERO, Duration::ZERO),
    };

    // 逐字擦亮**原始目标**（§3.6.5）。两个分支（横排 / 竖排混排）都要用，
    // 所以在分支之前算一次。
    //
    // 用 `index_at(at)` 拿到「当前是哪一行」，再问这一行唱到哪。
    // `word_progress` 内部按字数加权（YRC 一段可覆盖多字符），
    // 返回 `None` 表示这一行只有 LRC 行级时间、没有逐字信息。
    //
    // 用户 2026-12-19 裁决：**有 YRC 才逐字擦亮，只有 LRC 的整行不擦亮。**
    // 不能用「行 start/end 线性摊到每个字」去猜逐字时间：行尾的间奏、和声
    // 与「（沪语）」这类标注都会被当成唱词，扫到的字必然对不上真实人声。
    // LRC-only 时 `karaoke` 为 None ⇒ 整行用 plain 墨色、无过渡带、无进度，
    // 滚动也保持旧的匀速跑马灯（不按伪造的进度锚点）。
    let karaoke_index = bundle.lyrics.index_at(at);
    let karaoke_yrc: Option<f32> = karaoke_index.and_then(|i| bundle.lyrics.word_progress(i, at));
    let karaoke: Option<f32> = karaoke_yrc;
    // 当前擦亮行的身份（行下标 + 起止时间）：换行 ⇒ 键变 ⇒ 平滑进度 snap。
    let karaoke_line_key = karaoke_index
        .and_then(|i| bundle.lyrics.lines.get(i).map(|line| (i, line)))
        .map(|(index, line)| LyricLineKey {
            index,
            start: line.start,
            end: line.end,
        });

    // ---- 批次 3b：当前行 / 第二行 / 是否末句 / 对齐目标（画之前先定）----
    //
    // `variants.current` 来自 `current_and_next`（跳过空行并停留到下一句），
    // 用指针相等找回它对应的行下标，供「是否最后一句」判断使用。
    let displayed_line = bundle.lyrics.current_and_next(at).0;
    let cur_line_idx =
        displayed_line.and_then(|cur| bundle.lyrics.lines.iter().position(|line| std::ptr::eq(line, cur)));
    let has_lyric_current = current_display.as_deref().is_some_and(|t| !t.trim().is_empty());

    // 第二行（下一句 / 翻译 / 音译）同样在画当前行之前选好：
    // `has_secondary` 决定「单行居中时是否要把当前行挪到两行块的中心」。
    let order = match current_display.as_deref() {
        Some(cur) => meowody_lyrics::SecondaryOrder::for_text(cur),
        None => meowody_lyrics::SecondaryOrder::default(),
    };
    let secondary: Option<String> = meowody_lyrics::select_secondary(&variants, &order).and_then(|(src, text)| {
        // 只有「下一句原文」走渲染净化；译文 / 音译行不参与任何过滤（批次 1 第 14 项）。
        let owned = if src == meowody_lyrics::SecondarySource::NextLine {
            meowody_lyrics::filter_display_text(
                text,
                None,
                display.hide_kana_annotations,
                display.hide_bracket_annotations,
            )
        } else {
            text.to_string()
        };
        // 净化后为空 / 纯空白 ⇒ 视为没有第二行：不画、不留空行、按单行居中处理。
        (!owned.trim().is_empty()).then_some(owned)
    });

    // ---- 批次 6：无歌词 / 纯音乐时的歌词海报兜底（第 8、9 项）----
    //
    // 判定只看「有没有可显示的歌词」：
    // - 纯音乐（唯一有内容的行是 `♪` 提示，或整首无词）⇒ 居中显示「♪ 纯音乐」；
    // - 无歌词（整首没有可用行 / 还没到第一句且没有任何行）且当前有曲目 ⇒
    //   L1 歌名（21/700 100%）、L2 歌手（19/500 68–70%），沿用两行歌词的槽位与字号，
    //   因此不挤压频谱与封面；缺歌手只显示歌名并垂直居中；缺歌名用「未知歌曲」。
    // - 两者都不进入逐字擦亮 / 滚动 / 逐格入场。
    let instrumental = crate::lyric_poster::bundle_is_instrumental(bundle);
    let poster_fallback: Option<(String, Option<String>)> = if instrumental {
        Some((crate::lyric_poster::INSTRUMENTAL_LINE.to_string(), None))
    } else if !has_lyric_current && fallback.has_track && crate::lyric_poster::bundle_has_no_lyrics(bundle) {
        Some(crate::lyric_poster::fallback_lines(&fallback.title, &fallback.artist))
    } else {
        None
    };
    let poster_mode = poster_fallback.is_some();
    let (row_current, row_secondary): (Option<String>, Option<String>) = match poster_fallback {
        Some((line1, line2)) => (Some(line1), line2),
        None => (
            current_display.clone().filter(|t| !t.trim().is_empty()),
            secondary.clone(),
        ),
    };
    let has_current = row_current.is_some();

    // 当前行的身份键（批次 6：RowKey 同时覆盖真实歌词行与海报兜底行）。
    // 兜底行（无歌词歌名 / 纯音乐）共用 `RowKey::Poster`：同曲内歌名不变；切歌过渡由
    // `pending_track_out` 单独触发，不依赖键变化。
    let row_target_key: Option<RowKey> = if !has_current {
        None
    } else if poster_mode {
        Some(RowKey::Poster)
    } else {
        cur_line_idx
            .and_then(|index| {
                bundle.lyrics.lines.get(index).map(|line| {
                    RowKey::Lyric(LyricLineKey {
                        index,
                        start: line.start,
                        end: line.end,
                    })
                })
            })
            .or_else(|| karaoke_line_key.map(RowKey::Lyric))
            .or(Some(RowKey::Poster))
    };
    // 批次 6：以「这一帧真正要画的两行」为准（海报兜底的歌手行也算第二行）；
    // 若拿 `secondary`（仅歌词第二行）判断，歌名 + 歌手兜底会被误当成单行而多下移 10px。
    let has_secondary = row_secondary.is_some();

    // 「最后一句」= 当前行之后没有任何**净化后仍有内容**的非空行。
    // 末尾的空行 / 纯空白行 / 被隐藏规则删空的行都不算后续歌词。
    let is_last = cur_line_idx.is_some_and(|idx| {
        !bundle.lyrics.lines[idx + 1..].iter().any(|line| {
            if line.is_blank() {
                return false;
            }
            let filtered = meowody_lyrics::filter_display_text(
                &line.text,
                None,
                display.hide_kana_annotations,
                display.hide_bracket_annotations,
            );
            !filtered.trim().is_empty()
        })
    });

    // 有效对齐比例：Left 0.0 / Center 0.5 / Right 1.0。
    //
    // `center_last_only`（P1 语义修正）：只在**两行之间（交叉轴）**把最后一句居中，
    // **不改主轴对齐**（仍按左/右设置）。旧逻辑把末句的 `target_ratio` 改成 0.5，
    // 让最后一句在整条歌词槽宽度里水平居中 —— 用户原意是「在上下两行之间居中」。
    // Center 对每一句都生效；此时交叉轴居中本来就会做（`target_ratio == 0.5` 分支）。
    let base_ratio: f32 = match style.layout.alignment {
        meowody_core::LyricAlignment::Center => 0.5,
        meowody_core::LyricAlignment::Left => 0.0,
        meowody_core::LyricAlignment::Right => 1.0,
    };
    let target_ratio: f32 = if has_current && instrumental {
        // 纯音乐兜底：居中（与对齐设置无关，等同单行居中的口径）。
        0.5
    } else {
        // 其余（含无歌词海报兜底；`center_last_only` 的末句也不再改主轴）：主轴跟随对齐设置。
        base_ratio
    };

    // P1「仅最后一句居中」：末句在主轴上仍按 `base_ratio`（左/右对齐），
    // 只触发下面的「两行间交叉轴居中」——末句单独在场时移到「当前行 + 下一行」两行区域的中心。
    let cross_center_last = style.layout.center_last_only && is_last && base_ratio != 0.5;

    // 单行交叉轴居中：以下任一条件成立且**没有第二行**时，把当前行挪到
    // 「当前行 + 下一行」这块两行区域的正中（横排挪 y，竖排挪 x）：
    // - 有效对齐 = 居中（用户显式选 Center / 纯音乐兜底）；
    // - `cross_center_last`（仅最后一句居中；主轴仍按左/右对齐）；
    // - 无歌词海报兜底（`poster_mode`）。
    // 第二行在场时保持既有布局（两行各占各带），不挪。
    let target_cross_shift: f32 =
        if has_current && (target_ratio == 0.5 || cross_center_last || poster_mode) && !has_secondary {
            let cur = l.lyrics_cur;
            let next = l.lyrics_next;
            let (union_lo, union_hi, cur_center) = if vertical {
                (
                    cur.x.min(next.x),
                    cur.right().max(next.right()),
                    cur.x as f32 + cur.w as f32 / 2.0,
                )
            } else {
                (
                    cur.y.min(next.y),
                    cur.bottom().max(next.bottom()),
                    cur.y as f32 + cur.h as f32 / 2.0,
                )
            };
            let union_center = (union_lo + union_hi) as f32 / 2.0;
            (union_center - cur_center).round()
        } else {
            0.0
        };

    // 滚动偏移：**有逐字用锚点、没逐字退回匀速**（§3.6.6）。
    //
    // 内容长度必须用**实测**（`measure_run_px`），不能用「字数 × 字号」估。
    //
    // # 真机缺陷（用户 2026-12-11「逐字擦亮好像做成滚动了…这么一会我找三个bug」）
    //
    // 旧实现按 `字数 × 字号` 估长：40 个字符的英文行估成 720 Px，
    // 而实测只有 362 Px —— **差一倍**。后果：
    // - 锚点 `0.65 × 720 = 468` 远在真实内容之外，`scroll` 要等到
    //   播放进度过半才可能非零，而渲染层的 `max_scroll` 又按真实测量夹取，
    //   于是「该滚的时候不动、动的时候幅度全错」；
    // - 8 个中文字估成 144 Px（正好等于真实值，所以中文行看起来正常），
    //   唯独英文行翻车 —— 这正是「同一句 DINOSAUR 在当前行对、在下一行错」
    //   这类「做一半」观感的来源。
    //
    // 现在与 `push_vertical_mixed` 用**同一套**度量（直立一格 = 字号，
    // 旋转段用 `measure_run_px`），两处坐标一致，锚点与夹取才谈得上对齐。
    let cur_text_len = row_current
        .as_deref()
        .map(|t| vertical_content_len_with_spacing(t, cur_px as f32, dpi, &style.spacing))
        .unwrap_or(0.0);

    // ---- 动效状态推进（逐帧一次）----
    //
    // 换曲目 / 首帧 / 换行 ⇒ 对齐直接落位（snap）；同一首同一行之内：
    // - 擦亮：仅当「开关开 && 动效档 Full && 本行有逐字数据」才平滑；暂停冻结、seek 跳转 snap；
    // - 对齐：仅当「同一行在场 && 播放中 && Full && animate_centering」目标变化才定长补间，否则 snap。
    let (dt, track_changed) = motion.begin_frame(bundle, now);
    // 必须在 `update_line_transition` 之前记下上一行身份：关闭换行接力时该函数会同步 `shown_line`，
    // 之后再看 `shown_line != row_target_key` 就永远判不出「换行」了。
    let prev_shown_line = motion.shown_line;
    // 批次 6：海报兜底行（无歌词 / 纯音乐）不擦亮；切歌过渡期间旧歌的擦亮快照
    // 仍由 `TrackOutgoing.karaoke` 携带（旧行冻结在切歌前那一刻）。
    // v2.1 Q4：Reduced / Instant 档仍传入静态 karaoke 分色目标（不做平滑，分色不为 None）。
    let karaoke_active = style.karaoke.enabled && !poster_mode;
    // 批次 4b / 6：换行与切歌过渡。
    // - 换句：仅在「设置开 && Full && 播放中 && 未换曲」时启动；其余一律 snap；
    // - 切歌：不受 `playing` 限制（暂停中切歌也应淡出旧歌 / 淡入新歌），
    //   只要求「设置开 && Full」；`track_changed` 帧由 `pending_track_out` 触发；
    // - 已经起步的过渡（切歌淡出中 / 换句淡入中）即使下一帧暂停也要走完：
    //   暂停只冻结擦亮、让落位直接 snap，不掐断半截淡入淡出（否则暂停中切歌只闪一帧旧歌）。
    let in_flight_transition = motion.line_transition.is_some();
    let transitions_tier = matches!(
        motion_tier,
        meowody_core::appearance::MotionTier::Full | meowody_core::appearance::MotionTier::Reduced
    );
    let row_motion_allowed =
        style.motion.transition_enabled && transitions_tier && (playing || track_changed || in_flight_transition);
    // v2.2 L1「接力」：duration 三档来自配置；成对双行与单行同表同 D（不再区分 paired 时长）。
    let row_timing = RowTransitionTiming::from_style(&style, motion_tier);
    let row_transition_active = motion.update_line_transition(
        now,
        row_motion_allowed,
        row_target_key,
        row_current.as_deref(),
        row_secondary.as_deref(),
        karaoke_active,
        karaoke,
        row_timing,
    );
    // 过渡期间暂停擦亮平滑：旧行保留冻结的 `from_karaoke`，新行用本帧原始目标。
    // 平滑状态本身不推进（也不清空），等过渡结束后下一帧按新行重新 snap / 追赶。
    let effective_karaoke: Option<f32> = if row_transition_active {
        if !karaoke_active {
            motion.clear_karaoke();
        }
        None
    } else if karaoke_active {
        match (karaoke, karaoke_line_key) {
            (Some(target), Some(key)) => {
                if motion_tier == meowody_core::appearance::MotionTier::Full {
                    Some(motion.smooth_karaoke(key, target, playing, dt))
                } else {
                    // v2.1 Q4 Reduced：不平滑，直接给静态目标值（分色不为 None）。
                    motion.clear_karaoke();
                    Some(target)
                }
            }
            _ => {
                motion.clear_karaoke();
                None
            }
        }
    } else {
        // 关闭擦亮 / 高对比·减少动效 / 海报兜底行：不参与任何颜色 / 擦亮，状态清掉。
        motion.clear_karaoke();
        None
    };

    if has_current {
        // v2.2 L2「落位」：换行（新行入场）/ 切歌 / 暂停 / Reduced / animate_centering=false /
        // 布局尺寸变化 / 首次布局一律 snap；仅同一行在场时目标变化才做定长 ease_out_cubic 补间。
        let line_changed = row_target_key.is_some() && prev_shown_line != row_target_key;
        let slot_size = (l.lyrics_cur.w, l.lyrics_cur.h, l.lyrics_next.w, l.lyrics_next.h);
        let layout_size_changed = motion.layout_slot_size != Some(slot_size);
        let snap_layout = track_changed || line_changed || layout_size_changed || !motion.layout_ready;
        let allow_animate =
            playing && motion_tier == meowody_core::appearance::MotionTier::Full && style.layout.animate_centering;
        let origin = *motion.layout_clock_origin.get_or_insert(now);
        let now_ms = now.saturating_duration_since(origin).as_secs_f64() * 1000.0;
        motion.layout_motion.duration_ms = style.motion.duration.duration_ms(false) as f64;
        motion.layout_slot_size = Some(slot_size);
        motion.set_layout_target(target_ratio, target_cross_shift, allow_animate, snap_layout, now_ms);
    } else {
        // 没有当前行（空歌词 / 整首空）：回到基础对齐、无位移，并标记未就绪 ——
        // 第一句真正出现时直接 snap，不从上一次残留里滑进来。
        motion.align_ratio = base_ratio;
        motion.cross_shift = 0.0;
        motion.layout_ready = false;
        motion.layout_motion.from_ratio = base_ratio;
        motion.layout_motion.to_ratio = base_ratio;
        motion.layout_motion.from_shift = 0.0;
        motion.layout_motion.to_shift = 0.0;
        motion.layout_motion.started_at_ms = None;
    }
    let animated_ratio = motion.align_ratio.clamp(0.0, 1.0);
    let cross_shift_px = motion.cross_shift.round() as i32;

    // 锚点公式的第二个参数是**主轴视口长度**，不是内容长度：横排是槽宽、
    // 竖排是槽高。批次 3b 修正：此前横排误传了 `lyrics_cur.h`（只有一行字高），
    // 扫描头刚过 12px 就开始滚，远早于视口 65% 的位置，正在唱的字被推到槽外。
    let anchor_viewport = if vertical {
        l.lyrics_cur.h as f32
    } else {
        l.lyrics_cur.w as f32
    };
    // 滚动与颜色是两条独立的线：有真逐字数据时无论擦亮开关都按 YRC 锚点跟随
    // （既有行为）；没有 YRC（含只有 LRC 的歌曲）时保持旧的匀速 marquee 行为，
    // 不拿伪造的整行进度当锚点。
    let scroll_progress = karaoke_yrc;
    // 批次 6：海报兜底行（歌名 / 歌手 / 纯音乐）不滚动，整行从槽起点画起。
    let scroll_px = if poster_mode {
        0.0
    } else {
        match scroll_progress {
            Some(f) => anchored_scroll(f, cur_text_len, anchor_viewport),
            None => marquee_offset(elapsed_in_line, dpi),
        }
    };
    // 短内容（严格小于槽长）才做竖排主轴对齐平移；放不下 / 正好占满 ⇒ 平移 0，
    // 滚动 / 锚点行为原样保留。槽尾渐隐只在会被硬切时启用（见竖排分支）。
    let cur_fits_slot = cur_text_len < l.lyrics_cur.h as f32;

    // 诊断：跑马灯的三个输入（AC-5.5 排查用，debug 级不产生开销）。
    //
    // **`rect_h` 是 v0.3 新加的，不是把 `rect_w` 改掉**：竖排下 `rect_w` 是
    // 26 Px 的带宽、`rect_h` 才是 144 Px 的主轴长度，滚动偏移夹取看的是后者。
    // 只报 `rect_w` 会让人以为「窗口只有 26 像素，怎么可能滚」，把排查引向错误方向。
    // 保留 `rect_w` 的原名原序，是因为有按这个字符串核对的旧记录。
    tracing::debug!(
        at_ms = at.as_millis() as u64,
        raw_position_ms = raw_at.as_millis() as u64,
        lyric_lookup_lead_ms = LYRIC_LOOKUP_LEAD.as_millis() as u64,
        elapsed_in_line_ms = elapsed_in_line.as_millis() as u64,
        scroll_px = scroll_px,
        rect_w = l.lyrics_cur.w,
        rect_h = l.lyrics_cur.h,
        vertical = vertical,
        has_cur = current_display.is_some(),
        "跑马灯输入"
    );

    // 批次 4b：换行过渡帧用快照同时画旧（离场）与新（入场）两行，跳过普通单帧绘制；
    // 过渡进度走到 1 的那一帧由上面的 `update_line_transition` 返回 false，下面按正常路径
    // 绘制精确的目标行（字体、对齐、擦亮都回到常规逻辑，不会有最后一帧误差）。
    if row_transition_active && let Some(transition) = motion.line_transition.as_ref() {
        draw_lyric_transition(
            scene,
            &l,
            &style,
            dpi,
            cur_px,
            next_px,
            transition,
            now,
            karaoke_active,
            karaoke,
            animated_ratio,
            cross_shift_px,
            ink_lit,
            ink_rest,
            ink_plain,
            ink_next,
            feather_em,
        );
        // 过渡帧记住本帧实际画到的对齐 / 居中位置，供下一段过渡接续。
        motion.shown_scroll_px = 0.0;
        motion.shown_align_ratio = animated_ratio;
        motion.shown_cross_shift_px = cross_shift_px;
        return;
    }

    if let Some(text) = row_current.as_deref() {
        // 竖排混排：中文一字一格直立，英文/数字/半角标点整段躺下。
        //
        // # 为什么竖排要在这里拆成多个 `TextItem`
        //
        // 渲染层的 `TextItem::vertical` 只表达「这个字符串按竖排排」，
        // 它**不知道**哪个字符该直立、哪个该躺下 —— 而这两类要走两个不同的
        // GPU 文字层（`text_upright` / `text_rot`，见 `gpu.rs` 的字段注释）。
        // 层的归属必须由产出 `TextItem` 的人决定，也就是这里。
        //
        // # 横排不拆
        //
        // 横排下 `split_segments` 的结果永远是「一整个旋转段」，
        // 拆开只会多出无意义的 `TextItem` 并让排版缓存多记几条。
        // 歌词升级 L5：把当前行的真实逐字词段交给竖排逐格 / 横排逐字擦亮
        // （无逐字信息时为空，绝不伪造逐字时间）。
        let mut word_spans: Vec<meowody_render::LyricWordSpan> = karaoke_index
            .and_then(|i| bundle.lyrics.lines.get(i))
            .and_then(|line| line.words.as_ref())
            .filter(|words| !words.is_empty())
            .map(|words| {
                let inputs: Vec<meowody_render::LyricWordInput> = words
                    .iter()
                    .map(|w| {
                        meowody_render::LyricWordInput::new(
                            w.text.as_str(),
                            w.start.as_millis() as f64,
                            w.end.as_millis() as f64,
                        )
                    })
                    .collect();
                meowody_render::lyric_view::build_word_spans(text, &inputs)
            })
            .unwrap_or_default();
        // 词段覆盖字符数与显示行不一致 ⇒ 丢弃，退回行级比例（防止错擦）。
        let shown_chars = text.chars().filter(|c| *c != '\n' && *c != '\r').count();
        if word_spans
            .iter()
            .map(|span| span.char_count())
            .sum::<usize>()
            .abs_diff(shown_chars)
            > 1
        {
            word_spans.clear();
        }
        if vertical {
            // 注意这里**不能 `return`**：后面还有「下一行」要画。
            // 第一版写了 `return`，竖排下翻译行整块消失 —— 测试没抓到
            // （没有一条用例同时覆盖「竖排 + 有第二行」），
            // 现在由 `build_lyrics_vertical_keeps_secondary_line` 钉住。
            //
            // # 第 5 个参数是「未唱色」，有逐字时必须用次要色
            //
            // `push_vertical_mixed` 内部是
            // `let c = if lit { lit_color } else { color };`
            // —— `color` 是**未唱**那部分的颜色，`lit_color` 来自 `karaoke`。
            // 我原来这里传的是 `theme.text_primary`，而 `karaoke` 里也是
            // `theme.text_primary` ⇒ 两个分支同值 ⇒ 已唱/未唱**完全一个颜色**，
            // 逐字推进在屏幕上没有任何可见变化。
            //
            // 真机取证（用户 2026-12-11，连拍 10 帧 @0.6s）：
            // 圆盘区帧间差异 25792/25728/25872…（渲染活着）、频谱区 3760/5680…，
            // 而**歌词区帧间差异 = [0, 0, 27056, 0, 0, 0, 0, 0, 0]** ——
            // 只在换行那一帧变，行内 6 秒一个像素都没动。
            //
            // 横排分支一直是对的（`if karaoke.is_some() { secondary } else { primary }`），
            // 竖排漏了这层条件。与横排取齐。
            // 批次 3b：竖排主轴对齐 = 短内容时把整列起点沿 y 平移
            // `(槽长 − 内容长) × 对齐比例`（四舍五入到整像素）；内容放不下 ⇒ 平移 0，
            // 仍按既有滚动 / 锚点行为走。交叉轴单行居中时整槽横移 `cross_shift_px`
            // （仅「有效居中 && 无第二行」目标非 0）。
            let mut cur_slot = l.lyrics_cur;
            cur_slot.x += cross_shift_px;
            if cur_fits_slot {
                cur_slot.y += ((l.lyrics_cur.h as f32 - cur_text_len) * animated_ratio).round() as i32;
            }
            // 槽尾渐隐（B2'）只在内容真的超长、会被 `clip_to_slot` 沿槽底硬切时启用。
            // 短行经对齐平移后可能正好贴到槽底（Right 对齐最明显），若仍带渐隐带
            // 会把最后几格无端淡掉 —— 那不是「裁切」，不该淡。
            let edge_fade_px = if cur_fits_slot {
                0.0
            } else {
                style.spacing.edge_fade_px(dpi) as f32
            };
            push_vertical_mixed_full(
                scene,
                text,
                cur_slot,
                cur_px as f32,
                // 未唱色 = rest（擦亮生效时）；关闭擦亮 / 高对比 / 无逐字数据 ⇒ plain ink。
                if effective_karaoke.is_some() {
                    ink_rest
                } else {
                    ink_plain
                },
                dpi,
                scroll_px,
                // 有效擦亮进度（已平滑；高对比 / 关闭时为 None ⇒ 不调用 with_karaoke）。
                effective_karaoke.map(|f| (f, ink_lit)),
                false,
                // 入场以「本行已播多久」为准：换行那一帧 elapsed≈0 ⇒ 从 0 淡入。
                //
                // ⚠️ **必须 `playing` 才给值**：`elapsed_in_line` 来自播放位置，
                // 暂停时它冻结不动。若暂停发生在换行后 150ms 内（seek 到某行开头
                // 再暂停就是这个情形），入场会**永久停在半路**，那一行歌词
                // 再也不淡满 —— 极端情况下整行 alpha≈0，屏幕上歌词直接消失。
                // 暂停态本来就该静止（AC 口径），所以非播放时直接关掉入场。
                if playing && !poster_mode {
                    enter_elapsed.as_secs_f32() * 1000.0
                } else {
                    ENTER_OFF
                },
                // 当前行加粗（P0-C）
                true,
                // 批次 6：当前行永远 700 档（medium = false）。
                false,
                // 槽尾渐隐（B2'）：只在超长会被硬切时启用（短行对齐后不淡）。
                edge_fade_px,
                // 批次 3a：软擦亮过渡带宽度（em 比例；0 = 旧硬切 / 不擦亮）。
                if effective_karaoke.is_some() { feather_em } else { 0.0 },
                &style.spacing,
                &word_spans,
                at.as_millis() as f64,
            );
        } else {
            // 逐字擦亮（§3.6.5）：有 YRC 时把「已唱过的字」用更亮的色画。
            //
            // `bundle.lyrics.word_progress(idx, at)` 返回**按字数加权**的比例
            // （上游 `Lyrics::word_progress`，按 YRC 每段覆盖的字符数算）。
            // 没有逐字信息时返回 `None`，那时不调用 `with_karaoke` 即可 ——
            // 整行用 `text_primary`，与 v0.3 完全一致。
            //
            // # 为什么用 `theme.text_primary` 而不是另配一个「高亮色」
            //
            // 主题里只有两档文字色（primary / secondary）。擦亮要的是
            // 「已唱的比未唱的亮」，用 primary 配 secondary 正好：
            // 已唱 = primary（不透明 230），未唱 = secondary（160）。
            // 这比引入第三档颜色更省事，也不会在明暗两套主题里各调一次。
            // 批次 3b：单行交叉轴居中时整项沿 y 平移（仅「有效居中 && 无第二行」目标非 0）。
            let cur_rect = Rect::from_xywh(
                l.lyrics_cur.x,
                l.lyrics_cur.y + cross_shift_px,
                l.lyrics_cur.w,
                l.lyrics_cur.h,
            );
            let item = meowody_render::TextItem::new(
                text.to_string(),
                cur_px as f32,
                // 批次 6：行盒高 = 字号（墨迹顶 = 行盒顶，实测墨迹占满前 font−1 行）。
                cur_px as f32,
                // 未唱的部分用 rest 档（按配置预设 / 不透明度解析）；已唱的由 `with_karaoke` 覆盖。
                // 关闭擦亮 / 高对比 / 无逐字数据 ⇒ plain ink，且下面不调用 with_karaoke。
                if effective_karaoke.is_some() {
                    ink_rest
                } else {
                    ink_plain
                },
                cur_rect,
            )
            // AC-5.5：当前行超长时滚动（左侧裁切、末端可见）。
            //
            // **`single_line` 是滚动的前提**：折行排版下 `measured_w` 永远
            // ≤ 矩形宽，偏移会被夹成 0，滚动一次都不会发生（实测过）。
            // 单行 + 夹取上限 = 放得下时不动、放不下时滚到末端贴齐。
            //
            // # v0.3：竖排也滚，而且必须 `single_line = true`
            //
            // 旧代码 `.with_single_line(!vertical)` + 竖排 `scroll_px = 0`，
            // 理由是「竖向跑马灯读起来更晕」。但 v0.3 把竖排改成**一句只占
            // 一列**（用户要求「放不下就滚动，而不是折第二列」），
            // 一屏只剩 12 个字，长句必然放不下——不滚就等于只看得到前 12 字，
            // 句尾永远看不到，这比「晕」严重得多。
            //
            // 竖排的 `single_line` 含义与横排不同：横排是「不折行」，竖排是
            // 「不折列」。两者都由 `layout_vertical` 的实现保证，这里传 true
            // 是让缓存键跟横排的滚动路径区分开、语义对齐。
            //
            // 滚动方向不在这里决定：`marquee_offset` 只算「沿主轴走了多少像素」，
            // 横排由 `PreparedArea::left()` 消费、竖排由 `top()` 消费。
            .with_single_line(true)
            .with_vertical(vertical)
            .with_scroll_px(scroll_px)
            // 当前行加粗（P0-C）：与竖排口径一致
            .with_emphasis()
            // 批次 3b：水平主轴对齐（0 = 左、0.5 = 居中、1 = 右；过渡期可为中间值）。
            // 超长滚动时渲染层忽略它、从 `rect.x − scroll` 开始 —— 滚动距离不变。
            .with_align_ratio(animated_ratio)
            // 批次 6：长句静水右缘 16 Epx 渐隐；hover 时间显示时带宽随 alpha 扩到 84 Epx。
            .with_edge_fade_px(style.hover_fade_epx);
            // 去掉上面那个 `let mut item =` 的 `mut`：链式构造已经用完，
            // 只剩这一处按需叠加擦亮。用 `let item = ` 而不是 `item = ` 是为了
            // 让「无擦亮」与「有擦亮」两条路走同一个绑定，避免一处忘改。
            let item = match effective_karaoke {
                // 批次 3a：rest 走 item.color，已唱层颜色交给 with_karaoke；
                // 软擦亮宽度按 em 比例传（0 = 旧的 rich-text 整字硬切）。
                Some(f) => item.with_karaoke(f, ink_lit).with_karaoke_soft(feather_em),
                None => item,
            };
            // 歌词升级 L5：有真实词段时优先走渲染层逐字词段/字形进度（含逐字微动效配置）；
            // 无逐字信息保持原 `lit_fraction` 行为，绝不伪造逐字时间。
            let item = if effective_karaoke.is_some() && !word_spans.is_empty() {
                item.with_word_spans(word_spans, at.as_millis() as f64)
            } else {
                item
            };
            scene.push_text(item);
        }
    }

    // 第二行（下一句 / 翻译 / 音译）已在上面选好并净化过：
    // - 为空 / 纯空白 / 净化后为空 ⇒ `secondary == None`，不画、不留空行；
    // - 有内容 ⇒ 跟随当前行的有效对齐比例（主轴）；竖排短行同样沿主轴平移起点；
    //   静态预告：不擦亮、无入场动画、超长仍走省略号截断。
    if let Some(text) = row_secondary.as_deref() {
        if vertical {
            // **竖排下一行走混排路径**（真机缺陷修复，用户 2026-12-11）：
            // 以前下一行直接 `TextItem::with_vertical(true)` 整句竖排 —— 渲染层的
            // 竖排布局是「一字一格」，英文变成「一个字母一个字母」竖着堆。
            // 下一行与当前行**只有字号的区别**（AC-5.4 的口径本来如此），
            // 混排规则必须一致：中文直立、英文整段躺下、单词不拆。
            // 差别只有两点：下一行不擦亮（`karaoke = None`，静态预告）、
            // 超长用省略号截断而不是滚动（`ellipsis = true`，AC-5.5）。
            let next_content_len = vertical_content_len_with_spacing(text, next_px as f32, dpi, &style.spacing);
            let mut next_slot = l.lyrics_next;
            if next_content_len < l.lyrics_next.h as f32 {
                next_slot.y += ((l.lyrics_next.h as f32 - next_content_len) * animated_ratio).round() as i32;
            }
            // v2.1 Q5：下一行统一中等字重 500（海报兜底歌手行同档）。
            push_vertical_mixed_full(
                scene,
                text,
                next_slot,
                next_px as f32,
                ink_next,
                dpi,
                0.0,
                None,
                true,
                // 下一行是**静态预告**（用户 2026-12-11 裁决），不许有入场动画。
                ENTER_OFF,
                false,
                true,
                0.0,
                0.0,
                &style.spacing,
                &[],
                0.0,
            );
        } else {
            let item = meowody_render::TextItem::new(
                text,
                next_px as f32,
                // 批次 6：行盒高 = 字号（墨迹顶 = 行盒顶）。
                next_px as f32,
                ink_next,
                l.lyrics_next,
            )
            // AC-5.5：下一行超长时以省略号结束，不溢出 host 边界
            .with_overflow(meowody_render::Overflow::Ellipsis)
            .with_vertical(vertical)
            // 批次 3b：第二行（下一句 / 翻译 / 音译）跟随当前行的有效对齐比例。
            .with_align_ratio(animated_ratio);
            // v2.1 Q5：下一行统一中等字重 500（海报兜底歌手行同档）。
            let item = item.with_medium();
            scene.push_text(item);
        }
    }
    // 记录本帧实际画出的当前行滚动位置，供下一帧换行时旧行从同一位置离场。
    motion.shown_scroll_px = scroll_px;
    motion.shown_align_ratio = animated_ratio;
    motion.shown_cross_shift_px = cross_shift_px;
}

/// v2.2 L2「落位」补间缓动（ease-out cubic），统一走 `meowody_core::out_cubic`。
/// 只给 `set_layout_target` 的落位补间使用；歌词换句 / 切歌的弹簧过渡不走这里。
fn lyric_line_ease(p: f32) -> f32 {
    meowody_core::out_cubic(p)
}

/// 过渡中一行的绘制描述（离场 / 入场共用，见 [`draw_transition_row`]）。
struct TransitionRowDraw<'a> {
    text: &'a str,
    /// 行所在槽的起始坐标（在加过渡位移前）。
    pos: (i32, i32),
    font_px: f32,
    /// 是否是「当前行」：只有当前行吃交叉轴居中 / 加粗 / 擦亮 / 滚动。
    is_current: bool,
    alpha: f32,
    color: Rgba8,
    karaoke: Option<(f32, Rgba8)>,
    /// 当前行加粗（同时区分横排当前行 / 第二行的构造路径）。
    emphasis: bool,
    scroll_px: f32,
    /// 位移（物理像素，f32，相对 `pos`；已是屏幕朝向坐标）= 离场方向单位向量 × 有符号 shift：
    /// 横排离场方向 `(0, -1)`（旧行 `(0, -shift)`、新行 `(0, +shift)`，新行 shift 始终 ≤ 0
    /// 所以自下方单调上移、不越过目标槽）；竖排左任务栏 `(+1, 0)`、
    /// 右任务栏 `(-1, 0)`（旧行 `(±shift, 0)`、新行 `(∓shift, 0)`）。
    /// 整数部分进槽位 / 裁剪窗，小数部分进 `TextItem::subpixel_offset`（亚像素滑行）。
    motion: (f32, f32),
    /// 批次 6：横排当前行的右缘渐隐带宽（Epx→Px；0 = 不渐隐）。
    fade_epx: f32,
    /// 第二行 / 过渡行是否中等字重 500（v2.1：歌词下一行也统一 500）。
    medium: bool,
    /// v2.2 L0 自动柔罩（逐行按该行入场 / 离场权重绘制）。
    scrim: meowody_core::ScrimSpec,
}

/// 画过渡中的一行：**槽位与字号固定**（批次 6），只按 `motion` 做整体位移与 alpha 淡化。
///
/// 横排行盒高 = 字号（与稳态一致：墨迹顶 = 行盒顶），右缘渐隐带落在槽右端（x=480）；
/// 竖排短内容沿主轴按 `animated_ratio` 平移、超长当前行带槽尾渐隐。
#[allow(clippy::too_many_arguments)]
fn draw_transition_row(
    scene: &mut Scene,
    vertical: bool,
    dpi: u32,
    main_len: i32,
    animated_ratio: f32,
    cross_shift_px: i32,
    feather_em: f32,
    spacing: &LyricsSpacingConfig,
    row: TransitionRowDraw<'_>,
) {
    let font_round = (row.font_px.round() as i32).max(1);
    let mut slot = if vertical {
        Rect::from_xywh(row.pos.0, row.pos.1, font_round, main_len)
    } else {
        Rect::from_xywh(row.pos.0, row.pos.1, main_len, font_round)
    };
    if row.is_current {
        if vertical {
            slot.x += cross_shift_px;
        } else {
            slot.y += cross_shift_px;
        }
    }
    let mut edge_fade_px = 0.0;
    if vertical {
        let content_len = vertical_content_len_with_spacing(row.text, row.font_px, dpi, spacing);
        if content_len < slot.h as f32 {
            slot.y += ((slot.h as f32 - content_len) * animated_ratio).round() as i32;
        } else if row.is_current {
            edge_fade_px = spacing.edge_fade_px(dpi) as f32;
        }
    }
    // 位移 = 整数槽位 + 亚像素偏移：槽位 / 裁剪窗仍落在整像素上，字形落点交给
    // glyphon 的 0.25px 子像素档，避免逐帧位移被四舍五入成 1px 台阶。
    let motion_ix = row.motion.0.round() as i32;
    let motion_iy = row.motion.1.round() as i32;
    slot.x += motion_ix;
    slot.y += motion_iy;
    let sub = (row.motion.0 - motion_ix as f32, row.motion.1 - motion_iy as f32);

    let alpha = row.alpha.clamp(0.0, 1.0);
    // alpha 已到 0 的旧行不再画字。
    if alpha > 0.0 {
        if row.scrim.alpha > 0.001 {
            crate::lyric_poster::draw_lyric_scrim_dpi(scene, dpi, slot, row.scrim, alpha, 1.0);
        }
        let fade = |c: Rgba8| c.with_alpha((f32::from(c.a) * alpha).round() as u8);
        let color = fade(row.color);
        let karaoke = row.karaoke.map(|(f, lit)| (f, fade(lit)));
        if vertical {
            let text_start = scene.texts.len();
            if row.emphasis {
                push_vertical_mixed_full(
                    scene,
                    row.text,
                    slot,
                    row.font_px,
                    color,
                    dpi,
                    row.scroll_px,
                    karaoke,
                    false,
                    // 入场逐格动画与整列过渡不叠加：过渡帧一律静态绘入。
                    ENTER_OFF,
                    true,
                    false,
                    edge_fade_px,
                    if karaoke.is_some() { feather_em } else { 0.0 },
                    spacing,
                    &[],
                    0.0,
                );
            } else {
                push_vertical_mixed_full(
                    scene,
                    row.text,
                    slot,
                    row.font_px,
                    color,
                    dpi,
                    0.0,
                    None,
                    true,
                    ENTER_OFF,
                    false,
                    row.medium,
                    0.0,
                    0.0,
                    spacing,
                    &[],
                    0.0,
                );
            }
            if sub != (0.0, 0.0) {
                for item in &mut scene.texts[text_start..] {
                    item.subpixel_offset = sub;
                }
            }
        } else if row.emphasis {
            let item = meowody_render::TextItem::new(row.text.to_string(), row.font_px, row.font_px, color, slot)
                .with_single_line(true)
                .with_vertical(false)
                .with_scroll_px(row.scroll_px)
                .with_emphasis()
                .with_align_ratio(animated_ratio)
                .with_edge_fade_px(row.fade_epx)
                .with_subpixel_offset(sub.0, sub.1);
            let item = match karaoke {
                Some((f, lit)) => item.with_karaoke(f, lit).with_karaoke_soft(feather_em),
                None => item,
            };
            scene.push_text(item);
        } else {
            let mut item = meowody_render::TextItem::new(row.text.to_string(), row.font_px, row.font_px, color, slot)
                .with_overflow(meowody_render::Overflow::Ellipsis)
                .with_vertical(false)
                .with_align_ratio(animated_ratio)
                .with_subpixel_offset(sub.0, sub.1);
            if row.medium {
                item = item.with_medium();
            }
            scene.push_text(item);
        }
    }
}

/// Epx（1/96 英寸逻辑单位）→ 物理像素（f32）。
fn epx_to_px_f32(epx: f32, dpi: u32) -> f32 {
    if epx.is_finite() { epx * dpi as f32 / 96.0 } else { 0.0 }
}

/// 画一帧换行 / 切歌过渡（整列位移 + 亚像素滑行）。
///
/// - 换句与切歌同效、同三档时长 D（短 180 / 标准 300 / 长 480 ms）：
///   - 旧行（L1 + L2）：各自从快照的位移 / 速度 / alpha 出发，按临界阻尼位移弹簧
///     （response = 0.72·D、damping = 1.0）向离场方向 `+exit_shift_epx`（6 Epx）移出；
///     alpha 走独立的临界阻尼 `alpha_spring`：`from_alpha × (1 − alpha_progress)`，
///     无过冲 / 回闪；`e ≥ alpha_settle_ms` 时精确为 0（不再绘制）。L2 额外推迟 `stagger_ms`；
///   - 新行（L1 + L2）：L1 在 `enter_delay_ms`（0.34·D）后、L2 再推迟 `stagger_ms`（0.12·D），
///     自反侧 `-enter_shift_epx`（-12 Epx）以 0 初速临界阻尼单调滑向 0（无过冲、不回弹，
///     shift 始终 ≤ 0，直接平滑到位）；alpha 同样走临界阻尼 `alpha_spring`（`clamp(progress, 0, 1)`，
///     `e ≥ alpha_settle_ms` 后精确为 1）；延迟前 alpha=0 不绘制；
///   - 整段到新 L2 收敛 = `enter_delay_ms + stagger_ms + settle_ms`（1.36·D）；
/// - 位移按物理像素 f32 计算，整数部分进槽位、小数部分进 `TextItem::subpixel_offset`，
///   由 glyphon 按 0.25px 子像素档栅格化；
/// - 方向表（按最终屏幕坐标，`layout.rs` 的矩形与竖排直立层都直接使用这套坐标）：
///   横排（Top / Bottom）旧行向上（-y）、新行自下方（+y）上移就位；
///   竖排左任务栏旧行向右（+x）、新行自左方（-x）右移就位；
///   竖排右任务栏旧行向左（-x）、新行自右方（+x）左移就位。
///   竖排歌词是 `vertical=true` 的直立文字项，`gpu.rs::goes_to_rotated_layer` 明确不入旋转层，
///   所以位移必须直接加在屏幕 x 轴；不能照搬横排的 y 轴，也不能按整幅旋转的旧口径换算成 scene y；
/// - Reduced：100ms 线性纯 alpha 交叉淡入淡出，无位移、无入场延迟、无错峰；
/// - 过渡中再次换行：离场行的起始位移 / 速度 / alpha 为上一段的实际在屏值
///   （见 `update_line_transition`）。
#[allow(clippy::too_many_arguments)]
fn draw_lyric_transition(
    scene: &mut Scene,
    l: &LayoutOutput,
    style: &LyricsStyleOptions,
    dpi: u32,
    cur_px: i32,
    next_px: i32,
    transition: &LyricLineTransition,
    now: Instant,
    karaoke_active: bool,
    karaoke_target: Option<f32>,
    animated_ratio: f32,
    cross_shift_px: i32,
    ink_lit: Rgba8,
    ink_rest: Rgba8,
    ink_plain: Rgba8,
    ink_next: Rgba8,
    feather_em: f32,
) {
    let vertical = l.rotation_deg != 0;
    let cur = l.lyrics_cur;
    let next = l.lyrics_next;
    let main_len = if vertical { cur.h } else { cur.w };
    // v2.6.1 临界阻尼弹簧 + 错峰（Apple 风格，无过冲 / 不回弹）：
    // - 旧行（L1 / L2 各按自己的错峰相位）：位移弹簧从各自快照位移 / 初速度向 +exit_shift_epx
    //   运动；alpha 走独立的临界阻尼 alpha 弹簧（from_alpha × (1 − alpha_progress)），无过冲回闪；
    // - 新行：enter_delay（L2 再加 stagger）后自 -enter_shift_epx 以 0 初速滑向 0，
    //   临界阻尼单调减速直接到位（shift 始终 ≤ 0，不越过目标槽、不回弹）；alpha 走 alpha 弹簧，无过冲；
    // - 位移全程 f32 亚像素推进（整数槽位 + subpixel_offset），165Hz 下才连续。
    let (out_shift_c, _, out_alpha_c) = transition.leave_row_state(now, false);
    let (out_shift_s, _, out_alpha_s) = transition.leave_row_state(now, true);
    let (in_shift_c, _, in_alpha_c) = transition.enter_row_state(now, false);
    let (in_shift_s, _, in_alpha_s) = transition.enter_row_state(now, true);
    // 位移方向必须用最终屏幕坐标表达：`layout.rs` 输出的 `lyrics_cur/next` 本身就是 host 客户区的
    // 屏幕朝向坐标；竖排歌词逐格 `vertical=true` 由直立层按屏幕坐标直接绘制，不参与整幅旋转
    // （`gpu.rs::goes_to_rotated_layer`：`rotation_deg != 0 && !item.vertical` 才进旋转层）。
    // 因此横排沿屏幕 y 轴（离场方向向上 -y）；竖排沿屏幕 x 轴：
    // - 左任务栏（rotation_deg = +90）：从左往右 → 离场方向 +x；
    // - 右任务栏（rotation_deg = -90）：从右往左 → 离场方向 -x。
    // 统一映射 `motion = 离场方向 × shift_px`：旧行 shift 向 +exit_shift_epx 增大；
    // 新行 shift 起始为 -enter_shift_epx（沿离场方向为负 = 反侧），临界阻尼下始终 ≤ 0，
    // 自动从反侧单调滑入、不越过目标槽。
    // 曾按「整幅画面旋转」错误换算成 scene y，实际把竖排位移画成了屏幕上下（自下而上）。
    let exit_vec: (f32, f32) = if vertical {
        let dir = if l.rotation_deg > 0 { 1.0 } else { -1.0 };
        (dir, 0.0)
    } else {
        (0.0, -1.0)
    };
    let motion_of = |shift_epx: f32| -> (f32, f32) {
        let shift_px = epx_to_px_f32(shift_epx, dpi);
        (exit_vec.0 * shift_px, exit_vec.1 * shift_px)
    };
    let motion_out_c = motion_of(out_shift_c);
    let motion_out_s = motion_of(out_shift_s);
    let motion_in_c = motion_of(in_shift_c);
    let motion_in_s = motion_of(in_shift_s);
    let cur_font = cur_px as f32;
    let next_font = next_px as f32;
    let is_track_switch = transition.kind == TransitionKind::TrackSwitch;
    // 切歌旧行的擦亮快照自带「旧歌是否在擦亮」的口径；切句旧行跟随本帧开关。
    let from_karaoke = if karaoke_active || is_track_switch {
        transition.from_karaoke
    } else {
        None
    };
    let to_karaoke = if karaoke_active { karaoke_target } else { None };
    let from_color = if from_karaoke.is_some() { ink_rest } else { ink_plain };
    let to_color = if to_karaoke.is_some() { ink_rest } else { ink_plain };
    // 离场行：切歌用旧歌快照的对齐 / 居中；切句沿用本帧稳态值（槽位本来就不动）。
    let (out_ratio, out_cross) = if is_track_switch {
        (transition.from_align_ratio, transition.from_cross_shift_px)
    } else {
        (animated_ratio, cross_shift_px)
    };
    // 0) 被打断过渡的额外离场行（最多一层，`extra_ghost` ≤ 1），画在最底层：
    //    按自己的在屏位移 / 初速度 / alpha 沿同一退场弹簧继续淡出（L1 / L2 各按错峰相位）。
    if let Some(ghost) = transition.extra_ghost.as_ref() {
        let (ghost_shift_c, _, ghost_alpha_c) = transition.leave_spring_state(
            now,
            false,
            ghost.from_current_shift_epx,
            ghost.from_current_velocity_epx_per_ms,
            ghost.from_alpha,
        );
        let (ghost_shift_s, _, ghost_alpha_s) = transition.leave_spring_state(
            now,
            true,
            ghost.from_secondary_shift_epx,
            ghost.from_secondary_velocity_epx_per_ms,
            ghost.from_secondary_alpha,
        );
        if ghost.from_alpha > 0.0 && ghost_alpha_c > 0.001 && !ghost.from_current.is_empty() {
            let ghost_color = if ghost.from_karaoke.is_some() {
                ink_rest
            } else {
                ink_plain
            };
            draw_transition_row(
                scene,
                vertical,
                dpi,
                main_len,
                if is_track_switch {
                    transition.from_align_ratio
                } else {
                    animated_ratio
                },
                if is_track_switch {
                    transition.from_cross_shift_px
                } else {
                    cross_shift_px
                },
                feather_em,
                &style.spacing,
                TransitionRowDraw {
                    text: &ghost.from_current,
                    pos: (cur.x, cur.y),
                    font_px: cur_font,
                    is_current: true,
                    alpha: ghost_alpha_c,
                    color: ghost_color,
                    karaoke: ghost.from_karaoke.map(|f| (f, ink_lit)),
                    emphasis: true,
                    scroll_px: ghost.from_scroll_px,
                    motion: motion_of(ghost_shift_c),
                    fade_epx: style.hover_fade_epx,
                    medium: false,
                    scrim: style.scrim,
                },
            );
        }
        if ghost.from_secondary_alpha > 0.0
            && ghost_alpha_s > 0.001
            && let Some(text) = ghost.from_secondary.as_deref()
        {
            draw_transition_row(
                scene,
                vertical,
                dpi,
                main_len,
                animated_ratio,
                cross_shift_px,
                0.0,
                &style.spacing,
                TransitionRowDraw {
                    text,
                    pos: (next.x, next.y),
                    font_px: next_font,
                    is_current: false,
                    alpha: ghost_alpha_s,
                    color: ink_next,
                    karaoke: None,
                    emphasis: false,
                    scroll_px: 0.0,
                    motion: motion_of(ghost_shift_s),
                    fade_epx: 0.0,
                    medium: true,
                    scrim: style.scrim,
                },
            );
        }
    }

    // 1) 离场旧当前行（L1 槽原位）：按退场位移弹簧向离场方向移出，alpha 弹簧淡出。
    if !transition.from_current.is_empty() && out_alpha_c > 0.0 {
        draw_transition_row(
            scene,
            vertical,
            dpi,
            main_len,
            out_ratio,
            out_cross,
            feather_em,
            &style.spacing,
            TransitionRowDraw {
                text: &transition.from_current,
                pos: (cur.x, cur.y),
                font_px: cur_font,
                is_current: true,
                alpha: out_alpha_c,
                color: from_color,
                karaoke: from_karaoke.map(|f| (f, ink_lit)),
                emphasis: true,
                scroll_px: transition.from_scroll_px,
                motion: motion_out_c,
                fade_epx: style.hover_fade_epx,
                medium: false,
                scrim: style.scrim,
            },
        );
    }

    // 2) 离场旧第二行（L2 槽原位）：错峰 `stagger_ms` 后同样按退场弹簧移出并淡出（字重 500）。
    if let Some(text) = transition.from_secondary.as_deref()
        && out_alpha_s > 0.0
    {
        draw_transition_row(
            scene,
            vertical,
            dpi,
            main_len,
            out_ratio,
            out_cross,
            0.0,
            &style.spacing,
            TransitionRowDraw {
                text,
                pos: (next.x, next.y),
                font_px: next_font,
                is_current: false,
                alpha: out_alpha_s,
                color: ink_next,
                karaoke: None,
                emphasis: false,
                scroll_px: 0.0,
                motion: motion_out_s,
                fade_epx: 0.0,
                medium: transition.from_medium,
                scrim: style.scrim,
            },
        );
    }

    // 3) 入场新第二行（L2 槽原位：`enter_delay_ms + stagger_ms` 后自反侧滑回 0；alpha=0 不绘制）。
    if let Some(text) = transition.to_secondary.as_deref()
        && in_alpha_s > 0.0
    {
        draw_transition_row(
            scene,
            vertical,
            dpi,
            main_len,
            animated_ratio,
            cross_shift_px,
            0.0,
            &style.spacing,
            TransitionRowDraw {
                text,
                pos: (next.x, next.y),
                font_px: next_font,
                is_current: false,
                alpha: in_alpha_s,
                color: ink_next,
                karaoke: None,
                emphasis: false,
                scroll_px: 0.0,
                motion: motion_in_s,
                fade_epx: 0.0,
                medium: transition.to_medium,
                scrim: style.scrim,
            },
        );
    }

    // 4) 入场新当前行（L1 槽原位：`enter_delay_ms` 后自反侧临界阻尼单调滑回 0，直接到位；
    //    最后画，叠在离场行上方；alpha=0 不绘制）。
    if !transition.to_current.is_empty() && in_alpha_c > 0.0 {
        draw_transition_row(
            scene,
            vertical,
            dpi,
            main_len,
            animated_ratio,
            cross_shift_px,
            feather_em,
            &style.spacing,
            TransitionRowDraw {
                text: &transition.to_current,
                pos: (cur.x, cur.y),
                font_px: cur_font,
                is_current: true,
                alpha: in_alpha_c,
                color: to_color,
                karaoke: to_karaoke.map(|f| (f, ink_lit)),
                emphasis: true,
                scroll_px: 0.0,
                motion: motion_in_c,
                fade_epx: style.hover_fade_epx,
                medium: false,
                scrim: style.scrim,
            },
        );
    }
}

/// 入场动画总时长（毫秒）。**刻意比 AF 的 560ms 短得多**：
/// 任务栏寸土之地，超过 200ms 会被读成「卡了一下」而不是「过渡」。
const ENTER_MS: f32 = 150.0;
/// 单格自身的淡入时长（= 3 帧）。比 `ENTER_MS / 字数` 长，让相邻格**重叠**淡入 ——
/// 不重叠的话 18 字的英文行会拖到 1 秒以上才结束。
const ENTER_CELL_FADE_MS: f32 = 100.0;

/// 传这个值表示**不做入场**（下一行、无逐字数据的行）：远大于任何入场时长，
/// `enter_progress` 恒返回 1.0。
const ENTER_OFF: f32 = f32::INFINITY;

/// 第 `idx` 格在入场中的 alpha 乘数（0..=1）。
///
/// # 为什么逐字级联是**零额外帧**
///
/// 播放中本来就 20 Hz 出帧，入场只是把已有的帧里的 alpha 改了个数 ——
/// 不新增帧、不新增排版、不碰 `LayoutKey`。这是本方案里性价比最高的一条动画。
///
/// # 为什么竖排能做而横排做不了
///
/// 竖排混排已经做到**一格一个 `TextItem`**（`push_vertical_mixed`），
/// 逐格 alpha 天然可寻址。横排是一整个 item，只能整列一起淡。
///
/// # 边界
///
/// - `elapsed >= ENTER_MS + 一格错开量` ⇒ 恒 1.0（入场结束后不再受影响，
///   中途才拿到歌词的行也不会播入场，因为它进来时 elapsed 已经很大）；
/// - `total <= 1` ⇒ 没有「错开」可言，整格用 `ENTER_CELL_FADE_MS` 淡入。
fn enter_progress(elapsed_ms: f32, idx: usize, total: usize) -> f32 {
    if total <= 1 {
        return (elapsed_ms / ENTER_CELL_FADE_MS).clamp(0.0, 1.0);
    }
    // 让**最后一格**正好在 ENTER_MS 结束：stagger = (ENTER_MS − fade) / (total−1)。
    let span = (ENTER_MS - ENTER_CELL_FADE_MS).max(0.0);
    let stagger = span / (total - 1) as f32;
    let start = idx as f32 * stagger;
    ((elapsed_ms - start) / ENTER_CELL_FADE_MS).clamp(0.0, 1.0)
}

/// 竖排羽化切点：返回「**正在唱的那个字**」的下标与它的完成度。
///
/// # 与 `lit_cut`（ceil）的关系
///
/// `lit_cut = ceil(字数 × f)` 是「前 n 个字全亮」的整字边界 —— 它把正在唱的那个字
/// **算作全亮**。羽化要做的正是把这个字从「全亮」里拆出来：
///
/// ```text
/// exact   = 字数 × f
/// full    = floor(exact)          ← 下标 < full 的字全亮
/// partial = full                  ← 这个字唱到 progress = exact − full
/// ```
///
/// 所以调用方必须让羽化档**优先于** `is_lit`，否则 `full < ceil(exact)` 恒成立、
/// 那个字仍被算作全亮，羽化形同虚设（我第一版就踩了这个：条件写成 `&& !is_lit`，
/// 结果 `feathered` 永远是 `None`，测试一条都不红）。
///
/// 返回 `None`：没有逐字信息、正好卡在整字边界（progress = 0）、或整行唱完。
fn feather_cursor(total_chars: usize, fraction: f32) -> Option<(usize, f32)> {
    if total_chars == 0 {
        return None;
    }
    let f = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let exact = (total_chars as f32) * f;
    let full = exact.floor() as usize;
    let progress = exact - full as f32;
    if progress <= 0.0 || full >= total_chars {
        return None;
    }
    Some((full, progress))
}

/// 竖排混排：把一行歌词按「直立段 / 旋转段」分别产出 `TextItem`。
///
/// # 两类的落点不同
///
/// | 类 | `TextItem::vertical` | 槽位 | 谁画 |
/// |---|---|---|---|
/// | 直立字 | `true` | 一格（`glyph_px` 高） | `text_upright` 层，直接画主目标 |
/// | 旋转段 | `false` | 整段长度 | `text_rot` 层，画进中间纹理再 90° 贴回 |
///
/// 所以**只靠 `TextItem::vertical` 一个布尔就能分对层**，不需要给渲染层
/// 加新字段 —— 这正是 v0.4 选「拆两个 `TextLayer`」而没有改着色器的原因。
///
/// # 每格都要单独求交（`clip_to_slot`）
///
/// 滚动时第一格会滑出槽位上方。给整段一个矩形再交给 glyphon 裁剪做不到
/// 「只丢掉滑出的那几格」—— `TextArea` 的裁剪框是矩形，不是「有序格子列表」。
/// 一格一个 `TextItem` 反而是最直接的：滑出去的格算不出交集，直接不产出。
///
/// # 正字法
///
/// 竖排下全角标点换竖排表示形式（`。` → `︒`）并下移 `punct_dy`。横排走不到
/// 这个函数，所以不存在「横排句号跑到字顶上」的问题。
/// 竖排混排渲染（默认不加粗）。
///
/// # 为什么保留这个 10 参数的壳
///
/// `push_vertical_mixed` 有 29 个调用点（27 个在测试里）。加字重这件事只跟
/// 「当前行 / 下一行」有关，与其余 9 个参数毫无关系 —— 若直接给下面那个
/// 函数多塞一个参数，29 个调用点全要改，而其中 27 个只是补个 `false`。
///
/// 所以拆成「壳 + 实现」：壳保持原签名（调用点零改动），
/// 需要加粗的两处（横排当前行、竖排当前行）直接调 `_impl` 传 `true`。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn push_vertical_mixed(
    scene: &mut Scene,
    text: &str,
    slot: Rect,
    glyph_px: f32,
    color: Rgba8,
    dpi: u32,
    scroll_px: f32,
    karaoke: Option<(f32, Rgba8)>,
    ellipsis: bool,
    enter_ms: f32,
) {
    push_vertical_mixed_impl(
        scene, text, slot, glyph_px, color, dpi, scroll_px, karaoke, ellipsis, enter_ms, false,
        // 壳路径（29 个调用点里的 27 个测试点 + 下一行）：尾端渐隐只在
        // **内容真的被槽尾截断**时才有意义，而「下一行」走的是省略号截断，
        // 是自己画 `…` 收尾、不是硬切，所以不启用。0 = 关闭。
        0.0,
    );
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn push_vertical_mixed_impl(
    scene: &mut Scene,
    text: &str,
    slot: Rect,
    glyph_px: f32,
    color: Rgba8,
    dpi: u32,
    scroll_px: f32,
    karaoke: Option<(f32, Rgba8)>,
    ellipsis: bool,
    enter_ms: f32,
    emphasis: bool,
    edge_fade_px: f32,
) {
    // 兼容旧调用点的 12 参实现（测试 + 下一行壳路径）：等价于 `feather_em = 0.0`
    // 的旧硬切 / 预混行为。批次 3 的软擦亮走 [`push_vertical_mixed_full`]。
    push_vertical_mixed_full(
        scene,
        text,
        slot,
        glyph_px,
        color,
        dpi,
        scroll_px,
        karaoke,
        ellipsis,
        enter_ms,
        emphasis,
        false,
        edge_fade_px,
        0.0,
        &meowody_core::LyricsSpacingConfig::default(),
        &[],
        0.0,
    );
}

#[allow(clippy::too_many_arguments)]
fn push_vertical_mixed_full(
    scene: &mut Scene,
    text: &str,
    slot: Rect,
    glyph_px: f32,
    color: Rgba8,
    _dpi: u32,
    scroll_px: f32,
    // 逐字擦亮：`(已唱字数比例, 已唱的颜色)`。`None` = 没有逐字信息 ⇒ **整行同色、
    // 不做任何逐字动画**（下一行就是这个情况 —— 用户 2026-12-11 裁决：
    // 擦亮只属于当前行，下一行是静态预告，「DINOSAUR」在下一行必须整段一次出现）。
    karaoke: Option<(f32, Rgba8)>,
    // 超长时以省略号收尾（下一行，AC-5.5）；当前行是 `false`（超长靠滚动，不截断）。
    ellipsis: bool,
    // 入场动画已进行到第几毫秒（`at − 当前行 start`）。**下一行传 0 且必须配
    // `karaoke=None`**：用户裁决「下一行是静态预告，不许有动画」。
    // 传 `ENTER_OFF` 表示完全不入场（无逐字数据的行、或竖排关闭时）。
    enter_ms: f32,
    // 加粗（P0-C）：只有**当前行**为 `true`。
    //
    // 白色系下三档层级全靠 alpha，实测 255 / 211 / 193 —— 相邻差 44 与 17.6
    // 够分辨，但下一行 3.06:1 正好踩 WCAG 门槛。alpha 不能再降
    // （165/135 方案会跌到 2.78:1），颜色已由用户裁决回退 ——
    // 字重是唯一还能拉开层级的轴（apple-design §15）。
    emphasis: bool,
    // 批次 6：中等字重 500 档（海报兜底的歌手行）。`emphasis` 为 true 时以加粗优先。
    medium: bool,
    // 歌词槽**尾端**的 alpha 渐隐带宽（Px）。`0.0` = 关闭（见
    // `meowody_core::LYRIC_EDGE_FADE_EPX` 与 `edge_fade_alpha` 的文档）。
    //
    // 为什么是参数而不是常量：**下一行**走省略号收尾（自己画 `…`），
    // 不需要溶出；只有当前行可能因为内容超长而在槽底被硬切。
    // 用参数让「谁需要渐隐」由调用点显式决定，测试也能传 0 拿基线。
    edge_fade_px: f32,
    // 批次 3a 软擦亮过渡带宽度（em 比例）。`0.0` = 旧行为：整字硬切 + 正在唱的字预混中间色。
    // `>0.0` 且 `karaoke` 为 `Some` 时：直立格 / 旋转段各自拿**局部进度**交给渲染层
    // 逐像素软擦，本函数**不再**预混整格颜色（`item.color` = 未唱色，已唱色走 `with_karaoke`）。
    feather_em: f32,
    // 批次 4a：字距档位 / 字号缩放（主字距随字号一起缩放）。
    spacing: &meowody_core::LyricsSpacingConfig,
    // 歌词升级 L5：真实逐字词段（空 = 退回 `karaoke` 线性比例，保证「无逐字源不伪造」）。
    word_spans: &[meowody_render::LyricWordSpan],
    playhead_ms: f64,
) {
    // 直立格的边长 = 字号（`LYRIC_CUR_CROSS_EPX == LYRIC_CUR_EPX == 18`）。
    // 与 `LYRIC_NEXT` 的关系同理（16/16），所以不用分当前行/下一行。
    let cell = glyph_px.max(1.0);
    // 竖排主字距（用户 2026-12-15「字间距加一点，挤在一起太丑」）：每格画完之后
    // 沿主轴多留这么宽的空白，下一格才起笔。只影响主轴排版，不动字号、不动交叉轴。
    // **测量端 `vertical_content_len` 必须用同一公式**，否则滚动锚点会漂。
    let gap = spacing.main_gap_px(glyph_px) as f32;

    // 逐段先量长度（旋转段要真实测量，直立段一格 = 字号）。循环里复用。
    let segs = meowody_render::split_segments(text);
    let lens: Vec<f32> = segs
        .iter()
        .map(|seg| match seg {
            meowody_render::Segment::Upright(_) => cell,
            meowody_render::Segment::Rotated(run) => meowody_render::vertical::measure_run_px(run, glyph_px).max(cell),
        })
        .collect();
    // 每段沿主轴的"步进" = 内容长度 + 字间距（字后留白）。clip 高度仍用裸 `len`
    // （空白不是字身），但游标推进、总长、截断一律用带 gap 的步进，口径统一。
    // v1.3 真机反馈「字间距有时莫名其妙变小」：竖排全角标点会被下移
    // `punct_dy`（18px 字号下 4px）以落在格内正中，但旧步进仍是 `18 + 2`，
    // 等于把标点的墨迹向下推了 4px 却不让后面的字跟着让位 ⇒ 标点后的字
    // 比普通字距贴近约 4px（所以只在含标点的位置「有时变小」）。
    // 现在把这段下移量同时计入该格的 advance，绘制游标与内容测量共用；
    // 普通字 / 旋转段仍保持原来的 `len + gap`，不影响既有字距。
    let steps: Vec<f32> = segs
        .iter()
        .zip(lens.iter())
        .map(|(seg, &len)| len + gap + vertical_punct_advance(seg, glyph_px))
        .collect();
    let total_len: f32 = steps.iter().sum();

    // # 下一行：超长截断 + 省略号（AC-5.5）
    //
    // 真机缺陷（用户 2026-12-11）：下一行以前**不走混排路径**，整句按
    // 「一字一格直立」竖排 —— 英文变成「一个字母一个字母」竖着堆。
    // 现在下一行走同一个函数（只差字号），截断按段整段取舍：
    // **旋转段不许从中间截**（拆词），放不下就整段不要、补省略号。
    let mut keep = segs.len();
    let mut append_ellipsis = false;
    if ellipsis && total_len > slot.h as f32 {
        let mut acc = 0.0f32;
        keep = 0;
        for (i, &step) in steps.iter().enumerate() {
            if acc + step > slot.h as f32 - cell {
                break;
            }
            acc += step;
            keep = i + 1;
        }
        append_ellipsis = true;
    }

    // # 当前行：滚动量必须按「装不装得下」夹（真机缺陷修复）
    //
    // 竖排的滚动是在这里**直接减进 cursor** 的（一格一个 `TextItem`，
    // 渲染层的 `max_scroll` 夹取只作用于 `TextItem::scroll_px` 字段，
    // 竖排路径把它恒留 0 ⇒ 夹取形同虚设）。后果（用户 2026-12-11 真机报告）：
    // - 「这一分一秒全都停止」8 个字整列装得下，却整列向上滚；
    // - 「DINOSAUR」整段被 `clip_to_slot` 从下往上裁掉，像「从下往上消失」。
    //
    // 裁决口径（AC-5.5）：**超长了才滚动**。`scroll` 最多只允许
    // 「超出槽位的那一截」，装得下 ⇒ 0 ⇒ 一个字都不动，擦亮原地进行。
    let content_len: f32 = steps.iter().take(keep).sum();
    let raw_scroll = scroll_px;
    let scroll_px = scroll_px.clamp(0.0, (content_len - slot.h as f32).max(0.0));
    // 诊断：夹取**之后**的滚动量。
    //
    // `build_lyrics` 里那条「跑马灯输入」打在夹取之前，报的是锚点/匀速公式的
    // 原始输出；屏幕上真正生效的是这个夹取值。验锚点滚动时必须看后者 ——
    // 否则「日志说滚了 300 px、屏幕只动 100 px」会被误判成渲染坏了，
    // 实际是内容只超出 100 px（夹取本来就该生效）。
    tracing::debug!(
        scroll_applied = scroll_px,
        scroll_raw = raw_scroll,
        content_len = content_len,
        slot_h = slot.h,
        ellipsis = ellipsis,
        "滚动夹取"
    );

    // 槽位沿主轴（y）从 `slot.y` 开始，滚动时整体上移。
    let mut cursor = slot.y as f32 - scroll_px;

    // 逐字擦亮的切点：**按字数**算（与 `TextItem::karaoke_split` 同口径），
    // 但这里要按「第几个字」逐个上色，不能整段一个颜色 ——
    // 竖排的直立字是一个字一个 `TextItem`，天然可以逐字上色。
    //
    // 切点必须**跨段累计**：`我 love 你` 里「love」四字算 4 个，
    // 若每段各算各的，切点会落在段内而不是整行的正确位置。
    let total_chars = text.chars().count();
    // L5：有真实词段时按每字的起止算精确已唱字数（不再按整行线性摊）；
    // 无逐字信息时完全沿用既有 `karaoke` 比例路径。
    // 词段必须覆盖当前显示行的字符数才采用；若显示文本被过滤/净化导致错齐，退回行级比例，绝不错擦。
    let spans_match = !word_spans.is_empty()
        && (word_spans.iter().map(|span| span.char_count()).sum::<usize>()).abs_diff(total_chars) <= 1;
    let exact_chars: Option<f32> = if spans_match && total_chars > 0 {
        let per_char = meowody_render::lyric_view::char_lit_progress_by_count(total_chars, word_spans, playhead_ms);
        Some(per_char.iter().sum::<f32>().clamp(0.0, total_chars as f32))
    } else {
        None
    };
    let lit_cut: Option<usize> = exact_chars
        .or_else(|| {
            karaoke.map(|(f, _)| {
                let f = if f.is_finite() { f.clamp(0.0, 1.0) } else { 1.0 };
                (total_chars as f32) * f
            })
        })
        .map(|exact| exact.ceil() as usize);
    // # 切点羽化：正在唱的那一个字按完成度混色（UI 美化）
    //
    // 只有 `lit_cut` 时整行是「前 n 个字全亮、其余全暗」，20 Hz 下观感是
    // **字与字之间啪啪跳**。补上「第 n 个字亮到几成」就有擦过去的连续感。
    //
    // `feather_cursor` 是 `floor` 口径：它给的格子下标 = `floor(字数 × f)`，
    // 正好是上面 `ceil` 切点里**最后一个被算作全亮的格子** —— 由 `feathered`
    // 接管成中间色（上色处已让 feathered 优先于 `is_lit`）。
    // 卡在整字边界（progress=0）时不羽化，避免起点残留半亮字。
    let feather = exact_chars
        .or_else(|| karaoke.map(|(f, _)| (total_chars as f32) * if f.is_finite() { f.clamp(0.0, 1.0) } else { 1.0 }))
        .and_then(|exact| {
            let f = if total_chars > 0 {
                exact / total_chars as f32
            } else {
                0.0
            };
            feather_cursor(total_chars, f)
        });
    let lit_color = karaoke.map(|(_, c)| c).unwrap_or(color);
    let mut seen: usize = 0;
    // 批次 3a：软擦亮（feather_em > 0 且有逐字数据）。此时**不预混整格颜色**，
    // 而是把「本格 / 本段的局部进度」交给渲染层逐像素擦（`with_karaoke_soft`）。
    let soft_karaoke = feather_em > 0.0 && karaoke.is_some();
    let karaoke_exact: Option<f32> = exact_chars.or_else(|| {
        karaoke.map(|(f, _)| {
            let f = if f.is_finite() { f.clamp(0.0, 1.0) } else { 1.0 };
            f * total_chars as f32
        })
    });

    for ((seg, &len), &step) in segs.iter().zip(lens.iter()).zip(steps.iter()).take(keep) {
        match seg {
            meowody_render::Segment::Upright(ch) => {
                let ch = *ch;
                // 这一格是「已唱 / 正在唱 / 未唱」中的哪一种。直立字一格一个
                // `TextItem`，所以逐字上色在这里是天然可做的（横排只能按 span 切）。
                let cell_index = seen;
                let is_lit = lit_cut.is_some_and(|cut| cell_index < cut);
                // 羽化档：正在唱的那个字。**必须优先于 is_lit** ——
                // `lit_cut` 是 ceil，会把该字算作全亮；若条件写成 `&& !is_lit`，
                // 羽化永远取不到值（我第一版就犯了这个错，测试全绿但屏幕上照旧跳字）。
                let feathered = feather.filter(|(idx, _)| *idx == cell_index).map(|(_, p)| p);
                seen += 1;
                if let Some(r) = meowody_render::vertical::clip_to_slot(slot, cursor, len) {
                    // 正字法：换形 + 下移。两者必须同时做 —— 只换形不下移，
                    // 墨迹会贴在格子上沿（实测 `U+FE12` 落在 y 0..2）。
                    let shown = meowody_render::vert_form(ch);
                    let dy = if meowody_render::vertical::needs_dy(ch) {
                        meowody_render::vertical::punct_dy(glyph_px)
                    } else {
                        0
                    };
                    // `clip_to_slot` 已经夹过高度，下移量不能把它顶出槽底。
                    let room = (slot.bottom() - r.y).max(1);
                    let dy = dy.min(room.saturating_sub(1));
                    // # 「排版原点」与「可见裁剪窗」必须分开（v1.5 真机缺陷）
                    //
                    // `r` 是「这一格与槽位的交集」——它会把已经滑到槽顶之上、
                    // 只露下半截的**顶格**的 y 钉在 `slot.y`。以前直接拿它当
                    // 排版矩形 ⇒ 顶格不动、后面的格子却跟着游标上移 ⇒ 看起来
                    // 就是「第一个字没参加滚动，后面的字向上盖在它上面」。
                    //
                    // 现在：排版矩形用完整一格的 `full`（y 跟着游标走，可以为负 /
                    // 小于 slot.y，字真的往上滚），可见区域交给 `clip_rect`（恒在
                    // 槽内）—— glyphon 按 `TextBounds` 裁像素，glyph 从 `full.y`
                    // 开始画、高出槽顶的部分被裁掉，露出的正是该字的下半截。
                    // 底格（贴槽底被截断）行为不变：`full` 顶不动，`vis` 裁底。
                    let vis = Rect::from_xywh(r.x, r.y + dy, r.w, (r.h - dy).max(1));
                    let full = Rect::from_xywh(r.x, cursor.round() as i32 + dy, r.w, len.round().max(1.0) as i32);
                    if soft_karaoke {
                        // 批次 3a 软擦亮：本格局部进度 = clamp(全局精确字数 − 本格下标, 0..1)。
                        // 整格已唱 = 1.0、未唱 = 0.0、边界格 = 小数；**不预混**颜色 ——
                        // `item.color` 留未唱色，已唱色交给 `with_karaoke`，由渲染层逐像素过渡。
                        let local = karaoke_exact
                            .map(|exact| (exact - cell_index as f32).clamp(0.0, 1.0))
                            .unwrap_or(0.0);
                        // 入场 / 槽尾渐隐仍按格乘 alpha（rest 与 lit 同乘，色相不漂）。
                        let enter = enter_progress(enter_ms, cell_index, total_chars);
                        let fade =
                            meowody_render::vertical::edge_fade_alpha(vis.y as f32, slot.bottom() as f32, edge_fade_px);
                        let rest_c = color.with_alpha((color.a as f32 * enter * fade).round() as u8);
                        let lit_c = lit_color.with_alpha((lit_color.a as f32 * enter * fade).round() as u8);
                        let mut item = meowody_render::TextItem::new(shown.to_string(), glyph_px, cell, rest_c, full)
                            .with_vertical(true)
                            .with_karaoke(local, lit_c)
                            .with_karaoke_soft(feather_em)
                            .with_clip_rect(vis);
                        if emphasis {
                            item = item.with_emphasis();
                        } else if medium {
                            item = item.with_medium();
                        }
                        scene.push_text(item);
                        cursor += step;
                        continue;
                    }
                    // 三档上色：已唱=强调色、正在唱=按完成度混、未唱=rest 色。
                    //
                    // 混色同时插值 alpha（rest a180 → lit a255），所以「正在唱的字」
                    // 是**既更亮又更实**地浮出来 ——
                    // 这让它成为整行里唯一在动的像素，视线自然跟上。
                    let mut c = if let Some(p) = feathered {
                        lit_color.mix(color, 1.0 - p)
                    } else if is_lit {
                        lit_color
                    } else {
                        color
                    };
                    // 逐字级联入场：每格按自己的错开时间淡入（UI 美化，零额外帧）。
                    //
                    // 只乘 alpha、不动 RGB —— 否则入场期间字的色相会随透明度漂移。
                    c = c.with_alpha((c.a as f32 * enter_progress(enter_ms, seen - 1, total_chars)).round() as u8);
                    // 槽尾渐隐（B2'）：只影响「贴着槽底被截断」的那一两格。
                    //
                    // 位置用**格子在屏幕上的实际起点 `r.y`**，不是排版用的 `cursor`：
                    // `cursor` 是未取整的主轴位置，而 `r.y` 已经被 `clip_to_slot`
                    // 夹进槽内 —— 渐隐要跟着「屏幕上看起来在哪」走。
                    let fade =
                        meowody_render::vertical::edge_fade_alpha(vis.y as f32, slot.bottom() as f32, edge_fade_px);
                    c = c.with_alpha((c.a as f32 * fade).round() as u8);
                    let mut item = meowody_render::TextItem::new(shown.to_string(), glyph_px, cell, c, full)
                        .with_vertical(true)
                        .with_clip_rect(vis);
                    if emphasis {
                        item = item.with_emphasis();
                    } else if medium {
                        item = item.with_medium();
                    }
                    scene.push_text(item);
                }
                cursor += step;
            }
            meowody_render::Segment::Rotated(run) => {
                // 长度用上面预量的 `len`（截断判断也用的是它，两处必须同值）。
                // 旋转段是**一个** `TextItem`（整段横躺，不能拆），
                // 所以逐字擦亮只能按「这段覆盖了几个字、其中几个已唱」算比例，
                // 交给 `with_karaoke` 在段内按字数切 span。
                let seg_chars = run.chars().count();
                let seg_start = seen;
                let seg_lit = lit_cut.map(|cut| {
                    let done = cut.saturating_sub(seen).min(seg_chars);
                    if seg_chars == 0 {
                        0.0
                    } else {
                        done as f32 / seg_chars as f32
                    }
                });
                seen += seg_chars;
                if let Some(r) = meowody_render::vertical::clip_to_slot(slot, cursor, len) {
                    // `vertical = false` ⇒ 进旋转层；`with_rotation_override(90)` 固定
                    // 顺时针方向：左侧任务栏本来 +90，右侧任务栏也按 +90 贴回，于是
                    // 英文歌词的阅读方向与长句跑马灯方向在左右任务栏上都与左侧一致。
                    // （右侧保持 -90 的只有 hover 时间等跟随场景朝向的文字项。）
                    //
                    // `single_line(true)`：旋转段在中间纹理里必须排成**一行**，
                    // 折行会让整段变成一列横躺的方块。
                    //
                    // # 旋转段的滚动不能靠 cursor（真机缺陷，用户 2026-12-11）
                    //
                    // `clip_to_slot` 把矩形与槽位求交：段比槽长时，**无论 cursor
                    // 上移多少，交集恒等于整个槽** ⇒ 文字永远从槽顶开始画 ⇒
                    // 滚动在视觉上完全不存在，尾部永远被裁。
                    // 直立段没这个问题（一格一个 item，滑出槽的格子交集为空、
                    // 自然不画），但整段一个 item 的旋转段必须把偏移交给
                    // item 自己的 `scroll_px`：旋转层把它映射到中间纹理的 x 轴
                    // （= 屏幕主轴 y），由渲染层按真实测量宽度夹取。
                    //
                    // 偏移量 = 段起点滑到槽顶之上的那一段。
                    let internal = (slot.y as f32 - cursor).max(0.0);
                    // # 旋转段要留出字母的下行空间（真机缺陷，用户 2026-12-11）
                    //
                    // 竖排时旋转段被整幅转 90°，所以 `rect` 的**交叉轴**（屏幕 x）
                    // 对应的是排版坐标系里的**字高方向**。`clip_to_slot` 给的 `w`
                    // 恒为一个格子宽（= 字号 18 px），而英文字母的墨迹在字高方向
                    // 超过 1em：`g`/`y`/`p` 的下行部分在 Microsoft YaHei UI 下
                    // 是 `521/2048 ≈ 0.254em`，18 px 字号约 **4.6 px**。
                    // 后果：`g` 的下半截被裁掉，看起来像 `o`（用户原话）。
                    //
                    // # 往哪边扩
                    //
                    // 旋转层的坐标换算是 `dst(x, y) ← src(y, H − x)`（左侧任务栏）。
                    // 排版坐标系 y 增大 ⇒ 屏幕 x **减小**。所以下行部分朝屏幕左侧
                    // 伸出：`r.x` 减小、`r.w` 增大，**右边界不动**。
                    // 右边界不动这点很重要 —— 旋转矩形在排版系里的起点 x 由
                    // `r.y`/`r.h` 决定，与 `r.w` 无关，所以扩宽不会让文字位移，
                    // 只是把裁剪窗口向下（排版系）放宽。
                    //
                    // 4.6 px 会伸进 `LYRIC_COLUMN_GAP_EPX = 4` 的列间距里，
                    // 差 0.6 px 被下一列的起笔留白吸收 —— 实测可用。
                    let descender = (glyph_px * ROTATED_DESCENDER_EM).ceil() as i32;
                    let new_x = r.x - descender;
                    let r = Rect::from_xywh(
                        new_x.max(0),
                        r.y,
                        // 左边界被夹到 0 时，宽度相应少算，保持右边界不变。
                        r.w + (r.x - new_x.max(0)),
                        r.h,
                    );
                    // 旋转段整段一个 item：入场按**整段**淡（不再按字母错开 ——
                    // 一个单词内部逐字母浮现会读成「字在抖」）。
                    //
                    // ⚠️ 必须**同时淡 `color` 与 `lit_color`**：有擦亮时颜色是
                    // `set_rich_text` 烘进排版缓存的（见 `LayoutKey::lit_colors`），
                    // 只淡 item 的 `color` 对已唱那半毫无作用。
                    // 槽尾渐隐（B2'）已经**改由旋转层的片元着色器逐像素做**，
                    // 不再乘进 item 的颜色 —— 一个 `TextItem` 只有单个 `color.a`，
                    // 整段一个 item 时无法表达「段尾淡出」。
                    //
                    // 这里只把「带」与「交叉轴区间」交给 `Scene`，由
                    // `blit_rotated_text` 塞进 `RotParams`（见 `gpu/shader.rs`）。
                    //
                    // **只在旋转段里设，且不设 `else` 清除**：下一行走壳路径
                    // （`edge_fade_px == 0`），若写成「0 就清零」会把它清掉 ——
                    // 顺序是先当前行、后下一行，渲染时字段已被下一行抹成 0。
                    // Scene 每帧 `Scene::new` 重建，不存在跨帧残留。
                    //
                    // 交叉轴区间用**当前行槽**的 x 范围（竖排下 `slot.x` 就是
                    // cross_start）：当前行与下一行在主轴上共用同一段 y，
                    // 不限定区间会把下一行静态预告的尾部一起淡掉。
                    if edge_fade_px > 0.0 {
                        scene.rot_edge_fade_px = edge_fade_px;
                        scene.rot_edge_fade_cross = Some((slot.x, slot.x + slot.w));
                    }
                    let seg_enter = enter_progress(enter_ms, seg_start, total_chars);
                    let fade = |c: Rgba8| -> Rgba8 { c.with_alpha((c.a as f32 * seg_enter).round() as u8) };
                    let mut item = meowody_render::TextItem::new(run, glyph_px, cell, fade(color), r)
                        .with_single_line(true)
                        .with_rotation_override(90);
                    if emphasis {
                        item = item.with_emphasis();
                    } else if medium {
                        item = item.with_medium();
                    }
                    if internal > 0.0 {
                        item = item.with_scroll_px(internal);
                    }
                    if soft_karaoke {
                        // 批次 3a 软擦亮：本段局部进度 = (全局精确字数 − 段起始字下标) / 段字数，
                        // 夹到 0..1；不预混，交给渲染层在段内逐像素软擦。
                        let local = karaoke_exact
                            .map(|exact| {
                                if seg_chars == 0 {
                                    0.0
                                } else {
                                    ((exact - seg_start as f32) / seg_chars as f32).clamp(0.0, 1.0)
                                }
                            })
                            .unwrap_or(0.0);
                        item = item.with_karaoke(local, fade(lit_color)).with_karaoke_soft(feather_em);
                    } else if let Some(f) = seg_lit {
                        item = item.with_karaoke(f, fade(lit_color));
                    }
                    scene.push_text(item);
                }
                cursor += step;
            }
        }
    }

    // 截断过的下一行：末尾补一个省略号格。
    if append_ellipsis && let Some(r) = meowody_render::vertical::clip_to_slot(slot, cursor, cell) {
        let item = meowody_render::TextItem::new("…".to_string(), glyph_px, cell, color, r).with_vertical(true);
        scene.push_text(item);
    }
}

/// 竖排一行歌词沿主轴（y）的**实测**内容长度。
///
/// 与 `push_vertical_mixed` 内部的度量**完全同一套**：直立段一格 = 字号，
/// 旋转段用 `measure_run_px`（cosmic-text 真实排版宽度）。
///
/// # 为什么必须共用
///
/// 锚点公式（`anchored_scroll`）与夹取（`push_vertical_mixed` 里那句 `clamp`）
/// 分处两个函数，若一个用估算一个用实测，就会「该滚的时候不动、动的时候幅度全错」。
/// 抽成这一个函数，两边调它，坐标系统一。
///
/// # 成本
///
/// `measure_run_px` 首次调用要建 `FontSystem`（实测 ~81 ms，一次性），
/// 之后每段约 78 µs。当前行每帧最多几段 ⇒ 20 Hz 下可忽略。
#[cfg(test)]
fn vertical_content_len(text: &str, glyph_px: f32, dpi: u32) -> f32 {
    vertical_content_len_with_spacing(text, glyph_px, dpi, &meowody_core::LyricsSpacingConfig::default())
}

/// 批次 4a：带字距档位的实测长度。绘制与测量走同一公式，避免锚点漂移。
fn vertical_content_len_with_spacing(
    text: &str,
    glyph_px: f32,
    _dpi: u32,
    spacing: &meowody_core::LyricsSpacingConfig,
) -> f32 {
    let cell = glyph_px.max(1.0);
    // 与 `push_vertical_mixed_impl` 同一口径：每段步进 = 内容长度 + 主字距。
    // 字距用同一 `px_from_epx(LYRIC_MAIN_GAP_EPX, dpi)`，两处不能各算各的 ——
    // 否则锚点（`anchored_scroll` 吃这个长度）与绘制游标错位，又是「日志说滚、
    // 屏幕没动」的老坑。
    let gap = spacing.main_gap_px(glyph_px) as f32;
    let segs = meowody_render::split_segments(text);
    let lens: Vec<f32> = segs
        .iter()
        .map(|seg| match seg {
            meowody_render::Segment::Upright(_) => cell,
            meowody_render::Segment::Rotated(run) => meowody_render::vertical::measure_run_px(run, glyph_px).max(cell),
        })
        .collect();
    segs.iter()
        .zip(lens.iter())
        .map(|(seg, &len)| len + gap + vertical_punct_advance(seg, glyph_px))
        .sum()
}

/// 竖排某一格要在 `len + gap` 之外额外预留的主轴位移。
///
/// 只有需要格内下移的全角标点（[`needs_dy`]）才返回 [`punct_dy`]：
/// 下移如果不计入 advance，下一格就会紧贴在标点下方，形成「时大时小」的字距。
/// 绘制（`push_vertical_mixed_full` 的 `steps`）与测量（`vertical_content_len`）
/// **必须共用这一个函数**，否则滚动锚点会与实际落点错位。
fn vertical_punct_advance(seg: &meowody_render::Segment, glyph_px: f32) -> f32 {
    match seg {
        meowody_render::Segment::Upright(ch) if meowody_render::vertical::needs_dy(*ch) => {
            meowody_render::vertical::punct_dy(glyph_px) as f32
        }
        _ => 0.0,
    }
}

/// 当前行的跑马灯偏移（AC-5.5「当前行超长时滚动」）。
///
/// # 返回的是「沿主轴走了多少像素」，**不带方向**
///
/// v0.3 起横排与竖排都要滚。这个函数只负责算标量偏移，方向由渲染层按
/// `TextItem::vertical` 决定消费轴：横排 `PreparedArea::left()` 减它（向左），
/// 竖排 `top()` 减它（向上）。
///
/// 所以公式本身不用改，也不用为竖排单独写一个函数——两轴的「末端贴齐」
/// 语义完全一样（`measured_w - rect.w` / `measured_h - rect.h`），只是夹取
/// 用的尺寸不同。把方向塞进应用层反而会把「应用层说要不要滚、渲染层说能滚多远」
/// 的分工弄乱。
///
/// # 为什么是「只往前滚、不来回摆」
///
/// 需求要的是「**左侧裁切、末端可见**」——也就是用户必须能看到句子的结尾。
/// 来回摆动（经典跑马灯）在歌词上很吵，而且一行只显示几秒，
/// 摆一次就被下一行打断，读起来更费劲。这里的做法是：
///
/// 1. 先停在开头 900 ms（让人读完前半句）；
/// 2. 之后按 24 Epx/s 匀速前移；
/// 3. 移到「末端贴齐边界」就停住（`TextLayer` 负责夹，见 `PreparedArea::scroll_px`）。
///
/// 放得下的短句偏移会一路被夹成 0，所以短歌词完全不动。
///
/// # 为什么不在这个函数里放「滚完回开头」
///
/// 那需要知道排版后的长度，而排版在渲染层。把 `measured_w` / `measured_h`
/// 反向传回应用层会把两层的依赖方向搞乱（应用层说要不要滚，渲染层说能滚多远）。
/// 按**逐字进度**算的滚动锚点（v0.4 §3.6.6，AF 的 `horizontalScrollAnchorRatio`）。
///
/// # 与 `marquee_offset` 的分工
///
/// - 有逐字信息（YRC）⇒ 用这个：扫描头保持在视口 65% 处，留 35% 的「未来」。
///   这是 AF 的做法，好处是「正在唱的那个字」始终在视线里、
///   而且下一句露出的部分随唱词匀速推进（不是机械匀速）。
/// - 没有逐字信息 ⇒ 退回 `marquee_offset` 的匀速方案（v0.3 行为，不变）。
///
/// # 公式
///
/// `scroll = clamp(head − viewport × 0.65, 0, max_scroll)`
///
/// - **下界 0**：扫描头还没走进尾区时不滚，否则文字会从槽位下方开始。
/// - **上界 `max_scroll`**：行尾时不该把最后几个字推出槽位外。
///   这一层不在本函数里夹 —— 由 `push_vertical_mixed` 用「内容实测长 − 槽长」夹，
///   渲染层还会按精确 `measured_h` 再夹一次。
/// - `head` 是扫描头在**内容坐标**下的位置 = 内容全长 × 逐字进度。
///
/// # 第二个参数是**视口**，不是内容全长（真机缺陷，用户 2026-12-11「超长滚动没整好」）
///
/// 我要的是「正在唱的字稳定停在视口的 65% 处」。设内容坐标下扫描头在 `head`、
/// 视口长 `viewport`，滚动量 `s` 把内容整体上移 `s`，于是该字落在屏幕
/// `head − s` 处。要求它等于 `0.65 × viewport`：
///
/// ```text
/// s = head − 0.65 × viewport          ← 正确
/// ```
///
/// 我原来写成 `head − 0.65 × content_len`，把「视口」拿成了「内容全长」。
/// 后果用真实数字算（18 号字、20 字英文行 ≈ 540 Px 内容、332 Px 视口）：
/// `s = 540k − 351`，该字在屏幕上的位置 = `head − s = 351` —— **恒等于 351，
/// 而视口只有 332** ⇒ 正在唱的那个字**从头到尾都在视口下方外面**，
/// 屏幕上永远看不到正在唱的字；同时 `s` 要到 `k > 0.65` 才非零，
/// 之后又立刻撞上 `content − viewport = 208` 的上限 ——
/// 观感就是「前半句完全不动、后半句猛地滚一下然后卡住」，正是「超长滚动没整好」。
///
/// 内容越长这个偏差越离谱（`0.65 × content` 可以远超视口本身），
/// 而短句因为 `s` 被夹到 0 反而看不出问题 —— 所以中文短句正常、长句全坏。
///
/// # 为什么用 0.65
///
/// AF 的实测值（`vertical.js`）。取 0.5 会让当前字永远在正中，读起来像
/// 「等它走过来」；取 0.85 则「未来」太少，换行太突然。0.65 是两者的折中。
///
/// 上一版这段注释整体挂在 `const SCROLL_ANCHOR_RATIO` 上（因为常量被插在
/// 注释与函数之间），导致函数自己的文档只剩一个空 `///` —— 一并理顺。
const SCROLL_ANCHOR_RATIO: f32 = 0.65;

fn anchored_scroll(karaoke: f32, content_len_px: f32, viewport_px: f32) -> f32 {
    let head = content_len_px * karaoke.clamp(0.0, 1.0);
    (head - viewport_px * SCROLL_ANCHOR_RATIO).max(0.0)
}

fn marquee_offset(elapsed_in_line: Duration, dpi: u32) -> f32 {
    /// 停在开头多久（给人读前半句）。
    const MARQUEE_HOLD: Duration = Duration::from_millis(900);
    /// 滚动速度，单位 Epx/秒。
    ///
    /// 取 24：一行 12 Epx 的中文字号，滑动 24 Epx/s ≈ 每秒 2 个字，
    /// 比正常阅读慢一点，长句也来得及跟。再快就成了「刷屏」。
    ///
    /// 竖排沿用同一个速度：一列 12 Epx 的字往上走 2 字/秒，与横排的阅读节奏一致。
    /// 不为了「竖排容量更小」而调快——速度是阅读节奏，不该跟着窗口大小变。
    const MARQUEE_SPEED_EPX: i32 = 24;

    let past = elapsed_in_line.saturating_sub(MARQUEE_HOLD);
    let speed = meowody_core::px_from_epx(MARQUEE_SPEED_EPX, dpi).max(1) as f32;
    past.as_secs_f32() * speed
}

/// 按需把一帧写成 PNG（验收取证用）。
///
/// 环境变量 `MEOWODY_DUMP_FRAME` 指向输出**目录**时，每 `DUMP_EVERY` 帧写一张
/// `frame-<n>.png`；未设置时**零开销**（只读一次环境变量并缓存）。
/// `MEOWODY_DUMP_EVERY`（正整数）可覆盖抓帧间隔，取证短时动画时设为 1。
fn dump_frame_if_requested(frame: &Frame, index: u64) {
    const DEFAULT_DUMP_EVERY: u64 = 10;
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| std::env::var_os("MEOWODY_DUMP_FRAME").map(std::path::PathBuf::from)) else {
        return;
    };
    static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let every = *EVERY.get_or_init(|| {
        std::env::var("MEOWODY_DUMP_EVERY")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_DUMP_EVERY)
    });
    if !index.is_multiple_of(every) {
        return;
    }
    let _ = std::fs::create_dir_all(dir);
    let w = frame.width as usize;
    let h = frame.height as usize;
    if w == 0 || h == 0 {
        return;
    }
    // 帧是**预乘 BGRA**：PNG 要的是非预乘 RGBA。这里做一次反预乘 + 通道重排。
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let off = y * frame.stride as usize + x * 4;
            let (b, g, r, a) = (
                frame.pixels[off],
                frame.pixels[off + 1],
                frame.pixels[off + 2],
                frame.pixels[off + 3],
            );
            let (r, g, b) = if a > 0 {
                (
                    ((r as u32 * 255 / a as u32).min(255)) as u8,
                    ((g as u32 * 255 / a as u32).min(255)) as u8,
                    ((b as u32 * 255 / a as u32).min(255)) as u8,
                )
            } else {
                (0, 0, 0)
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    let path = dir.join(format!("frame-{index:05}.png"));
    // 手写最小 PNG 编码（不引 image crate 到这个 crate：它是 media 的依赖）。
    if let Some(bytes) = encode_png(w as u32, h as u32, &rgba) {
        let _ = std::fs::write(&path, bytes);
        tracing::info!(path = %crate::logging::RedactedPath(&path), "已导出帧");
    }
}

/// 最小 PNG 编码（RGBA8、无滤波、单个 IDAT）。
///
/// v2.1 B3：实现移到 `meowody_core::preview::encode_png_rgba`，供诊断导出共用。
fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let bytes = meowody_core::preview::encode_png_rgba(w, h, rgba);
    (!bytes.is_empty()).then_some(bytes)
}

/// 在频谱矩形里画 `bars.count` 根柱（M6：真实 BarState 驱动）。
///
/// 柱数与 `meowody_core::BarState` 默认值一致（14），保证 M6 接进来时布局不变
/// （AC-4.4 已由 M1 验证，这里不改变频谱矩形本身的尺寸）。
///
/// 柱高直接取 `bars.levels[i]`（0..1），**不再有任何合成/正弦**：
/// M5 的 `0.35 + 0.6 * sin()` 占位已删除。
///
/// # 几何
///
/// 柱子沿**长边**排列，沿**短边**伸展 —— 与 `compute_layout` 给频谱的矩形同口径：
///
/// - 横排（bottom / top）：`r.w` 是长边，柱沿 x 排列，高度 = `r.h * level`；
/// - 竖排（left / right）：`r.h` 是长边，柱沿 y 排列，长度 = `r.w * level`。
///
/// 柱体厚度 = `step - gap`：`gap = 1 Px` 让 14 根柱在 48 Epx 短边里仍可分辨；
/// `step < 4` 时不留缝（否则柱会细到消失），且厚度下限 1 Px ——
/// 这样柱数调到 32 时也不会有柱子完全看不见。
///
/// 生长方向固定为「长边的起始端」（横排从底向上、竖排从左向右）。这不是 AC，
/// 只是一个为了四向观感一致而固定的选择；`Scene` 已在屏幕朝向上，不做额外旋转。
///
/// # 现状：仅供回归测试保留
///
/// 生产路径已切到 [`draw_bars_area`]（AF Area 风格）。
/// 本函数保留是因为下面 `tests` 模块里一批测试钉死了旧柱语义（满幅 45 Px、
/// level=0.6 alpha≈209、峰值帽等）——它们仍是有效的不变量回归，删掉会连带丢覆盖。
#[cfg(test)]
fn draw_bars(
    scene: &mut Scene,
    r: Rect,
    bars: &Bars,
    theme: Theme,
    dpi: u32,
    tier: meowody_core::appearance::MotionTier,
) {
    let count = bars.count as i32;
    if count <= 0 || r.w <= 0 || r.h <= 0 {
        return;
    }
    let vertical = r.h >= r.w;
    let total = if vertical { r.h } else { r.w };
    let step = (total / count).max(1);
    let gap = if step >= 4 { 1 } else { 0 };
    // 强调色（UI 美化：强调色派）。原来是 `theme.progress_fill` —— 纯白改 alpha，
    // 跟圆盘/进度环的圆润语言毫无关系，看着就是一排白方块。
    //
    // 颜色来自 accent_for 单点（当前 = 白色系），不是封面取色，
    // 所以不触及裁决②「封面色暂不染频谱」。
    let accent: Rgba8 = meowody_core::appearance::accent_for(theme.dark).into();
    // 圆角半径：柱厚的 1/2 封顶，且不超过 `BAR_TOP_RADIUS_MAX_EPX`。
    // 太小（≤1）时 `push_bar_rounded_at` 会自动退化成直角，不浪费顶点。
    let radius = ((step - gap) / 2).min(meowody_core::appearance::BAR_TOP_RADIUS_MAX_EPX);
    // 自由端：竖排时柱从左边（靠任务栏边缘）往右长 ⇒ 自由端在右；
    // 横排时从下往上长 ⇒ 自由端在上。靠基线那端保持直角，否则像没贴住边。
    let end = if vertical { BarEnd::Right } else { BarEnd::Top };

    // 峰值帽预算。
    //
    // ⚠️ 帽会抬高频谱的**有效高度**：频谱区固定 96 Epx，帽画在柱顶就可能顶出槽位、
    // 或吃掉封面-频谱之间那 2 px 缝。所以柱的最大长度必须**预留 3 Epx** 给帽，
    // 帽画在这段预留里，**不许往槽外画**。
    //
    // `cap_px` = 帽自身的厚度（1.5 Epx，96dpi 下 1–2 px）；
    // `cap_reserve_px` = 柱最大长度里让给帽的额度（3 Epx）。
    let cap_px = meowody_core::units::px_from_epx(1, dpi).max(1);
    let cap_reserve_px = meowody_core::units::px_from_epx(3, dpi).max(1);
    // 柱可伸展的最大长度（沿生长轴），已扣掉帽的预留。
    let max_len = if vertical {
        r.w - cap_reserve_px
    } else {
        r.h - cap_reserve_px
    };

    // 整除会把余数丢掉：14 根柱 × 4 Px = 56，而 68 Px 的矩形只用掉 56，
    // 末端空出 12 Px —— 视觉上就是「频谱比它自己的框短一截，
    // 框尾到歌词之间莫名有个空」。
    //
    // 修法：把余数**摊到前 rem 根柱**上，让最后一根柱正好贴到矩形末端。
    // 不做「最后一根吃掉全部余数」——那会让末尾突然出现一根特别宽的柱，
    // 看着像坏掉的条；逐根 +1 每根只宽 1 Px，肉眼是均匀的。
    //
    // 只在前 rem 根上加，是为了让柱宽序列单调不增：0.19 → 每根 4；
    // 68 → 每根 4 剩 12 → 前 12 根宽 5、后 2 根宽 4，读起来仍是同一排。
    let rem = total - step * count;
    let mut cursor = if vertical { r.y } else { r.x };
    let at = cursor;

    for b in 0..count {
        let level = bars.level(b as usize).clamp(0.0, 1.0);
        let peak = bars.peak(b as usize).clamp(0.0, 1.0);
        let adv = step + if b < rem { 1 } else { 0 };
        let pos = cursor;
        cursor += adv;
        // 柱高与峰值都为零才跳过 —— 峰值帽下落时柱可能已经归零，帽仍要画。
        if level <= 0.0 && peak <= 0.0 {
            continue;
        }
        // 柱在排列轴上的起点（超出矩形就跳过，宁可不画也不溢出）。
        if pos >= at + total {
            break;
        }
        let thick = if adv > gap { adv - gap } else { 1 };
        let thick = thick.min(at + total - pos);
        if thick <= 0 {
            continue;
        }

        // 柱体 alpha 随电平变化（静止半透明、响起来实心）—— 一排同重白方块的
        // 「廉价感」主要来自这里，不是形状。
        //
        // P1-10 接线：降级档把基线抬到满 alpha，柱体不随电平闪（减少动效要抑制
        // 这种闪烁）。基线由 `bar_base_alpha_for` 按档位决定，`bar_alpha_with_base`
        // 保留「随电平变化」的语义供 Full 档使用。
        let base_alpha = meowody_core::appearance::bar_base_alpha_for(tier, meowody_core::appearance::BAR_BASE_ALPHA);
        let color = accent.with_alpha(meowody_core::appearance::bar_alpha_with_base(level, base_alpha));
        // 峰值帽同样按峰值电平取 alpha，与柱体同一套语言。
        let cap_color = accent.with_alpha(meowody_core::appearance::bar_alpha_with_base(peak, base_alpha));
        // P1-10 接线：峰值帽只在 Full 档画（降级档不画 —— 帽是柱落下时的持续相对运动）。
        let draw_peak_cap = peak > 0.0 && meowody_core::appearance::peak_cap_enabled_for(tier);

        if vertical {
            let len = ((r.w as f32) * level).round().max(1.0) as i32;
            let len = len.min(max_len);
            if len > 0 {
                scene.push_bar_rounded_at(Rect::from_xywh(r.x, pos, len, thick), color, radius, end);
            }
            // 峰值帽：画在**峰值**位置（自由端方向），柱落下时帽仍留在峰值处。
            if draw_peak_cap {
                let peak_len = ((r.w as f32) * peak).round().max(1.0) as i32;
                let peak_len = peak_len.min(max_len);
                if peak_len > 0 {
                    scene.push_bar_rounded_at(
                        Rect::from_xywh(r.x + peak_len, pos, cap_px, thick),
                        cap_color,
                        radius,
                        end,
                    );
                }
            }
        } else {
            let len = ((r.h as f32) * level).round().max(1.0) as i32;
            let len = len.min(max_len);
            if len > 0 {
                scene.push_bar_rounded_at(Rect::from_xywh(pos, r.y + r.h - len, thick, len), color, radius, end);
            }
            if draw_peak_cap {
                let peak_len = ((r.h as f32) * peak).round().max(1.0) as i32;
                let peak_len = peak_len.min(max_len);
                if peak_len > 0 {
                    scene.push_bar_rounded_at(
                        Rect::from_xywh(pos, r.y + r.h - peak_len - cap_px, thick, cap_px),
                        cap_color,
                        radius,
                        end,
                    );
                }
            }
        }
    }
}

/// AF Area 观感的 `levels` 插值：用 Catmull-Rom 把 `src` 的频带电平插值到
/// `out_count` 个采样点，供密集细条使用。
///
/// 每段取 p0..p3 四点，端点用 clamp 复制，再套三次多项式插值。
/// 非有限值按 0 处理；输出夹到 0..=1。
// 旧面积绘制实现仅保留作几何基准/回归测试（生产路径统一走 spectrum_view）。
#[cfg(test)]
fn area_curve_levels(src: &[f32], out_count: usize) -> Vec<f32> {
    let n = src.len();
    if n == 0 || out_count == 0 {
        return Vec::new();
    }
    let at = |i: usize| -> f32 {
        let v = src[i.min(n - 1)];
        if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
    };
    if n == 1 {
        return vec![at(0); out_count];
    }
    let mut out = Vec::with_capacity(out_count);
    for k in 0..out_count {
        let pos = if out_count == 1 {
            0.0
        } else {
            k as f32 * (n - 1) as f32 / (out_count - 1) as f32
        };
        let seg = (pos as usize).min(n - 2);
        let t = (pos - seg as f32).clamp(0.0, 1.0);
        let p0 = at(seg.saturating_sub(1));
        let p1 = at(seg);
        let p2 = at(seg + 1);
        let p3 = at((seg + 2).min(n - 1));
        let y = 0.5
            * (2.0 * p1
                + (-p0 + p2) * t
                + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t * t
                + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t * t * t);
        out.push(y.clamp(0.0, 1.0));
    }
    out
}

/// Area 频谱的 crest（自由边）在生长轴上离基线的像素距离（**子像素精度**）。
/// 抽成纯函数让「电平→像素长度」这条链能被直接证伪，而非靠顶点数间接猜。
///
/// 返回 f32 而非整数：Catmull-Rom 插值是连续量，若 `.round()` 到整数像素
/// crest 边缘会出现 1px 台阶（用户 2026-12-14「频谱不丝滑」）。保留小数部分，
/// 交给 `push_triangle_f32` 画连续曲线。
#[cfg(test)]
fn area_crest_len(level: f32, grow: i32) -> f32 {
    if grow <= 0 || !level.is_finite() || level <= 0.0 {
        return 0.0;
    }
    ((grow as f32) * level).clamp(0.0, grow as f32)
}

/// AF Area 观感的频谱绘制：**单块连续填充多边形** —— 一条直线基线 +
/// 一条 Catmull-Rom 平滑的 crest（自由边），两者之间整体填充，crest 再叠一条
/// 更亮的细描边。
///
/// 与旧 [`draw_bars`]（离散 14 根柱 + 帽）和被否决的第一版 Area（32 根密集细条）
/// 都不同：这里只有**一个**
/// 连通的实心形状，没有一条条独立的矩形柱，所以边缘是平滑曲线而不是阶梯。
///
/// 竖排（左/右任务栏）：基线在 `r.x`，crest 在 `r.x + len`，沿 y 从 `r.y` 推进；
/// 横排（顶/底任务栏）：基线在 `r.y+grow`，crest 在 `r.y+grow-len`，沿 x 推进。
#[cfg(test)]
fn draw_bars_area(
    scene: &mut Scene,
    r: Rect,
    bars: &Bars,
    theme: Theme,
    dpi: u32,
    tier: meowody_core::appearance::MotionTier,
) {
    let _ = dpi; // Area 用逐像素采样，不再依赖圆角半径的 DPI 换算。
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let vertical = r.h >= r.w;
    let total = if vertical { r.h } else { r.w }; // 排列轴（沿它画平滑曲线）
    let grow = if vertical { r.w } else { r.h }; // 生长轴（离基线的高度）
    if total <= 0 || grow <= 0 {
        return;
    }

    let mut src: Vec<f32> = (0..bars.count as usize).map(|i| bars.level(i)).collect();
    // 空间去毛刺（用户 2026-12-15「频谱毛刺/锯齿/尖峰抽动」）：对采样序列做
    // 3-tap [1,2,1] 卷积抹平单频带突跳，再 Catmull-Rom 插值。放在渲染层而非
    // 音频分析层——不改分析器 0..1 的物理电平语义（满幅单频必须还是满幅）。
    meowody_audio::spatial_smooth_levels(&mut src);
    // 沿排列轴每 1px 取一个采样点，Catmull-Rom 把 bars 的频带值平滑成连续曲线。
    let levels = area_curve_levels(&src, total as usize);
    if levels.len() < 2 {
        return;
    }

    let accent: Rgba8 = meowody_core::appearance::accent_for(theme.dark).into();
    let base_alpha = meowody_core::appearance::bar_base_alpha_for(tier, meowody_core::appearance::BAR_BASE_ALPHA);
    let stroke = accent.with_alpha(meowody_core::appearance::BAR_FULL_ALPHA);
    let origin = if vertical { r.y } else { r.x };

    // 每个相邻采样点对构成一个四边形（基线_a、基线_b、crest_a、crest_b）。
    // 填充 alpha 随该段的平均电平变化 —— 对应 AF「振幅越高越不透明」；
    // crest 再叠一条 1px 厚、alpha 拉满的连续细线（对应 AF 顶缘更强的描边）。
    // 所有顶点用 f32（子像素）：Catmull-Rom 是连续量，量化到整数会出现 1px 台阶。
    let grow_f = grow as f32;
    for i in 0..levels.len() - 1 {
        let a = (origin + i as i32) as f32;
        let b = a + 1.0;
        let la = area_crest_len(levels[i], grow);
        let lb = area_crest_len(levels[i + 1], grow);
        let lv = (levels[i] + levels[i + 1]) * 0.5;
        let fill = accent.with_alpha(meowody_core::appearance::bar_alpha_with_base(lv, base_alpha));

        let (base_a, base_b, crest_a, crest_b) = if vertical {
            let bx = r.x as f32;
            ((bx, a), (bx, b), (bx + la, a), (bx + lb, b))
        } else {
            let yb = r.y as f32 + grow_f;
            ((a, yb), (b, yb), (a, yb - la), (b, yb - lb))
        };
        scene.push_triangle_f32(base_a, base_b, crest_a, fill);
        scene.push_triangle_f32(crest_a, base_b, crest_b, fill);

        if la > 0.0 || lb > 0.0 {
            // 描边：1px 厚、内侧亮线（两侧三角形拼成连续段，无缺口）。
            let (inner_a, inner_b) = if vertical {
                let bx = r.x as f32;
                (((bx + la - 1.0).max(bx), a), ((bx + lb - 1.0).max(bx), b))
            } else {
                let yb = r.y as f32 + grow_f;
                ((a, (yb - la + 1.0).min(yb)), (b, (yb - lb + 1.0).min(yb)))
            };
            scene.push_triangle_f32(crest_a, crest_b, inner_b, stroke);
            scene.push_triangle_f32(crest_a, inner_b, inner_a, stroke);

            // 抗锯齿羽化带（用户 2026-12-15「频谱毛刺」）：crest 自由边外侧再铺
            // 1px 渐变带 —— 内侧顶点满 alpha、外侧顶点 alpha=0，GPU 线性插值出
            // 覆盖率渐变，消除 1x 光栅化下斜边的硬切锯齿。外沿 clamp 在 grow 内。
            // 满电平（crest 已贴边）时外沿=crest，带退化，直边本就无需羽化。
            let (outer_a, outer_b) = if vertical {
                let bx = r.x as f32;
                (
                    ((bx + la + 1.0).min(bx + grow_f), a),
                    ((bx + lb + 1.0).min(bx + grow_f), b),
                )
            } else {
                let yb = r.y as f32 + grow_f;
                (
                    (a, (yb - la - 1.0).max(yb - grow_f)),
                    (b, (yb - lb - 1.0).max(yb - grow_f)),
                )
            };
            if outer_a != crest_a || outer_b != crest_b {
                let stroke_a = accent.with_alpha(meowody_core::appearance::BAR_FULL_ALPHA);
                scene.push_triangle_f32_alpha(crest_a, crest_b, outer_b, stroke_a, [1.0, 1.0, 0.0]);
                scene.push_triangle_f32_alpha(crest_a, outer_b, outer_a, stroke_a, [1.0, 0.0, 0.0]);
            }
        }
    }
}

/// 算出 host 的理想厚度（用于测试断言）。
#[cfg(test)]
pub fn expected_thickness_px(dpi: u32) -> i32 {
    px_from_epx(meowody_core::SHORT_EDGE_EPX, dpi)
}

/// 判断某个 `Edge` 是否需要旋转画面。
#[cfg(test)]
pub fn rotation_for(edge: TaskbarEdge) -> i32 {
    match edge {
        TaskbarEdge::Bottom | TaskbarEdge::Top => 0,
        TaskbarEdge::Left => 90,
        TaskbarEdge::Right => -90,
    }
}

// ============================================================================
// 批次 6：全局快捷键（会话层接线）
// ============================================================================
//
// 平台层在 `meowody_win::hotkeys`（`RegisterHotKey(NULL, ...)` 线程热键），
// 动作表 / 开关同步 / 出队在 `crate::hotkeys`。这里只做三件事：
// - `sync_hotkeys`：按 `applied_config.hotkeys.enabled` 幂等注册/注销；
// - `pump_messages` 里把线程消息 `WM_HOTKEY` 交给 `hotkeys.on_hotkey_message` 入队；
// - `poll_hotkeys`：每轮泵完消息后，把触发的动作落到既有的 `dispatch_action` /
//   `settings.update` → `apply_settings` 路径上。

impl Session {
    /// 批次 6：按**已生效配置**的 `hotkeys.enabled` 同步全局热键注册状态。
    ///
    /// 调用时机：`start()` 末尾一次（默认关闭 ⇒ 什么都不注册）+ `apply_settings()`
    /// 里发现总开关变化时。幂等由 `HotkeyController::sync` 保证：状态没变直接返回
    /// `Unchanged`，不重复注册/注销、不重复打日志。
    /// 个别键被占用只记 warn，其余继续生效；全部失败也不影响程序运行。
    fn sync_hotkeys(&mut self) {
        // 日志（启用成功、逐键失败原因、停用注销数量）在 HotkeyController::sync 里统一打。
        let _ = self.hotkeys.sync(self.applied_config.hotkeys.enabled);
        self.sync_settings_meta();
    }

    /// 批次 6：执行自上一轮消息泵以来触发的全局热键动作。
    ///
    /// - 播放/暂停、上一首、下一首：复用 [`Self::dispatch_action`]，与托盘菜单、
    ///   窗口右键菜单走同一条 SMTC 调用路径。
    /// - 显示/隐藏歌词窗口、歌词开/关：**改 `SettingsShared` 的配置**
    ///   （`visible` / `lyrics.enabled`），同一轮稍后的 `apply_settings()` 会走既有的
    ///   生效路径（显隐：`self.visible`、托盘勾选、`apply_placement`、`host.detach`、
    ///   停频谱；歌词：清解析缓存并重绘；以及防抖写盘）。这样热键、托盘、设置窗口
    ///   三个入口共享同一份配置与同一套副作用，不会出现「热键改了但设置没变」。
    fn poll_hotkeys(&mut self) {
        use crate::hotkeys::HotkeyAction;

        for action in self.hotkeys.take_actions() {
            match action {
                // 播放器三动作：复用与托盘 / 右键菜单同一条 `dispatch_action`。
                HotkeyAction::TogglePlayPause | HotkeyAction::Previous | HotkeyAction::Next => {
                    if let Some(ui) = action.ui_action() {
                        self.dispatch_action(ui);
                    }
                }
                HotkeyAction::ToggleVisible => {
                    let changed = self.settings.update(|c| c.visible = !c.visible);
                    let visible = self.settings.with(|c| c.visible);
                    // 设置窗口若开着：把「显示媒体条」复选框同步成新值（与 ToggleLyrics 同理）。
                    if changed && let Some(win) = &self.settings_window {
                        win.refresh();
                    }
                    tracing::info!(visible, changed, "全局热键：显示/隐藏歌词窗口");
                }
                HotkeyAction::ToggleLyrics => {
                    let changed = self.settings.update(|c| c.lyrics.enabled = !c.lyrics.enabled);
                    let lyrics = self.settings.with(|c| c.lyrics.enabled);
                    // 设置窗口若开着：把「显示歌词」复选框同步成新值（refresh 只按配置
                    // 重绘控件，不置 dirty、不发通知）；否则窗口里的勾选会与热键结果不一致。
                    if changed && let Some(win) = &self.settings_window {
                        win.refresh();
                    }
                    tracing::info!(lyrics, changed, "全局热键：歌词开/关");
                }
            }
        }
    }
}

// ============================================================================
// 已转正的界面开关（默认开启，只保留环境变量回退）
// ============================================================================

/// 默认开启的开关读法：未设置 / 其它值 = 开；`0|false|off|no`（不区分大小写）= 关。
fn default_on_switch(value: Option<&str>) -> bool {
    !matches!(
        value.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// 批次 4 起右键菜单默认用毛玻璃窗口「正在播放的小控制台」。
///
/// 回退开关：`MEOWODY_GLASS_MENU=0|false|off|no` → 回到原生 muda 右键菜单
/// （`=1` 仍表示启用，其它值 / 未设置均按默认开启）。
fn glass_menu_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| default_on_switch(std::env::var("MEOWODY_GLASS_MENU").ok().as_deref()))
}

/// 批次 11 起托盘右键菜单默认使用与媒体条右键菜单同视觉的玻璃菜单。
///
/// 回退开关：`MEOWODY_GLASS_TRAY=0|false|off|no` → 回到原生 muda 托盘菜单
/// （原 6 入口与勾选保留在 `tray.rs`，动作经同一转发线程回到 `handle_tray_action`）。
fn glass_tray_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| default_on_switch(std::env::var("MEOWODY_GLASS_TRAY").ok().as_deref()))
}

/// 批次 11：托盘菜单头部应用图标（从当前 exe 提取内嵌 `assets/meowody.ico`；失败返回 `None` 用三柱兜底）。
fn load_tray_app_icon() -> Option<std::sync::Arc<meowody_win::glass_menu::MenuArtwork>> {
    let exe = std::env::current_exe().ok()?;
    let icon = meowody_win::appicon::extract_icon_from_exe(&exe.to_string_lossy())?;
    if !icon.is_consistent() {
        return None;
    }
    Some(std::sync::Arc::new(meowody_win::glass_menu::MenuArtwork {
        width: icon.width,
        height: icon.height,
        rgba: icon.rgba,
        accent: [0, 0, 0],
    }))
}

/// v2.1 U11/B3：生成下发给设置页的真实 meta（方向 / 减少动效 / 高对比 / 热键真实注册状态）。
fn ui_meta_for(
    edge: TaskbarEdge,
    motion_tier: meowody_core::appearance::MotionTier,
    high_contrast: bool,
    hotkeys_enabled: bool,
    hotkeys_registered: usize,
    hotkeys_total: usize,
) -> meowody_win::SettingsUiMeta {
    let edge_name = match edge {
        TaskbarEdge::Left => "left",
        TaskbarEdge::Right => "right",
        TaskbarEdge::Top => "top",
        TaskbarEdge::Bottom => "bottom",
    };
    meowody_win::SettingsUiMeta {
        edge: edge_name.to_string(),
        direction_label: meowody_core::resolve_direction_label(edge).to_string(),
        vertical: edge.orientation() == Orientation::Vertical,
        reduce_motion: motion_tier != meowody_core::appearance::MotionTier::Full,
        high_contrast,
        hotkey_status: hotkey_status_text(hotkeys_enabled, hotkeys_registered, hotkeys_total),
        hotkeys_registered: hotkeys_registered.min(255) as u8,
        hotkeys_total: hotkeys_total.min(255) as u8,
        ..Default::default()
    }
}

/// 快捷键页真实注册状态文案（UI_SPEC §5.3）。
fn hotkey_status_text(enabled: bool, registered: usize, total: usize) -> String {
    if !enabled {
        return "已关闭（默认关闭）".to_string();
    }
    if total == 0 || registered >= total {
        format!("{registered} / {total} 已生效")
    } else {
        format!("{registered} / {total} 已生效 · 部分被占用")
    }
}

/// P0：执行一次托盘玻璃菜单动作，并把「要退出」的返回值落到统一退出请求上。
///
/// `handle_tray_action(TrayAction::Quit)` 返回 `Some(true)`；旧实现把它丢掉，
/// 导致托盘 6 项菜单的「退出」无任何效果。托盘菜单是模态循环，这里只登记请求
/// （与 `GlassMenuAction::Quit` 相同的 `ExitSource::Tray`），关闭后主循环下一轮
/// `poll_exit_request()` 取走 → 统一 `shutdown()`（强制写盘 / 注销热键）。
///
/// 抽成自由函数是为了让行为测试能用一个模拟 `handle_tray_action` 覆盖
/// 「映射 → 返回值判断 → 登记退出请求」这条完整逻辑（`Session` 依赖托盘与任务栏，单测里不构造）。
fn run_tray_menu_action(
    action: meowody_win::tray_menu::TrayMenuAction,
    mut handle: impl FnMut(TrayAction) -> Option<bool>,
) {
    if handle(tray_action_from_menu(action)) == Some(true) {
        meowody_win::exit_request::note_requested(meowody_win::exit_request::ExitSource::Tray);
    }
}

/// 批次 11 / S6：玻璃托盘菜单 5 个动作 → 既有 `TrayAction`（复用 `handle_tray_action` 原语义，不另写一套）。
///
/// 不映射到 `Previous` / `Next` / `OpenTrayMenu`：托盘不新增播放控制，
/// 也不会在选中动作里二次递归弹菜单。
fn tray_action_from_menu(action: meowody_win::tray_menu::TrayMenuAction) -> TrayAction {
    use meowody_win::tray_menu::TrayMenuAction as T;
    match action {
        T::ToggleVisible => TrayAction::ToggleVisible,
        T::OpenSettings => TrayAction::OpenSettings,
        T::DumpDiagnostics => TrayAction::DumpDiagnostics,
        T::OpenLogFolder => TrayAction::OpenLogFolder,
        T::Quit => TrayAction::Quit,
    }
}

/// 批次 3 起设置窗口默认使用 WebView2 页面。
///
/// 回退开关：`MEOWODY_SETTINGS_WEBVIEW=0|false|off|no` → 回到旧的原生设置窗口
/// （WebView2 运行时缺失时 `open_web_settings` 也会自动回退）。`=1` 仍表示启用。
fn webview_settings_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| default_on_switch(std::env::var("MEOWODY_SETTINGS_WEBVIEW").ok().as_deref()))
}

#[cfg(test)]
mod batch11_tray_tests {
    #[test]
    fn tray_menu_action_maps_to_existing_tray_actions_without_playback_or_recursion() {
        use super::{TrayAction, default_on_switch, tray_action_from_menu};
        use meowody_win::tray_menu::TrayMenuAction as T;

        let cases = [
            (T::ToggleVisible, TrayAction::ToggleVisible),
            (T::OpenSettings, TrayAction::OpenSettings),
            (T::DumpDiagnostics, TrayAction::DumpDiagnostics),
            (T::OpenLogFolder, TrayAction::OpenLogFolder),
            (T::Quit, TrayAction::Quit),
        ];
        assert_eq!(cases.len(), 5);
        for (input, want) in cases {
            let got = tray_action_from_menu(input);
            assert_eq!(got, want, "{input:?} 映射错误");
            assert!(!matches!(
                got,
                TrayAction::Previous | TrayAction::Next | TrayAction::OpenTrayMenu(_)
            ));
        }

        // MEOWODY_GLASS_TRAY 回退开关契约：默认开，只有显式 0/false/off/no 回退原生菜单。
        assert!(default_on_switch(None));
        assert!(default_on_switch(Some("1")));
        assert!(default_on_switch(Some("true")));
        assert!(!default_on_switch(Some("0")));
        assert!(!default_on_switch(Some("OFF")));
        assert!(!default_on_switch(Some("false")));
    }

    /// P0 回归（行为）：托盘 6 项菜单的「退出」必须登记 `ExitSource::Tray` 退出请求。
    ///
    /// 旧实现 `let _ = self.handle_tray_action(...)` 丢弃了 `Some(true)`，用户点击托盘菜单
    /// 「退出」后什么都不发生（玻璃右键菜单的退出走的是另一条 `note_requested`，所以正常）。
    /// 这里用与真实 `handle_tray_action` 相同的退出语义（仅 `TrayAction::Quit` 返回 `Some(true)`）
    /// 驱动 `run_tray_menu_action`（`TrayMenuHost::tray_menu_action` 的全部逻辑）。
    #[test]
    fn tray_menu_quit_registers_exit_request_and_other_items_do_not() {
        use super::{TrayAction, run_tray_menu_action};
        use meowody_win::exit_request::{ExitSource, take_requested};
        use meowody_win::tray_menu::TrayMenuAction as T;

        // `PENDING_SOURCE` 是进程级原子量：本模块内串行化，并在前后清空，
        // 避免与同二进制里其它触发退出请求的测试互相偷走。
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = take_requested();

        // 与 `Session::handle_tray_action` 一致的退出语义：只有 `Quit` 返回 `Some(true)`。
        let real_semantics = |a: TrayAction| match a {
            TrayAction::Quit => Some(true),
            _ => None,
        };

        // 另外 4 项：动作必须原样转发给 `handle_tray_action`，且不得登记退出请求。
        for action in [T::ToggleVisible, T::OpenSettings, T::DumpDiagnostics, T::OpenLogFolder] {
            let mut forwarded = None;
            run_tray_menu_action(action, |a| {
                forwarded = Some(a);
                real_semantics(a)
            });
            assert!(forwarded.is_some(), "{action:?} 必须转发给 handle_tray_action");
            assert_eq!(take_requested(), None, "{action:?} 不得登记退出请求");
        }

        // 「退出」：必须映射成 `TrayAction::Quit` 并登记 `ExitSource::Tray`。
        let mut forwarded = None;
        run_tray_menu_action(T::Quit, |a| {
            forwarded = Some(a);
            real_semantics(a)
        });
        assert_eq!(forwarded, Some(TrayAction::Quit), "退出项必须映射为 TrayAction::Quit");
        assert_eq!(
            take_requested(),
            Some(ExitSource::Tray),
            "托盘菜单退出必须登记 Tray 退出请求（旧实现丢弃了 Some(true)）"
        );
        assert_eq!(take_requested(), None, "取走后清零，同一请求只返回一次");

        // 幂等：没有残留请求时重复触发也不会卡住后续触发。
        run_tray_menu_action(T::Quit, real_semantics);
        assert_eq!(take_requested(), Some(ExitSource::Tray));
        let _ = take_requested();
    }

    /// P0 结构守卫：`TrayMenuHost::tray_menu_action` 必须把 `handle_tray_action` 的返回值
    /// 交给 `run_tray_menu_action`（行为测试覆盖了后者，这条防止宿主实现又退回丢弃返回值）。
    #[test]
    fn tray_menu_action_host_impl_routes_return_value_to_exit_request() {
        let src = include_str!("session.rs");
        let start = src
            .find("fn tray_menu_action(&mut self, action: meowody_win::tray_menu::TrayMenuAction)")
            .expect("TrayMenuHost::tray_menu_action 实现应存在");
        let rest = &src[start..];
        let end = rest.find("\n    }\n").expect("tray_menu_action 函数体应有结尾");
        let body = &rest[..end];
        assert!(
            body.contains("run_tray_menu_action(action"),
            "tray_menu_action 必须经 run_tray_menu_action 处理返回值"
        );
        assert!(
            !body.contains("let _ = self.handle_tray_action"),
            "回归守卫：不得再丢弃 handle_tray_action 的返回值"
        );
    }
}

#[cfg(test)]
mod default_on_switch_tests {
    use super::default_on_switch;

    /// 默认开：只有显式的 `0/false/off/no` 才关闭；未设置 / `1` / 任意其它值 = 开。
    #[test]
    fn only_explicit_off_values_disable_default_on_switches() {
        for on in [None, Some("1"), Some("true"), Some("on"), Some("yes"), Some("")] {
            assert!(default_on_switch(on), "应默认开启：{on:?}");
        }
        for off in ["0", "false", "FALSE", "off", "no", " 0 ", " Off "] {
            assert!(!default_on_switch(Some(off)), "应关闭：{off:?}");
        }
    }
}

// ============================================================================
// 启动时初始内嵌任务栏的有限重试
// ============================================================================

/// 初始内嵌任务栏的尝试次数（含第一次）。
///
/// 依据：1.8.1 安装后首次启动（2026-12-20 22:25）出现过一次 `SetParent` 之后
/// `IsChild` 仍为 false，进程直接弹「无法启动」退出；约 3 分钟后再启动即正常，
/// 之后多轮启动也都一次成功。原因未定位（任务栏右键菜单开着时启动也正常），
/// 所以给初次内嵌加上有限重试，避免偶发失败直接打断用户启动。
const EMBED_ATTEMPTS: u32 = 5;

/// 第 `attempt` 次失败后到下一次尝试之间的等待（毫秒）：120、240、360、480。
fn embed_retry_delay_ms(attempt: u32) -> u64 {
    120 * u64::from(attempt)
}

/// 试 `attempts` 次 `try_embed`：第 1 次就成功则一次返回，全失败返回最后一次错误。
///
/// 纯控制流；Win32 动作（attach / sleep / recreate）由调用方闭包完成，便于单测
/// 「失败重试后成功」这条路径。
fn embed_startup<F>(attempts: u32, mut try_embed: F) -> Result<(), meowody_win::HostError>
where
    F: FnMut(u32) -> Result<(), meowody_win::HostError>,
{
    let mut last_error = None;
    for attempt in 1..=attempts.max(1) {
        match try_embed(attempt) {
            Ok(()) => return Ok(()),
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.expect("attempts >= 1"))
}

#[cfg(test)]
mod embed_startup_tests {
    use super::{EMBED_ATTEMPTS, embed_retry_delay_ms, embed_startup};

    /// 偶发失败后重试成功：前两次失败、第三次成功 → 不再继续尝试并返回 Ok。
    #[test]
    fn retries_after_failures_and_succeeds() {
        let mut calls = 0u32;
        let r = embed_startup(EMBED_ATTEMPTS, |_| {
            calls += 1;
            if calls < 3 {
                Err(meowody_win::HostError::NotEmbedded)
            } else {
                Ok(())
            }
        });
        assert!(r.is_ok(), "第三次应成功");
        assert_eq!(calls, 3, "成功后不应再试");
    }

    /// 全部失败：试满次数并把最后一次错误交回调用方（仍弹「无法启动」，不无限重试）。
    #[test]
    fn gives_up_after_all_attempts() {
        let mut calls = 0u32;
        let r = embed_startup(EMBED_ATTEMPTS, |_| {
            calls += 1;
            Err(meowody_win::HostError::NotEmbedded)
        });
        assert!(r.is_err());
        assert_eq!(calls, EMBED_ATTEMPTS);
    }

    /// 退避间隔：120ms 起、逐次 +120ms；5 次尝试之间总等待 1.2s（不会太久）。
    #[test]
    fn retry_backoff_is_bounded() {
        let total: u64 = (1..EMBED_ATTEMPTS).map(embed_retry_delay_ms).sum();
        assert_eq!(total, 1200, "5 次尝试之间共等 1.2s");
        assert!(embed_retry_delay_ms(1) < embed_retry_delay_ms(4));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lyrics_schedule::{LYRICS_MAX_ATTEMPTS, retry_wait};
    use meowody_core::HitTarget;
    use meowody_core::SpectrumStyle;
    use meowody_win::{Px, TaskbarGeometry};

    /// 测试想看到「歌词查表时间 = effective_ms」（LRC 时间轴上的位置）时，
    /// 需要传给 `build_lyrics*` 的原始播放位置：查表会加 `LYRIC_LOOKUP_LEAD`，这里先减掉。
    /// 旧的 300ms 整体延迟已移除（基线对齐 Leave buffering! 后不再需要）。
    fn raw_for_lyric_time(effective_ms: u64) -> Duration {
        Duration::from_millis(effective_ms).saturating_sub(LYRIC_LOOKUP_LEAD)
    }

    fn geo(client: Px, work: Px, dpi: u32) -> TaskbarGeometry {
        TaskbarGeometry {
            client,
            work_area: work,
            dpi,
            primary: true,
        }
    }

    /// P0-2 全屏自愈兜底：present 连续失败计数的纯逻辑契约。
    /// 证伪：把 `==` 改成 `>=` ⇒ threshold+1 那条断言红（会每帧重建）。
    #[test]
    fn present_failure_counts_to_threshold_and_fires_once() {
        // 从 0 逐次推进到阈值前：计数递增，且都不触发。
        let mut n = 0u32;
        for _ in 0..PRESENT_FAILURES_BEFORE_REBUILD - 1 {
            let (next, rebuild) = present_failure_tick(n);
            assert!(!rebuild, "未到阈值不应触发重建：consecutive={next}");
            assert_eq!(next, n + 1);
            n = next;
        }
        // 恰好到阈值：触发一次。
        let (n_at, rebuild_at) = present_failure_tick(n);
        assert_eq!(n_at, PRESENT_FAILURES_BEFORE_REBUILD);
        assert!(rebuild_at, "恰好到阈值必须触发重建");
        // 阈值之后继续保持失败：不再触发（`==` 而非 `>=`）。
        let (n_after, rebuild_after) = present_failure_tick(n_at);
        assert_eq!(n_after, PRESENT_FAILURES_BEFORE_REBUILD + 1);
        assert!(!rebuild_after, "超过阈值后不得每帧重建");
        let (_, rebuild_after2) = present_failure_tick(n_after);
        assert!(!rebuild_after2, "超过阈值后第二次也不得触发");
    }

    /// 计数到 u32::MAX 不能回绕成 0，否则连续失败反而永远不触发自愈。
    #[test]
    fn present_failure_counter_saturates() {
        let (n, rebuild) = present_failure_tick(u32::MAX);
        assert_eq!(n, u32::MAX);
        assert!(!rebuild, "饱和值不等于阈值，不应触发");
    }

    /// P0-2 真 bug 回归：present 失败必须置 `needs_redraw`，否则暂停态下
    /// 主循环不再 tick，计数停在 1，永远攒不到自愈阈值 20。
    ///
    /// 这条钉的是 tick 实际消费的那个决策函数——不是直接测某个字段。
    #[test]
    fn present_failure_keeps_redrawing_until_recovery() {
        // 暂停态模拟：从 0 连续失败到阈值，每一轮都必须 needs_redraw=true。
        let mut consecutive = 0u32;
        for _ in 0..PRESENT_FAILURES_BEFORE_REBUILD {
            let o = decide_present_outcome(consecutive, true);
            assert!(
                o.needs_redraw,
                "present 失败必须置 needs_redraw（暂停态才不会卡死）：consecutive={consecutive}"
            );
            assert_eq!(o.consecutive, consecutive + 1);
            consecutive = o.consecutive;
        }
        assert_eq!(consecutive, PRESENT_FAILURES_BEFORE_REBUILD);
        // 成功一次：计数清零、不再要求重绘。
        let ok = decide_present_outcome(consecutive, false);
        assert!(!ok.needs_redraw, "present 成功后不该再空转重绘");
        assert_eq!(ok.consecutive, 0);
        assert!(!ok.rebuild);
    }

    /// P1-7 颜色单点化回归锁（lint 级）：生产绘制路径 `build_scene` 里
    /// 不允许再出现 `Rgba8::rgba(` 字面量——语义色必须收敛到 `Rgba8` 命名常量
    /// 或 `Theme` 字段，避免「同一个语义色多处写死，改一处漏一处」。
    ///
    /// 只扫 `build_scene` 函数体（`fn build_scene` 到下一个 `fn` 之间），
    /// 测试夹具/examples 里的字面量不算（它们不是产品绘制路径）。
    #[test]
    fn build_scene_has_no_inline_rgba_literals() {
        let src = include_str!("session.rs");
        let start = src.find("fn build_scene(&mut self)").expect("找不到 build_scene");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").expect("找不到 build_scene 之后的下一个函数");
        let body = &tail[..end];
        assert!(
            !body.contains("Rgba8::rgba("),
            "build_scene 绘制路径出现了内联 Rgba8::rgba( 字面量，颜色应单点化：\n{body}"
        );
        // 两个语义色常量必须真的被用上（防止只删字面量却画错色）。
        assert!(body.contains("Rgba8::HIT_TEST_SHIELD"), "命中测试底盾未用单点常量");
        assert!(body.contains("Rgba8::NEUTRAL_TINT"), "封面中性 tint 未用单点常量");
    }

    /// P0-2 接线锁：tick 里 `needs_redraw` 必须由 present 的 outcome 决定，
    /// 不能被写死成 false（否则纯函数对了、接线没改，重试照样卡死）。
    #[test]
    fn tick_assigns_needs_redraw_from_present_outcome() {
        let src = include_str!("session.rs");
        let start = src.find("fn tick(&mut self)").expect("找不到 tick");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").expect("找不到 tick 之后的下一个函数");
        let body = &tail[..end];
        assert!(
            body.contains("self.needs_redraw = outcome.needs_redraw"),
            "tick 必须把 present outcome 的 needs_redraw 写回（失败时保留重试节拍），当前 tick 里没有这行"
        );
        // 还要求 present 失败确实喂给了 decide_present_outcome（而不是绕过它）。
        assert!(
            body.contains("decide_present_outcome(self.consecutive_present_failures, present_result.is_err())"),
            "tick 必须把 present 的成败喂给 decide_present_outcome"
        );
    }

    /// 本机副栏：144 dpi、左侧竖排、客户区 72×1600。
    /// host 厚度必须 = 112 Epx? 不，是 72 Px = 48 Epx。
    #[test]
    fn real_144dpi_left_tray_placement() {
        let g = geo(Px::new(0, 0, 72, 1600), Px::new(0, 0, 2560, 1600), 144);
        let p = compute_placement(&g, None);
        assert_eq!(p.edge, TaskbarEdge::Left);
        assert_eq!(p.dpi, 144);
        assert_eq!(p.host_thickness_px, 72, "48 Epx @144dpi = 72 Px");
        assert_eq!(p.host_len_px, 720, "480 Epx @144dpi = 720 Px");
        assert!(!p.degraded, "1600 Px 长的任务栏放得下 720 Px");
        // 竖排：host 是 72 宽 × 720 高
        assert_eq!((p.layout.cover.w, p.layout.cover.h), (72, 72));
        assert_eq!(p.layout.rotation_deg, 90);
    }

    /// 96 dpi 主栏（48×1440）：host 厚度 48、长度 360。
    #[test]
    fn real_96dpi_left_tray_placement() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        let p = compute_placement(&g, None);
        assert_eq!(p.edge, TaskbarEdge::Left);
        assert_eq!(p.host_thickness_px, 48);
        assert_eq!(p.host_len_px, 480, "480 Epx @96dpi = 480 Px");
        assert_eq!(p.layout.rotation_deg, 90);
    }

    /// AC-8.3：任务栏间隙不够时必须压到**能装下的最大档**并标降级。
    ///
    /// 144 dpi、任务栏只有 300 Px 长 = 200 Epx。理想 480 装不下，
    /// 依次往下试档：432 / 360 / 288 都装不下，244 也不行，**146 才装下**。
    /// 146 Epx @144dpi = 219 Px —— 所以不是「压到 300 Px 刚好占满」，
    /// 而是「压到最接近但不超过的档」。这个区别很重要：
    /// 按 300 硬塞会让歌词槽变成负数（`lyrics_slot_len_epx` 的前提被打爆）。
    #[test]
    fn tight_tray_degrades() {
        let g = geo(Px::new(0, 0, 72, 300), Px::new(0, 0, 2560, 1600), 144);
        let p = compute_placement(&g, None);
        assert!(p.degraded, "间隙不足必须降级");
        assert_eq!(p.host_len_px, 219, "200 Epx 空间 ⇒ 落到 146 Epx 档 = 219 Px");
        assert!(p.host_len_px <= 300, "绝不能超出任务栏");
        // 该档下落位仍必须自洽：封面块 + 频谱都在界内
        let (w, h) = target_size(&p);
        let bounds = Rect::from_xywh(0, 0, w as i32, h as i32);
        assert!(p.layout.cover.is_within(&bounds), "降级后封面块越界");
        assert!(p.layout.spectrum.is_within(&bounds), "降级后频谱越界");
    }

    /// 有通知区锚点时，host 必须贴在锚点内侧（不压住通知区）。
    #[test]
    fn anchor_places_host_before_notification_area() {
        // 竖排任务栏，通知区从 y=1300 开始
        let g = geo(Px::new(0, 0, 72, 1600), Px::new(0, 0, 2560, 1600), 144);
        let p = compute_placement(&g, Some(1300));
        // strip_start(0, 1600, Some(1300), 720, false, 0) = last_start - 0 = (1300-720) = 580
        assert_eq!(p.along, 580);
        assert_eq!(p.host_len_px, 720);
    }

    /// 通知区太小装不下 host：strip_start 返回 None，along 回退到 0（不溢出）。
    #[test]
    fn tiny_anchor_falls_back_to_zero() {
        let g = geo(Px::new(0, 0, 72, 1600), Px::new(0, 0, 2560, 1600), 144);
        let p = compute_placement(&g, Some(200));
        assert_eq!(p.along, 0);
    }

    /// 四种任务栏方向都必须产出完整布局（v0.4 四段），且都在 host 内。
    #[test]
    fn all_four_edges_produce_full_layout() {
        let cases = [
            (
                Px::new(0, 1392, 2560, 48),
                Px::new(0, 0, 2560, 1440),
                TaskbarEdge::Bottom,
            ),
            (Px::new(0, 0, 2560, 48), Px::new(0, 0, 2560, 1440), TaskbarEdge::Top),
            (Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), TaskbarEdge::Left),
            (
                Px::new(2512, 0, 48, 1440),
                Px::new(0, 0, 2560, 1440),
                TaskbarEdge::Right,
            ),
        ];
        for (client, work, want_edge) in cases {
            let g = geo(client, work, 96);
            let p = compute_placement(&g, None);
            assert_eq!(p.edge, want_edge, "client={client:?}");
            let (w, h) = target_size(&p);
            let bounds = Rect::from_xywh(0, 0, w as i32, h as i32);
            // 布局四段：封面、频谱、两行歌词。
            for (name, r) in [
                ("cover", p.layout.cover),
                ("spectrum", p.layout.spectrum),
                ("lyrics_cur", p.layout.lyrics_cur),
                ("lyrics_next", p.layout.lyrics_next),
            ] {
                assert!(
                    r.is_within(&bounds),
                    "{want_edge:?} 的 {name} 超出 host：{r:?} vs {bounds:?}"
                );
            }
        }
    }

    /// 目标尺寸必须与 edge 一致：横排 = 长 × 厚，竖排 = 厚 × 长。
    #[test]
    fn target_size_matches_orientation() {
        let h = geo(Px::new(0, 1392, 2560, 48), Px::new(0, 0, 2560, 1440), 96);
        let p = compute_placement(&h, None);
        assert_eq!(target_size(&p), (480, 48), "v0.4 横排 host：480×48");

        let v = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        let p = compute_placement(&v, None);
        assert_eq!(target_size(&p), (48, 480), "竖排 host：48×480");
    }

    #[test]
    fn expected_thickness_matches_epx() {
        assert_eq!(expected_thickness_px(96), 48);
        assert_eq!(expected_thickness_px(144), 72);
        assert_eq!(expected_thickness_px(192), 96);
    }

    #[test]
    fn rotation_follows_edge() {
        assert_eq!(rotation_for(TaskbarEdge::Bottom), 0);
        assert_eq!(rotation_for(TaskbarEdge::Top), 0);
        assert_eq!(rotation_for(TaskbarEdge::Left), 90);
        assert_eq!(rotation_for(TaskbarEdge::Right), -90);
    }

    /// 整帧内容必须覆盖全部四段（每段至少画出一个图元）。
    ///
    /// 这是 M5 版本的「占位画面覆盖」检查：不再调 M3 的 `build_placeholder_scene`，
    /// 而是直接用 `build_scene` 内部用的同一批绘制原语，验证五段都落在 host 内且有输出。
    #[test]
    fn scene_covers_all_sections() {
        let g = geo(Px::new(0, 0, 72, 1600), Px::new(0, 0, 2560, 1600), 144);
        let p = compute_placement(&g, None);
        let (w, h) = target_size(&p);
        let bounds = Rect::from_xywh(0, 0, w as i32, h as i32);
        let l = p.layout;
        let theme = Theme::DARK;

        let mut scene = Scene::new(w, h);
        // 背景（alpha=1 的命中测试底板，见 build_scene 的说明）
        scene.push_rect(0, 0, w as i32, h as i32, Rgba8::rgba(0, 0, 0, 1));
        // 封面 + 频谱 + 两行歌词 —— 与 `build_scene` 同序（封面不再旋转、没有进度环）。
        scene.push_image(l.cover, Rgba8::WHITE);
        draw_bars(
            &mut scene,
            l.spectrum,
            &bars_for_test(),
            theme,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        scene.push_rect(
            l.lyrics_cur.x,
            l.lyrics_cur.y,
            l.lyrics_cur.w,
            l.lyrics_cur.h,
            theme.text_primary,
        );
        scene.push_rect(
            l.lyrics_next.x,
            l.lyrics_next.y,
            l.lyrics_next.w,
            l.lyrics_next.h,
            theme.text_secondary,
        );

        // 背景 1 + 封面 1 + 14 bars + 2 lyrics = 18 个矩形（108 个顶点）。
        // 下界取 10 个矩形，守住「四段都画出来了」，又不对柱数/装饰做精确绑定。
        assert!(
            scene.vertices.len() >= 10 * 6,
            "顶点太少：{}（应至少 10 个矩形）",
            scene.vertices.len()
        );

        // 四段都必须有内容、都必须在 host 内
        for (name, r) in [
            ("cover", l.cover),
            ("spectrum", l.spectrum),
            ("lyrics_cur", l.lyrics_cur),
            ("lyrics_next", l.lyrics_next),
        ] {
            assert!(r.is_within(&bounds), "{name} 超出 host：{r:?} vs {bounds:?}");
            assert!(!r.is_empty(), "{name} 是空矩形");
        }
    }

    /// 命中表必须与布局同源：进度条/按钮/封面都在 host 内，且按钮可点。
    #[test]
    fn hitmap_matches_layout_for_all_edges() {
        let cases = [
            (Px::new(0, 1392, 2560, 48), TaskbarEdge::Bottom),
            (Px::new(0, 0, 2560, 48), TaskbarEdge::Top),
            (Px::new(0, 0, 48, 1440), TaskbarEdge::Left),
            (Px::new(2512, 0, 48, 1440), TaskbarEdge::Right),
        ];
        for (client, edge) in cases {
            let g = geo(client, Px::new(0, 0, 2560, 1440), 96);
            let p = compute_placement(&g, None);
            let (w, h) = target_size(&p);
            let map = hitmap_for(&p, w, h);
            assert_eq!(p.edge, edge);

            // 整块圆角封面 = 暂停/播放键。盘心与靠近边缘的点都必须命中 Cover。
            let c = p.layout.cover;
            let (cx, cy) = (c.x + c.w / 2, c.y + c.h / 2);
            assert_eq!(map.hit(cx, cy), HitTarget::Cover, "{edge:?} 盘心");

            for (dx, dy) in [(c.w / 4, 0), (-c.w / 4, 0), (0, c.h / 4), (0, -c.h / 4)] {
                let (x, y) = (cx + dx, cy + dy);
                assert!(c.contains(x, y), "{edge:?} 封面边缘点 ({x}, {y}) 应在封面块 {c:?} 内");
                assert_eq!(map.hit(x, y), HitTarget::Cover, "{edge:?} 封面点 ({x}, {y}) 必须命中");
            }
        }
    }

    /// 封面任何位置点击都必须**播放/暂停**。
    ///
    /// 封面没有旋转、也没有进度环；单击整块封面就是播放/暂停键。
    #[test]
    fn cover_click_toggles_playback_and_never_seeks() {
        for edge in [
            TaskbarEdge::Bottom,
            TaskbarEdge::Top,
            TaskbarEdge::Left,
            TaskbarEdge::Right,
        ] {
            let client = match edge {
                TaskbarEdge::Bottom => Px::new(0, 1392, 2560, 48),
                TaskbarEdge::Top => Px::new(0, 0, 2560, 48),
                TaskbarEdge::Left => Px::new(0, 0, 48, 1440),
                TaskbarEdge::Right => Px::new(2512, 0, 48, 1440),
            };
            let g = geo(client, Px::new(0, 0, 2560, 1440), 96);
            let p = compute_placement(&g, None);
            let (w, h) = target_size(&p);
            let map = hitmap_for(&p, w, h);
            let mut it = Interaction::new();

            let c = p.layout.cover;
            let (cx, cy) = (c.x + c.w / 2, c.y + c.h / 2);
            // 取封面内上/下/左/右各一点，全都必须能点
            let spots = [
                (cx, cy - c.h / 4),
                (cx, cy + c.h / 4),
                (cx - c.w / 4, cy),
                (cx + c.w / 4, cy),
            ];
            for (i, &(x, y)) in spots.iter().enumerate() {
                let a = it.pointer_down(&map, x, y);
                assert_eq!(a, UiAction::None, "{edge:?} 封面点 {i} 按下不该立即产生动作");
                let a = it.pointer_up(&map, x, y);
                assert_eq!(a, UiAction::TogglePlayPause, "{edge:?} 封面点 {i} 抬起应触发播放/暂停");
            }
        }
    }

    // ---- M6：频谱柱绘制 ----

    /// 全零柱不产生任何图元（AC-4.1「静音时归零」）。
    #[test]
    fn silent_bars_draw_nothing() {
        let mut scene = Scene::new(64, 400);
        draw_bars(
            &mut scene,
            Rect::from_xywh(0, 0, 48, 360),
            &Bars::default(),
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        assert!(scene.vertices.is_empty(), "全零柱不该画任何东西");
    }

    /// 有内容的柱必须产生图元，且柱数越多图元越多（证明每根柱都画了）。
    ///
    /// # 为什么不再钉死 `count * 6`
    ///
    /// 旧断言「每根柱恰好 6 顶点」钉的是**矩形实现**，不是行为。频谱改成圆角柱
    /// （UI 美化 P0-4）后每根柱变成 24 顶点，旧断言立刻失效 —— 但它真正要守的
    /// 是「**一根都不能少**」，而等式恰恰表达不了这一点。
    ///
    /// 现在钉区间 `[6, 24]` 并要求**能被柱数整除**：
    /// - 下限 6 = 至少一个矩形的量，证明这根柱画了；
    /// - 上限 24 = 顶点预算（`radius ≤ BAR_TOP_RADIUS_MAX_EPX = 3` ⇒ 每角 2 段
    ///   ⇒ 2 尖角 + 2 圆角×3 点 = 8 点 = 8 三角 = 24 顶点）；
    /// - 整除 = 各柱顶点数一致，任何一根被跳过都会破坏它。
    ///
    /// 证伪：把 `if level <= 0.0` 改成 `if level < 0.6` ⇒ 半幅柱被跳过 ⇒ 红。
    #[test]
    fn bars_draw_one_primitive_per_nonzero_level() {
        const PER_BAR_MIN: usize = 6;
        const PER_BAR_MAX: usize = 24;
        for count in [9usize, 14, 32] {
            let mut bars = Bars::silent(count);
            bars.count = count as u32;
            for v in bars.levels.iter_mut().take(count) {
                *v = 0.5;
            }
            let mut scene = Scene::new(64, 400);
            draw_bars(
                &mut scene,
                Rect::from_xywh(0, 0, 48, 360),
                &bars,
                Theme::DARK,
                96,
                meowody_core::appearance::MotionTier::Full,
            );
            let got = scene.vertices.len();
            assert!(
                (count * PER_BAR_MIN..=count * PER_BAR_MAX).contains(&got),
                "count={count} 顶点数 {got} 不在 [{}, {}] —— 有柱没画出来，或圆角顶点失控",
                count * PER_BAR_MIN,
                count * PER_BAR_MAX
            );
            assert_eq!(
                got % count,
                0,
                "count={count} 的顶点数 {got} 不能被柱数整除 ⇒ 各柱顶点数不一致，说明有柱被跳过"
            );
        }
    }

    /// **频谱必须用强调色，且 alpha 随电平变化**（UI 美化 P0-7 接线）。
    ///
    /// 旧实现用 `theme.progress_fill`（纯白 a235），14 根柱 alpha 全相同 ——
    /// 一排一样重的白方块，这是「廉价感」的主要来源（比形状更主要）。
    ///
    /// 顶点颜色是**预乘**的 `[r,g,b,a]`（`gpu.rs:1612`），预乘对三通道乘同一个 a，
    ///
    /// # 色相断言已按 2026-12-12 回退裁决改成「中性 + 非 progress_fill」
    ///
    /// 白色系下柱体 RGB 三通道相等，原来的「R > B」判据不再成立。
    /// 现在钉的是：柱体色必须来自 `accent_for`（深色主题=纯白 255,255,255），
    /// 而不是 `theme.progress_fill`（255,255,255 a235 —— RGB 相同但语义不同，
    /// 判据退化为钉 alpha 的来源：静止柱 alpha 必须 = BAR_BASE_ALPHA 而非 235）。
    ///
    /// 证伪：把 `bar_alpha(level)` 改回恒 `theme.progress_fill.a` ⇒ 静止 alpha 断言红。
    #[test]
    fn bars_are_neutral_and_use_level_dependent_alpha() {
        let mut bars = Bars::silent(14);
        bars.count = 14;
        for v in bars.levels.iter_mut().take(14) {
            *v = 0.6;
        }
        let mut scene = Scene::new(64, 400);
        draw_bars(
            &mut scene,
            Rect::from_xywh(0, 0, 48, 360),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        assert!(!scene.vertices.is_empty(), "前提：得有柱子");
        let v = &scene.vertices[0];
        // 白色系：三通道必须相等（无色相），且 alpha 来自 bar_alpha 而非 progress_fill。
        // level=0.6 ⇒ bar_alpha = 140 + 115×0.6 ≈ 209，而 progress_fill.a = 235。
        assert!(
            (v.color[0] - v.color[2]).abs() < 0.01,
            "柱体出现色相（R={} B={}）—— 已裁决回退白色系",
            v.color[0],
            v.color[2]
        );
        let a06 = v.color[3] * 255.0;
        assert!(
            (a06 - 209.0).abs() < 2.0,
            "level=0.6 的柱 alpha={a06:.0}，应来自 bar_alpha(≈209)；235 说明还在用 progress_fill",
        );

        // alpha 必须随电平分层
        let alpha_at = |level: f32| -> f32 {
            let mut b = Bars::silent(1);
            b.count = 1;
            b.levels[0] = level;
            let mut s = Scene::new(64, 400);
            draw_bars(
                &mut s,
                Rect::from_xywh(0, 0, 48, 360),
                &b,
                Theme::DARK,
                96,
                meowody_core::appearance::MotionTier::Full,
            );
            s.vertices[0].color[3]
        };
        let (a_lo, a_mid, a_hi) = (alpha_at(0.1), alpha_at(0.5), alpha_at(1.0));
        assert!(
            a_lo < a_mid && a_mid < a_hi,
            "alpha 没随电平单调上升：{a_lo} / {a_mid} / {a_hi}"
        );
        assert!(
            a_hi - a_lo > 0.2,
            "满幅与低幅只差 {:.2}，动态范围不够，频谱看着仍是死的一排",
            a_hi - a_lo
        );
        // 满幅必须接近实心
        assert!(a_hi > 0.9, "满幅柱 alpha 只有 {a_hi}，应该接近不透明");
    }

    /// P1-10 接线：降级档在**实际绘制路径**上去掉峰值帽、抬高柱 alpha。
    ///
    /// 这是对「把 tier 接进 draw_bars」的接线证伪：纯函数层的
    /// `peak_cap_enabled_for` / `bar_base_alpha_for` 测试不能证明图元真的变了，
    /// 这里直接比较渲染出来的场景顶点。
    ///
    /// 证伪：把 `draw_bars` 里 `draw_peak_cap` 改成恒 `true` ⇒ 降级档那条
    /// 「顶点数等于无帽基线」断言红；把 `bar_base_alpha_for` 的 `Reduced` 分支改回
    /// `base` ⇒ 「柱 alpha 抬满」断言红。
    #[test]
    fn degraded_tier_drops_peak_cap_and_lifts_bar_alpha() {
        use meowody_core::appearance::MotionTier;
        let r = Rect::from_xywh(0, 0, 48, 360);

        // 有峰值 vs 无峰值的基线，用顶点数差判断帽是否画了。
        // level=0.6、peak=0.8：Full 档多画一个帽 ⇒ 顶点更多。
        let bars_with_peak = {
            let mut b = Bars::silent(1);
            b.count = 1;
            b.levels[0] = 0.6;
            b.peaks[0] = 0.8;
            b
        };
        let bars_no_peak = {
            let mut b = Bars::silent(1);
            b.count = 1;
            b.levels[0] = 0.6;
            b.peaks[0] = 0.0;
            b
        };
        let draw_n = |bars: &Bars, tier: MotionTier| -> usize {
            let mut s = Scene::new(64, 400);
            draw_bars(&mut s, r, bars, Theme::DARK, 96, tier);
            s.vertices.len()
        };

        let full_with = draw_n(&bars_with_peak, MotionTier::Full);
        let full_without = draw_n(&bars_no_peak, MotionTier::Full);
        assert!(
            full_with > full_without,
            "Full 档有峰值应比无峰值多画帽（{full_with} vs {full_without}）"
        );

        // 降级档：帽被去掉 ⇒ 顶点数应**等于无峰值基线**（只画柱体）。
        for tier in [MotionTier::Reduced, MotionTier::Instant] {
            let n = draw_n(&bars_with_peak, tier);
            assert_eq!(
                n, full_without,
                "{tier:?} 档应去掉峰值帽，顶点数与无峰值基线一致（实得 {n}，基线 {full_without}）"
            );
        }

        // 柱 alpha：降级档不随电平闪，直接满。
        let alpha_of = |tier: MotionTier| {
            let mut s = Scene::new(64, 400);
            draw_bars(&mut s, r, &bars_no_peak, Theme::DARK, 96, tier);
            s.vertices[0].color[3]
        };
        let full_a = alpha_of(MotionTier::Full);
        assert!(
            (full_a * 255.0 - 209.0).abs() < 2.0,
            "Full 档应是随电平的 ~209，实得 {:.0}",
            full_a * 255.0
        );
        for tier in [MotionTier::Reduced, MotionTier::Instant] {
            assert!(
                alpha_of(tier) > 0.99,
                "{tier:?} 档柱 alpha 应抬到满（不随电平闪），实得 {:.2}",
                alpha_of(tier)
            );
        }
    }

    /// 柱高与 level 成比例：满幅柱顶到**帽预留之外**的短边，半幅柱填一半。
    ///
    /// 满幅柱是 48−3 = 45 Px：3 Epx 是留给峰值帽的额度（P1-4），
    /// 帽画在这段预留里，不能顶出槽。
    /// 半幅 24 Px 未触及预留上限，保持原值。
    #[test]
    fn bar_length_follows_level() {
        let r = Rect::from_xywh(0, 0, 48, 360);
        let mut full = Bars::silent(14);
        full.levels[0] = 1.0;
        let mut half = Bars::silent(14);
        half.levels[0] = 0.5;

        let mut s1 = Scene::new(64, 400);
        draw_bars(
            &mut s1,
            r,
            &full,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        let mut s2 = Scene::new(64, 400);
        draw_bars(
            &mut s2,
            r,
            &half,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );

        let w_full = rect_width(&s1);
        let w_half = rect_width(&s2);
        assert_eq!(w_full, 45, "满幅柱应顶到帽预留之外（48−3），实际 {w_full}");
        assert_eq!(w_half, 24, "半幅柱应为 24 Px，实际 {w_half}");
    }

    /// 柱数切换到 32 时不能有柱子消失（厚度至少 1 Px）。
    #[test]
    fn all_32_bars_are_visible() {
        let mut bars = Bars::silent(32);
        bars.count = 32;
        bars.levels.fill(1.0);
        let mut scene = Scene::new(64, 400);
        draw_bars(
            &mut scene,
            Rect::from_xywh(0, 0, 48, 360),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        // 同上一条：钉「每根都在」而不是「每根恰好 6 顶点」。
        let got = scene.vertices.len();
        assert!((32 * 6..=32 * 24).contains(&got), "32 根柱必须全部画出，实际顶点 {got}");
        assert_eq!(got % 32, 0, "顶点数不能被 32 整除 ⇒ 有柱被跳过");
    }

    /// 零尺寸矩形不能 panic、不能产生图元。
    #[test]
    fn zero_sized_spectrum_rect_is_safe() {
        let mut bars = Bars::default();
        bars.levels[0] = 1.0;
        let mut scene = Scene::new(1, 1);
        draw_bars(
            &mut scene,
            Rect::from_xywh(0, 0, 0, 0),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        assert!(scene.vertices.is_empty());
        draw_bars(
            &mut scene,
            Rect::from_xywh(0, 0, 1, 0),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        assert!(scene.vertices.is_empty());
    }

    /// 横排与竖排都必须画得出来（四向适配）。
    #[test]
    fn bars_draw_in_both_orientations() {
        let mut bars = Bars::default();
        bars.levels[0] = 0.8;
        // 横排：宽 > 高
        let mut horiz = Scene::new(400, 48);
        draw_bars(
            &mut horiz,
            Rect::from_xywh(100, 0, 108, 48),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        assert!(!horiz.vertices.is_empty(), "横排没画出柱子");
        // 竖排：高 > 宽
        let mut vert = Scene::new(48, 400);
        draw_bars(
            &mut vert,
            Rect::from_xywh(0, 100, 48, 108),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        assert!(!vert.vertices.is_empty(), "竖排没画出柱子");
    }

    // ---- 峰值帽（P1-4）----

    /// 柱已归零但**峰值还在**时，帽必须照画（settled 判定的另一半：
    /// 只判 `level` 会把正在下落的帽提前掐掉）。
    #[test]
    fn peak_cap_is_drawn_even_when_the_bar_is_silent() {
        let mut bars = Bars::silent(14);
        bars.count = 14;
        bars.peaks[0] = 0.5; // 只有一根有峰值，柱全零
        let mut scene = Scene::new(64, 100);
        draw_bars(
            &mut scene,
            Rect::from_xywh(0, 0, 48, 96),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        assert!(!scene.vertices.is_empty(), "柱归零但有峰值时必须画出帽，不能提前掐掉");
    }

    /// 峰值也为零时绝不能画帽（否则静音时频谱区也会冒一堆图元）。
    #[test]
    fn no_peak_means_no_cap() {
        let mut bars = Bars::silent(14);
        bars.count = 14;
        bars.levels.fill(0.0);
        bars.peaks.fill(0.0);
        let mut scene = Scene::new(64, 100);
        draw_bars(
            &mut scene,
            Rect::from_xywh(0, 0, 48, 96),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        assert!(scene.vertices.is_empty(), "全零柱且无峰值时不该画任何图元");
    }

    /// 峰值帽必须留在槽内 —— 柱最大长度预留 3 Epx 给帽，帽不许顶出槽。
    ///
    /// 证伪：去掉 `len.min(max_len)` 与 `peak_len.min(max_len)` ⇒ 满幅柱与帽都
    /// 顶到槽边界之外，`max_x` 越过槽宽 ⇒ 红。
    #[test]
    fn peak_cap_stays_inside_the_slot_budget() {
        let r = Rect::from_xywh(0, 0, 48, 96);
        let mut bars = Bars::silent(14);
        bars.count = 14;
        bars.levels.fill(1.0);
        bars.peaks.fill(1.0);
        let mut scene = Scene::new(64, 100);
        draw_bars(
            &mut scene,
            r,
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        let max_x = max_x_px(&scene);
        assert!(
            max_x < (r.x + r.w) as f32,
            "满幅峰值帽顶出槽外：max_x={max_x} 应 < {}",
            r.x + r.w
        );
    }

    /// 帽与柱用同一套 alpha 语言，但分别取自**峰值**与**电平**。
    #[test]
    fn peak_cap_uses_peak_alpha_and_bar_uses_level_alpha() {
        let mut bars = Bars::silent(1);
        bars.count = 1;
        bars.levels[0] = 0.5;
        bars.peaks[0] = 0.8;
        let mut scene = Scene::new(64, 100);
        draw_bars(
            &mut scene,
            Rect::from_xywh(0, 0, 48, 96),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        let alphas: Vec<f32> = scene.vertices.iter().map(|v| v.color[3]).collect();
        // bar_alpha(l) = 140 + 115·l（u8，再除以 255）。
        let cap_a = (140.0 + 115.0 * 0.8) / 255.0;
        let bar_a = (140.0 + 115.0 * 0.5) / 255.0;
        assert!(
            alphas.iter().any(|a| (a - cap_a).abs() < 0.01),
            "应有顶点取峰值 alpha={cap_a}，实际 {alphas:?}"
        );
        assert!(
            alphas.iter().any(|a| (a - bar_a).abs() < 0.01),
            "应有顶点取电平 alpha={bar_a}，实际 {alphas:?}"
        );
    }

    /// 从场景顶点里取最大 x 的像素坐标（draw_bars 的图元是轴对齐矩形）。
    fn max_x_px(scene: &Scene) -> f32 {
        let max = scene
            .vertices
            .iter()
            .map(|v| v.ndc[0])
            .fold(f32::NEG_INFINITY, f32::max);
        ((max + 1.0) / 2.0) * scene.width as f32
    }

    /// 从场景顶点求 X 方向总跨度 Px（测试场景只含同宽柱子，用于量单根柱宽）。
    fn rect_width(scene: &Scene) -> i32 {
        // 顶点是 NDC，需要反算回像素。直接用 scene 尺寸换算。
        let xs: Vec<f32> = scene.vertices.iter().map(|v| v.ndc[0]).collect();
        let min = xs.iter().cloned().fold(f32::INFINITY, f32::min);
        let max = xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        ((max - min) / 2.0 * scene.width as f32).round() as i32
    }

    // ---- AF Area 观感频谱（Catmull-Rom 插值）----

    /// 输出条数必须恰好等于目标（32）—— 密集细条的前提。
    #[test]
    fn area_curve_produces_exact_output_count() {
        let src = [0.1_f32, 0.5, 0.9, 0.4];
        assert_eq!(area_curve_levels(&src, 32).len(), 32);
        assert_eq!(area_curve_levels(&src, 1).len(), 1);
        assert!(area_curve_levels(&src, 0).is_empty());
        assert!(area_curve_levels(&[], 32).is_empty());
    }

    /// 插值的两个端点应锚定在源数据首末值（Catmull-Rom 在 t=0/1 处过控制点）。
    #[test]
    fn area_curve_anchors_endpoints() {
        let src = [0.1_f32, 0.7, 0.3, 0.9];
        let out = area_curve_levels(&src, 32);
        assert!((out[0] - src[0]).abs() < 1e-4, "首端应锚定 src[0]：{}", out[0]);
        assert!(
            (out[out.len() - 1] - src[src.len() - 1]).abs() < 1e-4,
            "末端应锚定 src[last]：{}",
            out[out.len() - 1]
        );
    }

    /// 平滑性：单个尖峰不能原样穿过插值点，邻点应被抬高（积分感的来源）。
    /// 证伪：把插值换成「最近邻复制」（`at(seg)`）⇒ 尖峰左侧采样点不会被抬高 ⇒ 红。
    #[test]
    fn area_curve_smooths_an_isolated_spike() {
        let src = [0.0_f32, 0.0, 1.0, 0.0, 0.0];
        let out = area_curve_levels(&src, 32);
        // k=15 → pos=15*4/31≈1.94，紧贴尖峰 src[2]=1 的左侧、落在 seg=1 的尾端。
        // Catmull-Rom 此刻已接近 src[2]（≈0.99）；最近邻 seg=1 ⇒ src[1]=0。
        // 必须取单点，不能 max 混入落在尖峰格内的采样点（那样会恒过）。
        assert!(out[15] > 0.5, "尖峰左邻应被 Catmull-Rom 抹高，实得 out[15]={}", out[15]);
    }

    /// 非有限值按 0 处理，且输出永不越界（AF ResolveLevel 语义）。
    #[test]
    fn area_curve_handles_nonfinite_and_clamps() {
        let src = [f32::NAN, f32::INFINITY, -1.0, 2.0, 0.5];
        let out = area_curve_levels(&src, 64);
        assert!(out.iter().all(|v| v.is_finite()), "输出出现非有限值");
        assert!(out.iter().all(|v| (0.0..=1.0).contains(v)), "输出越出 0..=1：{out:?}");
    }

    /// 单调数据插值后仍单调（平滑不能引入反向抖动）—— 保证轮廓不起苞。
    #[test]
    fn area_curve_preserves_monotonicity() {
        let src = [0.0_f32, 0.25, 0.5, 0.75, 1.0];
        let out = area_curve_levels(&src, 32);
        for w in out.windows(2) {
            assert!(
                w[1] + 1e-4 >= w[0],
                "单调输入插值后出现下降：{:.4} -> {:.4}",
                w[0],
                w[1]
            );
        }
    }

    /// crest 长度：电平→像素长度，夹到 [0,grow]，非正/非有限→0；保留子像素小数。
    /// 证伪：去掉 clamp 让 level>1 溢出 grow ⇒ 红。
    #[test]
    fn area_crest_len_clamps_and_zeroes() {
        assert_eq!(area_crest_len(0.5, 48), 24.0);
        assert_eq!(area_crest_len(1.0, 48), 48.0);
        assert_eq!(area_crest_len(2.0, 48), 48.0, "满电平之上必须夹到 grow");
        assert_eq!(area_crest_len(-0.1, 48), 0.0);
        assert_eq!(area_crest_len(f32::NAN, 48), 0.0);
        assert_eq!(area_crest_len(0.5, 0), 0.0, "grow=0 不该画");
    }

    /// crest 必须保留**子像素小数**（不 round 到整数）—— 频谱丝滑的关键。
    /// 若把 area_crest_len 改回 `.round() as i32` 量化，小数丢失 ⇒ 红。
    #[test]
    fn area_crest_len_keeps_subpixel() {
        // 0.333*48 = 15.984 → 若 round 成 16 则小数丢失。
        let v = area_crest_len(0.333, 48);
        assert!(
            (v - 15.984).abs() < 1e-3,
            "crest 应保留子像素 15.984，实际 {v}（被量化则为 16.0）"
        );
    }

    /// Area 绘制接线：满电平应画出**连续多边形** —— 段数随排列轴长度线性增长，
    /// 而不是只有 bars.count（14）根离散柱。若把逐像素采样改回原始 bars 点数，
    /// 顶点数不再随 h 翻倍 ⇒ 红。这条专治「假 Area（密集矩形柱）」。
    #[test]
    fn area_draws_continuous_outline_along_axis() {
        let draw_n = |h: i32| {
            let mut s = Scene::new(64, 400);
            let mut bars = Bars::silent(14);
            bars.levels.fill(1.0);
            draw_bars_area(
                &mut s,
                Rect::from_xywh(0, 0, 48, h),
                &bars,
                Theme::DARK,
                96,
                meowody_core::appearance::MotionTier::Full,
            );
            s.vertices.len()
        };
        // 每段 = 填充 2 三角 + 描边 2 三角 = 12 顶点；h=96 ⇒ 95 段 ⇒ 1140。
        let v96 = draw_n(96);
        let v192 = draw_n(192);
        assert!(v96 > 1000, "应沿排列轴逐像素画连续曲线，实得 {v96} 顶点");
        assert!(
            v192 as f64 > v96 as f64 * 1.8,
            "排列轴翻倍，连续曲线顶点数应近翻倍（不是固定 14 根柱）：96→{v96} 192→{v192}"
        );
    }

    /// Area 抗锯齿接线：非满电平的 crest 自由边必须画出**零 alpha 的羽化外沿顶点**。
    /// 证伪：把 draw_bars_area 里两段 `push_triangle_f32_alpha(...羽化...)` 删掉 ⇒
    /// 没有任何 alpha==0 的顶点 ⇒ 红。（填充 alpha 最低 0.55、描边 alpha=1，都不会是 0）
    #[test]
    fn area_paints_feathered_edge_with_zero_alpha_vertices() {
        let mut s = Scene::new(64, 400);
        let mut bars = Bars::silent(14);
        for (i, lv) in bars.levels.iter_mut().enumerate().take(14) {
            *lv = 0.3 + 0.04 * i as f32; // 部分电平 → crest 不贴边 → 羽化带存在
        }
        draw_bars_area(
            &mut s,
            Rect::from_xywh(0, 0, 48, 96),
            &bars,
            Theme::DARK,
            96,
            meowody_core::appearance::MotionTier::Full,
        );
        let zero_alpha = s.vertices.iter().filter(|v| v.color[3] == 0.0).count();
        assert!(
            zero_alpha > 0,
            "crest 自由边应有零 alpha 羽化外沿顶点，实得 {zero_alpha}"
        );
    }

    // ---- v0.4 图标占用避让 ----

    /// 图标组挤过来时，host 必须降到能装下的档（§2.2 固定档位，不是连续收缩）。
    ///
    /// 用本机实测数：1440 长的任务栏、7 个图标时上沿 566 ⇒ 仍然放得下 480。
    /// 上沿 478（11 个图标）⇒ 必须降到 432。
    #[test]
    fn icons_push_host_down_to_the_fitting_level() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        // 图标还远：不影响
        let p = compute_placement_avoiding(&g, None, Some(566));
        assert_eq!(p.host_len_px, 480, "上沿 566 放得下 480");
        assert!(!p.degraded, "装得下就不该标降级");

        // 图标挤到 478：必须降一档
        let p = compute_placement_avoiding(&g, None, Some(478));
        assert_eq!(
            p.host_len_px, 432,
            "上沿 478 装不下 480，必须降到下一档 432（不是「压到 478」）"
        );
        assert!(p.degraded, "因避让而降档必须置 degraded");
    }

    /// 档位是**离散**的：上沿 300 时落到 288 档，而不是刚好占满 300。
    ///
    /// # 这条挡的是什么
    ///
    /// 连续收缩（`min(理想, 可用)`）看起来更「节省空间」，但它会让
    /// `lyrics_slot_len_epx` 的输入落在两个档之间 —— 歌词槽长度算出来不是整数格，
    /// 排版时最后一格只露一半。档位表的每一档都是「封面+频谱+整数格歌词」，
    /// 落在档中间就破坏了这个前提。
    #[test]
    fn avoidance_snaps_to_discrete_levels() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        let p = compute_placement_avoiding(&g, None, Some(300));
        assert_eq!(p.host_len_px, 288, "300 的可用空间应落到 288 档，不是 300");
    }

    /// 通知区与图标都在时取两者的较小值。
    #[test]
    fn avoidance_takes_the_tighter_of_tray_and_icons() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        // 通知区在 400（更紧），图标在 566（更松）⇒ 取 400 ⇒ 360 档
        let p = compute_placement_avoiding(&g, Some(400), Some(566));
        assert_eq!(p.host_len_px, 360, "应取更紧的 400 ⇒ 落 360 档");

        // 反过来：图标更紧
        let p = compute_placement_avoiding(&g, Some(800), Some(300));
        assert_eq!(p.host_len_px, 288, "应取更紧的 300 ⇒ 落 288 档");
    }

    /// 没有占用信息时与旧行为完全一致（不能因为加了避让就把默认值改掉）。
    #[test]
    fn no_occupancy_info_behaves_like_before() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        let with_none = compute_placement_avoiding(&g, None, None);
        let plain = compute_placement(&g, None);
        assert_eq!(with_none.host_len_px, plain.host_len_px);
        assert_eq!(with_none.degraded, plain.degraded);
        assert_eq!(with_none.host_len_px, 480);
    }

    /// 图标上沿为负（图标组紧贴近端）不得算出负宽度窗口 —— 结论是**不放置**。
    ///
    /// # 为什么是 0（不放置）而不是「夹到最小档 146」
    ///
    /// 我第一版按「夹到最小档」写，测试红了：`host_len_px(0, _)` 按契约返回
    /// `(0, true)`，即「连最小档都装不下 ⇒ 不要放窗口」。
    /// 回头想这个契约是对的：图标把整条任务栏占满时，屏幕上塞一块 146 长的
    /// 浮条只会压在图标上 —— 那正是避让要避免的事。
    /// 宁可整块不显示，也不要去挤占。
    #[test]
    fn negative_occupancy_yields_no_window() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        let p = compute_placement_avoiding(&g, None, Some(-40));
        assert_eq!(p.host_len_px, 0, "可用长度为 0 ⇒ 不放置窗口（契约见 host_len_px）");
        assert!(p.degraded, "不放置必须标降级");

        // 边界：恰好为 0 也是「不放置」。
        let p = compute_placement_avoiding(&g, None, Some(0));
        assert_eq!(p.host_len_px, 0);

        // 可用 1 Px ⇒ `host_len_px(1) == (1, true)`：**只给 1 Px 的窗口**。
        //
        // 这是 `sizing.rs` 的既有契约（`min(档位, 可用长度)`），不是我这次加的
        // 避让逻辑引入的。我第一版把它写成「也必须返回 0」，实测红了才回头确认
        // 契约 —— 记在这里，免得后来人以为是避让的 bug 去改 sizing。
        // 真机后果：会出一块 1×48 的透明条，肉眼不可见（`target_size` 也兜了
        // `.max(1)` 保证不长负数），所以不作为 v0.4 的问题处理。
        let p = compute_placement_avoiding(&g, None, Some(1));
        assert_eq!(p.host_len_px, 1, "sizing 的既有契约：可用 1 就只给 1");
        assert!(p.degraded);

        // 刚好够最小档（146 Epx @96dpi = 146 Px）时应该放下
        let p = compute_placement_avoiding(&g, None, Some(146));
        assert_eq!(p.host_len_px, 146, "刚好 146 时应能放下最小档");
    }

    // ---- v0.4 竖排混排 ----

    /// 测量端 `vertical_content_len` 必须把主字距算进内容长度（锚点口径）。
    ///
    /// 4 个直立字 @18px、96dpi：长度 = 4×(18+2) = 80，不是 4×18 = 72。
    /// 若有朝一日把 `.map(|len| len + gap)` 去掉，锚点公式会按 72 算 ⇒ 本测试红。
    /// 注意这**不依赖** `build_lyrics_vertical_anchor_scroll_shifts_the_line`
    /// 那个自证循环（它自己也调这个函数算期望，改坏后期望会跟着动）。
    #[test]
    fn vertical_content_len_includes_main_gap() {
        let gap = meowody_core::px_from_epx(meowody_core::LYRIC_MAIN_GAP_EPX, 96);
        assert_eq!(gap, 2);
        let len = vertical_content_len("一二三四", 18.0, 96);
        assert_eq!(len, 4.0 * (18.0 + gap as f32), "4 个直立字每段都含主字距");
        // 144dpi 字距按 DPI 放大，仍须计入。
        let gap144 = meowody_core::px_from_epx(meowody_core::LYRIC_MAIN_GAP_EPX, 144);
        assert_eq!(gap144, 3, "144dpi 主字距应为 3 px");
        let len144 = vertical_content_len("一二三四", 27.0, 144);
        assert_eq!(len144, 4.0 * (27.0 + gap144 as f32));
    }

    /// 竖排主字距必须真的把相邻两字拉开（用户 2026-12-15「挤在一起太丑」）。
    ///
    /// 相邻两个直立格的 y 起点之差 = 字号 + 主字距，不是只有字号。若把
    /// `push_vertical_mixed_impl` 里的 `cursor += step` 改回 `cursor += len`，
    /// 字距丢失 ⇒ 差值变成 18 ⇒ 本测试红。
    #[test]
    fn vertical_main_gap_separates_adjacent_cells() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "一二三四",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 4, "四个直立字应产出四格");
        let gap_px = meowody_core::px_from_epx(meowody_core::LYRIC_MAIN_GAP_EPX, 96);
        assert_eq!(gap_px, 2, "96dpi 主字距应为 2 px");
        for i in 1..scene.texts.len() {
            let delta = scene.texts[i].rect.y - scene.texts[i - 1].rect.y;
            assert_eq!(
                delta,
                18 + gap_px,
                "第 {i} 格与前一格的起点差应含主字距：实得 {delta}，期望 {}",
                18 + gap_px
            );
        }
    }

    /// 竖排下产出两层：直立字进 upright 层、英文整段进旋转层。
    ///
    /// 这条是 `push_vertical_mixed` 的**唯一**行为判据。它不问像素，
    /// 只问「产出了几个 `TextItem`、各自的 `vertical` 是什么」——
    /// 层的归属完全由这个布尔决定（见 `gpu::goes_to_rotated_layer`）。
    #[test]
    fn vertical_mixed_splits_into_two_layers() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "我 love 你",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
        );

        let texts = &scene.texts;
        assert_eq!(
            texts.len(),
            3,
            "两格直立 + 一段旋转，实际 {:?}",
            texts.iter().map(|t| &t.text).collect::<Vec<_>>()
        );

        // 直立两格
        assert!(texts[0].vertical, "「我」必须进直立层");
        assert_eq!(texts[0].text, "我");
        assert!(texts[2].vertical, "「你」必须进直立层");
        assert_eq!(texts[2].text, "你");

        // 中间那段英文是**一整段**，且必须进旋转层
        assert!(!texts[1].vertical, "「 love 」必须进旋转层（躺下）");
        assert_eq!(texts[1].text, " love ", "英文不能按字母拆开");
        assert!(texts[1].single_line, "旋转段必须单行排，否则会折成一列方块");

        // 三者的主轴位置必须依次递增、不重叠 —— 这就是「同一列往下排」。
        assert!(texts[0].rect.y < texts[1].rect.y, "第二段应在第一格下方");
        assert!(texts[1].rect.y < texts[2].rect.y, "第三段应在第二段下方");
    }

    /// 竖排里全角标点必须换形并下移；横排路径不经过这里。
    #[test]
    fn vertical_punctuation_gets_vert_form_and_dy() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "你好。",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
        );

        let last = scene.texts.last().expect("应有三个 TextItem");
        assert_eq!(last.text, "\u{FE12}", "句号必须换成竖排形式 U+FE12");
        assert!(last.vertical, "标点仍然是直立格");
    }

    /// 只有标点那格会被下移，普通的字不下移。
    ///
    /// # 这条挡的是什么
    ///
    /// 若把 `needs_dy` 写成恒 `true`，所有字都会下移 4 px —— 视觉上整列歌词
    /// 整体偏低，但每一格都在槽内、测试也不红。这条把两类分开钉住。
    #[test]
    fn only_punctuation_is_shifted_down() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let mut a = Scene::new(48, 480);
        push_vertical_mixed(&mut a, "你", slot, 18.0, Rgba8::WHITE, 96, 0.0, None, false, ENTER_OFF);
        let mut b = Scene::new(48, 480);
        push_vertical_mixed(&mut b, "。", slot, 18.0, Rgba8::WHITE, 96, 0.0, None, false, ENTER_OFF);

        assert_eq!(a.texts[0].rect.y, slot.y, "普通的字不该下移");
        assert_eq!(
            b.texts[0].rect.y,
            slot.y + meowody_render::vertical::punct_dy(18.0),
            "标点必须下移 punct_dy(18) = 4 px"
        );
    }

    /// v1.3 真机反馈「字间距有时莫名其妙变小」：竖排标点格内的下移量
    /// 必须同时推进游标，否则标点后的字会紧贴上来（普通相邻字 delta=20，
    /// 句号后的下一字旧逻辑只有 16），且内容测量必须与实际落点同口径。
    #[test]
    fn vertical_punctuation_advance_is_included_in_following_cell_gap() {
        let slot = Rect::from_xywh(5, 100, 18, 320);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "你。好",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 3, "两个汉字 + 一个句号");
        // 普通字：18 + gap2 = 20；句号先下移 dy4，advance 额外加回 dy4 = 24。
        assert_eq!(scene.texts[0].rect.y, slot.y);
        assert_eq!(scene.texts[1].rect.y, slot.y + 20 + 4, "句号格内下移 4px（18px 字号）");
        assert_eq!(
            scene.texts[2].rect.y,
            slot.y + 20 + 24,
            "标点后的下一字必须把下移量 4px 让出来，不能贴上来"
        );
        assert_eq!(
            scene.texts[2].rect.y - scene.texts[1].rect.y,
            20,
            "含标点位置的前进量仍与普通相邻格一致（旧逻辑会缩到 16）"
        );
        assert_eq!(
            vertical_content_len("你。好", 18.0, 96),
            64.0,
            "内容测量口径 = 20 + 24 + 20；与实际游标完全一致"
        );
    }

    // ---- v0.4 占用探测的节流 ----

    /// 从没扫过 ⇒ 立刻扫（启动后第一次不能等 1 秒）。
    #[test]
    fn probe_starts_immediately_on_first_call() {
        assert!(probe_due(None, Instant::now()));
    }

    /// 刚扫过 ⇒ 不等。这条挡的是「每帧都扫」——
    /// 一次扫描 211 ms，主循环 50 ms 一轮，每帧扫等于把单核跑满。
    #[test]
    fn probe_is_throttled_right_after_a_scan() {
        let now = Instant::now();
        assert!(!probe_due(Some(now), now), "同一时刻不该再扫");
        assert!(
            !probe_due(Some(now), now + Duration::from_millis(500)),
            "500 ms 时还没到 1 秒，不该扫"
        );
    }

    /// 到 1 秒就要扫（兜底路径，覆盖「WinEvent 没接」的现状）。
    #[test]
    fn probe_fires_at_the_fallback_interval() {
        let now = Instant::now();
        let interval = meowody_win::occupancy::FALLBACK_INTERVAL_MS as u64;
        assert!(probe_due(Some(now), now + Duration::from_millis(interval)));
        assert!(probe_due(Some(now), now + Duration::from_secs(60)), "过了很久当然要扫");
    }

    /// 边界：恰好 1 秒要扫；少 1 ms 不扫。
    ///
    /// # 这条挡的是什么
    ///
    /// 判据写成 `>` 而不是 `>=` 时，「恰好到点」那一帧会再等一轮 ——
    /// 单看不会出错，但和「扫描本身 211 ms」叠加起来会让实际周期变成 1.2 秒，
    /// 而注释写着 1 秒。这类「差一点点」的偏差最难在真机上归因。
    #[test]
    fn probe_interval_boundary_is_inclusive() {
        let now = Instant::now();
        let ms = meowody_win::occupancy::FALLBACK_INTERVAL_MS as u64;
        assert!(probe_due(Some(now), now + Duration::from_millis(ms)), "恰好 1 秒应扫");
        assert!(
            !probe_due(Some(now), now + Duration::from_millis(ms - 1)),
            "差 1 ms 不该扫"
        );
    }

    /// 时钟倒退（`saturating_duration_since` 兜住）不 panic、也不误判为「该扫」。
    ///
    /// # 为什么会有倒退
    ///
    /// `Instant` 单调，但 `now` 是调用方传入的 —— 若将来有人传
    /// `Instant::now()` 之外的来源（测试注入、时间源切换），就可能出现 `now < last`。
    /// `saturating_duration_since` 给出 0 ⇒ 不扫。这是安全方向：
    /// 少扫一次只是延后 1 秒，多扫一次是 211 ms 的卡顿。
    #[test]
    fn probe_survives_clock_going_backwards() {
        let now = Instant::now();
        assert!(!probe_due(Some(now + Duration::from_secs(5)), now));
    }

    // ---- v0.4 歌词重试降频（用户裁决：不设间隔 + 失败降频兜底）----

    /// 歌词升级 L3：尝试上限 10 次、指数退避 2→4→8→16→30 秒封顶（AF `retry_delay_ms`）。
    #[test]
    fn backoff_is_exponential_and_capped_at_ten_attempts() {
        assert_eq!(LYRICS_MAX_ATTEMPTS, 10, "尝试上限是 10 次");
        assert_eq!(retry_wait(0), Duration::ZERO, "没有失败时立即开始");
        assert_eq!(retry_wait(1), Duration::from_secs(2));
        assert_eq!(retry_wait(2), Duration::from_secs(4));
        assert_eq!(retry_wait(3), Duration::from_secs(8));
        assert_eq!(retry_wait(4), Duration::from_secs(16));
        for streak in [5, 6, 10, 100] {
            assert_eq!(
                retry_wait(streak),
                Duration::from_secs(30),
                "失败 {streak} 次时封顶 30 秒"
            );
        }
    }

    /// M-15 / 单在途回归：`poll_lyrics` 必须走 `LyricsRequestGate`，不得再在
    /// 提交路径无条件清零失败计数（否则 5 秒退避永不生效、断网时形成请求风暴）。
    #[test]
    fn m15_fail_streak_only_resets_on_track_change() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let start = prod.find("fn poll_lyrics(&mut self)").expect("找不到 poll_lyrics");
        let tail = &prod[start..];
        let end = tail.find("\n    fn ").unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(
            body.contains("self.lyrics_request_gate.decide("),
            "提交必须经 LyricsRequestGate 判定（去抖 + 单在途 + 失败退避）"
        );
        assert!(
            body.contains("self.lyrics_request_gate.record_result(&bundle);"),
            "结果到达必须交回门控记账（清除在途、累计失败）"
        );
        assert!(
            !body.contains("self.lyrics_fail_streak = 0;"),
            "失败计数只由门控在换歌/成功时清零（M-15）"
        );
    }

    /// M-04 回归：FR-1 时长去抖与单在途必须经 `LyricsRequestGate` 接进 `poll_lyrics`
    /// （原先 `Debouncer` 写完从未接线，取词拿到未定稿的时长）。
    #[test]
    fn m04_duration_debouncer_is_wired_into_poll_lyrics() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let start = prod.find("fn poll_lyrics(&mut self)").expect("找不到 poll_lyrics");
        let tail = &prod[start..];
        let end = tail.find("\n    fn ").unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(
            body.contains("LyricsRequestGate"),
            "提交必须经 LyricsRequestGate（内部驱动 Debouncer）"
        );
        assert!(
            body.contains("self.snapshot.timeline.duration"),
            "必须把当前快照的时长喂给门控"
        );
        assert!(
            body.contains("LyricsPollDecision::WaitForDuration"),
            "时长未定稿时必须本轮直接返回"
        );
        assert!(
            body.contains("LyricsPollDecision::SubmitNewTrack => true"),
            "只有真正换歌才清空旧歌词并复位失败计数"
        );
        assert!(
            !body.contains("duration_debouncer"),
            "旧的分散状态已收进门控，poll_lyrics 不应再直接持有 Debouncer"
        );
    }

    /// 退避是**单调**的：计数越大不会突然变回 0（u32::MAX 仍封顶 30 秒）。
    #[test]
    fn backoff_does_not_undo_at_large_counts() {
        assert_eq!(retry_wait(u32::MAX), Duration::from_secs(30));
    }

    // ---- v0.4 滚动锚点（§3.6.6）----

    /// 行首（进度 0）不滚：下界必须夹到 0。
    #[test]
    fn anchor_does_not_scroll_at_line_start() {
        assert_eq!(anchored_scroll(0.0, 200.0, 200.0), 0.0);
        // 进度很小、扫描头还没进到尾区 ⇒ 仍是 0
        assert_eq!(anchored_scroll(0.3, 200.0, 200.0), 0.0, "扫描头未过视口 65% 不该滚");
    }

    /// 偏移 = 扫描头 − 视口×0.65，**乘的是视口不是内容全长**。
    ///
    /// # 这条挡的是真机缺陷「超长滚动没整好」（用户 2026-12-11）
    ///
    /// 场景取真实形状：内容 540 Px（20 字英文行）、视口 332 Px。
    /// 正在唱的字在屏幕上的落点 = `head − scroll`，按规格必须恒等于
    /// `0.65 × 332 = 215.8`，也就是**始终落在视口之内**。
    ///
    /// 旧实现把 0.65 乘在内容全长上，该落点变成恒 `0.65 × 540 = 351`
    /// —— 超出视口 332，正在唱的字永远看不见。
    ///
    /// 证伪：把 `anchored_scroll` 改回 `head − content_len * RATIO`，
    /// 本测试红（落点 351 ≠ 215.8）。
    #[test]
    fn anchor_keeps_the_scan_head_inside_the_viewport() {
        let content = 540.0f32;
        let viewport = 332.0f32;
        let want_on_screen = 0.65 * viewport; // 215.8

        // 扫描头越过尾区起点之后（k ≥ 0.5）才谈得上锚点：旧公式的落点
        // 会一路漂到 351（超出视口 332），而新公式恒在 215.8。
        for k in [0.5f32, 0.6, 0.7, 0.8, 0.9, 1.0] {
            let head = content * k;
            let scroll = anchored_scroll(k, content, viewport);
            let on_screen = head - scroll;
            assert!(
                (on_screen - want_on_screen).abs() < 0.01,
                "进度 {k}：正在唱的字落在屏幕 {on_screen}，应在 {want_on_screen}（视口 {viewport}）内"
            );
            assert!(
                on_screen < viewport,
                "进度 {k}：字落在视口外（{on_screen} ≥ {viewport}）—— 旧缺陷的形状",
            );
        }
    }

    /// 视口与内容等长时，公式退化成「越过 65% 才滚」，与旧口径一致。
    #[test]
    fn anchor_starts_scrolling_past_the_ratio() {
        // 内容 = 视口 = 200，尾区 130。进度 70% ⇒ head=140 ⇒ scroll=10
        let v = anchored_scroll(0.7, 200.0, 200.0);
        assert!((v - 10.0).abs() < 0.01, "70% 时应滚 10，实际 {v}");
        // 进度 100% ⇒ head=200 ⇒ scroll=70
        let v = anchored_scroll(1.0, 200.0, 200.0);
        assert!((v - 70.0).abs() < 0.01, "唱完时应滚 70（=35%），实际 {v}");
    }

    /// 比例越界不 panic、不产出负偏移。
    #[test]
    fn anchor_clamps_bad_fractions() {
        for f in [-1.0, -0.5, 2.0, 100.0, f32::NAN, f32::INFINITY] {
            let v = anchored_scroll(f, 200.0, 150.0);
            assert!(v.is_finite() && v >= 0.0, "比例 {f} 给出了非法偏移 {v}");
        }
    }

    /// 内容长度为 0（空行）时恒 0。
    #[test]
    fn anchor_with_zero_length_is_zero() {
        assert_eq!(anchored_scroll(0.5, 0.0, 332.0), 0.0);
        assert_eq!(anchored_scroll(1.0, 0.0, 332.0), 0.0);
    }

    /// **没有逐字时必须是匀速方案**（v0.3 行为不变）。
    ///
    /// 这条钉的是「有逐字才用锚点」这个分流 —— 若把它写成无条件锚点，
    /// 没有 YRC 的歌会变成「一句唱到 65% 才开始滚」，
    /// 前半句长歌词会一直静止，观感是「歌词卡住了」。
    #[test]
    fn without_karaoke_the_marquee_still_runs() {
        // 10 秒后的匀速偏移必须 > 0（900ms 之后开始动）
        let v = marquee_offset(Duration::from_secs(10), 96);
        assert!(v > 100.0, "匀速方案在 10 秒后应有明显偏移，实际 {v}");
        // 而锚点在进度 0 时是 0 —— 两者的行为确实不同
        assert_eq!(anchored_scroll(0.0, 200.0, 200.0), 0.0);
    }

    /// **竖排擦亮的接线**：`build_lyrics` 给竖排分支传的「未唱色」必须是次要色。
    ///
    /// # 这条为什么必须存在（真机缺陷，用户 2026-12-11「逐字擦亮没整好」）
    ///
    /// 下面两条 `vertical_karaoke_*` 测试**直接调 `push_vertical_mixed`**，
    /// 并且自己传进两个不同的颜色 —— 于是它们只验了函数内部，
    /// 完全覆盖不到调用点。而缺陷恰好就在调用点：
    /// `build_lyrics` 的竖排分支把第 5 个参数（未唱色）传成了
    /// `theme.text_primary`，与 `karaoke` 里的已唱色**同一个值**，
    /// 函数内 `if lit { lit_color } else { color }` 两个分支同色 ⇒
    /// 屏幕上逐字推进毫无变化。
    ///
    /// 真机连拍 10 帧（@0.6 s）的取证：
    /// 圆盘区帧间差异 25792/25728/25872…、频谱区 3760/5680…（渲染活着），
    /// 歌词区却是 `[0, 0, 27056, 0, 0, 0, 0, 0, 0]` —— 只有换行那一帧变。
    ///
    /// 这正是纪律说的「把纯函数抽出来之后，旧测试覆盖不到接线」。
    ///
    /// 证伪：把竖排分支的未唱色改回恒 `theme.text_primary`，本测试红
    /// （6 格全亮，`暗格 == 0`）。
    #[test]
    fn vertical_karaoke_wiring_uses_two_colors() {
        use meowody_lyrics::lrc::{Line, Lyrics, Word};

        // 一行六个字，前 3 个已唱（word_progress = 0.5）。
        let lyrics = Lyrics {
            lines: vec![Line {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
                text: "一二三四五六".to_string(),
                words: Some(vec![
                    Word {
                        start: Duration::ZERO,
                        end: Duration::from_secs(1),
                        text: "一二三".into(),
                    },
                    Word {
                        start: Duration::from_secs(1),
                        end: Duration::from_secs(3),
                        text: "四五六".into(),
                    },
                ]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };

        // 左侧任务栏 ⇒ 竖排，走 push_vertical_mixed 分支。
        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Left,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        assert_ne!(layout.rotation_deg, 0, "前提：左侧任务栏必须是竖排");

        let theme = meowody_render::Theme::DARK;
        let ink = meowody_core::appearance::lyric_ink(theme.dark);
        let lit_c: Rgba8 = ink.lit.into();
        let rest_c: Rgba8 = ink.rest.into();
        let mut scene = Scene::new(48, 480);
        // build_lyrics 内部会减 LYRIC_DELAY(300ms)，所以传 1.3s ⇒ 内部 1.0s ⇒ 进度 0.5。
        build_lyrics(
            &mut scene,
            layout,
            theme,
            96,
            raw_for_lyric_time(1000),
            &bundle,
            true,
            meowody_core::lyric_font_px(96),
            LyricsDisplayOptions::default(),
        );

        let lit = scene.texts.iter().filter(|t| t.color == lit_c).count();
        let dim = scene.texts.iter().filter(|t| t.color == rest_c).count();
        assert_eq!(lit + dim, 6, "六个字都要产出");
        assert_eq!(lit, 3, "已唱的应是 3 格");
        assert_eq!(
            dim, 3,
            "未唱的应是 3 格（若这里是 0，说明未唱色被传成了已唱色 —— 真机缺陷复发）"
        );
        // 已唱与未唱必须不同（白色系下靠 alpha 分档；旧缺陷是同用
        // theme.text_secondary ⇒ 压根同值）。
        assert_ne!(lit_c, rest_c, "已唱/未唱必须不同色");
        assert!(lit_c.a > rest_c.a, "白色系下层级靠 alpha：lit 必须比 rest 实");
        assert!(
            (lit_c.r as i32 - lit_c.g as i32).abs() <= 1 && (lit_c.g as i32 - lit_c.b as i32).abs() <= 1,
            "已唱档出现色相（{lit_c:?}）—— 已裁决回退白色系"
        );
    }

    // ---- 歌词槽尾渐隐（B2'，P1-1）----

    /// **接线测试**：槽尾渐隐必须真的乘进 `TextItem.color.a`。
    ///
    /// # 为什么这条才是关键
    ///
    /// 此前记过两次「字段设了 ≠ 真的生效」的假绿：横排分支零覆盖、
    /// `attrs_for` 丢 weight 后两层测试全绿。渐隐同样有两环：
    /// ① `edge_fade_alpha` 算出正确乘数（`vertical.rs` 的单测钉住）；
    /// ② `push_vertical_mixed_impl` 真的把它乘进颜色。**只测①不测②**，
    /// 把乘数改回常量 1.0 会一条都不红。
    ///
    /// 判据：内容超长 ⇒ 尾部格子的 alpha 必须显著低于首格。
    ///
    /// 证伪：把直立格那行 `c.with_alpha((c.a as f32 * fade)...)` 删掉 ⇒ 本测试红。
    #[test]
    fn lyric_tail_fades_out_where_content_is_clipped() {
        use meowody_lyrics::lrc::{Line, Lyrics};

        // 30 个汉字 × 18 px = 540 px，远超槽长 332 ⇒ 底端一定会被裁。
        let text: String = (0..30).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
        let lyrics = Lyrics {
            lines: vec![Line {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
                text,
                words: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };
        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Left,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        let mut scene = Scene::new(48, 480);
        build_lyrics(
            &mut scene,
            layout,
            meowody_render::Theme::DARK,
            96,
            // 1.3s ⇒ 内部 elapsed 1.0s，入场（150ms）早已结束 ⇒ enter 乘数恒 1，
            // 本测试量到的 alpha 差**只可能来自渐隐**。
            raw_for_lyric_time(1000),
            &bundle,
            true,
            meowody_core::lyric_font_px(96),
            LyricsDisplayOptions::default(),
        );

        let cur = layout.lyrics_cur;
        let mut items: Vec<&meowody_render::TextItem> = scene
            .texts
            .iter()
            .filter(|i| i.rect.x >= cur.x && i.rect.x < cur.right())
            .collect();
        items.sort_by_key(|i| i.rect.y);
        assert!(items.len() >= 5, "当前行该画出多个字，实际 {}", items.len());

        let head = items.first().unwrap();
        let tail = items.last().unwrap();
        assert!(
            head.rect.y < cur.bottom() && tail.rect.y >= cur.bottom() - 24,
            "前提：尾格必须落在渐隐带内（head y={} tail y={} 槽底 {}）",
            head.rect.y,
            tail.rect.y,
            cur.bottom()
        );
        assert!(
            tail.color.a < head.color.a,
            "尾部格子的 alpha 必须被渐隐压低：head={} tail={}（相等 ⇒ 渐隐没接线）",
            head.color.a,
            tail.color.a
        );
        // 首格在带外，必须**一点都没被渐隐淡掉**：否则渐隐会污染整行。
        // 这一行只有 LRC 行级时间 ⇒ 不做逐字擦亮，整行用 plain 墨色（230）；
        // 渐隐只应压低尾格，不能动带外的首格。
        assert_eq!(
            head.color.a,
            meowody_core::appearance::lyric_ink(true).plain.a,
            "首格在渐隐带之外，alpha 必须保持原值（渐隐不许影响整行）"
        );
    }

    /// **回归测试**：内容装得下时（常态 90%+ 的帧）一个字都不许变淡。
    ///
    /// 实测 2096 帧里歌词墨迹底端 p50 = y339，离槽底 141 px ——
    /// 常态帧根本碰不到渐隐带。若这条红了，说明渐隐被错误地作用到整行。
    #[test]
    fn short_lyric_line_is_not_faded_at_all() {
        use meowody_lyrics::lrc::{Line, Lyrics};

        let lyrics = Lyrics {
            lines: vec![Line {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
                text: "一二三四五".to_string(),
                words: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };
        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Left,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        let mut scene = Scene::new(48, 480);
        build_lyrics(
            &mut scene,
            layout,
            meowody_render::Theme::DARK,
            96,
            raw_for_lyric_time(1000),
            &bundle,
            true,
            meowody_core::lyric_font_px(96),
            LyricsDisplayOptions::default(),
        );

        let cur = layout.lyrics_cur;
        let items: Vec<&meowody_render::TextItem> = scene
            .texts
            .iter()
            .filter(|i| i.rect.x >= cur.x && i.rect.x < cur.right())
            .collect();
        assert!(!items.is_empty());
        // 无逐字表（只有 LRC）⇒ 不猜逐字进度、不擦亮：整行同一 plain 墨色。
        // 短行不滚动、不碰渐隐带：每格都必须严格保持 plain 的 alpha。
        let ink = meowody_core::appearance::lyric_ink(true);
        for item in items.iter() {
            assert_eq!(
                item.color.a, ink.plain.a,
                "「{}」(y={}) 在渐隐带外，alpha 必须保持 {}，实际 {}",
                item.text, item.rect.y, ink.plain.a, item.color.a
            );
        }
    }

    /// 带宽传 0 必须等于「完全关闭」——壳路径（下一行）就是靠这个。
    #[test]
    fn zero_fade_band_keeps_every_cell_at_full_alpha() {
        let mut scene = Scene::new(48, 480);
        let slot = Rect::from_xywh(5, 148, 18, 332);
        let base = Rgba8::rgba(255, 255, 255, 230);
        push_vertical_mixed_impl(
            &mut scene,
            "一二三四五六七八九十一二三四五六七八九十一二三四五",
            slot,
            18.0,
            base,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
            false,
            0.0,
        );
        assert!(!scene.texts.is_empty(), "前提：必须画出字");
        for item in &scene.texts {
            assert_eq!(item.color.a, 230, "band=0 时不许有任何淡化");
        }
    }

    /// **接线测试**：旋转段（英文整段躺下）必须把渐隐交给 `Scene`，
    /// 由旋转层片元着色器逐像素做（B2'）。
    ///
    /// # 为什么需要这条
    ///
    /// 一个 `TextItem` 只有单个 `color.a`，整段一个 item 时「段尾淡出」
    /// 物理上做不到 —— 上一版在这里算 `edge_fade_alpha(r.y, slot.bottom(), …)`
    /// 恒得 1.0（`clip_to_slot` 把 `r.y` 夹在槽顶），**一条测试都不红**却
    /// 真机不生效。渐隐有两环：① 算出乘数（旧路径）；② 真的传进渲染。
    /// 现在①被 GPU 像素测试钉住，这条钉住②：`push_vertical_mixed_impl`
    /// 在旋转段 + `edge_fade_px > 0` 时**必须**设置 `scene.rot_edge_fade_px`
    /// 与 `rot_edge_fade_cross`；`edge_fade_px == 0` 时**不许**设（下一行
    /// 走壳路径，会把已设的值误清零 —— 顺序是先当前行、后下一行）。
    ///
    /// 证伪：把 `if edge_fade_px > 0.0 { scene.rot_edge_fade_px = … }` 整块删掉
    /// ⇒ 本测试红。
    #[test]
    fn rotated_run_sets_scene_edge_fade() {
        let mut scene = Scene::new(48, 480);
        // 左侧任务栏 ⇒ 竖排；当前行在右侧（cross 较大一侧）。
        let slot = Rect::from_xywh(25, 148, 18, 332);
        let base = Rgba8::rgba(255, 255, 255, 230);

        // ① 有带宽：旋转段必须设置 scene 字段。
        push_vertical_mixed_impl(
            &mut scene,
            "Hello World",
            slot,
            18.0,
            base,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
            true,
            24.0,
        );
        assert!(!scene.texts.is_empty(), "前提：英文段必须走旋转层（非空 item）");
        assert_eq!(scene.rot_edge_fade_px, 24.0, "旋转段 + 带宽>0 时必须把带宽设进 Scene");
        assert_eq!(
            scene.rot_edge_fade_cross,
            Some((slot.x, slot.x + slot.w)),
            "交叉轴区间必须是当前行槽的 x 范围（否则会把下一行一起淡掉）"
        );

        // ② 带宽=0（下一行壳路径）：**不许**改动已设的值。
        let mut scene2 = Scene::new(48, 480);
        scene2.rot_edge_fade_px = 24.0;
        scene2.rot_edge_fade_cross = Some((25, 43));
        push_vertical_mixed_impl(
            &mut scene2,
            "Hello",
            slot,
            18.0,
            base,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
            true,
            0.0,
        );
        assert_eq!(
            scene2.rot_edge_fade_px, 24.0,
            "band=0 时不许把已设的渐隐清零（下一行会误清当前行的值）"
        );
    }

    /// 竖排分支的注释写着「现在由 `build_lyrics_vertical_keeps_secondary_line` 钉住」，
    /// 但那条测试**从来不存在**（全仓库只有那句注释提过它）—— 也就是说这条回归
    /// （第一版在竖排分支末尾写了 `return`，翻译行整块消失）**没有任何测试在守**。
    /// 而 `secondary_line_*` 那几条都是直接调 `push_vertical_mixed` 并自己传文本，
    /// 覆盖不到 `build_lyrics` 这个调用点。
    ///
    /// 证伪：在竖排分支末尾加一句 `return`，本测试红（第二行三格消失）。
    #[test]
    fn build_lyrics_vertical_keeps_secondary_line() {
        use meowody_lyrics::lrc::{Line, Lyrics};

        let line = |start: Duration, end: Duration, text: &str| Line {
            start,
            end,
            text: text.to_string(),
            words: None,
            ..Default::default()
        };
        let lyrics = Lyrics {
            lines: vec![
                line(Duration::ZERO, Duration::from_secs(3), "一二三"),
                line(Duration::from_secs(3), Duration::from_secs(6), "四五六"),
            ],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };

        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Left,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        assert_ne!(layout.rotation_deg, 0, "前提：左侧任务栏必须是竖排");

        let theme = meowody_render::Theme::DARK;
        let mut scene = Scene::new(48, 480);
        // 1.3s − LYRIC_DELAY(300ms) = 1.0s ⇒ 当前行是第 0 行，第二行是第 1 行。
        build_lyrics(
            &mut scene,
            layout,
            theme,
            96,
            raw_for_lyric_time(1000),
            &bundle,
            true,
            meowody_core::lyric_font_px(96),
            LyricsDisplayOptions::default(),
        );

        let next = layout.lyrics_next;
        for ch in ["四", "五", "六"] {
            let item = scene.texts.iter().find(|t| t.text == ch).unwrap_or_else(|| {
                panic!(
                    "第二行必须画出来：缺「{ch}」，实际只有 {:?}",
                    scene.texts.iter().map(|t| t.text.as_str()).collect::<Vec<_>>()
                )
            });
            assert!(
                item.rect.x >= next.x && item.rect.x < next.right(),
                "第二行的「{ch}」必须落在 lyrics_next 槽内（x {}..{}），实际 x={}",
                next.x,
                next.right(),
                item.rect.x
            );
        }
    }

    /// **字重接线（P0-C）**：当前行加粗、下一行不加粗。
    ///
    /// # 这条挡的是什么
    ///
    /// `with_emphasis()` 只是给 `TextItem` 设个字段，**字段设了不等于画出来**：
    /// 真正生效在 `text.rs` 的 `attrs_for(text, item.weight)`。若哪天有人
    /// 在 `attrs_for` 里把 weight 参数丢回 `Weight::NORMAL`（比如为了修某个
    /// 字形问题），所有行会一起失去字重差，而**画面不会崩**——只是层级变平。
    /// 那种退化只有这条测试能抓。
    ///
    /// 同时钉住「只有当前行粗」：两行都粗等于没有层级，那和回退白色前
    /// 「三档同色」是同一类错误。
    ///
    /// 证伪：把 `_impl` 调用里的 `true` 改成 `false`，当前行断言红；
    /// 把 `with_emphasis` 改成 `with_emphasis` 之外的恒真，下一行断言红。
    #[test]
    fn current_line_is_emphasized_next_line_is_not() {
        use meowody_lyrics::lrc::{Line, Lyrics};

        let line = |start: Duration, end: Duration, text: &str| Line {
            start,
            end,
            text: text.to_string(),
            words: None,
            ..Default::default()
        };
        let lyrics = Lyrics {
            lines: vec![
                line(Duration::ZERO, Duration::from_secs(3), "一二三"),
                line(Duration::from_secs(3), Duration::from_secs(6), "四五六"),
            ],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };

        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Left,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        assert_ne!(layout.rotation_deg, 0, "前提：左侧任务栏必须是竖排");

        let mut scene = Scene::new(48, 480);
        build_lyrics(
            &mut scene,
            layout,
            meowody_render::Theme::DARK,
            96,
            raw_for_lyric_time(1000),
            &bundle,
            true,
            meowody_core::lyric_font_px(96),
            LyricsDisplayOptions::default(),
        );

        let cur = layout.lyrics_cur;
        let next = layout.lyrics_next;
        // 本测试只关心「同一行内所有字的字重一致」，所以按槽归类而不是按字。
        let mut cur_items = Vec::new();
        let mut next_items = Vec::new();
        for item in &scene.texts {
            if item.rect.x >= cur.x && item.rect.x < cur.right() {
                cur_items.push(item);
            } else if item.rect.x >= next.x && item.rect.x < next.right() {
                next_items.push(item);
            }
        }
        assert!(!cur_items.is_empty(), "当前行必须画出字");
        assert!(!next_items.is_empty(), "下一行必须画出字");

        for item in &cur_items {
            assert!(item.is_emphasized(), "当前行的「{}」必须是粗体", item.text);
        }
        for item in &next_items {
            assert!(
                !item.is_emphasized(),
                "下一行的「{}」必须保持常规字重（两行都粗就没有层级了）",
                item.text
            );
        }
    }

    /// **字重接线的横排分支**（P0-C）。
    ///
    /// # 为什么单独的竖排测试不够
    ///
    /// 证伪时抓到的真缺口：把横排分支的 `.with_emphasis()` 删掉，
    /// **一条测试都不红** —— 上面那条只走竖排（`TaskbarEdge::Left`）。
    /// 横排（底部/顶部任务栏）是默认形态，却没被覆盖，等于这个功能
    /// 在一半的场合没有守卫。
    ///
    /// 证伪：删掉横排分支的 `.with_emphasis()`，本测试红。
    #[test]
    fn current_line_is_emphasized_horizontal() {
        use meowody_lyrics::lrc::{Line, Lyrics};

        let line = |start: Duration, end: Duration, text: &str| Line {
            start,
            end,
            text: text.to_string(),
            words: None,
            ..Default::default()
        };
        let lyrics = Lyrics {
            lines: vec![
                line(Duration::ZERO, Duration::from_secs(3), "一二三"),
                line(Duration::from_secs(3), Duration::from_secs(6), "四五六"),
            ],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };

        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Bottom,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        assert_eq!(layout.rotation_deg, 0, "前提：底部任务栏是横排");

        let mut scene = Scene::new(480, 48);
        build_lyrics(
            &mut scene,
            layout,
            meowody_render::Theme::DARK,
            96,
            raw_for_lyric_time(1000),
            &bundle,
            true,
            meowody_core::lyric_font_px(96),
            LyricsDisplayOptions::default(),
        );

        // 按**文字内容**归类而不是按槽：横排下当前行与下一行是两个 y 高度，
        // 但槽的 x 范围会重叠（`lyrics_next` 在 `lyrics_cur` 的 x 区间内），
        // 用 x 过滤会把两行混在一起 —— 第一次写就是这样，测试误报「四五六」。
        // 横排是**整句一个 TextItem**（竖排才是一字一格），所以按整串匹配。
        let cur_items: Vec<_> = scene.texts.iter().filter(|t| t.text == "一二三").collect();
        let next_items: Vec<_> = scene.texts.iter().filter(|t| t.text == "四五六").collect();
        assert!(!cur_items.is_empty(), "横排当前行必须画出字");
        assert!(!next_items.is_empty(), "横排下一行必须画出字");
        for item in &cur_items {
            assert!(item.is_emphasized(), "横排当前行的「{}」必须是粗体", item.text);
        }
        for item in &next_items {
            assert!(!item.is_emphasized(), "横排下一行的「{}」必须保持常规字重", item.text);
        }
    }

    /// **锚点路径的接线**：有逐字 + 内容超长时，`build_lyrics` 必须把
    /// `anchored_scroll` 的结果真的交给 `push_vertical_mixed` —— 同一个字随进度上移。
    ///
    /// # 这条为什么必须存在
    ///
    /// 真机只验过 **marquee**（无 YRC）路径的滚动像素；有 YRC 的**锚点**路径本轮
    /// 没抓到「超长行 + YRC」的歌（队列里 10 首都没有），屏幕级证据缺失。两条路径
    /// 进的是**同一个** `push_vertical_mixed`，所以真正没被钉住的是**接线**：
    /// `build_lyrics` 有没有把 `anchored_scroll(...)` 的值传下去、传的是不是这个值。
    ///
    /// 判据：同一行、两个进度（k = 0.5 与 0.7），同一个字在屏幕上的 y 必须减少
    /// 约等于两次 scroll 之差（540×0.7−215.8）−（540×0.5−215.8）= 108 px。
    ///
    /// 证伪：把竖排分支的 `scroll_px` 实参改成 `0.0`，本测试红（两次 y 相同）。
    #[test]
    fn build_lyrics_vertical_anchor_scroll_shifts_the_line() {
        use meowody_lyrics::lrc::{Line, Lyrics, Word};

        // 30 个汉字 × 18 px = 540 px 内容 > 332 px 视口 ⇒ 一定会滚。
        let text: String = (0..30).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
        let word = |start: u64, end: u64| Word {
            start: Duration::from_secs(start),
            end: Duration::from_secs(end),
            text: "0123456789".into(),
        };
        let lyrics = Lyrics {
            lines: vec![Line {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
                text: text.clone(),
                words: Some(vec![word(0, 1), word(1, 2), word(2, 3)]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };

        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Left,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        assert_ne!(layout.rotation_deg, 0, "前提：左侧任务栏必须是竖排");

        let render = |at_ms: u64| {
            let mut scene = Scene::new(48, 480);
            build_lyrics(
                &mut scene,
                layout,
                meowody_render::Theme::DARK,
                96,
                raw_for_lyric_time(at_ms),
                &bundle,
                true,
                meowody_core::lyric_font_px(96),
                LyricsDisplayOptions::default(),
            );
            scene
        };
        // build_lyrics 内部减 LYRIC_DELAY(300ms)：传 1.8s ⇒ 内部 1.5s ⇒ k = 0.5；
        // 传 2.4s ⇒ 内部 2.1s ⇒ k = 0.7（word_progress 按字数加权）。
        let s1 = render(1500);
        let s2 = render(2100);

        // 期望值必须过一遍 `push_vertical_mixed` 的夹取，否则会拿「原始 scroll」
        // 去比「夹取后 scroll」。
        //
        // 这个坑是 B1' 改出来的：视口 332 → 334（歌词槽顶到了频谱下沿），
        // `max_scroll = content_len − slot.h` 从 208 掉到 206，两次请求都被夹到
        // 206，真实位移变成 91 而不是 108。夹取变小**是对的**——视口变大，
        // 能滚的距离本就该变小。原来的期望值只调用 `anchored_scroll`，
        // 没经过夹取，于是对着一个正确行为报红。
        // P1-3：字号常量化，避免夹具字号与生产字号脱钩（18 → 19 后容差仅 ±3，
        // 写死会把位移期望算成 108 而实际 114）。
        let content_len = vertical_content_len(&text, meowody_core::lyric_font_px(96).0 as f32, 96);
        let viewport = layout.lyrics_cur.h as f32;
        let max_scroll = (content_len - viewport).max(0.0);
        let expect1 = anchored_scroll(0.5, content_len, viewport).clamp(0.0, max_scroll);
        let expect2 = anchored_scroll(0.7, content_len, viewport).clamp(0.0, max_scroll);
        assert!(
            expect1 > 1.0 && expect2 > expect1,
            "前提：两次都必须真的滚（{expect1} → {expect2}，max_scroll {max_scroll}）"
        );

        // # 只用**两帧都没被槽裁过**的字量位移
        //
        // `clip_to_slot` 把每格矩形与槽求交（`meowody_render::vertical::clip_to_slot`），
        // 字滚出槽顶后 `rect.y` 会被夹在槽顶 —— 这时 `rect.y` 不再是它的真实位置，
        // 拿它算位移会把「滚了 108」量成「滚了 91」。
        //
        // B1' 前槽顶 148、内容恰好没滚过界；B1' 后槽顶 146、两帧都有字被夹，
        // 这条测试才开始红。**红的是测量方法，不是实现**。
        //
        // 判据：取两帧**都完整落在槽内**（`rect.y > slot.y` 且 `rect.y + rect.h <= slot 底`）
        // 且文本相同的那一格，它的位移才是真实滚动位移。
        let slot_top = layout.lyrics_cur.y;
        let slot_bottom = layout.lyrics_cur.y + layout.lyrics_cur.h;
        let intact = |s: &Scene| -> std::collections::HashMap<String, i32> {
            s.texts
                .iter()
                .filter(|t| t.rect.y > slot_top && t.rect.y + t.rect.h <= slot_bottom)
                .map(|t| (t.text.clone(), t.rect.y))
                .collect()
        };
        let m1 = intact(&s1);
        let m2 = intact(&s2);
        let mut best: Option<(String, i32, i32)> = None;
        for (txt, &y1) in &m1 {
            if let Some(&y2) = m2.get(txt) {
                // 取最靠上的完整格，滚出范围的风险最小
                if best.as_ref().is_none_or(|b| y1 < b.1) {
                    best = Some((txt.clone(), y1, y2));
                }
            }
        }
        let (ch, y1, y2) = best.expect("两帧应有共同且完整落在槽内的字");
        let delta = (y1 - y2) as f32;
        assert!(
            (delta - (expect2 - expect1)).abs() <= 3.0,
            "「{ch}」应上移约 {:.1} px（scroll {expect1} → {expect2}），实际上移 {delta} px（y {y1} → {y2}）",
            expect2 - expect1
        );
    }

    // ---- hover 反馈：只保留封面的轻微提亮，频谱与其余区域一律无反馈 ----

    /// **悬停反馈接线锁**：封面走贴图提亮（不叠底板、不画内框线），
    /// 频谱 / 歌词 / 背景悬停不产生任何额外图元；生产代码不得残留旧底板或内框线。
    #[test]
    fn hover_feedback_only_brightens_cover_and_spectrum_does_nothing() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        assert!(
            prod.contains("scene.push_image_boost_f32(") && prod.contains("cover_hover_boost(hover_progress)"),
            "封面悬停必须走贴图轻微提亮"
        );
        for gone in [
            "push_cover_hover_sheen",
            "push_hover_plate",
            "hover_feedback",
            "hover_plate_rect",
            "HoverFeedback",
            "HoverPalette",
        ] {
            assert!(
                !prod.contains(gone),
                "旧悬停反馈残留（{gone}）—— 频谱/背景悬停必须无任何反馈"
            );
        }
        // 封面 hover 只由封面命中驱动；频谱命中不触发任何 hover 进度。
        assert_eq!(cover_hover_target(Some(HitTarget::Cover)), 1.0);
        for target in [
            Some(HitTarget::Spectrum),
            Some(HitTarget::LyricsCurrent),
            Some(HitTarget::LyricsNext),
            Some(HitTarget::Background),
            Some(HitTarget::Outside),
            None,
        ] {
            assert_eq!(cover_hover_target(target), 0.0, "{target:?} 不应触发封面提亮");
        }
    }

    /// **羽化必须真的产生中间色**，而不是整字跳变（UI 美化：逐字动画）。
    ///
    /// # 场景
    ///
    /// 六个字、进度 0.45 ⇒ `exact = 2.7`，即前 2 个字全亮、
    /// **第 3 个字（下标 2）正唱到 70%**、后 3 个未亮。
    ///
    /// 旧实现只有 `ceil` 的整字边界（前 3 个全亮），屏幕上是一排「要么全亮要么全暗」
    /// 的字在 20 Hz 下啪啪跳 —— 用户说的「没动画」有一半是这个。
    ///
    /// # 为什么只验直立格
    ///
    /// 竖排直立格的颜色走**每帧 `default_color`**（`layout_vertical` 用 `set_text`
    /// 且 `attrs_for` 不设颜色），所以羽化零成本。旋转段的颜色烘在排版缓存里
    /// （`set_rich_text` 写 `glyph.color`），要羽化就得把逐帧变化的混色塞进
    /// `LayoutKey` ⇒ 每帧重排 —— 在 AC-NF1.1 已经不达标的情况下不做。
    /// 英文段因此仍是整字步进，这是**有意的取舍**，见 `push_vertical_mixed` 的注释。
    ///
    /// 证伪：把 `feathered` 恒置为 `None` ⇒ 第 3 格变回 lit 色 ⇒ 红。
    #[test]
    fn feather_paints_a_partial_color_on_the_singing_cell() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let rest = Rgba8::rgba(255, 255, 255, 180);
        let lit = Rgba8::rgba(245, 213, 222, 255);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "一二三四五六",
            slot,
            18.0,
            rest,
            96,
            0.0,
            Some((0.45, lit)),
            false,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 6, "前提：六个格");
        // 前 2 格全亮
        assert_eq!(scene.texts[0].color, lit, "第 1 格应全亮");
        assert_eq!(scene.texts[1].color, lit, "第 2 格应全亮");
        // 第 3 格必须是**中间色**：既不等于 lit 也不等于 rest
        let mid = scene.texts[2].color;
        assert_ne!(mid, lit, "第 3 格还是全亮 ⇒ 羽化没生效（回到整字跳变）");
        assert_ne!(mid, rest, "第 3 格还是全暗 ⇒ 羽化算错了方向");
        // 逐通道严格落在两端之间（开区间）。
        //
        // # 为什么这里的 lit 是粉色而不是生产用的白
        //
        // 本测试要验的是「混色逻辑对**四个通道都**插值」。生产配色在
        // 2026-12-12 回退白色后 lit 与 rest 的 RGB 相同（都是白），
        // 只有 alpha 通道可测 —— 那样一旦有人写成「只插 alpha、RGB 取 lit」
        // 或「只插 RGB、alpha 不动」，测试都发现不了。
        // 所以这里**故意用一支 RGB 与 alpha 都不同的合成夹具**，
        // 把四通道全部钉住。生产配色「不得出现色相」由
        // `ink_has_luminance_ladder_and_is_neutral`（core）与
        // `vertical_karaoke_wiring_uses_two_colors`（app）负责钉。
        //
        // 历史注记：淡粉时期 R 通道方向与直觉相反（粉 R=245 < 白 R=255），
        // 第一版断言写反把正确实现判成失败 —— 故这里用 min/max 取区间，
        // 不写死方向。
        for (ch, a, b, m) in [
            ("r", lit.r, rest.r, mid.r),
            ("g", lit.g, rest.g, mid.g),
            ("b", lit.b, rest.b, mid.b),
            ("a", lit.a, rest.a, mid.a),
        ] {
            let (lo, hi) = (a.min(b), a.max(b));
            assert!(
                m > lo && m < hi,
                "第 3 格 {ch}={m} 应严格落在 {lo}..{hi} 之间（羽化必须插值该通道）"
            );
        }
        // 后 3 格未亮
        for (i, t) in scene.texts.iter().enumerate().skip(3) {
            assert_eq!(t.color, rest, "第 {} 格不该被点亮", i + 1);
        }
    }

    /// 羽化必须**随进度单调推进**：同一格在 f 变大时应该更接近 lit。
    ///
    /// 这条钉的是「擦过去」的连续性 —— 旧实现只有整字边界，f 在一个字内变化时
    /// 画面完全不动（真机取证：同一行内已唱像素恒定）。
    ///
    /// 证伪：把 `progress` 写死成 0.5 ⇒ 红（三个进度颜色相同）。
    #[test]
    fn feather_progress_is_monotonic_within_one_cell() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let rest = Rgba8::rgba(255, 255, 255, 180);
        let lit = Rgba8::rgba(245, 213, 222, 255);
        let cell2_alpha = |f: f32| -> u8 {
            let mut s = Scene::new(48, 480);
            push_vertical_mixed(
                &mut s,
                "一二三四五六",
                slot,
                18.0,
                rest,
                96,
                0.0,
                Some((f, lit)),
                false,
                ENTER_OFF,
            );
            s.texts[1].color.a
        };
        // f=0.25 ⇒ exact=1.5，第 2 格（下标 1）正唱到 50%
        let a_lo = cell2_alpha(0.21);
        let a_mid = cell2_alpha(0.25);
        let a_hi = cell2_alpha(0.29);
        assert!(
            a_lo < a_mid && a_mid < a_hi,
            "同一格的 alpha 没随进度递增：{a_lo} / {a_mid} / {a_hi}"
        );
    }

    /// 卡在整字边界（progress=0）时**不该有中间色**，否则起点会残留半亮字。
    ///
    /// 对应 AF 的 `min(feather, progress, 100%−progress)` 边界收窄。
    ///
    /// # 证伪（两次失败才找对，教训记在这）
    ///
    /// 1. 删掉 `progress <= 0.0` 早退 ⇒ **不红**。因为该处 `mix(lit, rest, 1.0)`
    ///    精确等于 rest，guard 是纯优化、不改变行为，删了测不出来。
    /// 2. 只把返回的 `progress` 换成常量 1.0 ⇒ **不红**。因为早退判据读的是
    ///    **改之前**的值（=0），函数照样返回 `None`，patch 是空操作。
    /// 3. 改 `let progress = exact - full as f32;` 为恒 1.0 ⇒ **红**
    ///    （「第 4 格应全暗」）。这才是真正破坏「边界处不许有半亮格」这条行为。
    #[test]
    fn no_feather_at_exact_char_boundary() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let rest = Rgba8::rgba(255, 255, 255, 180);
        let lit = Rgba8::rgba(245, 213, 222, 255);
        let mut scene = Scene::new(48, 480);
        // f = 0.5、六个字 ⇒ exact = 3.0，正好卡在边界：前 3 个全亮、无半亮字
        push_vertical_mixed(
            &mut scene,
            "一二三四五六",
            slot,
            18.0,
            rest,
            96,
            0.0,
            Some((0.5, lit)),
            false,
            ENTER_OFF,
        );
        for (i, t) in scene.texts.iter().enumerate() {
            let want = if i < 3 { lit } else { rest };
            assert_eq!(
                t.color,
                want,
                "第 {} 格应{}（exact=3.0 正好卡边界，不该有中间色）",
                i + 1,
                if i < 3 { "全亮" } else { "全暗" }
            );
        }
    }

    /// `feather_cursor` 的边界与非法输入（NaN / 越界 / 空文本）。
    #[test]
    fn feather_cursor_edge_cases() {
        assert_eq!(feather_cursor(0, 0.5), None, "空文本");
        assert_eq!(feather_cursor(6, 0.0), None, "一个字都没开始唱");
        assert_eq!(feather_cursor(6, 0.5), None, "exact=3.0 正好卡边界");
        assert_eq!(feather_cursor(6, 1.0), None, "整行唱完，最后一字直接全亮");
        // 越界与 NaN 必须夹住，不能 panic、不能返回越界下标
        for f in [-1.0, -0.5, 2.0, 100.0, f32::NAN, f32::INFINITY] {
            if let Some((idx, p)) = feather_cursor(6, f) {
                assert!(idx < 6, "比例 {f} 给出越界下标 {idx}");
                assert!(p > 0.0 && p <= 1.0, "比例 {f} 给出非法进度 {p}");
            }
        }
        let (idx, p) = feather_cursor(6, 0.45).expect("exact=2.7 应有羽化格");
        assert_eq!(idx, 2, "下标应是第 3 个字");
        assert!((p - 0.7).abs() < 0.01, "进度应≈0.7，实际 {p}");
    }

    /// **逐字级联入场**：换行后前几帧各格 alpha 必须不同（阶梯状浮现）。
    ///
    /// # 这条钉的是什么
    ///
    /// 入场是「第 i 格延迟 `i × stagger` 开始淡入」。若实现退化成整行一起淡，
    /// 所有格 alpha 相同 —— 观感上就是「整列啪一下出现」，等于没做动画。
    ///
    /// 证伪：把 `enter_progress` 的 `stagger` 算成 0（即所有格同时开始）⇒ 红。
    #[test]
    fn entrance_staggers_cells_in_order() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let rest = Rgba8::rgba(255, 255, 255, 180);
        let mut scene = Scene::new(48, 480);
        // elapsed = 50ms：第一格已淡了一半，后面的格还没轮到
        push_vertical_mixed(&mut scene, "一二三四五六", slot, 18.0, rest, 96, 0.0, None, false, 50.0);
        assert_eq!(scene.texts.len(), 6);
        let alphas: Vec<u8> = scene.texts.iter().map(|t| t.color.a).collect();
        // 必须单调不增（前面的格更亮）
        for w in alphas.windows(2) {
            assert!(w[0] >= w[1], "入场 alpha 序列必须单调不增：{alphas:?}");
        }
        // 且**不能全相等**（全相等 = 整行一起淡 = 没做级联）
        assert!(
            alphas.first() != alphas.last(),
            "所有格 alpha 相同（{alphas:?}）⇒ 级联退化成整行淡入"
        );
        // 第一格应已淡入一部分，但还没满
        assert!(alphas[0] > 0 && alphas[0] < 180, "第一格 alpha={}", alphas[0]);
        // 最后一格应还没开始
        assert_eq!(alphas[5], 0, "最后一格不该在 50ms 时就出现");
    }

    /// 入场必须**在 ENTER_MS 内收敛到满 alpha**，不能拖尾或永久半透明。
    ///
    /// 证伪：把 `ENTER_MS` 当成 0（stagger 除零 / 立即结束）⇒ 红。
    #[test]
    fn entrance_completes_within_budget() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let rest = Rgba8::rgba(255, 255, 255, 180);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "一二三四五六",
            slot,
            18.0,
            rest,
            96,
            0.0,
            None,
            false,
            ENTER_MS + 1.0,
        );
        for (i, t) in scene.texts.iter().enumerate() {
            assert_eq!(
                t.color, rest,
                "第 {i} 格在入场结束后应恢复原色，实际 alpha={}",
                t.color.a
            );
        }
    }

    /// `ENTER_OFF` 必须**完全关掉**入场（下一行走这条路，用户裁决不许动）。
    ///
    /// 证伪：把 `ENTER_OFF` 改成 `0.0` ⇒ 红（所有格 alpha 变 0，下一行整行消失）。
    #[test]
    fn enter_off_disables_entrance_entirely() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let rest = Rgba8::rgba(255, 255, 255, 180);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(&mut scene, "一二三", slot, 18.0, rest, 96, 0.0, None, true, ENTER_OFF);
        for (i, t) in scene.texts.iter().enumerate() {
            assert_eq!(t.color, rest, "ENTER_OFF 下第 {i} 格不该被入场影响");
        }
    }

    /// 入场只乘 alpha、**不许改 RGB**（否则淡入期间色相会随透明度漂移）。
    #[test]
    fn entrance_only_touches_alpha() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let rest = Rgba8::rgba(255, 255, 255, 180);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(&mut scene, "一二三四五六", slot, 18.0, rest, 96, 0.0, None, false, 50.0);
        for t in &scene.texts {
            assert_eq!((t.color.r, t.color.g, t.color.b), (255, 255, 255), "RGB 被入场改了");
        }
    }

    /// **暂停时不许播入场**（否则歌词会永久冻在半透明）。
    ///
    /// # 这条挡的是我自己引入的一个缺陷
    ///
    /// 入场的进度来自 `elapsed_in_line`，而它来自**播放位置**。用户 seek 到某行
    /// 开头后立刻暂停，`timeline.position` 就冻结不动 ⇒ `elapsed_in_line` 永远
    /// 停在 0~150ms 之间 ⇒ 那一行歌词**再也不会淡满**；最坏情况整行 alpha≈0，
    /// 屏幕上歌词直接消失且永不恢复。
    ///
    /// 修法：`playing == false` 时入场实参传 `ENTER_OFF`（直接关掉）。
    /// 暂停态本来就该静止，这也与 AC 的「暂停保持画面」口径一致。
    ///
    /// 证伪：把 `if playing { … } else { ENTER_OFF }` 改成无条件走 elapsed 那条
    /// ⇒ 暂停时第一格 alpha 远小于满值 ⇒ 红。
    #[test]
    fn paused_never_leaves_lyrics_half_faded() {
        use meowody_lyrics::lrc::{Line, Lyrics, Word};
        // 行从 52ms 开始：查表提前量 52ms 使 raw=0 时刚好到行首（elapsed=0），
        // 保留「暂停冻结在行首」的原始场景，不给擦亮任何假进度。
        let line_start = LYRIC_LOOKUP_LEAD;
        let lyrics = Lyrics {
            lines: vec![Line {
                start: line_start,
                end: line_start + Duration::from_secs(4),
                text: "一二三四五六".to_string(),
                words: Some(
                    (0..6)
                        .map(|i| Word {
                            start: line_start + Duration::from_secs(i),
                            end: line_start + Duration::from_secs(i + 1),
                            text: "一".into(),
                        })
                        .collect(),
                ),
                ..Default::default()
            }],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };
        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Left,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        let theme = meowody_render::Theme::DARK;
        let ink = meowody_core::appearance::lyric_ink(theme.dark);
        let rest_c: Rgba8 = ink.rest.into();

        // 关键场景：at = 行开头（elapsed≈0），此时若播入场，所有格 alpha 都接近 0。
        let render = |playing: bool| {
            let mut scene = Scene::new(48, 480);
            build_lyrics(
                &mut scene,
                layout,
                theme,
                96,
                raw_for_lyric_time(0),
                &bundle,
                playing,
                meowody_core::lyric_font_px(96),
                LyricsDisplayOptions::default(),
            );
            scene
        };
        let playing = render(true);
        let paused = render(false);

        assert!(
            !playing.texts.is_empty() && !paused.texts.is_empty(),
            "前提：两边都要有字"
        );
        // 暂停：必须**满 alpha**（等于 rest 色），不许有任何格子被入场压暗
        for (i, t) in paused.texts.iter().enumerate() {
            assert_eq!(
                t.color, rest_c,
                "暂停时第 {i} 格 alpha={} 被入场压低了（应恒为 rest 档 {}）—— 会永久冻在半透明",
                t.color.a, rest_c.a
            );
        }
        // 播放：行开头应确实在淡入（证明入场本身是生效的，不是被无条件关掉）
        let first_cell_a = playing.texts[0].color.a;
        assert!(
            first_cell_a < rest_c.a,
            "播放中行开头的第 1 格 alpha={first_cell_a} 没被入场压低 ⇒ 入场根本没生效"
        );
    }

    /// 回归：前奏期间预显示的首句不能被入场动画压成透明。
    ///
    /// 根因：`at < 首句.start` 时，`elapsed_in_line = at.saturating_sub(start)` 恒为 0；
    /// 竖排入场拿它算 alpha，于是首句在整段前奏都是 `alpha=0`，只剩下一行可见，
    /// 听感就是「第一句要到开唱时才蹦出来」。前奏里应改用从歌曲开头起算的时间。
    ///
    /// 证伪：把入场进度改回 `elapsed_in_line` ⇒ 本测试当前槽首句的 alpha=0 ⇒ 红。
    #[test]
    fn intro_preview_first_line_is_visible_not_faded_to_zero() {
        use meowody_lyrics::lrc::{Line, Lyrics};

        let lyrics = Lyrics {
            lines: vec![
                Line {
                    start: Duration::from_secs(4),
                    end: Duration::from_millis(19_860),
                    text: String::new(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: Duration::from_millis(19_860),
                    end: Duration::from_millis(24_540),
                    text: "我走在荒凉的沙漠".to_string(),
                    words: None,
                    ..Default::default()
                },
                Line {
                    start: Duration::from_millis(24_540),
                    end: Duration::from_millis(29_220),
                    text: "我躲在无人的角落".to_string(),
                    words: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };
        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Left,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        let theme = meowody_render::Theme::DARK;
        // 只有 LRC、无逐字表 ⇒ 不擦亮；首句尚未开始，预显示首句用普通墨色
        // （plain alpha=230）。只要没有被入场淡到 0 就应全部等于该层强度。
        let plain_a = meowody_core::appearance::lyric_ink(theme.dark).plain.a;
        let mut scene = Scene::new(48, 480);
        // 实际播放 2.3s ⇒ build_lyrics 内部减 LYRIC_DELAY 后 at=2.0s，
        // 远早于首句 19.86s；入场早已满 150ms，预显示首句必须是满 alpha。
        build_lyrics(
            &mut scene,
            layout,
            theme,
            96,
            raw_for_lyric_time(2000),
            &bundle,
            true,
            meowody_core::lyric_font_px(96),
            LyricsDisplayOptions::default(),
        );

        let cur = layout.lyrics_cur;
        let items: Vec<&meowody_render::TextItem> = scene
            .texts
            .iter()
            .filter(|i| i.rect.x >= cur.x && i.rect.x < cur.right())
            .collect();
        assert_eq!(
            items.len(),
            "我走在荒凉的沙漠".chars().count(),
            "当前槽应是预显示的首句（而不是空着或只剩下一句）"
        );
        assert!(
            items.iter().any(|t| t.text == "我"),
            "当前槽必须是首句「我走在荒凉的沙漠」，实际 {:?}",
            items.iter().map(|t| &t.text).collect::<Vec<_>>()
        );
        for item in items {
            assert_eq!(
                item.color.a, plain_a,
                "前奏已过 2s 且首句尚未开始，字符「{}」仍是 alpha={}（应为普通墨色 alpha {plain_a}）",
                item.text, item.color.a
            );
        }
    }

    /// 竖排下的逐字擦亮：已唱的格用亮色，未唱的用暗色。
    ///
    /// # 这条为什么单独测
    ///
    /// 竖排的擦亮走的是**另一条路径**：横排用 `TextItem::with_karaoke`
    /// 在 span 里切，竖排是**一格一个 `TextItem`**，逐格上色（见
    /// `push_vertical_mixed` 里 `lit_cut` 那段）。两条路径都会坏，
    /// 但坏法不同：横排坏了是高亮位置漂，竖排坏了是整列同色。
    #[test]
    fn vertical_karaoke_colors_cells_by_lit_cut() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let dark = Rgba8::rgba(255, 255, 255, 160);
        let bright = Rgba8::rgba(255, 255, 255, 230);

        // 六个字里前三个已唱（0.5）
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "一二三四五六",
            slot,
            18.0,
            dark,
            96,
            0.0,
            Some((0.5, bright)),
            false,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 6);
        for (i, t) in scene.texts.iter().enumerate() {
            let want = if i < 3 { bright } else { dark };
            assert_eq!(t.color, want, "第 {i} 格的颜色不对");
        }
    }

    /// 竖排下的擦亮跨段累计：英文段的字数要算进切点。
    ///
    /// # 这条挡的是什么
    ///
    /// 「我 love 你」是 1 直立 + 4 旋转 + 1 直立 = 6 个字。
    /// 若每个段各算各的切点（而不是跨段累计），英文段会以「自己 4 个字」为分母，
    /// 整段被上色一半 —— 而整行真实进度是 50%，切点在第 3 个字（即英文段中间）。
    #[test]
    fn vertical_karaoke_counts_across_segments() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let dark = Rgba8::rgba(255, 255, 255, 160);
        let bright = Rgba8::rgba(255, 255, 255, 230);
        let mut scene = Scene::new(48, 480);
        // 0.5：6 个字里前 3 个已唱 ⇒ 「我」(1) + 「 lo」(3) 里的前 2 个
        push_vertical_mixed(
            &mut scene,
            "我 love 你",
            slot,
            18.0,
            dark,
            96,
            0.0,
            Some((0.5, bright)),
            false,
            ENTER_OFF,
        );
        // 第一格（我）必须已唱
        assert_eq!(scene.texts[0].color, bright, "「我」应已唱");
        // 最后那格（你）必须未唱
        assert_eq!(scene.texts.last().unwrap().color, dark, "「你」应未唱");
        // 中间的英文段按段内比例擦亮（不是「整段一个颜色」）
        let rot = &scene.texts[1];
        assert_eq!(rot.text, " love ", "中间应是一整段英文");
        let f = rot.lit_fraction.expect("旋转段也该带擦亮比例");
        assert!(
            f > 0.0 && f < 1.0,
            "英文段应部分擦亮（跨段累计后切点落在段内），实际 {f}"
        );
    }

    /// 滚动时至多丢掉滑出上方的格，**不能**因为一格滑出就整行消失。
    ///
    /// 场景必须是**真超长**（内容 8 格 > 槽 5 格）—— 装得下的行在新口径
    /// （AC-5.5「超长了才滚动」）下滚动量会被夹成 0，压根不滚
    /// （旧版这里用 5 字 + 槽 300 的「装得下还硬滚」场景，正是真机缺陷的形状）。
    #[test]
    fn scrolling_drops_only_the_escaped_cells() {
        let slot = Rect::from_xywh(5, 100, 18, 90); // 一屏 5 格
        let mut fresh = Scene::new(48, 480);
        push_vertical_mixed(
            &mut fresh,
            "一二三四五六七八",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
        );
        // 8 格内容 > 5 格槽：装不下的滑出去，可见 5 格
        assert_eq!(fresh.texts.len(), 5, "满槽时应可见 5 格");
        assert_eq!(fresh.texts[0].text, "一");

        // 滚过两格（40 px = 2×(18 字号 + 2 主字距)，未超 max_scroll ⇒ 不被夹）。
        // 注意滚动量按**带字距的步进**算：字距生效后每格占 20 px，滚 36 px 只
        // 滚过 1.8 格、第二格还会露一截；要干净地滚过两格必须是 40 px。
        let mut scrolled = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scrolled,
            "一二三四五六七八",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            40.0,
            None,
            false,
            ENTER_OFF,
        );
        assert_eq!(
            scrolled.texts.len(),
            5,
            "滚动只丢滑出的格，实际 {:?}（末格部分滑出，可见整格仍 5）",
            scrolled.texts.iter().map(|t| &t.text).collect::<Vec<_>>()
        );
        assert_eq!(scrolled.texts[0].text, "三", "第一格应是第三个字");
        // 剩下的格仍必须落在槽内 —— 但判据是**可见裁剪窗**，不是排版矩形。
        // v1.5 起顶格 / 底格的排版矩形是完整一格（顶格的原点可以在槽顶之上），
        // 真正限制像素的是 `clip_rect`。
        for t in &scrolled.texts {
            let vis = t.clip_rect.unwrap_or(t.rect);
            assert!(
                vis.y >= slot.y && vis.bottom() <= slot.bottom(),
                "滚动后的格子可见区必须仍在槽内：{:?} vs {slot:?}",
                vis
            );
            assert_eq!((vis.x, vis.w), (slot.x, slot.w), "可见区横向必须与槽对齐");
        }
        // 首格「三」完整可见（游标正好在槽顶，不需要裁）
        let first = &scrolled.texts[0];
        assert_eq!(first.rect.y, slot.y, "首格排版原点应正好在槽顶");
        assert_eq!(first.clip_rect, Some(first.rect), "完整可见的格裁剪窗 == 整格");
        // 末格「七」贴槽底被裁：排版矩形是完整一格 18 高，裁剪窗只剩 10 高
        let last = scrolled.texts.last().unwrap();
        assert_eq!(last.text, "七");
        assert_eq!(last.rect, Rect::from_xywh(5, 180, 18, 18), "末格排版矩形必须是完整一格");
        assert_eq!(
            last.clip_rect,
            Some(Rect::from_xywh(5, 180, 18, 10)),
            "末格裁剪窗必须只到槽底"
        );
    }

    /// 空歌词 / 纯空白不产出任何文字项（不能画出一堆空 `TextArea`）。
    #[test]
    fn vertical_mixed_ignores_blank_text() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        for empty in ["", "\n\r"] {
            let mut scene = Scene::new(48, 480);
            push_vertical_mixed(
                &mut scene,
                empty,
                slot,
                18.0,
                Rgba8::WHITE,
                96,
                0.0,
                None,
                false,
                ENTER_OFF,
            );
            assert!(scene.texts.is_empty(), "{empty:?} 不该产出文字项");
        }
    }

    // ---------- 真机缺陷修复（用户 2026-12-11 三连报） ----------

    /// **核心**：装得下的行，滚动量必须被夹成 0 —— 一个字都不许动。
    ///
    /// 真机症状：「这一分一秒全都停止」8 个字整列向上滚。
    /// 用户裁决口径（AC-5.5）：**超长了才滚动**。
    ///
    /// 注意判据要用**真实内容长度**：批次 4 引入主字距后，18px 字号每格占
    /// 20px（18 + 2），8 个字 = 160px（含末尾字距；最后一个字墨迹底 = 158）。
    /// 旧用例的槽只有 150 高，按新字距其实装不下 —— v1.5 前它「通过」只是因为
    /// `clip_to_slot` 把顶格钉在了槽顶，掩盖了实际滚动 10px 的事实。
    /// 现在槽高给到 170（≥ 160），才是真正的「装得下」。
    #[test]
    fn short_line_never_scrolls_even_with_big_offset() {
        let slot = Rect::from_xywh(5, 100, 18, 170); // 160 px 的 8 格（含字距）也装得下
        let mut scene = Scene::new(48, 480);
        // 传一个巨大的 scroll（模拟锚点滚动算出的偏移）
        push_vertical_mixed(
            &mut scene,
            "一二三四五六七八",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            999.0,
            None,
            false,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 8, "8 个字必须全部在槽内（不该被滚出去）");
        // 夹成 0 后 cursor 从 slot.y 起，每格按 18 + 2 = 20 步进
        assert_eq!(scene.texts[0].rect.y, slot.y, "装得下的行不许有任何位移");
        for (i, t) in scene.texts.iter().enumerate() {
            assert_eq!(t.rect.y, slot.y + i as i32 * 20, "装得下的行第 {i} 格不许有任何位移");
            assert_eq!(t.clip_rect, Some(t.rect), "完整可见的格裁剪窗 == 整格");
            assert!(t.rect.bottom() <= slot.bottom(), "第 {i} 格必须整个在槽内");
        }
    }

    /// **v1.5 真机缺陷回归**：顶格只露下半截时，它必须真的跟着游标上移。
    ///
    /// 旧实现把 `clip_to_slot` 的交集直接当排版矩形 ⇒ 顶格 `rect.y` 钉死在槽顶，
    /// 后面的格子却按游标上移 ⇒ 后面的字盖到第一个字上（用户截图：字叠在一起）。
    /// 现在排版矩形 `rect` 用完整一格（y 可以小于槽顶），`clip_rect` 才是槽内交集。
    #[test]
    fn top_partial_cell_scrolls_and_uses_clip_window() {
        let slot = Rect::from_xywh(5, 100, 18, 90); // 一屏 4.5 格
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "一二三四五六七八",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            70.0, // 8 格 160 px > 槽 90 ⇒ 最多滚 70；滚过 3.5 格，第 4 格「四」只露下半截
            None,
            false,
            ENTER_OFF,
        );
        assert_eq!(
            scene.texts.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
            ["四", "五", "六", "七", "八"],
            "前 3 格完全滑出、第 4 格露下半截、7 格之后到槽底"
        );
        let first = &scene.texts[0];
        assert_eq!(first.text, "四");
        // 核心：排版原点跟着游标到了槽顶之上；可见区才是槽顶到该格墨迹底
        assert_eq!(
            first.rect,
            Rect::from_xywh(5, 90, 18, 18),
            "顶格排版矩形必须从游标 90 起"
        );
        assert_eq!(
            first.clip_rect,
            Some(Rect::from_xywh(5, 100, 18, 8)),
            "顶格只能露出槽内那 8 px（字的**下半截**）"
        );
        // 后面的字紧跟着上移，且与顶格的完整排版矩形**不重叠**
        assert_eq!(scene.texts[1].rect.y, 110, "第 2 格必须按游标上移到 110");
        for pair in scene.texts.windows(2) {
            assert!(
                pair[0].rect.bottom() <= pair[1].rect.y,
                "相邻格排版矩形不许重叠：{:?} vs {:?}",
                pair[0].rect,
                pair[1].rect
            );
        }
        // 所有可见区都在槽内
        for t in &scene.texts {
            let vis = t.clip_rect.unwrap_or(t.rect);
            assert!(
                vis.y >= slot.y && vis.bottom() <= slot.bottom(),
                "可见区必须落在槽内：{:?}",
                vis
            );
        }
    }

    /// 纯英文短行同样不滚（「DINOSAUR」整段被从下往上裁掉的回归判据）。
    #[test]
    fn short_english_run_never_scrolls() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "DINOSAUR",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            500.0,
            None,
            false,
            ENTER_OFF,
        );
        // 旋转段是一个 TextItem，且必须整段还在槽内（起点 = slot.y）
        assert_eq!(scene.texts.len(), 1, "英文整段应为一个旋转段");
        assert_eq!(scene.texts[0].rect.y, slot.y, "装得下的英文段不许被滚走");
    }

    /// 超长的行**仍然要滚**（夹取不能把该滚的也夹死）。
    #[test]
    fn long_line_still_scrolls_by_excess_only() {
        let slot = Rect::from_xywh(5, 100, 18, 90); // 一屏 5 格
        let mut scene = Scene::new(48, 480);
        // 10 个字远超一屏 5 格；传 999 必须被夹到可滚最大值，滚到末端只剩最后 5 格。
        push_vertical_mixed(
            &mut scene,
            "一二三四五六七八九十",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            999.0,
            None,
            false,
            ENTER_OFF,
        );
        // 夹到 90 后：第 6..10 格在槽内（5 格）
        assert_eq!(scene.texts.len(), 5, "滚到末端时应剩最后 5 格");
        assert_eq!(scene.texts[0].text, "六", "第一格应是第六个字");
    }

    /// **下一行走混排**：英文整段躺下（一个旋转段），不是逐字母竖排。
    ///
    /// 真机症状：`DINOSAUR` 在下一行「一个字母一个字母」竖着堆。
    #[test]
    fn secondary_line_english_is_one_rotated_segment() {
        let slot = Rect::from_xywh(28, 100, 16, 256);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "DINOSAUR",
            slot,
            16.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            true,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 1, "下一行的英文必须是**一整段**旋转段");
        assert_eq!(scene.texts[0].text, "DINOSAUR");
        // 旋转段 `vertical = false`（进 text_rot 层）
        assert!(!scene.texts[0].vertical, "英文段要躺下（走旋转层），不是竖排直立");
    }

    /// **右侧任务栏英文歌词旋转段必须固定顺时针 +90°**（用户 2027-01-01 裁决）。
    ///
    /// 右侧任务栏的旋转层默认是逆时针 `-90°`（hover 时间等跟随场景朝向），
    /// 若英文段也跟随场景就会左右任务栏方向相反。修复后英文段带
    /// `rotation_override_deg = Some(90)`：左右场景都顺时针，中文直立格与
    /// hover 时间等不受影响。
    #[test]
    fn vertical_rotated_segments_override_to_clockwise_on_both_sides() {
        for rotation in [90, -90] {
            // 短内容：不滚动；长内容（槽短于内容）：旋转段自己吃下残余滚动偏移。
            // 滚动 70：越过开头两个字后旋转段正好有一部分滑出槽顶，`internal > 0`。
            for (slot_h, scroll) in [(420i32, 0.0f32), (90i32, 70.0)] {
                let mut scene = Scene::new(48, 480).with_rotation(rotation);
                push_vertical_mixed(
                    &mut scene,
                    "你好 Hello world 世界",
                    Rect::from_xywh(20, 40, 18, slot_h),
                    18.0,
                    Rgba8::WHITE,
                    96,
                    scroll,
                    None,
                    false,
                    ENTER_OFF,
                );
                let english: Vec<_> = scene.texts.iter().filter(|t| !t.vertical).collect();
                assert_eq!(english.len(), 1, "rotation={rotation}：只有英文段进旋转层");
                assert_eq!(english[0].text.trim(), "Hello world");
                assert_eq!(
                    english[0].rotation_override_deg,
                    Some(90),
                    "rotation={rotation} scroll={scroll}：英文歌词段必须固定顺时针 +90°（与左侧一致）"
                );
                if scroll > 0.0 {
                    assert!(
                        english[0].scroll_px > 0.0,
                        "rotation={rotation}：长内容时滚动偏移必须交给旋转层（实际 {}）",
                        english[0].scroll_px
                    );
                }
                let upright: Vec<_> = scene.texts.iter().filter(|t| t.vertical).collect();
                assert!(!upright.is_empty(), "中文一字一格直立");
                for item in upright {
                    assert_eq!(item.rotation_override_deg, None, "直立中文不走旋转层，不得带方向覆盖");
                }
            }
        }
    }

    /// 下一行 / 静态预告里的英文段同样固定 +90，且省略号也是直立格。
    #[test]
    fn vertical_next_line_english_segment_is_clockwise_on_right_taskbar() {
        let mut scene = Scene::new(48, 480).with_rotation(-90);
        push_vertical_mixed(
            &mut scene,
            "DINOSAUR",
            Rect::from_xywh(28, 100, 16, 256),
            16.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            true,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 1, "整段英文是一个旋转段");
        assert!(!scene.texts[0].vertical);
        assert_eq!(scene.texts[0].rotation_override_deg, Some(90));
    }

    /// hover 时间小字仍跟随场景朝向（右侧 -90），不能被英文歌词的覆盖规则带跑。
    #[test]
    fn hover_time_on_right_taskbar_still_follows_scene_rotation() {
        let mut scene = Scene::new(48, 480).with_rotation(-90);
        crate::lyric_poster::draw_hover_time(
            &mut scene,
            "1:23",
            96,
            meowody_core::MediaBarScene::Stillwater,
            false,
            false,
            1.0,
            -90,
            48,
            480,
        );
        assert_eq!(scene.texts.len(), 1);
        let item = &scene.texts[0];
        assert!(!item.vertical);
        assert_eq!(
            item.rotation_override_deg, None,
            "hover 时间继续保持右侧默认的 -90（跟随场景），只覆盖英文歌词段"
        );
    }

    /// **旋转段必须为字母下行预留宽度**（真机缺陷，用户 2026-12-11）。
    ///
    /// 症状：竖排英文里 `g` 的下半截被裁掉，看起来像 `o`。
    ///
    /// 成因：旋转段整幅转 90°，矩形在屏幕 x 方向的宽度对应**字高方向**；
    /// `clip_to_slot` 给的宽度恒为一个格子（= 字号），而 `g`/`y`/`p` 的下行
    /// 部分伸到基线以下（Microsoft YaHei UI 约 0.254em）⇒ 被裁。
    ///
    /// 断言：旋转段的矩形必须比竖排格子**更宽**（向左扩 descender），
    /// 且右边界保持不变（右边界决定排版系起点，动了会让文字位移）。
    #[test]
    fn rotated_segment_reserves_descender_width() {
        let slot = Rect::from_xywh(20, 100, 18, 256);
        let cell_rect = Rect::from_xywh(20, 100, 18, 18);

        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "gyp",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 1, "gyp 是一个旋转段");
        let r = scene.texts[0].rect;

        assert!(
            r.w > cell_rect.w,
            "旋转段宽度必须比一格更宽（留 descender）：实际 {} vs 格子 {}",
            r.w,
            cell_rect.w
        );
        assert_eq!(
            r.right(),
            cell_rect.right(),
            "右边界必须不动 —— 它决定排版系起点，动了文字会整体位移"
        );
        assert!(r.x < cell_rect.x, "向左扩（排版系的下行方向）");
        // 扩出来的量应接近 0.26em × 18px ≈ 5px
        assert!(
            (cell_rect.x - r.x) >= 4 && (cell_rect.x - r.x) <= 6,
            "descender 应在 4~6 px（0.26em × 18px ≈ 4.7），实际 {}",
            cell_rect.x - r.x
        );
    }

    /// 直立的中文格**不能**跟着扩宽（方块字本来就占满一格）。
    ///
    /// 若把 descender 也加到直立格上，相邻两列歌词会错位。
    #[test]
    fn upright_cells_do_not_reserve_descender() {
        let slot = Rect::from_xywh(20, 100, 18, 256);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "中文",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 2);
        for t in &scene.texts {
            assert_eq!(t.rect.w, 18, "直立格宽度必须恒等于字号");
            assert_eq!(t.rect.x, 20, "直立格不许左右移动");
        }
    }

    /// 下一行超长：整段取舍 + 省略号，**旋转段不许从中间截**（拆词）。
    #[test]
    fn secondary_line_truncates_by_segment_and_appends_ellipsis() {
        // 槽 100 Px = 5 格（cell 20）。文本「一二三四 love」= 4 直立 + 1 旋转段。
        let slot = Rect::from_xywh(5, 100, 20, 100);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "一二三四 love",
            slot,
            20.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            true,
            ENTER_OFF,
        );
        let texts: Vec<&str> = scene.texts.iter().map(|t| t.text.as_str()).collect();
        // 4 直立 = 80 Px，再加旋转段（>20）超 100 ⇒ 旋转段整段舍弃
        assert!(
            !texts.iter().any(|t| t.contains('l')),
            "旋转段不许从中间截（拆词），应整段舍弃：{texts:?}"
        );
        // 末尾必须有省略号
        assert_eq!(texts.last().copied(), Some("…"), "截断后必须补省略号");
        // 全部格子仍在槽内
        for t in &scene.texts {
            assert!(
                t.rect.y >= slot.y && t.rect.bottom() <= slot.bottom(),
                "格子越槽：{:?}",
                t.rect
            );
        }
    }

    /// **旋转段的滚动必须走 item 的 `scroll_px`，不能靠 cursor**（真机缺陷）。
    ///
    /// 真机症状（用户 2026-12-11）：长英文行「完全不滚动」，尾部永远看不到。
    /// 根因：`clip_to_slot` 把矩形与槽求交，段比槽长时**无论 cursor 上移多少，
    /// 交集恒等于整个槽** ⇒ 文字永远从槽顶画起 ⇒ 滚动在视觉上不存在。
    /// 直立段没这个问题（一格一个 item，滑出的格子交集为空自然不画），
    /// 但整段一个 item 的旋转段必须把偏移交给渲染层的 `scroll_px`。
    #[test]
    fn rotated_segment_carries_scroll_not_cursor_shift() {
        let slot = Rect::from_xywh(24, 100, 18, 60);
        // 一整段英文（实测比槽长）
        let text = "Tonight I wanna drown in an ocean of you";

        let mut still = Scene::new(48, 480);
        push_vertical_mixed(
            &mut still,
            text,
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            false,
            ENTER_OFF,
        );
        let mut moved = Scene::new(48, 480);
        push_vertical_mixed(
            &mut moved,
            text,
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            40.0,
            None,
            false,
            ENTER_OFF,
        );

        assert_eq!(still.texts.len(), 1, "应只有一个旋转段");
        assert_eq!(moved.texts.len(), 1, "滚动后仍应只有一个旋转段");
        assert_eq!(still.texts[0].scroll_px, 0.0, "不滚时 scroll 必须为 0");
        assert!(
            moved.texts[0].scroll_px > 0.0,
            "滚 40 px 后必须把偏移带在 item 上（实际 {}）—— 为 0 说明滚动被 clip 吃掉",
            moved.texts[0].scroll_px
        );
    }

    /// 下一行装得下时**不加**省略号（AC-5.5 只在超长时截）。
    #[test]
    fn secondary_line_fits_has_no_ellipsis() {
        let slot = Rect::from_xywh(5, 100, 18, 300);
        let mut scene = Scene::new(48, 480);
        push_vertical_mixed(
            &mut scene,
            "一二三",
            slot,
            18.0,
            Rgba8::WHITE,
            96,
            0.0,
            None,
            true,
            ENTER_OFF,
        );
        assert_eq!(scene.texts.len(), 3);
        assert!(scene.texts.iter().all(|t| t.text != "…"), "没截断就不该有省略号");
    }

    /// 一个每根柱都非零的 `Bars`（用于「各段都有内容」的场景检查）。
    fn bars_for_test() -> Bars {
        let mut b = Bars::default();
        for i in 0..b.count as usize {
            b.levels[i] = 0.6;
        }
        b
    }

    /// `Bars` → `BarState` 的口径必须与 `meowody-render` 一致（柱数合法范围 9..=32）。
    #[test]
    fn bars_convert_to_valid_bar_state() {
        for count in [9usize, 14, 32] {
            let bars = Bars::silent(count);
            assert!(
                meowody_render::BarState::is_valid_count(bars.count),
                "count={count} 转换后必须是合法的 BarState 柱数"
            );
        }
    }

    /// 频谱静止判定：全零时不应继续提交帧（AC-NF1.1）。
    #[test]
    fn silent_bars_mean_no_animation() {
        let mut bars = Bars::default();
        assert!(bars.is_silent(), "默认 BarState 必须全零");
        bars.levels[0] = 0.01;
        assert!(!bars.is_silent(), "有任何一根非零就应继续刷新");
    }

    /// settled 判定必须**同时**看柱高与峰值（P1-4 峰值帽）。
    ///
    /// 只判柱高的话，柱已归零但峰值帽还在下落时会误判为已静止、提前掐帧。
    #[test]
    fn bars_settled_waits_for_the_peak_to_settle() {
        // 全零且无峰值 ⇒ 已静止。
        let bars = Bars::default();
        assert!(bars_settled(&bars), "全零无峰值应判为已静止");

        // 柱全零、但有活跃峰值 ⇒ 还不算静止（帽还在下落，要继续提交帧）。
        let mut bars = Bars::silent(14);
        bars.peaks[0] = 0.4;
        assert!(!bars_settled(&bars), "柱归零但峰值还在时不能判为静止");

        // 柱有电平、无峰值（正常播放中）⇒ 未静止。
        let mut bars = Bars::silent(14);
        bars.levels[0] = 0.3;
        assert!(!bars_settled(&bars), "有柱电平时不能判为静止");
    }

    /// 批次 2：暂停时保留一小截可见柱脚，同时仍要衰减停帧（不是冻结）。
    ///
    /// 钉四件事：① 高柱每拍单调下降；② 有限拍内所有柱都落到脚值并保持可见（>0）；
    /// ③ 峰值帽全部归零；④ 到脚后判为 settled（主循环能停帧、CPU 回空闲档），
    /// 再多拍也是同一个固定点。证伪：把 `pause_bars_step` 改回冻结或衰减到零，立刻红。
    #[test]
    fn paused_spectrum_keeps_visible_foot_and_settles() {
        let mut bars = Bars::silent(14);
        bars.levels[0] = 1.0;
        bars.peaks[0] = 1.0;
        bars.levels[5] = 0.6;
        bars.peaks[5] = 0.7;

        let mut cur = bars;
        for _ in 0..12 {
            let next = pause_bars_step(&cur, SPECTRUM_RESET_DECAY, SPECTRUM_PAUSE_FOOT);
            for i in 0..14 {
                assert!(
                    next.level(i) <= cur.level(i).max(SPECTRUM_PAUSE_FOOT) + 1e-6,
                    "柱 {i} 暂停衰减时反弹了：{} -> {}",
                    cur.level(i),
                    next.level(i)
                );
                assert!(
                    next.peak(i) <= cur.peak(i) + 1e-6,
                    "峰值 {i} 复位时上升了：{} -> {}",
                    cur.peak(i),
                    next.peak(i)
                );
            }
            cur = next;
        }
        // ② 所有 14 根都保留可见柱脚。
        for i in 0..14 {
            assert!(
                (cur.level(i) - SPECTRUM_PAUSE_FOOT).abs() < 1e-5,
                "柱 {i} 没落到脚值：{}",
                cur.level(i)
            );
            assert!(cur.level(i) > 0.0, "暂停时柱脚必须可见，不能完全归零");
        }
        // ③ 峰值帽归零。
        assert!(!cur.has_active_peaks(), "暂停后峰值帽应落完");
        // ④ 到脚即 settled ⇒ 主循环停帧；固定点再走一步不变。
        assert!(
            paused_spectrum_settled(&cur, SPECTRUM_PAUSE_FOOT),
            "到脚后必须判 settled，否则 CPU 永远 20Hz 停不下来"
        );
        assert_eq!(
            pause_bars_step(&cur, SPECTRUM_RESET_DECAY, SPECTRUM_PAUSE_FOOT),
            cur,
            "到脚后必须是固定点"
        );
        // 播放中的 `bars_settled` 不能误把脚当静止（那是新电平前的旧画面）。
        assert!(!bars_settled(&cur));
        // 从全零暂停也要立刻抬出可见柱脚，不能画面空着。
        let stepped = pause_bars_step(&Bars::silent(14), SPECTRUM_RESET_DECAY, SPECTRUM_PAUSE_FOOT);
        assert!(
            stepped.levels[..14]
                .iter()
                .all(|&v| (v - SPECTRUM_PAUSE_FOOT).abs() < 1e-6)
        );
        assert!(paused_spectrum_settled(&stepped, SPECTRUM_PAUSE_FOOT));

        // 反例：峰值帽还没落完、或某根柱还没落回脚值，都不能提前停帧。
        let mut cap_left = Bars::silent(14);
        cap_left.levels[..14].fill(SPECTRUM_PAUSE_FOOT);
        cap_left.peaks[3] = 0.2;
        assert!(
            !paused_spectrum_settled(&cap_left, SPECTRUM_PAUSE_FOOT),
            "峰值帽未落完时不能停帧"
        );
        let mut bar_high = Bars::silent(14);
        bar_high.levels[..14].fill(SPECTRUM_PAUSE_FOOT);
        bar_high.levels[0] = SPECTRUM_PAUSE_FOOT + 0.05;
        assert!(
            !paused_spectrum_settled(&bar_high, SPECTRUM_PAUSE_FOOT),
            "柱还在衰减时不能停帧"
        );
    }

    /// 接线锁：纯函数正确还不够，`poll_spectrum` 的暂停分支必须**真的调用**它，
    /// 否则「字段设了 ≠ 生效」那类假绿会重现。读源码把这条链钉死。
    ///
    /// 证伪：把 `poll_spectrum` 暂停分支改回 `if paused { return; }`（冻结），
    /// 本测试立刻红。
    #[test]
    fn poll_spectrum_wires_pause_to_decay_reset() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let poll = prod.find("fn poll_spectrum(&mut self)").expect("poll_spectrum 定义");
        let poll_end = prod[poll..].find("\n    }\n").map(|i| poll + i).unwrap_or(prod.len());
        let poll_body = &prod[poll..poll_end];
        assert!(poll_body.contains("if paused {"), "poll_spectrum 里找不到暂停分支");
        assert!(
            poll_body.contains("pause_bars_step(&self.bars, SPECTRUM_RESET_DECAY, SPECTRUM_PAUSE_FOOT)"),
            "暂停分支没有调用保留柱脚的衰减 —— 暂停时要么冻结要么丢失柱脚"
        );
        // spectrum_animating 不能在暂停时无条件提前停帧（会把衰减掐断），
        // 但到脚后必须能停帧（由 paused_spectrum_settled 判定）。
        let anim = prod
            .find("fn spectrum_animating(&self) -> bool")
            .expect("spectrum_animating 定义");
        let anim_end = prod[anim..].find("\n    }\n").map(|i| anim + i).unwrap_or(prod.len());
        let anim_body = &prod[anim..anim_end];
        assert!(
            !anim_body.contains("!self.snapshot.state.is_active()"),
            "spectrum_animating 仍在暂停时提前停帧 —— 复位会被掐断"
        );
        assert!(
            anim_body.contains("!paused_spectrum_settled(&self.bars, SPECTRUM_PAUSE_FOOT)"),
            "spectrum_animating 暂停时未按脚位 settled 判定决定出帧"
        );
        assert!(
            anim_body.contains("!bars_settled(&self.bars)"),
            "spectrum_animating 播放时未按 settled 判定决定出帧"
        );
    }

    /// AC-4.5 的判定口径（纯逻辑部分）：有会话且暂停 ⇒ 冻结；无会话 ⇒ 继续采。
    ///
    /// 这条把 `poll_spectrum` 里的 `paused` 表达式钉死，防止将来有人把
    /// 「无会话」也当成暂停 —— 那会让浏览器/本地播放器的声音不再出频谱，
    /// 直接违反 FR-4「反映系统所有声音的混合」。
    #[test]
    fn paused_only_when_a_session_exists_and_is_idle() {
        // 原先这个测试测的是**测试内的局部闭包**，与 `Session::spectrum_paused`
        // 毫无关系——FR-4「无会话 ≠ 暂停」实际零覆盖，回归成
        // `!state.is_active()` 也不会变红（M-17）。现在直接钉生产代码：
        // ① 判据本体；② poll_spectrum 的接线。
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let method_body = |signature: &str| -> String {
            let start = prod.find(signature).unwrap_or_else(|| panic!("找不到 {signature}"));
            let tail = &prod[start..];
            let end = tail.find("\n    fn ").unwrap_or(tail.len());
            tail[..end].to_string()
        };
        // ① 判据本体：有会话 && !is_active（无会话无论 state 都不算暂停）。
        let body = method_body("fn spectrum_paused(&self)");
        assert!(
            body.contains("self.snapshot.has_session && !self.snapshot.state.is_active()"),
            "判据必须是「有会话 && 不在播」，实际：\n{body}"
        );
        // ② 接线：poll_spectrum 的暂停判定必须经 spectrum_paused()。
        let ps = method_body("fn poll_spectrum(&mut self)");
        assert!(
            ps.contains("let paused = self.spectrum_paused();"),
            "poll_spectrum 必须经 spectrum_paused() 判定暂停（FR-4）"
        );
    }

    // ---- M9：封面贴图 ----

    /// 同一张封面反复算指纹必须稳定（否则 20 Hz 会一直重传）。
    #[test]
    fn artwork_fingerprint_is_stable() {
        let a = meowody_media::Artwork {
            width: 8,
            height: 8,
            rgba: vec![7u8; 8 * 8 * 4],
            accent: [1, 2, 3],
        };
        assert_eq!(artwork_fingerprint(&a), artwork_fingerprint(&a.clone()));
    }

    /// 换一张封面必须得到不同指纹（否则换了歌不刷新）。
    #[test]
    fn artwork_fingerprint_changes_with_pixels() {
        let a = meowody_media::Artwork {
            width: 8,
            height: 8,
            rgba: vec![7u8; 8 * 8 * 4],
            accent: [0, 0, 0],
        };
        let mut b = a.clone();
        b.rgba[0] = 9; // 改第一个字节
        assert_ne!(artwork_fingerprint(&a), artwork_fingerprint(&b), "首字节变化必须被检出");

        let mut c = a.clone();
        let n = c.rgba.len();
        c.rgba[n - 1] = 9;
        assert_ne!(artwork_fingerprint(&a), artwork_fingerprint(&c), "末字节变化必须被检出");

        let mut d = a.clone();
        let mid = d.rgba.len() / 2;
        d.rgba[mid] = 9;
        assert_ne!(
            artwork_fingerprint(&a),
            artwork_fingerprint(&d),
            "中间字节变化必须被检出"
        );
    }

    /// 指纹永远不为 0（0 是「无封面」哨兵）。
    #[test]
    fn artwork_fingerprint_is_never_zero() {
        // 全 0 字节、全 0 尺寸之外的各种小图
        for (w, h) in [(1u32, 1u32), (2, 2), (16, 16)] {
            let a = meowody_media::Artwork {
                width: w,
                height: h,
                rgba: vec![0u8; (w * h * 4) as usize],
                accent: [0, 0, 0],
            };
            assert_ne!(artwork_fingerprint(&a), 0, "{w}x{h} 全零图指纹不能是 0");
        }
    }

    /// 尺寸变化必须改变指纹（同一批像素换形状要重传）。
    #[test]
    fn artwork_fingerprint_includes_dimensions() {
        let px = vec![3u8; 4 * 4 * 4];
        let a = meowody_media::Artwork {
            width: 4,
            height: 4,
            rgba: px.clone(),
            accent: [0, 0, 0],
        };
        let b = meowody_media::Artwork {
            width: 8,
            height: 2,
            rgba: px,
            accent: [0, 0, 0],
        };
        assert_ne!(artwork_fingerprint(&a), artwork_fingerprint(&b), "4x4 与 8x2 必须不同");
    }

    /// 小于 64 字节的图也要能算出非零指纹（走 else 分支）。
    #[test]
    fn artwork_fingerprint_handles_tiny_buffers() {
        let a = meowody_media::Artwork {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 4],
            accent: [0, 0, 0],
        };
        let f = artwork_fingerprint(&a);
        assert_ne!(f, 0);
        let b = meowody_media::Artwork {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 5],
            accent: [0, 0, 0],
        };
        assert_ne!(f, artwork_fingerprint(&b), "1x1 的最后一个字节变化也要检出");
    }

    /// 占位图的 key 不能与任何真实封面的 key 撞车（否则切到没封面的歌会继续显示旧专辑图）。
    #[test]
    fn placeholder_fingerprint_never_collides_with_real_artwork() {
        // 构造一批真实封面（包括各种尺寸与全零像素），确认它们的指纹都落在占位前缀之外。
        for (w, h) in [(1u32, 1u32), (8, 8), (48, 48), (96, 96)] {
            let a = meowody_media::Artwork {
                width: w,
                height: h,
                rgba: vec![0u8; (w * h * 4) as usize],
                accent: [0, 0, 0],
            };
            let real = artwork_fingerprint(&a);
            for edge in [1u32, 48, 72, 96, 144] {
                for dark in [false, true] {
                    assert_ne!(
                        real,
                        placeholder_fingerprint(edge, dark),
                        "{w}x{h} 的全零图与 {edge} px 占位图 key 撞车了"
                    );
                }
            }
        }
    }

    // ---------- 抖音 / B站 适配（视频类应用） ----------

    /// 视频类应用**不画进度环**（连轨道环都不画）。
    ///
    /// 用户 2026-12-10 裁决「没有歌词跟进度条」。它们的时间线五项全 0，
    /// 画一个空环只会让人以为「进度条坏了」。
    ///
    /// 这条钉的是判定：`progress_display` 对视频类**恒返回 `Hidden`**，
    /// 不接受 `has_duration` / `playing` 参数 —— 那些字段对视频类没有意义。
    #[test]
    fn video_app_progress_is_always_hidden() {
        // 用纯函数口径验：视频类 ⇒ 恒 Hidden。
        // `build_scene` 依赖 GPU/真机任务栏，测不到；判定本身可以抽出来验。
        assert_eq!(video_progress_display(), meowody_core::ProgressDisplay::Hidden);
    }

    /// 视频类应用（抖音/B站）**不要**歌词区，音乐类要，无会话按音乐类。
    ///
    /// 这条钉的是**接线**：`relayout` / `poll_media` 都经由 `lyrics_wanted` 拿到这个结论。
    /// 第一版把它写成 `&self` 方法（依赖真机任务栏），测试够不着，
    /// 证伪「恒传 true」时**全绿** —— 抽成纯函数之后这条才真正有覆盖。
    #[test]
    fn video_apps_do_not_want_lyrics_but_music_apps_do() {
        for aumid in [
            "electron.app.douyin",
            "com.ss.android.ugc.aweme",
            "bilibili",
            "com.bilibili.desktop",
        ] {
            assert!(!lyrics_wanted_for(true, aumid), "{aumid} 是视频类，不该要歌词区");
        }
        for aumid in ["cloudmusic.exe", "QQMusic.exe", "com.apple.music", "kugou"] {
            assert!(lyrics_wanted_for(true, aumid), "{aumid} 是音乐类，必须有歌词区");
        }
        // 无会话：按音乐类，避免启动时 host 先缩到 146 再弹回 480。
        assert!(lyrics_wanted_for(false, ""), "无会话时按音乐类");
        assert!(
            lyrics_wanted_for(false, "electron.app.douyin"),
            "无会话时不看 AUMID（那时它也是空的）"
        );
        // 未知应用：保守按音乐类（与「不查歌词但留歌词区」无关 —— 那是两件事）。
        assert!(lyrics_wanted_for(true, "chrome.exe"), "未知应用按音乐类");
    }

    /// 视频类应用（抖音/B站）的 host 必须**只剩封面 + 频谱**，不压频谱。
    ///
    /// 用户 2026-12-10 裁决：host 照常内嵌、封面放应用 logo、**歌词区隐藏、host 缩短**、频谱照常。
    ///
    /// # 这条在防什么
    ///
    /// 若只传 `lyrics_visible: false` 而不缩短 host，频谱后面会留 334 Epx 的空白，
    /// 看起来像「歌词没加载出来」。而若缩得过头（< 146），频谱会被压到不足 96 Epx ——
    /// 视频类应用恰恰是**只要频谱**的那一类。
    #[test]
    fn video_app_host_is_cover_plus_spectrum_only() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        let p = compute_placement_for(&g, None, None, false, DEFAULT_LYRIC_EPX, true);
        assert_eq!(p.host_len_px, 146, "封面 48 + 间距 2 + 频谱 96 = 146");
        assert_eq!(p.layout.spectrum.w.max(p.layout.spectrum.h), 96, "频谱必须保住 96 Epx");
        assert_eq!(p.layout.lyrics_cur, Rect::ZERO, "歌词区必须是空矩形");
        assert_eq!(p.layout.lyrics_next, Rect::ZERO, "歌词区必须是空矩形");
        assert!(!p.degraded, "视频类应用本来就只要这么长，不是降级");
    }

    /// 音乐类应用不受影响：仍是 480。
    #[test]
    fn music_app_host_stays_480() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        let p = compute_placement_for(&g, None, None, true, DEFAULT_LYRIC_EPX, true);
        assert_eq!(p.host_len_px, 480);
        assert!(
            p.layout.lyrics_cur.w > 0 || p.layout.lyrics_cur.h > 0,
            "音乐类必须有歌词区"
        );
    }

    /// 视频类 + 图标避让：两者取 `min`，146 已是档位表下限所以不会再短。
    #[test]
    fn video_app_still_respects_icon_avoidance() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        // 图标挤到上沿 100（比 146 还短）：不能超出可用长度。
        let p = compute_placement_for(&g, None, Some(100), false, DEFAULT_LYRIC_EPX, true);
        assert!(
            p.host_len_px <= 100,
            "host 绝不能压到图标区上（host_len={}）",
            p.host_len_px
        );
    }

    /// A-6 图标避让开关：关闭时 `available` 恒取**整条任务栏**，不随图标占用收缩。
    ///
    /// 这条钉的是「开关真的接上了布局」——若 `avoid_icons=false` 时仍走占用分支，
    /// 现象是用户关了避让，host 却还是按图标位置被挤短，设置形同没生效。
    #[test]
    fn avoid_icons_off_ignores_occupancy() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);
        // 音乐类 + 图标挤到上沿 100：避让开 → 必须 ≤100；关 → 回到 480 满档。
        let on = compute_placement_for(&g, None, Some(100), true, DEFAULT_LYRIC_EPX, true);
        let off = compute_placement_for(&g, None, Some(100), true, DEFAULT_LYRIC_EPX, false);
        assert!(on.host_len_px <= 100, "避让开必须避开图标（{on:?}）");
        assert_eq!(off.host_len_px, 480, "避让关应回到最长档（{off:?}）");
    }

    /// A-6 回归：启动/重建的落位包装必须带配置里的字号与避让开关。
    ///
    /// 这条钉的是「字段设了 ≠ 真的生效」：产品侧有 4 处落位不能走写死默认值的
    /// `compute_placement`，否则用户改字号/避让后重启或重建会被默认值抹掉。
    #[test]
    fn placement_with_config_carries_font_and_avoidance() {
        let g = geo(Px::new(0, 0, 48, 1440), Px::new(0, 0, 2560, 1440), 96);

        // 字号：配置 23（合法上限）必须让布局带宽与 placement 快照都变成 23，
        // 而不是写死的默认 19。竖排时当前行的交叉轴是 w。
        let big = Config {
            lyric_cur_epx: 23,
            ..Default::default()
        };
        let p_big = compute_placement_with_config(&g, None, None, true, &big);
        assert_eq!(p_big.lyric_cur_epx, 23, "配置字号必须进 placement 快照");
        assert!(p_big.layout.lyrics_cur.w > 0, "歌词区必须有宽度");

        let small = Config {
            lyric_cur_epx: 15,
            ..Default::default()
        };
        let p_small = compute_placement_with_config(&g, None, None, true, &small);
        assert_eq!(p_small.lyric_cur_epx, 15);
        assert!(
            p_big.layout.lyrics_cur.w > p_small.layout.lyrics_cur.w,
            "字号变大，歌词区交叉轴必须变宽（big={} small={}）",
            p_big.layout.lyrics_cur.w,
            p_small.layout.lyrics_cur.w
        );

        // 避让：关掉后即使图标挤到 100，也回到满档 480。
        let no_avoid = Config {
            avoid_icons: false,
            ..Default::default()
        };
        let p_off = compute_placement_with_config(&g, None, Some(100), true, &no_avoid);
        assert_eq!(p_off.host_len_px, 480, "避让关必须回到最长档");
        let p_on = compute_placement_with_config(&g, None, Some(100), true, &Config::default());
        assert!(p_on.host_len_px <= 100, "避让开必须避开图标");
    }

    /// A-6 接线锁：产品路径的落位必须全走 `compute_placement_with_config`，
    /// 不允许回退到写死默认值的 `compute_placement` 瘦包装（否则纯函数对了、
    /// 四处调用点漏改，用户设置照样被抹掉——正是本次 Bug B 的根因）。
    #[test]
    fn product_placement_calls_all_use_config() {
        let src = include_str!("session.rs");
        // 只扫产品代码（`#[cfg(test)]` 之前），测试里的瘦包装调用不算。
        let prod_end = src.find("\n#[cfg(test)]\nmod tests").expect("找不到测试模块起点");
        let prod = &src[..prod_end];
        assert!(
            !prod.contains("compute_placement(&"),
            "产品代码里还有裸调 compute_placement(&..)（写死默认字号/避让），必须改用 compute_placement_with_config"
        );
        let with_cfg_calls = prod.matches("compute_placement_with_config(").count();
        assert!(
            with_cfg_calls >= 3,
            "产品路径应有 2 处落位调用（start / relayout_for_taskbar）+ 1 处定义都走 \
             compute_placement_with_config（M-14 后恢复路径走 relayout()，另有专项测试钉住），\
             实际仅 {with_cfg_calls} 处"
        );
    }

    /// 应用图标指纹：不同应用必须不同，同一应用同一边长必须相同。
    ///
    /// 只用边长做指纹会让抖音和 B站的图标互相顶掉（第二个上传不了）。
    #[test]
    fn app_icon_fingerprint_separates_apps() {
        assert_eq!(
            app_icon_fingerprint("electron.app.douyin", 48),
            app_icon_fingerprint("electron.app.douyin", 48),
            "同一应用同一边长必须稳定"
        );
        assert_ne!(
            app_icon_fingerprint("bilibili", 48),
            app_icon_fingerprint("bilibili", 72),
            "封面边长变了必须重传"
        );
        assert_ne!(
            app_icon_fingerprint("electron.app.douyin", 48),
            app_icon_fingerprint("bilibili", 48),
            "不同应用的图标指纹必须不同（否则第二个应用的图标上传不了）"
        );
    }

    /// 应用图标指纹不得与占位图 / 真实封面的指纹撞车。
    ///
    /// 撞车的后果很具体：视频类应用的 logo 上传后 `cover_key` 与占位图相同，
    /// `show_cover_placeholder` 会**跳过上传**（`key == self.cover_key` 直接 return），
    /// 屏幕上永远是占位音符。
    ///
    /// # 为什么断言高位标记而不是「随机撞不撞」
    ///
    /// 第一版断言的是「实际算出来的两个值不等」。证伪时把前缀改成一模一样的
    /// （`0xFFFF`）**测试照样全绿** —— 因为后面的滚动哈希恰好没撞上。
    /// 那测的是巧合，不是设计不变量。
    ///
    /// 现在指纹**结构上**不可能撞：图标用高 16 位 `0xFFFE`，占位图用 `0xFFFF`，
    /// 两者低 48 位怎么算都不影响高位。所以这里直接断言高位标记。
    #[test]
    fn app_icon_fingerprint_never_collides_with_placeholder() {
        for edge in [1u32, 48, 72, 96, 144] {
            for aumid in ["electron.app.douyin", "bilibili", "com.bilibili.desktop"] {
                let icon = app_icon_fingerprint(aumid, edge);
                for dark in [false, true] {
                    let ph = placeholder_fingerprint(edge, dark);
                    assert_ne!(icon, ph, "{aumid} @ {edge}px 的图标指纹撞上了占位图");
                    assert_eq!(ph >> 48, 0xFFFF, "占位图指纹的高 16 位必须是 0xFFFF");
                }
                assert_eq!(
                    icon >> 48,
                    0xFFFE,
                    "图标指纹的高 16 位必须是 0xFFFE（占位图是 0xFFFF）—— 结构上不撞"
                );
            }
        }
    }

    /// 最近邻缩放：尺寸相等原样返回；放大后字节数必须自洽。
    #[test]
    fn nearest_resize_keeps_size_and_is_consistent() {
        let src = vec![255u8; 4 * 4 * 4];
        assert_eq!(resize_rgba_nearest(&src, 4, 4, 4), src, "同尺寸应原样返回");

        let up = resize_rgba_nearest(&src, 2, 2, 4);
        assert_eq!(up.len(), 4 * 4 * 4, "放大后字节数必须 = dst²×4");
        assert!(up.iter().all(|&b| b == 255), "纯色图缩放后必须仍是纯色");

        // 退化输入不 panic。
        assert!(resize_rgba_nearest(&[], 0, 0, 48).is_empty());
        assert!(resize_rgba_nearest(&src, 4, 4, 0).is_empty());
    }

    /// 最近邻缩放必须**按像素一一对应**，不能整体偏移。
    ///
    /// 用一张左上角是红色、其余透明的小图：放大后左上角必须仍是红色，
    /// 右下角必须仍透明。写错映射（如少乘一个系数）会让颜色错位。
    #[test]
    fn nearest_resize_maps_pixels_to_the_right_place() {
        // 2×2：左上红、右上绿、左下蓝、右下透明。
        let src: Vec<u8> = vec![
            255, 0, 0, 255, // (0,0) 红
            0, 255, 0, 255, // (1,0) 绿
            0, 0, 255, 255, // (0,1) 蓝
            0, 0, 0, 0, // (1,1) 透明
        ];
        let out = resize_rgba_nearest(&src, 2, 2, 4);
        let px = |x: usize, y: usize| -> [u8; 4] { out[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4].try_into().unwrap() };
        assert_eq!(px(0, 0), [255, 0, 0, 255], "左上必须是红");
        assert_eq!(px(3, 0), [0, 255, 0, 255], "右上必须是绿");
        assert_eq!(px(0, 3), [0, 0, 255, 255], "左下必须是蓝");
        assert_eq!(px(3, 3), [0, 0, 0, 0], "右下必须透明");
    }

    /// 跑马灯：开头 900 ms 不动，之后按 24 Epx/s 匀速左移（AC-5.5）。
    #[test]
    fn marquee_holds_then_scrolls() {
        // 行内 0 ~ 900 ms：不动。
        assert_eq!(marquee_offset(Duration::ZERO, 96), 0.0);
        assert_eq!(marquee_offset(Duration::from_millis(500), 96), 0.0);
        assert_eq!(marquee_offset(Duration::from_millis(900), 96), 0.0);
        // 1 秒后：滚动 100 ms × 24 px/s = 2.4 px。
        let v = marquee_offset(Duration::from_millis(1000), 96);
        assert!((v - 2.4).abs() < 0.01, "1.0s 时应滚 2.4 px，实际 {v}");
        // 10 秒后：滚动 9.1 s × 24 = 218.4 px。
        let v = marquee_offset(Duration::from_secs(10), 96);
        assert!((v - 218.4).abs() < 0.05, "10s 时应滚 218.4 px，实际 {v}");
    }

    /// 跑马灯偏移随 DPI 线性放大（144 dpi 是 96 的 1.5 倍）。
    #[test]
    fn marquee_scales_with_dpi() {
        let at = Duration::from_secs(5);
        let a = marquee_offset(at, 96);
        let b = marquee_offset(at, 144);
        assert!((b / a - 1.5).abs() < 0.01, "144 dpi 应比 96 dpi 快 1.5 倍：{a} vs {b}");
        // 192 dpi 是 2 倍。
        let c = marquee_offset(at, 192);
        assert!((c / a - 2.0).abs() < 0.01, "192 dpi 应比 96 dpi 快 2 倍：{a} vs {c}");
    }

    /// 跑马灯偏移单调不减（不会突然往回跳）。
    #[test]
    fn marquee_is_monotonic() {
        let mut prev = 0.0f32;
        for ms in (0..20_000).step_by(250) {
            let v = marquee_offset(Duration::from_millis(ms), 96);
            assert!(v >= prev, "{ms} ms 时偏移回退了：{prev} → {v}");
            prev = v;
        }
    }

    /// 占位图 key 随边长变化（DPI / 方向切换后必须重传）。
    #[test]
    fn placeholder_fingerprint_varies_with_edge() {
        assert_ne!(placeholder_fingerprint(48, true), placeholder_fingerprint(72, true));
        assert_ne!(placeholder_fingerprint(48, false), placeholder_fingerprint(96, false));
    }

    /// 占位图 key 随深浅主题变化（切深浅色必须重传对应那套颜色的占位图）。
    #[test]
    fn placeholder_fingerprint_varies_with_theme() {
        assert_ne!(placeholder_fingerprint(48, true), placeholder_fingerprint(48, false));
        assert!(is_placeholder_cover_key(placeholder_fingerprint(48, false)));
    }

    /// 占位图 key 永远非零（`0` 是「纹理还没建出来」的哨兵）。
    #[test]
    fn placeholder_fingerprint_is_never_zero() {
        for edge in [0u32, 1, 48, 0xFFFF, 0x1_0000] {
            for dark in [false, true] {
                assert_ne!(
                    placeholder_fingerprint(edge, dark),
                    0,
                    "edge={edge} dark={dark} 的 key 不能是 0"
                );
            }
        }
    }

    /// 占位图本身能生成且尺寸自洽（AC-1.4：不能是空白方块）。
    ///
    /// 只测**真实会出现**的边长（48 Epx 在 96/120/144/192 dpi 下 = 48/60/72/96 Px）。
    /// 占位图为透明底 + 单色矢量图形，四角保持全透明，中央区域有非透明图形。
    /// 1 px 的退化情形由 `meowody-media` 的 `placeholder_size_one_does_not_panic` 守着。
    #[test]
    fn placeholder_artwork_is_not_blank() {
        for edge in [48u32, 60, 72, 96] {
            for dark in [false, true] {
                let a = meowody_media::artwork::placeholder(edge, dark);
                assert!(a.is_consistent(), "{edge} px 占位图字节数与宽高不一致");
                assert_eq!(a.width, edge);
                assert_eq!(a.height, edge);
                let drawn = a.rgba.chunks(4).filter(|p| p[3] > 0).count();
                assert!(drawn > 50, "{edge} px dark={dark} 占位图没有画出来");
                assert_eq!(a.rgba[3], 0, "左上角应保持透明（无背景方块）");
            }
        }
    }

    /// 空封面（`Artwork::is_empty()`）不能被当成可上传的图。
    #[test]
    fn empty_artwork_is_rejected_before_upload() {
        let a = meowody_media::Artwork {
            width: 0,
            height: 0,
            rgba: Vec::new(),
            accent: [0, 0, 0],
        };
        assert!(a.is_empty());
        // `is_consistent` 对空图返回 true（0 == 0），所以**必须先判 `is_empty`**。
        // 这条断言就是钉死这个顺序：`sync_cover` 里 filter 在 is_consistent 之前。
        assert!(a.is_consistent(), "0x0 的字节数是自洽的 —— 正因如此不能只靠它判空");
    }

    /// 有内容但字节数不对的封面必须被判为不一致（防止越界上传）。
    #[test]
    fn inconsistent_artwork_is_detected() {
        let a = meowody_media::Artwork {
            width: 4,
            height: 4,
            rgba: vec![0u8; 10], // 应该是 64
            accent: [0, 0, 0],
        };
        assert!(!a.is_empty(), "宽高非零、字节非空 ⇒ 不算空");
        assert!(!a.is_consistent(), "长度对不上必须被检出");
    }

    /// 设置变更必须真的能被 `apply_settings` 看见（AC-NF2.3 抓到的真缺陷）。
    ///
    /// # 这条测试在防什么
    ///
    /// 第一版 `apply_settings` 是这样写的：
    ///
    /// ```ignore
    /// let Some(new) = self.settings.take_dirty() else { return; };
    /// let old = self.config_snapshot();   // = settings.config()
    /// if new == old { return; }           // 恒成立
    /// ```
    ///
    /// `take_dirty()` 与 `config_snapshot()` 读的是**同一份**共享状态，
    /// 于是 `old` 永远是改过之后的值。用户改任何设置都不生效，
    /// 而配置照样写盘 —— 看起来一切正常。
    ///
    /// 它只能靠真机反复改设置才暴露（单测全是纯函数，各自都对）。
    /// 这里把「比较对象必须是主线程自己存的那一份」这条语义钉死。
    ///
    /// v2 注意：原来这条测试拿 `orientation` 当「会变的字段」，方向档位删除后
    /// 改用 `spectrum.band_count` —— 被测的是 `take_dirty` 语义，与具体字段无关。
    #[test]
    fn settings_change_is_visible_to_the_applier() {
        use meowody_core::{BAND_COUNT_DEFAULT, Config};

        // 主线程视角的「已应用版本」
        let mut applied = Config::default();
        assert_eq!(applied.spectrum.band_count, BAND_COUNT_DEFAULT);

        let shared = meowody_win::SettingsShared::new(Config::default());

        // 模拟用户在设置窗口里改柱数
        assert!(shared.update(|c| c.spectrum.band_count = 20));

        // 主循环这一轮看到的新配置
        let new = shared.take_dirty().expect("改过就应当置脏");
        assert_ne!(
            new.spectrum.band_count, applied.spectrum.band_count,
            "新版配置必须与已应用版本不同，否则 apply_settings 会直接 return"
        );

        // 正确的比较方式：与主线程存的那一份比，并把它更新成新版
        let old = std::mem::replace(&mut applied, new.clone());
        assert_ne!(old.spectrum.band_count, new.spectrum.band_count);

        // 反例：如果拿 `settings.config()` 当 old，两者相同 —— 正是那个缺陷
        let wrong_old = shared.config();
        assert_eq!(
            wrong_old, new,
            "`settings.config()` 与 `take_dirty()` 返回同一份数据，拿它当 old 永远判不出变化"
        );

        // 下一轮没有新改动 ⇒ 不该再判一次变化
        assert!(shared.take_dirty().is_none(), "没改动时不该再置脏");
        assert_eq!(applied.spectrum.band_count, 20);
    }

    // ---- v2：方向**永远**自动跟随任务栏（用户裁决，AC-6.5 三档设置已删除） ----

    /// 四种任务栏贴边，横竖必须**完全由几何决定**。
    ///
    /// 这是「自动识别」的核心判据：同一条任务栏，落位结果不能有任何别的输入。
    #[test]
    fn orientation_always_follows_taskbar_geometry() {
        let work = Px::new(0, 0, 2560, 1440);
        let cases = [
            (Px::new(0, 0, 48, 1440), TaskbarEdge::Left, Orientation::Vertical),
            (Px::new(2512, 0, 48, 1440), TaskbarEdge::Right, Orientation::Vertical),
            (Px::new(0, 1392, 2560, 48), TaskbarEdge::Bottom, Orientation::Horizontal),
            (Px::new(0, 0, 2560, 48), TaskbarEdge::Top, Orientation::Horizontal),
        ];
        for (client, edge, want) in cases {
            let g = geo(client, work, 96);
            assert_eq!(orientation_for(&g), want, "{client:?}：横竖必须由任务栏几何决定");
            let p = compute_placement(&g, None);
            assert_eq!(p.edge, edge);
            assert_eq!(p.edge.orientation(), want);
            // 竖排：客户区是 48 宽 × 480 高；横排：480 宽 × 48 高（v0.4 长边）。
            let (w, h) = target_size(&p);
            if want == Orientation::Vertical {
                assert_eq!((w, h), (48, 480), "{client:?}：竖排客户区必须 48×480");
            } else {
                assert_eq!((w, h), (480, 48), "{client:?}：横排客户区必须 480×48");
            }
        }
    }

    /// **本缺陷的回归测试**：host 客户区在任何方向上都不得超过任务栏。
    ///
    /// # 这条在防什么
    ///
    /// 原来有「强制横向 / 强制竖向」两档，实现是「把长边与短边对调」。
    /// 在 48 宽 × 1440 高的左竖任务栏上选「强制横向」会得到
    /// `client=360x48` —— **360 宽塞进 48 宽的任务栏**，父窗口一裁剪，
    /// 屏幕上只剩左上角一块乱码（真机实测）。
    ///
    /// 档位删除后这条不可能再发生，但断言留着：它守的是 AC-8.3
    /// 「不出现超出任务栏矩形的窗口」这条硬约束，与实现方式无关。
    #[test]
    fn host_never_exceeds_taskbar_in_either_orientation() {
        let work = Px::new(0, 0, 2560, 1440);
        let trays = [
            Px::new(0, 0, 48, 1440),
            Px::new(2512, 0, 48, 1440),
            Px::new(0, 1392, 2560, 48),
            Px::new(0, 0, 2560, 48),
            // 144 dpi 副栏（本机真实场景）
            Px::new(-2560, 0, 72, 1600),
        ];
        for client in trays {
            let dpi = if client.w == 72 { 144 } else { 96 };
            let g = geo(client, work, dpi);
            let p = compute_placement(&g, None);
            let (w, h) = target_size(&p);
            assert!(
                i64::from(w) <= i64::from(client.w.max(client.h)) && i64::from(h) <= i64::from(client.h.max(client.w)),
                "{client:?}：客户区 {w}x{h} 超出任务栏 {}x{}",
                client.w,
                client.h
            );
            // 更严的一条：厚度方向必须恰好等于任务栏厚度。
            let thickness = if p.edge.orientation() == Orientation::Vertical {
                i64::from(w)
            } else {
                i64::from(h)
            };
            assert_eq!(
                thickness,
                i64::from(g.thickness_px()),
                "{client:?}：厚度必须等于任务栏厚度"
            );
        }
    }

    /// 「启动路径」与「重建路径」必须产出**同一份**落位。
    ///
    /// M-14 之后恢复路径（`rebuild_host` / `ensure_taskbar`）改走 `relayout()`：
    /// 它带 `occupied_start`（图标避让）与 `lyrics_wanted()`（视频类 146 Epx）。
    /// 原先用 `compute_placement_with_config(…, None, None, true, …)` 重算落位
    /// 会丢掉这两者，且之后没有触发点会纠正——Explorer 重启 / DPI 变化后
    /// 媒体条按全长覆盖托盘图标。这里源码扫描把「恢复路径走 relayout()」钉死。
    #[test]
    fn m14_recovery_paths_use_relayout() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let method_body = |signature: &str| -> String {
            let start = prod.find(signature).unwrap_or_else(|| panic!("找不到 {signature}"));
            let tail = &prod[start..];
            let end = tail.find("\n    fn ").unwrap_or(tail.len());
            // 剥掉行注释：代码注释里提到的 `compute_placement_with_config` 是解释历史，
            // 不算「恢复路径还在用瘦包装」。
            tail[..end]
                .lines()
                .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
                .collect::<Vec<_>>()
                .join("\n")
        };

        for signature in [
            "fn rebuild_host(&mut self, now_tb: Option<Taskbar>)",
            "fn ensure_taskbar(&mut self) -> bool",
        ] {
            let body = method_body(signature);
            assert!(
                body.contains("self.relayout()"),
                "{signature}：恢复路径必须走 relayout()（M-14）"
            );
            assert!(
                !body.contains("compute_placement_with_config("),
                "{signature}：恢复路径不得丢掉 occupied_start / 歌词可见性（M-14）"
            );
        }
        let relayout = method_body("fn relayout(&mut self)");
        assert!(
            relayout.contains("compute_placement_for_with_spacing(")
                && relayout.contains("self.occupied_start")
                && relayout.contains("self.lyrics_wanted()"),
            "relayout() 必须带图标避让与歌词可见性（M-14）"
        );
    }

    // ---- 切歌时封面归属（用户报的「封面不匹配」）----

    fn art(seed: u8) -> meowody_media::Artwork {
        meowody_media::Artwork {
            width: 8,
            height: 8,
            rgba: vec![seed; 8 * 8 * 4],
            accent: [seed, seed, seed],
        }
    }

    #[test]
    fn different_covers_have_different_fingerprints() {
        assert_ne!(
            artwork_fingerprint(&art(1)),
            artwork_fingerprint(&art(2)),
            "两张不同的封面不能算出同一指纹，否则切歌判定失效"
        );
        assert_eq!(
            artwork_fingerprint(&art(7)),
            artwork_fingerprint(&art(7)),
            "同一张封面必须稳定"
        );
    }

    // ---- 设置里的两个显示开关（用户报的「开关是假的」）----

    /// 关掉「显示频谱」/「显示歌词」后不能在 `build_scene` 中继续绘制。
    ///
    /// 真机证据（2026-12-05 22:24）：设置里关掉频谱后配置与日志都正确翻转，
    /// 界面却继续动 —— `build_scene` 里没读开关。这里钉住配置读取与两道门
    /// 在 `build_scene` 里的真实接线（原先只断言恒等函数，属恒真测试）。
    #[test]
    fn display_switches_gate_build_scene() {
        let src = include_str!("session.rs");
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("测试模块之前的源码");
        assert!(prod.contains("let spectrum_on = self.applied_config.spectrum.enabled;"));
        assert!(prod.contains("let lyrics_on = lyrics_config.enabled;"));
        assert!(prod.contains("if should_draw_spectrum(spectrum_on) {"));
        assert!(prod.contains("if !should_draw_lyrics(lyrics_on) {"));
        assert!(prod.contains("if should_draw_lyrics(lyrics_on) {"));
        // 纯函数语义仍保留作为直接覆盖。
        assert!(should_draw_spectrum(true) && !should_draw_spectrum(false));
        assert!(should_draw_lyrics(true) && !should_draw_lyrics(false));
    }

    /// 采集开关必须**真的看设置**。
    ///
    /// 这一条是「关掉频谱但 WASAPI 还在采」这个缺陷的回归测试：`poll_spectrum`
    /// 每 20 Hz 用 `visible && !paused` 重新 `set_active`，把 `apply_settings`
    /// 刚关掉的采集又打开，诊断因此一直报「活动=true」。
    #[test]
    fn spectrum_capture_respects_settings_switch() {
        // 开关关掉 ⇒ 无论可见与否、播放与否，都不采集
        assert!(!spectrum_want_active(true, false, false), "开关关掉时不得采集");
        assert!(
            !spectrum_want_active(true, true, false),
            "开关关掉时不得采集（暂停也同理）"
        );
        assert!(!spectrum_want_active(false, false, false));
        // 开关开着 ⇒ 仍要遵守「不可见 / 已暂停就不采」
        assert!(
            spectrum_want_active(true, false, true),
            "开关开着且可见且在播 ⇒ 必须采集"
        );
        assert!(!spectrum_want_active(false, false, true), "host 不可见就不该耗电");
        assert!(!spectrum_want_active(true, true, true), "暂停冻结（AC-4.5）");
    }

    /// 底边声波删除后：封面柔光仍消费 `bars.levels` 的低频能量（`current_low_energy`），
    /// 所以只要 `media_bar.cover_glow` 开着，即使主频谱关闭也必须继续采集；
    /// 与主频谱所选样式无关；不可见时绝不采集。
    #[test]
    fn cover_glow_keeps_audio_needed_when_spectrum_disabled() {
        let mut cfg = Config::default();
        assert_eq!(cfg.media_bar.scene, MediaBarScene::Stillwater);
        assert!(cfg.media_bar.cover_glow, "默认静水应开启封面柔光");
        assert!(spectrum_audio_needed(&cfg, true));
        cfg.spectrum.enabled = false;
        assert!(
            spectrum_audio_needed(&cfg, true),
            "关掉主频谱但封面柔光仍消费低频能量 ⇒ 仍要采集"
        );
        assert!(!spectrum_audio_needed(&cfg, false), "窗口不可见时绝不采集 / 不请求能量");
        // 与主频谱样式无关：六种样式逐个切，采集需求都不变。
        for style in SpectrumStyle::ALL {
            cfg.spectrum.style = style;
            assert!(
                spectrum_audio_needed(&cfg, true),
                "{style:?}: 主频谱关、柔光开仍需要能量"
            );
        }
        // 主频谱开启时，关掉柔光仍需要能量（主频谱自己的）。
        cfg.spectrum.enabled = true;
        cfg.media_bar.cover_glow = false;
        assert!(spectrum_audio_needed(&cfg, true), "主频谱开着仍需要");
        cfg.spectrum.enabled = false;
        assert!(!spectrum_audio_needed(&cfg, true), "主频谱关 + 柔光关 ⇒ 不需要能量");
        // 只有柔光需要能量（主频谱关 + 柔光开）。
        cfg.media_bar.cover_glow = true;
        assert!(spectrum_audio_needed(&cfg, true), "封面柔光开即需要能量");
        assert!(!spectrum_audio_needed(&cfg, false));
    }

    /// 批次 5：封面 hover 缓动 —— 进入比移出快、20Hz 下 3 / 4 帧落到精确 0/1；
    /// 单调无过冲、可反向中断；减少动效直通；异常输入不污染状态。
    #[test]
    fn cover_hover_step_converges_and_respects_reduced_motion() {
        assert_eq!(cover_hover_target(Some(HitTarget::Cover)), 1.0);
        for t in [
            None,
            Some(HitTarget::Spectrum),
            Some(HitTarget::Background),
            Some(HitTarget::LyricsCurrent),
            Some(HitTarget::LyricsNext),
            Some(HitTarget::Outside),
        ] {
            assert_eq!(cover_hover_target(t), 0.0);
        }
        // 20Hz（50ms/帧）：进入 3 帧内到位，移出 4 帧内到位（150ms / 200ms）。
        let mut h = 0.0;
        let mut in_frames = 0;
        while h < 1.0 && in_frames < 10 {
            h = cover_hover_step(h, true, 50.0, false);
            in_frames += 1;
        }
        assert_eq!(h, 1.0);
        assert!((2..=4).contains(&in_frames), "进入应约 150ms 到位，实际 {in_frames} 帧");
        let mid = cover_hover_step(0.0, true, 50.0, false);
        assert!(mid > 0.0 && mid < 1.0, "第一帧应是中间值而不是硬切: {mid}");
        let mut out_frames = 0;
        while h > 0.0 && out_frames < 10 {
            h = cover_hover_step(h, false, 50.0, false);
            out_frames += 1;
        }
        assert_eq!(h, 0.0);
        assert!(
            out_frames >= in_frames,
            "移出不应快于进入: in={in_frames} out={out_frames}"
        );
        assert!(
            (3..=5).contains(&out_frames),
            "移出应约 200ms 到位，实际 {out_frames} 帧"
        );
        // 单调趋近：中途不会过冲。
        let mut h = 0.0;
        for _ in 0..20 {
            let n = cover_hover_step(h, true, 33.0, false);
            assert!(n >= h && n <= 1.0);
            h = n;
        }
        assert_eq!(h, 1.0);
        // 反向可中断：半途移出立即下降。
        let half = cover_hover_step(0.0, true, 50.0, false);
        let back = cover_hover_step(half, false, 50.0, false);
        assert!(back < half);
        // 减少动效：直通 0/1，不产生中间帧。
        assert_eq!(cover_hover_step(0.0, true, 16.0, true), 1.0);
        assert_eq!(cover_hover_step(1.0, false, 16.0, true), 0.0);
        assert_eq!(cover_hover_step(0.3, true, 0.0, true), 1.0);
        // 异常输入不污染。
        assert_eq!(cover_hover_step(f32::NAN, false, f32::NAN, false), 0.0);
        assert_eq!(cover_hover_step(0.0, true, f32::NAN, false), 0.0);
        assert_eq!(cover_hover_step(0.5, true, -100.0, false), 0.5);
        assert_eq!(cover_hover_step(5.0, true, 50.0, false), 1.0, "越界当前值先夹回 0..1");
        assert_eq!(
            cover_hover_step(0.0, true, 1e9, false),
            1.0,
            "极大 dt 夹到 250ms 后收敛"
        );
    }

    /// 封面 hover 提亮系数：0 ⇒ 原图，1 ⇒ +10%，越界 / 非有限值安全夹取。
    #[test]
    fn cover_hover_boost_is_gentle_and_bounded() {
        assert_eq!(cover_hover_boost(0.0), 1.0);
        assert!((cover_hover_boost(1.0) - 1.10).abs() < 1e-6);
        assert!((cover_hover_boost(0.5) - 1.05).abs() < 1e-6);
        assert_eq!(cover_hover_boost(-1.0), 1.0, "负值不能压暗");
        assert_eq!(cover_hover_boost(9.0), 1.10, "越界夹到 1");
        assert_eq!(cover_hover_boost(f32::NAN), 1.0, "NaN 按未悬停");
        assert_eq!(cover_hover_boost(f32::INFINITY), 1.0, "非有限值按未悬停");
    }

    /// 批次 2：主线程取样间隔随 `sample_hz` 变；默认 20Hz 仍是旧 50ms。
    #[test]
    fn spectrum_poll_interval_follows_sample_hz() {
        assert_eq!(spectrum_poll_interval(20), Duration::from_millis(50));
        assert_eq!(spectrum_poll_interval(5), Duration::from_millis(200));
        assert_eq!(spectrum_poll_interval(30), Duration::from_micros(33_333));
        assert_eq!(spectrum_poll_interval(1), Duration::from_millis(200), "低于 5 夹到 5");
        assert_eq!(
            spectrum_poll_interval(99),
            Duration::from_micros(33_333),
            "高于 30 夹到 30"
        );
        assert_eq!(
            spectrum_poll_interval(0),
            Duration::from_millis(50),
            "未校验的 0 不得除零"
        );
    }

    /// 批次 2 验收「六种样式切换不闪」：所有显示类设置的变更都不得清空当前 bars。
    /// 只有柱数变化（数据结构长度变了）才允许重置。
    #[test]
    fn spectrum_display_changes_do_not_reset_bars() {
        use meowody_core::{SpectrumColorSource, SpectrumStyle};
        let base = Config::default().spectrum;
        let mut changed = base;
        changed.style = SpectrumStyle::Dots;
        changed.height_percent = 55;
        changed.sensitivity_percent = 30;
        changed.sample_hz = 7;
        changed.relative_gain = true;
        changed.color_source = SpectrumColorSource::Cover;
        changed.capture_source = SpectrumCaptureSource::AllApps;
        changed.enabled = !base.enabled;
        assert!(
            !spectrum_band_count_changed(&base, &changed),
            "非柱数变化不得清零频谱柱（否则样式切换会闪空白）"
        );
        changed.band_count = 32;
        assert!(spectrum_band_count_changed(&base, &changed), "柱数变化必须重置长度");
    }

    /// 实验媒体源的 PID 选择：优先文件名主干完全匹配的根进程（最小 PID），
    /// 没有精确匹配时才接受 `find_processes_by_stem` 的包含匹配。
    #[test]
    fn choose_media_pid_prefers_exact_stem_and_root() {
        let c = [
            (9200, "C:\\Apps\\cloudmusic_helper.exe".to_string()),
            (3000, "C:\\Apps\\cloudmusic.exe".to_string()),
            (4100, "C:\\Apps\\cloudmusic.exe".to_string()),
        ];
        assert_eq!(choose_media_pid("cloudmusic", &c), Some(3000));
        let contains_only = [(800, "C:\\Apps\\douyin_launcher.exe".to_string())];
        assert_eq!(choose_media_pid("douyin", &contains_only), Some(800));
        assert_eq!(choose_media_pid("", &c), None);
        assert_eq!(choose_media_pid("missing", &[]), None);
        assert_eq!(media_pid_for_aumid(""), None, "空 AUMID 不能去扫描所有进程");
    }

    // ---- P1-5 封面换曲交叉淡入：决策纯函数 ----

    fn make_art(seed: u8) -> Artwork {
        Artwork {
            width: 2,
            height: 2,
            rgba: vec![seed; 2 * 2 * 4],
            accent: [0, 0, 0],
        }
    }

    fn make_fade(to_key: u64, frames: u32, started_frame: u64, generation: u64) -> CoverFade {
        CoverFade {
            from: make_art(0),
            to: make_art(1),
            to_key,
            frames,
            generation,
            started_frame,
        }
    }

    #[test]
    fn cover_commit_same_key_is_noop() {
        assert_eq!(
            decide_cover_commit(7, 7, None, false, 0),
            CoverCommit::Same,
            "同一张封面不该动"
        );
    }

    #[test]
    fn cover_commit_fade_to_same_target_continues() {
        let fade = make_fade(9, 2, 0, 1);
        assert_eq!(
            decide_cover_commit(5, 9, Some(&fade), true, 100),
            CoverCommit::Cont,
            "正在向目标淡入，不该重开"
        );
    }

    #[test]
    fn cover_commit_mid_fade_short_target_swap() {
        let fade = make_fade(0, 2, 0, 1);
        // 才过了 2 帧 < 最短可见帧数 8 ⇒ 只换目标图，不重开（防连切频闪）
        assert_eq!(decide_cover_commit(5, 1, Some(&fade), true, 2), CoverCommit::SwapTarget);
    }

    #[test]
    fn cover_commit_mid_fade_long_target_restart() {
        let fade = make_fade(0, 2, 0, 1);
        // 已过 8 帧（>= 最短可见）⇒ 以当前混合为起点重开
        assert_eq!(decide_cover_commit(5, 1, Some(&fade), true, 8), CoverCommit::Restart);
    }

    /// 真机回归（2026-12-13）：占位符→真封面必须重开完整淡入，
    /// 不能沿用 SwapTarget 的快结束 frames 导致真封面一帧硬切。
    #[test]
    fn cover_commit_placeholder_to_real_restarts_fade() {
        let ph_key = 0xFFFF_0000_0000_0030u64; // 占位符（48）
        let real_key = 0x3fea_5a32_4c3f_3368u64; // 真实封面 FNV hash
        // 正在向占位符淡入，才过 3 帧（<8，旧逻辑会判 SwapTarget）
        let fade = make_fade(ph_key, 3, 0, 2);
        assert_eq!(
            decide_cover_commit(ph_key, real_key, Some(&fade), true, 3),
            CoverCommit::Restart,
            "占位符→真封面必须重开淡入，否则真封面继承快结束的 frames 一帧硬切"
        );
        // 即便才过 1 帧也要重开（占位符是加载态，不该被当成稳定目标）
        let fade1 = make_fade(ph_key, 1, 0, 2);
        assert_eq!(
            decide_cover_commit(ph_key, real_key, Some(&fade1), true, 1),
            CoverCommit::Restart
        );
    }

    #[test]
    fn cover_commit_real_to_real_still_swap_or_restart_by_time() {
        // 非占位符之间仍按最短可见帧数分流（防连切频闪），不能被新规则误伤。
        let fade = make_fade(2, 3, 0, 2);
        assert_eq!(
            decide_cover_commit(2, 1, Some(&fade), true, 3),
            CoverCommit::SwapTarget,
            "真封面→真封面短间隔仍 SwapTarget"
        );
    }

    #[test]
    fn is_placeholder_key_only_for_ffff_prefix() {
        assert!(is_placeholder_cover_key(0xFFFF_0000_0000_0030));
        assert!(is_placeholder_cover_key(0xFFFF_FFFF_FFFF_FFFF));
        assert!(!is_placeholder_cover_key(0xFFFE_0000_0000_0030)); // 应用图标
        assert!(!is_placeholder_cover_key(0xFFFD_0000_0000_0031)); // 淡入上传 key
        assert!(!is_placeholder_cover_key(0x3fea_5a32_4c3f_3368)); // 真实封面
    }

    #[test]
    fn cover_commit_no_fade_has_shown_starts() {
        assert_eq!(decide_cover_commit(5, 6, None, true, 0), CoverCommit::StartFade);
    }

    #[test]
    fn cover_commit_no_fade_no_shown_direct_upload() {
        // 启动首帧：没有过渡也没有上屏封面 ⇒ 直接上传，不延迟占位符（AC-1.4）
        assert_eq!(decide_cover_commit(5, 6, None, false, 0), CoverCommit::DirectUpload);
    }

    #[test]
    fn cover_fade_mix_is_ease_out_monotone() {
        assert_eq!(cover_fade_mix(0), 0.0);
        assert_eq!(cover_fade_mix(COVER_FADE_FRAMES), 1.0);
        assert!(cover_fade_mix(1) > 0.0 && cover_fade_mix(1) < cover_fade_mix(2));
        // 缓出：中点应已过半；若 <= 0.5 说明退化成线性了（证伪锚点）
        let mid = cover_fade_mix(COVER_FADE_FRAMES / 2);
        assert!(mid > 0.5, "缓出应在中点前已过半，否则是线性: {mid}");
    }

    #[test]
    fn cover_fade_step_generation_mismatch_is_stale() {
        let fade = make_fade(9, 1, 0, 1);
        assert_eq!(step_cover_fade(&fade, 2), CoverFadeStep::Stale);
    }

    #[test]
    fn cover_fade_step_intermediate_is_cont() {
        let fade = make_fade(9, 1, 0, 1);
        match step_cover_fade(&fade, 1) {
            CoverFadeStep::Cont { frames, .. } => assert_eq!(frames, 2),
            other => panic!("中间帧应继续过渡，得到 {other:?}"),
        }
    }

    #[test]
    fn cover_fade_step_last_frame_finishes() {
        let fade = make_fade(9, COVER_FADE_FRAMES - 1, 0, 1);
        match step_cover_fade(&fade, 1) {
            CoverFadeStep::Finish { .. } => {}
            other => panic!("到帧应收敛，得到 {other:?}"),
        }
    }

    /// 真机缺陷回归（2026-12-13）：淡入每帧的 GPU 上传 key 必须**互不相同**。
    ///
    /// 之前所有帧共用一个 `to_key`，被 `GpuContext::set_cover` 的去重挡掉，
    /// 淡入退化成硬切。这里逐帧跑完整淡入，收集每帧的 key，断言：
    /// 1. 全部非零；
    /// 2. 相邻帧不同；
    /// 3. 整段无重复（含 Finish 帧）。
    #[test]
    fn cover_fade_every_frame_has_a_unique_upload_key() {
        let mut keys = Vec::new();
        for f in 0..COVER_FADE_FRAMES {
            let fade = make_fade(9, f, 0, 1);
            match step_cover_fade(&fade, 1) {
                CoverFadeStep::Cont { key, .. } | CoverFadeStep::Finish { key, .. } => keys.push(key),
                CoverFadeStep::Stale => panic!("代际不该过期"),
            }
        }
        assert!(
            keys.iter().all(|&k| k != 0),
            "上传 key 不能为 0（0 是无封面哨兵）: {keys:?}"
        );
        for w in keys.windows(2) {
            assert_ne!(w[0], w[1], "相邻帧 key 必须不同，否则 GPU 去重会把淡入帧丢掉: {keys:?}");
        }
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), keys.len(), "整段淡入的上传 key 不能有重复: {keys:?}");
    }

    /// 不同目标封面的同号帧也不能撞 key（连切场景）。
    #[test]
    fn cover_fade_upload_key_distinguishes_targets() {
        let a = cover_fade_upload_key(12345, 2);
        let b = cover_fade_upload_key(54321, 2);
        assert_ne!(a, b, "不同封面的同号帧不能共用 key");
    }

    /// 接线锁（真机缺陷 2026-12-13 第三环）：`advance_cover_fade` 必须把
    /// `step_cover_fade` 产出的**每帧 key**传给 GPU，不能退回共用 `fade.to_key`。
    ///
    /// 纯函数测试只覆盖到 `step_cover_fade` 产出什么；若接线处把 key 换成
    /// `fade.to_key`，GPU 去重仍会吃掉混合帧、淡入退化硬切，而单测全绿 ——
    /// 这正是「字段设了 ≠ 真的生效」的坑。这里读源码把接线钉死。
    #[test]
    fn advance_cover_fade_wires_step_key_not_to_key() {
        let src = include_str!("session.rs");
        let start = src
            .find("fn advance_cover_fade(&mut self)")
            .expect("找不到 advance_cover_fade");
        let tail = &src[start..];
        // 以下一个方法为界。原先用 295 行之外的无关文档注释（「取一次频谱」）做锚，
        // body 横跨 14 个函数，注释一改就静默扩到文件尾（M-17）。
        let end = tail.find("\n    fn ").unwrap_or(tail.len());
        let body = &tail[..end];
        // 两个分支（Cont / Finish）都必须用 step 的 `key` 上传。
        assert_eq!(
            body.matches("fade.to.height, key)").count(),
            2,
            "Cont 与 Finish 两处 set_cover 都必须传 step 的每帧 key，实际源码：\n{body}"
        );
        assert!(
            !body.contains("fade.to.height, fade.to_key)"),
            "接线退回共用 to_key —— GPU 去重会吃掉淡入帧，实际源码：\n{body}"
        );
    }

    fn make_art_sized(seed: u8, edge: u32) -> Artwork {
        Artwork {
            width: edge,
            height: edge,
            rgba: vec![seed; (edge as usize) * (edge as usize) * 4],
            accent: [0, 0, 0],
        }
    }

    /// 真机缺陷第二环（2026-12-13）：尺寸不等时也必须真混合，不能退回纯 `to`。
    /// 证伪锚点：把 blend_cover_scaled 换回直接 blend_cover → 尺寸不等返回纯 255 → 本测试转红。
    #[test]
    fn blend_cover_scaled_different_sizes_really_blends() {
        let from = make_art_sized(0, 2);
        let to = make_art_sized(255, 4);
        let got = blend_cover_scaled(&from, &to, 0.5);
        assert_eq!(got.len(), 4 * 4 * 4, "输出必须是 to 的纹理尺寸");
        assert!(
            got.iter().all(|&v| v == 127 || v == 128),
            "尺寸不等也必须真混合(~127)，不能退回纯 to(255) 或纯 from(0): {got:?}"
        );
    }

    #[test]
    fn blend_cover_scaled_same_size_matches_blend_cover() {
        let from = make_art_sized(30, 3);
        let to = make_art_sized(90, 3);
        assert_eq!(
            blend_cover_scaled(&from, &to, 0.5),
            blend_cover(&from.rgba, &to.rgba, 0.5),
            "同尺寸应与原 blend_cover 完全一致"
        );
    }

    /// 接线环 1：step_cover_fade 尺寸不等时也要产出混合像素，不是纯 to。
    #[test]
    fn step_cover_fade_blends_across_size_mismatch() {
        let fade = CoverFade {
            from: make_art_sized(0, 2),
            to: make_art_sized(255, 4),
            to_key: 7,
            frames: 0,
            generation: 1,
            started_frame: 0,
        };
        match step_cover_fade(&fade, 1) {
            CoverFadeStep::Cont { pixels, .. } => {
                assert_eq!(pixels.len(), 4 * 4 * 4);
                assert!(
                    pixels.iter().any(|&v| v > 0 && v < 255),
                    "step 必须产出混合像素，不能是纯 to 或纯 from: {pixels:?}"
                );
            }
            other => panic!("应继续过渡，得到 {other:?}"),
        }
    }

    /// 接线环 2（源码锁）：两个 blend 调用点都必须走尺寸归一化版。
    /// 纯函数测不到「调用点换成旧的 blend_cover」，这里把接线钉死。
    #[test]
    fn fade_blend_sites_all_use_scaled_variant() {
        let src = include_str!("session.rs");
        // 只看测试模块之外的生产代码，否则本测试里的断言字符串会自匹配。
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        assert!(
            prod.contains("pixels: blend_cover_scaled(&fade.from, &fade.to, mix)"),
            "step_cover_fade 必须用 blend_cover_scaled"
        );
        assert!(
            prod.contains("blend_cover_scaled(&f.from, &f.to, cover_fade_mix(f.frames))"),
            "Restart 分支必须用 blend_cover_scaled"
        );
        assert!(
            !prod.contains("blend_cover(&fade.from.rgba, &fade.to.rgba, mix)"),
            "step_cover_fade 退回直接 blend_cover：尺寸不等会硬切"
        );
        assert!(
            !prod.contains("blend_cover(&f.from.rgba, &f.to.rgba, cover_fade_mix(f.frames))"),
            "Restart 分支退回直接 blend_cover：尺寸不等会硬切"
        );
    }

    // ---- 批次 6（封面偶发错位）：GPU 设备重建后必须作废封面上传簿记 ----

    /// 根因复现（纯决策层）：
    ///
    /// GPU 设备丢失后 `poll_gpu` 会用 `GpuContext::new()` 换掉 `self.gpu`。新设备的
    /// 封面纹理是 1×1 白图、`gpu.cover_key == 0`，但主线程的封面簿记（`cover_key` /
    /// `cover_shown` / `cover_fade`）还停在旧设备上。若不作废：
    /// - `sync_cover` 用当前快照算出的 key == 旧 `cover_key` ⇒ `decide_cover_commit`
    ///   返回 `Same` ⇒ **不再调 `gpu.set_cover`** ⇒ 新设备永远收不到图；
    /// - `build_scene` 见 `cover_key != 0` 仍按 `NEUTRAL_TINT` 把新设备的 1×1 白纹理
    ///   画进 `cover_draw` ⇒ 封面位置是一块白方块，直到下次换歌（key 变）才自愈。
    ///
    /// 这里把两条路径都钉在纯函数上：旧簿记（未作废）⇒ `Same`（跳过重传）；
    /// `forget_cover_upload` 后的四项归零值（cover_key=0、fade=None、shown=None）⇒
    /// `DirectUpload`（下一拍立即重传当前快照）。
    #[test]
    fn gpu_rebuild_without_forgetting_cover_bookkeeping_skips_reupload() {
        let art = make_art_sized(9, 2);
        let key = artwork_fingerprint(&art);
        assert_ne!(key, 0);

        // 不作废簿记：主线程 cover_key 还是旧图的 key，sync_cover 会以为「已上传」。
        assert_eq!(
            decide_cover_commit(key, key, None, true, 100),
            CoverCommit::Same,
            "未作废簿记时 key 相等 ⇒ 决策 Same ⇒ 新 GPU 永远收不到封面（白块根因）"
        );
        // 占位符同理：重建前若正显示占位符，旧 cover_key 也正好等于 placeholder key。
        let ph_key = placeholder_fingerprint(96, true);
        assert_eq!(decide_cover_commit(ph_key, ph_key, None, true, 100), CoverCommit::Same);

        // forget_cover_upload 之后（cover_key=0, cover_fade=None, cover_shown=None）：
        // 真封面与占位符都必须走 DirectUpload 立即重传。
        assert_eq!(
            decide_cover_commit(0, key, None, false, 100),
            CoverCommit::DirectUpload,
            "作废簿记后必须立即重传当前快照"
        );
        assert_eq!(
            decide_cover_commit(0, ph_key, None, false, 100),
            CoverCommit::DirectUpload,
            "无封面曲目在重建后也必须重传占位符"
        );
        // 淡入中途重建：fade 被清掉后同样不再被旧 generation 的过渡拖着走。
        let stale_fade = CoverFade {
            from: make_art_sized(0, 2),
            to: make_art_sized(255, 2),
            to_key: key,
            frames: 2,
            generation: 7,
            started_frame: 0,
        };
        assert_eq!(
            decide_cover_commit(0, key, Some(&stale_fade), false, 100),
            CoverCommit::Cont
        );
        assert_eq!(
            decide_cover_commit(0, key, None, false, 100),
            CoverCommit::DirectUpload,
            "forget_cover_upload 清掉 cover_fade 后，淡入中途重建也走立即重传"
        );
    }

    /// 接线锁（源码扫描）：`poll_gpu` 的 `Ok(gpu)` 分支必须换完 `self.gpu` 后依次
    /// 作废背景与封面的上传簿记；`forget_cover_upload` 必须把四项封面簿记全部清掉。
    /// 纯函数测试证明「作废后决策正确」，这条锁证明「重建路径真的调了作废」。
    #[test]
    fn gpu_rebuild_forgets_cover_upload_bookkeeping() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let start = prod.find("fn poll_gpu(&mut self)").expect("找不到 poll_gpu");
        let tail = &prod[start..];
        let end = tail.find("\n    fn ").expect("找不到 poll_gpu 之后的下一个函数");
        let body = &tail[..end];
        let ok = body.find("Ok(gpu) =>").expect("poll_gpu 少了 Ok(gpu) 分支");
        let err = body.find("Err(e) =>").expect("poll_gpu 少了 Err 分支");
        let ok_branch = &body[ok..err];
        let assign = ok_branch.find("self.gpu = gpu;").expect("Ok 分支必须先接管新 gpu");
        let backdrop = ok_branch
            .find("self.backdrop_cache.forget_upload();")
            .expect("GPU 重建后未作废背景上传簿记");
        let cover = ok_branch
            .find("self.forget_cover_upload();")
            .expect("GPU 重建后未作废封面上传簿记（批次 6 根因：白块封面直到下次换歌）");
        let reupload = ok_branch
            .find("self.sync_cover();")
            .expect("作废簿记后必须立刻 sync_cover：poll_gpu 之后同一轮就可能 tick 出帧");
        assert!(
            assign < backdrop && backdrop < cover && cover < reupload,
            "调用顺序必须是：接管新 gpu → 作废背景簿记 → 作废封面簿记 → 立即重传封面\n{ok_branch}"
        );

        let fstart = prod
            .find("fn forget_cover_upload(&mut self)")
            .expect("找不到 forget_cover_upload");
        let ftail = &prod[fstart..];
        let fend = ftail
            .find("\n    fn ")
            .expect("找不到 forget_cover_upload 之后的下一个函数");
        let fbody = &ftail[..fend];
        for needle in [
            "self.cover_key = 0;",
            "self.cover_fade = None;",
            "self.cover_shown = None;",
            "self.cover_gen = self.cover_gen.wrapping_add(1);",
        ] {
            assert!(
                fbody.contains(needle),
                "forget_cover_upload 少了 `{needle}`（清不干净：key 不清仍 Same；shown/fade 不清会拿旧图开淡入）\n{fbody}"
            );
        }
    }

    // ---- P1-6 暂停 scrim 测试 ----

    /// 状态机：暂停 → 2 帧淡入 → 静止满浓度 → 恢复 → 2 帧淡出 → 清空。
    #[test]
    fn scrim_state_fades_in_and_out_and_settles() {
        let mut s = ScrimState::Clear;
        assert_eq!(s.alpha(), 0, "播放态不该有遮罩");
        assert!(!s.animating());
        // 暂停：2 个过渡帧浓度递增
        s = s.step(true); // FadingIn(2) → step1 → 20
        let a1 = s.alpha();
        assert!(s.animating());
        s = s.step(true); // FadingIn(1) → step2 → 40
        let a2 = s.alpha();
        assert!(s.animating());
        assert!(a1 < a2, "浓度必须递增: {a1} -> {a2}");
        // 第三帧收敛到满（2 个过渡帧 + 收敛帧）
        s = s.step(true);
        assert_eq!(s, ScrimState::Dimmed, "过渡后应收敛到静止满浓度");
        assert!(!s.animating(), "静止遮罩必须能停帧（AC-NF1.1）");
        assert_eq!(s.alpha(), SCRIM_ALPHA);
        // 保持暂停：不再变化（0 帧成本）
        s = s.step(true);
        assert_eq!(s, ScrimState::Dimmed);
        assert_eq!(s.alpha(), SCRIM_ALPHA);
        // 恢复：逐帧下降
        s = s.step(false);
        let d1 = s.alpha();
        assert!(s.animating());
        s = s.step(false);
        let d2 = s.alpha();
        s = s.step(false);
        assert_eq!(s, ScrimState::Clear, "过渡后应收敛到清空");
        assert_eq!(s.alpha(), 0);
        assert!(d1 > d2 && d2 > 0, "淡出浓度应递减: {d1} -> {d2}");
        assert!(!s.animating());
    }

    /// v2.1：v2.1 目标翻转从当前 level 连续趋近（反向不跳变，不许半浓度冻住）。
    #[test]
    fn scrim_state_target_flip_approaches_from_current_level() {
        let mut s = ScrimState::Clear.step(true); // FadingIn(2) → alpha 20
        let before = s.alpha();
        s = s.step(false);
        assert_eq!(s, ScrimState::FadingOut(1), "淡入中恢复应转同 level 的淡出");
        assert_eq!(s.alpha(), before, "反向首帧 level 必须连续（20 → 20）");
        assert_eq!(s.step(false), ScrimState::Clear);

        let mut s = ScrimState::Dimmed.step(false); // FadingOut(2) → alpha 40
        let before = s.alpha();
        s = s.step(true);
        assert_eq!(s, ScrimState::FadingIn(1), "淡出中再暂停应转同 level 的淡入");
        assert_eq!(s.alpha(), before, "反向首帧 level 必须连续（40 → 40）");
        assert_eq!(s.step(true), ScrimState::Dimmed);
    }

    /// 接线锁：build_scene 必须先画封面、再画 scrim（scrim 盖在封面上让暂停态变暗）。
    /// 顺序错了（scrim 被封面盖住）肉眼能看出来，但单测看不见 —— 这里读源码把顺序钉死。
    /// 用户 2026-12-14 删了进度环，所以本测试不再钉「scrim < 环」，改钉「封面 < scrim」
    /// 且生产代码里不再有任何进度环绘制。
    #[test]
    fn scrim_is_painted_after_cover_and_ring_is_gone() {
        let src = include_str!("session.rs");
        // 只看测试模块之外的生产代码，否则本测试里的断言字符串会自匹配。
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        // 守卫必须在：静止播放（alpha=0）时 scrim 不能被调用（零开销）。
        // 证伪锚点：把 `if scrim_alpha > 0` 改成 `if false` 会红。
        assert!(
            prod.contains("if scrim_alpha > 0 {"),
            "scrim 绘制丢了 alpha>0 守卫 —— 静止播放也会画遮罩"
        );
        // v2.1 B4：封面/遮罩改用浮点边界版（悬停上浮不再提前取整）。
        let norm = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace() && *c != ',').collect() };
        let prod_norm = norm(prod);
        let cover = prod_norm.find("scene.push_image_boost_f32(").expect("封面绘制");
        let scrim = prod_norm
            .find(&norm(
                "scene.push_round_rect_f32(cover_x0, cover_y0, cover_x1, cover_y1, radius, theme.surface.with_alpha(scrim_alpha))",
            ))
            .expect("scrim 绘制（圆角矩形）");
        assert!(
            cover < scrim,
            "绘制顺序应为 封面 < scrim，实际 cover={cover} scrim={scrim}"
        );
        // 封面不再旋转：生产代码里不许再有 push_image_rotated。
        assert!(
            !prod.contains("push_image_rotated(l.cover"),
            "封面仍在旋转 —— 用户要求删掉旋转"
        );
        // 进度环已删除：生产代码里不许再画 progress_track 环。
        assert!(
            !prod.contains("theme.progress_track"),
            "进度环仍在绘制 —— 用户要求删掉进度条"
        );
    }

    /// v2.1 §2.3 接线锁：busy 谓词单点化，三处入口都走 `self.busy()`；
    /// 且 `busy()` 包含 scrim / lyric / hover / backdrop / style 等全部动画项。
    #[test]
    fn scrim_animating_is_wired_into_unified_busy() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        assert_eq!(
            prod.matches("|| self.scrim_animating()").count(),
            1,
            "scrim_animating 只应在统一 busy() 谓词里出现一次"
        );
        assert!(
            prod.matches("self.busy()").count() >= 3,
            "run / next_wake_interval / menu_pump 都应调用统一 busy()"
        );
        // 隐藏态：视觉动画与 playing 不再保活；save_pending / needs_redraw 仍保活。
        assert!(!busy_now(false, false, true, true, true, false), "隐藏态视觉项不得保活");
        assert!(busy_now(false, false, true, true, true, true), "save_pending 必须保活");
        assert!(
            busy_now(false, true, false, false, false, false),
            "dirty 必须保活到清脏"
        );
        assert!(busy_now(true, false, true, false, false, false), "可见播放必须保活");
        // 隐藏 tick 必须清脏 + snap 过渡（否则 needs_redraw 永真 → 20 Hz 空转）。
        let tick_start = prod.find("fn tick(&mut self)").expect("tick");
        let tick_tail = &prod[tick_start..];
        let tick_end = tick_tail
            .find("\n    fn ")
            .map(|i| tick_start + i)
            .unwrap_or(prod.len());
        let tick_body = &prod[tick_start..tick_end];
        assert!(tick_body.contains("self.needs_redraw = false;"), "隐藏分支必须清脏");
        assert!(
            tick_body.contains("self.lyric_motion.reset();"),
            "隐藏分支必须 snap 歌词过渡"
        );
        assert!(
            tick_body.contains("self.hover_time.reset();"),
            "隐藏分支必须清 hover 计时"
        );
    }

    /// 批次 1 第 19 项：诊断能看出每一行是「被过滤」还是「被保留」。
    #[test]
    fn diagnostics_lists_every_lyric_line_decision() {
        let bundle = LyricsBundle {
            line_decisions: vec![
                meowody_lyrics::LineDecision {
                    start_ms: 0,
                    text: "作词：张三".into(),
                    kind: meowody_lyrics::LineDecisionKind::FilteredCredit,
                },
                meowody_lyrics::LineDecision {
                    start_ms: 1200,
                    text: "暂无歌词".into(),
                    kind: meowody_lyrics::LineDecisionKind::FilteredPlaceholder,
                },
                meowody_lyrics::LineDecision {
                    start_ms: 2000,
                    text: "真歌词".into(),
                    kind: meowody_lyrics::LineDecisionKind::Kept,
                },
            ],
            ..Default::default()
        };
        let text = lyrics_line_diagnostics(&bundle);
        assert!(text.contains("歌词逐行判定"), "{text}");
        assert!(text.contains("[过滤:署名]"), "{text}");
        assert!(text.contains("作词：张三"), "被过滤的原文也要可见：{text}");
        assert!(text.contains("[过滤:占位]"), "{text}");
        assert!(text.contains("[保留]"), "{text}");
        assert!(text.contains("真歌词"), "{text}");
    }

    /// 批次 1 第 15/16 项：渲染层确实按开关净化当前行，而不是只有过滤函数单测。
    #[test]
    fn build_lyrics_honors_kana_and_bracket_hide_toggles() {
        use meowody_lyrics::lrc::{Line, Lyrics};

        let lyrics = Lyrics {
            lines: vec![Line {
                start: Duration::ZERO,
                end: Duration::from_secs(5),
                text: "君のことが好き（きゅん）（Yeah）".into(),
                words: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let bundle = LyricsBundle {
            lyrics,
            ..Default::default()
        };
        let (layout, _) = compute_layout_with_report(&LayoutInput {
            lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
            lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
            edge: TaskbarEdge::Bottom,
            dpi: 96,
            host_len_px: 480,
            host_thickness_px: 48,
            lyrics_visible: true,
            spacing: Default::default(),
        });
        let render = |display: LyricsDisplayOptions| {
            let mut scene = Scene::new(480, 48);
            build_lyrics(
                &mut scene,
                layout,
                Theme::DARK,
                96,
                raw_for_lyric_time(1000),
                &bundle,
                false,
                meowody_core::lyric_font_px(96),
                display,
            );
            scene.texts.iter().map(|t| t.text.clone()).collect::<String>()
        };

        let default_text = render(LyricsDisplayOptions::default());
        assert!(!default_text.contains("きゅん"), "默认隐藏假名注音：{default_text}");
        assert!(default_text.contains("Yeah"), "默认保留普通括号内容：{default_text}");

        let no_kana = render(LyricsDisplayOptions {
            hide_kana_annotations: false,
            hide_bracket_annotations: false,
        });
        assert!(no_kana.contains("きゅん"), "关闭假名隐藏后应显示：{no_kana}");

        let all_hidden = render(LyricsDisplayOptions {
            hide_kana_annotations: true,
            hide_bracket_annotations: true,
        });
        assert!(!all_hidden.contains("Yeah"), "开启括号隐藏后应移除：{all_hidden}");
        assert!(!all_hidden.contains("きゅん"), "{all_hidden}");
    }

    // =========================================================================
    // 批次 3：歌词文字层（3a 软逐字擦亮 + 3b 对齐 / 居中）
    // =========================================================================
    mod batch3_lyrics {
        use super::*;
        use meowody_core::appearance::{LyricInk, MotionTier};
        use meowody_core::{LyricAlignment, LyricColorPreset, LyricsConfig, LyricsKaraokeConfig};
        use meowody_lyrics::TrackIdentity;
        use meowody_lyrics::lrc::{Line, Lyrics, Word};

        const DPI: u32 = 96;
        const HOST_LEN: u32 = 480;
        const HOST_THICK: u32 = 48;
        /// 测试传入的 `at_ms` 是**希望歌词查表看到的有效时间**（即 LRC 位置）。
        /// 生产查表会加 `LYRIC_LOOKUP_LEAD` 提前量，这里统一把测试的原始位置减掉它，
        /// 使 `lyric_lookup_at(raw) == at_ms`；不再有旧的 300ms 整体延迟。
        fn test_lyric_raw_ms(at_ms: u64) -> u64 {
            at_ms.saturating_sub(LYRIC_LOOKUP_LEAD.as_millis() as u64)
        }

        fn word(start_ms: u64, end_ms: u64, chars: usize) -> Word {
            Word {
                start: Duration::from_millis(start_ms),
                end: Duration::from_millis(end_ms),
                text: "x".repeat(chars.max(1)),
            }
        }

        fn line(start_ms: u64, end_ms: u64, text: &str, words: Option<Vec<Word>>) -> Line {
            Line {
                start: Duration::from_millis(start_ms),
                end: Duration::from_millis(end_ms),
                text: text.to_string(),
                words,
                ..Default::default()
            }
        }

        /// `chars` 个字、每字 `step_ms` 毫秒，从 `start_ms` 开始逐字给词。
        fn worded_line(start_ms: u64, chars: usize, step_ms: u64, text: &str) -> Line {
            let words: Vec<Word> = (0..chars)
                .map(|i| word(start_ms + i as u64 * step_ms, start_ms + (i as u64 + 1) * step_ms, 1))
                .collect();
            line(start_ms, start_ms + chars as u64 * step_ms, text, Some(words))
        }

        /// 十个字、每字一秒（`start_ms..start_ms+10s`）：`word_progress = 行内秒数 / 10`。
        fn ten_word_line(start_ms: u64, text: &str) -> Line {
            worded_line(start_ms, 10, 1000, text)
        }

        fn bundle_with(track: &str, lines: Vec<Line>) -> LyricsBundle {
            LyricsBundle {
                lyrics: Lyrics {
                    lines,
                    ..Default::default()
                },
                identity: TrackIdentity::new(Some(track.to_string()), track, ""),
                ..Default::default()
            }
        }

        fn layout_for(edge: TaskbarEdge) -> LayoutOutput {
            layout_for_spacing(edge, meowody_core::LyricsSpacingConfig::default())
        }

        fn layout_for_spacing(edge: TaskbarEdge, spacing: meowody_core::LyricsSpacingConfig) -> LayoutOutput {
            let (layout, _) = compute_layout_with_report(&LayoutInput {
                lyric_cur_epx: meowody_core::LYRIC_CUR_EPX,
                lyric_next_epx: meowody_core::LYRIC_NEXT_EPX,
                edge,
                dpi: DPI,
                host_len_px: HOST_LEN as i32,
                host_thickness_px: HOST_THICK as i32,
                lyrics_visible: true,
                spacing,
            });
            layout
        }

        fn scene_for(edge: TaskbarEdge) -> Scene {
            match edge {
                TaskbarEdge::Bottom | TaskbarEdge::Top => Scene::new(HOST_LEN, HOST_THICK),
                TaskbarEdge::Left | TaskbarEdge::Right => Scene::new(HOST_THICK, HOST_LEN),
            }
        }

        /// 生产风格：取自默认 `LyricsConfig`（擦亮开、feather 10%、左对齐、animate_centering=true）。
        ///
        /// 整列换行过渡在图里是跨帧状态，旧 3a/3b 用例多数按「每次调用立刻在目标行」断言；
        /// 因此测试默认沿用关闭过渡的样式（与兼容壳的口径一致）。批次 4b 的测试用
        /// [`transition_style`] 显式打开。
        fn prod_style() -> LyricsStyleOptions {
            let mut style = LyricsStyleOptions::from(&LyricsConfig::default());
            style.motion.transition_enabled = false;
            style
        }

        /// 批次 4b：生产默认样式 + 开启整列换行过渡。
        fn transition_style() -> LyricsStyleOptions {
            let mut style = prod_style();
            style.motion.transition_enabled = true;
            style
        }

        fn off_style() -> LyricsStyleOptions {
            let mut s = prod_style();
            s.karaoke.enabled = false;
            s
        }

        fn ink_dark() -> LyricInk {
            meowody_core::appearance::lyric_ink(true)
        }

        fn rgba(ink: meowody_core::appearance::Rgba) -> Rgba8 {
            ink.into()
        }

        fn cur_px() -> f32 {
            meowody_core::lyric_font_px(DPI).0 as f32
        }

        fn next_px() -> f32 {
            meowody_core::lyric_font_px(DPI).1 as f32
        }

        fn gap_px() -> f32 {
            meowody_core::px_from_epx(meowody_core::LYRIC_MAIN_GAP_EPX, DPI) as f32
        }

        /// 横排单行居中时当前行沿 y 的目标位移（与实现同一公式，测试独立重算）。
        fn horizontal_center_shift(layout: &LayoutOutput) -> i32 {
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let lo = cur.y.min(next.y);
            let hi = cur.bottom().max(next.bottom());
            ((lo + hi) as f32 / 2.0 - (cur.y as f32 + cur.h as f32 / 2.0)).round() as i32
        }

        /// 竖排单行居中时当前行沿 x 的目标位移。
        fn vertical_center_shift(layout: &LayoutOutput) -> i32 {
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let lo = cur.x.min(next.x);
            let hi = cur.right().max(next.right());
            ((lo + hi) as f32 / 2.0 - (cur.x as f32 + cur.w as f32 / 2.0)).round() as i32
        }

        #[allow(clippy::too_many_arguments)]
        fn render_at_display(
            edge: TaskbarEdge,
            bundle: &LyricsBundle,
            at_ms: u64,
            playing: bool,
            display: LyricsDisplayOptions,
            style: LyricsStyleOptions,
            motion: &mut LyricsMotion,
            now: Instant,
            tier: MotionTier,
        ) -> Scene {
            let mut scene = scene_for(edge);
            build_lyrics_with_motion(
                &mut scene,
                layout_for(edge),
                Theme::DARK,
                DPI,
                Duration::from_millis(test_lyric_raw_ms(at_ms)),
                bundle,
                playing,
                meowody_core::lyric_font_px(DPI),
                display,
                style,
                &PosterFallback::default(),
                motion,
                now,
                tier,
            );
            scene
        }

        #[allow(clippy::too_many_arguments)]
        fn render_at(
            edge: TaskbarEdge,
            bundle: &LyricsBundle,
            at_ms: u64,
            playing: bool,
            style: LyricsStyleOptions,
            motion: &mut LyricsMotion,
            now: Instant,
            tier: MotionTier,
        ) -> Scene {
            render_at_display(
                edge,
                bundle,
                at_ms,
                playing,
                LyricsDisplayOptions::default(),
                style,
                motion,
                now,
                tier,
            )
        }

        /// 与 [`render_at`] 相同，但带上真实的**海报兜底**（无歌词时的歌名 / 歌手）。
        /// P1-4 的真实链路「旧歌词 → 清空（海报兜底）→ 新歌词」必须走这个入口。
        #[allow(clippy::too_many_arguments)]
        fn render_at_poster(
            edge: TaskbarEdge,
            bundle: &LyricsBundle,
            at_ms: u64,
            playing: bool,
            style: LyricsStyleOptions,
            fallback: &PosterFallback,
            motion: &mut LyricsMotion,
            now: Instant,
            tier: MotionTier,
        ) -> Scene {
            let mut scene = scene_for(edge);
            build_lyrics_with_motion(
                &mut scene,
                layout_for(edge),
                Theme::DARK,
                DPI,
                Duration::from_millis(test_lyric_raw_ms(at_ms)),
                bundle,
                playing,
                meowody_core::lyric_font_px(DPI),
                LyricsDisplayOptions::default(),
                style,
                fallback,
                motion,
                now,
                tier,
            );
            scene
        }

        /// 画面里是否存在 alpha **严格介于 0–1**（`0 < a < 255`）的文字。
        ///
        /// 注意不能直接拿它当「有中间帧」的判据：第二行（未唱色）稳态本来就不是 255，
        /// 所以调用方必须同时断言具体颜色（`alpha_scaled(...)`）才算数。
        fn has_intermediate_alpha(scene: &Scene) -> bool {
            scene.texts.iter().any(|t| t.color.a > 0 && t.color.a < 255)
        }

        fn current_item<'a>(scene: &'a Scene, text: &str) -> &'a meowody_render::TextItem {
            scene.texts.iter().find(|t| t.text == text).unwrap_or_else(|| {
                panic!(
                    "找不到当前行「{text}」，实际 {:?}",
                    scene.texts.iter().map(|t| &t.text).collect::<Vec<_>>()
                )
            })
        }

        // ---- 3a：颜色 / 不透明度解析 ----

        #[test]
        fn karaoke_colors_resolve_presets_and_absolute_opacity() {
            // 批次 8 解耦：默认 White/White/100/80 ⇒ lit 满强度白、rest a204
            //（恰好保持旧深色主题观感，见 Default 文档）。
            let def = resolve_lyric_karaoke_colors(&LyricsKaraokeConfig::default());
            assert_eq!(def.lit, Rgba8::rgba(255, 255, 255, 255));
            assert_eq!(def.rest, Rgba8::rgba(255, 255, 255, 204));

            // 预设覆盖 RGB，alpha 是绝对百分比换算：解析结果与主题无关。
            let c = LyricsKaraokeConfig {
                lit_color: LyricColorPreset::WarmGold,
                rest_color: LyricColorPreset::SkyBlue,
                lit_opacity: 100,
                rest_opacity: 80,
                ..Default::default()
            };
            let got = resolve_lyric_karaoke_colors(&c);
            assert_eq!(got.lit, Rgba8::rgba(0xFF, 0xD1, 0x66, 255));
            assert_eq!(got.rest, Rgba8::rgba(0x7C, 0xC4, 0xFF, 204));

            let c = LyricsKaraokeConfig {
                lit_color: LyricColorPreset::Rose,
                rest_color: LyricColorPreset::Black,
                lit_opacity: 50,
                rest_opacity: 30,
                ..Default::default()
            };
            let got = resolve_lyric_karaoke_colors(&c);
            assert_eq!(got.lit, Rgba8::rgba(0xFF, 0x9B, 0xB3, 128));
            assert_eq!(got.rest, Rgba8::rgba(0x1C, 0x1C, 0x1C, 77)); // 76.5 → 77

            // 批次 8：两层都拉 100% 就是同一个纯色 —— 旧「相对主题缩放」的规避
            // 不再需要（未唱层默认 80%，层级由默认档与 UI 七级选项保证）；
            // 用户显式选择压平时尊重其选择。
            let both_full = LyricsKaraokeConfig {
                lit_color: LyricColorPreset::White,
                rest_color: LyricColorPreset::White,
                lit_opacity: 100,
                rest_opacity: 100,
                ..Default::default()
            };
            let got = resolve_lyric_karaoke_colors(&both_full);
            assert_eq!(got.lit, got.rest);
            assert_eq!(got.lit, Rgba8::rgba(255, 255, 255, 255));

            // 百分比 → alpha 的取整边界（round 而不是 floor）。
            assert_eq!(scale_lyric_opacity_alpha(0), 0);
            assert_eq!(scale_lyric_opacity_alpha(1), 3); // 2.55 → 3
            assert_eq!(scale_lyric_opacity_alpha(50), 128); // 127.5 → 128
            assert_eq!(scale_lyric_opacity_alpha(80), 204);
            assert_eq!(scale_lyric_opacity_alpha(100), 255);
            assert_eq!(scale_lyric_opacity_alpha(101), 255, "越界百分比夹到 100%");
        }

        #[test]
        fn horizontal_soft_karaoke_wires_progress_colors_and_feather() {
            // 一行十字、每字 1s；内部 at = 5s ⇒ 原始进度 0.5。
            let bundle = bundle_with("t-soft", vec![ten_word_line(0, "一二三四五六七八九十")]);
            let style = LyricsStyleOptions {
                karaoke: LyricsKaraokeConfig {
                    enabled: true,
                    feather_percent: 20,
                    lit_color: LyricColorPreset::WarmGold,
                    rest_color: LyricColorPreset::SkyBlue,
                    lit_opacity: 80,
                    rest_opacity: 40,
                },
                ..Default::default()
            };
            let mut motion = LyricsMotion::default();
            let scene = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                5000,
                false,
                style,
                &mut motion,
                Instant::now(),
                MotionTier::Full,
            );
            let cur = current_item(&scene, "一二三四五六七八九十");
            // 首帧（即使 playing=false）⇒ snap 到原始进度 0.5。
            assert_eq!(cur.lit_fraction, Some(0.5));
            assert_eq!(cur.karaoke_soft_em, 0.20, "feather_percent=20 ⇒ 0.20em");
            assert_eq!(
                cur.lit_color,
                Rgba8::rgba(0xFF, 0xD1, 0x66, 204),
                "lit 预设 + 80% alpha"
            );
            // 批次 8 解耦：不透明度为绝对百分比，40% ⇒ round(40×2.55)=102（不再相对主题缩放）。
            assert_eq!(
                cur.color,
                Rgba8::rgba(0x7C, 0xC4, 0xFF, 102),
                "rest 预设 + 40% 绝对强度"
            );
            assert_eq!(cur.align_ratio, Some(0.0), "默认左对齐");
        }

        #[test]
        fn next_line_follows_configured_rest_color_and_opacity() {
            // 批次 8 修复：下一句（第二行）与当前句未唱部分共用「未唱颜色 + 未唱不透明度」，
            // 不再固定用主题 next 色（用户反馈：改歌词颜色只对当前句生效，下一句不生效）。
            let bundle = bundle_with(
                "t-next-line-color",
                vec![
                    ten_word_line(0, "一二三四五六七八九十"),
                    line(10_000, 20_000, "下一行歌词", None),
                ],
            );
            let want_rest = resolve_lyric_color_preset(LyricColorPreset::Rose, 50);
            let want_lit = resolve_lyric_color_preset(LyricColorPreset::WarmGold, 100);
            assert_ne!(
                want_rest,
                Rgba8::rgba(255, 255, 255, 204),
                "前提：rest 配置确实不是默认白 80%"
            );

            let mut style = prod_style();
            style.karaoke.lit_color = LyricColorPreset::WarmGold;
            style.karaoke.lit_opacity = 100;
            style.karaoke.rest_color = LyricColorPreset::Rose;
            style.karaoke.rest_opacity = 50;
            let mut motion = LyricsMotion::default();
            let scene = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                5000,
                true,
                style,
                &mut motion,
                Instant::now(),
                MotionTier::Full,
            );
            let cur = current_item(&scene, "一二三四五六七八九十");
            let next = current_item(&scene, "下一行歌词");
            assert_eq!(cur.color, want_rest, "当前行未唱部分 = 未唱配置");
            assert_eq!(cur.lit_color, want_lit, "已唱色只作用当前行已唱部分");
            assert_eq!(next.color, want_rest, "下一行 = 未唱颜色 + 未唱不透明度");
            assert_eq!(next.lit_color, next.color, "下一行没有擦亮槽");

            // 只改未唱颜色（不透明度不变）→ 下一行跟着变。
            let mut style_mint = prod_style();
            style_mint.karaoke.rest_color = LyricColorPreset::Mint;
            style_mint.karaoke.rest_opacity = 50;
            let mut motion = LyricsMotion::default();
            let scene_mint = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                5000,
                true,
                style_mint,
                &mut motion,
                Instant::now(),
                MotionTier::Full,
            );
            assert_eq!(
                current_item(&scene_mint, "下一行歌词").color,
                resolve_lyric_color_preset(LyricColorPreset::Mint, 50),
                "改未唱颜色 → 下一行跟着变"
            );

            // 只改未唱不透明度 → 下一行 alpha 跟着变（绝对百分比，30% ⇒ round(76.5)=77）。
            let mut style_30 = prod_style();
            style_30.karaoke.rest_opacity = 30;
            let mut motion = LyricsMotion::default();
            let scene_30 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                5000,
                true,
                style_30,
                &mut motion,
                Instant::now(),
                MotionTier::Full,
            );
            assert_eq!(
                current_item(&scene_30, "下一行歌词").color,
                Rgba8::rgba(255, 255, 255, 77),
                "未唱 30% → 下一行 alpha 77"
            );

            // 浅色主题同样跟随未唱配置（解耦后不再回落主题 next 黑 a179）。
            let mut style_light = prod_style();
            style_light.karaoke.rest_color = LyricColorPreset::SkyBlue;
            style_light.karaoke.rest_opacity = 70;
            let mut motion = LyricsMotion::default();
            let scene_light = render_with_light_theme(&bundle, 5000, style_light, &mut motion);
            assert_eq!(
                current_item(&scene_light, "下一行歌词").color,
                resolve_lyric_color_preset(LyricColorPreset::SkyBlue, 70),
                "浅底下一行也跟随未唱色（解耦）"
            );
        }

        // ---- 3a：关闭擦亮 / 高对比 ----

        #[test]
        fn karaoke_switch_off_draws_plain_ink_and_keeps_raw_anchor_scroll() {
            let plain = rgba(ink_dark().plain);
            let base = Instant::now();

            // (1) 横排长行：30 字 × 1s，内部 at=15s ⇒ 原始进度 0.5 ⇒ 锚点滚动仍生效。
            let long_text: String = (0..30).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
            let hb = bundle_with("t-off-h", vec![worded_line(0, 30, 1000, &long_text)]);
            let hl = layout_for(TaskbarEdge::Bottom);
            let mut hm = LyricsMotion::default();
            let hs = render_at(
                TaskbarEdge::Bottom,
                &hb,
                15_000,
                true,
                off_style(),
                &mut hm,
                base,
                MotionTier::Full,
            );
            let hc = current_item(&hs, &long_text);
            assert_eq!(hc.lit_fraction, None, "关闭擦亮 ⇒ 不调用 with_karaoke");
            assert_eq!(hc.karaoke_soft_em, 0.0, "关闭擦亮 ⇒ 不带 feather");
            assert_eq!(hc.color, plain, "当前行整行 plain ink");
            assert_eq!(hc.lit_color, hc.color, "无擦亮时 lit_color 不得残留配置色");
            let h_content = vertical_content_len(&long_text, cur_px(), DPI);
            let want_h_scroll = anchored_scroll(0.5, h_content, hl.lyrics_cur.w as f32);
            assert!(want_h_scroll > 0.0, "前提：30 字长行要滚");
            assert!(
                (hc.scroll_px - want_h_scroll).abs() < 0.01,
                "关闭擦亮后横排锚点滚动必须仍按原始逐字进度：{} vs {}",
                hc.scroll_px,
                want_h_scroll
            );

            // (2) 竖排长行：关闭擦亮后仍按原始逐字进度做锚点滚动（首格下标与公式一致）。
            let vb = bundle_with("t-off-v", vec![worded_line(0, 30, 1000, &long_text)]);
            let vl = layout_for(TaskbarEdge::Left);
            let mut vm = LyricsMotion::default();
            let vs = render_at(
                TaskbarEdge::Left,
                &vb,
                15_000,
                true,
                off_style(),
                &mut vm,
                base,
                MotionTier::Full,
            );
            assert!(!vs.texts.is_empty(), "前提：竖排长行要画出可见格");
            let slot_bottom = vl.lyrics_cur.bottom();
            for item in &vs.texts {
                assert_eq!(item.lit_fraction, None, "关闭擦亮：竖排直立格不许带擦亮");
                assert_eq!(item.karaoke_soft_em, 0.0);
                assert_eq!(
                    (item.color.r, item.color.g, item.color.b),
                    (plain.r, plain.g, plain.b),
                    "关闭擦亮：竖排当前行必须是 plain ink 的 RGB（不得出现 lit / rest 分层色）"
                );
                assert!(item.color.a <= plain.a, "不得比 plain ink 更实");
                if item.rect.y < slot_bottom - 24 {
                    // 渐隐带之外（B2' 槽尾渐隐是既有行为，只影响贴着槽底被裁的那一两格）。
                    assert_eq!(item.color.a, plain.a, "渐隐带外必须保持 plain ink 的 alpha");
                }
            }
            let v_content = vertical_content_len(&long_text, cur_px(), DPI);
            let slot_h = vl.lyrics_cur.h as f32;
            let applied = anchored_scroll(0.5, v_content, slot_h).clamp(0.0, (v_content - slot_h).max(0.0));
            let cell = cur_px();
            let first = (0..30usize)
                .find(|&i| i as f32 * (cell + gap_px()) + cell > applied)
                .expect("至少有一格可见");
            assert!(first >= 2, "前提：锚点应已滚过至少两格（applied={applied}）");
            let want_first = char::from_u32(0x4E00 + first as u32).unwrap().to_string();
            assert_eq!(
                vs.texts[0].text, want_first,
                "关闭擦亮后竖排仍须按原始逐字进度锚点滚动（期望首格 {want_first}，实际 {}）",
                vs.texts[0].text
            );
        }

        #[test]
        fn reduced_and_instant_keep_static_karaoke_coloring_and_text_progression() {
            let plain = rgba(ink_dark().plain);
            let style = prod_style();
            let karaoke_ink = resolve_lyric_karaoke_colors(&style.karaoke);
            let rest = karaoke_ink.rest;
            let lit = karaoke_ink.lit;
            let long_text: String = (0..30).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
            let hb = bundle_with(
                "t-hc-h",
                vec![worded_line(0, 30, 1000, &long_text), line(30_000, 35_000, "尾声", None)],
            );
            let hl = layout_for(TaskbarEdge::Bottom);
            let h_content = vertical_content_len(&long_text, cur_px(), DPI);
            let want_scroll = anchored_scroll(0.5, h_content, hl.lyrics_cur.w as f32);
            assert!(want_scroll > 0.0, "前提：长行要滚");

            for tier in [MotionTier::Reduced, MotionTier::Instant] {
                let base = Instant::now();
                let mut motion = LyricsMotion::default();
                let s1 = render_at(
                    TaskbarEdge::Bottom,
                    &hb,
                    15_000,
                    true,
                    prod_style(),
                    &mut motion,
                    base,
                    tier,
                );
                let cur = current_item(&s1, &long_text);
                // v2.1 Q4：Reduced / Instant 档保留静态 karaoke 分色目标值（不平滑但分色不为 None）。
                assert_eq!(
                    cur.lit_fraction,
                    Some(0.5),
                    "{tier:?}: 静态 karaoke 目标值必须传入（不平滑）"
                );
                assert_eq!(cur.color, rest, "{tier:?}: 未唱底走 karaoke rest 色");
                assert_eq!(cur.lit_color, lit, "{tier:?}: 已唱色走 karaoke lit 色");
                assert!(
                    (cur.scroll_px - want_scroll).abs() < 0.01,
                    "{tier:?}: 滚动仍须按原始逐字进度（{} vs {want_scroll}）",
                    cur.scroll_px
                );

                // 歌词推进照常：进入下一行后当前行换成「尾声」。
                let s2 = render_at(
                    TaskbarEdge::Bottom,
                    &hb,
                    31_000,
                    true,
                    prod_style(),
                    &mut motion,
                    base + Duration::from_millis(50),
                    tier,
                );
                assert_eq!(s2.texts[0].text, "尾声", "{tier:?}: 歌词必须照常推进到下一行");
                assert_eq!(s2.texts[0].lit_fraction, None, "{tier:?}: 下一行同样不擦亮");
                assert_eq!(s2.texts[0].color, plain);
            }

            // 竖排 Reduced：每格保留静态分色目标值（不是 None），无平滑。
            let vb = bundle_with("t-hc-v", vec![worded_line(0, 6, 1000, "一二三四五六")]);
            let mut vm = LyricsMotion::default();
            let vs = render_at(
                TaskbarEdge::Left,
                &vb,
                3000,
                true,
                prod_style(),
                &mut vm,
                Instant::now(),
                MotionTier::Reduced,
            );
            assert_eq!(vs.texts.len(), 6, "前提：六个字都画出来");
            for item in &vs.texts {
                assert!(item.lit_fraction.is_some(), "Reduced 竖排每格仍带静态擦亮分色目标");
                assert_eq!(item.color, rest, "未唱底用 rest 色");
                assert_eq!(item.lit_color, lit, "已唱层用 lit 色");
            }
        }

        // ---- 3a：软擦亮平滑 ----

        #[test]
        fn karaoke_smoothing_eases_while_playing_freezes_when_paused_and_chases_after_resume() {
            let bundle = bundle_with("t-smooth", vec![ten_word_line(0, "一二三四五六七八九十")]);
            let style = prod_style();
            let mut motion = LyricsMotion::default();
            let base = Instant::now();
            let alpha = 1.0 - (-0.05f32 / KARAOKE_SMOOTH_TAU_SECS).exp();
            let progress = |motion: &mut LyricsMotion, at_ms: u64, playing: bool, off_ms: u64| -> f32 {
                let s = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    at_ms,
                    playing,
                    style,
                    motion,
                    base + Duration::from_millis(off_ms),
                    MotionTier::Full,
                );
                s.texts[0].lit_fraction.expect("擦亮生效时当前行必带 lit_fraction")
            };

            // 首帧：snap 到原始目标 0.0052（查表带 52ms 换行提前量）。
            let f0 = progress(&mut motion, 0, true, 0);
            assert!((f0 - 0.0052).abs() < 1e-6, "首帧必须 snap 到原始目标 0.0052，实际 {f0}");

            // 播放中（真实播放每帧目标只前进一点点）：1s 后目标 0.1052，50ms 后只走到
            // 0.1052×(1−e^(−dt/τ))，不是直接跳满。
            let f1 = progress(&mut motion, 1052, true, 50);
            let want1 = f0 + (0.1052 - f0) * alpha;
            assert!(
                (f1 - want1).abs() < 1e-4 && f1 > 0.04 && f1 < 0.1052,
                "播放首帧应平滑推进：f1={f1} 期望≈{want1}"
            );
            let f2 = progress(&mut motion, 2052, true, 100);
            let want2 = f1 + (0.2052 - f1) * alpha;
            assert!(
                f2 > f1 && f2 < 0.2052 && (f2 - want2).abs() < 1e-4,
                "第二帧应继续逼近 0.2：f2={f2} 期望≈{want2}"
            );

            // 暂停：目标不变 ⇒ 冻结在 f2（不推进、不回退）。
            let f3 = progress(&mut motion, 2052, false, 150);
            assert_eq!(f3, f2, "暂停必须冻结平滑进度");
            // 暂停期间时间继续走（目标从 0.2052 → 0.2552，差值 0.05 < 0.35 不算 seek）：仍然冻结。
            let f4 = progress(&mut motion, 2552, false, 200);
            assert_eq!(f4, f2, "暂停期间目标小幅前移也必须冻结（不得偷偷推进）");

            // 恢复播放：按一个正常帧（≤50ms）平滑追赶，而不是瞬间跳满。
            let f5 = progress(&mut motion, 2552, true, 250);
            let want5 = f2 + (0.2552 - f2) * alpha;
            assert!(
                f5 > f4 && f5 < 0.2552 && (f5 - want5).abs() < 1e-4,
                "恢复后应平滑追赶：f5={f5} 期望≈{want5}"
            );

            // 持续播放（目标保持 0.2552）：指数收敛并最终取精确目标 0.2552。
            let mut last = f5;
            for i in 0..30u64 {
                last = progress(&mut motion, 2552, true, 300 + i * 50);
            }
            assert!(
                (last - 0.2552).abs() < 1e-5,
                "播放若干帧后应收敛到精确目标 0.2552，实际 {last}"
            );

            // 往回 seek（0.2552 → 0.0552）：判定为跳转，立即 snap。
            let back = progress(&mut motion, 552, true, 2000);
            assert!(
                (back - 0.0552).abs() < 1e-6,
                "往回 seek 必须 snap 到目标，不慢慢退：{back}"
            );
            // 向前大跳（0.0552 → 0.6052，差值 0.55 > 0.35）：同样 snap。
            let fwd = progress(&mut motion, 6052, true, 2050);
            assert!((fwd - 0.6052).abs() < 1e-6, "大跨度向前 seek 必须 snap 到目标：{fwd}");
        }

        #[test]
        fn karaoke_smoothing_snaps_on_new_line_track_change_and_reset() {
            let bundle_a = bundle_with(
                "t-smooth-a",
                vec![
                    ten_word_line(0, "一二三四五六七八九十"),
                    ten_word_line(10_000, "甲乙丙丁戊己庚辛壬癸"),
                ],
            );
            let style = prod_style();
            let mut motion = LyricsMotion::default();
            let base = Instant::now();
            let alpha = 1.0 - (-0.05f32 / KARAOKE_SMOOTH_TAU_SECS).exp();
            let progress = |motion: &mut LyricsMotion, bundle: &LyricsBundle, at_ms: u64, off_ms: u64| -> f32 {
                let s = render_at(
                    TaskbarEdge::Bottom,
                    bundle,
                    at_ms,
                    true,
                    style,
                    motion,
                    base + Duration::from_millis(off_ms),
                    MotionTier::Full,
                );
                s.texts[0].lit_fraction.expect("擦亮生效时当前行必带 lit_fraction")
            };

            // 第一行 2s ⇒ 目标 0.2（首帧 snap）。
            let a = progress(&mut motion, &bundle_a, 2000, 0);
            assert_eq!(a, 0.2);
            // 切到第二行（13s ⇒ 目标 0.3）：与旧值 0.2 只差 0.1（不触发 seek 阈值），
            // 若不是「新行 snap」就会按 0.2→0.3 缓动出 0.251 左右 —— 必须精确等于 0.3。
            let b = progress(&mut motion, &bundle_a, 13_000, 50);
            assert!(
                (b - 0.3).abs() < 1e-6,
                "新行首帧必须 snap 到本行目标 0.3（实际 {b}，若≈0.251 则说明还在从上一行缓动）"
            );

            // 换曲目（identity 变化）：上一首 0.3 → 新歌目标 0.5，必须 snap 而不是缓动。
            let bundle_b = bundle_with("t-smooth-b", vec![ten_word_line(0, "一二三四五六七八九十")]);
            let c = progress(&mut motion, &bundle_b, 5000, 100);
            assert!(
                (c - 0.5).abs() < 1e-6,
                "换曲目首帧必须 snap 到 0.5（实际 {c}，若≈0.402 则说明继承了上一首的平滑值）"
            );

            // 同一首继续播放：0.5 → 0.8 应缓动（差值 0.3 < 0.35，不触发 seek snap）。
            let d = progress(&mut motion, &bundle_b, 8000, 150);
            let want_d = 0.5 + (0.8 - 0.5) * alpha;
            assert!(
                d > 0.5 && d < 0.8 && (d - want_d).abs() < 1e-4,
                "同一首内应继续缓动：d={d} 期望≈{want_d}"
            );

            // 显式 reset：下一帧视作首帧 ⇒ 直接 snap 到当前目标 0.8。
            motion.reset();
            let e = progress(&mut motion, &bundle_b, 8000, 200);
            assert!(
                (e - 0.8).abs() < 1e-6,
                "reset 后首帧必须 snap 到当前目标 0.8（实际 {e}）"
            );
        }

        // ---- 3b：水平对齐 / 单行居中 ----

        #[test]
        fn horizontal_alignment_left_center_right_and_single_line_cross_centering() {
            let bundle = bundle_with("t-align", vec![line(0, 5000, "一二三", None)]);
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let want_shift = horizontal_center_shift(&layout);
            assert!(
                want_shift > 0,
                "前提：底部横排单行居中应向下挪正数像素，实际 {want_shift}"
            );

            // Left（默认）：与旧布局逐像素一致，不挪交叉轴。
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                false,
                prod_style(),
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            let it = current_item(&s, "一二三");
            assert_eq!(it.align_ratio, Some(0.0));
            assert_eq!(it.align, meowody_render::TextAlign::Start, "不改变旧的枚举对齐字段");
            assert_eq!(it.rect, cur, "Left 默认必须与旧布局逐像素一致");

            // Center：主轴比例 0.5；无第二行 ⇒ 交叉轴挪到两行块正中。
            let mut center_style = prod_style();
            center_style.layout.alignment = LyricAlignment::Center;
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                false,
                center_style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            let it = current_item(&s, "一二三");
            assert_eq!(it.align_ratio, Some(0.5), "Center ⇒ 水平对齐比例 0.5");
            assert_eq!(it.rect.x, cur.x);
            assert_eq!(it.rect.y, cur.y + want_shift, "单行居中必须把当前行挪到两行块中心");
            assert_eq!((it.rect.w, it.rect.h), (cur.w, cur.h), "只平移，不改带宽 / 高度");

            // Right：主轴比例 1.0；不做交叉轴居中（不挪 y）。
            let mut right_style = prod_style();
            right_style.layout.alignment = LyricAlignment::Right;
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                false,
                right_style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            let it = current_item(&s, "一二三");
            assert_eq!(it.align_ratio, Some(1.0), "Right ⇒ 水平对齐比例 1.0");
            assert_eq!(it.rect, cur, "Right 不挪交叉轴，也不改 rect");
        }

        #[test]
        fn horizontal_alignment_with_secondary_aligns_both_and_skips_cross_shift() {
            let bundle = bundle_with(
                "t-align-sec",
                vec![line(0, 3000, "一二三", None), line(3000, 6000, "四五六", None)],
            );
            let layout = layout_for(TaskbarEdge::Bottom);
            let (cur, next) = (layout.lyrics_cur, layout.lyrics_next);
            assert_ne!(horizontal_center_shift(&layout), 0, "前提：单行时本来会有交叉轴位移");

            for (alignment, ratio) in [(LyricAlignment::Center, 0.5), (LyricAlignment::Right, 1.0)] {
                let mut style = prod_style();
                style.layout.alignment = alignment;
                let mut m = LyricsMotion::default();
                let s = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    false,
                    style,
                    &mut m,
                    Instant::now(),
                    MotionTier::Full,
                );
                assert_eq!(s.texts.len(), 2, "{alignment:?}: 当前行 + 下一行");
                let c = current_item(&s, "一二三");
                let n = current_item(&s, "四五六");
                assert_eq!(c.align_ratio, Some(ratio), "{alignment:?}: 当前行对齐");
                assert_eq!(n.align_ratio, Some(ratio), "{alignment:?}: 第二行跟随主对齐");
                assert_eq!(c.rect, cur, "{alignment:?}: 有第二行时当前行不挪交叉轴");
                assert_eq!(n.rect, next, "{alignment:?}: 第二行保持既有槽位");
            }
        }

        #[test]
        fn center_last_only_centers_only_last_line_and_ignores_trailing_empty_lines() {
            let bundle = bundle_with(
                "t-last",
                vec![
                    line(0, 3000, "一二三", None),
                    line(3000, 6000, "四五六", None),
                    line(6000, 8000, "", None),
                    line(8000, 10_000, "   ", None),
                ],
            );
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let want_shift = horizontal_center_shift(&layout);
            let mut style = prod_style();
            style.layout.alignment = LyricAlignment::Center;
            style.layout.center_last_only = true;

            // 非末句（第 0 行）：用户明确选了 Center ⇒ Center 必须生效，
            // 不能被「只在最后一句居中」反向改成 Left（v1.3 真机回归的根因之一）。
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                false,
                style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            let c = current_item(&s, "一二三");
            assert_eq!(c.align_ratio, Some(0.5), "alignment=Center：非末句也必须居中");
            assert_eq!(c.rect, cur, "有第二行时当前行保持原槽位，不做交叉轴位移");
            let n = current_item(&s, "四五六");
            assert_eq!(n.align_ratio, Some(0.5), "第二行跟随主对齐（Center）");

            // 末句（第 1 行）：后面只剩空行 / 纯空白行 ⇒ 仍判定为末句 ⇒ 只在两行间交叉轴居中。
            // P1：`center_last_only` 不再改主轴；用户选的是 Center，所以主轴仍是 0.5（与开关无关）。
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                4000,
                false,
                style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            assert_eq!(s.texts.len(), 1, "末句无第二行；末尾空行 / 纯空白行不画");
            let c = &s.texts[0];
            assert_eq!(c.text, "四五六");
            assert_eq!(c.align_ratio, Some(0.5), "主轴仍跟随对齐设置（Center=0.5）");
            assert_eq!(
                c.rect.y,
                cur.y + want_shift,
                "center_last_only：末句单行交叉轴挪到两行块中心"
            );
        }

        #[test]
        fn center_last_only_is_an_independent_switch_with_left_and_right_base_alignment() {
            let bundle = bundle_with(
                "t-last-base",
                vec![line(0, 3000, "一二三", None), line(3000, 6000, "四五六", None)],
            );
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let want_shift = horizontal_center_shift(&layout);

            // P1：默认是 Left；打开「只在最后一句居中」后末句**主轴仍按左/右对齐**，
            // 只在两行之间（交叉轴）居中 —— 不再把末句的主轴对齐改成 0.5。
            for (alignment, non_last_ratio, label) in [
                (LyricAlignment::Left, 0.0, "Left"),
                (LyricAlignment::Right, 1.0, "Right"),
            ] {
                // 对照组：开关关闭时末句不挪交叉轴、主轴按配置对齐。
                let mut control = prod_style();
                control.layout.alignment = alignment;
                control.layout.center_last_only = false;
                let mut mc = LyricsMotion::default();
                let plain_last = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    4000,
                    false,
                    control,
                    &mut mc,
                    Instant::now(),
                    MotionTier::Full,
                );
                assert_eq!(plain_last.texts.len(), 1, "{label}: 对照组末句无第二行");
                assert_eq!(
                    plain_last.texts[0].align_ratio,
                    Some(non_last_ratio),
                    "{label}: 开关关闭时末句主轴沿配置对齐"
                );
                assert_eq!(plain_last.texts[0].rect.y, cur.y, "{label}: 开关关闭时不做交叉轴居中");
                assert_eq!(mc.cross_shift, 0.0, "{label}: 开关关闭时 cross_shift 为 0");

                let mut style = prod_style();
                style.layout.alignment = alignment;
                style.layout.center_last_only = true;

                let mut m = LyricsMotion::default();
                let first = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    false,
                    style,
                    &mut m,
                    Instant::now(),
                    MotionTier::Full,
                );
                let c = current_item(&first, "一二三");
                let n = current_item(&first, "四五六");
                assert_eq!(c.align_ratio, Some(non_last_ratio), "{label}: 非末句沿配置对齐，不居中");
                assert_eq!(n.align_ratio, Some(non_last_ratio), "{label}: 第二行跟随主行对齐");
                assert_eq!(c.rect, cur, "{label}: 非末句不做单行交叉轴居中");

                let mut m = LyricsMotion::default();
                let last = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    4000,
                    false,
                    style,
                    &mut m,
                    Instant::now(),
                    MotionTier::Full,
                );
                assert_eq!(last.texts.len(), 1, "{label}: 末句无第二行");
                assert_eq!(
                    last.texts[0].align_ratio,
                    Some(non_last_ratio),
                    "{label}: P1 末句主轴仍按配置对齐（不再被改成 0.5）"
                );
                assert_eq!(
                    last.texts[0].rect.x, cur.x,
                    "{label}: 主轴对齐未变 ⇒ x 槽不因 center_last_only 变化"
                );
                assert_eq!(
                    last.texts[0].rect.y,
                    cur.y + want_shift,
                    "{label}: 末句只在两行间交叉轴居中"
                );
                assert_eq!(m.align_ratio, non_last_ratio, "{label}: 落地 align_ratio = base_ratio");
                assert_eq!(
                    m.cross_shift, want_shift as f32,
                    "{label}: cross_shift = 两行块中心 - 当前行中心"
                );
            }
        }

        /// P1：竖排任务栏下「只在最后一句居中」同样只做交叉轴（x）居中，主轴（y）仍按左/右（上下）对齐。
        #[test]
        fn center_last_only_vertical_keeps_main_axis_and_centers_cross_axis() {
            let bundle = bundle_with(
                "t-last-vert",
                vec![line(0, 3000, "一二三", None), line(3000, 6000, "四五六", None)],
            );
            let layout = layout_for(TaskbarEdge::Left);
            let cur = layout.lyrics_cur;
            let want_cross = vertical_center_shift(&layout);
            assert_ne!(want_cross, 0, "前提：竖排单行末句确有交叉轴居中位移");
            let content_len = vertical_content_len("四五六", cur_px(), DPI);
            let step = cur_px() + gap_px();

            for (alignment, label) in [(LyricAlignment::Left, "Left"), (LyricAlignment::Right, "Right")] {
                let mut style = prod_style();
                style.layout.alignment = alignment;
                style.layout.center_last_only = true;
                let mut m = LyricsMotion::default();
                let s = render_at(
                    TaskbarEdge::Left,
                    &bundle,
                    4000,
                    false,
                    style,
                    &mut m,
                    Instant::now(),
                    MotionTier::Full,
                );
                let main_shift = match alignment {
                    LyricAlignment::Left => 0,
                    LyricAlignment::Right => (cur.h as f32 - content_len).round() as i32,
                    LyricAlignment::Center => unreachable!(),
                };
                if matches!(alignment, LyricAlignment::Right) {
                    assert!(main_shift != 0, "{label}: 竖排主轴对齐应产生位移");
                }
                for (i, ch) in ["四", "五", "六"].iter().enumerate() {
                    let it = current_item(&s, ch);
                    assert_eq!(
                        it.rect.x,
                        cur.x + want_cross,
                        "{label}: P1 末句交叉轴（x）居中到两列块中心（第 {i} 格）"
                    );
                    assert_eq!(
                        it.rect.y,
                        cur.y + main_shift + i as i32 * step as i32,
                        "{label}: 主轴（y）仍按左/右对齐，不做整块 host 居中（第 {i} 格）"
                    );
                }
                let expected_ratio = match alignment {
                    LyricAlignment::Left => 0.0,
                    LyricAlignment::Right => 1.0,
                    LyricAlignment::Center => unreachable!(),
                };
                assert_eq!(
                    m.align_ratio, expected_ratio,
                    "{label}: 主轴对齐比例保持 base_ratio（竖排由坐标平移实现，不写 align_ratio）"
                );
                assert_eq!(
                    m.cross_shift, want_cross as f32,
                    "{label}: cross_shift 为两行间交叉轴值"
                );
            }
        }

        #[test]
        fn empty_or_filtered_secondary_is_not_drawn_and_single_line_centers() {
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let want_shift = horizontal_center_shift(&layout);
            let mut style = prod_style();
            style.layout.alignment = LyricAlignment::Center;

            // (1) 下一句原文净化后为空：hide_bracket_annotations 把「（Yeah）」删空 ⇒ 不算第二行。
            let bundle = bundle_with(
                "t-empty-sec",
                vec![line(0, 3000, "一二三", None), line(3000, 6000, "（Yeah）", None)],
            );
            let display = LyricsDisplayOptions {
                hide_kana_annotations: true,
                hide_bracket_annotations: true,
            };
            let mut m = LyricsMotion::default();
            let s = render_at_display(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                false,
                display,
                style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            assert_eq!(s.texts.len(), 1, "净化后为空的第二行不画、也不留空行");
            assert_eq!(s.texts[0].text, "一二三");
            assert!(
                !s.texts.iter().any(|t| t.text.contains("Yeah")),
                "被隐藏规则删空的下一句绝不能漏出来"
            );
            assert_eq!(s.texts[0].align_ratio, Some(0.5));
            assert_eq!(
                s.texts[0].rect.y,
                cur.y + want_shift,
                "没有第二行 ⇒ 按单行居中处理（当前行挪到两行块中心）"
            );

            // (2) 纯空白译文：`LineVariants::get` 视为没有内容 ⇒ 同样按单行居中。
            let mut b2 = bundle_with("t-empty-tr", vec![line(0, 5000, "Hello", None)]);
            b2.translations = vec![Some("   ".into())];
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Bottom,
                &b2,
                1000,
                false,
                style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            assert_eq!(s.texts.len(), 1, "纯空白译文不画第二行");
            assert_eq!(s.texts[0].text, "Hello");
            assert_eq!(s.texts[0].align_ratio, Some(0.5));
            assert_eq!(s.texts[0].rect.y, cur.y + want_shift);
        }

        // ---- 3b：居中过渡（v2.2 L2「落位」）----

        #[test]
        fn v22_layout_tween_reaches_target_within_duration_and_rests_exactly() {
            // 同一行在场（单行曲，at_ms 恒 1000 不换行）：切换对齐 Left → Center，
            // 目标比例 0.0 → 0.5、交叉轴位移 0 → want 同时变化。
            let bundle = bundle_with("t-anim-v22", vec![line(0, 60_000, "唯一一句", None)]);
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let want = horizontal_center_shift(&layout);
            assert_ne!(want, 0, "前提：单行居中确有交叉轴位移");

            for (dur, d_ms) in [
                (meowody_core::LyricMotionDuration::Short, 180.0f64),
                (meowody_core::LyricMotionDuration::Normal, 300.0f64),
                (meowody_core::LyricMotionDuration::Long, 480.0f64),
            ] {
                let mut style = prod_style();
                style.layout.alignment = LyricAlignment::Left;
                style.layout.center_last_only = false;
                style.layout.animate_centering = true;
                style.motion.duration = dur;
                let base = Instant::now();
                let mut motion = LyricsMotion::default();

                // 首次布局：snap 到左对齐、无交叉轴位移，不启动补间。
                let s0 = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    base,
                    MotionTier::Full,
                );
                assert_eq!(s0.texts[0].align_ratio, Some(0.0), "{dur:?} 首帧 snap");
                assert_eq!(s0.texts[0].rect, cur);
                assert_eq!(motion.layout_motion.started_at_ms, None);
                assert!(!motion.animating());

                // t = 0：同一行目标改为 Center（0.5 / want），从当前值 0 起步。
                let t0 = base + Duration::from_millis(1000);
                style.layout.alignment = LyricAlignment::Center;
                let s_t0 = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    t0,
                    MotionTier::Full,
                );
                assert_eq!(s_t0.texts[0].align_ratio, Some(0.0), "{dur:?} t=0 仍在起点");
                assert_eq!(motion.layout_motion.started_at_ms, Some(1000.0));
                assert_eq!(motion.layout_motion.duration_ms, d_ms);
                assert!(motion.animating(), "{dur:?} 补间进行中 animating() 应为真");

                // 相同目标重复下发 ⇒ 不重计时（started_at_ms 不变）。
                let s_repeat = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    t0 + Duration::from_millis((d_ms * 0.25) as u64),
                    MotionTier::Full,
                );
                assert_eq!(
                    motion.layout_motion.started_at_ms,
                    Some(1000.0),
                    "{dur:?} 同目标不重计时"
                );
                assert!(s_repeat.texts[0].align_ratio.unwrap() > 0.0);

                // t = 0.5 → ease_out_cubic(0.5) = 0.875。
                let s_half = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    t0 + Duration::from_millis((d_ms * 0.5) as u64),
                    MotionTier::Full,
                );
                assert!(
                    (motion.align_ratio - 0.4375).abs() < 1e-6,
                    "{dur:?} t=0.5 比例应=0.4375，实际 {}",
                    motion.align_ratio
                );
                assert!((s_half.texts[0].align_ratio.unwrap() - 0.4375).abs() < 1e-6);
                assert_eq!(
                    s_half.texts[0].rect.y,
                    cur.y + (want as f32 * 0.875).round() as i32,
                    "{dur:?} t=0.5 交叉轴同步"
                );
                assert_eq!(motion.layout_motion.started_at_ms, Some(1000.0));

                // t = 1（恰在 D 时刻）：位精确等于目标、清 started_at_ms、不再保活出帧。
                let s_one = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    t0 + Duration::from_millis(d_ms as u64),
                    MotionTier::Full,
                );
                assert_eq!(s_one.texts[0].align_ratio, Some(0.5));
                assert_eq!(motion.align_ratio.to_bits(), 0.5f32.to_bits(), "{dur:?} t=D 比例位精确");
                assert_eq!(
                    motion.cross_shift.to_bits(),
                    (want as f32).to_bits(),
                    "{dur:?} t=D 位移位精确"
                );
                assert_eq!(s_one.texts[0].rect.y, cur.y + want);
                assert_eq!(motion.layout_motion.started_at_ms, None, "{dur:?} t=D 清 started_at_ms");
                assert!(!motion.animating(), "{dur:?} t=D 后 animating() 必须为假");

                // t = D 之后：数值不再推进、无任何变化。
                for extra_ms in [1u64, 17, 200] {
                    let s_after = render_at(
                        TaskbarEdge::Bottom,
                        &bundle,
                        1000,
                        true,
                        style,
                        &mut motion,
                        t0 + Duration::from_millis(d_ms as u64 + extra_ms),
                        MotionTier::Full,
                    );
                    assert_eq!(s_after.texts[0].align_ratio, Some(0.5));
                    assert_eq!(s_after.texts[0].rect, s_one.texts[0].rect);
                    assert_eq!(motion.align_ratio, 0.5);
                    assert_eq!(motion.cross_shift, want as f32);
                    assert_eq!(motion.layout_motion.started_at_ms, None);
                    assert!(!motion.animating());
                }
            }

            // 纯状态级精确核对：t = 0.5 的 ease_out_cubic 进度严格为 0.875，t = 1 精确落位。
            let mut m = LyricsMotion::default();
            m.layout_motion.duration_ms = 220.0;
            m.set_layout_target(0.0, 0.0, true, false, 0.0); // !layout_ready ⇒ snap 并置 ready
            m.set_layout_target(1.0, 20.0, true, false, 10.0); // 从 0 起 tween，D=220
            m.set_layout_target(1.0, 20.0, true, false, 120.0); // t = 0.5
            assert_eq!(
                m.align_ratio.to_bits(),
                0.875f32.to_bits(),
                "t=0.5 比例进度必须精确为 0.875"
            );
            assert_eq!(
                m.cross_shift.to_bits(),
                17.5f32.to_bits(),
                "t=0.5 位移进度必须精确为 0.875"
            );
            m.set_layout_target(1.0, 20.0, true, false, 230.0); // t = 1（10 + 220）
            assert_eq!(m.align_ratio, 1.0);
            assert_eq!(m.cross_shift, 20.0);
            assert_eq!(m.layout_motion.started_at_ms, None);
        }

        #[test]
        fn v22_layout_new_line_enters_at_its_final_alignment_without_slide() {
            let bundle = bundle_with(
                "t-newline-snap-v22",
                vec![
                    line(0, 3000, "非末句一", None),
                    line(3000, 6000, "非末句二", None),
                    line(6000, 9000, "末句短", None),
                ],
            );
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let want = horizontal_center_shift(&layout);
            assert_ne!(want, 0);
            let base = Instant::now();

            // (1) 关闭换行接力（transition_enabled=false）：换行首帧直接就是最终对齐，无任何中间帧。
            {
                let mut style = prod_style();
                style.layout.alignment = LyricAlignment::Left;
                style.layout.center_last_only = true;
                style.layout.animate_centering = true;
                let mut motion = LyricsMotion::default();
                let s0 = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    base,
                    MotionTier::Full,
                );
                assert_eq!(current_item(&s0, "非末句一").align_ratio, Some(0.0));
                assert_eq!(current_item(&s0, "非末句一").rect, cur);

                // 非末句 → 末句（P1）：换行首帧主轴仍为 Left=0.0、cross_shift == want，立即精确到位。
                let s1 = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    7000,
                    true,
                    style,
                    &mut motion,
                    base + Duration::from_millis(50),
                    MotionTier::Full,
                );
                assert_eq!(s1.texts.len(), 1, "非过渡帧只画末句一行");
                let it = current_item(&s1, "末句短");
                assert_eq!(
                    it.align_ratio,
                    Some(0.0),
                    "P1 换行后第一帧主轴仍按 Left 对齐（0.0），无中间值"
                );
                assert_eq!(it.rect.y, cur.y + want, "换行后第一帧交叉轴就在目标居中位置");
                assert_eq!(motion.align_ratio, 0.0);
                assert_eq!(motion.cross_shift, want as f32);
                assert_eq!(motion.layout_motion.started_at_ms, None);
                assert!(!motion.animating());

                // seek 回非末句（仍是换行）：同样首帧 snap 回 0.0 / 0。
                let s2 = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    base + Duration::from_millis(100),
                    MotionTier::Full,
                );
                assert_eq!(current_item(&s2, "非末句一").align_ratio, Some(0.0));
                assert_eq!(current_item(&s2, "非末句一").rect, cur);
                assert_eq!(motion.cross_shift, 0.0);
                assert_eq!(motion.layout_motion.started_at_ms, None);
            }

            // (2) 开启 L1 换行接力（transition_enabled=true）：接力时间线不改，
            //     但新行首个可见帧起 align_ratio 恒为 0.0（P1 主轴仍左对齐）、cross_shift 恒为 want（不随帧滑动）。
            {
                let mut style = transition_style();
                style.layout.alignment = LyricAlignment::Left;
                style.layout.center_last_only = true;
                style.layout.animate_centering = true;
                let mut motion = LyricsMotion::default();
                let _ = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    base,
                    MotionTier::Full,
                );

                let t_switch = base + Duration::from_millis(40);
                let _ = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    7000,
                    true,
                    style,
                    &mut motion,
                    t_switch,
                    MotionTier::Full,
                );
                assert!(motion.line_transition.is_some(), "前提：L1 接力过渡已启动");
                assert_eq!(motion.cross_shift, want as f32, "换行当帧 cross_shift 已 snap 到目标");
                assert_eq!(motion.align_ratio, 0.0, "换行当帧 align_ratio 保持 base 0.0");
                assert_eq!(motion.layout_motion.started_at_ms, None);

                let tl = handoff_ref();
                let mut saw_visible_new_line = false;
                for elapsed_ms in (0u64..=420).step_by(5) {
                    let s = render_at(
                        TaskbarEdge::Bottom,
                        &bundle,
                        7000,
                        true,
                        style,
                        &mut motion,
                        t_switch + Duration::from_millis(elapsed_ms),
                        MotionTier::Full,
                    );
                    assert_eq!(
                        motion.cross_shift.to_bits(),
                        (want as f32).to_bits(),
                        "elapsed={elapsed_ms} cross_shift 不得滑动"
                    );
                    assert_eq!(
                        motion.align_ratio.to_bits(),
                        0.0f32.to_bits(),
                        "elapsed={elapsed_ms} align_ratio 不得滑动（P1：保持 base 0.0）"
                    );
                    if (elapsed_ms as f32) <= tl.delay {
                        assert!(
                            s.texts.iter().all(|t| t.text != "末句短"),
                            "elapsed={elapsed_ms} ≤ enter_delay：新行 alpha=0 不得绘制"
                        );
                    }
                    if let Some(incoming) = s.texts.iter().find(|t| t.text == "末句短") {
                        assert_eq!(
                            incoming.align_ratio,
                            Some(0.0),
                            "elapsed={elapsed_ms} 入场新行主轴比例必须保持 base 0.0"
                        );
                        if (elapsed_ms as f32) < tl.total_ms() {
                            let (shift_in, alpha_in) = tl.enter_state(elapsed_ms as f32, false);
                            assert!(alpha_in > 0.0, "elapsed={elapsed_ms} 新行可见时 alpha 必为正");
                            let slot = ref_slot(TaskbarEdge::Bottom, shift_in);
                            assert_eq!(
                                incoming.rect.y,
                                cur.y + want + slot.1,
                                "elapsed={elapsed_ms} 入场行 y = 目标槽 + L1 自身入场弹簧位移（shift={shift_in} Epx）"
                            );
                            assert!(
                                (incoming.subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, shift_in).1).abs() < 1e-4,
                                "elapsed={elapsed_ms} 入场行亚像素与弹簧位移一致"
                            );
                            if (elapsed_ms as f32) > tl.delay {
                                saw_visible_new_line = true;
                            }
                        } else {
                            assert_eq!(
                                incoming.rect.y,
                                cur.y + want,
                                "elapsed={elapsed_ms} ≥ total_ms：已收敛回目标槽（无残余位移）"
                            );
                            assert_eq!(incoming.subpixel_offset, (0.0, 0.0), "收敛后无残余亚像素");
                            assert!(!motion.animating(), "elapsed={elapsed_ms} ≥ total_ms：过渡已结束");
                        }
                    }
                }
                assert!(saw_visible_new_line, "前提：接力期间确实观测到了入场新行");
            }
        }

        #[test]
        fn v22_layout_retarget_midway_starts_from_current_value() {
            // 同一行在场，连续两次改变目标：第二次从「当前显示值」起步，并重计时完整 D。
            let bundle = bundle_with("t-retarget-v22", vec![line(0, 60_000, "唯一一句", None)]);
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let want = horizontal_center_shift(&layout);
            let mut style = prod_style();
            style.layout.alignment = LyricAlignment::Left;
            style.layout.center_last_only = false;
            style.layout.animate_centering = true;
            style.motion.duration = meowody_core::LyricMotionDuration::Normal; // D = 300ms
            let base = Instant::now();
            let mut motion = LyricsMotion::default();

            // 初始稳态：Left → 0.0 / 0。
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(motion.align_ratio, 0.0);
            assert_eq!(motion.cross_shift, 0.0);

            // 第一段：now_ms = 1000 切到 Center（目标 0.5 / want）。
            style.layout.alignment = LyricAlignment::Center;
            let t0 = base + Duration::from_millis(1000);
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                t0,
                MotionTier::Full,
            );
            assert_eq!(motion.layout_motion.started_at_ms, Some(1000.0));

            // 先在 now_ms = 1080 渲染一帧（制造陈旧显示值），再于 now_ms = 1150（恰好半程 t=0.5）打断。
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(1080),
                MotionTier::Full,
            );
            let stale_ratio = motion.align_ratio;
            assert!(
                stale_ratio > 0.0 && stale_ratio < 0.4375,
                "前提：1080ms 的陈旧值小于 1110ms 处的精确值（{stale_ratio}）"
            );

            // 打断：改目标为 Right（1.0 / cross_shift 0.0），从当前显示值 (0.4375, want·0.875) 起步。
            style.layout.alignment = LyricAlignment::Right;
            let t1 = base + Duration::from_millis(1150);
            let s_rt = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                t1,
                MotionTier::Full,
            );
            let expected_from = 0.4375f32;
            let expected_from_shift = want as f32 * 0.875;
            assert!(
                (motion.layout_motion.from_ratio - expected_from).abs() < 1e-6,
                "打断起点必须是 now_ms 处的当前显示值 {expected_from}，不是陈旧值 {stale_ratio} 或原起点 0：实际 {}",
                motion.layout_motion.from_ratio
            );
            assert!((motion.layout_motion.from_shift - expected_from_shift).abs() < 1e-4);
            assert_eq!(motion.layout_motion.to_ratio, 1.0);
            assert_eq!(motion.layout_motion.to_shift, 0.0);
            assert_eq!(
                motion.layout_motion.started_at_ms,
                Some(1150.0),
                "打断必须重计时 started_at_ms"
            );
            assert!(
                (s_rt.texts[0].align_ratio.unwrap() - expected_from).abs() < 1e-6,
                "打断帧显示值不得跳回起点：实际 {:?}",
                s_rt.texts[0].align_ratio
            );
            assert_eq!(s_rt.texts[0].rect.y, cur.y + expected_from_shift.round() as i32);

            // 新时长半程（再过 150ms → now_ms = 1300）：从当前值走新补间的 0.875。
            // 若不重计时（仍按原 1000ms 起点）此刻早已 t=1 到 1.0；若回起点则不会是这个值。
            let s_mid2 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(1300),
                MotionTier::Full,
            );
            let want_ratio_mid2 = expected_from + (1.0 - expected_from) * 0.875;
            assert!(
                (motion.align_ratio - want_ratio_mid2).abs() < 1e-6,
                "1300ms 处应 = {want_ratio_mid2}（新 D 的 0.875），实际 {}",
                motion.align_ratio
            );
            assert!((s_mid2.texts[0].align_ratio.unwrap() - want_ratio_mid2).abs() < 1e-6);
            assert_eq!(motion.layout_motion.started_at_ms, Some(1150.0), "未到新 D 不结束");
            assert!(motion.animating());

            // 新完整 D 走完（now_ms = 1450）：精确落位 1.0 / 0 并停帧。
            let s_end = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(1450),
                MotionTier::Full,
            );
            assert_eq!(s_end.texts[0].align_ratio, Some(1.0));
            assert_eq!(motion.align_ratio.to_bits(), 1.0f32.to_bits());
            assert_eq!(motion.cross_shift.to_bits(), 0.0f32.to_bits());
            assert_eq!(motion.layout_motion.started_at_ms, None);
            assert!(!motion.animating());

            // 新目标 == 当前显示值 / 当前目标：不启动补间。
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(1520),
                MotionTier::Full,
            );
            assert_eq!(motion.layout_motion.started_at_ms, None, "目标未变不得启动补间");
            assert!(!motion.animating());
        }

        #[test]
        fn centering_snaps_on_track_change_pause_or_animation_off() {
            // 单行 bundle 便于在同一行内通过 alignment Left → Center 造出「缓动中」前提（0.5 / want）。
            let bundle_one = bundle_with("t-snap-a", vec![line(0, 30_000, "一二三", None)]);
            let bundle_two = bundle_with("t-snap-b", vec![line(0, 30_000, "新歌", None)]);
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let want = horizontal_center_shift(&layout);
            let base = Instant::now();

            let style_init = {
                let mut s = prod_style();
                s.layout.alignment = LyricAlignment::Left;
                s.layout.center_last_only = false;
                s.layout.animate_centering = true;
                s
            };
            let mut style_center = style_init;
            style_center.layout.alignment = LyricAlignment::Center;

            // 构造「同一行正在缓动到 Center（0.5 / want）的中途状态」。
            let mid_tween = |style_target: LyricsStyleOptions, tier: MotionTier, m: &mut LyricsMotion| {
                let _ = render_at(
                    TaskbarEdge::Bottom,
                    &bundle_one,
                    1000,
                    true,
                    style_init,
                    m,
                    base,
                    MotionTier::Full,
                );
                // 目标变化当帧（now_ms = 10）只登记补间、从当前值 0 起步，不产生中间值。
                let _ = render_at(
                    TaskbarEdge::Bottom,
                    &bundle_one,
                    1000,
                    true,
                    style_target,
                    m,
                    base + Duration::from_millis(10),
                    tier,
                );
                // 再过 50ms（now_ms = 60，t = 50/D ∈ (0,1)）才出现真正的中间显示值。
                let mid = render_at(
                    TaskbarEdge::Bottom,
                    &bundle_one,
                    1000,
                    true,
                    style_target,
                    m,
                    base + Duration::from_millis(60),
                    tier,
                );
                let r_mid = mid.texts[0].align_ratio.unwrap();
                assert!(r_mid > 0.0 && r_mid < 0.5, "前提：同一行正在缓动中（r={r_mid}）");
                assert!(m.animating(), "前提：补间进行中 animating() 为真");
            };

            // (1) 换曲目 ⇒ snap：上一首正缓动到一半，下一首首帧直接取目标（居中 0.5 / 位移 want）。
            let mut motion = LyricsMotion::default();
            mid_tween(style_center, MotionTier::Full, &mut motion);
            let s = render_at(
                TaskbarEdge::Bottom,
                &bundle_two,
                1000,
                true,
                style_center,
                &mut motion,
                base + Duration::from_millis(100),
                MotionTier::Full,
            );
            assert_eq!(
                s.texts[0].align_ratio,
                Some(0.5),
                "换曲目首帧必须 snap 到 0.5（不能从上一首的中间值继续缓动）"
            );
            assert_eq!(s.texts[0].rect.y, cur.y + want, "换曲目首帧位移也必须 snap 到目标");
            assert!(!motion.animating());

            // (2) 暂停 ⇒ 直接 snap 到目标（不保留过渡中间值、清空补间）。
            let mut motion = LyricsMotion::default();
            mid_tween(style_center, MotionTier::Full, &mut motion);
            let paused = render_at(
                TaskbarEdge::Bottom,
                &bundle_one,
                1000,
                false,
                style_center,
                &mut motion,
                base + Duration::from_millis(100),
                MotionTier::Full,
            );
            assert_eq!(
                paused.texts[0].align_ratio,
                Some(0.5),
                "暂停 ⇒ 对齐必须直接 snap 到目标"
            );
            assert_eq!(paused.texts[0].rect.y, cur.y + want);
            assert_eq!(motion.cross_shift, want as f32);
            assert_eq!(motion.layout_motion.started_at_ms, None);
            assert!(!motion.animating());

            // (3) animate_centering=false ⇒ 播放中也 snap。
            let mut style_off = style_center;
            style_off.layout.animate_centering = false;
            let mut motion = LyricsMotion::default();
            mid_tween(style_center, MotionTier::Full, &mut motion);
            let s = render_at(
                TaskbarEdge::Bottom,
                &bundle_one,
                1000,
                true,
                style_off,
                &mut motion,
                base + Duration::from_millis(100),
                MotionTier::Full,
            );
            assert_eq!(s.texts[0].align_ratio, Some(0.5), "关闭居中过渡 ⇒ 直接取目标");
            assert_eq!(s.texts[0].rect.y, cur.y + want);
            assert_eq!(motion.cross_shift, want as f32);
            assert!(!motion.animating());

            // (4) 高对比 / 减少动效（非 Full 档）⇒ 播放中也 snap，不产生中间值。
            let mut motion = LyricsMotion::default();
            mid_tween(style_center, MotionTier::Full, &mut motion);
            let s = render_at(
                TaskbarEdge::Bottom,
                &bundle_one,
                1000,
                true,
                style_center,
                &mut motion,
                base + Duration::from_millis(100),
                MotionTier::Reduced,
            );
            assert_eq!(s.texts[0].align_ratio, Some(0.5), "非 Full 档 ⇒ 居中过渡必须 snap");
            assert_eq!(s.texts[0].rect.y, cur.y + want);
            assert!(!motion.animating());

            // (5) 换行（新行入场）⇒ snap：非末句（align 0.0 / cross 0）切到末句
            //     （P1：主轴仍 0.0，只 snap 交叉轴 cross_shift = want）首帧即到目标，
            //     即便 animate_centering=true 且处于播放中也不滑动；开/关换行接力均成立。
            let bundle_lines = bundle_with(
                "t-snap-lines",
                vec![line(0, 3000, "首句", None), line(3000, 6000, "末句", None)],
            );
            for transition_on in [false, true] {
                let mut style_lines = if transition_on {
                    transition_style()
                } else {
                    prod_style()
                };
                style_lines.layout.alignment = LyricAlignment::Left;
                style_lines.layout.center_last_only = true;
                style_lines.layout.animate_centering = true;
                style_lines.motion.duration = meowody_core::LyricMotionDuration::Normal;
                let mut motion = LyricsMotion::default();
                let s0 = render_at(
                    TaskbarEdge::Bottom,
                    &bundle_lines,
                    1000,
                    true,
                    style_lines,
                    &mut motion,
                    base,
                    MotionTier::Full,
                );
                assert_eq!(current_item(&s0, "首句").align_ratio, Some(0.0));
                let s1 = render_at(
                    TaskbarEdge::Bottom,
                    &bundle_lines,
                    4000,
                    true,
                    style_lines,
                    &mut motion,
                    base + Duration::from_millis(50),
                    MotionTier::Full,
                );
                assert_eq!(
                    motion.align_ratio, 0.0,
                    "transition_on={transition_on}：P1 末句主轴仍按 Left=0.0，换行当帧 align_ratio snap"
                );
                assert_eq!(
                    motion.cross_shift, want as f32,
                    "transition_on={transition_on}：换行当帧 cross_shift snap 到两行间居中值"
                );
                assert_eq!(motion.layout_motion.started_at_ms, None);
                if transition_on {
                    // 新行可见帧（elapsed=116ms，已过 enter_delay=102ms；旧行仍在淡出）按目标对齐与入场弹簧位移。
                    let s_vis = render_at(
                        TaskbarEdge::Bottom,
                        &bundle_lines,
                        4000,
                        true,
                        style_lines,
                        &mut motion,
                        base + Duration::from_millis(50 + 116),
                        MotionTier::Full,
                    );
                    // 第 3 个「末句」才是入场的新当前行（前两个是仍在离场的旧 L1 / 旧 L2 快照）。
                    let incoming = s_vis.texts.iter().rev().find(|t| t.text == "末句").unwrap();
                    assert_eq!(
                        incoming.font_px,
                        cur_px(),
                        "取到的是入场新当前行（与离场旧预告同文不同字号）"
                    );
                    assert_eq!(
                        incoming.align_ratio,
                        Some(0.0),
                        "接力下换行新行首个可见帧即目标主轴对齐 0.0（P1：不再被 center_last_only 改成 0.5）"
                    );
                    let tl = handoff_ref();
                    let (shift116, alpha116) = tl.enter_state(116.0, false);
                    assert!(alpha116 > 0.0, "前提：elapsed=116ms 新行已可见");
                    assert_eq!(
                        incoming.rect.y,
                        cur.y + want + ref_slot(TaskbarEdge::Bottom, shift116).1,
                        "入场行 y = 目标槽 + L1 自身入场弹簧位移（shift={shift116} Epx）"
                    );
                } else {
                    assert_eq!(current_item(&s1, "末句").align_ratio, Some(0.0));
                    assert_eq!(current_item(&s1, "末句").rect.y, cur.y + want);
                    assert!(!motion.animating());
                }
            }
        }

        // ---- 3b：竖排对齐 ----

        #[test]
        fn vertical_short_line_alignment_shifts_main_axis_and_centers_cross_axis() {
            let bundle = bundle_with("t-valign", vec![line(0, 5000, "一二三", None)]);
            let layout = layout_for(TaskbarEdge::Left);
            let cur = layout.lyrics_cur;
            let content_len = vertical_content_len("一二三", cur_px(), DPI);
            assert!(content_len < cur.h as f32, "前提：三个字远短于槽长");
            let cross = vertical_center_shift(&layout);
            assert!(cross < 0, "前提：左侧任务栏单行居中应向左挪，实际 {cross}");
            let step = cur_px() + gap_px();

            // Center：主轴平移 (槽长−内容长)×0.5，交叉轴整槽横移 cross。
            let mut center_style = prod_style();
            center_style.layout.alignment = LyricAlignment::Center;
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Left,
                &bundle,
                1000,
                false,
                center_style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            let want_shift = ((cur.h as f32 - content_len) * 0.5).round() as i32;
            assert!(want_shift > 0, "前提：居中应产生正的主轴位移");
            assert_eq!(s.texts.len(), 3);
            for (i, ch) in ["一", "二", "三"].iter().enumerate() {
                let it = current_item(&s, ch);
                assert_eq!(
                    it.rect.x,
                    cur.x + cross,
                    "单行居中：交叉轴（x）整槽横移到两列块中心（第 {i} 格）"
                );
                assert_eq!(
                    it.rect.y,
                    cur.y + want_shift + i as i32 * step as i32,
                    "竖排主轴：短行按对齐比例平移起点（第 {i} 格）"
                );
            }

            // Right：主轴平移 (槽长−内容长)×1.0；不做交叉轴居中（x 不动）。
            let mut right_style = prod_style();
            right_style.layout.alignment = LyricAlignment::Right;
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Left,
                &bundle,
                1000,
                false,
                right_style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            let want_right = (cur.h as f32 - content_len).round() as i32;
            for (i, ch) in ["一", "二", "三"].iter().enumerate() {
                let it = current_item(&s, ch);
                assert_eq!(it.rect.x, cur.x, "Right 不做交叉轴居中");
                assert_eq!(it.rect.y, cur.y + want_right + i as i32 * step as i32, "Right 主轴靠尾");
            }

            // Left（默认）：不挪 x、不挪 y（旧观感不变）。
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Left,
                &bundle,
                1000,
                false,
                prod_style(),
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            for (i, ch) in ["一", "二", "三"].iter().enumerate() {
                let it = current_item(&s, ch);
                assert_eq!(it.rect.x, cur.x);
                assert_eq!(it.rect.y, cur.y + i as i32 * step as i32);
            }
        }

        #[test]
        fn vertical_secondary_follows_main_axis_alignment() {
            let bundle = bundle_with(
                "t-vsec",
                vec![line(0, 3000, "一二三", None), line(3000, 6000, "四五六", None)],
            );
            let layout = layout_for(TaskbarEdge::Left);
            let (cur, next) = (layout.lyrics_cur, layout.lyrics_next);
            let cur_len = vertical_content_len("一二三", cur_px(), DPI);
            let next_len = vertical_content_len("四五六", next_px(), DPI);
            let mut style = prod_style();
            style.layout.alignment = LyricAlignment::Center;
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Left,
                &bundle,
                1000,
                false,
                style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            let cur_shift = ((cur.h as f32 - cur_len) * 0.5).round() as i32;
            let next_shift = ((next.h as f32 - next_len) * 0.5).round() as i32;
            assert!(cur_shift > 0 && next_shift > 0, "前提：两行都短于各自槽长");
            // 有第二行 ⇒ 不做交叉轴居中：两列各留在自己的 x 槽。
            for (i, ch) in ["一", "二", "三"].iter().enumerate() {
                let it = current_item(&s, ch);
                assert_eq!(it.rect.x, cur.x, "有第二行时当前行不横移（第 {i} 格）");
                assert_eq!(it.rect.y, cur.y + cur_shift + i as i32 * (cur_px() + gap_px()) as i32);
            }
            for (i, ch) in ["四", "五", "六"].iter().enumerate() {
                let it = current_item(&s, ch);
                assert_eq!(it.rect.x, next.x, "第二行留在自己的交叉轴槽（第 {i} 格）");
                assert_eq!(
                    it.rect.y,
                    next.y + next_shift + i as i32 * (next_px() + gap_px()) as i32,
                    "第二行沿主轴跟随同一个对齐比例（第 {i} 格）"
                );
            }
        }

        #[test]
        fn long_lines_keep_scroll_distance_regardless_of_alignment() {
            let long_text: String = (0..30).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
            let bundle = bundle_with("t-long", vec![worded_line(0, 30, 1000, &long_text)]);
            let mut left_style = prod_style();
            left_style.layout.alignment = LyricAlignment::Left;
            let mut center_style = prod_style();
            center_style.layout.alignment = LyricAlignment::Center;

            // (1) 横排：Left vs Center 的 scroll_px 必须完全一致，且都等于锚点公式（原始进度 0.5）。
            let hl = layout_for(TaskbarEdge::Bottom);
            let h_content = vertical_content_len(&long_text, cur_px(), DPI);
            let want_scroll = anchored_scroll(0.5, h_content, hl.lyrics_cur.w as f32);
            assert!(want_scroll > 0.0, "前提：长行要滚");
            // 横排的扫描头必须落在主轴视口内：原始算法误把行高当视口，
            // 会让 30 字长行在进度一半时就提前滚到末端。现在按槽宽算 65% 锚点。
            let max_scroll = (h_content - hl.lyrics_cur.w as f32).max(0.0);
            let applied = want_scroll.clamp(0.0, max_scroll);
            let singing_x = h_content * 0.5 - applied;
            assert!(
                singing_x >= 0.0 && singing_x <= hl.lyrics_cur.w as f32,
                "正在唱的字必须在横排槽宽内（singing_x={singing_x}, 槽宽={}）",
                hl.lyrics_cur.w
            );
            assert!(
                want_scroll <= max_scroll,
                "前提：长行滚动目标 {want_scroll} 不得超过 max_scroll {max_scroll}"
            );
            assert_eq!(applied, want_scroll);
            assert!(
                (singing_x - hl.lyrics_cur.w as f32 * 0.65).abs() < 0.01,
                "未到行尾时扫描头必须停在槽宽 65% 处"
            );
            let mut ml = LyricsMotion::default();
            let sl = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                15_000,
                false,
                left_style,
                &mut ml,
                Instant::now(),
                MotionTier::Full,
            );
            let mut mc = LyricsMotion::default();
            let sc = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                15_000,
                false,
                center_style,
                &mut mc,
                Instant::now(),
                MotionTier::Full,
            );
            let il = current_item(&sl, &long_text);
            let ic = current_item(&sc, &long_text);
            assert!((il.scroll_px - want_scroll).abs() < 0.01);
            assert!(
                (ic.scroll_px - il.scroll_px).abs() < 1e-4,
                "居中与否不得改变滚动距离：{} vs {}",
                ic.scroll_px,
                il.scroll_px
            );
            assert_eq!(ic.align_ratio, Some(0.5), "居中仍把比例交给渲染层（滚动时由其忽略）");
            assert_eq!(il.align_ratio, Some(0.0));
            // 单行居中的交叉轴位移照常生效（与主轴滚动互不干扰）。
            assert_eq!(ic.rect.y, hl.lyrics_cur.y + horizontal_center_shift(&hl));
            assert_eq!(il.rect.y, hl.lyrics_cur.y);

            // (2) 竖排：Left vs Center 的可见格 / 主轴 y 位置必须完全一致（长行不平移、滚动不变）。
            let vl = layout_for(TaskbarEdge::Left);
            let mut ml = LyricsMotion::default();
            let sl = render_at(
                TaskbarEdge::Left,
                &bundle,
                15_000,
                false,
                left_style,
                &mut ml,
                Instant::now(),
                MotionTier::Full,
            );
            let mut mc = LyricsMotion::default();
            let sc = render_at(
                TaskbarEdge::Left,
                &bundle,
                15_000,
                false,
                center_style,
                &mut mc,
                Instant::now(),
                MotionTier::Full,
            );
            assert!(!sl.texts.is_empty() && sl.texts.len() == sc.texts.len());
            let cross = vertical_center_shift(&vl);
            for (a, b) in sl.texts.iter().zip(sc.texts.iter()) {
                assert_eq!(a.text, b.text, "长行对齐不得改变可见内容");
                assert_eq!(a.rect.y, b.rect.y, "长行（超槽）不做主轴平移，滚动位置不变：{}", a.text);
                assert_eq!(a.rect.x, vl.lyrics_cur.x, "Left 不横移");
                assert_eq!(
                    b.rect.x,
                    vl.lyrics_cur.x + cross,
                    "Center 单行交叉轴居中照常生效（与主轴滚动互不干扰）：{}",
                    b.text
                );
            }
        }

        // ---- 3a：竖排软擦亮局部进度 ----

        #[test]
        fn vertical_soft_karaoke_gives_each_item_its_local_progress() {
            let rest = rgba(ink_dark().rest);
            let lit = rgba(ink_dark().lit);
            let style = prod_style(); // feather 10% = 0.10em
            let base = Instant::now();

            // (1) 六个直立字，单段 6 字 3 秒；at=1.35s ⇒ f=0.45 ⇒ exact=2.7。
            //     局部进度：前两格 1.0、第三格 0.7、后三格 0.0。
            let text6 = "一二三四五六";
            let b6 = bundle_with("t-vsoft", vec![line(0, 3000, text6, Some(vec![word(0, 3000, 6)]))]);
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Left,
                &b6,
                1350,
                false,
                style,
                &mut m,
                base,
                MotionTier::Full,
            );
            assert_eq!(s.texts.len(), 6, "六个字各一格");
            let want_locals = [1.0f32, 1.0, 0.7, 0.0, 0.0, 0.0];
            for (i, it) in s.texts.iter().enumerate() {
                let f = it.lit_fraction.unwrap_or_else(|| panic!("第 {i} 格必须带局部擦亮进度"));
                assert!(
                    (f - want_locals[i]).abs() < 1e-4,
                    "第 {i} 格局部进度应为 {}，实际 {f}",
                    want_locals[i]
                );
                assert_eq!(it.karaoke_soft_em, 0.10, "第 {i} 格必须带软擦亮 feather=0.10em");
                assert_eq!(it.color, rest, "软擦亮下 item.color 必须是未唱色（不得预混）");
                assert_eq!(it.lit_color, lit, "第 {i} 格已唱色必须是配置的 lit 色");
            }

            // (2) 混排「我 love 你」= 1 直立 + 4 旋转 + 1 直立 = 6 字；f=0.5 ⇒ exact=3.0。
            //     我 → 1.0；" love " → (3.0−1)/4 = 0.5；你 → 0.0。
            let mixed = "我 love 你";
            let bm = bundle_with("t-vsoft-mix", vec![line(0, 3000, mixed, Some(vec![word(0, 3000, 6)]))]);
            let mut m = LyricsMotion::default();
            let s = render_at(
                TaskbarEdge::Left,
                &bm,
                1500,
                false,
                style,
                &mut m,
                base,
                MotionTier::Full,
            );
            assert_eq!(s.texts.len(), 3, "混排应产出：我 / 「 love 」/ 你");
            let wo = current_item(&s, "我");
            let love = current_item(&s, " love ");
            let ni = current_item(&s, "你");
            assert_eq!(wo.lit_fraction, Some(1.0), "直立字「我」已唱满");
            assert!(
                (love.lit_fraction.unwrap() - 0.5).abs() < 1e-4,
                "旋转段局部进度应为 0.5"
            );
            assert_eq!(ni.lit_fraction, Some(0.0), "直立字「你」尚未唱");
            for it in [wo, love, ni] {
                assert_eq!(it.karaoke_soft_em, 0.10, "旋转段与直立格都必须带 soft feather");
                assert_eq!(it.color, rest, "软擦亮下不预混：item.color 留未唱色");
                assert_eq!(it.lit_color, lit, "已唱色统一用配置 lit 色");
            }
        }

        /// 歌词升级 L5：真实逐字词段（携带每段文本与起止）驱动横排 TextItem 的逐字进度，
        /// 无逐字信息时绝不伪造；词段字符数与显示行不齐时退回行级比例。
        #[test]
        fn l5_word_spans_drive_karaoke_without_faking() {
            let style = LyricsStyleOptions {
                karaoke: LyricsKaraokeConfig {
                    enabled: true,
                    feather_percent: 10,
                    lit_color: LyricColorPreset::WarmGold,
                    rest_color: LyricColorPreset::SkyBlue,
                    lit_opacity: 100,
                    rest_opacity: 100,
                },
                ..Default::default()
            };
            let text = "一二三四";
            let words = vec![
                Word::new(Duration::from_millis(0), Duration::from_millis(1000), "一"),
                Word::new(Duration::from_millis(1000), Duration::from_millis(2000), "二"),
                Word::new(Duration::from_millis(2000), Duration::from_millis(3000), "三"),
                Word::new(Duration::from_millis(3000), Duration::from_millis(4000), "四"),
            ];
            let bundle = bundle_with("t-l5-spans", vec![line(0, 4000, text, Some(words.clone()))]);
            let mut m = LyricsMotion::default();
            let scene = render_at(
                TaskbarEdge::Top,
                &bundle,
                1500,
                false,
                style,
                &mut m,
                Instant::now(),
                MotionTier::Full,
            );
            let item = current_item(&scene, text);
            assert!(item.has_word_spans(), "真实逐字源必须接入 word_spans");
            // 一、二已唱满，三、四未唱：不按整行线性摊到每个字。
            assert!(item.lit_fraction.is_none() || item.has_word_spans());
            // 竖排逐格路径同样消费真实词段（不伪造、不崩）。
            let mut vm = LyricsMotion::default();
            let vscene = render_at(
                TaskbarEdge::Left,
                &bundle,
                1500,
                false,
                style,
                &mut vm,
                Instant::now(),
                MotionTier::Full,
            );
            assert!(
                vscene
                    .texts
                    .iter()
                    .any(|it| it.text == "一" && it.lit_fraction == Some(1.0))
            );
            assert!(
                vscene
                    .texts
                    .iter()
                    .any(|it| it.text == "二" && (it.lit_fraction.unwrap() - 0.5).abs() < 1e-4)
            );
            assert!(
                vscene
                    .texts
                    .iter()
                    .any(|it| it.text == "三" && it.lit_fraction == Some(0.0))
            );
        }

        /// v1.3 用户裁决（2026-12-19）：有 YRC 才逐字擦亮；只有 LRC 行级时间
        /// 的歌曲**不伪造逐字进度**，整行保持单色、不擦亮、无过渡带。
        /// 横排与竖排两条渲染路径都必须遵守。
        /// 批次 8 解耦（2026-12-25 三修复之一）：无逐字时整行当前行走 plain 入口，
        /// 颜色跟「已唱」配置色（默认白 a255），不再跟主题墨色。
        #[test]
        fn lrc_only_line_does_not_fake_word_level_karaoke() {
            let bundle = bundle_with("t-lrc-only", vec![line(0, 8000, "一二三四五六", None)]);
            let style = LyricsStyleOptions {
                karaoke: LyricsKaraokeConfig {
                    enabled: true,
                    feather_percent: 20,
                    lit_color: LyricColorPreset::WarmGold,
                    rest_color: LyricColorPreset::SkyBlue,
                    lit_opacity: 100,
                    rest_opacity: 100,
                },
                ..Default::default()
            };
            assert!(
                bundle.lyrics.word_progress(0, Duration::from_millis(2000)).is_none(),
                "前提：本曲只有 LRC 行级时间，没有任何逐字数据"
            );
            // 批次 8 三修复之一：plain 入口 = 「已唱」配置色（WarmGold @ 100%）。
            let plain = resolve_lyric_color_preset(LyricColorPreset::WarmGold, 100);

            for edge in [TaskbarEdge::Left, TaskbarEdge::Bottom] {
                let mut m = LyricsMotion::default();
                let s = render_at(
                    edge,
                    &bundle,
                    2000,
                    false,
                    style,
                    &mut m,
                    Instant::now(),
                    MotionTier::Full,
                );
                if edge == TaskbarEdge::Left {
                    assert_eq!(s.texts.len(), 6, "竖排六个字各一格");
                } else {
                    assert!(
                        s.texts.iter().any(|t| t.text == "一二三四五六"),
                        "横排当前行应整句一个 TextItem"
                    );
                }
                for (i, it) in s.texts.iter().enumerate() {
                    assert_eq!(
                        it.lit_fraction, None,
                        "{edge:?} 第 {i} 格只有 LRC，不得伪造逐字擦亮进度"
                    );
                    assert_eq!(it.karaoke_soft_em, 0.0, "{edge:?} 第 {i} 格只有 LRC，不得带软过渡带");
                    assert_eq!(
                        it.color, plain,
                        "{edge:?} 第 {i} 格必须整行用「已唱」配置色（plain 入口），不得残留主题墨色"
                    );
                    assert_eq!(it.lit_color, it.color, "{edge:?} 第 {i} 格不得残留已唱色");
                }
            }
        }

        /// 只有 LRC 的歌曲不仅不擦亮，长行滚动也保持旧的匀速跑马灯：
        /// 不能拿「整行时间按字均摊」的伪进度当滚动锚点（那会跟着错误的
        /// 唱词位置提前滚走）。有 YRC 的锚点滚动由既有用例覆盖。
        #[test]
        fn lrc_only_long_line_uses_marquee_not_guessed_anchor() {
            let long_text: String = (0..30).map(|i| char::from_u32(0x4E00 + i).unwrap()).collect();
            let bundle = bundle_with("t-lrc-marquee", vec![line(0, 30_000, &long_text, None)]);
            let style = LyricsStyleOptions::default();
            let base = Instant::now();
            // `render_at` 会自动把 `LYRIC_DELAY` 补回去，所以 build 内部 at=15s。
            let elapsed = Duration::from_millis(15_000);
            let want_scroll = marquee_offset(elapsed, DPI);
            assert!(want_scroll > 0.0, "前提：长行已超过跑马灯停留时间");

            // 横排：直接量 build_lyrics 交给渲染层的滚动量。
            let hl = layout_for(TaskbarEdge::Bottom);
            let h_content = vertical_content_len(&long_text, cur_px(), DPI);
            let guessed_h = anchored_scroll(0.5, h_content, hl.lyrics_cur.w as f32);
            assert!(
                (want_scroll - guessed_h).abs() > 1.0,
                "前提：匀速滚动与伪逐字锚点必须可区分（marquee={want_scroll} anchor={guessed_h}）"
            );
            let mut hm = LyricsMotion::default();
            let hs = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                15_000,
                false,
                style,
                &mut hm,
                base,
                MotionTier::Full,
            );
            let hc = current_item(&hs, &long_text);
            assert_eq!(hc.lit_fraction, None, "只有 LRC ⇒ 不擦亮");
            assert!(
                (hc.scroll_px - want_scroll).abs() < 0.01,
                "横排只有 LRC 时应匀速滚动 {want_scroll}，实际 {}（伪锚点 {guessed_h}）",
                hc.scroll_px
            );

            // 竖排：滚动直接减进格子坐标，量第一格可见字与按匀速公式算出的首格。
            let vl = layout_for(TaskbarEdge::Left);
            let v_content = vertical_content_len(&long_text, cur_px(), DPI);
            let slot_h = vl.lyrics_cur.h as f32;
            let applied = want_scroll.clamp(0.0, (v_content - slot_h).max(0.0));
            let cell = cur_px();
            let first = (0..30usize)
                .find(|&i| i as f32 * (cell + gap_px()) + cell > applied)
                .expect("至少有一格可见");
            let guessed_v = anchored_scroll(0.5, v_content, slot_h);
            assert!(
                (applied - guessed_v.clamp(0.0, (v_content - slot_h).max(0.0))).abs() > 1.0,
                "前提：竖排匀速滚动与伪逐字锚点必须可区分（applied={applied} anchor={guessed_v}）"
            );
            let mut vm = LyricsMotion::default();
            let vs = render_at(
                TaskbarEdge::Left,
                &bundle,
                15_000,
                false,
                style,
                &mut vm,
                base,
                MotionTier::Full,
            );
            assert!(!vs.texts.is_empty(), "前提：竖排长行应画出可见格");
            for item in &vs.texts {
                assert_eq!(item.lit_fraction, None, "只有 LRC ⇒ 竖排也不擦亮");
            }
            let want_first = char::from_u32(0x4E00 + first as u32).unwrap().to_string();
            assert_eq!(
                vs.texts[0].text, want_first,
                "竖排只有 LRC 时应按匀速跑马灯滚到首格 {want_first}（伪锚点会停在另一格），实际 {}",
                vs.texts[0].text
            );
        }

        /// 生产竖排路径的 GPU 像素级取证：不能只断言 `TextItem` 字段。
        /// 用用户实际使用的「左侧竖排任务栏 + 逐字进度 + 软过渡带」渲染真实场景，
        /// 分别统计暖色（已唱）/冷色（未唱）/中间色像素，确保设置最终真的改变屏幕。
        #[test]
        fn vertical_product_karaoke_paints_lit_rest_and_blended_pixels() {
            use meowody_core::LyricAlignment;

            let style = LyricsStyleOptions {
                karaoke: LyricsKaraokeConfig {
                    enabled: true,
                    feather_percent: 20,
                    lit_color: LyricColorPreset::WarmGold,
                    rest_color: LyricColorPreset::SkyBlue,
                    lit_opacity: 100,
                    rest_opacity: 100,
                },
                layout: meowody_core::LyricsLayoutConfig {
                    alignment: LyricAlignment::Left,
                    center_last_only: false,
                    animate_centering: false,
                },
                ..Default::default()
            };
            let bundle = bundle_with(
                "pixel-vertical",
                vec![
                    // 用「中」而不是「三」：「三」只有三条横画，过渡带恰好落在
                    // 第二、三横之间的留白时没有任何中间色像素（不是实现问题）；
                    // 「中」的竖画贯穿整格，能稳定检验过渡带真的混色。
                    line(0, 6000, "中中中中中中", Some(vec![word(0, 6000, 6)])),
                    line(6000, 9000, "七八九十", None),
                ],
            );
            let mut motion = LyricsMotion::default();
            let scene = render_at(
                TaskbarEdge::Left,
                &bundle,
                2700,
                false,
                style,
                &mut motion,
                Instant::now(),
                MotionTier::Full,
            );
            let mut gpu = meowody_render::GpuContext::new().expect("GPU required for pixel evidence");
            let frame = gpu.render(&scene).expect("render vertical product lyrics");
            // 只看当前行所在的那一列（Left 停靠时当前行在右列，下一行在左列，颜色不同）。
            let cur_x = scene
                .texts
                .iter()
                .find(|t| t.vertical && t.lit_fraction.is_some())
                .expect("current vertical item")
                .rect
                .x;
            let (mut warm, mut cool, mut mixed) = (0usize, 0usize, 0usize);
            for y in 0..frame.height {
                for x in cur_x as u32..frame.width.min(cur_x as u32 + 28) {
                    let i = (y * frame.stride + x * 4) as usize;
                    let (b, _g, r, a) = (
                        i32::from(frame.pixels[i]),
                        i32::from(frame.pixels[i + 1]),
                        i32::from(frame.pixels[i + 2]),
                        frame.pixels[i + 3],
                    );
                    if a < 64 {
                        continue;
                    }
                    // 金 FFD166（R 高）vs 蓝 7CC4FF（B 高）：差值显著分冷暖；
                    // 中间两色在 sRGB 下接近中性，|R-B| 很小，归为 mixed。
                    if r > b + 38 {
                        warm += 1;
                    } else if b > r + 38 {
                        cool += 1;
                    } else if a >= 200 {
                        mixed += 1;
                    }
                }
            }
            assert!(
                warm > 0,
                "竖向当前行必须画出已唱金色像素（实际 warm={warm} cool={cool} mixed={mixed}）"
            );
            assert!(
                cool > 0,
                "竖向当前行必须画出未唱蓝色像素（实际 warm={warm} cool={cool} mixed={mixed}）"
            );
            assert!(
                mixed > 0,
                "过渡带必须产生金蓝之间的中间色像素（实际 warm={warm} cool={cool} mixed={mixed}）"
            );
        }

        // ============================================================
        // 批次 4a：组件间距 —— 渲染链路接线
        // ============================================================

        /// 带指定间距配置的生产样式（4a 渲染接线用）。
        fn spacing_style(spacing: meowody_core::LyricsSpacingConfig) -> LyricsStyleOptions {
            let mut style = prod_style();
            style.spacing = spacing;
            style
        }

        /// 以给定间距走完整渲染链路（layout → build_lyrics_with_motion → TextItem）。
        #[allow(clippy::too_many_arguments)]
        fn render_spaced(
            edge: TaskbarEdge,
            bundle: &LyricsBundle,
            at_ms: u64,
            playing: bool,
            style: LyricsStyleOptions,
            motion: &mut LyricsMotion,
            now: Instant,
            tier: MotionTier,
        ) -> Scene {
            let mut scene = scene_for(edge);
            build_lyrics_with_motion(
                &mut scene,
                layout_for_spacing(edge, style.spacing),
                Theme::DARK,
                DPI,
                Duration::from_millis(test_lyric_raw_ms(at_ms)),
                bundle,
                playing,
                meowody_core::lyric_font_px(DPI),
                LyricsDisplayOptions::default(),
                style,
                &PosterFallback::default(),
                motion,
                now,
                tier,
            );
            scene
        }

        fn text_names(scene: &Scene) -> Vec<String> {
            scene.texts.iter().map(|t| t.text.clone()).collect()
        }

        fn rect_tuple(r: Rect) -> (i32, i32, i32, i32) {
            (r.x, r.y, r.w, r.h)
        }

        fn alpha_scaled(c: Rgba8, factor: f32) -> Rgba8 {
            Rgba8::rgba(c.r, c.g, c.b, (f32::from(c.a) * factor).round() as u8)
        }

        #[test]
        fn batch4_spacing_presets_change_rendered_layout_in_horizontal_and_vertical() {
            let bundle = bundle_with(
                "track-4a-presets",
                vec![
                    line(0, 4000, "第一句", None),
                    line(4000, 8000, "第二句歌词", None),
                    line(8000, 12000, "第三句", None),
                ],
            );
            let base = Instant::now();
            let compact = meowody_core::LyricsSpacingConfig {
                preset: meowody_core::LyricSpacingPreset::Compact,
                ..Default::default()
            };
            let balanced = meowody_core::LyricsSpacingConfig::default();
            let rich = meowody_core::LyricsSpacingConfig {
                preset: meowody_core::LyricSpacingPreset::Rich,
                ..Default::default()
            };

            // 横排（批次 6 + v1.11.1）：大字按旧两行块居中锚定、小字新字号 16 再上提 1 Epx——
            // 墨迹间隙 ≥ 1 Epx、底距 ≥ 4 Epx，所以 19/16 字号 @96dpi 下三档的行槽位（y）不再随档位变化；档位推动的是歌词起点
            // （封面 / 频谱占位）与竖排列间距。渲染出的 TextItem 必须逐档落在 layout 给的槽位上。
            let mut rows = Vec::new();
            for spacing in [compact, balanced, rich] {
                let layout = layout_for_spacing(TaskbarEdge::Bottom, spacing);
                let mut motion = LyricsMotion::default();
                let scene = render_spaced(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    spacing_style(spacing),
                    &mut motion,
                    base,
                    MotionTier::Full,
                );
                let cur = current_item(&scene, "第一句");
                let next = current_item(&scene, "第二句歌词");
                assert_eq!(rect_tuple(cur.rect), rect_tuple(layout.lyrics_cur));
                assert_eq!(rect_tuple(next.rect), rect_tuple(layout.lyrics_next));
                assert_eq!(cur.font_px, cur_px(), "间距档只动间距，不动字号");
                rows.push((layout.lyrics_cur, layout.lyrics_next, next.rect.y));
            }
            // 歌词起点：紧凑 < 均衡 < 信息丰富（封面/频谱占位逐档变宽）。
            assert!(rows[0].0.x < rows[1].0.x, "紧凑档歌词应比均衡档更靠左");
            assert!(rows[1].0.x < rows[2].0.x, "信息丰富档歌词应比均衡档更靠右");
            // 行槽位与墨迹几何三档一致（默认 next_line_offset=2）：大字行盒 6..25（不动），
            // v1.11.1 小字槽 27..43（h16，墨迹 27..41）⇒ 槽间隙 2 Epx、实际墨迹间隙 3 Epx
            // （基础 2 − 上提 1 + 错开 2）、墨迹底距 6 Epx（≥ 4 硬约束）。
            for (cur, next, _) in &rows {
                let cur_ink = (cur.h - 1).max(1);
                let next_ink = (next.h - 1).max(1);
                assert_eq!((cur.y, cur.h), (6, 19), "当前行槽位不随间距档位移动");
                assert_eq!((next.y, next.h), (27, 16), "下一行槽位不随间距档位移动；小字 16 高");
                assert_eq!(
                    next.y - (cur.y + cur_ink),
                    3,
                    "墨迹间隙 = 2 Epx 基础 − 上提 1 Epx + 2 Epx 错开"
                );
                assert_eq!(48 - (next.y + next_ink), 6, "墨迹底距 6 Epx，守住 ≥ 4 Epx 安全边距");
            }
            assert_eq!(rows[2].2, rows[2].1.y, "下一行必须画在 layout.lyrics_next 上");

            // 竖排：列间距随同一档位变宽（当前列 / 下一列的交叉轴槽位拉开），渲染位置一致。
            let text = "第一句";
            let vert_bundle = bundle_with(
                "track-4a-vert",
                vec![line(0, 4000, text, None), line(4000, 8000, "第二句", None)],
            );
            let mut cols = Vec::new();
            for spacing in [compact, balanced, rich] {
                let layout = layout_for_spacing(TaskbarEdge::Left, spacing);
                assert_ne!(layout.rotation_deg, 0, "前提：左侧任务栏竖排");
                let mut motion = LyricsMotion::default();
                let scene = render_spaced(
                    TaskbarEdge::Left,
                    &vert_bundle,
                    1000,
                    true,
                    spacing_style(spacing),
                    &mut motion,
                    base,
                    MotionTier::Full,
                );
                let cur = current_item(&scene, "第");
                assert_eq!((cur.rect.x, cur.rect.w), (layout.lyrics_cur.x, layout.lyrics_cur.w));
                let first_y = current_item(&scene, "二");
                cols.push((layout.lyrics_cur, layout.lyrics_next, first_y.rect.y));
            }
            // 列间距（当前列与下一列之间的空白）= column_gap + 下一行错开量，逐档变宽；
            // 下一列随之向物理边界挪。当前列的 x 只在跨过取整边界时变化，不做严格单调假设。
            let col_gap = |(cur, next, _): &(Rect, Rect, i32)| cur.x - (next.x + next.w);
            assert!(col_gap(&cols[0]) < col_gap(&cols[1]), "竖排紧凑档的列间距应小于均衡档");
            assert!(col_gap(&cols[1]) < col_gap(&cols[2]), "竖排信息丰富档的列间距应最大");
            assert!(
                cols[0].1.x >= cols[1].1.x && cols[1].1.x >= cols[2].1.x,
                "列间距越大，下一列越靠物理边界"
            );
            // 竖排主字距随档位缩放：main_gap_px = round(font × 2/19 × scale%)；
            // 19px 下紧凑 75% ⇒ 2、均衡 100% ⇒ 2、丰富 150% ⇒ 3（紧凑 / 均衡同取整到 2px）。
            assert!(cols[0].2 <= cols[1].2);
            assert!(cols[1].2 < cols[2].2, "竖排主字距应随档位变大（丰富 3px > 均衡 2px）");
        }

        #[test]
        fn batch4_spacing_controls_wire_to_layout_and_render() {
            let bundle = bundle_with(
                "track-4a-controls",
                vec![line(0, 4000, "第一句歌词", None), line(4000, 8000, "第二句歌词", None)],
            );
            let base = Instant::now();
            let spacing = meowody_core::LyricsSpacingConfig::default();
            let def_layout = layout_for(TaskbarEdge::Bottom);

            // 1) 下一行错开量：批次 6 起横排墨迹块居中且底距 ≥ 4 Epx。v1.11.1 默认字号 19/16 @96dpi：
            //    大字锚点仍为大字墨迹 18 + 2 + 旧小字 16 = 36 居中 → 大字顶 y=6 不动；实际小字
            //    （墨迹 15）按旧槽顶 26 上提 1 → 无错开 y=25。默认错开 2px → y=27；调大 offset 到 4px
            //    还能实际生效到安全上限 y=29（29+15 墨迹底 44 = 底距 4），布局与渲染一致（见下）。
            let shifted = meowody_core::LyricsSpacingConfig {
                next_line_offset_epx: 4,
                ..spacing
            };
            let shifted_layout = layout_for_spacing(TaskbarEdge::Bottom, shifted);
            let base_gap = def_layout.lyrics_next.y - def_layout.lyrics_cur.bottom();
            let shifted_gap = shifted_layout.lyrics_next.y - shifted_layout.lyrics_cur.bottom();
            assert_eq!(
                shifted_gap - base_gap,
                2,
                "v1.11.1 上提后底边余量更大：offset 2→4 真实多错开 2px（y 27→29）"
            );
            assert_eq!(
                base_gap, 2,
                "默认槽：大字行盒 6..25 / 小字 27..43：槽间隙 2px、墨迹间隙 3px"
            );
            assert_eq!(shifted_layout.lyrics_next.y, 29);
            assert_eq!(
                48 - (shifted_layout.lyrics_next.y + shifted_layout.lyrics_next.h - 1),
                4,
                "截住之后墨迹底距仍为 4 Epx"
            );
            assert_eq!(
                rect_tuple(shifted_layout.lyrics_cur),
                rect_tuple(def_layout.lyrics_cur),
                "错开量只动下一行，不该把当前行也推走"
            );
            // 有富余时才真的错开：实际字号 19/16（大字锚点仍按旧 19/17 居中），offset 0 时
            // base_next_top=25（无错开），offset 2 → 27；offset 4 → 29，offset 再大也被
            // max_next_top=48−4−15=29 截住。
            let roomy = |offset: u8| {
                let (layout, _) = compute_layout_with_report(&LayoutInput {
                    lyric_cur_epx: 19,
                    lyric_next_epx: 16,
                    edge: TaskbarEdge::Bottom,
                    dpi: DPI,
                    host_len_px: HOST_LEN as i32,
                    host_thickness_px: HOST_THICK as i32,
                    lyrics_visible: true,
                    spacing: meowody_core::LyricsSpacingConfig {
                        next_line_offset_epx: offset,
                        ..spacing
                    },
                });
                layout
            };
            assert_eq!(
                roomy(0).lyrics_next.y,
                25,
                "无错开：小字槽顶 25（墨迹 25..40），大字仍在 6..24"
            );
            assert_eq!(roomy(2).lyrics_next.y, 27, "错开 2px：小字槽顶 27，墨迹 27..42");
            assert_eq!(
                roomy(4).lyrics_next.y,
                29,
                "错开 4px：小字槽顶 29，墨迹底 44 = 安全边距 4 Epx"
            );
            let mut motion = LyricsMotion::default();
            let scene = render_spaced(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                spacing_style(shifted),
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(
                rect_tuple(current_item(&scene, "第一句歌词").rect),
                rect_tuple(shifted_layout.lyrics_cur)
            );
            assert_eq!(
                rect_tuple(current_item(&scene, "第二句歌词").rect),
                rect_tuple(shifted_layout.lyrics_next)
            );

            // 2) 固定歌词框宽度：槽宽收到 200，渲染出的行也真的只有 200 宽。
            let fixed = meowody_core::LyricsSpacingConfig {
                lyric_box_width_epx: 200,
                ..spacing
            };
            let fixed_layout = layout_for_spacing(TaskbarEdge::Bottom, fixed);
            assert_eq!(fixed_layout.lyrics_cur.w, 200);
            assert!(
                fixed_layout.lyrics_cur.w < def_layout.lyrics_cur.w,
                "200 Epx 必须比自动宽度窄"
            );
            let mut motion = LyricsMotion::default();
            let scene = render_spaced(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                spacing_style(fixed),
                &mut motion,
                base,
                MotionTier::Full,
            );
            let cur = current_item(&scene, "第一句歌词");
            assert_eq!(cur.rect.w, 200, "TextItem 的宽度必须跟着固定框宽走");
            assert_eq!(
                cur.rect.h,
                cur_px() as i32,
                "字块高 = 当前字号 19（1.25 只用于排版行距 line_px）"
            );
            assert!(cur.single_line, "横排当前行必须单行滚动，不折行");
            let content_len = vertical_content_len_with_spacing("第一句歌词", cur_px(), DPI, &fixed);
            assert!(
                content_len < 200.0,
                "5 字 × 19px 实测 {content_len}px 装得下 200px 槽，不该滚动"
            );
            // LRC 无逐字数据时 scroll_px 只是全局匀速跑马灯相位（静止 900ms 后每 100ms 走 2.4px），
            // 与槽宽无关；真正夹取由绘制层的 max_scroll 做。
            assert!(
                (cur.scroll_px - 2.4).abs() < 0.01,
                "at=1000ms 刚过 900ms 静止期：相位 2.4px"
            );
            assert_eq!(
                rect_tuple(current_item(&scene, "第二句歌词").rect),
                rect_tuple(fixed_layout.lyrics_next)
            );

            // 3) 封面四周留白：只内缩画面，不改封面占位；DPI 换算对得上。
            let margin = meowody_core::LyricsSpacingConfig {
                cover_margin_epx: 6,
                ..spacing
            };
            let margin_layout = layout_for_spacing(TaskbarEdge::Bottom, margin);
            assert_eq!(
                rect_tuple(margin_layout.cover),
                rect_tuple(def_layout.cover),
                "留白只内缩画面，不改布局占位"
            );
            let cfg_default = meowody_core::LyricsConfig::default();
            let cfg_margin = meowody_core::LyricsConfig {
                spacing: margin,
                ..Default::default()
            };
            let rect_def = cover_draw_rect(def_layout.cover, DPI, &cfg_default);
            let rect_margin = cover_draw_rect(margin_layout.cover, DPI, &cfg_margin);
            // cover_draw_rect = 48 - 2*(固定内缩 2px + cover_margin 留白)。
            assert_eq!(
                rect_tuple(rect_def),
                (4, 4, 40, 40),
                "默认：固定内缩 2 + 留白 2 = 4px 边 → 40px 画面"
            );
            assert_eq!(
                rect_tuple(rect_margin),
                (8, 8, 32, 32),
                "留白 6px：固定内缩 2 + 6 = 8px 边 → 32px 画面"
            );
            // 生产代码确实把配置喂给了 cover_draw_rect（不是只存在于函数库）。
            let src = include_str!("session.rs");
            assert!(
                src.contains("let cover_draw = cover_draw_rect(l.cover, self.placement.dpi, &lyrics_config);"),
                "build_scene 必须用当前 lyrics_config 调 cover_draw_rect"
            );

            // 4) 歌词槽末端渐隐带长度：只影响贴着槽底被截断的格，且长带弱于短带、绝不裁字。
            let long_text: String = "一二三四五六七八九十".repeat(3);
            let bundle_long = bundle_with(
                "track-4a-fade",
                vec![line(0, 10000, &long_text, None), line(10000, 12000, "下一句", None)],
            );
            let short_fade = meowody_core::LyricsSpacingConfig {
                lyric_edge_fade_epx: 6,
                ..spacing
            };
            let mut m_short = LyricsMotion::default();
            let s_short = render_spaced(
                TaskbarEdge::Left,
                &bundle_long,
                1400,
                true,
                spacing_style(short_fade),
                &mut m_short,
                base,
                MotionTier::Full,
            );
            let mut m_long = LyricsMotion::default();
            let s_long = render_spaced(
                TaskbarEdge::Left,
                &bundle_long,
                1400,
                true,
                spacing_style(spacing),
                &mut m_long,
                base,
                MotionTier::Full,
            );
            let plain = rgba(ink_dark().plain);
            // 30 个字竖排滚动 1400ms 后（静止 900ms 后以 24px/s 滚了 12px），槽底被截断的
            // 最后一格是第 17 个字「七」（y=470，槽底 480，h 只剩 10px）。
            let lowest = |scene: &Scene| -> (String, i32, Rgba8) {
                let item = scene
                    .texts
                    .iter()
                    .filter(|t| t.rect.y > 300)
                    .max_by_key(|t| t.rect.y)
                    .expect("槽底被截断的那一格必须仍画出（渐隐不是裁字）");
                (item.text.clone(), item.rect.y, item.color)
            };
            let (short_ch, short_y, short_last) = lowest(&s_short);
            let (long_ch, long_y, long_last) = lowest(&s_long);
            assert_eq!((short_ch.as_str(), short_y), ("七", 470));
            assert_eq!((long_ch.as_str(), long_y), ("七", 470));
            assert_eq!(short_last, plain, "6px 渐隐带（起点 474）下 y=470 的槽底格不应被削");
            let fade = 1.0 - (470.0 - (480.0 - 24.0)) / 24.0; // 带内 y=470：fade=10/24
            assert_eq!(
                long_last.a,
                (f32::from(plain.a) * fade).round() as u8,
                "24px 带内槽底格（y=470，带起点 456）alpha 应乘 fade=0.4167 → 96"
            );
            assert!(long_last.a < short_last.a, "渐隐带越长，槽底格越淡");
            // 渐隐带外的字不受影响：同一个「三」在 y=386（带起点 456 之上）应保持原样。
            let three_outside_band = s_long
                .texts
                .iter()
                .rfind(|t| t.text == "三")
                .expect("「三」应出现在渐隐带外的 y=386 位置")
                .clone();
            assert_eq!(three_outside_band.rect.y, 386);
            assert_eq!(three_outside_band.color, plain, "渐隐带之外的字 alpha 不能变");
        }

        // ============================================================
        // 批次 6：歌词海报与状态微交互 —— 换句 / 切歌过渡（原位交叉淡入淡出）
        // ============================================================
        //
        // v2.6.1 换行 / 切歌统一走**临界阻尼弹簧 + 错峰整列位移**时间线（D=180/300/480ms，单行与成对同参数）：
        // - 位移弹簧 `SpringSpec::new(0.72·D, 1.0)`（临界阻尼，无过冲 / 不回弹）：旧行（L1 + L2，
        //   L2 错峰 0.12D）从快照位移 / 速度向离场方向 +6 Epx 移出；新行（L1 延迟 0.34D，L2 再错峰
        //   0.12D）自反侧 -12 Epx 以 0 初速单调滑向 0（shift 始终 ≤ 0，直接平滑到位）；
        // - alpha 走独立的临界阻尼 alpha 弹簧（响应 0.72·response，alpha_settle 后精确取 1 / 0，
        //   无过冲 / 回闪）；整段到新 L2 收敛 total = 1.36D（标准档 408ms）；
        // - 位移按物理像素 f32 拆成整数槽位 + glyphon 亚像素偏移；
        // - 切歌与换句同效；Reduced 仍是 100ms 线性纯 alpha 无位移 / 无延迟 / 无错峰；
        // - 过渡中再换行：上一段的目标行按当前**实际位移 / 速度 / alpha**当新起点（Apple 连续打断），
        //   上一段旧行仍可见时最多留一层 ghost（同样按自己的在屏状态继续淡出）。
        // 期望值全部由下方 `RefTimeline` + `meowody_core::SpringSpec` 独立重算（不调生产弹簧路径）。

        #[allow(clippy::too_many_arguments)]
        fn render_with_fallback(
            edge: TaskbarEdge,
            bundle: &LyricsBundle,
            fallback: &PosterFallback,
            at_ms: u64,
            playing: bool,
            style: LyricsStyleOptions,
            motion: &mut LyricsMotion,
            now: Instant,
            tier: MotionTier,
        ) -> Scene {
            let mut scene = scene_for(edge);
            build_lyrics_with_motion(
                &mut scene,
                layout_for(edge),
                Theme::DARK,
                DPI,
                Duration::from_millis(test_lyric_raw_ms(at_ms)),
                bundle,
                playing,
                meowody_core::lyric_font_px(DPI),
                LyricsDisplayOptions::default(),
                style,
                fallback,
                motion,
                now,
                tier,
            );
            scene
        }

        // ============================================================
        // v2.6.0 弹簧（v2.6.1 起临界阻尼、无过冲 / 不回弹）+ 错峰换行 / 切歌时间线（测试内独立重算）
        // ============================================================
        //
        // 期望值全部按公开比例 + `meowody_core::SpringSpec` 独立重算（不调会话里的
        // `RowTransitionTiming` / `enter_row_state` / `leave_row_state`；弹簧公式本身由 core 单测钉住）：
        // - 位移弹簧：`SpringSpec::new(0.72·D, HANDOFF_SPRING_DAMPING_RATIO = 1.0)`（临界阻尼）；
        //   旧行从快照位移 / 速度向 `+exit_shift_epx`（6 Epx）离场，新行自 `-enter_shift_epx`
        //   （-12 Epx）以 0 初速单调滑向 0（无过冲、不回弹、始终 ≤ 0）；
        // - alpha 弹簧：独立的临界阻尼 `SpringSpec::new(0.72·response, 1.0)`，在
        //   `alpha_settle = response × 0.72 × 1.25`（标准档 194.4ms）后精确取 1 / 0（无过冲、无回闪）；
        // - 时间线：`enter_delay = 0.34·D`（新 L1 启动），`stagger = 0.12·D`（L2 退场与入场都错峰），
        //   `settle = response × 1.25`；整段到新 L2 收敛 `total = enter_delay + stagger + settle =
        //   1.36·D`（标准档 D=300 ⇒ 408ms）；
        // - 方向表（屏幕坐标）：横排离场 `(0,-1)`；竖排左 `(+1,0)`、右 `(-1,0)`。
        //   `motion = 离场方向 × shift_epx`（DPI=96 ⇒ 1 Epx = 1 px）：整数槽位 `round(motion)`，
        //   小数进 `subpixel_offset`。
        #[derive(Clone, Copy)]
        struct RefTimeline {
            response: f32,
            damping: f32,
            settle: f32,
            delay: f32,
            stagger: f32,
            alpha_response: f32,
            alpha_settle: f32,
            exit_epx: f32,
            enter_epx: f32,
        }

        impl RefTimeline {
            fn from_d(d: f32) -> Self {
                let response = d * 0.72;
                Self {
                    response,
                    damping: meowody_core::HANDOFF_SPRING_DAMPING_RATIO,
                    settle: response * 1.25,
                    delay: d * 0.34,
                    stagger: d * 0.12,
                    alpha_response: response * 0.72,
                    alpha_settle: response * 0.72 * 1.25,
                    exit_epx: 6.0,
                    enter_epx: 12.0,
                }
            }

            fn total_ms(&self) -> f32 {
                self.delay + self.stagger + self.settle
            }

            fn spring(&self) -> meowody_core::SpringSpec {
                meowody_core::SpringSpec::new(self.response, self.damping)
            }

            /// 透明度弹簧（临界阻尼、无过冲）。
            fn alpha_spring(&self) -> meowody_core::SpringSpec {
                meowody_core::SpringSpec::new(self.alpha_response, 1.0)
            }

            /// 单行透明度进度：`e ≤ 0` 为 0；`e ≥ alpha_settle` 精确 1；其间临界阻尼 progress clamp。
            fn alpha_progress(&self, e: f32) -> f32 {
                if e <= 0.0 {
                    0.0
                } else if e >= self.alpha_settle {
                    1.0
                } else {
                    self.alpha_spring().progress(e).clamp(0.0, 1.0)
                }
            }

            /// 旧行退场（可带起始位移 / 初速度 / 起始 alpha）：返回 `(shift_epx, alpha)`。
            fn leave_state_from(
                &self,
                elapsed: f32,
                secondary: bool,
                start_epx: f32,
                v0_epx_per_ms: f32,
                from_alpha: f32,
            ) -> (f32, f32) {
                let e = elapsed - if secondary { self.stagger } else { 0.0 };
                if e <= 0.0 {
                    return (start_epx, from_alpha);
                }
                let shift = self.spring().displacement(e, start_epx, self.exit_epx, v0_epx_per_ms);
                let alpha = from_alpha * (1.0 - self.alpha_progress(e));
                (shift, alpha)
            }

            /// 旧行退场速度（Epx/ms）。
            fn leave_velocity_from(&self, elapsed: f32, secondary: bool, start_epx: f32, v0_epx_per_ms: f32) -> f32 {
                let e = elapsed - if secondary { self.stagger } else { 0.0 };
                if e <= 0.0 {
                    return 0.0;
                }
                self.spring().velocity(e, start_epx, self.exit_epx, v0_epx_per_ms)
            }

            /// 稳态旧行（起始 shift=0、初速 0、alpha=1）在 `elapsed` 时的 `(shift_epx, alpha)`。
            fn leave_state(&self, elapsed: f32, secondary: bool) -> (f32, f32) {
                self.leave_state_from(elapsed, secondary, 0.0, 0.0, 1.0)
            }

            /// 新行入场（L1：`enter_delay` 后；L2 再加 `stagger`）在 `elapsed` 时的 `(shift_epx, alpha)`。
            fn enter_state(&self, elapsed: f32, secondary: bool) -> (f32, f32) {
                let e = elapsed - self.delay - if secondary { self.stagger } else { 0.0 };
                if e <= 0.0 {
                    return (-self.enter_epx, 0.0);
                }
                let shift = self.spring().displacement(e, -self.enter_epx, 0.0, 0.0);
                (shift, self.alpha_progress(e))
            }

            /// 新行入场速度（Epx/ms）。
            fn enter_velocity(&self, elapsed: f32, secondary: bool) -> f32 {
                let e = elapsed - self.delay - if secondary { self.stagger } else { 0.0 };
                if e <= 0.0 {
                    return 0.0;
                }
                self.spring().velocity(e, -self.enter_epx, 0.0, 0.0)
            }
        }

        /// 各任务栏边下「离场方向」的屏幕单位向量（旧行沿它移出；新行自反侧滑入）。
        fn ref_exit_dir(edge: TaskbarEdge) -> (f32, f32) {
            match edge {
                TaskbarEdge::Bottom | TaskbarEdge::Top => (0.0, -1.0),
                TaskbarEdge::Left => (1.0, 0.0),
                TaskbarEdge::Right => (-1.0, 0.0),
            }
        }

        /// 有符号 `shift_epx` 在屏幕上的物理像素位移（DPI=96 ⇒ 1 Epx = 1 px）。
        fn ref_motion_px(edge: TaskbarEdge, shift_epx: f32) -> (f32, f32) {
            let dir = ref_exit_dir(edge);
            (dir.0 * shift_epx, dir.1 * shift_epx)
        }

        /// `shift_epx` 落到整数槽位 / 裁剪窗的偏移（`round(motion)`）。
        fn ref_slot(edge: TaskbarEdge, shift_epx: f32) -> (i32, i32) {
            let m = ref_motion_px(edge, shift_epx);
            (m.0.round() as i32, m.1.round() as i32)
        }

        /// `shift_epx` 落到 `TextItem::subpixel_offset` 的补数（motion − round(motion)）。
        fn ref_sub(edge: TaskbarEdge, shift_epx: f32) -> (f32, f32) {
            let m = ref_motion_px(edge, shift_epx);
            let s = ref_slot(edge, shift_epx);
            (m.0 - s.0 as f32, m.1 - s.1 as f32)
        }

        /// 标准档 D=300ms（短 180 / 长 480；换句与切歌共用同一套弹簧 + 错峰时间线）。
        const HANDOFF_D_MS: f32 = 300.0;

        fn handoff_ref() -> RefTimeline {
            RefTimeline::from_d(HANDOFF_D_MS)
        }

        /// v2.1 Q4：Reduced 档纯 alpha 100ms。
        const REDUCED_MS: f32 = 100.0;

        /// v2.6.1 核心时间线（标准档 D=300 ⇒ response 216 / 临界阻尼 1.0 / settle 270 /
        /// enter_delay 102 / stagger 36 / total 408）：临界阻尼位移弹簧 + 临界阻尼 alpha 弹簧 +
        /// L1/L2 错峰 + 全程无过冲 / 不回弹（新行 shift 始终 ≤ 0、单调滑向目标槽，旧行单调移出并
        /// 按 alpha_settle 归零）+ 旧行无残影收敛。期望值全部由 `RefTimeline`（SpringSpec）独立重算。
        #[test]
        fn v26_spring_handoff_stagger_monotonic_and_settle() {
            let bundle = bundle_with(
                "track-6-line-spring",
                vec![
                    line(0, 2000, "第一句", None),
                    line(2000, 4000, "第二句", None),
                    line(4000, 6000, "第三句", None),
                ],
            );
            let style = transition_style();
            assert_eq!(
                style.hover_fade_epx,
                f32::from(LyricsConfig::default().spacing.lyric_edge_fade_epx),
                "v2.1：默认右缘渐隐带读取配置（不再硬编码 16 Epx）"
            );
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let ink = ink_dark();
            let plain = rgba(ink.plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let tl = handoff_ref();
            // 时间线常量：与 core `TransitionTiming::from_total_ms(D)` 同一组比例（独立重算）。
            assert!((tl.response - 216.0).abs() < 1e-4, "response = 0.72·D = 216ms");
            assert_eq!(tl.damping, 1.0, "临界阻尼：无过冲 / 不回弹");
            assert_eq!(tl.damping, meowody_core::HANDOFF_SPRING_DAMPING_RATIO);
            assert!((tl.settle - 270.0).abs() < 1e-4, "settle = 1.25·response = 270ms");
            assert!((tl.delay - 102.0).abs() < 1e-3, "enter_delay = 0.34·D = 102ms");
            assert!((tl.stagger - 36.0).abs() < 1e-4, "stagger = 0.12·D = 36ms");
            assert!((tl.total_ms() - 408.0).abs() < 1e-3, "total = 1.36·D = 408ms");
            let timing = meowody_core::TransitionTiming::from_total_ms(HANDOFF_D_MS);
            let row_timing = RowTransitionTiming::from_style(&style, MotionTier::Full);
            assert_eq!(row_timing.response_ms, timing.response_ms);
            assert_eq!(row_timing.damping_ratio, timing.damping_ratio);
            assert_eq!(row_timing.damping_ratio, 1.0, "v2.6.1：位移弹簧临界阻尼（core 同值）");
            assert_eq!(timing.spring().damping_ratio, 1.0, "core 位移弹簧同样临界阻尼");
            assert_eq!(row_timing.settle_ms, timing.settle_ms);
            assert_eq!(row_timing.enter_delay_ms, timing.enter_delay_ms);
            assert_eq!(row_timing.stagger_ms, timing.stagger_ms);
            assert_eq!(row_timing.exit_shift_epx, timing.exit_shift_epx);
            assert_eq!(row_timing.enter_shift_epx, timing.enter_shift_epx);
            assert!(!row_timing.reduced);
            assert_eq!(
                row_timing.alpha_spring(),
                timing.alpha_spring(),
                "alpha 弹簧与 core `TransitionTiming::alpha_spring` 同口径"
            );
            assert_eq!(row_timing.alpha_settle_ms(), timing.alpha_settle_ms());
            assert!(
                (row_timing.alpha_settle_ms() - 194.4).abs() < 1e-3,
                "alpha_settle = response×0.72×1.25 = 194.4ms"
            );
            assert_eq!(
                timing.alpha_spring().damping_ratio,
                1.0,
                "alpha 临界阻尼：无过冲 / 回闪"
            );

            // 首帧：直接 snap 到第一句（不做过场）。
            let first = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&first), vec!["第一句", "第二句"]);
            assert_eq!(rect_tuple(current_item(&first, "第一句").rect), rect_tuple(cur));
            assert_eq!(rect_tuple(current_item(&first, "第二句").rect), rect_tuple(next));
            assert_eq!(current_item(&first, "第一句").color, plain);
            assert_eq!(current_item(&first, "第二句").color, next_ink);
            assert!(!motion.animating(), "首帧不做过渡");
            let steady_vertices = first.vertices.len();

            // elapsed=0（换句帧）：只画旧两行、未位移、alpha=1；新行 alpha=0 不画。
            let start_at = base + Duration::from_millis(40);
            let start = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at,
                MotionTier::Full,
            );
            assert!(motion.animating(), "换句帧必须启动过渡");
            assert_eq!(
                text_names(&start),
                vec!["第一句", "第二句"],
                "elapsed=0：只画旧行，新行未画"
            );
            assert_eq!(
                rect_tuple(start.texts[0].rect),
                rect_tuple(cur),
                "elapsed=0 旧 L1 尚未位移"
            );
            assert_eq!(
                rect_tuple(start.texts[1].rect),
                rect_tuple(next),
                "elapsed=0 旧 L2 尚未位移"
            );
            assert_eq!(start.texts[0].color, plain);
            assert_eq!(start.texts[1].color, next_ink);
            assert_eq!(start.vertices.len(), steady_vertices, "换句起始帧无额外图元增量");

            // ① elapsed=20ms（< stagger=36ms）：旧 L1 已按位移弹簧出发，旧 L2 仍原地不动（错峰）。
            let early20 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(20),
                MotionTier::Full,
            );
            let (l1_shift20, l1_alpha20) = tl.leave_state(20.0, false);
            let (l2_shift20, l2_alpha20) = tl.leave_state(20.0, true);
            assert!(
                (l1_shift20 - 0.6956).abs() < 1e-3,
                "t=20 旧 L1 shift≈0.6956 Epx（临界阻尼，{l1_shift20}）"
            );
            assert!(
                (l1_alpha20 - 0.8059).abs() < 1e-3,
                "t=20 旧 L1 alpha≈0.8059（{l1_alpha20}）"
            );
            assert_eq!(l2_shift20, 0.0, "t=20 < stagger：旧 L2 尚未启动");
            assert_eq!(l2_alpha20, 1.0, "t=20：旧 L2 alpha 保持 1");
            assert_eq!(
                text_names(&early20),
                vec!["第一句", "第二句"],
                "t=20 < enter_delay：新行不画"
            );
            let old_l1 = &early20.texts[0];
            let old_l2 = &early20.texts[1];
            let slot = ref_slot(TaskbarEdge::Bottom, l1_shift20);
            let sub = ref_sub(TaskbarEdge::Bottom, l1_shift20);
            assert_eq!(old_l1.rect.x, cur.x, "旧 L1 x 固定");
            assert_eq!(slot.1, -1, "前提：round(-0.6956) = -1px");
            assert_eq!(old_l1.rect.y, cur.y + slot.1, "旧 L1 沿 scene -y 槽位 -1px");
            assert!((old_l1.subpixel_offset.0 - sub.0).abs() < 1e-4);
            assert!(
                (old_l1.subpixel_offset.1 - sub.1).abs() < 1e-4 && (sub.1 - 0.3044).abs() < 1e-3,
                "旧 L1 亚像素 +0.3044px（真实 -0.6956px）；实际 {:?}",
                old_l1.subpixel_offset
            );
            assert_eq!(old_l1.color, alpha_scaled(plain, l1_alpha20), "旧 L1 按 alpha 弹簧淡出");
            assert_eq!(old_l2.rect.y, next.y, "旧 L2 错峰期内原地未动");
            assert_eq!(old_l2.subpixel_offset, (0.0, 0.0));
            assert_eq!(old_l2.color, next_ink, "旧 L2 alpha 仍为 1");

            // ② elapsed=40ms：旧 L1 与旧 L2 的位移 / alpha **不同**（错峰生效）；新行仍未入场。
            let early40 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(40),
                MotionTier::Full,
            );
            let (l1_shift40, l1_alpha40) = tl.leave_state(40.0, false);
            let (l2_shift40, l2_alpha40) = tl.leave_state(40.0, true);
            assert!(
                (l1_shift40 - 1.9450).abs() < 1e-3,
                "t=40 旧 L1 shift≈1.9450（{l1_shift40}）"
            );
            assert!(
                (l1_alpha40 - 0.5198).abs() < 1e-3,
                "t=40 旧 L1 alpha≈0.5198（{l1_alpha40}）"
            );
            assert!(
                (l2_shift40 - 0.0376).abs() < 1e-3,
                "t=40 旧 L2 只走了 4ms 弹簧（{l2_shift40}）"
            );
            assert!(
                (l2_alpha40 - 0.9883).abs() < 1e-3,
                "t=40 旧 L2 alpha≈0.9883（{l2_alpha40}）"
            );
            assert!(l1_shift40 > l2_shift40 + 1.5, "错峰：t=40 旧 L1 位移显著大于旧 L2");
            assert!(l1_alpha40 < l2_alpha40 - 0.4, "错峰：t=40 旧 L1 alpha 显著低于旧 L2");
            assert_eq!(text_names(&early40), vec!["第一句", "第二句"], "t=40 < 102ms：新行不画");
            let old_l1 = &early40.texts[0];
            let old_l2 = &early40.texts[1];
            let slot1 = ref_slot(TaskbarEdge::Bottom, l1_shift40);
            let sub1 = ref_sub(TaskbarEdge::Bottom, l1_shift40);
            assert_eq!(slot1.1, -2, "前提：round(-1.9450) = -2px");
            assert_eq!(old_l1.rect.y, cur.y + slot1.1, "旧 L1 槽位 -2px（真实 -1.945px）");
            assert!(
                (old_l1.subpixel_offset.1 - sub1.1).abs() < 1e-4 && (sub1.1 - 0.0550).abs() < 1e-3,
                "旧 L1 亚像素 +0.0550px（真实 -1.945px）；实际 {:?}",
                old_l1.subpixel_offset
            );
            assert_eq!(old_l1.color, alpha_scaled(plain, l1_alpha40));
            assert_eq!(old_l1.subpixel_offset.0, 0.0, "水平不动");
            assert_eq!(old_l1.rect.w, cur.w, "旧 L1 槽宽固定（不重排）");
            assert_eq!(old_l1.font_px, cur_px(), "旧 L1 字号固定");
            assert_eq!(old_l1.line_px, cur_px(), "横排行盒高 = 字号");
            assert_eq!(old_l1.weight_value(), 700, "当前行粗体 700");
            assert_eq!(old_l1.edge_fade_px, style.hover_fade_epx, "旧当前行仍带配置渐隐带");
            assert_eq!(old_l1.scroll_px, first.texts[0].scroll_px, "过渡帧旧行冻结滚动偏移");
            assert_eq!(old_l1.align_ratio, Some(0.0), "左对齐：旧行对齐比例 0");
            assert_eq!(old_l1.text, first.texts[0].text, "旧行文本内容不变");
            assert_eq!(old_l1.vertical, first.texts[0].vertical, "旧行排向不变");
            let slot2 = ref_slot(TaskbarEdge::Bottom, l2_shift40);
            let sub2 = ref_sub(TaskbarEdge::Bottom, l2_shift40);
            assert_eq!(slot2.1, 0, "前提：round(-0.0376) = 0px");
            assert_eq!(old_l2.rect.y, next.y + slot2.1, "旧 L2 槽位 0px（真实 -0.0376px）");
            assert!((old_l2.subpixel_offset.1 - sub2.1).abs() < 1e-4);
            assert_eq!(old_l2.color, alpha_scaled(next_ink, l2_alpha40));
            assert_eq!(old_l2.font_px, next_px());
            assert_eq!(old_l2.line_px, next_px());
            assert_eq!(old_l2.weight_value(), 500, "下一行统一中等字重 500");
            assert_eq!(old_l2.edge_fade_px, 0.0, "第二行不带当前行渐隐带");
            assert_eq!(early40.vertices.len(), steady_vertices, "过渡帧无额外图元矩形增量");

            // ③ elapsed=102ms（= enter_delay）：新 L1 恰好从 alpha=0 起步（不绘制），新 L2 更晚（138ms）。
            let at_delay = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(102),
                MotionTier::Full,
            );
            assert_eq!(
                tl.enter_state(102.0, false).1,
                0.0,
                "enter_delay 时刻新 L1 alpha 精确 0"
            );
            assert_eq!(tl.enter_state(102.0, true).1, 0.0, "新 L2 延迟至 102+36=138ms");
            assert_eq!(
                text_names(&at_delay),
                vec!["第一句", "第二句"],
                "enter_delay 边界：新行 alpha=0 仍不绘制"
            );
            let (l1s_102, l1a_102) = tl.leave_state(102.0, false);
            let (l2s_102, l2a_102) = tl.leave_state(102.0, true);
            assert_eq!(at_delay.texts[0].color, alpha_scaled(plain, l1a_102));
            assert_eq!(at_delay.texts[1].color, alpha_scaled(next_ink, l2a_102));
            assert_eq!(
                at_delay.texts[0].rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, l1s_102).1
            );
            assert_eq!(
                at_delay.texts[1].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, l2s_102).1
            );

            // ④ elapsed=138ms（= enter_delay + stagger）：新 L2 的 alpha=0 边界；新 L1 已可见。
            let at_l2_delay = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(138),
                MotionTier::Full,
            );
            assert_eq!(tl.enter_state(138.0, true).1, 0.0, "新 L2 在 138ms 前 alpha 精确 0");
            let (nl1_shift_138, nl1_alpha_138) = tl.enter_state(138.0, false);
            assert!(
                (nl1_alpha_138 - 0.4268).abs() < 1e-3,
                "t=138 新 L1 alpha≈0.4268（{nl1_alpha_138}）"
            );
            assert!(
                (nl1_shift_138 - (-8.6208)).abs() < 1e-3,
                "t=138 新 L1 shift≈-8.6208 Epx（仍 ≤ 0，未过冲；{nl1_shift_138}）"
            );
            assert_eq!(
                ref_slot(TaskbarEdge::Bottom, nl1_shift_138).1,
                9,
                "前提：round(+8.6208) = +9px（仍在目标槽下方）"
            );
            assert_eq!(
                text_names(&at_l2_delay),
                vec!["第一句", "第二句", "第二句"],
                "t=138：旧 L1 / 旧 L2 / 新 L1（新 L2 尚未绘制）"
            );
            let new_l1 = &at_l2_delay.texts[2];
            assert_eq!(
                new_l1.rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, nl1_shift_138).1,
                "新 L1 在 cur 槽下方 9px（负 shift → 沿 +y，真实 +8.621px）"
            );
            assert_eq!(new_l1.color, alpha_scaled(plain, nl1_alpha_138));

            // ⑤ elapsed=150ms：四行同屏（旧 L1 / 旧 L2 / 新 L2 / 新 L1），四行 alpha 全严格介于 0–255；
            //    旧行按退场弹簧沿 -y 上行，新行自下方上移；L1 / L2 各按自己的错峰相位运动。
            let overlap_at = start_at + Duration::from_millis(150);
            let overlap = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                overlap_at,
                MotionTier::Full,
            );
            let (o1s, o1a) = tl.leave_state(150.0, false);
            let (o2s, o2a) = tl.leave_state(150.0, true);
            let (n1s, n1a) = tl.enter_state(150.0, false);
            let (n2s, n2a) = tl.enter_state(150.0, true);
            assert!((o1a - 0.0165).abs() < 1e-3, "t=150 旧 L1 alpha≈0.0165（{o1a}）");
            assert!((o2a - 0.0560).abs() < 1e-3, "t=150 旧 L2 alpha≈0.0560（{o2a}）");
            assert!((n1a - 0.5773).abs() < 1e-3, "t=150 新 L1 alpha≈0.5773（{n1a}）");
            assert!((n2a - 0.0856).abs() < 1e-3, "t=150 新 L2 alpha≈0.0856（{n2a}）");
            assert!(
                n1s > n2s && n1s < 0.0 && n2s < 0.0,
                "入场错峰：新 L1 领先新 L2，且两行 shift 均 ≤ 0（无反侧之越）"
            );
            assert_eq!(
                text_names(&overlap),
                vec!["第一句", "第二句", "第三句", "第二句"],
                "绘制顺序：旧 L1 → 旧 L2 → 新 L2 → 新 L1"
            );
            let old_l1 = &overlap.texts[0];
            let old_l2 = &overlap.texts[1];
            let new_l2 = &overlap.texts[2];
            let new_l1 = &overlap.texts[3];
            assert_eq!(old_l1.rect.x, cur.x);
            assert_eq!(
                old_l1.rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, o1s).1,
                "旧 L1 槽位 -6px（真实 -5.590px）"
            );
            assert!((old_l1.subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, o1s).1).abs() < 1e-4);
            assert_eq!(old_l1.color, alpha_scaled(plain, o1a), "旧 L1 按 alpha 弹簧淡出");
            assert_eq!(old_l1.weight_value(), 700);
            assert_eq!(old_l2.rect.x, next.x);
            assert_eq!(
                old_l2.rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, o2s).1,
                "旧 L2 槽位 -5px（真实 -5.060px，错峰落后于 L1）"
            );
            assert!((old_l2.subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, o2s).1).abs() < 1e-4);
            assert_eq!(old_l2.color, alpha_scaled(next_ink, o2a));
            assert_eq!(old_l2.weight_value(), 500);
            assert_eq!(new_l1.rect.x, cur.x, "新 L1 x 固定");
            assert_eq!(
                new_l1.rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, n1s).1,
                "新 L1 自下方 +7px 槽位上移（真实 +7.117px，仍 ≤ 0 未越槽）"
            );
            assert!((new_l1.subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s).1).abs() < 1e-4);
            assert_eq!(new_l1.rect.w, cur.w);
            assert_eq!(new_l1.font_px, cur_px());
            assert_eq!(new_l1.line_px, cur_px());
            assert_eq!(new_l1.weight_value(), 700);
            assert_eq!(new_l1.color, alpha_scaled(plain, n1a));
            assert_eq!(new_l1.edge_fade_px, style.hover_fade_epx);
            assert_eq!(new_l1.scroll_px, 0.0);
            assert_eq!(new_l1.align_ratio, Some(0.0));
            assert_eq!(new_l2.rect.x, next.x);
            assert_eq!(
                new_l2.rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, n2s).1,
                "新 L2 错峰后只在反侧 +11px 槽位（真实 +11.419px）"
            );
            assert!((new_l2.subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n2s).1).abs() < 1e-4);
            assert_eq!(new_l2.rect.w, next.w);
            assert_eq!(new_l2.font_px, next_px());
            assert_eq!(new_l2.line_px, next_px());
            assert_eq!(new_l2.weight_value(), 500);
            assert_eq!(new_l2.color, alpha_scaled(next_ink, n2a));
            assert_eq!(new_l2.edge_fade_px, 0.0);
            for (i, item) in overlap.texts.iter().enumerate() {
                assert!(
                    item.color.a > 0 && item.color.a < 255,
                    "第 {i} 行 alpha 严格介于 0–255（实际 {}）",
                    item.color.a
                );
            }
            assert!(has_intermediate_alpha(&overlap), "重叠窗必须存在中间 alpha 帧");
            assert_eq!(
                overlap.vertices.len(),
                steady_vertices,
                "重叠窗 Scene 无额外图元顶点增量"
            );
            assert!(motion.animating(), "elapsed=150 仍在过渡中");

            // ⑤b elapsed=160ms：新行也错峰（新 L1 在新 L2 前面）；旧行各自按自己的相位继续淡出。
            let at160 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(160),
                MotionTier::Full,
            );
            let (_, o1a160) = tl.leave_state(160.0, false);
            let (_, o2a160) = tl.leave_state(160.0, true);
            let (n1s160, n1a160) = tl.enter_state(160.0, false);
            let (n2s160, n2a160) = tl.enter_state(160.0, true);
            assert_eq!(
                text_names(&at160),
                vec!["第一句", "第二句", "第三句", "第二句"],
                "t=160：旧 L1 / 旧 L2 / 新 L2 / 新 L1 四行仍在"
            );
            assert!(n1a160 > n2a160 + 0.4, "入场错峰：t=160 新 L1 alpha 明显领先新 L2");
            assert!(
                n1s160 > n2s160 + 4.0,
                "入场错峰：t=160 新 L1 位移进度领先新 L2 4 Epx 以上"
            );
            assert_eq!(at160.texts[0].color, alpha_scaled(plain, o1a160));
            assert_eq!(at160.texts[1].color, alpha_scaled(next_ink, o2a160));
            assert_eq!(at160.texts[2].color, alpha_scaled(next_ink, n2a160));
            assert_eq!(at160.texts[3].color, alpha_scaled(plain, n1a160));
            assert_eq!(at160.texts[3].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, n1s160).1);
            assert_eq!(at160.texts[2].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, n2s160).1);

            // ⑥ elapsed=250ms：旧行（L1 194.4ms / L2 230.4ms 起精确 alpha=0）都已不再绘制；
            //    新行临界阻尼单调滑向目标槽：shift 仍为负（≈ -0.859 Epx，未到目标、也绝不变正 / 不越过目标槽），
            //    alpha 接近 1 但不超过 1。
            let after250 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(250),
                MotionTier::Full,
            );
            assert_eq!(tl.leave_state(250.0, false).1, 0.0, "t=250 旧 L1 alpha 精确 0");
            assert_eq!(tl.leave_state(250.0, true).1, 0.0, "t=250 旧 L2 alpha 精确 0");
            let (n1s250, n1a250) = tl.enter_state(250.0, false);
            let (n2s250, n2a250) = tl.enter_state(250.0, true);
            assert!(
                n1s250 < 0.0,
                "临界阻尼：新 L1 shift 仍为负（{n1s250}），全程 ≤ 0、不过冲越过目标槽"
            );
            assert!((n1s250 - (-0.8594)).abs() < 1e-3, "t=250 新 L1 shift≈-0.8594 Epx");
            assert!(
                n1a250 > 0.95 && n1a250 <= 1.0,
                "新 L1 alpha 接近 1 且不过冲（{n1a250}）"
            );
            assert!(
                (n2s250 - (-1.9655)).abs() < 1e-3,
                "t=250 新 L2 shift≈-1.9655 Epx（仍 ≤ 0）"
            );
            assert!(n2a250 > 0.9 && n2a250 < 1.0, "新 L2 错峰后仍在淡入尾段（{n2a250}）");
            assert_eq!(
                text_names(&after250),
                vec!["第三句", "第二句"],
                "旧行退场后只剩新 L2 / 新 L1"
            );
            let new_l2 = &after250.texts[0];
            let new_l1 = &after250.texts[1];
            assert_eq!(
                ref_slot(TaskbarEdge::Bottom, n1s250).1,
                1,
                "前提：-0.8594 Epx round 成 +1px（仍在目标槽入场侧下方 1px）"
            );
            assert_eq!(
                new_l1.rect.y,
                cur.y + 1,
                "新 L1 尚未到槽：画在目标槽下方 1px（入场侧），不再越过目标槽到离场侧"
            );
            assert!((new_l1.subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s250).1).abs() < 1e-4);
            assert_eq!(new_l1.color, alpha_scaled(plain, n1a250));
            assert_eq!(
                new_l2.rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, n2s250).1,
                "新 L2 仍在入场侧下方 2px 槽位（-1.9655 Epx → round +2px）"
            );
            assert_eq!(new_l2.color, alpha_scaled(next_ink, n2a250));
            assert_eq!(
                after250.vertices.len(),
                steady_vertices,
                "旧行退场后 Scene 同样无额外图元顶点"
            );

            // ⑦ elapsed=300ms：alpha 弹簧已收敛 —— 新 L1 alpha 精确 1.0（颜色 = plain，无回闪）；
            //    位移已过峰值速度、减速趋近目标槽（shift ≈ -0.256 Epx < 0，无回弹）。
            let at300 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(300),
                MotionTier::Full,
            );
            let (n1s300, n1a300) = tl.enter_state(300.0, false);
            let (n2s300, n2a300) = tl.enter_state(300.0, true);
            assert_eq!(n1a300, 1.0, "elapsed=300 ≥ 102+194.4：新 L1 alpha 精确 1");
            assert!(
                n1s300 < 0.0 && (n1s300 - (-0.2557)).abs() < 1e-3,
                "此时位移仍在目标槽入场侧（{n1s300} ≈ -0.256 Epx，无过冲 / 不回弹）"
            );
            assert!((n2s300 - (-0.6158)).abs() < 1e-3, "新 L2 shift≈-0.6158 Epx（≤ 0）");
            assert!(n2a300 > 0.985 && n2a300 < 1.0, "新 L2 错峰后仍在淡入尾段（{n2a300}）");
            assert_eq!(text_names(&at300), vec!["第三句", "第二句"]);
            assert_eq!(
                at300.texts[1].color, plain,
                "新 L1 alpha 精确 1 后颜色回到满 alpha（无 0.3% 回闪）"
            );
            assert_eq!(at300.texts[0].color, alpha_scaled(next_ink, n2a300));
            assert_eq!(
                at300.texts[0].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, n2s300).1,
                "新 L2 仍距目标槽 1px（真实 +0.616 Epx → 槽位 +1px、亚像素 -0.384px）"
            );
            assert_eq!(at300.texts[0].rect.y, next.y + 1, "新 L2 在目标槽入场侧下方 1px");
            assert_eq!(
                at300.texts[1].rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, n1s300).1,
                "新 L1 槽位已到 0px（剩余 +0.256 Epx 在亚像素档）"
            );
            assert!((at300.texts[1].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s300).1).abs() < 1e-4);
            assert!((at300.texts[1].subpixel_offset.1 - 0.2557).abs() < 1e-3);

            // ⑦b 临界阻尼单调性（无过冲 / 不回弹）全时间线采样：
            //     - 新行 shift 始终 ≤ 0（绝不越过目标槽变正）、单调非减趋近 0；alpha ∈ [0, 1]、速度 ≥ 0 不变号，
            //       过速度峰（启动后 ≈ response/2π ≈ 34.4ms）后速度单调衰减；
            //     - 旧行 shift 始终 ∈ [0, exit_epx]（绝不超过目标位移）、单调非减；速度 ≥ 0、过峰后单调衰减。
            let mut prev_n1 = -tl.enter_epx;
            let mut prev_n2 = -tl.enter_epx;
            let mut prev_o1 = 0.0_f32;
            let mut prev_o2 = 0.0_f32;
            let mut prev_n1v = f32::INFINITY;
            let mut prev_n2v = f32::INFINITY;
            let mut prev_o1v = f32::INFINITY;
            let mut prev_o2v = f32::INFINITY;
            for step in 0..=408u32 {
                let ms = step as f32;
                for secondary in [false, true] {
                    let (ns, na) = tl.enter_state(ms, secondary);
                    let nv = tl.enter_velocity(ms, secondary);
                    assert!(
                        ns <= 1e-6,
                        "ms={ms} secondary={secondary}: 新行 shift={ns} 不得为正（过冲 / 回弹已取消）"
                    );
                    assert!(ns >= -tl.enter_epx - 1e-6, "ms={ms}: 新行 shift 不得小于起点");
                    assert!((0.0..=1.0).contains(&na), "ms={ms}: 新行 alpha 越界（{na}）");
                    assert!(nv >= -1e-6, "ms={ms}: 新行速度不得变号（{nv}）");
                    let (os, oa) = tl.leave_state(ms, secondary);
                    let ov = tl.leave_velocity_from(ms, secondary, 0.0, 0.0);
                    assert!(
                        (0.0..=tl.exit_epx).contains(&os),
                        "ms={ms} secondary={secondary}: 旧行 shift={os} 越界（不得过冲超过 exit_epx）"
                    );
                    assert!((0.0..=1.0).contains(&oa), "ms={ms}: 旧行 alpha 越界（{oa}）");
                    assert!(ov >= -1e-6, "ms={ms}: 旧行速度不得变号（{ov}）");
                }
                let (n1, _) = tl.enter_state(ms, false);
                let (n2, _) = tl.enter_state(ms, true);
                let (o1, _) = tl.leave_state(ms, false);
                let (o2, _) = tl.leave_state(ms, true);
                assert!(
                    n1 + 1e-5 >= prev_n1,
                    "ms={ms}: 新 L1 位移单调趋近目标槽（{prev_n1} → {n1}）"
                );
                assert!(
                    n2 + 1e-5 >= prev_n2,
                    "ms={ms}: 新 L2 位移单调趋近目标槽（{prev_n2} → {n2}）"
                );
                assert!(o1 + 1e-5 >= prev_o1, "ms={ms}: 旧 L1 位移单调移出（{prev_o1} → {o1}）");
                assert!(o2 + 1e-5 >= prev_o2, "ms={ms}: 旧 L2 位移单调移出（{prev_o2} → {o2}）");
                let n1v = tl.enter_velocity(ms, false);
                let n2v = tl.enter_velocity(ms, true);
                let o1v = tl.leave_velocity_from(ms, false, 0.0, 0.0);
                let o2v = tl.leave_velocity_from(ms, true, 0.0, 0.0);
                if ms >= tl.delay + 40.0 {
                    assert!(
                        n1v <= prev_n1v + 1e-6,
                        "ms={ms}: 新 L1 速度过峰后应单调衰减（{prev_n1v} → {n1v}）"
                    );
                    prev_n1v = n1v;
                }
                if ms >= tl.delay + tl.stagger + 40.0 {
                    assert!(
                        n2v <= prev_n2v + 1e-6,
                        "ms={ms}: 新 L2 速度过峰后应单调衰减（{prev_n2v} → {n2v}）"
                    );
                    prev_n2v = n2v;
                }
                if ms >= 40.0 {
                    assert!(
                        o1v <= prev_o1v + 1e-6,
                        "ms={ms}: 旧 L1 速度过峰后应单调衰减（{prev_o1v} → {o1v}）"
                    );
                    prev_o1v = o1v;
                }
                if ms >= tl.stagger + 40.0 {
                    assert!(
                        o2v <= prev_o2v + 1e-6,
                        "ms={ms}: 旧 L2 速度过峰后应单调衰减（{prev_o2v} → {o2v}）"
                    );
                    prev_o2v = o2v;
                }
                prev_n1 = n1;
                prev_n2 = n2;
                prev_o1 = o1;
                prev_o2 = o2;
            }

            // ⑧ 收敛边界：total_ms−1ms 仍进行中；total_ms+0.5ms 已收敛为稳态两行（精确回槽、无残影）。
            let before_end = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(407),
                MotionTier::Full,
            );
            assert!(motion.animating(), "total_ms − 1ms 仍在过渡中");
            assert_eq!(text_names(&before_end), vec!["第三句", "第二句"]);
            let done_at = start_at + Duration::from_micros(408_500);
            let done = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2500,
                true,
                style,
                &mut motion,
                done_at,
                MotionTier::Full,
            );
            assert!(!motion.animating(), "换句过渡 total_ms=408ms 结束时必须收敛");
            assert_eq!(text_names(&done), vec!["第二句", "第三句"], "结算后不留旧行残影");
            let settled = current_item(&done, "第二句");
            assert_eq!(
                rect_tuple(settled.rect),
                rect_tuple(cur),
                "结算后回到 L1 原槽（无残余位移）"
            );
            assert_eq!(settled.color, plain);
            assert_eq!(settled.weight_value(), 700);
            assert_eq!(settled.edge_fade_px, style.hover_fade_epx);
            assert_eq!(rect_tuple(current_item(&done, "第三句").rect), rect_tuple(next));
            assert_eq!(current_item(&done, "第三句").color, next_ink);
            assert_eq!(done.vertices.len(), steady_vertices, "稳态帧无额外图元顶点增量");
        }

        #[test]
        fn v26_spring_timing_tiers_scale_from_total_ms() {
            // 短 180 / 标准 300 / 长 480 三档同表同参数：
            // response = 0.72D、damping = 1.0（临界阻尼，无过冲 / 不回弹）、settle = 1.25·response、enter_delay = 0.34D、
            // stagger = 0.12D、alpha 弹簧响应 = 0.72·response（临界阻尼）、alpha_settle = 0.72·response×1.25、
            // exit = 6 Epx / enter = 12 Epx、total_ms = 1.36D。
            for (tier, d_ms) in [
                (meowody_core::LyricMotionDuration::Short, 180.0_f32),
                (meowody_core::LyricMotionDuration::Normal, 300.0_f32),
                (meowody_core::LyricMotionDuration::Long, 480.0_f32),
            ] {
                let label = tier.label();
                assert_eq!(
                    tier.duration_ms(false) as f32,
                    d_ms,
                    "前提：{label} 档感知时长 = {d_ms}ms"
                );
                assert_eq!(
                    tier.duration_ms(true),
                    tier.duration_ms(false),
                    "{label} 档：单行与成对行同表同 D"
                );
                let timing = meowody_core::TransitionTiming::from_total_ms(d_ms);
                let tl = RefTimeline::from_d(d_ms);
                let response = 0.72 * d_ms;
                assert!(
                    (timing.response_ms - response).abs() < 1e-3,
                    "{label} 档 response = 0.72D"
                );
                assert_eq!(
                    timing.damping_ratio, 1.0,
                    "{label} 档 damping = 1.0（临界阻尼，无过冲 / 不回弹）"
                );
                assert_eq!(timing.damping_ratio, meowody_core::HANDOFF_SPRING_DAMPING_RATIO);
                assert_eq!(tl.damping, meowody_core::HANDOFF_SPRING_DAMPING_RATIO);
                assert!(
                    (timing.settle_ms - response * 1.25).abs() < 1e-3,
                    "{label} 档 settle = 1.25·response"
                );
                assert!(
                    (timing.enter_delay_ms - 0.34 * d_ms).abs() < 1e-3,
                    "{label} 档 enter_delay = 0.34D"
                );
                assert!(
                    (timing.stagger_ms - 0.12 * d_ms).abs() < 1e-3,
                    "{label} 档 stagger = 0.12D"
                );
                assert!(
                    (timing.total_ms() - 1.36 * d_ms).abs() < 1e-2,
                    "{label} 档 total = 1.36D"
                );
                assert!(
                    (tl.total_ms() - timing.total_ms()).abs() < 1e-3,
                    "{label} 档测试模型与 core 同总长"
                );
                assert!(
                    (timing.alpha_settle_ms() - response * 0.72 * 1.25).abs() < 1e-3,
                    "{label} 档 alpha_settle = response×0.72×1.25"
                );
                assert_eq!(timing.alpha_spring().damping_ratio, 1.0, "{label} 档 alpha 临界阻尼");
                assert!(
                    (timing.alpha_spring().response_ms - response * 0.72).abs() < 1e-3,
                    "{label} 档 alpha 弹簧响应 = 0.72·response"
                );
                assert_eq!(timing.exit_shift_epx, 6.0, "{label} 档 exit = 6 Epx");
                assert_eq!(timing.enter_shift_epx, 12.0, "{label} 档 enter = 12 Epx");
                let mut style = transition_style();
                style.motion.duration = tier;
                let row_timing = RowTransitionTiming::from_style(&style, MotionTier::Full);
                assert_eq!(
                    row_timing.response_ms, timing.response_ms,
                    "{label} 档成对行与单行同表同参数"
                );
                assert_eq!(row_timing.damping_ratio, timing.damping_ratio);
                assert_eq!(row_timing.settle_ms, timing.settle_ms);
                assert_eq!(row_timing.enter_delay_ms, timing.enter_delay_ms);
                assert_eq!(row_timing.stagger_ms, timing.stagger_ms);
                assert_eq!(row_timing.exit_shift_epx, timing.exit_shift_epx);
                assert_eq!(row_timing.enter_shift_epx, timing.enter_shift_epx);
                assert_eq!(row_timing.alpha_spring(), timing.alpha_spring());
                assert_eq!(row_timing.alpha_settle_ms(), timing.alpha_settle_ms());
                assert!(!row_timing.reduced);

                let bundle = bundle_with(
                    "track-6-duration-tiers",
                    vec![
                        line(0, 2000, "第一句", None),
                        line(2000, 4000, "第二句", None),
                        line(4000, 6000, "第三句", None),
                    ],
                );
                let layout = layout_for(TaskbarEdge::Bottom);
                let cur = layout.lyrics_cur;
                let next = layout.lyrics_next;
                let ink = ink_dark();
                let plain = rgba(ink.plain);
                let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
                let base = Instant::now();
                let start_at = base + Duration::from_millis(40);
                let mut motion = LyricsMotion::default();
                let first = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    1000,
                    true,
                    style,
                    &mut motion,
                    base,
                    MotionTier::Full,
                );
                assert_eq!(text_names(&first), vec!["第一句", "第二句"]);
                let steady_vertices = first.vertices.len();
                let _ = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    start_at,
                    MotionTier::Full,
                );
                assert!(motion.animating(), "{label} 档：换句帧必须启动过渡");
                let at = |ms: f32| start_at + Duration::from_secs_f32(ms / 1000.0);

                // ① elapsed = 0.15D：旧两行都已按弹簧退场（L2 错峰 0.12D 后刚走 0.03D）、alpha 不同；
                //    新行尚未入场（enter_delay = 0.34D）。
                let mid_ms = 0.15 * d_ms;
                let mid = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    at(mid_ms),
                    MotionTier::Full,
                );
                let (o1s, o1a) = tl.leave_state(mid_ms, false);
                let (o2s, o2a) = tl.leave_state(mid_ms, true);
                assert_eq!(
                    tl.enter_state(mid_ms, false).1,
                    0.0,
                    "{label} 档 0.15D 新 L1 alpha == 0"
                );
                assert_eq!(tl.enter_state(mid_ms, true).1, 0.0, "{label} 档 0.15D 新 L2 alpha == 0");
                assert_eq!(
                    text_names(&mid),
                    vec!["第一句", "第二句"],
                    "{label} 档 0.15D：只有旧两行"
                );
                assert_eq!(mid.texts[0].color, alpha_scaled(plain, o1a));
                assert_eq!(mid.texts[1].color, alpha_scaled(next_ink, o2a));
                assert!(o2a > o1a, "{label} 档 0.15D：旧 L2 错峰后 alpha 高于旧 L1");
                assert_eq!(
                    mid.texts[0].rect.y,
                    cur.y + ref_slot(TaskbarEdge::Bottom, o1s).1,
                    "{label} 档旧 L1 沿 scene -y 弹簧位移"
                );
                assert_eq!(
                    mid.texts[1].rect.y,
                    next.y + ref_slot(TaskbarEdge::Bottom, o2s).1,
                    "{label} 档旧 L2 按自己的错峰相位位移（与 L1 不同）"
                );
                assert_eq!(mid.texts[0].rect.x, cur.x, "{label} 档旧 L1 x 不动");
                assert_eq!(
                    mid.vertices.len(),
                    steady_vertices,
                    "{label} 档过渡帧无额外图元顶点增量"
                );

                // ② elapsed = enter_delay − 0.25ms：新行 alpha 精确 0（不画）；旧两行仍按各自相位淡出。
                let (o1s_d, o1a_d) = tl.leave_state(tl.delay - 0.25, false);
                let (o2s_d, o2a_d) = tl.leave_state(tl.delay - 0.25, true);
                let at_delay = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    at(tl.delay - 0.25),
                    MotionTier::Full,
                );
                assert_eq!(
                    text_names(&at_delay),
                    vec!["第一句", "第二句"],
                    "{label} 档 t < enter_delay：新行不绘制"
                );
                assert_eq!(tl.enter_state(tl.delay - 0.25, false).1, 0.0);
                assert_eq!(tl.enter_state(tl.delay - 0.25, true).1, 0.0);
                assert!(o1a_d > 0.0 && o1a_d < 1.0, "{label} 档 enter_delay 前旧 L1 仍可见");
                assert!(o2a_d > o1a_d, "{label} 档 enter_delay 前旧 L2 因错峰更晚淡出");
                assert_eq!(at_delay.texts[0].color, alpha_scaled(plain, o1a_d));
                assert_eq!(at_delay.texts[1].color, alpha_scaled(next_ink, o2a_d));
                assert_eq!(at_delay.texts[0].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, o1s_d).1);
                assert_eq!(
                    at_delay.texts[1].rect.y,
                    next.y + ref_slot(TaskbarEdge::Bottom, o2s_d).1
                );

                // ③ elapsed = 0.8D：旧行（L1 在 0.648D、L2 在 0.768D 起精确退场）已不再绘制；
                //    只剩新两行在入场尾段（alpha 尚未到 1，位移仍在目标槽入场侧、单调趋近 0，无过冲）。
                let after_ms = 0.8 * d_ms;
                let after = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    at(after_ms),
                    MotionTier::Full,
                );
                assert_eq!(
                    tl.leave_state(after_ms, false).1,
                    0.0,
                    "{label} 档 0.8D 旧 L1 alpha 精确 0（alpha_settle = 0.648D）"
                );
                assert_eq!(
                    tl.leave_state(after_ms, true).1,
                    0.0,
                    "{label} 档 0.8D 旧 L2 alpha 精确 0（stagger 0.12D + 0.648D = 0.768D）"
                );
                let (n1s_a, n1a_a) = tl.enter_state(after_ms, false);
                let (n2s_a, n2a_a) = tl.enter_state(after_ms, true);
                assert!(
                    n1s_a < 0.0,
                    "{label} 档 0.8D 新 L1 仍在目标槽入场侧（{n1s_a} < 0，临界阻尼无过冲）"
                );
                assert!(
                    n2s_a < n1s_a,
                    "{label} 档 0.8D 新 L2 错峰后仍落后于新 L1（{n2s_a} < {n1s_a}），且同样 < 0"
                );
                assert!(
                    n1a_a > 0.9 && n1a_a < 1.0,
                    "{label} 档 0.8D 新 L1 alpha 仍 < 1（{n1a_a}）"
                );
                assert!(
                    n2a_a > 0.5 && n2a_a < n1a_a,
                    "{label} 档 0.8D 新 L2 错峰后在淡入尾段（{n2a_a}）"
                );
                assert_eq!(
                    text_names(&after),
                    vec!["第三句", "第二句"],
                    "{label} 档 0.8D：旧行已离场，只剩新 L2 / 新 L1"
                );
                assert!(
                    ref_slot(TaskbarEdge::Bottom, n1s_a).1 >= 0,
                    "{label} 档：新行槽位偏移恒 ≥ 0（沿入场反侧，不越过目标槽）"
                );
                assert_eq!(
                    after.texts[1].rect.y,
                    cur.y + ref_slot(TaskbarEdge::Bottom, n1s_a).1,
                    "{label} 档新 L1 仍在目标槽入场侧（未越过目标槽）"
                );
                assert_eq!(
                    after.texts[0].rect.y,
                    next.y + ref_slot(TaskbarEdge::Bottom, n2s_a).1,
                    "{label} 档新 L2 仍在目标槽入场侧（错峰更靠后）"
                );
                assert!((after.texts[1].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s_a).1).abs() < 1e-4);
                assert!((after.texts[0].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n2s_a).1).abs() < 1e-4);
                assert_eq!(after.texts[1].color, alpha_scaled(plain, n1a_a));
                assert_eq!(after.texts[0].color, alpha_scaled(next_ink, n2a_a));
                assert!(motion.animating(), "{label} 档 0.8D 过渡尚未结束");

                // ④ elapsed = total_ms − 1ms：仍在过渡中；elapsed = total_ms + 0.5ms：收敛为稳态两行。
                let total_ms = tl.total_ms();
                assert!((total_ms - 1.36 * d_ms).abs() < 1e-2, "{label} 档 total = 1.36D");
                let before_end = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    at(total_ms - 1.0),
                    MotionTier::Full,
                );
                assert!(motion.animating(), "{label} 档：total_ms − 1ms 时过渡仍应进行中");
                assert_eq!(
                    text_names(&before_end),
                    vec!["第三句", "第二句"],
                    "{label} 档：total_ms − 1ms 仍只画新两行"
                );
                let done = render_at(
                    TaskbarEdge::Bottom,
                    &bundle,
                    2500,
                    true,
                    style,
                    &mut motion,
                    at(total_ms + 0.5),
                    MotionTier::Full,
                );
                assert!(
                    !motion.animating(),
                    "{label} 档：必须在 {total_ms}ms（total = 1.36D）内结束过渡"
                );
                assert_eq!(text_names(&done), vec!["第二句", "第三句"]);
                assert_eq!(
                    rect_tuple(done.texts[0].rect),
                    rect_tuple(cur),
                    "{label} 档：回到 L1 原槽"
                );
                assert_eq!(
                    rect_tuple(done.texts[1].rect),
                    rect_tuple(next),
                    "{label} 档：回到 L2 原槽"
                );
                assert_eq!(done.texts[0].color, plain);
                assert_eq!(done.texts[1].color, next_ink);
                assert_eq!(done.vertices.len(), steady_vertices, "{label} 档稳态顶点数与首帧一致");
            }
        }

        #[test]
        fn batch6_track_switch_uses_same_spring_stagger_timeline() {
            let old = bundle_with(
                "track-6-old",
                vec![line(0, 2000, "旧一", None), line(2000, 4000, "旧二", None)],
            );
            let new = bundle_with(
                "track-6-new",
                vec![line(0, 2000, "新一", None), line(2000, 4000, "新二", None)],
            );
            let style = transition_style();
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let ink = ink_dark();
            let plain = rgba(ink.plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let tl = handoff_ref();
            let first = render_at(
                TaskbarEdge::Bottom,
                &old,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&first), vec!["旧一", "旧二"]);
            let steady_vertices = first.vertices.len();

            // 切歌当帧（+40ms）：旧歌两行仍在原槽、alpha 1；新歌尚未入场（enter_delay=102ms）。
            let start_at = base + Duration::from_millis(40);
            let switch0 = render_at(
                TaskbarEdge::Bottom,
                &new,
                500,
                true,
                style,
                &mut motion,
                start_at,
                MotionTier::Full,
            );
            assert!(motion.animating(), "切歌当帧必须启动过渡");
            assert_eq!(text_names(&switch0), vec!["旧一", "旧二"], "elapsed=0：只画旧歌两行");
            assert_eq!(rect_tuple(switch0.texts[0].rect), rect_tuple(cur));
            assert_eq!(rect_tuple(switch0.texts[1].rect), rect_tuple(next));
            assert_eq!(switch0.texts[0].color, plain);
            assert_eq!(switch0.texts[1].color, next_ink);
            assert_eq!(switch0.vertices.len(), steady_vertices);

            // 切歌中段（elapsed=150ms）：与换句同一套临界阻尼弹簧时间线 + L1/L2 错峰 ——
            // 旧歌 L1/L2 沿 -y 分别真实位移 5.590 / 5.060 Epx、alpha 0.0165 / 0.0560；
            // 新歌自反侧入场：新 L1 已滑到 -7.117 Epx（仍 ≤ 0）、alpha 0.5773；
            // 新 L2 错峰后仅在 -11.419 Epx（仍 ≤ 0）、alpha 0.0856。
            let mid_at = start_at + Duration::from_millis(150);
            let mid = render_at(
                TaskbarEdge::Bottom,
                &new,
                500,
                true,
                style,
                &mut motion,
                mid_at,
                MotionTier::Full,
            );
            let (o1s, o1a) = tl.leave_state(150.0, false);
            let (o2s, o2a) = tl.leave_state(150.0, true);
            let (n1s, n1a) = tl.enter_state(150.0, false);
            let (n2s, n2a) = tl.enter_state(150.0, true);
            assert_eq!(
                text_names(&mid),
                vec!["旧一", "旧二", "新二", "新一"],
                "旧两行 → 新两行（新 L2 先于新 L1 入场，新 L1 最后画）"
            );
            assert_eq!(mid.texts[0].color, alpha_scaled(plain, o1a), "旧 L1 按 alpha 弹簧淡出");
            assert_eq!(mid.texts[1].color, alpha_scaled(next_ink, o2a), "旧 L2 错峰淡出");
            assert_eq!(
                mid.texts[2].color,
                alpha_scaled(next_ink, n2a),
                "新 L2 按 alpha 弹簧淡入"
            );
            assert_eq!(mid.texts[3].color, alpha_scaled(plain, n1a), "新 L1 按 alpha 弹簧淡入");
            assert!(o2a > o1a, "旧 L2 错峰：alpha 高于旧 L1");
            assert!(n1a > n2a, "新入错峰：新 L1 alpha 领先新 L2");
            assert_eq!(mid.texts[0].rect.x, cur.x, "切歌旧 L1 交叉轴 x 不动");
            assert_eq!(
                mid.texts[0].rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, o1s).1,
                "切歌旧 L1 沿 scene -y 弹簧位移 -6px（与换句同效）"
            );
            assert!((mid.texts[0].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, o1s).1).abs() < 1e-4);
            assert_eq!(mid.texts[1].rect.x, next.x, "切歌旧 L2 x 不动");
            assert_eq!(
                mid.texts[1].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, o2s).1,
                "切歌旧 L2 按错峰相位位移"
            );
            assert_eq!(
                mid.texts[2].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, n2s).1,
                "切歌新 L2 自反侧 +11px 槽位滑回 0"
            );
            assert_eq!(
                mid.texts[3].rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, n1s).1,
                "切歌新 L1 自反侧 +7px 槽位单调滑回 0（真实 +7.117px）"
            );
            assert!((mid.texts[3].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s).1).abs() < 1e-4);
            assert_eq!(mid.texts[3].rect.x, cur.x);
            assert_eq!(mid.texts[3].font_px, cur_px(), "新 L1 字号与稳态一致");
            assert_eq!(mid.texts[3].line_px, cur_px());
            assert_eq!(mid.texts[3].weight_value(), 700);
            assert_eq!(mid.texts[2].font_px, next_px());
            assert_eq!(mid.texts[2].weight_value(), 500);
            assert_eq!(mid.texts[3].edge_fade_px, style.hover_fade_epx);
            assert_eq!(mid.vertices.len(), steady_vertices, "切歌过渡帧无额外图元顶点增量");

            // elapsed=250ms：旧歌（L1 194.4ms / L2 230.4ms 起精确 alpha=0）不再画字：只剩新歌两行，
            // 且仍在目标槽入场侧单调滑向目标槽（shift < 0，无过冲、不回弹）。
            let late_at = start_at + Duration::from_millis(250);
            let late = render_at(
                TaskbarEdge::Bottom,
                &new,
                500,
                true,
                style,
                &mut motion,
                late_at,
                MotionTier::Full,
            );
            assert_eq!(
                text_names(&late),
                vec!["新二", "新一"],
                "旧歌已退完不再绘制；新歌仍在目标槽入场侧单调收近（无过冲）"
            );
            let (ln1s, ln1a) = tl.enter_state(250.0, false);
            let (ln2s, ln2a) = tl.enter_state(250.0, true);
            assert!(
                ln1s < 0.0 && ln2s < 0.0,
                "临界阻尼：新歌两行 shift 始终 ≤ 0（{ln1s} / {ln2s}），不越过目标槽"
            );
            assert_eq!(late.texts[0].color, alpha_scaled(next_ink, ln2a));
            assert_eq!(late.texts[1].color, alpha_scaled(plain, ln1a));
            assert_eq!(late.texts[0].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, ln2s).1);
            assert_eq!(late.texts[1].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, ln1s).1);
            assert_eq!(late.vertices.len(), steady_vertices, "新歌入场中仍无额外图元顶点");

            // total+0.5ms：新歌落定，恢复正常绘制（只有两行、整行 alpha、回到原槽）。
            let done = render_at(
                TaskbarEdge::Bottom,
                &new,
                500,
                true,
                style,
                &mut motion,
                start_at + Duration::from_micros(408_500),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "切歌过渡 total_ms=408ms 后收敛");
            assert_eq!(text_names(&done), vec!["新一", "新二"]);
            assert_eq!(current_item(&done, "新一").color, plain);
            assert_eq!(current_item(&done, "新二").color, next_ink);
            assert_eq!(rect_tuple(current_item(&done, "新一").rect), rect_tuple(cur));
            assert_eq!(rect_tuple(current_item(&done, "新二").rect), rect_tuple(next));
            assert_eq!(done.vertices.len(), steady_vertices);
        }

        #[test]
        fn batch6_track_switch_still_crossfades_while_paused() {
            let old = bundle_with(
                "track-6-paused-old",
                vec![line(0, 2000, "旧一", None), line(2000, 4000, "旧二", None)],
            );
            let new = bundle_with(
                "track-6-paused-new",
                vec![line(0, 2000, "新一", None), line(2000, 4000, "新二", None)],
            );
            let style = transition_style();
            let plain = rgba(ink_dark().plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let tl = handoff_ref();
            let _ = render_at(
                TaskbarEdge::Bottom,
                &old,
                1000,
                false,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );

            // 暂停中切歌：换歌当帧仍要起过渡（不受 playing 限制）。
            let switch0 = render_at(
                TaskbarEdge::Bottom,
                &new,
                500,
                false,
                style,
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Full,
            );
            assert!(motion.animating(), "暂停中切歌也必须启动切歌过渡");
            assert_eq!(text_names(&switch0), vec!["旧一", "旧二"]);

            // 下一帧仍在暂停：已经起步的过渡不能被 `!animate` 掐断；elapsed=150ms 四行同屏。
            let mid = render_at(
                TaskbarEdge::Bottom,
                &new,
                500,
                false,
                style,
                &mut motion,
                base + Duration::from_millis(190),
                MotionTier::Full,
            );
            assert!(motion.animating(), "已起步的切歌过渡在暂停态下要继续走完");
            let (_, o1a) = tl.leave_state(150.0, false);
            let (_, o2a) = tl.leave_state(150.0, true);
            let (_, n1a) = tl.enter_state(150.0, false);
            let (_, n2a) = tl.enter_state(150.0, true);
            assert_eq!(
                text_names(&mid),
                vec!["旧一", "旧二", "新二", "新一"],
                "暂停中切歌同样走弹簧 + 错峰：旧 L1 / 旧 L2 / 新 L2 / 新 L1"
            );
            assert_eq!(mid.texts[0].color, alpha_scaled(plain, o1a));
            assert_eq!(mid.texts[1].color, alpha_scaled(next_ink, o2a));
            assert_eq!(mid.texts[2].color, alpha_scaled(next_ink, n2a));
            assert_eq!(mid.texts[3].color, alpha_scaled(plain, n1a));
            assert!(o2a > o1a && n1a > n2a, "暂停中切歌同样错峰");
            let done = render_at(
                TaskbarEdge::Bottom,
                &new,
                500,
                false,
                style,
                &mut motion,
                base + Duration::from_micros(40_000 + 408_500),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "暂停中切歌的过渡也要在 408ms（total）后收敛");
            assert_eq!(text_names(&done), vec!["新一", "新二"]);

            // 暂停中换句不启动过渡（照旧 snap）。
            let bundle = bundle_with(
                "track-6-paused-lines",
                vec![
                    line(0, 2000, "第一句", None),
                    line(2000, 4000, "第二句", None),
                    line(4000, 6000, "第三句", None),
                ],
            );
            let mut motion2 = LyricsMotion::default();
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                false,
                style,
                &mut motion2,
                base,
                MotionTier::Full,
            );
            let paused = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                false,
                style,
                &mut motion2,
                base + Duration::from_millis(40),
                MotionTier::Full,
            );
            assert!(!motion2.animating(), "暂停中换句不启动过渡");
            assert_eq!(text_names(&paused), vec!["第二句", "第三句"]);
            assert_eq!(current_item(&paused, "第二句").color, plain);
        }

        /// P1-4 回归：切歌过渡必须出现在 **`poll_lyrics` 的真实换包路径**上（v2.6.0 弹簧 + 错峰时间线）。
        ///
        /// 真实链路是「有歌词 A → 标题变更 ⇒ `poll_lyrics` 清空 bundle（海报兜底）→ 新 bundle B 到达」，
        /// 两跳都必须出现 `TransitionKind::TrackSwitch`，且窗口内存在 alpha 严格介于 0–255 的中间帧。
        #[test]
        fn p1_4_track_switch_survives_the_real_poll_lyrics_bundle_replacement_path() {
            let old = bundle_with(
                "p1-4-old",
                vec![line(0, 2000, "旧一", None), line(2000, 4000, "旧二", None)],
            );
            let new = bundle_with(
                "p1-4-new",
                vec![line(0, 2000, "新一", None), line(2000, 4000, "新二", None)],
            );
            let style = transition_style();
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let ink = ink_dark();
            let plain = rgba(ink.plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let mut bundle = old.clone();
            let tl = handoff_ref();
            let poster = PosterFallback {
                title: "平凡之路".to_string(),
                artist: "朴树".to_string(),
                has_track: true,
            };

            // 帧 1：歌词 A 正常绘制（首帧 snap）。
            let first = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&first), vec!["旧一", "旧二"]);

            // 帧 2（+40ms）：标题变更 ⇒ `poll_lyrics` 清空 bundle；本帧必须起 TrackSwitch（旧歌词 → 海报兜底）。
            assert!(
                replace_lyrics_bundle(&mut motion, &mut bundle, LyricsBundle::default()),
                "换歌必须真的替换 bundle"
            );
            let hop1_t0 = base + Duration::from_millis(40);
            let hop1_start = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                hop1_t0,
                MotionTier::Full,
            );
            assert_eq!(
                motion.line_transition.as_ref().map(|t| t.kind),
                Some(TransitionKind::TrackSwitch),
                "换歌清空那一帧必须启动 TrackSwitch（旧歌词 → 海报兜底），否则就是一帧硬切"
            );
            assert_eq!(text_names(&hop1_start), vec!["旧一", "旧二"], "elapsed=0：只画旧歌两行");

            // 帧 3（elapsed=150ms）：旧歌词按退场弹簧位移淡出、海报行按 enter_delay / stagger 错峰入场；
            // 四行 alpha 必须**都**严格介于 0–255（真正的中间帧），且各自处于不同错峰相位。
            let hop1_mid = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                hop1_t0 + Duration::from_millis(150),
                MotionTier::Full,
            );
            let (o1s, o1a) = tl.leave_state(150.0, false);
            let (o2s, o2a) = tl.leave_state(150.0, true);
            let (n1s, n1a) = tl.enter_state(150.0, false);
            let (n2s, n2a) = tl.enter_state(150.0, true);
            assert!(o2a > o1a, "前提：旧 L2 错峰后比旧 L1 更晚淡出");
            assert!(n1a > n2a, "前提：新 L1 领先新 L2 入场");
            assert_eq!(
                text_names(&hop1_mid),
                vec!["旧一", "旧二", "朴树", "平凡之路"],
                "切歌中段：旧两行与海报两行交叉淡化（新 L2 歌手先于新 L1 歌名）"
            );
            assert_eq!(hop1_mid.texts[0].color, alpha_scaled(plain, o1a));
            assert_eq!(hop1_mid.texts[1].color, alpha_scaled(next_ink, o2a));
            assert_eq!(hop1_mid.texts[2].color, alpha_scaled(next_ink, n2a));
            assert_eq!(hop1_mid.texts[3].color, alpha_scaled(plain, n1a));
            assert_eq!(hop1_mid.texts[0].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, o1s).1);
            assert_eq!(hop1_mid.texts[1].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, o2s).1);
            assert_eq!(hop1_mid.texts[2].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, n2s).1);
            assert_eq!(hop1_mid.texts[3].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, n1s).1);
            for (i, item) in hop1_mid.texts.iter().enumerate() {
                assert!(
                    item.color.a > 0 && item.color.a < 255,
                    "第 {i} 行必须是中间 alpha（严格介于 0–255），实际 {}",
                    item.color.a
                );
            }
            assert!(has_intermediate_alpha(&hop1_mid), "切歌窗口内必须存在中间帧");

            // 帧 4（elapsed=250ms）：旧歌词已过 alpha 弹簧收敛时刻（L1 194.4ms / L2 230.4ms）不得残留；
            // 海报两行临界阻尼单调滑向目标槽（shift < 0、无过冲），alpha 尚在淡入尾段。
            let hop1_late = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                hop1_t0 + Duration::from_millis(250),
                MotionTier::Full,
            );
            assert!(
                !text_names(&hop1_late).iter().any(|t| t == "旧一" || t == "旧二"),
                "旧歌两行在 alpha 弹簧收敛后不得残留"
            );
            assert_eq!(
                text_names(&hop1_late),
                vec!["朴树", "平凡之路"],
                "只剩海报两行（新 L2 歌手 → 新 L1 歌名）"
            );
            assert!(has_intermediate_alpha(&hop1_late), "海报仍在入场尾段（alpha < 1）");

            // 帧 5（elapsed=409ms ≥ total=408ms）：过渡收敛为海报两行（整行 alpha）。
            let hop1_done = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                hop1_t0 + Duration::from_micros(409_000),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "切歌过渡 408ms（total）后必须收敛");
            assert_eq!(text_names(&hop1_done), vec!["平凡之路", "朴树"]);

            // 帧 6：新歌词 B 到达（`poll_lyrics` 的「歌词包更新」分支）⇒ 第二跳 TrackSwitch（海报 → 新歌词）。
            let hop2_t0 = hop1_t0 + Duration::from_micros(410_000);
            assert!(replace_lyrics_bundle(&mut motion, &mut bundle, new.clone()));
            let hop2_start = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                hop2_t0,
                MotionTier::Full,
            );
            assert_eq!(
                motion.line_transition.as_ref().map(|t| t.kind),
                Some(TransitionKind::TrackSwitch),
                "新歌词到达那一帧必须启动 TrackSwitch（海报 → 新歌词）"
            );
            assert_eq!(
                text_names(&hop2_start),
                vec!["平凡之路", "朴树"],
                "elapsed=0：只画海报两行"
            );

            // 帧 7（elapsed=150ms）：海报两行按退场弹簧位移淡出中 + 新歌词两行错峰入场中。
            let hop2_mid = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                hop2_t0 + Duration::from_millis(150),
                MotionTier::Full,
            );
            assert_eq!(
                text_names(&hop2_mid),
                vec!["平凡之路", "朴树", "新二", "新一"],
                "第二跳中段：海报两行与新歌词两行交叉淡化"
            );
            assert_eq!(hop2_mid.texts[0].color, alpha_scaled(plain, o1a));
            assert_eq!(hop2_mid.texts[1].color, alpha_scaled(next_ink, o2a));
            assert_eq!(hop2_mid.texts[2].color, alpha_scaled(next_ink, n2a));
            assert_eq!(hop2_mid.texts[3].color, alpha_scaled(plain, n1a));
            assert_eq!(hop2_mid.texts[0].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, o1s).1);
            assert_eq!(hop2_mid.texts[3].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, n1s).1);

            // 帧 8（elapsed=250ms）：海报已退完（L1 194.4ms / L2 230.4ms），只剩新歌词两行（仍在入场侧单调收近，无过冲）。
            let hop2_late = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                hop2_t0 + Duration::from_millis(250),
                MotionTier::Full,
            );
            assert_eq!(text_names(&hop2_late), vec!["新二", "新一"]);

            // 帧 9（elapsed=409ms ≥ total）：收敛；旧歌词 / 海报都不许再与新歌词同屏。
            let hop2_done = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                hop2_t0 + Duration::from_micros(409_000),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "第二跳切歌过渡 408ms（total）后必须收敛");
            assert_eq!(text_names(&hop2_done), vec!["新一", "新二"]);
            for gone in ["旧一", "旧二", "平凡之路", "朴树"] {
                assert!(
                    !text_names(&hop2_done).iter().any(|t| t == gone),
                    "过渡结束后「{gone}」不得残留（超过 total_ms 的同屏残留 = 缺陷）"
                );
            }
        }

        /// P1-4 + v2.6.0：新歌词在上一跳切歌过渡**还没走完**时就到达 —— 旧行快照必须取
        /// 「此刻屏幕上真正可见的那两行 + 每行自己的实际位移 / 速度 / 不透明度」，而不是上一段的目标行 @1.0；
        /// 另一对仍可见的行作为 `extra_ghost` 一起淡出；切到新一段的瞬间每行位置 / alpha 连续、不跳变，
        /// 10ms 后离场行沿**带初速度**的弹簧解继续运动（不从静止重来）。
        #[test]
        fn p1_4_track_switch_interrupted_continues_from_actual_on_screen_state() {
            let old = bundle_with(
                "p1-4-int-old",
                vec![line(0, 2000, "旧一", None), line(2000, 4000, "旧二", None)],
            );
            let new = bundle_with(
                "p1-4-int-new",
                vec![line(0, 2000, "新一", None), line(2000, 4000, "新二", None)],
            );
            let style = transition_style();
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let ink = ink_dark();
            let plain = rgba(ink.plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let mut bundle = old.clone();
            let tl = handoff_ref();
            let poster = PosterFallback {
                title: "平凡之路".to_string(),
                artist: "朴树".to_string(),
                has_track: true,
            };
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );

            // 第一跳：旧歌词 → 海报，起于 +40ms。
            assert!(replace_lyrics_bundle(&mut motion, &mut bundle, LyricsBundle::default()));
            let t1 = base + Duration::from_millis(40);
            let _ = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                t1,
                MotionTier::Full,
            );

            // 第二跳在第一跳 elapsed=150ms 到达：
            // 海报入场 L1 alpha≈0.5773 / L2 alpha≈0.0856（更可见）；
            // 旧歌词离场 L1 alpha≈0.0165 / L2 alpha≈0.0560（仍可见，留作 ghost）。
            let t2 = t1 + Duration::from_millis(150);
            let (o1s, o1a_prev) = tl.leave_state(150.0, false);
            let (o2s, o2a_prev) = tl.leave_state(150.0, true);
            let (n1s, n1a_prev) = tl.enter_state(150.0, false);
            let (n2s, n2a_prev) = tl.enter_state(150.0, true);
            let n1v = tl.enter_velocity(150.0, false);
            let n2v = tl.enter_velocity(150.0, true);
            let o1v = tl.leave_velocity_from(150.0, false, 0.0, 0.0);
            let o2v = tl.leave_velocity_from(150.0, true, 0.0, 0.0);
            assert!(n1a_prev > o2a_prev, "前提：海报（入场）此刻比旧歌词（离场）更可见");
            assert!(
                o1a_prev > 0.0 && o2a_prev > 0.0,
                "前提：旧歌词两行此刻仍可见（将作为 ghost）"
            );
            assert!(replace_lyrics_bundle(&mut motion, &mut bundle, new.clone()));
            let t2_frame = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                t2,
                MotionTier::Full,
            );
            assert_eq!(
                motion.line_transition.as_ref().map(|t| t.kind),
                Some(TransitionKind::TrackSwitch),
                "打断上一跳时仍必须是 TrackSwitch"
            );
            {
                let transition = motion.line_transition.as_ref().expect("过渡存在");
                assert!(
                    (transition.from_alpha - n1a_prev).abs() < 1e-4,
                    "新一段离场 L1 起始 alpha = 上一段此刻在屏实际值（{} vs {n1a_prev}）",
                    transition.from_alpha
                );
                assert!((transition.from_secondary_alpha - n2a_prev).abs() < 1e-4);
                assert!(
                    (transition.from_current_shift_epx - n1s).abs() < 1e-4,
                    "新一段离场 L1 起始位移 = 上一段此刻实际位移（{} vs {n1s}）",
                    transition.from_current_shift_epx
                );
                assert!(
                    (transition.from_current_velocity_epx_per_ms - n1v).abs() < 1e-4,
                    "并携带此刻实际速度（{} vs {n1v}）",
                    transition.from_current_velocity_epx_per_ms
                );
                assert!((transition.from_secondary_shift_epx - n2s).abs() < 1e-4);
                assert!((transition.from_secondary_velocity_epx_per_ms - n2v).abs() < 1e-4);
                let ghost = transition
                    .extra_ghost
                    .as_ref()
                    .expect("仍可见的上一段旧歌词保留一层 ghost");
                assert!((ghost.from_alpha - o1a_prev).abs() < 1e-4);
                assert!((ghost.from_secondary_alpha - o2a_prev).abs() < 1e-4);
                assert!((ghost.from_current_shift_epx - o1s).abs() < 1e-4);
                assert!((ghost.from_current_velocity_epx_per_ms - o1v).abs() < 1e-4);
                assert!((ghost.from_secondary_shift_epx - o2s).abs() < 1e-4);
                assert!((ghost.from_secondary_velocity_epx_per_ms - o2v).abs() < 1e-4);
            }

            // 切到新一段的瞬间（elapsed=0）：四行都在**上一帧的同一位置 / 同一 alpha**，没有任何跳变。
            assert_eq!(
                text_names(&t2_frame),
                vec!["旧一", "旧二", "平凡之路", "朴树"],
                "ghost（旧歌词两行）在最底层 → 新一段离场旧行（海报两行：歌名 L1 / 歌手 L2）"
            );
            // ghost：旧歌词两行保持快照时的在屏位移与 alpha（继续按新一段退场弹簧淡出）。
            assert_eq!(t2_frame.texts[0].color, alpha_scaled(plain, o1a_prev));
            assert_eq!(t2_frame.texts[1].color, alpha_scaled(next_ink, o2a_prev));
            assert_eq!(
                t2_frame.texts[0].rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, o1s).1,
                "ghost L1 从快照位移（+5.590 Epx → -6px）继续，不跳回槽位"
            );
            assert_eq!(t2_frame.texts[1].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, o2s).1);
            assert!((t2_frame.texts[0].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, o1s).1).abs() < 1e-4);
            // 离场主行：海报（L1 歌名 / L2 歌手）从实际在屏位移 / alpha 起步，而不是硬跳回槽位或 1.0。
            assert_eq!(
                t2_frame.texts[2].color,
                alpha_scaled(plain, n1a_prev),
                "离场 L1 从在屏 alpha（≈0.578）起步，不硬跳 1.0"
            );
            assert_eq!(t2_frame.texts[3].color, alpha_scaled(next_ink, n2a_prev));
            assert_eq!(
                t2_frame.texts[2].rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, n1s).1,
                "离场 L1 从在屏位移（-7.117 Epx → 沿 +y +7px）起步，不跳回槽位"
            );
            assert_eq!(
                t2_frame.texts[3].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, n2s).1,
                "离场 L2 从在屏位移（-11.419 Epx → +11px）起步"
            );
            assert!((t2_frame.texts[2].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s).1).abs() < 1e-4);

            // 再过 10ms（新一段 elapsed=10ms）：离场主行 L1 从上一段实际速度连续出发 ——
            // 必须匹配带初速度的弹簧解，并显著区别于「从静止重来」的零初速解。
            let (n1s_next, n1a_next) = tl.leave_state_from(10.0, false, n1s, n1v, n1a_prev);
            let n1s_zero_v = tl.leave_state_from(10.0, false, n1s, 0.0, n1a_prev).0;
            assert!(
                (n1s_next - n1s_zero_v).abs() > 0.5,
                "前提：初速度对 10ms 后的轨迹影响 > 0.5 Epx（{} vs {n1s_zero_v}）",
                n1s_next
            );
            let t2_plus10 = render_at_poster(
                TaskbarEdge::Bottom,
                &bundle,
                500,
                true,
                style,
                &poster,
                &mut motion,
                t2 + Duration::from_millis(10),
                MotionTier::Full,
            );
            assert_eq!(
                text_names(&t2_plus10),
                vec!["旧一", "旧二", "平凡之路", "朴树"],
                "10ms 后四行仍可见"
            );
            assert_eq!(
                t2_plus10.texts[2].color,
                alpha_scaled(plain, n1a_next),
                "alpha 也连续（从 ≈58% 沿 alpha 弹簧继续淡出，不是从 1 重建）"
            );
            assert_eq!(
                t2_plus10.texts[2].rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, n1s_next).1,
                "位移沿带初速度的弹簧解继续（{} Epx）",
                n1s_next
            );
            assert!(
                (t2_plus10.texts[2].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s_next).1).abs() < 1e-4,
                "亚像素也按带初速度的解推进"
            );
            assert_ne!(
                ref_slot(TaskbarEdge::Bottom, n1s_next),
                ref_slot(TaskbarEdge::Bottom, n1s_zero_v),
                "零初速解会落在不同槽位：速度接续可见可分辨"
            );
            // 错峰：离场 L2 在 stagger=36ms 内保持起点的位移 / alpha 不动。
            assert_eq!(
                t2_plus10.texts[3].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, n2s).1,
                "L2 错峰期内原地不动"
            );
            assert_eq!(
                t2_plus10.texts[3].color,
                alpha_scaled(next_ink, n2a_prev),
                "L2 错峰期内 alpha 不变"
            );
            // ghost L2 同样在错峰期内冻结。
            assert_eq!(t2_plus10.texts[1].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, o2s).1);
            assert_eq!(t2_plus10.texts[1].color, alpha_scaled(next_ink, o2a_prev));
        }

        /// P1-4：同曲歌词包刷新（同一身份、行数变化）**不是**换歌 ——
        /// 不许起 `TrackSwitch`（那会产生假的 120/160ms 淡入淡出并连带 reset 擦亮 / 落位状态），
        /// 交给 `update_line_transition` 按普通换句处理。
        #[test]
        fn p1_4_same_track_bundle_refresh_is_not_a_track_switch() {
            let style = transition_style();
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let mut bundle = bundle_with("p1-4-refresh", vec![line(0, 2000, "第一句", None)]);
            let first = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&first), vec!["第一句"]);

            // 同一首歌的歌词包刷新：身份不变、行数变了（多出第二句）。
            let refreshed = bundle_with(
                "p1-4-refresh",
                vec![line(0, 2000, "第一句", None), line(2000, 4000, "第二句", None)],
            );
            assert!(replace_lyrics_bundle(&mut motion, &mut bundle, refreshed));
            let after = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Full,
            );
            assert_ne!(
                motion.line_transition.as_ref().map(|t| t.kind),
                Some(TransitionKind::TrackSwitch),
                "同曲歌词包刷新不得被当成换歌"
            );
            // 身份没变 ⇒ `begin_frame` 不重置，`shown_*` / `lines_seen` 都还在
            // ⇒ 这一帧按**普通换句**起步（elapsed=0：旧行还在、新行尚未入场）。
            assert_eq!(
                motion.line_transition.as_ref().map(|t| t.kind),
                Some(TransitionKind::Line),
                "同曲刷新应按普通换句处理（修复前整体 reset 会把它变成硬切 snap）"
            );
            assert_eq!(text_names(&after), vec!["第一句"], "elapsed=0：旧行仍在，新行尚未入场");
        }

        /// v2.6.0 快速连切（Apple 连续打断）：新一段的离场旧行从上一段此刻的**实际位移 / 速度 / alpha**
        /// 连续出发（不跳回槽位、不从静止重来、alpha 不硬跳 1.0）；上一段离场旧行仍可见时最多留一层
        /// ghost（ghost 也按自己的在屏位移 / 速度 / alpha 继续淡出）。
        #[test]
        fn batch6_rapid_line_switches_continue_from_current_spring_state() {
            let bundle = bundle_with(
                "track-6-rapid",
                vec![
                    line(0, 2000, "第一句", None),
                    line(2000, 3000, "第二句", None),
                    line(3000, 5000, "第三句", None),
                    line(5000, 7000, "第四句", None),
                ],
            );
            let style = transition_style();
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let ink = ink_dark();
            let plain = rgba(ink.plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let tl = handoff_ref();
            let steady = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            let steady_vertices = steady.vertices.len();
            // 第一段过渡：第二句（新 L1）/ 第三句（新 L2）入场，起于 base+40。
            let seg1_at = base + Duration::from_millis(40);
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                seg1_at,
                MotionTier::Full,
            );

            // 第一段 elapsed=150ms：四行同屏；旧行（第一句 / 第二句）与两新行（第二句 / 第三句）各按相位运动。
            let mid1_at = seg1_at + Duration::from_millis(150);
            let mid1 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                mid1_at,
                MotionTier::Full,
            );
            assert_eq!(text_names(&mid1), vec!["第一句", "第二句", "第三句", "第二句"]);
            let (a1s, a1a) = tl.leave_state(150.0, false);
            let (b1s, b1a) = tl.leave_state(150.0, true);
            let (c1s, c1a) = tl.enter_state(150.0, false);
            let (d1s, d1a) = tl.enter_state(150.0, true);
            let c1v = tl.enter_velocity(150.0, false);
            let d1v = tl.enter_velocity(150.0, true);
            let a1v = tl.leave_velocity_from(150.0, false, 0.0, 0.0);
            let b1v = tl.leave_velocity_from(150.0, true, 0.0, 0.0);
            assert!(c1a > 0.5 && d1a > 0.05 && d1a < 0.2, "前提：新 L1≈58% / 新 L2≈9%");
            assert!(a1a > 0.0 && b1a > 0.0 && a1a < 0.05, "前提：第一句≈1.6% / 第二句≈5.6%");
            assert_eq!(mid1.texts[0].color, alpha_scaled(plain, a1a));
            assert_eq!(mid1.texts[1].color, alpha_scaled(next_ink, b1a));
            assert_eq!(mid1.texts[2].color, alpha_scaled(next_ink, d1a));
            assert_eq!(mid1.texts[3].color, alpha_scaled(plain, c1a));
            assert_eq!(mid1.texts[0].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, a1s).1);
            assert_eq!(mid1.texts[1].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, b1s).1);
            assert_eq!(mid1.texts[2].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, d1s).1);
            assert_eq!(mid1.texts[3].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, c1s).1);
            assert_eq!(mid1.vertices.len(), steady_vertices, "连切前帧无额外图元增量");

            // 还没走完又切到第三句（同一时刻 mid1_at，第一段 elapsed=150ms）：第二段 第二句/第三句 → 第三句/第四句。
            let switched = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                3100,
                true,
                style,
                &mut motion,
                mid1_at,
                MotionTier::Full,
            );
            assert!(motion.animating(), "快速连切：新一段过渡应立即开始");
            {
                let tr = motion.line_transition.as_ref().expect("新一段过渡存在");
                assert_eq!(tr.from_current, "第二句");
                assert_eq!(tr.from_secondary.as_deref(), Some("第三句"));
                assert!(
                    (tr.from_alpha - c1a).abs() < 1e-4,
                    "新一段离场 L1 alpha 接续上一段实际值 {c1a}（不是硬跳 1.0）：{}",
                    tr.from_alpha
                );
                assert!((tr.from_secondary_alpha - d1a).abs() < 1e-4);
                assert!(
                    (tr.from_current_shift_epx - c1s).abs() < 1e-4,
                    "新一段离场 L1 位移接续上一段实际位移 {c1s}：{}",
                    tr.from_current_shift_epx
                );
                assert!(
                    (tr.from_current_velocity_epx_per_ms - c1v).abs() < 1e-4,
                    "并携带上一段实际速度 {c1v}：{}",
                    tr.from_current_velocity_epx_per_ms
                );
                assert!((tr.from_secondary_shift_epx - d1s).abs() < 1e-4);
                assert!((tr.from_secondary_velocity_epx_per_ms - d1v).abs() < 1e-4);
                let ghost = tr.extra_ghost.as_ref().expect("上一段离场旧行仍可见 → 保留一层 ghost");
                assert!((ghost.from_alpha - a1a).abs() < 1e-4);
                assert!((ghost.from_secondary_alpha - b1a).abs() < 1e-4);
                assert!((ghost.from_current_shift_epx - a1s).abs() < 1e-4);
                assert!((ghost.from_current_velocity_epx_per_ms - a1v).abs() < 1e-4);
                assert!((ghost.from_secondary_shift_epx - b1s).abs() < 1e-4);
                assert!((ghost.from_secondary_velocity_epx_per_ms - b1v).abs() < 1e-4);
            }
            assert_eq!(
                text_names(&switched),
                vec!["第一句", "第二句", "第二句", "第三句"],
                "ghost（第一句 / 第二句）→ 新一段离场旧行（第二句 / 第三句）；新一段新行 alpha=0 不画"
            );
            // 打断瞬间每一行都在上一帧的同一位置 / 同一 alpha（无跳变）。
            assert_eq!(
                switched.texts[0].color,
                alpha_scaled(plain, a1a),
                "ghost L1 从实际 alpha 继续淡出"
            );
            assert_eq!(switched.texts[1].color, alpha_scaled(next_ink, b1a));
            assert_eq!(
                switched.texts[0].rect.y, mid1.texts[0].rect.y,
                "ghost L1 位置连续（不跳回槽位）"
            );
            assert_eq!(switched.texts[1].rect.y, mid1.texts[1].rect.y, "ghost L2 位置连续");
            assert_eq!(
                switched.texts[2].color,
                alpha_scaled(plain, c1a),
                "新一段离场 L1 从上一段入场 alpha（≈58%）接着淡出"
            );
            assert_eq!(switched.texts[3].color, alpha_scaled(next_ink, d1a));
            assert_eq!(
                switched.texts[2].rect.y, mid1.texts[3].rect.y,
                "新一段离场 L1 从上一段当前实际位置出发（不跳回槽位）"
            );
            assert_eq!(
                switched.texts[3].rect.y, mid1.texts[2].rect.y,
                "新一段离场 L2 从上一段当前实际位置出发"
            );
            assert_eq!(
                switched.texts[2].subpixel_offset, mid1.texts[3].subpixel_offset,
                "亚像素同样连续"
            );
            assert_eq!(switched.vertices.len(), steady_vertices, "连切打断帧无额外图元增量");

            // 新一段 elapsed=10ms：离场 L1 按带初速度的弹簧解继续运动（与零初速解差 > 1 Epx）；alpha / 位置连续。
            let seg2_10 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                3100,
                true,
                style,
                &mut motion,
                mid1_at + Duration::from_millis(10),
                MotionTier::Full,
            );
            let (m1s_10, m1a_10) = tl.leave_state_from(10.0, false, c1s, c1v, c1a);
            let m1s_zero_v = tl.leave_state_from(10.0, false, c1s, 0.0, c1a).0;
            assert!(
                (m1s_10 - m1s_zero_v).abs() > 0.5,
                "前提：初速度对 10ms 后位置影响 > 0.5 Epx（{} vs {m1s_zero_v}）",
                m1s_10
            );
            assert_eq!(
                text_names(&seg2_10),
                vec!["第一句", "第二句", "第二句", "第三句"],
                "10ms 后四行仍可见（ghost 两行 + 新一段离场两行）"
            );
            assert_eq!(
                seg2_10.texts[2].color,
                alpha_scaled(plain, m1a_10),
                "alpha 从 ≈58% 连续淡出（不是从 1 重建）"
            );
            assert_eq!(
                seg2_10.texts[2].rect.y,
                cur.y + ref_slot(TaskbarEdge::Bottom, m1s_10).1,
                "位移沿带初速度的弹簧解连续推进（{} Epx）",
                m1s_10
            );
            assert!((seg2_10.texts[2].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, m1s_10).1).abs() < 1e-4);
            assert_ne!(
                ref_slot(TaskbarEdge::Bottom, m1s_10),
                ref_slot(TaskbarEdge::Bottom, m1s_zero_v),
                "零初速解会落在不同槽位：速度接续可分辨"
            );
            // 错峰：新一段离场 L2 在 stagger 内保持起点（上一段实际位置 / alpha）。
            assert_eq!(seg2_10.texts[3].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, d1s).1);
            assert_eq!(seg2_10.texts[3].color, alpha_scaled(next_ink, d1a));

            // 新一段 elapsed=60ms：四行仍可见，全部按各自的起始位移 / 初速度 / alpha 推进。
            let seg2_60 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                3100,
                true,
                style,
                &mut motion,
                mid1_at + Duration::from_millis(60),
                MotionTier::Full,
            );
            let (g1s, g1a) = tl.leave_state_from(60.0, false, a1s, a1v, a1a);
            let (g2s, g2a) = tl.leave_state_from(60.0, true, b1s, b1v, b1a);
            let (n1s_60, n1a_60) = tl.leave_state_from(60.0, false, c1s, c1v, c1a);
            let (n2s_60, n2a_60) = tl.leave_state_from(60.0, true, d1s, d1v, d1a);
            assert_eq!(
                text_names(&seg2_60),
                vec!["第一句", "第二句", "第二句", "第三句"],
                "elapsed=60ms：ghost 两行 + 新一段离场两行"
            );
            assert_eq!(
                seg2_60.texts[0].color,
                alpha_scaled(plain, g1a),
                "ghost L1 按自己的初速度 / alpha 淡出"
            );
            assert_eq!(
                seg2_60.texts[1].color,
                alpha_scaled(next_ink, g2a),
                "ghost L2 错峰后继续淡出"
            );
            assert_eq!(seg2_60.texts[2].color, alpha_scaled(plain, n1a_60));
            assert_eq!(seg2_60.texts[3].color, alpha_scaled(next_ink, n2a_60));
            assert_eq!(seg2_60.texts[0].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, g1s).1);
            assert_eq!(seg2_60.texts[1].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, g2s).1);
            assert_eq!(seg2_60.texts[2].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, n1s_60).1);
            assert_eq!(
                seg2_60.texts[3].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, n2s_60).1
            );
            assert!((seg2_60.texts[2].subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s_60).1).abs() < 1e-4);
            assert_eq!(seg2_60.vertices.len(), steady_vertices, "连切后帧无额外图元增量");

            // 新一段 elapsed=250ms：ghost 与新一段旧行均已过 alpha 弹簧收敛时刻 → 只剩新行（第三句 / 第四句）
            // 仍在目标槽入场侧单调收近（shift < 0，临界阻尼无过冲）。
            let seg2_250 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                3100,
                true,
                style,
                &mut motion,
                mid1_at + Duration::from_millis(250),
                MotionTier::Full,
            );
            assert_eq!(
                tl.leave_state_from(250.0, false, c1s, c1v, c1a).1,
                0.0,
                "前提：新一段旧行 L1 alpha 已收敛为 0"
            );
            assert_eq!(
                tl.leave_state_from(250.0, false, a1s, a1v, a1a).1,
                0.0,
                "前提：ghost L1 alpha 已收敛为 0"
            );
            let (p1s, p1a) = tl.enter_state(250.0, false);
            let (p2s, p2a) = tl.enter_state(250.0, true);
            assert!(
                p1s < 0.0 && p2s < 0.0,
                "新两行位移仍 ≤ 0（{p1s} / {p2s}）：临界阻尼单调趋近目标槽，无过冲 / 不回弹"
            );
            assert_eq!(
                text_names(&seg2_250),
                vec!["第四句", "第三句"],
                "ghost / 旧行退完；只剩新 L2 / 新 L1 在入场侧单调收近"
            );
            assert_eq!(seg2_250.texts[0].rect.y, next.y + ref_slot(TaskbarEdge::Bottom, p2s).1);
            assert_eq!(seg2_250.texts[0].color, alpha_scaled(next_ink, p2a));
            assert_eq!(seg2_250.texts[1].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, p1s).1);
            assert_eq!(seg2_250.texts[1].color, alpha_scaled(plain, p1a));
            assert_eq!(seg2_250.vertices.len(), steady_vertices, "连切后帧无额外图元增量");

            // 新一段 elapsed=150ms 时再切到第四句（第三段）：此时两对行都可见 ——
            // 新一段目标行（第三句 / 第四句）当主离场行，新一段的旧行（第二句 / 第三句）降为**唯一一层** ghost。
            let seg2_150 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                3100,
                true,
                style,
                &mut motion,
                mid1_at + Duration::from_millis(150),
                MotionTier::Full,
            );
            // （ghost L1 此时 alpha≈0.00027 < 0.001 阈值已裁掉；ghost L2 仍可见。）
            assert_eq!(
                text_names(&seg2_150),
                vec!["第二句", "第二句", "第三句", "第四句", "第三句"],
                "ghost L2（第二句）+ 旧行（第二句/第三句）+ 新行（第四句/第三句）：最多 3 对"
            );
            let (c2s, c2a) = tl.enter_state(150.0, false);
            let (d2s, d2a) = tl.enter_state(150.0, true);
            let c2v = tl.enter_velocity(150.0, false);
            let d2v = tl.enter_velocity(150.0, true);
            let (b2s, b2a) = tl.leave_state_from(150.0, false, c1s, c1v, c1a);
            let (cl2s, cl2a) = tl.leave_state_from(150.0, true, d1s, d1v, d1a);
            let b2v = tl.leave_velocity_from(150.0, false, c1s, c1v);
            let cl2v = tl.leave_velocity_from(150.0, true, d1s, d1v);
            assert!(
                c2a > b2a && c2a > cl2a,
                "前提：第二段入场行（第三句/第四句）比其离场旧行更可见"
            );
            let seg3_frame = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                5100,
                true,
                style,
                &mut motion,
                mid1_at + Duration::from_millis(150),
                MotionTier::Full,
            );
            {
                let tr = motion.line_transition.as_ref().expect("第三段过渡存在");
                assert_eq!(tr.from_current, "第三句");
                assert_eq!(tr.from_secondary.as_deref(), Some("第四句"));
                assert!((tr.from_alpha - c2a).abs() < 1e-4);
                assert!((tr.from_secondary_alpha - d2a).abs() < 1e-4);
                assert!((tr.from_current_shift_epx - c2s).abs() < 1e-4);
                assert!((tr.from_current_velocity_epx_per_ms - c2v).abs() < 1e-4);
                assert!((tr.from_secondary_shift_epx - d2s).abs() < 1e-4);
                assert!((tr.from_secondary_velocity_epx_per_ms - d2v).abs() < 1e-4);
                let ghost = tr.extra_ghost.as_ref().expect("唯一一层 ghost（第二句 / 第三句）");
                assert!((ghost.from_alpha - b2a).abs() < 1e-4);
                assert!((ghost.from_secondary_alpha - cl2a).abs() < 1e-4);
                assert!((ghost.from_current_shift_epx - b2s).abs() < 1e-4);
                assert!((ghost.from_current_velocity_epx_per_ms - b2v).abs() < 1e-4);
                assert!((ghost.from_secondary_shift_epx - cl2s).abs() < 1e-4);
                assert!((ghost.from_secondary_velocity_epx_per_ms - cl2v).abs() < 1e-4);
            }
            assert_eq!(
                text_names(&seg3_frame),
                vec!["第二句", "第三句", "第三句", "第四句"],
                "第三段 elapsed=0：ghost（第二句/第三句）→ 离场旧行（第三句/第四句）；新行 alpha=0 不画"
            );
            assert_eq!(seg3_frame.texts.len(), 4, "ghost 最多一层：全屏最多 ghost + 旧行两对");
            assert_eq!(seg3_frame.texts[0].color, alpha_scaled(plain, b2a));
            assert_eq!(seg3_frame.texts[1].color, alpha_scaled(next_ink, cl2a));
            assert_eq!(seg3_frame.texts[0].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, b2s).1);
            assert_eq!(
                seg3_frame.texts[1].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, cl2s).1
            );
            assert_eq!(seg3_frame.texts[2].color, alpha_scaled(plain, c2a));
            assert_eq!(seg3_frame.texts[3].color, alpha_scaled(next_ink, d2a));
            assert_eq!(seg3_frame.texts[2].rect.y, cur.y + ref_slot(TaskbarEdge::Bottom, c2s).1);
            assert_eq!(
                seg3_frame.texts[3].rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, d2s).1
            );
            assert_eq!(seg3_frame.vertices.len(), steady_vertices, "连切打断帧无额外图元增量");

            // 第三段走完（+150+408.5ms）：落在第四句，无残影。
            let done = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                5100,
                true,
                style,
                &mut motion,
                mid1_at + Duration::from_micros(150_000 + 408_500),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "第三段过渡 408ms（total）走完必须收敛");
            assert_eq!(text_names(&done), vec!["第四句"]);
            assert_eq!(rect_tuple(current_item(&done, "第四句").rect), rect_tuple(cur));
            assert_eq!(current_item(&done, "第四句").color, plain);
            assert_eq!(done.vertices.len(), steady_vertices);
        }

        #[test]
        fn batch6_line_transition_guards_disabled_reduced_motion_and_pause() {
            let bundle = bundle_with(
                "track-6-guards",
                vec![
                    line(0, 2000, "第一句", None),
                    line(2000, 4000, "第二句", None),
                    line(4000, 6000, "第三句", None),
                ],
            );
            let plain = rgba(ink_dark().plain);
            let next_ink = resolve_lyric_karaoke_colors(&transition_style().karaoke).rest;
            let cur = layout_for(TaskbarEdge::Bottom).lyrics_cur;
            let next = layout_for(TaskbarEdge::Bottom).lyrics_next;
            let base = Instant::now();
            let tl = handoff_ref();

            // 1) 关闭过渡（设置关）：换句直接 snap 到目标行。
            let mut motion = LyricsMotion::default();
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                prod_style(),
                &mut motion,
                base,
                MotionTier::Full,
            );
            let snap = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                prod_style(),
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "关闭过渡：不得启动过渡");
            assert_eq!(text_names(&snap), vec!["第二句", "第三句"]);
            assert_eq!(rect_tuple(current_item(&snap, "第二句").rect), rect_tuple(cur));
            assert_eq!(current_item(&snap, "第二句").color, plain);

            // 2) 减少动效（Reduced 档）：100ms 线性纯 alpha 交叉淡入淡出（无位移、无延迟、无错峰）。
            let red_timing = RowTransitionTiming::from_style(&transition_style(), MotionTier::Reduced);
            assert!(red_timing.reduced);
            assert_eq!(red_timing.settle_ms, REDUCED_MS, "Reduced：100ms 线性 alpha 总时长");
            assert_eq!(red_timing.damping_ratio, 1.0);
            assert_eq!(red_timing.enter_delay_ms, 0.0, "Reduced：无入场延迟");
            assert_eq!(red_timing.stagger_ms, 0.0, "Reduced：无错峰");
            assert_eq!(red_timing.exit_shift_epx, 0.0, "Reduced：旧行无位移");
            assert_eq!(red_timing.enter_shift_epx, 0.0, "Reduced：新行无位移");
            let mut motion = LyricsMotion::default();
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                transition_style(),
                &mut motion,
                base,
                MotionTier::Reduced,
            );
            let red_start = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                transition_style(),
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Reduced,
            );
            assert!(motion.animating(), "Reduced：应启动 100ms 纯 alpha 过渡");
            assert_eq!(text_names(&red_start), vec!["第一句", "第二句"]);
            // elapsed=10ms：旧两行同为 0.9、新两行同为 0.1（无延迟、无错峰）。
            let red_early = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                transition_style(),
                &mut motion,
                base + Duration::from_millis(50),
                MotionTier::Reduced,
            );
            let t_early = 10.0 / REDUCED_MS;
            assert_eq!(
                text_names(&red_early),
                vec!["第一句", "第二句", "第三句", "第二句"],
                "Reduced 两槽原位交叉淡入淡出（新 L2 与新 L1 同起）"
            );
            assert_eq!(red_early.texts[0].color, alpha_scaled(plain, 1.0 - t_early));
            assert_eq!(
                red_early.texts[1].color,
                alpha_scaled(next_ink, 1.0 - t_early),
                "Reduced 无错峰：旧 L2 与旧 L1 同 alpha"
            );
            assert_eq!(
                red_early.texts[2].color,
                alpha_scaled(next_ink, t_early),
                "Reduced 无延迟 / 无错峰：新 L2 与新 L1 同起"
            );
            assert_eq!(red_early.texts[3].color, alpha_scaled(plain, t_early));
            assert_eq!(red_early.texts[0].rect.y, cur.y, "Reduced 无位移（旧 L1）");
            assert_eq!(red_early.texts[1].rect.y, next.y, "Reduced 无位移（旧 L2）");
            assert_eq!(red_early.texts[2].rect.y, next.y, "Reduced 无位移（新 L2）");
            assert_eq!(red_early.texts[3].rect.y, cur.y, "Reduced 无位移（新 L1）");
            let red_mid = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                transition_style(),
                &mut motion,
                base + Duration::from_millis(100),
                MotionTier::Reduced,
            );
            let t = 60.0 / REDUCED_MS;
            assert_eq!(
                text_names(&red_mid),
                vec!["第一句", "第二句", "第三句", "第二句"],
                "Reduced 仍为两槽原位交叉淡入淡出"
            );
            assert_eq!(
                red_mid.texts[0].color,
                alpha_scaled(plain, 1.0 - t),
                "Reduced 线性纯 alpha 离场"
            );
            assert_eq!(
                red_mid.texts[3].color,
                alpha_scaled(plain, t),
                "Reduced 线性纯 alpha 入场"
            );
            assert_eq!(red_mid.texts[0].rect.y, cur.y, "Reduced 无位移（旧行）");
            assert_eq!(red_mid.texts[3].rect.y, cur.y, "Reduced 无位移（新行）");
            let done = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                transition_style(),
                &mut motion,
                base + Duration::from_millis(180),
                MotionTier::Reduced,
            );
            assert!(!motion.animating(), "Reduced 100ms 后必须收敛");
            assert_eq!(text_names(&done), vec!["第二句", "第三句"]);

            // 3) 暂停中换句：直接 snap。
            let mut motion = LyricsMotion::default();
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                false,
                transition_style(),
                &mut motion,
                base,
                MotionTier::Full,
            );
            let snap = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                false,
                transition_style(),
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "暂停中换句不得启动过渡");
            assert_eq!(text_names(&snap), vec!["第二句", "第三句"]);
            assert_eq!(current_item(&snap, "第二句").color, plain);

            // 4) 过渡中途暂停：已起步的过渡要按原 total_ms 走完（不把半截淡入淡出掐断）。
            let mut motion = LyricsMotion::default();
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                transition_style(),
                &mut motion,
                base,
                MotionTier::Full,
            );
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                transition_style(),
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Full,
            );
            assert!(motion.animating());
            let paused_mid = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                false,
                transition_style(),
                &mut motion,
                base + Duration::from_millis(190),
                MotionTier::Full,
            );
            assert!(motion.animating(), "过渡中途暂停：过渡仍要继续");
            let (_, o1a) = tl.leave_state(150.0, false);
            let (_, o2a) = tl.leave_state(150.0, true);
            let (_, n1a) = tl.enter_state(150.0, false);
            let (_, n2a) = tl.enter_state(150.0, true);
            assert_eq!(
                text_names(&paused_mid),
                vec!["第一句", "第二句", "第三句", "第二句"],
                "暂停中过渡帧仍是旧 L1 / 旧 L2 / 新 L2 / 新 L1 四行"
            );
            assert_eq!(paused_mid.texts[0].color, alpha_scaled(plain, o1a));
            assert_eq!(paused_mid.texts[1].color, alpha_scaled(next_ink, o2a));
            assert_eq!(paused_mid.texts[2].color, alpha_scaled(next_ink, n2a));
            assert_eq!(paused_mid.texts[3].color, alpha_scaled(plain, n1a));
            let done = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                false,
                transition_style(),
                &mut motion,
                base + Duration::from_micros(40_000 + 408_500),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "暂停中也要把已起步的过渡走完并收敛");
            assert_eq!(text_names(&done), vec!["第二句", "第三句"]);
        }

        #[test]
        fn v26_spring_vertical_shifts_columns_left_to_right() {
            // 竖排（Left，rotation +90）：竖排歌词是直立的屏幕坐标项（`vertical=true`，见
            // `gpu.rs::goes_to_rotated_layer`），不参与整幅旋转；位移必须走屏幕 x 轴。
            // 左任务栏离场方向 = 屏幕 +x：旧列向右离场，新列自左侧（−x）滑回，屏幕 y 不动。
            let bundle = bundle_with(
                "track-6-vertical",
                vec![
                    line(0, 2000, "第一句", None),
                    line(2000, 4000, "第二句", None),
                    line(4000, 6000, "第三句", None),
                ],
            );
            let style = transition_style();
            let layout = layout_for(TaskbarEdge::Left);
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            assert_ne!(cur.x, next.x, "前提：竖排两行各占一列");
            let ink = ink_dark();
            let plain = rgba(ink.plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let tl = handoff_ref();
            let edge = TaskbarEdge::Left;
            let first = render_at(
                TaskbarEdge::Left,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&first), vec!["第", "一", "句", "第", "二", "句"]);
            assert_eq!(first.texts[0].rect.x, cur.x, "竖排当前行第一格在 cur 列");
            assert_eq!(first.texts[0].rect.y, cur.y);
            assert_eq!(first.texts[3].rect.x, next.x, "竖排下一行第一格在 next 列");
            assert_eq!(first.texts[3].rect.y, next.y);
            assert_eq!(first.texts[0].color, plain);
            assert_eq!(first.texts[3].color, next_ink);
            let steady_vertices = first.vertices.len();

            // 换句帧（+40ms）：过渡从这一帧起步（elapsed=0，只画旧两列，未位移）。
            let start_at = base + Duration::from_millis(40);
            let start = render_at(
                TaskbarEdge::Left,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at,
                MotionTier::Full,
            );
            assert!(motion.animating(), "竖排换句同样要启动过渡");
            assert_eq!(
                text_names(&start),
                vec!["第", "一", "句", "第", "二", "句"],
                "elapsed=0：只画离场旧两列（新列不画）"
            );
            assert_eq!(start.texts[0].rect.x, cur.x);
            assert_eq!(start.texts[3].rect.x, next.x);
            assert_eq!(start.texts[0].rect.y, cur.y);
            assert_eq!(start.texts[3].rect.y, next.y);

            // elapsed=40ms：新列仍需等 enter_delay=102ms；旧 L1 沿屏幕 +x 真实离场 1.945px
            // （槽位 +2px、亚像素 -0.055px），旧 L2 错峰后只走了 4ms 弹簧（真实 +0.0376px，槽位 0、亚像素 +0.0376px）；
            // 屏幕 y 不动。
            let early = render_at(
                TaskbarEdge::Left,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(40),
                MotionTier::Full,
            );
            let (o1s40, o1a40) = tl.leave_state(40.0, false);
            let (o2s40, o2a40) = tl.leave_state(40.0, true);
            assert!(
                (o1a40 - 0.5198).abs() < 1e-3,
                "elapsed=40 旧 L1 alpha≈0.5198（实际 {o1a40}）"
            );
            assert!(
                (o2a40 - 0.9883).abs() < 1e-3,
                "elapsed=40 旧 L2 alpha≈0.9883（实际 {o2a40}）"
            );
            assert_eq!(tl.enter_state(40.0, false).1, 0.0, "elapsed=40 新列还没开始入场");
            assert_eq!(
                text_names(&early),
                vec!["第", "一", "句", "第", "二", "句"],
                "新列 alpha 0 不画"
            );
            let slot_o1 = ref_slot(edge, o1s40);
            let sub_o1 = ref_sub(edge, o1s40);
            let slot_o2 = ref_slot(edge, o2s40);
            let sub_o2 = ref_sub(edge, o2s40);
            assert_eq!(slot_o1, (2, 0), "前提：旧 L1 槽位向右 2px");
            assert_eq!(slot_o2, (0, 0), "前提：旧 L2 仍 0px 槽位");
            for (i, item) in early.texts[0..3].iter().enumerate() {
                assert_eq!(
                    item.rect.x,
                    first.texts[i].rect.x + slot_o1.0,
                    "旧 L1 第 {i} 格向右 2px"
                );
                assert_eq!(item.rect.y, first.texts[i].rect.y, "旧 L1 第 {i} 格屏幕 y 不动");
                assert!(
                    (item.subpixel_offset.0 - sub_o1.0).abs() < 1e-4 && (sub_o1.0 - (-0.0550)).abs() < 1e-3,
                    "旧 L1 第 {i} 格亚像素 -0.055px（真实 +1.945px）；实际 {:?}",
                    item.subpixel_offset
                );
                assert_eq!(item.color, alpha_scaled(plain, o1a40));
                assert!(item.vertical, "竖排每格仍是直立竖排项");
            }
            for (i, item) in early.texts[3..6].iter().enumerate() {
                assert_eq!(
                    item.rect.x,
                    first.texts[3 + i].rect.x + slot_o2.0,
                    "旧 L2 第 {i} 格错峰后仍在原槽位（+0.0376px 亚像素）"
                );
                assert_eq!(item.rect.y, first.texts[3 + i].rect.y, "旧 L2 第 {i} 格屏幕 y 不动");
                assert!(
                    (item.subpixel_offset.0 - sub_o2.0).abs() < 1e-4 && (sub_o2.0 - 0.0376).abs() < 1e-3,
                    "旧 L2 第 {i} 格亚像素 +0.0376px；实际 {:?}",
                    item.subpixel_offset
                );
                assert_eq!(item.color, alpha_scaled(next_ink, o2a40));
            }
            assert_eq!(early.vertices.len(), steady_vertices, "竖排过渡帧无额外图元顶点增量");

            // elapsed=150ms：旧 L1 / 旧 L2 / 新 L2 / 新 L1 四列同屏，各按错峰相位沿屏幕 x 运动、屏幕 y 不动。
            let mid_at = start_at + Duration::from_millis(150);
            let mid = render_at(
                TaskbarEdge::Left,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                mid_at,
                MotionTier::Full,
            );
            let (o1s, o1a) = tl.leave_state(150.0, false);
            let (o2s, o2a) = tl.leave_state(150.0, true);
            let (n1s, n1a) = tl.enter_state(150.0, false);
            let (n2s, n2a) = tl.enter_state(150.0, true);
            assert_eq!(
                text_names(&mid),
                vec!["第", "一", "句", "第", "二", "句", "第", "三", "句", "第", "二", "句"],
                "旧 L1 → 旧 L2 → 新 L2 → 新 L1"
            );
            let old_l1 = &mid.texts[0..3];
            let old_l2 = &mid.texts[3..6];
            let new_l2 = &mid.texts[6..9];
            let new_l1 = &mid.texts[9..12];
            let slot_o1 = ref_slot(edge, o1s);
            let slot_o2 = ref_slot(edge, o2s);
            let slot_n1 = ref_slot(edge, n1s);
            let slot_n2 = ref_slot(edge, n2s);
            assert_eq!(slot_o1, (6, 0), "旧 L1 槽位向右 6px（真实 5.590px）");
            assert_eq!(slot_o2, (5, 0), "旧 L2 槽位向右 5px（真实 5.060px，错峰落后于 L1）");
            assert_eq!(
                slot_n1,
                (-7, 0),
                "新 L1 稳态左侧 7px（真实 7.117px，仍 ≤ 0 未越过目标列）"
            );
            assert_eq!(slot_n2, (-11, 0), "新 L2 错峰后在稳态左侧 11px（真实 11.419px）");
            let sub_o1 = ref_sub(edge, o1s);
            let sub_o2 = ref_sub(edge, o2s);
            let sub_n1 = ref_sub(edge, n1s);
            let sub_n2 = ref_sub(edge, n2s);
            for (i, item) in old_l1.iter().enumerate() {
                assert_eq!(
                    item.rect.x,
                    first.texts[i].rect.x + slot_o1.0,
                    "旧 L1 第 {i} 格向右 6px"
                );
                assert_eq!(item.rect.y, first.texts[i].rect.y, "旧 L1 第 {i} 格屏幕 y 不动");
                assert!(
                    (item.subpixel_offset.0 - sub_o1.0).abs() < 1e-4 && (sub_o1.0 - (-0.4098)).abs() < 1e-3,
                    "旧 L1 第 {i} 格亚像素 -0.410px（真实 +5.590px）"
                );
                assert_eq!(item.color, alpha_scaled(plain, o1a));
                assert_eq!(item.font_px, cur_px());
                assert!(item.vertical, "竖排每格仍是直立竖排项");
            }
            for (i, item) in old_l2.iter().enumerate() {
                assert_eq!(
                    item.rect.x,
                    first.texts[3 + i].rect.x + slot_o2.0,
                    "旧 L2 第 {i} 格向右 5px（真实 +5.060px）"
                );
                assert_eq!(item.rect.y, first.texts[3 + i].rect.y, "旧 L2 第 {i} 格屏幕 y 不动");
                assert!(
                    (item.subpixel_offset.0 - sub_o2.0).abs() < 1e-4 && (sub_o2.0 - 0.0601).abs() < 1e-3,
                    "旧 L2 第 {i} 格亚像素 +0.060px"
                );
                assert_eq!(item.color, alpha_scaled(next_ink, o2a));
            }
            for (i, item) in new_l2.iter().enumerate() {
                assert_eq!(
                    item.rect.x,
                    first.texts[3 + i].rect.x + slot_n2.0,
                    "新 L2 第 {i} 格在稳态左侧 11px 槽位"
                );
                assert_eq!(item.rect.y, first.texts[3 + i].rect.y, "新 L2 第 {i} 格屏幕 y 不动");
                assert!((item.subpixel_offset.0 - sub_n2.0).abs() < 1e-4, "新 L2 亚像素补齐");
                assert_eq!(item.color, alpha_scaled(next_ink, n2a));
            }
            for (i, item) in new_l1.iter().enumerate() {
                assert_eq!(
                    item.rect.x,
                    first.texts[i].rect.x + slot_n1.0,
                    "新 L1 第 {i} 格在稳态左侧 7px 槽位（真实 -7.117px）"
                );
                assert_eq!(item.rect.y, first.texts[i].rect.y, "新 L1 第 {i} 格屏幕 y 不动");
                assert!(
                    (item.subpixel_offset.0 - sub_n1.0).abs() < 1e-4 && (sub_n1.0 - (-0.1175)).abs() < 1e-3,
                    "新 L1 亚像素 -0.118px（真实 -7.117px）"
                );
                assert_eq!(item.color, alpha_scaled(plain, n1a));
                assert_eq!(item.font_px, cur_px());
            }
            assert!(new_l1[1].rect.y > new_l1[0].rect.y, "新 L1 各格沿列向下排");
            assert_eq!(mid.vertices.len(), steady_vertices, "竖排重叠帧无额外图元顶点增量");

            // elapsed=250ms：旧列已过 alpha 弹簧收敛时刻不再画；只剩新两列临界阻尼单调收近目标列
            // （shift 仍为负 → 仍在目标列左侧 1px / 2px，无过冲、不回弹）。
            let late_at = start_at + Duration::from_millis(250);
            let late = render_at(
                TaskbarEdge::Left,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                late_at,
                MotionTier::Full,
            );
            assert_eq!(tl.leave_state(250.0, false).1, 0.0, "elapsed=250 旧 L1 已退场");
            assert_eq!(tl.leave_state(250.0, true).1, 0.0, "elapsed=250 旧 L2 已退场");
            let (n1s250, n1a250) = tl.enter_state(250.0, false);
            let (n2s250, n2a250) = tl.enter_state(250.0, true);
            assert!(
                n1s250 < 0.0 && n2s250 < 0.0,
                "临界阻尼：新列 shift 仍为负（{n1s250} / {n2s250}），不越过目标列"
            );
            let slot_n1 = ref_slot(edge, n1s250);
            let slot_n2 = ref_slot(edge, n2s250);
            assert_eq!(slot_n1, (-1, 0), "前提：新 L1 -0.859 Epx → 仍在目标列左侧 1px");
            assert_eq!(slot_n2, (-2, 0), "前提：新 L2 错峰后 -1.966 Epx → 仍在目标列左侧 2px");
            assert_eq!(
                text_names(&late),
                vec!["第", "三", "句", "第", "二", "句"],
                "只剩新 L2 + 新 L1"
            );
            for (i, item) in late.texts[0..3].iter().enumerate() {
                assert_eq!(
                    item.rect.x,
                    first.texts[3 + i].rect.x + slot_n2.0,
                    "新 L2 第 {i} 格仍在目标列左侧 2px 槽位（亚像素 +0.035px）"
                );
                assert_eq!(item.rect.y, first.texts[3 + i].rect.y, "新 L2 第 {i} 格屏幕 y 不动");
                assert!(
                    (item.subpixel_offset.0 - ref_sub(edge, n2s250).0).abs() < 1e-4
                        && (item.subpixel_offset.0 - 0.0345).abs() < 1e-3,
                    "新 L2 亚像素 +0.035px（真实 -1.966 Epx）"
                );
                assert_eq!(item.color, alpha_scaled(next_ink, n2a250));
            }
            for (i, item) in late.texts[3..6].iter().enumerate() {
                assert_eq!(
                    item.rect.x,
                    first.texts[i].rect.x + slot_n1.0,
                    "新 L1 第 {i} 格仍在目标列左侧 1px（无过冲）"
                );
                assert_eq!(item.rect.y, first.texts[i].rect.y, "新 L1 第 {i} 格屏幕 y 不动");
                assert!(
                    (item.subpixel_offset.0 - ref_sub(edge, n1s250).0).abs() < 1e-4
                        && (item.subpixel_offset.0 - 0.1406).abs() < 1e-3,
                    "新 L1 亚像素 +0.141px（真实 -0.859px）"
                );
                assert_eq!(item.color, alpha_scaled(plain, n1a250));
            }

            // 结算（total+0.5ms）：恢复正常竖排绘制，当前行落在 cur 列、下一行落在 next 列，精确回槽。
            let done = render_at(
                TaskbarEdge::Left,
                &bundle,
                2500,
                true,
                style,
                &mut motion,
                start_at + Duration::from_micros(408_500),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "竖排换句过渡 408ms（total）后收敛");
            assert_eq!(text_names(&done), vec!["第", "二", "句", "第", "三", "句"]);
            assert_eq!(done.texts[0].rect.x, cur.x, "结算后当前行回到 cur 列");
            assert_eq!(done.texts[3].rect.x, next.x, "结算后下一行回到 next 列");
            assert_eq!(done.texts[0].rect.y, cur.y, "当前行回到原槽 y");
            assert_eq!(done.texts[3].rect.y, next.y, "下一行回到原槽 y");
            assert_eq!(done.texts[0].color, plain);
            assert_eq!(done.texts[3].color, next_ink);
        }

        /// 整列位移方向表（v2.6.0 弹簧 + 错峰）：四种任务栏边下，旧行/新行必须沿**最终屏幕坐标**的正确方向运动。
        /// 横排（Bottom/Top）：屏幕 y，旧行沿 -y 离场、新行自下方 +y 上移；
        /// 竖排左（Left）：屏幕 x，旧行沿 +x 离场、新行自左方 -x 右移；
        /// 竖排右（Right）：屏幕 x，旧行沿 -x 离场、新行自右方 +x 左移。
        #[test]
        fn p3_transition_direction_table_matches_taskbar_edge() {
            let bundle = bundle_with(
                "track-p3-dir",
                vec![
                    line(0, 2000, "第一句", None),
                    line(2000, 4000, "第二句", None),
                    line(4000, 6000, "第三句", None),
                ],
            );
            let style = transition_style();
            let base = Instant::now();
            let tl = handoff_ref();
            for edge in [
                TaskbarEdge::Bottom,
                TaskbarEdge::Top,
                TaskbarEdge::Right,
                TaskbarEdge::Left,
            ] {
                let vertical = matches!(edge, TaskbarEdge::Left | TaskbarEdge::Right);
                // 旧行在屏幕上的离场方向（每 +1 Epx 位移）；新行自反侧（相反方向）滑入。
                let want_old: (i32, i32) = match edge {
                    TaskbarEdge::Bottom | TaskbarEdge::Top => (0, -1),
                    TaskbarEdge::Right => (-1, 0),
                    TaskbarEdge::Left => (1, 0),
                };
                assert_eq!(
                    (ref_exit_dir(edge).0 as i32, ref_exit_dir(edge).1 as i32),
                    want_old,
                    "{edge:?}: 方向表"
                );
                let layout = layout_for(edge);
                let cur = layout.lyrics_cur;
                let next = layout.lyrics_next;
                let mut motion = LyricsMotion::default();
                let steady = render_at(edge, &bundle, 1000, true, style, &mut motion, base, MotionTier::Full);
                assert_eq!(
                    text_names(&steady),
                    if vertical {
                        vec!["第", "一", "句", "第", "二", "句"]
                    } else {
                        vec!["第一句", "第二句"]
                    },
                    "{edge:?}: 稳态两行"
                );
                let start_at = base + Duration::from_millis(40);
                let _ = render_at(
                    edge,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    start_at,
                    MotionTier::Full,
                );
                assert!(motion.animating(), "{edge:?}: 换行必须启动过渡");

                // t=0：旧行仍在槽位（alpha=1），新行尚未入场。
                let t0 = render_at(
                    edge,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    start_at,
                    MotionTier::Full,
                );
                assert_eq!(
                    t0.vertices.len(),
                    steady.vertices.len(),
                    "{edge:?}: 过渡帧顶点数与同文本稳态一致（无额外图元增量）"
                );
                assert_eq!(
                    t0.texts.len(),
                    steady.texts.len(),
                    "{edge:?}: elapsed=0 只有旧两行 / 旧两列"
                );

                // t=40ms：旧行沿离场方向错峰移动（L1 1.945 Epx → 2px 槽位；L2 仅 0.0376 Epx → 0px 槽位 + 亚像素）；
                // 新行延迟（enter_delay=102ms）未到，不绘制。
                let early = render_at(
                    edge,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    start_at + Duration::from_millis(40),
                    MotionTier::Full,
                );
                let (o1s40, o1a40) = tl.leave_state(40.0, false);
                let (o2s40, o2a40) = tl.leave_state(40.0, true);
                assert!(
                    (o1a40 - 0.5198).abs() < 1e-3,
                    "t=40ms 旧 L1 alpha≈0.5198（实际 {o1a40}）"
                );
                assert!(
                    (o2a40 - 0.9883).abs() < 1e-3,
                    "t=40ms 旧 L2 alpha≈0.9883（实际 {o2a40}）"
                );
                assert_eq!(tl.enter_state(40.0, false).1, 0.0, "t=40ms 新行延迟未到，不绘制");
                assert_eq!(
                    early.texts.len(),
                    steady.texts.len(),
                    "{edge:?}: t=40 只有旧两行 / 旧两列"
                );
                // 稳态每项属于 L1 还是 L2：横排 texts[1] 是 L2；竖排每行 3 格，texts[3..] 是 L2。
                let is_secondary = |i: usize| if vertical { i >= 3 } else { i == 1 };
                for (i, (got, base_item)) in early.texts.iter().zip(steady.texts.iter()).enumerate() {
                    let secondary = is_secondary(i);
                    let (shift, alpha) = if secondary { (o2s40, o2a40) } else { (o1s40, o1a40) };
                    let slot = ref_slot(edge, shift);
                    let sub = ref_sub(edge, shift);
                    assert_eq!(
                        (got.rect.x, got.rect.y),
                        (base_item.rect.x + slot.0, base_item.rect.y + slot.1),
                        "{edge:?}: t=40 旧行第 {i} 项沿 {want_old:?} 错峰槽位移动"
                    );
                    assert!(
                        (got.subpixel_offset.0 - sub.0).abs() < 1e-4 && (got.subpixel_offset.1 - sub.1).abs() < 1e-4,
                        "{edge:?}: t=40 第 {i} 项亚像素与弹簧位移一致（实际 {:?}，期望 {sub:?}）",
                        got.subpixel_offset
                    );
                    assert_eq!(
                        got.color,
                        alpha_scaled(base_item.color, alpha),
                        "{edge:?}: t=40 第 {i} 项 alpha 与自己的错峰相位一致"
                    );
                }

                // t=150ms：四行同屏。旧 L1/L2 沿 want_old 移出（真实 5.590 / 5.060 Epx → 6px / 5px 槽位）；
                // 新 L1 自反侧滑到 −7.117 Epx（反侧 7px 槽位）、新 L2 错峰后仍在 −11.419 Epx（反侧 11px 槽位）；
                // 临界阻尼下新行 shift 始终 ≤ 0，绝不变正越过目标槽。
                let mid = render_at(
                    edge,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    start_at + Duration::from_millis(150),
                    MotionTier::Full,
                );
                let (o1s, o1a) = tl.leave_state(150.0, false);
                let (o2s, o2a) = tl.leave_state(150.0, true);
                let (n1s, n1a) = tl.enter_state(150.0, false);
                let (n2s, n2a) = tl.enter_state(150.0, true);
                let mid_items: Vec<(usize, usize, f32, f32)> = if vertical {
                    assert_eq!(mid.texts.len(), 12, "{edge:?}: 旧 L1 / 旧 L2 / 新 L2 / 新 L1");
                    (0..3usize)
                        .flat_map(|i| {
                            [
                                (i, i, o1s, o1a),
                                (3 + i, 3 + i, o2s, o2a),
                                (6 + i, 3 + i, n2s, n2a),
                                (9 + i, i, n1s, n1a),
                            ]
                        })
                        .collect()
                } else {
                    assert_eq!(
                        text_names(&mid),
                        vec!["第一句", "第二句", "第三句", "第二句"],
                        "{edge:?}: 旧 L1 / 旧 L2 / 新 L2 / 新 L1"
                    );
                    vec![(0, 0, o1s, o1a), (1, 1, o2s, o2a), (2, 1, n2s, n2a), (3, 0, n1s, n1a)]
                };
                for (mid_i, steady_i, shift, alpha) in mid_items {
                    let base_rect = steady.texts[steady_i].rect;
                    let got = mid.texts[mid_i].rect;
                    let slot = ref_slot(edge, shift);
                    let sub = ref_sub(edge, shift);
                    assert_eq!(
                        (got.x, got.y),
                        (base_rect.x + slot.0, base_rect.y + slot.1),
                        "{edge:?}: mid[{mid_i}] 相对稳态[{steady_i}] 的屏幕槽位位移应为 ({},{})（shift={shift}）",
                        slot.0,
                        slot.1
                    );
                    assert!(
                        (mid.texts[mid_i].subpixel_offset.0 - sub.0).abs() < 1e-4
                            && (mid.texts[mid_i].subpixel_offset.1 - sub.1).abs() < 1e-4,
                        "{edge:?}: mid[{mid_i}] 亚像素与 shift={shift} 一致（实际 {:?}，期望 {sub:?}）",
                        mid.texts[mid_i].subpixel_offset
                    );
                    assert_eq!(
                        mid.texts[mid_i].color,
                        alpha_scaled(steady.texts[steady_i].color, alpha),
                        "{edge:?}: mid[{mid_i}] alpha 与自己的相位一致"
                    );
                }
                // 方向语义显式断言：旧行沿 want_old 移出；新行起点恰在旧行离场方向的反侧。
                assert!(
                    n1s < 0.0 && n2s < 0.0,
                    "{edge:?}: 临界阻尼下新行 shift 始终 ≤ 0（无过冲）"
                );
                assert_eq!(
                    ref_slot(edge, o1s),
                    (want_old.0 * 6, want_old.1 * 6),
                    "{edge:?}: 旧 L1 沿离场方向 6px 槽位（真实 5.590 Epx）"
                );
                assert_eq!(
                    ref_slot(edge, o2s),
                    (want_old.0 * 5, want_old.1 * 5),
                    "{edge:?}: 旧 L2 沿离场方向 5px 槽位（真实 5.060 Epx，错峰落后于 L1）"
                );
                assert_eq!(
                    ref_slot(edge, n1s),
                    (-want_old.0 * 7, -want_old.1 * 7),
                    "{edge:?}: 新 L1 自反侧 7px 槽位（真实 -7.117 Epx，仍在反侧）"
                );
                assert_eq!(
                    ref_slot(edge, n2s),
                    (-want_old.0 * 11, -want_old.1 * 11),
                    "{edge:?}: 新 L2 错峰后自反侧 11px 槽位（真实 -11.419 Epx）"
                );
                assert_eq!(
                    (-want_old.0 * 7, -want_old.1 * 7),
                    match edge {
                        TaskbarEdge::Bottom | TaskbarEdge::Top => (0, 7),
                        TaskbarEdge::Right => (7, 0),
                        TaskbarEdge::Left => (-7, 0),
                    },
                    "{edge:?}: 新行来自反侧（横排下方 / 左屏左方 / 右屏右方）"
                );
                assert_eq!(
                    mid.vertices.len(),
                    steady.vertices.len(),
                    "{edge:?}: 过渡帧无额外图元矩形增量（顶点 {} vs 稳态 {}）",
                    mid.vertices.len(),
                    steady.vertices.len()
                );

                // t=250ms：旧行已过 alpha 弹簧收敛时刻（L1 194.4ms / L2 230.4ms）不再绘制；
                // 只剩新两行仍在目标槽入场侧单调收近（shift 仍为负：-0.859 / -1.966 Epx → 反侧 1px / 2px 槽位）。
                let late = render_at(
                    edge,
                    &bundle,
                    2100,
                    true,
                    style,
                    &mut motion,
                    start_at + Duration::from_millis(250),
                    MotionTier::Full,
                );
                let (ln1s, ln1a) = tl.enter_state(250.0, false);
                let (ln2s, ln2a) = tl.enter_state(250.0, true);
                assert_eq!(
                    tl.leave_state(250.0, false).1,
                    0.0,
                    "{edge:?}: elapsed=250 旧 L1 已退场"
                );
                assert_eq!(tl.leave_state(250.0, true).1, 0.0, "{edge:?}: elapsed=250 旧 L2 已退场");
                assert!(
                    ln1s < 0.0 && ln2s < 0.0,
                    "{edge:?}: 临界阻尼：新行 shift 仍 ≤ 0（{ln1s} / {ln2s}），不越过目标槽（无过冲 / 不回弹）"
                );
                assert_eq!(
                    ref_slot(edge, ln1s),
                    (-want_old.0, -want_old.1),
                    "{edge:?}: 新 L1 仍在目标槽入场侧 1px（-0.859 Epx → 反侧 1px）"
                );
                assert_eq!(
                    ref_slot(edge, ln2s),
                    (-want_old.0 * 2, -want_old.1 * 2),
                    "{edge:?}: 新 L2 错峰后仍在入场侧 2px（-1.966 Epx → 反侧 2px）"
                );
                let late_items: Vec<(usize, usize, f32, f32)> = if vertical {
                    assert_eq!(late.texts.len(), 6, "{edge:?}: 旧行不再绘制，只剩新两列");
                    (0..3usize)
                        .flat_map(|i| [(i, 3 + i, ln2s, ln2a), (3 + i, i, ln1s, ln1a)])
                        .collect()
                } else {
                    assert_eq!(
                        text_names(&late),
                        vec!["第三句", "第二句"],
                        "{edge:?}: 旧行不再绘制，只剩新两行"
                    );
                    vec![(0, 1, ln2s, ln2a), (1, 0, ln1s, ln1a)]
                };
                for (late_i, steady_i, shift, alpha) in late_items {
                    let base_rect = steady.texts[steady_i].rect;
                    let got = late.texts[late_i].rect;
                    let slot = ref_slot(edge, shift);
                    assert_eq!(
                        (got.x, got.y),
                        (base_rect.x + slot.0, base_rect.y + slot.1),
                        "{edge:?}: late[{late_i}] 仍在目标槽入场侧（shift={shift}）"
                    );
                    assert_eq!(
                        late.texts[late_i].color,
                        alpha_scaled(steady.texts[steady_i].color, alpha),
                        "{edge:?}: late[{late_i}] alpha"
                    );
                }

                // 端点：total_ms+0.5ms 收敛；与同文本、同样式、无过渡的纯稳态帧逐项一致。
                let done_at = start_at + Duration::from_micros(408_500);
                let done = render_at(edge, &bundle, 2500, true, style, &mut motion, done_at, MotionTier::Full);
                assert!(!motion.animating(), "{edge:?}: total_ms 后收敛");
                let mut fresh = LyricsMotion::default();
                let reference = render_at(edge, &bundle, 2500, true, style, &mut fresh, done_at, MotionTier::Full);
                assert_eq!(text_names(&done), text_names(&reference), "{edge:?}: 稳态文本一致");
                for (i, (got, want)) in done.texts.iter().zip(reference.texts.iter()).enumerate() {
                    assert_eq!(
                        rect_tuple(got.rect),
                        rect_tuple(want.rect),
                        "{edge:?}: 稳态第 {i} 格精确回到槽位"
                    );
                    assert_eq!(got.color, want.color, "{edge:?}: 稳态第 {i} 格颜色一致");
                    assert_eq!(
                        got.subpixel_offset, want.subpixel_offset,
                        "{edge:?}: 稳态第 {i} 格无残余亚像素"
                    );
                }
                // 稳态槽位方向：竖排左任务栏下一行在左、右侧任务栏下一行在右；与 x 方向位移一致。
                if matches!(edge, TaskbarEdge::Left) {
                    assert!(next.x < cur.x, "{edge:?}: Left 前提 next.x < cur.x");
                } else if matches!(edge, TaskbarEdge::Right) {
                    assert!(next.x > cur.x, "{edge:?}: Right 前提 next.x > cur.x");
                }
            }
        }

        /// P3 Reduced 动效：100ms 线性纯 alpha 交叉淡入淡出 —— 无额外图元（Scene 顶点数与稳态一致）、
        /// 无位移（新旧行 y 均等于稳态槽），且 100ms 后收敛。
        #[test]
        fn p3_reduced_motion_is_pure_alpha_without_shift() {
            let bundle = bundle_with(
                "track-p3-reduced",
                vec![
                    line(0, 2000, "第一句", None),
                    line(2000, 4000, "第二句", None),
                    line(4000, 6000, "第三句", None),
                ],
            );
            let style = transition_style();
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let steady = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Reduced,
            );
            let steady_vertices = steady.vertices.len();
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Reduced,
            );
            assert!(motion.animating(), "Reduced：换行应启动 100ms 纯 alpha 过渡");
            // elapsed=40ms：旧行线性 alpha 0.6、新行线性 alpha 0.4（无入场延迟、无滑入）。
            let mid = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(80),
                MotionTier::Reduced,
            );
            assert_eq!(
                text_names(&mid),
                vec!["第一句", "第二句", "第三句", "第二句"],
                "Reduced 两槽原位交叉淡入淡出"
            );
            let plain = rgba(ink_dark().plain);
            assert_eq!(
                mid.texts[0].color,
                alpha_scaled(plain, 0.6),
                "Reduced 线性纯 alpha 离场"
            );
            assert_eq!(
                mid.texts[3].color,
                alpha_scaled(plain, 0.4),
                "Reduced 线性纯 alpha 入场"
            );
            let cur = layout_for(TaskbarEdge::Bottom).lyrics_cur;
            assert_eq!(mid.texts[0].rect.y, cur.y, "Reduced 无位移（旧行）");
            assert_eq!(mid.texts[3].rect.y, cur.y, "Reduced 无位移（新行）");
            assert_eq!(
                mid.vertices.len(),
                steady_vertices,
                "Reduced 不得出现额外图元：顶点数必须与稳态一致（{} vs {}）",
                mid.vertices.len(),
                steady_vertices
            );
            let done = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(180),
                MotionTier::Reduced,
            );
            assert!(!motion.animating(), "Reduced 100ms 后必须收敛");
            assert_eq!(text_names(&done), vec!["第二句", "第三句"]);
        }

        #[test]
        fn batch6_line_transition_suspends_karaoke_smoothing_and_freezes_old_progress() {
            let bundle = bundle_with(
                "track-6-karaoke-transition",
                vec![
                    ten_word_line(0, "一二三四五六七八九十"),
                    ten_word_line(10000, "甲乙丙丁戊己庚辛壬癸"),
                    line(20000, 23000, "第三句", None),
                ],
            );
            let style = transition_style();
            let ink = ink_dark();
            let rest = rgba(ink.rest);
            let lit = rgba(ink.lit);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let tl = handoff_ref();
            let first = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1500,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            let first_cur = current_item(&first, "一二三四五六七八九十");
            assert_eq!(first_cur.lit_fraction, Some(0.15), "首帧擦亮直接 snap 到本行进度");
            assert_eq!(first_cur.color, rest);
            assert_eq!(first_cur.lit_color, lit);
            assert_eq!(first_cur.weight_value(), 700);

            // 换行（+50ms 启动）：弹簧 + 错峰时间线下采样两个时刻——
            // ① elapsed=40ms（< enter_delay=102ms）：新行还没入场（不画），旧行冻结进度 0.15 不推进；
            //    旧 L1 / 旧 L2 各自按错峰相位（L2 只走了 4ms 弹簧）淡出。
            let start_at = base + Duration::from_millis(50);
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                10100,
                true,
                style,
                &mut motion,
                start_at,
                MotionTier::Full,
            );
            let early = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                10100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(40),
                MotionTier::Full,
            );
            let (_, o1a40) = tl.leave_state(40.0, false);
            let (_, o2a40) = tl.leave_state(40.0, true);
            assert_eq!(
                text_names(&early),
                vec!["一二三四五六七八九十", "甲乙丙丁戊己庚辛壬癸"],
                "elapsed=40ms < enter_delay：新行 alpha == 0 不画"
            );
            assert_eq!(
                early.texts[0].lit_fraction,
                Some(0.15),
                "旧行冻结换行前最后一帧的擦亮进度"
            );
            assert_eq!(
                early.texts[0].color,
                alpha_scaled(rest, o1a40),
                "旧行未唱底随 alpha 弹簧淡出"
            );
            assert_eq!(early.texts[0].lit_color, alpha_scaled(lit, o1a40), "旧行已唱层同步淡出");
            assert_eq!(
                early.texts[1].color,
                alpha_scaled(next_ink, o2a40),
                "旧 L2 错峰后按自己的 alpha 淡出"
            );
            assert!(o2a40 > o1a40, "前提：L2 错峰使旧 L2 alpha 高于旧 L1");

            // ② elapsed=150ms：旧 L1 / 旧 L2 / 新 L2（第三句）/ 新 L1（甲乙…）四行同屏；
            //    旧行保留冻结进度 0.15、新行用原始目标 0.01（不叠加平滑）；四行 alpha 全为中间值。
            let mid = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                10100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(150),
                MotionTier::Full,
            );
            let (_, o1a) = tl.leave_state(150.0, false);
            let (_, o2a) = tl.leave_state(150.0, true);
            let (_, n1a) = tl.enter_state(150.0, false);
            let (_, n2a) = tl.enter_state(150.0, true);
            assert!((o1a - 0.0165).abs() < 1e-3, "elapsed=150ms 旧 L1 alpha≈0.0165（{o1a}）");
            assert!((n1a - 0.5773).abs() < 1e-3, "elapsed=150ms 新 L1 alpha≈0.5773（{n1a}）");
            assert_eq!(
                text_names(&mid),
                vec![
                    "一二三四五六七八九十",
                    "甲乙丙丁戊己庚辛壬癸",
                    "第三句",
                    "甲乙丙丁戊己庚辛壬癸"
                ],
                "旧 L1 / 旧 L2 / 新 L2 / 新 L1"
            );
            let old = &mid.texts[0];
            assert_eq!(old.lit_fraction, Some(0.15), "旧行冻结换行前最后一帧的擦亮进度");
            assert_eq!(old.color, alpha_scaled(rest, o1a), "旧行未唱底随 alpha 弹簧淡出");
            assert_eq!(old.lit_color, alpha_scaled(lit, o1a), "旧行已唱层同步淡出");
            let new = &mid.texts[3];
            assert_eq!(
                new.lit_fraction,
                Some(0.01),
                "新行直接取本帧原始擦亮目标（0.01），不做平滑"
            );
            assert_eq!(new.color, alpha_scaled(rest, n1a), "新行未唱底随 alpha 弹簧淡入");
            assert_eq!(new.lit_color, alpha_scaled(lit, n1a), "新行已唱层随 alpha 弹簧淡入");
            assert_eq!(mid.texts[1].color, alpha_scaled(next_ink, o2a));
            assert_eq!(mid.texts[2].color, alpha_scaled(next_ink, n2a));

            // 过渡期间擦亮平滑被暂停：再过 100ms（elapsed=250ms，新旧旧行均已过 alpha 弹簧收敛时刻），
            // 新行仍是 0.01 不推进（旧行此刻已 alpha=0，不再绘制）。
            let mid2 = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                10100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_millis(250),
                MotionTier::Full,
            );
            assert_eq!(
                tl.leave_state(250.0, false).1,
                0.0,
                "前提：elapsed=250ms 旧 L1 alpha == 0"
            );
            assert_eq!(
                tl.leave_state(250.0, true).1,
                0.0,
                "前提：elapsed=250ms 旧 L2 alpha == 0"
            );
            let (_, n1a250) = tl.enter_state(250.0, false);
            assert_eq!(
                text_names(&mid2),
                vec!["第三句", "甲乙丙丁戊己庚辛壬癸"],
                "elapsed=250ms：旧行已离场，只剩新 L2 / 新 L1"
            );
            assert_eq!(mid2.texts[1].lit_fraction, Some(0.01), "过渡中新行进度不推进");
            assert_eq!(mid2.texts[1].color, alpha_scaled(rest, n1a250));

            // 结算（total+0.5ms）：恢复正常擦亮路径（新行已 snap 到 0.01）。
            let done = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                10100,
                true,
                style,
                &mut motion,
                start_at + Duration::from_micros(408_500),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "过渡走完必须收敛");
            assert_eq!(text_names(&done), vec!["甲乙丙丁戊己庚辛壬癸", "第三句"]);
            let settled = current_item(&done, "甲乙丙丁戊己庚辛壬癸");
            assert_eq!(settled.lit_fraction, Some(0.01));
            assert_eq!(settled.color, rest);
            assert_eq!(settled.lit_color, lit);
        }

        #[test]
        fn batch6_poster_fallback_shows_title_and_artist_without_karaoke_or_shift() {
            let style = transition_style();
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let shift = horizontal_center_shift(&layout);
            assert!(shift > 0, "前提：单行居中确有位移（{shift}px）");
            let ink = ink_dark();
            let plain = rgba(ink.plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let base = Instant::now();
            let empty = bundle_with("track-6-poster", vec![]);
            let fallback = PosterFallback {
                title: "夜航星".to_string(),
                artist: "不才".to_string(),
                has_track: true,
            };

            // 1) 无歌词 + 有歌手：L1 歌名（21/700/plain）、L2 歌手（19/500/next 墨色）。
            let mut motion = LyricsMotion::default();
            let scene = render_with_fallback(
                TaskbarEdge::Bottom,
                &empty,
                &fallback,
                500,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&scene), vec!["夜航星", "不才"], "无歌词：L1 歌名、L2 歌手");
            let title = current_item(&scene, "夜航星");
            assert_eq!(title.font_px, cur_px());
            assert_eq!(title.line_px, cur_px(), "行盒高 = 字号");
            assert_eq!(title.weight_value(), 700, "歌名 21/700");
            assert_eq!(title.color, plain, "歌名 100% 亮");
            assert_eq!(
                rect_tuple(title.rect),
                rect_tuple(cur),
                "歌名沿用当前行槽位（两行块居中）"
            );
            assert_eq!(title.edge_fade_px, style.hover_fade_epx, "歌名同样带右缘渐隐带");
            assert_eq!(title.lit_fraction, None, "海报不参与逐字擦亮");
            assert_eq!(title.scroll_px, 0.0, "海报不滚动");
            let artist = current_item(&scene, "不才");
            assert_eq!(artist.font_px, next_px());
            assert_eq!(artist.line_px, next_px());
            assert_eq!(artist.weight_value(), 500, "歌手 19/500");
            assert_eq!(artist.color, next_ink, "歌手用 next 档墨色（68–70%）");
            assert_eq!(rect_tuple(artist.rect), rect_tuple(next));
            assert_eq!(artist.edge_fade_px, 0.0);
            assert!(!motion.animating());
            assert_eq!(motion.shown_line, Some(RowKey::Poster), "海报兜底行用 RowKey::Poster");

            // 2) 缺歌手：只显示歌名并垂直居中（沿交叉轴下移 10px 到两行块中心）。
            let fallback_no_artist = PosterFallback {
                title: "只有歌名".to_string(),
                artist: "  ".to_string(),
                has_track: true,
            };
            let mut motion = LyricsMotion::default();
            let scene = render_with_fallback(
                TaskbarEdge::Bottom,
                &empty,
                &fallback_no_artist,
                500,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&scene), vec!["只有歌名"], "缺歌手：只显示歌名一行");
            let only = current_item(&scene, "只有歌名");
            assert_eq!(only.rect.y, cur.y + shift, "缺歌手：歌名垂直居中（两行块中心）");
            assert_eq!(only.rect.x, cur.x);
            assert_eq!(only.weight_value(), 700);
            assert_eq!(only.font_px, cur_px(), "单行海报仍是当前行字号");
            assert_eq!(only.color, plain);

            // 3) 缺歌名：用「未知歌曲」兜底（歌手仍在第二行）。
            let fallback_no_title = PosterFallback {
                title: "   ".to_string(),
                artist: "某歌手".to_string(),
                has_track: true,
            };
            let mut motion = LyricsMotion::default();
            let scene = render_with_fallback(
                TaskbarEdge::Bottom,
                &empty,
                &fallback_no_title,
                500,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&scene), vec!["未知歌曲", "某歌手"]);
            assert_eq!(rect_tuple(current_item(&scene, "未知歌曲").rect), rect_tuple(cur));
            assert_eq!(current_item(&scene, "某歌手").color, next_ink);

            // 4) 纯音乐：居中显示「♪ 纯音乐」一行，与对齐设置无关。
            let instr = bundle_with("track-6-instrumental", vec![line(0, 60000, "纯音乐，请欣赏", None)]);
            let mut style_instr = style;
            style_instr.layout.alignment = meowody_core::LyricAlignment::Right;
            let mut motion = LyricsMotion::default();
            let scene = render_with_fallback(
                TaskbarEdge::Bottom,
                &instr,
                &PosterFallback::default(),
                5000,
                true,
                style_instr,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&scene), vec!["♪ 纯音乐"], "纯音乐只显示一行提示");
            let note = current_item(&scene, "♪ 纯音乐");
            assert_eq!(note.weight_value(), 700, "纯音乐提示按当前行样式 21/700");
            assert_eq!(note.font_px, cur_px());
            assert_eq!(note.align_ratio, Some(0.5), "纯音乐居中（不受 Right 对齐影响）");
            assert_eq!(note.rect.y, cur.y + shift, "单行居中：交叉轴挪到两行块中心");
            assert_eq!(note.rect.x, cur.x);
            assert_eq!(note.edge_fade_px, style_instr.hover_fade_epx);
            assert_eq!(motion.align_ratio, 0.5);
            assert_eq!(motion.shown_line, Some(RowKey::Poster));
        }

        #[test]
        fn batch6_poster_fallback_only_when_track_has_no_lyrics_and_real_lyrics_win() {
            let style = transition_style();
            let base = Instant::now();
            let tl = handoff_ref();
            let plain = rgba(ink_dark().plain);
            let next_ink = resolve_lyric_karaoke_colors(&style.karaoke).rest;
            let fallback = PosterFallback {
                title: "夜航星".to_string(),
                artist: "不才".to_string(),
                has_track: true,
            };
            let empty = bundle_with("track-6-gate-empty", vec![]);

            // 1) 没有曲目信息（has_track=false）：不显示海报（保持旧行为：无字）。
            let mut motion = LyricsMotion::default();
            let no_track = PosterFallback {
                title: "夜航星".to_string(),
                artist: "不才".to_string(),
                has_track: false,
            };
            let scene = render_with_fallback(
                TaskbarEdge::Bottom,
                &empty,
                &no_track,
                500,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert!(scene.texts.is_empty(), "无曲目时不做海报兜底：{:?}", text_names(&scene));

            // 2) 有真实歌词：显示歌词，不显示海报（即使 fallback 有歌名）。
            let with_lyrics = bundle_with(
                "track-6-gate-lyrics",
                vec![line(0, 4000, "真正的歌词", None), line(4000, 8000, "下一句", None)],
            );
            let mut motion = LyricsMotion::default();
            let scene = render_with_fallback(
                TaskbarEdge::Bottom,
                &with_lyrics,
                &fallback,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(
                text_names(&scene),
                vec!["真正的歌词", "下一句"],
                "有歌词时海报兜底不生效"
            );
            assert_eq!(motion.shown_line.map(|k| matches!(k, RowKey::Lyric(_))), Some(true));

            // 3) 有歌词行但还在前奏（at < 首句 start）：歌词引擎把首句预显示为当前行，
            //    因此不是「无歌词」，不得拿海报顶替。
            let late_lyrics = bundle_with("track-6-gate-late", vec![line(5000, 9000, "晚点才唱", None)]);
            let mut motion = LyricsMotion::default();
            let scene = render_with_fallback(
                TaskbarEdge::Bottom,
                &late_lyrics,
                &fallback,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert_eq!(text_names(&scene), vec!["晚点才唱"], "前奏预显示首句，不得拿海报顶替");
            assert!(
                !scene.texts.iter().any(|t| t.text == "夜航星"),
                "海报歌名不应出现：{:?}",
                text_names(&scene)
            );

            // 4) 切歌：歌词 → 海报，旧 L2（预告 500）与新 L2（歌手 500）字重各自保留；
            //    海报 → 歌词反过来。全程按 TrackSwitch 弹簧 + 错峰过渡，不把歌名当歌词行。
            let mut motion = LyricsMotion::default();
            let _ = render_with_fallback(
                TaskbarEdge::Bottom,
                &with_lyrics,
                &fallback,
                1000,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            let t0 = base + Duration::from_millis(40);
            let to_poster = render_with_fallback(
                TaskbarEdge::Bottom,
                &empty,
                &fallback,
                100,
                true,
                style,
                &mut motion,
                t0,
                MotionTier::Full,
            );
            assert!(motion.animating(), "歌词 → 海报应走切歌过渡");
            assert_eq!(
                text_names(&to_poster),
                vec!["真正的歌词", "下一句"],
                "elapsed=0：只画旧歌词两行"
            );
            let (_, o1a) = tl.leave_state(150.0, false);
            let (_, o2a) = tl.leave_state(150.0, true);
            let (_, n1a) = tl.enter_state(150.0, false);
            let (_, n2a) = tl.enter_state(150.0, true);
            let mid = render_with_fallback(
                TaskbarEdge::Bottom,
                &empty,
                &fallback,
                100,
                true,
                style,
                &mut motion,
                t0 + Duration::from_millis(150),
                MotionTier::Full,
            );
            assert_eq!(
                text_names(&mid),
                vec!["真正的歌词", "下一句", "不才", "夜航星"],
                "旧 L1 / 旧 L2 / 新 L2（歌手）/ 新 L1（歌名）"
            );
            assert_eq!(mid.texts[1].weight_value(), 500, "v2.1 Q5：离场旧 L2 统一字重 500");
            assert_eq!(mid.texts[2].weight_value(), 500, "入场新 L2 是歌手行，字重 500");
            assert_eq!(mid.texts[3].weight_value(), 700, "入场新 L1 是歌名，字重 700");
            assert_eq!(mid.texts[0].color, alpha_scaled(plain, o1a));
            assert_eq!(mid.texts[1].color, alpha_scaled(next_ink, o2a));
            assert_eq!(mid.texts[3].color, alpha_scaled(plain, n1a));
            assert_eq!(
                mid.texts[2].color,
                alpha_scaled(next_ink, n2a),
                "入场歌手行 = 未唱色（默认白 80%）随自己的错峰 alpha 淡入"
            );
            let done = render_with_fallback(
                TaskbarEdge::Bottom,
                &empty,
                &fallback,
                100,
                true,
                style,
                &mut motion,
                t0 + Duration::from_micros(408_500),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "歌词 → 海报过渡收敛（total_ms=408ms）");
            assert_eq!(text_names(&done), vec!["夜航星", "不才"]);
            assert_eq!(current_item(&done, "夜航星").weight_value(), 700);
            assert_eq!(current_item(&done, "不才").weight_value(), 500);

            // 反向：海报 → 歌词（同样走弹簧 + 错峰时间线）。
            let mut motion = LyricsMotion::default();
            let _ = render_with_fallback(
                TaskbarEdge::Bottom,
                &empty,
                &fallback,
                100,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            let _ = render_with_fallback(
                TaskbarEdge::Bottom,
                &with_lyrics,
                &fallback,
                1000,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Full,
            );
            let mid = render_with_fallback(
                TaskbarEdge::Bottom,
                &with_lyrics,
                &fallback,
                1000,
                true,
                style,
                &mut motion,
                base + Duration::from_millis(40 + 150),
                MotionTier::Full,
            );
            assert_eq!(
                text_names(&mid),
                vec!["夜航星", "不才", "下一句", "真正的歌词"],
                "旧 L1 歌名 / 旧 L2 歌手 / 新 L2 预告 / 新 L1 歌词"
            );
            assert_eq!(mid.texts[0].color, alpha_scaled(plain, o1a));
            assert_eq!(mid.texts[1].color, alpha_scaled(next_ink, o2a));
            assert_eq!(mid.texts[2].color, alpha_scaled(next_ink, n2a));
            assert_eq!(mid.texts[3].color, alpha_scaled(plain, n1a));
            assert_eq!(mid.texts[1].weight_value(), 500, "离场旧 L2 是歌手行 500");
            assert_eq!(mid.texts[2].weight_value(), 500, "v2.1 Q5：入场新 L2 歌词预告字重 500");
        }

        #[test]
        fn batch6_transition_animation_keeps_session_busy_until_settled() {
            let bundle = bundle_with(
                "track-6-busy",
                vec![line(0, 2000, "第一句", None), line(2000, 4000, "第二句", None)],
            );
            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1000,
                true,
                transition_style(),
                &mut motion,
                base,
                MotionTier::Full,
            );
            assert!(!motion.animating(), "稳态不应为歌词过渡要帧");
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                transition_style(),
                &mut motion,
                base + Duration::from_millis(40),
                MotionTier::Full,
            );
            assert!(motion.animating(), "过渡进行中 animating() 为真（主循环要持续出帧）");
            // total_ms − 1ms（elapsed=407ms）：新 L2 尚未收敛，主循环必须继续出帧。
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2100,
                true,
                transition_style(),
                &mut motion,
                base + Duration::from_micros(40_000 + 407_000),
                MotionTier::Full,
            );
            assert!(motion.animating(), "total_ms − 1ms 仍 animating()，主循环不得提前停帧");
            let _ = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2500,
                true,
                transition_style(),
                &mut motion,
                base + Duration::from_micros(40_000 + 408_500),
                MotionTier::Full,
            );
            assert!(!motion.animating(), "收敛后 animating() 为假（回到空闲节拍）");

            // v2.1 源码接线：换句过渡由统一 `busy()` 谓词保活（三处入口都调用 busy()）。
            let src = include_str!("session.rs");
            let prod = src
                .split("\n#[cfg(test)]\nmod tests")
                .next()
                .expect("测试模块之前的源码");
            assert!(
                prod.contains("|| self.lyric_motion.animating()"),
                "统一 busy() 必须包含 lyric_motion.animating()"
            );
            assert!(prod.matches("self.busy()").count() >= 3, "三处入口都走统一 busy()");
        }

        /// `render_at_display` 固定用 `Theme::DARK`；需要浅色主题渲染时走同一生产入口
        /// `build_lyrics_with_motion`，只换主题。
        fn render_with_light_theme(
            bundle: &LyricsBundle,
            at_ms: u64,
            style: LyricsStyleOptions,
            motion: &mut LyricsMotion,
        ) -> Scene {
            let mut scene = scene_for(TaskbarEdge::Bottom);
            build_lyrics_with_motion(
                &mut scene,
                layout_for(TaskbarEdge::Bottom),
                Theme::LIGHT,
                DPI,
                Duration::from_millis(test_lyric_raw_ms(at_ms)),
                bundle,
                true,
                meowody_core::lyric_font_px(DPI),
                LyricsDisplayOptions::default(),
                style,
                &PosterFallback::default(),
                motion,
                Instant::now(),
                MotionTier::Full,
            );
            scene
        }

        /// 批次 4b 真机缺陷回归（2026-12-19「歌词变过来的时候不流畅」）——批次 6 / v2.2 L1 / L2 / v2.6.0 弹簧口径。
        ///
        /// - 旧预告行（L2 槽）按退场弹簧原位淡出 / 上移，不再被推下；
        /// - 入场的新当前行（末句）从**自己的 L1 槽**按 L1 入场弹簧位移淡入，字号为当前行字号、加粗 700；
        /// - v2.2 L2「落位」：交叉轴居中偏移（`cross_shift`）与对齐比例在换行时直接 **snap** 到目标
        ///   （不再 τ 平滑）：入场行从首个可见帧就在目标交叉轴居中位置，纵向只叠 L1 自身的
        ///   弹簧入场位移（`enter_row_state`）；结算后精确落在居中的稳态槽。
        #[test]
        fn batch4_centered_last_line_enters_from_previous_preview_position() {
            let bundle = bundle_with(
                "track-4b-centered-enter",
                vec![line(0, 2000, "第一句", None), line(2000, 4000, "第二句", None)],
            );
            let mut style = transition_style();
            style.layout.center_last_only = true;
            let layout = layout_for(TaskbarEdge::Bottom);
            let cur = layout.lyrics_cur;
            let next = layout.lyrics_next;
            let shift = horizontal_center_shift(&layout);
            assert!(shift > 0, "前提：末句单行居中确有交叉轴位移（{shift}px）");
            let plain = rgba(ink_dark().plain);
            let next_ink = resolve_lyric_karaoke_colors(&transition_style().karaoke).rest;
            let tl = handoff_ref();

            let base = Instant::now();
            let mut motion = LyricsMotion::default();
            // 稳态预告帧：第一句当前、第二句在下一槽（左对齐、不加居中偏移）。
            let steady = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                1500,
                true,
                style,
                &mut motion,
                base,
                MotionTier::Full,
            );
            let preview = current_item(&steady, "第二句");
            assert_eq!(rect_tuple(preview.rect), rect_tuple(next), "稳态预告行停在 next 槽");
            assert_eq!(preview.align_ratio, Some(0.0), "左对齐：预告行对齐比例 0");

            // 换行当帧（+40ms，20Hz 的下一帧）：L2 交叉轴偏移与比例立即 snap 到末句目标；
            // L1 弹簧接力照旧：旧两行原位起场（alpha 1、位移 0），新行 alpha 0 不画。
            let t0 = base + Duration::from_millis(40);
            let start = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2000,
                true,
                style,
                &mut motion,
                t0,
                MotionTier::Full,
            );
            assert!(motion.line_transition.is_some(), "换行帧必须启动接力过渡");
            assert_eq!(motion.cross_shift, shift as f32, "L2：换行当帧交叉轴偏移 snap 到目标");
            assert_eq!(motion.align_ratio, 0.0, "P1：换行当帧主轴比例保持 Left=0.0");
            assert_eq!(
                text_names(&start),
                vec!["第一句", "第二句"],
                "elapsed=0：只画离场旧两行"
            );
            assert_eq!(start.texts[0].font_px, cur_px(), "离场旧 L1 仍是当前行字号");
            assert_eq!(start.texts[1].font_px, next_px(), "离场旧 L2（预告）仍是 19");
            assert_eq!(start.texts[0].color, plain);
            assert_eq!(start.texts[1].color, next_ink);
            assert_eq!(
                rect_tuple(start.texts[1].rect),
                rect_tuple(next),
                "离场预告行原地不动（非当前行不吃当前行交叉轴偏移）"
            );
            assert_eq!(
                start.texts[0].rect.y,
                cur.y + shift,
                "L2：旧 L1 叠已 snap 到目标的交叉轴居中偏移"
            );

            // 第二帧（+120ms → elapsed 120ms）：旧 L1 / 旧 L2 按退场弹簧上移并淡出（错峰：L2 晚 36ms）；
            // 入场新当前行（末句）在目标居中位置叠 L1 入场弹簧位移（自下方滑入），alpha 由临界阻尼 alpha 弹簧给出。
            let t1 = base + Duration::from_millis(160);
            let mid = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2000,
                true,
                style,
                &mut motion,
                t1,
                MotionTier::Full,
            );
            assert!(motion.line_transition.is_some(), "应仍在过渡中");
            assert!(motion.layout_motion.started_at_ms.is_none(), "L2：换行不得启动落位补间");
            let (o1s, o1a) = tl.leave_state(120.0, false);
            let (o2s, o2a) = tl.leave_state(120.0, true);
            let (n1s, n1a) = tl.enter_state(120.0, false);
            assert!((o1a - 0.0459).abs() < 1e-3, "elapsed=120 旧 L1 alpha≈0.0459（{o1a}）");
            assert!((o2a - 0.1476).abs() < 1e-3, "elapsed=120 旧 L2 alpha≈0.1476（{o2a}）");
            assert!((n1a - 0.1653).abs() < 1e-3, "elapsed=120 新 L1 alpha≈0.1653（{n1a}）");
            assert_eq!(
                text_names(&mid),
                vec!["第一句", "第二句", "第二句"],
                "旧 L1 / 旧 L2 / 入场新 L1（末句无新 L2）"
            );
            let old_l1 = &mid.texts[0];
            let old_l2 = &mid.texts[1];
            let entering = &mid.texts[2];
            let cross_px = motion.cross_shift.round() as i32;
            assert_eq!(cross_px, shift, "L2：第二帧交叉轴偏移仍精确停在目标（无慢慢爬）");
            assert_eq!(old_l1.rect.x, cur.x);
            assert_eq!(
                old_l1.rect.y,
                cur.y + cross_px + ref_slot(TaskbarEdge::Bottom, o1s).1,
                "旧 L1 = 目标交叉轴居中位置 + 退场弹簧槽位位移（-5px）"
            );
            assert!(
                (old_l1.subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, o1s).1).abs() < 1e-4,
                "旧 L1 亚像素与弹簧位移一致（实际 {:?}）",
                old_l1.subpixel_offset
            );
            assert_eq!(old_l1.color, alpha_scaled(plain, o1a));
            assert_eq!(old_l2.rect.x, next.x);
            assert_eq!(
                old_l2.rect.y,
                next.y + ref_slot(TaskbarEdge::Bottom, o2s).1,
                "旧 L2 = 原 next 槽 + 退场弹簧槽位位移（-4px，错峰后落后于旧 L1）"
            );
            assert_eq!(old_l2.color, alpha_scaled(next_ink, o2a));
            assert_eq!(
                entering.rect.x, cur.x,
                "入场新当前行就在 L1 槽（原位入场，不再从 next 槽滑入）"
            );
            assert_eq!(
                entering.rect.y,
                cur.y + shift + ref_slot(TaskbarEdge::Bottom, n1s).1,
                "L2：入场行 = L1 槽 + 目标居中偏移（已 snap）+ 自下方入场弹簧位移"
            );
            assert!(
                (entering.subpixel_offset.1 - ref_sub(TaskbarEdge::Bottom, n1s).1).abs() < 1e-4,
                "入场行亚像素与弹簧位移一致（实际 {:?}）",
                entering.subpixel_offset
            );
            assert_eq!(entering.rect.w, cur.w, "入场行槽宽固定（不重排）");
            assert_eq!(entering.font_px, cur_px(), "入场行一开始就是当前行字号");
            assert_eq!(entering.line_px, cur_px(), "行盒高 = 字号");
            assert_eq!(entering.weight_value(), 700, "入场行一开始就加粗");
            assert_eq!(entering.color, alpha_scaled(plain, n1a));
            assert_eq!(entering.edge_fade_px, style.hover_fade_epx, "入场当前行带右缘渐隐带");
            assert_eq!(
                entering.align_ratio,
                Some(0.0),
                "P1：入场行主轴比例保持 base 0.0（交叉轴偏移仍 snap 到目标）"
            );

            // 结算（total+0.5ms）：过渡已结束，末句精确落在居中稳态槽，无 epsilon 收尾、无后续变化。
            let now = base + Duration::from_micros(40_000 + 408_500);
            let done = render_at(
                TaskbarEdge::Bottom,
                &bundle,
                2000,
                true,
                style,
                &mut motion,
                now,
                MotionTier::Full,
            );
            assert!(motion.line_transition.is_none(), "接力过渡到 total_ms 后必须结束");
            assert_eq!(motion.layout_motion.started_at_ms, None, "落位不残留补间");
            assert!(!motion.animating(), "过渡结束后 animating() 必须为假");
            let settled = current_item(&done, "第二句").clone();
            assert_eq!(settled.align_ratio, Some(0.0), "P1：末句主轴对齐精确保持 0.0");
            assert_eq!(settled.rect.y, cur.y + shift, "末句居中稳态槽");
            assert_eq!(settled.font_px, cur_px());
            assert_eq!(settled.weight_value(), 700);
        }
    }
}

/// v2.2 P2-8：残留 elog 的 songId 不得当成当前曲目。
#[cfg(test)]
mod p2_8_elog_tests {
    use super::*;

    type ElogState = meowody_media::ElogState;

    /// 构造一份「本进程/上一会话读到过该曲元信息」的 elog 状态。
    fn elog_state(
        id: &str,
        title: &str,
        artists: &str,
        duration_ms: u64,
        play: meowody_media::ElogPlayState,
        uptime: u64,
    ) -> ElogState {
        ElogState {
            play,
            song_id: Some(id.into()),
            song_id_uptime_ms: Some(uptime),
            base: Duration::ZERO,
            base_uptime_ms: uptime,
            last_seq: 42,
            track_meta_id: Some(id.into()),
            track_duration_ms: duration_ms,
            track_title: title.into(),
            track_artists: artists.into(),
            track_meta_uptime_ms: Some(uptime.saturating_sub(400)),
            ..Default::default()
        }
    }

    /// 残留 elog（上一段网易云会话留下的 songId）+ 当前时间线不是 cloudmusic 写的
    /// ⇒ 请求**不带** songId，否则会把《小孩》的歌词贴到《我的歌声里》上。
    #[test]
    fn p2_8_stale_elog_song_id_is_not_used_for_the_current_track() {
        // 本机实测的残留 elog：末次 `songId=2620108348`（《小孩》），标题/歌手也与当前对不上。
        let stale = elog_state(
            "2620108348",
            "小孩",
            "罗言",
            0,
            meowody_media::ElogPlayState::Playing,
            1_726_222_406,
        );
        let now = 1_800_000_000;
        let track_seen = now - 5_000; // 当前曲目 5 秒前才出现
        // 合成源的 AUMID 也命中 `netease`，所以 AUMID 门控挡不住 —— 必须靠元信息比对。
        assert_eq!(
            meowody_lyrics::source_for_aumid("netease-synth.exe"),
            Some(meowody_lyrics::LyricSource::Netease),
            "前提：合成源 AUMID 确实命中网易云判定"
        );
        assert_eq!(
            elog_song_id_gate("netease-synth.exe", &stale, "我的歌声里", "曲婉婷", now),
            Err(ElogSongIdReject::TrackMismatch),
            "残留 elog 的 songId 必须被元信息比对拒绝"
        );
        let identity = track_identity_from(
            "netease-synth.exe",
            Some(&stale),
            Some(track_seen),
            now,
            "我的歌声里",
            "曲婉婷",
        );
        assert_eq!(identity.netease_song_id, None, "请求不得带 songId");
        assert_eq!(identity.title, "我的歌声里");
        // 退回标题+歌手后仍要能对上当前曲目（TrackIdentity::matches 既有语义不变）。
        let request = meowody_lyrics::TrackIdentity::new(None, "我的歌声里", "曲婉婷");
        assert!(request.matches(&identity), "退回标题+歌手匹配后仍要能对上");
    }

    /// elog 与当前曲目一致（真实网易云客户端：songId 事件比 SMTC 标题早一个心跳）⇒ 采用 songId。
    #[test]
    fn p2_8_fresh_elog_song_id_is_adopted() {
        let fresh = elog_state(
            "1351520305",
            "平凡之路",
            "朴树",
            302_000,
            meowody_media::ElogPlayState::Playing,
            1_000_000,
        );
        let now = 1_030_000;
        let track_seen = 1_001_200; // 标题比 elog 事件晚 1.2 s（一个心跳）
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &fresh, "平凡之路", "朴树", now),
            Ok("1351520305".to_string())
        );
        let identity = track_identity_from(
            "cloudmusic.exe",
            Some(&fresh),
            Some(track_seen),
            now,
            "平凡之路",
            "朴树",
        );
        assert_eq!(identity.netease_song_id.as_deref(), Some("1351520305"));
        // 既有语义不变：两边都有 songId 时只比 songId；一边有一边没有 ⇒ 按「不是」处理。
        let same = meowody_lyrics::TrackIdentity::new(Some("1351520305".into()), "平凡之路", "朴树");
        assert!(same.matches(&identity), "songId 相同 ⇒ 匹配");
        let other_version = meowody_lyrics::TrackIdentity::new(Some("999".into()), "平凡之路", "朴树");
        assert!(!other_version.matches(&identity), "songId 不同 ⇒ 即使标题相同也不匹配");
        let no_song_id = meowody_lyrics::TrackIdentity::new(None, "平凡之路", "朴树");
        assert!(!no_song_id.matches(&identity), "一边有强主键一边没有 ⇒ 按「不是」处理");
    }

    /// 门控的其它拒绝分支与边界。
    #[test]
    fn p2_8_elog_gate_rejects_non_netease_missing_future_and_unknown_track() {
        let base = |song: Option<&str>, uptime: Option<u64>| ElogState {
            song_id: song.map(str::to_string),
            song_id_uptime_ms: uptime,
            play: meowody_media::ElogPlayState::Playing,
            ..Default::default()
        };
        // (a) 当前会话不是网易云源
        let full = elog_state(
            "1",
            "平凡之路",
            "朴树",
            302_000,
            meowody_media::ElogPlayState::Playing,
            1_000,
        );
        assert_eq!(
            elog_song_id_gate("QQMusic.exe", &full, "平凡之路", "朴树", 2_000),
            Err(ElogSongIdReject::NotNetease)
        );
        // (b) elog 里没有 songId / 没记下写入时刻 / 没有元信息可确认归属
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &base(None, Some(1_000)), "平凡之路", "朴树", 2_000),
            Err(ElogSongIdReject::Missing)
        );
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &base(Some("1"), None), "平凡之路", "朴树", 2_000),
            Err(ElogSongIdReject::Missing)
        );
        assert_eq!(
            elog_song_id_gate(
                "cloudmusic.exe",
                &base(Some("  "), Some(1_000)),
                "平凡之路",
                "朴树",
                2_000
            ),
            Err(ElogSongIdReject::Missing),
            "空白 songId 视为没有"
        );
        assert_eq!(
            elog_song_id_gate(
                "cloudmusic.exe",
                &base(Some("1"), Some(1_000)),
                "平凡之路",
                "朴树",
                2_000
            ),
            Err(ElogSongIdReject::Missing),
            "只有 load 的 songId、没有当前曲目元信息时无法确认归属"
        );
        // (c) 写入时刻在未来 ⇒ 上一次开机留下的（uptime 不同源）
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &full, "平凡之路", "朴树", 500),
            Err(ElogSongIdReject::FutureUptime)
        );
        // (d) 还没有在播状态 / SMTC 还没给出曲目标题或歌手
        let mut unknown = full.clone();
        unknown.play = meowody_media::ElogPlayState::Unknown;
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &unknown, "平凡之路", "朴树", 2_000),
            Err(ElogSongIdReject::NoTrack)
        );
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &full, "", "", 2_000),
            Err(ElogSongIdReject::NoTrack)
        );
        // (e) 元信息 id / 标题 / 歌手与当前曲目不一致 ⇒ 拒绝
        // 元信息对应的曲目 id 与 load 记下的 songId 不同源 ⇒ 无法确认是同一首。
        let mut other_id = full.clone();
        other_id.track_meta_id = Some("2".into());
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &other_id, "平凡之路", "朴树", 2_000),
            Err(ElogSongIdReject::TrackMismatch)
        );
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &full, "我的歌声里", "曲婉婷", 2_000),
            Err(ElogSongIdReject::TrackMismatch)
        );
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &full, "平凡之路", "周杰伦", 2_000),
            Err(ElogSongIdReject::TrackMismatch)
        );
        // 边界：不再有「song_uptime 早于 track_seen 就拒绝」的新鲜度窗口。
        // 无论 elog 事件比 SMTC 早 1 秒还是 10 分钟，只要元信息对得上就采用。
        for lag in [0u64, 10_000, 600, 600_000] {
            assert_eq!(
                elog_song_id_gate("cloudmusic.exe", &full, "平凡之路", "朴树", 1_000 + lag + 1),
                Ok("1".to_string()),
                "elog 比 SMTC 曲目出现早 {lag}ms 不应影响归属确认"
            );
        }
        // (f) 标题/歌手规范化：大小写、全半角、空白、括号与分隔符差异不影响比对。
        let normalized = elog_state(
            "42",
            "Love Story (Taylor's Version)",
            "Taylor Swift / 某人",
            240_000,
            meowody_media::ElogPlayState::Playing,
            1_000,
        );
        assert_eq!(
            elog_song_id_gate(
                "cloudmusic.exe",
                &normalized,
                " love story（taylor's version） ",
                "Taylor Swift、某人",
                2_000
            ),
            Ok("42".to_string())
        );
        // 版本词不会被规范化抹掉：普通版标题与伴奏版元信息不是同一首。
        let instrumental = elog_state(
            "43",
            "爱似水仙 (盛开在冬天的水仙) (伴奏)",
            "李雨霏_晚饭",
            0,
            meowody_media::ElogPlayState::Playing,
            1_000,
        );
        assert_eq!(
            elog_song_id_gate(
                "cloudmusic.exe",
                &instrumental,
                "爱似水仙(盛开在冬天的水仙)",
                "李雨霏_晚饭",
                2_000
            ),
            Err(ElogSongIdReject::TrackMismatch)
        );
    }

    /// 冷启动时歌已经播了 2 分钟：elog 尾部有该曲的 load/元信息、正在播，
    /// track_seen 是本进程刚启动的时刻（远晚于 load）—— 必须接纳 songId。
    #[test]
    fn p2_8_cold_start_already_playing_two_minutes_accepts_song_id() {
        let now = 2_062_441_234;
        let state = elog_state(
            "108914",
            "江南",
            "林俊杰",
            267_946,
            meowody_media::ElogPlayState::Playing,
            2_062_046_218,
        );
        let track_seen = now - 120_000;
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &state, "江南", "林俊杰", now),
            Ok("108914".to_string()),
            "启动前已在播的当前曲目不得再因 song_uptime 早于 track_seen 被拒绝"
        );
        let identity = track_identity_from("cloudmusic.exe", Some(&state), Some(track_seen), now, "江南", "林俊杰");
        assert_eq!(identity.netease_song_id.as_deref(), Some("108914"));
        assert_eq!(
            state.current_track_duration(),
            Some(Duration::from_millis(267_946)),
            "真实总时长随同一份 elog 元信息可用"
        );
    }

    /// 切歌瞬间：SMTC 已切到新歌，elog 还停在旧歌的 songId / 元信息 ——
    /// 先不采用错误 ID，等 elog 更新到新曲后再采用。
    #[test]
    fn p2_8_track_switch_waits_for_elog_instead_of_using_old_song_id() {
        let now = 2_062_426_562;
        let old = elog_state(
            "2714744130",
            "爱似水仙(盛开在冬天的水仙)",
            "李雨霏_晚饭",
            248_377,
            meowody_media::ElogPlayState::Playing,
            2_062_422_953,
        );
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &old, "江南", "林俊杰", now),
            Err(ElogSongIdReject::TrackMismatch),
            "SMTC 已是新歌而 elog 还是旧歌时必须拒绝旧 songId"
        );
        let identity = track_identity_from("cloudmusic.exe", Some(&old), None, now, "江南", "林俊杰");
        assert_eq!(identity.netease_song_id, None);
        assert_eq!(identity.title, "江南");

        let updated = elog_state(
            "108914",
            "江南",
            "林俊杰",
            267_946,
            meowody_media::ElogPlayState::Playing,
            now + 400,
        );
        assert_eq!(
            elog_song_id_gate("cloudmusic.exe", &updated, "江南", "林俊杰", now + 500),
            Ok("108914".to_string()),
            "elog 追上当前曲目后才采用新 songId"
        );
    }

    /// exitApp 清空状态后，旧 load 日志重放（即使同曲）也没有当前曲目元信息可确认归属，
    /// 必须拒绝；不能因为「曲还在播」就把上一会话的旧 songId 放进来。
    #[test]
    fn p2_8_exit_app_then_old_load_is_still_rejected() {
        let now = 2_062_441_234;
        let mut state = elog_state(
            "2714744130",
            "爱似水仙(盛开在冬天的水仙)",
            "李雨霏_晚饭",
            248_377,
            meowody_media::ElogPlayState::Playing,
            now - 30_000,
        );
        assert!(
            elog_song_id_gate(
                "cloudmusic.exe",
                &state,
                "爱似水仙(盛开在冬天的水仙)",
                "李雨霏_晚饭",
                now
            )
            .is_ok()
        );
        assert!(meowody_media::elog::apply_line(
            &mut state,
            r#"{"actionId":"exitApp"}"#,
            now
        ));
        assert_eq!(state.song_id, None);
        assert_eq!(state.track_meta_id, None);
        assert_eq!(
            elog_song_id_gate(
                "cloudmusic.exe",
                &state,
                "爱似水仙(盛开在冬天的水仙)",
                "李雨霏_晚饭",
                now + 10
            ),
            Err(ElogSongIdReject::Missing)
        );
        // 重放旧 load 行只会恢复 songId，不会带回已经清掉的元信息。
        let old_load = r#""native播放资源load完成，开始播放" "songId":"2714744130""#;
        assert!(meowody_media::elog::apply_line(&mut state, old_load, now + 20));
        assert_eq!(state.song_id.as_deref(), Some("2714744130"));
        assert_eq!(state.track_meta_id, None);
        assert_eq!(
            elog_song_id_gate(
                "cloudmusic.exe",
                &state,
                "爱似水仙(盛开在冬天的水仙)",
                "李雨霏_晚饭",
                now + 30
            ),
            Err(ElogSongIdReject::NoTrack),
            "exitApp 后 play 已回到 Unknown，旧 load 不得恢复播放归属"
        );
        // 即使播放状态被别的行重新写成 Playing，没有当前曲目元信息仍不能采用旧 songId。
        state.play = meowody_media::ElogPlayState::Playing;
        assert_eq!(
            elog_song_id_gate(
                "cloudmusic.exe",
                &state,
                "爱似水仙(盛开在冬天的水仙)",
                "李雨霏_晚饭",
                now + 30
            ),
            Err(ElogSongIdReject::Missing),
            "exitApp 后的旧 load 没有当前元信息，必须拒绝"
        );
        // 没有当前曲目元信息但 SMTC 正好同名时也不采用 —— 宁可用标题搜索。
        let identity = track_identity_from(
            "cloudmusic.exe",
            Some(&state),
            None,
            now + 30,
            "爱似水仙(盛开在冬天的水仙)",
            "李雨霏_晚饭",
        );
        assert_eq!(identity.netease_song_id, None);
    }

    /// 元信息归属确认必须与实际播放时长同源：不一致的旧时长不能当当前曲目时长。
    #[test]
    fn p2_8_track_duration_only_comes_from_matching_metadata() {
        let mut state = elog_state(
            "108914",
            "江南",
            "林俊杰",
            267_946,
            meowody_media::ElogPlayState::Playing,
            1_000,
        );
        assert_eq!(state.current_track_duration(), Some(Duration::from_millis(267_946)));
        state.track_meta_id = Some("2714744130".into());
        assert_eq!(state.current_track_duration(), None, "元信息属于另一首歌时不得借用时长");
    }

    /// 接线锁的辅助：确认门控源码里不再出现旧的时间差新鲜度判据。
    #[test]
    fn p2_8_gate_no_longer_uses_track_seen_age_as_staleness() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        assert!(
            !prod.contains("ELOG_SONG_ID_MAX_LAG_MS"),
            "已移除按 song_uptime+10s<track_seen 判 Stale 的旧策略"
        );
        assert!(
            prod.contains("ElogSongIdReject::TrackMismatch"),
            "拒绝原因改为元数据不一致/会话残留"
        );
    }

    /// 接线锁：`poll_lyrics` 发请求时必须走门控后的 verdict；`poll_media` 必须记下
    /// 「当前曲目第一次出现」的时刻；`current_track_identity` 必须走 `track_identity_from`。
    #[test]
    fn p2_8_wiring_uses_the_gated_verdict_everywhere() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let method_body = |signature: &str| -> String {
            let start = prod.find(signature).unwrap_or_else(|| panic!("找不到 {signature}"));
            let tail = &prod[start..];
            let end = tail.find("\n    fn ").unwrap_or(tail.len());
            tail[..end].to_string()
        };

        let poll_lyrics = method_body("fn poll_lyrics(&mut self)");
        assert!(
            poll_lyrics.contains("let elog_verdict = self.elog_song_id_verdict();"),
            "请求必须先取门控结论"
        );
        assert!(
            poll_lyrics.contains("netease_song_id: elog_verdict.and_then(Result::ok),"),
            "请求必须用门控后的 songId"
        );
        assert!(
            !poll_lyrics.contains("netease_song_id: self.elog_song_id(),"),
            "不许退回无条件 songId"
        );
        assert!(
            poll_lyrics.contains("elog songId 未采用"),
            "拒绝时必须记一条 debug 日志"
        );

        let poll_media = method_body("fn poll_media(&mut self)");
        assert!(
            poll_media.contains("self.smtc_track_seen_uptime_ms = Some(now_uptime_ms());"),
            "poll_media 必须记下当前曲目出现的时刻（新鲜度门控的基准）"
        );

        let identity = method_body("fn current_track_identity(&self)");
        assert!(
            identity.contains("track_identity_from("),
            "current_track_identity 必须走门控"
        );
        assert!(
            !prod.contains("self.elog_state().and_then(|s| s.song_id)"),
            "不许再出现「无条件取 elog 的 songId」"
        );
    }
}

/// v2.2 P2-9：诊断导出不得覆盖已有文件。
#[cfg(test)]
mod p2_9_diagnostics_tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("meowody-p2-9-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 同秒（甚至同毫秒）连按两次「导出诊断」必须留下**两个**文件，后一次不许把前一次冲掉。
    #[test]
    fn p2_9_two_exports_in_the_same_second_keep_both_files() {
        let dir = temp_dir("same-second");
        let stamp = (1_700_000_000u64, 123u32);
        let first = write_diagnostics_into(&dir, stamp, b"first").expect("第一次导出");
        let second = write_diagnostics_into(&dir, stamp, b"second").expect("第二次导出");
        assert_ne!(first, second, "同秒两次导出必须落在两个不同的文件");
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            "first",
            "前一次的内容不许被冲掉"
        );
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second");
        // 第一次的名字保持「diagnostics-<时间戳>.txt」的形态（设置页文案仍然成立）。
        assert_eq!(first.file_name().unwrap(), "diagnostics-1700000000.123.txt");
        assert_eq!(second.file_name().unwrap(), "diagnostics-1700000000.123-2.txt");
        // 第三次同毫秒再导一次也必须新开文件。
        let third = write_diagnostics_into(&dir, stamp, b"third").expect("第三次导出");
        assert_eq!(third.file_name().unwrap(), "diagnostics-1700000000.123-3.txt");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");
        // 不同毫秒 ⇒ 名字回到无序号形态。
        let other = write_diagnostics_into(&dir, (1_700_000_000, 124), b"other").expect("不同毫秒导出");
        assert_eq!(other.file_name().unwrap(), "diagnostics-1700000000.124.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 目录里已经有一个同名文件（修复前：`fs::write` 会直接冲掉它）⇒ 导出必须避开它。
    #[test]
    fn p2_9_existing_file_with_the_same_name_is_never_overwritten() {
        let dir = temp_dir("existing");
        std::fs::create_dir_all(&dir).unwrap();
        let stamp = (1_700_000_000u64, 7u32);
        let precious = dir.join(diagnostics_file_name(stamp.0, stamp.1, 1));
        std::fs::write(&precious, "出问题那一刻的快照").unwrap();
        let path = write_diagnostics_into(&dir, stamp, b"new").expect("导出");
        assert_ne!(path, precious, "不得覆盖已有文件");
        assert_eq!(
            std::fs::read_to_string(&precious).unwrap(),
            "出问题那一刻的快照",
            "已有文件必须原样保留"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 接线锁：`write_diagnostics_file` 必须走「新建 + 序号」，不许再用秒级时间戳 + `fs::write`。
    #[test]
    fn p2_9_write_diagnostics_file_no_longer_uses_second_stamp_and_fs_write() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let fn_body = |signature: &str| -> String {
            let start = prod.find(signature).unwrap_or_else(|| panic!("找不到 {signature}"));
            let tail = &prod[start..];
            let end = tail.find("\n}\n").unwrap_or(tail.len());
            tail[..end].to_string()
        };

        let caller = fn_body("fn write_diagnostics_file(&self)");
        assert!(
            caller.contains("write_diagnostics_into("),
            "必须走「新建 + 序号」的写入"
        );
        assert!(!caller.contains("fs::write"), "不许再用 fs::write 覆盖同名文件");
        assert!(!caller.contains("as_secs())"), "不许再用秒级时间戳");

        let writer = fn_body("fn write_diagnostics_into(");
        assert!(writer.contains("create_new(true)"), "落盘必须用 create_new（绝不覆盖）");
        assert!(!writer.contains("fs::write"), "落盘不许用 fs::write（会覆盖同名文件）");
        assert!(writer.contains("AlreadyExists"), "撞名必须换下一个序号重试");
    }
}

/// 批次 7：媒体条风格场景（夜航 / 晴窗）—— S1 主频谱矩阵与场景切换只动外观字段。
#[cfg(test)]
mod batch7_scene_tests {
    use super::*;
    use meowody_core::SpectrumStyle;

    #[test]
    fn scene_switch_touches_only_media_bar_appearance_fields() {
        let mut c = Config {
            theme: ThemeMode::Dark,
            spectrum: SpectrumConfig {
                style: SpectrumStyle::Dots,
                capture_source: SpectrumCaptureSource::AllApps,
                ..Default::default()
            },
            background: meowody_core::BackgroundConfig {
                material: BackgroundMaterial::Frosted,
                keep_when_idle: true,
                ..Default::default()
            },
            lyrics: meowody_core::LyricsConfig {
                hover_time: true,
                ..Default::default()
            },
            avoid_icons: false,
            ..Default::default()
        };
        let before = c.clone();
        for scene in MediaBarScene::ALL {
            c.media_bar.scene = scene;
        }
        assert_eq!(c.theme, before.theme, "场景不改配色主题");
        assert_eq!(c.spectrum, before.spectrum, "场景不改频谱样式/采集源");
        assert_eq!(c.background, before.background, "场景不改任务栏材质/背景");
        assert_eq!(c.lyrics, before.lyrics, "场景不改歌词行为");
        assert_eq!(c.avoid_icons, before.avoid_icons);
        assert_eq!(c.media_bar.cover_glow, before.media_bar.cover_glow);
        assert_eq!(c.media_bar.scene, before.media_bar.scene);
    }

    /// v1.11.2：夜航 / 晴窗的主频谱恢复为「只看 `spectrum.enabled` 与所选样式」，不再按
    /// 场景 / 样式分档隐藏（v11 的 `capsule_main_spectrum_visible` 分档已删除）；胶囊的
    /// 独立频谱槽与「不压歌词」由 `media_bar_scene` 的几何测试覆盖，底边声波叠加层不受影响。
    #[test]
    fn capsule_main_spectrum_is_no_longer_hidden_for_default_styles() {
        let src = include_str!("session.rs");
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("测试模块之前的源码");
        assert!(
            !prod.contains("capsule_main_spectrum_visible"),
            "v1.11.2 起不再有按场景 / 样式隐藏主频谱的分档函数"
        );
        let prod_lf = prod.replace("\r\n", "\n");
        assert!(
            prod_lf.contains(
                "if should_draw_spectrum(spectrum_on) {\n            // 批次 2：六种样式共用这一个无状态入口。"
            ),
            "主频谱绘制条件必须只剩总开关：`if should_draw_spectrum(spectrum_on) {{`"
        );
        // 六种主频谱样式都在 ALL 里；没有任何「某一档样式不画」的分支残留。
        assert_eq!(SpectrumStyle::ALL.len(), 6, "六种主频谱样式");
        assert!(!prod.contains("SpectrumStyle::Area"), "不再按样式档位单独过滤主频谱");
        assert!(
            !prod.contains("SpectrumStyle::Pixels"),
            "不再按旧默认像素档位过滤主频谱"
        );
        assert!(
            !prod.contains("SpectrumStyle::BottomWave"),
            "v11 起底边声波不是频谱样式"
        );
    }

    /// 静水唯一场景：build_scene 必须仍走封面柔光 / 自动柔罩 / 主频谱 / 歌词，且不得再有
    /// 胶囊 / 场景交叉过渡 / 底边声波的残留调用。
    #[test]
    fn build_scene_wires_stillwater_rendering_without_capsule_or_wave() {
        let src = include_str!("session.rs");
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("测试模块之前的源码");
        for needle in [
            "crate::cover_glow::draw_cover_glow(",
            "let font_px = effective.font_px;",
            "let effective = meowody_core::resolve_lyrics(&self.applied_config, &effective_ctx, &l);",
            // 批次 8 三修复之二：主频谱 `Foreground` 来源跟歌词「已唱」配置色。
            "foreground_rgb: Some(lyrics_lit_rgb),",
            "if should_draw_lyrics(lyrics_on) && effective.legibility.scrim.alpha > 0.001 {",
            "crate::lyric_poster::draw_lyric_scrim_dpi(scene, dpi, rect, effective.legibility.scrim, 1.0, 1.0);",
        ] {
            assert!(prod.contains(needle), "build_scene 静水接线缺失：{needle}");
        }
        assert!(
            prod.contains("if media_bar.cover_glow {") && prod.contains("crate::cover_glow::draw_cover_glow("),
            "静水柔光绘制路径必须仍在"
        );
        // 底边声波 / 胶囊场景 / 场景交叉过渡全部删除，不得回潮。
        for gone in [
            "crate::bottom_wave",
            "crate::media_bar_scene",
            "media_bar.bottom_wave",
            "draw_capsule_",
            "draw_nightflight_veil",
            "capsule_layout_with_font",
            "capsule_fog",
            "scene_fade",
            "SceneTransition",
            "scene_layer_weights",
            "start_scene_transition",
            "draw_z3_for",
            "SpectrumStyle::BottomWave",
            "capsule_main_wave",
            "capsule_main_spectrum_visible",
            "media_bar.lyric_shroud",
            "draw_lyric_shroud",
            "shroud_mesh",
            "shroud_effective",
            "SHROUD_",
        ] {
            assert!(!prod.contains(gone), "已删除功能残留：{gone}");
        }
        let prod_lf = prod.replace("\r\n", "\n");
        // 主频谱只看总开关，六种样式照画。
        assert!(
            prod_lf.contains(
                "if should_draw_spectrum(spectrum_on) {\n            // 批次 2：六种样式共用这一个无状态入口。"
            )
        );
        // 柔光呼吸：关频谱但开柔光仍要能量（封面柔光在频谱关闭时继续获得低频共振）。
        assert!(prod.contains("visible && (cfg.spectrum.enabled || cfg.media_bar.cover_glow)"));
        assert!(
            prod.contains("if self.applied_config.media_bar.cover_glow && self.cover_glow.animating(glow_drive) {")
        );
        assert!(prod_lf.contains(
            "let glow_changed = self.applied_config.media_bar.cover_glow\n            && self.cover_glow.advance("
        ));
        // 批次 8 三修复之一：主题墨色不再进入歌词着色（`ink_override` 注入点已删除）。
        assert!(!prod.contains("style.ink_override"));
        // 封面悬停改为「贴图自身轻微提亮」，不得回退到内框线 / 悬停底板。
        assert!(prod.contains("scene.push_image_boost_f32("));
        assert!(prod.contains("cover_hover_boost(hover_progress)"));
        assert!(!prod.contains("push_cover_hover_sheen"), "悬停内框线已删除，不得回潮");
    }

    /// 批次 8：歌词默认不透明度直接采用全局 Default（lit a255 / rest 80% a204），
    /// 不随主题或场景二次映射（静水唯一场景同样如此）。
    #[test]
    fn batch8_karaoke_uses_global_default_without_remap() {
        let colors = resolve_lyric_karaoke_colors(&meowody_core::LyricsKaraokeConfig::default());
        assert_eq!(colors.lit.a, 255, "已唱层满 α");
        assert_eq!(colors.rest.a, 204, "未唱层 80%");
        assert_ne!(colors.lit.a, colors.rest.a, "已唱 / 未唱必须可分辨");
        // 接线移除（防回退）：生产代码不得再对场景改写 rest_opacity。
        let src = include_str!("session.rs");
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("测试模块之前的源码");
        assert!(!prod.contains("capsule_rest_opacity"), "解耦后不得再改写 rest_opacity");
        assert!(!prod.contains("current_line_cover_tint"), "封面染色开关已删除");
    }

    #[test]
    fn batch9_scene_look_summary_reports_scene_customization() {
        let mut bar = meowody_core::config::MediaBarConfig::default();
        let (scene_line, custom_line) = scene_look_summary_lines(&bar);
        assert!(
            scene_line.contains("静水") && scene_line.contains("stillwater"),
            "{scene_line}"
        );
        assert_eq!(custom_line, "场景自定义状态：未自定义");

        // 场景固定静水；关掉柔光开关即视为自定义。
        bar.cover_glow = false;
        let (_, custom_line) = scene_look_summary_lines(&bar);
        assert_eq!(custom_line, "场景自定义状态：已自定义 · 基于静水");
        bar.cover_glow = true;
        let (_, custom_line) = scene_look_summary_lines(&bar);
        assert_eq!(custom_line, "场景自定义状态：未自定义");
    }

    #[test]
    fn batch9_diagnostics_refresh_covers_webview_and_native_windows() {
        use std::time::Duration;
        let sec1 = Some(Duration::from_secs(1));
        assert!(should_refresh_diagnostics(true, false, true, sec1));
        assert!(should_refresh_diagnostics(false, true, true, sec1));
        assert!(!should_refresh_diagnostics(false, false, true, sec1));
        assert!(!should_refresh_diagnostics(true, true, false, sec1));
        assert!(!should_refresh_diagnostics(
            true,
            false,
            true,
            Some(Duration::from_millis(400))
        ));

        let src = include_str!("session.rs");
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("测试模块之前的源码");
        let poll = prod
            .find("fn poll_diagnostics_panel(&mut self)")
            .expect("poll_diagnostics_panel 定义");
        // 以下一个方法为界（固定字节窗口会跨进中文文档注释，UTF-8 边界上 panic——M-17）。
        let end = prod[poll..].find("\n    fn ").map(|i| poll + i).unwrap_or(prod.len());
        let body = &prod[poll..end];
        assert!(body.contains("self.diagnostics_text()"), "诊断面板刷新必须生成诊断文本");
        assert!(body.contains("set_diagnostics"), "诊断面板刷新必须写回 SettingsShared");
        assert!(
            prod.contains("session.settings.set_log_dir(session.log_dir.clone())"),
            "会话必须把真实 log_dir 交给 SettingsShared"
        );
    }

    #[test]
    fn v21_ui_meta_reflects_direction_motion_and_hotkeys() {
        use meowody_core::appearance::MotionTier as T;
        let left = ui_meta_for(TaskbarEdge::Left, T::Full, false, false, 0, 5);
        assert_eq!(left.edge, "left");
        assert!(left.direction_label.contains("竖排"));
        assert!(left.vertical);
        assert!(!left.reduce_motion);
        assert!(!left.high_contrast);
        assert!(left.hotkey_status.contains("已关闭"));
        assert_eq!(left.hotkeys_registered, 0);
        assert_eq!(left.hotkeys_total, 5);

        let bottom = ui_meta_for(TaskbarEdge::Bottom, T::Reduced, true, true, 5, 5);
        assert_eq!(bottom.edge, "bottom");
        assert!(bottom.direction_label.contains("横排"));
        assert!(!bottom.vertical);
        assert!(bottom.reduce_motion);
        assert!(bottom.high_contrast);
        assert_eq!(bottom.hotkey_status, "5 / 5 已生效");
        assert_eq!(bottom.hotkeys_registered, 5);

        // v2.1 B3：部分被占用时如实显示 N / 5。
        let partial = ui_meta_for(TaskbarEdge::Left, T::Full, false, true, 3, 5);
        assert_eq!(partial.hotkey_status, "3 / 5 已生效 · 部分被占用");
        assert_eq!(hotkey_status_text(true, 5, 5), "5 / 5 已生效");
        assert_eq!(hotkey_status_text(false, 5, 5), "已关闭（默认关闭）");

        let instant = ui_meta_for(TaskbarEdge::Top, T::Instant, false, false, 0, 5);
        assert!(!instant.vertical);
        assert_eq!(instant.edge, "top");
        assert!(instant.reduce_motion);

        // 设置页 meta 序列化含基础字段。
        let shared = meowody_win::SettingsShared::new(Config::default());
        let r0 = shared.revision();
        shared.set_ui_meta(left.clone());
        assert!(shared.revision() > r0, "meta 变化必须递增 revision 触发设置页刷新");
        shared.set_ui_meta(left);
        let r1 = shared.revision();
        shared.set_ui_meta(bottom.clone());
        assert!(shared.revision() > r1);
        assert_eq!(shared.ui_meta(), bottom);
    }

    // ---- v2.1 B4：封面按压 / 主题与场景短过渡 / U12 / E1 接线 ----

    #[test]
    fn v21_cover_press_step_instant_down_exponential_release_and_reduced_snap() {
        // 按下：无论当前值/档位/时间如何，立刻满额 1.0。
        assert_eq!(cover_press_step(0.0, true, 0.0, false), 1.0);
        assert_eq!(cover_press_step(f32::NAN, true, 50.0, true), 1.0);
        // 减少动效：松手直接归 0（不跑曲线）。
        assert_eq!(cover_press_step(1.0, false, 50.0, true), 0.0);
        // Full：τ≈40ms 指数衰减，4 帧 @20Hz 内收敛到 0；单调不增。
        let mut cur = 1.0f32;
        let mut frames = 0;
        let mut prev = cur;
        while cur > 0.0 && frames < 10 {
            cur = cover_press_step(cur, false, 50.0, false);
            assert!(cur <= prev + 1e-6, "必须单调回落：prev={prev} cur={cur}");
            prev = cur;
            frames += 1;
        }
        assert_eq!(cur, 0.0, "最终必须精确收敛到 0");
        assert!((3..=5).contains(&frames), "20Hz 下应 3–5 帧收敛，实际 {frames}");
        // 第一步 50ms 理论值 ≈ e^(−1.25) ≈ 0.2865。
        let first = cover_press_step(1.0, false, 50.0, false);
        assert!((first - (-1.25f32).exp()).abs() < 1e-5, "first={first}");
        // 非有限 dt 不推进；非有限 cur 安全归 0。
        assert_eq!(cover_press_step(0.5, false, f32::NAN, false), 0.5);
        assert_eq!(cover_press_step(f32::NAN, false, 50.0, false), 0.0);
        // 低于阈值直接 0（不拖尾）。
        assert_eq!(cover_press_step(COVER_PRESS_SETTLE, false, 50.0, false), 0.0);
    }

    #[test]
    fn v21_theme_transition_progress_linear_endpoints_and_fallback_window() {
        let now = Instant::now();
        assert_eq!(progress_between_f32(now, now, 0.0), 1.0);
        assert_eq!(progress_between_f32(now, now, f32::NAN), 1.0);
        assert_eq!(progress_between_f32(now + Duration::from_millis(5), now, 200.0), 0.0);
        let start = now - Duration::from_millis(100);
        assert!((progress_between_f32(start, now, 200.0) - 0.5).abs() < 1e-3);
        let tr = ThemeTransition {
            from: Theme::DARK,
            to: Theme::LIGHT,
            started: start,
            duration_ms: 200,
            generation: 7,
        };
        assert!(!tr.is_done(now));
        assert!(!tr.expired(now));
        // 100/200ms → 半程；中点颜色与 Theme::mix 一致。
        assert_eq!(tr.sample(now), Theme::mix(Theme::DARK, Theme::LIGHT, tr.progress(now)));
        let mid = tr.sample(now);
        assert_eq!(mid.text_primary, Rgba8::rgba(128, 128, 128, 230));
        // 4 帧 @20Hz 全程单调：0 → 0.25 → 0.5 → 0.75 → 1.0。
        for (ms, expect) in [(0u64, 0.0f32), (50, 0.25), (100, 0.5), (150, 0.75), (200, 1.0)] {
            let t = tr.progress(start + Duration::from_millis(ms));
            assert!((t - expect).abs() < 1e-3, "ms={ms} t={t} expect={expect}");
        }
        // 完成后 is_done=true；duration+150ms 兜底窗口。
        assert!(tr.is_done(start + Duration::from_millis(200)));
        assert!(!tr.expired(start + Duration::from_millis(349)));
        assert!(tr.expired(start + Duration::from_millis(350)));
    }

    #[test]
    fn v21_color_transition_tier_durations() {
        use meowody_core::appearance::{MotionTier, color_transition_ms};
        assert_eq!(color_transition_ms(MotionTier::Full), 200);
        assert_eq!(color_transition_ms(MotionTier::Reduced), 100);
        assert_eq!(color_transition_ms(MotionTier::Instant), 0);
    }

    #[test]
    fn v21_b4_source_wiring_for_press_transitions_and_experiment() {
        let src = include_str!("session.rs");
        // build_scene：浮点封面 + 按压压暗 + 主题混合（场景只剩静水，结构层交叉已删除）。
        let start = src.find("fn build_scene(&mut self)").expect("找不到 build_scene");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").expect("找不到 build_scene 之后函数");
        let body = &tail[..end];
        for needle in [
            "let theme = self.display_theme(now);",
            "scene.push_image_boost_f32(",
            "cover_hover_boost(hover_progress)",
            "COVER_PRESS_DIM_ALPHA",
            "scene.push_round_rect_f32(",
        ] {
            assert!(body.contains(needle), "build_scene 缺少 B4 接线：{needle}");
        }
        // handle_input：按下即置脏 + 强制首帧 + 1 帧保底。
        let start = src.find("fn handle_input(&mut self)").expect("找不到 handle_input");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").expect("找不到 handle_input 之后函数");
        let input = &tail[..end];
        for needle in [
            "let press_before = self.interaction.pressed_cover();",
            "self.force_frame = true;",
            "self.press_min_frames = 1;",
            "封面按压：立即反馈并请求首帧",
        ] {
            assert!(input.contains(needle), "handle_input 缺少 B4 接线：{needle}");
        }
        // busy 必须把主题过渡算进可见动画（否则 4 帧后提前停帧）；场景过渡已删除。
        let start = src.find("fn busy(&self) -> bool").expect("找不到 busy");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").expect("找不到 busy 之后函数");
        let busy = &tail[..end];
        assert!(busy.contains("self.theme_fade.is_some()"));
        assert!(!busy.contains("self.scene_fade.is_some()"));
        // 主循环（run 与 run_polling 共用 step）强制首帧旁路。
        let start = src.find("fn step(&mut self)").expect("找不到 step");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").expect("找不到 step 之后函数");
        assert!(tail[..end].contains("std::mem::take(&mut self.force_frame)"));
        assert!(src.contains("self.step();"), "run/run_polling 必须共用 step");
        // tick：推进过渡 + E1 实验（默认关 env 判定在 press_glow 内）。
        let start = src.find("fn tick(&mut self)").expect("找不到 tick");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").expect("找不到 tick 之后函数");
        let tick = &tail[..end];
        assert!(tick.contains("self.advance_transitions();"));
        assert!(tick.contains("crate::press_glow::apply_bgra_lift("));
        // apply_settings / poll_tone_gate 触发主题过渡；场景过渡已删除（只看生产代码）。
        let prod = src
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .expect("测试模块之前的源码");
        assert!(!prod.contains("start_scene_transition"));
        assert!(src.contains("self.transition_theme_to(target, Instant::now());"));
    }
}

#[cfg(test)]
mod route_c_media_diagnostics_tests {
    use super::*;

    #[test]
    fn diagnostics_has_smtc_worker_and_monotonic_clock_lines() {
        let health = WorkerHealth {
            alive: true,
            pid: Some(4321),
            epoch: 3,
            restarts: 2,
            consecutive_failures: 1,
            failures_in_window: 2,
            circuit_open: false,
            last_error_code: Some("MOW-MEDIA-104"),
            last_error: Some("worker_timeout".into()),
            last_success_tick: Some(1234),
        };
        let worker = smtc_worker_diagnostics_line(&health);
        assert!(worker.starts_with("SMTC worker: "), "{worker}");
        assert!(worker.contains("alive=true"), "{worker}");
        assert!(worker.contains("pid=4321"), "{worker}");
        assert!(worker.contains("epoch=3"), "{worker}");
        assert!(worker.contains("restarts=2"), "{worker}");
        assert!(worker.contains("failures=1"), "{worker}");
        assert!(worker.contains("circuit=false"), "{worker}");
        assert!(worker.contains("last_error=worker_timeout"), "{worker}");

        let healthy = smtc_worker_diagnostics_line(&WorkerHealth::default());
        assert!(healthy.contains("alive=false"), "{healthy}");
        assert!(healthy.contains("pid=<无>"), "{healthy}");
        assert!(healthy.contains("last_error=<无>"), "{healthy}");

        let clock_line = monotonic_clock_diagnostics_line(false);
        assert!(clock_line.contains("QueryUnbiasedInterruptTime"), "{clock_line}");
        assert!(clock_line.contains("fallback=false"), "{clock_line}");
        let fallback_line = monotonic_clock_diagnostics_line(true);
        assert!(fallback_line.contains("Instant fallback"), "{fallback_line}");
        assert!(fallback_line.contains("fallback=true"), "{fallback_line}");
    }

    #[test]
    fn diagnostics_text_wires_worker_health_and_clock_fallback() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("\n#[cfg(test)]\nmod tests").unwrap_or(src.len())];
        assert!(prod.contains("smtc_worker_diagnostics_line(&worker_health)"));
        assert!(prod.contains("monotonic_clock_diagnostics_line(clock::is_fallback())"));
        assert!(prod.contains("event = \"MOW-MEDIA-100\""));
    }

    #[test]
    fn dispatch_action_logs_rejections_and_failures_instead_of_silence() {
        let src = include_str!("session.rs");
        let prod = &src[..src.find("\n#[cfg(test)]\nmod tests").unwrap_or(src.len())];
        let start = prod
            .find("fn dispatch_action(&mut self, action: UiAction)")
            .expect("dispatch_action");
        let tail = &prod[start..];
        let end = tail.find("\n    fn ").unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(body.contains("Some(false) =>"), "必须显式处理被拒绝/过期");
        assert!(body.contains("None =>"), "必须显式处理无会话/超时");
        assert!(body.contains("control_rejected"), "拒绝分支必须记 warn");
        assert!(body.contains("control_failed"), "失败分支必须记 warn");
    }
}
