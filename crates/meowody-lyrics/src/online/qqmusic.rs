// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的 apps/af-runtime/src/lyrics/qqmusic.rs
//! QQ 音乐匿名搜索与取词（歌词升级 L2）。
//!
//! 新接口（逐字 XML）失败后按 songmid 请求旧接口，并按本轮剩余预算补取罗马音。
//! 所有请求均为匿名公开接口调用；`ROMA_COOKIE` 是 AF 沿用的匿名协议常量，不是用户凭据。

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout, timeout_at};

use crate::af_lyrics::arbitration::{PREFERRED_MINIMUM_SCORE, Source};
use crate::af_lyrics::online_metadata::search_queries;
use crate::af_lyrics::qqmusic::{
    SearchMatch, attach_romanization, extract_romanization, match_search, resolve_legacy, resolve_word_level,
};
use crate::af_lyrics::retrieval::{Resolution, Ticket};

use super::{
    Provider, ProviderFuture, ProviderMatch, ProviderRequest, cancelled, http_client, read_body, round_deadline,
    stage_budget, stage_deadline,
};

const SEARCH: &str = "https://u6.y.qq.com/cgi-bin/musicu.fcg";
const MUSICU: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";
const WORD_LEVEL: &str = "https://c.y.qq.com/qqmusic/fcgi-bin/lyric_download.fcg";
const LEGACY: &str = "https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg";
const SEARCH_BUDGET: Duration = Duration::from_secs(2);
const WORD_LEVEL_BUDGET: Duration = Duration::from_millis(2_500);
const LEGACY_BUDGET: Duration = Duration::from_millis(1_250);
const ROMA_MAX_WAIT: Duration = Duration::from_secs(6);
const ROMA_MIN_USEFUL_WAIT: Duration = Duration::from_millis(800);
const ROMA_RETURN_RESERVE: Duration = Duration::from_millis(250);
const ROMA_SESSION_TTL: Duration = Duration::from_secs(20 * 60);
const ROMA_USER_AGENT: &str = "okhttp/3.14.9";
/// 匿名协议常量（未登录态），不是用户 Cookie / 用户凭据；仅用于匿名罗马音接口。
const ROMA_COOKIE: &str = "tmeLoginType=-1;";
const REFERER: &str = "https://c.y.qq.com/";

#[derive(Clone)]
struct CachedSession {
    uid: String,
    sid: String,
    user_ip: String,
    fetched_at: Instant,
}

/// QQ 音乐提供器。
pub(crate) struct QqMusic {
    session: Mutex<Option<CachedSession>>,
}

impl Default for QqMusic {
    fn default() -> Self {
        Self {
            session: Mutex::new(None),
        }
    }
}

