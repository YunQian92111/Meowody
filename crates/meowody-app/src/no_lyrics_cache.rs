// SPDX-License-Identifier: GPL-3.0-only
//! 批次 6：无歌词结果的跨重启持久缓存。
//!
//! # 为什么需要
//!
//! `no_lyrics_confirmed` 以前只活在内存里的 `LyricsBundle` 上：同一进程内不会对
//! 「源站明确说没有歌词」的曲目反复重试；可**重启 Meowody 后**这份结论就丢了，
//! 下次再播到同一首又要向网易云三级端点 + QQ 重新问一遍（一次 1–3 秒）。
//! 这里把这类**确定性**结论落到与 `config.toml` 同目录的
//! `%LOCALAPPDATA%\Meowody\no-lyrics-cache.json`，下次启动（或下次切到该曲）直接复用：
//! 不联网、不重试、不出现「无事发生」的等待。
//!
//! # 边界（刻意不做什么）
//!
//! - 只缓存 `no_lyrics_confirmed == true` 的结论（见 [`should_record`]）。`NoMatch`、超时、
//!   网络错误、歌词未启用、离线、视频类应用等结果 `no_lyrics_confirmed` 都是 `false`，
//!   把这些瞬时/未查的情形写进缓存会把一次偶发失败放大成「7 天不再重试」。
//! - `Config.lyrics.cache_no_lyrics == false` 时**完全不读不写**：构造时不载入、查询直接未命中、
//!   记录是 no-op，磁盘上的旧缓存文件原样保留（不删不改），重新打开开关时再载入。
//! - 缓存文件是派生数据：损坏/版本不认识 → 当空缓存并覆盖，不做备份（区别于用户手写的
//!   `config.toml`）。读不到（权限等）只 warn，不覆盖。
//! - 命中**不续期**：TTL 是「无歌词这个结论的保质期」，不是 LRU 活跃期；过期即未命中并清理。
//!
//! # 键为什么是这些字段
//!
//! 与 `meowody_lyrics` 里 `LyricsRequest::key()` 的字段一一对齐：
//! `title/artist/aumid`（小写）+ `netease_song_id`（原样）+ `conversion` +
//! `filter_credits` + `filter_placeholders`。理由：
//!
//! - `netease_song_id` 区分同名不同版本（原版 / Live / 伴奏）；`title + artist` 只是无强主键时的弱键。
//! - `filter_credits` / `filter_placeholders` 直接参与 `LineFilterOptions`，会改变
//!   「过滤后还有没有可播的行」——同一首歌换了过滤规则，`NoLyrics` 的结论可能不成立，必须分键。
//! - `conversion`（繁简）本身不改「有没有歌词」，但为了让缓存键与 worker 去重键完全同构、
//!   以及「规则变化后重新判定」的语义不分叉，也纳入键（代价仅是切换繁简后对无歌词曲目多问一次）。
//! - `aumid` 区分播放器（网易云 / QQ 的源不同，同一个 songId 只有网易云才有意义）。
//!
//! 键的规范化与 `TrackIdentity::new` 一致（trim + 小写）；`aumid` 小写（`LyricSource::from_aumid`
//! 也按小写子串匹配）。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use meowody_lyrics::{ChineseConversion, LyricSource, LyricsBundle, TrackIdentity};
use serde::{Deserialize, Serialize};

/// 缓存文件名（与 `config.toml` 同目录，即 `%LOCALAPPDATA%\Meowody\`）。
pub const FILE_NAME: &str = "no-lyrics-cache.json";

/// 文件格式版本。结构变了就 +1；读到不认识的版本按空缓存覆盖。
///
/// v2（歌词升级 L3）：缓存键新增 `sources_scope`（本次确认时启用的在线源集合，
/// 排序后用逗号连接）。用户后来在设置里多开一个来源时，旧结论不再命中（其他源可能有词）；
/// v1 条目迁移保留并标记为旧默认来源集合 `netease,qq`。
pub const CACHE_VERSION: u32 = 2;

/// 一条「确认无歌词」结论的保质期：7 天。
///
/// 为什么不永久保存：源站可能补歌词、过滤规则实现也可能变；7 天是「既明显减少重复检索，
/// 又不会把旧结论锁死太久」的折中。过期即未命中并清理。
pub const NO_LYRICS_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// 最多保留多少条。按**写入/重新确认的时间顺序**淘汰最旧的（见 [`NoLyricsCache::record`]）。
/// 500 条 × 约 300 字节 ≈ 150 KB，足够覆盖常听曲库又不至于无限增长。
pub const MAX_ENTRIES: usize = 500;

/// 缓存文件路径：与 `config.toml`（`crates/meowody-app/src/config.rs::config_path`）同根。
///
/// 不写进程序目录/仓库：安装目录可能只读，且换版本/重装不该丢用户数据。
pub fn cache_path(config_path: &Path) -> PathBuf {
    config_path.parent().unwrap_or_else(|| Path::new("")).join(FILE_NAME)
}

/// 持久缓存的键。字段私有，必须经 [`NoLyricsKey::new`] 构造，保证规范化只在一处。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NoLyricsKey {
    /// 标题（trim + 小写，与 `TrackIdentity::title` 一致）。
    title: String,
    /// 艺术家（trim + 小写，与 `TrackIdentity::artist` 一致）。
    artist: String,
    /// 播放器 AUMID（小写）。
    aumid: String,
    /// 网易云曲目 ID（强主键；有它时同名不同版本也能分开）。
    netease_song_id: Option<String>,
    /// 繁简转换方向："none" / "traditional" / "simplified"。
    conversion: String,
    /// 是否过滤制作人员行（参与「有没有可播歌词」判定）。
    filter_credits: bool,
    /// 是否过滤占位行（参与「有没有可播歌词」判定）。
    filter_placeholders: bool,
    /// v2：确认无歌词时启用的在线来源集合（排序逗号连接；v1 旧条目迁移为 `netease,qq`）。
    #[serde(default)]
    sources_scope: String,
}

