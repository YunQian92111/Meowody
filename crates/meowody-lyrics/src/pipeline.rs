// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的 apps/af-runtime/src/lyrics/coordinator.rs 的
// 在线取词编排 / 提前收口 / 逐字优先 / ProvisionalSink 渐进发布纯逻辑（剥掉 ProxyClients、代理池、
// Apple Music 二轮解析与 tokio 服务宿主；改接 Meowody reqwest 来源与 worker 线程）。
//! 歌词升级 L2/L3：多源取词协调器（v2 管线）。
//!
//! 流程（对应 AF `Coordinator::online` / `default_fallback_online`）：
//! - `Default` 规则：先打默认优先源（QQ，若启用）→ 接受即收口；若只是高分 LRC 可先发临时结果，
//!   随后在 1.5s 竞速窗口内只竞速逐字源做原地升级；否则对其余启用来源并发竞速，首个高分可用结果后
//!   再留 1.5s 给慢源，并持续用 `is_unbeatable_online` 提前收口。
//! - 手动规则：Sequential / ParallelOrdered / ParallelFirstAvailable 三种。
//! - 本地歌词库：与在线并发扫描（`LocalMode::{Disabled,First,FallbackOnly}`），最后用
//!   `arbitration::choose_result` 决定采纳本地还是在线。
//!
//! 纯仲裁（打分/逐字优先/播放源亲和/本地证据）全部复用 [`crate::af_lyrics::arbitration`]。

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::time::{Instant as AsyncInstant, timeout};

use crate::af_lyrics::arbitration::{
    self, LocalEvidence, LocalMode, OnlinePlan, OnlineResult, OnlineRule, Outcome, Selection, Source, SourceSettings,
};
use crate::af_lyrics::local::{self, LocalMatch};
use crate::af_lyrics::retrieval::{Resolution, Ticket};
use crate::af_lyrics::{Content, Format, ParseOptions};
use crate::document::document_to_parsed;
use crate::line_filter::{LineDecision, LineFilterOptions, apply_line_filters};
use crate::lrc::Lyrics;
use crate::online::kugou::Kugou;
use crate::online::qqmusic::QqMusic;
use crate::online::soda::SodaMusic;
use crate::online::{Provider, ProviderRequest};
use crate::sources::{LyricSource, LyricsQuery, SourceError};

/// 单个来源的预算上限（Meowody 3s 总预算口径；AF 原值 6s）。
pub(crate) const PER_SOURCE: Duration = Duration::from_secs(3);
/// 在线阶段总预算（优先源耗尽后备用阶段仍有一次有界机会）。
pub(crate) const DEFAULT_TOTAL: Duration = Duration::from_millis(4_000);
/// 手动规则下每个来源的预算。
pub(crate) const MANUAL_PER_SOURCE: Duration = Duration::from_secs(3);
/// 逐字升级竞速窗口（产品口径 1.5s；AF 原值 1.8s）。
pub(crate) const WORD_UPGRADE_BUDGET: Duration = Duration::from_millis(1_500);
/// 首个高分可用结果出现后给慢源留的竞速窗口。
pub(crate) const FALLBACK_RACE_AFTER_HIT: Duration = Duration::from_millis(1_500);
/// 本地目录扫描超时。
pub(crate) const LOCAL_TIMEOUT: Duration = Duration::from_secs(6);

/// v2 管线设置（来自 `LyricsConfig`，由 worker 每轮组装）。
#[derive(Debug, Clone)]
pub(crate) struct EngineSettings {
    /// 启用的来源（配置 ID：netease / qq / kugou / soda）。
    pub enabled_source_ids: Vec<String>,
    /// 手动优先级（配置 ID）。
    pub priority_source_ids: Vec<String>,
    pub online_rule: OnlineRule,
    pub prefer_word_by_word: bool,
    /// 本地歌词目录。
    pub local_roots: Vec<PathBuf>,
    pub local_mode: LocalMode,
    /// 失败重试预算（0 = 默认 10 次；1..=10 生效；由 worker 的 `Retrieval` 消费）。
    #[allow(dead_code)]
    pub retry_budget: u8,
}

