// SPDX-License-Identifier: GPL-3.0-only
//! 进程级 DPI 感知（AC-MD1.1 / AC-MD1.2 / AC-8.1 的**前置条件**）。
//!
//! # 为什么必须有这个模块
//!
//! 没有声明 DPI 感知的进程是 **DPI UNAWARE**：Windows 会把它当成画在 96 dpi
//! 上的位图，跨屏时整体拉伸。后果对我们这门手艺是致命的：
//!
//! - `GetDpiForWindow` 恒返回 96 —— §3 的 Epx→Px 换算永远按 96 算，
//!   在 144 dpi 的任务栏上就得到 2/3 尺寸的窗口（AC-MD1.2 直接失败）；
//! - `WM_DPICHANGED` 根本不会投递 —— 跨屏后既不重排也不重建（AC-7.2）；
//! - `GetMonitorInfoW` 的工作区仍是逻辑值，`compute_layout` 的可用长度算错，
//!   AC-8.3 的降级判定跟着错。
//!
//! M8 开局实测：`GetProcessDpiAwareness` 返回 `UNAWARE`（0），本机副屏是
//! 144 dpi，也就是说**在此之前所有非 96 dpi 的结论都不成立**。
//!
//! # 为什么用运行时调用而不是 manifest
//!
//! 两种做法都能达到 Per-Monitor V2。这里选运行时调用的理由：
//!
//! - manifest 需要 `winresource` 构建依赖，**M9 的打包步骤本来就要加**
//!   （图标 + 版本信息），到那时把 `dpiAware/dpiAwareness` 一并写进同一份
//!   manifest，工作量只有一次；
//! - 运行时调用可以在**失败时降级并记日志**，manifest 写坏了是启动即模糊，
//!   排查成本高得多；
//! - 单测能直接调用并断言返回值，不需要为验证一个 manifest 字段去解析 PE 资源。
//!
//! 约束：**必须在创建任何窗口之前调用**。`main` 的第一行就是它。

use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetAwarenessFromDpiAwarenessContext,
    GetProcessDpiAwareness, GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext,
};

/// 把当前线程设成 Per-Monitor V2（并因此把整个进程设成 PMv2）。
///
/// 返回值是**设置之后**实际生效的级别，便于调用方记日志：
///
/// - `Ok(Awareness::PerMonitorV2)` —— 完全生效；
/// - `Ok(其他)` —— 进程已被 manifest 或更早期调用固定成别的级别，
///   这时功能会退化，调用方应记 warn（见 [`Session::start`]）；
/// - `Err` —— Win32 调用失败（例如在创建窗口之后才调用，返回 `ERROR_ACCESS_DENIED`）。
///
/// [`Session::start`]: ../meowody_app/session/struct.Session.html
pub fn enable_per_monitor_v2() -> Result<Awareness, DpiError> {
    // SAFETY: 只改本进程的 DPI 感知状态，无指针、无所有权转移。
    unsafe {
        // 先记下调用前的状态：进程若已被别处固定，`SetProcessDpiAwarenessContext`
        // 会返回 ERROR_ACCESS_DENIED，这时**不算致命**（可能是 manifest 已经设好了）。
        let before = current_awareness();
        if let Err(e) = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) {
            let after = current_awareness();
            // 已经是 PMv2（manifest 抢先设好）就当成功。
            if after == Awareness::PerMonitorV2 {
                return Ok(after);
            }
            return Err(DpiError {
                message: format!("SetProcessDpiAwarenessContext 失败：{e}（调用前 {before:?}，调用后 {after:?}）"),
            });
        }
        Ok(current_awareness())
    }
}

/// 当前进程的 DPI 感知级别（`PROCESS_DPI_AWARENESS` 的三档）。
///
/// 用 `GetThreadDpiAwarenessContext` 而不是 `GetProcessDpiAwareness`：
/// 后者在 Per-Monitor V1/V2 下都返回 `PER_MONITOR_AWARE`，**区分不出 v2**，
/// 而 v2 才保证 `WM_DPICHANGED` 带正确的建议矩形。
pub fn current_awareness() -> Awareness {
    // SAFETY: 只读查询。
    unsafe {
        let ctx = GetThreadDpiAwarenessContext();
        // P2-25：`GetAwarenessFromDpiAwarenessContext` 对 V1 与 V2 同返回 2，
        // 区分不出 v2；先用 `AreDpiAwarenessContextsEqual` 精确判 V2。
        if AreDpiAwarenessContextsEqual(ctx, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool() {
            return Awareness::PerMonitorV2;
        }
        let aw = GetAwarenessFromDpiAwarenessContext(ctx);
        // `DPI_AWARENESS`：INVALID = -1, UNAWARE = 0, SYSTEM_AWARE = 1,
        // PER_MONITOR_AWARE = 2（此处只剩 V1，V2 已在上面精确判定）。
        match aw.0 {
            0 => Awareness::Unaware,
            1 => Awareness::SystemAware,
            2 => Awareness::PerMonitorV1,
            _ => Awareness::Invalid,
        }
    }
}

/// 进程的粗粒度感知级别（诊断用）。
///
/// 注意 `PerMonitor` 与 `PerMonitorV2` 在这里**分不开**，判 v2 请用
/// [`current_awareness`]。
pub fn process_awareness() -> ProcessAwareness {
    // SAFETY: 只读查询。
    unsafe {
        match GetProcessDpiAwareness(Some(GetCurrentProcess())) {
            Ok(pa) => match pa.0 {
                0 => ProcessAwareness::Unaware,
                1 => ProcessAwareness::SystemAware,
                2 => ProcessAwareness::PerMonitorAware,
                _ => ProcessAwareness::Unknown,
            },
            Err(_) => ProcessAwareness::Unknown,
        }
    }
}

/// DPI 感知级别（线程/上下文视角）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Awareness {
    Invalid,
    Unaware,
    SystemAware,
    /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE`（V1；V2 由 `AreDpiAwarenessContextsEqual` 精确判定）。
    PerMonitorV1,
    /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`。
    PerMonitorV2,
}

