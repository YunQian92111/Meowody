// SPDX-License-Identifier: GPL-3.0-only
// 歌词升级 L2/L3：v2 取词编排、渐进发布（临时结果）、失败退避/尝试上限与有词 LRU 缓存
// 改编自 af-desktop/AF-Desktop commit 4551aff 的 crates/af-lyrics/src/retrieval.rs 与
// apps/af-runtime/src/lyrics/coordinator.rs（经 crate::pipeline 与 crate::af_lyrics 使用，GPL-3.0-only）；
// 旧单源路径与主线程调度门控为 Meowody 原有实现。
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

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};

use crate::LyricsBundle;
use crate::af_lyrics::retrieval::{Decision, Resolution, Retrieval, Ticket, TrackKey};
use crate::af_lyrics::{Content as AfContent, Document as AfDocument, Format as AfFormat};
use crate::convert::{ChineseConversion, SharedConverter, shared};
use crate::document::document_to_parsed;
use crate::line_filter::LineFilterOptions;
use crate::lrc::{Line as LrcLine, Lyrics, Word as LrcWord};
use crate::pipeline::{self, EngineRequest, EngineSettings, ResolvedPayload};
use crate::sources::{AppKind, LyricSource, LyricsQuery, fetch_lyrics_with_options};
use meowody_core::{LyricsLocalMode, LyricsOnlineRule};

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
    /// 专辑名（歌词升级 L2：在线候选打分 0.1 权重；空 = 未知）。
    pub album: String,
    /// 当前是否在播放（暂停后失败不再安排重试冷却，AF `Retrieval::poll` 口径）。
    pub playing: bool,
    /// 启用的在线来源 ID（配置 `[lyrics.sources].enabled`；空 = 默认网易云 + QQ）。
    pub sources_enabled: Vec<String>,
    /// 手动优先级（配置 `[lyrics.sources].priority`）。
    pub source_priority: Vec<String>,
    /// 多源在线规则。
    pub online_rule: LyricsOnlineRule,
    /// 逐字优先。
    pub prefer_word_by_word: bool,
    /// 本地歌词目录（配置 `[lyrics.local].directories`）。
    pub local_dirs: Vec<String>,
    /// 本地歌词库模式。
    pub local_mode: LyricsLocalMode,
    /// 失败重试预算（0 = 默认 10 次）。
    pub retry_budget: u8,
    /// 歌词 v2 管线本地灰度开关（false = 回退旧版单源路径）。
    pub pipeline_v2: bool,
    /// 译文+音译并存。
    pub bilingual_coexist: bool,
}

impl Default for LyricsRequest {
    fn default() -> Self {
        Self {
            title: String::new(),
            artist: String::new(),
            aumid: String::new(),
            duration_ms: 0,
            enabled: true,
            offline: false,
            conversion: ChineseConversion::None,
            filter_credits: true,
            filter_placeholders: true,
            netease_song_id: None,
            album: String::new(),
            playing: true,
            sources_enabled: Vec::new(),
            source_priority: Vec::new(),
            online_rule: LyricsOnlineRule::Default,
            prefer_word_by_word: true,
            local_dirs: Vec::new(),
            local_mode: LyricsLocalMode::FallbackOnly,
            retry_budget: 0,
            pipeline_v2: true,
            bilingual_coexist: true,
        }
    }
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
    album: String,
    sources_enabled: Vec<String>,
    source_priority: Vec<String>,
    online_rule: LyricsOnlineRule,
    prefer_word_by_word: bool,
    local_dirs: Vec<String>,
    local_mode: LyricsLocalMode,
    pipeline_v2: bool,
    bilingual_coexist: bool,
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
        // v0.4 §3.8.6（用户要求「按应用类型重写：音乐类查、视频类不查」）。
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
            album: self.album.to_lowercase(),
            sources_enabled: self.sources_enabled.clone(),
            source_priority: self.source_priority.clone(),
            online_rule: self.online_rule,
            prefer_word_by_word: self.prefer_word_by_word,
            local_dirs: self.local_dirs.clone(),
            local_mode: self.local_mode,
            pipeline_v2: self.pipeline_v2,
            bilingual_coexist: self.bilingual_coexist,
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
            album: self.album.clone(),
            duration_ms: (self.duration_ms > 0).then_some(self.duration_ms),
            playback_source: self.aumid.clone(),
            source_track_id: None,
        }
    }

    /// v2 管线请求。
    fn engine_request(&self) -> EngineRequest {
        EngineRequest {
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration_ms: (self.duration_ms > 0).then_some(self.duration_ms),
            playback_source: self.aumid.clone(),
            netease_song_id: self
                .netease_song_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
        }
    }

    /// v2 管线设置（来自配置）。
    fn engine_settings(&self) -> EngineSettings {
        let enabled = if self.sources_enabled.is_empty() {
            vec!["netease".to_owned(), "qq".to_owned()]
        } else {
            self.sources_enabled.clone()
        };
        EngineSettings {
            enabled_source_ids: enabled,
            priority_source_ids: self.source_priority.clone(),
            online_rule: match self.online_rule {
                LyricsOnlineRule::Default => crate::af_lyrics::arbitration::OnlineRule::Default,
                LyricsOnlineRule::Sequential => crate::af_lyrics::arbitration::OnlineRule::Sequential,
                LyricsOnlineRule::ParallelOrdered => crate::af_lyrics::arbitration::OnlineRule::ParallelOrdered,
                LyricsOnlineRule::ParallelFirstAvailable => {
                    crate::af_lyrics::arbitration::OnlineRule::ParallelFirstAvailable
                }
            },
            prefer_word_by_word: self.prefer_word_by_word,
            local_roots: self.local_dirs.iter().map(std::path::PathBuf::from).collect(),
            local_mode: match self.local_mode {
                LyricsLocalMode::Disabled => crate::af_lyrics::arbitration::LocalMode::Disabled,
                LyricsLocalMode::First => crate::af_lyrics::arbitration::LocalMode::First,
                LyricsLocalMode::FallbackOnly => crate::af_lyrics::arbitration::LocalMode::FallbackOnly,
            },
            retry_budget: self.retry_budget,
        }
    }

    /// 这次请求对应的曲目身份（结果回传时一起带上）。
    pub fn identity(&self) -> crate::TrackIdentity {
        crate::TrackIdentity::new(self.netease_song_id.clone(), &self.title, &self.artist)
    }
}

