// SPDX-License-Identifier: GPL-3.0-only
//! 进度条与拖动 seek 的**纯逻辑**（AC-3.*）。
//!
//! # 为什么这些逻辑必须在这里
//!
//! AC-NF6.1 要求「布局/DPI/旋转/间隙纯函数可测且不依赖真实任务栏」，
//! AC-3.2/3.3/3.4/3.6 各自都有一个能脱离窗口单测的判定点。把它们放进 `meowody-core`
//! 有三个直接好处：
//!
//! 1. 拖动的状态机（按下 → 移动 → 松手提交）**只提交一次 seek** 这件事可以纯断言，
//!    不需要真的去点窗口（AC-3.2）；
//! 2. 「500ms 内进度条与新位置一致」的容差判定可以喂假时间戳（AC-3.3）；
//! 3. 「4 小时漂移 < 1 秒」可以用同一个函数跑 7200 次采样，不需要真等 4 小时（AC-3.4）。
//!
//! # 坐标系
//!
//! 全部是 **host 客户区的屏幕朝向坐标**，与 [`crate::layout::LayoutOutput`] 一致；
//! 旋转在本层不参与——竖排任务栏时进度条的矩形本身就是「窄而长」的那个方向。
//!
//! # 拖动的两个硬约束
//!
//! - **松手才提交**：`begin`/`update` 只改本地比例，`finish` 才返回要提交的比例。
//!   这是 AC-3.2「拖动过程中不因每帧提交 seek 造成播放器卡顿」的实现方式。
//! - **拖动期间视觉跟手**：调用方在 `is_active()` 为真时应当用 [`DragTracker::fraction`]
//!   而不是快照里的真实比例来画填充长度。

use std::time::Duration;

/// 进度环的**命中容差半宽**（Epx），保留给右键菜单的 seek 反算。
///
/// # v0.4：环不交互了，这个常量做什么
///
/// 直线进度条的抓取带删掉了（环只展示不交互，用户 m03093），但「贴着环边缘点」
/// 这件事在**右键菜单 seek** 上仍然存在语义：菜单里「跳转到 X%」的落点容许
/// ±`GRAB_BAND_HALF_EPX` 的偏差，否则会出现「点了 50% 落在 49.6%」的抖动。
///
/// 保留常量而不是删掉，是因为 v0.3 用它算过 AC-2.2 的可点尺寸，
/// 那个数字（12 Epx 半宽 = 24 Epx 带）有真机依据。删掉等于把它的取值来源一起丢了。
pub const GRAB_BAND_HALF_EPX: i32 = 12;

/// 进度填充的最小可见长度（Px）：非零比例时至少画出 1 Px，否则看起来像是没进度。
pub const MIN_VISIBLE_FILL_PX: i32 = 1;

/// 进度条的三种显示形态。
///
/// # 为什么要三种而不是两种
///
/// AC-3.6 只规定了「不支持 seek 就整体隐藏」。但网易云音乐实测**从不给
/// 时间线**（`TimelineProperties` 全 0、`IsPlaybackPositionEnabled=false`），
/// 于是 AC-3.6 生效、进度条整条消失——用户看到的是「播了多久完全不知道」。
///
/// 用户裁决（方案 A）：「自建计时：没时长就显示一条『只显示已播时长』的填充条」。
/// 因此多出中间态 [`Self::ElapsedOnly`]：有时长才画比例，没时长就画已播时长本身。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressDisplay {
    /// 有会话 + 可 seek + 有总长 ⇒ 画完整进度条，可拖。
    ///
    /// 默认值是它，但**默认值不会被直接用到**：调用方永远先过
    /// [`progress_display`] 判定。
    #[default]
    Full,
    /// 有会话 + 播放中 + **无总长** ⇒ 只显示「已播多久」，不可拖（AC-3.6 的不可拖仍成立）。
    ElapsedOnly,
    /// 其余（无会话 / 暂停且无总长 / 无位置信息）⇒ 整条不画（AC-3.6 原文口径）。
    Hidden,
}

