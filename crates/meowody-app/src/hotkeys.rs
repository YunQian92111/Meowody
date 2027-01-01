// SPDX-License-Identifier: GPL-3.0-only
//! 批次 6：全局快捷键的动作表与会话层接线。
//!
//! 平台细节（`RegisterHotKey`、线程亲和、消息截获）在 [`meowody_win::hotkeys`]；
//! 这里只关心三件事：
//!
//! 1. **哪个热键 id 对应什么动作**（[`HotkeyAction`] / [`default_bindings`]）；
//! 2. **开关如何幂等同步**（[`HotkeyController::sync`]，对应配置 `hotkeys.enabled`）；
//! 3. **触发的动作如何出队**（[`HotkeyController::on_hotkey_message`] →
//!    [`HotkeyController::take_actions`]）。
//!
//! 会话层（`session.rs`）只调这三个入口：
//!
//! - 启动时 / `apply_settings` 发现 `hotkeys.enabled` 变化时：`sync_hotkeys()` → [`HotkeyController::sync`]；
//! - `pump_messages` 遇到 `WM_HOTKEY`：`hotkeys.on_hotkey_message(wparam)`；
//! - 每轮消息泵之后：`poll_hotkeys()` → [`HotkeyController::take_actions`] → 分派。
//!
//! # 默认热键（固定，不提供自定义）
//!
//! | 组合键 | 动作 | 落地方式 |
//! |---|---|---|
//! | Ctrl+Alt+Space | 播放/暂停 | [`UiAction::TogglePlayPause`]（同托盘/右键菜单） |
//! | Ctrl+Alt+← | 上一首 | [`UiAction::Previous`] |
//! | Ctrl+Alt+→ | 下一首 | [`UiAction::Next`] |
//! | Ctrl+Alt+H | 显示/隐藏歌词窗口 | 改配置 `visible` → 走 `apply_settings` |
//! | Ctrl+Alt+L | 歌词开/关 | 改配置 `lyrics.enabled` → 走 `apply_settings` |
//!
//! 五个组合键都统一加 `MOD_NOREPEAT`（按住不连发）。总开关默认关闭
//! （`Config.hotkeys.enabled = false`）：[`HotkeyController::new`] 出来什么都不注册，
//! 直到 [`HotkeyController::sync`] 被传入 `true`。
//!
//! # 为什么显隐/歌词开关「改配置」而不是直接改运行态字段
//!
//! `Session::apply_settings` 是「配置 → 运行态」的唯一收敛点：可见性要同步
//! `self.visible` / 托盘勾选 / `apply_placement` / `host.detach` / 停频谱；歌词开关要
//! 清空解析缓存并重绘；最后还有防抖写盘。热键只调 `settings.update(...)` 把期望值
//! 写进 `SettingsShared`，同一轮稍后的 `apply_settings` 就会把这些副作用全部做掉。
//! 这样热键、托盘、设置窗口三个入口共享同一份配置与同一套生效路径，不会分叉；
//! 设置窗口里的「显示歌词」勾选也由会话层在 `poll_hotkeys` 里 `refresh()` 同步。

use meowody_core::UiAction;
use meowody_win::hotkeys::{
    EnableReport, HotkeyBackend, HotkeyBinding, HotkeyError, Hotkeys, MOD_ALT, MOD_CONTROL, VK_H, VK_L, VK_LEFT,
    VK_RIGHT, VK_SPACE,
};

/// 热键 id：`0x4D00..=0x4D04`（`Meowody` 的 `M`/`W`；线程热键 id 须在 `0x0000..=0xBFFF`）。
pub const HOTKEY_ID_PLAY_PAUSE: i32 = 0x4D00;
/// 上一首。
pub const HOTKEY_ID_PREVIOUS: i32 = 0x4D01;
/// 下一首。
pub const HOTKEY_ID_NEXT: i32 = 0x4D02;
/// 显示/隐藏歌词窗口（= 配置 `visible`）。
pub const HOTKEY_ID_TOGGLE_VISIBLE: i32 = 0x4D03;
/// 歌词开/关（= 配置 `lyrics.enabled`）。
pub const HOTKEY_ID_TOGGLE_LYRICS: i32 = 0x4D04;