impl NoLyricsKey {
    /// 从当前曲目身份 + 本次请求的规则参数构造缓存键。
    ///
    /// 入参即 `poll_lyrics` 发 `LyricsRequest` 时用的同一组值；规范化交给 `TrackIdentity::new`
    /// （trim + 小写），与 worker 的 `LyricsRequest::key()` 保持同一套语义。
    pub fn new(
        identity: &TrackIdentity,
        aumid: &str,
        conversion: ChineseConversion,
        filter_credits: bool,
        filter_placeholders: bool,
    ) -> Self {
        let normalized = TrackIdentity::new(identity.netease_song_id.clone(), &identity.title, &identity.artist);
        Self {
            title: normalized.title,
            artist: normalized.artist,
            aumid: aumid.to_lowercase(),
            netease_song_id: normalized.netease_song_id,
            conversion: conversion_code(conversion).to_owned(),
            filter_credits,
            filter_placeholders,
            sources_scope: String::new(),
        }
    }

    /// v2：把当前启用的在线来源集合纳入键（排序去重；空 = 默认 `netease,qq`）。
    pub fn with_sources(mut self, enabled: &[String]) -> Self {
        let mut ids: Vec<String> = if enabled.is_empty() {
            vec!["netease".to_owned(), "qq".to_owned()]
        } else {
            enabled
                .iter()
                .map(|id| id.trim().to_ascii_lowercase())
                .filter(|id| !id.is_empty())
                .collect()
        };
        ids.sort();
        ids.dedup();
        self.sources_scope = ids.join(",");
        self
    }
}

/// 把转换方向写成稳定字符串码（不依赖 `Debug`/枚举序，换实现也不变）。
fn conversion_code(conversion: ChineseConversion) -> &'static str {
    match conversion {
        ChineseConversion::None => "none",
        ChineseConversion::Traditional => "traditional",
        ChineseConversion::Simplified => "simplified",
    }
}

/// 落盘的一条记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredRecord {
    key: NoLyricsKey,
    /// 无歌词确认时从网易云详情顺带取回的曲目时长（0 = 未知）。
    /// 要存：worker 的 `NoLyrics` 结果里带着它（「有总长但没歌词」的曲目进度条/布局仍需要），
    /// 命中缓存重建 bundle 时不能丢。
    duration_ms: u64,
    /// 首次确认时的 Unix 秒（TTL 起算点；命中不续期）。
    confirmed_at_unix: u64,
}

/// 磁盘 JSON 结构：`{ "version": 1, "entries": [ { "key": {...}, "duration_ms": ..., "confirmed_at_unix": ... } ] }`。
/// `entries` 顺序 = 写入顺序（旧 → 新）；淘汰从头部开始。
#[derive(Debug, Serialize, Deserialize)]
struct StoredFile {
    version: u32,
    entries: Vec<StoredRecord>,
}

/// 无歌词结果持久缓存（纯逻辑 + 文件 IO，路径与时钟都可注入，便于单测）。
///
/// 只在主线程（`poll_lyrics` 的调用方）持有并访问，不需要内部锁。条目最多 [`MAX_ENTRIES`] 条，
/// 线性扫描一次（≤ 500 条）只发生在换歌/首次判定时，不在每帧路径上。
#[derive(Debug)]
pub struct NoLyricsCache {
    enabled: bool,
    path: PathBuf,
    /// 顺序：最旧写入 → 最新写入/重新确认。
    entries: Vec<StoredRecord>,
}

impl NoLyricsCache {
    /// 打开缓存。`enabled == true` 时载入（并把过期/重复/超限清理掉、必要时写回）；
    /// `enabled == false` 时**不看磁盘**（不读不写），纯空内存状态。
    pub fn new(path: PathBuf, enabled: bool, now: SystemTime) -> Self {
        let mut cache = Self {
            enabled,
            path,
            entries: Vec::new(),
        };
        if enabled {
            cache.load(now);
        }
        cache
    }

    /// 缓存文件路径（测试/诊断用）。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 开关当前状态。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 当前内存里有效条目数（不含已过期未清理的——过期项在载入/查询/记录时都会被剔掉）。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否没有任何有效条目。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 切换开关（设置窗口 `cache_no_lyrics` 改动时调用）。
    ///
    /// - 关 → 开：此时才读盘（把上次启用期间留下的、未过期的条目载入）。
    /// - 开 → 关：清空内存、**不写盘**（「不读不写」；磁盘旧文件原样保留，重新打开时再载入）。
    ///
    /// 注意：不因为关开关就删除缓存文件 —— 那是一次写操作；用户只是想暂时停用缓存时，
    /// 不应该丢掉已有结论。
    pub fn set_enabled(&mut self, enabled: bool, now: SystemTime) {
        if enabled == self.enabled {
            return;
        }
        self.enabled = enabled;
        if enabled {
            self.load(now);
        } else {
            self.entries.clear();
        }
    }

    /// 查询一条结论；命中且未过期返回 `Some(duration_ms)`。
    ///
    /// 过期条目视为未命中并顺手从内存与磁盘清掉。关闭开关时直接未命中（不读）。
    pub fn lookup(&mut self, key: &NoLyricsKey, now: SystemTime) -> Option<u64> {
        if !self.enabled {
            return None;
        }
        let now_secs = unix_secs(now);
        let pos = self.entries.iter().position(|r| &r.key == key)?;
        if is_expired(self.entries[pos].confirmed_at_unix, now_secs) {
            self.entries.remove(pos);
            if let Err(e) = self.save() {
                tracing::warn!(path = %crate::logging::RedactedPath(&self.path), error = %e, "无歌词缓存：清理过期条目后写回失败（下次载入会再清理）");
            }
            return None;
        }
        Some(self.entries[pos].duration_ms)
    }