impl EngineSettings {
    pub(crate) fn plan(&self, registered: &[Source]) -> OnlinePlan {
        let map_ids = |ids: &[String]| -> Vec<String> {
            ids.iter()
                .filter_map(|id| config_id_to_source(id))
                .map(|source| source.id().to_owned())
                .collect()
        };
        let settings = SourceSettings {
            enabled_source_ids: Some(map_ids(&self.enabled_source_ids)),
            priority_source_ids: map_ids(&self.priority_source_ids),
            online_rule: self.online_rule,
            local_mode: self.local_mode,
        };
        settings.online_plan(registered)
    }
}

fn config_id_to_source(id: &str) -> Option<Source> {
    match id.trim().to_ascii_lowercase().as_str() {
        "netease" | "163" | "cloudmusic" => Some(Source::NetEase),
        "qq" | "qqmusic" => Some(Source::QqMusic),
        "kugou" | "kg" => Some(Source::Kugou),
        "soda" | "sodamusic" | "qishui" => Some(Source::SodaMusic),
        _ => None,
    }
}

fn af_source_to_lyric_source(source: Source) -> LyricSource {
    match source {
        Source::NetEase | Source::NetEaseSearch => LyricSource::Netease,
        Source::QqMusic => LyricSource::Qq,
        Source::Kugou => LyricSource::Kugou,
        Source::SodaMusic => LyricSource::Soda,
    }
}

/// 一次取词请求（由 worker 从 `LyricsRequest` 组装）。
#[derive(Debug, Clone)]
pub(crate) struct EngineRequest {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u64>,
    /// 播放来源 AUMID（用于播放源亲和）。
    pub playback_source: String,
    pub netease_song_id: Option<String>,
}

/// 取词结果载荷（尚未附加曲目身份与繁简转换）。
#[derive(Debug, Clone)]
pub(crate) struct ResolvedPayload {
    /// 命中的在线来源（本地库命中为 `None`）。
    pub source: Option<LyricSource>,
    /// 0–100 仲裁分。
    pub score: u8,
    /// 展示用打分（v2 管线与 `score` 同量纲 0–100）。
    pub score_f32: f32,
    pub matched_title: String,
    pub lyrics: Lyrics,
    pub translations: Vec<Option<String>>,
    pub romanizations: Vec<Option<String>>,
    pub format: Option<Format>,
    pub content: Content,
    pub has_word_timing: bool,
    pub line_decisions: Vec<LineDecision>,
    pub duration_ms: u64,
    pub netease_song_id: Option<String>,
    pub confirmed_no_lyrics: bool,
    /// 是否来自本地歌词库。
    #[allow(dead_code)]
    pub from_local: bool,
}

impl ResolvedPayload {
    fn outcome(&self) -> Outcome {
        if self.confirmed_no_lyrics {
            Outcome::ConfirmedNoLyrics { score: self.score }
        } else if matches!(self.content, Content::Instrumental | Content::CreditsOnly) {
            // 纯音乐提示 / 仅署名结果：降为最低档可用结果，不参与高分提前收口或逐字优先，
            // 让其他来源有机会给出真正歌词；全部来源都只有提示/署名时仍作为兜底被选中。
            Outcome::Available {
                score: self.score.min(10),
                has_word_timing: false,
            }
        } else {
            Outcome::Available {
                score: self.score,
                has_word_timing: self.has_word_timing,
            }
        }
    }
}

struct EngineMatch {
    score: u8,
    payload: ResolvedPayload,
}

type EngineFuture<'a> = Pin<Box<dyn Future<Output = Option<EngineMatch>> + Send + 'a>>;
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