impl QqMusic {
    pub(crate) fn new() -> Self {
        Self::default()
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
            let payload = json!({
                "req_1": {
                    "module": "music.search.SearchCgiService",
                    "method": "DoSearchForQQMusicDesktop",
                    "param": { "num_per_page": 20, "page_num": 1, "query": term, "search_type": 0 }
                }
            });
            let query = client
                .post(SEARCH)
                .header("Referer", REFERER)
                .header("Content-Type", "application/json")
                .timeout(stage_budget(overall, SEARCH_BUDGET))
                .body(payload.to_string());
            let Ok(body) = timeout_at(deadline, send(query)).await else {
                break;
            };
            if cancelled(ticket) {
                return None;
            }
            let Some(candidate) = body
                .as_deref()
                .and_then(|body| match_search(body, &request.album, request.parse_options()))
            else {
                continue;
            };
            if candidate.score >= PREFERRED_MINIMUM_SCORE {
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
        candidate: &SearchMatch,
        request: &ProviderRequest,
        overall: Instant,
        ticket: &Ticket,
    ) -> Option<Resolution> {
        if cancelled(ticket) {
            return None;
        }
        let options = request.parse_options();
        let mut resolution = None;
        if let Some(id) = candidate.id {
            let query = client
                .post(WORD_LEVEL)
                .header("Referer", REFERER)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .timeout(stage_budget(overall, WORD_LEVEL_BUDGET))
                .body(format!("version=15&miniversion=82&lrctype=4&musicid={id}"));
            let deadline = stage_deadline(overall, WORD_LEVEL_BUDGET);
            let body = match timeout_at(deadline, send(query)).await {
                Ok(body) => {
                    if cancelled(ticket) {
                        return None;
                    }
                    body
                }
                // 逐字接口超时：尚可尝试 songmid 旧接口。
                Err(_) => None,
            };
            resolution = body.as_deref().and_then(|body| resolve_word_level(body, options));
        }
        if resolution.is_none()
            && let Some(mid) = candidate.mid.as_deref()
        {
            if cancelled(ticket) {
                return None;
            }
            let endpoint = legacy_url(mid)?;
            let query = client
                .get(endpoint)
                .header("Referer", REFERER)
                .timeout(stage_budget(overall, LEGACY_BUDGET));
            let deadline = stage_deadline(overall, LEGACY_BUDGET);
            let body = match timeout_at(deadline, send(query)).await {
                Ok(body) => {
                    if cancelled(ticket) {
                        return None;
                    }
                    body
                }
                Err(_) => None,
            };
            resolution = body.as_deref().and_then(|body| resolve_legacy(body, options));
        }

        let resolution = resolution?;
        let Resolution::Available(document) = resolution else {
            return Some(resolution);
        };
        let Some(id) = candidate.id else {
            return Some(Resolution::Available(document));
        };
        if cancelled(ticket) {
            return None;
        }
        // 罗马音是附加信息：只用本轮剩余预算，不够或超时则保留已解析的正文与译文。
        let wait = remaining_romanization_wait(overall);
        if wait < ROMA_MIN_USEFUL_WAIT {
            return Some(Resolution::Available(document));
        }
        match timeout(wait, self.fetch_romanization(client, id, request, wait, ticket)).await {
            Ok(Some(romanization)) => {
                if cancelled(ticket) {
                    return None;
                }
                let merged = attach_romanization(&document, romanization.as_bytes());
                Some(Resolution::Available(Arc::new(merged)))
            }
            _ => {
                if cancelled(ticket) {
                    None
                } else {
                    Some(Resolution::Available(document))
                }
            }
        }
    }

    async fn fetch_romanization(
        &self,
        client: &reqwest::Client,
        song_id: NonZeroU64,
        request: &ProviderRequest,
        wait: Duration,
        ticket: &Ticket,
    ) -> Option<String> {
        let session = self.get_session(client, wait, ticket).await?;
        if cancelled(ticket) {
            return None;
        }
        let payload = romanization_payload(song_id, request, &session);
        let body = self.post_musicu(client, &payload, wait, ticket).await?;
        if cancelled(ticket) {
            return None;
        }
        extract_romanization(&body)
    }

    async fn get_session(&self, client: &reqwest::Client, wait: Duration, ticket: &Ticket) -> Option<CachedSession> {
        let mut guard = self.session.lock().await;
        if cancelled(ticket) {
            return None;
        }
        if let Some(cached) = guard.as_ref()
            && cached.fetched_at.elapsed() < ROMA_SESSION_TTL
        {
            return Some(cached.clone());
        }
        let payload = json!({
            "comm": build_comm(None),
            "request": {
                "method": "GetSession",
                "module": "music.getSession.session",
                "param": { "caller": 0, "uid": "0", "vkey": 0 }
            }
        });
        let body = self.post_musicu(client, &payload, wait, ticket).await?;
        if cancelled(ticket) {
            return None;
        }
        let root: Value = serde_json::from_slice(&body).ok()?;
        if root.get("code").and_then(Value::as_i64).is_some_and(|code| code != 0)
            || root
                .pointer("/request/code")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
        {
            return None;
        }
        let session = root.pointer("/request/data/session")?;
        let fresh = CachedSession {
            uid: scalar_to_string(session.get("uid")?)?,
            sid: scalar_to_string(session.get("sid")?)?,
            user_ip: scalar_to_string(session.get("userip")?)?,
            fetched_at: Instant::now(),
        };
        *guard = Some(fresh.clone());
        Some(fresh)
    }

    async fn post_musicu(
        &self,
        client: &reqwest::Client,
        payload: &Value,
        wait: Duration,
        ticket: &Ticket,
    ) -> Option<Vec<u8>> {
        let query = client
            .post(MUSICU)
            // 匿名常量（未登录态）与匿名客户端 UA，不是用户凭据；不携带 Authorization。
            .header("Cookie", ROMA_COOKIE)
            .header("User-Agent", ROMA_USER_AGENT)
            .header("Content-Type", "application/json")
            .timeout(wait)
            .body(payload.to_string());
        let body = send(query).await?;
        if cancelled(ticket) {
            return None;
        }
        Some(body)
    }
}

/// 罗马音补取可等待时间：至多 [`ROMA_MAX_WAIT`]，并为本轮总预算保留 [`ROMA_RETURN_RESERVE`]。
fn remaining_romanization_wait(deadline: Instant) -> Duration {
    let remaining = deadline.saturating_duration_since(Instant::now());
    remaining.min(ROMA_MAX_WAIT).saturating_sub(ROMA_RETURN_RESERVE)
}

fn build_comm(session: Option<&CachedSession>) -> Value {
    let mut map = serde_json::Map::from_iter([
        ("ct".into(), json!(11)),
        ("cv".into(), json!("1003006")),
        ("v".into(), json!("1003006")),
        ("os_ver".into(), json!("15")),
        ("phonetype".into(), json!("24122RKC7C")),
        ("tmeAppID".into(), json!("qqmusiclight")),
        ("nettype".into(), json!("NETWORK_WIFI")),
        ("udid".into(), json!("0")),
    ]);
    if let Some(session) = session {
        map.insert("uid".into(), json!(session.uid));
        map.insert("sid".into(), json!(session.sid));
        map.insert("userip".into(), json!(session.user_ip));
    }
    Value::Object(map)
}

fn romanization_payload(song_id: NonZeroU64, request: &ProviderRequest, session: &CachedSession) -> Value {
    let interval = request.duration_ms.map_or(0, |ms| ms / 1_000);
    json!({
        "comm": build_comm(Some(session)),
        "request": {
            "method": "GetPlayLyricInfo",
            "module": "music.musichallSong.PlayLyricInfo",
            "param": {
                "albumName": crate::af_lyrics::base64::encode(request.album.as_bytes()),
                "singerName": crate::af_lyrics::base64::encode(request.artist.as_bytes()),
                "songName": crate::af_lyrics::base64::encode(request.title.as_bytes()),
                "songID": song_id.get(),
                "interval": interval,
                "crypt": 1,
                "ct": 19,
                "cv": 2111,
                "qrc": 1,
                "qrc_t": 0,
                "roma": 1,
                "roma_t": 0,
                "trans": 1,
                "trans_t": 0,
                "lrc_t": 0,
                "type": 0,
            }
        }
    })
}

fn legacy_url(mid: &str) -> Option<reqwest::Url> {
    let mut endpoint = reqwest::Url::parse(LEGACY).ok()?;
    endpoint.query_pairs_mut().extend_pairs([
        ("songmid", mid),
        ("g_tk", "5381"),
        ("format", "json"),
        ("loginUin", "0"),
        ("hostUin", "0"),
        ("inCharset", "utf8"),
        ("outCharset", "utf8"),
        ("notice", "0"),
        ("platform", "yqq"),
        ("needNewCode", "0"),
    ]);
    Some(endpoint)
}

fn scalar_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(num) => Some(num.to_string()),
        _ => None,
    }
}

