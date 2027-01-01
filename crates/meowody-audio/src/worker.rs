// SPDX-License-Identifier: GPL-3.0-only
//! 采集 + 分析的线程编排（§8.2 的 audio 线程）。
//!
//! # 线程模型
//!
//! ```text
//! capture 线程（MTA + MMCSS）          analyze 线程                    主线程
//!  open(源) → wait(50ms 切片) → read   HeapRb<f32>（无锁）      ──►  latest() → Bars
//!  decode → downmix → push_slice       pop_slice → 窗 → FFT
//!                                      → 对数频段 → 灵敏度/相对增益 → 时间基平滑
//!                                      → try_send(有界, 容量 4)
//! ```
//!
//! # 热更新（批次 2）
//!
//! 用户在设置里改灵敏度 / 采样频率（5–30 Hz）/ 相对增益 / 柱数 / 采集源时，
//! `apply_config` 或各个 `set_*` 把新值写进 [`Shared`] 并自增 `settings_generation`。
//! 两个线程的等待都被切成 ≤50 ms 的片，每片醒来检查 generation / active / shutdown，
//! 所以热更新与暂停都能在约 50 ms 内生效，而不是等完整个 500 ms 事件超时。
//!
//! **采集线程崩溃不能拖垮主程序**：照 `session.rs` 处理 SMTC 线程失败的方式，
//! `AudioWorker::spawn()` 返回 `Result`，失败只记 warn，`Session` 里存 `Option<AudioWorker>`。
//! 线程内部 panic 由 `catch_unwind` 兜住。
//!
//! **主线程永不等待音频线程**：`latest()` 只做 `try_recv` 直到空，取最后一帧。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use meowody_core::{SPECTRUM_SAMPLE_HZ_DEFAULT, SpectrumCaptureSource, SpectrumConfig};
use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Producer, Split};

use crate::analyze::{Analyzer, AnalyzerConfig, Bars, clamp_sample_hz, clamp_sensitivity_percent};
use crate::bands::{BAND_COUNT_DEFAULT, clamp_band_count};
use crate::capture::{
    CaptureFallbackReason, CapturePlan, CaptureSession, CaptureTarget, apply_media_liveness, boost_thread_priority,
    fallback_to_current_device, plan_capture_source, process_alive, revert_mmcss,
};

/// 环形缓冲容量（单声道 f32 样本数）。
///
/// 384 kHz × 200 ms = 76,800。取 96,000 留余量：正常 48 kHz 下相当于 2 秒，
/// 足够吸收 200 ms 的分析停顿而不会丢数据。≈ 375 KB。
pub const RING_CAPACITY: usize = 96_000;

/// 结果通道容量。主线程 20 Hz 消费，音频线程 20 Hz 生产，4 帧足够。
const RESULT_CHANNEL_CAPACITY: usize = 4;

/// 采集事件等待超时（ms）。
///
/// 500 ms 而不是无限等待：让采集循环周期性醒来看门狗（AC-4.6 的设备切换恢复依赖这个）。
const EVENT_TIMEOUT_MS: u32 = 500;

/// 采集线程等待事件的切片长度（ms）。
///
/// 一次「事件超时周期」仍是 [`EVENT_TIMEOUT_MS`]（看门狗节拍、AC 常量都不变），
/// 但内部用 50 ms 切片循环 `wait`，每个切片后检查 active / shutdown / 设置 generation，
/// 于是采集源切换、暂停、关机不必等满 500 ms；静音时每秒多醒几次的代价可忽略。
const WAKE_SLICE_MS: u32 = 50;

/// 不活动（暂停 / 隐藏）时采集线程的睡眠切片：≤50 ms 保证恢复跟手。
const INACTIVE_WAKE_SLICE: Duration = Duration::from_millis(50);

/// 分析线程等待下一帧时的最大睡眠切片：保证设置热更新与暂停及时生效。
const ANALYZE_WAKE_SLICE: Duration = Duration::from_millis(25);

/// 进程环回（AllApps / CurrentMedia）没有端点生命周期，空闲自愈的**首次**阈值。
///
/// 8 次空闲判定 × ~1.5 s ≈ 12 秒：比端点 loopback 的 60 秒短，这样进程环回会话在
/// 音频服务重启 / 错误进程树之后能较快自愈；仍然指数退避（8/16/32/… 上限 16× ≈ 128 次）。
const PROCESS_LOOPBACK_IDLE_REBUILD_AFTER: u64 = 8;

/// 判定「可能断流」的阈值。
///
/// 原来这里写的是「WASAPI loopback 在静音时仍会周期性给 zero 包」，**这条假设在
/// 真机上被证伪**：本机默认渲染端点静音（`mute=true`）时，loopback 连 zero 包
/// 都不给，事件一个都不来。于是「一段时间没数据」有两种完全不同的原因 ——
/// 系统本来就没在播（正常，不该重建），或者会话真的失效了（该重建）。
/// 这个常量只是「该去判断了」的门槛，判断本身在 [`stall_action`]。
///
/// 1500 ms = 3 个事件超时周期，既能容忍系统卡顿，又给 AC-4.6 的 ≤5 s 留足预算
/// （1.5 s 判定 + 1 s 退避 + ~0.2 s 重建 ≈ 2.7 s）。
const STALL_TIMEOUT: Duration = Duration::from_millis(1500);

/// 设备重建失败后的退避。
const REBUILD_BACKOFF: Duration = Duration::from_millis(1000);

/// 「端点存活但一直没数据」时，连续多少次后强制重建一次（**首次**阈值）。
///
/// 40 次 × ~1.5 s ≈ 60 秒。为什么要这个上限：端点存活只说明设备还在，
/// 不能证明 loopback 会话本身没卡住（例如引擎侧把它挂在了已经废弃的会话上）。
/// 完全不自愈就会「静音之后永久没有频谱」，那是把刷屏问题换成了更糟的静默故障。
///
/// # 为什么后面要指数退避（性能修复）
///
/// 只用一个固定阈值会变成**永久重建循环**：静音时每 61 秒重建一次会话，
/// 而本次重建**什么都没改变**（系统还是没在播）。真机实测日志里 30 分钟内
/// 出现了 30 次 `loopback 长时间无数据（端点仍存活），重建一次会话自救`，
/// 每次都要重开会话 `CaptureSession::open_source(...)`（COM 初始化 + 激活 + 格式协商 + 起事件句柄）。
/// 音频线程在系统静音时的 CPU 因此有 0.69% 单核花在这个循环上。
///
/// 现在改成：**第一次留 60 秒，之后每次自愈失败就把阈值翻倍**，上限
/// [`IDLE_REBUILD_MAX_MULTIPLIER`] 倍（约 16 分钟）。一旦真的收到数据
/// （`idle_stalls` 被清零），退避也一起归零 —— 下次静音还是从 60 秒开始。
///
/// 这样「静音之后永久没有频谱」的防护仍然在（首次 60 秒），
/// 而「一直静音」的场景不会每 61 秒白重建一次。
const IDLE_REBUILD_AFTER: u64 = 40;

/// 自愈阈值的最大倍数（`40 × 16 = 640` 次 ≈ 16 分钟）。
///
/// 不设上限的话翻倍会让「真的卡住了」的场景等上几小时才发现 ——
/// 那时用户早就以为频谱坏了。
const IDLE_REBUILD_MAX_MULTIPLIER: u64 = 16;

/// 分析线程每轮最多从环形缓冲取出的样本数。
///
/// 必须 >= 一帧最多能产生的样本数（FFT 8192），否则会越攒越落后。
/// 取 16384：48 kHz 下约 340 ms，覆盖 20 Hz 节拍的两倍余量。
const POP_CHUNK: usize = 16_384;

/// 两个音频线程共享的设置（一次锁内改完整份，避免读到「半新半旧」的组合）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorkerSettings {
    band_count: u32,
    sensitivity_percent: u8,
    sample_hz: u8,
    relative_gain: bool,
    capture_source: SpectrumCaptureSource,
    media_pid: Option<u32>,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self {
            band_count: BAND_COUNT_DEFAULT as u32,
            sensitivity_percent: 100,
            sample_hz: SPECTRUM_SAMPLE_HZ_DEFAULT,
            relative_gain: false,
            capture_source: SpectrumCaptureSource::CurrentDevice,
            media_pid: None,
        }
    }
}

impl WorkerSettings {
    fn from_spectrum(config: &SpectrumConfig) -> Self {
        Self {
            band_count: clamp_band_count(config.band_count as usize) as u32,
            sensitivity_percent: clamp_sensitivity_percent(config.sensitivity_percent),
            sample_hz: clamp_sample_hz(config.sample_hz),
            relative_gain: config.relative_gain,
            capture_source: config.capture_source,
            media_pid: None,
        }
    }

    fn clamped(self) -> Self {
        Self {
            band_count: clamp_band_count(self.band_count as usize) as u32,
            sensitivity_percent: clamp_sensitivity_percent(self.sensitivity_percent),
            sample_hz: clamp_sample_hz(self.sample_hz),
            ..self
        }
    }
}

/// 采集线程对外发布的「当前实际生效的采集状态」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureRuntime {
    /// 实际在用的源（回落时是 `CurrentDevice`）。
    active: SpectrumCaptureSource,
    /// 实际采集的 PID（`CurrentDevice` 为 `None`；`AllApps` 为自身 PID；`CurrentMedia` 为媒体 PID）。
    active_pid: Option<u32>,
    /// 是否处于回落状态。
    fallback: bool,
    /// 回落 / 降级的原因。
    fallback_reason: Option<CaptureFallbackReason>,
    /// 采集会话当前是否已成功打开。
    session_open: bool,
}

impl Default for CaptureRuntime {
    fn default() -> Self {
        Self {
            active: SpectrumCaptureSource::CurrentDevice,
            active_pid: None,
            fallback: false,
            fallback_reason: None,
            session_open: false,
        }
    }
}

impl CaptureRuntime {
    /// 由一份纯决策计划构造运行状态。
    fn from_plan(plan: Option<CapturePlan>, session_open: bool) -> Self {
        match plan {
            Some(plan) => Self {
                active: plan.active_source(),
                active_pid: plan.target.pid(),
                fallback: plan.is_fallback(),
                fallback_reason: plan.fallback_reason,
                session_open,
            },
            None => Self::default(),
        }
    }
}

/// 采集线程与分析线程共享的运行时。
///
/// - `settings`：期望设置（source / media_pid / 灵敏度 / 采样频率 / 相对增益 / 柱数）。
/// - `runtime`：采集线程发布的实际状态（用于 `capture_status()` / `is_fallback()`）。
/// - `settings_generation`：设置每变一次 +1；两个线程在等待切片里轮询它，
///   发现变化就重新读设置（采集线程据此重建会话，分析线程据此更新分析器）。
struct Shared {
    settings: Mutex<WorkerSettings>,
    runtime: Mutex<CaptureRuntime>,
    settings_generation: AtomicU64,
}