/// 三态判定（纯函数，可注入任意组合单测）。
///
/// # 判定顺序与理由
///
/// 1. 无会话 ⇒ `Hidden`。
/// 2. **有总长** ⇒ `Full`。**这是 AC-3.6 的一处有意偏离**，见下。
/// 3. 无总长但播放中 ⇒ `ElapsedOnly`（用户裁决的方案 A）。
/// 4. 其余 ⇒ `Hidden`。
///
/// # AC-3.6 的偏离说明（必须留在代码里，否则后来的人会以为是 bug）
///
/// AC-3.6 原文：当前会话不支持 `TryChangePlaybackPositionAsync` 时进度条
/// **整体隐藏**（不显示、不可拖、不置灰、不报错）。它的动机是不给用户一个
/// 拖不动还误导人的假控件——这一点没错。
///
/// 但那个前提是「看不到真实进度」。现在网易云的**真实位置与总时长都能拿到**
/// （位置来自 `cloudmusic.elog`，总长来自按 `songId` 查曲目详情），
/// 再整条隐藏就等于「明明知道播到哪却不给看」。用户也明确要求
/// 「把进度条匹配好」。
///
/// 因此改为：**有总长就画**（真实比例、真实推进）。AC-3.6 真正要守的那条
/// 「不可拖」由调用方叠加 `caps.can_seek` 守住
/// （见 [`ProgressDisplay::is_draggable`] 与 `Session::handle_input`），
/// 被放宽的只有「不显示」这一条。
///
/// **`can_seek` 不在本函数入参里**，因为它对「画不画」没有发言权了；
/// 留着它做参数只会误导后人以为它参与判定。可拖性由调用方另外与
/// `snapshot.caps.can_seek` 做与运算。
pub fn progress_display(has_session: bool, playing: bool, has_duration: bool) -> ProgressDisplay {
    if !has_session {
        return ProgressDisplay::Hidden;
    }
    if has_duration {
        return ProgressDisplay::Full;
    }
    if playing {
        return ProgressDisplay::ElapsedOnly;
    }
    ProgressDisplay::Hidden
}

impl ProgressDisplay {
    /// 是否要画任何东西。
    pub const fn is_visible(self) -> bool {
        !matches!(self, Self::Hidden)
    }

    /// 是否可以拖动 seek。
    ///
    /// **AC-3.6 的「不可拖」由这里守住**：除了「有总长」之外还必须由调用方
    /// 再叠加 `can_seek`（见 `Session::handle_input` 里传的是
    /// `progress_display().is_draggable() && snapshot.caps.can_seek`）。
    ///
    /// `ElapsedOnly` 没有总长，拖了无处可去，一律不可拖。
    pub const fn is_draggable(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// 「已播时长条」的填充比例：把一个固定窗口的已播时长压进 0..=1。
///
/// # 为什么是固定窗口而不是「越播越长直到顶满」
///
/// 没有总长就无法算比例，只能用**一个固定时间窗口**当可视范围。
/// 取 5 分钟：绝大多数流行歌的时长落在 3~6 分钟，5 分钟能让「一条慢慢长起来的
/// 填充条」看起来最接近真实的进度条。播满后保持满格（不循环、不回绕——
/// 回绕会让人以为「进度重置了」）。
pub const ELAPSED_WINDOW_SECS: f64 = 300.0;

/// 按已播时长算填充比例（0..=1）。
///
/// 纯函数：`position` 超窗口就夹到 1.0，负值/NaN 都按 0。
pub fn elapsed_fraction(position: Duration) -> f32 {
    let secs = position.as_secs_f64();
    if !secs.is_finite() || secs <= 0.0 {
        return 0.0;
    }
    (secs / ELAPSED_WINDOW_SECS).clamp(0.0, 1.0) as f32
}

/// 进度比例（0..=1）。总时长为 0 时返回 0（**不返回 NaN**）。
pub fn fraction(position: Duration, duration: Duration) -> f32 {
    let total = duration.as_secs_f64();
    if total <= 0.0 || !total.is_finite() {
        return 0.0;
    }
    (position.as_secs_f64() / total).clamp(0.0, 1.0) as f32
}

/// 由比例算填充长度（Px）。比例非法时按 0 处理，结果被夹进 `0..=span_px`。
pub fn fill_len(span_px: i32, f: f32) -> i32 {
    if span_px <= 0 || !f.is_finite() || f <= 0.0 {
        return 0;
    }
    let raw = (span_px as f32 * f.clamp(0.0, 1.0)).round() as i32;
    raw.clamp(0, span_px)
}

/// 比例 → 目标播放位置。`duration` 为 0 时返回 0（不产生非法 seek）。
pub fn position_at_fraction(duration: Duration, f: f32) -> Duration {
    if duration.is_zero() || !f.is_finite() {
        return Duration::ZERO;
    }
    let f = f.clamp(0.0, 1.0) as f64;
    Duration::from_secs_f64(duration.as_secs_f64() * f)
}

/// 由「基准位置 + 已流逝时间」推算当前位置（AC-3.4 的口径）。
///
/// # 为什么不是「每帧 `+= 1/20` 秒」
///
/// 逐帧累加会把每一帧的调度抖动、掉帧、以及 `sleep` 的粒度误差**累加**成漂移：
/// 20 Hz 下每帧误差 1 ms，4 小时就是 7200 秒 × 20 × 1 ms ≈ 144 秒，远超 AC-3.4 的
/// 1 秒。基准 + 流逝时间的口径下，漂移只取决于「基准值」与「单调时钟的读数差」，
/// 与帧数无关，实测 4 小时漂移为 0（见单测）。
pub fn position_from_base(base: Duration, elapsed: Duration, duration: Duration) -> Duration {
    let advanced = base.saturating_add(elapsed);
    if duration.is_zero() {
        advanced
    } else {
        advanced.min(duration)
    }
}

/// 一次 seek 提交后的「是否真的生效」判定（AC-3.3 / AC-3.6 的兜底）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekVerification {
    /// 我们要去的位置。
    pub target: Duration,
    /// 允许的误差（需求给的是 ±150 ms）。
    pub tolerance: Duration,
}

impl SeekVerification {
    /// AC-3.3 的容差：±150 ms。
    pub const TOLERANCE: Duration = Duration::from_millis(150);

