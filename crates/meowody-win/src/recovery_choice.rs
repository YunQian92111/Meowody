// SPDX-License-Identifier: GPL-3.0-only
//! 从若干条任务栏里挑一条来嵌（AC-MD2.1 / AC-MD2.4 / MD-4）。
//!
//! # 为什么单独成一个模块
//!
//! 这个决策**不该依赖 Win32**：它的输入是「候选清单 + 上次那块屏的 DeviceID」，
//! 输出是「嵌哪一条」。把它做成纯函数就能穷举测试多显示器组合——而这正是
//! 最难在真机上复现的部分（要物理拔插显示器、还要两块屏同分辨率同 DPI）。
//!
//! 调用方（会话层）只需要提供 `is_primary` 与 `device_of` 两个读取器。

/// 选择顺序（需求原文 §6 MD-2 / MD-4）。
///
/// 1. **优先回到上次所在的显示器**（`preferred_device_id`）：拔插之后用户的
///    视线还停在原来那块屏，随机跳到另一个任务栏是最刺眼的行为。
///    这就是 AC-MD2.4「设置里存 DeviceID，重启后若不存在则回退主屏」的
///    运行时版本。
/// 2. 否则**主任务栏**（`Shell_TrayWnd`）。
/// 3. 否则**任意一条**（例如 Explorer 把主栏放到别的屏、只剩副栏）。
/// 4. 一条都没有才返回 `None`。
///
/// # 为什么要显式忽略空串
///
/// `device_id_of` 在 `GetMonitorInfoW` 失败时返回 `None`，某些环境会给出
/// 空 `DeviceID`。若把 `Some("")` 当成真实偏好，它会与「DeviceID 缺失的
/// 那条任务栏」误配，把窗口嵌到错误的屏上。空串一律当「没有偏好」。
///
/// # 为什么只挑一条
///
/// MD-4 明确：「不做多 host 同时存在于多块屏（v1 只嵌一条）」。所以返回单条。
pub fn choose<'a, T, F>(candidates: &'a [T], preferred_device_id: Option<&str>, device_of: F) -> Option<&'a T>
where
    T: HasPrimary,
    F: Fn(&T) -> Option<String>,
{
    // 1) 上次那块屏还在吗？
    if let Some(want) = preferred_device_id.filter(|s| !s.is_empty())
        && let Some(hit) = candidates.iter().find(|t| device_of(t).as_deref() == Some(want))
    {
        return Some(hit);
    }
    // 2) 主任务栏。
    if let Some(hit) = candidates.iter().find(|t| t.is_primary()) {
        return Some(hit);
    }
    // 3) 任意一条。
    candidates.first()
}

/// 让 [`choose`] 能读到「是不是主任务栏」，而不必依赖具体类型。
pub trait HasPrimary {
    fn is_primary(&self) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    struct FakeTb {
        primary: bool,
        id: &'static str,
    }

    impl HasPrimary for FakeTb {
        fn is_primary(&self) -> bool {
            self.primary
        }
    }

    fn tb(primary: bool, id: &'static str) -> FakeTb {
        FakeTb { primary, id }
    }

    fn device_of(t: &FakeTb) -> Option<String> {
        Some(t.id.to_string())
    }

    #[test]
    fn prefers_previous_monitor() {
        // AC-MD2.4 的运行时版本：上次在 DISPLAY2 上，就还回 DISPLAY2，
        // 即使主任务栏在 DISPLAY1。
        let list = vec![tb(true, "DISPLAY#1"), tb(false, "DISPLAY#2")];
        let got = choose(&list, Some("DISPLAY#2"), device_of);
        assert_eq!(got.map(|t| t.id), Some("DISPLAY#2"));
    }

    #[test]
    fn falls_back_to_primary_when_preferred_is_gone() {
        // 拔掉了上次那块屏 ⇒ 回退主屏，不报错（AC-MD2.4 原文）。
        let list = vec![tb(true, "DISPLAY#1"), tb(false, "DISPLAY#3")];
        let got = choose(&list, Some("DISPLAY#2"), device_of);
        assert_eq!(got.map(|t| t.id), Some("DISPLAY#1"));
    }

    #[test]
    fn falls_back_to_primary_without_preference() {
        let list = vec![tb(false, "DISPLAY#2"), tb(true, "DISPLAY#1")];
        let got = choose(&list, None, device_of);
        assert_eq!(got.map(|t| t.id), Some("DISPLAY#1"));
    }

    #[test]
    fn returns_secondary_when_no_primary_exists() {
        // Explorer 只给出副栏（主栏被移到别的屏）时也要能嵌。
        let list = vec![tb(false, "DISPLAY#2")];
        let got = choose(&list, None, device_of);
        assert_eq!(got.map(|t| t.id), Some("DISPLAY#2"));
    }

    #[test]
    fn ignores_empty_preference() {
        // 空串不能当成「有一个叫空串的显示器」，否则会误配到 DeviceID 缺失的那条。
        let list = vec![tb(true, "DISPLAY#1"), tb(false, "")];
        let got = choose(&list, Some(""), device_of);
        assert_eq!(got.map(|t| t.id), Some("DISPLAY#1"));
    }

    #[test]
    fn returns_none_on_empty_input() {
        let list: Vec<FakeTb> = Vec::new();
        assert!(choose(&list, Some("DISPLAY#1"), device_of).is_none());
    }

    #[test]
    fn distinguishes_same_resolution_different_monitor() {
        // 两块屏同分辨率同 DPI、只有 DeviceID 不同（M8 真机验收的典型场景）。
        // 若按「位置/尺寸」挑就会挑错，这是本函数存在的直接理由。
        let list = vec![tb(true, "DISPLAY#1"), tb(false, "DISPLAY#2")];
        let got = choose(&list, Some("DISPLAY#2"), device_of);
        assert_eq!(got.map(|t| t.id), Some("DISPLAY#2"), "必须先比 DeviceID，不能先看主副");
    }
}
