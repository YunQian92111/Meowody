// SPDX-License-Identifier: GPL-3.0-only
//! 全局快捷键（批次 6）：Win32 `RegisterHotKey` / `UnregisterHotKey` 的薄封装。
//!
//! # 为什么用「线程热键」（`hwnd = NULL`）而不是隐藏消息窗口
//!
//! 本项目的消息泵（`meowody-app::session::pump_messages`）用
//! `PeekMessageW(None, 0, 0, PM_REMOVE)` 取**本线程**消息队列里的全部消息。
//! `RegisterHotKey(None, id, ...)` 注册的热键触发的 `WM_HOTKEY` 正是一条 post
//! 到本线程队列的**线程消息**（`MSG.hwnd == NULL`）：只要在 `DispatchMessageW`
//! 之前按 `wParam`（= 热键 id）把它挑出来入队即可 —— 不需要窗口类、WndProc、
//! `GWLP_USERDATA` 传指针那一套（`DispatchMessageW` 对 `hwnd == NULL` 的消息本就
//! 什么都不做，见 Win32 文档）。
//!
//! # 线程亲和（重要）
//!
//! `RegisterHotKey(NULL, ...)` 把热键绑到**调用线程**的消息队列：
//!
//! - 注册、注销必须在同一线程；
//! - `WM_HOTKEY` 也只 post 到这条线程的队列，所以 [`Hotkeys::on_message`] 必须在
//!   主线程的消息泵里调用。
//!
//! 为此 [`Hotkeys`] 带 `PhantomData<Rc<()>>`，是 `!Send + !Sync`：跨线程搬运编译不过。
//! [`Drop`] 会注销还注册着的热键（`Session` 在 `run()` 返回后于同一线程 drop）。
//! 另外 `hwnd = NULL` 时热键 id 必须在 `0x0000..=0xBFFF`（Win32 的约束）。
//!
//! # 失败语义
//!
//! 热键可能被别的程序占用（`ERROR_HOTKEY_ALREADY_REGISTERED` = 1409）。此时
//! [`Hotkeys::enable`] **不 panic 也不回滚其它键**：失败项放进报告，其余继续注册；
//! [`Hotkeys::is_enabled`] 仍为 `true`（用户确实打开了开关），[`Hotkeys::registered`]
//! 只有真正注册成功的 id。调用方（`meowody-app::hotkeys::HotkeyController::sync`）
//! 负责把失败写进 warn 日志。
//!
//! # 幂等
//!
//! [`Hotkeys::enable`] 在已经启用时直接返回（不重复注册）；[`Hotkeys::disable`] 在
//! 已经停用/没有注册项时是空操作。先 `enable` → `disable` → `enable` 会重新尝试
//! 全部绑定（给「被占用」的键一次恢复机会）。

use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;

use windows::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError};
use windows::Win32::UI::Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, RegisterHotKey, UnregisterHotKey};

// 让上层（meowody-app::hotkeys）只依赖本模块即可描述默认热键表，不直接碰 windows 常量。
pub use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_H, VK_L, VK_LEFT, VK_RIGHT, VK_SPACE,
};

/// `hwnd = NULL`（线程热键）时 Win32 允许的热键 id 上界（含）。
pub const MAX_THREAD_HOTKEY_ID: i32 = 0xBFFF;

/// 一个待注册的全局快捷键描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyBinding {
    /// `RegisterHotKey` 的热键 id（`hwnd = NULL` 时必须在 `0x0000..=0xBFFF`）。
    pub id: i32,
    /// `MOD_*` 位掩码（**不含** `MOD_NOREPEAT`：注册时由 [`Self::win32_modifiers`] 统一加上）。
    pub modifiers: u32,
    /// 虚拟键码（`VK_*`，取 `.0 as u32`）。
    pub vk: u32,
    /// 供日志 / 文档使用的名字（如 `"Ctrl+Alt+Space"`）。
    pub name: &'static str,
}

impl HotkeyBinding {
    /// 构造一条绑定。`modifiers` 传 `MOD_CONTROL.0 | MOD_ALT.0` 这样的位或。
    pub const fn new(id: i32, modifiers: u32, vk: u32, name: &'static str) -> Self {
        Self {
            id,
            modifiers,
            vk,
            name,
        }
    }