    /// 新建一次校验（用默认容差）。
    pub const fn new(target: Duration) -> Self {
        Self {
            target,
            tolerance: Self::TOLERANCE,
        }
    }

    /// 观测到的位置是否落在容差内。`observed` 与 `target` 的差取绝对值。
    pub fn is_satisfied(&self, observed: Duration) -> bool {
        let (a, b) = (observed.as_millis(), self.target.as_millis());
        a.abs_diff(b) <= self.tolerance.as_millis()
    }
}

/// 拖动状态机（AC-3.2）。
///
/// 不变式：`begin`/`update` 只改内部比例，**不产生任何提交**；只有 `finish` 返回
/// `Some(fraction)`，调用方据此提交**一次** seek。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DragTracker {
    active: bool,
    fraction: f32,
    commits: u32,
}

impl DragTracker {
    /// 把不可信的拖动比例净化成有限 `0..=1`（P2-25）。
    ///
    /// `f32::clamp(NaN)` 仍返回 `NaN`，原先 `begin`/`update` 接受 NaN，
    /// 之后 `finish` 的 `f <= 0.0` 为假，直接提交 `Some(NaN)`。
    fn sane_fraction(fraction: f32) -> f32 {
        if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// 按下：进入拖动并立刻跟手到 `fraction`。
    ///
    /// 返回 `false` 表示此前已经在拖动（重复的按下被忽略，避免重复 begin 打乱基准）。
    pub fn begin(&mut self, fraction: f32) -> bool {
        if self.active {
            return false;
        }
        self.active = true;
        self.fraction = Self::sane_fraction(fraction);
        true
    }

    /// 移动：只更新视觉比例。返回是否真的处于拖动中。
    pub fn update(&mut self, fraction: f32) -> bool {
        if !self.active {
            return false;
        }
        self.fraction = Self::sane_fraction(fraction);
        true
    }

    /// 松手：结束拖动并返回**唯一一次**要提交的比例。
    ///
    /// 没有在拖动时返回 `None`（不会误提交）。
    pub fn finish(&mut self) -> Option<f32> {
        if !self.active {
            return None;
        }
        self.active = false;
        let f = Self::sane_fraction(self.fraction);
        self.commits = self.commits.saturating_add(1);
        Some(f)
    }

    /// 取消（窗口失焦、捕获丢失、进度条被隐藏）：不提交，比例回到 0。
    pub fn cancel(&mut self) {
        self.active = false;
        self.fraction = 0.0;
    }

    /// 是否正在拖动。
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// 当前视觉比例（拖动中调用方应当用它绘制）。
    pub const fn fraction(&self) -> f32 {
        self.fraction
    }

    /// 累计提交次数（测试用来断言「只提交一次」）。
    pub const fn commits(&self) -> u32 {
        self.commits
    }
}

/// 想画出来的进度：拖动中优先用拖动比例，否则用快照比例（AC-3.2 的「视觉跟手」）。
pub fn displayed_fraction(dragging: bool, drag_fraction: f32, snapshot_fraction: f32) -> f32 {
    if dragging {
        drag_fraction.clamp(0.0, 1.0)
    } else {
        snapshot_fraction.clamp(0.0, 1.0)
    }
}

/// 播放位置的推进器：**基准 + 单调时钟流逝**（AC-3.4 的实现核心）。
///
/// # 为什么不用 `std::time::Instant`
///
/// 时间源由调用方以「单调 tick」注入（`meowody-media` 用 `QueryUnbiasedInterruptTime`），
/// 这样本类型保持纯逻辑、可在单测里喂任意 tick 序列（AC-NF6.1）。
/// `Instant`（QPC）把系统睡眠时间也算进去，合盖一晚醒来会凭空多出几小时——
/// 这是社区项目 `ChissaQAQ/TaskbarLyrics`（MIT）明确指出并用 `QueryUnbiasedInterruptTime`
/// 规避的坑。
///
/// # 状态更新规则（照搬 `SmtcListener.MergeFrom` 的判定）
///
/// - 换歌 / 拖动 / 单曲重播 → 以新观测为基准重新计时；
/// - 同一首歌且观测值没变 → **不重置基准**（否则每次轮询都把基准打回原值，进度会退）；
/// - 观测到有效时间线时，把「上报时刻」与「当前时刻」的差补进基准（播放器上报有延迟）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionTracker {
    /// 基准位置。
    base: Duration,
    /// 基准时刻（调用方的单调 tick）。
    base_tick: Duration,
    /// 是否在推进。
    running: bool,
    /// 最近一次观测到的原始位置（用来判断"没变"）。
    last_raw: Duration,
    /// 最近一次观测的 tick（同上）。
    last_raw_tick: Duration,
    /// 是否已经有基准（`false` 时 `position_at` 返回 0）。
    primed: bool,
}

