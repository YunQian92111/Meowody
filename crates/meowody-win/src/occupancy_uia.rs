// SPDX-License-Identifier: GPL-3.0-only
//! UIA 探测层的实现（v0.4 §3.9）。
//!
//! 这个文件只做三件事，全部围绕「把 UIA 读到的按钮矩形喂给纯逻辑」：
//!
//! 1. 在**独立 MTA 线程**上建 `UIAutomation`（UIA 是跨进程调用，
//!    任务栏忙时一次 `FindAll` 能阻塞几百毫秒，放主线程就是直接掉帧）。
//! 2. 扫描给定任务栏的 `Button` 后代，把每个的 `BoundingRectangle`
//!    （**屏幕坐标**）转成 [`Px`]。
//! 3. 把结果打包成 [`ProbeSample`]，交给上层的 `FailureTracker`
//!    决定「用不用、怎么用」。
//!
//! 纯逻辑（坐标换算、图标区推导、失败降级）全在 `occupancy.rs` 里，有 17 条单测；
//! 本文件只有薄薄一层 UIA 调用，**不做任何判定**。
//!
//! # 为什么单开一个文件
//!
//! `occupancy.rs` 遵守 AC-NF6.2「能纯算的都留在纯函数里，单测不出现 `unsafe`」。
//! UIA 调用必然 `unsafe`，放进同一个文件会让那个模块的「纯数据」承诺失效。
//!
//! # 三个必须守住的约束（与 `occupancy.rs` 模块注释对应）
//!
//! 1. **UIA 调用必须在单独的 MTA 线程**。`UIAutomation::new` 会
//!    `CoInitializeEx(COINIT_MULTITHREADED)`；主线程已经是 STA
//!    （`tray-icon` / `muda` 要求），不能改。
//! 2. **主线程绝不等 UIA**（v0.4 缺陷修复）。见下一节。
//! 3. **探测失败必须无副作用**。本文件失败一律返回 `Err`，
//!    由 `FailureTracker` 决定沿用旧值还是降级 —— **不要在这里做补偿**。
//!
//! # 一次扫描要多久（**实测推翻过先前的 211 ms 估计**）
//!
//! 原注释写「本机实测 211 ms，所以 1 秒兜底扫描可接受」。
//! **2026-12-10 真机实测推翻了这个数字**：meowody 内嵌进任务栏之后，
//! 一次 `find_all()` 要 **44–61 秒**（另见 `ProbeGate` 的注释）。
//!
//! 于是旧的 [`probe_one`]（主线程 `join()` 探测线程）把主循环一起卡死：
//! 实测 103 秒只出 10 帧（≈0.1 fps，设计目标 20 Hz）。**所以本文件改成异步**：
//! [`AsyncProbe`] 持有一个常驻线程，主循环只「发请求」和「取已经躺在通道里的结果」，
//! **任何情况下都不等待**。
//!
//! # 为什么 500 ms 超时约束做不到
//!
//! 模块注释的约束 2 原本要求 `IUIAutomation2::SetConnectionTimeout(500)` +
//! `SetTransactionTimeout(500)`。**这个接口在当前依赖下拿不到**：
//! `uiautomation` 0.25 的 `UIAutomation::new_direct()`（`core.rs:100`）只
//! `CoCreateInstance` 出 `IUIAutomation`（v1），实测 `cast::<IUIAutomation2>()`
//! 返回 `E_NOINTERFACE (0x80004002)`。
//!
//! 而 `matcher.timeout(N)` **不是**超时：`uiautomation-0.25.3/src/core.rs:1852-1875`
//! 的超时检查写在 `self.search(...)` **返回之后**，只控制「找不到时要不要重试」，
//! 管不住单次 COM 遍历。实测 `timeout(500)` → 1066 ms、`timeout(0)` → 61157 ms，
//! 与超时值无因果关系。**所以这里不再假装有超时，改成「不等」** ——
//! 主循环不等，UIA 慢多久都不影响帧率。

use uiautomation::UIAutomation;
use uiautomation::types::{ControlType, Handle, Rect};

use crate::occupancy::{Axis, ProbeSample, occupied_from_buttons, screen_to_client, system_band};
use crate::taskbar::{Px, Taskbar};

