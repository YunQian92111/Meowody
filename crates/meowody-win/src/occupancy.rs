// SPDX-License-Identifier: GPL-3.0-only
//! 任务栏图标占用探测（v0.4 §3.9）。
//!
//! # 要解决什么
//!
//! host 长边 480 Epx，贴在任务栏主轴的**近端**（屏幕左上）。任务栏上的应用图标组
//! 是**居中**摆放的，图标变多时组整体**变高并向上平移**，最终会撞上 host。
//! 所以必须知道「图标区在主轴上的起点」，把它当作可用长度交给
//! `meowody_core::sizing::host_len_px`。
//!
//! # 实测事实（2026-12，本机 96 dpi，主栏 48×1440 竖排左侧）
//!
//! - UIA 能拿到图标矩形：`ElementFromHandle(Shell_TrayWnd)` → `FindAll(Descendants)`，
//!   24 个后代入 16 个 Button，每个都有精确 `BoundingRectangle`。
//!   7 个应用图标时矩形是 `0,566 48x45`、`0,610 48x45`…（步进 44，高度 45，**相邻重叠 1 Px**）。
//! - **全量扫描 211 ms** ⇒ 不能轮询，只能事件驱动（[`OccupancyProbe`]）。
//! - 图标组几何：组高 `g = 44n + 1`，上沿 `= (1440 − g) / 2`；每多 1 个图标上沿 −22。
//!   所以**判据取「上沿」这个坐标**，绝不能写死「每多一个图标上移 22 Px」——
//!   22 只是 44/2 在本机 1440 长度下的结果，换个长度或换成横排就不成立。
//! - `TB_BUTTONCOUNT`(0x0404) 发给 `MSTaskListWClass` 返回 0（跨进程不响应）；
//!   `ReBarWindow32` / `MSTaskSwWClass` / `MSTaskListWClass` 在 Win11 上是空壳。
//!   这些路都试过，是死路，**不要再用它们做探测**。
//!
//! # 三个必须守住的约束（改这个文件之前先读一遍）
//!
//! 1. **UIA 调用必须发生在单独的 MTA 线程**。UIA 是跨进程调用，任务栏忙的时候
//!    一次 `FindAll` 能阻塞几百毫秒甚至更久；放在主线程就是直接掉帧。
//! 2. **`IUIAutomation2::SetConnectionTimeout(500)` + `SetTransactionTimeout(500)`**。
//!    不设的话，任务栏无响应时 UIA 能把整个线程挂死（不是超时返回，是挂住）。
//! 3. **探测失败必须无副作用**：拿不到就沿用例子上一次的已知值，**连续失败 3 次**才降级成「无图标」。
//!    绝不能因为探测失败就把 host 缩到最小 —— 那会把一个测量故障变成用户可见的布局故障。
//!
//! # 为什么分两半
//!
//! 与 [`crate::taskbar`] 同一纪律（AC-NF6.2）：能纯算的都留在纯函数里，
//! 单测不出现 `unsafe`、不碰真实任务栏 —— 本文件下半部分的 `mod tests` 全部是纯数据。
//! UIA / WinEvent 只是外面很薄的一层。
//!
//! # 坐标口径
//!
//! [`Occupied`] 用的是**任务栏客户区主轴坐标**，原点在客户区左上角，与
//! [`crate::taskbar::TaskbarGeometry::strip_rect`] 吃进去的 `along` 是同一个坐标系
//! （竖排 = y，横排 = x）。UIA 给的是**屏幕坐标**，转换在 [`screen_to_client`] 里做。

use crate::taskbar::{Edge, Px};

/// 连续失败多少次之后才承认「任务栏上没有图标」（§3.9 约束 3）。
///
/// 取 3 是因为一次全量扫描本身就可能因为任务栏正忙而失败；单次失败就改判
/// 会让 host 在图标最多的时刻反而放大——正是最容易撞车的时候。
pub const FAILURE_THRESHOLD: u32 = 3;

