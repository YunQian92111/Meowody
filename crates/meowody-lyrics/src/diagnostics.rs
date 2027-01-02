// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的 crates/af-contract/src/lyrics.rs
//! 歌词子系统的诊断契约：取词快照、源站测试结果与本地诊断文本渲染。
//!
//! 这里只描述本地状态：不采集遥测、不发起联网探测、不读取远程配置。
//! 结构字段与 AF-Desktop `af-contract/src/lyrics.rs` 保持一致，便于 fixture 与序列化互通；
//! Meowody 额外提供 [`WorkerHealth`]、[`SourceLatency`] 与 [`render_text`]。
#![allow(dead_code)]

use serde::{Deserialize, Serialize};

use crate::af_lyrics::{Content, Format};

/// 一次取词观测：当前曲目与状态。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    pub track: Option<Target>,
    pub state: State,
}

/// 当前曲目身份与请求代次。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Target {
    pub session_key: String,
    pub generation: u64,
}

/// 取词状态（与 AF `af_contract::lyrics::State` 对齐）。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum State {
    Disabled,
    Idle,
    Pending,
    WorkerBusy,
    Paused,
    CoolingDown {
        remaining_ms: u64,
    },
    Exhausted,
    Available {
        format: Format,
        content: Content,
        line_count: usize,
    },
    ConfirmedNoLyrics,
}

impl State {
    /// 诊断文本使用的中文状态描述。
    pub fn describe(&self) -> String {
        match self {
            Self::Disabled => "已关闭".to_owned(),
            Self::Idle => "空闲".to_owned(),
            Self::Pending => "等待取词结果".to_owned(),
            Self::WorkerBusy => "后台工作槽占用".to_owned(),
            Self::Paused => "已暂停（仅在播放中重试）".to_owned(),
            Self::CoolingDown { remaining_ms } => format!("冷却中（剩余 {remaining_ms} ms）"),
            Self::Exhausted => "重试次数已耗尽".to_owned(),
            Self::Available {
                format,
                content,
                line_count,
            } => format!(
                "可用（格式={}，内容={}，行数={line_count}）",
                format_label(*format),
                content_label(*content)
            ),
            Self::ConfirmedNoLyrics => "已确认无歌词".to_owned(),
        }
    }
}

/// 单个歌词源的探测结果（与 AF `af_contract::lyrics::SourceTestResult` 对齐）。
///
/// Meowody 无代理，`used_proxy` 恒为 `false`；保留该字段以兼容 AF 的序列化格式，
/// 反序列化时缺省按 `false` 处理。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceTestResult {
    pub source_id: String,
    pub reachable: bool,
    #[serde(default)]
    pub used_proxy: bool,
    pub latency_ms: u64,
    pub detail: Option<String>,
}

/// 歌词工作线程的本地健康快照（Meowody 扩展）。
///
/// 默认值表示「尚未采集到健康信息」（`alive=false`）。
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkerHealth {
    /// 歌词工作线程是否存活。
    pub alive: bool,
    /// 是否正在检索。
    pub busy: bool,
    /// 已完成检索次数。
    pub completed: u64,
    /// 连续失败次数（对应取词退避的尝试计数，0 表示当前没有失败记录）。
    pub consecutive_failures: u8,
    /// 最近一次跳过检索的原因（对应 `LyricsRequest::skip_reason()`）。
    pub skip_reason: Option<String>,
    /// 最近一次失败原因。
    pub last_error: Option<String>,
}

/// 单个歌词源的延迟与失败累计（Meowody 扩展，仅本地展示，不做联网探测）。
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceLatency {
    pub source_id: String,
    pub reachable: bool,
    pub latency_ms: u64,
    pub failures: u64,
    pub last_error: Option<String>,
}