/// 一次 UIA 扫描的原始产物：某块任务栏上所有 Button 的**屏幕坐标**矩形。
#[derive(Debug, Default)]
pub struct RawProbe {
    /// 每块任务栏各自的按钮矩形（屏幕坐标），顺序与输入一致。
    pub per_taskbar: Vec<Vec<Px>>,
}

impl RawProbe {
    /// 把原始产物转成纯逻辑能吃的结论。
    ///
    /// # 只取第一块
    ///
    /// v0.4 的 host 只挂在**一块**任务栏上（`find_all` 可能返回多块）。
    /// 调用方按 hwnd 分别调 [`probe_one`]，所以这里只需要第一块。
    /// 传空（任务栏列表为空）算探测失败，不是「没有图标」。
    pub fn into_sample(&self, taskbar: &Taskbar, tray_top: Option<i32>) -> Option<ProbeSample> {
        let buttons = self.per_taskbar.first()?;
        let axis = Axis::of_edge(taskbar.geometry.edge());
        let len = taskbar.geometry.length_px();
        let band = system_band(tray_top, len);
        // UIA 给屏幕坐标，`strip_rect` 吃客户区坐标。
        let origin = Px::new(taskbar.geometry.client.x, taskbar.geometry.client.y, 0, 0);
        let client_rects: Vec<Px> = buttons.iter().map(|b| screen_to_client(*b, origin)).collect();
        // `occupied_from_buttons` 返回 `None` = 探测成功但没有有效按钮。
        Some(match occupied_from_buttons(&client_rects, axis, band) {
            Some(o) => ProbeSample::Occupied(o),
            None => ProbeSample::NoIcons,
        })
    }
}

/// 在**当前线程**上建 UIA 客户端并扫描一块任务栏。
///
/// # 必须跑在 MTA 线程上
///
/// `UIAutomation::new()` 会 `CoInitializeEx(COINIT_MULTITHREADED)`。
/// 调用方（[`AsyncProbe`] 的工作线程）负责这一点。
///
/// 返回 `Err` 表示「探测失败」——调用方必须交给 `FailureTracker` 处理，
/// **不要在这里做任何补偿**（约束 3）。
///
/// # 关于 `.timeout(0)`
///
/// 这里写 `timeout(0)` 而不是设 500 ms 之类的超时值：`matcher.timeout(N)` 只控制
/// 「找不到时要不要重试」（`core.rs:1852-1875` 的超时检查在 `search()` **之后**），
/// 对单次 COM 遍历**没有任何约束力**，实测设 500 也要 1 秒多、不设要 61 秒。
/// 写 `0` 是为了明确「不要重试」—— 真要一次就够，重复扫只会让两次扫描
/// 抢任务栏的 UI 线程。
pub fn probe_taskbar(hwnd: isize) -> Result<Vec<Px>, String> {
    let automation = UIAutomation::new().map_err(|e| format!("建 UIAutomation 失败：{e}"))?;

    let matcher = automation
        .create_matcher()
        .timeout(0)
        .control_type(ControlType::Button)
        .from_ref(
            &automation
                .element_from_handle(Handle::from(hwnd))
                .map_err(|e| format!("element_from_handle 失败：{e}"))?,
        );

    let elements = matcher.find_all().map_err(|e| format!("find_all 失败：{e}"))?;

    let mut rects = Vec::with_capacity(elements.len());
    for el in elements {
        // 单个元素读矩形失败不该让整次探测失败（UIA 对隐藏元素会给错误码）。
        let Ok(r) = el.get_bounding_rectangle() else {
            continue;
        };
        rects.push(rect_to_px(&r));
    }
    Ok(rects)
}

/// `uiautomation::types::Rect` → [`Px`]。
///
/// 宽度/高度可能为负（反向矩形），这里不修正 —— 交给纯逻辑的
/// `occupied_from_buttons` 过滤（它有「宽或高 ≤ 0 就跳过」的判据）。
pub fn rect_to_px(r: &Rect) -> Px {
    Px::new(
        r.get_left(),
        r.get_top(),
        r.get_right() - r.get_left(),
        r.get_bottom() - r.get_top(),
    )
}

