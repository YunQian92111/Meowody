// SPDX-License-Identifier: GPL-3.0-only
//! 恢复策略：**纯函数**，不碰 Win32（AC-7.1 ~ AC-7.6 / AC-MD2.*）。
//!
//! # 为什么要单独抽出来
//!
//! 「Explorer 重启 / 拔插显示器 / 改 DPI 之后该做什么」是本里程碑最容易写错、
//! 也最难在真机上重复验证的部分：真拔一次线要用户配合，重启一次 Explorer
//! 要 10 秒。把它做成**只依赖输入结构体的决策函数**，就能用单测穷举：
//!
//! - 任务栏还在不在（`alive`）；
//! - 尺寸/DPI/显示器身份变了没有（`geometry_changed`）；
//! - 当前内嵌的是不是**该嵌的那一条**（`chosen`）。
//!
//! 会话层只负责把 `Plan` 执行下去。
//!
//! # 判定顺序（顺序本身就是需求）
//!
//! 1. **显示的开关**优先：用户点了「隐藏媒体条」，无论发生什么都不要重建。
//! 2. **任务栏消失** ⇒ 必须重建（Explorer 重启时旧 `hwnd` 直接失效）。
//! 3. **几何变化** ⇒ 重建（厚度变了、DPI 变了、换屏了；重排不够，因为
//!    客户区尺寸变了要重设 surface 与 frame）。
//! 4. 否则**什么都不做**。

use meowody_win::{Taskbar, TaskbarGeometry};

/// 当前内嵌的那条任务栏的身份快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    /// 任务栏窗口句柄（`0` 表示还没嵌）。
    pub hwnd: isize,
    /// 客户区尺寸 `(w, h)`，**Px**。
    pub client: (i32, i32),
    /// 显示器 DPI。
    pub dpi: u32,
    /// 显示器身份（`DeviceID` 字符串，AC-MD2.3 要求一律用它，不用序号）。
    pub device_id: Option<String>,
}

impl Attached {
    /// 还没内嵌任何任务栏。
    pub fn none() -> Self {
        Self {
            hwnd: 0,
            client: (0, 0),
            dpi: 0,
            device_id: None,
        }
    }

    /// 从「当前持有的任务栏 + 几何 + DeviceID」构造。
    pub fn of(taskbar: &Taskbar, geometry: &TaskbarGeometry, device_id: Option<String>) -> Self {
        Self {
            hwnd: taskbar.hwnd.0 as isize,
            client: (geometry.client.w, geometry.client.h),
            dpi: geometry.dpi,
            device_id,
        }
    }

    /// 是否已内嵌。
    pub fn is_attached(&self) -> bool {
        self.hwnd != 0
    }
}

/// 一帧结束后该做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// 什么都不做。
    Nothing,
    /// 只重排（尺寸没变，只是位置或 DPI 变了）。
    Relayout,
    /// 完全重建：detach → 重新发现任务栏 → attach → 重排。
    Rebuild,
    /// 用户隐藏了媒体条，且**没有**需要重建的系统事件。
    Hidden,
}

impl Plan {
    pub fn name(self) -> &'static str {
        match self {
            Self::Nothing => "Nothing",
            Self::Relayout => "Relayout",
            Self::Rebuild => "Rebuild",
            Self::Hidden => "Hidden",
        }
    }
}

/// 一次检查的完整输入。
#[derive(Debug, Clone, Copy)]
pub struct RecoveryInput {
    /// 用户当前是否希望媒体条可见。
    pub visible: bool,
    /// 任务栏窗口是否仍然有效（`IsWindow`）。
    pub taskbar_alive: bool,
    /// 系统刚刚广播了需要重建的事件（`TaskbarCreated` / `WM_DISPLAYCHANGE`）。
    pub force_rebuild: bool,
    /// 系统刚刚广播了需要重排的事件（`WM_SETTINGCHANGE`，通常意味着 DPI 变了）。
    pub force_relayout: bool,
}

/// 决定这一轮要做什么。
///
/// `attached` 是**当前**持有的状态，`now` 是**这一轮重新查到**的状态。
/// 两者不同即需要重建（见模块文档的判定顺序）。
pub fn decide(input: RecoveryInput, attached: &Attached, now: &Attached) -> Plan {
    // 1) 隐藏态：只要没有强制重建事件，就一律不动。
    //    注意隐藏时 `attached.hwnd == 0`（已经 detach），所以不能拿 attached 判「消失」。
    if !input.visible {
        return if input.force_rebuild {
            Plan::Rebuild
        } else {
            Plan::Hidden
        };
    }

    // 2) 任务栏窗口没了（Explorer 重启 / 该任务栏被移除）⇒ 重建。
    if !input.taskbar_alive {
        return Plan::Rebuild;
    }

    // 3) 系统说拓扑变了 ⇒ 重建（即使 hwnd 还活着，内容也可能整条换过）。
    if input.force_rebuild {
        return Plan::Rebuild;
    }

    // 4) 几何 / DPI / 显示器身份变化 ⇒ 重建。
    //    为什么不是 Relayout：客户区尺寸变了必须重设 surface 与 `Frame`，
    //    只重排会让呈现在错误的尺寸上（M2 的 layered surface 尺寸是固定的）。
    if attached != now {
        return Plan::Rebuild;
    }

    // 5) DPI 设置变化广播但几何暂未更新（`WM_SETTINGCHANGE` 早于实际生效）⇒ 重排。
    if input.force_relayout {
        return Plan::Relayout;
    }

    Plan::Nothing
}