    /// 记下一条「源站确认无歌词」的结论（`now` 为确认时刻）。
    ///
    /// 返回是否成功写盘。关闭开关时是 no-op 并返回 `false`（不读不写）。
    /// 写盘失败只 warn：内存条目仍保留，本次会话内照样能少发一次请求。
    /// 同键重复确认：挪到最新、覆盖时长与确认时间（TTL 从这次重新起算）。
    /// 超过 [`MAX_ENTRIES`]：按写入顺序从最旧的开始淘汰。
    pub fn record(&mut self, key: NoLyricsKey, duration_ms: u64, now: SystemTime) -> bool {
        if !self.enabled {
            return false;
        }
        let now_secs = unix_secs(now);
        // 先顺手剔除已过期的（它们已不该占容量）。
        self.entries.retain(|r| !is_expired(r.confirmed_at_unix, now_secs));
        // 同一键重新确认：删除旧位置，下面 push 到末尾即「最新」。
        self.entries.retain(|r| r.key != key);
        self.entries.push(StoredRecord {
            key,
            duration_ms,
            confirmed_at_unix: now_secs,
        });
        while self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        match self.save() {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(path = %crate::logging::RedactedPath(&self.path), error = %e, "无歌词缓存写入失败（本次会话内仍生效，重启后可能丢失）");
                false
            }
        }
    }

    /// 从磁盘载入并清理（过期 / 重复键 / 超容量）。只在启用状态下调用。
    fn load(&mut self, now: SystemTime) {
        self.entries.clear();
        let raw = match fs::read(&self.path) {
            Ok(raw) => raw,
            // 首次运行/还没确认过任何无歌词曲目：合法空状态，不建文件。
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!(path = %crate::logging::RedactedPath(&self.path), error = %e, "无歌词缓存读取失败，本次按空缓存处理");
                return;
            }
        };
        let now_secs = unix_secs(now);
        let mut dirty = false;
        let mut records = match serde_json::from_slice::<StoredFile>(&raw) {
            Ok(file) if file.version == CACHE_VERSION => file.entries,
            Ok(mut file) if file.version == 1 => {
                // v1 → v2 迁移：保留旧条目，来源范围标记为旧版唯一可能的默认来源集合。
                for record in &mut file.entries {
                    if record.key.sources_scope.is_empty() {
                        record.key.sources_scope = "netease,qq".to_owned();
                    }
                }
                tracing::info!(entries = file.entries.len(), "无歌词缓存 v1→v2 迁移，保留旧条目");
                dirty = true;
                file.entries
            }
            Ok(file) => {
                tracing::warn!(
                    path = %crate::logging::RedactedPath(&self.path),
                    found = file.version,
                    expected = CACHE_VERSION,
                    "无歌词缓存版本不认识，按空缓存处理并覆盖"
                );
                dirty = true;
                Vec::new()
            }
            Err(e) => {
                tracing::warn!(path = %crate::logging::RedactedPath(&self.path), error = %e, "无歌词缓存文件损坏，按空缓存处理并覆盖");
                dirty = true;
                Vec::new()
            }
        };

        // 去重：同一键保留最后写入的那条，并视作最新（挪到末尾）。
        let original_len = records.len();
        let mut seen = std::collections::HashSet::new();
        let mut deduped = Vec::with_capacity(records.len());
        for rec in records.into_iter().rev() {
            if seen.insert(rec.key.clone()) {
                deduped.push(rec);
            }
        }
        deduped.reverse();
        if deduped.len() != original_len {
            dirty = true;
        }
        records = deduped;

        // 过期（含时间戳落在未来的不可信条目）→ 未命中并清理。
        let before = records.len();
        records.retain(|r| !is_expired(r.confirmed_at_unix, now_secs));
        if records.len() != before {
            dirty = true;
        }

        // 超容量（手改/未来版本/异常写入）：保留最新的 MAX_ENTRIES 条。
        if records.len() > MAX_ENTRIES {
            let drop = records.len() - MAX_ENTRIES;
            records.drain(..drop);
            dirty = true;
        }

        self.entries = records;
        if dirty && let Err(e) = self.save() {
            tracing::warn!(path = %crate::logging::RedactedPath(&self.path), error = %e, "无歌词缓存清理后写回失败（本次仅使用内存里的有效条目）");
        }
    }

    /// 原子写：先写同目录临时文件，再 rename 覆盖；失败退一步直接覆盖写。
    ///
    /// 为什么 tmp+rename：写入期间掉电/崩溃不会留下半个 JSON 把整份缓存变成「损坏」。
    /// 为什么还要直接覆盖的兜底：Windows 上目标文件被杀毒/索引器瞬时占用时 rename 可能失败；
    /// 缓存是派生数据，丢一条无歌词结论远好过写不进去。
    fn save(&self) -> io::Result<()> {
        // 不读不写：即使未来有调用方误用，关开关时也绝不落盘。
        if !self.enabled {
            return Ok(());
        }
        let file = StoredFile {
            version: CACHE_VERSION,
            entries: self.entries.clone(),
        };
        let bytes = serde_json::to_vec(&file).map_err(io::Error::other)?;
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let tmp = tmp_path(&self.path);
        match fs::write(&tmp, &bytes).and_then(|()| fs::rename(&tmp, &self.path)) {
            Ok(()) => Ok(()),
            Err(first) => {
                let _ = fs::remove_file(&tmp);
                match fs::write(&self.path, &bytes) {
                    Ok(()) => Ok(()),
                    Err(second) => Err(io::Error::new(
                        second.kind(),
                        format!("tmp+rename 失败（{first}），直接覆盖也失败（{second}）"),
                    )),
                }
            }
        }
    }
}

/// 临时文件路径（带 PID，避免同目录两个进程实例互相踩临时文件）。
fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| FILE_NAME.into());
    name.push(format!(".{}.tmp", std::process::id()));
    path.with_file_name(name)
}

