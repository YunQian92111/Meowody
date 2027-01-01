// SPDX-License-Identifier: GPL-3.0-only
//! WASAPI loopback 采集：**唯一**接触设备与 `unsafe` 的模块。
//!
//! 本模块只做三件事：拿设备、拿包、交给 [`crate::format`] 解码。
//! 所有数学都在 [`crate::analyze`] / [`crate::bands`]，因此本文件不含可测的业务逻辑，
//! 只保证「设备路径正确 + 每包完整拷贝 + 静音包安全」（NAudio 的三条经验）。
//!
//! # 三条来自 NAudio 的硬规则
//!
//! 1. **loopback 的设备是渲染端点**：`get_default_device(Direction::Render)`，
//!    而流的 `direction` 传 `Capture` —— `wasapi` 的 `initialize_client` 据此加上
//!    `AUDCLNT_STREAMFLAGS_LOOPBACK`，并在「独占模式 + loopback」时显式报错。
//! 2. **共享模式 + 事件驱动的 periodicity 必须为 0**：`EventsShared` 变体内部就是
//!    `(0, buffer_duration_hns)`，我们照用，不自己调 `Initialize`。
//! 3. **loopback 包不可跨包复用缓冲**：`read_from_device` 每次 `GetBuffer` 后立刻
//!    拷进我们自己的 `Vec`，再 `ReleaseBuffer`（由 crate 内部完成）。
//!    我们**不持有**驱动缓冲的指针。

use wasapi::{AudioCaptureClient, AudioClient, DeviceEnumerator, Direction, Handle, StreamMode, WaveFormat};

use meowody_core::SpectrumCaptureSource;

use crate::format::MixFormat;

/// 进程环回（`AUDCLNT_STREAMFLAGS_LOOPBACK` 的进程级变体）固定的采样率。
///
/// WASAPI 的进程环回只支持 48 kHz；与普通端点 loopback 的「运行时读混音格式」不同，
/// 这里必须按固定格式初始化，所以分析器也必须按 48 kHz 建 FFT。
pub const PROCESS_LOOPBACK_SAMPLE_RATE: u32 = 48_000;
/// 进程环回固定的声道数（立体声）。
pub const PROCESS_LOOPBACK_CHANNELS: u16 = 2;
/// 进程环回固定的位深（32-bit float）。
pub const PROCESS_LOOPBACK_BITS: u16 = 32;

/// 进程环回读取缓冲的初始帧数（1 秒）。`GetBufferSize` 在进程环回下**不可用**
/// （wasapi 文档：返回无意义的大数），所以不能拿它当读取上限，只能从经验值起步、
/// 在 `DataLengthTooShort` 时扩容。
const PROCESS_LOOPBACK_INITIAL_FRAMES: u32 = 48_000;
/// 每次扩容在期望帧数上多留的余量（100 ms）。
const PROCESS_LOOPBACK_GROW_HEADROOM_FRAMES: usize = 4_800;
/// 进程环回读取缓冲的硬上限（16 MB，约 26 秒的 48 kHz 立体声 float）。
const PROCESS_LOOPBACK_MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// 采集层错误。
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    /// WASAPI / Win32 调用失败。
    #[error("WASAPI：{0}")]
    Wasapi(#[from] wasapi::WasapiError),
    /// 混音格式无法解码（例如 64 位 float）。
    #[error("不支持的混音格式：{sample_rate}Hz {channels}ch {bits}bit {kind}")]
    UnsupportedFormat {
        sample_rate: u32,
        channels: u16,
        bits: u16,
        kind: &'static str,
    },
    /// 设备已失效（需要重建）。
    #[error("设备已失效，需要重建")]
    DeviceLost,
    /// 进程环回要求有效的目标进程 PID（0 不是合法进程）。
    #[error("进程环回需要有效的目标进程 PID")]
    InvalidProcessId,
}

/// 实际要打开的采集目标。
///
/// - [`CaptureTarget::CurrentDevice`]：默认渲染端点的普通 loopback（旧行为）；
/// - [`CaptureTarget::ProcessLoopback`]：进程级 loopback。
///   - `include_tree = false`：**排除** `pid` 所在的进程树（`AllApps` 用它排除 Meowody 自身）；
///   - `include_tree = true`：**只包含** `pid` 所在的进程树（`CurrentMedia` 抓媒体应用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTarget {
    /// 默认渲染端点 loopback。
    CurrentDevice,
    /// 进程环回。
    ProcessLoopback {
        /// 目标进程 PID。
        pid: u32,
        /// `true` = 包含目标进程树；`false` = 排除目标进程树。
        include_tree: bool,
    },
}

impl CaptureTarget {
    /// 是否是进程环回（没有端点、没有设备生命周期）。
    pub fn is_process_loopback(self) -> bool {
        matches!(self, Self::ProcessLoopback { .. })
    }

    /// 这个目标对应的「生效采集源」。
    pub fn active_source(self) -> SpectrumCaptureSource {
        match self {
            Self::CurrentDevice => SpectrumCaptureSource::CurrentDevice,
            Self::ProcessLoopback {
                include_tree: false, ..
            } => SpectrumCaptureSource::AllApps,
            Self::ProcessLoopback { include_tree: true, .. } => SpectrumCaptureSource::CurrentMedia,
        }
    }

