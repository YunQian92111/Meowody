// SPDX-License-Identifier: GPL-3.0-only
//! 消息等待：把「1 ms 轮询」换成「阻塞到有消息或超时」。
//!
//! # 为什么需要它
//!
//! M3–M5 的主循环是 `loop { ...; sleep(1ms) }`，即**每秒唤醒 1000 次**。
//! 这个固定开销在「暂停/静止」时仍然存在，导致：
//!
//! - AC-NF1.1（暂停时 CPU < 0.5%）不可能达成 —— 每秒 1000 次唤醒本身就要 ~0.5%；
//! - AC-4.5（暂停后相比播放中下降 ≥50%）被这个常数项稀释 ——
//!   实测暂停 3.08% vs 播放 2.56%，**反而升高**。
//!
//! 正确做法是 Windows 的标准模式：**阻塞在消息上**，只有两种事件能把线程叫醒：
//!
//! 1. 真的有窗口消息（鼠标、托盘、`TaskbarCreated`…）；
//! 2. 我们自己的 20 Hz 定时器到点（用一个可等待的定时器句柄，而不是 sleep 轮询）。
//!
//! [`wait_for_work`] 用 `MsgWaitForMultipleObjectsEx` 同时等这两样，
//! 因此「静止且暂停」时线程是**真正睡眠**的，CPU 归零。
//!
//! # 为什么不用 `GetMessageW`
//!
//! `GetMessageW` 只等消息、不等定时器。我们要在一个循环里同时处理「消息」与
//! 「到期」两件事，`MsgWaitForMultipleObjectsEx` 正好提供了 `MWMO_INPUTAVAILABLE`
//! 与超时两个语义，且不需要额外线程。

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

#[cfg(test)]
use windows::Win32::Foundation::WAIT_TIMEOUT;
use windows::Win32::Foundation::{HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW,
    MonitorFromWindow,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{CreateWaitableTimerW, SetWaitableTimer};
use windows::Win32::UI::WindowsAndMessaging::{MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, QS_ALLINPUT};

/// 把系统定时器精度临时提到 1ms（引用计数；菜单动画与 >60Hz 显示同步都需要）。
///
/// Windows 默认 15.6ms 定时器粒度会把 165Hz（6.06ms）的 `FrameTimer` 拖到 ~65Hz
/// （Phase 0 探针实测 65.4fps）。只有确实需要亚 15.6ms 节拍时才开启，退出时释放。
static TIMER_RES_USERS: AtomicU32 = AtomicU32::new(0);

pub fn begin_high_resolution_timers() {
    if TIMER_RES_USERS.fetch_add(1, Ordering::AcqRel) == 0 {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
    }
}

pub fn end_high_resolution_timers() {
    loop {
        let prev = TIMER_RES_USERS.load(Ordering::Acquire);
        let Some(next) = prev.checked_sub(1) else {
            return;
        };
        if TIMER_RES_USERS
            .compare_exchange(prev, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if prev == 1 {
                unsafe {
                    let _ = timeEndPeriod(1);
                }
            }
            return;
        }
    }
}

/// 一个可等待的定时器，用于让消息循环「睡到下一个节拍」而不是空转。
///
/// 定时器是**自动重置 + 相对时间**模式：每次 `arm` 重新设定下次到期时刻，
/// 等到一个等待者被唤醒后句柄自动回到 non-signaled。当前调用方每次等待前
/// 都会重新 `arm`，因此不会错过节拍（P2-23：文档与 `CreateWaitableTimerW(…, false, …)` 对齐）。
pub struct FrameTimer {
    handle: HANDLE,
    /// 是否已经 arm 过（第一次 wait 前必须先 arm）。
    armed: bool,
}

impl std::fmt::Debug for FrameTimer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameTimer").field("armed", &self.armed).finish()
    }
}

impl FrameTimer {
    /// 建一个未 arm 的定时器。
    pub fn new() -> Result<Self, String> {
        // SAFETY: 标准调用；参数为 None 表示匿名定时器。
        let handle = unsafe { CreateWaitableTimerW(None, false, windows::core::PCWSTR::null()) }
            .map_err(|e| format!("CreateWaitableTimerW: {e}"))?;
        Ok(Self { handle, armed: false })
    }

