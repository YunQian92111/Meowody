// SPDX-License-Identifier: GPL-3.0-only
//! 通用多会话目录与选择策略（路线 C · S6 §6.4）。
//!
//! 改编自 af-desktop/AF-Desktop commit `4551aff`（GPL-3.0-only）的
//! `crates/af-media/src/lib.rs:18-324` 中的 `Candidate`、`Policy`、
//! `SelectionMode`、`Observation`、`Selection` 与 `Directory`，版权归
//! AmorFate 及贡献者所有。
//!
//! 与 AF 的差异：
//! - `source_id` 只做通用归一化（trim + ASCII 小写 + 去 `.exe`），**剥离**了
//!   netease/kugou 与 Folia 的别名表；不包含任何具体音乐软件适配；
//! - 缺失来源的 3 秒宽限（`MISSING_GRACE_MS`）与 key 迁移改为任何来源通用的
//!   规则，不再列出浏览器名单；
//! - 选择策略与目录仍只依赖调用方提供的候选、焦点与单调时间，不读进程内存、
//!   不联网、不写注册表。

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// 候选来源短暂缺席时的保留时长（毫秒）；用于 key 迁移的通用宽限。
pub const MISSING_GRACE_MS: u64 = 3_000;

/// 一个可参与选择的 SMTC 会话候选（不承载具体播放器语义）。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    /// 会话稳定 key（由子进程分配，如 `smtc-1`）。
    pub key: String,
    /// 归一化来源标识（AUMID 小写去 `.exe`）。
    pub source_id: String,
    /// 是否正在播放。
    pub playing: bool,
    /// 元数据/会话是否处于恢复中（如刚出现、元信息尚未读到）。
    #[serde(default)]
    pub recovering: bool,
}

/// 自动选择的模式。
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum SelectionMode {
    /// 默认：优先正在播放的最近活动会话；否则保持当前或任选可用项。
    #[default]
    Automatic,
    /// 最近加入目录的会话优先（不管是否正在播放）。
    LatestSession,
    /// 优先指定来源应用；没有匹配时回退到 Automatic。
    PreferredApplication { source_id: String },
}

/// 来源选择策略。
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// 自动选择模式（手选不受此字段影响，但策略变化会清除手选）。
    #[serde(default)]
    pub selection: SelectionMode,
    /// 白名单：`None` 关闭过滤（允许全部来源）；空列表禁止所有来源。
    #[serde(default)]
    pub allowed_sources: Option<Vec<String>>,
}

impl Policy {
    /// 该来源（原始或已归一化）是否被当前白名单允许。
    pub fn allows(&self, id: &str) -> bool {
        self.allowed_sources.as_ref().is_none_or(|allowed| {
            let canonical = crate::smtc::source_id(id);
            allowed.iter().any(|id| crate::smtc::source_id(id) == canonical)
        })
    }

    /// 当前白名单归一化后的副本（`None` 表示不过滤）。
    pub fn normalized_allowed_sources(&self) -> Option<Vec<String>> {
        self.allowed_sources.as_ref().map(|allowed| {
            let mut normalized: Vec<String> = allowed
                .iter()
                .map(|id| crate::smtc::source_id(id))
                .filter(|id| !id.is_empty())
                .collect();
            normalized.sort();
            normalized.dedup();
            normalized
        })
    }
}

/// 一次完整目录观测（时间、焦点与候选由调用方提供）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub sequence: u64,
    pub now_ms: u64,
    pub focused_key: Option<String>,
    pub candidates: Vec<Candidate>,
}

/// 目录当前选择结果。
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// 选中的会话 key；没有可用会话时为 `None`。
    pub key: Option<String>,
    /// 是否为用户手选。
    #[serde(default)]
    pub manual: bool,
    /// 选中会话是否处于恢复中。
    #[serde(default)]
    pub recovering: bool,
}

/// 多会话目录：根据观测历史与策略维护当前选中会话。
#[derive(Default)]
pub struct Directory {
    last_observation: Option<(u64, u64)>,
    policy: Policy,
    candidates: Vec<Candidate>,
    history: HashMap<String, History>,
    selected: Option<String>,
    manual: bool,
}

struct History {
    source_id: String,
    added: Option<u64>,
    playback: u64,
    was_playing: bool,
    missing_at_ms: Option<u64>,
}

