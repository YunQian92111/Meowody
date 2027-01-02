// SPDX-License-Identifier: GPL-3.0-only
//! 封面缓存（AC-1.3：LRU、条目数上限、工作集不单调增长）。
//!
//! # 为什么自写而不是用 `lru` crate
//!
//! 需求只要「条目上限 + LRU 淘汰」，自写约 60 行，
//! 能保证 `cargo tree` 不增长（§1.3 已有 40+ crate）。代价是必须自己写单测，
//! 本文件末尾有 8 条。

use std::collections::HashMap;

use crate::snapshot::Artwork;

/// 封面缓存条目数上限。
///
/// 依据：48×360 Epx 的媒体条只会同时用到「当前曲目 + 可能的下一次切歌」的封面；
/// 每张 144 dpi 下 72×72 RGBA ≈ 20 KB，8 条 ≈ 160 KB，远在 AC-NF1.3 的 90 MB 之内。
/// 上限取 8 是因为要覆盖「连续切歌 50 次」（AC-1.3）时的抖动，同时不让缓存无限增长。
pub const MAX_ENTRIES: usize = 8;

/// 每个播放来源预留的封面条目数（S6 §6.5：多会话同时有封面时按会话分桶预留）。
///
/// 沿用单会话上限 8 条：每张 96×96 RGBA8 = 36 KiB，8 条 ≈ 288 KiB。
pub const MAX_ENTRIES_PER_SESSION: usize = MAX_ENTRIES;

/// 多会话封面缓存默认覆盖的来源数（8 个来源 × 8 条 = 64 条 ≈ 2.25 MiB）。
pub const DEFAULT_CACHED_SESSIONS: usize = 8;

/// 多会话封面缓存允许覆盖的最大来源数；超过时按该上限封顶，避免无界增长。
pub const MAX_CACHED_SESSIONS: usize = 64;

/// 曲目元数据身份（标题 + 艺术家 + 专辑）。
///
/// 只用于判断「是不是换歌了、这张图是不是上一首的残影」；**不再当作封面缓存的
/// key**（2026-12-24 起 [`ArtworkCache`] 按缩略图字节的内容指纹寻址）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ArtworkKey {
    pub title: String,
    pub artist: String,
    pub album: String,
}

impl ArtworkKey {
    pub fn new(title: &str, artist: &str, album: &str) -> Self {
        Self {
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
        }
    }

    /// 空 key 表示「没有曲目信息」，不该进缓存。
    pub fn is_empty(&self) -> bool {
        self.title.is_empty() && self.artist.is_empty() && self.album.is_empty()
    }
}

/// 规范化一个元数据字段：去首尾空白 + 小写（中文不受影响，英文忽略大小写）。
fn norm_field(s: &str) -> String {
    s.trim().to_lowercase()
}

/// 歌手/专辑这类「弱标识」字段是否像同一个值：任一为空、相等、或一方包含另一方。
///
/// 包含关系覆盖实测里常见的补全/改写：「周杰伦」→「周杰伦 / 费玉清」、
/// 「叶惠美」→「叶惠美 (2003 再版)」。但两个都非空且互不包含（如「叶惠美」
/// →「演唱会」）**不算**兼容 —— 那更可能是同名的另一版录音（换专辑=换图）。
fn field_compatible(a: &str, b: &str) -> bool {
    let (a, b) = (norm_field(a), norm_field(b));
    a.is_empty() || b.is_empty() || a == b || a.contains(&b) || b.contains(&a)
}