    /// 设定多久之后到期（相对时间，毫秒）。
    ///
    /// `0` 表示立即到期（用于「马上要重绘」的场景，避免多余的等待）。
    pub fn arm(&mut self, after_ms: u64) -> Result<(), String> {
        // SetWaitableTimer 的 due time 是 100ns 单位的相对值，**负数表示相对时间**。
        let due: i64 = -((after_ms as i64) * 10_000).max(1);
        // SAFETY: handle 由 CreateWaitableTimerW 创建且存活；due 为相对时间；
        // 无完成例程（None）、不要求 resume（false）。
        unsafe { SetWaitableTimer(self.handle, &due, 0, None, None, false) }
            .map_err(|e| format!("SetWaitableTimer: {e}"))?;
        self.armed = true;
        Ok(())
    }

    /// 底层句柄（给 [`wait_for_work`] 用）。
    pub fn handle(&self) -> HANDLE {
        self.handle
    }
}

impl Drop for FrameTimer {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: handle 属于本结构体，只关闭一次。
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// 等待一次「有活干」的时机。
///
/// 返回 `true` 表示可能有消息要泵（调用方应随后 `PeekMessage`），
/// `false` 表示只是定时器到期。
///
/// `timer` 为 `None` 时退化成「只等消息」（无超时，真正的完全阻塞）。
///
/// # 语义
///
/// - 有窗口消息到达 ⇒ 立刻返回 `true`；
/// - 定时器到期 ⇒ 返回 `false`；
/// - 消息队列里**已有**未处理消息（`MWMO_INPUTAVAILABLE`）⇒ 立刻返回 `true`，
///   避免「消息在等但先去睡了」的经典死等。
pub fn wait_for_work(timer: Option<&FrameTimer>) -> bool {
    let handles: Vec<HANDLE> = timer.map(|t| vec![t.handle()]).unwrap_or_default();
    // SAFETY: handles 是有效句柄数组（或空）；超时 INFINITE 表示不超时
    // （有定时器时由定时器叫醒，没有定时器时只等消息）。
    let rc = unsafe {
        MsgWaitForMultipleObjectsEx(
            Some(&handles),
            u32::MAX, // INFINITE
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        )
    };
    // WAIT_OBJECT_0 + nHandles 表示「消息到达」（nHandles 个对象之后的下标）。
    rc.0 == WAIT_OBJECT_0.0 + handles.len() as u32
}

/// FRAME CLOCK（P5）：跟随窗口所在显示器的实际刷新率（165 / 180 / 240…），不写死 60Hz。
///
/// 刷新率来源按优先级：
/// 1. `DwmGetCompositionTimingInfo(hwnd).rateRefresh`（DWM 实际合成刷新率，涵盖 DRR / VRR）；
/// 2. 窗口所在显示器的 `EnumDisplaySettingsW(ENUM_CURRENT_SETTINGS).dmDisplayFrequency`；
/// 3. 都不可用时回退 60Hz。
///
/// 收到 `WM_DISPLAYCHANGE` / `WM_DPICHANGED` 或跨屏移动时调用 [`Self::refresh`] 重查；
/// 每帧用 [`Self::wait_frame`] 按 `1 / refresh_hz` 的节拍 arm [`FrameTimer`]，
/// 呈现后可用 [`Self::flush_composition`] 让 DWM 完成本帧合成（`DwmFlush`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameClock {
    refresh_hz: u32,
    source: RefreshSource,
}

/// 刷新率查询来源（日志 / 诊断用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshSource {
    /// DWM 合成时序（首选）。
    Dwm,
    /// 显示器当前设置。
    DisplaySettings,
    /// 查询失败回退 60Hz。
    Fallback,
}

impl FrameClock {
    /// 兜底刷新率（查询失败时使用）。
    pub const FALLBACK_HZ: u32 = 60;
    /// 允许的最小刷新率（远程桌面 / 省电模式可能降到 30Hz）。
    pub const MIN_HZ: u32 = 30;
    /// 允许的最大刷新率（防异常值睡眠过短导致空转）。
    pub const MAX_HZ: u32 = 360;

    /// 按窗口创建时钟。
    pub fn new(hwnd: HWND) -> Self {
        let (refresh_hz, source) = query_refresh_hz(hwnd);
        Self { refresh_hz, source }
    }

    /// 纯构造（测试 / 探针用，跳过 Win32 查询）。
    pub fn from_hz(refresh_hz: u32, source: RefreshSource) -> Self {
        match sanitize_refresh_hz(refresh_hz) {
            Some(hz) => Self { refresh_hz: hz, source },
            None => Self {
                refresh_hz: Self::FALLBACK_HZ,
                source: RefreshSource::Fallback,
            },
        }
    }

