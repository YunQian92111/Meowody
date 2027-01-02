// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的 apps/af-runtime/src/lyrics/kugou.rs
//! 酷狗音乐匿名 HTTPS 曲目搜索、歌词候选查询与 KRC 下载（歌词升级 L2）。
//!
//! 全部请求为匿名 GET，只携带公开接口所需的应用参数，不带 Cookie / Authorization。

use std::time::Duration;

use tokio::time::{Instant, timeout_at};

use crate::af_lyrics::arbitration::Source;
use crate::af_lyrics::kugou::{Candidate, SearchMatch, choose_candidate, match_search, resolve_download};
use crate::af_lyrics::online_metadata::search_queries;
use crate::af_lyrics::retrieval::{Resolution, Ticket};

use super::{
    Provider, ProviderFuture, ProviderMatch, ProviderRequest, cancelled, http_client, read_body, round_deadline,
    stage_budget, stage_deadline,
};

const SEARCH: &str = "https://songsearch.kugou.com/song_search_v2";
const CANDIDATES: &str = "https://lyrics.kugou.com/search";
const DOWNLOAD: &str = "https://lyrics.kugou.com/download";
const SEARCH_BUDGET: Duration = Duration::from_secs(2);
const LYRIC_STEP_BUDGET: Duration = Duration::from_millis(1_350);

/// 酷狗音乐提供器。
#[derive(Default)]
pub(crate) struct Kugou;

impl Kugou {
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

    async fn fetch_track(
        &self,
        client: &reqwest::Client,
        hash: &str,
        request: &ProviderRequest,
        overall: Instant,
        ticket: &Ticket,
    ) -> Option<Resolution> {
        if cancelled(ticket) {
            return None;
        }
        let endpoint = candidates_url(request, hash)?;
        let deadline = stage_deadline(overall, LYRIC_STEP_BUDGET);
        let wait = stage_budget(overall, LYRIC_STEP_BUDGET);
        let body = timeout_at(deadline, get(client, endpoint, wait)).await.ok()??;
        if cancelled(ticket) {
            return None;
        }
        match choose_candidate(&body, request.duration_ms)? {
            Candidate::ConfirmedNoLyrics => Some(Resolution::ConfirmedNoLyrics),
            Candidate::Download { id, access_key } => {
                let endpoint = download_url(&id, &access_key)?;
                let deadline = stage_deadline(overall, LYRIC_STEP_BUDGET);
                let wait = stage_budget(overall, LYRIC_STEP_BUDGET);
                let body = timeout_at(deadline, get(client, endpoint, wait)).await.ok()??;
                if cancelled(ticket) {
                    return None;
                }
                resolve_download(&body, request.parse_options())
            }
        }
    }
}

fn search_url(term: &str) -> Option<reqwest::Url> {
    let mut endpoint = reqwest::Url::parse(SEARCH).ok()?;
    endpoint.query_pairs_mut().extend_pairs([
        ("keyword", term),
        ("page", "1"),
        ("pagesize", "20"),
        ("platform", "WebFilter"),
    ]);
    Some(endpoint)
}

fn candidates_url(request: &ProviderRequest, hash: &str) -> Option<reqwest::Url> {
    let keyword = format!("{} {}", request.title.trim(), request.artist.trim());
    let mut endpoint = reqwest::Url::parse(CANDIDATES).ok()?;
    {
        let mut query = endpoint.query_pairs_mut();
        query.extend_pairs([
            ("ver", "1"),
            ("man", "yes"),
            ("client", "pc"),
            ("keyword", keyword.as_str()),
            ("hash", hash),
        ]);
        if let Some(duration) = request.duration_ms.filter(|&ms| ms > 0) {
            query.append_pair("duration", &duration.to_string());
        }
    }
    Some(endpoint)
}