impl Shared {
    fn new(settings: WorkerSettings, runtime: CaptureRuntime) -> Self {
        Self {
            settings: Mutex::new(settings),
            runtime: Mutex::new(runtime),
            settings_generation: AtomicU64::new(0),
        }
    }

    fn settings(&self) -> WorkerSettings {
        *self.settings.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 锁内完整改一份设置，出锁后自增 generation。
    fn update_settings(&self, update: impl FnOnce(&mut WorkerSettings)) {
        {
            let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            update(&mut guard);
        }
        self.settings_generation.fetch_add(1, Ordering::Release);
    }

    fn generation(&self) -> u64 {
        self.settings_generation.load(Ordering::Acquire)
    }

    fn runtime(&self) -> CaptureRuntime {
        *self.runtime.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish_runtime(&self, runtime: CaptureRuntime) {
        *self.runtime.lock().unwrap_or_else(|e| e.into_inner()) = runtime;
    }

    fn mark_session_closed(&self) {
        self.runtime.lock().unwrap_or_else(|e| e.into_inner()).session_open = false;
    }
}

/// `AudioWorker::capture_status()` 的返回值：采集源的期望 / 实际生效 / 回落诊断。
///
/// - `requested`：`SpectrumConfig.capture_source` / `set_capture_source` 期望的源。
/// - `active`：当前实际在用的源。`CurrentMedia` 缺 PID、进程退出、进程环回打开失败、
///   `AllApps` 进程环回打开失败时，这里都是 `CurrentDevice`。
/// - `fallback`：是否已回落到当前设备（或连当前设备都打不开的降级态）。
/// - `fallback_reason`：回落原因（`None` 表示没有回落）。
/// - `media_pid`：当前记录的媒体进程 PID（`CurrentMedia` 用）。
/// - `active_pid`：实际采集的 PID（`CurrentDevice` 为 `None`）。
/// - `session_open`：采集会话此刻是否成功打开（刚切换源、退避重试、暂停时为 `false`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureStatus {
    pub requested: SpectrumCaptureSource,
    pub active: SpectrumCaptureSource,
    pub fallback: bool,
    pub fallback_reason: Option<CaptureFallbackReason>,
    pub media_pid: Option<u32>,
    pub active_pid: Option<u32>,
    pub session_open: bool,
}

/// 音频工作线程的句柄与通道两端。
///
/// 主线程只碰 `latest()` / `set_active()` / `apply_config()` / 各个 `set_*` / `capture_status()`
/// / `summary()`，全部是非阻塞的（最多短暂持有一把只在线程检查点使用的设置锁）。
pub struct AudioWorker {
    /// 最新一帧（`crossbeam` 有界通道的接收端）。
    rx: crossbeam_channel::Receiver<Bars>,
    /// 结果通道的发送端：`set_active(false)` 用它立即补一帧静音。
    tx: crossbeam_channel::Sender<Bars>,
    /// 是否处于活动状态（host 可见 + 未离线）。
    active: Arc<AtomicBool>,
    /// 目标柱数（分析线程读取）。
    band_count: Arc<AtomicU32>,
    /// 已产出的帧数（诊断）。
    produced: Arc<AtomicU64>,
    /// 采集线程是否还活着。
    capture_alive: Arc<AtomicBool>,
    /// 采样率（诊断；设备打开后由采集线程写入，0 表示还不知道）。
    sample_rate: Arc<AtomicU32>,
    /// FFT 尺寸（诊断）。
    fft_size: Arc<AtomicU32>,
    /// 两个线程共享的设置与采集运行状态。
    shared: Arc<Shared>,
    /// 采集线程句柄。
    capture_thread: Option<JoinHandle<()>>,
    /// 分析线程句柄。
    analyze_thread: Option<JoinHandle<()>>,
    /// 关闭信号。
    shutdown: Arc<AtomicBool>,
}

impl std::fmt::Debug for AudioWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioWorker")
            .field("active", &self.active.load(Ordering::Relaxed))
            .field("band_count", &self.band_count.load(Ordering::Relaxed))
            .field("produced", &self.produced.load(Ordering::Relaxed))
            .field("capture_alive", &self.capture_alive.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// 音频层错误。
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    /// 线程起不来。
    #[error("音频线程启动失败：{0}")]
    Spawn(String),
}

impl AudioWorker {
    /// 起两个线程：采集 + 分析。
    ///
    /// **返回 `Ok` 不代表设备已成功打开** —— 设备打开在采集线程里做（COM 必须在
    /// 将要使用它的线程上初始化）。设备打不开时线程会退避重试，`stats()` 会显示
    /// `capture_alive = false`，界面退化为「频谱全零」，不影响媒体条其他功能。
    pub fn spawn(band_count: usize) -> Result<Self, WorkerError> {
        let settings = WorkerSettings {
            band_count: clamp_band_count(band_count) as u32,
            ..WorkerSettings::default()
        };
        Self::spawn_with_settings(settings)
    }

    /// 按 `SpectrumConfig` 起的两个线程：采集源 / 采样频率 / 灵敏度 / 相对增益在采集线程
    /// **打开设备前**就已就位（`enabled` 与 `media_pid` 不在这里处理：前者由 app 调
    /// `set_active(false)`，后者由 app 发现当前媒体变化时调 `set_media_pid`）。
    ///
    /// 默认（`spawn`）等价于旧参数：当前设备 loopback、20 Hz、灵敏度 100%、相对增益关。
    pub fn spawn_with_config(config: &SpectrumConfig) -> Result<Self, WorkerError> {
        Self::spawn_with_settings(WorkerSettings::from_spectrum(config))
    }

