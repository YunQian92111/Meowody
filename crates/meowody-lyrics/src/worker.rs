// SPDX-License-Identifier: GPL-3.0-only
//! 歌词工作线程：tokio runtime + 有界通道（§8.2 的 lyrics-rt）。
//!
//! # 为什么必须独立线程（AC-5.8）
//!
//! 需求：「歌词搜索期间 UI 线程不阻塞：搜索进行中拖动进度条仍跟手（消息泵延迟 <16ms）」。
//! HTTP 检索最坏要等 3 秒超时 —— 放在主线程上就是 3 秒卡死。
//!
//! # 结构
//!
//! ```text
//! 主线程                           lyrics-rt（2 worker）
//!   request(track) ──有界通道──►   检索（reqwest，3s 超时）
//!                                  → 解析（纯函数）
//!   latest() ◄──有界通道(4)────     → 繁简转换（后台）
//! ```
//!
//! **主线程永不等待**：`latest()` 只做 `try_recv`，`request()` 只做 `try_send`
//! （通道满了就丢弃旧请求 —— 用户切歌比检索快时，旧歌的歌词已经没意义）。
//!
//! # 去重
//!
//! 同一首歌（标题+艺术家+AUMID+**songId** 不变）不重复检索。用一个 `last_key` 记住上次请求。
//!
//! 带上 songId 是必须的：同名不同版本（原版/Live/伴奏）标题与艺术家可以完全相同，
//! 只有网易云自己的主键能区分——少了它会出现「切歌了但歌词没变」。
//!
//! # 重入保护
//!
//! 一次只跑一个检索。检索中再来的请求进 `pending`（只保留最新的一个），
//! 当前检索结束后立刻处理 —— 这是 AF-Media-Bar 的重入保护思路。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

use crate::LyricsBundle;
use crate::convert::{ChineseConversion, SharedConverter, shared};
use crate::line_filter::LineFilterOptions;
use crate::sources::{AppKind, LyricSource, LyricsQuery, fetch_lyrics_with_options};

/// 唤醒信号的通道深度。
///
/// **信号通道只传 `()`，真正的数据放在 [`LatestSlot`] 里。**
/// 这样「只保留最新一帧」的语义是精确的：新值直接覆盖旧值，
/// 不需要「通道满了先弹出旧的」这种在 `crossbeam` 上做不到的操作
/// （`Sender` 没有 `try_recv`）。
const SIGNAL_DEPTH: usize = 1;

/// 「只保留最新值」的槽位。
///
/// 需求 §8.2 说「线程间只用 crossbeam-channel（有界）——不用 `Arc<Mutex<>>` 做
/// **跨线程状态同步**」；这里的用途是**单值信箱**（latest-value slot），
/// 不是状态同步：写方只覆盖，读方只取走，临界区里没有分配也没有 IO，
/// 不会与 20 Hz 的渲染节拍竞争。用它换掉了「通道满时无法丢弃最旧值」的问题。
struct LatestSlot<T> {
    inner: Mutex<Option<T>>,
}

impl<T> LatestSlot<T> {
    fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    /// 覆盖为新值。
    fn put(&self, v: T) {
        if let Ok(mut g) = self.inner.lock() {
            *g = Some(v);
        }
    }

    /// 取走当前值（`None` = 没有新值）。
    fn take(&self) -> Option<T> {
        self.inner.lock().ok().and_then(|mut g| g.take())
    }
}

/// 一次检索请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsRequest {
    /// 标题。
    pub title: String,
    /// 艺术家。
    pub artist: String,
    /// 来源 AUMID（用于判断该不该检索、以及查哪个源）。
    pub aumid: String,
    /// 时长毫秒（0 = 未知）。
    pub duration_ms: u64,
    /// 是否启用歌词（设置项）。
    pub enabled: bool,
    /// 完全离线模式（AC-NF7.4：开启后连歌词也不检索）。
    pub offline: bool,
    /// 繁简转换方向。
    pub conversion: ChineseConversion,
    /// 批次 1：署名过滤总开关。
    pub filter_credits: bool,
    /// 批次 1：占位文本过滤开关。
    pub filter_placeholders: bool,
    /// 网易云曲目 ID（来自 `cloudmusic.elog` 的 `songId`）。
    ///
    /// **有它就不用标题模糊匹配**：见 [`LyricsQuery::netease_song_id`] 的说明。
    pub netease_song_id: Option<String>,
}

/// 歌词检索去重键（含影响解析结果的设置，规则变了必须重新取词）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LyricsRequestKey {
    title: String,
    artist: String,
    aumid: String,
    netease_song_id: Option<String>,
    conversion: ChineseConversion,
    filter_credits: bool,
    filter_placeholders: bool,
}