/// 异步图标占用探测（v0.4 缺陷修复）。
///
/// # 为什么是异步的
///
/// 真机实测一次 UIA 扫描要 **44–61 秒**（不是先前估计的 211 ms）。旧的
/// [`probe_one`] 在主线程 `join()`，主循环被一起卡死 —— 实测 103 秒只出 10 帧
/// （≈0.1 fps，设计目标 20 Hz）。
///
/// 这里改成**常驻工作线程 + channel**：主线程
///
/// - [`Self::request`]：只在闸门放行时把请求丢进通道，**立刻返回**；
/// - [`Self::poll`]：把**已经躺在通道里**的结果取出来转成 [`ProbeSample`]，
///   通道空就返回 `None`，**不等待**。
///
/// # 为什么用常驻线程而不是每次起一个
///
/// 原来「每次起线程」的理由是「扫描才 211 ms，起线程的开销几十 µs 更便宜」。
/// 那个前提已被实测推翻：扫描要 60 秒，而工作线程一次被卡 60 秒时若每次新起，
/// 旧线程还堵在 UIA 里没退，两个扫描会**抢任务栏的 UI 线程**，实测越叠越慢。
/// 单飞由 [`ProbeGate`] 保证，所以这里只需要一个线程。
///
/// # Drop 时不 join
///
/// 主线程**绝不能** `join` 这个线程 —— 那等于把 60 秒的等待又搬回主循环。
/// `Drop` 只丢掉 `Sender`，工作线程下一次 `recv` 失败就自己退出。
pub struct AsyncProbe {
    gate: crate::occupancy::ProbeGate,
    tx: Option<std::sync::mpsc::Sender<ProbeRequest>>,
    rx: std::sync::mpsc::Receiver<ProbeReply>,
    /// 上一次探测**实际花了多久**（用于自适应退避，见 [`Self::request`]）。
    last_duration: Option<std::time::Duration>,
    /// 上一次探测**结束**的时刻。
    last_done_at: Option<std::time::Instant>,
}

/// 一次探测请求。
///
/// **只送 `isize` 不送 `HWND`**：`HWND` 内部是 `*mut c_void`，不是 `Send`
/// （windows crate 0.62 没有 `unsafe impl Send`）。句柄值本身跨线程用是安全的
/// （Win32 句柄是进程级、不是线程级的），工作线程里重建即可。
struct ProbeRequest {
    id: u64,
    hwnd: isize,
}

/// 一份探测结果（`id` 用于让 [`ProbeGate`] 认出「这是不是我在等的那一个」）。
struct ProbeReply {
    id: u64,
    outcome: Result<Vec<Px>, String>,
}

impl Default for AsyncProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncProbe {
    /// 起工作线程。**不会失败** —— 线程起不来时退化成「永不探测」，
    /// 主循环照常跑（探测只是避让的输入，不是必需品）。
    pub fn new() -> Self {
        let (req_tx, req_rx) = std::sync::mpsc::channel::<ProbeRequest>();
        let (rep_tx, rep_rx) = std::sync::mpsc::channel::<ProbeReply>();

        let spawned = std::thread::Builder::new().name("uia-probe".into()).spawn(move || {
            // 工作线程活到 `req_rx` 被丢掉为止（`AsyncProbe` drop 之后）。
            while let Ok(ProbeRequest { id, hwnd }) = req_rx.recv() {
                // UIA 的 COM 调用在极端情况下会 panic；不能让工作线程死掉
                // （那会让之后的请求永远发不出去），更不能带崩整个进程。
                let outcome = std::panic::catch_unwind(|| probe_taskbar(hwnd))
                    .unwrap_or_else(|_| Err("UIA 探测线程 panic".to_string()));
                // 主线程已经不等了，收不到就说明它退出/丢弃了，直接结束。
                if rep_tx.send(ProbeReply { id, outcome }).is_err() {
                    break;
                }
            }
        });

        Self {
            gate: crate::occupancy::ProbeGate::new(),
            tx: spawned.ok().map(|_| req_tx),
            rx: rep_rx,
            last_duration: None,
            last_done_at: None,
        }
    }