/// 把取词快照、工作线程健康与源站测试结果渲染为中文多行诊断文本。
///
/// 每行以 `\r\n` 结尾（Win32 多行 `EDIT` 只识别 `\r\n`，与 `meowody-app` 的
/// `diagnostics_text()` 约定一致），可直接追加到诊断摘要或导出文件中。
/// 输出只包含传入的本地状态，不触发任何网络请求。
pub fn render_text(snapshot: &Snapshot, health: &WorkerHealth, sources: &[SourceTestResult]) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("歌词取词：{}", snapshot.state.describe()));
    lines.push(match &snapshot.track {
        Some(target) => format!("当前曲目：{}（请求代次 {}）", target.session_key, target.generation),
        None => "当前曲目：<无>".to_owned(),
    });
    lines.push(format!(
        "歌词工作线程：线程={}，检索中={}，已完成={}，连续失败={}",
        if health.alive { "运行中" } else { "已停止" },
        if health.busy { "是" } else { "否" },
        health.completed,
        health.consecutive_failures,
    ));
    lines.push(format!(
        "  跳过原因：{}，最近错误：{}",
        non_empty(health.skip_reason.as_deref()),
        non_empty(health.last_error.as_deref()),
    ));
    if sources.is_empty() {
        lines.push("源站测试：<无>".to_owned());
    } else {
        lines.push("源站测试：".to_owned());
        for source in sources {
            let mut line = format!(
                "  {}：{}，延迟 {} ms",
                source.source_id,
                if source.reachable { "可达" } else { "不可达" },
                source.latency_ms,
            );
            if let Some(detail) = non_empty_opt(source.detail.as_deref()) {
                line.push_str(&format!("，详情：{detail}"));
            }
            lines.push(line);
        }
    }
    let mut text = lines.join("\r\n");
    text.push_str("\r\n");
    text
}

fn non_empty(text: Option<&str>) -> &str {
    non_empty_opt(text).unwrap_or("<无>")
}

fn non_empty_opt(text: Option<&str>) -> Option<&str> {
    text.filter(|value| !value.trim().is_empty())
}

fn format_label(format: Format) -> &'static str {
    match format {
        Format::Lrc => "lrc",
        Format::Srt => "srt",
        Format::Ass => "ass",
        Format::Yrc => "yrc",
        Format::Qrc => "qrc",
        Format::Krc => "krc",
        Format::LyricifyLines => "lyricify_lines",
        Format::LyricifySyllable => "lyricify_syllable",
        Format::Ttml => "ttml",
    }
}

