// SPDX-License-Identifier: GPL-3.0-only
//! 「播放来源」配置、策略与设置页只读状态的纯转换（路线 C · S6）。
//!
//! 把 `meowody_core::MediaSourcesConfig` 转成 `meowody_media::directory::Policy`
//! 与 WebView 设置页展示用的候选列表；手选目标来自持久化的 `manual_source`，
//! 由会话层在候选出现时恢复。这里只做通用 SMTC 来源策略，不包含任何播放器专用解析。

use meowody_core::{MediaSourcesConfig, SourceSelectionMode};
use meowody_media::MediaSnapshot;
use meowody_media::directory::{Policy, SelectionMode};
use meowody_win::SourceUiCandidate;

/// 归一化单个来源标识（trim + ASCII 小写 + 去 `.exe`），空串返回 `None`。
pub fn normalize_source_id(value: &str) -> Option<String> {
    let normalized = meowody_media::smtc::source_id(value);
    (!normalized.is_empty()).then_some(normalized)
}

/// 归一化来源列表：去空、去重、排序；保持稳定顺序供配置与界面比较。
pub fn normalize_source_list(sources: &[String]) -> Vec<String> {
    let mut normalized: Vec<String> = sources.iter().filter_map(|s| normalize_source_id(s)).collect();
    normalized.sort();
    normalized.dedup();
    normalized
}

/// 配置 → 媒体层选择策略。白名单未启用时 `allowed_sources = None`（不过滤）。
pub fn policy_from_config(config: &MediaSourcesConfig) -> Policy {
    let selection = match &config.selection {
        SourceSelectionMode::Automatic => SelectionMode::Automatic,
        SourceSelectionMode::LatestSession => SelectionMode::LatestSession,
        SourceSelectionMode::PreferredApplication { source_id } => SelectionMode::PreferredApplication {
            source_id: normalize_source_id(source_id).unwrap_or_default(),
        },
    };
    let allowed_sources = if config.whitelist_enabled {
        Some(normalize_source_list(&config.allowed_sources))
    } else {
        None
    };
    Policy {
        selection,
        allowed_sources,
    }
}

/// 在快照候选中找出手选目标 `manual_source`（考虑白名单与恢复中标记）。
///
/// 同一来源可能有多个会话：优先当前选中会话，其次正在播放的，再其次
/// 非恢复中的，最后退回任意匹配项。
pub fn manual_candidate<'a>(
    snapshot: &'a MediaSnapshot,
    config: &MediaSourcesConfig,
) -> Option<&'a meowody_media::SourceCandidate> {
    let target = normalize_source_id(config.manual_source.as_deref()?)?;
    let policy = policy_from_config(config);
    let matching: Vec<&meowody_media::SourceCandidate> = snapshot
        .candidates
        .iter()
        .filter(|candidate| {
            normalize_source_id(&candidate.source_id).as_deref() == Some(target.as_str())
                && policy.allows(&candidate.source_id)
        })
        .collect();
    matching
        .iter()
        .copied()
        .find(|candidate| snapshot.selection_key.as_deref() == Some(candidate.key.as_str()))
        .or_else(|| {
            matching
                .iter()
                .copied()
                .find(|candidate| candidate.playing && !candidate.recovering)
        })
        .or_else(|| matching.iter().copied().find(|candidate| candidate.playing))
        .or_else(|| matching.iter().copied().find(|candidate| !candidate.recovering))
        .or_else(|| matching.first().copied())
}