/// 兜底扫描周期（毫秒）。
///
/// WinEvent 漏事件是常态（Explorer 重启、DPI 变化、UWP 图标异步加载完成）。
///
/// # 这个值原来是 1000，真机实测后改成 10000
///
/// 原来的理由是「1 秒一次全量扫描 = 211 ms / 1000 ms 的代价，可接受」。
/// **那个 211 ms 是错的**：真机实测一次 UIA 全量扫描要 **44–61 秒**
/// （见 [`crate::occupancy_uia`] 的模块注释）。
///
/// 于是「1 秒节流」实际上是**没有节流**：一次扫描 50 秒结束后，
/// 下一轮主循环发现「距上次发起已过 50 秒 ≥ 1 秒」⇒ **立刻再发一次**。
/// 实测日志里 `图标占用变化` 的间隔就是 40–70 秒，等于 UIA 从不空闲 ——
/// 这既是持续的 CPU 开销，也是用户反馈「点任务栏时任务栏先卡一下」的原因
/// （我们的 UIA 客户端在和 explorer 抢任务栏的 UI 线程）。
///
/// 现在改成 10 秒，并且**再叠加 [`crate::occupancy_uia::AsyncProbe`] 的自适应退避**
/// （两个探测之间至少留出与上次扫描等长的空闲），把占空比从接近 100% 压到约 50%。
///
/// 图标增删本来就不是每秒发生的事，10 秒的探测延迟完全够用。
pub const FALLBACK_INTERVAL_MS: u32 = 10_000;

/// 主轴方向：竖排任务栏沿 y 计，横排沿 x 计。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Axis {
    X,
    Y,
}

impl Axis {
    /// 由贴边方位推出主轴方向。
    pub const fn of_edge(edge: Edge) -> Self {
        if edge.is_vertical() { Self::Y } else { Self::X }
    }
}

/// 图标区在主轴上的区间（任务栏客户区坐标）。
///
/// 故意返回**区间**而不是单个 y：Win10 的图标在中间、通知区在远端，将来要算两段可用
/// 区间；拖到别的边之后主轴也会变。`start` 是「图标区上沿」，就是 §3.9 说的判据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Occupied {
    /// 图标区在主轴上的起点（小的一端）。
    pub start: i32,
    /// 图标区在主轴上的终点（大的一端，开区间）。
    pub end: i32,
}

impl Occupied {
    pub const fn new(start: i32, end: i32) -> Self {
        Self { start, end }
    }

    /// 区间长度（像素）。
    pub const fn len(&self) -> i32 {
        self.end - self.start
    }

    /// 长度是否为 0（退化区间）。
    pub const fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    /// **可用长度**：host 贴在主轴近端，所以可用 = 图标区上沿之前的整段。
    ///
    /// 这个数直接喂 `meowody_core::sizing::host_len_px`（96 dpi 下 566 ⇒ 余量 86）。
    pub const fn available_px(&self) -> i32 {
        self.start
    }
}

/// 一次探测的结论。
///
/// 三个变体是刻意分开的：**「探不到」和「真的没有图标」是两件事**，
/// 混成一个 `Option` 就会让一次超时被当成「任务栏空了」，从而把 host 放大到 480 ——
/// 那正是图标最多、最容易撞车的时候。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeSample {
    /// 探测成功，图标区在这一段。
    Occupied(Occupied),
    /// 探测成功，但任务栏上一个应用图标都没有（真的空）。
    NoIcons,
    /// 探测失败（UIA 报错 / 超时 / 任务栏窗口没了 / 线程还没就绪）。
    Failed,
}

/// 连续失败计数与「上一个已知值」（§3.9 约束 3 的实现）。
///
/// 行为（每条都有测试钉住）：
/// - `Occupied(o)`：清零失败计数，记住 `o`，返回 `Some(o)`。
/// - `NoIcons`：清零失败计数，忘掉旧值，返回 `None`（= 整条主轴可用）。
/// - `Failed`：计数 +1；**不到 3 次返回上一次的已知值**；到 3 次才返回 `None`。
#[derive(Debug, Clone, Default)]
pub struct FailureTracker {
    consecutive_failures: u32,
    last_known: Option<Occupied>,
}

impl FailureTracker {
    pub const fn new() -> Self {
        Self {
            consecutive_failures: 0,
            last_known: None,
        }
    }

