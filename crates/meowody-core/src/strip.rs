// SPDX-License-Identifier: GPL-3.0-only
//! 任务栏「间隙」计算：`strip_start`。
//!
//! # 来源与许可证
//!
//! 算法移植自 [`mgvs/winstats`](https://github.com/mgvs/winstats) 的 `src/taskbar.rs:231-247`
//! （MIT 许可）。需求 §8.4 与 §9.1 明确要求「直接移植 `strip_start` 纯函数与它的单测」。
//! 移植时只保留数学部分，去掉了它周围的 GDI / `UpdateLayeredWindow` 代码（那是它的画法，
//! 我们的渲染管线是 wgpu，见 R-1）。文件名与函数名、参数顺序、语义、单测用例均与原实现一致，
//! 便于将来与上游对照。
//!
//! 原始注释（保留原意）：`Place along either taskbar axis. An unknown notification boundary
//! makes the leading edge the safest fallback.`
//!
//! # 语义
//!
//! 在 `[start, end)` 这段任务栏主轴空间里，为长度 `len` 的本软件窗口选一个起点：
//!
//! - `anchor` = 通知区（托盘）在主轴上的边界位置。**左侧任务栏**时它是 `None`（副屏没有
//!   `TrayNotifyWnd`，见 §8.4），此时退回「从 `start` 开始」这种最安全的贴边方式。
//! - `leading = true` 表示从主轴起点（`start`）那一侧排，否则从 `anchor` 一侧排。
//! - `offset` 是用鼠标拖动等场景下的额外位移，会被夹在 `[0, last_start - start]`，
//!   **不会把窗口推出可放置区间**。
//!
//! 放不下（`end <= start`、`len <= 0`、或`last_start < start`）时返回 `None`，
//! 调用方必须 `restore()` + `ShowWindow(SW_HIDE)`，**不是让窗口溢出**（§8.4）。

/// 在 `[start, end)` 主轴空间内为长度 `len` 的窗口选起点。
///
/// 需求 §8.4 给定的单测：`strip_start(0, 2560, Some(2455), 314, false, 0) == Some(2141)`。
///
/// # 参数
///
/// - `start` / `end`：任务栏客户区在主轴上的区间，单位 Px（**必须是物理像素**）。
/// - `anchor`：托盘通知区的边界位置；`None` 表示未知（副屏竖排任务栏的常见情况）。
/// - `len`：本软件窗口沿主轴的长度，单位 Px。
/// - `leading`：为 `true` 时贴主轴起点排，否则贴 `anchor` 一侧排。
/// - `offset`：额外位移，自动夹进合法区间。
pub fn strip_start(start: i32, end: i32, anchor: Option<i32>, len: i32, leading: bool, offset: i32) -> Option<i32> {
    if end <= start || len <= 0 {
        return None;
    }
    // 最靠后的合法起点：不能超过 anchor，也不能超过 end。
    let last_start = anchor.unwrap_or(end).min(end) - len;
    if last_start < start {
        return None;
    }
    let offset = offset.clamp(0, last_start - start);
    Some(match (leading, anchor) {
        (true, _) => start + offset,
        (false, Some(_)) => last_start - offset,
        (false, None) => start,
    })
}

/// [`strip_start`] 的 Epx 友好包装：`len` 以 Epx 给出，按 `dpi` 换算成 Px 后再算。
///
/// AC-8.3 要求「可用任务栏间隙不足 360 Epx 时按可用间隙压缩」。本函数只回答
/// 「360 Epx 放不放得下」；放不下时由调用方决定压缩到多少，再回调 [`strip_start`]。
pub fn strip_start_epx(
    start: i32,
    end: i32,
    anchor: Option<i32>,
    len_epx: i32,
    dpi: u32,
    leading: bool,
    offset: i32,
) -> Option<i32> {
    let len_px = crate::units::px_from_epx(len_epx, crate::units::dpi_or_base(dpi));
    strip_start(start, end, anchor, len_px, leading, offset)
}