/// 单个在线源的诊断统计（worker 健康 / 源站延迟，歌词升级 L6）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceStat {
    /// 来源显示名。
    pub source: String,
    pub attempts: u32,
    pub successes: u32,
    pub failures: u32,
    pub last_latency_ms: u64,
    pub last_reachable: bool,
    pub last_error: Option<String>,
}

/// worker 运行状态快照（诊断页用：取词 State / 重试次数 / 冷却剩余 / 源站统计）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerStatus {
    pub state: String,
    pub track_title: String,
    pub retries: u8,
    pub cooldown_ms: u64,
    pub last_source: Option<String>,
    pub pipeline_v2: bool,
    pub sources: Vec<SourceStat>,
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
    /// 诊断状态（取词 State / 重试 / 冷却 / 源站延迟）。
    status: Arc<Mutex<WorkerStatus>>,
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
        let status = Arc::new(Mutex::new(WorkerStatus {
            state: "空闲".into(),
            pipeline_v2: true,
            ..Default::default()
        }));

        let thread = {
            let completed = completed.clone();
            let busy = busy.clone();
            let alive = alive.clone();
            let shutdown = shutdown.clone();
            let converter = converter.clone();
            let request = request.clone();
            let result_slot = result.clone();
            let status = status.clone();
            std::thread::Builder::new()
                .name("meowody-lyrics-rt".into())
                .spawn(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_loop(
                            signal_rx,
                            request,
                            result_slot,
                            completed,
                            busy,
                            shutdown,
                            converter,
                            status,
                        );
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
                status,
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
        self.converter.replace_direction(dir);
    }

    /// 当前方向。
    pub fn conversion(&self) -> ChineseConversion {
        self.converter.direction()
    }

    /// 是否正在检索。
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    /// 已完成次数。
    pub fn completed(&self) -> u64 {
        self.completed.load(Ordering::Relaxed)
    }

    /// 线程是否活着。
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// 运行状态快照（取词 State / 重试次数 / 冷却剩余 / 源站延迟）。
    pub fn status(&self) -> WorkerStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// 诊断字符串（AC-NF5.1 的「歌词命中状态」）。
    pub fn summary(&self) -> String {
        let status = self.status();
        let mut text = format!(
            "歌词线程={} 检索中={} 已完成={} 转换={:?} 取词状态={} 重试={} 冷却剩余={}ms 管线={}",
            if self.is_alive() { "运行中" } else { "已停止" },
            if self.is_busy() { "是" } else { "否" },
            self.completed(),
            self.conversion(),
            if status.state.is_empty() {
                "空闲"
            } else {
                &status.state
            },
            status.retries,
            status.cooldown_ms,
            if status.pipeline_v2 { "v2" } else { "legacy" },
        );
        for stat in &status.sources {
            text.push_str(&format!(
                " | 源{}: 尝试{} 成功{} 失败{} 延迟{}ms 可达={}",
                stat.source, stat.attempts, stat.successes, stat.failures, stat.last_latency_ms, stat.last_reachable
            ));
            if let Some(err) = &stat.last_error {
                text.push_str(&format!(" 最近错误={err}"));
            }
        }
        text
    }
}

// ---------------------------------------------------------------------------
// 工作线程核心：AF `Retrieval` 状态机 + 可取消的并发取词线程 + 渐进发布
// ---------------------------------------------------------------------------