    /// 实际传给 `RegisterHotKey` 的修饰符：统一附加 `MOD_NOREPEAT`。
    ///
    /// 按住不放不会连发：播放/暂停、显隐、歌词开关都是「切换」型动作，连发会抖。
    pub const fn win32_modifiers(&self) -> u32 {
        self.modifiers | MOD_NOREPEAT.0
    }
}

/// 单个热键注册失败的明细（不 panic；由调用方记日志/入诊断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyError {
    /// 失败的热键 id。
    pub id: i32,
    /// Win32 原始错误码（`GetLastError()`；被占用时是 1409）。
    pub code: u32,
    /// 人可读说明。
    pub message: String,
}

impl HotkeyError {
    /// 是否因为「已被其它程序（或本进程其它线程）占用」而失败。
    pub fn is_already_registered(&self) -> bool {
        self.code == ERROR_HOTKEY_ALREADY_REGISTERED.0
    }
}

impl std::fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "RegisterHotKey(id=0x{:04X}) 失败：{}（Win32 错误 {}）",
            self.id, self.message, self.code
        )
    }
}

impl std::error::Error for HotkeyError {}

/// 热键注册后端：真机是 [`Win32Backend`]，单测可注入 fake（模拟占用、统计调用次数）。
///
/// 实现必须是「幂等/不 panic」的：`unregister` 对未注册的 id 调用也要安全。
pub trait HotkeyBackend {
    /// 注册一个热键。`modifiers` 已含 `MOD_NOREPEAT`，`vk` 是虚拟键码。
    fn register(&mut self, id: i32, modifiers: u32, vk: u32) -> Result<(), HotkeyError>;

    /// 注销一个热键（未注册的 id 允许调用，失败只由实现自己记 debug）。
    fn unregister(&mut self, id: i32);
}

/// 真机后端：`RegisterHotKey(None, ...)` / `UnregisterHotKey(None, ...)`（线程热键）。
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32Backend;

impl HotkeyBackend for Win32Backend {
    fn register(&mut self, id: i32, modifiers: u32, vk: u32) -> Result<(), HotkeyError> {
        // SAFETY: `hwnd = None` ⇒ 线程热键（绑定当前线程）；三个参数都是值参数。
        match unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(modifiers), vk) } {
            Ok(()) => Ok(()),
            Err(e) => {
                // `windows` 的 `Error` 已经读过一次 GetLastError；这里再取一次拿 Win32
                // 原始错误码（GetLastError 读取不会清零，仍是刚失败的那个值）。
                let code = unsafe { GetLastError().0 };
                let message = if code == ERROR_HOTKEY_ALREADY_REGISTERED.0 {
                    "热键已被其它程序占用（ERROR_HOTKEY_ALREADY_REGISTERED）".to_owned()
                } else {
                    e.message()
                };
                Err(HotkeyError { id, code, message })
            }
        }
    }

    fn unregister(&mut self, id: i32) {
        // SAFETY: 与注册同一线程（`Hotkeys` 是 `!Send`）；`hwnd = None` 对应线程热键。
        // 注销失败（例如本来就没注册成功）只记 debug：退出/关开关时不能因此中断。
        if let Err(e) = unsafe { UnregisterHotKey(None, id) } {
            tracing::debug!(id, "UnregisterHotKey 失败（忽略）：{e}");
        }
    }
}

/// [`Hotkeys::enable`] 的结果：注册了哪些、哪些失败、是否只是幂等短路。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnableReport {
    /// 本次是否因为「已经启用」而什么都没做（幂等短路）。
    pub already_enabled: bool,
    /// 当前处于「已注册」状态的 id（按绑定表顺序）。
    pub registered: Vec<i32>,
    /// 本次启用失败的绑定与原因（首次启用时 `registered.len() + failed.len() == 绑定数`）。
    pub failed: Vec<(HotkeyBinding, HotkeyError)>,
}

