// SPDX-License-Identifier: GPL-3.0-only
//! SMTC 纯函数与主进程封面归属状态机。
//!
//! 路线 C 起，WinRT/COM 已移入 `--smtc-worker` 子进程；本文件不再直接调用
//! `GlobalSystemMediaTransportControlsSessionManager`，只保留：
//! - 协议两侧共用的时间线归一化、`source_id`、时间/时长换算纯函数；
//! - 主进程侧的 [`ArtworkTracker`]（内容指纹 LRU + `thumb_verdict` 防残影）。
//!
//! 部分纯函数改编自 af-desktop/AF-Desktop commit `4551aff`（GPL-3.0-only）：
//! - `normalize_timeline`：`apps/af-runtime/src/smtc.rs:1432-1451`；
//! - `source_id`：`crates/af-media/src/lib.rs:47-53`（已删除播放器别名）；
//! - 15 秒外推封顶：`apps/af-host/src/native/media.rs:96-117`（只取封顶，不替换
//!   Meowody 的 `TimelineResolver`）。

use std::time::{Duration, Instant};

use windows::Foundation::TimeSpan;

use crate::cache::{ArtworkCache, ArtworkKey, ThumbVerdict, thumb_verdict};
use crate::snapshot::Artwork;

/// 封面目标边长（Px）。144 dpi 下短边是 72、192 dpi 是 96；取 96 让高 DPI 也清晰。
///
/// 96 Px 的 RGBA = 36 KB/张，8 张 = 288 KB，远低于 AC-NF1.3 的 90 MB。
pub const ARTWORK_SIZE: u32 = 96;

/// 子进程读取缩略图原始字节的上限（4 MiB）。
///
/// 超过 512 KiB 的图片会先在子进程按 AF 式流水线缩到 512px 并重编码为 JPEG，
/// 再经管道发给主进程；主进程只接收不超过 `MAX_ARTWORK_BYTES` 的字节。
pub const MAX_THUMBNAIL_BYTES: u64 = 4 * 1024 * 1024;

/// 时间线外推补偿上限（15 秒）。
///
/// 播放器上报的 `LastUpdatedTime` 可能长期不更新；若把「距今多久」无限加到
/// 位置上，进度条会凭旧时间戳巨跳。Meowody 的 `TimelineResolver` 继续负责
/// 基准推进，这里只限制它收到的延迟补偿。
pub const MAX_EXTRAPOLATION_MS: u64 = 15_000;

/// 归一化后的时间线（单位毫秒，起点已归零）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NormalizedTimeline {
    /// 当前播放位置（已夹到 `[0, duration]`，无时长时只夹非负）。
    pub position_ms: u64,
    /// 总时长（`end - start`，负值夹 0）。
    pub duration_ms: u64,
}

/// 把 WinRT 时间线归一化为起点 0、位置夹紧的纯数据。
///
/// 改编自 af-desktop/AF-Desktop commit `4551aff` 的 `normalize_timeline`；
/// 只保留 Meowody 进度展示需要的起点、总长与位置。
pub fn normalize_timeline(start_ms: i64, end_ms: i64, position_ms: i64) -> NormalizedTimeline {
    let duration_ms = end_ms.saturating_sub(start_ms).max(0);
    let offset_ms = position_ms.saturating_sub(start_ms);
    let clamped = if duration_ms > 0 {
        offset_ms.clamp(0, duration_ms)
    } else {
        offset_ms.max(0)
    };
    NormalizedTimeline {
        position_ms: clamped as u64,
        duration_ms: duration_ms as u64,
    }
}

/// 把播放器上报时间戳距今的毫秒数夹到 15 秒外推上限。
pub fn clamp_update_age(update_age_ms: Option<u64>) -> Option<Duration> {
    update_age_ms.map(|ms| Duration::from_millis(ms.min(MAX_EXTRAPOLATION_MS)))
}

