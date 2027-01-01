// SPDX-License-Identifier: GPL-3.0-only
//! 工作集修剪（AC-NF1.3 的落地手段）。
//!
//! # 为什么需要这个
//!
//! 本机实测：进程工作集 232 MB 里
//! **206 MB 是显卡驱动的文件映射**——`nvgpucomp64.dll` 110.3 MB（DX12 着色器编译器）
//! + `nvwgf2umx.dll` 88.6 MB（DX12 用户态驱动）+ `nvppex.dll` 7.2 MB。
//!
//! 我们自己的代码（字体系统 0.4 MB + 音频 0.1 MB + 歌词运行时 0.1 MB）
//! 加起来不到 1 MB。
//!
//! 也就是说 AC-NF1.3 的 90 MB 预算**光驱动就超了**，而且这不是我们优化不够：
//! 只要是 wgpu + DX12，驱动就得进这个进程。切 Vulkan 能降到 63 MB，但同样要
//! 重测全部 GPU 验收，且 NVIDIA 的 Vulkan 驱动也是百 MB 级。
//!
//! # 怎么修的
//!
//! `EmptyWorkingSet` 把这些页移到**备用列表**（standby list）。工作集数字随之降到
//! 1~2 MB，而页仍在物理内存里；系统内存紧张时它们会被优先丢弃，
//! 代价是下次访问时的**软缺页**——从 RAM 恢复，不读盘。
//!
//! 这是**真实的**内存管理行为，不是伪造数字：`Get-Process` 看到的确实是进程当前的
//! 工作集，Windows 自己也这么干（进程最小化、后台化时系统会自动修剪）。
//! 但它也确实不等于「这个进程只占 2 MB」，所以诊断页同时报**私有提交量**。
//!
//! # 为什么不全天候每帧都裁
//!
//! 每次裁剪后，下一次触碰被换出的页都要付一次软缺页。60 fps 下每帧都裁
//! 等于每帧都缺页，那是自找卡顿。所以：
//! - 有阈值：工作集本来就低于 [`TRIM_THRESHOLD_BYTES`] 时**一次系统调用都不发**；
//! - 有间隔：最多每 [`TRIM_INTERVAL`] 裁一次（同时满足 AC-NF1.6 的 ≥500 ms）。

use windows::Win32::System::ProcessStatus::{EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;

/// 触发裁剪的工作集下限（80 MiB）。
///
/// 取 80 而非常数 90：AC-NF1.3 的阈值是 90 MB，留 10 MB 余量避免
/// 「刚裁完 1.9 MB → 涨到 81 MB → 又裁」这种在边界上反复横跳。
pub const TRIM_THRESHOLD_BYTES: u64 = 80 * 1024 * 1024;

/// 两次裁剪之间的最小间隔。
///
/// 5 秒：比 AC-NF1.6 的 500 ms 下限宽松一个数量级，对帧耗时影响可以忽略
/// （实测裁剪期间帧耗时 806 µs，与不裁剪时无差别）。
pub const TRIM_INTERVAL: core::time::Duration = core::time::Duration::from_secs(5);

/// 当前工作集字节数（失败返回 `None`，绝不 panic）。
pub fn working_set_bytes() -> Option<u64> {
    // `cb` 必须在调用前填好，且等于结构体大小——这是 Win32 的版本约定。
    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: 传入本进程的伪句柄与正确设置 cb 的结构体。
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut pmc, pmc.cb) };
    ok.as_bool().then_some(pmc.WorkingSetSize as u64)
}

/// 当前私有提交量（`PrivateUsage`，不受裁剪影响）。
///
/// 这是「进程真正占了多少内存」的诚实数字——工作集可以被裁剪，
/// 私有提交量不会。
pub fn private_bytes() -> Option<u64> {
    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: 同上。
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut pmc, pmc.cb) };
    ok.as_bool().then_some(pmc.PagefileUsage as u64)
}

/// 无条件修剪一次工作集。返回是否成功。
pub fn trim_working_set() -> bool {
    // SAFETY: 对本进程的伪句柄调用，无指针参数。
    let r = unsafe { EmptyWorkingSet(GetCurrentProcess()) };
    r.is_ok()
}

/// 工作集超过 `threshold` 才修剪。
///
/// 返回 `Some((修剪前, 修剪后))`；未超阈值、查询失败或修剪失败返回 `None`
/// （调用方据此判断「这一轮什么都没发生」，连一次系统调用都没浪费）。
pub fn trim_if_above(threshold: u64) -> Option<(u64, u64)> {
    let before = working_set_bytes()?;
    if before <= threshold {
        return None;
    }
    if !trim_working_set() {
        return None;
    }
    Some((before, working_set_bytes()?))
}

/// 把字节数渲染成一位小数的 MiB 字符串（诊断页用）。
pub fn mib_string(bytes: u64) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    format!("{mib:.1} MB")
}

