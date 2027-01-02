// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的
// apps/af-runtime/src/kugou.rs、apps/af-runtime/src/media/kugou.rs、
// apps/af-runtime/src/media/independent.rs、apps/af-runtime/src/process_reader.rs、
// apps/af-runtime/src/process_info.rs、apps/af-runtime/src/media_worker.rs、
// crates/af-media/src/kugou.rs、crates/af-media/src/kugou_sig.rs 与
// crates/af-contract/src/media.rs（GPL-3.0-only，原版权归 AmorFate 及贡献者）。
//! 酷狗权威播放时钟（进程只读内存 + SMTC 优先合并）。
//!
//! 酷狗的 SMTC `TimelineProperties` 在本机恒报 0，Meowody 原有 `TimelineResolver`
//! 因此退回本地单调时钟，拖动进度条时歌词完全不同步。AF-Desktop commit `4551aff`
//! 通过只读 `KuGou.exe` / `kugou.dll` 的 PE 指纹布局或签名回退解析出真实
//! `(position_ms, duration_ms)`，并以 SMTC 曲目身份为基准合并。本模块即该方案的
//! Meowody 适配，运行在 `--smtc-worker` 子进程内，只通过 `WireTimeline` 向主进程交付结果。
//!
//! **用户已明确授权在本项目中放开「不读进程内存」红线（仅用于酷狗播放位置同步）**；
//! 仍然不读注册表、不写进程内存、不注入、不改播放器行为，所有 Win32 调用均为只读。
#![allow(dead_code)]

pub(crate) mod adapter;
mod contract_media;
mod independent;
pub(crate) mod kugou_sig;
mod media_kugou;
pub(crate) mod media_worker;
pub(crate) mod process_info;
pub(crate) mod process_reader;

pub const SOURCE_ID: &str = "kugou";
pub const SELECTION_KEY: &str = "source:kugou";

/// 解析酷狗主窗口标题中的曲名与歌手（AF `af_media::kugou::parse_caption`）。
pub(crate) fn parse_caption(caption: &str) -> Option<(&str, String)> {
    let caption = caption.trim().strip_suffix(" - 酷狗音乐")?.trim();
    let (title, artist) = caption
        .split_once(" - ")
        .map_or((caption, ""), |(artist, title)| (title.trim(), artist.trim()));
    (!title.is_empty()).then(|| (title, artist.replace('、', ",")))
}

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::smtc_protocol::{WirePlaybackState, WireSession, WireTimeline};
use contract_media::{MediaAction, MediaSession, Playback, Timeline, Track};

/// 酷狗内存时钟：后台 100ms 轮询 + SMTC 优先合并状态机。
pub struct KugouClock {
    worker: adapter::Worker,
    merge: media_kugou::Source,
    /// 同一曲目的最后一份有效时间线 + 采样时刻，用于读空/切歌缓冲期平滑外推，
    /// 防止 WireTimeline 在「真实位置」与「0」之间反复跳变（歌词狂闪的根因）。
    last: Option<(String, String, WireTimeline, Instant)>,
}

impl Drop for KugouClock {
    fn drop(&mut self) {
        self.worker.stop();
    }
}

impl Default for KugouClock {
    fn default() -> Self {
        Self::start()
    }
}

impl KugouClock {
    pub fn start() -> Self {
        Self {
            worker: adapter::start(),
            merge: media_kugou::Source::default(),
            last: None,
        }
    }