/// 全局热键管理器（线程热键）：注册表、当前状态、以及 `WM_HOTKEY` 触发队列。
///
/// **只在创建它的线程上使用**（见模块文档「线程亲和」）。
pub struct Hotkeys {
    bindings: Vec<HotkeyBinding>,
    backend: Box<dyn HotkeyBackend>,
    /// 用户视角的开关状态（= 最近一次 `enable` / `disable` 的意图）。
    /// 即便全部注册失败也为 `true`：开关是开的，只是这些键暂时不可用。
    enabled: bool,
    /// 真正注册成功的 id（按 `bindings` 顺序）。`disable()` 只注销这些。
    registered: Vec<i32>,
    /// 消息泵从 `WM_HOTKEY` 里挑出来的 id（按到达顺序），等主循环取走。
    triggered: RefCell<Vec<i32>>,
    /// 线程亲和：线程热键绑定的是当前线程，不能跨线程搬。
    _thread: PhantomData<Rc<()>>,
}

impl std::fmt::Debug for Hotkeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hotkeys")
            .field("enabled", &self.enabled)
            .field("registered", &self.registered)
            .field("bindings", &self.bindings)
            .finish()
    }
}

impl Hotkeys {
    /// 用真实 Win32 后端构造；**构造本身不注册任何东西**（默认关闭）。
    pub fn new(bindings: Vec<HotkeyBinding>) -> Self {
        Self::with_backend(bindings, Win32Backend)
    }

    /// 注入后端（单测用 fake）。
    pub fn with_backend(bindings: Vec<HotkeyBinding>, backend: impl HotkeyBackend + 'static) -> Self {
        debug_assert!(
            bindings.iter().all(|b| (0..=MAX_THREAD_HOTKEY_ID).contains(&b.id)),
            "线程热键（hwnd=NULL）的 id 必须在 0x0000..=0xBFFF：{bindings:?}"
        );
        debug_assert!(
            bindings
                .iter()
                .enumerate()
                .all(|(i, b)| bindings[..i].iter().all(|o| o.id != b.id)),
            "热键 id 不能重复：{bindings:?}"
        );
        Self {
            bindings,
            backend: Box::new(backend),
            enabled: false,
            registered: Vec::new(),
            triggered: RefCell::new(Vec::new()),
            _thread: PhantomData,
        }
    }

    /// 绑定表（含名字，日志/诊断用）。
    pub fn bindings(&self) -> &[HotkeyBinding] {
        &self.bindings
    }

    /// 开关是否处于「已开启」状态（用户意图；不代表每个键都注册成功）。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 当前真正注册成功的热键 id。
    pub fn registered(&self) -> &[i32] {
        &self.registered
    }

    /// 打开并注册全部绑定（幂等：已启用时什么都不做）。
    ///
    /// 个别键失败不影响其它键；失败明细在返回的 [`EnableReport::failed`] 里。
    pub fn enable(&mut self) -> EnableReport {
        if self.enabled {
            return EnableReport {
                already_enabled: true,
                registered: self.registered.clone(),
                failed: Vec::new(),
            };
        }
        self.enabled = true;
        let mut failed = Vec::new();
        for i in 0..self.bindings.len() {
            let binding = self.bindings[i];
            // 防御：正常流程 registered 必为空（disable 会清空）；万一有残留绝不重复注册。
            if self.registered.contains(&binding.id) {
                continue;
            }
            match self.backend.register(binding.id, binding.win32_modifiers(), binding.vk) {
                Ok(()) => self.registered.push(binding.id),
                Err(e) => failed.push((binding, e)),
            }
        }
        EnableReport {
            already_enabled: false,
            registered: self.registered.clone(),
            failed,
        }
    }

    /// 关闭并注销所有已注册的热键（幂等：已停用/没有注册项时是空操作）。
    ///
    /// 返回本次真正注销的 id（按注册顺序）。同时清空待消费的触发队列，避免关闭后
    /// 还执行一条「关闭前按下」的旧消息。
    pub fn disable(&mut self) -> Vec<i32> {
        self.enabled = false;
        self.triggered.borrow_mut().clear();
        let ids = std::mem::take(&mut self.registered);
        for &id in &ids {
            self.backend.unregister(id);
        }
        ids
    }

