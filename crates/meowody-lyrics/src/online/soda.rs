// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的 apps/af-runtime/src/lyrics/soda.rs
//! 汽水音乐匿名 HTTPS 搜索与详情取词（歌词升级 L2）。
//!
//! 全部请求为匿名 GET，只携带公开接口所需的应用参数，不带 Cookie / Authorization；
//! 200 空响应按不可达/无结果处理，不误判为 ConfirmedNoLyrics。

use std::num::NonZeroU64;
use std::time::Duration;

use tokio::time::{Instant, timeout_at};

use crate::af_lyrics::arbitration::Source;
use crate::af_lyrics::online_metadata::search_queries;
use crate::af_lyrics::retrieval::Ticket;
use crate::af_lyrics::soda::{SearchMatch, match_search, resolve_detail};

use super::{
    Provider, ProviderFuture, ProviderMatch, ProviderRequest, cancelled, http_client, read_body, round_deadline,
    stage_budget, stage_deadline,
};

const SEARCH: &str = "https://api.qishui.com/luna/search/track";
const DETAIL: &str = "https://beta-luna.douyin.com/luna/h5/seo_track";
const SEARCH_BUDGET: Duration = Duration::from_secs(2);
const DETAIL_BUDGET: Duration = Duration::from_millis(2_500);

/// 汽水音乐提供器。
#[derive(Default)]
pub(crate) struct SodaMusic;

impl SodaMusic {
    pub(crate) fn new() -> Self {
        Self
    }

    async fn find_track(
        &self,
        client: &reqwest::Client,
        request: &ProviderRequest,
        overall: Instant,
        ticket: &Ticket,
    ) -> Option<SearchMatch> {
        let deadline = stage_deadline(overall, SEARCH_BUDGET);
        let mut best: Option<SearchMatch> = None;
        for term in search_queries(&request.title, &request.artist) {
            if cancelled(ticket) {
                return None;
            }
            let Some(endpoint) = search_url(&term) else {
                continue;
            };
            let wait = stage_budget(overall, SEARCH_BUDGET);
            let Ok(body) = timeout_at(deadline, get(client, endpoint, wait)).await else {
                break;
            };
            if cancelled(ticket) {
                return None;
            }
            let Some(candidate) = body
                .as_deref()
                .and_then(|body| match_search(body, &request.album, request.parse_options(), &request.playback_source))
            else {
                continue;
            };
            if candidate.meets_minimum() {
                return Some(candidate);
            }
            if best.as_ref().is_none_or(|current| candidate.score > current.score) {
                best = Some(candidate);
            }
        }
        best
    }
}

fn search_url(term: &str) -> Option<reqwest::Url> {
    let mut endpoint = reqwest::Url::parse(SEARCH).ok()?;
    endpoint.query_pairs_mut().extend_pairs([
        ("device_platform", "android"),
        ("aid", "386088"),
        ("cursor", "0"),
        ("count", "20"),
        ("q", term),
    ]);
    Some(endpoint)
}

fn detail_url(track_id: NonZeroU64) -> Option<reqwest::Url> {
    let mut endpoint = reqwest::Url::parse(DETAIL).ok()?;
    let track_id = track_id.to_string();
    endpoint
        .query_pairs_mut()
        .extend_pairs([("device_platform", "web"), ("track_id", track_id.as_str())]);
    Some(endpoint)
}

async fn get(client: &reqwest::Client, endpoint: reqwest::Url, wait: Duration) -> Option<Vec<u8>> {
    let response = client
        .get(endpoint)
        .header("Accept", "application/json")
        .timeout(wait)
        .send()
        .await
        .ok()?;
    // 汽水音乐受限或代理异常时可能返回 200 空响应，按不可达/无结果处理。
    read_body(response).await.filter(|body| !body.is_empty())
}

impl Provider for SodaMusic {
    fn source(&self) -> Source {
        Source::SodaMusic
    }

    fn fetch<'a>(&'a self, request: &'a ProviderRequest, budget: Duration, ticket: &'a Ticket) -> ProviderFuture<'a> {
        Box::pin(async move {
            if cancelled(ticket) {
                return None;
            }
            let client = http_client().ok()?;
            let overall = round_deadline(budget);
            let candidate = self.find_track(client, request, overall, ticket).await?;
            if cancelled(ticket) {
                return None;
            }
            let endpoint = detail_url(candidate.id)?;
            let deadline = stage_deadline(overall, DETAIL_BUDGET);
            let wait = stage_budget(overall, DETAIL_BUDGET);
            let body = timeout_at(deadline, get(client, endpoint, wait)).await.ok()??;
            if cancelled(ticket) {
                return None;
            }
            let resolution = resolve_detail(&body, candidate.id, request.parse_options())?;
            if cancelled(ticket) {
                return None;
            }
            Some(ProviderMatch {
                score: candidate.score,
                resolution,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query_pairs(url: &reqwest::Url) -> Vec<(String, String)> {
        url.query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    #[test]
    fn search_url_sends_only_application_parameters() {
        let url = search_url("Probe & Song Artist").unwrap();
        assert_eq!(url.host_str(), Some("api.qishui.com"));
        assert_eq!(url.path(), "/luna/search/track");
        assert_eq!(
            query_pairs(&url),
            vec![
                ("device_platform".into(), "android".into()),
                ("aid".into(), "386088".into()),
                ("cursor".into(), "0".into()),
                ("count".into(), "20".into()),
                ("q".into(), "Probe & Song Artist".into()),
            ]
        );
    }

    #[test]
    fn detail_url_carries_web_platform_and_selected_track_id() {
        let url = detail_url(NonZeroU64::new(42).unwrap()).unwrap();
        assert_eq!(url.host_str(), Some("beta-luna.douyin.com"));
        assert_eq!(url.path(), "/luna/h5/seo_track");
        assert_eq!(
            query_pairs(&url),
            vec![
                ("device_platform".into(), "web".into()),
                ("track_id".into(), "42".into()),
            ]
        );
    }
}