/// 把艺人串按常见多艺人分隔符拆成片段（"周杰伦 / 费玉清" → ["周杰伦", "费玉清"]）。
fn artist_tokens(s: &str) -> Vec<String> {
    s.split(['/', '&', ',', '，', '、', ';', '；', '+', '|'])
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

/// 标题是否只是对方的「去/加歌手尾巴」版本：`"晴天 - 周杰伦"` ⇄ `"晴天"`。
///
/// 只认两种形态：去掉分隔符包起来的艺人名尾巴（`-`、`–`、`—`、`|`、`/`、
/// 括号）之后等于另一方。**裸后缀不算**（`"Love"` → `"Love Story"` 是另一首歌），
/// 版本后缀也不算（`"晴天"` → `"晴天 (Live)"` 的尾巴是 `live`，不是艺人）。
fn title_refinement(prev: &str, next: &str, artist: &str) -> bool {
    let (longer, shorter) = if prev.starts_with(next) {
        (prev, next)
    } else if next.starts_with(prev) {
        (next, prev)
    } else {
        return false;
    };
    if shorter.is_empty() || longer == shorter {
        return false;
    }
    let rest = longer[shorter.len()..].trim();
    let rest = rest.trim_start_matches(['-', '–', '—', '|', '/', '(', '（', '[', '【', ' ', '\t']);
    let rest = rest.trim_end_matches([' ', '\t', ')', '）', ']', '】']);
    if rest.is_empty() {
        return false;
    }
    let artist = norm_field(artist);
    if artist.is_empty() {
        return false;
    }
    // 尾巴里的每个艺人片段都必须出现在 artist 字段里：
    // "周杰伦" ✓；"周杰伦 / 费玉清" 对 artist="周杰伦 / 费玉清" ✓；
    // 但 "周杰伦 - 伴奏" 拆出「伴奏」不在 artist 里 ⇒ ✗（那是另一版，不是精修）。
    let rest_tokens = artist_tokens(rest);
    let artists = artist_tokens(&artist);
    !rest_tokens.is_empty() && rest_tokens.iter().all(|t| artists.contains(t))
}

/// 同一个 key 是否只是「同一首曲目的元数据精修」（批次 6：封面错位 / 防抖）。
///
/// # 为什么需要它
///
/// 网易云等播放器上报 SMTC 元数据不是一步到位的：同一首歌常常先给
/// `"晴天 - 周杰伦"` 再改成干净歌名 `"晴天"`，或先没有专辑/歌手、稍后才补全。
/// 这些变化都会让 [`ArtworkKey`] 变（缓存 miss），但**缩略图字节根本没变**。
/// 旧判定只看 `last_key != key`，于是把它当成「换歌后的旧图残影」压
/// [`STALE_GRACE`]（300 ms），期间上层拿不到封面只能回退占位符 → 封面闪一下；
/// 之后 `ShowOnly` 又不更新 `last_key`，下次元数据再抖还要再闪一次。
///
/// 这里把「同曲目的小改名」与「真的换歌」分开：前者按非新 key 处理（立即采纳
/// 同一张图并更新簿记），后者仍走残影判定。判据刻意保守 —— 只有能看出是同一首
/// 歌时才返回 `true`：宁可多走一次残影窗口，也不能把下一首歌误认成精修
/// （那会把上一首的图缓存进新歌 key，封面永久串图）。
pub fn same_track_refinement(prev: &ArtworkKey, next: &ArtworkKey) -> bool {
    if prev == next || !field_compatible(&prev.album, &next.album) {
        return false;
    }
    let (pt, nt) = (norm_field(&prev.title), norm_field(&next.title));
    if pt.is_empty() || nt.is_empty() {
        // 标题只到了一半（空 ↔ 有）：歌手一致且非空才当同一首；两边标题都空则无从认定。
        return !(pt.is_empty() && nt.is_empty())
            && !norm_field(&prev.artist).is_empty()
            && norm_field(&prev.artist) == norm_field(&next.artist);
    }
    if pt == nt {
        // 标题没变：歌手补全/多艺人写法变化都算同一首。
        return field_compatible(&prev.artist, &next.artist);
    }
    // 标题被去/加了「 - 歌手」尾巴；艺人取非空的一边（常见于「标题带歌手、artist 字段为空」）。
    let artist = if !next.artist.trim().is_empty() {
        &next.artist
    } else {
        &prev.artist
    };
    field_compatible(&prev.artist, &next.artist) && title_refinement(&pt, &nt, artist)
}

/// 「这次读到的 key 相对上次采纳的 key 算不算新 key」——抽成纯函数便于单测。
///
/// 同曲目元数据精修（[`same_track_refinement`]）**不算**新 key：它不是换歌，
/// 不能走残影窗口；否则每抖动一次就闪一次占位符。
pub fn artwork_key_is_new(prev: Option<&ArtworkKey>, next: &ArtworkKey) -> bool {
    match prev {
        None => true,
        Some(p) => p != next && !same_track_refinement(p, next),
    }
}

/// 一次缩略图读取得出的结论。
///
/// # 为什么需要这个判定
///
/// 网易云（以及多数 Chromium 系播放器）更新 SMTC 元数据与缩略图**不是原子的**：
/// 标题先到，缩略图晚一个心跳。于是「元数据换了新 key → 去读缩略图」
/// 这个动作会在切歌后的一瞬间读到**上一首的图**，并把它写进新歌的缓存条目。
/// 一旦写进去就是永久的：`get(&key)` 之后永远命中，封面再也不会自愈。
///
/// 实测证据：切歌后界面显示的封面是上一首的，且此后不再变化。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbVerdict {
    /// 图片确属当前曲目，可以**缓存**并使用。
    Accept,
    /// key 刚换过、图片字节与上一次相同，且等待已超过 [`STALE_GRACE`]。
    ///
    /// 这一档存在的唯一原因是：万一两张图真的长得一模一样（同专辑、或播放器
    /// 复用同一张图），无限等下去会让封面永远空着。所以超时后**照常显示**，
    /// 但不把这张图**归属**为当前曲目（不更新 `last_*` 簿记）—— 内容寻址缓存仍只按
    /// 字节指纹复用，万一是残影，下一轮字节一变就自愈；若真是同一张图，界面也正确。
    ShowOnly,
    /// key 刚换过、图片字节与上一次相同，且还在 [`STALE_GRACE`] 内 ⇒ 残影，先不显示。
    Stale,
}