    pub fn refresh_hz(&self) -> u32 {
        self.refresh_hz
    }

    pub fn source(&self) -> RefreshSource {
        self.source
    }

    /// 单帧间隔（微秒精度，240Hz = 4167µs）。
    pub fn frame_interval(&self) -> Duration {
        Duration::from_micros(1_000_000 / u64::from(self.refresh_hz.max(1)))
    }

    /// 重新查询所在显示器刷新率；变化返回 `true`（供宿主记日志）。
    pub fn refresh(&mut self, hwnd: HWND) -> bool {
        let (hz, source) = query_refresh_hz(hwnd);
        let changed = hz != self.refresh_hz;
        *self = Self { refresh_hz: hz, source };
        changed
    }

    /// 睡到下一帧截止点；窗口消息可提前叫醒，但截止点不会因提前醒来而漂移。
    ///
    /// 1ms 定时器精度下以 `ceil(剩余微秒 / 1000)` arm 定时器，平均节拍紧贴 `1 / refresh_hz`
    /// （Phase 0 探针实测 165Hz 显示器呈现 164.9fps）；不再二次重 arm，避免引入额外滞后。
    pub fn wait_frame(&self, timer: &mut FrameTimer, next_deadline: &mut Instant) {
        let now = Instant::now();
        if *next_deadline < now {
            *next_deadline = now;
        }
        self.wait_until(timer, *next_deadline);
        *next_deadline = self.pace_after_tick(Instant::now(), *next_deadline);
    }

    /// 睡到指定帧截止点（或任何窗口消息提前唤醒）；**不修改 deadline**。
    ///
    /// 供主循环按「先等到点 → 再出帧 → 再推进截止点」的显式顺序调度使用，
    /// 避免把「等待」和「推进网格」绑在一起导致早醒/补帧时跳过下一帧。
    pub fn wait_until(&self, timer: &mut FrameTimer, deadline: Instant) {
        let now = Instant::now();
        let wait_ms = deadline.saturating_duration_since(now).as_micros().div_ceil(1000) as u64;
        let _ = timer.arm(wait_ms);
        let _ = wait_for_work(Some(timer));
    }

    /// 一次出帧完成后，把帧截止点推进一帧（晚醒超过一帧时从 `now` 顺延，不追积压）。
    pub fn pace_after_tick(&self, now: Instant, deadline: Instant) -> Instant {
        advance_deadline(now, deadline, self.frame_interval())
    }

    /// 通知 DWM 完成本帧合成（高刷屏上让 `UpdateLayeredWindow` 的呈现与 vblank 对齐）。
    pub fn flush_composition() {
        unsafe {
            let _ = DwmFlush();
        }
    }
}

/// 计算下一帧截止点：**deadline 网格锚定**。
///
/// 正常情况下沿原网格前进一帧（`deadline + interval`），即使本次唤醒晚了 1ms 也不会把
/// 后续节拍整体后移（修复 1ms 定时器向上取整在 165/240Hz 下把周期拖成 7ms / 5ms 的漂移）；
/// 只有连下一个网格点都已经错过（晚醒超过一帧）时才从「现在」顺延一帧（丢弃积压，不追赶）。
fn advance_deadline(now: Instant, deadline: Instant, interval: Duration) -> Instant {
    let next = deadline + interval;
    if next <= now { now + interval } else { next }
}

/// 夹取并校验刷新率；`0` / 分母 0 / 超范围一律回退 [`FrameClock::FALLBACK_HZ`]。
fn sanitize_refresh_hz(hz: u32) -> Option<u32> {
    if (FrameClock::MIN_HZ..=FrameClock::MAX_HZ).contains(&hz) {
        Some(hz)
    } else {
        None
    }
}

fn ratio_hz(numerator: u32, denominator: u32) -> Option<u32> {
    if denominator == 0 || numerator == 0 {
        return None;
    }
    let hz = (f64::from(numerator) / f64::from(denominator)).round() as u32;
    sanitize_refresh_hz(hz)
}