/// 真机取证（批次 12，2026-12-25；同日晚二修）：这一轮是不是「当前任务栏几何瞬时查不到」的缺口。
///
/// 改 DPI 时 Windows 先广播 `WM_SETTINGCHANGE`、随后才把任务栏重排完（最后还有
/// `WM_DISPLAYCHANGE`）。在第一个广播到达的那一刻，`Shell_TrayWnd` 的客户区**瞬时为 0**：
/// `meowody_win::taskbar::find_all()` → `query()` 见 `w <= 0 || h <= 0` 返回 `None`，
/// 主栏没进候选，只剩副栏（真机日志实证：候选清单只剩
/// `0xf06e6 primary=false 72x1600@144`，且 `主任务栏被跳过 hwnd=0x2509ec valid=true visible=true queried=false`）。
/// `recovery_choice::choose()` 依「任意一条」兜底选中副栏 → `decide` 见 `attached != now` 判 `Rebuild`
/// → 媒体条被嵌到另一块屏的任务栏上；约 0.6 s 后 DisplayChange 到达才回到主栏（肉眼可见的闪栏）。
///
/// **二修（21:20 真机新证据）**：第一次修复用「`!force_rebuild`」把这类缺口挡在
/// `WM_SETTINGCHANGE` 上；但随后抓到 `收到系统广播 events=DisplayChange+SettingChange` →
/// `恢复：重建 host before="hwnd=0x2509ec 48x1440@96" after="hwnd=0xf06e6 72x1600@144"`
/// —— **合并广播**里带了 DisplayChange，`needs_rebuild()` 为真，旧判据失守：明明还是同一个
/// 瞬时缺口（`Shell_TrayWnd` 这一轮根本没进 `find_all()`），却被当成真拓扑变化换到了另一块屏。
/// 所以判据**不看广播类型**，只看这一轮当前任务栏的几何到底查没查到：
/// - 我们确实嵌着一条（`attached.is_attached()`），且那条任务栏窗口还活着（`IsWindow`）；
/// - 这一轮 `find_all()` 里**没有**它（`attached_queried == false`：客户区瞬时为 0 被 `query()` 跳过）；
/// - 这一轮选出来的不是它（或者什么都没选出来）。
///
/// 满足时 `now` 沿用 `attached`（见 [`effective_now`]）。**调用方还必须**把这一轮的
/// `force_rebuild` 按掉、改记一次 `force_relayout`（`session.rs::apply_recovery` 二修）——
/// 否则 `decide` 的第 3 条仍会因 DisplayChange 直接判 `Rebuild`，`now_tb` 还是被选出来的副栏。
/// 真正该换栏时（显示拓扑变化 / 目标屏换了任务栏窗口）当前任务栏的几何是查得到的
/// （`attached_queried == true`）或窗口已经死了（`current_alive == false`），照常 `Rebuild`。
pub fn transient_gap(
    attached: &Attached,
    current_alive: bool,
    attached_queried: bool,
    chosen: Option<&Attached>,
) -> bool {
    attached.is_attached() && current_alive && !attached_queried && chosen.map(|n| n.hwnd) != Some(attached.hwnd)
}