    /// 进程环回的目标 PID；端点 loopback 返回 `None`。
    pub fn pid(self) -> Option<u32> {
        match self {
            Self::CurrentDevice => None,
            Self::ProcessLoopback { pid, .. } => Some(pid),
        }
    }
}

/// 采集源回落的原因（诊断用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureFallbackReason {
    /// 选了「当前媒体应用」但当前没有媒体应用 PID（或 PID 非法）。
    MissingMediaPid,
    /// 目标媒体进程已经退出。
    MediaProcessExited,
    /// 进程环回（`AllApps` 或 `CurrentMedia`）打开失败。
    ProcessLoopbackOpenFailed,
    /// 连回落目标「当前设备」也打不开（设备被拔/被禁用）。
    CurrentDeviceOpenFailed,
}

impl CaptureFallbackReason {
    /// 人类可读的中文原因（用于日志与诊断）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingMediaPid => "没有可用的媒体应用 PID",
            Self::MediaProcessExited => "目标媒体进程已退出",
            Self::ProcessLoopbackOpenFailed => "进程环回打开失败",
            Self::CurrentDeviceOpenFailed => "当前输出设备打开失败",
        }
    }

    /// 原子状态存储用的短码（0 保留给「没有回落」）。
    ///
    /// 当前产品路径不持久化回落原因；仅测试保留这段编码契约。
    #[cfg(test)]
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::MissingMediaPid => 1,
            Self::MediaProcessExited => 2,
            Self::ProcessLoopbackOpenFailed => 3,
            Self::CurrentDeviceOpenFailed => 4,
        }
    }

    /// [`Self::code`] 的逆映射（仅测试使用）。
    #[cfg(test)]
    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::MissingMediaPid),
            2 => Some(Self::MediaProcessExited),
            3 => Some(Self::ProcessLoopbackOpenFailed),
            4 => Some(Self::CurrentDeviceOpenFailed),
            _ => None,
        }
    }
}

/// 由「用户期望的采集源 + 媒体 PID + 自身 PID」得出的采集计划（纯决策）。
///
///  `fallback_reason.is_some()` 表示**无需尝试**用户期望的源，直接打开当前设备：
/// - `CurrentMedia` 没给 PID / PID 为 0 / PID 指向 Meowody 自身 → `MissingMediaPid`；
/// - `AllApps` = 进程环回，目标是 Meowody 自身并 `include_tree=false`，
///   即 WASAPI 的 `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`（排除自身进程树）。
///
/// 运行时才会知道的失败（进程退出、打开失败）由 [`apply_media_liveness`] 与
/// [`fallback_to_current_device`] 处理；这里不碰任何系统 API，方便单测。
pub fn plan_capture_source(requested: SpectrumCaptureSource, media_pid: Option<u32>, self_pid: u32) -> CapturePlan {
    match requested {
        SpectrumCaptureSource::CurrentDevice => CapturePlan {
            requested,
            target: CaptureTarget::CurrentDevice,
            fallback_reason: None,
        },
        SpectrumCaptureSource::AllApps => CapturePlan {
            requested,
            target: CaptureTarget::ProcessLoopback {
                pid: self_pid,
                include_tree: false,
            },
            fallback_reason: None,
        },
        SpectrumCaptureSource::CurrentMedia => match media_pid {
            Some(pid) if pid != 0 && pid != self_pid => CapturePlan {
                requested,
                target: CaptureTarget::ProcessLoopback {
                    pid,
                    include_tree: true,
                },
                fallback_reason: None,
            },
            _ => CapturePlan {
                requested,
                target: CaptureTarget::CurrentDevice,
                fallback_reason: Some(CaptureFallbackReason::MissingMediaPid),
            },
        },
    }
}

/// 把任意计划回落为「当前设备」，保留用户期望的 `requested` 与回落原因。
pub fn fallback_to_current_device(plan: CapturePlan, reason: CaptureFallbackReason) -> CapturePlan {
    CapturePlan {
        requested: plan.requested,
        target: CaptureTarget::CurrentDevice,
        fallback_reason: Some(reason),
    }
}

/// 对「当前媒体」计划做进程存活检查的纯决策：
/// 目标进程确认已退出（`alive == Some(false)`）就回落当前设备（`MediaProcessExited`）；
/// `Some(true)` / `None`（查询不确定）/ 其它来源一律不改计划。
pub fn apply_media_liveness(plan: CapturePlan, alive: Option<bool>) -> CapturePlan {
    if alive == Some(false) && matches!(plan.target, CaptureTarget::ProcessLoopback { include_tree: true, .. }) {
        fallback_to_current_device(plan, CaptureFallbackReason::MediaProcessExited)
    } else {
        plan
    }
}