impl LyricsRequest {
    /// 不该检索的原因（`None` = 应该检索）。
    ///
    /// AC-5.2：非网易云/QQ 源不检索；AC-NF7.4：离线模式不检索；设置里关掉也不检索。
    pub fn skip_reason(&self) -> Option<&'static str> {
        if !self.enabled {
            return Some("歌词已关闭");
        }
        if self.offline {
            return Some("完全离线模式");
        }
        if self.title.trim().is_empty() {
            return Some("没有标题");
        }
        // v0.4 §3.8.6（用户 m03335「按应用类型重写：音乐类查、视频类不查」）。
        //
        // 原来是「不是网易云/QQ 源就跳过」。那样抖音/B站会被算进「其它源」
        // 而不是「刻意不查」，日志里分不清是设计还是识别漏了。
        //
        // 现在按应用类型分三档（`AppKind`）：
        // - 音乐类（网易云/QQ/Apple Music/酷狗）⇒ 查；
        // - 视频类（抖音/B站）⇒ 不查（它们的标题是视频标题，检索只会打到无关的歌）；
        // - 其它 / 未知 ⇒ 不查（保守）。
        //
        // 注意这里**不再要求 `from_aumid` 认得出来**：Apple Music / 酷狗的
        // 歌词源还没接（在 v0.4.x），但它们属于「音乐类」，
        // 该走的检索路径将来会接上；现在让它们走出「未知源」这一档，
        // 日志里能看出「这是音乐类但源还没实现」。
        match LyricSource::lookup_policy(&self.aumid) {
            AppKind::Video => return Some("视频类应用不查歌词"),
            AppKind::Unknown => return Some("未知应用类型，不查歌词"),
            AppKind::Music => {}
        }
        None
    }

    /// 用于去重的键。
    ///
    /// **必须带 `netease_song_id`**：同名不同版本（原版 / Live / 伴奏）的
    /// 标题与艺术家可能完全相同，只有 songId 能区分。少了它就会出现
    /// 「切了歌但歌词还是上一版」这类看起来像缓存没刷新的问题。
    ///
    /// **也必须带解析/显示设置**（繁简方向、署名/占位过滤开关）：
    /// 规则改动后主线程会清空结果并重新请求；若 key 不含设置，worker 会
    /// 命中 `ReuseCached` 把旧规则的歌词原样发回，规则切换等于失效。
    fn key(&self) -> LyricsRequestKey {
        LyricsRequestKey {
            title: self.title.to_lowercase(),
            artist: self.artist.to_lowercase(),
            aumid: self.aumid.to_lowercase(),
            netease_song_id: self.netease_song_id.clone(),
            conversion: self.conversion,
            filter_credits: self.filter_credits,
            filter_placeholders: self.filter_placeholders,
        }
    }

    /// 行过滤选项（含当前歌手名，用于防误删）。
    fn filter_options(&self) -> LineFilterOptions {
        LineFilterOptions::new(self.filter_credits, self.filter_placeholders, &self.artist).with_title(&self.title)
    }

    /// 转成检索 query。
    fn to_query(&self) -> LyricsQuery {
        LyricsQuery {
            title: self.title.clone(),
            artist: self.artist.clone(),
            netease_song_id: self.netease_song_id.clone(),
        }
    }

    /// 这次请求对应的曲目身份（结果回传时一起带上）。
    pub fn identity(&self) -> crate::TrackIdentity {
        crate::TrackIdentity::new(self.netease_song_id.clone(), &self.title, &self.artist)
    }
}

/// 对外句柄（主线程侧）。
pub struct WorkerHandle {
    /// 待处理的请求（最新覆盖旧的）。
    request: Arc<LatestSlot<LyricsRequest>>,
    /// 唤醒工作线程的信号。
    signal: Sender<()>,
    /// 最新结果（主线程取走后清空）。
    result: Arc<LatestSlot<LyricsBundle>>,
    /// 已完成的检索次数（诊断）。
    completed: Arc<AtomicU64>,
    /// 是否正在检索（诊断）。
    busy: Arc<AtomicBool>,
    /// 是否活着。
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    /// 当前的繁简转换方向（主线程可改，工作线程读）。
    converter: SharedConverter,
}