const MAX_CACHE_ENTRIES: usize = 64;
const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
const MAX_RETRY_BUDGET: u8 = 10;

struct InFlight {
    #[allow(dead_code)]
    key: LyricsRequestKey,
    track: Option<TrackKey>,
    #[allow(dead_code)]
    generation: u64,
    ticket: Option<Ticket>,
}

enum FetchOutcome {
    /// v2 管线最终结果（`None` = 暂时失败）。
    V2(Option<ResolvedPayload>),
    /// v2 管线临时结果（先出 LRC / 更快的高分结果）。
    V2Provisional(ResolvedPayload),
    /// 旧版单源管线结果（`pipeline_v2 = false` 灰度回退）。
    Legacy(LyricsBundle),
}

struct FetchDone {
    generation: u64,
    key: LyricsRequestKey,
    request: LyricsRequest,
    outcome: FetchOutcome,
    elapsed_ms: u64,
}

struct WorkerCore {
    converter: SharedConverter,
    result: Arc<LatestSlot<LyricsBundle>>,
    completed: Arc<AtomicU64>,
    busy: Arc<AtomicBool>,
    status: Arc<Mutex<WorkerStatus>>,
    done_tx: Sender<FetchDone>,
    generation: u64,
    current: Option<InFlight>,
    current_track: Option<TrackKey>,
    retrieval: Retrieval,
    cache: VecDeque<(TrackKey, ResolvedPayload)>,
    last_key: Option<LyricsRequestKey>,
    last_bundle: LyricsBundle,
    last_request: Option<LyricsRequest>,
    retry_due: Option<Instant>,
    attempts_since_success: u8,
    started: Instant,
}

impl WorkerCore {
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn set_state(&self, state: &str) {
        if let Ok(mut status) = self.status.lock() {
            status.state = state.to_owned();
        }
    }

    fn set_cooldown(&self, remaining_ms: u64) {
        if let Ok(mut status) = self.status.lock() {
            status.cooldown_ms = remaining_ms;
            status.retries = self.attempts_since_success;
        }
    }