/// 把 `choose()` 选出来的身份折算成这一轮「实际该嵌的」身份 [`Attached`]。
///
/// 唯一偏离「选什么就是什么」的情形是 [`transient_gap`]：沿用 `attached`。
/// 其余情形就是 `chosen`，没有候选则是 [`Attached::none`]（未嵌）。
pub fn effective_now(
    attached: &Attached,
    current_alive: bool,
    attached_queried: bool,
    chosen: Option<Attached>,
) -> Attached {
    if transient_gap(attached, current_alive, attached_queried, chosen.as_ref()) {
        attached.clone()
    } else {
        chosen.unwrap_or_else(Attached::none)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attached(hwnd: isize, w: i32, h: i32, dpi: u32) -> Attached {
        Attached {
            hwnd,
            client: (w, h),
            dpi,
            device_id: Some("\\\\?\\DISPLAY#AAA#1&2&3#{guid}".into()),
        }
    }

    fn input(visible: bool, alive: bool) -> RecoveryInput {
        RecoveryInput {
            visible,
            taskbar_alive: alive,
            force_rebuild: false,
            force_relayout: false,
        }
    }

    #[test]
    fn steady_state_does_nothing() {
        let a = attached(0x1000, 48, 1440, 96);
        assert_eq!(decide(input(true, true), &a, &a), Plan::Nothing);
    }

    #[test]
    fn explorer_restart_forces_rebuild() {
        // AC-7.1：旧 hwnd 立刻失效。
        let a = attached(0x1000, 48, 1440, 96);
        assert_eq!(decide(input(true, false), &a, &a), Plan::Rebuild);
    }

    #[test]
    fn taskbar_created_broadcast_rebuilds_even_if_hwnd_looks_alive() {
        // 实测：Explorer 重启的瞬间，旧 hwnd 可能还没被标记成失效，
        // 必须无条件听广播，否则会一直往一个僵尸句柄上呈现。
        let a = attached(0x1000, 48, 1440, 96);
        let inp = RecoveryInput {
            force_rebuild: true,
            ..input(true, true)
        };
        assert_eq!(decide(inp, &a, &a), Plan::Rebuild);
    }

    #[test]
    fn dpi_change_relayouts() {
        // AC-7.2：WM_SETTINGCHANGE 但尺寸还没变（Explorer 稍后才重排）。
        let a = attached(0x1000, 48, 1440, 96);
        let inp = RecoveryInput {
            force_relayout: true,
            ..input(true, true)
        };
        assert_eq!(decide(inp, &a, &a), Plan::Relayout);
    }

    #[test]
    fn dpi_change_rebuilds_when_geometry_follows() {
        // 实际 DPI 从 96 → 144，客户区厚度不变但 DPI 变了。
        let a = attached(0x1000, 48, 1440, 96);
        let now = attached(0x1000, 48, 1440, 144);
        assert_eq!(decide(input(true, true), &a, &now), Plan::Rebuild);
    }

    #[test]
    fn thickness_change_rebuilds() {
        // AC-MD3.1：48 Px 与 72 Px 任务栏之间切换。
        let a = attached(0x1000, 48, 1440, 96);
        let now = attached(0x1000, 72, 1600, 144);
        assert_eq!(decide(input(true, true), &a, &now), Plan::Rebuild);
    }

    #[test]
    fn monitor_change_rebuilds_even_with_identical_geometry() {
        // AC-MD2.3 的核心：两块屏恰好同分辨率同 DPI 时，
        // **只有 DeviceID 能区分**「换屏了没有」。这正是 v1 用序号串位的地方。
        let a = Attached {
            hwnd: 0x1000,
            client: (48, 1440),
            dpi: 96,
            device_id: Some("\\\\?\\DISPLAY#A#1#{g}".into()),
        };
        let now = Attached {
            device_id: Some("\\\\?\\DISPLAY#B#1#{g}".into()),
            ..a.clone()
        };
        assert_eq!(decide(input(true, true), &a, &now), Plan::Rebuild);
    }

    #[test]
    fn missing_device_id_is_not_a_change() {
        // AC-MD2.4：DeviceID 查不到时不能因为 `None == Some` 失败而无限重建。
        let a = Attached {
            hwnd: 0x1000,
            client: (48, 1440),
            dpi: 96,
            device_id: None,
        };
        let now = Attached {
            device_id: None,
            ..a.clone()
        };
        assert_eq!(decide(input(true, true), &a, &now), Plan::Nothing);
    }

    #[test]
    fn hidden_never_fights_the_user() {
        // 用户点了「隐藏」：即使任务栏看起来没了（我们已 detach，hwnd=0），
        // 也不能自作主张重建 —— 那会让媒体条自己冒出来。
        let none = Attached::none();
        assert_eq!(decide(input(false, false), &none, &none), Plan::Hidden);
        assert_eq!(decide(input(false, true), &none, &none), Plan::Hidden);
    }

    #[test]
    fn hidden_still_rebuilds_on_system_event() {
        // 但 Explorer 重启后我们的 `Tray` 图标也没了，必须重建托盘与任务栏记录，
        // 否则用户再点「显示」时嵌不回去。
        let none = Attached::none();
        let inp = RecoveryInput {
            force_rebuild: true,
            ..input(false, false)
        };
        assert_eq!(decide(inp, &none, &none), Plan::Rebuild);
    }

    #[test]
    fn attached_none_is_not_attached() {
        assert!(!Attached::none().is_attached());
        assert!(attached(0x1, 1, 1, 96).is_attached());
    }

    #[test]
    fn plan_names_are_stable() {
        // 证据日志里 grep 这些字符串。
        assert_eq!(Plan::Nothing.name(), "Nothing");
        assert_eq!(Plan::Relayout.name(), "Relayout");
        assert_eq!(Plan::Rebuild.name(), "Rebuild");
        assert_eq!(Plan::Hidden.name(), "Hidden");
    }

    // ---- 批次 12：DPI 切换瞬间的「候选缺口」 -------------------------------------

    #[test]
    fn transient_primary_gap_during_setting_change_keeps_attached() {
        // 125%→100% 的 WM_SETTINGCHANGE 到达瞬间主栏客户区瞬时为 0，find_all 只剩副栏。
        // 若照单全收就会 Rebuild 到 0xf06e6（另一块屏）→ 闪栏。
        let a = attached(0x1000, 60, 1440, 120);
        let secondary = attached(0x2000, 72, 1600, 144);
        // 二修：attached_queried=false —— 这一轮 find_all 里没有当前任务栏（客户区瞬时为 0 被跳过）。
        assert!(transient_gap(&a, true, false, Some(&secondary)));
        let now = effective_now(&a, true, false, Some(secondary));
        assert_eq!(now, a, "当前任务栏几何瞬时查不到：不能因缺口换栏");
        let inp = RecoveryInput {
            force_relayout: true,
            ..input(true, true)
        };
        assert_eq!(decide(inp, &a, &now), Plan::Relayout, "不换栏，只重排");
    }

    #[test]
    fn transient_primary_gap_during_combined_display_change_keeps_attached() {
        // 二修真机证据：events=DisplayChange+SettingChange 合并广播到达时，主栏客户区仍是瞬时 0。
        // 旧判据（!force_rebuild）在这里失守 → 被重建到副栏 0xf06e6（另一块屏）。
        let a = attached(0x1000, 48, 1440, 96);
        let secondary = attached(0x2000, 72, 1600, 144);
        assert!(
            transient_gap(&a, true, false, Some(&secondary)),
            "DisplayChange 不是「换栏许可证」：当前栏这一轮查不到几何就是瞬时缺口"
        );
        let now = effective_now(&a, true, false, Some(secondary));
        assert_eq!(now, a);
        // 调用方把 force_rebuild 按掉、改记 force_relayout 后，decide 只重排不重建。
        let gap_input = RecoveryInput {
            force_rebuild: false,
            force_relayout: true,
            ..input(true, true)
        };
        assert_eq!(decide(gap_input, &a, &now), Plan::Relayout);
    }

    #[test]
    fn topology_change_may_switch_taskbar() {
        // 真正的拓扑变化 / 目标屏换了一条任务栏窗口：当前任务栏的几何这一轮**查得到**
        // （attached_queried=true），选出来的却是另一条 → 照常切到新选出来的那条。
        let a = attached(0x1000, 60, 1440, 120);
        let secondary = attached(0x2000, 72, 1600, 144);
        assert!(!transient_gap(&a, true, true, Some(&secondary)));
        let now = effective_now(&a, true, true, Some(secondary.clone()));
        assert_eq!(now, secondary);
        let inp = RecoveryInput {
            force_rebuild: true,
            ..input(true, true)
        };
        assert_eq!(decide(inp, &a, &now), Plan::Rebuild);
    }

    #[test]
    fn dead_current_taskbar_still_switches_on_setting_change() {
        // 当前任务栏真的没了（IsWindow=false）就不是瞬时缺口：该换就换。
        let a = attached(0x1000, 60, 1440, 120);
        let secondary = attached(0x2000, 72, 1600, 144);
        assert!(!transient_gap(&a, false, false, Some(&secondary)));
        assert_eq!(effective_now(&a, false, false, Some(secondary.clone())), secondary);
    }

    #[test]
    fn chosen_current_with_new_geometry_is_used_verbatim() {
        // 选出来的就是当前这条（几何已更新，如 48x1440@96 → 60x1440@120）：照常 Rebuild。
        let a = attached(0x1000, 48, 1440, 96);
        let now = attached(0x1000, 60, 1440, 120);
        assert!(!transient_gap(&a, true, true, Some(&now)));
        let got = effective_now(&a, true, true, Some(now.clone()));
        assert_eq!(got, now);
        let inp = RecoveryInput {
            force_relayout: true,
            ..input(true, true)
        };
        assert_eq!(decide(inp, &a, &got), Plan::Rebuild);
    }

    #[test]
    fn nothing_chosen_while_attached_and_alive_is_treated_as_gap() {
        // find_all 一条都没给出、但当前任务栏还活着：同样当瞬时缺口，沿用 attached。
        let a = attached(0x1000, 60, 1440, 120);
        assert!(transient_gap(&a, true, false, None));
        assert_eq!(effective_now(&a, true, false, None), a);
        // 没嵌着（attached = none）就没有「沿用」可言。
        let none = Attached::none();
        assert!(!transient_gap(&none, true, false, None));
        assert_eq!(effective_now(&none, true, false, None), none);
    }
}