/// 按 AF `Song::live_position_ms` 的规则估算当前播放位置（毫秒）。
///
/// 仅用于纯函数单测与文档化语义；生产路径由 `TimelineResolver` 使用
/// [`clamp_update_age`] 后的 `update_age` 推进，避免替换 Meowody 的
/// `PositionTracker`。
pub fn live_position_ms(
    position_ms: u64,
    duration_ms: Option<u64>,
    updated_at_unix_ms: Option<i64>,
    now_unix_ms: i64,
    playing: bool,
) -> u64 {
    let mut pos = position_ms;
    if playing && let Some(updated) = updated_at_unix_ms {
        let elapsed = now_unix_ms
            .saturating_sub(updated)
            .clamp(0, MAX_EXTRAPOLATION_MS as i64) as u64;
        pos = pos.saturating_add(elapsed);
    }
    match duration_ms {
        Some(duration) => pos.min(duration),
        None => pos,
    }
}

/// 把 AUMID / 来源名归一化为通用 `source_id`。
///
/// 改编自 af-desktop/AF-Desktop commit `4551aff` 的 `af_media::source_id`：
/// 只做 trim + ASCII 小写 + 去 `.exe` 后缀；**不保留** netease/kugou 别名，
/// 不引入任何具体播放器适配。
pub fn source_id(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    normalized
        .strip_suffix(".exe")
        .filter(|stem| !stem.is_empty())
        .unwrap_or(&normalized)
        .to_owned()
}

/// `TimeSpan`（100ns 单位）转 `Duration`（负值夹到 0）。
pub fn spans_to_duration(ts: TimeSpan) -> Duration {
    let ticks = ts.Duration;
    if ticks <= 0 {
        return Duration::ZERO;
    }
    Duration::from_nanos((ticks as u64).saturating_mul(100))
}

/// `Duration` 转 `TimeSpan` 的 ticks（100ns）。
pub fn duration_to_ticks(d: Duration) -> i64 {
    (d.as_nanos() / 100).min(i64::MAX as u128) as i64
}

/// 1601-01-01 到 1970-01-01 之间的天数。
const EPOCH_1601_TO_1970_DAYS: i64 = 134_774;

/// FILETIME 风格的 100 ns tick → 年份；非法/为 0 时返回 `None`。
///
/// 用 Howard Hinnant 的 `civil_from_days`（公有领域算法），纯整数运算、无查表。
pub fn year_from_filetime_ticks(ticks: i64) -> Option<u16> {
    if ticks <= 0 {
        return None;
    }
    const TICKS_PER_DAY: i64 = 864_000_000_000;
    let days_1601 = ticks / TICKS_PER_DAY;
    let days_unix = days_1601 - EPOCH_1601_TO_1970_DAYS;
    let year = civil_year_from_days(days_unix)?;
    u16::try_from(year).ok()
}

/// 自 1970-01-01 起的天数 → 公历年（Hinnant 算法）。
fn civil_year_from_days(days: i64) -> Option<i64> {
    if !(0..=1_000_000).contains(&days) {
        return None;
    }
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    Some(if month <= 2 { y + 1 } else { y })
}

/// 主进程侧的封面归属状态机。
///
/// 子进程只按需发缩略图原始字节；内容指纹 LRU、`thumb_verdict` 防残影、
/// 同专辑豁免、同曲目元数据精修豁免全部留在主进程。每份字节仍按内容指纹
/// 寻址（不是按曲目 key），字节一变就是另一条缓存条目，不会永久串图。
#[derive(Debug, Default)]
pub struct ArtworkTracker {
    /// 按缩略图**字节内容指纹**寻址的位图 LRU（不是按曲目 key 缓存）。
    cache: ArtworkCache,
    /// 上一次采纳封面时的元数据 key（用于判断「key 是不是新的」）。
    last_key: Option<ArtworkKey>,
    /// 当前采纳 / 显示中的封面的**原始字节**指纹（`0` = 还没采纳过）。
    last_thumb_fp: u64,
    /// 上一次采纳的封面**解码后像素**指纹（`0` = 还没采纳过，仅诊断用）。
    last_pix_fp: u64,
    /// 上一次采纳封面时的专辑名（用于判断「同专辑共用封面」）。
    last_album: Option<String>,
    /// 第一次看到「字节与上次相同」的时刻（用于给残影判定一个时间窗口）。
    same_fp_since: Option<Instant>,
    /// 下一次应当再次按需取缩略图的间隔：残影窗口内 50ms，ShowOnly 后 300ms。
    retry_interval: Option<Duration>,
}

