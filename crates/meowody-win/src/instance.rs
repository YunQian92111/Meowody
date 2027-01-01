// SPDX-License-Identifier: GPL-3.0-only
//! 单实例保护（§1.1 决策表 / A8）。
//!
//! # 做法
//!
//! `CreateMutexW` + 名字 `Local\Meowody.SingleInstance` + `ERROR_ALREADY_EXISTS`。
//!
//! # 为什么用 `Local\` 前缀
//!
//! `Local\` 是**会话命名空间**（`\Sessions\<n>\BaseNamedObjects`），
//! 多用户登录 / RDP 会话各有一个 Meowody 互不干扰。换成 `Global\` 会让所有会话
//! 共用一个实例，RDP 场景下第二个用户就起不来。
//!
//! # 实测坑（M0 `probe-apis.rs`）
//!
//! `CreateMutexW` **不会清零 LastError**，所以判 `ERROR_ALREADY_EXISTS` 之前必须
//! 先 `SetLastError(ERROR_SUCCESS)`。实测：全新名 → 0；同名二次 → **183**；
//! 不清零时会读到上一次遗留的陈旧值（不可靠）。
//!
//! # 生命周期
//!
//! [`SingleInstance`] 持有互斥体句柄，**Drop 时关闭**。进程退出时系统也会自动释放，
//! 但显式关闭便于测试里连续跑多个实例。

use std::fmt;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HANDLE, SetLastError,
};
use windows::Win32::System::Threading::CreateMutexW;

/// 互斥体名字（会话命名空间）。
pub const MUTEX_NAME: &str = "Local\\Meowody.SingleInstance";

/// 单实例守卫。
///
/// 拿不到所有权时 `is_first_instance()` 为 false，调用方应提示用户后退出。
pub struct SingleInstance {
    handle: Option<HANDLE>,
    first: bool,
}

impl fmt::Debug for SingleInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SingleInstance")
            .field("first", &self.first)
            .field("has_handle", &self.handle.is_some())
            .finish()
    }
}

impl SingleInstance {
    /// 尝试获得单实例所有权。
    ///
    /// 返回 `Ok(guard)`：`guard.is_first_instance()` 说明是不是第一个。
    /// 返回 `Err`：`CreateMutexW` 本身失败（权限/句柄耗尽），调用方应报错退出。
    pub fn acquire() -> Result<Self, SingleInstanceError> {
        Self::acquire_named(MUTEX_NAME)
    }

    /// 用指定名字获取单实例守卫。
    ///
    /// **测试必须用这个方法**，不能用 [`MUTEX_NAME`]：`MUTEX_NAME` 是本机正在运行的
    /// Meowody 真实持有的内核对象名。如果测试直接用它，那么只要用户开着产品
    /// （这几乎是常态）测试就必然失败——测的其实是「本机有没有跑 Meowody」，
    /// 而不是「同名互斥体第二次 acquire 会不会拿到 `ERROR_ALREADY_EXISTS`」。
    /// 这也正是 AC-NF6.2「Win32 调用必须可注入替身」的落点：把不可控的外部状态
    /// 变成显式参数。
    pub fn acquire_named(name_str: &str) -> Result<Self, SingleInstanceError> {
        let name: Vec<u16> = name_str.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: 只创建一个命名互斥体；句柄在 Drop 里关闭。
        unsafe {
            // 必须先清零，否则读到的是上一次调用的陈旧 LastError（M0 实测）。
            SetLastError(ERROR_SUCCESS);
            let handle = CreateMutexW(None, false, windows::core::PCWSTR(name.as_ptr()))
                .map_err(|e| SingleInstanceError(format!("CreateMutexW: {e}")))?;
            let last = GetLastError();
            let first = last != ERROR_ALREADY_EXISTS;
            Ok(Self {
                handle: Some(handle),
                first,
            })
        }
    }

    /// 是不是第一个实例（拿到了互斥体的所有权）。
    pub fn is_first_instance(&self) -> bool {
        self.first
    }