/// 可放置的最大主轴长度（Px）：`[start, end)` 去掉被 `anchor` 占掉的部分。
///
/// 返回 0 表示放不下任何东西。用于 AC-8.3 的「按可用间隙压缩」——先问最大可用长度，
/// 再用它对 [`crate::layout::LayoutInput::host_len_px`] 取 min。
pub fn available_len(start: i32, end: i32, anchor: Option<i32>) -> i32 {
    if end <= start {
        return 0;
    }
    let limit = anchor.unwrap_or(end).min(end);
    (limit - start).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 上游 `winstats` 的单测，逐条照搬（需求 §8.4 明确要求）。
    #[test]
    fn strip_respects_native_or_measured_boundary() {
        assert_eq!(strip_start(0, 2560, Some(2455), 314, false, 0), Some(2141));
        assert_eq!(strip_start(0, 2560, Some(2455), 314, false, -100), Some(2141));
        assert_eq!(strip_start(0, 2560, Some(2455), 314, true, 5000), Some(2141));
        assert_eq!(strip_start(0, 2560, Some(240), 314, false, 0), None);
    }

    /// 上游第二条单测：未知边界退回主轴起点；空间不够则 `None`。
    #[test]
    fn strip_falls_back_to_leading_edge() {
        assert_eq!(strip_start(0, 2560, None, 314, false, 0), Some(0));
        assert_eq!(strip_start(0, 240, None, 314, true, 0), None);
    }

    /// 需求 §8.4 单独点名的那个用例必须过（重复一次，防止上游两点被误删）。
    #[test]
    fn spec_named_case() {
        assert_eq!(strip_start(0, 2560, Some(2455), 314, false, 0), Some(2141));
    }

    #[test]
    fn degenerate_ranges_return_none() {
        assert_eq!(strip_start(100, 100, None, 10, true, 0), None); // end == start
        assert_eq!(strip_start(200, 100, None, 10, true, 0), None); // end < start
        assert_eq!(strip_start(0, 2560, None, 0, true, 0), None); // len == 0
        assert_eq!(strip_start(0, 2560, None, -5, true, 0), None); // len < 0
    }

    /// `leading = true` 时总是贴主轴起点（加夹住的 offset）。
    #[test]
    fn leading_places_at_start_plus_offset() {
        assert_eq!(strip_start(10, 1000, Some(900), 100, true, 0), Some(10));
        assert_eq!(strip_start(10, 1000, Some(900), 100, true, 50), Some(60));
        // last_start = min(900,1000) - 100 = 800；可移动范围 [10,800]，宽 790。
        // offset 超界被夹到 790，故起点 = 10 + 790 = 800。
        assert_eq!(strip_start(10, 1000, Some(900), 100, true, 99_999), Some(800));
    }

    /// `leading = false` + `anchor = Some` 时贴 anchor 一侧，offset 向主轴起点方向回退。
    #[test]
    fn trailing_places_at_boundary_minus_offset() {
        assert_eq!(strip_start(0, 2560, Some(1000), 200, false, 0), Some(800));
        assert_eq!(strip_start(0, 2560, Some(1000), 200, false, 100), Some(700));
        // 负 offset 与超界 offset 都夹到 0
        assert_eq!(strip_start(0, 2560, Some(1000), 200, false, -100), Some(800));
        assert_eq!(strip_start(0, 2560, Some(1000), 200, false, 99_999), Some(0));
    }

    /// 未知 anchor 且 `leading = false` 时也退回起点（上游的兜底语义）。
    #[test]
    fn unknown_anchor_always_falls_back_to_start() {
        assert_eq!(strip_start(50, 1000, None, 100, false, 0), Some(50));
        assert_eq!(strip_start(50, 1000, None, 100, false, 500), Some(50));
    }

    /// 结果必须永远落在 `[start, last_start]` 区间内——这是「窗口不溢出」的形式化保证。
    #[test]
    fn result_always_within_placeable_range() {
        for start in [0, 5, 100, -500] {
            for end in [start + 1, start + 100, start + 2560] {
                for anchor in [None, Some(end - 1), Some(start), Some(end / 2 + start / 2)] {
                    for len in [1, 10, 314, 360] {
                        for leading in [true, false] {
                            for offset in [-1000, -1, 0, 1, 500, 100_000] {
                                if let Some(pos) = strip_start(start, end, anchor, len, leading, offset) {
                                    assert!(
                                        pos >= start,
                                        "pos {pos} < start {start} ({start},{end},{anchor:?},{len},{leading},{offset})"
                                    );
                                    assert!(
                                        pos + len <= anchor.unwrap_or(end).min(end),
                                        "pos+len {} > limit ({start},{end},{anchor:?},{len},{leading},{offset})",
                                        pos + len
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// 真实场景：本机主栏 2560×1440，托盘在底部占 272 Px，要放 314 Px 的窗口。
    #[test]
    fn local_main_taskbar_scenario() {
        // 主栏底部的 TrayNotifyWnd 高度 272（§8.4 实测），主轴 1440，扣掉后可用 1168
        assert_eq!(strip_start(0, 1440, Some(1440 - 272), 314, false, 0), Some(854));
        // 副栏 1600 高、无 TrayNotifyWnd → anchor None，从起点排
        assert_eq!(strip_start(0, 1600, None, 314, false, 0), Some(0));
    }

    /// Epx 包装：144 dpi 下 360 Epx = 540 Px。
    #[test]
    fn epx_wrapper_converts_len() {
        assert_eq!(strip_start_epx(0, 1600, None, 360, 144, true, 0), Some(0));
        // 1600 装得下 540
        assert_eq!(strip_start_epx(0, 540, None, 360, 144, true, 0), Some(0));
        // 539 装不下 540
        assert_eq!(strip_start_epx(0, 539, None, 360, 144, true, 0), None);
    }

    #[test]
    fn available_len_respects_anchor() {
        assert_eq!(available_len(0, 2560, None), 2560);
        assert_eq!(available_len(0, 2560, Some(2455)), 2455);
        assert_eq!(available_len(0, 2560, Some(99_999)), 2560); // anchor 超界被夹到 end
        assert_eq!(available_len(0, 2560, Some(-5)), 0); // 负 anchor 夹到 0
        assert_eq!(available_len(100, 100, None), 0);
        assert_eq!(available_len(200, 100, None), 0);
    }
}