impl std::fmt::Debug for WorkerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerHandle")
            .field("completed", &self.completed.load(Ordering::Relaxed))
            .field("busy", &self.busy.load(Ordering::Relaxed))
            .field("alive", &self.alive.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// 歌词线程。
pub struct LyricsWorker {
    handle: Option<WorkerHandle>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LyricsWorker {
    /// 起一个歌词工作线程。
    ///
    /// 起不来时返回 `Err`，调用方（`Session`）只记 warn，界面退化为「无歌词」。
    pub fn spawn(conversion: ChineseConversion) -> Result<Self, String> {
        let (signal_tx, signal_rx) = crossbeam_channel::bounded::<()>(SIGNAL_DEPTH);
        let request = Arc::new(LatestSlot::new());
        let result = Arc::new(LatestSlot::new());

        let completed = Arc::new(AtomicU64::new(0));
        let busy = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(AtomicBool::new(false));
        let converter = shared(conversion);

        let thread = {
            let completed = completed.clone();
            let busy = busy.clone();
            let alive = alive.clone();
            let shutdown = shutdown.clone();
            let converter = converter.clone();
            let request = request.clone();
            let result_slot = result.clone();
            std::thread::Builder::new()
                .name("meowody-lyrics-rt".into())
                .spawn(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_loop(signal_rx, request, result_slot, completed, busy, shutdown, converter);
                    }));
                    if outcome.is_err() {
                        tracing::warn!("歌词线程异常退出（其余功能不受影响）");
                    }
                    alive.store(false, Ordering::Relaxed);
                })
                .map_err(|e| format!("歌词线程启动失败：{e}"))?
        };

        Ok(Self {
            handle: Some(WorkerHandle {
                request,
                signal: signal_tx,
                result,
                completed,
                busy,
                alive,
                shutdown,
                converter,
            }),
            thread: Some(thread),
        })
    }

    /// 取句柄。
    pub fn handle(&self) -> Option<&WorkerHandle> {
        self.handle.as_ref()
    }

    /// 关闭：置停止标志后**不等**线程退出——join 交给看门狗线程（M-03）。
    ///
    /// 原先这里无条件 `join()`。一次 `do_fetch` 串行问 v1 + 老端点 + media +
    /// search（各 3 秒超时），弱网下退出可卡 ≤15 秒——退出假死。
    /// 与 `SessionWorker::shutdown` 同款：主线程立即返回，线程在当前
    /// `do_fetch` 结束后的下一轮循环检查里自行退出；进程先退时由 OS 回收。
    pub fn shutdown(&mut self) {
        if let Some(h) = &self.handle {
            h.shutdown.store(true, Ordering::Relaxed);
        }
        join_in_watchdog(self.thread.take());
        self.handle = None;
    }
}

impl Drop for LyricsWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 把线程的 join 交给看门狗线程，**调用方立即返回**（M-03）。
///
/// 单独抽出来是为了能单测「不阻塞调用方 + 看门狗确实收尾」这两条。
fn join_in_watchdog(thread: Option<std::thread::JoinHandle<()>>) {
    if let Some(t) = thread {
        std::thread::spawn(move || {
            let _ = t.join();
        });
    }
}

impl WorkerHandle {
    /// 提交一次检索需求。**非阻塞**。
    ///
    /// 通道深度只有 1：满了说明上一个请求还没被消费 —— 那是更旧的一首，
    /// 直接丢弃并塞新的（用户已经切歌了）。
    pub fn request(&self, req: LyricsRequest) {
        // 覆盖语义：新的永远赢（用户已经切歌了，旧歌的歌词没意义）。
        self.request.put(req);
        // 信号通道深度 1：已经有未处理的信号时 `try_send` 失败是**正常**的
        // （工作线程醒来后会从槽位里取最新值）。
        let _ = self.signal.try_send(());
    }

    /// 取最新结果（非阻塞）。
    pub fn latest(&self) -> Option<LyricsBundle> {
        self.result.take()
    }

    /// 改繁简转换方向（下一轮检索生效；已有的 bundle 需要重新请求）。
    pub fn set_conversion(&self, dir: ChineseConversion) {
        // `ChineseConverter::set_direction` 要 &mut，而这里是共享 Arc。
        // 用内部可变性：直接换一个新的转换器是更简单的做法 —— 但那样主线程持有的
        // 句柄就指向旧的了。这里用一个原子的「待应用方向」更稳妥。
        self.converter.replace_direction(dir);
    }

    /// 当前方向。
    pub fn conversion(&self) -> ChineseConversion {
        self.converter.direction()
    }

    /// 是否正在检索。
    #[cfg(test)]
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    /// 已完成次数。
    #[cfg(test)]
    pub fn completed(&self) -> u64 {
        self.completed.load(Ordering::Relaxed)
    }

    /// 线程是否活着。
    #[cfg(test)]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// 诊断字符串（AC-NF5.1 的「歌词命中状态」）。
    #[cfg(test)]
    pub fn summary(&self) -> String {
        format!(
            "歌词线程={} 检索中={} 已完成={} 转换={:?}",
            if self.is_alive() { "运行中" } else { "已停止" },
            if self.is_busy() { "是" } else { "否" },
            self.completed(),
            self.conversion()
        )
    }
}