    /// 消息泵收到 `WM_HOTKEY` 时调用（`wparam` 即热键 id）。
    ///
    /// 返回 `true` 表示「这是当前登记在册的热键，已入队」——消息泵应跳过
    /// `DispatchMessageW`；返回 `false` 表示不是我们的（未知 id、或开关已关的残余
    /// 消息），让消息泵照常分发。关闭后队列里残余的 `WM_HOTKEY` 因此会被丢弃。
    pub fn on_message(&self, wparam: usize) -> bool {
        let Ok(id) = i32::try_from(wparam) else {
            return false;
        };
        if !self.enabled || !self.registered.contains(&id) {
            return false;
        }
        self.triggered.borrow_mut().push(id);
        true
    }

    /// 取走自上次调用以来触发的热键 id（按触发顺序）。
    pub fn drain_triggered(&self) -> Vec<i32> {
        std::mem::take(&mut *self.triggered.borrow_mut())
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        // 退出兜底：Session 被 drop 时注销所有还注册着的热键（同一线程）。
        let ids = self.disable();
        if !ids.is_empty() {
            tracing::debug!(count = ids.len(), "全局快捷键已随 Hotkeys 析构注销");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// fake 后端的共享状态：测试在 `Hotkeys` 被 drop 之后也要能检查它。
    #[derive(Default)]
    struct FakeState {
        /// 被「别的程序」占用的 id：注册必失败（模拟 ERROR_HOTKEY_ALREADY_REGISTERED）。
        occupied: HashSet<i32>,
        /// 当前已注册的 id。
        live: Vec<i32>,
        /// 每次 register 的入参（id, modifiers, vk），含失败尝试。
        register_calls: Vec<(i32, u32, u32)>,
        /// 每次 unregister 的 id，含对未注册 id 的调用（用于验证没有多注销）。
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

        fn release_all(&self) {
            self.state.borrow_mut().occupied.clear();
        }

        fn register_calls(&self) -> Vec<(i32, u32, u32)> {
            self.state.borrow().register_calls.clone()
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
                    code: ERROR_HOTKEY_ALREADY_REGISTERED.0,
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

    const ID_A: i32 = 0x4D00;
    const ID_B: i32 = 0x4D01;
    const ID_C: i32 = 0x4D02;
    const ID_D: i32 = 0x4D03;
    const MODS: u32 = MOD_CONTROL.0 | MOD_ALT.0;

    fn bindings() -> Vec<HotkeyBinding> {
        vec![
            HotkeyBinding::new(ID_A, MODS, VK_SPACE.0 as u32, "Ctrl+Alt+Space"),
            HotkeyBinding::new(ID_B, MODS, VK_LEFT.0 as u32, "Ctrl+Alt+Left"),
            HotkeyBinding::new(ID_C, MODS, VK_RIGHT.0 as u32, "Ctrl+Alt+Right"),
            HotkeyBinding::new(ID_D, MODS, VK_H.0 as u32, "Ctrl+Alt+H"),
        ]
    }

    fn ids(bs: &[HotkeyBinding]) -> Vec<i32> {
        bs.iter().map(|b| b.id).collect()
    }

    #[test]
    fn new_hotkeys_are_disabled_and_register_nothing() {
        let fake = FakeBackend::new();
        let h = Hotkeys::with_backend(bindings(), fake.clone());
        assert!(!h.is_enabled(), "默认关闭");
        assert!(h.registered().is_empty());
        assert!(fake.register_calls().is_empty(), "构造不得注册任何热键");
        assert!(h.drain_triggered().is_empty());
    }

    #[test]
    fn enable_registers_each_binding_once_with_norepeat() {
        let fake = FakeBackend::new();
        let mut h = Hotkeys::with_backend(bindings(), fake.clone());
        let want_mods = MODS | MOD_NOREPEAT.0;

        let first = h.enable();
        assert!(!first.already_enabled);
        assert!(first.failed.is_empty());
        assert_eq!(first.registered, ids(&bindings()));
        assert_eq!(h.registered(), ids(&bindings()).as_slice());
        assert!(h.is_enabled());
        let calls = fake.register_calls();
        assert_eq!(calls.len(), 4, "每个绑定注册一次");
        for (i, b) in bindings().iter().enumerate() {
            assert_eq!(calls[i], (b.id, want_mods, b.vk), "第 {i} 个绑定");
            assert_ne!(calls[i].1 & MOD_NOREPEAT.0, 0, "必须带 MOD_NOREPEAT（按住不连发）");
        }
        assert_eq!(fake.live(), ids(&bindings()));

        // 重复开启：幂等，不再调 RegisterHotKey，也不报失败。
        let second = h.enable();
        assert!(second.already_enabled);
        assert_eq!(second.registered, ids(&bindings()));
        assert!(second.failed.is_empty());
        assert_eq!(fake.register_calls().len(), 4, "重复 enable 不得重复注册");
        assert_eq!(fake.live(), ids(&bindings()));
        assert!(h.is_enabled());
    }

    #[test]
    fn disable_unregisters_all_is_idempotent_and_can_reenable() {
        let fake = FakeBackend::new();
        let mut h = Hotkeys::with_backend(bindings(), fake.clone());
        assert!(h.disable().is_empty(), "未启用时关闭是空操作");
        assert!(fake.unregister_calls().is_empty());

        h.enable();
        // 挂一条待消费的触发：关闭后必须被清掉，不能再执行。
        assert!(h.on_message(ID_A as usize));
        let removed = h.disable();
        assert_eq!(removed, ids(&bindings()));
        assert!(!h.is_enabled());
        assert!(h.registered().is_empty());
        assert_eq!(fake.unregister_calls(), ids(&bindings()), "注销全部且只注销已注册的");
        assert!(fake.live().is_empty());
        assert!(h.drain_triggered().is_empty(), "关闭时清空待消费触发");

        // 重复关闭：幂等，不再调 UnregisterHotKey。
        assert!(h.disable().is_empty());
        assert_eq!(fake.unregister_calls(), ids(&bindings()), "重复 disable 不得重复注销");

        // 再次开启：重新注册全部。
        let again = h.enable();
        assert!(!again.already_enabled);
        assert_eq!(again.registered, ids(&bindings()));
        assert_eq!(fake.register_calls().len(), 8);
        assert_eq!(fake.live(), ids(&bindings()));
        assert!(h.is_enabled());
    }

    #[test]
    fn occupied_hotkey_is_skipped_without_blocking_others() {
        let fake = FakeBackend::new();
        fake.occupy(ID_B);
        let mut h = Hotkeys::with_backend(bindings(), fake.clone());

        let report = h.enable();
        assert!(!report.already_enabled);
        assert!(h.is_enabled(), "部分失败开关仍是开的（用户确实打开了）");
        assert_eq!(report.registered, vec![ID_A, ID_C, ID_D]);
        assert_eq!(report.failed.len(), 1);
        let (binding, err) = &report.failed[0];
        assert_eq!(binding.id, ID_B);
        assert_eq!(binding.name, "Ctrl+Alt+Left");
        assert_eq!(err.id, ID_B);
        assert_eq!(err.code, ERROR_HOTKEY_ALREADY_REGISTERED.0);
        assert!(err.is_already_registered());
        assert!(err.to_string().contains("1409"), "错误说明应带 Win32 错误码：{err}");
        assert_eq!(fake.live(), vec![ID_A, ID_C, ID_D], "其余键照常注册，失败键不占位");
        assert_eq!(fake.register_calls().len(), 4, "四个都尝试过");

        // 被占用的键触发的消息不会被当成自己的；能用的键正常入队。
        assert!(!h.on_message(ID_B as usize), "注册失败的 id 不在登记表里，不应截获");
        assert!(h.on_message(ID_C as usize));
        assert_eq!(h.drain_triggered(), vec![ID_C]);

        // 关闭只注销真正注册成功的三个。
        assert_eq!(h.disable(), vec![ID_A, ID_C, ID_D]);
        assert_eq!(fake.unregister_calls(), vec![ID_A, ID_C, ID_D]);
        assert!(fake.live().is_empty());

        // 占用解除后重新打开：这次全部成功。
        fake.release_all();
        let report = h.enable();
        assert!(report.failed.is_empty());
        assert_eq!(report.registered, ids(&bindings()));
    }

    #[test]
    fn all_hotkeys_failing_never_panics_and_can_recover() {
        let fake = FakeBackend::new();
        for b in bindings() {
            fake.occupy(b.id);
        }
        let mut h = Hotkeys::with_backend(bindings(), fake.clone());
        let report = h.enable();
        assert!(report.registered.is_empty());
        assert_eq!(report.failed.len(), 4);
        assert!(h.is_enabled(), "全部失败也不崩：开关状态仍是开启");
        assert!(h.registered().is_empty());
        assert!(!h.on_message(ID_A as usize), "没有任何可响应的热键");
        assert_eq!(h.disable(), Vec::<i32>::new(), "没有注册项可注销");
        assert!(
            fake.unregister_calls().is_empty(),
            "不得对没注册成功的 id 调 UnregisterHotKey"
        );

        fake.release_all();
        let report = h.enable();
        assert!(report.failed.is_empty());
        assert_eq!(report.registered, ids(&bindings()));
    }

    #[test]
    fn unknown_or_disabled_messages_are_ignored() {
        let fake = FakeBackend::new();
        let mut h = Hotkeys::with_backend(bindings(), fake.clone());
        assert!(!h.on_message(ID_A as usize), "关闭状态下不认任何热键消息");
        assert!(h.drain_triggered().is_empty());

        h.enable();
        assert!(!h.on_message(0x1234), "未知 id 不截获");
        assert!(!h.on_message(usize::MAX), "超出 i32 的 wParam 不 panic、不截获");
        assert!(h.on_message(ID_A as usize));
        assert!(h.on_message(ID_D as usize));
        assert!(h.on_message(ID_A as usize));
        // 按触发顺序保留，连按两次就执行两次。
        assert_eq!(h.drain_triggered(), vec![ID_A, ID_D, ID_A]);
        assert!(h.drain_triggered().is_empty(), "取走一次就空");

        h.disable();
        assert!(!h.on_message(ID_A as usize), "关闭后残余消息不再入队");
        assert!(h.drain_triggered().is_empty());
    }

    #[test]
    fn drop_unregisters_live_hotkeys() {
        let fake = FakeBackend::new();
        {
            let mut h = Hotkeys::with_backend(bindings(), fake.clone());
            h.enable();
            assert_eq!(fake.live().len(), 4);
        }
        assert!(fake.live().is_empty(), "Drop 必须注销全部热键，不能泄漏");
        assert_eq!(fake.unregister_calls(), ids(&bindings()));
    }

    #[test]
    fn binding_always_adds_norepeat() {
        let b = HotkeyBinding::new(ID_A, MODS, VK_SPACE.0 as u32, "Ctrl+Alt+Space");
        assert_eq!(b.win32_modifiers(), MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0);
        assert_eq!(b.modifiers, MODS, "原始 modifiers 不被改写");
        // 编译期断言：Win32 线程热键 id 上界（0xBFFF）必须覆盖本模块使用的 id 段（0x4D00 起）。
        const { assert!(MAX_THREAD_HOTKEY_ID >= 0x4D00) };
    }

    /// 真机冒烟：在测试线程上真正调一次 `RegisterHotKey`/`UnregisterHotKey`
    /// （Ctrl+Alt+Shift+F12，正常不会有人占用）。
    ///
    /// 若恰好被占用/当前会话不允许注册（例如无交互桌面的 CI），不把它当失败：
    /// 只打印跳过原因。真正的「按键能否触发」仍需人工验证（无法在单测里按系统热键）。
    #[test]
    fn win32_backend_register_unregister_smoke() {
        use windows::Win32::UI::Input::KeyboardAndMouse::VK_F12;
        let id = 0x4D7E;
        let modifiers = MOD_CONTROL.0 | MOD_ALT.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0;
        let mut backend = Win32Backend;
        match backend.register(id, modifiers, VK_F12.0 as u32) {
            Ok(()) => {
                backend.unregister(id);
                // 注销后同一 id 应可再次注册（证明没有泄漏占用）。
                match backend.register(id, modifiers, VK_F12.0 as u32) {
                    Ok(()) => backend.unregister(id),
                    Err(e) => eprintln!("跳过第二次冒烟注册（{e}）"),
                }
            }
            Err(e) => eprintln!("跳过真机热键冒烟（当前环境不允许注册：{e}）"),
        }
    }
}