fn download_url(id: &str, access_key: &str) -> Option<reqwest::Url> {
    let mut endpoint = reqwest::Url::parse(DOWNLOAD).ok()?;
    endpoint.query_pairs_mut().extend_pairs([
        ("ver", "1"),
        ("client", "pc"),
        ("id", id),
        ("accesskey", access_key),
        ("fmt", "krc"),
        ("charset", "utf8"),
    ]);
    Some(endpoint)
}

async fn get(client: &reqwest::Client, endpoint: reqwest::Url, wait: Duration) -> Option<Vec<u8>> {
    let response = client.get(endpoint).timeout(wait).send().await.ok()?;
    read_body(response).await
}

impl Provider for Kugou {
    fn source(&self) -> Source {
        Source::Kugou
    }

    fn fetch<'a>(&'a self, request: &'a ProviderRequest, budget: Duration, ticket: &'a Ticket) -> ProviderFuture<'a> {
        Box::pin(async move {
            if cancelled(ticket) {
                return None;
            }
            let client = http_client().ok()?;
            let overall = round_deadline(budget);
            let matched = self.find_track(client, request, overall, ticket).await?;
            if cancelled(ticket) {
                return None;
            }
            let resolution = self
                .fetch_track(client, &matched.hash, request, overall, ticket)
                .await?;
            if cancelled(ticket) {
                return None;
            }
            Some(ProviderMatch {
                score: matched.score,
                resolution,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(duration_ms: Option<u64>) -> ProviderRequest {
        ProviderRequest {
            title: "Probe & Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_ms,
            playback_source: "kugou".into(),
            filter_info_lines: true,
            hide_instrumental: false,
        }
    }

    fn query_pairs(url: &reqwest::Url) -> Vec<(String, String)> {
        url.query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    }

    #[test]
    fn search_url_sends_only_application_parameters_and_encodes_keyword() {
        let url = search_url("Probe & Song Artist").unwrap();
        assert_eq!(url.host_str(), Some("songsearch.kugou.com"));
        assert_eq!(url.path(), "/song_search_v2");
        assert_eq!(
            query_pairs(&url),
            vec![
                ("keyword".into(), "Probe & Song Artist".into()),
                ("page".into(), "1".into()),
                ("pagesize".into(), "20".into()),
                ("platform".into(), "WebFilter".into()),
            ]
        );
    }

    #[test]
    fn candidates_url_carries_hash_trimmed_keyword_and_positive_duration() {
        let url = candidates_url(&request(Some(120_000)), "A1B2").unwrap();
        assert_eq!(url.host_str(), Some("lyrics.kugou.com"));
        assert_eq!(url.path(), "/search");
        let pairs = query_pairs(&url);
        assert!(pairs.contains(&("hash".into(), "A1B2".into())));
        assert!(pairs.contains(&("keyword".into(), "Probe & Song Artist".into())));
        assert!(pairs.contains(&("duration".into(), "120000".into())));
        assert!(pairs.contains(&("ver".into(), "1".into())));
        assert!(pairs.contains(&("man".into(), "yes".into())));
        assert!(pairs.contains(&("client".into(), "pc".into())));

        // 无时长或 0 时长时不传 duration。
        for missing in [None, Some(0)] {
            let pairs = query_pairs(&candidates_url(&request(missing), "A1B2").unwrap());
            assert!(pairs.iter().all(|(key, _)| key != "duration"));
        }
    }

    #[test]
    fn download_url_carries_id_access_key_and_krc_format() {
        let url = download_url("second", "a+b&c").unwrap();
        assert_eq!(url.host_str(), Some("lyrics.kugou.com"));
        assert_eq!(url.path(), "/download");
        let pairs = query_pairs(&url);
        assert!(pairs.contains(&("id".into(), "second".into())));
        assert!(pairs.contains(&("accesskey".into(), "a+b&c".into())));
        assert!(pairs.contains(&("fmt".into(), "krc".into())));
        assert!(pairs.contains(&("charset".into(), "utf8".into())));
    }
}