impl Awareness {
    /// 是否是「每屏感知」——即满足 §6 对跨屏重排的要求。
    pub fn is_per_monitor(self) -> bool {
        matches!(self, Self::PerMonitorV1 | Self::PerMonitorV2)
    }

    /// 稳定的短名（日志与历史记录里用，避免 `{:?}` 随重构变动）。
    pub fn name(self) -> &'static str {
        match self {
            Self::Invalid => "INVALID",
            Self::Unaware => "UNAWARE",
            Self::SystemAware => "SYSTEM_AWARE",
            Self::PerMonitorV1 => "PER_MONITOR_AWARE_V1",
            Self::PerMonitorV2 => "PER_MONITOR_AWARE_V2",
        }
    }
}

/// 进程粒度感知级别（诊断用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessAwareness {
    Unknown,
    Unaware,
    SystemAware,
    PerMonitorAware,
}

impl ProcessAwareness {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "UNKNOWN",
            Self::Unaware => "UNAWARE",
            Self::SystemAware => "SYSTEM_AWARE",
            Self::PerMonitorAware => "PER_MONITOR_AWARE",
        }
    }
}

/// DPI 感知设置失败。
#[derive(Debug, Clone)]
pub struct DpiError {
    pub message: String,
}

impl std::fmt::Display for DpiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DPI 感知：{}", self.message)
    }
}

impl std::error::Error for DpiError {}

/// 把任务栏 DPI 折算成 §3 的缩放因子（`dpi / 96.0`）。
///
/// 单独成函数是为了让纯逻辑（布局）能拿它做单测，不必碰 Win32。
pub fn scale_of(dpi: u32) -> f32 {
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

/// §8.4 的 Epx→Px 换算：`(epx * dpi + 48) / 96`（四舍五入，不是截断）。
///
/// 用整数运算，避免 `f32` 在 120 dpi 这类非 2 的幂上产生 ±1 px 抖动
/// —— AC-8.1 要求 360 Epx 恒定，抖动 1 px 会让 360±2 的窗口收紧。
pub fn epx_to_px(epx: i32, dpi: u32) -> i32 {
    // dpi == 0 只在查询失败时出现，按 96（1:1）处理，绝不能当成 1 dpi
    // ——那会把 360 Epx 算成 4 px。
    let dpi = if dpi == 0 { 96 } else { dpi } as i32;
    (epx * dpi + 48) / 96
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epx_to_px_matches_ac81_table() {
        // AC-8.1：360 Epx 在 96/120/144/192 dpi 下分别是 360/450/540/720 Px。
        for (dpi, px) in [(96u32, 360i32), (120, 450), (144, 540), (192, 720)] {
            assert_eq!(epx_to_px(360, dpi), px, "{dpi} dpi");
        }
    }

    #[test]
    fn epx_to_px_rounds_not_truncates() {
        // 12 Epx @ 144 dpi = 18 px（AC-MD1.3 的正文字号）。
        assert_eq!(epx_to_px(12, 144), 18);
        // 1 Epx @ 120 dpi = 1.25 → 1（四舍五入）；截断也是 1，取另一例区分：
        // 3 Epx @ 120 dpi = 3.75 → 4（截断会得 3）。
        assert_eq!(epx_to_px(3, 120), 4);
        // 5 Epx @ 144 dpi = 7.5 → 8（截断得 7）。
        assert_eq!(epx_to_px(5, 144), 8);
    }

    #[test]
    fn epx_to_px_never_divides_by_zero() {
        assert_eq!(epx_to_px(360, 0), 360);
    }

    #[test]
    fn scale_of_is_identity_at_96() {
        assert_eq!(scale_of(96), 1.0);
        assert_eq!(scale_of(0), 1.0);
        assert!((scale_of(144) - 1.5).abs() < f32::EPSILON);
    }

    #[test]
    fn awareness_names_are_stable() {
        // 历史记录里引用这些字符串，改了就是破坏记录可比性。
        assert_eq!(Awareness::PerMonitorV1.name(), "PER_MONITOR_AWARE_V1");
        assert_eq!(Awareness::PerMonitorV2.name(), "PER_MONITOR_AWARE_V2");
        assert_eq!(Awareness::Unaware.name(), "UNAWARE");
        assert!(Awareness::PerMonitorV1.is_per_monitor());
        assert!(Awareness::PerMonitorV2.is_per_monitor());
        assert!(!Awareness::SystemAware.is_per_monitor());
    }

    #[test]
    fn enabling_dpi_awareness_is_idempotent() {
        // 第二次调用必须是 Ok 而不是 ERROR_ACCESS_DENIED 冒出去：
        // 产品每次 Session::start 都会调一次，测试进程里也会调。
        let first = enable_per_monitor_v2();
        assert!(first.is_ok(), "首次设置应当成功：{first:?}");
        assert_eq!(first.unwrap(), Awareness::PerMonitorV2);
        let second = enable_per_monitor_v2();
        assert!(second.is_ok(), "重复设置应当视为成功：{second:?}");
        assert_eq!(second.unwrap(), Awareness::PerMonitorV2);
        assert_eq!(current_awareness(), Awareness::PerMonitorV2);
    }
}