trait EngineProvider: Send + Sync {
    fn source(&self) -> Source;
    fn fetch<'a>(
        &'a self,
        request: &'a EngineRequest,
        line: &'a LineFilterOptions,
        budget: Duration,
        ticket: &'a Ticket,
    ) -> EngineFuture<'a>;
}

// ---------------------------------------------------------------------------
// 网易云：复用 Meowody 既有三级端点链与「确认无歌词」定性
// ---------------------------------------------------------------------------

struct NeteaseProvider;

impl EngineProvider for NeteaseProvider {
    fn source(&self) -> Source {
        Source::NetEase
    }

    fn fetch<'a>(
        &'a self,
        request: &'a EngineRequest,
        line: &'a LineFilterOptions,
        budget: Duration,
        ticket: &'a Ticket,
    ) -> EngineFuture<'a> {
        Box::pin(async move {
            if ticket.is_cancelled() {
                return None;
            }
            let query = LyricsQuery {
                title: request.title.clone(),
                artist: request.artist.clone(),
                netease_song_id: request.netease_song_id.clone(),
                album: request.album.clone(),
                duration_ms: request.duration_ms,
                playback_source: request.playback_source.clone(),
                source_track_id: None,
            };
            let run = crate::sources::fetch_netease_pipeline(&query, line);
            match timeout(budget, run).await {
                Ok(Ok(f)) => {
                    if ticket.is_cancelled() {
                        return None;
                    }
                    Some(EngineMatch {
                        score: score_from_legacy(f.score),
                        payload: payload_from_fetch_result(request, f),
                    })
                }
                Ok(Err(SourceError::NoLyrics)) => Some(EngineMatch {
                    score: 100,
                    payload: confirmed_payload(Some(LyricSource::Netease), request),
                }),
                _ => None,
            }
        })
    }
}

fn score_from_legacy(score: f32) -> u8 {
    if !score.is_finite() {
        return 0;
    }
    (score.clamp(0.0, 1.0) * 100.0).round() as u8
}

fn payload_from_fetch_result(request: &EngineRequest, f: crate::sources::FetchResult) -> ResolvedPayload {
    let has_word_timing = f
        .lyrics
        .lines
        .iter()
        .any(|line| line.words.as_ref().is_some_and(|words| !words.is_empty()));
    let content = crate::document::classify_content(&f.lyrics);
    let format = f
        .format
        .or(Some(if has_word_timing { Format::Yrc } else { Format::Lrc }));
    ResolvedPayload {
        source: Some(LyricSource::Netease),
        score: score_from_legacy(f.score),
        score_f32: f.score,
        matched_title: f.matched_title,
        lyrics: f.lyrics,
        translations: f.translations,
        romanizations: f.romanizations,
        format,
        content,
        has_word_timing,
        line_decisions: f.line_decisions,
        duration_ms: request.duration_ms.unwrap_or(0),
        netease_song_id: f.netease_song_id,
        confirmed_no_lyrics: false,
        from_local: false,
    }
}

fn confirmed_payload(source: Option<LyricSource>, request: &EngineRequest) -> ResolvedPayload {
    ResolvedPayload {
        source,
        score: 100,
        score_f32: 100.0,
        matched_title: request.title.clone(),
        lyrics: Lyrics::default(),
        translations: Vec::new(),
        romanizations: Vec::new(),
        format: None,
        content: Content::ConfirmedNoLyrics,
        has_word_timing: false,
        line_decisions: Vec::new(),
        duration_ms: request.duration_ms.unwrap_or(0),
        netease_song_id: None,
        confirmed_no_lyrics: true,
        from_local: false,
    }
}

// ---------------------------------------------------------------------------
// QQ / 酷狗 / 汽水：适配 `crate::online::Provider`（返回 AF Resolution）
// ---------------------------------------------------------------------------

enum OnlineInner {
    Qq(QqMusic),
    Kugou(Kugou),
    Soda(SodaMusic),
}

struct OnlineProvider {
    source: Source,
    inner: OnlineInner,
}