    /// 用当前 SMTC 会话基线查询内存读数，返回经合并后的权威时间线。
    ///
    /// - 仅当 `source_id` 为酷狗（AUMID 含 `kugou` / `kgmusic`）时尝试；
    /// - 同一曲目读空 / 内存标题与 SMTC 暂不同步时，用最近一份有效读数按真实播放状态
    ///   平滑外推（暂停冻结、播放推进），绝不在 0 与真实位置之间跳变；
    /// - 曲目身份真正变化且尚无有效读数时返回 `None`，让 Meowody 沿用 SMTC 时间线；
    /// - 返回值带当前年份 `updated_year` 与 `update_age_ms = 0`，使主进程的
    ///   `TimelineResolver` 走「有效时间线」路径（不再从 0 自己走表）。
    pub fn timeline_for(&mut self, session: &WireSession) -> Option<WireTimeline> {
        if !is_kugou_source(&session.source_app_id, &session.source_id) {
            self.last = None;
            return None;
        }
        let now_ms = now_unix_ms();
        let baseline = adapter::Baseline {
            backing: independent::BackingSession {
                key: session.key.clone(),
                generation: session.generation,
            },
            title: session.title.clone(),
            artist: session.artist.clone(),
        };
        let mut fresh = None;
        if let Some(update) = self.worker.take_latest(Some(baseline)) {
            self.merge.observe(update.reading, now_ms);
            let sessions = [to_media_session(session)];
            if let Some(projection) = self.merge.project(&sessions, now_ms)
                && let Some(timeline) = projection.view.timeline
                && timeline.end_ms > timeline.start_ms
                && timeline.position_ms >= 0
            {
                fresh = Some(WireTimeline {
                    position_ms: timeline.position_ms.clamp(0, timeline.end_ms) as u64,
                    duration_ms: timeline.end_ms as u64,
                    updated_year: Some(current_year()),
                    update_age_ms: Some(0),
                });
            }
        }
        if let Some(timeline) = fresh {
            self.last = Some((session.title.clone(), session.artist.clone(), timeline, Instant::now()));
            return Some(timeline);
        }
        // 读空或切歌缓冲期：若 SMTC 曲目与上次成功读数一致，按真实播放状态平滑外推；
        // 曲目已变则清掉旧读数，避免把上一首的歌词位置贴到新歌上。
        let same_track = self.last.as_ref().is_some_and(|(title, artist, _, _)| {
            title.eq_ignore_ascii_case(&session.title) && artist.eq_ignore_ascii_case(&session.artist)
        });
        if !same_track {
            self.last = None;
            return None;
        }
        let (_, _, prev, sampled_at) = self.last.as_ref()?;
        let elapsed_ms = sampled_at.elapsed().as_millis().min(15_000) as u64;
        let advance = if session.state == WirePlaybackState::Playing {
            elapsed_ms
        } else {
            0
        };
        Some(WireTimeline {
            position_ms: prev.position_ms.saturating_add(advance).min(prev.duration_ms),
            duration_ms: prev.duration_ms,
            updated_year: prev.updated_year,
            update_age_ms: Some(0),
        })
    }
}

fn is_kugou_source(app_id: &str, source_id: &str) -> bool {
    let a = app_id.to_ascii_lowercase();
    a.contains("kugou") || a.contains("kgmusic") || source_id == SOURCE_ID
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn current_year() -> u16 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (1970 + secs / 31_556_952) as u16
}

fn wire_to_playback(state: WirePlaybackState) -> Playback {
    match state {
        WirePlaybackState::Playing => Playback::Playing,
        WirePlaybackState::Paused => Playback::Paused,
        WirePlaybackState::Closed => Playback::Closed,
    }
}

fn timeline_from_wire(t: WireTimeline) -> Timeline {
    Timeline {
        start_ms: 0,
        end_ms: t.duration_ms as i64,
        position_ms: t.position_ms as i64,
        updated_at_unix_ms: None,
    }
}

fn to_media_session(session: &WireSession) -> MediaSession {
    MediaSession {
        key: session.key.clone(),
        source_id: session.source_id.clone(),
        generation: session.generation,
        playback: wire_to_playback(session.state),
        track: Some(Track {
            title: session.title.clone(),
            artist: session.artist.clone(),
            album: session.album.clone(),
            artwork_available: session.artwork_available,
            is_video: false,
            source_track_id: None,
            netease_metadata_origin: None,
        }),
        timeline: Some(timeline_from_wire(session.timeline)),
        commands: Vec::<MediaAction>::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_kugou_aumids() {
        assert!(is_kugou_source("KuGou.exe", "kugou"));
        assert!(is_kugou_source("KGMusic.exe", "kgmusic"));
        assert!(!is_kugou_source("cloudmusic.exe", "netease"));
        assert!(!is_kugou_source("SodaMusic.exe", "sodamusic"));
    }
}