/// 一个全局热键触发的语义动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    /// 播放/暂停。
    TogglePlayPause,
    /// 上一首。
    Previous,
    /// 下一首。
    Next,
    /// 显示/隐藏歌词窗口（整个任务栏浮窗，等同托盘「显示歌词」与配置 `visible`）。
    ToggleVisible,
    /// 歌词开/关（等同设置里「显示歌词」与配置 `lyrics.enabled`）。
    ToggleLyrics,
}

impl HotkeyAction {
    /// 该动作对应的热键 id（[`default_bindings`] 里注册的同一个值）。
    pub const fn id(self) -> i32 {
        match self {
            Self::TogglePlayPause => HOTKEY_ID_PLAY_PAUSE,
            Self::Previous => HOTKEY_ID_PREVIOUS,
            Self::Next => HOTKEY_ID_NEXT,
            Self::ToggleVisible => HOTKEY_ID_TOGGLE_VISIBLE,
            Self::ToggleLyrics => HOTKEY_ID_TOGGLE_LYRICS,
        }
    }

    /// 热键 id → 动作；未知 id 返回 `None`（不会被 [`HotkeyController::take_actions`] 产出）。
    pub const fn from_id(id: i32) -> Option<Self> {
        match id {
            HOTKEY_ID_PLAY_PAUSE => Some(Self::TogglePlayPause),
            HOTKEY_ID_PREVIOUS => Some(Self::Previous),
            HOTKEY_ID_NEXT => Some(Self::Next),
            HOTKEY_ID_TOGGLE_VISIBLE => Some(Self::ToggleVisible),
            HOTKEY_ID_TOGGLE_LYRICS => Some(Self::ToggleLyrics),
            _ => None,
        }
    }

    /// 与托盘菜单 / 窗口右键菜单 / 进度条按钮共用的 [`UiAction`]。
    ///
    /// 播放器三动作直接复用 `Session::dispatch_action`（SMTC 调用）；显隐与歌词开关
    /// 不是播放器动作，返回 `None` —— 会话层改配置走 `apply_settings`。
    pub const fn ui_action(self) -> Option<UiAction> {
        match self {
            Self::TogglePlayPause => Some(UiAction::TogglePlayPause),
            Self::Previous => Some(UiAction::Previous),
            Self::Next => Some(UiAction::Next),
            Self::ToggleVisible | Self::ToggleLyrics => None,
        }
    }

    /// 中文动作名（日志 / 诊断 / 设置窗口说明用）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::TogglePlayPause => "播放/暂停",
            Self::Previous => "上一首",
            Self::Next => "下一首",
            Self::ToggleVisible => "显示/隐藏歌词窗口",
            Self::ToggleLyrics => "歌词开/关",
        }
    }
}

/// 默认热键表（固定、顺序稳定）：五个 `Ctrl+Alt+*` 组合键。
///
/// 必须与 `meowody-win::settings` 的 `HOTKEY_NOTE_TEXT`（设置窗口说明文案）保持一致：
/// 同一份实现、同一套文案测试。
pub fn default_bindings() -> Vec<HotkeyBinding> {
    let mods = MOD_CONTROL.0 | MOD_ALT.0;
    vec![
        HotkeyBinding::new(HOTKEY_ID_PLAY_PAUSE, mods, VK_SPACE.0 as u32, "Ctrl+Alt+Space"),
        HotkeyBinding::new(HOTKEY_ID_PREVIOUS, mods, VK_LEFT.0 as u32, "Ctrl+Alt+Left"),
        HotkeyBinding::new(HOTKEY_ID_NEXT, mods, VK_RIGHT.0 as u32, "Ctrl+Alt+Right"),
        HotkeyBinding::new(HOTKEY_ID_TOGGLE_VISIBLE, mods, VK_H.0 as u32, "Ctrl+Alt+H"),
        HotkeyBinding::new(HOTKEY_ID_TOGGLE_LYRICS, mods, VK_L.0 as u32, "Ctrl+Alt+L"),
    ]
}