impl Directory {
    /// 接受完整目录。返回 `false` 表示重复或过期事件，输入有误时不改变状态。
    pub fn observe(&mut self, mut observation: Observation, policy: Policy) -> Result<bool, &'static str> {
        if let Some((last_sequence, last_ms)) = self.last_observation {
            if observation.sequence <= last_sequence {
                return Ok(false);
            }
            if observation.now_ms < last_ms {
                return Err("observation clock moved backwards");
            }
        }
        let mut keys = HashSet::new();
        if observation
            .candidates
            .iter()
            .any(|item| item.key.trim().is_empty() || item.source_id.trim().is_empty() || !keys.insert(&item.key))
        {
            return Err("candidate keys and source IDs must be nonempty, and keys must be unique");
        }
        observation.candidates.retain_mut(|item| {
            item.source_id = crate::smtc::source_id(&item.source_id);
            policy.allows(&item.source_id)
        });
        if self.policy != policy {
            self.manual = false;
        }
        self.policy = policy;
        let (added, playback) = self.update_history(&observation);
        let activity = added || (self.policy.selection != SelectionMode::LatestSession && playback);
        self.manual &= !activity;
        self.candidates = observation.candidates;
        self.last_observation = Some((observation.sequence, observation.now_ms));

        let current = self.current();
        let keep_current = current.is_some_and(|item| self.manual || (item.recovering && !activity));
        let wait_for_missing = current.is_none()
            && !activity
            && self
                .selected
                .as_ref()
                .is_some_and(|key| self.history.get(key).is_some_and(|entry| entry.missing_at_ms.is_some()));
        if !keep_current && !wait_for_missing {
            self.manual = false;
            self.selected = self
                .automatic(observation.focused_key.as_deref())
                .map(|item| item.key.clone());
        }
        Ok(true)
    }

    /// 在当前允许的候选中手选。候选已离开目录时保持原选择。
    pub fn select(&mut self, key: &str) -> bool {
        if !self.candidates.iter().any(|item| item.key == key) {
            return false;
        }
        self.selected = Some(key.to_owned());
        self.manual = true;
        true
    }

    /// 清除手选，下一次目录观测会按当前策略重新自动选择。
    pub fn clear_selection(&mut self) {
        self.manual = false;
    }

    /// 当前选择结果。
    pub fn selection(&self) -> Selection {
        Selection {
            key: self.current().map(|item| item.key.clone()),
            manual: self.manual,
            recovering: self.current().map_or(self.selected.is_some(), |item| item.recovering),
        }
    }

    /// 当前允许的候选列表（已按白名单过滤并归一化 `source_id`）。
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// 当前生效的策略。
    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    fn current(&self) -> Option<&Candidate> {
        let key = self.selected.as_ref()?;
        self.candidates.iter().find(|item| &item.key == key)
    }

    fn update_history(&mut self, observation: &Observation) -> (bool, bool) {
        let present: HashMap<_, _> = observation
            .candidates
            .iter()
            .map(|item| (item.key.as_str(), item.source_id.as_str()))
            .collect();
        self.history.retain(|key, entry| {
            if !self.policy.allows(&entry.source_id)
                || entry
                    .missing_at_ms
                    .is_some_and(|since| observation.now_ms.saturating_sub(since) >= MISSING_GRACE_MS)
            {
                return false;
            }
            if let Some(id) = present.get(key.as_str()) {
                return *id == entry.source_id;
            }
            entry.missing_at_ms.get_or_insert(observation.now_ms);
            true
        });

        let mut added = false;
        let mut playback = false;
        for item in &observation.candidates {
            if !self.history.contains_key(&item.key) {
                self.restore_source(item, &observation.candidates);
            }
            let entry = self.history.entry(item.key.clone()).or_insert_with(|| History {
                source_id: item.source_id.clone(),
                added: None,
                playback: 0,
                was_playing: false,
                missing_at_ms: None,
            });
            let restored = entry.missing_at_ms.take().is_some();
            if item.recovering {
                continue;
            }
            let other = self.selected.as_deref() != Some(&item.key);
            if entry.added.is_none() {
                entry.added = Some(observation.sequence);
                added |= self.last_observation.is_some() && other;
            }
            if item.playing && !entry.was_playing && !restored {
                entry.playback = observation.sequence;
                playback |= other;
            }
            entry.was_playing = item.playing;
        }
        (added, playback)
    }

    /// 通用 key 迁移：当前只有一个候选属于该来源，且历史上恰有一个同来源条目
    /// 处于短暂缺席状态时，把历史与当前选择迁移到新 key。
    fn restore_source(&mut self, item: &Candidate, candidates: &[Candidate]) {
        if candidates
            .iter()
            .filter(|other| other.source_id == item.source_id)
            .count()
            != 1
        {
            return;
        }
        let mut matching = self
            .history
            .iter()
            .filter(|(_, entry)| entry.source_id == item.source_id);
        if let Some((old_key, entry)) = matching.next()
            && entry.missing_at_ms.is_some()
            && matching.next().is_none()
        {
            let old_key = old_key.clone();
            if let Some(entry) = self.history.remove(&old_key) {
                if self.selected.as_ref() == Some(&old_key) {
                    self.selected = Some(item.key.clone());
                }
                self.history.insert(item.key.clone(), entry);
            }
        }
    }

    fn automatic(&self, focus: Option<&str>) -> Option<&Candidate> {
        let current = self.current().filter(|item| self.history[&item.key].added.is_some());
        let available = self.candidates.iter().filter(|item| !item.recovering);
        if let SelectionMode::PreferredApplication { source_id: preferred } = &self.policy.selection {
            let preferred = crate::smtc::source_id(preferred);
            let matches = |item: &&Candidate| item.source_id == preferred && self.history[&item.key].added.is_some();
            if let Some(candidate) = current.filter(matches).or_else(|| {
                self.best(self.candidates.iter().filter(matches), focus, |entry| {
                    entry.added.unwrap_or_default()
                })
            }) {
                return Some(candidate);
            }
        }
        if self.policy.selection == SelectionMode::LatestSession {
            return self
                .best(available, focus, |entry| entry.added.unwrap_or_default())
                .or(current);
        }
        self.best(available.clone().filter(|item| item.playing), focus, |entry| {
            entry.playback
        })
        .or(current)
        .or_else(|| self.best(available, focus, |_| 0))
    }

    fn best<'a>(
        &self,
        items: impl Iterator<Item = &'a Candidate>,
        focus: Option<&str>,
        sequence: fn(&History) -> u64,
    ) -> Option<&'a Candidate> {
        items.min_by_key(|&item| {
            let key = item.key.as_str();
            (
                Reverse(sequence(&self.history[key])),
                Reverse(Some(key) == self.selected.as_deref()),
                Reverse(Some(key) == focus),
                key,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(key: &str, source_id: &str, playing: bool) -> Candidate {
        Candidate {
            key: key.into(),
            source_id: source_id.into(),
            playing,
            recovering: false,
        }
    }

    fn observe(
        directory: &mut Directory,
        sequence: u64,
        now_ms: u64,
        focused: Option<&str>,
        candidates: Vec<Candidate>,
    ) -> Selection {
        directory
            .observe(
                Observation {
                    sequence,
                    now_ms,
                    focused_key: focused.map(str::to_owned),
                    candidates,
                },
                directory.policy().clone(),
            )
            .expect("observe ok");
        directory.selection()
    }

    #[test]
    fn source_id_is_generic_and_strips_exe_suffix_without_aliases() {
        // 只做通用归一化；不含任何播放器别名（netease/kugou/folia 均按字面小写）。
        assert_eq!(crate::smtc::source_id("Spotify.exe"), "spotify");
        assert_eq!(crate::smtc::source_id(" spotify "), "spotify");
        assert_eq!(crate::smtc::source_id("SPOTIFY.EXE"), "spotify");
        assert_eq!(crate::smtc::source_id("CloudMusic.exe"), "cloudmusic");
        assert_eq!(crate::smtc::source_id("NetEaseCloudMusic.exe"), "neteasecloudmusic");
        assert_eq!(crate::smtc::source_id("KuGou.exe"), "kugou");
        assert_eq!(crate::smtc::source_id("KGMusic.exe"), "kgmusic");
        assert_eq!(crate::smtc::source_id("Folia.exe"), "folia");
        assert_eq!(crate::smtc::source_id("top.izuna.foliamajor"), "top.izuna.foliamajor");
        assert_eq!(crate::smtc::source_id(".exe"), ".exe");

        let policy = Policy {
            selection: SelectionMode::PreferredApplication {
                source_id: "Spotify.exe".into(),
            },
            allowed_sources: Some(vec!["spotify".into(), "other.exe".into()]),
        };
        assert!(policy.allows("SPOTIFY.EXE"));
        assert!(policy.allows("other"));
        assert!(!policy.allows("cloudmusic"));
        assert_eq!(
            policy.normalized_allowed_sources(),
            Some(vec!["other".to_owned(), "spotify".to_owned()])
        );

        let mut directory = Directory::default();
        assert!(
            directory
                .observe(
                    Observation {
                        sequence: 1,
                        now_ms: 100,
                        focused_key: None,
                        candidates: vec![candidate("other", "other.exe", true), candidate("sp", "spotify", false),],
                    },
                    policy,
                )
                .unwrap()
        );
        assert_eq!(directory.selection().key.as_deref(), Some("sp"));
    }

    #[test]
    fn automatic_prefers_playing_recent_activity_then_focus() {
        let mut directory = Directory::default();
        let s = observe(
            &mut directory,
            1,
            100,
            Some("a"),
            vec![candidate("a", "app-a", false), candidate("b", "app-b", true)],
        );
        assert_eq!(s.key.as_deref(), Some("b"), "自动模式优先正在播放的会话");
        assert!(!s.manual);

        // b 暂停、a 开始播放（a 之前未在播放，计入 playback 活动）。
        let s = observe(
            &mut directory,
            2,
            200,
            None,
            vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
        );
        assert_eq!(s.key.as_deref(), Some("a"));
    }

    #[test]
    fn manual_selection_sticks_until_other_session_activity_or_policy_change() {
        let mut directory = Directory::default();
        observe(
            &mut directory,
            1,
            100,
            None,
            vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
        );
        assert!(directory.select("b"), "可手选当前候选中任意会话");
        assert!(!directory.select("missing"), "不在候选中的 key 不能被手选");
        let s = directory.selection();
        assert_eq!(s.key.as_deref(), Some("b"));
        assert!(s.manual);

        // 同候选、无新活动：手选保持。
        let s = observe(
            &mut directory,
            2,
            200,
            Some("a"),
            vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
        );
        assert_eq!(s.key.as_deref(), Some("b"), "手选必须保持，不被自动策略立即覆盖");
        assert!(s.manual);

        // 其他会话出现播放活动：清除手选并自动切换。
        let s = observe(
            &mut directory,
            3,
            300,
            None,
            vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
        );
        // a 一直在播放，未产生新的 playing 上升沿，不构成“活动”。
        assert_eq!(s.key.as_deref(), Some("b"));
        assert!(s.manual);

        // 新会话 c 开始播放。
        let s = observe(
            &mut directory,
            4,
            400,
            None,
            vec![
                candidate("a", "app-a", true),
                candidate("b", "app-b", false),
                candidate("c", "app-c", true),
            ],
        );
        assert_eq!(s.key.as_deref(), Some("c"), "其他会话产生播放活动后应回到自动选择");
        assert!(!s.manual);
    }

    #[test]
    fn latest_session_and_preferred_application_modes() {
        let mut directory = Directory::default();
        observe(&mut directory, 1, 100, None, vec![candidate("a", "app-a", true)]);
        let latest = Policy {
            selection: SelectionMode::LatestSession,
            allowed_sources: None,
        };
        directory
            .observe(
                Observation {
                    sequence: 2,
                    now_ms: 200,
                    focused_key: None,
                    candidates: vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
                },
                latest.clone(),
            )
            .unwrap();
        assert_eq!(
            directory.selection().key.as_deref(),
            Some("b"),
            "最近加入目录的会话优先（b 在 seq 2 才加入）"
        );

        let preferred = Policy {
            selection: SelectionMode::PreferredApplication {
                source_id: "App-A.exe".into(),
            },
            allowed_sources: None,
        };
        directory
            .observe(
                Observation {
                    sequence: 3,
                    now_ms: 300,
                    focused_key: None,
                    candidates: vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
                },
                preferred,
            )
            .unwrap();
        assert_eq!(
            directory.selection().key.as_deref(),
            Some("a"),
            "偏好应用匹配时选中对应来源"
        );
        assert_ne!(directory.policy().selection, latest.selection);
        // 偏好应用不在目录时回退 Automatic：这里 a 正在播放。
        directory
            .observe(
                Observation {
                    sequence: 4,
                    now_ms: 400,
                    focused_key: None,
                    candidates: vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
                },
                Policy {
                    selection: SelectionMode::PreferredApplication {
                        source_id: "unknown-app".into(),
                    },
                    allowed_sources: None,
                },
            )
            .unwrap();
        assert_eq!(directory.selection().key.as_deref(), Some("a"));
    }

    #[test]
    fn whitelist_filters_candidates_and_empty_list_blocks_all() {
        let mut directory = Directory::default();
        let policy = Policy {
            selection: SelectionMode::Automatic,
            allowed_sources: Some(vec!["App-A.exe".into()]),
        };
        directory
            .observe(
                Observation {
                    sequence: 1,
                    now_ms: 100,
                    focused_key: None,
                    candidates: vec![candidate("a", "app-a", true), candidate("b", "app-b", true)],
                },
                policy,
            )
            .unwrap();
        assert_eq!(directory.candidates().len(), 1);
        assert_eq!(directory.candidates()[0].key, "a");
        assert_eq!(directory.selection().key.as_deref(), Some("a"));

        let blocked = Policy {
            selection: SelectionMode::Automatic,
            allowed_sources: Some(Vec::new()),
        };
        directory
            .observe(
                Observation {
                    sequence: 2,
                    now_ms: 200,
                    focused_key: None,
                    candidates: vec![candidate("a", "app-a", true)],
                },
                blocked,
            )
            .unwrap();
        assert!(directory.candidates().is_empty());
        assert_eq!(directory.selection().key, None);
    }

    #[test]
    fn duplicate_or_backwards_observations_are_rejected_without_mutation() {
        let mut directory = Directory::default();
        assert!(
            directory
                .observe(
                    Observation {
                        sequence: 1,
                        now_ms: 100,
                        focused_key: None,
                        candidates: vec![candidate("a", "app-a", true)],
                    },
                    Policy::default(),
                )
                .unwrap()
        );

        assert!(
            !directory
                .observe(
                    Observation {
                        sequence: 1,
                        now_ms: 200,
                        focused_key: None,
                        candidates: vec![candidate("b", "app-b", true)],
                    },
                    Policy::default(),
                )
                .unwrap()
        );
        assert_eq!(directory.candidates()[0].key, "a");

        assert_eq!(
            directory.observe(
                Observation {
                    sequence: 2,
                    now_ms: 50,
                    focused_key: None,
                    candidates: vec![candidate("b", "app-b", true)],
                },
                Policy::default(),
            ),
            Err("observation clock moved backwards")
        );

        // 空 key / 重复 key 都属于输入错误，不改状态。
        assert!(
            directory
                .observe(
                    Observation {
                        sequence: 2,
                        now_ms: 200,
                        focused_key: None,
                        candidates: vec![candidate("", "app-a", true)],
                    },
                    Policy::default(),
                )
                .is_err()
        );
        assert!(
            directory
                .observe(
                    Observation {
                        sequence: 2,
                        now_ms: 200,
                        focused_key: None,
                        candidates: vec![candidate("a", "app-a", true), candidate("a", "app-b", true)],
                    },
                    Policy::default(),
                )
                .is_err()
        );
        assert_eq!(directory.candidates()[0].key, "a");
    }

    #[test]
    fn recovering_candidates_wait_for_activity_and_missing_source_grace_migrates_key() {
        let mut directory = Directory::default();
        observe(
            &mut directory,
            1,
            100,
            None,
            vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
        );
        assert!(directory.select("b"));

        // b 进入 recovering：手选当前项且没有新活动 → 保持 b（recovering=true）。
        directory
            .observe(
                Observation {
                    sequence: 2,
                    now_ms: 200,
                    focused_key: None,
                    candidates: vec![
                        candidate("a", "app-a", true),
                        Candidate {
                            key: "b".into(),
                            source_id: "app-b".into(),
                            playing: false,
                            recovering: true,
                        },
                    ],
                },
                directory.policy().clone(),
            )
            .unwrap();
        let s = directory.selection();
        assert_eq!(s.key.as_deref(), Some("b"));
        assert!(s.recovering);

        // b 以新 key b2 重新出现（同来源、唯一），通用宽限内迁移历史与选择。
        let s = observe(
            &mut directory,
            3,
            300,
            None,
            vec![candidate("a", "app-a", true), candidate("b2", "app-b", false)],
        );
        assert_eq!(s.key.as_deref(), Some("b2"));
        assert!(s.manual, "迁移后的选择仍是手选");

        // 超过 3 秒无 b 来源 → 历史清除，不再等待。
        observe(&mut directory, 4, 400, None, vec![candidate("a", "app-a", true)]);
        let s = observe(
            &mut directory,
            5,
            400 + MISSING_GRACE_MS + 1,
            None,
            vec![candidate("a", "app-a", true)],
        );
        assert_eq!(s.key.as_deref(), Some("a"));
    }

    #[test]
    fn clear_selection_returns_to_automatic_policy() {
        let mut directory = Directory::default();
        observe(
            &mut directory,
            1,
            100,
            None,
            vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
        );
        assert!(directory.select("b"));
        assert!(directory.selection().manual);
        directory.clear_selection();
        let s = observe(
            &mut directory,
            2,
            200,
            None,
            vec![candidate("a", "app-a", true), candidate("b", "app-b", false)],
        );
        assert_eq!(s.key.as_deref(), Some("a"), "清除手选后按自动策略选正在播放的来源");
        assert!(!s.manual);
    }
}