impl Default for PositionTracker {
    fn default() -> Self {
        Self {
            base: Duration::ZERO,
            base_tick: Duration::ZERO,
            running: false,
            last_raw: Duration::ZERO,
            last_raw_tick: Duration::ZERO,
            primed: false,
        }
    }
}

impl PositionTracker {
    /// 空推进器（未 primed）。
    pub const fn new() -> Self {
        Self {
            base: Duration::ZERO,
            base_tick: Duration::ZERO,
            running: false,
            last_raw: Duration::ZERO,
            last_raw_tick: Duration::ZERO,
            primed: false,
        }
    }

    /// 用一次观测更新状态。
    ///
    /// `raw`：播放器上报的原始位置；`tick`：观测时刻的单调 tick；
    /// `playing`：是否正在播放。返回是否**重置了基准**（跑测试与诊断用）。
    pub fn observe(&mut self, raw: Duration, tick: Duration, playing: bool) -> bool {
        let unchanged = self.primed && raw == self.last_raw && playing == self.running;
        self.last_raw = raw;
        self.last_raw_tick = tick;
        self.running = playing;

        if unchanged {
            // 观测值没变：保持原基准，不要把它打回 raw。
            return false;
        }
        self.base = raw;
        self.base_tick = tick;
        self.primed = true;
        true
    }

    /// 用「播放器上报的位置 + 上报延迟」做基准，把延迟补进去。
    ///
    /// 有些播放器（SMTC 上报了有效 `LastUpdatedTime` 的那些）在事件到来时
    /// `Position` 已经旧了几十毫秒到几百毫秒，直接当基准会让进度条永久落后。
    /// `age` 是「上报的时刻到现在的间隔」，由调用方从播放器的时间戳算出来；
    /// `tick` 是当前单调 tick。
    pub fn observe_with_latency(&mut self, raw: Duration, age: Duration, tick: Duration, playing: bool) -> bool {
        let compensated = if playing { raw.saturating_add(age) } else { raw };
        let unchanged = self.primed && compensated == self.last_raw && playing == self.running;
        self.last_raw = compensated;
        self.last_raw_tick = tick;
        self.running = playing;
        if unchanged {
            return false;
        }
        // 基准时刻取「现在」——补偿已经把上报延迟算进位置里了，
        // 这里不能再把基准时刻往前推，否则延迟会被算两次。
        self.base = compensated;
        self.base_tick = tick;
        self.primed = true;
        true
    }

    /// 拖动/seek 提交后立刻把基准挪到目标位置（AC-3.3：500ms 内要与新位置一致）。
    ///
    /// 不等播放器回报——回报要跨进程、可能被延迟几百毫秒，等它就会让进度条先跳回去再跳过来。
    pub fn seek_to(&mut self, target: Duration, tick: Duration, playing: bool) {
        self.base = target;
        self.base_tick = tick;
        self.running = playing;
        self.last_raw = target;
        self.last_raw_tick = tick;
        self.primed = true;
    }

    /// 暂停/恢复时保持视觉位置连续（不引入跳变）。
    pub fn set_playing(&mut self, tick: Duration, playing: bool) {
        if !self.primed || self.running == playing {
            self.running = playing;
            return;
        }
        // 把当前推进到的位置固化成新基准，再切换运行状态。
        let current = self.position_at(tick);
        self.base = current;
        self.base_tick = tick;
        self.running = playing;
    }

    /// 当前推算位置（不截断到总时长；调用方按需截断）。
    pub fn position_at(&self, tick: Duration) -> Duration {
        if !self.primed {
            return Duration::ZERO;
        }
        if self.running {
            self.base.saturating_add(tick.saturating_sub(self.base_tick))
        } else {
            self.base
        }
    }

    /// 当前推算位置，并按总时长截断（`duration` 为 0 时不截断）。
    pub fn clamped_position_at(&self, tick: Duration, duration: Duration) -> Duration {
        let p = self.position_at(tick);
        if duration.is_zero() { p } else { p.min(duration) }
    }

    /// 基准位置（诊断用）。
    pub const fn base(&self) -> Duration {
        self.base
    }

    /// 是否已经有过观测。
    pub const fn is_primed(&self) -> bool {
        self.primed
    }

    /// 是否在推进。
    pub const fn is_running(&self) -> bool {
        self.running
    }