/// 查询某个 PID 是否仍在运行。
///
/// - `Some(true)`：进程存在且未退出（或无权查询——保守当作活着）；
/// - `Some(false)`：PID 非法或进程已退出；
/// - `None`：`GetExitCodeProcess` 失败（保留现状，不误判）。
///
/// 用 `PROCESS_QUERY_LIMITED_INFORMATION` 只拿退出码，不需要打开进程的其它权限。
pub fn process_alive(pid: u32) -> Option<bool> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, STILL_ACTIVE};
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    if pid == 0 {
        return Some(false);
    }
    // SAFETY: OpenProcess 只查询；成功得到的句柄在本函数末尾通过 CloseHandle 释放，不跨线程保存。
    let opened = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
    match opened {
        Ok(handle) => {
            let mut exit_code: u32 = 0;
            // SAFETY: handle 是刚打开的有效进程句柄，`exit_code` 是可写栈变量。
            let queried = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
            // SAFETY: 只关闭一次本函数拥有的句柄。
            let _ = unsafe { CloseHandle(handle) };
            if queried.is_err() {
                return None;
            }
            Some(exit_code == STILL_ACTIVE.0 as u32)
        }
        Err(e) => {
            // 无权查询（例如受保护的系统进程）保守视为存活；其余失败（PID 不存在等）视为已退出。
            if e.code() == ERROR_ACCESS_DENIED.into() {
                Some(true)
            } else {
                Some(false)
            }
        }
    }
}

/// 纯决策得到的采集计划（详见 [`plan_capture_source`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturePlan {
    /// 用户期望的采集源。
    pub requested: SpectrumCaptureSource,
    /// 实际要打开的目标。
    pub target: CaptureTarget,
    /// 是否已经决定回落，以及原因。
    pub fallback_reason: Option<CaptureFallbackReason>,
}

impl CapturePlan {
    /// 是否回落到了当前设备。
    pub fn is_fallback(&self) -> bool {
        self.fallback_reason.is_some()
    }

    /// 这个计划实际对应的生效采集源。
    pub fn active_source(&self) -> SpectrumCaptureSource {
        self.target.active_source()
    }
}

/// 一次采集会话（一个 `AudioClient` 的生命周期）。
///
/// 设备切换 / 流停滞后由 [`AudioWorker`](crate::worker::AudioWorker) 整体丢弃重建。
/// 可以是端点 loopback（[`CaptureTarget::CurrentDevice`]）或进程 loopback。
pub struct CaptureSession {
    /// 持有 `AudioClient` 以便 `stop_stream` 与保活（`AudioCaptureClient` 是它的子服务）。
    client: AudioClient,
    /// 事件句柄（事件驱动模式下 `wait_for_event` 用）。
    event: Handle,
    /// 采集客户端。
    capture: AudioCaptureClient,
    /// 运行时读到的混音格式。
    format: MixFormat,
    /// 每包解码用的字节缓冲（每次 `read_from_device` 前 `resize`）。
    bytes: Vec<u8>,
    /// 每帧的多声道临时缓冲。
    channels: Vec<f32>,
    /// 单次读取缓冲的容量帧数。
    ///
    /// 端点 loopback：设备默认缓冲帧数；进程环回：初始经验值，遇大包会动态扩容
    /// （**不是** `GetBufferSize` 的返回值——进程环回下它不可靠）。
    buffer_frames: u32,
    /// 已累计的样本数（看门狗判活用）。
    total_frames: u64,
    /// 打开时那个默认渲染端点的 ID；进程环回下是合成的诊断标识。
    ///
    /// 看门狗靠它区分「没有音频在播」与「默认端点被换掉了」：前者断流是
    /// WASAPI loopback 的正常表现（**不能重建**，否则静音时会每 1.5 s 重开一次设备），
    /// 后者必须重建（AC-4.6）。
    device_id: String,
    /// 本会话实际打开的采集目标。
    target: CaptureTarget,
    /// 是否是进程环回（没有端点、不能做端点存活检查）。
    process_loopback: bool,
}