impl OnlineProvider {
    fn qq() -> Self {
        Self {
            source: Source::QqMusic,
            inner: OnlineInner::Qq(QqMusic::new()),
        }
    }
    fn kugou() -> Self {
        Self {
            source: Source::Kugou,
            inner: OnlineInner::Kugou(Kugou::new()),
        }
    }
    fn soda() -> Self {
        Self {
            source: Source::SodaMusic,
            inner: OnlineInner::Soda(SodaMusic::new()),
        }
    }
}

impl EngineProvider for OnlineProvider {
    fn source(&self) -> Source {
        self.source
    }

    fn fetch<'a>(
        &'a self,
        request: &'a EngineRequest,
        line: &'a LineFilterOptions,
        budget: Duration,
        ticket: &'a Ticket,
    ) -> EngineFuture<'a> {
        Box::pin(async move {
            let provider_request = ProviderRequest {
                title: request.title.clone(),
                artist: request.artist.clone(),
                album: request.album.clone(),
                duration_ms: request.duration_ms,
                playback_source: request.playback_source.clone(),
                filter_info_lines: line.filter_credits,
                hide_instrumental: false,
            };
            let found = match &self.inner {
                OnlineInner::Qq(provider) => provider.fetch(&provider_request, budget, ticket).await,
                OnlineInner::Kugou(provider) => provider.fetch(&provider_request, budget, ticket).await,
                OnlineInner::Soda(provider) => provider.fetch(&provider_request, budget, ticket).await,
            };
            let found = found?;
            if ticket.is_cancelled() {
                return None;
            }
            let lyric_source = af_source_to_lyric_source(self.source);
            match found.resolution {
                Resolution::Available(document) => {
                    let mut parsed = document_to_parsed((*document).clone());
                    // Meowody 既有行过滤（配置开关 + 逐行诊断）叠加在 AF 内容分类结果之上。
                    parsed.line_report = apply_line_filters(&mut parsed.lyrics, line);
                    let has_word_timing = parsed.has_word_timing;
                    Some(EngineMatch {
                        score: found.score,
                        payload: ResolvedPayload {
                            source: Some(lyric_source),
                            score: found.score,
                            score_f32: found.score as f32,
                            matched_title: request.title.clone(),
                            lyrics: parsed.lyrics,
                            translations: parsed.translations,
                            romanizations: parsed.romanizations,
                            format: Some(parsed.format),
                            content: parsed.content,
                            has_word_timing,
                            line_decisions: parsed.line_report.decisions,
                            duration_ms: request.duration_ms.unwrap_or(0),
                            netease_song_id: None,
                            confirmed_no_lyrics: false,
                            from_local: false,
                        },
                    })
                }
                Resolution::ConfirmedNoLyrics => Some(EngineMatch {
                    score: found.score,
                    payload: confirmed_payload(Some(lyric_source), request),
                }),
            }
        })
    }
}

fn build_providers() -> Vec<Box<dyn EngineProvider>> {
    vec![
        Box::new(OnlineProvider::qq()),
        Box::new(NeteaseProvider),
        Box::new(OnlineProvider::kugou()),
        Box::new(OnlineProvider::soda()),
    ]
}

// ---------------------------------------------------------------------------
// 竞速原语与协调器
// ---------------------------------------------------------------------------

struct RaceFutures<'a, T> {
    futures: Vec<BoxFuture<'a, T>>,
    cursor: usize,
}

impl<'a, T> RaceFutures<'a, T> {
    fn new(futures: impl IntoIterator<Item = BoxFuture<'a, T>>) -> Self {
        Self {
            futures: futures.into_iter().collect(),
            cursor: 0,
        }
    }