    fn spawn_with_settings(settings: WorkerSettings) -> Result<Self, WorkerError> {
        let settings = settings.clamped();
        let count = settings.band_count;
        let ring = HeapRb::<f32>::new(RING_CAPACITY);
        let (prod, cons) = ring.split();
        let (tx, rx) = crossbeam_channel::bounded::<Bars>(RESULT_CHANNEL_CAPACITY);

        let active = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(AtomicBool::new(false));
        let band_count_atom = Arc::new(AtomicU32::new(count));
        let produced = Arc::new(AtomicU64::new(0));
        let capture_alive = Arc::new(AtomicBool::new(true));
        let sample_rate = Arc::new(AtomicU32::new(0));
        let fft_size = Arc::new(AtomicU32::new(0));
        // 启动时先发布「按期望设置纯决策出的计划状态」：缺 PID 等回落不用等采集线程醒来
        // 就能被 `capture_status()` / `is_fallback()` 看到；线程随后以真实打开结果为准。
        let pending_plan = plan_capture_source(settings.capture_source, settings.media_pid, std::process::id());
        let shared = Arc::new(Shared::new(
            settings,
            CaptureRuntime::from_plan(Some(pending_plan), false),
        ));

        // ---- 采集线程 ----
        let capture_thread = {
            let active = active.clone();
            let shutdown = shutdown.clone();
            let capture_alive = capture_alive.clone();
            let sample_rate = sample_rate.clone();
            let shared = shared.clone();
            thread::Builder::new()
                .name("meowody-audio-capture".into())
                .spawn(move || {
                    let alive = capture_alive.clone();
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        capture_loop(prod, active, shutdown, sample_rate, shared.clone());
                    }));
                    if result.is_err() {
                        tracing::warn!("音频采集线程异常退出，频谱停止更新（其余功能不受影响）");
                    }
                    shared.mark_session_closed();
                    alive.store(false, Ordering::Relaxed);
                })
                .map_err(|e| WorkerError::Spawn(e.to_string()))?
        };

        // ---- 分析线程 ----
        let analyze_thread = {
            let active = active.clone();
            let shutdown = shutdown.clone();
            let produced = produced.clone();
            let fft_size_out = fft_size.clone();
            let sample_rate_for_analyze = sample_rate.clone();
            let shared = shared.clone();
            let tx_for_analyze = tx.clone();
            thread::Builder::new()
                .name("meowody-audio-analyze".into())
                .spawn(move || {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        analyze_loop(
                            cons,
                            tx_for_analyze,
                            active,
                            shutdown,
                            produced,
                            fft_size_out,
                            sample_rate_for_analyze,
                            shared,
                        );
                    }));
                    if result.is_err() {
                        tracing::warn!("音频分析线程异常退出，频谱停止更新（其余功能不受影响）");
                    }
                })
                .map_err(|e| WorkerError::Spawn(e.to_string()))?
        };

        Ok(Self {
            rx,
            tx,
            active,
            band_count: band_count_atom,
            produced,
            capture_alive,
            sample_rate,
            fft_size,
            shared,
            capture_thread: Some(capture_thread),
            analyze_thread: Some(analyze_thread),
            shutdown,
        })
    }

    /// 取最新一帧（非阻塞）。
    ///
    /// 通道里积压了多帧时**只保留最后一帧**（频谱不需要历史）。
    /// 没有任何数据时返回 `None`，调用方应沿用上一帧。
    ///
    /// **暂停（`set_active(false)`）期间**：总是返回一帧与当前柱数匹配的全零静音
    /// （忽略任何在暂停瞬间还在途的非静音帧），保证界面立即归零、不残留旧柱高/峰值帽。
    pub fn latest(&self) -> Option<Bars> {
        let mut last = None;
        while let Ok(b) = self.rx.try_recv() {
            last = Some(b);
        }
        if !self.active.load(Ordering::Relaxed) {
            return Some(Bars::silent(self.band_count()));
        }
        last
    }

    /// 设置是否活动（host 不可见 / 离线模式时设 `false`，采集与 FFT 都停）。
    ///
    /// AC-4.5「暂停后 2 秒内频谱停止刷新，CPU 下降 ≥50%」靠这个 + 主循环的
    /// dirty flag 共同达成。
    pub fn set_active(&self, active: bool) {
        let was_active = self.active.swap(active, Ordering::Relaxed);
        if was_active && !active {
            // 暂停：立刻清掉通道里还没被取走的旧帧并补一帧全零。
            // 这样即便采集/分析线程还没来得及处理，调用方下一次 `latest()` 拿到的也是
            // 静音而不是残留的旧柱高；两个线程随后在 ≤50 ms 切片内关闭会话、reset 分析器。
            while self.rx.try_recv().is_ok() {}
            let _ = self.tx.try_send(Bars::silent(self.band_count()));
        } else if !was_active && active {
            // 恢复：丢掉暂停期间可能还在途的旧帧，避免恢复后的第一帧闪回旧电平。
            while self.rx.try_recv().is_ok() {}
        }
    }

    /// 是否活动。
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// 改柱数（设置变更）。
    pub fn set_band_count(&self, count: usize) {
        let count = clamp_band_count(count) as u32;
        self.band_count.store(count, Ordering::Relaxed);
        self.shared.update_settings(|s| s.band_count = count);
    }

    /// 当前柱数。
    pub fn band_count(&self) -> usize {
        self.band_count.load(Ordering::Relaxed) as usize
    }

    /// 应用一份完整的 `SpectrumConfig`（热更新；可在 `spawn` 之后、采集线程打开设备前调用）。
    ///
    /// - `band_count`（夹到 9–32）、`sensitivity_percent`（夹到 10–150；100 = 旧观感 0 dB）、`sample_hz`（夹到 5–30）、
    ///   `relative_gain`：分析线程在下一个 ≤25 ms 检查点应用（柱数/灵敏度/相对增益立即生效，
    ///   采样频率决定下一帧的节拍与时间基平滑）。
    /// - `capture_source` 变化：采集线程在 ≤50 ms 内关闭旧会话并按新源重建；
    ///   旧回落状态立即作废，`capture_status()` 先反映按新请求纯决策出的计划状态。
    ///
    /// `media_pid`、`enabled` 不在 `SpectrumConfig` 里：媒体 PID 用 `set_media_pid`，
    /// `enabled=false` 由 app 用 `set_active(false)` 表达（以便与离线/隐藏统一）。
    pub fn apply_config(&self, config: &SpectrumConfig) {
        let count = clamp_band_count(config.band_count as usize) as u32;
        let sensitivity = clamp_sensitivity_percent(config.sensitivity_percent);
        let sample_hz = clamp_sample_hz(config.sample_hz);
        self.band_count.store(count, Ordering::Relaxed);

        let mut source_changed = false;
        let mut pending_plan: Option<CapturePlan> = None;
        self.shared.update_settings(|s| {
            source_changed = s.capture_source != config.capture_source;
            s.band_count = count;
            s.sensitivity_percent = sensitivity;
            s.sample_hz = sample_hz;
            s.relative_gain = config.relative_gain;
            s.capture_source = config.capture_source;
            pending_plan = Some(plan_capture_source(s.capture_source, s.media_pid, std::process::id()));
        });
        if source_changed && let Some(plan) = pending_plan {
            self.shared
                .publish_runtime(CaptureRuntime::from_plan(Some(plan), false));
        }
    }

    /// 改频谱采样频率（Hz）。夹到 `5..=30`，默认 20；决定分析节拍与时间基平滑。
    pub fn set_sample_hz(&self, hz: u8) {
        let hz = clamp_sample_hz(hz);
        self.shared.update_settings(|s| s.sample_hz = hz);
    }

    /// 当前采样频率（Hz）。
    pub fn sample_hz(&self) -> u8 {
        self.shared.settings().sample_hz
    }

    /// 改灵敏度（百分比）。夹到 `10..=150`，默认 100（=旧观感 0 dB；101–150 抬升）。
    pub fn set_sensitivity_percent(&self, percent: u8) {
        let percent = clamp_sensitivity_percent(percent);
        self.shared.update_settings(|s| s.sensitivity_percent = percent);
    }

    /// 当前灵敏度（百分比）。
    pub fn sensitivity_percent(&self) -> u8 {
        self.shared.settings().sensitivity_percent
    }

    /// 开 / 关相对增益（安静曲目自动抬升）。默认关（新效果默认保持现在观感）。
    pub fn set_relative_gain(&self, enabled: bool) {
        self.shared.update_settings(|s| s.relative_gain = enabled);
    }

    /// 相对增益是否开启。
    pub fn relative_gain(&self) -> bool {
        self.shared.settings().relative_gain
    }

    /// 改期望采集源。采集线程在 ≤50 ms 内关闭旧会话、按新源重建（保留并在成功时发布
    /// 实际源 / 回落状态）。
    pub fn set_capture_source(&self, source: SpectrumCaptureSource) {
        let changed = self.shared.settings().capture_source != source;
        if !changed {
            return;
        }
        self.shared.update_settings(|s| s.capture_source = source);
        self.reset_runtime_for_request(source);
    }

    /// 更新当前媒体应用 PID（`CurrentMedia` 实验项用；`None` / `Some(0)` 等价于没有媒体）。
    ///
    /// 即便当前源不是 `CurrentMedia` 也记住这个值，随后切到 `CurrentMedia` 立即使用。
    pub fn set_media_pid(&self, pid: Option<u32>) {
        let pid = pid.filter(|p| *p != 0);
        let changed = self.shared.settings().media_pid != pid;
        if !changed {
            return;
        }
        self.shared.update_settings(|s| s.media_pid = pid);
        let source = self.shared.settings().capture_source;
        self.reset_runtime_for_request(source);
    }

    /// 当前记录的媒体 PID。
    pub fn media_pid(&self) -> Option<u32> {
        self.shared.settings().media_pid
    }

    /// 设置刚变、线程还未接手时：先按纯决策发布一份计划状态（缺 PID 立即显示回落），
    /// 采集线程随后会在 ≤50 ms 内用真实打开结果覆盖。
    fn reset_runtime_for_request(&self, source: SpectrumCaptureSource) {
        let pid = self.shared.settings().media_pid;
        let plan = plan_capture_source(source, pid, std::process::id());
        self.shared
            .publish_runtime(CaptureRuntime::from_plan(Some(plan), false));
    }

    /// 期望的采集源。
    pub fn requested_capture_source(&self) -> SpectrumCaptureSource {
        self.shared.settings().capture_source
    }

    /// 当前实际生效的采集源（回落时是 `CurrentDevice`）。
    pub fn active_capture_source(&self) -> SpectrumCaptureSource {
        self.shared.runtime().active
    }

    /// 是否处于回落状态（`CurrentMedia` 缺 PID / 进程退出 / 进程环回打开失败 / `AllApps`
    /// 打开失败 → 当前设备；或连当前设备都打不开的降级态）。
    pub fn is_fallback(&self) -> bool {
        self.shared.runtime().fallback
    }

    /// 采集源 / 实际源 / 回落状态 / 媒体 PID / 会话是否打开。
    pub fn capture_status(&self) -> CaptureStatus {
        let settings = self.shared.settings();
        let runtime = self.shared.runtime();
        CaptureStatus {
            requested: settings.capture_source,
            active: runtime.active,
            fallback: runtime.fallback,
            fallback_reason: runtime.fallback_reason,
            media_pid: settings.media_pid,
            active_pid: runtime.active_pid,
            session_open: runtime.session_open,
        }
    }

    /// 一行可读的采集诊断文本（中文标签 + 回落原因）。
    pub fn capture_status_line(&self) -> String {
        let status = self.capture_status();
        let mut line = format!("采集源={} 实际={}", status.requested.label(), status.active.label());
        if status.fallback {
            match status.fallback_reason {
                Some(reason) => line.push_str(&format!("（回落：{}）", reason.as_str())),
                None => line.push_str("（回落）"),
            }
        }
        if let Some(pid) = status.media_pid {
            line.push_str(&format!(" 媒体PID={pid}"));
        } else if status.requested == SpectrumCaptureSource::CurrentMedia {
            line.push_str(" 媒体PID=无");
        }
        if let Some(pid) = status.active_pid {
            line.push_str(&format!(" 采集PID={pid}"));
        }
        line.push_str(if status.session_open {
            " 会话=已打开"
        } else {
            " 会话=未打开"
        });
        line
    }

    /// 已产出的帧数。
    pub fn produced(&self) -> u64 {
        self.produced.load(Ordering::Relaxed)
    }

    /// 采集线程是否活着。
    pub fn capture_alive(&self) -> bool {
        self.capture_alive.load(Ordering::Relaxed)
    }

    /// 采样率（0 = 设备还没打开成功）。
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    /// FFT 尺寸（0 = 还没算过）。
    pub fn fft_size(&self) -> usize {
        self.fft_size.load(Ordering::Relaxed) as usize
    }

    /// 诊断字符串（AC-NF5.1 要求的「频谱状态：FFT 尺寸 / 采样率 / 柱数」）。
    pub fn summary(&self) -> String {
        let settings = self.shared.settings();
        format!(
            "采样率={}Hz FFT={} 柱数={} 已分析={}帧 采集线程={} 灵敏度={}% 采样频率={}Hz 相对增益={} {}",
            self.sample_rate(),
            self.fft_size(),
            self.band_count(),
            self.produced(),
            if self.capture_alive() { "运行中" } else { "已停止" },
            settings.sensitivity_percent,
            settings.sample_hz,
            if settings.relative_gain { "开" } else { "关" },
            self.capture_status_line()
        )
    }

    /// 关闭两个线程（最多等 3 秒，与 §8.2「退出时 join 带 3 秒超时」一致）。
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(3);
        for (name, handle) in [
            ("capture", self.capture_thread.take()),
            ("analyze", self.analyze_thread.take()),
        ] {
            let Some(h) = handle else { continue };
            // 无法真正「超时 join」，所以先 join 再检查；线程内部每轮都会看 shutdown 标志，
            // 最坏情况是 500 ms 的事件超时 + 一次 FFT。
            let _ = h.join();
            if Instant::now() >= deadline {
                tracing::warn!(thread = name, "音频线程关闭超过 3 秒");
            }
        }
    }
}

impl Drop for AudioWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 看门狗在「等不到包」时应采取的动作。
///
/// 抽成纯函数是为了能被测试证伪：真实的循环体要碰设备与线程，无法在单测里跑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallAction {
    /// 还在容忍期内，什么都不做。
    Wait,
    /// 端点存活但系统空闲 —— 保持会话，只把计时重置（**不重建**）。
    IdleHold,
    /// 端点没了或默认设备换了 —— 丢弃会话重建。
    Rebuild,
}

/// 根据「距上一包多久」和「原端点是否还活着」决定动作。
///
/// `device_alive` 是 `None` 表示查询本身失败：此时保守地当作「还活着」，
/// 因为一次 COM 查询失败不该把好好的会话扔掉。
pub fn stall_action(idle: Duration, device_alive: Option<bool>) -> StallAction {
    if idle <= STALL_TIMEOUT {
        return StallAction::Wait;
    }
    if device_alive.unwrap_or(true) {
        StallAction::IdleHold
    } else {
        StallAction::Rebuild
    }
}

/// 这次超时到底**需不需要**去查默认设备。
///
/// # 为什么单独一个判据（性能修复）
///
/// 调用点是 `stall_action(last_packet_at.elapsed(), default_render_device_still(..))` ——
/// 那是一个**函数实参**，所以无论要不要用都会先求值。而
/// [`crate::capture::default_render_device_still`] 每次都要
/// `DeviceEnumerator::new()` + `get_default_device()` + `get_id()` + `get_state()`，
/// 是四次 COM 调用（含一次设备枚举，要几毫秒）。
///
/// 后果：静音时 `wait` 每 500 ms 超时一次，于是**每 500 ms 跑一遍设备枚举**，
/// 而 `stall_action` 在 `idle <= STALL_TIMEOUT` 时**直接返回 `Wait`、根本不用那个结果**——
/// 前 3 次查询（1.5 秒内的全部）纯属浪费。真机实测音频线程在系统静音时
/// 仍占 **1.04%** 单核，这就是主要来源。
///
/// 判据必须与 [`stall_action`] 里的第一道分支**严格一致**：只在它会去看设备时才查。
pub fn needs_device_check(idle: Duration) -> bool {
    idle > STALL_TIMEOUT
}