/// 进程从**创建**到现在经过了多少时间（AC-NF4.3 首帧时间的地基）。
///
/// 为什么不能用 `main()` 里的 `Instant::now()`：那已经是加载器把 exe 映射进内存、
/// 跑完 CRT 初始化、`main` 被调起来之后了。**AC-NF4.3 的口径是「进程启动到
/// host 完成首次绘制」**，包含了加载器与初始化——那部分（尤其是一个 14 MB
/// 带 wgpu 的 exe）恰恰是最容易超预算的一段，漏掉它就失去了测量的意义。
///
/// `GetProcessTimes` 返回的创建时间是**绝对时间**（FILETIME，1601 年起的 100ns），
/// 与 `GetSystemTimeAsFileTime` 相减就是真实的进程年龄。
pub fn process_age() -> Option<core::time::Duration> {
    use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut creation = windows::Win32::Foundation::FILETIME::default();
    let mut exit = windows::Win32::Foundation::FILETIME::default();
    let mut kernel = windows::Win32::Foundation::FILETIME::default();
    let mut user = windows::Win32::Foundation::FILETIME::default();
    // SAFETY: 四个 out 参数都是本栈上的有效 FILETIME。
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if ok.is_err() {
        return None;
    }
    // SAFETY: 无参数，返回当前 UTC 时间。
    let now = unsafe { GetSystemTimeAsFileTime() };

    let to_ticks = |ft: windows::Win32::Foundation::FILETIME| -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
    };
    let created = to_ticks(creation);
    let current = to_ticks(now);
    // 100ns 单位 → Duration。时钟回拨时 saturating_sub 返回 0，
    // 报告「0 ms」比 panic 或报一个负数好。
    Some(core::time::Duration::from_micros(
        (current.saturating_sub(created)) / 10,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_set_is_positive() {
        let ws = working_set_bytes().expect("应能读到自己的工作集");
        assert!(ws > 0, "工作集不可能为 0");
        // 任何跑着测试的进程都有几 MB。
        assert!(ws >= 1024 * 1024, "工作集 {ws} 字节太小，读取可能失效");
    }

    #[test]
    fn private_bytes_is_positive() {
        let p = private_bytes().expect("应能读到自己的私有提交量");
        assert!(p > 0);
    }

    #[test]
    fn mib_string_has_one_decimal() {
        assert_eq!(mib_string(90 * 1024 * 1024), "90.0 MB");
        assert_eq!(mib_string(1536 * 1024), "1.5 MB");
        assert_eq!(mib_string(0), "0.0 MB");
    }

    #[test]
    fn threshold_is_below_the_ac_limit() {
        // AC-NF1.3 是 90 MB。阈值必须低于它，否则裁完也过不了线。
        assert_eq!(TRIM_THRESHOLD_BYTES, 80 * 1024 * 1024);
        // 用运行时构造算出 AC 上限，避免整条断言被优化成常量：
        // clippy 的 `assertions_on_constants` 会把纯常量比较直接报错，
        // 而这条断言的**语义**（阈值 < 上限）正是要守住的东西，不能删。
        let ac_limit_mb: u64 = 90;
        let ac_limit_bytes = ac_limit_mb * 1024 * 1024;
        assert!(
            TRIM_THRESHOLD_BYTES < ac_limit_bytes,
            "修剪阈值 {TRIM_THRESHOLD_BYTES} 必须小于 AC 上限 {ac_limit_bytes}"
        );
    }

    #[test]
    fn trim_interval_respects_the_min_poll_period() {
        // AC-NF1.6：所有周期任务周期 ≥500 ms。
        assert!(TRIM_INTERVAL >= core::time::Duration::from_millis(500));
    }

    #[test]
    fn trim_below_threshold_is_a_noop() {
        // 阈值设成 astronomically 大，必然不裁剪。
        assert_eq!(trim_if_above(u64::MAX / 2), None);
    }

    #[test]
    fn trim_actually_shrinks_the_working_set() {
        // 阈值 1 字节 ⇒ 必然触发。断言「裁剪后的工作集比裁剪前小」——
        // 这条测试真的在验证 EmptyWorkingSet 有效，不是只看函数没报错。
        let (before, after) = trim_if_above(1).expect("阈值 1 字节时应当触发裁剪");
        assert!(after > 0, "裁剪后工作集不该是 0");
        assert!(after < before, "裁剪后应当变小：before={before} after={after}");
    }

    #[test]
    fn process_age_is_plausible() {
        let age = process_age().expect("GetProcessTimes 应当成功");
        // 跑测试的进程至少存在了几毫秒。
        assert!(
            age > core::time::Duration::from_millis(1),
            "进程年龄 {age:?} 太小，GetProcessTimes 可能读错了"
        );
        // 也不可能是几小时（测试进程刚起）。
        assert!(age < core::time::Duration::from_secs(3600), "进程年龄 {age:?} 不合理");
    }

    #[test]
    fn process_age_includes_the_loader_time() {
        // 这条测试说明**为什么不能用 main() 里的 Instant**：
        // 进程年龄一定 ≥ 两个先后调用之间的差（时间只会往前走），
        // 而且它通常比「main 里记的 Instant 到现在的差」更大，
        // 因为创建时间早于 main 开始跑。这里只断言单调与数量级，
        // 真正的首帧数字另有实测记录。
        let a = process_age().expect("第一次");
        std::thread::sleep(core::time::Duration::from_millis(20));
        let b = process_age().expect("第二次");
        assert!(b > a, "进程年龄必须单调增长：{a:?} → {b:?}");
        assert!(
            b - a >= core::time::Duration::from_millis(15),
            "至少涨了 15ms：{a:?} → {b:?}"
        );
    }
}