    /// 显式释放（测试里用；等价于 Drop）。
    pub fn release(mut self) {
        self.close();
    }

    fn close(&mut self) {
        if let Some(h) = self.handle.take() {
            // SAFETY: 句柄由 acquire() 成功创建，只关闭一次。
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        self.close();
    }
}

/// 单实例错误。
#[derive(Debug, Clone)]
pub struct SingleInstanceError(pub String);

impl fmt::Display for SingleInstanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "单实例检查失败：{}", self.0)
    }
}

impl std::error::Error for SingleInstanceError {}

#[cfg(test)]
mod tests {
    use super::*;

    // 串行锁已删除：测试改用各自私有的互斥体名（见 `test_name`），不再共享
    // 全局内核对象，互相没有竞争。原来那把锁是为了绕开「两条测试抢
    // `Local\Meowody.SingleInstance`」，属于用测试技巧掩盖设计问题——
    // 现在把名字变成参数，问题从根上没了。

    /// 名字必须带 `Local\` 前缀（会话命名空间），不能是 `Global\`。
    #[test]
    fn mutex_name_uses_local_session_namespace() {
        assert!(
            MUTEX_NAME.starts_with("Local\\"),
            "必须用会话命名空间，不能用 Global\\：{MUTEX_NAME}"
        );
        assert!(MUTEX_NAME.contains("Meowody"));
    }

    /// 测试用的私有互斥体名：每个测试一个，彼此不干扰，也不碰真实产品的对象。
    fn test_name(tag: &str) -> String {
        // 进程 id 保证同一台机器上并行跑多个测试二进制时也不冲突。
        format!("Local\\Meowody.Test.{}.{tag}", std::process::id())
    }

    /// 同一进程里连续 acquire 两次：第一次是 first，第二次不是。
    ///
    /// 注意：互斥体是**进程内**命名对象，同进程二次 `CreateMutexW` 同名会返回
    /// `ERROR_ALREADY_EXISTS`（因为句柄仍开着）。这条测试验证的正是这个语义。
    #[test]
    fn second_acquire_in_same_process_is_not_first() {
        let name = test_name("second");
        let a = SingleInstance::acquire_named(&name).expect("第一次 acquire");
        assert!(a.is_first_instance(), "第一次应该是首个实例");
        let b = SingleInstance::acquire_named(&name).expect("第二次 acquire");
        assert!(!b.is_first_instance(), "第二次不应是首个实例");
        // b 先释放，a 仍持有 → 再来一次仍然不是首个
        drop(b);
        let c = SingleInstance::acquire_named(&name).expect("第三次 acquire");
        assert!(!c.is_first_instance(), "a 仍持有，第三次不应是首个");
        drop(c);
        drop(a);
    }

    /// 全部释放后再 acquire 又变回首个实例。
    ///
    /// 这条依赖「内核对象最后一次 CloseHandle 后名字消失」。
    #[test]
    fn acquiring_after_all_released_is_first_again() {
        let name = test_name("reacquire");
        {
            let a = SingleInstance::acquire_named(&name).expect("acquire");
            assert!(a.is_first_instance());
        }
        // Drop 之后内核对象被回收，名字应已消失。
        // 注意：CloseHandle 是异步回收，但命名对象在最后一个句柄关闭后立即可重用，
        // 这里留一点余量避免极端调度下的竞态。
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = SingleInstance::acquire_named(&name).expect("re-acquire");
        assert!(b.is_first_instance(), "全部释放后应重新成为首个实例");
    }

    /// 生产路径确实用 [`MUTEX_NAME`]，不是某个私有名。
    #[test]
    fn production_name_is_the_documented_one() {
        assert_eq!(MUTEX_NAME, "Local\\Meowody.SingleInstance");
    }

    #[test]
    fn error_display_mentions_cause() {
        let e = SingleInstanceError("boom".into());
        assert!(e.to_string().contains("boom"));
    }
}