    /// 输入一次采样，输出「现在该按什么值排布」。`None` = 整条主轴可用。
    pub fn observe(&mut self, sample: ProbeSample) -> Option<Occupied> {
        match sample {
            ProbeSample::Occupied(o) => {
                self.consecutive_failures = 0;
                self.last_known = Some(o);
                Some(o)
            }
            ProbeSample::NoIcons => {
                self.consecutive_failures = 0;
                self.last_known = None;
                None
            }
            ProbeSample::Failed => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= FAILURE_THRESHOLD {
                    // 连续失败到阈值：认定「测不出来就当没有图标」，但仍然**不缩小 host**。
                    self.last_known = None;
                    None
                } else {
                    // 关键的一行：失败不能有副作用，沿用上一次的测量结果。
                    self.last_known
                }
            }
        }
    }

    /// 当前连续失败次数（诊断用）。
    pub const fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// 上一次成功的测量值（诊断用）。
    pub const fn last_known(&self) -> Option<Occupied> {
        self.last_known
    }
}

/// 异步探测闸门（v0.4 缺陷修复）。
///
/// # 为什么需要它
///
/// 真机实测（2026-12-10，本机 96 dpi 主栏）：meowody 内嵌进任务栏之后，
/// 一次 UIA 全量扫描**实测 44–61 秒** —— 不是模块注释里写的 211 ms。
/// 旧的 `probe_one` 在主循环里 `join()` 探测线程，于是主循环被一起卡死：
/// 实测 103 秒只出 10 帧（≈0.1 fps，设计目标 20 Hz）。
///
/// 所以探测必须**异步**：主循环只负责「发请求」和「取已经躺在通道里的结果」，
/// **绝不等待**。这个结构体只管两件纯事，因此可以纯单测（AC-NF6.2）：
///
/// 1. **同一时刻只允许一个在飞请求**（单飞）。UIA 已经要 60 秒，再叠一个
///    只会让两个扫描互相抢任务栏的 UI 线程，实测越叠越慢。
/// 2. **任务栏重建后，旧的 in-flight 结果一律作废**。结果里是旧 hwnd 的
///    图标矩形，拿来排版会按一块已经不存在的任务栏避让。
///
/// # 为什么用「唯一请求 id」而不是布尔
///
/// `invalidate()` 之后允许立刻重发，此时**旧请求的结果可能还在路上**。
/// 用布尔记在飞状态，旧结果回来时会把**新**请求的 in-flight 标志清掉，
/// 于是又放进来第三个请求 —— 单飞就废了。
///
/// id 必须**每次请求都不同**（单调递增）。第一版只记了「任务栏的代」，
/// 以为它能认出过期结果 —— 实测那是**死代码**：`invalidate()` 同时清空
/// `in_flight`，所以任何还在飞的请求，它记下的代**必然等于**当前代，
/// 那个比较恒为真。真正拦住过期结果的是 id 唯一性（证伪时 `generation`
/// 那个比较关掉后测试**照样全绿**，是它暴露了这一点）。
#[derive(Debug, Clone, Default)]
pub struct ProbeGate {
    /// 下一个请求 id（**每次请求都不同**）。
    next_id: u64,
    /// 在飞请求的 id（`None` = 没有在飞请求）。
    in_flight: Option<u64>,
}

impl ProbeGate {
    pub const fn new() -> Self {
        Self {
            next_id: 0,
            in_flight: None,
        }
    }