async fn send(request: reqwest::RequestBuilder) -> Option<Vec<u8>> {
    let response = request.send().await.ok()?;
    read_body(response).await
}

impl Provider for QqMusic {
    fn source(&self) -> Source {
        Source::QqMusic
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
            let resolution = self.fetch_track(client, &candidate, request, overall, ticket).await?;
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

    fn session() -> CachedSession {
        CachedSession {
            uid: "123".into(),
            sid: "s1".into(),
            user_ip: "1.2.3.4".into(),
            fetched_at: Instant::now(),
        }
    }

    fn request() -> ProviderRequest {
        ProviderRequest {
            title: "Test Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_ms: Some(20_000),
            playback_source: "qqmusic".into(),
            filter_info_lines: true,
            hide_instrumental: false,
        }
    }

    #[test]
    fn remaining_romanization_wait_caps_and_reserves_return_headroom() {
        // 总预算充足时最多等 6 秒，但返回前预留 250ms。
        assert_eq!(
            remaining_romanization_wait(Instant::now() + Duration::from_secs(10)),
            ROMA_MAX_WAIT - ROMA_RETURN_RESERVE
        );
        // 剩余 900ms → 约 650ms（>= 600ms 且 < 800ms，低于最小可用等待则跳过）。
        let wait = remaining_romanization_wait(Instant::now() + Duration::from_millis(900));
        assert!(wait >= Duration::from_millis(550) && wait < Duration::from_millis(800));
        // 剩余 600ms → 约 350ms，不足最小可用等待（800ms）。
        let wait = remaining_romanization_wait(Instant::now() + Duration::from_millis(600));
        assert!(wait >= Duration::from_millis(250) && wait < ROMA_MIN_USEFUL_WAIT);
        // 已过截止时间 → 0，饱和不 panic。
        assert_eq!(
            remaining_romanization_wait(Instant::now() - Duration::from_secs(1)),
            Duration::ZERO
        );
    }

    #[test]
    fn build_comm_omits_session_fields_until_a_session_is_cached() {
        let anonymous = build_comm(None);
        assert_eq!(anonymous["tmeAppID"], json!("qqmusiclight"));
        assert!(anonymous.get("uid").is_none());
        assert!(anonymous.get("sid").is_none());
        assert!(anonymous.get("userip").is_none());

        let session = session();
        let with_session = build_comm(Some(&session));
        assert_eq!(with_session["uid"], json!("123"));
        assert_eq!(with_session["sid"], json!("s1"));
        assert_eq!(with_session["userip"], json!("1.2.3.4"));
    }

    #[test]
    fn romanization_payload_encodes_metadata_and_requests_roma() {
        let session = session();
        let song_id = NonZeroU64::new(5).unwrap();
        let payload = romanization_payload(song_id, &request(), &session);
        assert_eq!(payload["comm"]["sid"], json!("s1"));
        assert_eq!(payload["comm"]["uid"], json!("123"));
        assert_eq!(payload["request"]["method"], json!("GetPlayLyricInfo"));
        let param = &payload["request"]["param"];
        assert_eq!(param["songID"], json!(5));
        assert_eq!(param["interval"], json!(20));
        assert_eq!(param["roma"], json!(1));
        assert_eq!(param["songName"], json!(crate::af_lyrics::base64::encode(b"Test Song")));
        assert_eq!(param["singerName"], json!(crate::af_lyrics::base64::encode(b"Artist")));
        assert_eq!(param["albumName"], json!(crate::af_lyrics::base64::encode(b"Album")));
    }

    #[test]
    fn legacy_url_carries_songmid_and_anonymous_query_parameters() {
        let url = legacy_url("Track&Mid").unwrap();
        assert_eq!(url.host_str(), Some("c.y.qq.com"));
        assert_eq!(url.path(), "/lyric/fcgi-bin/fcg_query_lyric_new.fcg");
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(pairs.contains(&("songmid".into(), "Track&Mid".into())));
        assert!(pairs.contains(&("format".into(), "json".into())));
        assert!(pairs.contains(&("platform".into(), "yqq".into())));
        assert!(pairs.contains(&("loginUin".into(), "0".into())));
    }
}