/// [`HotkeyController::sync`] 的结果（幂等语义一眼可见，也方便单测断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeySyncOutcome {
    /// 已经处于目标状态，本次什么都没做（不重复注册、不重复注销、不打日志）。
    Unchanged,
    /// 刚启用：`registered` 是真正注册成功的 id，`failed` 是被占用等原因失败的项。
    Enabled {
        /// 注册成功的 id。
        registered: Vec<i32>,
        /// 注册失败的绑定与原因。
        failed: Vec<(HotkeyBinding, HotkeyError)>,
    },
    /// 刚停用：`unregistered` 是本次注销的 id。
    Disabled {
        /// 本次注销的 id。
        unregistered: Vec<i32>,
    },
}

/// 会话层的全局快捷键控制器：默认热键表 + Win32 后端，负责开关同步与动作出队。
///
/// 线程亲和与 [`Hotkeys`] 一致：只可在主线程使用（`Hotkeys` 是 `!Send`），`Drop` 时
/// 自动注销所有还注册着的热键。
pub struct HotkeyController {
    hotkeys: Hotkeys,
    /// 最近一次启用时失败的项（诊断/日志用；停用后清空）。
    last_failed: Vec<(HotkeyBinding, HotkeyError)>,
}

impl Default for HotkeyController {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for HotkeyController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotkeyController")
            .field("hotkeys", &self.hotkeys)
            .field("last_failed", &self.last_failed)
            .finish()
    }
}

impl HotkeyController {
    /// 默认热键 + 真实 Win32 后端；**默认关闭**：构造本身不注册任何热键。
    pub fn new() -> Self {
        Self {
            hotkeys: Hotkeys::new(default_bindings()),
            last_failed: Vec::new(),
        }
    }

    /// 注入自定义后端（单测用 fake 模拟「被占用」/ 统计注册次数）；绑定表固定为默认热键。
    pub fn with_backend(backend: impl HotkeyBackend + 'static) -> Self {
        Self {
            hotkeys: Hotkeys::with_backend(default_bindings(), backend),
            last_failed: Vec::new(),
        }
    }

    /// 是否处于「已开启」状态（= 用户开了总开关；部分键注册失败也仍是 `true`）。
    pub fn is_enabled(&self) -> bool {
        self.hotkeys.is_enabled()
    }

    /// 当前真正注册成功的热键 id。
    pub fn registered(&self) -> &[i32] {
        self.hotkeys.registered()
    }

    /// 默认热键表（含名字）。
    pub fn bindings(&self) -> &[HotkeyBinding] {
        self.hotkeys.bindings()
    }

    /// 注销后重新注册全部默认热键（v2.1 B3 设置页「重新尝试注册」）。
    ///
    /// 总开关关闭时不做任何事（不偷偷打开热键）；开启时先 `disable` 再 `enable`，
    /// 让之前被占用的组合键有机会重新注册成功，并返回新的 [`EnableReport`]。
    pub fn retry(&mut self) -> EnableReport {
        if !self.hotkeys.is_enabled() {
            return EnableReport {
                already_enabled: true,
                registered: Vec::new(),
                failed: Vec::new(),
            };
        }
        let _ = self.hotkeys.disable();
        self.last_failed.clear();
        let report = self.hotkeys.enable();
        self.last_failed = report.failed.clone();
        if report.failed.is_empty() {
            tracing::info!(count = report.registered.len(), "全局快捷键重新注册成功");
        } else {
            tracing::warn!(
                registered = report.registered.len(),
                failed = report.failed.len(),
                "全局快捷键重新注册：部分热键仍被占用"
            );
        }
        report
    }