    async fn next(&mut self) -> Option<T> {
        std::future::poll_fn(|cx| {
            let len = self.futures.len();
            if len == 0 {
                return std::task::Poll::Ready(None);
            }
            let start = self.cursor % len;
            for offset in 0..len {
                let idx = (start + offset) % len;
                if let std::task::Poll::Ready(value) = self.futures[idx].as_mut().poll(cx) {
                    drop(self.futures.swap_remove(idx));
                    self.cursor = if self.futures.is_empty() {
                        0
                    } else {
                        idx % self.futures.len()
                    };
                    return std::task::Poll::Ready(Some(value));
                }
            }
            std::task::Poll::Pending
        })
        .await
    }
}

type Completed = (OnlineResult, ResolvedPayload);

fn outcome_score(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::Available { score, .. } | Outcome::ConfirmedNoLyrics { score } => score,
    }
}

/// 是否值得把 `best` 作为临时升级结果发布（逐字优先于 LRC，或同口径分数更高）。
fn should_emit_upgrade(published: Option<OnlineResult>, best: OnlineResult) -> bool {
    match published {
        None => true,
        Some(prev) => {
            (best.outcome.has_word_timing() && !prev.outcome.has_word_timing())
                || (best.outcome.has_word_timing() == prev.outcome.has_word_timing()
                    && outcome_score(best.outcome) > outcome_score(prev.outcome))
        }
    }
}

async fn attempt(
    providers: &[Box<dyn EngineProvider>],
    source: Source,
    request: &EngineRequest,
    line: &LineFilterOptions,
    budget: Duration,
    ticket: &Ticket,
) -> Option<Completed> {
    if ticket.is_cancelled() {
        return None;
    }
    let provider = providers.iter().find(|provider| provider.source() == source)?;
    let mut result = timeout(budget, provider.fetch(request, line, budget, ticket))
        .await
        .ok()??;
    if ticket.is_cancelled() {
        return None;
    }
    result.payload.score = result.score;
    result.payload.score_f32 = result.score as f32;
    let outcome = result.payload.outcome();
    Some((OnlineResult { source, outcome }, result.payload))
}

struct Coordinator<'a> {
    plan: OnlinePlan,
    providers: &'a [Box<dyn EngineProvider>],
    line: &'a LineFilterOptions,
    emit: &'a (dyn Fn(ResolvedPayload) + Send + Sync),
}

impl<'a> Coordinator<'a> {
    async fn default_fallback_online(
        &self,
        request: &EngineRequest,
        ticket: &Ticket,
        preferred_result: Option<Completed>,
        deadline: AsyncInstant,
        word_upgrade_only: bool,
    ) -> Option<Completed> {
        let mut completed = Vec::new();
        if let Some(result) = preferred_result {
            completed.push(result);
        }
        let sources: Vec<Source> = if word_upgrade_only {
            self.plan
                .sources
                .iter()
                .copied()
                .filter(|source| source.supports_word_timing())
                .collect()
        } else {
            self.plan.sources.clone()
        };
        if sources.is_empty() {
            return completed.into_iter().next();
        }
        let remaining = deadline.saturating_duration_since(AsyncInstant::now());
        let cap = if word_upgrade_only {
            WORD_UPGRADE_BUDGET
        } else {
            PER_SOURCE
        };
        // 优先源耗尽总预算时仍给备用阶段一次有界机会。
        let budget = if remaining.is_zero() { cap } else { cap.min(remaining) };
        let mut running: RaceFutures<'_, (Source, Option<Completed>)> =
            RaceFutures::new(sources.iter().map(|&source| {
                let fut = async move {
                    (
                        source,
                        attempt(self.providers, source, request, self.line, budget, ticket).await,
                    )
                };
                Box::pin(fut) as Pin<Box<dyn Future<Output = (Source, Option<Completed>)> + Send + '_>>
            }));
        let mut pending = sources;
        let mut published = word_upgrade_only
            .then(|| completed.first().map(|(result, _)| *result))
            .flatten();
        let mut race_deadline: Option<AsyncInstant> = None;
        loop {
            let next = if let Some(deadline) = race_deadline {
                tokio::time::timeout_at(deadline, running.next()).await.ok().flatten()
            } else {
                running.next().await
            };
            let Some(next) = next else { break };
            let (source, maybe_completed) = next;
            if let Some(pos) = pending.iter().position(|item| *item == source) {
                pending.swap_remove(pos);
            }
            if ticket.is_cancelled() {
                return None;
            }
            if let Some(item) = maybe_completed {
                let item_summary = item.0;
                completed.push(item);
                let summaries: Vec<_> = completed.iter().map(|(result, _)| *result).collect();
                if let Some(unbeatable) = self
                    .plan
                    .is_unbeatable_online(&summaries, &pending, &request.playback_source)
                {
                    return completed.into_iter().find(|(result, _)| *result == unbeatable);
                }
                if let Some(best) = arbitration::choose_online(&self.plan, &summaries, &request.playback_source)
                    && best.outcome.available()
                    && Some(best) != published
                    && should_emit_upgrade(published, best)
                {
                    if let Some((_, res)) = completed.iter().find(|(r, _)| *r == best) {
                        (self.emit)(res.clone());
                    }
                    published = Some(best);
                }
                if !word_upgrade_only
                    && race_deadline.is_none()
                    && item_summary.outcome.available()
                    && outcome_score(item_summary.outcome) >= arbitration::PREFERRED_MINIMUM_SCORE
                {
                    race_deadline = Some(AsyncInstant::now() + FALLBACK_RACE_AFTER_HIT);
                }
            }
        }
        let summaries: Vec<_> = completed.iter().map(|(result, _)| *result).collect();
        let selected = arbitration::choose_online(&self.plan, &summaries, &request.playback_source)?;
        completed.into_iter().find(|(result, _)| *result == selected)
    }

