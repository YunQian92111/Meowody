// SPDX-License-Identifier: GPL-3.0-only
//! 在线歌词源（歌词升级 L2）：QQ / 酷狗 / 汽水的匿名 HTTPS 端点实现。
//!
//! 纯解析与候选打分已移植在 [`crate::af_lyrics`]（来源：AF-Desktop commit `4551aff`
//! 的 `crates/af-lyrics`）；本模块对应移植 `apps/af-runtime/src/lyrics/{qqmusic,kugou,soda}.rs`
//! 的网络编排，剥掉 AF 的 `ProxyClients`/代理池与 `tokio` 编排包装，改接本 crate 既有的
//! `reqwest` + Meowody 的分阶段预算与 `Ticket` 取消探针（不引入新 HTTP 客户端、不读进程内存/注册表）。

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::time::Instant;

use crate::af_lyrics::ParseOptions;
use crate::af_lyrics::arbitration::Source;
use crate::af_lyrics::retrieval::{Resolution, Ticket};

pub(crate) mod kugou;
pub(crate) mod qqmusic;
pub(crate) mod soda;

/// 匿名的单次取词请求（由协调器按来源克隆并附加预算/取消探针）。
#[derive(Debug, Clone)]
pub(crate) struct ProviderRequest {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u64>,
    /// 播放来源 AUMID（用于酷狗/汽水候选的播放源亲和）。
    pub playback_source: String,
    /// 是否过滤歌名/署名/版权等信息行（来自 Meowody 配置；关 = 保留全部信息行）。
    pub filter_info_lines: bool,
    /// 是否隐藏纯音乐提示（Meowody 产品裁决：提示行本身要显示，故恒为 false）。
    pub hide_instrumental: bool,
}

impl ProviderRequest {
    pub(crate) fn parse_options(&self) -> ParseOptions<'_> {
        ParseOptions {
            title: Some(&self.title),
            artist: Some(&self.artist),
            duration_ms: self.duration_ms,
            filter_info_lines: self.filter_info_lines,
            hide_instrumental: self.hide_instrumental,
        }
    }
}

/// 一个来源给出的候选结果：打分（0–100）与确定性结果。
pub(crate) struct ProviderMatch {
    pub score: u8,
    pub resolution: Resolution,
}

pub(crate) type ProviderFuture<'a> = Pin<Box<dyn Future<Output = Option<ProviderMatch>> + Send + 'a>>;

/// 在线来源提供器（对应 AF `coordinator::Provider`，去掉了代理策略）。
pub(crate) trait Provider: Send + Sync {
    #[allow(dead_code)] // 协调器目前按构造时的 Source 记账，保留 trait 自描述接口供后续调用。
    fn source(&self) -> Source;
    fn fetch<'a>(&'a self, request: &'a ProviderRequest, budget: Duration, ticket: &'a Ticket) -> ProviderFuture<'a>;
}

/// 进程内共享的匿名 HTTP 客户端（rustls + ring，无系统 TLS 依赖）。
///
/// 与 `sources.rs` 的客户端相互独立是为了让旧单源路径可以整体回退；两者都只读公开歌词接口，
/// 不带任何用户凭据、Cookie 或 Authorization。
pub(crate) fn http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    install_crypto_provider();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(3))
                .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| e.clone())
}

fn install_crypto_provider() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// 构造错误映射：HTTP 失败 → `None`（调用方按「本源没有结果」处理，不误定性为无歌词）。
pub(crate) async fn read_body(response: reqwest::Response) -> Option<Vec<u8>> {
    if !response.status().is_success() {
        return None;
    }
    response.bytes().await.ok().map(|b| b.to_vec())
}

/// 全流程结束（含取消）时使用的辅助：把 `Ticket` 检查包成布尔。
pub(crate) fn cancelled(ticket: &Ticket) -> bool {
    ticket.is_cancelled()
}

/// 本轮该来源的总预算截止时间（`now + budget`）。
pub(crate) fn round_deadline(budget: Duration) -> Instant {
    Instant::now() + budget
}

/// 内部阶段预算：阶段常量预算与总预算剩余量取较小值。
pub(crate) fn stage_budget(overall: Instant, cap: Duration) -> Duration {
    cap.min(overall.saturating_duration_since(Instant::now()))
}

/// 内部阶段截止时间：不晚于总预算截止时间，也不晚于 `now + cap`。
pub(crate) fn stage_deadline(overall: Instant, cap: Duration) -> Instant {
    overall.min(Instant::now() + cap)
}