    /// 距离「可以再发一次」还要等多久（`None` = 现在就能发）。
    ///
    /// # 为什么要自适应退避（不是固定间隔）
    ///
    /// 真机实测一次 UIA 扫描 **44–61 秒**。若只按固定间隔（比如 10 秒）节流，
    /// 上一次扫描刚结束，主循环立刻发现「距上次**发起**已过 60 秒 ≥ 10 秒」
    /// ⇒ 马上再发一次 ⇒ **占空比仍接近 100%**，UIA 从不空闲，
    /// 持续和 explorer 抢任务栏的 UI 线程。
    ///
    /// 所以退避按**上次实际耗时**算：扫了 50 秒就再等 50 秒，占空比 ≈ 50%。
    /// 图标增删不是每秒发生的事，几十秒的探测延迟完全够用。
    ///
    /// 下限用 [`crate::occupancy::FALLBACK_INTERVAL_MS`]（10 秒）：
    /// 万一某次扫描异常快（任务栏不忙时 30 ms），不该立刻又扫一次。
    pub fn cooldown_remaining(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        let done = self.last_done_at?;
        let elapsed = now.saturating_duration_since(done);
        // 退避时长 = max(上次耗时, 兜底间隔)。
        let want = self
            .last_duration
            .unwrap_or_default()
            .max(std::time::Duration::from_millis(
                crate::occupancy::FALLBACK_INTERVAL_MS as u64,
            ));
        if elapsed >= want { None } else { Some(want - elapsed) }
    }

    /// 闸门放行就发一次请求，立刻返回 `true`；否则 `false`。
    ///
    /// `due` 由调用方按节流算好（距上次 ≥ `FALLBACK_INTERVAL_MS`），这里不碰时钟。
    /// **单飞**由 [`ProbeGate`] 保证：UIA 已经要 60 秒，叠一个只会更慢。
    pub fn request(&mut self, taskbar: &Taskbar, due: bool) -> bool {
        let Some(tx) = self.tx.as_ref() else {
            return false;
        };
        // 自适应退避：上次扫描慢就多等一会（见 `cooldown_remaining`）。
        // 这只是**额外**限制，`due` 仍由调用方按兜底间隔算，两者取与。
        let due = due && self.cooldown_remaining(std::time::Instant::now()).is_none();
        let Some(id) = self.gate.try_request(due) else {
            return false;
        };
        // `HWND` → `isize` 只为跨线程（见 `ProbeRequest` 的注释）。
        let raw_hwnd = taskbar.hwnd.0 as isize;
        if tx.send(ProbeRequest { id, hwnd: raw_hwnd }).is_err() {
            // 工作线程死了（panic 已被 catch，这里是另一种死法）。
            // 闸门必须放掉槽位，否则单飞会把探测永久锁死。
            self.gate.invalidate();
            self.tx = None;
            return false;
        }
        // 记下发起时刻：结果回来时用它算「这次扫了多久」（`poll` 里完成）。
        self.last_done_at = Some(std::time::Instant::now());
        true
    }

    /// 取**已经完成**的结果；通道空返回 `None`，**绝不等待**。
    ///
    /// 过期结果（任务栏重建后才回来的）由 [`ProbeGate::complete`] 拒掉。
    /// 仍返回 `Some` 的那一份一定属于当前任务栏。
    pub fn poll(&mut self, taskbar: &Taskbar) -> Option<ProbeSample> {
        loop {
            let ProbeReply { id, outcome } = self.rx.try_recv().ok()?;
            if !self.gate.complete(id) {
                // 不是当前在飞的那一个（任务栏已重建 / 重复结果）：丢弃，继续取。
                continue;
            }
            // 结果回来了：记下本次扫描耗时，供下一轮自适应退避。
            let now = std::time::Instant::now();
            if let Some(started) = self.last_done_at {
                self.last_duration = Some(now.saturating_duration_since(started));
            }
            self.last_done_at = Some(now);
            return Some(match outcome {
                Ok(rects) => {
                    let raw = RawProbe {
                        per_taskbar: vec![rects],
                    };
                    raw.into_sample(taskbar, tray_notify_top(taskbar))
                        .unwrap_or(ProbeSample::Failed)
                }
                Err(e) => {
                    tracing::debug!(error = %e, "UIA 探测失败");
                    ProbeSample::Failed
                }
            });
        }
    }