    async fn online(&self, request: &EngineRequest, ticket: &Ticket) -> Option<Completed> {
        let completed = match self.plan.rule {
            OnlineRule::Default => {
                let deadline = AsyncInstant::now() + DEFAULT_TOTAL;
                let mut preferred_result = None;
                let mut word_upgrade_only = false;
                if let Some(source) = self.plan.preferred
                    && let Some(result) = attempt(self.providers, source, request, self.line, PER_SOURCE, ticket).await
                {
                    if self.plan.accepts_preferred(result.0) {
                        return Some(result);
                    }
                    word_upgrade_only = self.plan.fast_publishable_preferred(result.0) && self.plan.prefer_word_by_word;
                    if word_upgrade_only {
                        (self.emit)(result.1.clone());
                    }
                    preferred_result = Some(result);
                }
                return self
                    .default_fallback_online(request, ticket, preferred_result, deadline, word_upgrade_only)
                    .await;
            }
            OnlineRule::Sequential => {
                let mut completed = Vec::new();
                for &source in &self.plan.sources {
                    if let Some(result) =
                        attempt(self.providers, source, request, self.line, MANUAL_PER_SOURCE, ticket).await
                    {
                        let available = result.0.outcome.available();
                        completed.push(result);
                        if available {
                            break;
                        }
                    }
                }
                completed
            }
            OnlineRule::ParallelOrdered => {
                let futures: Vec<_> = self
                    .plan
                    .sources
                    .iter()
                    .map(|&source| {
                        let fut = async move {
                            attempt(self.providers, source, request, self.line, MANUAL_PER_SOURCE, ticket).await
                        };
                        Box::pin(fut) as BoxFuture<'_, Option<Completed>>
                    })
                    .collect();
                collect_ordered(futures).await
            }
            OnlineRule::ParallelFirstAvailable => {
                let mut running: RaceFutures<'_, Option<Completed>> =
                    RaceFutures::new(self.plan.sources.iter().map(|&source| {
                        let fut = async move {
                            attempt(self.providers, source, request, self.line, MANUAL_PER_SOURCE, ticket).await
                        };
                        Box::pin(fut) as BoxFuture<'_, Option<Completed>>
                    }));
                let mut completed = Vec::new();
                while let Some(result) = running.next().await {
                    if let Some(result) = result {
                        let available = result.0.outcome.available();
                        completed.push(result);
                        if available {
                            break;
                        }
                    }
                }
                completed
            }
        };
        let summaries: Vec<_> = completed.iter().map(|(result, _)| *result).collect();
        let selected = arbitration::choose_online(&self.plan, &summaries, &request.playback_source)?;
        completed.into_iter().find(|(result, _)| *result == selected)
    }
}