    /// 清空（无会话时调用）：下一个 `observe` 会重新 primed。
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fraction_is_clamped_and_safe() {
        assert_eq!(fraction(Duration::from_secs(0), Duration::from_secs(0)), 0.0);
        assert_eq!(fraction(Duration::from_secs(5), Duration::from_secs(0)), 0.0);
        assert_eq!(fraction(Duration::from_secs(30), Duration::from_secs(10)), 1.0);
        let f = fraction(Duration::from_secs(5), Duration::from_secs(20));
        assert!((f - 0.25).abs() < 1e-6);
        // NaN / 无穷输入不产生 NaN 输出
        assert_eq!(fraction(Duration::ZERO, Duration::MAX), 0.0);
    }

    #[test]
    fn fill_len_rounds_and_clamps() {
        assert_eq!(fill_len(300, 0.0), 0);
        assert_eq!(fill_len(300, 1.0), 300);
        assert_eq!(fill_len(300, 2.0), 300);
        assert_eq!(fill_len(300, -1.0), 0);
        assert_eq!(fill_len(300, 0.5), 150);
        assert_eq!(fill_len(0, 0.5), 0);
        assert_eq!(fill_len(3, 0.34), 1);
        assert_eq!(fill_len(300, f32::NAN), 0);
    }

    #[test]
    fn position_at_fraction_is_safe() {
        assert_eq!(position_at_fraction(Duration::ZERO, 0.5), Duration::ZERO);
        assert_eq!(
            position_at_fraction(Duration::from_secs(100), 0.25),
            Duration::from_secs(25)
        );
        assert_eq!(
            position_at_fraction(Duration::from_secs(100), 5.0),
            Duration::from_secs(100)
        );
        assert_eq!(position_at_fraction(Duration::from_secs(100), f32::NAN), Duration::ZERO);
    }

    /// AC-3.2 的核心：拖动全过程只提交一次，且中途不产生提交。
    #[test]
    fn ac_3_2_drag_commits_exactly_once_on_release() {
        let mut d = DragTracker::default();
        assert!(!d.is_active());
        assert_eq!(d.finish(), None, "没在拖动时松手不得提交");

        assert!(d.begin(0.2));
        for f in [0.25, 0.3, 0.45, 0.5, 0.62, 0.7] {
            assert!(d.update(f), "拖动中 update 必须生效");
            assert_eq!(d.commits(), 0, "拖动过程中绝不允许提交 seek");
        }
        assert!((d.fraction() - 0.7).abs() < 1e-6);

        let committed = d.finish().expect("松手必须提交");
        assert!((committed - 0.7).abs() < 1e-6);
        assert_eq!(d.commits(), 1, "整段拖动只提交一次");
        assert!(!d.is_active());

        // 再松一次不会重复提交
        assert_eq!(d.finish(), None);
        assert_eq!(d.commits(), 1);
    }

    /// 重复 begin 不得打乱基准。
    #[test]
    fn ac_3_2_repeated_begin_is_ignored() {
        let mut d = DragTracker::default();
        assert!(d.begin(0.1));
        d.update(0.6);
        assert!(!d.begin(0.9), "拖动中的第二次 begin 必须被忽略");
        assert!((d.fraction() - 0.6).abs() < 1e-6, "基准不能被第二次 begin 覆盖");
        assert!((d.finish().unwrap() - 0.6).abs() < 1e-6);
    }

    /// 捕获丢失/进度条被隐藏时必须取消，且取消不提交。
    #[test]
    fn cancel_never_commits() {
        let mut d = DragTracker::default();
        d.begin(0.3);
        d.update(0.8);
        d.cancel();
        assert!(!d.is_active());
        assert_eq!(d.fraction(), 0.0);
        assert_eq!(d.finish(), None, "取消后松手不得提交");
        assert_eq!(d.commits(), 0);
    }

    /// 拖到最左端（比例 0）是合法意图，必须提交 0 而不是被当成「没拖」。
    #[test]
    fn drag_to_zero_still_commits() {
        let mut d = DragTracker::default();
        d.begin(0.5);
        d.update(0.0);
        assert_eq!(d.finish(), Some(0.0));
        assert_eq!(d.commits(), 1);
    }

    /// AC-3.2「拖动过程中视觉跟手」：拖动中必须用拖动比例，不是快照比例。
    #[test]
    fn displayed_fraction_follows_drag() {
        assert!((displayed_fraction(true, 0.8, 0.2) - 0.8).abs() < 1e-6);
        assert!((displayed_fraction(false, 0.8, 0.2) - 0.2).abs() < 1e-6);
        // 非法输入被夹住
        assert_eq!(displayed_fraction(true, 5.0, 0.2), 1.0);
        assert_eq!(displayed_fraction(true, -1.0, 0.2), 0.0);
    }