    /// 现在能不能发一次新请求；能则返回**这次请求的 id**，否则 `None`。
    ///
    /// `due` 是节流判定（距上次 ≥ [`FALLBACK_INTERVAL_MS`]），由调用方算好传进来 ——
    /// 这里不碰时钟，才能纯单测。
    pub fn try_request(&mut self, due: bool) -> Option<u64> {
        if self.in_flight.is_some() || !due {
            return None;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.in_flight = Some(id);
        Some(id)
    }

    /// 一份结果回来了。返回 `true` = 这份结果**算数**，调用方应采纳它。
    ///
    /// 只有「当前在飞的那一个」回来才算数。过期结果（任务栏重建后回来的）、
    /// 重复结果一律返回 `false`，并且**不改动**在飞状态 —— 否则通道里
    /// 残留的一份旧结果会把新请求的槽位提前放掉，单飞立刻失效。
    pub fn complete(&mut self, id: u64) -> bool {
        if self.in_flight != Some(id) {
            return false;
        }
        self.in_flight = None;
        true
    }

    /// 任务栏重建（Explorer 重启 / 换了一块任务栏）：旧结果全部作废，并允许立刻重发。
    ///
    /// 作废不需要额外记「代」：槽位一清，下一次请求必然拿到**新的** id，
    /// 旧请求的结果回来时对不上号，自然被 [`Self::complete`] 拒掉。
    pub fn invalidate(&mut self) {
        self.in_flight = None;
    }

    /// 是否有在飞请求（诊断用）。
    pub const fn in_flight(&self) -> bool {
        self.in_flight.is_some()
    }
}

/// 主轴上的起点 / 终点。
fn along_start(r: &Px, axis: Axis) -> i32 {
    match axis {
        Axis::X => r.x,
        Axis::Y => r.y,
    }
}

fn along_end(r: &Px, axis: Axis) -> i32 {
    match axis {
        Axis::X => r.right(),
        Axis::Y => r.bottom(),
    }
}

/// 屏幕坐标矩形 → 任务栏客户区坐标矩形。
///
/// UIA 的 `BoundingRectangle` 是**屏幕坐标**，而 `strip_rect` 吃**客户区坐标**。
/// 两套坐标混用是这类代码最常见的错，所以单独拎出来测。
pub fn screen_to_client(rect: Px, client_origin: Px) -> Px {
    Px::new(rect.x - client_origin.x, rect.y - client_origin.y, rect.w, rect.h)
}

/// 通知区 / 开始按钮所在的那条带子（客户区主轴坐标），带子里的按钮不算应用图标。
///
/// `tray_top` 是 `TrayNotifyWnd` 在主轴上的起点（主栏才有；副栏没有这个窗口）。
/// 返回 `None` 表示这块任务栏没有可用的系统带子 —— 那时**不过滤**，
/// 因为「开始」按钮永远在应用图标下方（更靠主轴末端），计入它只会让 `end` 变大，
/// 不会让 `start` 变小，对本版唯一的消费方（可用长度 = `start`）无害。
pub fn system_band(tray_top: Option<i32>, length: i32) -> Option<(i32, i32)> {
    match tray_top {
        Some(top) if top > 0 && top < length => Some((top, length)),
        _ => None,
    }
}

/// 从一串 Button 矩形推出图标区（纯逻辑，不依赖 UIA）。
///
/// - `buttons` 是**这块任务栏**的 Button 矩形（客户区坐标）。
/// - `system_band` 内的按钮被丢掉：那里是开始按钮与通知区，不是应用图标。
/// - 退化的矩形（宽或高 ≤ 0，UIA 对不可见元素会给这种）直接跳过。
///
/// 只要有一个按钮留下就返回区间；一个都不剩返回 `None`（= 探测成功但没图标）。
pub fn occupied_from_buttons(buttons: &[Px], axis: Axis, system_band: Option<(i32, i32)>) -> Option<Occupied> {
    let mut start: Option<i32> = None;
    let mut end = i32::MIN;
    for b in buttons {
        if b.w <= 0 || b.h <= 0 {
            continue; // UIA 对隐藏/未布局的按钮给 0×0，不能拿它算起点
        }
        let (s, e) = (along_start(b, axis), along_end(b, axis));
        if let Some((band_start, band_end)) = system_band {
            let center = s + (e - s) / 2;
            if center >= band_start && center < band_end {
                continue;
            }
        }
        start = Some(match start {
            Some(prev) => prev.min(s),
            None => s,
        });
        end = end.max(e);
    }
    start.map(|s| Occupied::new(s, end))
}

/// 把按钮按「中心落在哪块任务栏客户区里」分给各任务栏（多任务栏各算各的）。
///
/// 返回与 `taskbar_clients` 等长的数组，顺序一致；落不进任何一块的按钮被丢弃
/// （那是溢出窗口 / 别的进程的残留元素）。
///
/// 注意：实际调用时我们本来就是**按 hwnd 分别** `ElementFromHandle` 再 `FindAll`，
/// 所以正常情况每个按钮只会出现在自己那块里。这个函数是第二道闸门：
/// 一旦 UIA 的子树把别的任务栏的元素带进来，多任务栏就不至于互相污染。
#[cfg(test)]
pub fn group_by_taskbar(buttons: &[Px], taskbar_clients: &[Px]) -> Vec<Vec<Px>> {
    let mut out: Vec<Vec<Px>> = vec![Vec::new(); taskbar_clients.len()];
    for b in buttons {
        if b.w <= 0 || b.h <= 0 {
            continue;
        }
        let cx = b.x + b.w / 2;
        let cy = b.y + b.h / 2;
        let hit = taskbar_clients
            .iter()
            .position(|c| cx >= c.x && cx < c.right() && cy >= c.y && cy < c.bottom());
        if let Some(i) = hit {
            out[i].push(*b);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(x: i32, y: i32, w: i32, h: i32) -> Px {
        Px::new(x, y, w, h)
    }

    // ---------- 探测失败必须有副作用（§3.9 约束 3） ----------

    /// **核心**：单次失败不得改变输出，必须沿用上一次的测量值。
    ///
    /// # 这条在防什么
    ///
    /// 探测失败最常见的场景是「任务栏正忙」——而那通常正是**图标最多、
    /// 最需要避让**的时刻。若一次超时就把可用长度放大回 480，host 会正好
    /// 撞进图标区，屏幕上变成两块东西叠在一起。
    #[test]
    fn single_failure_keeps_the_previous_measurement() {
        let mut t = FailureTracker::new();
        let occupied = Occupied::new(566, 1024);
        assert_eq!(t.observe(ProbeSample::Occupied(occupied)), Some(occupied));

        // 失败 1 次 / 2 次：仍返回上次的值
        for n in 1..FAILURE_THRESHOLD {
            assert_eq!(
                t.observe(ProbeSample::Failed),
                Some(occupied),
                "第 {n} 次失败不该丢掉已知值"
            );
            assert_eq!(t.consecutive_failures(), n);
        }
    }

    /// 连续失败到阈值才承认「测不出来」，且此时返回 `None`（整条主轴可用）——
    /// 注意这是**放大**到最大，不是缩到最小。
    #[test]
    fn failures_at_threshold_fall_back_to_full_length() {
        let mut t = FailureTracker::new();
        let occupied = Occupied::new(566, 1024);
        let _ = t.observe(ProbeSample::Occupied(occupied));
        let mut last = Some(occupied);
        for _ in 0..FAILURE_THRESHOLD {
            last = t.observe(ProbeSample::Failed);
        }
        assert_eq!(last, None, "达到阈值后应放弃避让（可用长度 = 整条主轴）");
        assert_eq!(t.last_known(), None, "已知值应被忘掉");
    }

    /// 一次成功就把失败计数清零 —— 不能累积到「偶发失败 3 次就降级」。
    #[test]
    fn success_resets_the_failure_count() {
        let mut t = FailureTracker::new();
        let o = Occupied::new(566, 1024);
        let _ = t.observe(ProbeSample::Failed);
        let _ = t.observe(ProbeSample::Failed);
        assert_eq!(t.consecutive_failures(), FAILURE_THRESHOLD - 1);
        assert_eq!(t.observe(ProbeSample::Occupied(o)), Some(o));
        assert_eq!(t.consecutive_failures(), 0, "成功后计数必须归零");
        // 再失败一次仍应保留已知值（而不是直接降级）
        assert_eq!(t.observe(ProbeSample::Failed), Some(o));
    }

    /// `NoIcons` 是真结论（不是失败）：立即忘掉已知值并整条主轴可用。
    #[test]
    fn no_icons_means_full_length_immediately() {
        let mut t = FailureTracker::new();
        let _ = t.observe(ProbeSample::Occupied(Occupied::new(566, 1024)));
        assert_eq!(t.observe(ProbeSample::NoIcons), None);
        assert_eq!(t.last_known(), None);
        assert_eq!(t.consecutive_failures(), 0);
    }

    /// 从未成功过时失败也只返回 `None`（没有「已知值」可沿用）。
    #[test]
    fn failures_without_history_are_none() {
        let mut t = FailureTracker::new();
        assert_eq!(t.observe(ProbeSample::Failed), None);
    }

    // ---------- 坐标换算 ----------

    /// UIA 给屏幕坐标、`strip_rect` 吃客户区坐标，这一步最容易搞混。
    #[test]
    fn screen_to_client_subtracts_the_origin() {
        assert_eq!(
            screen_to_client(px(0, 566, 48, 45), px(0, 0, 48, 1440)),
            px(0, 566, 48, 45),
            "主栏在屏幕原点时两者相同"
        );
        // 副屏任务栏：客户区原点不在 (0,0)
        assert_eq!(
            screen_to_client(px(2560, 800, 48, 45), px(2560, 0, 48, 1600)),
            px(0, 800, 48, 45)
        );
    }

    // ---------- 从按钮矩形推出图标区 ----------

    /// 本机实测形态：7 个图标、步进 44、高 45（相邻重叠 1 Px）。
    #[test]
    fn occupied_matches_measured_layout() {
        // 实测：566, 610, 654 ... 自上而下
        let buttons: Vec<Px> = (0..7).map(|i| px(0, 566 + i * 44, 48, 45)).collect();
        let o = occupied_from_buttons(&buttons, Axis::Y, None).expect("应有图标区");
        assert_eq!(o.start, 566, "上沿必须取最小的 y");
        assert_eq!(o.end, 566 + 6 * 44 + 45, "下沿应是最远的 bottom");
        assert_eq!(o.available_px(), 566, "可用长度 = 上沿");
    }

    /// 退化的矩形（UIA 对隐藏元素给 0×0）必须被跳过，不能把起点算成 0。
    #[test]
    fn zero_sized_buttons_are_skipped() {
        let buttons = [px(0, 0, 0, 0), px(0, 566, 48, 45), px(0, 610, 48, 0)];
        let o = occupied_from_buttons(&buttons, Axis::Y, None).unwrap();
        assert_eq!(o.start, 566, "0×0 的按钮不该把起点拉到 0");
        assert_eq!(o.end, 611);
    }

    /// 一个有效按钮都没有 ⇒ `None`（= 探测成功但没图标）。
    #[test]
    fn only_degenerate_buttons_yields_none() {
        let buttons = [px(0, 0, 0, 0), px(5, 5, 0, 10)];
        assert_eq!(occupied_from_buttons(&buttons, Axis::Y, None), None);
    }

    /// 系统带子（开始按钮 / 通知区）里的按钮要丢掉。
    ///
    /// 开始按钮永远比应用图标更靠主轴末端，但它同样会让 `end` 变大 ——
    /// 对本版唯一的消费方（`start`）无害。真正需要过滤的是**通知区**：
    /// 在 Win10 的某些布局下它可能翻转位置。
    #[test]
    fn system_band_buttons_are_filtered() {
        let buttons = [px(0, 566, 48, 45), px(0, 610, 48, 45), px(0, 1300, 48, 40)];
        let band = system_band(Some(1250), 1440).expect("通知区带子应有效");
        let o = occupied_from_buttons(&buttons, Axis::Y, Some(band)).unwrap();
        assert_eq!(o.end, 655, "通知区里那个按钮不该把 end 拉到 1340");
        assert_eq!(o.start, 566);
    }

    /// 没有通知区窗口（副栏）时不过滤，但仍不得把 0×0 算进来。
    #[test]
    fn missing_tray_window_means_no_filtering() {
        assert_eq!(system_band(None, 1440), None);
        // tray_top 越界（0 或 ≥ 长度）也算无效
        assert_eq!(system_band(Some(0), 1440), None);
        assert_eq!(system_band(Some(1440), 1440), None);
        assert_eq!(system_band(Some(-5), 1440), None);
    }

    /// 横排任务栏沿 x 计，同一套逻辑必须通用。
    #[test]
    fn horizontal_axis_works_too() {
        let buttons = [px(1800, 0, 45, 48), px(1844, 0, 45, 48)];
        let o = occupied_from_buttons(&buttons, Axis::X, None).unwrap();
        assert_eq!(o.start, 1800);
        assert_eq!(o.end, 1889);
        assert_eq!(o.available_px(), 1800);
    }

    /// `Axis::of_edge` 必须与 `Edge::is_vertical` 一致。
    #[test]
    fn axis_follows_edge_orientation() {
        assert_eq!(Axis::of_edge(Edge::Left), Axis::Y);
        assert_eq!(Axis::of_edge(Edge::Right), Axis::Y);
        assert_eq!(Axis::of_edge(Edge::Top), Axis::X);
        assert_eq!(Axis::of_edge(Edge::Bottom), Axis::X);
    }

    // ---------- 多任务栏分组 ----------

    /// 按钮按中心落在哪块任务栏客户区里分组。
    #[test]
    fn buttons_group_by_taskbar() {
        let primary = px(0, 0, 48, 1440);
        let secondary = px(2560, 0, 72, 1600);
        let buttons = [
            px(0, 566, 48, 45),    // 主栏
            px(2560, 800, 72, 45), // 副栏
            px(0, 610, 48, 45),    // 主栏
            px(100, 100, 10, 10),  // 两边都不在（溢出窗口残留）
        ];
        let groups = group_by_taskbar(&buttons, &[primary, secondary]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 2, "主栏应收 2 个");
        assert_eq!(groups[1].len(), 1, "副栏应收 1 个");
    }

    /// 退化矩形不参与分组（否则会把 0×0 塞进某一块）。
    #[test]
    fn degenerate_buttons_are_not_grouped() {
        let groups = group_by_taskbar(&[px(0, 0, 0, 0)], &[px(0, 0, 48, 1440)]);
        assert_eq!(groups[0].len(), 0);
    }

    /// 没有任何任务栏时返回空组，不 panic。
    #[test]
    fn grouping_with_no_taskbars_is_empty() {
        let groups = group_by_taskbar(&[px(0, 566, 48, 45)], &[]);
        assert!(groups.is_empty());
    }

    /// `Occupied` 的退化区间判定。
    #[test]
    fn occupied_len_and_emptiness() {
        assert_eq!(Occupied::new(100, 200).len(), 100);
        assert!(!Occupied::new(100, 200).is_empty());
        assert!(Occupied::new(200, 200).is_empty());
        assert!(Occupied::new(200, 100).is_empty(), "反向区间算空");
    }

    // ---------- 异步探测闸门（v0.4 缺陷修复） ----------

    /// 首次到期就能发，且**只发一次**。
    ///
    /// 这条钉住「单飞」：UIA 实测 44–61 秒，在飞期间再发只会让两个扫描
    /// 抢任务栏的 UI 线程，实测越叠越慢。
    #[test]
    fn gate_allows_exactly_one_request_in_flight() {
        let mut g = ProbeGate::new();
        assert!(g.try_request(true).is_some(), "到期且无在飞 ⇒ 可发");
        assert!(g.in_flight(), "发完必须记成在飞");
        assert!(g.try_request(true).is_none(), "已有在飞请求时，即使到期也不许再发");
    }

    /// 没到期就不发（节流仍由调用方算好传进来）。
    #[test]
    fn gate_refuses_when_not_due() {
        let mut g = ProbeGate::new();
        assert!(g.try_request(false).is_none());
        assert!(!g.in_flight(), "没发出去就不该算在飞");
    }

    /// 正常一轮：请求 → 结果回来算数 → 又能发下一次。
    #[test]
    fn gate_completes_and_frees_the_slot() {
        let mut g = ProbeGate::new();
        let generation = g.try_request(true).expect("可发");
        assert!(g.complete(generation), "当前在飞的那一个回来必须算数");
        assert!(!g.in_flight());
        assert!(g.try_request(true).is_some(), "槽位已释放，应能再发");
    }

    /// 重复结果不算数，**且不得清掉在飞状态**。
    ///
    /// 这条防的是「通道里残留的旧结果把新请求的槽位提前放掉」。
    #[test]
    fn gate_rejects_duplicate_result_without_freeing_the_slot() {
        let mut g = ProbeGate::new();
        let generation = g.try_request(true).expect("可发");
        assert!(g.complete(generation));
        let second = g.try_request(true).expect("可发");

        assert!(!g.complete(generation), "同一个代重复回来不算数");
        assert!(g.in_flight(), "过期结果回来**不能**清掉新请求的在飞状态，否则单飞失效");
        assert!(g.complete(second), "真正在飞的那一个回来仍要算数");
    }

    /// 任务栏重建后，在飞的旧请求结果必须作废。
    #[test]
    fn gate_invalidates_in_flight_result_after_rebuild() {
        let mut g = ProbeGate::new();
        let stale = g.try_request(true).expect("可发");

        g.invalidate(); // Explorer 重启 / 换了一块任务栏
        assert!(!g.in_flight(), "重建后槽位必须立刻释放，允许重发");

        let fresh = g.try_request(true).expect("重建后应能立刻重发");
        assert_ne!(stale, fresh, "重建后必须换一代");
        assert!(!g.complete(stale), "旧任务栏的结果一律作废");
        assert!(g.in_flight(), "旧结果不得清掉新请求的在飞状态");
        assert!(g.complete(fresh), "新请求的结果算数");
    }

    /// 重建前完成的结果算数（这是正常路径，invalidate 之前完成的不会被误杀）。
    #[test]
    fn gate_accepts_result_completed_before_rebuild() {
        let mut g = ProbeGate::new();
        let generation = g.try_request(true).expect("可发");
        assert!(g.complete(generation), "重建之前完成的结果必须算数");
        g.invalidate();
        assert!(!g.in_flight());
    }
}