    /// 按 `hotkeys.enabled` 的期望值同步注册状态。**幂等**：
    ///
    /// - 期望值与当前状态一致 ⇒ [`HotkeySyncOutcome::Unchanged`]，什么都不做（不重复
    ///   注册、不重复注销、不重复打日志）；
    /// - `false → true` ⇒ 逐个注册全部默认热键；被占用的键记 warn 并跳过，其余继续；
    /// - `true → false` ⇒ 注销所有已注册的键并清空触发队列。
    ///
    /// 失败不 panic、不向上传播：返回 [`HotkeySyncOutcome::Enabled`] 的 `failed` 供调用方
    /// 记日志/诊断（这里已经统一打了 warn）。
    pub fn sync(&mut self, enabled: bool) -> HotkeySyncOutcome {
        if enabled == self.hotkeys.is_enabled() {
            return HotkeySyncOutcome::Unchanged;
        }
        if !enabled {
            let unregistered = self.hotkeys.disable();
            self.last_failed.clear();
            tracing::info!(count = unregistered.len(), "全局快捷键已停用并注销");
            return HotkeySyncOutcome::Disabled { unregistered };
        }

        let report: EnableReport = self.hotkeys.enable();
        self.last_failed = report.failed.clone();
        for (binding, err) in &report.failed {
            let action = HotkeyAction::from_id(binding.id)
                .map(|a| a.label())
                .unwrap_or("未知动作");
            tracing::warn!(
                hotkey = binding.name,
                action,
                id = binding.id,
                code = err.code,
                error = %err,
                "全局快捷键注册失败（可能被其它程序占用），其余热键继续生效"
            );
        }
        if report.failed.is_empty() {
            tracing::info!(count = report.registered.len(), "全局快捷键已启用");
        } else {
            tracing::warn!(
                registered = report.registered.len(),
                failed = report.failed.len(),
                "全局快捷键已启用，但部分热键不可用（被占用）"
            );
        }
        HotkeySyncOutcome::Enabled {
            registered: report.registered,
            failed: report.failed,
        }
    }

    /// 消息泵遇到 `WM_HOTKEY`（线程热键，`MSG.hwnd == NULL`）时调用，`wparam` 即热键 id。
    ///
    /// 返回 `true` = 「是本控制器当前登记在册的热键，已入队」→ 消息泵跳过
    /// `DispatchMessageW`；`false` = 不是我们的（未知 id / 已关闭后的残余消息）。
    pub fn on_hotkey_message(&self, wparam: usize) -> bool {
        self.hotkeys.on_message(wparam)
    }

    /// 取走自上次调用以来触发的动作（按触发顺序；未知 id 被过滤掉）。
    pub fn take_actions(&self) -> Vec<HotkeyAction> {
        self.hotkeys
            .drain_triggered()
            .into_iter()
            .filter_map(HotkeyAction::from_id)
            .collect()
    }