/// 用当前快照与配置生成设置页「播放来源」的实时只读状态。
pub fn source_ui_meta(snapshot: &MediaSnapshot, config: &MediaSourcesConfig) -> meowody_win::MediaSourcesUiMeta {
    let policy = policy_from_config(config);
    let candidates = snapshot
        .candidates
        .iter()
        .map(|candidate| SourceUiCandidate {
            key: candidate.key.clone(),
            source_id: normalize_source_id(&candidate.source_id).unwrap_or_else(|| "unknown".to_owned()),
            source_app_id: candidate.source_app_id.clone(),
            title: candidate.title.clone(),
            artist: candidate.artist.clone(),
            playing: candidate.playing,
            recovering: candidate.recovering,
            allowed: policy.allows(&candidate.source_id),
            selected: snapshot.selection_key.as_deref() == Some(candidate.key.as_str()),
        })
        .collect();
    let manual_source = config.manual_source.as_deref().and_then(normalize_source_id);
    let waiting_manual = manual_source.is_some() && manual_candidate(snapshot, config).is_none();
    meowody_win::MediaSourcesUiMeta {
        candidates,
        selected_key: snapshot.selection_key.clone(),
        manual: snapshot.selection_manual,
        manual_source,
        waiting_manual,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowody_core::SourceSelectionMode;
    use meowody_media::SourceCandidate;

    fn cfg() -> MediaSourcesConfig {
        MediaSourcesConfig::default()
    }

    fn snapshot() -> MediaSnapshot {
        MediaSnapshot {
            has_session: true,
            selection_key: Some("smtc-1".into()),
            selection_manual: false,
            candidates: vec![
                SourceCandidate {
                    key: "smtc-1".into(),
                    source_id: "cloudmusic".into(),
                    source_app_id: "CloudMusic.exe".into(),
                    title: "晴天".into(),
                    artist: "周杰伦".into(),
                    playing: true,
                    recovering: false,
                },
                SourceCandidate {
                    key: "smtc-2".into(),
                    source_id: "spotify".into(),
                    source_app_id: "Spotify.exe".into(),
                    title: "Song".into(),
                    artist: "Artist".into(),
                    playing: false,
                    recovering: false,
                },
            ],
            ..MediaSnapshot::default()
        }
    }

    #[test]
    fn default_config_maps_to_automatic_policy_without_filter() {
        assert_eq!(policy_from_config(&cfg()), Policy::default());
        let meta = source_ui_meta(&snapshot(), &cfg());
        assert_eq!(meta.selected_key.as_deref(), Some("smtc-1"));
        assert!(!meta.manual);
        assert!(meta.manual_source.is_none());
        assert!(!meta.waiting_manual);
        assert_eq!(meta.candidates.len(), 2);
        assert!(meta.candidates.iter().all(|c| c.allowed));
        assert!(meta.candidates[0].selected);
        assert!(!meta.candidates[1].selected);
    }

    #[test]
    fn preferred_and_latest_map_to_directory_selection_modes_with_normalization() {
        let mut config = cfg();
        config.selection = SourceSelectionMode::LatestSession;
        assert_eq!(policy_from_config(&config).selection, SelectionMode::LatestSession);

        config.selection = SourceSelectionMode::PreferredApplication {
            source_id: "SpotiFy.exe".into(),
        };
        assert_eq!(
            policy_from_config(&config).selection,
            SelectionMode::PreferredApplication {
                source_id: "spotify".into()
            }
        );
    }

    #[test]
    fn whitelist_filters_policy_and_marks_disallowed_candidates() {
        let mut config = cfg();
        config.whitelist_enabled = true;
        config.allowed_sources = vec!["Spotify.exe".into(), "spotify".into(), " ".into()];
        let policy = policy_from_config(&config);
        assert_eq!(policy.allowed_sources, Some(vec!["spotify".to_string()]));
        assert!(policy.allows("Spotify.exe"));
        assert!(!policy.allows("cloudmusic"));
        let meta = source_ui_meta(&snapshot(), &config);
        assert!(!meta.candidates[0].allowed);
        assert!(meta.candidates[1].allowed);
    }

    #[test]
    fn manual_candidate_respects_whitelist_and_marks_waiting() {
        let mut config = cfg();
        config.manual_source = Some("Spotify.exe".into());
        let snap = snapshot();
        assert_eq!(manual_candidate(&snap, &config).map(|c| c.key.as_str()), Some("smtc-2"));
        let meta = source_ui_meta(&snap, &config);
        assert_eq!(meta.manual_source.as_deref(), Some("spotify"));
        assert!(!meta.waiting_manual);

        config.whitelist_enabled = true;
        config.allowed_sources = vec!["cloudmusic".into()];
        assert!(manual_candidate(&snap, &config).is_none());
        assert!(source_ui_meta(&snap, &config).waiting_manual);

        config.manual_source = Some("not-running".into());
        config.whitelist_enabled = false;
        assert!(manual_candidate(&snap, &config).is_none());
        assert!(source_ui_meta(&snap, &config).waiting_manual);
    }

    #[test]
    fn manual_candidate_prefers_selected_then_playing_then_non_recovering() {
        let mut snap = snapshot();
        snap.candidates.push(SourceCandidate {
            key: "smtc-3".into(),
            source_id: "spotify".into(),
            source_app_id: "Spotify.exe".into(),
            title: "Other".into(),
            artist: "".into(),
            playing: true,
            recovering: false,
        });
        let mut config = cfg();
        config.manual_source = Some("spotify".into());
        snap.selection_key = Some("smtc-3".into());
        assert_eq!(manual_candidate(&snap, &config).map(|c| c.key.as_str()), Some("smtc-3"));
        snap.selection_key = Some("smtc-1".into());
        assert_eq!(manual_candidate(&snap, &config).map(|c| c.key.as_str()), Some("smtc-3"));
        snap.candidates[2].playing = false;
        snap.candidates[2].recovering = true;
        snap.candidates[1].recovering = true;
        assert_eq!(manual_candidate(&snap, &config).map(|c| c.key.as_str()), Some("smtc-2"));
    }

    #[test]
    fn normalize_source_list_trims_dedupes_and_sorts() {
        assert_eq!(
            normalize_source_list(&[" Spotify.exe ".into(), "cloudmusic".into(), "spotify".into(), "".into()]),
            vec!["cloudmusic".to_string(), "spotify".to_string()]
        );
    }
}