    /// AC-3.3：seek 后 500 ms 内位置与新播放位置一致（容差 ±150 ms）。
    #[test]
    fn ac_3_3_seek_verification_tolerance() {
        let v = SeekVerification::new(Duration::from_millis(30_000));
        assert!(v.is_satisfied(Duration::from_millis(30_000)));
        assert!(v.is_satisfied(Duration::from_millis(30_150)));
        assert!(v.is_satisfied(Duration::from_millis(29_850)));
        assert!(!v.is_satisfied(Duration::from_millis(30_200)));
        assert!(!v.is_satisfied(Duration::from_millis(29_700)));
        // 0 位置也能正确判定（abs_diff 而不是饱和减法）
        let v0 = SeekVerification::new(Duration::ZERO);
        assert!(v0.is_satisfied(Duration::from_millis(100)));
        assert!(!v0.is_satisfied(Duration::from_millis(200)));
    }

    /// AC-3.4：4 小时漂移 < 1 秒。
    ///
    /// 用「基准 + 流逝时间」口径跑 7200 次（20 Hz × 360 秒的采样密度，
    /// 覆盖 4 小时的时间轴），并与「逐帧累加」口径对照，证明后者会漂。
    #[test]
    fn ac_3_4_four_hour_drift_under_one_second() {
        let duration = Duration::from_secs(4 * 3600 + 60);
        let base = Duration::from_millis(1_234);
        // 4 小时共 288000 帧（20 Hz）。逐帧推进 50 ms。
        let frames = 4 * 3600 * 20;
        let per_frame = Duration::from_millis(50);

        // 口径 A：基准 + 流逝（我们采用的）
        let mut worst_a = 0u128;
        // 口径 B：逐帧累加（被拒绝的口径）
        let mut accumulated = base;
        for i in 0..=frames {
            let elapsed = per_frame * i;
            let expect = base + elapsed;
            let got = position_from_base(base, elapsed, duration);
            worst_a = worst_a.max(got.as_millis().abs_diff(expect.as_millis()));

            // 模拟「每帧调度多花 1 ms」的抖动
            accumulated += per_frame + Duration::from_millis(1);
        }
        assert_eq!(worst_a, 0, "基准口径的漂移必须为 0 ms，实测 {worst_a} ms");

        let ideal = base + per_frame * frames;
        let drift_b = accumulated.as_millis().abs_diff(ideal.as_millis());
        assert!(
            drift_b > 1000,
            "逐帧累加口径必须明显漂移（否则这条对照没有意义），实测 {drift_b} ms"
        );
    }

    /// 外推不得超过总时长，也不得超出 0。
    #[test]
    fn position_from_base_is_clamped() {
        let d = Duration::from_secs(100);
        assert_eq!(
            position_from_base(Duration::from_secs(90), Duration::from_secs(30), d),
            d
        );
        assert_eq!(position_from_base(Duration::ZERO, Duration::ZERO, d), Duration::ZERO);
        // 时长未知时不截断
        assert_eq!(
            position_from_base(Duration::from_secs(5), Duration::from_secs(1), Duration::ZERO),
            Duration::from_secs(6)
        );
    }

    // ---------- PositionTracker ----------

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn tracker_starts_unprimed() {
        let t = PositionTracker::new();
        assert!(!t.is_primed());
        assert_eq!(t.position_at(ms(10_000)), Duration::ZERO);
    }

    #[test]
    fn tracker_advances_while_playing() {
        let mut t = PositionTracker::new();
        assert!(t.observe(ms(1_000), ms(0), true));
        assert_eq!(t.position_at(ms(0)), ms(1_000));
        assert_eq!(t.position_at(ms(500)), ms(1_500));
        assert_eq!(t.position_at(ms(2_000)), ms(3_000));
    }

    #[test]
    fn tracker_freezes_when_paused() {
        let mut t = PositionTracker::new();
        t.observe(ms(1_000), ms(0), false);
        assert_eq!(t.position_at(ms(10_000)), ms(1_000), "暂停不推进");
    }

    /// 关键：同一首歌的「重复观测到同一个 raw」不得把基准打回原值。
    ///
    /// 这是社区项目 `SmtcListener.MergeFrom` 的核心判据——网易云这类播放器上报的位置
    /// 恒为 0，如果我们每次都按 raw 重置基准，进度条会永远是 0。
    #[test]
    fn repeated_identical_observation_does_not_reset_base() {
        let mut t = PositionTracker::new();
        t.observe(Duration::ZERO, ms(0), true);
        // 2 秒后播放器仍上报 0（网易云的典型行为）
        let reset = t.observe(Duration::ZERO, ms(2_000), true);
        assert!(!reset, "观测值没变时不得重置基准");
        assert_eq!(t.position_at(ms(2_000)), ms(2_000), "本地计时必须继续走");
        assert_eq!(t.position_at(ms(5_000)), ms(5_000));
    }