impl std::fmt::Debug for CaptureSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureSession")
            .field("format", &self.format)
            .field("buffer_frames", &self.buffer_frames)
            .field("total_frames", &self.total_frames)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl CaptureSession {
    /// 按指定目标打开采集会话。
    ///
    /// 调用前**必须**已在当前线程初始化 MTA。进程环回失败时**不会**在这里自动回落——
    /// 回落决策由 [`AudioWorker`](crate::worker::AudioWorker) 用
    /// [`plan_capture_source`] / [`fallback_to_current_device`] 统一处理并记录状态。
    pub fn open_source(target: CaptureTarget) -> Result<Self, CaptureError> {
        match target {
            CaptureTarget::CurrentDevice => Self::open_endpoint_loopback(),
            CaptureTarget::ProcessLoopback { pid, include_tree } => Self::open_process_loopback(pid, include_tree),
        }
    }

    /// 端点 loopback（旧行为，逐字节保留）。
    fn open_endpoint_loopback() -> Result<Self, CaptureError> {
        let enumerator = DeviceEnumerator::new()?;
        // 规则 1：loopback 的设备是**渲染**端点。
        let device = enumerator.get_default_device(Direction::Render)?;
        let device_id = device.get_id()?;
        let mut client = device.get_iaudioclient()?;

        // 运行时读混音格式（AC-4.2：不硬编码采样率/声道/位深）。
        let wave: WaveFormat = client.get_mixformat()?;
        let format = mix_format_from(&wave)?;
        if !format.is_supported() {
            return Err(CaptureError::UnsupportedFormat {
                sample_rate: format.sample_rate,
                channels: format.channels,
                bits: format.valid_bits,
                kind: if format.is_float { "float" } else { "int" },
            });
        }

        let (default_period, _min_period) = client.get_device_period()?;
        // 规则 2：EventsShared ⇒ (periodicity = 0, buffer_duration = default_period)。
        // autoconvert = false：要原始混音格式，不插 SRC（SRC 会在高频加低通，糊掉频谱顶端）。
        let mode = StreamMode::EventsShared {
            autoconvert: false,
            buffer_duration_hns: default_period,
        };
        // 流的 direction 传 Capture；设备的 direction（Render）由 AudioClient 自己记着，
        // 两者组合才触发 loopback 分支。
        client.initialize_client(&wave, Direction::Capture, mode, None)?;

        let event = client.set_get_eventhandle()?;
        let buffer_frames = client.get_buffer_size()?;
        let capture = client.get_audiocaptureclient()?;
        client.start_stream()?;

        let block = format.block_align();
        tracing::info!(
            sample_rate = format.sample_rate,
            channels = format.channels,
            bits = format.valid_bits,
            float = format.is_float,
            buffer_frames,
            default_period_hns = default_period,
            "WASAPI loopback 已打开"
        );

        Ok(Self {
            client,
            event,
            capture,
            format,
            // 单次读取上限 = 设备缓冲；再大也没有意义（GetNextPacketSize 不会超过它）。
            bytes: vec![0u8; block * buffer_frames as usize],
            channels: Vec::with_capacity(format.channels as usize),
            buffer_frames,
            total_frames: 0,
            device_id,
            target: CaptureTarget::CurrentDevice,
            process_loopback: false,
        })
    }

    /// 进程 loopback：固定 48 kHz / 32-bit float / 立体声。
    ///
    /// 与端点 loopback 的三处关键不同：
    /// 1. 没有 `DeviceEnumerator` / 端点：用 `new_application_loopback_client(pid, include_tree)`
    ///    直接对进程（树）激活虚拟的进程环回设备；
    /// 2. 必须用 `EventsShared { autoconvert: true, buffer_duration_hns: 0 }` 初始化：
    ///    WASAPI 进程环回只支持共享模式 + 固定格式，`buffer_duration_hns` 被忽略；
    /// 3. **不能调用 `get_buffer_size()/get_device_period()/get_mixformat()`**：
    ///    wasapi 文档明确这些在进程环回下返回无意义的值（`GetBufferSize` 可能是几十亿）。
    ///    因此读取缓冲从固定经验值起步，遇 `DataLengthTooShort` 再扩容重试。
    fn open_process_loopback(pid: u32, include_tree: bool) -> Result<Self, CaptureError> {
        if pid == 0 {
            return Err(CaptureError::InvalidProcessId);
        }
        let mut client = AudioClient::new_application_loopback_client(pid, include_tree)?;
        let block = PROCESS_LOOPBACK_CHANNELS as usize * (PROCESS_LOOPBACK_BITS as usize / 8);
        let wave = WaveFormat::new(
            PROCESS_LOOPBACK_BITS as usize,
            PROCESS_LOOPBACK_BITS as usize,
            wasapi::SampleType::Float,
            PROCESS_LOOPBACK_SAMPLE_RATE as usize,
            PROCESS_LOOPBACK_CHANNELS as usize,
            None,
        );
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: 0,
        };
        // 进程环回的 direction 必须是 Capture；ShareMode 由 wasapi 内部固定为 Shared。
        client.initialize_client(&wave, Direction::Capture, mode, None)?;
        let event = client.set_get_eventhandle()?;
        let capture = client.get_audiocaptureclient()?;

        // 注意：这里**绝不**调用 `client.get_buffer_size()`（进程环回下不可靠）。
        let buffer_frames = PROCESS_LOOPBACK_INITIAL_FRAMES;
        let format = MixFormat {
            sample_rate: PROCESS_LOOPBACK_SAMPLE_RATE,
            channels: PROCESS_LOOPBACK_CHANNELS,
            bytes_per_sample: PROCESS_LOOPBACK_BITS / 8,
            valid_bits: PROCESS_LOOPBACK_BITS,
            is_float: true,
        };
        if !format.is_supported() {
            return Err(CaptureError::UnsupportedFormat {
                sample_rate: format.sample_rate,
                channels: format.channels,
                bits: format.valid_bits,
                kind: "float",
            });
        }
        client.start_stream()?;

        let device_id = if include_tree {
            format!("process-loopback:include-tree:{pid}")
        } else {
            format!("process-loopback:exclude-tree:{pid}")
        };
        tracing::info!(
            target_pid = pid,
            include_tree,
            sample_rate = format.sample_rate,
            channels = format.channels,
            bits = format.valid_bits,
            initial_buffer_frames = buffer_frames,
            "WASAPI 进程环回已打开"
        );
        Ok(Self {
            client,
            event,
            capture,
            format,
            bytes: vec![0u8; block * buffer_frames as usize],
            channels: Vec::with_capacity(format.channels as usize),
            buffer_frames,
            total_frames: 0,
            device_id,
            target: CaptureTarget::ProcessLoopback { pid, include_tree },
            process_loopback: true,
        })
    }

    /// 运行时读到的混音格式。
    pub fn format(&self) -> MixFormat {
        self.format
    }

    /// 累计样本数（看门狗用）。
    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// 本会话打开时那个默认渲染端点的 ID。
    ///
    /// 进程环回没有端点 ID，返回合成的诊断标识（`process-loopback:...`）；
    /// 调用方用 [`CaptureSession::is_process_loopback`] 区分两种会话。
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// 本会话实际打开的采集目标。
    pub fn target(&self) -> CaptureTarget {
        self.target
    }

    /// 是否是进程环回会话（没有端点生命周期，不能做端点存活检查）。
    pub fn is_process_loopback(&self) -> bool {
        self.process_loopback
    }

    /// 等到下一包数据（事件驱动，超时返回 `Err(DeviceLost)` 由上层判活）。
    ///
    /// 超时本身**不等于**设备失效 —— 静音时 WASAPI 仍会周期性给 zero 包。
    /// 真正的判活由 [`AudioWorker`](crate::worker::AudioWorker) 的看门狗做。
    pub fn wait(&self, timeout_ms: u32) -> bool {
        self.event.wait_for_event(timeout_ms).is_ok()
    }

    /// 读一包并下混成单声道，追加到 `out`。
    ///
    /// 返回本次读到的**帧数**（0 表示这一轮没有数据，不是错误）。
    ///
    /// 静音包由 `wasapi` 内部填零后返回，所以这里不需要额外判断 —— 但仍然是**完整的一包零**，
    /// 会被正常下混成全零单声道，下游得到静音柱（AC-4.1「静音时归零」）。
    pub fn read_into(&mut self, out: &mut Vec<f32>) -> Result<usize, CaptureError> {
        // 规则 3：每包拷进我们自己的缓冲。`read_from_device` 内部已完成
        // GetBuffer → copy → ReleaseBuffer，不把驱动指针交出来。
        let frames = self.read_packet()?;
        if frames == 0 {
            return Ok(0);
        }
        let block = self.format.block_align();
        let need = frames as usize * block;
        if need > self.bytes.len() {
            // 理论上不该发生（读取上限 = 设备缓冲），保守处理：只解能解的部分。
            tracing::warn!(frames, block, "读到超过缓冲上限的包，截断处理");
        }
        let usable = need.min(self.bytes.len());
        let whole = usable / block;
        for f in 0..whole {
            let start = f * block;
            self.format
                .decode_frame(&self.bytes[start..start + block], &mut self.channels);
            out.push(crate::format::downmix(&self.channels));
        }
        self.total_frames = self.total_frames.wrapping_add(whole as u64);
        Ok(whole)
    }

    /// 读一包原始字节，返回帧数。
    ///
    /// 端点 loopback 与进程环回共用「扩容 + 重试」。
    ///
    /// 端点 loopback 的读取缓冲初始化为设备缓冲（一次读一般够）；进程环回不能查
    /// `GetBufferSize`，只能从经验容量起步。两类会话若遇到比缓冲大的包，
    /// `read_from_device` 都会返回 `DataLengthTooShort { received, expected }`
    /// 并已经 `ReleaseBuffer`（见 wasapi 0.28 `AudioCaptureClient::read_from_device`），
    /// 所以可以扩容后安全重试同一个包。
    ///
    /// M-07：原先只有进程环回有这条重试路径——端点分支直接 `?`，超大包变成
    /// `Wasapi(err)`，worker 把它当读错误、**每次事件都重建会话**（重建循环）。
    /// 现在两类会话行为一致：扩容（带余量与 16 MiB 上限）后重试同一个包。
    fn read_packet(&mut self) -> Result<u32, CaptureError> {
        let block = self.format.block_align();
        let mut retries = 0u32;
        loop {
            let err = match self.capture.read_from_device(&mut self.bytes) {
                Ok((frames, _info)) => return Ok(frames),
                Err(e) => e,
            };
            let wasapi::WasapiError::DataLengthTooShort { expected, .. } = &err else {
                return Err(CaptureError::Wasapi(err));
            };
            let capacity_frames = self.buffer_frames as usize;
            let Some(want_frames) = grow_target_frames(*expected, capacity_frames, block) else {
                // 已经够大却仍报短 / 超过字节上限：不该发生，按原错误上报，避免死循环。
                return Err(CaptureError::Wasapi(err));
            };
            if retries >= 8 {
                return Err(CaptureError::Wasapi(err));
            }
            let want_bytes = want_frames * block;
            self.bytes.resize(want_bytes, 0);
            self.buffer_frames = want_frames as u32;
            retries += 1;
            tracing::debug!(
                expected_frames = expected,
                new_capacity_frames = want_frames,
                "单包超过读取缓冲，已扩容并重试"
            );
        }
    }

    /// 主动停止流（Drop 时也走这里）。
    pub fn stop(&mut self) {
        let _ = self.client.stop_stream();
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// M-07：按「还差多少」算扩容后的目标帧数（带余量与字节上限）。
///
/// 返回 `None` 表示**不该扩容**——`expected <= current`（已经够大却仍报短，
/// 不该发生）或超过 [`PROCESS_LOOPBACK_MAX_BUFFER_BYTES`]，此时应按原错误上报。
/// 抽成纯函数便于单测。
fn grow_target_frames(expected: usize, current: usize, block: usize) -> Option<usize> {
    if expected <= current {
        return None;
    }
    let want = expected.saturating_add(PROCESS_LOOPBACK_GROW_HEADROOM_FRAMES);
    let want_bytes = want.checked_mul(block)?;
    (want_bytes <= PROCESS_LOOPBACK_MAX_BUFFER_BYTES).then_some(want)
}

/// 只读判断：默认渲染端点是不是「仍然活着」。
///
/// 看门狗用它区分两种「等不到包」：
/// - 端点还在、只是没有音频在播（静音 / 没有播放器）⇒ **断流是正常的**，不要重建；
/// - 端点上已经查不到（被拔了、被禁用、用户换成了别的默认设备）⇒ 必须重建（AC-4.6）。
///
/// 用 `get_state() == DeviceState::Active` 而不是比较设备 ID：设备被换掉后
/// 旧设备可能仍然 `Active`（同时插着两个声卡时），只有 ID 不同才说明默认端点换了。
/// 两个判据都要，任一不满足就重建。
///
/// 返回 `None` 表示枚举本身失败（COM 出问题）——调用方按「保持现状」处理，
/// 不要因为一次查询失败就把好好的会话扔掉。
pub fn default_render_device_still(device_id: &str) -> Option<bool> {
    let enumerator = DeviceEnumerator::new().ok()?;
    let device = enumerator.get_default_device(Direction::Render).ok()?;
    let same = device.get_id().ok().as_deref() == Some(device_id);
    let active = matches!(device.get_state(), Ok(wasapi::DeviceState::Active));
    Some(same && active)
}

/// 把 `wasapi` 的 `WaveFormat` 转成我们的 [`MixFormat`]。
fn mix_format_from(w: &WaveFormat) -> Result<MixFormat, CaptureError> {
    let channels = w.get_nchannels();
    let bytes_per_sample = w.get_blockalign().checked_div(channels as u32).unwrap_or(0) as u16;
    let is_float = matches!(w.get_subformat(), Ok(wasapi::SampleType::Float));
    // 有效位：WAVEFORMATEXTENSIBLE 里是 wValidBitsPerSample；普通 WAVEFORMATEX 时
    // `get_validbitspersample` 会回退到 wBitsPerSample（crate 内部处理）。
    let valid_bits = w.get_validbitspersample();
    let valid_bits = if valid_bits == 0 {
        w.get_bitspersample()
    } else {
        valid_bits
    };

    if channels == 0 || bytes_per_sample == 0 {
        return Err(CaptureError::UnsupportedFormat {
            sample_rate: w.get_samplespersec(),
            channels,
            bits: valid_bits,
            kind: if is_float { "float" } else { "int" },
        });
    }

    Ok(MixFormat {
        sample_rate: w.get_samplespersec(),
        channels,
        bytes_per_sample,
        valid_bits,
        is_float,
    })
}

/// 把当前线程抬到 MMCSS 的 "Audio" 类（借鉴 NAudio）。
///
/// 用 "Audio" 而**不是** "Pro Audio"：后者会抢占其他音频线程的 CPU，
/// 而我们只是画频谱，不该和用户的播放器抢资源。
///
/// 返回 `None` 表示 MMCSS 不可用（例如服务被禁用）——**不致命**，只是优先级低一点。
/// 调用方负责在退出时用 [`revert_mmcss`] 还原（否则句柄泄漏）。
pub fn boost_thread_priority() -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
    use windows::core::w;
    let mut task_index: u32 = 0;
    // SAFETY: 纯调用；`w!("Audio")` 是 'static 宽字符串，`task_index` 是有效可写指针。
    let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task_index) };
    match handle {
        Ok(h) if !h.is_invalid() => {
            tracing::debug!(task_index, "MMCSS Audio 优先级已启用");
            Some(h)
        }
        _ => {
            tracing::debug!("MMCSS 不可用，采集线程以普通优先级运行");
            None
        }
    }
}