impl ArtworkTracker {
    /// 新建一个空追踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 按「同时有封面的会话数」新建追踪器（S6 §6.5 多会话容量预留）。
    pub fn for_sessions(sessions: usize) -> Self {
        Self {
            cache: ArtworkCache::for_sessions(sessions),
            ..Self::default()
        }
    }

    /// 当前采纳封面的位图（按 [`Self::last_thumb_fp`] 从内容缓存取）。
    pub fn current_artwork(&mut self) -> Option<Artwork> {
        let fp = self.last_thumb_fp;
        if fp == 0 {
            return None;
        }
        self.cache.get(fp)
    }

    /// 下一次按需取缩略图的间隔（`None` = 当前稳定，等 generation 变化再取）。
    pub fn retry_interval(&self) -> Option<Duration> {
        self.retry_interval
    }

    /// 取这份缩略图字节对应的位图：内容指纹命中缓存就直接复用，没有再解码并**按指纹**入缓存。
    fn decode_or_cached(&mut self, bytes: &[u8], fp: u64) -> Option<Artwork> {
        if let Some(hit) = self.cache.get(fp) {
            return Some(hit);
        }
        let decoded = crate::artwork::decode(bytes, ARTWORK_SIZE).ok()?;
        self.cache.insert(fp, decoded.clone());
        Some(decoded)
    }

    /// 用**本轮刚取到**的缩略图字节决定这一帧显示哪张封面。
    ///
    /// 传入 `None` 表示本轮没有新字节：同曲目偶发失败沿用上一张；换了歌
    /// （key 新）宁可空着也不显示上一首的图。
    pub fn resolve_artwork(
        &mut self,
        key: &ArtworkKey,
        album: &str,
        title: &str,
        bytes: Option<&[u8]>,
    ) -> Option<Artwork> {
        let key_is_new = crate::cache::artwork_key_is_new(self.last_key.as_ref(), key);
        let Some(bytes) = bytes else {
            self.retry_interval = None;
            // 本轮没取到缩略图（属性缺失 / 读取失败 / 不需要取）。
            // 同一首曲目的偶发读失败不能把封面闪成占位符：沿用上一张；
            // 换了歌（key 新）则宁可空着也不显示上一首的图。
            return if key_is_new { None } else { self.current_artwork() };
        };
        self.retry_interval = None;

        let fp = crate::cache::bytes_fingerprint(bytes);
        let fp_unchanged = fp != 0 && fp == self.last_thumb_fp;
        // 只在「首次看到这种状态」时打日志：每轮都写会刷爆 debug 日志。
        let first_sighting = !fp_unchanged || self.same_fp_since.is_none();
        let unchanged_for = if fp_unchanged {
            self.same_fp_since.get_or_insert_with(Instant::now).elapsed()
        } else {
            self.same_fp_since = None;
            Duration::ZERO
        };
        // 同专辑共用封面是正常情况（字节相同、专辑相同时直接采纳）。
        let same_album = !album.trim().is_empty()
            && self
                .last_album
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(album.trim()));
        let verdict = thumb_verdict(key_is_new, fp_unchanged, same_album, unchanged_for);