/// 「端点存活但长期没数据」是否该重建一次自救。
///
/// 抽成纯函数的原因同 [`stall_action`]：循环体碰设备，无法在单测里跑。
///
/// `rebuilds` 是**已经因空闲而重建过几次**（不是 `consecutive_idle` 本身）——
/// 每多失败一次，阈值翻倍，上限 [`IDLE_REBUILD_MAX_MULTIPLIER`] 倍。
/// 见 [`IDLE_REBUILD_AFTER`] 的注释：固定阈值会变成每 61 秒一次的永久重建循环。
pub fn idle_needs_rebuild(consecutive_idle: u64, rebuilds: u32) -> bool {
    idle_needs_rebuild_with(consecutive_idle, rebuilds, IDLE_REBUILD_AFTER)
}

/// 同 [`idle_needs_rebuild`]，但首次阈值可指定：端点 loopback 用 [`IDLE_REBUILD_AFTER`]（40 次），
/// 进程环回用 [`PROCESS_LOOPBACK_IDLE_REBUILD_AFTER`]（8 次）；指数退避与上限相同。
pub fn idle_needs_rebuild_with(consecutive_idle: u64, rebuilds: u32, first_threshold: u64) -> bool {
    // 2^rebuilds，但夹到上限（避免 u64 溢出）。
    let mult = 1u64
        .checked_shl(rebuilds.min(8))
        .unwrap_or(IDLE_REBUILD_MAX_MULTIPLIER)
        .min(IDLE_REBUILD_MAX_MULTIPLIER);
    consecutive_idle >= first_threshold.saturating_mul(mult)
}

/// 某种采集目标的空闲自愈首次阈值（单位：次空闲判定，每次 ~1.5 s）。
pub fn idle_rebuild_threshold_for(target: CaptureTarget) -> u64 {
    if target.is_process_loopback() {
        PROCESS_LOOPBACK_IDLE_REBUILD_AFTER
    } else {
        IDLE_REBUILD_AFTER
    }
}

/// 采集线程主循环。
///
/// 结构：不活动睡眠 → 检查期望源/PID（变了作废旧会话与决策）→ 纯决策计划
/// （`CurrentMedia` 缺 PID/进程退出直接回落）→ 没会话就打开（进程环回失败立即回落当前设备）
/// → 以 ≤50 ms 切片等事件（每片查 active/shutdown/设置 generation）→ 超时看门狗
/// （端点 loopback 沿用 `stall_action`；进程环回不看端点、空闲阈值更短且指数退避）
/// → 有事件则排空包推环形缓冲。
fn capture_loop(
    mut prod: impl Producer<Item = f32>,
    active: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    sample_rate: Arc<AtomicU32>,
    shared: Arc<Shared>,
) {
    use wasapi::initialize_mta;
    // MTA：loopback 与设备枚举都在这个线程上，不能让 COM 跟着主线程的 STA 跑。
    // `initialize_mta()` 返回 `HRESULT`，用 `.ok()` 转成 Result（`S_FALSE`「已初始化」也算成功）。
    if let Err(e) = initialize_mta().ok() {
        tracing::warn!("音频线程 COM 初始化失败（{e}），频谱不可用");
        return;
    }
    let _mmcss = boost_thread_priority();
    let self_pid = std::process::id();

    let mut session: Option<CaptureSession> = None;
    // 当前生效的决策计划；`None` ⇒ 下次循环重新决策。
    let mut effective: Option<CapturePlan> = None;
    // 上次读到并已据此建立会话的期望（源, PID）；变化 ⇒ 旧会话与新请求不匹配。
    let mut request_key: Option<(SpectrumCaptureSource, Option<u32>)> = None;
    // 打开失败后的退避截止时刻（按 50 ms 切片等待，期间仍能响应暂停/切源/关机）。
    let mut retry_after = Instant::now();
    let mut last_packet_at = Instant::now();
    let mut idle_stalls: u64 = 0;
    let mut idle_rebuilds: u32 = 0;
    let mut scratch: Vec<f32> = Vec::with_capacity(16_384);

    while !shutdown.load(Ordering::Relaxed) {
        // ---- 不活动：关闭会话（不碰设备、不读包），≤50 ms 切片睡 ----
        if !active.load(Ordering::Relaxed) {
            if session.take().is_some() {
                tracing::debug!("音频采集暂停（频谱不可见）");
                // 用「当前设置」而不是旧计划发布关闭状态：暂停瞬间若主线程已切源/改 PID，
                // 旧计划不能把主线程刚发布的待生效状态覆盖回去。
                publish_plan_for_current_settings(&shared, self_pid);
                idle_stalls = 0;
                idle_rebuilds = 0;
            }
            thread::sleep(INACTIVE_WAKE_SLICE);
            continue;
        }

        // ---- 期望采集源 / 媒体 PID 变了：先丢掉旧会话，再按新请求从零开始 ----
        let settings = shared.settings();
        let key = (settings.capture_source, settings.media_pid);
        if request_key != Some(key) {
            request_key = Some(key);
            session = None;
            effective = None;
            idle_stalls = 0;
            idle_rebuilds = 0;
            retry_after = Instant::now();
            tracing::info!(
                source = settings.capture_source.as_str(),
                media_pid = ?settings.media_pid,
                "采集源请求变更，重建采集会话"
            );
        }

        // ---- 还没有计划：按期望源 + PID 纯决策；CurrentMedia 缺 PID/进程退出 ⇒ 立即回落 ----
        if effective.is_none() {
            let planned = plan_for_settings(settings, self_pid);
            if let Some(reason) = planned.fallback_reason {
                tracing::info!(
                    requested = settings.capture_source.as_str(),
                    reason = reason.as_str(),
                    "采集源不可用，使用当前设备"
                );
            }
            effective = Some(planned);
        }
        let plan =
            effective.unwrap_or_else(|| plan_capture_source(SpectrumCaptureSource::CurrentDevice, None, self_pid));

        // ---- 没会话就（重）开；退避期间按 ≤50 ms 切片醒来，仍能响应暂停/切源/关机 ----
        if session.is_none() {
            let now = Instant::now();
            if now < retry_after {
                let remaining = retry_after.saturating_duration_since(now);
                thread::sleep(remaining.min(Duration::from_millis(WAKE_SLICE_MS as u64)));
                continue;
            }
            match CaptureSession::open_source(plan.target) {
                Ok(s) => {
                    // 打开期间请求又变了：丢弃这次会话，外圈按新请求重来（不发布过期状态）。
                    let latest = shared.settings();
                    if (latest.capture_source, latest.media_pid) != key {
                        continue;
                    }
                    sample_rate.store(s.format().sample_rate, Ordering::Relaxed);
                    tracing::info!(
                        sample_rate = s.format().sample_rate,
                        channels = s.format().channels,
                        bits = s.format().valid_bits,
                        float = s.format().is_float,
                        process_loopback = s.is_process_loopback(),
                        active_pid = ?plan.target.pid(),
                        fallback = ?plan.fallback_reason.map(|r| r.as_str()),
                        "音频采集已恢复"
                    );
                    last_packet_at = Instant::now();
                    idle_stalls = 0;
                    // 注意：不清 idle_rebuilds —— 空闲自愈重建后的退避要延续，只有真正收到数据才归零。
                    session = Some(s);
                    publish_capture_state(&shared, Some(plan), true);
                }
                Err(e) => {
                    if plan.target.is_process_loopback() {
                        // 进程环回打开失败（PID 刚退出 / 权限不足 / 系统不支持…）：
                        // 立即回落当前设备并记录原因；requested 仍是用户期望的源。
                        let fallback =
                            fallback_to_current_device(plan, CaptureFallbackReason::ProcessLoopbackOpenFailed);
                        tracing::warn!(
                            error = %e,
                            requested = plan.requested.as_str(),
                            "进程环回打开失败，自动回落当前设备"
                        );
                        effective = Some(fallback);
                        retry_after = Instant::now();
                        publish_capture_state(&shared, Some(fallback), false);
                    } else {
                        // 当前设备也打不开：记录降级原因，退避后重试。
                        let degraded = CapturePlan {
                            fallback_reason: Some(CaptureFallbackReason::CurrentDeviceOpenFailed),
                            ..plan
                        };
                        tracing::warn!(
                            error = %e,
                            "打开 WASAPI loopback 失败：{}ms 后重试",
                            REBUILD_BACKOFF.as_millis()
                        );
                        effective = Some(degraded);
                        publish_capture_state(&shared, Some(degraded), false);
                        retry_after = Instant::now() + REBUILD_BACKOFF;
                    }
                    continue;
                }
            }
        }

        // ---- 等事件：一个 EVENT_TIMEOUT_MS 周期切成 ≤50 ms 切片 ----
        let gen_seen = shared.generation();
        let mut signaled = false;
        {
            let Some(s) = session.as_ref() else { continue };
            let mut waited_ms = 0u32;
            while waited_ms < EVENT_TIMEOUT_MS {
                if shutdown.load(Ordering::Relaxed)
                    || !active.load(Ordering::Relaxed)
                    || shared.generation() != gen_seen
                {
                    break;
                }
                let slice = WAKE_SLICE_MS.min(EVENT_TIMEOUT_MS - waited_ms);
                if s.wait(slice) {
                    signaled = true;
                    break;
                }
                waited_ms += slice;
            }
        }
        if shutdown.load(Ordering::Relaxed) || !active.load(Ordering::Relaxed) || shared.generation() != gen_seen {
            // 关机 / 暂停 / 任意设置变更：回外圈重新决策。
            // 若只是分析参数（灵敏度等）变了：request key 与计划都没变，会话保留，继续等事件。
            continue;
        }

        if !signaled {
            // 超时：看门狗。空闲判定 / 设备切换逻辑与旧实现一致（见 `stall_action`、`needs_device_check`）。
            let idle = last_packet_at.elapsed();
            // CurrentMedia：超时周期里顺便确认媒体进程是否已退出；退出 ⇒ 立即回落当前设备。
            if let CaptureTarget::ProcessLoopback {
                pid,
                include_tree: true,
            } = plan.target
                && needs_device_check(idle)
                && process_alive(pid) == Some(false)
            {
                let fallback = fallback_to_current_device(plan, CaptureFallbackReason::MediaProcessExited);
                tracing::warn!(media_pid = pid, "当前媒体应用进程已退出，回落当前设备");
                session = None;
                effective = Some(fallback);
                retry_after = Instant::now();
                idle_stalls = 0;
                idle_rebuilds = 0;
                publish_capture_state(&shared, Some(fallback), false);
                continue;
            }
            let device_alive = if needs_device_check(idle) {
                if plan.target.is_process_loopback() {
                    // 进程环回没有端点生命周期：设备切换 / 拔插不需要重建会话；
                    // 只由「长时间无数据」的空闲自愈负责重建（阈值见 PROCESS_LOOPBACK_IDLE_REBUILD_AFTER）。
                    None
                } else {
                    let Some(s) = session.as_ref() else { continue };
                    crate::capture::default_render_device_still(s.device_id())
                }
            } else {
                None
            };
            match stall_action(idle, device_alive) {
                StallAction::Wait => {}
                StallAction::IdleHold => {
                    idle_stalls = idle_stalls.saturating_add(1);
                    if idle_stalls == 1 || idle_stalls.is_multiple_of(60) {
                        tracing::debug!(
                            elapsed_ms = last_packet_at.elapsed().as_millis(),
                            idle_stalls,
                            process_loopback = plan.target.is_process_loopback(),
                            "loopback 暂无数据（端点仍存活 / 进程环回无端点），保持会话"
                        );
                    }
                    last_packet_at = Instant::now();
                    let threshold = idle_rebuild_threshold_for(plan.target);
                    if idle_needs_rebuild_with(idle_stalls, idle_rebuilds, threshold) {
                        idle_rebuilds = idle_rebuilds.saturating_add(1);
                        tracing::info!(
                            idle_stalls,
                            idle_rebuilds,
                            process_loopback = plan.target.is_process_loopback(),
                            "loopback 长时间无数据，重建一次会话自救（下次阈值翻倍）"
                        );
                        idle_stalls = 0;
                        session = None;
                        publish_capture_state(&shared, Some(plan), false);
                        // 空闲自愈立即重开，不等 REBUILD_BACKOFF；若重开失败再进入正常退避。
                        retry_after = Instant::now();
                    }
                }
                StallAction::Rebuild => {
                    tracing::warn!(
                        elapsed_ms = last_packet_at.elapsed().as_millis(),
                        "loopback 超过 {STALL_TIMEOUT:?} 没有数据且默认端点已变化，重建采集会话"
                    );
                    session = None;
                    publish_capture_state(&shared, Some(plan), false);
                    retry_after = Instant::now();
                }
            }
            continue;
        }

        // ---- 读一包（可能一次事件后有多包，循环读到空为止） ----
        let mut read_error: Option<String> = None;
        loop {
            scratch.clear();
            let Some(s) = session.as_mut() else { break };
            match s.read_into(&mut scratch) {
                Ok(0) => break,
                Ok(_) => {
                    last_packet_at = Instant::now();
                    idle_stalls = 0;
                    // 收到数据就把退避归零：下次静音重新从首次阈值开始。
                    idle_rebuilds = 0;
                    // 溢出不阻塞：丢最旧的数据也不让采集线程等分析线程。
                    let pushed = prod.push_slice(&scratch);
                    if pushed < scratch.len() {
                        tracing::debug!(dropped = scratch.len() - pushed, "环形缓冲已满，丢弃最旧的音频样本");
                    }
                }
                Err(e) => {
                    read_error = Some(e.to_string());
                    break;
                }
            }
        }
        if let Some(err) = read_error {
            tracing::warn!("读取 loopback 数据失败：{err}；重建采集会话");
            session = None;
            publish_capture_state(&shared, Some(plan), false);
            retry_after = Instant::now() + REBUILD_BACKOFF;
        }
    }

    if let Some(mut s) = session {
        s.stop();
    }
    if let Some(h) = _mmcss {
        revert_mmcss(h);
    }
    tracing::debug!("音频采集线程退出");
}