/// `SystemTime` → Unix 秒（早于纪元按 0 处理；缓存 TTL 以秒为粒度完全够）。
fn unix_secs(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 是否过期。时间戳落在未来（系统时钟回拨/被改过）按**过期**处理：
/// 否则一条未来时间戳的条目会一直被当成新鲜结论命中。清掉之后重新确认会用当前时钟计时。
fn is_expired(confirmed_at_unix: u64, now_unix: u64) -> bool {
    if now_unix < confirmed_at_unix {
        return true;
    }
    now_unix - confirmed_at_unix >= NO_LYRICS_TTL.as_secs()
}

/// 这次结果该不该写进持久缓存。
///
/// 只有「源站确认无歌词」（`no_lyrics_confirmed == true`）且手里正好握有**在途请求的键**
/// （`pending_key.is_some()`）且开关开启时才算数。`NoMatch`、超时、网络错误、未启用、离线、
/// 视频类应用的结果 `no_lyrics_confirmed` 都是 `false`，绝不入缓存。
pub fn should_record(bundle: &LyricsBundle, pending_key: Option<&NoLyricsKey>, cache_enabled: bool) -> bool {
    cache_enabled && bundle.no_lyrics_confirmed && pending_key.is_some()
}

/// 把缓存命中还原成与 worker「确认无歌词」结果等价的 `LyricsBundle`。
///
/// 与 `do_fetch` 的 `Err(NoLyrics)` 分支对齐：`source` 由 `aumid` 推导（网易云 / QQ）、
/// `duration_ms` 取缓存里的（确认时顺带取回的曲目总长）、`identity` 用当前曲目身份
/// （保证 `identity.matches()` 与展示逻辑一致）、`no_lyrics_confirmed = true`
/// （`wants_retry() == false` → 不会 10 秒重试）。`matched_title/score/line_decisions` 保持默认，
/// 与源站无歌词时 worker 返回的 bundle 一致。
pub fn cached_bundle(key: &NoLyricsKey, identity: &TrackIdentity, duration_ms: u64) -> LyricsBundle {
    LyricsBundle {
        source: LyricSource::from_aumid(&key.aumid),
        duration_ms,
        identity: identity.clone(),
        no_lyrics_confirmed: true,
        ..LyricsBundle::default()
    }
}

/// 主线程 `poll_lyrics` 在提交歌词请求前的「持久缓存优先」查询。
///
/// 把是否允许用缓存顶替一次联网检索的闸门收在这里，便于单测：
/// - `lyrics_enabled == false`（歌词总开关关闭）→ 不查：关掉歌词的语义是「不显示」，
///   不能拿旧结论顶替；
/// - 缓存开关关闭 → `lookup` 自身返回 `None`（不读盘、不碰文件）；
/// - `offline` **不是**闸门：离线只是不许联网，复用本机已确认的结论并不联网，属合理延伸。
///
/// 命中返回可直接赋给 `lyrics_bundle` 的等价 bundle；`None` 表示照旧向 worker 发请求。
pub fn lookup_for_request(
    cache: &mut NoLyricsCache,
    lyrics_enabled: bool,
    key: &NoLyricsKey,
    identity: &TrackIdentity,
    now: SystemTime,
) -> Option<LyricsBundle> {
    if !lyrics_enabled {
        return None;
    }
    let duration_ms = cache.lookup(key, now)?;
    Some(cached_bundle(key, identity, duration_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 所有测试共用的「现在」：2027-01-15 附近，避免与真实时钟耦合。
    const T0_SECS: u64 = 1_800_000_000;

    fn at(offset_secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(T0_SECS + offset_secs)
    }

    /// 每个单测一个独立临时目录（`TEMP` 下的 `meowody-nlc-*`），不碰真实用户目录。
    fn tmp_dir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("meowody-nlc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn key_with(
        song_id: Option<&str>,
        title: &str,
        artist: &str,
        aumid: &str,
        conversion: ChineseConversion,
        filter_credits: bool,
        filter_placeholders: bool,
    ) -> NoLyricsKey {
        let identity = TrackIdentity::new(song_id.map(str::to_owned), title, artist);
        NoLyricsKey::new(&identity, aumid, conversion, filter_credits, filter_placeholders)
    }

    /// 最常用的一把键：网易云、无转换、两个过滤都开（默认配置）。
    fn key(song_id: Option<&str>, title: &str, artist: &str) -> NoLyricsKey {
        key_with(
            song_id,
            title,
            artist,
            "cloudmusic.exe",
            ChineseConversion::None,
            true,
            true,
        )
    }

    fn song(n: usize) -> NoLyricsKey {
        key(Some(&n.to_string()), &format!("歌{n}"), "歌手")
    }

    #[test]
    fn v1_cache_migrates_to_v2_and_keeps_entries() {
        let dir = tmp_dir("v1migrate");
        let p = dir.join(FILE_NAME);
        // v1 条目：key 里没有 sources_scope 字段。
        let v1 = format!(
            r#"{{"version":1,"entries":[{{"key":{{"title":"a","artist":"b","aumid":"cloudmusic.exe","netease_song_id":null,"conversion":"none","filter_credits":true,"filter_placeholders":true}},"duration_ms":1234,"confirmed_at_unix":{}}}]}}"#,
            T0_SECS + 1500
        );
        fs::write(&p, v1).unwrap();
        let mut cache = NoLyricsCache::new(p.clone(), true, at(2000));
        assert_eq!(cache.len(), 1, "v1 条目迁移后必须保留");
        let identity = TrackIdentity::new(None, "A", "B");
        let key = NoLyricsKey::new(&identity, "cloudmusic.exe", ChineseConversion::None, true, true)
            .with_sources(&["qq".into(), "netease".into()]);
        assert_eq!(cache.lookup(&key, at(2000)), Some(1234));
        // 迁移后写回版本 2。
        let on_disk: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert_eq!(on_disk["version"], 2);
        // 多开一个来源后，旧结论不再命中（其他源可能有歌词）。
        let expanded = NoLyricsKey::new(&identity, "cloudmusic.exe", ChineseConversion::None, true, true)
            .with_sources(&["netease".into(), "qq".into(), "kugou".into()]);
        assert_eq!(cache.lookup(&expanded, at(2000)), None, "多开来源后旧结论不再命中");
    }
    #[test]
    fn cache_path_sits_next_to_config() {
        let cfg = Path::new(r"C:\Users\someone\AppData\Local\Meowody\config.toml");
        assert_eq!(
            cache_path(cfg),
            Path::new(r"C:\Users\someone\AppData\Local\Meowody\no-lyrics-cache.json"),
            "缓存与 config.toml 同目录，不写进程序目录/仓库"
        );
        assert_eq!(cache_path(Path::new("config.toml")), Path::new(FILE_NAME));
        assert_eq!(cache_path(Path::new("")), Path::new(FILE_NAME));
    }

    #[test]
    fn missing_file_is_empty_and_never_created_by_reads() {
        let dir = tmp_dir("missing");
        let path = dir.join(FILE_NAME);
        let mut c = NoLyricsCache::new(path.clone(), true, at(0));
        assert_eq!(c.len(), 0);
        assert!(c.is_empty());
        assert_eq!(c.lookup(&key(Some("186016"), "晴天", "周杰伦"), at(0)), None);
        assert!(!path.exists(), "只读查询不应凭空建文件");
    }

    #[test]
    fn record_survives_reload_across_instances() {
        let dir = tmp_dir("reload");
        let path = dir.join(FILE_NAME);
        let k = key(Some("186016"), "晴天", "周杰伦");
        {
            let mut c = NoLyricsCache::new(path.clone(), true, at(0));
            assert!(c.record(k.clone(), 269_000, at(10)), "启用时 record 应成功写盘");
            assert_eq!(c.lookup(&k, at(11)), Some(269_000));
        }
        // 模拟重启：同一文件、全新实例、时钟前进一小时（旧内存状态全没了）。
        let mut restarted = NoLyricsCache::new(path.clone(), true, at(3600));
        assert_eq!(restarted.len(), 1, "重启后应载入上次的确认结论");
        assert_eq!(restarted.lookup(&k, at(3600)), Some(269_000));
        // 落盘目录里只应有正式文件，不残留 .tmp。
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![FILE_NAME.to_owned()], "原子写的临时文件必须已被 rename 掉");
        // JSON 顶层有 version；条目里保存了时长。
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["version"], CACHE_VERSION);
        assert_eq!(v["entries"][0]["duration_ms"], 269_000);
        assert_eq!(v["entries"][0]["key"]["netease_song_id"], "186016");
    }

    #[test]
    fn record_creates_missing_parent_directory() {
        let dir = tmp_dir("mkdir");
        let path = dir.join("nested").join("deeper").join(FILE_NAME);
        let mut c = NoLyricsCache::new(path.clone(), true, at(0));
        let k = key(Some("1"), "一", "A");
        assert!(c.record(k.clone(), 7, at(1)), "父目录不存在时应自动创建");
        assert!(path.exists());
        assert_eq!(NoLyricsCache::new(path, true, at(2)).lookup(&k, at(2)), Some(7));
    }

    #[test]
    fn cached_bundle_matches_confirmed_no_lyrics_semantics() {
        let k = key(Some("186016"), "晴天", "周杰伦");
        let identity = TrackIdentity::new(Some("186016".into()), "晴天", "周杰伦");
        let b = cached_bundle(&k, &identity, 269_000);
        assert!(b.no_lyrics_confirmed, "命中结果必须是「确认无歌词」");
        assert!(!b.has_lyrics());
        assert!(!b.wants_retry(), "缓存命中后不得进入 10 秒重试路径");
        assert_eq!(b.duration_ms, 269_000, "确认时顺带取回的曲目总长不能丢");
        assert_eq!(b.identity, identity);
        assert!(b.identity.matches(&identity));
        assert_eq!(
            b.source,
            Some(LyricSource::Netease),
            "source 按 aumid 还原，与 worker 的 NoLyrics 结果一致"
        );
        assert!(b.translations.is_empty());
        assert!(b.romanizations.is_empty());
        assert!(b.matched_title.is_empty());
        assert_eq!(b.score, 0.0);
        assert!(b.line_decisions.is_empty());
        // QQ 播放器来源同样按 aumid 还原。
        let qq = key_with(
            None,
            "Hello",
            "Adele",
            "QQMusic.exe",
            ChineseConversion::None,
            true,
            true,
        );
        let qb = cached_bundle(&qq, &TrackIdentity::new(None, "Hello", "Adele"), 10);
        assert_eq!(qb.source, Some(LyricSource::Qq));
        assert!(qb.no_lyrics_confirmed);
    }

    #[test]
    fn lookup_for_request_gates_on_lyrics_and_cache_switches() {
        let dir = tmp_dir("gates");
        let path = dir.join(FILE_NAME);
        let k = key(Some("186016"), "晴天", "周杰伦");
        let identity = TrackIdentity::new(Some("186016".into()), "晴天", "周杰伦");

        // 缓存开启、歌词开启 → 命中，得到等价 bundle。
        let mut c = NoLyricsCache::new(path.clone(), true, at(0));
        assert!(c.record(k.clone(), 269_000, at(0)));
        let hit = lookup_for_request(&mut c, true, &k, &identity, at(10)).expect("两个开关都开时应命中");
        assert!(hit.no_lyrics_confirmed);
        assert!(!hit.wants_retry(), "命中后不得再走重试");
        assert_eq!(hit.duration_ms, 269_000);
        assert_eq!(hit.source, Some(LyricSource::Netease));

        // 歌词总开关关闭 → 不查缓存（即使缓存开着、条目有效）。
        assert!(
            lookup_for_request(&mut c, false, &k, &identity, at(10)).is_none(),
            "关掉歌词时不能拿旧结论顶替"
        );

        // 缓存开关关闭 → 不读（即便磁盘上有有效条目）；重新打开后旧条目仍可用。
        let mut off = NoLyricsCache::new(path.clone(), false, at(10));
        assert!(
            lookup_for_request(&mut off, true, &k, &identity, at(10)).is_none(),
            "缓存关闭时不读盘"
        );
        off.set_enabled(true, at(11));
        assert!(
            lookup_for_request(&mut off, true, &k, &identity, at(11)).is_some(),
            "重新开启后可复用旧条目"
        );

        // 没确认过的曲目 / 超过 TTL → 未命中，走正常请求。
        let unknown = key(Some("999"), "没听过", "某人");
        assert!(
            lookup_for_request(
                &mut c,
                true,
                &unknown,
                &TrackIdentity::new(Some("999".into()), "没听过", "某人"),
                at(10)
            )
            .is_none()
        );
        assert!(
            lookup_for_request(&mut c, true, &k, &identity, at(NO_LYRICS_TTL.as_secs())).is_none(),
            "过期后不再命中"
        );
    }

    #[test]
    fn entry_expires_after_seven_days_and_is_pruned() {
        let dir = tmp_dir("ttl");
        let path = dir.join(FILE_NAME);
        let k = key(Some("186016"), "晴天", "周杰伦");
        let mut c = NoLyricsCache::new(path.clone(), true, at(0));
        assert!(c.record(k.clone(), 1000, at(0)));
        let ttl = NO_LYRICS_TTL.as_secs();
        assert_eq!(ttl, 7 * 24 * 60 * 60, "TTL 是 7 天");
        assert_eq!(c.lookup(&k, at(ttl - 1)), Some(1000), "TTL 最后一秒仍有效");
        assert_eq!(c.lookup(&k, at(ttl)), None, "满 7 天即过期（未命中）");
        assert_eq!(c.len(), 0, "过期条目应被清掉");
        assert_eq!(
            NoLyricsCache::new(path.clone(), true, at(ttl)).len(),
            0,
            "重启后也不应再命中"
        );
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("186016"), "过期条目应从磁盘文件里清理掉：{raw}");
    }

    #[test]
    fn lookup_prunes_expired_entry_from_disk_but_keeps_fresh_ones() {
        let dir = tmp_dir("ttl-prune");
        let path = dir.join(FILE_NAME);
        let old = key(Some("old"), "旧歌", "A");
        let fresh = key(Some("fresh"), "新歌", "A");
        let mut c = NoLyricsCache::new(path.clone(), true, at(0));
        c.record(old.clone(), 1, at(0));
        c.record(fresh.clone(), 2, at(NO_LYRICS_TTL.as_secs() - 10));
        // 只让 old 过期：现在 = TTL + 5；fresh 的确认时刻 = TTL - 10 → 只过了 15 秒。
        let now = at(NO_LYRICS_TTL.as_secs() + 5);
        assert_eq!(c.lookup(&old, now), None);
        assert_eq!(c.lookup(&fresh, now), Some(2));
        let reloaded = NoLyricsCache::new(path.clone(), true, now);
        assert_eq!(reloaded.len(), 1, "落盘清理后只剩未过期的");
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("\"old\""), "过期条目应已从磁盘移除");
        assert!(raw.contains("\"fresh\""));
    }

    #[test]
    fn future_timestamp_is_treated_as_expired() {
        let dir = tmp_dir("future");
        let path = dir.join(FILE_NAME);
        let k = key(Some("1"), "一", "A");
        let mut c = NoLyricsCache::new(path.clone(), true, at(100));
        c.record(k.clone(), 5, at(100));
        // 时钟回拨到确认时刻之前：时间戳落在未来 → 不可信，按过期处理。
        assert_eq!(c.lookup(&k, at(50)), None);
        assert_eq!(c.len(), 0);
        assert_eq!(NoLyricsCache::new(path, true, at(50)).len(), 0);
    }

    #[test]
    fn capacity_evicts_oldest_entries_and_keeps_newest() {
        let dir = tmp_dir("cap");
        let path = dir.join(FILE_NAME);
        let mut c = NoLyricsCache::new(path.clone(), true, at(0));
        // 写 MAX_ENTRIES + 1 条：第 501 条落盘时最旧的 song(0) 应被淘汰。
        for i in 0..=MAX_ENTRIES {
            assert!(c.record(song(i), i as u64, at(i as u64)), "第 {i} 条应写入成功");
        }
        assert_eq!(c.len(), MAX_ENTRIES);
        assert_eq!(c.lookup(&song(0), at(600)), None, "写满后最旧的那条应被淘汰");
        assert_eq!(c.lookup(&song(1), at(600)), Some(1));
        assert_eq!(c.lookup(&song(MAX_ENTRIES), at(600)), Some(MAX_ENTRIES as u64));
        // 重启后仍不超过上限，最新保留、最旧淘汰。
        let mut reloaded = NoLyricsCache::new(path.clone(), true, at(700));
        assert_eq!(reloaded.len(), MAX_ENTRIES);
        assert_eq!(reloaded.lookup(&song(0), at(700)), None);
        assert_eq!(reloaded.lookup(&song(MAX_ENTRIES), at(700)), Some(MAX_ENTRIES as u64));
        // 再写一条：淘汰当前最旧的（song(1)），仍然保持上限。
        let extra = key(Some("extra"), "新歌", "歌手");
        assert!(reloaded.record(extra.clone(), 9, at(800)));
        assert_eq!(reloaded.len(), MAX_ENTRIES);
        assert_eq!(reloaded.lookup(&song(1), at(800)), None);
        assert_eq!(reloaded.lookup(&song(2), at(800)), Some(2));
        assert_eq!(reloaded.lookup(&extra, at(800)), Some(9));
        // 文件层面的条目数也受限。
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["entries"].as_array().unwrap().len(), MAX_ENTRIES);
    }

    #[test]
    fn re_confirming_same_key_moves_it_to_newest() {
        let dir = tmp_dir("order");
        let path = dir.join(FILE_NAME);
        let mut c = NoLyricsCache::new(path.clone(), true, at(0));
        let k1 = key(Some("1"), "一", "A");
        let k2 = key(Some("2"), "二", "A");
        c.record(k1.clone(), 10, at(0));
        c.record(k2.clone(), 20, at(1));
        c.record(k1.clone(), 11, at(2)); // 重新确认：时长更新、顺序挪到最新，不重复占两条。
        assert_eq!(c.len(), 2, "同键不应重复占两条");
        assert_eq!(c.lookup(&k1, at(3)), Some(11), "重新确认后的时长应生效");
        // 再塞到上限：现在 k2 才是最旧写入，应最先被淘汰；k1 刚重新确认过应保留。
        for i in 0..MAX_ENTRIES - 1 {
            let n = 10_000 + i;
            c.record(song(n), 1, at(10 + i as u64));
        }
        assert_eq!(c.len(), MAX_ENTRIES);
        assert_eq!(c.lookup(&k2, at(1000)), None, "重新确认过的 k1 不再是最旧，k2 应被淘汰");
        assert_eq!(c.lookup(&k1, at(1000)), Some(11), "刚重新确认过的键应保留");
        let reloaded = NoLyricsCache::new(path, true, at(1000));
        assert_eq!(reloaded.len(), MAX_ENTRIES);
    }

    #[test]
    fn corrupt_file_is_treated_as_empty_and_overwritten() {
        let dir = tmp_dir("corrupt");
        let path = dir.join(FILE_NAME);
        fs::write(&path, b"{ this is not json").unwrap();
        let mut c = NoLyricsCache::new(path.clone(), true, at(0));
        assert_eq!(c.len(), 0, "损坏文件按空缓存处理");
        let raw = fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).expect("坏文件应被重写为合法 JSON");
        assert_eq!(v["version"], CACHE_VERSION);
        assert_eq!(v["entries"].as_array().unwrap().len(), 0);
        // 覆盖之后照常可用。
        let k = key(Some("1"), "一", "A");
        assert!(c.record(k.clone(), 5, at(1)));
        assert_eq!(NoLyricsCache::new(path, true, at(2)).lookup(&k, at(2)), Some(5));
    }

    #[test]
    fn valid_json_with_wrong_shape_or_version_is_treated_as_empty_and_overwritten() {
        // 结构不对（合法 JSON 但不是我们的格式）。
        let d1 = tmp_dir("shape");
        let p1 = d1.join(FILE_NAME);
        fs::write(&p1, br#"{"version":1,"entries":[{"key":"oops"}]}"#).unwrap();
        let c1 = NoLyricsCache::new(p1.clone(), true, at(0));
        assert_eq!(c1.len(), 0);
        let v1: serde_json::Value = serde_json::from_str(&fs::read_to_string(&p1).unwrap()).unwrap();
        assert_eq!(v1["version"], CACHE_VERSION);
        assert_eq!(v1["entries"].as_array().unwrap().len(), 0);

        // 版本不认识。
        let d2 = tmp_dir("version");
        let p2 = d2.join(FILE_NAME);
        fs::write(&p2, br#"{"version":999,"entries":[]}"#).unwrap();
        let c2 = NoLyricsCache::new(p2.clone(), true, at(0));
        assert_eq!(c2.len(), 0);
        let v2: serde_json::Value = serde_json::from_str(&fs::read_to_string(&p2).unwrap()).unwrap();
        assert_eq!(v2["version"], CACHE_VERSION, "未知版本应被当前版本覆盖");
    }

    #[test]
    fn disabled_cache_never_reads_or_writes() {
        let dir = tmp_dir("disabled");
        let path = dir.join(FILE_NAME);
        let k = key(Some("1"), "一", "A");
        {
            let mut c = NoLyricsCache::new(path.clone(), true, at(0));
            assert!(c.record(k.clone(), 1234, at(0)));
        }
        let before = fs::read(&path).unwrap();
        let mtime_before = fs::metadata(&path).unwrap().modified().unwrap();

        // 启动时关闭：不载入已有缓存、查询未命中、record 是 no-op、文件一个字节都不动。
        let mut off = NoLyricsCache::new(path.clone(), false, at(10));
        assert!(!off.is_enabled());
        assert_eq!(off.len(), 0, "关闭时不读盘：旧条目不应可见");
        assert_eq!(off.lookup(&k, at(10)), None);
        assert!(
            !off.record(key(Some("2"), "二", "A"), 5, at(10)),
            "关闭时 record 必须返回 false"
        );
        assert_eq!(fs::read(&path).unwrap(), before, "关闭时不得改写文件");
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            mtime_before,
            "关闭时连 mtime 都不应变化"
        );

        // 运行中打开：此时才读盘，旧条目仍在；只查询不写盘。
        off.set_enabled(true, at(20));
        assert_eq!(off.len(), 1, "打开后应载入此前磁盘上的有效条目");
        assert_eq!(off.lookup(&k, at(20)), Some(1234));
        assert_eq!(fs::read(&path).unwrap(), before, "仅切换开关并查询不应写盘");

        // 再关掉：内存清空、不写盘（磁盘旧文件原样保留）；重新打开会再次载入。
        off.set_enabled(false, at(30));
        assert_eq!(off.len(), 0);
        assert_eq!(off.lookup(&k, at(30)), None);
        assert_eq!(fs::read(&path).unwrap(), before, "关开关不得清空/改写磁盘缓存");
        off.set_enabled(true, at(40));
        assert_eq!(off.len(), 1);
        assert_eq!(off.lookup(&k, at(40)), Some(1234));
    }

    #[test]
    fn disabled_cache_does_not_touch_corrupt_file_until_enabled() {
        let dir = tmp_dir("disabled-corrupt");
        let path = dir.join(FILE_NAME);
        fs::write(&path, b"garbage").unwrap();
        let k = key(Some("1"), "一", "A");
        let mut c = NoLyricsCache::new(path.clone(), false, at(0));
        assert_eq!(c.lookup(&k, at(0)), None);
        assert!(!c.record(k.clone(), 1, at(0)));
        assert_eq!(fs::read(&path).unwrap(), b"garbage", "关闭时坏文件也不碰");
        // 打开后才按坏文件处理：当空并覆盖为合法空缓存。
        c.set_enabled(true, at(1));
        assert_eq!(c.len(), 0);
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["version"], CACHE_VERSION);
    }

    #[test]
    fn record_while_disabled_does_not_create_file() {
        let dir = tmp_dir("disabled-no-create");
        let path = dir.join(FILE_NAME);
        let mut c = NoLyricsCache::new(path.clone(), false, at(0));
        assert!(!c.record(key(Some("1"), "一", "A"), 1, at(0)));
        assert!(!path.exists(), "关闭时 record 不得建文件");
    }

    #[test]
    fn keys_isolate_song_versions_app_and_rules() {
        let dir = tmp_dir("keys");
        let path = dir.join(FILE_NAME);
        let mut c = NoLyricsCache::new(path, true, at(0));
        let cloud = "cloudmusic.exe";
        let base = key_with(
            Some("186016"),
            "晴天",
            "周杰伦",
            cloud,
            ChineseConversion::None,
            true,
            true,
        );
        assert!(c.record(base.clone(), 100, at(0)));

        // 同名不同 songId（原版 / Live 版）：绝不能互相命中。
        let other_version = key_with(
            Some("186017"),
            "晴天",
            "周杰伦",
            cloud,
            ChineseConversion::None,
            true,
            true,
        );
        assert_eq!(c.lookup(&other_version, at(1)), None, "同名不同 songId 必须隔离");
        // 一边有强主键一边没有：也不命中。
        let no_song_id = key_with(None, "晴天", "周杰伦", cloud, ChineseConversion::None, true, true);
        assert_eq!(c.lookup(&no_song_id, at(1)), None);
        // 另一个播放器（aumid 不同）不命中。
        let other_app = key_with(
            Some("186016"),
            "晴天",
            "周杰伦",
            "QQMusic.exe",
            ChineseConversion::None,
            true,
            true,
        );
        assert_eq!(c.lookup(&other_app, at(1)), None, "不同播放器必须隔离");
        // 规则不同：繁简转换、过滤制作人员、过滤占位符，三个维度都必须分键。
        for rule in [
            key_with(
                Some("186016"),
                "晴天",
                "周杰伦",
                cloud,
                ChineseConversion::Traditional,
                true,
                true,
            ),
            key_with(
                Some("186016"),
                "晴天",
                "周杰伦",
                cloud,
                ChineseConversion::Simplified,
                true,
                true,
            ),
            key_with(
                Some("186016"),
                "晴天",
                "周杰伦",
                cloud,
                ChineseConversion::None,
                false,
                true,
            ),
            key_with(
                Some("186016"),
                "晴天",
                "周杰伦",
                cloud,
                ChineseConversion::None,
                true,
                false,
            ),
        ] {
            assert_eq!(c.lookup(&rule, at(1)), None, "规则不同的键必须隔离：{rule:?}");
        }
        // 规范化后相同的输入命中（songId/title/artist 首尾空白、aumid 大小写）。
        let normalized = key_with(
            Some(" 186016 "),
            " 晴天 ",
            " 周杰伦 ",
            "CloudMusic.EXE",
            ChineseConversion::None,
            true,
            true,
        );
        assert_eq!(c.lookup(&normalized, at(1)), Some(100));
        assert_eq!(c.lookup(&base, at(2)), Some(100));

        // 无强主键时退回 title+artist 区分：大小写/空白归一后命中，不同歌手不命中。
        let latin = key_with(None, "Hello", "Adele", cloud, ChineseConversion::None, true, true);
        assert!(c.record(latin.clone(), 1, at(3)));
        let latin_lower = key_with(None, "hello", "ADELE", cloud, ChineseConversion::None, true, true);
        assert_eq!(c.lookup(&latin_lower, at(4)), Some(1));
        let other_artist = key_with(
            None,
            "hello",
            "Someone Else",
            cloud,
            ChineseConversion::None,
            true,
            true,
        );
        assert_eq!(c.lookup(&other_artist, at(4)), None);
    }

    #[test]
    fn only_confirmed_no_lyrics_with_pending_key_is_recorded() {
        let k = key(Some("1"), "一", "A");
        let identity = TrackIdentity::new(Some("1".into()), "一", "A");
        let confirmed = cached_bundle(&k, &identity, 100);
        assert!(confirmed.no_lyrics_confirmed);
        assert!(
            should_record(&confirmed, Some(&k), true),
            "确认无歌词 + 在途键 + 开关开 → 写"
        );
        // 开关关闭：不写。
        assert!(
            !should_record(&confirmed, Some(&k), false),
            "cache_no_lyrics=false 时不得写入"
        );
        // 没有对应的在途请求键（过时/重复投递的结果）：不写。
        assert!(!should_record(&confirmed, None, true), "没有在途键时不得写入");
        // 瞬时失败（NoMatch / 超时 / 网络错误 / 未启用歌词 / 离线 / 视频类）：
        // no_lyrics_confirmed=false，即使有在途键也不写。
        let transient = LyricsBundle::default();
        assert!(!transient.no_lyrics_confirmed);
        assert!(!should_record(&transient, Some(&k), true), "瞬时失败绝不能写入缓存");
        // 有歌词的结果即使误带 pending key 也不写。
        let mut with_lyrics = confirmed.clone();
        with_lyrics.no_lyrics_confirmed = false;
        assert!(!should_record(&with_lyrics, Some(&k), true));
        // 失败的 bundle 即使带 source/identity/duration 但没定性，也不写。
        let failed_lookup = LyricsBundle {
            source: Some(LyricSource::Netease),
            duration_ms: 1234,
            identity: identity.clone(),
            ..LyricsBundle::default()
        };
        assert!(!should_record(&failed_lookup, Some(&k), true));
    }

    #[test]
    fn load_prunes_expired_entries_and_rewrites_file() {
        let dir = tmp_dir("load-prune");
        let path = dir.join(FILE_NAME);
        let ttl = NO_LYRICS_TTL.as_secs();
        let expired = StoredRecord {
            key: key(Some("expired"), "过期", "A"),
            duration_ms: 1,
            confirmed_at_unix: T0_SECS - ttl - 1,
        };
        let valid = StoredRecord {
            key: key(Some("valid"), "有效", "A"),
            duration_ms: 2,
            confirmed_at_unix: T0_SECS - 10,
        };
        let future = StoredRecord {
            key: key(Some("future"), "未来", "A"),
            duration_ms: 3,
            confirmed_at_unix: T0_SECS + 9999,
        };
        let file = StoredFile {
            version: CACHE_VERSION,
            entries: vec![expired, valid, future],
        };
        fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let c = NoLyricsCache::new(path.clone(), true, at(0));
        assert_eq!(c.len(), 1, "载入时应剔掉过期与时间戳在未来的条目");
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let entries = v["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "清理结果应写回磁盘");
        assert_eq!(entries[0]["key"]["netease_song_id"], "valid");
    }

    #[test]
    fn load_dedupes_duplicate_keys_keeping_latest() {
        let dir = tmp_dir("load-dup");
        let path = dir.join(FILE_NAME);
        let k = key(Some("dup"), "重复", "A");
        let other = key(Some("other"), "别的", "A");
        let records = vec![
            StoredRecord {
                key: k.clone(),
                duration_ms: 1,
                confirmed_at_unix: T0_SECS,
            },
            StoredRecord {
                key: other.clone(),
                duration_ms: 9,
                confirmed_at_unix: T0_SECS + 1,
            },
            StoredRecord {
                key: k.clone(),
                duration_ms: 2,
                confirmed_at_unix: T0_SECS + 2,
            },
        ];
        fs::write(
            &path,
            serde_json::to_vec(&StoredFile {
                version: CACHE_VERSION,
                entries: records,
            })
            .unwrap(),
        )
        .unwrap();
        let mut c = NoLyricsCache::new(path.clone(), true, at(10));
        assert_eq!(c.len(), 2, "重复键只算一条");
        assert_eq!(c.lookup(&k, at(10)), Some(2), "保留后写入（最新）的那条");
        assert_eq!(c.lookup(&other, at(10)), Some(9));
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let entries = v["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "去重结果应写回磁盘");
        // 去重后顺序仍是「旧 → 新」：other 是旧，重新确认过的 k 挪到了最新（末尾）。
        assert_eq!(entries[0]["key"]["netease_song_id"], "other");
        assert_eq!(entries[1]["key"]["netease_song_id"], "dup");
    }

    #[test]
    fn load_truncates_over_capacity_keeping_newest() {
        let dir = tmp_dir("load-cap");
        let path = dir.join(FILE_NAME);
        let total = MAX_ENTRIES + 10;
        let mut entries = Vec::with_capacity(total);
        for i in 0..total {
            entries.push(StoredRecord {
                key: song(i),
                duration_ms: i as u64,
                confirmed_at_unix: T0_SECS + i as u64,
            });
        }
        fs::write(
            &path,
            serde_json::to_vec(&StoredFile {
                version: CACHE_VERSION,
                entries,
            })
            .unwrap(),
        )
        .unwrap();
        let mut c = NoLyricsCache::new(path.clone(), true, at(1000));
        assert_eq!(c.len(), MAX_ENTRIES, "超容量文件载入时截断到上限");
        assert_eq!(c.lookup(&song(0), at(1000)), None);
        assert_eq!(c.lookup(&song(9), at(1000)), None, "最旧的 10 条应被截掉");
        assert_eq!(c.lookup(&song(10), at(1000)), Some(10));
        assert_eq!(c.lookup(&song(total - 1), at(1000)), Some((total - 1) as u64));
        let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["entries"].as_array().unwrap().len(),
            MAX_ENTRIES,
            "截断结果应写回磁盘"
        );
    }
}