/// 还原 MMCSS 线程优先级。
pub fn revert_mmcss(handle: windows::Win32::Foundation::HANDLE) {
    use windows::Win32::System::Threading::AvRevertMmThreadCharacteristics;
    // SAFETY: 句柄来自 `AvSetMmThreadCharacteristicsW` 且只还原一次。
    unsafe {
        let _ = AvRevertMmThreadCharacteristics(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `mix_format_from` 的纯逻辑部分：即使拿不到设备也能验证字节宽度推导。
    ///
    /// 这里只测「blockalign / channels = bytes_per_sample」这条除法，不构造真实 WaveFormat
    /// （那需要 unsafe，违反 NF-6.2「单测里不出现 unsafe」）。
    #[test]
    fn bytes_per_sample_derivation_is_guarded_against_zero_channels() {
        // 0 声道时 checked_div 返回 None，被 unwrap_or(0) 兜住 —— 直接验证这条路径的算术。
        let channels: u32 = 0;
        let blockalign: u32 = 8;
        let bps = blockalign.checked_div(channels).unwrap_or(0);
        assert_eq!(bps, 0, "0 声道不能除零");
    }

    // ---------- 采集源计划 / 回落决策（纯函数） ----------

    const SELF_PID: u32 = 4242;

    #[test]
    fn plan_current_device_is_plain_endpoint_loopback() {
        let plan = plan_capture_source(SpectrumCaptureSource::CurrentDevice, Some(9999), SELF_PID);
        assert_eq!(plan.target, CaptureTarget::CurrentDevice);
        assert_eq!(plan.requested, SpectrumCaptureSource::CurrentDevice);
        assert!(!plan.is_fallback());
        assert_eq!(plan.active_source(), SpectrumCaptureSource::CurrentDevice);
    }

    #[test]
    fn plan_all_apps_excludes_meowody_tree() {
        let plan = plan_capture_source(SpectrumCaptureSource::AllApps, None, SELF_PID);
        // 排除自身进程树：目标 PID 是 Meowody 自己，include_tree=false ⇒ EXCLUDE_TARGET_PROCESS_TREE。
        assert_eq!(
            plan.target,
            CaptureTarget::ProcessLoopback {
                pid: SELF_PID,
                include_tree: false
            }
        );
        assert!(!plan.is_fallback(), "AllApps 是直接尝试的进程环回，不是预先回落");
        assert_eq!(plan.active_source(), SpectrumCaptureSource::AllApps);
    }

    #[test]
    fn plan_current_media_includes_media_pid_tree() {
        let plan = plan_capture_source(SpectrumCaptureSource::CurrentMedia, Some(7777), SELF_PID);
        assert_eq!(
            plan.target,
            CaptureTarget::ProcessLoopback {
                pid: 7777,
                include_tree: true
            }
        );
        assert!(!plan.is_fallback());
        assert_eq!(plan.active_source(), SpectrumCaptureSource::CurrentMedia);
    }

    #[test]
    fn plan_current_media_without_pid_falls_back_immediately() {
        for pid in [None, Some(0), Some(SELF_PID)] {
            let plan = plan_capture_source(SpectrumCaptureSource::CurrentMedia, pid, SELF_PID);
            assert_eq!(plan.target, CaptureTarget::CurrentDevice, "pid={pid:?}");
            assert_eq!(plan.fallback_reason, Some(CaptureFallbackReason::MissingMediaPid));
            assert!(plan.is_fallback());
            assert_eq!(plan.requested, SpectrumCaptureSource::CurrentMedia);
            assert_eq!(plan.active_source(), SpectrumCaptureSource::CurrentDevice);
        }
    }

    #[test]
    fn fallback_to_current_device_keeps_request_and_reason() {
        let plan = plan_capture_source(SpectrumCaptureSource::AllApps, None, SELF_PID);
        let fb = fallback_to_current_device(plan, CaptureFallbackReason::ProcessLoopbackOpenFailed);
        assert_eq!(fb.target, CaptureTarget::CurrentDevice);
        assert_eq!(fb.requested, SpectrumCaptureSource::AllApps, "用户设置不能被回落改写");
        assert_eq!(
            fb.fallback_reason,
            Some(CaptureFallbackReason::ProcessLoopbackOpenFailed)
        );
        assert!(fb.is_fallback());
        assert_eq!(fb.active_source(), SpectrumCaptureSource::CurrentDevice);

        // 已经是当前设备的计划再回落：原因更新，requested 保留。
        let plan2 = plan_capture_source(SpectrumCaptureSource::CurrentDevice, None, SELF_PID);
        let fb2 = fallback_to_current_device(plan2, CaptureFallbackReason::CurrentDeviceOpenFailed);
        assert_eq!(fb2.target, CaptureTarget::CurrentDevice);
        assert_eq!(fb2.requested, SpectrumCaptureSource::CurrentDevice);
        assert_eq!(
            fb2.fallback_reason,
            Some(CaptureFallbackReason::CurrentDeviceOpenFailed)
        );
    }

    #[test]
    fn media_process_exit_falls_back_but_all_apps_is_untouched() {
        let media = plan_capture_source(SpectrumCaptureSource::CurrentMedia, Some(7777), SELF_PID);
        // 仍活着 / 无法确定 ⇒ 不改计划。
        assert_eq!(apply_media_liveness(media, Some(true)), media);
        assert_eq!(apply_media_liveness(media, None), media);
        // 确认退出 ⇒ 回落当前设备并记录原因，requested 仍保留。
        let dead = apply_media_liveness(media, Some(false));
        assert_eq!(dead.target, CaptureTarget::CurrentDevice);
        assert_eq!(dead.requested, SpectrumCaptureSource::CurrentMedia);
        assert_eq!(dead.fallback_reason, Some(CaptureFallbackReason::MediaProcessExited));

        // AllApps 的目标是「排除自身树」，自身 PID 不参与进程存活判断。
        let all = plan_capture_source(SpectrumCaptureSource::AllApps, None, SELF_PID);
        assert_eq!(apply_media_liveness(all, Some(false)), all);
        // 已经回落的媒体计划再判活不应把原因覆盖成 MediaProcessExited。
        let already = fallback_to_current_device(media, CaptureFallbackReason::ProcessLoopbackOpenFailed);
        assert_eq!(apply_media_liveness(already, Some(false)), already);
    }

    #[test]
    fn fallback_reason_codes_roundtrip_and_have_text() {
        let all = [
            CaptureFallbackReason::MissingMediaPid,
            CaptureFallbackReason::MediaProcessExited,
            CaptureFallbackReason::ProcessLoopbackOpenFailed,
            CaptureFallbackReason::CurrentDeviceOpenFailed,
        ];
        for reason in all {
            let code = reason.code();
            assert_ne!(code, 0, "0 保留给「没有回落」");
            assert_eq!(CaptureFallbackReason::from_code(code), Some(reason));
            assert!(!reason.as_str().is_empty());
        }
        assert_eq!(CaptureFallbackReason::from_code(0), None);
        assert_eq!(CaptureFallbackReason::from_code(255), None);
        // 短码互不相同。
        let mut codes: Vec<u8> = all.iter().map(|r| r.code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), all.len());
    }

    #[test]
    fn target_helpers_map_to_sources_and_pids() {
        assert!(!CaptureTarget::CurrentDevice.is_process_loopback());
        assert_eq!(CaptureTarget::CurrentDevice.pid(), None);
        assert_eq!(
            CaptureTarget::CurrentDevice.active_source(),
            SpectrumCaptureSource::CurrentDevice
        );
        let all = CaptureTarget::ProcessLoopback {
            pid: 11,
            include_tree: false,
        };
        assert!(all.is_process_loopback());
        assert_eq!(all.pid(), Some(11));
        assert_eq!(all.active_source(), SpectrumCaptureSource::AllApps);
        let media = CaptureTarget::ProcessLoopback {
            pid: 22,
            include_tree: true,
        };
        assert_eq!(media.pid(), Some(22));
        assert_eq!(media.active_source(), SpectrumCaptureSource::CurrentMedia);
    }

    #[test]
    fn process_loopback_fixed_format_is_supported() {
        let format = MixFormat {
            sample_rate: PROCESS_LOOPBACK_SAMPLE_RATE,
            channels: PROCESS_LOOPBACK_CHANNELS,
            bytes_per_sample: PROCESS_LOOPBACK_BITS / 8,
            valid_bits: PROCESS_LOOPBACK_BITS,
            is_float: true,
        };
        assert_eq!(format.sample_rate, 48_000);
        assert_eq!(format.channels, 2);
        assert_eq!(format.block_align(), 8, "32f stereo 每帧 8 字节");
        assert!(format.is_supported(), "固定 48k/32f/stereo 必须被解码器接受");
        // 初始缓冲不依赖 GetBufferSize：1 秒 × 8 字节 = 384000 字节。
        assert_eq!(PROCESS_LOOPBACK_INITIAL_FRAMES as usize * format.block_align(), 384_000);
        assert!(PROCESS_LOOPBACK_MAX_BUFFER_BYTES > PROCESS_LOOPBACK_INITIAL_FRAMES as usize * 8);
    }

    /// M-07 回归：`grow_target_frames` 的扩容判定。
    ///
    /// 原先端点 loopback 分支没有扩容重试，超大包直接变成 `Wasapi(err)`，
    /// worker 每次事件都重建会话（重建循环）。现在两类会话共用这条判定。
    #[test]
    fn grow_target_frames_respects_current_and_cap() {
        // expected <= current：不该扩容（按原错误上报）。
        assert_eq!(grow_target_frames(100, 200, 8), None);
        assert_eq!(grow_target_frames(200, 200, 8), None);
        // 正常扩容：expected + 余量帧。
        assert_eq!(
            grow_target_frames(300, 200, 8),
            Some(300 + PROCESS_LOOPBACK_GROW_HEADROOM_FRAMES)
        );
        // 超过字节上限：放弃扩容。
        let huge = PROCESS_LOOPBACK_MAX_BUFFER_BYTES / 8 + 10_000;
        assert_eq!(grow_target_frames(huge, 100, 8), None);
    }

    /// M-07 接线锁：`read_packet` 里不得再有「端点分支直接 `?`」的快路径。
    #[test]
    fn read_packet_has_no_fast_path_for_endpoint_loopback() {
        let src = include_str!("capture.rs");
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        let start = prod.find("fn read_packet(&mut self)").expect("read_packet 定义");
        let tail = &prod[start..];
        let end = tail.find("\n    fn ").or(tail.find("\nfn ")).unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(
            !body.contains("if !self.process_loopback"),
            "端点 loopback 不得绕过扩容重试（M-07）"
        );
        assert!(body.contains("grow_target_frames("), "扩容判定必须走纯函数");
    }

    #[test]
    fn process_alive_handles_self_zero_and_bogus_pid() {
        // 不依赖真实设备；只查本进程与几个必然非法的 PID。
        assert_eq!(process_alive(std::process::id()), Some(true), "本进程必然存活");
        assert_eq!(process_alive(0), Some(false), "PID 0 非法");
        assert_eq!(process_alive(u32::MAX - 1), Some(false), "不存在的 PID 必须判为已退出");
    }

    #[test]
    fn invalid_process_id_is_rejected_before_wasapi() {
        let err = CaptureSession::open_source(CaptureTarget::ProcessLoopback {
            pid: 0,
            include_tree: true,
        })
        .expect_err("pid=0 必须直接报错而不是碰 WASAPI");
        assert!(matches!(err, CaptureError::InvalidProcessId));
    }
}