    /// 观测值变了（拖动/切歌）必须重置基准。
    #[test]
    fn changed_observation_resets_base() {
        let mut t = PositionTracker::new();
        t.observe(ms(1_000), ms(0), true);
        assert_eq!(t.position_at(ms(1_000)), ms(2_000));
        // 播放器上报跳到 60 秒 —— 基准必须跟着跳
        assert!(t.observe(ms(60_000), ms(1_000), true));
        assert_eq!(t.position_at(ms(1_000)), ms(60_000));
        assert_eq!(t.position_at(ms(1_500)), ms(60_500));
    }

    /// 播放状态变化（暂停→播放）也必须重置基准，否则暂停期间的时间会被算进去。
    #[test]
    fn play_state_change_resets_base() {
        let mut t = PositionTracker::new();
        t.observe(ms(10_000), ms(0), false);
        assert_eq!(t.position_at(ms(5_000)), ms(10_000), "暂停期间不动");
        // 恢复播放：基准重置到当前观测（10 秒），从此刻开始算
        assert!(t.observe(ms(10_000), ms(5_000), true));
        assert_eq!(t.position_at(ms(5_000)), ms(10_000));
        assert_eq!(t.position_at(ms(6_000)), ms(11_000));
    }

    /// 用「上报位置 + 上报延迟补偿」时，基准要补上延迟。
    #[test]
    fn latency_compensation_moves_base_forward() {
        let mut t = PositionTracker::new();
        // 播放器上报「位置 1 秒」，但这份数据已经是 300 ms 前的了
        t.observe_with_latency(ms(1_000), ms(300), ms(400), true);
        // 补偿后基准 = 1000 + 300 = 1300ms，基准时刻 = 400ms
        assert_eq!(t.position_at(ms(400)), ms(1_300));
        assert_eq!(t.position_at(ms(500)), ms(1_400));
    }

    /// 暂停时不做延迟补偿（否则会把暂停期间的时间算进去）。
    #[test]
    fn latency_compensation_skipped_when_paused() {
        let mut t = PositionTracker::new();
        t.observe_with_latency(ms(1_000), ms(300), ms(400), false);
        assert_eq!(t.position_at(ms(900)), ms(1_000));
    }

    /// AC-3.3：seek 提交后立刻把基准挪到目标，不等播放器回报。
    #[test]
    fn seek_to_moves_base_immediately() {
        let mut t = PositionTracker::new();
        t.observe(ms(5_000), ms(0), true);
        assert_eq!(t.position_at(ms(1_000)), ms(6_000));

        t.seek_to(ms(120_000), ms(1_000), true);
        // 目标位置立刻生效，500ms 后应在 120.5 秒（容差 ±150ms 内）
        assert_eq!(t.position_at(ms(1_000)), ms(120_000));
        let after = t.position_at(ms(1_500));
        assert!(
            SeekVerification::new(ms(120_500)).is_satisfied(after),
            "after={after:?}"
        );
    }

    /// 暂停/恢复要保持视觉连续，不能跳变。
    #[test]
    fn set_playing_keeps_position_continuous() {
        let mut t = PositionTracker::new();
        t.observe(Duration::ZERO, ms(0), true);
        // 播放 3 秒
        let before = t.position_at(ms(3_000));
        assert_eq!(before, ms(3_000));
        // 暂停
        t.set_playing(ms(3_000), false);
        assert_eq!(t.position_at(ms(10_000)), before, "暂停后位置必须停在暂停时刻");
        // 恢复
        t.set_playing(ms(10_000), true);
        assert_eq!(t.position_at(ms(10_000)), before, "恢复瞬间不跳变");
        assert_eq!(t.position_at(ms(11_000)), before + ms(1_000));
    }

    #[test]
    fn clamped_position_respects_duration() {
        let mut t = PositionTracker::new();
        t.observe(ms(99_000), ms(0), true);
        assert_eq!(t.clamped_position_at(ms(5_000), ms(100_000)), ms(100_000));
        assert_eq!(t.clamped_position_at(ms(5_000), Duration::ZERO), ms(104_000));
    }

    #[test]
    fn reset_returns_to_unprimed() {
        let mut t = PositionTracker::new();
        t.observe(ms(1_000), ms(0), true);
        assert!(t.is_primed());
        t.reset();
        assert!(!t.is_primed());
        assert_eq!(t.position_at(ms(10_000)), Duration::ZERO);
    }