fn content_label(content: Content) -> &'static str {
    match content {
        Content::Lyrics => "正文",
        Content::CreditsOnly => "仅署名",
        Content::Instrumental => "纯音乐",
        Content::ConfirmedNoLyrics => "确认无歌词",
        Content::Missing => "缺失",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_serializes_with_af_status_tags() {
        let snapshot = Snapshot {
            track: Some(Target {
                session_key: "cloudmusic.exe#42".into(),
                generation: 7,
            }),
            state: State::CoolingDown { remaining_ms: 1500 },
        };
        let value = serde_json::to_value(&snapshot).expect("snapshot 序列化");
        assert_eq!(value["state"]["status"], "cooling_down");
        assert_eq!(value["state"]["remaining_ms"], 1500);
        assert_eq!(value["track"]["session_key"], "cloudmusic.exe#42");
        assert_eq!(value["track"]["generation"], 7);
        let restored: Snapshot = serde_json::from_value(value).expect("snapshot 反序列化");
        assert_eq!(restored, snapshot);

        let available = State::Available {
            format: Format::Lrc,
            content: Content::Lyrics,
            line_count: 12,
        };
        let value = serde_json::to_value(&available).expect("available 序列化");
        assert_eq!(value["status"], "available");
        assert_eq!(value["format"], "lrc");
        assert_eq!(value["content"], "lyrics");
        assert_eq!(value["line_count"], 12);
        let restored: State = serde_json::from_value(value).expect("available 反序列化");
        assert_eq!(restored, available);

        for (state, status) in [
            (State::Disabled, "disabled"),
            (State::Idle, "idle"),
            (State::Pending, "pending"),
            (State::WorkerBusy, "worker_busy"),
            (State::Paused, "paused"),
            (State::Exhausted, "exhausted"),
            (State::ConfirmedNoLyrics, "confirmed_no_lyrics"),
        ] {
            let value = serde_json::to_value(&state).expect("state 序列化");
            assert_eq!(value["status"], status);
            let restored: State = serde_json::from_value(value).expect("state 反序列化");
            assert_eq!(restored, state);
        }
    }

    #[test]
    fn source_test_result_keeps_used_proxy_compatible_with_af() {
        let result: SourceTestResult = serde_json::from_str(
            r#"{"source_id":"netease","reachable":true,"used_proxy":false,"latency_ms":123,"detail":null}"#,
        )
        .expect("AF 形状反序列化");
        assert!(!result.used_proxy);
        assert_eq!(result.latency_ms, 123);
        let value = serde_json::to_value(&result).expect("序列化");
        assert_eq!(value["used_proxy"], false);
        assert_eq!(value["source_id"], "netease");

        // 省略 used_proxy 时按 Meowody 无代理语义默认为 false。
        let omitted: SourceTestResult =
            serde_json::from_str(r#"{"source_id":"qqmusic","reachable":false,"latency_ms":2000,"detail":"HTTP 503"}"#)
                .expect("省略 used_proxy 反序列化");
        assert!(!omitted.used_proxy);
        assert_eq!(omitted.detail.as_deref(), Some("HTTP 503"));
    }

    #[test]
    fn render_text_reports_state_health_and_sources_in_chinese() {
        let snapshot = Snapshot {
            track: Some(Target {
                session_key: "cloudmusic.exe#42".into(),
                generation: 3,
            }),
            state: State::CoolingDown { remaining_ms: 1500 },
        };
        let health = WorkerHealth {
            alive: true,
            busy: false,
            completed: 12,
            consecutive_failures: 2,
            skip_reason: None,
            last_error: Some("timeout".into()),
        };
        let sources = vec![
            SourceTestResult {
                source_id: "netease".into(),
                reachable: true,
                used_proxy: false,
                latency_ms: 120,
                detail: None,
            },
            SourceTestResult {
                source_id: "qqmusic".into(),
                reachable: false,
                used_proxy: false,
                latency_ms: 2000,
                detail: Some("HTTP 503".into()),
            },
        ];
        let text = render_text(&snapshot, &health, &sources);
        assert!(text.ends_with("\r\n"), "行尾必须是 \\r\\n：{text:?}");
        assert!(text.lines().all(|line| !line.ends_with('\r')));
        assert!(text.contains("歌词取词：冷却中（剩余 1500 ms）"));
        assert!(text.contains("当前曲目：cloudmusic.exe#42（请求代次 3）"));
        assert!(text.contains("歌词工作线程：线程=运行中，检索中=否，已完成=12，连续失败=2"));
        assert!(text.contains("跳过原因：<无>，最近错误：timeout"));
        assert!(text.contains("netease：可达，延迟 120 ms"));
        assert!(text.contains("qqmusic：不可达，延迟 2000 ms，详情：HTTP 503"));
    }

    #[test]
    fn render_text_covers_every_state_label() {
        let health = WorkerHealth::default();
        let cases = [
            (State::Disabled, "已关闭"),
            (State::Idle, "空闲"),
            (State::Pending, "等待取词结果"),
            (State::WorkerBusy, "后台工作槽占用"),
            (State::Paused, "已暂停（仅在播放中重试）"),
            (State::Exhausted, "重试次数已耗尽"),
            (State::ConfirmedNoLyrics, "已确认无歌词"),
            (
                State::Available {
                    format: Format::Ttml,
                    content: Content::CreditsOnly,
                    line_count: 4,
                },
                "可用（格式=ttml，内容=仅署名，行数=4）",
            ),
        ];
        for (state, expected) in cases {
            let text = render_text(&Snapshot { track: None, state }, &health, &[]);
            assert!(
                text.contains(&format!("歌词取词：{expected}")),
                "缺少状态描述：{expected}\n{text}"
            );
        }
    }

    #[test]
    fn render_text_handles_missing_track_health_and_sources() {
        let text = render_text(
            &Snapshot {
                track: None,
                state: State::Idle,
            },
            &WorkerHealth::default(),
            &[],
        );
        assert!(text.contains("当前曲目：<无>"));
        assert!(text.contains("歌词工作线程：线程=已停止，检索中=否，已完成=0，连续失败=0"));
        assert!(text.contains("源站测试：<无>"));
        assert!(text.contains("跳过原因：<无>，最近错误：<无>"));
        // 仅本地状态渲染，不包含任何代理/远程配置语义。
        assert!(!text.contains("代理"));
    }

    #[test]
    fn worker_health_and_source_latency_round_trip_as_json() {
        let health = WorkerHealth {
            alive: true,
            busy: true,
            completed: 5,
            consecutive_failures: 3,
            skip_reason: Some("disabled".into()),
            last_error: Some("timeout".into()),
        };
        let value = serde_json::to_value(&health).expect("health 序列化");
        let restored: WorkerHealth = serde_json::from_value(value).expect("health 反序列化");
        assert_eq!(restored, health);

        let latency = SourceLatency {
            source_id: "netease".into(),
            reachable: false,
            latency_ms: 2000,
            failures: 4,
            last_error: Some("timeout".into()),
        };
        let value = serde_json::to_value(&latency).expect("latency 序列化");
        let restored: SourceLatency = serde_json::from_value(value).expect("latency 反序列化");
        assert_eq!(restored, latency);
    }
}