/// 判定一次缩略图读取该不该被采纳（纯函数）。
///
/// 输入是「这次读到的图」与「上一次采纳的图」之间的关系：
/// - `key_is_new`：这个 key 之前从没采纳过（换歌，或首次见到）。
/// - `fp_unchanged`：本次图片字节与上一次采纳的完全相同。
/// - `same_album`：本次与上次的**专辑名相同且非空**。
/// - `unchanged_for`：这次「字节没变」已经持续了多久。
///
/// # 为什么需要 `same_album`（这条判据来自现成实现的经验）
///
/// 同专辑的不同曲目**共用一张封面**，字节完全相同但 key 不同。若一刀切把
/// 「字节相同」判成残影，那些曲目会被永久判成残留，封面永远空着。
/// 而专辑名相同且非空时，「同一张图」是**预期内的正常情况**，可以直接采纳。
///
/// # 为什么还要 `unchanged_for` 兜底
///
/// 有的播放器（含网易云的部分曲目）不往 SMTC 报专辑名，`same_album` 恒为假，
/// 那时只能靠时间：残影只出现在切歌后一瞬（实测 30~200 ms 内换新图），
/// 而真封面会一直相同。所以「相同」持续超过 [`STALE_GRACE`] 也算真封面。
///
/// 见 <https://gitcode.com/gh_mirrors/no/now-playing-service> 的同名修复：
/// 「SMTC 上报标题/歌手与封面并非原子更新，切歌瞬间读到的可能是上一首的旧封面」。
pub fn thumb_verdict(
    key_is_new: bool,
    fp_unchanged: bool,
    same_album: bool,
    unchanged_for: std::time::Duration,
) -> ThumbVerdict {
    // 不是新 key ⇒ 同源的正常轮询，同一张图完全正常。
    if !key_is_new || !fp_unchanged {
        return ThumbVerdict::Accept;
    }
    // 同专辑共用封面 ⇒ 正常，直接采纳。
    if same_album {
        return ThumbVerdict::Accept;
    }
    // 字节相同、专辑不同：切歌后的一瞬是残影。
    // 超过 `STALE_GRACE` 仍未变，就当作「真是同一张图」显示出来，但**不入缓存**。
    if unchanged_for >= STALE_GRACE {
        ThumbVerdict::ShowOnly
    } else {
        ThumbVerdict::Stale
    }
}

/// 「字节没变」要持续多久就不再算残影。
///
/// # 为什么是 300 ms 而不是更久
///
/// 实测网易云换图比标题晚 **185 ms**（10:14:18.753 标题已换、指纹未换；
/// 10:14:18.938 指纹才换），但**不是每次都这么快**：09:49 那次标题换过之后，
/// 缩略图在 300 ms 窗口里始终没变，于是被「超时即采纳」的旧逻辑当成真封面
/// **写进了新歌的缓存**，此后 `get(&key)` 永远命中，封面永久停在上一首
/// —— 这正是用户报的现象。
///
/// 让这个 bug 永久化的不是窗口宽度，而是「按曲目 key 钉死缓存」这个动作。现在
/// 缓存按内容寻址，超时之后仍然只**显示**、不把图归属为当前曲目
/// （[`ThumbVerdict::ShowOnly`]）：字节一变立刻自愈。
/// 窗口本身取 300 ms，是因为超过它再显示占位符就肉眼看得出空白了。
pub const STALE_GRACE: std::time::Duration = std::time::Duration::from_millis(300);

// 2026-12-24 真机：网易云切歌瞬间先给「默认封面」（蓝底小云朵），真封面 ~200ms 后才到。
// 旧实现按曲目 key 缓存封面：默认图被当成真封面写进缓存后 `get(&key)` 永远命中、
// 再也不读缩略图 → 封面永久停在默认图上（重启才恢复）。
//
// 现在的做法（参考 AF Media Bar）：封面缓存按**缩略图字节的内容指纹**寻址，
// 并且每轮快照构建都重新读一次缩略图字节；字节变了就换图，没有「按曲目 key
// 命中即终点」这条路可走。见 [`ArtworkCache`] 与 `smtc.rs::resolve_artwork`。

/// 原始图片字节的指纹（FNV-1a 64，`0` 保留为「无图」哨兵）。
///
/// 用原始字节而不是解码后的像素：解码要 1~20 ms，而切歌瞬间要立刻判断
/// 「这张图是不是和上一张一模一样」——比字节是唯一便宜又够用的办法
/// （同一张图由同一编码器产出，字节必然一致）。
pub fn bytes_fingerprint(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01B3;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(PRIME);
    }
    // 保持非零：0 是「没有图」的哨兵，不能让一张真实图片映射到它。
    if h == 0 { 1 } else { h }
}