    /// 诊断用一行状态（会话层 `diagnostics_text` 追加）。
    pub fn status_line(&self) -> String {
        let total = self.bindings().len();
        if !self.is_enabled() {
            return format!("全局快捷键：关闭（默认关闭；设置 → 全局快捷键 开启，共 {total} 个默认热键）");
        }
        let registered = self.registered().len();
        if self.last_failed.is_empty() && registered == total {
            format!("全局快捷键：已开启，{registered}/{total} 个已注册")
        } else {
            let failed = self
                .last_failed
                .iter()
                .map(|(b, e)| {
                    if e.is_already_registered() {
                        format!("{}（被占用）", b.name)
                    } else {
                        format!("{}（错误 {}）", b.name, e.code)
                    }
                })
                .collect::<Vec<_>>()
                .join("、");
            format!("全局快捷键：已开启，{registered}/{total} 个已注册；未注册：{failed}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowody_core::Config;
    use meowody_win::hotkeys::MOD_NOREPEAT;
    use meowody_win::settings::SettingsShared;
    use std::cell::RefCell;
    use std::collections::HashSet;
    use std::rc::Rc;

    /// fake 后端的共享状态（drop 之后也能检查）。
    #[derive(Default)]
    struct FakeState {
        occupied: HashSet<i32>,
        live: Vec<i32>,
        register_calls: Vec<(i32, u32, u32)>,
        unregister_calls: Vec<i32>,
    }

    #[derive(Clone, Default)]
    struct FakeBackend {
        state: Rc<RefCell<FakeState>>,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self::default()
        }
        fn occupy(&self, id: i32) {
            self.state.borrow_mut().occupied.insert(id);
        }
        fn register_calls(&self) -> usize {
            self.state.borrow().register_calls.len()
        }
        fn unregister_calls(&self) -> Vec<i32> {
            self.state.borrow().unregister_calls.clone()
        }
        fn live(&self) -> Vec<i32> {
            self.state.borrow().live.clone()
        }
    }

    impl HotkeyBackend for FakeBackend {
        fn register(&mut self, id: i32, modifiers: u32, vk: u32) -> Result<(), HotkeyError> {
            let mut st = self.state.borrow_mut();
            st.register_calls.push((id, modifiers, vk));
            if st.occupied.contains(&id) || st.live.contains(&id) {
                return Err(HotkeyError {
                    id,
                    code: 1409,
                    message: "热键已被其它程序占用（ERROR_HOTKEY_ALREADY_REGISTERED）".to_owned(),
                });
            }
            st.live.push(id);
            Ok(())
        }
        fn unregister(&mut self, id: i32) {
            let mut st = self.state.borrow_mut();
            st.unregister_calls.push(id);
            st.live.retain(|&x| x != id);
        }
    }

    fn default_ids() -> Vec<i32> {
        default_bindings().iter().map(|b| b.id).collect()
    }

    #[test]
    fn default_bindings_are_the_five_documented_shortcuts() {
        let bs = default_bindings();
        let table = [
            (
                HOTKEY_ID_PLAY_PAUSE,
                VK_SPACE.0 as u32,
                "Ctrl+Alt+Space",
                HotkeyAction::TogglePlayPause,
                "播放/暂停",
            ),
            (
                HOTKEY_ID_PREVIOUS,
                VK_LEFT.0 as u32,
                "Ctrl+Alt+Left",
                HotkeyAction::Previous,
                "上一首",
            ),
            (
                HOTKEY_ID_NEXT,
                VK_RIGHT.0 as u32,
                "Ctrl+Alt+Right",
                HotkeyAction::Next,
                "下一首",
            ),
            (
                HOTKEY_ID_TOGGLE_VISIBLE,
                VK_H.0 as u32,
                "Ctrl+Alt+H",
                HotkeyAction::ToggleVisible,
                "显示/隐藏歌词窗口",
            ),
            (
                HOTKEY_ID_TOGGLE_LYRICS,
                VK_L.0 as u32,
                "Ctrl+Alt+L",
                HotkeyAction::ToggleLyrics,
                "歌词开/关",
            ),
        ];
        assert_eq!(bs.len(), table.len(), "默认热键固定 5 个（含可选的 Ctrl+Alt+L）");
        let mut seen = HashSet::new();
        for (i, (id, vk, name, action, label)) in table.into_iter().enumerate() {
            let b = bs[i];
            assert_eq!(b.id, id, "第 {i} 个 id");
            assert_eq!(b.vk, vk, "{name} 虚拟键码");
            assert_eq!(b.name, name);
            assert_eq!(b.modifiers, MOD_CONTROL.0 | MOD_ALT.0, "{name} 必须是 Ctrl+Alt");
            assert_eq!(
                b.win32_modifiers(),
                MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0,
                "{name} 加 NOREPEAT"
            );
            assert!((0..=0xBFFF).contains(&b.id), "线程热键 id 必须在 0x0000..=0xBFFF");
            assert!(seen.insert(b.id), "热键 id 不得重复");
            assert_eq!(HotkeyAction::from_id(b.id), Some(action), "{name} → 动作映射");
            assert_eq!(action.id(), b.id, "动作 → id 往返");
            assert_eq!(action.label(), label);
        }
        // 不允许漏掉/多出任何动作：五个动作的 id 恰是默认表。
        let all = [
            HotkeyAction::TogglePlayPause,
            HotkeyAction::Previous,
            HotkeyAction::Next,
            HotkeyAction::ToggleVisible,
            HotkeyAction::ToggleLyrics,
        ];
        assert_eq!(all.iter().map(|a| a.id()).collect::<Vec<_>>(), default_ids());
    }

    #[test]
    fn action_to_ui_action_and_unknown_ids() {
        assert_eq!(
            HotkeyAction::TogglePlayPause.ui_action(),
            Some(UiAction::TogglePlayPause)
        );
        assert_eq!(HotkeyAction::Previous.ui_action(), Some(UiAction::Previous));
        assert_eq!(HotkeyAction::Next.ui_action(), Some(UiAction::Next));
        // 显隐 / 歌词开关不是播放器动作：由会话层改配置走 apply_settings。
        assert_eq!(HotkeyAction::ToggleVisible.ui_action(), None);
        assert_eq!(HotkeyAction::ToggleLyrics.ui_action(), None);

        for bad in [-1, 0, 1, 0xBFFF, i32::MAX] {
            assert_eq!(HotkeyAction::from_id(bad), None, "未知 id {bad} 不应映射到动作");
        }
    }

    #[test]
    fn controller_starts_disabled_and_registers_nothing() {
        // 真实 Win32 后端：new() 不得注册任何热键（默认关闭）。
        let ctl = HotkeyController::new();
        assert!(!ctl.is_enabled(), "全局快捷键默认关闭");
        assert!(ctl.registered().is_empty());
        assert_eq!(ctl.bindings().len(), 5);
        assert!(ctl.take_actions().is_empty());
        assert!(
            !ctl.on_hotkey_message(HOTKEY_ID_PLAY_PAUSE as usize),
            "关闭时不截获任何 WM_HOTKEY"
        );
        assert!(
            ctl.status_line().contains("关闭"),
            "诊断行应体现关闭：{}",
            ctl.status_line()
        );

        // 默认配置同样默认关闭；sync(false) 是空操作。
        let fake = FakeBackend::new();
        let mut ctl = HotkeyController::with_backend(fake.clone());
        assert!(
            !Config::default().hotkeys.enabled,
            "Config 默认 hotkeys.enabled = false"
        );
        assert_eq!(ctl.sync(false), HotkeySyncOutcome::Unchanged);
        assert_eq!(fake.register_calls(), 0, "默认关闭：一个热键都不注册");
        assert!(ctl.registered().is_empty());
    }

    #[test]
    fn sync_is_idempotent_on_off_and_reenable() {
        let fake = FakeBackend::new();
        let mut ctl = HotkeyController::with_backend(fake.clone());
        let ids = default_ids();

        // 关 → 开：注册全部 5 个。
        assert_eq!(
            ctl.sync(true),
            HotkeySyncOutcome::Enabled {
                registered: ids.clone(),
                failed: Vec::new()
            }
        );
        assert!(ctl.is_enabled());
        assert_eq!(ctl.registered(), ids.as_slice());
        assert_eq!(fake.register_calls(), 5);
        assert_eq!(fake.live(), ids);

        // 重复开：幂等（Unchanged，不重复注册）。
        assert_eq!(ctl.sync(true), HotkeySyncOutcome::Unchanged);
        assert_eq!(fake.register_calls(), 5, "重复 sync(true) 不得重复 RegisterHotKey");
        assert_eq!(ctl.registered(), ids.as_slice());

        // 开 → 关：注销全部 5 个。
        assert_eq!(
            ctl.sync(false),
            HotkeySyncOutcome::Disabled {
                unregistered: ids.clone()
            }
        );
        assert!(!ctl.is_enabled());
        assert!(ctl.registered().is_empty());
        assert_eq!(fake.unregister_calls(), ids);
        assert!(fake.live().is_empty());

        // 重复关：幂等（Unchanged，不重复注销）。
        assert_eq!(ctl.sync(false), HotkeySyncOutcome::Unchanged);
        assert_eq!(
            fake.unregister_calls().len(),
            5,
            "重复 sync(false) 不得重复 UnregisterHotKey"
        );

        // 再开：重新注册全部（给之前被占用的键一次恢复机会）。
        assert!(
            matches!(ctl.sync(true), HotkeySyncOutcome::Enabled { registered, failed } if registered == ids && failed.is_empty())
        );
        assert_eq!(fake.register_calls(), 10);
        assert_eq!(fake.live(), ids);
    }

    #[test]
    fn message_id_to_action_pipeline() {
        let fake = FakeBackend::new();
        let mut ctl = HotkeyController::with_backend(fake.clone());

        // 关闭状态：任何 WM_HOTKEY 都不认。
        assert!(!ctl.on_hotkey_message(HOTKEY_ID_PLAY_PAUSE as usize));
        assert!(ctl.take_actions().is_empty());

        ctl.sync(true);
        // 未知 id、其它模块的 id：不截获（让消息泵照常 DispatchMessageW）。
        assert!(!ctl.on_hotkey_message(0x1234));
        assert!(!ctl.on_hotkey_message(usize::MAX));

        // 五个默认 id 按顺序按下 → 五个动作按顺序出队。
        for id in default_ids() {
            assert!(ctl.on_hotkey_message(id as usize), "已注册的热键 id {id:#x} 应被截获");
        }
        assert_eq!(
            ctl.take_actions(),
            vec![
                HotkeyAction::TogglePlayPause,
                HotkeyAction::Previous,
                HotkeyAction::Next,
                HotkeyAction::ToggleVisible,
                HotkeyAction::ToggleLyrics,
            ]
        );
        assert!(ctl.take_actions().is_empty(), "出队一次就空");

        // 连按两次：执行两次（播放/暂停这类切换动作语义正确）。
        assert!(ctl.on_hotkey_message(HOTKEY_ID_PLAY_PAUSE as usize));
        assert!(ctl.on_hotkey_message(HOTKEY_ID_PLAY_PAUSE as usize));
        assert_eq!(
            ctl.take_actions(),
            vec![HotkeyAction::TogglePlayPause, HotkeyAction::TogglePlayPause]
        );

        // 关闭：挂起的触发被清掉，残余 WM_HOTKEY 也不再认。
        assert!(ctl.on_hotkey_message(HOTKEY_ID_NEXT as usize));
        ctl.sync(false);
        assert!(ctl.take_actions().is_empty(), "关闭后不得再执行关闭前按下的动作");
        assert!(!ctl.on_hotkey_message(HOTKEY_ID_NEXT as usize), "关闭后残余消息不入队");
        assert!(ctl.take_actions().is_empty());
    }

    #[test]
    fn occupied_hotkey_is_logged_and_others_keep_working() {
        let fake = FakeBackend::new();
        fake.occupy(HOTKEY_ID_TOGGLE_VISIBLE);
        let mut ctl = HotkeyController::with_backend(fake.clone());

        let outcome = ctl.sync(true);
        let HotkeySyncOutcome::Enabled { registered, failed } = outcome else {
            panic!("首次 sync(true) 应返回 Enabled");
        };
        assert!(ctl.is_enabled(), "部分键被占用：开关仍是开的，程序不崩");
        assert_eq!(
            registered,
            vec![
                HOTKEY_ID_PLAY_PAUSE,
                HOTKEY_ID_PREVIOUS,
                HOTKEY_ID_NEXT,
                HOTKEY_ID_TOGGLE_LYRICS
            ]
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.id, HOTKEY_ID_TOGGLE_VISIBLE);
        assert_eq!(failed[0].0.name, "Ctrl+Alt+H");
        assert_eq!(failed[0].1.code, 1409);
        assert!(failed[0].1.is_already_registered());
        assert_eq!(fake.live(), registered, "被占用的键没注册上，其余 4 个照常注册");
        assert_eq!(fake.register_calls(), 5, "5 个都尝试过注册");

        // 被占用的 id 不在登记表：它的 WM_HOTKEY 不截获；其它键正常出动作。
        assert!(!ctl.on_hotkey_message(HOTKEY_ID_TOGGLE_VISIBLE as usize));
        assert!(ctl.on_hotkey_message(HOTKEY_ID_PREVIOUS as usize));
        assert_eq!(ctl.take_actions(), vec![HotkeyAction::Previous]);

        // 诊断行能看出 4/5 与未注册的键（含原因）。
        let line = ctl.status_line();
        assert!(line.contains("4/5"), "诊断行应体现 4/5：{line}");
        assert!(line.contains("Ctrl+Alt+H"), "诊断行应点名未注册的键：{line}");
        assert!(line.contains("被占用"), "诊断行应带原因：{line}");

        // 关闭只注销真正注册成功的 4 个，不对失败 id 调 UnregisterHotKey。
        assert_eq!(
            ctl.sync(false),
            HotkeySyncOutcome::Disabled {
                unregistered: registered.clone()
            }
        );
        assert_eq!(fake.unregister_calls(), registered);
        assert!(fake.live().is_empty());
        assert!(ctl.status_line().contains("关闭"), "停用后诊断行回到关闭");
    }

    #[test]
    fn config_switch_roundtrip_through_settings_shared() {
        // 与真实链路一致：设置窗口 `shared.update` 写 Config 并置脏 → 会话
        // `take_dirty` 拿到新配置 → 发现 `hotkeys.enabled` 变化 → `sync_hotkeys`。
        let shared = SettingsShared::new(Config::default());
        assert!(!shared.config().hotkeys.enabled, "全局快捷键默认关闭");
        let old = shared.config();

        let fake = FakeBackend::new();
        let mut ctl = HotkeyController::with_backend(fake.clone());
        // 启动时按 applied_config 同步一次：默认关 ⇒ 什么都不注册。
        assert_eq!(ctl.sync(old.hotkeys.enabled), HotkeySyncOutcome::Unchanged);
        assert_eq!(fake.register_calls(), 0);

        // 用户在设置里勾选「全局快捷键」。
        assert!(shared.update(|c| c.hotkeys.enabled = true));
        let new = shared.take_dirty().expect("开关变化必须置脏，apply_settings 才看得到");
        assert_ne!(new.hotkeys.enabled, old.hotkeys.enabled);
        assert!(matches!(
            ctl.sync(new.hotkeys.enabled),
            HotkeySyncOutcome::Enabled { .. }
        ));
        assert_eq!(fake.live().len(), 5, "开启后 5 个默认热键全部注册");
        assert!(ctl.is_enabled());

        // 同值 update 不置脏 ⇒ apply_settings 不会跑 ⇒ 不会重复 sync（即使 sync 也是幂等）。
        assert!(!shared.update(|c| c.hotkeys.enabled = true));
        assert!(shared.take_dirty().is_none());
        assert_eq!(ctl.sync(true), HotkeySyncOutcome::Unchanged);
        assert_eq!(fake.register_calls(), 5);

        // 再取消勾选：take_dirty → sync(false) → 全部注销。
        assert!(shared.update(|c| c.hotkeys.enabled = false));
        let new = shared.take_dirty().expect("关闭同样要置脏");
        assert!(matches!(
            ctl.sync(new.hotkeys.enabled),
            HotkeySyncOutcome::Disabled { .. }
        ));
        assert!(fake.live().is_empty(), "关闭后不得有热键残留");
        assert_eq!(fake.unregister_calls().len(), 5);
        assert!(!ctl.is_enabled());
        assert_eq!(ctl.sync(false), HotkeySyncOutcome::Unchanged);
        assert_eq!(fake.unregister_calls().len(), 5);
    }

    #[test]
    fn controller_drop_unregisters_hotkeys() {
        let fake = FakeBackend::new();
        {
            let mut ctl = HotkeyController::with_backend(fake.clone());
            ctl.sync(true);
            assert_eq!(fake.live().len(), 5);
        }
        assert!(
            fake.live().is_empty(),
            "控制器 Drop 必须注销全部热键（Session 退出路径）"
        );
        assert_eq!(fake.unregister_calls().len(), 5);
    }
}