    fn process_request(&mut self, req: LyricsRequest) {
        self.retry_due = None;
        let key = req.key();
        // 歌词升级 L4：完全离线模式下仍可使用本地歌词库（不联网）；没有可用本地目录时才跳过。
        let offline_local_only = req.offline
            && req.pipeline_v2
            && req.local_mode != LyricsLocalMode::Disabled
            && !req.local_dirs.is_empty()
            && !req.title.trim().is_empty();
        if !offline_local_only && let Some(reason) = req.skip_reason() {
            tracing::debug!(reason, "跳过歌词检索");
            self.generation += 1;
            self.current = None;
            self.current_track = None;
            self.retrieval.select(None);
            self.busy.store(false, Ordering::Relaxed);
            self.last_key = Some(key);
            self.last_bundle = LyricsBundle::default();
            self.result.put(self.last_bundle.clone());
            self.set_state("跳过");
            return;
        }
        if let Ok(mut status) = self.status.lock() {
            status.track_title = req.title.clone();
            status.pipeline_v2 = req.pipeline_v2;
        }
        self.last_request = Some(req.clone());

        if !req.pipeline_v2 {
            let decision = fetch_decision(&req, self.last_key.as_ref(), self.last_bundle.has_lyrics());
            match decision {
                FetchDecision::Skip(reason) => {
                    tracing::debug!(reason, "跳过歌词检索");
                    self.generation += 1;
                    self.current = None;
                    self.current_track = None;
                    self.retrieval.select(None);
                    self.busy.store(false, Ordering::Relaxed);
                    self.last_key = Some(key);
                    self.last_bundle = LyricsBundle::default();
                    self.result.put(self.last_bundle.clone());
                    self.set_state("跳过");
                    return;
                }
                FetchDecision::ReuseCached => {
                    self.result.put(self.last_bundle.clone());
                    return;
                }
                FetchDecision::Fetch => {}
            }
            self.spawn_legacy(req, key);
            return;
        }

        // ---- v2 多源管线 ----
        let track = TrackKey::new("meowody", &req.aumid, &req.title, &req.artist, &req.album)
            .with_source_track_id(req.netease_song_id.as_deref());
        if self.current_track.as_ref() != Some(&track) {
            tracing::debug!(?track, "歌词取词曲目身份变化");
            // 切曲：AF `Retrieval::select` 会取消旧 ticket；本端 generation 让迟到结果失效。
            self.generation += 1;
            self.current = None;
            self.busy.store(false, Ordering::Relaxed);
            self.current_track = Some(track.clone());
            self.retrieval.select(Some(track.clone()));
        } else if self.current.is_some() {
            // 同一首在途：忽略重复提交（主线程门控重试/帧轮询都可能重复发）。
            return;
        } else {
            self.retrieval.select(Some(track.clone()));
        }
        // 重试预算（0 = 默认 10；>10 夹到 10）注入 AF `Retrieval`。
        self.retrieval.set_retry_budget(req.retry_budget.min(MAX_RETRY_BUDGET));
        let now = self.now_ms();
        match self.retrieval.poll(now, req.playing) {
            Decision::Start(ticket) => {
                self.generation += 1;
                let generation = self.generation;
                self.current = Some(InFlight {
                    key: key.clone(),
                    track: Some(track),
                    generation,
                    ticket: Some(ticket.clone()),
                });
                self.last_key = Some(key);
                self.busy.store(true, Ordering::Relaxed);
                self.set_state("取词中");
                self.spawn_v2(req, generation, ticket);
            }
            Decision::Cached(resolution) => {
                if let Some(payload) = self.payload_from_resolution(&track, resolution, &req) {
                    self.attempts_since_success = 0;
                    let bundle = finalize_bundle(&req, payload, &self.converter, false);
                    self.last_key = Some(key);
                    self.last_bundle = bundle.clone();
                    self.result.put(bundle);
                    self.completed.fetch_add(1, Ordering::Relaxed);
                    self.set_state("已缓存");
                }
            }
            Decision::Idle => {
                self.set_state("空闲");
            }
            Decision::Pending => {
                self.set_state("在途");
            }
            Decision::Paused => {
                self.set_state("已暂停");
            }
            Decision::CoolingDown { remaining_ms } => {
                self.set_state("冷却中");
                self.set_cooldown(remaining_ms);
                self.retry_due = Some(Instant::now() + Duration::from_millis(remaining_ms.max(1)));
            }
            Decision::Exhausted => {
                self.set_state("重试耗尽");
                let bundle = failure_bundle(&req);
                self.last_key = Some(key);
                self.last_bundle = bundle.clone();
                self.result.put(bundle);
                self.completed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn spawn_v2(&mut self, req: LyricsRequest, generation: u64, ticket: Ticket) {
        let done_tx = self.done_tx.clone();
        let emit_tx = self.done_tx.clone();
        let key = req.key();
        let emit_key = key.clone();
        let emit_req = req.clone();
        let emit_generation = generation;
        let result_identity = req.identity();
        let emit = move |payload: ResolvedPayload| {
            let _ = emit_tx.send(FetchDone {
                generation: emit_generation,
                key: emit_key.clone(),
                request: emit_req.clone(),
                outcome: FetchOutcome::V2Provisional(payload),
                elapsed_ms: 0,
            });
        };
        let _ = result_identity;
        let spawned = std::thread::Builder::new()
            .name("meowody-lyrics-fetch".into())
            .spawn(move || {
                let started_at = Instant::now();
                let line_options = req.filter_options();
                let engine_request = req.engine_request();
                let mut settings = req.engine_settings();
                if req.offline {
                    // 离线：清空在线源，只走本地歌词库（网络仅歌词检索红线，不触网）。
                    settings.enabled_source_ids.clear();
                }
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    pipeline::fetch_lyrics_v2(&engine_request, &line_options, &settings, &ticket, &emit)
                }))
                .ok()
                .flatten();
                // 搜索命中后补曲目时长（网易云候选 id）：在 fetch 线程做，不阻塞控制线程。
                let outcome = outcome.map(|mut payload| {
                    if payload.source == Some(LyricSource::Netease)
                        && payload.duration_ms == 0
                        && let Some(id) = payload.netease_song_id.as_deref()
                    {
                        let request_song_id = req
                            .netease_song_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|id| !id.is_empty());
                        let duration = resolve_search_duration_ms(
                            request_song_id,
                            LyricSource::Netease,
                            Some(id),
                            req.duration_ms,
                            crate::sources::fetch_duration_ms,
                        );
                        if duration > 0 {
                            payload.duration_ms = duration;
                        }
                    }
                    payload
                });
                let _ = done_tx.send(FetchDone {
                    generation,
                    key,
                    request: req,
                    outcome: FetchOutcome::V2(outcome),
                    elapsed_ms: started_at.elapsed().as_millis() as u64,
                });
            })
            .ok();
        if spawned.is_none() {
            tracing::warn!("歌词取词线程启动失败");
            self.busy.store(false, Ordering::Relaxed);
        }
    }

    fn spawn_legacy(&mut self, req: LyricsRequest, key: LyricsRequestKey) {
        self.generation += 1;
        let generation = self.generation;
        self.retrieval.select(None);
        self.current = Some(InFlight {
            key: key.clone(),
            track: None,
            generation,
            ticket: None,
        });
        self.last_key = Some(key.clone());
        self.busy.store(true, Ordering::Relaxed);
        self.set_state("旧管线取词中");
        let done_tx = self.done_tx.clone();
        let converter = self.converter.clone();
        let _ = std::thread::Builder::new()
            .name("meowody-lyrics-legacy".into())
            .spawn(move || {
                let started_at = Instant::now();
                let bundle = do_fetch(&req, &converter);
                let _ = done_tx.send(FetchDone {
                    generation,
                    key,
                    request: req,
                    outcome: FetchOutcome::Legacy(bundle),
                    elapsed_ms: started_at.elapsed().as_millis() as u64,
                });
            });
    }

    fn on_done(&mut self, done: FetchDone) {
        if done.generation != self.generation {
            return;
        }
        match done.outcome {
            FetchOutcome::V2Provisional(payload) => {
                let ticket = self.current.as_ref().and_then(|current| current.ticket.clone());
                if let Some(ticket) = &ticket
                    && let Some(resolution) = payload_to_resolution(&payload)
                {
                    // AF `Retrieval::update_provisional`：不结束 pending，更新当前曲目缓存。
                    self.retrieval.update_provisional(ticket, resolution);
                }
                if let Some(track) = self.current_track.clone() {
                    self.cache_payload(&track, &payload);
                }
                let bundle = finalize_bundle(&done.request, payload, &self.converter, true);
                self.set_state("临时结果");
                self.result.put(bundle);
            }
            FetchOutcome::V2(outcome) => {
                let now = self.now_ms();
                let ticket = self.current.as_ref().and_then(|current| current.ticket.clone());
                let track = self.current.as_ref().and_then(|current| current.track.clone());
                let resolution = outcome.as_ref().and_then(payload_to_resolution);
                if let Some(ticket) = &ticket
                    && !self.retrieval.complete(ticket, resolution, now)
                {
                    // 已经被切曲/清理取消的旧请求：结果作废。
                    return;
                }
                self.current = None;
                self.busy.store(false, Ordering::Relaxed);
                self.completed.fetch_add(1, Ordering::Relaxed);
                match outcome {
                    Some(payload) => {
                        if let Some(track) = track {
                            self.cache_payload(&track, &payload);
                        }
                        self.attempts_since_success = 0;
                        let bundle = finalize_bundle(&done.request, payload, &self.converter, false);
                        self.record_source_stats(&done.request, Some(&bundle), done.elapsed_ms);
                        self.last_key = Some(done.key);
                        self.last_bundle = bundle.clone();
                        self.result.put(bundle);
                        self.set_state("完成");
                        if let Ok(mut status) = self.status.lock() {
                            status.retries = 0;
                            status.cooldown_ms = 0;
                        }
                    }
                    None => {
                        self.attempts_since_success = self.attempts_since_success.saturating_add(1);
                        let bundle = failure_bundle(&done.request);
                        self.record_source_stats(&done.request, None, done.elapsed_ms);
                        self.last_key = Some(done.key);
                        self.last_bundle = bundle.clone();
                        self.result.put(bundle);
                        self.set_state("失败");
                    }
                }
            }
            FetchOutcome::Legacy(bundle) => {
                self.current = None;
                self.busy.store(false, Ordering::Relaxed);
                self.completed.fetch_add(1, Ordering::Relaxed);
                self.record_source_stats(&done.request, Some(&bundle), done.elapsed_ms);
                self.last_key = Some(done.key);
                self.last_bundle = bundle.clone();
                self.result.put(bundle);
                self.set_state("旧管线完成");
            }
        }
    }

    fn payload_from_resolution(
        &mut self,
        track: &TrackKey,
        resolution: Resolution,
        req: &LyricsRequest,
    ) -> Option<ResolvedPayload> {
        if let Some(index) = self.cache.iter().position(|(key, _)| key == track) {
            let entry = self.cache.remove(index).unwrap();
            self.cache.push_back(entry.clone());
            return Some(entry.1);
        }
        match resolution {
            Resolution::Available(document) => {
                let parsed = document_to_parsed((*document).clone());
                let has_word_timing = parsed.has_word_timing;
                Some(ResolvedPayload {
                    source: None,
                    score: 80,
                    score_f32: 80.0,
                    matched_title: req.title.clone(),
                    lyrics: parsed.lyrics,
                    translations: parsed.translations,
                    romanizations: parsed.romanizations,
                    format: Some(parsed.format),
                    content: parsed.content,
                    has_word_timing,
                    line_decisions: parsed.line_report.decisions,
                    duration_ms: req.duration_ms,
                    netease_song_id: None,
                    confirmed_no_lyrics: false,
                    from_local: false,
                })
            }
            Resolution::ConfirmedNoLyrics => Some(ResolvedPayload {
                source: None,
                score: 100,
                score_f32: 100.0,
                matched_title: req.title.clone(),
                lyrics: Lyrics::default(),
                translations: Vec::new(),
                romanizations: Vec::new(),
                format: None,
                content: AfContent::ConfirmedNoLyrics,
                has_word_timing: false,
                line_decisions: Vec::new(),
                duration_ms: req.duration_ms,
                netease_song_id: None,
                confirmed_no_lyrics: true,
                from_local: false,
            }),
        }
    }

    /// 64 条 / 4MiB 有词 LRU（对应 AF `retrieval.rs` 的 `MAX_ENTRIES` / `MAX_CACHE_BYTES`）。
    fn cache_payload(&mut self, track: &TrackKey, payload: &ResolvedPayload) {
        if payload.confirmed_no_lyrics || payload.lyrics.lines.is_empty() {
            return;
        }
        if let Some(index) = self.cache.iter().position(|(key, _)| key == track) {
            self.cache.remove(index);
        }
        let bytes = payload_bytes(payload);
        if bytes > MAX_CACHE_BYTES {
            return;
        }
        self.cache.push_back((track.clone(), payload.clone()));
        while self.cache.len() > MAX_CACHE_ENTRIES
            || self
                .cache
                .iter()
                .map(|(_, payload)| payload_bytes(payload))
                .sum::<usize>()
                > MAX_CACHE_BYTES
        {
            if self.cache.pop_front().is_none() {
                break;
            }
        }
    }

    fn record_source_stats(&self, req: &LyricsRequest, bundle: Option<&LyricsBundle>, elapsed_ms: u64) {
        let source = bundle
            .and_then(|bundle| bundle.source)
            .or_else(|| LyricSource::from_aumid(&req.aumid));
        let Some(source) = source else {
            return;
        };
        let name = source.display_name();
        let success = bundle.is_some_and(|bundle| bundle.has_lyrics() || bundle.no_lyrics_confirmed);
        if let Ok(mut status) = self.status.lock() {
            if let Some(stat) = status.sources.iter_mut().find(|stat| stat.source == name) {
                stat.attempts = stat.attempts.saturating_add(1);
                if success {
                    stat.successes = stat.successes.saturating_add(1);
                    stat.last_error = None;
                } else {
                    stat.failures = stat.failures.saturating_add(1);
                    stat.last_error = Some("本次未取到歌词".into());
                }
                stat.last_latency_ms = elapsed_ms;
                stat.last_reachable = elapsed_ms > 0;
            } else {
                status.sources.push(SourceStat {
                    source: name.to_owned(),
                    attempts: 1,
                    successes: u32::from(success),
                    failures: u32::from(!success),
                    last_latency_ms: elapsed_ms,
                    last_reachable: elapsed_ms > 0,
                    last_error: (!success).then(|| "本次未取到歌词".into()),
                });
            }
            if bundle.is_some_and(|bundle| bundle.has_lyrics()) {
                status.last_source = Some(name.to_owned());
            }
        }
    }
}