/// 定长 LRU 封面位图缓存：**按缩略图字节的内容指纹寻址**，不按曲目 key。
///
/// # 为什么是内容寻址（2026-12-24 真机，参考 AF Media Bar）
///
/// 旧实现用 [`ArtworkKey`]（标题+歌手+专辑）当缓存 key：一旦某个 key 下存进了一张
/// 错图（默认封面 / 上一首残影），`get(&key)` 之后永远命中、不再读缩略图，
/// 封面就永久错下去（用户看到的蓝底小云朵，重启才恢复）。
/// 封面是**内容**，不是曲目的不变量：同一条曲目的缩略图会被播放器换掉
/// （网易云先给默认图、随后才给真封面）。
///
/// AF Media Bar（`ArtworkLoader.GetThumbnail`）的缓存键就是 `SHA256(bytes)`：
/// 每次构建快照都重读 SMTC 缩略图字节，字节没变才复用解码结果。
/// 这里用 [`bytes_fingerprint`] 做同样的内容寻址：只有「同一份字节」才命中。
///
/// 用 HashMap + 单调递增的 tick 实现「最近最久未使用」——比双向链表简单，
/// 在 8 条目这个量级上性能差异可忽略（每次淘汰扫 8 个值）。
#[derive(Debug)]
pub struct ArtworkCache {
    map: HashMap<u64, Entry>,
    capacity: usize,
    /// 单调递增的访问序号。
    tick: u64,
    /// 命中/未命中计数（诊断用，AC-1.3 的证据）。
    hits: u64,
    misses: u64,
    evictions: u64,
}

#[derive(Debug)]
struct Entry {
    artwork: Artwork,
    last_used: u64,
}

impl Default for ArtworkCache {
    fn default() -> Self {
        Self::with_capacity(MAX_ENTRIES)
    }
}

impl ArtworkCache {
    /// 指定容量。
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: HashMap::with_capacity(capacity.max(1)),
            capacity: capacity.max(1),
            tick: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// 按「同时有封面的会话数」预留容量：每个会话 [`MAX_ENTRIES_PER_SESSION`] 条。
    ///
    /// 会话数夹在 `1..=MAX_CACHED_SESSIONS`；解码内存峰值仍由单次
    /// [`crate::artwork::MAX_ARTWORK_DECODE_DIM`] / [`crate::artwork::MAX_ARTWORK_DECODE_ALLOC`]
    /// 与串行解码保证，这里只限制解码后位图缓存的总条目数。
    pub fn for_sessions(sessions: usize) -> Self {
        let sessions = sessions.clamp(1, MAX_CACHED_SESSIONS);
        Self::with_capacity(sessions * MAX_ENTRIES_PER_SESSION)
    }