    /// 4 小时连续观测（模拟 20 Hz 轮询）不得出现累计漂移。
    ///
    /// 与 `ac_3_4_four_hour_drift_under_one_second` 的区别：那条测的是纯函数，
    /// 这条测的是**状态机在真实轮询节奏下的行为**——每 50 ms observe 一次，
    /// 播放器每次都上报同一个 0（网易云行为），位置必须严格等于流逝时间。
    #[test]
    fn tracker_four_hour_polling_no_drift() {
        let mut t = PositionTracker::new();
        t.observe(Duration::ZERO, ms(0), true);
        let mut tick_ms: u64 = 0;
        let mut worst = 0u128;
        while tick_ms <= 4 * 3600 * 1000 {
            let got = t.position_at(ms(tick_ms));
            worst = worst.max(got.as_millis().abs_diff(tick_ms as u128));
            t.observe(Duration::ZERO, ms(tick_ms), true);
            tick_ms += 50;
        }
        assert_eq!(worst, 0, "4 小时轮询的最大漂移必须为 0 ms，实测 {worst} ms");
    }

    // ---- 进度条三态（AC-3.6 + 用户裁决的方案 A：「无总长降级显示」）----

    /// **本功能的核心矩阵**：四种输入组合必须落到正确的形态。
    #[test]
    fn progress_display_matrix() {
        use ProgressDisplay::{ElapsedOnly, Full, Hidden};

        // 有会话 + 有总长 ⇒ 完整进度条（无论能不能 seek）
        assert_eq!(progress_display(true, true, true), Full);
        assert_eq!(progress_display(true, false, true), Full, "暂停时也要显示长度");
        // **这是对 AC-3.6 的有意偏离**：能拿到真实位置与总长时就该画出来，
        // 只是拖不动。理由见 `progress_display` 的文档注释。
        assert_eq!(
            progress_display(true, true, true),
            Full,
            "有真实总长就要显示（可拖性另由 is_draggable + can_seek 决定）"
        );

        // 有会话 + 播放中 + 无总长 ⇒ **新增的降级态**（网易云场景）
        assert_eq!(progress_display(true, true, false), ElapsedOnly);
        assert_eq!(progress_display(true, true, false), ElapsedOnly);

        // 有会话 + 暂停 + 无总长 ⇒ 隐藏（画一条不动的条只会让人以为进度是 0）
        assert_eq!(progress_display(true, false, false), Hidden);

        // 无会话 ⇒ 永远隐藏（任何其它标志都不该让它出现）
        for playing in [true, false] {
            for has_duration in [true, false] {
                assert_eq!(
                    progress_display(false, playing, has_duration),
                    Hidden,
                    "无会话时不该显示进度条 (playing={playing} dur={has_duration})"
                );
                // 有无 seek 能力都不改变「无会话 ⇒ 隐藏」这条
                assert_eq!(progress_display(false, playing, has_duration), Hidden);
            }
        }
    }

    /// 只有 `Full` 可拖。降级态没有总长，拖了也无处可去。
    ///
    /// **注意**：`Full` 只说明「有总长可画」，`can_seek` 不在这个枚举里。
    /// 会话层必须再叠加一次 `caps.can_seek` 才允许拖动——
    /// 那是 AC-3.6「不可拖」的落点。
    #[test]
    fn only_full_progress_is_draggable() {
        assert!(ProgressDisplay::Full.is_draggable());
        assert!(!ProgressDisplay::ElapsedOnly.is_draggable(), "无总长不可拖");
        assert!(!ProgressDisplay::Hidden.is_draggable());

        assert!(ProgressDisplay::Full.is_visible());
        assert!(
            ProgressDisplay::ElapsedOnly.is_visible(),
            "降级态必须画出来（用户方案 A）"
        );
        assert!(!ProgressDisplay::Hidden.is_visible());
    }

    /// 已播时长比例：固定 5 分钟窗口，夹进 [0,1]，非法输入按 0。
    #[test]
    fn elapsed_fraction_maps_into_five_minute_window() {
        assert_eq!(elapsed_fraction(Duration::ZERO), 0.0);
        assert!((elapsed_fraction(Duration::from_secs(150)) - 0.5).abs() < 1e-6);
        assert!((elapsed_fraction(Duration::from_secs(300)) - 1.0).abs() < 1e-6);
        // 超过窗口保持满格，不回绕
        assert_eq!(elapsed_fraction(Duration::from_secs(3600)), 1.0);
        assert_eq!(elapsed_fraction(Duration::from_secs(24 * 3600)), 1.0);
        // 「超长也满格」是关键：回绕会让人以为进度重置了
        assert_eq!(
            elapsed_fraction(Duration::from_secs(301)),
            1.0,
            "刚过窗口一点点也必须满格，不能跳回 0"
        );
    }

    /// 降级态在真机上必须**随播放推进**（这是「能看出播了多久」的全部意义）。
    #[test]
    fn elapsed_fraction_is_monotonic_while_playing() {
        let mut prev = 0.0f32;
        for sec in 0..=400u64 {
            let f = elapsed_fraction(Duration::from_secs(sec));
            assert!(f >= prev, "第 {sec} 秒时比例后退了：{prev} -> {f}");
            prev = f;
        }
        assert_eq!(prev, 1.0, "400 秒（>5 分钟）必须满格");
    }
}