fn payload_bytes(payload: &ResolvedPayload) -> usize {
    let lines = payload.lyrics.lines.iter().map(|line| {
        line.text.capacity()
            + line.translation.as_ref().map_or(0, String::capacity)
            + line.romanization.as_ref().map_or(0, String::capacity)
            + line.words.as_ref().map_or(0, |words| {
                words.capacity() * size_of::<LrcWord>() + words.iter().map(|word| word.text.capacity()).sum::<usize>()
            })
    });
    size_of::<ResolvedPayload>() + payload.lyrics.lines.capacity() * size_of::<LrcLine>() + lines.sum::<usize>() + 256
}

/// 把提取结果转回 AF `Resolution` 以进入 `Retrieval` 状态机/缓存。
fn payload_to_resolution(payload: &ResolvedPayload) -> Option<Resolution> {
    if payload.confirmed_no_lyrics {
        return Some(Resolution::ConfirmedNoLyrics);
    }
    if payload.lyrics.lines.is_empty() {
        return None;
    }
    let format = payload.format.unwrap_or(if payload.has_word_timing {
        AfFormat::Yrc
    } else {
        AfFormat::Lrc
    });
    let lines: Vec<crate::af_lyrics::Line> = payload
        .lyrics
        .lines
        .iter()
        .map(|line| crate::af_lyrics::Line {
            start_ms: line.start.as_millis() as u64,
            end_ms: line.end.as_millis() as u64,
            text: line.text.clone(),
            translation: line.translation.clone(),
            romanization: line.romanization.clone(),
            words: line
                .words
                .as_ref()
                .map(|words| {
                    words
                        .iter()
                        .map(|word| crate::af_lyrics::Word {
                            start_ms: word.start.as_millis() as u64,
                            end_ms: word.end.as_millis() as u64,
                            text: word.text.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            is_background: line.is_background,
        })
        .collect();
    let document = AfDocument {
        format,
        content: payload.content,
        lines,
    };
    Resolution::from_document(document)
}

fn failure_bundle(req: &LyricsRequest) -> LyricsBundle {
    LyricsBundle {
        duration_ms: req.duration_ms,
        source: LyricSource::from_aumid(&req.aumid),
        identity: req.identity(),
        no_lyrics_confirmed: false,
        provisional: false,
        ..Default::default()
    }
}

/// 把协调器载荷组装成主线程消费的 [`LyricsBundle`]（含繁简转换与可选临时标记）。
fn finalize_bundle(
    req: &LyricsRequest,
    payload: ResolvedPayload,
    converter: &SharedConverter,
    provisional: bool,
) -> LyricsBundle {
    let mut lyrics = payload.lyrics;
    let mut translations = payload.translations;
    let romanizations = payload.romanizations;
    if converter.direction().is_active() {
        for line in &mut lyrics.lines {
            line.text = converter.convert(&line.text);
            if let Some(translation) = line.translation.as_mut() {
                *translation = converter.convert(translation);
            }
            if let Some(words) = line.words.as_mut() {
                for word in words {
                    word.text = converter.convert(&word.text);
                }
            }
        }
        for translation in translations.iter_mut().flatten() {
            *translation = converter.convert(translation);
        }
    }
    LyricsBundle {
        lyrics,
        translations,
        romanizations,
        source: payload.source,
        matched_title: payload.matched_title,
        score: payload.score_f32,
        duration_ms: payload.duration_ms,
        identity: req.identity(),
        no_lyrics_confirmed: payload.confirmed_no_lyrics,
        line_decisions: payload.line_decisions,
        content: payload.content,
        has_word_timing: payload.has_word_timing,
        format: payload.format,
        provisional,
    }
}

/// 工作线程主循环：控制线程只做非阻塞收发；真正取词在独立线程里跑，切曲时通过 `Ticket` 取消。
#[allow(clippy::too_many_arguments)]
fn run_loop(
    signal_rx: Receiver<()>,
    request: Arc<LatestSlot<LyricsRequest>>,
    result: Arc<LatestSlot<LyricsBundle>>,
    completed: Arc<AtomicU64>,
    busy: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    converter: SharedConverter,
    status: Arc<Mutex<WorkerStatus>>,
) {
    let (done_tx, done_rx) = crossbeam_channel::unbounded::<FetchDone>();
    let mut core = WorkerCore {
        converter,
        result,
        completed,
        busy,
        status,
        done_tx,
        generation: 0,
        current: None,
        current_track: None,
        retrieval: Retrieval::default(),
        cache: VecDeque::new(),
        last_key: None,
        last_bundle: LyricsBundle::default(),
        last_request: None,
        retry_due: None,
        attempts_since_success: 0,
        started: Instant::now(),
    };

    while !shutdown.load(Ordering::Relaxed) {
        while let Ok(done) = done_rx.try_recv() {
            core.on_done(done);
        }
        crossbeam_channel::select! {
            recv(signal_rx) -> msg => {
                if msg.is_err() {
                    break;
                }
            }
            recv(done_rx) -> msg => {
                if let Ok(done) = msg {
                    core.on_done(done);
                }
            }
            default(Duration::from_millis(100)) => {}
        }
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        while let Ok(done) = done_rx.try_recv() {
            core.on_done(done);
        }
        if let Some(req) = request.take() {
            core.process_request(req);
        }
        if core.current.is_none() && core.retry_due.is_some_and(|due| Instant::now() >= due) {
            core.retry_due = None;
            if let Some(req) = core.last_request.clone() {
                core.process_request(req);
            }
        }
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

/// 旧版单源取词（`pipeline_v2 = false` 灰度回退路径，保留网易云三级端点链与确认无歌词定性）。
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
            let duration_ms = resolve_search_duration_ms(
                request_song_id,
                source,
                f.netease_song_id.as_deref(),
                duration_ms,
                crate::sources::fetch_duration_ms,
            );
            let has_word_timing = f
                .lyrics
                .lines
                .iter()
                .any(|line| line.words.as_ref().is_some_and(|words| !words.is_empty()));
            let content = crate::document::classify_content(&f.lyrics);
            let format = f
                .format
                .or(Some(if has_word_timing { AfFormat::Yrc } else { AfFormat::Lrc }));
            let mut bundle = LyricsBundle {
                lyrics: f.lyrics,
                translations: f.translations,
                romanizations: f.romanizations,
                source: Some(source),
                matched_title: f.matched_title,
                score: f.score,
                duration_ms,
                identity: req.identity(),
                no_lyrics_confirmed: false,
                line_decisions: f.line_decisions,
                content,
                has_word_timing,
                format,
                provisional: false,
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
            tracing::debug!(source = source.display_name(), error = %e, "歌词检索无结果（静默降级）");
            LyricsBundle {
                duration_ms,
                source: Some(source),
                identity: req.identity(),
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
            ..Default::default()
        }
    }

    /// P2-25：`AppKind::Music` 但旧版单源路径没有对应检索源实现（Apple Music / 酷我）时，
    /// 必须定性为 `no_lyrics_confirmed=true`，避免主线程无限重试。
    /// （歌词升级 L2 起酷狗/汽水已有来源；v2 管线对 Apple Music 曲目走通用四源检索。）
    #[test]
    fn unsupported_music_source_is_confirmed_no_lyrics() {
        let converter = crate::convert::shared(ChineseConversion::None);
        for aumid in ["com.apple.Music", "Kuwo.exe"] {
            let r = req(aumid);
            assert!(r.skip_reason().is_none(), "{aumid} 应归为音乐类放行");
            assert!(crate::sources::LyricSource::from_aumid(aumid).is_none());
            let b = do_fetch(&r, &converter);
            assert!(!b.has_lyrics(), "{aumid} 不该有歌词");
            assert!(b.no_lyrics_confirmed, "{aumid} 必须定性，避免主线程持续重试");
            assert_eq!(b.identity, r.identity());
        }
        // 酷狗 / 汽水已接入四源注册表。
        assert_eq!(
            crate::sources::LyricSource::from_aumid("Kugou.exe"),
            Some(LyricSource::Kugou)
        );
        assert_eq!(
            crate::sources::LyricSource::from_aumid("SodaMusic.exe"),
            Some(LyricSource::Soda)
        );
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
    /// 用户要求「按应用类型重写」，所以判据从「认不认得这个源」
    /// 变成「这是不是音乐类应用」。日志里要能看出差别。
    #[test]
    fn unknown_apps_are_skipped() {
        for a in ["Spotify.exe", "chrome.exe", "vlc.exe", ""] {
            assert_eq!(req(a).skip_reason(), Some("未知应用类型，不查歌词"), "aumid={a}");
        }
    }

    /// **视频类应用不查歌词**（用户要求「视频类不查」）。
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

    /// 歌词升级 L4：完全离线模式不联网，但仍从配置的本地歌词目录命中歌词。
    #[test]
    fn offline_mode_uses_local_library_without_network() {
        let dir = std::env::temp_dir().join(format!("meowody-offline-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("周杰伦 - 晴天.lrc"),
            "[00:01.00]故事的小黄花\n[00:05.00]从出生那年就飘着\n",
        )
        .unwrap();
        let Ok(mut w) = LyricsWorker::spawn(ChineseConversion::None) else {
            return;
        };
        let h = w.handle().expect("handle");
        let mut r = req("cloudmusic.exe");
        r.offline = true;
        r.local_dirs = vec![dir.to_string_lossy().into_owned()];
        r.local_mode = LyricsLocalMode::FallbackOnly;
        r.pipeline_v2 = true;
        h.request(r);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut got = None;
        while std::time::Instant::now() < deadline {
            if let Some(bundle) = h.latest()
                && bundle.has_lyrics()
            {
                got = Some(bundle);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let bundle = got.expect("离线模式应从本地歌词目录命中");
        assert!(bundle.has_lyrics());
        assert!(!bundle.provisional);
        assert_eq!(bundle.lyrics.lines[0].text, "故事的小黄花");
        assert_eq!(bundle.source, None, "本地歌词库命中没有在线来源");
        w.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 歌词升级 L4：本地目录扫描能正确解码 GBK 与 UTF-16LE(BOM) 的 .lrc 文件。
    #[test]
    fn local_library_decodes_gbk_and_utf16_files() {
        let dir = std::env::temp_dir().join(format!("meowody-local-enc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // GBK: "[00:01]你好世界"
        let gbk: &[u8] = &[
            0x5B, 0x30, 0x30, 0x3A, 0x30, 0x31, 0x5D, 0xC4, 0xE3, 0xBA, 0xC3, 0xCA, 0xC0, 0xBD, 0xE7,
        ];
        std::fs::write(dir.join("周杰伦 - 晴天.lrc"), gbk).unwrap();
        // UTF-16LE + BOM: "周杰伦 - 稻香.lrc" 内容 "[00:02]稻香芬芳"
        let utf16_text = "[00:02]稻香芬芳";
        let mut utf16: Vec<u8> = vec![0xFF, 0xFE];
        for unit in utf16_text.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(dir.join("周杰伦 - 稻香.lrc"), utf16).unwrap();

        let options = crate::af_lyrics::ParseOptions {
            title: Some("晴天"),
            artist: Some("周杰伦"),
            ..Default::default()
        };
        let found = crate::af_lyrics::local::search(std::slice::from_ref(&dir), options, || false)
            .unwrap()
            .expect("应找到 GBK 本地歌词");
        assert_eq!(found.document.lines[0].text, "你好世界");

        let options = crate::af_lyrics::ParseOptions {
            title: Some("稻香"),
            artist: Some("周杰伦"),
            ..Default::default()
        };
        let found = crate::af_lyrics::local::search(std::slice::from_ref(&dir), options, || false)
            .unwrap()
            .expect("应找到 UTF-16LE 本地歌词");
        assert_eq!(found.document.lines[0].text, "稻香芬芳");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