/// 采集线程向共享状态发布实际采集状态。
fn publish_capture_state(shared: &Shared, plan: Option<CapturePlan>, session_open: bool) {
    shared.publish_runtime(CaptureRuntime::from_plan(plan, session_open));
}

/// 按当前设置发布一份「待生效」状态（会话未打开）。
///
/// generation 前后一致性检查：若读取设置后主线程又改了设置，就重读，避免用旧计划
/// 覆盖主线程刚发布的新待生效状态。
fn publish_plan_for_current_settings(shared: &Shared, self_pid: u32) {
    for _ in 0..8 {
        let generation = shared.generation();
        let settings = shared.settings();
        if shared.generation() != generation {
            continue;
        }
        let plan = plan_for_settings(settings, self_pid);
        shared.publish_runtime(CaptureRuntime::from_plan(Some(plan), false));
        return;
    }
}

/// 按期望设置做一次完整计划（`CurrentMedia` 额外检查媒体进程是否还活着）。
fn plan_for_settings(settings: WorkerSettings, self_pid: u32) -> CapturePlan {
    let planned = plan_capture_source(settings.capture_source, settings.media_pid, self_pid);
    if planned.requested == SpectrumCaptureSource::CurrentMedia
        && !planned.is_fallback()
        && let CaptureTarget::ProcessLoopback { pid, .. } = planned.target
    {
        return apply_media_liveness(planned, process_alive(pid));
    }
    planned
}