    /// 任务栏重建（Explorer 重启 / 换了一块任务栏）：在飞的结果一律作废。
    pub fn invalidate(&mut self) {
        self.gate.invalidate();
    }

    /// 是否有在飞请求（诊断用）。
    pub const fn in_flight(&self) -> bool {
        self.gate.in_flight()
    }
}

/// 探测一块任务栏的图标占用，**阻塞到扫描完成**。
///
/// # 仅供诊断 / 取证
///
/// **主循环不要用这个** —— 真机实测一次要 44–61 秒，用它就是把主循环卡死
/// （v0.4 的 0.1 fps 就是这么来的）。正常路径走 [`AsyncProbe`]。
///
/// 失败一律返回 `None`，由上层 `FailureTracker` 决定「沿用旧值还是降级」。
pub fn probe_one(taskbar: &Taskbar) -> Option<ProbeSample> {
    let tray_top = tray_notify_top(taskbar);
    let raw_hwnd = taskbar.hwnd.0 as isize;
    let handle = std::thread::Builder::new()
        .name("uia-probe-sync".into())
        .spawn(move || probe_taskbar(raw_hwnd))
        .ok()?;
    // 线程里 panic（UIA 的 COM 调用在极端情况下会）不能让整个进程崩。
    match handle.join() {
        Ok(Ok(rects)) => {
            let raw = RawProbe {
                per_taskbar: vec![rects],
            };
            raw.into_sample(taskbar, tray_top)
        }
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "UIA 探测失败");
            None
        }
        Err(_) => {
            tracing::warn!("UIA 探测线程 panic");
            None
        }
    }
}

/// 某块任务栏的通知区（`TrayNotifyWnd`）在客户区主轴上的上沿坐标。
///
/// 拿不到返回 `None`（副栏通常没有这个窗口）—— 那时 [`system_band`] 不过滤。
pub fn tray_notify_top(taskbar: &Taskbar) -> Option<i32> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowRect};
    // SAFETY: 只读查询子窗口。
    unsafe {
        let notify = FindWindowExW(Some(taskbar.hwnd), None, windows::core::w!("TrayNotifyWnd"), None).ok()?;
        if notify.is_invalid() {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(notify, &mut r).is_err() {
            return None;
        }
        let axis_top = if taskbar.geometry.is_vertical() {
            r.top - taskbar.geometry.client.y
        } else {
            r.left - taskbar.geometry.client.x
        };
        // 负值或超出长度都当无效。
        if axis_top > 0 && axis_top < taskbar.geometry.length_px() {
            Some(axis_top)
        } else {
            None
        }
    }
}

/// 供诊断用的字符串（日志里不出现原始句柄以外的系统信息）。
#[cfg(test)]
pub fn describe(sample: &ProbeSample) -> &'static str {
    match sample {
        ProbeSample::Occupied(_) => "occupied",
        ProbeSample::NoIcons => "no-icons",
        ProbeSample::Failed => "failed",
    }
}

/// 这个文件的**纯逻辑**测试。
///
/// 真正的 UIA 调用需要真机任务栏，不能进单测（AC-NF6.2）。
/// 这里只测「矩形换算」这一件纯事 —— 它是最容易写错的一步
/// （`uiautomation::Rect` 是 left/top/right/bottom，`Px` 是 x/y/w/h）。
#[cfg(test)]
mod tests {
    // `super::*` 拿到本文件的 `rect_to_px` / `describe`；`Rect` 要从 uiautomation 拿。
    use super::*;
    use uiautomation::types::Rect;

    #[test]
    fn rect_converts_left_top_to_xywh() {
        let r = Rect::new(10, 20, 58, 65);
        let p = rect_to_px(&r);
        assert_eq!(p.x, 10);
        assert_eq!(p.y, 20);
        assert_eq!(p.w, 48, "宽 = right − left");
        assert_eq!(p.h, 45, "高 = bottom − top");
    }