async fn collect_ordered<'a>(futures: Vec<BoxFuture<'a, Option<Completed>>>) -> Vec<Completed> {
    let mut slots: Vec<Option<BoxFuture<'a, Option<Completed>>>> = futures.into_iter().map(Some).collect();
    let mut outputs: Vec<Option<Option<Completed>>> = (0..slots.len()).map(|_| None).collect();
    let mut next_idx = 0usize;
    let mut completed = Vec::new();
    std::future::poll_fn(|cx| {
        for (slot, output) in slots.iter_mut().zip(outputs.iter_mut()) {
            if let Some(fut) = slot.as_mut()
                && let std::task::Poll::Ready(value) = fut.as_mut().poll(cx)
            {
                *output = Some(value);
                *slot = None;
            }
        }
        while next_idx < outputs.len() {
            let Some(result) = outputs[next_idx].take() else {
                return std::task::Poll::Pending;
            };
            next_idx += 1;
            if let Some(result) = result {
                let available = result.0.outcome.available();
                completed.push(result);
                if available {
                    return std::task::Poll::Ready(());
                }
            }
        }
        std::task::Poll::Ready(())
    })
    .await;
    completed
}

fn local_payload(found: LocalMatch, request: &EngineRequest, line: &LineFilterOptions) -> ResolvedPayload {
    let score = found.score;
    let path_title = found
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut parsed = document_to_parsed(found.document);
    parsed.line_report = apply_line_filters(&mut parsed.lyrics, line);
    let has_word_timing = parsed.has_word_timing;
    ResolvedPayload {
        source: None,
        score,
        score_f32: score as f32,
        matched_title: if path_title.is_empty() {
            request.title.clone()
        } else {
            path_title
        },
        lyrics: parsed.lyrics,
        translations: parsed.translations,
        romanizations: parsed.romanizations,
        format: Some(parsed.format),
        content: parsed.content,
        has_word_timing,
        line_decisions: parsed.line_report.decisions,
        duration_ms: request.duration_ms.unwrap_or(0),
        netease_song_id: None,
        confirmed_no_lyrics: false,
        from_local: true,
    }
}

async fn run_engine(
    request: EngineRequest,
    line: &LineFilterOptions,
    settings: &EngineSettings,
    ticket: &Ticket,
    emit: &(dyn Fn(ResolvedPayload) + Send + Sync),
) -> Option<ResolvedPayload> {
    let registered = [Source::QqMusic, Source::NetEase, Source::Kugou, Source::SodaMusic];
    let mut plan = settings.plan(&registered);
    // AF `SourceSettings::online_plan` 不包含逐字优先开关；它由配置单独驱动。
    plan.prefer_word_by_word = settings.prefer_word_by_word;

    // 本地歌词库与在线并发扫描（目录/文件 IO 在阻塞线程池）。
    let local_task = if settings.local_mode != LocalMode::Disabled && !settings.local_roots.is_empty() {
        let roots = settings.local_roots.clone();
        let title = request.title.clone();
        let artist = request.artist.clone();
        let duration = request.duration_ms;
        let filter_info_lines = line.filter_credits;
        let ticket = ticket.clone();
        Some(tokio::task::spawn_blocking(move || {
            let options = ParseOptions {
                title: Some(&title),
                artist: Some(&artist),
                duration_ms: duration,
                filter_info_lines,
                hide_instrumental: false,
            };
            local::search(&roots, options, || ticket.is_cancelled()).ok().flatten()
        }))
    } else {
        None
    };

    let providers = build_providers();
    let coordinator = Coordinator {
        plan,
        providers: &providers,
        line,
        emit,
    };
    let online = coordinator.online(&request, ticket).await;

    let local_found = match local_task {
        Some(handle) => match timeout(LOCAL_TIMEOUT, handle).await {
            Ok(Ok(found)) => found,
            _ => None,
        },
        None => None,
    };
    let local_evidence = local_found.as_ref().map(LocalEvidence::from);
    let online_result = online.as_ref().map(|(result, _)| *result);
    match arbitration::choose_result(settings.local_mode, local_evidence, online_result) {
        Selection::Local => local_found.map(|found| local_payload(found, &request, line)),
        Selection::Online { result } => online.and_then(|(summary, payload)| (summary == result).then_some(payload)),
        Selection::TemporaryFailure => None,
    }
}