/// 分析线程主循环。
#[allow(clippy::too_many_arguments)]
fn analyze_loop(
    mut cons: impl Consumer<Item = f32>,
    tx: crossbeam_channel::Sender<Bars>,
    active: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    produced: Arc<AtomicU64>,
    fft_size_out: Arc<AtomicU32>,
    sample_rate_in: Arc<AtomicU32>,
    shared: Arc<Shared>,
) {
    // 先按共享设置建一个默认采样率的分析器；采集线程报上真实采样率后再重建。
    let initial = shared.settings();
    let mut analyzer = Analyzer::new_with_config(
        48_000,
        initial.band_count as usize,
        AnalyzerConfig {
            sensitivity_percent: initial.sensitivity_percent,
            sample_hz: initial.sample_hz,
            relative_gain: initial.relative_gain,
        }
        .clamped(),
    );
    fft_size_out.store(analyzer.fft_size() as u32, Ordering::Relaxed);
    let mut applied_rate = 48_000u32;
    let mut applied_count = analyzer.band_count();
    let mut applied_config = analyzer.config();
    let mut buf: Vec<f32> = vec![0.0; POP_CHUNK];
    let mut last_analyze = Instant::now();
    let mut was_active = true;
    let mut need_resume_reset = false;

    while !shutdown.load(Ordering::Relaxed) {
        let now_active = active.load(Ordering::Relaxed);

        if was_active && !now_active {
            // 活动 → 暂停：清状态并立即输出一帧全零（AC-4.1）。
            // （`set_active(false)` 本身还会同步清通道并补一帧静音，双保险。）
            analyzer.reset();
            let _ = tx.try_send(analyzer.silent());
            need_resume_reset = true;
        } else if !was_active && now_active {
            // 暂停 → 恢复：除 reset 外还要丢弃环形缓冲里暂停前/暂停期间的陈旧样本（见下）。
            need_resume_reset = true;
        }
        was_active = now_active;

        if !now_active {
            // 暂停：不 pop、不 push、不 FFT、不写 produced。只低频醒来查 active / shutdown。
            thread::sleep(INACTIVE_WAKE_SLICE);
            continue;
        }

        if need_resume_reset {
            analyzer.reset();
            // 丢掉环形缓冲里的陈旧样本：暂停期间采集线程最多还有 ≤50 ms 才关掉会话，
            // 那些包以及暂停前没来得及取的包绝不能在恢复后算成「当前音频」闪一下旧电平。
            while cons.pop_slice(&mut buf) > 0 {}
            last_analyze = Instant::now();
            need_resume_reset = false;
        }

        // 读取本刻设置（与采集线程同一份 Shared；锁只在短暂检查点持有）。
        let settings = shared.settings();
        let wanted_count = clamp_band_count(settings.band_count as usize);
        let wanted_config = AnalyzerConfig {
            sensitivity_percent: settings.sensitivity_percent,
            sample_hz: settings.sample_hz,
            relative_gain: settings.relative_gain,
        }
        .clamped();

        // 采样率变了（设备切换 / 换成固定 48k 的进程环回）⇒ 重建分析器，避免用旧频率轴解释新数据。
        let current_rate = sample_rate_in.load(Ordering::Relaxed);
        if current_rate != 0 && current_rate != applied_rate {
            analyzer = Analyzer::new_with_config(current_rate, wanted_count, wanted_config);
            applied_rate = current_rate;
            applied_count = analyzer.band_count();
            applied_config = analyzer.config();
            fft_size_out.store(analyzer.fft_size() as u32, Ordering::Relaxed);
            tracing::info!(
                sample_rate = current_rate,
                fft_size = analyzer.fft_size(),
                "频谱参数已按新采样率重建"
            );
        } else {
            // 柱数变了（设置变更）⇒ 不重建 FFT，只重算映射（相对增益参考/平滑/峰值随之复位）。
            if wanted_count != applied_count {
                analyzer.set_band_count(wanted_count);
                applied_count = analyzer.band_count();
            }
            // 灵敏度 / 采样频率 / 相对增益变了：更新配置（均即时可调，不重建 FFT）。
            if wanted_config != applied_config {
                analyzer.set_config(wanted_config);
                applied_config = analyzer.config();
            }
        }

        // 排空环形缓冲
        //
        // **必须先 resize**：`pop_slice` 按 `elems.len()` 决定最多弹出多少个，
        // 而 `buf.clear()` 之后 `Vec` 的长度是 0 —— 直接传 `&mut buf` 会得到
        // 「每次弹 0 个」，分析器永远拿不到样本、柱子永远是 0。
        buf.resize(POP_CHUNK, 0.0);
        let got = cons.pop_slice(&mut buf);
        if got > 0 {
            analyzer.push(&buf[..got]);
        }

        // 节拍来自采样频率设置（5–30 Hz）；改变后下一帧起使用新间隔。
        let interval = analyzer.nominal_interval();
        let elapsed = last_analyze.elapsed();
        if elapsed >= interval {
            // 用实际经过时间做时间基衰减 / 峰值保持：20 Hz（dt≈50 ms）与旧版逐帧常量完全一致，
            // 5 Hz 时每帧 dt≈200 ms 衰减/回落更多，30 Hz 时更少 —— 真实时间行为一致。
            let dt = elapsed.max(Duration::from_millis(1));
            last_analyze = Instant::now();
            // 有新的已填充窗口就 FFT 并推进平滑/峰值；没有新样本（或样本还不够一窗）
            // 走 analyze_with_dt 的陈旧帧路径：静默超过 STALE_SILENCE_TIMEOUT(200ms) 后自动衰减到全零。
            let bars = analyzer.analyze_with_dt(dt);
            // 有界通道：满了就丢弃新帧，绝不阻塞音频线程（latest() 取最后一帧）。
            let _ = tx.try_send(bars);
            produced.store(analyzer.frames(), Ordering::Relaxed);
        } else {
            // 睡到下一帧该到的时刻，但每次最多睡 ANALYZE_WAKE_SLICE(25 ms)：
            // 暂停 / 灵敏度 / 采样频率 / 柱数 / 相对增益的变更最迟 ~25 ms 被看到。
            let remain = interval.saturating_sub(elapsed);
            thread::sleep(remain.min(ANALYZE_WAKE_SLICE).max(Duration::from_millis(1)));
        }
    }
    tracing::debug!("音频分析线程退出");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 常量必须与既定设计值一致。
    #[test]
    fn constants_match_adr() {
        assert_eq!(RING_CAPACITY, 96_000);
        assert_eq!(EVENT_TIMEOUT_MS, 500);
        assert_eq!(STALL_TIMEOUT, Duration::from_millis(1500));
        // 看门狗上界：判定 + 退避 + 重建 < AC-4.6 的 5 秒
        let worst = STALL_TIMEOUT + REBUILD_BACKOFF + Duration::from_millis(300);
        assert!(worst < Duration::from_secs(5), "恢复上界 {worst:?} 超过 AC-4.6 的 5 秒");
    }

    /// 看门狗三分支：容忍期内不动、端点存活则保持、端点没了则重建。
    ///
    /// 这组断言钉住的是真机上的一个实际缺陷：静音（系统全局没有音频在播）时
    /// loopback 一个事件都不给，旧实现每 1.5 s 重建一次，114 秒重建了 74 次。
    #[test]
    fn stall_action_separates_idle_from_device_loss() {
        let within = STALL_TIMEOUT - Duration::from_millis(1);
        let beyond = STALL_TIMEOUT + Duration::from_millis(1);

        // 还在容忍期内：无论设备死活都不动。
        assert_eq!(stall_action(within, Some(true)), StallAction::Wait);
        assert_eq!(stall_action(within, Some(false)), StallAction::Wait);
        assert_eq!(stall_action(within, None), StallAction::Wait);

        // 超时 + 端点存活 ⇒ 系统空闲，保持会话（不重建）。
        assert_eq!(stall_action(beyond, Some(true)), StallAction::IdleHold);

        // 超时 + 端点没了 ⇒ 必须重建。
        assert_eq!(stall_action(beyond, Some(false)), StallAction::Rebuild);

        // 超时 + 查询失败 ⇒ 保守当作存活，宁可等也不扔会话。
        assert_eq!(stall_action(beyond, None), StallAction::IdleHold);
    }

    /// 空闲自愈的阈值：不能太早（否则又变成刷屏重建），也不能永远不重建
    /// （否则静音之后永久没有频谱）。
    #[test]
    fn idle_self_heal_has_an_upper_bound() {
        // 第一次自愈：`rebuilds = 0` ⇒ 倍数 1。
        assert!(!idle_needs_rebuild(0, 0));
        assert!(!idle_needs_rebuild(IDLE_REBUILD_AFTER - 1, 0));
        assert!(idle_needs_rebuild(IDLE_REBUILD_AFTER, 0));
        assert!(idle_needs_rebuild(IDLE_REBUILD_AFTER + 1, 0));
        // 阈值 × 判定周期必须远大于旧实现的 1.5 秒，否则等于没修。
        let seconds = (IDLE_REBUILD_AFTER as f64) * STALL_TIMEOUT.as_secs_f64();
        assert!(seconds >= 30.0, "空闲自愈周期 {seconds}s 太短，等于刷屏重建");
    }

    /// **核心**：每自愈失败一次，下次阈值翻倍。
    ///
    /// # 这条在防什么
    ///
    /// 用固定阈值会变成永久重建循环：静音时每 61 秒重开一次 `CaptureSession::open_source(...)`，
    /// 而这次重建**什么都没改变**（系统还是没在播）。真机实测日志里 30 分钟
    /// 出现 30 次自救，音频线程静音时 0.69% 单核花在这上面。
    #[test]
    fn idle_self_heal_backs_off_exponentially() {
        // 第 1 次（rebuilds=0）：40 次后触发。
        assert!(!idle_needs_rebuild(IDLE_REBUILD_AFTER - 1, 0));
        assert!(idle_needs_rebuild(IDLE_REBUILD_AFTER, 0));
        // 第 2 次（rebuilds=1）：80 次后触发 —— 40 次已经不够了。
        assert!(
            !idle_needs_rebuild(IDLE_REBUILD_AFTER, 1),
            "第二次自救的阈值必须翻倍，否则还是每 61 秒重建一次"
        );
        assert!(idle_needs_rebuild(IDLE_REBUILD_AFTER * 2, 1));
        // 第 3 次（rebuilds=2）：160 次。
        assert!(!idle_needs_rebuild(IDLE_REBUILD_AFTER * 2, 2));
        assert!(idle_needs_rebuild(IDLE_REBUILD_AFTER * 4, 2));
    }

    /// 退避有上限：不能翻到「几小时才发现」的地步。
    ///
    /// 真的卡住时用户等不了几小时 —— 那时早就以为频谱坏了。
    #[test]
    fn idle_self_heal_backoff_is_capped() {
        let huge = IDLE_REBUILD_AFTER * IDLE_REBUILD_MAX_MULTIPLIER;
        // 远超上限的次数：阈值仍是 `IDLE_REBUILD_AFTER × IDLE_REBUILD_MAX_MULTIPLIER`。
        assert!(idle_needs_rebuild(huge, 20), "到上限后必须能触发");
        assert!(!idle_needs_rebuild(huge - 1, 20), "上限之外不该再翻倍");
        // 上界换算成时间必须仍在「可发现」范围内（约 16 分钟）。
        let worst = (huge as f64) * STALL_TIMEOUT.as_secs_f64();
        assert!(worst <= 1200.0, "退避上限 {worst}s 太长，卡住时发现不了");
    }

    /// `AudioWorker::spawn` 之后 `latest()` 必须是非阻塞的、且能拿到帧。
    ///
    /// 这条测试**不需要真实声卡**：即使设备打不开，分析线程仍会因 `active` 变化
    /// 或超时产出静音帧；我们只断言「不 panic、不阻塞、类型正确」。
    ///
    /// 注意：不依赖特定时序，因此只验证「多次调用 latest() 不会挂住」。
    #[test]
    fn worker_spawn_and_poll_is_non_blocking() {
        let Ok(mut w) = AudioWorker::spawn(crate::bands::BAND_COUNT_DEFAULT) else {
            // 线程起不来（极少见）时跳过，但不能静默：把原因记下来。
            eprintln!("跳过：音频线程无法启动（环境限制）");
            return;
        };
        // 立刻轮询若干次，必须在毫秒级返回。
        let t0 = Instant::now();
        for _ in 0..50 {
            let _ = w.latest();
            let _ = w.summary();
        }
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "latest() 必须非阻塞，实际 {:?}",
            t0.elapsed()
        );
        w.shutdown();
    }

    /// 柱数设置会夹取。
    #[test]
    fn set_band_count_clamps() {
        let Ok(w) = AudioWorker::spawn(crate::bands::BAND_COUNT_DEFAULT) else {
            return;
        };
        w.set_band_count(0);
        assert_eq!(w.band_count(), 9);
        w.set_band_count(100);
        assert_eq!(w.band_count(), 32);
    }

    /// 活动开关必须能立即读到。
    #[test]
    fn active_toggle_roundtrip() {
        let Ok(w) = AudioWorker::spawn(crate::bands::BAND_COUNT_DEFAULT) else {
            return;
        };
        assert!(w.is_active());
        w.set_active(false);
        assert!(!w.is_active());
        w.set_active(true);
        assert!(w.is_active());
    }

    // ---------- 设备查询的门控（性能修复） ----------

    /// **核心**：容忍期内**不许**去查设备。
    ///
    /// # 这条在防什么
    ///
    /// 调用点原来把 `default_render_device_still(..)` 写成 `stall_action` 的**实参**，
    /// 于是无论要不要用都会先求值 —— 而它是四次 COM 调用（含设备枚举）。
    /// 静音时 `wait` 每 500 ms 超时一次 ⇒ **每 500 ms 白跑一遍设备枚举**，
    /// 而前 3 次（1.5 秒内）的结果直接被 `Wait` 分支丢掉。
    ///
    /// 真机实测：系统静音时音频线程仍占 1.04% 单核，这是主要来源。
    #[test]
    fn device_check_is_skipped_inside_the_tolerance_window() {
        // 容忍期内（含边界）一律不查。
        assert!(!needs_device_check(Duration::ZERO));
        assert!(!needs_device_check(Duration::from_millis(500)));
        assert!(!needs_device_check(Duration::from_millis(1400)));
        assert!(
            !needs_device_check(STALL_TIMEOUT),
            "恰好等于 STALL_TIMEOUT 时 `stall_action` 仍返回 Wait，不该查设备"
        );
        // 超过才查。
        assert!(needs_device_check(STALL_TIMEOUT + Duration::from_millis(1)));
        assert!(needs_device_check(Duration::from_secs(5)));
    }

    /// `needs_device_check` 的分界必须与 `stall_action` 的 `Wait` 分支**严格一致**。
    ///
    /// 两者一旦分叉，会出现「查了设备但没用」或更糟的「该查时没查，把好会话扔掉」。
    #[test]
    fn device_check_boundary_matches_stall_action() {
        for ms in [0u64, 500, 1499, 1500, 1501, 3000] {
            let idle = Duration::from_millis(ms);
            let is_wait = stall_action(idle, None) == StallAction::Wait;
            assert_eq!(
                needs_device_check(idle),
                !is_wait,
                "idle={ms}ms 处两个判据分叉了（stall_action 说 Wait={is_wait}）"
            );
        }
    }

    // ---------- 批次 2：设置热更新 / 采集源 / 回落 / 暂停 ----------

    fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if cond() {
                return true;
            }
            if Instant::now() >= deadline {
                return cond();
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// 等待片必须远小于旧 500 ms 事件超时；采集线程一次「超时周期」仍是 500 ms。
    #[test]
    fn wake_slices_are_short_but_watchdog_cadence_is_unchanged() {
        assert_eq!(EVENT_TIMEOUT_MS, 500, "事件超时/看门狗节拍不变");
        assert_eq!(EVENT_TIMEOUT_MS % WAKE_SLICE_MS, 0, "500 ms 必须能整切成等待片");
        // 纯常量断言：放进 const 块在编译期求值。
        const {
            assert!(WAKE_SLICE_MS <= 50, "采集线程等待片应 ≤50 ms");
        }
        assert!(
            INACTIVE_WAKE_SLICE <= Duration::from_millis(50),
            "暂停时恢复延迟应 ≤50 ms"
        );
        assert!(
            ANALYZE_WAKE_SLICE <= Duration::from_millis(25),
            "分析线程热更新/暂停响应应 ≤25 ms"
        );
        let worst_hot_update = Duration::from_millis(WAKE_SLICE_MS as u64)
            .max(INACTIVE_WAKE_SLICE)
            .max(ANALYZE_WAKE_SLICE);
        assert!(
            worst_hot_update * 2 <= Duration::from_millis(100),
            "设置变更/暂停最坏响应预算应 ≤100 ms"
        );
    }

    /// 默认 WorkerSettings 必须与旧 `Analyzer::new` 行为一致；越界值在进入线程前夹好。
    #[test]
    fn worker_settings_default_is_legacy_and_clamps() {
        let d = WorkerSettings::default();
        assert_eq!(d.band_count as usize, BAND_COUNT_DEFAULT);
        assert_eq!(d.sensitivity_percent, 100);
        assert_eq!(d.sample_hz, SPECTRUM_SAMPLE_HZ_DEFAULT);
        assert_eq!(d.sample_hz, 20);
        assert!(!d.relative_gain, "相对增益默认关：新效果默认保持现在观感");
        assert_eq!(d.capture_source, SpectrumCaptureSource::CurrentDevice);
        assert_eq!(d.media_pid, None);

        let c = WorkerSettings {
            band_count: 0,
            sensitivity_percent: 0,
            sample_hz: 255,
            relative_gain: true,
            capture_source: SpectrumCaptureSource::AllApps,
            media_pid: Some(77),
        }
        .clamped();
        assert_eq!(c.band_count, 9);
        assert_eq!(c.sensitivity_percent, 10);
        assert_eq!(c.sample_hz, 30);
        assert!(c.relative_gain);
        assert_eq!(c.capture_source, SpectrumCaptureSource::AllApps);
        assert_eq!(c.media_pid, Some(77));

        // 灵敏度上限 150：150 被接受，151 / 更大夹到 150；100 仍是默认（0 dB 旧观感）。
        for (input, expected) in [
            (100u8, 100u8),
            (101, 101),
            (149, 149),
            (150, 150),
            (151, 150),
            (255, 150),
        ] {
            let clamped = WorkerSettings {
                sensitivity_percent: input,
                ..Default::default()
            }
            .clamped();
            assert_eq!(
                clamped.sensitivity_percent, expected,
                "WorkerSettings 灵敏度 {input}% 应夹到 {expected}%"
            );
        }
        let from_150 = WorkerSettings::from_spectrum(&SpectrumConfig {
            sensitivity_percent: 150,
            ..Default::default()
        });
        assert_eq!(from_150.sensitivity_percent, 150, "from_spectrum 应接受 150%");
        let from_255 = WorkerSettings::from_spectrum(&SpectrumConfig {
            sensitivity_percent: 255,
            ..Default::default()
        });
        assert_eq!(from_255.sensitivity_percent, 150, "from_spectrum 应把越界值夹到 150%");
        assert_eq!(d.sensitivity_percent, 100, "默认灵敏度仍为 100%");
    }

    /// 进程环回的决策纯函数：AllApps 排除自身进程树；CurrentMedia 用媒体 PID 树；
    /// 缺 PID / 自身 PID / 已退出 ⇒ 立即回落当前设备并保留 requested 与原因。
    #[test]
    fn capture_plan_decisions_for_all_sources() {
        let self_pid = 4242u32;
        let media_pid = 5151u32;

        // CurrentDevice：旧默认行为，普通端点 loopback。
        let device = plan_for_settings(
            WorkerSettings {
                capture_source: SpectrumCaptureSource::CurrentDevice,
                ..Default::default()
            },
            self_pid,
        );
        assert_eq!(device.requested, SpectrumCaptureSource::CurrentDevice);
        assert_eq!(device.target, CaptureTarget::CurrentDevice);
        assert!(!device.is_fallback());
        assert_eq!(device.active_source(), SpectrumCaptureSource::CurrentDevice);
        assert_eq!(device.target.pid(), None);

        // AllApps：进程环回（exclude-tree，pid = 自身）——排除 Meowody 自身。
        let all = plan_for_settings(
            WorkerSettings {
                capture_source: SpectrumCaptureSource::AllApps,
                ..Default::default()
            },
            self_pid,
        );
        assert_eq!(all.requested, SpectrumCaptureSource::AllApps);
        assert_eq!(
            all.target,
            CaptureTarget::ProcessLoopback {
                pid: self_pid,
                include_tree: false
            }
        );
        assert!(!all.is_fallback(), "AllApps 不依赖媒体 PID，不应预判回落");
        assert_eq!(all.active_source(), SpectrumCaptureSource::AllApps);
        assert_eq!(all.target.pid(), Some(self_pid));

        // CurrentMedia：进程环回（include-tree，pid = 媒体 PID）——纯目标映射。
        let media = plan_capture_source(SpectrumCaptureSource::CurrentMedia, Some(media_pid), self_pid);
        assert_eq!(media.requested, SpectrumCaptureSource::CurrentMedia);
        assert_eq!(
            media.target,
            CaptureTarget::ProcessLoopback {
                pid: media_pid,
                include_tree: true
            }
        );
        assert!(!media.is_fallback());
        assert_eq!(media.active_source(), SpectrumCaptureSource::CurrentMedia);
        assert_eq!(media.target.pid(), Some(media_pid));
        // worker 的完整计划还会查媒体进程存活：死 PID ⇒ 立即回落当前设备（原因 MediaProcessExited）。
        let dead_pid = u32::MAX - 1;
        let exited = plan_for_settings(
            WorkerSettings {
                capture_source: SpectrumCaptureSource::CurrentMedia,
                media_pid: Some(dead_pid),
                ..Default::default()
            },
            self_pid,
        );
        assert_eq!(exited.requested, SpectrumCaptureSource::CurrentMedia);
        assert_eq!(exited.target, CaptureTarget::CurrentDevice);
        assert_eq!(exited.fallback_reason, Some(CaptureFallbackReason::MediaProcessExited));
        assert_eq!(exited.active_source(), SpectrumCaptureSource::CurrentDevice);

        // CurrentMedia 缺 PID：立即回落当前设备（原因 MissingMediaPid），requested 保持 CurrentMedia。
        for missing in [None, Some(0), Some(self_pid)] {
            let fallback = plan_for_settings(
                WorkerSettings {
                    capture_source: SpectrumCaptureSource::CurrentMedia,
                    media_pid: missing,
                    ..Default::default()
                },
                self_pid,
            );
            assert_eq!(fallback.requested, SpectrumCaptureSource::CurrentMedia);
            assert_eq!(fallback.target, CaptureTarget::CurrentDevice);
            assert_eq!(fallback.fallback_reason, Some(CaptureFallbackReason::MissingMediaPid));
            assert!(fallback.is_fallback());
            assert_eq!(fallback.active_source(), SpectrumCaptureSource::CurrentDevice);
        }

        // 进程环回打开失败 / 媒体进程退出：回落到当前设备，requested 不变。
        let open_failed = fallback_to_current_device(media, CaptureFallbackReason::ProcessLoopbackOpenFailed);
        assert_eq!(open_failed.requested, SpectrumCaptureSource::CurrentMedia);
        assert_eq!(open_failed.target, CaptureTarget::CurrentDevice);
        assert_eq!(
            open_failed.fallback_reason,
            Some(CaptureFallbackReason::ProcessLoopbackOpenFailed)
        );
        let exited = apply_media_liveness(media, Some(false));
        assert_eq!(exited.target, CaptureTarget::CurrentDevice);
        assert_eq!(exited.fallback_reason, Some(CaptureFallbackReason::MediaProcessExited));
        // 仍活着（Some(true) 或查询失败 None）⇒ 保持进程环回。
        assert_eq!(apply_media_liveness(media, Some(true)), media);
        assert_eq!(apply_media_liveness(media, None), media);
        // 被要求回落的计划不会再被存活检查拉回进程环回。
        assert_eq!(apply_media_liveness(open_failed, Some(true)), open_failed);
    }

    /// 进程环回没有端点生命周期：空闲自愈首次阈值更短（约 12 秒），且仍指数退避；
    /// 端点 loopback 的旧阈值（40 次 ≈ 60 秒）不变。
    #[test]
    fn process_loopback_idle_self_heal_is_shorter_but_still_backs_off() {
        let device = CaptureTarget::CurrentDevice;
        let process = CaptureTarget::ProcessLoopback {
            pid: 99,
            include_tree: false,
        };
        assert_eq!(idle_rebuild_threshold_for(device), IDLE_REBUILD_AFTER);
        assert_eq!(idle_rebuild_threshold_for(process), PROCESS_LOOPBACK_IDLE_REBUILD_AFTER);

        let first = PROCESS_LOOPBACK_IDLE_REBUILD_AFTER;
        assert!(!idle_needs_rebuild_with(first - 1, 0, first));
        assert!(idle_needs_rebuild_with(first, 0, first));
        // 第二次阈值翻倍
        assert!(!idle_needs_rebuild_with(first * 2 - 1, 1, first));
        assert!(idle_needs_rebuild_with(first * 2, 1, first));
        // 封顶 16×
        assert!(idle_needs_rebuild_with(first * 16, 20, first));
        assert!(!idle_needs_rebuild_with(first * 16 - 1, 20, first));

        // 换算成真实时间：进程环回首次自愈必须显著短于当前设备的 ~60 秒，但也不该是几秒就刷屏。
        let process_secs = first as f64 * STALL_TIMEOUT.as_secs_f64();
        let device_secs = IDLE_REBUILD_AFTER as f64 * STALL_TIMEOUT.as_secs_f64();
        assert!(
            (8.0..=30.0).contains(&process_secs),
            "进程环回首次自愈约 12 秒，实际 {process_secs}s"
        );
        assert!(process_secs < device_secs, "进程环回应比端点 loopback 更早自愈");
        assert!(device_secs >= 30.0, "端点 loopback 旧阈值不应被改短");
        // 进程环回首次阈值下，原 40 次阈值依然成立（不会提前触发）。
        assert!(!idle_needs_rebuild_with(first, 0, IDLE_REBUILD_AFTER));
        assert!(idle_needs_rebuild_with(IDLE_REBUILD_AFTER, 0, IDLE_REBUILD_AFTER));
    }

    /// `spawn_with_config` 在采集线程打开设备前就按配置（夹取后）就位；默认源仍为当前设备；
    /// `CurrentMedia` 缺 PID 启动即回落当前设备（不依赖声卡是否可用）；`apply_config` 可热更新回默认。
    #[test]
    fn spawn_with_config_applies_before_capture_and_media_without_pid_falls_back() {
        let cfg = SpectrumConfig {
            band_count: 0,
            sensitivity_percent: 5,
            sample_hz: 99,
            relative_gain: true,
            capture_source: SpectrumCaptureSource::CurrentMedia,
            ..Default::default()
        };
        let Ok(w) = AudioWorker::spawn_with_config(&cfg) else {
            eprintln!("跳过：音频线程无法启动（环境限制）");
            return;
        };
        assert_eq!(w.band_count(), 9);
        assert_eq!(w.sensitivity_percent(), 10);
        assert_eq!(w.sample_hz(), 30);
        assert!(w.relative_gain());
        assert_eq!(w.requested_capture_source(), SpectrumCaptureSource::CurrentMedia);
        assert_eq!(w.media_pid(), None);
        let line = w.summary();
        assert!(
            line.contains("柱数=9")
                && line.contains("灵敏度=10%")
                && line.contains("采样频率=30Hz")
                && line.contains("相对增益=开"),
            "summary 应包含新参数：{line}"
        );
        assert!(line.contains("当前媒体应用"), "summary 应包含采集源诊断：{line}");

        // 缺 PID：无论采集线程是否已经尝试打开，诊断都必须是「回落当前设备」。
        let st = w.capture_status();
        assert_eq!(st.requested, SpectrumCaptureSource::CurrentMedia);
        assert_eq!(st.active, SpectrumCaptureSource::CurrentDevice);
        assert!(st.fallback);
        assert!(
            matches!(
                st.fallback_reason,
                Some(CaptureFallbackReason::MissingMediaPid) | Some(CaptureFallbackReason::CurrentDeviceOpenFailed)
            ),
            "缺 PID 回落的诊断原因应可解释，实际 {:?}",
            st.fallback_reason
        );
        if st.session_open {
            assert_eq!(st.active_pid, None, "回落到当前设备后实际采集 PID 必须是 None");
        }

        // 完整配置热更新回默认：旧参数/期望源恢复。
        w.apply_config(&SpectrumConfig::default());
        assert_eq!(w.band_count(), 14);
        assert_eq!(w.sensitivity_percent(), 100);
        assert_eq!(w.sample_hz(), 20);
        assert!(!w.relative_gain());
        assert_eq!(w.requested_capture_source(), SpectrumCaptureSource::CurrentDevice);
        let st = w.capture_status();
        assert_eq!(st.requested, SpectrumCaptureSource::CurrentDevice);
        assert_eq!(st.active, SpectrumCaptureSource::CurrentDevice);
        assert!(
            !st.fallback || st.fallback_reason == Some(CaptureFallbackReason::CurrentDeviceOpenFailed),
            "切回当前设备后不应残留旧回落原因，实际 {:?}",
            st.fallback_reason
        );

        // 配置里的 enabled 不由音频层处理；source=AllApps 也能经 apply_config 切换。
        w.apply_config(&SpectrumConfig {
            enabled: false,
            capture_source: SpectrumCaptureSource::AllApps,
            ..Default::default()
        });
        assert_eq!(w.requested_capture_source(), SpectrumCaptureSource::AllApps);
        assert!(
            w.is_active(),
            "enabled 由 app 用 set_active 表达，apply_config 不改 active"
        );
    }

    /// 各个 setter 热更新均夹取并立即反映在 getter / summary 上（无需等待声卡）。
    #[test]
    fn worker_hot_update_setters_clamp_and_persist() {
        let Ok(w) = AudioWorker::spawn(14) else {
            return;
        };
        assert_eq!(w.sample_hz(), 20);
        assert_eq!(w.sensitivity_percent(), 100);
        assert!(!w.relative_gain());

        w.set_sample_hz(0);
        assert_eq!(w.sample_hz(), 5);
        w.set_sample_hz(250);
        assert_eq!(w.sample_hz(), 30);
        w.set_sample_hz(12);
        assert_eq!(w.sample_hz(), 12);

        w.set_sensitivity_percent(0);
        assert_eq!(w.sensitivity_percent(), 10);
        w.set_sensitivity_percent(150);
        assert_eq!(w.sensitivity_percent(), 150, "150% 应被接受");
        assert!(
            w.summary().contains("灵敏度=150%"),
            "summary 应反映 150%：{}",
            w.summary()
        );
        w.set_sensitivity_percent(151);
        assert_eq!(w.sensitivity_percent(), 150, "151% 应夹到 150%");
        w.set_sensitivity_percent(250);
        assert_eq!(w.sensitivity_percent(), 150, "250% 应夹到 150%（不再是旧上限 100%）");
        w.set_sensitivity_percent(37);
        assert_eq!(w.sensitivity_percent(), 37);

        w.set_relative_gain(true);
        assert!(w.relative_gain());
        w.set_relative_gain(false);
        assert!(!w.relative_gain());

        w.set_band_count(100);
        assert_eq!(w.band_count(), 32);
        w.set_band_count(1);
        assert_eq!(w.band_count(), 9);

        let line = w.summary();
        assert!(
            line.contains("采样频率=12Hz")
                && line.contains("灵敏度=37%")
                && line.contains("相对增益=关")
                && line.contains("柱数=9"),
            "summary 应反映热更新后的设置：{line}"
        );

        // apply_config 也走同一夹取规则：150% 被接受，151% 夹到 150%。
        w.apply_config(&SpectrumConfig {
            sensitivity_percent: 150,
            ..Default::default()
        });
        assert_eq!(w.sensitivity_percent(), 150);
        assert!(w.summary().contains("灵敏度=150%"));
        w.apply_config(&SpectrumConfig {
            sensitivity_percent: 151,
            ..Default::default()
        });
        assert_eq!(w.sensitivity_percent(), 150);
    }

    /// 暂停后采集会话关闭、诊断状态按当前设置更新；setter 在暂停时也能正确更新待生效状态。
    /// （暂停后采集线程不再打开/发布会话，因此这些断言完全确定，不依赖声卡。）
    #[test]
    fn paused_worker_capture_status_and_media_pid_are_deterministic() {
        let Ok(w) = AudioWorker::spawn(14) else {
            return;
        };
        w.set_active(false);
        assert!(
            wait_until(|| !w.capture_status().session_open, Duration::from_secs(2)),
            "暂停后采集线程应在 ~50 ms 内关闭会话（session_open=false）"
        );
        let st = w.capture_status();
        assert_eq!(st.requested, SpectrumCaptureSource::CurrentDevice);
        assert_eq!(st.active, SpectrumCaptureSource::CurrentDevice);
        assert!(!st.fallback);
        assert_eq!(st.fallback_reason, None);
        assert_eq!(st.media_pid, None);
        assert_eq!(st.active_pid, None);
        assert!(!st.session_open);
        assert!(!w.is_fallback());

        // AllApps：进程环回用自身 PID 的 exclude-tree；不需要媒体 PID。
        w.set_capture_source(SpectrumCaptureSource::AllApps);
        let st = w.capture_status();
        assert_eq!(st.requested, SpectrumCaptureSource::AllApps);
        assert_eq!(st.active, SpectrumCaptureSource::AllApps);
        assert_eq!(st.active_pid, Some(std::process::id()));
        assert!(!st.fallback);
        assert_eq!(st.fallback_reason, None);
        assert!(!st.session_open);
        assert_eq!(w.active_capture_source(), SpectrumCaptureSource::AllApps);

        // CurrentMedia 无 PID：立即回落当前设备，原因 MissingMediaPid。
        w.set_capture_source(SpectrumCaptureSource::CurrentMedia);
        let st = w.capture_status();
        assert_eq!(st.requested, SpectrumCaptureSource::CurrentMedia);
        assert_eq!(st.active, SpectrumCaptureSource::CurrentDevice);
        assert_eq!(st.active_pid, None);
        assert!(st.fallback);
        assert!(w.is_fallback());
        assert_eq!(st.fallback_reason, Some(CaptureFallbackReason::MissingMediaPid));
        assert_eq!(st.media_pid, None);
        assert!(!st.session_open);
        let line = w.capture_status_line();
        assert!(
            line.contains("当前媒体应用") && line.contains("当前设备") && line.contains("回落"),
            "诊断文本应可读：{line}"
        );

        // 设置合法媒体 PID：计划切到 CurrentMedia include-tree，但线程暂停中尚未打开会话。
        let media_pid = 424_242u32;
        w.set_media_pid(Some(media_pid));
        assert_eq!(w.media_pid(), Some(media_pid));
        let st = w.capture_status();
        assert_eq!(st.requested, SpectrumCaptureSource::CurrentMedia);
        assert_eq!(st.active, SpectrumCaptureSource::CurrentMedia);
        assert_eq!(st.active_pid, Some(media_pid));
        assert!(!st.fallback);
        assert_eq!(st.fallback_reason, None);
        assert_eq!(st.media_pid, Some(media_pid));
        assert!(!st.session_open);
        assert!(!w.is_fallback());

        // AllApps 仍记住媒体 PID（供随后切回 CurrentMedia 使用），但 active_pid 是自身。
        w.set_capture_source(SpectrumCaptureSource::AllApps);
        let st = w.capture_status();
        assert_eq!(st.active, SpectrumCaptureSource::AllApps);
        assert_eq!(st.active_pid, Some(std::process::id()));
        assert_eq!(st.media_pid, Some(media_pid));
        assert!(!st.fallback);

        // 切回当前设备：无 PID、无回落，但记住的媒体 PID 不丢。
        w.set_capture_source(SpectrumCaptureSource::CurrentDevice);
        let st = w.capture_status();
        assert_eq!(st.requested, SpectrumCaptureSource::CurrentDevice);
        assert_eq!(st.active, SpectrumCaptureSource::CurrentDevice);
        assert_eq!(st.active_pid, None);
        assert_eq!(st.media_pid, Some(media_pid));
        assert!(!st.fallback);
        assert_eq!(st.fallback_reason, None);

        // 0 与 None 等价（「当前没有媒体」）。
        w.set_media_pid(Some(0));
        assert_eq!(w.media_pid(), None);
        w.set_media_pid(None);
        assert_eq!(w.media_pid(), None);
    }

    /// 暂停时 `latest()` 必须只交付全零静音帧（柱高与峰值帽都为 0），不残留旧电平；
    /// 即使分析线程正好有一帧在途，也不会被交付。
    #[test]
    fn set_active_false_clears_and_returns_silence_immediately() {
        let Ok(w) = AudioWorker::spawn(14) else {
            return;
        };
        // 等到第一帧（启动后应很快产出；没有声卡也走静音路径）。
        assert!(
            wait_until(|| w.latest().is_some(), Duration::from_secs(2)),
            "启动后应在 2 秒内产出第一帧"
        );
        w.set_active(false);
        let first = w.latest().expect("set_active(false) 后 latest() 必须立刻给出静音帧");
        assert_eq!(first.count, 14);
        assert!(first.is_silent(), "暂停后必须立即全零，不残留旧柱高：{first:?}");
        assert!(!first.has_active_peaks(), "暂停后不得残留旧峰值帽：{first:?}");

        // 稍候再取：静音期间任何时刻都只能是静音（在途的旧帧被丢弃）。
        for _ in 0..6 {
            thread::sleep(Duration::from_millis(20));
            if let Some(b) = w.latest() {
                assert!(
                    b.is_silent() && !b.has_active_peaks(),
                    "暂停期间 latest() 只能是静音帧：{b:?}"
                );
            }
        }
        assert!(!w.is_active());

        // 恢复后仍能重新产出帧（不超过 2 秒）。
        w.set_active(true);
        assert!(
            wait_until(
                || {
                    let b = w.latest();
                    b.is_some_and(|b| b.count == 14 && b.levels.iter().all(|v| v.is_finite()))
                },
                Duration::from_secs(2)
            ),
            "恢复后 2 秒内应重新产出有效帧"
        );
    }
}