/// 工作线程主循环。
fn run_loop(
    signal_rx: Receiver<()>,
    request: Arc<LatestSlot<LyricsRequest>>,
    result: Arc<LatestSlot<LyricsBundle>>,
    completed: Arc<AtomicU64>,
    busy: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    converter: SharedConverter,
) {
    // 建一个 2 worker 的 tokio runtime（§8.2 指定）。
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("meowody-lyrics-io")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::warn!("歌词 runtime 创建失败：{e}");
            return;
        }
    };
    let _guard = rt.enter();

    let mut last_key: Option<LyricsRequestKey> = None;
    let mut last_bundle = LyricsBundle::default();

    while !shutdown.load(Ordering::Relaxed) {
        // 等唤醒信号；超时只是用来周期性检查 shutdown 标志（不忙等）
        match signal_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(()) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
        // 信号可能有多个（一次切歌发一次），但槽位只保留最新值 —— 这里直接取。
        let Some(req) = request.take() else { continue };

        let key = req.key();
        match fetch_decision(&req, last_key.as_ref(), last_bundle.has_lyrics()) {
            FetchDecision::Skip(reason) => {
                tracing::debug!(reason, "跳过歌词检索");
                last_key = Some(key);
                last_bundle = LyricsBundle::default();
                result.put(last_bundle.clone());
                continue;
            }
            // 同一首歌不重复检索，但仍然把缓存的结果发一次（保证 UI 有内容）
            FetchDecision::ReuseCached => {
                result.put(last_bundle.clone());
                continue;
            }
            FetchDecision::Fetch => {}
        }

        busy.store(true, Ordering::Relaxed);
        let bundle = do_fetch(&req, &converter);
        busy.store(false, Ordering::Relaxed);

        completed.fetch_add(1, Ordering::Relaxed);
        last_key = Some(key);
        last_bundle = bundle.clone();
        // 覆盖语义：主线程下次 `latest()` 一定拿到**最新**的一份。
        result.put(bundle);
    }
    tracing::debug!("歌词线程退出");
}

/// 收到一次请求后该做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchDecision {
    /// 按 [`LyricsRequest::skip_reason`] 跳过检索，回一份空结果。
    Skip(&'static str),
    /// 同一首歌、且上次确实拿到了词 —— 直接复用，不联网。
    ReuseCached,
    /// 真的去检索。
    Fetch,
}

/// 判定顺序是**先跳过、再去重**。
///
/// 反过来的话有一个真机抓到的死角：用户关掉「显示歌词」时，
/// `Session::apply_config` 会清掉主线程的 key 与 bundle，主线程于是重新发一次
/// 请求（`enabled=false`）。此时 worker 里 `last_key` 还是同一首歌、
/// `last_bundle` 还有词，去重分支会命中并把**旧歌词**又发回去 ——
/// `skip_reason()` 永远没机会执行，主线程拿到的仍是「有结果=true」。
/// 界面因为 `should_draw_lyrics` 挡着看不出问题，但 `diagnostics_text()` 会说谎，
/// 而诊断正是排查时唯一能信的东西。
fn fetch_decision(req: &LyricsRequest, last_key: Option<&LyricsRequestKey>, last_had_lyrics: bool) -> FetchDecision {
    if let Some(reason) = req.skip_reason() {
        return FetchDecision::Skip(reason);
    }
    if last_had_lyrics && last_key == Some(&req.key()) {
        return FetchDecision::ReuseCached;
    }
    FetchDecision::Fetch
}

/// 搜索命中后决定歌词包的时长（毫秒）。
///
/// - 请求自带 `netease_song_id` 且本轮已查到非零时长：直接用 `request_duration_ms`，
///   不再为候选 id 重复发请求；
/// - 请求 id 详情查询失败（时长为 0）而搜索命中了另一个候选：按候选 id 补查一次，
///   避免回退标题搜索成功却没有总长；
/// - 标题+歌手搜索（请求没有 `netease_song_id`）且命中网易云候选带 id：
///   用候选 id 调 `fetch_duration_ms` 补总时长（例如《江南》267946ms）；
/// - 非网易云 / 没有候选 id / 查不到：保持 `request_duration_ms`（搜索路径为 0）。
///
/// 抽成纯函数是为了能离线验证「命中候选 id → 时长」的决策；网络查询本身仍只走
/// 既有的 [`crate::sources::fetch_duration_ms`]，不新增依赖。
fn resolve_search_duration_ms(
    request_song_id: Option<&str>,
    source: LyricSource,
    matched_song_id: Option<&str>,
    request_duration_ms: u64,
    fetch_duration: impl FnOnce(&str) -> Option<u64>,
) -> u64 {
    let request_song_id = request_song_id.map(str::trim).filter(|id| !id.is_empty());
    if request_song_id.is_some() && request_duration_ms > 0 {
        return request_duration_ms;
    }
    if source != LyricSource::Netease {
        return request_duration_ms;
    }
    let Some(matched_song_id) = matched_song_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return request_duration_ms;
    };
    if request_song_id == Some(matched_song_id) {
        // 请求 id 的详情已经查过且失败，不要再对同一个 id 重复查询。
        return request_duration_ms;
    }
    fetch_duration(matched_song_id).unwrap_or(request_duration_ms)
}

