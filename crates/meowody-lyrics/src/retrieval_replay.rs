// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的 apps/af-cli/src/lyrics/retrieval_replay.rs
//! 检索状态机（[`crate::af_lyrics::retrieval::Retrieval`]）的 JSON fixture 确定性回放。
//!
//! 与 AF CLI 的差异：
//! - 不写 stdout、不返回 `std::process::ExitCode`，而是返回可序列化的 [`ReplayReport`]；
//! - 增补 `provisional` 动作，用于覆盖 `Retrieval::update_provisional` 的暂定结果发布；
//! - fixture 非法时以 `Err(String)` 返回给调用方，而不是直接终止进程。
#![allow(dead_code)]

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::af_lyrics::retrieval::{Decision, Resolution, Retrieval, Ticket, TrackKey};

/// 回放 fixture：`{ "case_id": "...", "retrieval_steps": [ ... ] }`。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    case_id: String,
    retrieval_steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Select {
        track: Option<Track>,
    },
    Poll {
        now_ms: u64,
        playing: bool,
        expected: Poll,
    },
    Complete {
        now_ms: u64,
        ticket: String,
        result: Completion,
        accepted: bool,
    },
    /// Meowody 扩展：以当前有效 ticket 发布临时结果（`Retrieval::update_provisional`）。
    Provisional {
        ticket: String,
        result: Completion,
        accepted: bool,
    },
    ClearCache,
    SettingsChanged,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Track {
    session: String,
    source: String,
    title: String,
    artist: String,
    album: String,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Poll {
    Idle,
    Start { ticket: String },
    Pending,
    Paused,
    CoolingDown { remaining_ms: u64 },
    Exhausted,
    Available { end_ms: u64 },
    ConfirmedNoLyrics,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Completion {
    Available {
        lyrics: String,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    ConfirmedNoLyrics,
    TemporaryFailure,
}

/// 单份 fixture 的回放结果，可直接序列化为 JSON。
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ReplayReport {
    pub case_id: String,
    /// 所有步骤的期望是否都一致。
    pub ok: bool,
    /// 实际执行的步骤数（首个不一致处即停止）。
    pub steps: usize,
    /// 第一处不一致：`{"step": n, "difference": {...}}`；全部通过时为 `None`。
    pub mismatch: Option<serde_json::Value>,
}

/// 解析并回放一份检索 fixture（JSON 文本）。
///
/// - fixture 结构非法、`case_id` 缺失、步骤为空、ticket 标签重复或未知、歌词无法解析时返回 `Err`；
/// - 回放完成但期望不一致时返回 `Ok(ReplayReport { ok: false, .. })`，首处不一致记录在 `mismatch`。
pub fn run_fixture_str(json_text: &str) -> Result<ReplayReport, String> {
    let fixture: Fixture = serde_json::from_str(json_text).map_err(|error| format!("invalid fixture: {error}"))?;
    run_fixture(fixture)
}

fn run_fixture(fixture: Fixture) -> Result<ReplayReport, String> {
    let Fixture {
        case_id,
        retrieval_steps,
    } = fixture;
    if case_id.trim().is_empty() {
        return Err("missing case ID".to_owned());
    }
    if retrieval_steps.is_empty() {
        return Err("missing retrieval steps".to_owned());
    }
    let mut retrieval = Retrieval::default();
    let mut tickets: HashMap<String, Ticket> = HashMap::new();
    let mut mismatch = None;
    let mut steps = 0usize;
    for (index, step) in retrieval_steps.into_iter().enumerate() {
        steps = index + 1;
        let difference = match step {
            Step::Select { track } => {
                retrieval.select(track.map(|track| {
                    TrackKey::new(&track.session, &track.source, &track.title, &track.artist, &track.album)
                }));
                None
            }
            Step::Poll {
                now_ms,
                playing,
                expected,
            } => {
                let actual = match retrieval.poll(now_ms, playing) {
                    Decision::Idle => Poll::Idle,
                    Decision::Start(ticket) => {
                        let label = if let Poll::Start { ticket: label } = &expected {
                            if label.trim().is_empty() || tickets.insert(label.clone(), ticket).is_some() {
                                return Err("empty or duplicate request ticket".to_owned());
                            }
                            label.clone()
                        } else {
                            String::new()
                        };
                        Poll::Start { ticket: label }
                    }
                    Decision::Pending => Poll::Pending,
                    Decision::Paused => Poll::Paused,
                    Decision::CoolingDown { remaining_ms } => Poll::CoolingDown { remaining_ms },
                    Decision::Exhausted => Poll::Exhausted,
                    Decision::Cached(Resolution::Available(document)) => Poll::Available {
                        end_ms: document.lines.last().expect("available timeline has lines").end_ms,
                    },
                    Decision::Cached(Resolution::ConfirmedNoLyrics) => Poll::ConfirmedNoLyrics,
                };
                (actual != expected).then(|| json!({ "expected": expected, "actual": actual }))
            }
            Step::Complete {
                now_ms,
                ticket,
                result,
                accepted,
            } => {
                let ticket = tickets
                    .get(&ticket)
                    .ok_or_else(|| "unknown request ticket".to_owned())?;
                let result = completion_resolution(result)?;
                let actual = retrieval.complete(ticket, result, now_ms);
                (actual != accepted).then(|| json!({ "expected_accepted": accepted, "actual_accepted": actual }))
            }
            Step::Provisional {
                ticket,
                result,
                accepted,
            } => {
                let ticket = tickets
                    .get(&ticket)
                    .ok_or_else(|| "unknown request ticket".to_owned())?;
                let Some(resolution) = completion_resolution(result)? else {
                    return Err("provisional result requires a resolution".to_owned());
                };
                let actual = retrieval.update_provisional(ticket, resolution);
                (actual != accepted).then(|| json!({ "expected_accepted": accepted, "actual_accepted": actual }))
            }
            Step::ClearCache => {
                retrieval.clear_cache();
                None
            }
            Step::SettingsChanged => {
                retrieval.settings_changed();
                None
            }
        };
        if let Some(difference) = difference {
            mismatch = Some(json!({ "step": steps, "difference": difference }));
            break;
        }
    }
    let ok = mismatch.is_none();
    Ok(ReplayReport {
        case_id,
        ok,
        steps,
        mismatch,
    })
}

/// 把 fixture 里的完成结果转换成 `Retrieval::complete` 的入参。
/// `TemporaryFailure` 对应 `None`，其余必须构造出确定的 `Resolution`。
fn completion_resolution(result: Completion) -> Result<Option<Resolution>, String> {
    match result {
        Completion::Available { lyrics, duration_ms } => {
            let document = crate::af_lyrics::parse(lyrics.as_bytes(), None, None, duration_ms)
                .map_err(|error| error.to_string())?;
            let Some(resolution @ Resolution::Available(_)) = Resolution::from_document(document) else {
                return Err("available result requires a lyric timeline".to_owned());
            };
            Ok(Some(resolution))
        }
        Completion::ConfirmedNoLyrics => Ok(Some(Resolution::ConfirmedNoLyrics)),
        Completion::TemporaryFailure => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn fixture_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("fixtures")
            .join("replay")
    }

    fn fixture_paths() -> Vec<PathBuf> {
        let dir = fixture_dir();
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap_or_else(|error| panic!("读取回放 fixture 目录失败 {}：{error}", dir.display()))
            .map(|entry| entry.expect("读取 fixture 目录项").path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn replay_fixtures_all_pass() {
        let paths = fixture_paths();
        assert!(paths.len() >= 3, "至少需要 3 份回放 fixture，实际 {} 份", paths.len());
        for path in paths {
            let text =
                std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("读取 {} 失败：{error}", path.display()));
            let report = run_fixture_str(&text).unwrap_or_else(|error| panic!("{} 回放出错：{error}", path.display()));
            assert!(
                report.ok,
                "{}（{}）回放不一致：{:?}",
                path.file_name().and_then(|name| name.to_str()).unwrap_or("<未知>"),
                report.case_id,
                report.mismatch
            );
            assert!(report.steps > 0, "{} 未执行任何步骤", path.display());
            assert!(report.mismatch.is_none());
        }
    }

    #[test]
    fn fixture_files_cover_required_scenarios() {
        let names: Vec<String> = fixture_paths()
            .iter()
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()).map(str::to_owned))
            .collect();
        for required in [
            "backoff_exhaustion.json",
            "pause_resume_cache.json",
            "provisional_upgrade.json",
        ] {
            assert!(
                names.iter().any(|name| name == required),
                "缺少 fixture：{required}（现有 {names:?}）"
            );
        }
    }

    #[test]
    fn invalid_fixture_shapes_are_rejected() {
        assert_eq!(
            run_fixture_str(r#"{"case_id":"empty","retrieval_steps":[]}"#),
            Err("missing retrieval steps".to_owned())
        );
        assert_eq!(
            run_fixture_str(r#"{"case_id":"   ","retrieval_steps":[{"action":"clear_cache"}]}"#),
            Err("missing case ID".to_owned())
        );
        let error = run_fixture_str(r#"{"case_id":"bad-json""#).expect_err("坏 JSON 必须报错");
        assert!(error.starts_with("invalid fixture: "), "错误前缀不对：{error}");
        let error = run_fixture_str(r#"{"case_id":"unknown-action","retrieval_steps":[{"action":"bogus"}]}"#)
            .expect_err("未知 action 必须报错");
        assert!(error.starts_with("invalid fixture: "), "错误前缀不对：{error}");
        let error =
            run_fixture_str(r#"{"case_id":"unknown-field","retrieval_steps":[{"action":"clear_cache"}],"extra":1}"#)
                .expect_err("顶层未知字段必须报错");
        assert!(error.starts_with("invalid fixture: "), "错误前缀不对：{error}");
        let error = run_fixture_str(
            r#"{"case_id":"unknown-field","retrieval_steps":[{"action":"poll","now_ms":0,"playing":true,"expected":{"status":"cooling_down","remaining_ms":1,"bogus":2}}]}"#,
        )
        .expect_err("期望状态中的未知字段必须报错");
        assert!(error.starts_with("invalid fixture: "), "错误前缀不对：{error}");
    }

    #[test]
    fn duplicate_ticket_label_is_rejected() {
        let fixture = r#"{
            "case_id": "duplicate-ticket",
            "retrieval_steps": [
                {"action": "select", "track": {"session": "s", "source": "src", "title": "t", "artist": "a", "album": "al"}},
                {"action": "poll", "now_ms": 0, "playing": true, "expected": {"status": "start", "ticket": "t1"}},
                {"action": "complete", "now_ms": 10, "ticket": "t1", "result": {"status": "temporary_failure"}, "accepted": true},
                {"action": "poll", "now_ms": 3000, "playing": true, "expected": {"status": "start", "ticket": "t1"}}
            ]
        }"#;
        assert_eq!(
            run_fixture_str(fixture),
            Err("empty or duplicate request ticket".to_owned())
        );
    }

    #[test]
    fn unknown_request_ticket_is_rejected() {
        let commit = r#"{"action":"complete","now_ms":0,"ticket":"t-missing","result":{"status":"temporary_failure"},"accepted":false}"#;
        let fixture = format!(r#"{{"case_id":"unknown-ticket","retrieval_steps":[{commit}]}}"#);
        assert_eq!(run_fixture_str(&fixture), Err("unknown request ticket".to_owned()));

        let provisional = r#"{"action":"provisional","ticket":"t-missing","result":{"status":"available","lyrics":"[00:01.00]x","duration_ms":null},"accepted":false}"#;
        let fixture = format!(r#"{{"case_id":"unknown-ticket","retrieval_steps":[{provisional}]}}"#);
        assert_eq!(run_fixture_str(&fixture), Err("unknown request ticket".to_owned()));
    }

    #[test]
    fn provisional_requires_a_resolution_and_parsable_lyrics() {
        let select =
            r#"{"action":"select","track":{"session":"s","source":"src","title":"t","artist":"a","album":"al"}}"#;
        let poll = r#"{"action":"poll","now_ms":0,"playing":true,"expected":{"status":"start","ticket":"t1"}}"#;
        let failure =
            r#"{"action":"provisional","ticket":"t1","result":{"status":"temporary_failure"},"accepted":false}"#;
        let fixture = format!(r#"{{"case_id":"provisional-failure","retrieval_steps":[{select},{poll},{failure}]}}"#);
        assert_eq!(
            run_fixture_str(&fixture),
            Err("provisional result requires a resolution".to_owned())
        );

        let unparsable = r#"{"action":"provisional","ticket":"t1","result":{"status":"available","lyrics":"no timestamps here","duration_ms":null},"accepted":false}"#;
        let fixture =
            format!(r#"{{"case_id":"provisional-bad-lyrics","retrieval_steps":[{select},{poll},{unparsable}]}}"#);
        let error = run_fixture_str(&fixture).expect_err("无法解析的歌词必须报错");
        assert_eq!(error, "Lyrics input has no supported timestamped format");
    }

    #[test]
    fn mismatch_report_names_step_and_difference() {
        let fixture = r#"{
            "case_id": "mismatch-probe",
            "retrieval_steps": [
                {"action": "select", "track": null},
                {"action": "poll", "now_ms": 0, "playing": true, "expected": {"status": "start", "ticket": "t1"}},
                {"action": "clear_cache"}
            ]
        }"#;
        let report = run_fixture_str(fixture).expect("回放应返回报告");
        assert!(!report.ok);
        assert_eq!(report.case_id, "mismatch-probe");
        assert_eq!(report.steps, 2, "出现不一致后应立即停止");
        assert_eq!(
            report.mismatch,
            Some(json!({
                "step": 2,
                "difference": {
                    "expected": {"status": "start", "ticket": "t1"},
                    "actual": {"status": "idle"}
                }
            }))
        );
    }

    #[test]
    fn report_is_serializable_and_round_trips() {
        let fixture = r#"{
            "case_id": "report-shape",
            "retrieval_steps": [
                {"action": "select", "track": null},
                {"action": "poll", "now_ms": 0, "playing": true, "expected": {"status": "idle"}}
            ]
        }"#;
        let report = run_fixture_str(fixture).expect("回放应返回报告");
        assert!(report.ok);
        assert_eq!(report.steps, 2);
        let value = serde_json::to_value(&report).expect("报告序列化");
        assert_eq!(value["case_id"], "report-shape");
        assert_eq!(value["ok"], true);
        assert_eq!(value["steps"], 2);
        assert!(value["mismatch"].is_null());
        let restored: ReplayReport = serde_json::from_value(value).expect("报告反序列化");
        assert_eq!(restored, report);
    }
}