    /// 反向矩形保持负值 —— 由纯逻辑过滤，不在这里修正。
    ///
    /// # 为什么要测这个「错的值」
    ///
    /// UIA 对隐藏/未布局的元素会给 `right < left` 的矩形。若这里
    /// 自作聪明地 `abs()`，那些元素就会变成**有效矩形**，
    /// 从而把「图标区上沿」算成一个不存在的坐标。
    /// 保持原值让 `occupied_from_buttons` 的 `w <= 0 || h <= 0` 判据拦住它。
    #[test]
    fn reversed_rect_stays_negative() {
        let p = rect_to_px(&Rect::new(100, 200, 40, 150));
        assert!(p.w < 0 && p.h < 0, "反向矩形必须保持负值交给纯逻辑过滤");
    }

    #[test]
    fn describe_is_human_readable() {
        assert_eq!(describe(&ProbeSample::Failed), "failed");
        assert_eq!(describe(&ProbeSample::NoIcons), "no-icons");
    }

    // ---------- 自适应退避（性能优化） ----------

    /// 从没扫过 ⇒ 立刻可发。
    #[test]
    fn cooldown_is_none_before_first_probe() {
        let p = AsyncProbe::new();
        assert!(
            p.cooldown_remaining(std::time::Instant::now()).is_none(),
            "还没扫过不该有退避"
        );
    }

    /// **核心**：上次扫了 N 秒，就得再等 N 秒（下限是兜底间隔）。
    ///
    /// # 这条在防什么
    ///
    /// 真机实测一次 UIA 扫描 44–61 秒。若退避按**固定** 10 秒算，
    /// 扫描结束那一刻「距上次**发起**已过 50 秒 ≥ 10 秒」⇒ 立刻再发 ⇒
    /// 占空比接近 100%，UIA 从不空闲。退避必须按**实际耗时**来。
    #[test]
    fn cooldown_scales_with_last_duration() {
        let mut p = AsyncProbe::new();
        let now = std::time::Instant::now();

        // 模拟「上次扫了 50 秒、刚刚结束」。
        p.last_duration = Some(std::time::Duration::from_secs(50));
        p.last_done_at = Some(now);

        let remaining = p.cooldown_remaining(now).expect("刚结束必须还在退避");
        assert_eq!(
            remaining,
            std::time::Duration::from_secs(50),
            "退避时长必须等于上次实际耗时"
        );

        // 过 49 秒仍在退避，过 50 秒放行。
        assert!(
            p.cooldown_remaining(now + std::time::Duration::from_secs(49)).is_some(),
            "还没到点"
        );
        assert!(
            p.cooldown_remaining(now + std::time::Duration::from_secs(50)).is_none(),
            "到点必须放行"
        );
    }

    /// 上次扫得很快（任务栏不忙时 30 ms）⇒ 退避仍用**兜底下限**，不是 30 ms。
    ///
    /// 否则任务栏空闲时会出现「扫 30 ms、等 30 ms」的高频轮询。
    #[test]
    fn cooldown_has_a_floor_for_fast_scans() {
        let mut p = AsyncProbe::new();
        let now = std::time::Instant::now();
        p.last_duration = Some(std::time::Duration::from_millis(30));
        p.last_done_at = Some(now);

        let remaining = p.cooldown_remaining(now).expect("必须退避");
        assert_eq!(
            remaining,
            std::time::Duration::from_millis(crate::occupancy::FALLBACK_INTERVAL_MS as u64),
            "快扫描也要等满兜底间隔"
        );
    }

    /// 兜底间隔必须是 10 秒级别，不能退回 1 秒。
    ///
    /// # 为什么在运行时核对而不是 `assert!(CONST >= 10_000)`
    ///
    /// 后者是**编译期常量比较**，clippy 直接报 `assertion has a constant value`，
    /// 而且它证明不了「退避真的用了这个常量」。所以改成用退避行为来核对：
    /// 构造一次「30 ms 的快扫描」，退避时长必须等于兜底间隔。
    #[test]
    fn fallback_interval_is_not_one_second() {
        let mut p = AsyncProbe::new();
        let now = std::time::Instant::now();
        p.last_duration = Some(std::time::Duration::from_millis(30));
        p.last_done_at = Some(now);

        let remaining = p.cooldown_remaining(now).expect("必须退避");
        assert!(
            remaining >= std::time::Duration::from_secs(10),
            "退避下限必须 ≥10 秒；1 秒在 50 秒的扫描耗时下等于没有节流（实际 {remaining:?}）"
        );
    }
}