/// 真正做一次检索 + 转换。
fn do_fetch(req: &LyricsRequest, converter: &SharedConverter) -> LyricsBundle {
    let Some(source) = LyricSource::from_aumid(&req.aumid) else {
        // P2-25：`skip_reason()` 把 Apple Music / 酷狗 / 酷我归为「音乐类」放行，
        // 但这里没有对应检索源实现。原先静默返回默认 bundle（no_lyrics_confirmed=false）
        // 会让主线程一直按失败重试；现在明确记一条日志并把结果定性为「源未实现」，
        // 避免无效重试。
        tracing::info!(aumid = %req.aumid, "音乐类应用的歌词源尚未实现，跳过检索");
        return LyricsBundle {
            identity: req.identity(),
            no_lyrics_confirmed: true,
            ..Default::default()
        };
    };
    let query = req.to_query();
    let request_song_id = req
        .netease_song_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());

    // **时长与歌词各走各的**：有些曲目能查到时长但没有歌词
    // （实测 `id=2738493186`：`detail` 返回 `duration=220000`，
    // 而 `lyric` 的 `code=200` 但 LRC 为空）。两者混在一个 `Result` 里
    // 会让「有总长、没歌词」这种合法组合整个丢掉，进度条就退化成降级态。
    let duration_ms = request_song_id.and_then(crate::sources::fetch_duration_ms).unwrap_or(0);

    let filter_options = req.filter_options();
    match fetch_lyrics_with_options(source, &query, &filter_options) {
        Ok(f) => {
            tracing::debug!(
                source = source.display_name(),
                matched = %f.matched_title,
                score = f.score,
                lines = f.lyrics.lines.len(),
                "歌词命中"
            );
            // 标题+歌手搜索没有请求级 songId：命中候选自带网易云 id 时，
            // 命中后顺手再查一次曲目详情把总时长补上。有请求级 songId 的路径
            // 保持现状（上面已按它查过，这里不再重复查）。
            let duration_ms = resolve_search_duration_ms(
                request_song_id,
                source,
                f.netease_song_id.as_deref(),
                duration_ms,
                crate::sources::fetch_duration_ms,
            );
            // 繁简转换：只转主行与译文（音译是拉丁字母，不需要）
            let mut bundle = LyricsBundle {
                lyrics: f.lyrics,
                translations: f.translations,
                romanizations: f.romanizations,
                source: Some(source),
                matched_title: f.matched_title,
                score: f.score,
                duration_ms,
                identity: req.identity(),
                // 走到这里说明真拿到了歌词，当然不算「确认无歌词」。
                no_lyrics_confirmed: false,
                line_decisions: f.line_decisions,
            };
            if converter.direction().is_active() {
                for line in &mut bundle.lyrics.lines {
                    line.text = converter.convert(&line.text);
                }
                for t in bundle.translations.iter_mut().flatten() {
                    *t = converter.convert(t);
                }
            }
            bundle
        }
        Err(e) => {
            // AC-5.7：静默降级。debug 级，不刷红字。
            tracing::debug!(source = source.display_name(), error = %e, "歌词检索无结果（静默降级）");
            // 保留 source 信息便于诊断「哪个源失败」，但不带歌词
            LyricsBundle {
                // 歌词没有，但时长仍然有效（见上面 `duration_ms` 的说明）。
                duration_ms,
                source: Some(source),
                identity: req.identity(),
                // 过滤后没有可显示行也可能是占位/署名载荷；只有 NoLyrics 才定性。
                // **只有源站明确表态「这首没有歌词」才算定性**。
                // 其余错误（网络、结构、匹配失败）都仍可能过一会儿成功，
                // 主线程必须继续按间隔重试 —— 见 `SourceError::NoLyrics`。
                no_lyrics_confirmed: matches!(e, crate::sources::SourceError::NoLyrics),
                line_decisions: Vec::new(),
                ..Default::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M-03 回归：shutdown 的 join 必须交给看门狗——调用方立即返回，
    /// 线程最终仍被收尾。原先无条件 `join()`，弱网下退出可卡 ≤15 秒。
    #[test]
    fn shutdown_join_does_not_block_caller() {
        // 模拟一个 800 ms 后才退出的线程（对应弱网下还在 do_fetch）。
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            let _ = done_tx.send(());
        });
        let start = std::time::Instant::now();
        join_in_watchdog(Some(handle));
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(300),
            "join 不能阻塞调用方（实测 {elapsed:?}）"
        );
        // 看门狗必须真正收尾线程（join 完成后 channel 收到信号）。
        assert!(
            done_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "看门狗必须 join 到线程结束"
        );
    }

    /// `None`（线程已取走）时不得起看门狗、也不得 panic。
    #[test]
    fn join_in_watchdog_tolerates_none() {
        join_in_watchdog(None);
    }

    fn req(aumid: &str) -> LyricsRequest {
        LyricsRequest {
            title: "晴天".into(),
            artist: "周杰伦".into(),
            aumid: aumid.into(),
            duration_ms: 269_000,
            enabled: true,
            offline: false,
            conversion: ChineseConversion::None,
            filter_credits: true,
            filter_placeholders: true,
            netease_song_id: None,
        }
    }

    /// P2-25：`AppKind::Music` 但检索源未实现（Apple Music / 酷狗 / 酷我）时，
    /// 必须定性为 `no_lyrics_confirmed=true`，避免主线程无限重试。
    #[test]
    fn unsupported_music_source_is_confirmed_no_lyrics() {
        let converter = crate::convert::shared(ChineseConversion::None);
        for aumid in ["com.apple.Music", "Kugou.exe", "Kuwo.exe"] {
            let r = req(aumid);
            assert!(r.skip_reason().is_none(), "{aumid} 应归为音乐类放行");
            assert!(crate::sources::LyricSource::from_aumid(aumid).is_none());
            let b = do_fetch(&r, &converter);
            assert!(!b.has_lyrics(), "{aumid} 不该有歌词");
            assert!(b.no_lyrics_confirmed, "{aumid} 必须定性，避免主线程持续重试");
            assert_eq!(b.identity, r.identity());
        }
    }

    // ---- 跳过判定（AC-5.2 / AC-NF7.4）----

    #[test]
    fn netease_and_qq_are_eligible() {
        assert!(req("cloudmusic.exe").skip_reason().is_none());
        assert!(req("QQMusic.exe").skip_reason().is_none());
    }

    /// **AC-5.2 / v0.4 §3.8.6**：非音乐类应用不检索。
    ///
    /// 措辞从「不是网易云/QQ 源」改成「未知应用类型，不查歌词」——
    /// 用户 m03335 要求「按应用类型重写」，所以判据从「认不认得这个源」
    /// 变成「这是不是音乐类应用」。日志里要能看出差别。
    #[test]
    fn unknown_apps_are_skipped() {
        for a in ["Spotify.exe", "chrome.exe", "vlc.exe", ""] {
            assert_eq!(req(a).skip_reason(), Some("未知应用类型，不查歌词"), "aumid={a}");
        }
    }

    /// **视频类应用不查歌词**（用户 m03335「视频类不查」）。
    ///
    /// 抖音 / B站播放的内容大多数没有歌词，而且它们 SMTC 里的标题是
    /// 「视频标题」而不是歌曲名 —— 拿它检索只会打到一堆无关的歌。
    #[test]
    fn video_apps_are_skipped() {
        for a in [
            "com.ss.android.ugc.aweme",
            "Douyin.exe",
            "bilibili.exe",
            "com.bilibili.pc",
        ] {
            assert_eq!(
                req(a).skip_reason(),
                Some("视频类应用不查歌词"),
                "aumid={a} 应被判成视频类"
            );
        }
    }

    /// 音乐类的新成员（Apple Music / 酷狗 / 酷我）**不跳过**。
    ///
    /// 它们的歌词源还没接（在 v0.4.x），但「该查」这个判断必须现在就对：
    /// 若判成 Unknown，将来接上源之后还要再改一次 skip_reason。
    #[test]
    fn more_music_apps_are_eligible() {
        for a in ["AppleMusic.exe", "com.apple.Music", "Kugou.exe", "Kuwo.exe"] {
            assert!(req(a).skip_reason().is_none(), "aumid={a} 是音乐类，不该被跳过");
        }
    }

    /// **AC-NF7.4**：完全离线模式下连歌词也不检索。
    #[test]
    fn offline_mode_skips_everything() {
        let mut r = req("cloudmusic.exe");
        r.offline = true;
        assert_eq!(r.skip_reason(), Some("完全离线模式"));
    }

    #[test]
    fn disabled_skips() {
        let mut r = req("cloudmusic.exe");
        r.enabled = false;
        assert_eq!(r.skip_reason(), Some("歌词已关闭"));
    }

    #[test]
    fn empty_title_skips() {
        let mut r = req("cloudmusic.exe");
        r.title = "   ".into();
        assert_eq!(r.skip_reason(), Some("没有标题"));
    }

    /// 离线模式的优先级高于「不是歌词源」（诊断更准确）。
    #[test]
    fn offline_takes_precedence() {
        let mut r = req("Spotify.exe");
        r.offline = true;
        assert_eq!(r.skip_reason(), Some("完全离线模式"));
    }

    // ---- 判定顺序（真机缺陷：关掉歌词后诊断仍报「有结果=true」）----

    /// 关掉歌词时必须判 Skip，**不能**因为「同一首歌、上次有词」而走复用。
    ///
    /// 这是 `poll_lyrics` 清空 bundle 后重新发请求那一刻的真实状态：
    /// `last_key` 还是同一首、`last_bundle.has_lyrics()` 还是真、`enabled` 已是假。
    #[test]
    fn disabled_wins_over_reuse_cached() {
        let mut r = req("cloudmusic.exe");
        let key = r.key();
        r.enabled = false;
        assert_eq!(fetch_decision(&r, Some(&key), true), FetchDecision::Skip("歌词已关闭"));
    }

    /// 离线模式同理：不许复用上一首的词（AC-NF7.4 是「不再联网」，
    /// 但把旧词留在界面上同样错）。
    #[test]
    fn offline_wins_over_reuse_cached() {
        let mut r = req("cloudmusic.exe");
        let key = r.key();
        r.offline = true;
        assert_eq!(
            fetch_decision(&r, Some(&key), true),
            FetchDecision::Skip("完全离线模式")
        );
    }

    /// 开关都开、同一首歌、上次有词 ⇒ 复用（不重复联网）。
    #[test]
    fn same_track_with_lyrics_is_reused() {
        let r = req("cloudmusic.exe");
        let key = r.key();
        assert_eq!(fetch_decision(&r, Some(&key), true), FetchDecision::ReuseCached);
    }

    /// 上次没拿到词 ⇒ 必须重试，不能复用空结果。
    #[test]
    fn empty_previous_result_is_not_reused() {
        let r = req("cloudmusic.exe");
        let key = r.key();
        assert_eq!(fetch_decision(&r, Some(&key), false), FetchDecision::Fetch);
    }

    /// 换了歌 ⇒ 必须重新检索。
    #[test]
    fn different_track_is_fetched() {
        let mut old = req("cloudmusic.exe");
        let other_key = old.key();
        old.title = "七里香".into();
        assert_eq!(fetch_decision(&old, Some(&other_key), true), FetchDecision::Fetch);
    }

    // ---- 去重键 ----

    #[test]
    fn key_is_case_insensitive() {
        let a = req("CloudMusic.exe");
        let b = req("cloudmusic.exe");
        assert_eq!(a.key(), b.key());
    }

    #[test]
    fn key_differs_by_title() {
        let a = req("cloudmusic.exe");
        let mut b = a.clone();
        b.title = "七里香".into();
        assert_ne!(a.key(), b.key());
    }

    /// 批次 1 第 18 项：文本规则改动后，去重键必须变化，不能命中旧缓存。
    #[test]
    fn key_changes_when_text_rules_change() {
        let a = req("cloudmusic.exe");
        let mut b = a.clone();
        b.filter_credits = false;
        assert_ne!(a.key(), b.key(), "关掉署名过滤后必须重新取词/解析");
        let mut c = a.clone();
        c.filter_placeholders = false;
        assert_ne!(a.key(), c.key(), "关掉占位过滤后必须重新取词/解析");
        let mut d = a.clone();
        d.conversion = ChineseConversion::Traditional;
        assert_ne!(a.key(), d.key(), "繁简方向改变后必须重新转换/取词");
    }

    // ---- 线程生命周期 ----

    /// **AC-5.8 的核心**：`request()` 与 `latest()` 都必须非阻塞。
    #[test]
    fn handle_operations_are_non_blocking() {
        let Ok(mut w) = LyricsWorker::spawn(ChineseConversion::None) else {
            eprintln!("跳过：线程起不来");
            return;
        };
        let h = w.handle().expect("handle");
        // 连发 100 次（远超通道深度 1）必须立刻返回
        let t0 = std::time::Instant::now();
        for i in 0..100 {
            let mut r = req("cloudmusic.exe");
            r.title = format!("歌{i}");
            h.request(r);
        }
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "request 必须非阻塞，实际 {:?}",
            t0.elapsed()
        );

        let t1 = std::time::Instant::now();
        for _ in 0..100 {
            let _ = h.latest();
        }
        assert!(t1.elapsed() < Duration::from_millis(500), "latest 必须非阻塞");
        assert!(h.is_alive());
        let alive_flag = Arc::clone(&w.handle().expect("handle").alive);
        w.shutdown();
        // M-03：shutdown 立即返回（join 交给看门狗），线程在 ≤200ms 的
        // recv 超时后自行退出。这里轮询等它停止，但不阻塞调用线程。
        let stop_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while alive_flag.load(Ordering::Relaxed) && std::time::Instant::now() < stop_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive_flag.load(Ordering::Relaxed), "shutdown 后线程应停止");
    }

    /// 非法来源的请求也要能正常走完（不 panic、不阻塞）。
    #[test]
    fn ineligible_request_completes() {
        let Ok(mut w) = LyricsWorker::spawn(ChineseConversion::None) else {
            return;
        };
        let h = w.handle().expect("handle");
        h.request(req("Spotify.exe"));
        // 等一小会儿让线程处理
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut got = None;
        while std::time::Instant::now() < deadline {
            if let Some(b) = h.latest() {
                got = Some(b);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let b = got.expect("应收到一个（空的）结果");
        assert!(!b.has_lyrics(), "非歌词源不该有歌词");
        w.shutdown();
    }

    #[test]
    fn summary_mentions_state() {
        let Ok(mut w) = LyricsWorker::spawn(ChineseConversion::Traditional) else {
            return;
        };
        let h = w.handle().expect("handle");
        let s = h.summary();
        assert!(s.contains("歌词线程"), "{s}");
        assert!(s.contains("Traditional"), "{s}");
        w.shutdown();
    }

    // ---- 转换方向 ----

    #[test]
    fn conversion_direction_roundtrip() {
        let Ok(mut w) = LyricsWorker::spawn(ChineseConversion::None) else {
            return;
        };
        let h = w.handle().expect("handle");
        assert_eq!(h.conversion(), ChineseConversion::None);
        h.set_conversion(ChineseConversion::Traditional);
        assert_eq!(h.conversion(), ChineseConversion::Traditional);
        h.set_conversion(ChineseConversion::Simplified);
        assert_eq!(h.conversion(), ChineseConversion::Simplified);
        w.shutdown();
    }

    // ---- 搜索命中后补总时长 ----

    /// 搜索命中《江南》（候选 id 108914）时，用候选 id 查到的 267946ms
    /// 写入 bundle 的 `duration_ms`。
    #[test]
    fn search_hit_duration_comes_from_matched_netease_song_id() {
        let got = resolve_search_duration_ms(None, LyricSource::Netease, Some("108914"), 0, |id| {
            assert_eq!(id, "108914", "必须用命中候选的网易云 id 查时长");
            Some(267_946)
        });
        assert_eq!(got, 267_946, "江南搜索命中应带 267946ms");
    }

    /// 请求自带 `netease_song_id` 的路径保持现状：只用已按请求 id 查到的时长，
    /// 不再为候选 id 多发一次请求。
    #[test]
    fn request_song_id_path_keeps_existing_duration_lookup() {
        let got = resolve_search_duration_ms(
            Some("1351520305"),
            LyricSource::Netease,
            Some("108914"),
            236_662,
            |_| panic!("已有请求级 netease_song_id 时不应再查候选 id"),
        );
        assert_eq!(got, 236_662);
    }

    /// 请求 id 查不到时长、按标题搜索命中另一候选时，应补查候选时长而不是一直为 0。
    #[test]
    fn request_song_id_fallback_to_search_fills_candidate_duration_when_request_duration_missing() {
        let got = resolve_search_duration_ms(Some("1351520305"), LyricSource::Netease, Some("108914"), 0, |id| {
            assert_eq!(id, "108914", "应按回退搜索命中的候选 id 补查");
            Some(267_946)
        });
        assert_eq!(got, 267_946);

        let same_id = resolve_search_duration_ms(Some("108914"), LyricSource::Netease, Some("108914"), 0, |_| {
            panic!("请求 id 与候选相同且详情已失败时不应重复查同一 id")
        });
        assert_eq!(same_id, 0);
    }

    /// 没有候选 id / 候选时长取不到 / 非网易云：安全退化为 0，不 panic。
    #[test]
    fn search_hit_duration_degrades_to_zero_when_unavailable() {
        assert_eq!(
            resolve_search_duration_ms(None, LyricSource::Netease, None, 0, |_| Some(267_946)),
            0,
            "没有候选 id 不该调用查询"
        );
        assert_eq!(
            resolve_search_duration_ms(None, LyricSource::Netease, Some("108914"), 0, |_| None),
            0,
            "详情查不到时保持 0（降级态）"
        );
        assert_eq!(
            resolve_search_duration_ms(None, LyricSource::Qq, Some("108914"), 0, |_| Some(267_946)),
            0,
            "只有网易云 songId 能用于 fetch_duration_ms"
        );
        // 空白字符串等同于没有请求级 songId：仍应走搜索命中候选补时长。
        let got = resolve_search_duration_ms(Some("  "), LyricSource::Netease, Some(" 108914 "), 0, |id| {
            assert_eq!(id, "108914");
            Some(267_946)
        });
        assert_eq!(got, 267_946);
    }
}