        match verdict {
            // 残影：不显示，也不更新簿记；子进程 generation 未变时按 50ms 重取。
            ThumbVerdict::Stale => {
                self.retry_interval = Some(Duration::from_millis(50));
                if first_sighting {
                    tracing::debug!(
                        title = %title,
                        fp = fp,
                        "缩略图与上一首相同，判定为残影，本轮不采用"
                    );
                }
                None
            }
            // 超时仍是同一份字节：先显示，并把 last_* 更新为这轮元数据/字节，
            // 避免后续同专辑歌曲反复走 ShowOnly；内容寻址缓存仍只按字节指纹复用。
            // 300ms 后再按需复取，捕捉同 key 的迟到换图。
            ThumbVerdict::ShowOnly => {
                self.retry_interval = Some(Duration::from_millis(300));
                if first_sighting {
                    tracing::debug!(
                        title = %title,
                        fp = fp,
                        waited_ms = unchanged_for.as_millis() as u64,
                        "缩略图等待超时仍未变，先显示但不采纳为当前封面"
                    );
                }
                let decoded = self.decode_or_cached(bytes, fp)?;
                let pix_fp = crate::cache::bytes_fingerprint(&decoded.rgba);
                self.last_thumb_fp = fp;
                self.last_pix_fp = pix_fp;
                self.last_key = Some(key.clone());
                self.last_album = Some(album.to_string());
                self.same_fp_since = None;
                Some(decoded)
            }
            // 同一份字节：同曲目轮询 / 元数据精修 / 同专辑共用封面。沿用当前位图，只更新簿记。
            ThumbVerdict::Accept if fp_unchanged => {
                self.last_key = Some(key.clone());
                self.last_album = Some(album.to_string());
                self.same_fp_since = None;
                self.current_artwork()
            }
            // 字节变了：换歌的新封面，或同一首的封面细化 —— 立刻换图。
            ThumbVerdict::Accept => {
                let decoded = self.decode_or_cached(bytes, fp)?;
                let pix_fp = crate::cache::bytes_fingerprint(&decoded.rgba);
                if !key_is_new {
                    tracing::debug!(
                        title = %title,
                        len = bytes.len(),
                        fp = fp,
                        last_fp = self.last_thumb_fp,
                        "同 key 封面细化：缩略图字节变了，换成新图并按内容指纹更新缓存"
                    );
                } else {
                    tracing::debug!(
                        title = %title,
                        album = %album,
                        len = bytes.len(),
                        fp = fp,
                        pix_fp = pix_fp,
                        last_fp = self.last_thumb_fp,
                        last_pix_fp = self.last_pix_fp,
                        same_album = same_album,
                        "缩略图探查：新字节，采纳为当前封面"
                    );
                }
                self.last_thumb_fp = fp;
                self.last_pix_fp = pix_fp;
                self.last_key = Some(key.clone());
                self.last_album = Some(album.to_string());
                self.same_fp_since = None;
                Some(decoded)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_to_duration_handles_negative_and_zero() {
        assert_eq!(spans_to_duration(TimeSpan { Duration: 0 }), Duration::ZERO);
        assert_eq!(spans_to_duration(TimeSpan { Duration: -100 }), Duration::ZERO);
        assert_eq!(
            spans_to_duration(TimeSpan { Duration: 10_000_000 }),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn duration_to_ticks_roundtrip() {
        assert_eq!(duration_to_ticks(Duration::from_secs(1)), 10_000_000);
        assert_eq!(duration_to_ticks(Duration::ZERO), 0);
        let d = Duration::from_millis(1500);
        assert_eq!(
            spans_to_duration(TimeSpan {
                Duration: duration_to_ticks(d)
            }),
            d
        );
    }

    #[test]
    fn artwork_size_fits_budget() {
        assert_eq!(ARTWORK_SIZE, 96);
        let bytes = (ARTWORK_SIZE as usize).pow(2) * 4 * crate::cache::MAX_ENTRIES;
        assert!(bytes < 1_000_000, "封面缓存上限过大：{bytes}");
    }

    /// 网易云实测：`LastUpdatedTime` 是 WinRT 零值（1601 年）→ 必须判成「未初始化」。
    #[test]
    fn zero_filetime_is_not_a_valid_year() {
        assert_eq!(year_from_filetime_ticks(0), None);
        assert_eq!(year_from_filetime_ticks(-1), None);
    }

    /// 常规 FILETIME 值要还原出正确的年份。
    #[test]
    fn filetime_year_is_correct() {
        let ticks_1970 = 134_774i64 * 864_000_000_000;
        assert_eq!(year_from_filetime_ticks(ticks_1970), Some(1970));
        let days_2026 = 56 * 365 + 14;
        let ticks_2026 = (134_774 + days_2026) as i64 * 864_000_000_000;
        assert_eq!(year_from_filetime_ticks(ticks_2026), Some(2026));
        let ticks_2027 = ticks_2026 + 365 * 864_000_000_000;
        assert_eq!(year_from_filetime_ticks(ticks_2027), Some(2027));
    }

    #[test]
    fn normalize_timeline_clamps_offset_and_negative_spans() {
        assert_eq!(
            normalize_timeline(1_000, 11_000, 15_000),
            NormalizedTimeline {
                position_ms: 10_000,
                duration_ms: 10_000,
            }
        );
        assert_eq!(
            normalize_timeline(5_000, 3_000, 1_000),
            NormalizedTimeline {
                position_ms: 0,
                duration_ms: 0,
            }
        );
        // 起点非零、位置在起点之前：夹到 0。
        assert_eq!(
            normalize_timeline(2_000, 12_000, 500),
            NormalizedTimeline {
                position_ms: 0,
                duration_ms: 10_000,
            }
        );
    }

    #[test]
    fn source_id_only_normalizes_generic_identity() {
        assert_eq!(source_id("  Spotify.EXE "), "spotify");
        assert_eq!(source_id("cloudmusic.exe"), "cloudmusic");
        assert_eq!(source_id("Foo.Bar"), "foo.bar");
        assert_eq!(source_id(".exe"), ".exe");
        assert_eq!(source_id(""), "");
        // 不引入任何播放器别名：netease/kugou 只做通用小写去后缀。
        assert_eq!(source_id("cloudmusic"), "cloudmusic");
        assert_eq!(source_id("kugou"), "kugou");
    }

    #[test]
    fn update_age_is_capped_at_fifteen_seconds() {
        assert_eq!(clamp_update_age(None), None);
        assert_eq!(clamp_update_age(Some(0)), Some(Duration::ZERO));
        assert_eq!(clamp_update_age(Some(14_999)), Some(Duration::from_millis(14_999)));
        assert_eq!(clamp_update_age(Some(15_000)), Some(Duration::from_secs(15)));
        assert_eq!(clamp_update_age(Some(600_000)), Some(Duration::from_secs(15)));
        assert_eq!(
            live_position_ms(10_000, Some(100_000), Some(1_000), 100_000, true),
            25_000
        );
        assert_eq!(
            live_position_ms(10_000, Some(100_000), Some(1_000), 100_000, false),
            10_000
        );
        assert_eq!(
            live_position_ms(95_000, Some(100_000), Some(1_000), 100_000, true),
            100_000
        );
    }

    /// 15s 封顶必须真的作用到主进程的 `TimelineResolver`，而不是只停在纯函数里。
    #[test]
    fn timeline_resolver_does_not_jump_more_than_fifteen_seconds_from_stale_age() {
        use crate::snapshot::{Capabilities, MediaSnapshot, PlaybackState, Timeline};
        use crate::timeline::TimelineResolver;

        let snapshot = MediaSnapshot {
            has_session: true,
            state: PlaybackState::Playing,
            title: "stale-timestamp".into(),
            artist: "artist".into(),
            caps: Capabilities::default(),
            timeline: Timeline {
                position: Duration::from_secs(10),
                duration: Duration::from_secs(200),
                captured_at: Some(Instant::now()),
                update_age: clamp_update_age(Some(600_000)),
                updated_year: Some(2026),
            },
            ..Default::default()
        };
        let mut resolver = TimelineResolver::new();
        let resolved = resolver.resolve(&snapshot, Duration::ZERO);
        assert_eq!(resolved.position, Duration::from_secs(25));
    }
}