    /// 查缓存（`fp` = 缩略图字节的 [`bytes_fingerprint`]）；命中则更新 LRU 时间戳。
    pub fn get(&mut self, fp: u64) -> Option<Artwork> {
        self.tick += 1;
        let tick = self.tick;
        match self.map.get_mut(&fp) {
            Some(e) => {
                e.last_used = tick;
                self.hits += 1;
                Some(e.artwork.clone())
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    /// 只查不更新 LRU（单测用）。
    #[cfg(test)]
    pub fn peek(&self, fp: u64) -> Option<&Artwork> {
        self.map.get(&fp).map(|e| &e.artwork)
    }

    /// 插入一条。超出容量时淘汰最久未使用的。
    pub fn insert(&mut self, fp: u64, artwork: Artwork) {
        if fp == 0 {
            return; // 0 是「没有图」的哨兵，不入缓存
        }
        self.tick += 1;
        let tick = self.tick;
        self.map.insert(
            fp,
            Entry {
                artwork,
                last_used: tick,
            },
        );
        while self.map.len() > self.capacity {
            self.evict_one();
        }
    }

    fn evict_one(&mut self) {
        let victim = self.map.iter().min_by_key(|(_, e)| e.last_used).map(|(k, _)| *k);
        if let Some(k) = victim {
            self.map.remove(&k);
            self.evictions += 1;
        }
    }

    /// 当前条目数。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// 是否为空。
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// 容量上限。
    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 统计 `(hits, misses, evictions)`。
    #[cfg(test)]
    pub fn stats(&self) -> (u64, u64, u64) {
        (self.hits, self.misses, self.evictions)
    }

    /// 清空（单测用）。
    #[cfg(test)]
    pub fn clear(&mut self) {
        self.map.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn art(seed: u8) -> Artwork {
        Artwork {
            width: 1,
            height: 1,
            rgba: vec![seed, seed, seed, 255],
            accent: [seed, seed, seed],
        }
    }

    /// 封面缓存按字节内容指纹寻址：同一个数字就是同一份字节。
    fn fp(n: u64) -> u64 {
        n
    }

    #[test]
    fn default_capacity_matches_constant() {
        assert_eq!(ArtworkCache::default().capacity(), MAX_ENTRIES);
    }

    #[test]
    fn multi_session_capacity_is_bucketed_per_session_and_bounded() {
        assert_eq!(MAX_ENTRIES_PER_SESSION, 8);
        assert_eq!(
            ArtworkCache::for_sessions(DEFAULT_CACHED_SESSIONS).capacity(),
            MAX_ENTRIES_PER_SESSION * DEFAULT_CACHED_SESSIONS
        );
        assert_eq!(ArtworkCache::for_sessions(0).capacity(), MAX_ENTRIES_PER_SESSION);
        assert_eq!(
            ArtworkCache::for_sessions(usize::MAX).capacity(),
            MAX_ENTRIES_PER_SESSION * MAX_CACHED_SESSIONS
        );
        let mut cache = ArtworkCache::for_sessions(2);
        for seed in 1..=20u8 {
            cache.insert(fp(seed as u64), art(seed));
        }
        assert_eq!(cache.len(), 16, "两个会话最多保留 2×8 条位图");
    }

    #[test]
    fn insert_and_get_roundtrip() {
        let mut c = ArtworkCache::default();
        c.insert(fp(1), art(1));
        assert_eq!(c.get(fp(1)), Some(art(1)));
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn miss_returns_none() {
        let mut c = ArtworkCache::default();
        assert_eq!(c.get(fp(9)), None);
        assert_eq!(c.stats().1, 1);
    }

    /// 0 是「没有图」的哨兵：不能入缓存。
    #[test]
    fn zero_fingerprint_is_not_cached() {
        let mut c = ArtworkCache::default();
        c.insert(0, art(1));
        assert!(c.is_empty());
    }

    /// 内容寻址的核心：同一首歌换了封面（字节变了）⇒ 新指纹查不到旧图。
    ///
    /// 旧实现按曲目 key 缓存时，这里会是同一个 key —— 于是 `get` 永远命中、
    /// 永远拿到旧图（默认封面被钉死）。按内容寻址后旧指纹查不出新图，
    /// 新字节只能走解码并按新指纹入缓存，不存在「曲目 key 命中即终点」。
    #[test]
    fn changed_content_is_not_served_from_old_entry() {
        let mut c = ArtworkCache::default();
        c.insert(fp(0xAAAA), art(1));
        assert!(c.get(fp(0xBBBB)).is_none(), "换了内容的封面不能命中旧条目");
        assert_eq!(c.get(fp(0xAAAA)), Some(art(1)), "同一份字节仍然命中");
    }

    /// AC-1.3：条目数不超过上限。
    #[test]
    fn ac_1_3_never_exceeds_capacity() {
        let mut c = ArtworkCache::with_capacity(3);
        for i in 1..=10 {
            c.insert(fp(i), art(i as u8));
            assert!(c.len() <= c.capacity(), "插入第 {i} 条后超容量：{}", c.len());
        }
        assert_eq!(c.len(), 3);
        assert_eq!(c.stats().2, 7, "应淘汰 7 次");
    }

    /// AC-1.3：超出时按 LRU 淘汰 —— 最近访问过的必须留下。
    #[test]
    fn ac_1_3_evicts_least_recently_used() {
        let mut c = ArtworkCache::with_capacity(3);
        c.insert(fp(1), art(1));
        c.insert(fp(2), art(2));
        c.insert(fp(3), art(3));
        // 访问 1，把 2 变成最久未用
        assert!(c.get(fp(1)).is_some());
        // 插入 4，应淘汰 2
        c.insert(fp(4), art(4));
        assert!(c.peek(fp(1)).is_some(), "1 刚被访问过，必须留下");
        assert!(c.peek(fp(2)).is_none(), "2 最久未用，应被淘汰");
        assert!(c.peek(fp(3)).is_some());
        assert!(c.peek(fp(4)).is_some());
    }

    #[test]
    fn lru_order_follows_repeated_accesses() {
        let mut c = ArtworkCache::with_capacity(2);
        c.insert(fp(1), art(1));
        c.insert(fp(2), art(2));
        // 连续访问 2，1 变最久未用
        let _ = c.get(fp(2));
        let _ = c.get(fp(2));
        c.insert(fp(3), art(3));
        assert!(c.peek(fp(2)).is_some(), "2 频繁访问应留下");
        assert!(c.peek(fp(1)).is_none(), "1 应被淘汰");
    }

    #[test]
    fn hit_miss_counters() {
        let mut c = ArtworkCache::with_capacity(2);
        c.insert(fp(1), art(1));
        let _ = c.get(fp(1)); // hit
        let _ = c.get(fp(1)); // hit
        let _ = c.get(fp(9)); // miss
        assert_eq!(c.stats(), (2, 1, 0));
    }

    #[test]
    fn clear_empties_everything() {
        let mut c = ArtworkCache::default();
        c.insert(fp(1), art(1));
        c.clear();
        assert!(c.is_empty());
    }

    /// 容量 0 会被夹到 1（防止外部误配置导致永远空缓存）。
    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut c = ArtworkCache::with_capacity(0);
        assert_eq!(c.capacity(), 1);
        c.insert(fp(1), art(1));
        c.insert(fp(2), art(2));
        assert_eq!(c.len(), 1);
    }

    // ---- 缩略图残影判定（切歌后封面是上一首的根因）----

    /// **核心场景**：新 key + 字节相同 + 专辑不同 + 才刚发生 ⇒ 残影。
    ///
    /// 这就是「切歌后封面是上一首」的那一瞬间：网易云标题先更新、图晚一个心跳。
    /// 若这里返回 `Accept`，旧图会被写进新 key 的缓存条目，此后永久命中、永不自愈。
    #[test]
    fn identical_bytes_right_after_key_change_is_stale() {
        assert_eq!(thumb_verdict(true, true, false, Duration::ZERO), ThumbVerdict::Stale);
        assert_eq!(
            thumb_verdict(true, true, false, STALE_GRACE - Duration::from_millis(1)),
            ThumbVerdict::Stale
        );
    }

    /// **关键反例一**：同专辑的两个曲目共用一张封面（key 不同、字节相同、专辑相同）。
    ///
    /// 这种情况若被永久判成残留，封面就永远空着 —— 比显示错封面更糟。
    #[test]
    fn shared_album_art_is_accepted_immediately() {
        assert_eq!(
            thumb_verdict(true, true, true, Duration::ZERO),
            ThumbVerdict::Accept,
            "同专辑共用封面：必须立刻采纳，否则封面永远空着"
        );
    }

    /// **关键反例二**：播放器不报专辑名（`same_album` 恒假），只能靠时间兜底。
    ///
    /// 超时后**只显示、不入缓存**：万一是残影，下一轮字节一变就自愈；
    /// 若真是同一张图，界面看起来也完全正确。
    ///
    /// # 这条判据是被真机数据推翻两次之后才定下来的
    ///
    /// 第一版超时直接 `Accept`（连缓存一起写）。实测网易云不报专辑名
    /// （`album=` 恒空），于是每次切歌都会在 300 ms 后被判成真封面写进新 key，
    /// 而缩略图实际晚 185 ms ~ 超过 300 ms 才换 —— 一旦超过就永久错下去。
    /// 「写进缓存」是这个 bug 唯一会永久化的动作，所以只能禁止它。
    #[test]
    fn repeated_identical_bytes_are_shown_but_not_cached_after_window() {
        assert_eq!(
            thumb_verdict(true, true, false, STALE_GRACE),
            ThumbVerdict::ShowOnly,
            "等满窗口仍未变：显示，但绝不能说「这就是新歌的封面」"
        );
        assert_eq!(
            thumb_verdict(true, true, false, Duration::from_secs(5)),
            ThumbVerdict::ShowOnly
        );
        assert_eq!(
            thumb_verdict(true, true, false, STALE_GRACE - Duration::from_millis(1)),
            ThumbVerdict::Stale,
            "窗口内仍是残影：连显示都不该显示"
        );
    }

    /// key 没换（同一首歌反复轮询）⇒ 同一张图是正常的，必须接受。
    #[test]
    fn same_bytes_without_key_change_is_accepted() {
        assert_eq!(thumb_verdict(false, true, false, Duration::ZERO), ThumbVerdict::Accept);
    }

    /// 第一张图：没有「上一张」可比（`fp_unchanged == false`）⇒ 必须接受，
    /// 否则首屏永远没有封面。
    #[test]
    fn first_thumbnail_is_accepted() {
        assert_eq!(thumb_verdict(true, false, false, Duration::ZERO), ThumbVerdict::Accept);
        assert_eq!(thumb_verdict(false, false, false, Duration::ZERO), ThumbVerdict::Accept);
    }

    /// 真的换了图 ⇒ 接受。
    #[test]
    fn different_bytes_after_key_change_is_accepted() {
        assert_eq!(thumb_verdict(true, false, false, Duration::ZERO), ThumbVerdict::Accept);
    }

    /// 字节指纹：同一份字节必须同指纹，改任意一个字节必须变。
    #[test]
    fn bytes_fingerprint_is_sensitive_and_stable() {
        let a = b"\x89PNG\r\n\x1a\nfake-image-payload";
        assert_eq!(bytes_fingerprint(a), bytes_fingerprint(a));
        let mut b = a.to_vec();
        b[0] ^= 0xFF;
        assert_ne!(bytes_fingerprint(a), bytes_fingerprint(&b), "首字节变化必须检出");
        let mut c = a.to_vec();
        let n = c.len() - 1;
        c[n] ^= 0xFF;
        assert_ne!(bytes_fingerprint(a), bytes_fingerprint(&c), "末字节变化必须检出");
    }

    /// 指纹不能是 0（0 是「没有图」的哨兵，会把真实图片误判成「还没有过」）。
    #[test]
    fn bytes_fingerprint_is_never_zero() {
        for payload in [vec![], vec![0u8], vec![0u8; 64], vec![0xFFu8; 3]] {
            assert_ne!(bytes_fingerprint(&payload), 0, "{payload:?} 的指纹不能是 0");
        }
    }

    // ── 批次 6：同曲目元数据精修不算「新 key」，不能走残影窗口（否则封面闪一下） ──

    fn ak(title: &str, artist: &str, album: &str) -> ArtworkKey {
        ArtworkKey::new(title, artist, album)
    }

    /// 网易云典型抖动①：标题从「歌名 - 歌手」精修成干净歌名。
    /// 旧逻辑：key 变 → 缓存 miss → 字节没变 → 判残影 → `snap.artwork = None`
    /// → 上层 `sync_cover` 回退占位符 → 300ms 后再淡入真图 = 用户看到的「闪一下」。
    /// 新逻辑：识别为同曲目精修 ⇒ 不是新 key ⇒ 立即 Accept（同一张图，不闪）。
    #[test]
    fn title_cleanup_is_same_track_refinement() {
        let dirty = ak("晴天 - 周杰伦", "周杰伦", "叶惠美");
        let clean = ak("晴天", "周杰伦", "叶惠美");
        assert!(same_track_refinement(&dirty, &clean));
        // 反过来（先干净、后带尾巴）也算同一首。
        assert!(same_track_refinement(&clean, &dirty));
        assert!(
            !artwork_key_is_new(Some(&dirty), &clean),
            "精修不能算新 key（否则闪占位符）"
        );
        assert!(!artwork_key_is_new(Some(&clean), &dirty));
        // 精修后 key 确实不同（缓存要按新 key 再存一份），只是不走残影判定。
        assert_ne!(dirty, clean);
    }

    /// 抖动②：专辑从空补全（标题/歌手不变）。
    #[test]
    fn album_fill_in_is_same_track_refinement() {
        let no_album = ak("晴天", "周杰伦", "");
        let with_album = ak("晴天", "周杰伦", "叶惠美");
        assert!(same_track_refinement(&no_album, &with_album));
        assert!(same_track_refinement(&with_album, &no_album), "专辑被短暂清空也算抖动");
        assert!(!artwork_key_is_new(Some(&no_album), &with_album));
    }

    /// 抖动③：歌手后到 / 多艺人写法 / 专辑带版本后缀。
    #[test]
    fn artist_fill_in_and_album_suffix_are_refinements() {
        assert!(same_track_refinement(
            &ak("晴天", "", ""),
            &ak("晴天", "周杰伦", "叶惠美")
        ));
        assert!(same_track_refinement(
            &ak("千里之外", "周杰伦 / 费玉清", ""),
            &ak("千里之外", "周杰伦", "")
        ));
        assert!(same_track_refinement(
            &ak("晴天", "周杰伦", "叶惠美"),
            &ak("晴天", "周杰伦", "叶惠美 (2003 再版)")
        ));
        assert!(same_track_refinement(
            &ak("晴天", "周杰伦", "叶惠美"),
            &ak("晴天", "周杰伦", "")
        ));
    }

    /// 抖动④：标题只到了一半（空 ↔ 有）但歌手一致。没有歌手就无从认定同一首。
    #[test]
    fn half_metadata_with_same_artist_is_refinement() {
        let no_title = ak("", "周杰伦", "");
        let full = ak("晴天", "周杰伦", "");
        assert!(same_track_refinement(&full, &no_title));
        assert!(same_track_refinement(&no_title, &full));
        assert!(!same_track_refinement(
            &ak("", "周杰伦", "叶惠美"),
            &ak("", "周杰伦", "新专辑")
        ));
        assert!(!same_track_refinement(&ak("", "", ""), &ak("", "", "专辑")));
    }

    /// 真换歌必须仍判「新 key」并走残影判定。任何一条误判成精修，都可能把上一首的
    /// 图缓存进新歌 key（`Accept` 会写缓存）→ 封面永久串图；所以这些边界必须为 false。
    #[test]
    fn real_track_changes_are_still_new_keys() {
        let prev = ak("晴天", "周杰伦", "叶惠美");
        let cases = [
            ak("七里香", "周杰伦", "七里香"),      // 同歌手换歌
            ak("晴天", "别人", "叶惠美"),          // 同名不同歌手
            ak("晴天2", "周杰伦", "叶惠美"),       // 裸后缀不是「去歌手尾巴」
            ak("晴天 (Live)", "周杰伦", "叶惠美"), // 版本后缀不是艺人
            ak("晴天", "周杰伦", "演唱会"),        // 同名同歌手但换了另一张专辑（另一版录音）
            ak("Love", "Artist", ""),              // 前缀关系但不是艺人尾巴
            ak("Love Story", "Artist", ""),
            ak("晴天 - 周杰伦", "周杰伦", "演唱会"), // 标题精修但专辑也换了
            ak("晴天 - 周杰伦 - 伴奏", "周杰伦", "叶惠美"), // 尾巴不是艺人
        ];
        for next in cases {
            assert!(
                !same_track_refinement(&prev, &next),
                "不能把 {next:?} 误认成精修（否则旧图会被缓存进新 key 永久串图）"
            );
            assert!(
                artwork_key_is_new(Some(&prev), &next),
                "{next:?} 必须当新 key 走残影判定"
            );
        }
    }

    /// 首次见到（没有 last_key）永远是「新 key」——否则第一张图不走残影判定；
    /// 相同 key 的重复轮询永远不是新 key —— 同一张图的正常刷新。
    #[test]
    fn artwork_key_is_new_handles_first_and_same_key() {
        let k = ak("晴天", "周杰伦", "叶惠美");
        assert!(artwork_key_is_new(None, &k));
        assert!(!artwork_key_is_new(Some(&k), &k));
    }

    /// 精修 → 立即 Accept 的端到端状态机校验：用 thumb_verdict 复算旧/新两条路径。
    #[test]
    fn refinement_verdict_accepts_immediately_instead_of_stale_placeholder() {
        let shown = ak("晴天 - 周杰伦", "周杰伦", "叶惠美");
        let refined = ak("晴天", "周杰伦", "叶惠美");
        let unchanged = Duration::from_millis(16); // 元数据在同一心跳内精修，远小于 STALE_GRACE
        let key_is_new = artwork_key_is_new(Some(&shown), &refined);
        let verdict = thumb_verdict(key_is_new, true, false, unchanged);
        assert_eq!(verdict, ThumbVerdict::Accept);
        // 对照：旧判定（只比 key）会判 Stale → 上层拿到 None → 占位符闪一下。
        let old_verdict = thumb_verdict(true, true, false, unchanged);
        assert_eq!(old_verdict, ThumbVerdict::Stale);
    }

    // ── 2026-12-24 真机：切歌瞬间收到「默认封面（蓝底小云朵）」→ 被 Accept 写缓存 → 永久错 ──
    //
    // 修法参考 AF Media Bar（`ArtworkLoader.GetThumbnail` + `MediaSnapshotBuilder`）：
    // 封面缓存按缩略图字节的内容指纹寻址，每轮构建快照都重读缩略图；
    // 不再存在「按曲目 key 命中就永远用缓存」的路径。

    /// 接线锁：`smtc.rs` 不能按曲目 key 查封面缓存（旧 `state.cache.get(&key)` 会让
    /// 默认封面写进缓存后永久钉死）；封面位图只能按字节内容指纹（fp）查。
    #[test]
    fn smtc_never_serves_artwork_from_track_key_cache() {
        let src = include_str!("smtc.rs");
        assert!(
            !src.contains("state.cache.get(&key)"),
            "封面缓存又按曲目 key 命中了：默认封面写进缓存后会被永久钉死"
        );
        assert!(
            src.contains("self.cache.get(fp)"),
            "封面位图缓存没有按字节内容指纹（fp）寻址"
        );
        assert!(
            !src.contains("refine_due("),
            "refine_due 只是「缓存命中后复检」的补丁；现在应当每轮直接读缩略图"
        );
    }

    /// 接线锁：路线 C 后子进程只在主进程**按需**请求 Artwork 时读缩略图字节；
    /// 主进程仍必须按内容指纹（而不是曲目 key）解析封面，不能回到每 50ms 无条件读图。
    #[test]
    fn smtc_re_reads_thumbnail_on_every_snapshot() {
        let src = include_str!("smtc.rs");
        let resolve = src
            .split("fn resolve_artwork")
            .nth(1)
            .expect("smtc.rs 应有 resolve_artwork");
        assert!(
            resolve.contains("let fp = crate::cache::bytes_fingerprint(bytes);"),
            "resolve_artwork 必须用字节指纹判断封面内容是否变了"
        );
        let client = include_str!("smtc_client.rs");
        assert!(
            client.contains("session.artwork_available && !key.is_empty() && (target_changed || retry_due)"),
            "smtc_client 必须按 generation / 残影重试间隔按需请求封面"
        );
        assert!(
            client.contains("WorkerRequest::Artwork {"),
            "smtc_client 必须经管道请求 Artwork"
        );
        assert!(
            client.contains("self.tracker") && client.contains(".resolve_artwork("),
            "主进程必须用 ArtworkTracker 解析按需取回的封面字节"
        );
        assert!(
            !client.contains("props.Thumbnail()"),
            "主进程不得再直接调用 WinRT props.Thumbnail()"
        );
    }

    /// 接线锁（批次 6）：判定「新 key」必须走带同曲目精修判定的 `artwork_key_is_new`。
    #[test]
    fn smtc_uses_refinement_aware_key_is_new_in_resolve_artwork() {
        let src = include_str!("smtc.rs");
        assert!(
            src.contains("let key_is_new = crate::cache::artwork_key_is_new(self.last_key.as_ref(), key);"),
            "smtc.rs 未接入 artwork_key_is_new（同曲目元数据精修会被判成残影 → 占位符闪一下）"
        );
    }
}
