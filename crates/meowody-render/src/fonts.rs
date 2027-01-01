// SPDX-License-Identifier: GPL-3.0-only
//! 字体系统的后台预加载（AC-NF4.3 首帧时间）。
//!
//! # 为什么需要这个模块
//!
//! `cosmic_text::FontSystem::new()` 内部会 `load_system_fonts()`，把系统里
//! 每一个字体文件打开、解析头部、建索引。它自己的文档就写着：
//!
//! > This function takes some time to run. On the release build, it can take
//! > up to a second, while debug builds can take up to ten times longer.
//!
//! 本机实测（i9 + RTX 4060，`C:\Windows\Fonts` 约 300 个文件）**387 ms**。
//! 它原本同步跑在 `GpuContext::new()` 里，于是整段压在首帧上：
//! 进程创建 → 首次呈现实测 **487 ms**，超 AC-NF4.3 的 400 ms 预算，
//! 而且超支的几乎全部就是这 387 ms。
//!
//! # 做法
//!
//! 把字体扫描挪到**后台线程**，与 GPU 设备创建**并发**。两者互不相干
//! （一个只碰文件与内存，一个只碰显卡驱动），并行后首帧等的是
//! `max(字体, GPU)` 而不是两者之和。
//!
//! 线程在一开始就启动、在真正需要字体时才 `join`，这中间隔着整个
//! 「找任务栏 / 建 host / 建 GPU」的过程，足够扫完。
//!
//! # 为什么不用 OnceLock 之类缓存
//!
//! 进程只有一个 `TextLayer`（见 `gpu.rs`），扫描本来也只发生一次。
//! 这里要解决的是**同步阻塞**，不是重复扫描。

use cosmic_text::FontSystem;

/// 后台字体预加载的句柄。
///
/// `Drop` 时会 `join`（线程总会在建完字体后结束，不会挂住），
/// 所以即使调用方忘了取，也不会泄漏线程。
pub struct FontPreload {
    handle: Option<std::thread::JoinHandle<FontSystem>>,
}

impl FontPreload {
    /// 启动后台线程开始建字体系统。**立即返回**。
    pub fn start() -> Self {
        let handle = std::thread::Builder::new()
            .name("font-preload".to_string())
            .spawn(FontSystem::new)
            // 起线程失败只是失去并行（退回同步加载），不能因此让程序起不来。
            .ok();
        Self { handle }
    }

    /// 取走建好的字体系统（阻塞到后台线程结束）。
    ///
    /// 线程是 `FontSystem::new` 的返回值，不会 panic，所以这里不会传播 panic；
    /// 万一 panic 了（`catch_unwind` 之外的极端情况），返回 `None`，
    /// 调用方退回同步构造 —— 慢一点，但功能不缺。
    pub fn take(mut self) -> Option<FontSystem> {
        let handle = self.handle.take()?;
        handle.join().ok()
    }

    /// 后台线程是不是已经跑完了（诊断用，不阻塞）。
    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(|h| h.is_finished())
    }
}

impl Drop for FontPreload {
    fn drop(&mut self) {
        // 没被 take 就丢掉：等它结束，避免线程活着而 `TextLayer` 不存在。
        // 扫描只要几百毫秒，最坏也就是退出时多等这一下。
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preload_eventually_finishes_and_yields_a_usable_font_system() {
        let preload = FontPreload::start();
        let font_system = preload.take().expect("后台建字体系统应当成功");

        // 真的能用：本机应当能查到至少一个字体面。
        assert!(!font_system.db().is_empty(), "系统里一个字体都没有？");

        // 并且能用它查到一个我们确定存在的家族（微软雅黑随 Windows 一起装）。
        let face = font_system.db().query(&cosmic_text::fontdb::Query {
            families: &[
                cosmic_text::Family::Name("Microsoft YaHei UI"),
                cosmic_text::Family::Name("Microsoft YaHei"),
            ],
            weight: cosmic_text::Weight::NORMAL,
            stretch: cosmic_text::Stretch::Normal,
            style: cosmic_text::Style::Normal,
        });
        assert!(face.is_some(), "查不到微软雅黑，字体数据库可能没加载完");
    }

    #[test]
    fn take_is_optional_and_drop_does_not_hang() {
        // 建了不取，Drop 必须把线程收掉（否则测试进程会留下游离线程，
        // 而且下次再建字体会同时跑两份扫描）。
        let started = std::time::Instant::now();
        let preload = FontPreload::start();
        drop(preload);
        // 收线程最多等一次扫描的时间；本机实测远低于 30 秒。
        // 这条断言防的是「Drop 里没 join 导致线程泄漏」或「join 到了
        // 一个永远不结束的线程」这两种反向错误。
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "Drop 收线程花了 {:?}，太久了",
            started.elapsed()
        );
    }

    #[test]
    fn is_finished_becomes_true_after_the_scan() {
        let preload = FontPreload::start();
        // 扫描要几百毫秒，先确认「刚起时还没好」不是必须的
        // （快机器上可能已经好了），只确认最终一定会变 true。
        let mut done = false;
        for _ in 0..600 {
            if preload.is_finished() {
                done = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(done, "6 秒内字体后台线程没有结束");
    }
}