/// 查询窗口所在显示器的刷新率与来源。
pub fn query_refresh_hz(hwnd: HWND) -> (u32, RefreshSource) {
    // 1) DWM 合成时序（覆盖 DRR / VRR / 混合刷新率）。
    if !hwnd.is_invalid() {
        let mut info = DWM_TIMING_INFO {
            cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        if unsafe { DwmGetCompositionTimingInfo(hwnd, &mut info) }.is_ok()
            && let Some(hz) = ratio_hz(info.rateRefresh.uiNumerator, info.rateRefresh.uiDenominator)
        {
            return (hz, RefreshSource::Dwm);
        }
        // 2) 该窗口所在显示器的当前设置（DeviceID 精确对应跨屏场景）。
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut mi = MONITORINFOEXW {
            monitorInfo: windows::Win32::Graphics::Gdi::MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor, &mut mi.monitorInfo) }.as_bool() {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let device = windows::core::PCWSTR(mi.szDevice.as_ptr());
            if unsafe { EnumDisplaySettingsW(device, ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool()
                && let Some(hz) = sanitize_refresh_hz(dm.dmDisplayFrequency)
            {
                return (hz, RefreshSource::DisplaySettings);
            }
        }
    }
    (FrameClock::FALLBACK_HZ, RefreshSource::Fallback)
}

/// 判断一个 `MsgWaitForMultipleObjectsEx` 的返回值是否表示超时（仅测试口径校验）。
#[cfg(test)]
pub fn is_timeout(rc: u32) -> bool {
    rc == WAIT_TIMEOUT.0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 定时器能建、能 arm、能等（不 panic）。
    #[test]
    fn frame_timer_arms_and_fires() {
        let mut t = FrameTimer::new().expect("创建定时器");
        t.arm(1).expect("arm");
        // 1ms 后应该很快就到期；给 100ms 余量。
        let start = std::time::Instant::now();
        let _ = wait_for_work(Some(&t));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "等待没有及时返回"
        );
    }

    /// `arm(0)` 必须等价于「立即到期」，不能因为 `(0*10_000).max(1)` 变成无限期。
    #[test]
    fn arm_zero_means_immediate() {
        let mut t = FrameTimer::new().expect("创建定时器");
        t.arm(0).expect("arm(0)");
        assert!(t.armed);
        let start = std::time::Instant::now();
        let _ = wait_for_work(Some(&t));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "arm(0) 应立即到期，实际等了 {:?}",
            start.elapsed()
        );
    }

    /// 重复 arm 必须覆盖上一次（不会残留旧的到期时刻）。
    #[test]
    fn rearm_overrides_previous() {
        let mut t = FrameTimer::new().expect("创建定时器");
        t.arm(60_000).expect("arm 长超时"); // 一分钟
        t.arm(1).expect("arm 短超时"); // 立刻覆盖成 1ms
        let start = std::time::Instant::now();
        let _ = wait_for_work(Some(&t));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "重新 arm 未生效，等了 {:?}",
            start.elapsed()
        );
    }

    /// 没有定时器时只等消息 —— 这条不能真的调用（会永久阻塞），
    /// 所以只验证 `is_timeout` 的判定口径。
    #[test]
    fn timeout_detection() {
        assert!(is_timeout(WAIT_TIMEOUT.0));
        assert!(!is_timeout(WAIT_OBJECT_0.0));
    }

    /// P5：刷新率校验 / DWM 比例换算覆盖 60 / 120 / 165 / 180 / 240 / 360Hz，异常值回退 60。
    #[test]
    fn frame_clock_sanitizes_high_refresh_rates() {
        for hz in [30, 60, 120, 144, 165, 180, 240, 360] {
            assert_eq!(sanitize_refresh_hz(hz), Some(hz));
            let clock = FrameClock::from_hz(hz, RefreshSource::DisplaySettings);
            assert_eq!(clock.refresh_hz(), hz);
            assert_eq!(clock.source(), RefreshSource::DisplaySettings);
            assert_eq!(clock.frame_interval(), Duration::from_micros(1_000_000 / u64::from(hz)));
        }
        for bad in [0, 1, 29, 361, 1000] {
            assert_eq!(sanitize_refresh_hz(bad), None, "{bad}Hz 应拒绝");
            let clock = FrameClock::from_hz(bad, RefreshSource::Dwm);
            assert_eq!(clock.refresh_hz(), FrameClock::FALLBACK_HZ);
            assert_eq!(clock.source(), RefreshSource::Fallback);
        }
        // DWM UNSIGNED_RATIO：59.94Hz≈60000/1001、165Hz=165/1、239.76Hz=240000/1001。
        assert_eq!(ratio_hz(165, 1), Some(165));
        assert_eq!(ratio_hz(180, 1), Some(180));
        assert_eq!(ratio_hz(240, 1), Some(240));
        assert_eq!(ratio_hz(60_000, 1001), Some(60));
        assert_eq!(ratio_hz(240_000, 1001), Some(240));
        assert_eq!(ratio_hz(0, 0), None);
        assert_eq!(ratio_hz(60, 0), None);
    }

    /// P5/P4：帧截止点沿 deadline 网格前进（不因提前唤醒或晚醒 1ms 而漂移）；
    /// 落后超过一帧则从现在顺延一帧（不追赶累积）。
    #[test]
    fn frame_deadline_does_not_drift_or_catch_up() {
        let now = Instant::now();
        let interval = Duration::from_micros(1_000_000 / 165);
        let deadline = now + Duration::from_millis(2);
        assert_eq!(
            advance_deadline(now, deadline, interval),
            deadline + interval,
            "沿 deadline 网格前进一帧，不因提前醒来而回退或停留在原截止点"
        );
        let late = now + Duration::from_secs(1);
        assert_eq!(
            advance_deadline(late, deadline, interval),
            late + interval,
            "落后超过一帧时从现在顺延一帧，不累积追赶"
        );
        // 晚醒 1ms（小于一帧）：仍锚定在原网格的下一帧，而不是 now + interval。
        let slightly_late = deadline + Duration::from_millis(1);
        assert_eq!(
            advance_deadline(slightly_late, deadline, interval),
            deadline + interval,
            "晚醒不足一帧时仍应落在 deadline 网格上"
        );
    }

    /// P4：`advance_deadline` 网格锚定在 165 / 240Hz、每帧工作 1ms 时，60 帧平均周期 ≈ 1/刷新率（±0.5ms），
    /// 且晚醒超过一帧时跳过而非累积追赶（模拟 1ms 取整定时器：等待 = ceil(剩余 / 1ms)）。
    #[test]
    fn p4_frame_clock_grid_cadence() {
        for hz in [165u32, 240] {
            let clock = FrameClock::from_hz(hz, RefreshSource::DisplaySettings);
            let interval = clock.frame_interval();
            let mut now = Instant::now();
            let mut deadline = now;
            let mut wakes: Vec<Instant> = Vec::new();
            for _ in 0..60 {
                // 模拟 wait_frame：deadline 落后则钳到 now，再按 1ms 向上取整等待。
                if deadline < now {
                    deadline = now;
                }
                let wait_us = deadline.saturating_duration_since(now).as_micros();
                let wait_ms = wait_us.div_ceil(1000).max(1);
                now += Duration::from_millis(wait_ms as u64);
                wakes.push(now);
                // 每帧工作 1ms。
                now += Duration::from_millis(1);
                deadline = advance_deadline(now, deadline, interval);
            }
            let periods: Vec<f64> = wakes.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0).collect();
            let avg = periods.iter().sum::<f64>() / periods.len() as f64;
            let expected = clock.frame_interval().as_secs_f64() * 1000.0;
            assert!(
                (avg - expected).abs() <= 0.5,
                "{hz}Hz 60 帧平均周期应 ≈ {expected:.3}ms（±0.5ms），实际 {avg:.3}ms"
            );
            // 晚醒超过一帧：从 now 顺延一帧，丢弃积压。
            let far_late = wakes[0] + interval * 3;
            let next = advance_deadline(far_late, wakes[0], interval);
            assert_eq!(next, far_late + interval, "{hz}Hz 晚醒超过一帧时必须跳过积压");
        }
    }

    /// P5：`FrameClock::wait_frame` 在 165 / 240Hz 下能按对应节拍唤醒（不写死 50ms）。
    #[test]
    fn frame_clock_wait_frame_paces_at_display_rate() {
        begin_high_resolution_timers();
        let mut timer = FrameTimer::new().expect("创建定时器");
        for hz in [165u32, 240] {
            let clock = FrameClock::from_hz(hz, RefreshSource::DisplaySettings);
            let start = Instant::now();
            let mut deadline = start;
            for _ in 0..3 {
                clock.wait_frame(&mut timer, &mut deadline);
            }
            let expected = clock.frame_interval() * 3;
            let actual = start.elapsed();
            assert!(
                actual >= expected / 2 && actual < expected * 2,
                "{hz}Hz 3 帧应约 {expected:?}（1ms 精度下不得被 15.6ms 粒度拖慢到 >2×），实际 {actual:?}"
            );
        }
        end_high_resolution_timers();
    }
}