/// 同步入口：在当前线程（worker 的 tokio runtime 或单测的兜底 runtime）上跑一次 v2 取词。
pub(crate) fn fetch_lyrics_v2(
    request: &EngineRequest,
    line: &LineFilterOptions,
    settings: &EngineSettings,
    ticket: &Ticket,
    emit: &(dyn Fn(ResolvedPayload) + Send + Sync),
) -> Option<ResolvedPayload> {
    let fut = run_engine(request.clone(), line, settings, ticket, emit);
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(fut)),
        Err(_) => fallback_runtime().block_on(fut),
    }
}

fn fallback_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("meowody-lyrics-v2")
            .build()
            .expect("建 v2 取词兜底 tokio runtime")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_plan_default_enables_two_sources() {
        let settings = EngineSettings {
            enabled_source_ids: vec!["netease".into(), "qq".into()],
            priority_source_ids: Vec::new(),
            online_rule: OnlineRule::Default,
            prefer_word_by_word: true,
            local_roots: Vec::new(),
            local_mode: LocalMode::Disabled,
            retry_budget: 0,
        };
        let registered = [Source::QqMusic, Source::NetEase, Source::Kugou, Source::SodaMusic];
        let plan = settings.plan(&registered);
        assert_eq!(plan.preferred, Some(Source::QqMusic));
        assert_eq!(plan.sources, vec![Source::NetEase]);
    }

    #[test]
    fn engine_plan_manual_rule_uses_all_enabled_in_priority_order() {
        let settings = EngineSettings {
            enabled_source_ids: vec!["netease".into(), "qq".into(), "kugou".into(), "soda".into()],
            priority_source_ids: vec!["soda".into(), "kugou".into()],
            online_rule: OnlineRule::Sequential,
            prefer_word_by_word: true,
            local_roots: Vec::new(),
            local_mode: LocalMode::Disabled,
            retry_budget: 0,
        };
        let registered = [Source::QqMusic, Source::NetEase, Source::Kugou, Source::SodaMusic];
        let plan = settings.plan(&registered);
        assert_eq!(plan.preferred, None);
        assert_eq!(
            plan.sources,
            vec![Source::SodaMusic, Source::Kugou, Source::QqMusic, Source::NetEase]
        );
    }

    #[test]
    fn upgrade_gate_prefers_word_timing_and_higher_scores() {
        let lrc = OnlineResult {
            source: Source::QqMusic,
            outcome: Outcome::Available {
                score: 90,
                has_word_timing: false,
            },
        };
        let word = OnlineResult {
            source: Source::NetEase,
            outcome: Outcome::Available {
                score: 80,
                has_word_timing: true,
            },
        };
        assert!(should_emit_upgrade(Some(lrc), word));
        assert!(!should_emit_upgrade(Some(word), lrc));
        let higher = OnlineResult {
            source: Source::NetEase,
            outcome: Outcome::Available {
                score: 95,
                has_word_timing: false,
            },
        };
        assert!(should_emit_upgrade(Some(lrc), higher));
    }
}
