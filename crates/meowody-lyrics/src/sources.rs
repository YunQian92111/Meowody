// SPDX-License-Identifier: GPL-3.0-only
//! 歌词检索：网易云 + QQ（需求 §FR-5）。
//!
//! **本模块是整个 crate、也是整个项目里唯一使用 `reqwest` 的地方**（AC-NF7.6）。
//!
//! # 实测过的接口
//!
//! | 源 | 端点 | 关键事实 |
//! |---|---|---|
//! | 网易云 | `GET https://music.163.com/api/song/lyric?id=&lv=1&kv=1&tv=-1` | 返回 `lrc.lyric` / `tlyric.lyric`；**无 `romalrc`** |
//! | 网易云 | `GET https://music.163.com/api/search/get?s=&type=1&limit=N` | `result.songs[]` 含 `id`/`name`/`artists[]` |
//! | QQ | `POST https://u.y.qq.com/cgi-bin/musicu.fcg`（`GetPlayLyricInfo`） | `lyric`/`trans`/`roma` 都是 **base64 的 LRC**；`qrc` 实测为空，非空时按 QRC/KRC 解密（批次 6，合成样本验证） |
//! | 网易云 / QQ | 主歌词字段 | 普通 LRC / YRC 之外，还自动识别加密 QRC、KRC 载荷（见 [`crate::encrypted`]）；解不出时回退，**绝不把密文当 LRC 显示** |
//! | QQ | 同上（`DoSearchForQQMusicDesktop`） | **必须带 `comm.format = "json"`**，否则 `code:2001` 空列表 |
//!
//! # 静默降级（AC-5.7）
//!
//! 超时 3 秒；失败只记 `debug`（不是 `warn`，不刷红字）；没有歌词 = 功能降级，不是缺陷。
//! 需求 §FR-5 已明确「均为网页端非官方接口，无 SLA」。

use std::time::Duration;

#[cfg(test)]
use meowody_core::SHORT_EDGE_EPX;
use serde::Deserialize;

use crate::line_filter::{LineDecision, LineFilterOptions, LineFilterReport, apply_line_filters};
use crate::lrc::{Lyrics, parse_raw, parse_with_options, parse_yrc_with_options};
use crate::r#match::{best_candidate, has_version_marker};

/// 歌词来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LyricSource {
    /// 网易云音乐。
    #[default]
    Netease,
    /// QQ 音乐。
    Qq,
    /// 酷狗音乐（歌词升级 L2；默认关闭，可在设置手动开启）。
    Kugou,
    /// 汽水音乐（歌词升级 L2；默认关闭，可在设置手动开启）。
    Soda,
}

impl LyricSource {
    /// 从 AUMID 判断来源（AC-5.2：只对这两个源检索）。
    ///
    /// AUMID 形如 `cloudmusic.exe`、`QQMusic.exe`、`com.tencent.qqmusic`。
    /// 匹配用子串，因为各版本写法不统一。
    pub fn from_aumid(aumid: &str) -> Option<Self> {
        let a = aumid.to_ascii_lowercase();
        // 网易云：cloudmusic / netease / 163music
        if a.contains("cloudmusic") || a.contains("netease") || a.contains("163music") || a.contains("music.163") {
            return Some(Self::Netease);
        }
        // QQ 音乐：qqmusic / qq_music
        if a.contains("qqmusic") || a.contains("qq_music") || a.contains("tencent.qqmusic") {
            return Some(Self::Qq);
        }
        // 酷狗音乐：kugou / kgmusic
        if a.contains("kugou") || a.contains("kgmusic") {
            return Some(Self::Kugou);
        }
        // 汽水音乐：sodamusic / qishui
        if a.contains("sodamusic") || a.contains("qishui") || a.contains("soda.music") {
            return Some(Self::Soda);
        }
        None
    }

    /// 显示名。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Netease => "网易云音乐",
            Self::Qq => "QQ 音乐",
            Self::Kugou => "酷狗音乐",
            Self::Soda => "汽水音乐",
        }
    }

    /// 配置里的稳定来源 ID（与 `meowody_core::config::LYRICS_SOURCE_*` 一致）。
    pub fn config_id(self) -> &'static str {
        match self {
            Self::Netease => "netease",
            Self::Qq => "qq",
            Self::Kugou => "kugou",
            Self::Soda => "soda",
        }
    }

    /// 从配置 ID 解析来源。
    pub fn from_config_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "netease" | "163" | "cloudmusic" => Some(Self::Netease),
            "qq" | "qqmusic" => Some(Self::Qq),
            "kugou" | "kg" => Some(Self::Kugou),
            "soda" | "sodamusic" | "qishui" => Some(Self::Soda),
            _ => None,
        }
    }

    /// 全部注册的在线来源（固定顺序；默认只启用其中网易云 + QQ）。
    pub const ALL: [LyricSource; 4] = [Self::Netease, Self::Qq, Self::Kugou, Self::Soda];

    /// 是否属于「默认开启」的来源集合（网易云 + QQ）。
    pub fn default_enabled(self) -> bool {
        matches!(self, Self::Netease | Self::Qq)
    }

    /// 这个 AUMID 对应的应用**该不该去查歌词**（v0.4 §3.8.6，用户要求）。
    ///
    /// # 用户裁决
    ///
    /// 「按应用类型重写（音乐类查、视频类不查）」——
    /// 抖音 / B站是**视频**客户端，它们播放的内容大多数没有歌词，
    /// 而且它们的 SMTC 元数据里标题常常是「视频标题」而不是歌曲名，
    /// 拿它去检索只会打到一堆无关的歌。所以视频类**一律不查**。
    ///
    /// # 三档
    ///
    /// - **音乐类**（网易云 / QQ / Apple Music / 酷狗）⇒ 查
    /// - **视频类**（抖音 / B站）⇒ 不查
    /// - **其它**（浏览器 / 未知 / 空串）⇒ 不查
    ///
    /// 第三档「其它不查」是保守选择：浏览器里播放的音乐拿不到可靠的
    /// 曲目身份（标题是网页标题），查了也是浪费请求。
    ///
    /// # 为什么返回枚举而不是 `bool`
    ///
    /// 调用方（`skip_reason`）要给出**为什么**不查，日志里能区分
    /// 「视频应用」与「未知应用」—— 前者是设计，后者可能是识别漏了。
    pub fn lookup_policy(aumid: &str) -> AppKind {
        let a = aumid.to_ascii_lowercase();
        // 视频类：先判，否则「bilibili」这类名字里的 music 子串会误入音乐类
        if a.contains("douyin") || a.contains("aweme") || a.contains("bilibili") || a.contains("bili") {
            return AppKind::Video;
        }
        // 音乐类
        if a.contains("cloudmusic")
            || a.contains("netease")
            || a.contains("163music")
            || a.contains("music.163")
            || a.contains("qqmusic")
            || a.contains("qq_music")
            || a.contains("tencent.qqmusic")
            || a.contains("applemusic")
            || a.contains("apple.music")
            || a.contains("itunes")
            || a.contains("kugou")
            || a.contains("kgmusic")
            || a.contains("kuwo")
            || a.contains("sodamusic")
            || a.contains("qishui")
            || a.contains("soda.music")
        {
            return AppKind::Music;
        }
        AppKind::Unknown
    }
}

/// 当前播放应用的类型（见 [`LyricSource::lookup_policy`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppKind {
    /// 音乐类：查歌词。
    Music,
    /// 视频类（抖音 / B站）：不查。
    Video,
    /// 其它 / 未知：不查。
    Unknown,
}

impl AppKind {
    /// 该不该去查歌词。
    pub const fn should_lookup(self) -> bool {
        matches!(self, Self::Music)
    }
}

/// 从 AUMID 判断来源（对外 API）。
pub fn source_for_aumid(aumid: &str) -> Option<LyricSource> {
    LyricSource::from_aumid(aumid)
}

/// 检索请求。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LyricsQuery {
    /// 标题。
    pub title: String,
    /// 艺术家。
    pub artist: String,
    /// 网易云曲目 ID（**有就绝不用标题模糊匹配**）。
    ///
    /// # 为什么这个字段是关键
    ///
    /// 按标题 + 艺术家检索必须在候选里打分挑选（`MATCH_THRESHOLD = 0.72`），
    /// 同名不同版本（原版 / Live / 翻唱 / 伴奏）会挑错，而用户看到的现象是
    /// 「歌词对不上」—— 实测就踩过：网易云的标题里带 `(正版授权)` 这类后缀，
    /// 归一化后仍可能与候选不完全一致。
    ///
    /// 网易云自己写在 `cloudmusic.elog` 里的 `songId` 是**它内部的主键**，
    /// 拿它直接请求歌词接口可以完全跳过匹配（`code=200` 直接返 LRC）。
    /// 因此只要能从日志里拿到它，就用它。
    pub netease_song_id: Option<String>,
    /// 专辑名（在线候选打分 0.1 权重；空 = 未知）。
    pub album: String,
    /// 曲目总时长（毫秒；`None` 或 0 = 未知）。
    pub duration_ms: Option<u64>,
    /// 播放来源 AUMID（用于播放源亲和与酷狗/汽水候选提升）。
    pub playback_source: String,
    /// 通用来源强主键（非网易云来源的曲目 ID，保留扩展）。
    pub source_track_id: Option<String>,
}

/// 检索结果。
#[derive(Debug, Clone, Default)]
pub struct FetchResult {
    /// 原文。
    pub lyrics: Lyrics,
    /// 译文（按行对齐；与 `lyrics.lines` 等长）。
    pub translations: Vec<Option<String>>,
    /// 音译（同）。
    pub romanizations: Vec<Option<String>>,
    /// 命中的曲目标题。
    pub matched_title: String,
    /// 命中的网易云歌曲 ID（仅网易云命中时有值）。
    ///
    /// 搜索路径用它补查曲目总时长：标题+歌手搜索没有请求级 `songId` 可用，
    /// 只能拿候选自己的 id 调 [`fetch_duration_ms`]。
    pub netease_song_id: Option<String>,
    /// 匹配得分。
    pub score: f32,
    /// 逐行过滤判定（诊断页显示「被过滤 / 被保留」）。
    pub line_decisions: Vec<LineDecision>,
    /// 内容五态分类（歌词升级 L1/L4）。
    pub content: crate::af_lyrics::Content,
    /// 是否含逐字时间轴。
    pub has_word_timing: bool,
    /// 主歌词格式（诊断用）。
    pub format: Option<crate::af_lyrics::Format>,
    /// 命中的来源（多源仲裁后由上层填写）。
    pub source: Option<LyricSource>,
}

/// 检索错误。
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// 网络/HTTP 失败。
    #[error("网络请求失败：{0}")]
    Http(String),
    /// 响应不是预期结构。
    #[error("响应格式异常：{0}")]
    Shape(String),
    /// 没有找到足够可信的匹配（**不是错误**，调用方按「无歌词」处理）。
    #[error("没有匹配的歌词")]
    NoMatch,
    /// **确认**这首曲目没有歌词（纯音乐 / 歌词未收录 / 只有制作人员行）。
    ///
    /// # 为什么要与 [`SourceError::NoMatch`] 分开
    ///
    /// 调用方对两者的处理必须不同：
    /// - `NoMatch` 可能是网络抖动、源站限流、匹配失败 —— **值得过一会儿重试**。
    ///   实测 `1945303945`（你的答案）在同一个端点上时好时坏，重试确实能救回来。
    /// - `NoLyrics` 是源站明确表态「这首就是没有」—— **重试一万次也一样**。
    ///
    /// 混在一起时会出现**重试风暴**：主线程看到「没歌词」就按 10 秒间隔重试，
    /// 实测 `1945303945` 连试 13 次、每次打 2~3 个 HTTP 请求，跨越 2 分多钟，纯属白烧。
    #[error("曲目没有歌词")]
    NoLyrics,
    /// 该来源被禁用（离线模式 / 设置里关掉）。
    #[error("来源已禁用")]
    Disabled,
}

/// 超时（需求 §FR-5：超时 3 秒）。
pub const TIMEOUT: Duration = Duration::from_secs(3);

/// 网易云的请求头：不带 Referer 会被判无权限。
const NETEASE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";
/// QQ 音乐与网易云共用同一条桌面浏览器 UA（避免两份字面量漂移）。
const QQ_UA: &str = NETEASE_UA;

/// 安装 rustls 的 crypto provider（进程内只装一次）。
///
/// # 为什么需要它
///
/// 我们用 `reqwest` 的 **`rustls-no-provider`** feature：它不把 TLS 后端写死，
/// 因此体积小（不带 aws-lc-rs 那个几 MB 的 C 实现），但**必须**在第一次
/// 建 `Client` 之前显式安装 provider，否则 `reqwest` 会 panic
/// （`No rustls crypto provider is configured`）。
///
/// 这里选 **ring**：纯 Rust、体积小、已在依赖树里。
/// 重复调用是安全的（`install_default` 第二次返回 `Err`，我们忽略）。
fn install_crypto_provider() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // 装不上（例如别的库先装了）不影响 —— `Client::builder` 会自己报错。
        //
        // `ring::default_provider()` 被标了 deprecated（提示「不支持后量子算法」），
        // 但它是**体积最小**的可用 provider（aws-lc-rs 会多 3–5 MB，直接撞 AC-NF1.4）。
        // 对「抓一段歌词文本」这个用途，后量子算法没有意义，因此显式接受这条告警。
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// 进程内共享的 `reqwest` 客户端。
///
/// # 为什么不能让 `Client` 随每次请求创建/销毁
///
/// `reqwest::Client` 内部持有 `tokio::time::Sleep`，它绑在**创建它的那个 runtime** 上。
/// 如果 client 在 runtime 关闭之后才 drop，`tokio` 会 panic：
/// `A Tokio 1.x context was found, but it is being shutdown.`
///
/// 本批实测撞到过两次（先撞到「没有 crypto provider」，再撞到这条）。
/// 修法是让 client **与进程同寿**（`OnceLock` 常驻），这样它的 drop 发生在进程退出时，
/// 那时 runtime 还活着（`fallback_runtime` 也是 `'static`）。
///
/// 顺带的好处：连接池可以复用（每个源只有 2 个域名），省掉重复的 TLS 握手。
fn client() -> Result<&'static reqwest::Client, SourceError> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> = std::sync::OnceLock::new();
    install_crypto_provider();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(TIMEOUT)
                .connect_timeout(TIMEOUT)
                .user_agent(NETEASE_UA)
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| SourceError::Http(e.clone()))
}

/// 按来源检索歌词。
///
/// **同步函数**：调用方必须把它放到 tokio runtime / 后台线程上跑
/// （AC-5.8：检索期间 UI 不阻塞）。`worker` 模块负责这件事。
pub fn fetch_lyrics(source: LyricSource, query: &LyricsQuery) -> Result<FetchResult, SourceError> {
    fetch_lyrics_with_options(source, query, &LineFilterOptions::default())
}

/// 按来源检索歌词，并使用给定的行过滤选项。
///
/// 主程序走这个入口：署名/占位开关与当前歌手名都在
/// [`LineFilterOptions`] 里，由工作线程从配置与曲目元数据构造。
pub fn fetch_lyrics_with_options(
    source: LyricSource,
    query: &LyricsQuery,
    options: &LineFilterOptions,
) -> Result<FetchResult, SourceError> {
    let q = query.clone();
    let options = options.clone();
    block(async move {
        match source {
            LyricSource::Netease => fetch_netease(&q, &options).await,
            LyricSource::Qq => fetch_qq(&q, &options).await,
            // 酷狗 / 汽水只走歌词升级 v2 多源管线（`crate::online`），旧单源入口不支持。
            LyricSource::Kugou | LyricSource::Soda => Err(SourceError::Disabled),
        }
    })
}

/// 歌词升级 v2 管线使用的网易云三级端点链入口（保留「确认无歌词」定性）。
///
/// 与旧单源路径共用同一实现，只是把可见性放到 crate 内供 [`crate::pipeline`] 调用。
pub(crate) async fn fetch_netease_pipeline(
    query: &LyricsQuery,
    options: &LineFilterOptions,
) -> Result<FetchResult, SourceError> {
    fetch_netease(query, options).await
}

// ---------------------------------------------------------------------------
// 网易云
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct NeSearch {
    result: Option<NeSearchResult>,
}

#[derive(Deserialize)]
struct NeSearchResult {
    songs: Option<Vec<NeSong>>,
}

#[derive(Deserialize)]
struct NeSong {
    id: i64,
    name: String,
    #[serde(default)]
    artists: Vec<NeArtist>,
}

#[derive(Deserialize)]
struct NeArtist {
    name: String,
}

#[derive(Deserialize, Default)]
struct NeLyricResp {
    #[serde(default)]
    code: i64,
    lrc: Option<NeLyricField>,
    tlyric: Option<NeLyricField>,
    /// 逐字歌词（YRC 格式）。**只有请求里带 `yv=-1` 时才会有内容**，
    /// 不带的话这个字段要么缺席、要么是空串 —— 见 [`NETEASE_LYRIC_V1`]。
    #[serde(default)]
    yrc: Option<NeLyricField>,
    /// 伴随音译（行级 LRC）。`rv=-1` 时返回（如日文歌 `Lemon`）。
    #[serde(default)]
    romalrc: Option<NeLyricField>,
    /// 伴随译文（逐字级 YRC 时间轴），优先于 `tlyric`。
    #[serde(default)]
    ytlrc: Option<NeLyricField>,
    /// 伴随音译（逐字级 YRC 时间轴），优先于 `romalrc`。
    #[serde(default)]
    yromalrc: Option<NeLyricField>,
}

#[derive(Deserialize)]
struct NeLyricField {
    #[serde(default)]
    lyric: String,
}

/// `/api/song/media` 的响应（**第三个端点**，结构与前两个不同）。
///
/// # 为什么还要一个端点
///
/// 实测 `id=1945303945`（你的答案）在老端点上**恒为空**、在 v1 上有 36 行，
/// 而 `/api/song/media` 上有 **40 行**；`id=1351520305` 老端点空、v1 43 行、
/// media 41 行。三个端点各有各的空洞，不是单调包含关系。
///
/// 更重要的是它带 **`nolyric` / `uncollected`** 两个明确表态字段
/// （社区通用判据，见 NeteaseCloudMusicApi / osdlyrics）：
/// - `nolyric: true` —— 纯音乐，源站说「这首没有歌词」；
/// - `uncollected` —— 歌词未收录。
///
/// 这是唯一能把「**确认**没有歌词」与「这次没取到」分开的依据。有了它，
/// 主线程才知道该不该重试（见 [`SourceError::NoLyrics`] 的注释）。
///
/// 实测 16 首纯音乐 / 伴奏里 13 首带 `nolyric`，另外 3 首（`139774`/`509720124`/
/// `2704217902`）不带 —— 所以这个判据**不能单凭它自己**下结论，
/// 只能当「可以定性」的加速信号；拿不到时继续按内容判。
#[derive(Deserialize)]
struct NeMediaResp {
    code: i64,
    #[serde(default)]
    lyric: String,
    #[serde(default)]
    nolyric: bool,
    #[serde(default)]
    uncollected: bool,
}

/// **临时占位行**（AF 的 `Transient`，§3.8.4 第 ② 条）。
///
/// # 这三条为什么必须单独处理
///
/// 它们是**临时状态**：源站还没准备好歌词时给你一句「歌词加载中」。
/// 若把它当成「这首歌没有歌词」（`SourceError::NoLyrics`），主线程会**永久**
/// 不再重试 —— 用户看到的现象是「明明客户端里有词，媒体条上一直没有」。
///
/// # 只认这三条，不做模糊匹配
///
/// AF 的表里就这三条（繁体一条）。模糊匹配（比如「含『加载』就当占位」）会误伤
/// 真歌词（有歌就叫《加载中》）。宁可漏判，不能误杀。
const TRANSIENT_MARKERS: &[&str] = &["歌词加载中", "歌詞載入中", "歌词制作中"];

/// AF 的 `MaximumContainedMarkerLength = 24`。
///
/// 整行**含**标记词但长度超过这个值，就不当占位 —— 因为那更可能是
/// 「一句真歌词里恰好出现这些字」。只有短行才可能是纯占位提示。
const MAX_CONTAINED_MARKER_LEN: usize = 24;

/// 这段载荷是不是**临时占位**。
///
/// 判据：任一行（trim 后）含 [`TRANSIENT_MARKERS`] 之一，且该行不超过
/// [`MAX_CONTAINED_MARKER_LEN`] 个字符。
fn has_transient_marker(raw: &str) -> bool {
    raw.lines().any(|line| {
        let t = line.trim();
        // 去掉 `[00:00.00]` 这类时间戳再判 —— 否则长度总是被它撑大。
        let body = t.rsplit_once(']').map(|(_, b)| b.trim()).unwrap_or(t);
        if body.chars().count() > MAX_CONTAINED_MARKER_LEN {
            return false;
        }
        TRANSIENT_MARKERS.iter().any(|m| body.contains(m))
    })
}

impl NeMediaResp {
    /// 源站是否**明确**说这首没有歌词。
    fn says_no_lyrics(&self) -> bool {
        self.code == 200 && (self.nolyric || self.uncollected)
    }
}

/// 按 songId 取曲目总时长（毫秒）。
///
/// # 为什么需要它
///
/// 网易云不往 SMTC 注册时间线，`EndTime` 恒 0 ⇒ `has_duration()` 为 false ⇒
/// 进度条只能退化成「已播时长条」（5 分钟固定窗口，看不出还剩多久）。
///
/// 而网易云的公开曲目接口 `GET /api/song/detail?ids=[<id>]` 直接返回
/// `duration`（毫秒）。实测 `ids=[1351520305]` → `code=200`，
/// `duration=236662`。有了它，进度条就是**真正的完整进度条**。
///
/// 失败（下架 / 限流 / 断网）一律返回 `None`，上层继续用降级态——
/// 这条路径只负责「锦上添花」，绝不能因为它取不到就让界面出问题。
pub fn fetch_duration_ms(song_id: &str) -> Option<u64> {
    if song_id.trim().is_empty() {
        return None;
    }
    let id = song_id.trim().to_owned();
    // `id` 直接拼进 URL 的 `ids=[...]`：只接受纯数字 songId，
    // 从源头杜绝特殊字符破坏查询串（无需额外引入百分号编码依赖）。
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    block_option(async move {
        let c = client().ok()?;
        let url = format!("https://music.163.com/api/song/detail?ids=[{id}]");
        let body = c
            .get(&url)
            .header("Referer", "https://music.163.com/")
            .send()
            .await
            .ok()?
            .text()
            .await
            .ok()?;
        let resp: NeDetailResp = serde_json::from_str(&body).ok()?;
        if resp.code != 200 {
            return None;
        }
        resp.songs?.first().map(|s| s.duration).filter(|d| *d > 0)
    })
}

#[derive(Deserialize)]
struct NeDetailResp {
    code: i64,
    songs: Option<Vec<NeDetailSong>>,
}

#[derive(Deserialize)]
struct NeDetailSong {
    #[serde(default)]
    duration: u64,
}

/// 这份 LRC 文本里**有没有一句能上屏的歌词**？
///
/// # 为什么「非空白」不够（真机缺陷）
///
/// 实测 `id=3433796240`（不再看天上太阳透过云彩的光 / 柚子）：
/// - v1 端点回 `code=200`，`lrc` 有 508 字节，但全是 3 行 JSON 制作人员
///   （`{"c":[{"tx":"作词: "},...]}`），**零个 `[mm:ss]` 时间标签**；
/// - 老端点回 3 行纯文本 `作词 : 柚子` / `作曲 : 柚子` / `编曲 : 柚子`，
///   同样零个时间标签。
///
/// 而 `parse()` 对没有时间戳的行是**丢弃**的（见 `lrc.rs` 的 `flush`：
/// `if stamps.is_empty() { text.clear(); }`），于是 `Lyrics::lines` 为空、
/// `is_empty()` 为真。可上游只判了 `main.trim().is_empty()`（原始文本非空白），
/// 于是这次「拿到制作人员」被当成了**检索成功但歌词为空**。
///
/// 后果不是「少显示几行」，而是**重试风暴**：主线程看到
/// `!lyrics_bundle.has_lyrics()` 就认定「上一次失败了，按 [`LYRICS_RETRY`]
/// 再试一次」，每 10 秒白打一到两个网络请求，直到这首播完。实测
/// `1945303945`（你的答案）连续重试 13 次、跨越 2 分多钟。
///
/// 判据写成「解析之后有没有带时间戳的行」，而不是「文本里有没有 `[`」：
/// `[ti:]` / `[offset:]` 这类属性行也不是歌词，交给解析器判最准。
///
/// 抽成纯函数是为了能证伪：把 `has_playable_lines` 改成恒 `true`，
/// `credit_only_payload_is_not_playable` 立刻红。
#[cfg(test)]
fn has_playable_lines(raw: &str) -> bool {
    has_playable_lines_with(raw, &LineFilterOptions::default())
}

/// 同上，但使用指定的过滤选项。
///
/// 过滤后如果只剩署名行（50% 保护会让它整首保留），仍然不算可播放；
/// 纯音乐提示行是合法可显示内容（用户裁决），不算「只有署名」。
fn has_playable_lines_with(raw: &str, options: &LineFilterOptions) -> bool {
    // 临时占位不算「有歌词」：`[00:00.00]歌词加载中` 能被 `parse` 解出一行，
    // 若不拦住，界面会把「歌词加载中」当成真歌词显示出来。
    //
    // 这条与 media 端点那边的 `has_transient_marker` 是**同一个判据的两端**：
    // 那边管「不能定性为无歌词」，这边管「不能当成有歌词」。
    // 两头都堵住，占位载荷就只会落到「继续重试」这一个出口。
    if has_transient_marker(raw) {
        return false;
    }
    let (lyrics, _) = parse_with_options(raw, options);
    !lyrics.is_empty() && !lyrics.is_credit_only()
}

/// 请求一次歌词端点，把 JSON 解成 [`NeLyricResp`]。
///
/// v1 与老端点的响应结构**同名同形**（都是 `code`/`lrc.lyric`/`tlyric.lyric`），
/// 所以一条路径两用；只有 URL 不同。
async fn fetch_lyric_raw(c: &reqwest::Client, template: &str, id: &str) -> Result<NeLyricResp, SourceError> {
    let url = template.replace("{id}", id);
    let body = c
        .get(&url)
        .header("Referer", "https://music.163.com/")
        .send()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?
        .text()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?;
    serde_json::from_str(&body).map_err(|e| SourceError::Shape(e.to_string()))
}

/// 网易云歌词的两个端点。
///
/// # 为什么必须两个都试（这是实测出来的，不是保险起见）
///
/// 老端点 `/api/song/lyric?id=&lv=1&kv=1&tv=-1` 对**一部分歌返回空歌词**，
/// 而 `/api/song/lyric/v1?id=&lv=-1` 对同一首歌有完整歌词：
///
/// | songId | 曲目 | 老端点行数 | v1 行数 |
/// |---|---|---|---|
/// | `1945303945` | 你的答案 | **0** | 36 |
/// | `2118471364` | 爱是雪地写诗 | **0** | 76 |
/// | `108473` | 黑武士 | 37 | 33 |
/// | `2714743533` | 无情画 (Live版) | 52 | 32 |
///
/// 差别出在**制作人员行**（作词/作曲/编曲…）：老端点把它们也写成
/// `[00:00.00]作词 : X` 这样的 LRC 行，v1 则写成
/// `{"t":0,"c":[{"tx":"作词: "},{"tx":"X"}]}` 的 JSON 行。
/// 去掉这些行之后两边**逐字相同**（`2714743533`：52−20=32 vs 32，完全一致）。
///
/// 也就是说 v1 给的是「纯歌词」，正好是我们要显示的东西；老端点额外塞进来
/// 20 行制作人员名单，还在一部分歌上直接返回空。
/// 所以**先问 v1，空了再退老端点**——顺序不能反，反了就会在那些歌上误判「没歌词」。
/// 歌词升级增强：追加 `rv=-1` 打开 `romalrc` 音译，沿用 `yv=-1` 打开 `yrc`，
/// 与 AF-Desktop commit `4551aff` 的 `apps/af-runtime/src/lyrics/netease.rs` 对齐。
const NETEASE_LYRIC_V1: &str = "https://music.163.com/api/song/lyric/v1?id={id}&lv=-1&kv=-1&tv=-1&rv=-1&yv=-1";

/// `yv=-1` 是 YRC 的开关，不是可选项。
///
/// # 这个参数漏了会怎样
///
/// `yrc` 字段会**恒为空**，`parse_yrc` 永远解不出东西，逐字擦亮永远不生效 ——
/// 而界面不会报错，只是「高亮一直不出现」。这种「静默失效」必须有回归钉子，
/// 见 `sources::tests::v1_endpoint_requests_yrc`。
///
/// # 为什么是 `-1` 而不是 `1`
///
/// 实测（2026-12）`yv=1` 返回的 `yrc` 是空串，`yv=-1` 才有内容。
/// 与 `lv`/`kv`/`tv` 那边的语义不一致，所以单独记在这里。
/// 老端点同样带 `rv=-1`，以便取回 `romalrc`。
const NETEASE_LYRIC_LEGACY: &str = "https://music.163.com/api/song/lyric?id={id}&lv=1&kv=1&tv=-1&rv=-1";

/// 第三个端点：`/api/song/media`（唯一带 `nolyric` / `uncollected` 表态信息的那个，
/// 结构体见 [`NeMediaResp`]）。
///
/// # 为什么还要第三个端点
///
/// 前两个端点（v1 / 老端点）对一部分歌**都没有带时间轴的歌词**，
/// 而 media 有；反过来 media 也会漏。实测（2026-12-06，16 首纯音乐 / 伴奏 + 4 首普通曲目）：
///
/// | songId | 曲目 | v1 | 老端点 | media |
/// |---|---|---|---|---|
/// | `1945303945` | 你的答案 | 36 行 | **0** | 40 行 |
/// | `2118471364` | 爱是雪地写诗 | 76 行 | **0** | 76 行 |
/// | `492833245` | 纯音乐 | 1 行 | 0 | `nolyric` |
/// | `3433796240` | 只有制作人员 | **0 行** | **0 行** | **0 行**（无 `nolyric`）|
///
/// `3433796240` 是关键反例：三个端点都没词、也都没有 `nolyric`。
/// 说明「拿不到」与「确实没有」在源站层面**并不总能区分** ——
/// 所以定性判据必须是「所有端点都问遍了、仍然没有一行带时间戳的歌词」
/// **再加上**「没有任何一次是网络错误」。见 [`fetch_netease_chain`]。
const NETEASE_LYRIC_MEDIA: &str = "https://music.163.com/api/song/media?id={id}";

/// 按 songId 直接取歌词（跳过搜索与匹配）。
///
/// 实测：`id=1351520305` → `code=200`，43 行 LRC。
async fn fetch_netease_by_id(
    c: &reqwest::Client,
    id: &str,
    options: &LineFilterOptions,
) -> Result<FetchResult, SourceError> {
    // 用的是网易云主键，标题就是它自己认的那首——标记成 id 以免上游误判。
    fetch_netease_chain(c, id, &format!("id:{id}"), 1.0, options).await
}

/// 三级端点链：v1 → 老端点 → media，第一个拿到可显示歌词的就返回。
///
/// # 为什么搜索路径也走这里
///
/// 搜索路径原来自己拼了一个**老端点**的 URL。但老端点恰恰是对一部分歌
/// 返回空的那个（`1945303945` / `2118471364` 都是），于是「按标题搜到了歌、
/// 却拿不到词」——这条路径上的用户看到的现象就是「这首歌一直没歌词」。
/// 两条路径共用一条链，才不会一边修好一边继续坏。
///
/// # 「定性」语义
///
/// 三个端点都问完仍没有**一行带时间戳的歌词**，才返回
/// [`SourceError::NoLyrics`]（确认没歌词，主线程不该重试）。
/// 但**只要中间发生过网络/结构层错误**，就说明这次「没取到」不能定性，
/// 必须返回 [`SourceError::NoMatch`] 让主线程稍后重试 ——
/// 否则一次网络抖动就会让这首歌被永久判成「无歌词」。
async fn fetch_netease_chain(
    c: &reqwest::Client,
    id: &str,
    matched_title: &str,
    score: f32,
    options: &LineFilterOptions,
) -> Result<FetchResult, SourceError> {
    let mut had_error = false;

    // 1) v1：给的是「纯歌词」，没有那 20 行制作人员名单。
    match fetch_lyric_raw(c, NETEASE_LYRIC_V1, id).await {
        Ok(lyr) => {
            if note_resp_code(lyr.code, &mut had_error)
                && let Some(found) = result_from_lyric_resp_with(&lyr, matched_title, score, options)
            {
                return Ok(found);
            }
        }
        Err(e) => {
            had_error = true;
            tracing::debug!(song_id = id, error = %e, "v1 端点失败，继续问老端点");
        }
    }

    // 2) 老端点：v1 空时它有时反而有（历史数据是 2012 年前上传的一批）。
    match fetch_lyric_raw(c, NETEASE_LYRIC_LEGACY, id).await {
        Ok(lyr) => {
            if note_resp_code(lyr.code, &mut had_error)
                && let Some(found) = result_from_lyric_resp_with(&lyr, matched_title, score, options)
            {
                return Ok(found);
            }
        }
        Err(e) => {
            had_error = true;
            tracing::debug!(song_id = id, error = %e, "老端点失败，继续问 media");
        }
    }

    // 3) media：唯一带 `nolyric` / `uncollected` 表态的端点。
    match fetch_media_raw(c, id).await {
        Ok(m) => {
            // ① 非 200 `code` **一票否决**「定性无歌词」（M-02）。
            if !note_resp_code(m.code, &mut had_error) {
                tracing::debug!(
                    song_id = id,
                    code = m.code,
                    "media 端点非 200 code（风控/限流），不能定性为无歌词"
                );
            }
            // ② Transient（临时占位）**一票否决**「定性无歌词」（§3.8.4 第 ② 条）。
            //
            // 载荷里出现「歌词加载中」这类词，说明源站**还没准备好**，
            // 不是「这首歌没有」。这种情况必须返回 `NoMatch`（可重试），
            // 否则主线程会永久不再问 —— 用户看到「客户端有词、媒体条一直没有」。
            else if has_transient_marker(&m.lyric) {
                tracing::debug!(song_id = id, "载荷是临时占位（歌词加载中/制作中），不能定性为无歌词");
                had_error = true; // 借用「有错误 ⇒ 不定性」这条既有路径
            } else if has_playable_lines_with(&m.lyric, options) {
                // 先看有没有可显示内容（包括纯音乐提示行）。用户裁决纯音乐提示
                // 本身要显示，因此即使源站同时带 `nolyric`，有提示行时也返回它。
                let (lyrics, report) = parse_with_options(&m.lyric, options);
                let line_decisions = report.decisions;
                let romanizations = vec![None; lyrics.lines.len()];
                return Ok(FetchResult {
                    lyrics,
                    // media 端点不提供译文（实测 `tlyric` 字段不存在）。
                    translations: vec![None; romanizations.len()],
                    romanizations,
                    matched_title: matched_title.to_owned(),
                    netease_song_id: None,
                    score,
                    line_decisions,
                    ..Default::default()
                });
            } else if m.says_no_lyrics() {
                // 源站明说没有 ⇒ 可以定性，不必再试。
                tracing::debug!(song_id = id, "源站明确标记无歌词（nolyric / uncollected）");
                return Err(SourceError::NoLyrics);
            }
        }
        Err(e) => {
            had_error = true;
            tracing::debug!(song_id = id, error = %e, "media 端点失败");
        }
    }

    // 三个端点都问了。**有错误 ⇒ 不能定性**，让主线程重试；
    // 全都没有错误 ⇒ 这才是「这首确实没有歌词」。
    Err(classify_chain_outcome(had_error))
}

/// M-02：`code != 200`（风控 `-460`、限流 503 等）的响应**不能参与定性**。
///
/// 「无歌词」的定性要求「所有端点都正常作答、且没有任何一次异常」。非 200 的
/// `code` 是异常响应——若把它当成「端点正常、确认无歌词」，一次风控就会让
/// 这首歌本会话内永远显示「无歌词」（主线程不再重试）。返回 `false` 时调用方
/// 必须置 `had_error`。抽成纯函数便于单测。
fn note_resp_code(code: i64, had_error: &mut bool) -> bool {
    if code == 200 {
        return true;
    }
    *had_error = true;
    false
}

/// 三级链问完后的定性判据（抽出便于单测）：有任何一次异常 ⇒ `NoMatch`（可重试）；
/// 全部干净且没有可显示内容 ⇒ `NoLyrics`（确认无歌词）。
fn classify_chain_outcome(had_error: bool) -> SourceError {
    if had_error {
        SourceError::NoMatch
    } else {
        SourceError::NoLyrics
    }
}

/// 从 v1 / 老端点的响应里取出歌词；拿不到可显示的行就返回 `None`。
///
/// 抽出来是因为两个端点的响应结构完全相同，判据也必须完全相同 ——
/// 复制粘贴两份判断逻辑迟早会漂移。
#[cfg(test)]
fn result_from_lyric_resp(resp: &NeLyricResp, matched_title: &str, score: f32) -> Option<FetchResult> {
    result_from_lyric_resp_with(resp, matched_title, score, &LineFilterOptions::default())
}

/// 同 [`result_from_lyric_resp`]，但按给定过滤选项处理主歌词。
fn result_from_lyric_resp_with(
    resp: &NeLyricResp,
    matched_title: &str,
    score: f32,
    options: &LineFilterOptions,
) -> Option<FetchResult> {
    if resp.code != 200 {
        return None;
    }
    let main = resp.lrc.as_ref().map(|l| l.lyric.as_str()).unwrap_or_default();
    // 伴随译文/音译优先取逐字级 `ytlrc`/`yromalrc`（AF `af_lyrics::netease::resolve` 口径），
    // 缺失时回落行级 `tlyric`/`romalrc`；逐字级时间轴与 LRC 主行头可能相差数百毫秒，
    // 按 AF 的 500ms 伴随容差对齐，行级仍保持 1ms 精确对齐。
    fn lyric_text(field: &Option<NeLyricField>) -> Option<&str> {
        field
            .as_ref()
            .map(|l| l.lyric.as_str())
            .filter(|s| !s.trim().is_empty())
    }
    let (mut lyrics, report) = match parse_primary_lyrics(main, options) {
        Some(parsed) => parsed,
        None => {
            // 主歌词看起来是加密 / 特殊载荷但解不出来：有 YRC 就用 YRC 顶上，
            // 否则视为这份响应没拿到可显示歌词（**绝不**把密文交给 LRC 解析器）。
            let raw = resp
                .yrc
                .as_ref()
                .map(|y| y.lyric.as_str())
                .filter(|s| !s.trim().is_empty())?;
            let (lyrics, report) = parse_yrc_with_options(raw, options);
            tracing::debug!(lines = lyrics.lines.len(), "主歌词密文解码失败，改用 YRC 作为主歌词");
            (lyrics, report)
        }
    };

    // ③ 仅署名兜底（§3.8.4 第 ③ 条）。
    //
    // `parse` 调用的 `apply_line_filters` 有署名比例保护：整首只有署名时会**整首保留**
    // （宁可显示署名也不能清空）。但那种载荷在「纯音乐 + 署名」这类组合里
    // 会把「作词：张三」显示在媒体条上 —— 那不是用户要看的东西。
    //
    // AF 的候选顺序是「含正文 > 纯音乐确认 > 仅署名兜底」：只剩署名时
    // **当作没有歌词**。纯音乐提示行不算「只有署名」，会作为可显示结果返回。
    // 注意是「只剩署名」而不是「含署名」：有任何一句正文就正常返回。
    if lyrics.is_credit_only() || lyrics.is_empty() {
        tracing::debug!(
            matched = matched_title,
            lines = lyrics.lines.len(),
            "这些端点只给了制作人员署名/占位，当作没有可显示歌词"
        );
        return None;
    }

    // 逐字：有 YRC 就挂上，没有就按行级走（**绝不插值估算**）。
    //
    // # 为什么用「按行文本对齐」而不是「按行号」
    //
    // YRC 与 LRC 是**两份独立的时间轴**，行数不一定相等：
    // LRC 可能把一句拆成两行、或把两行的间奏合起来。按行号硬配会让整首偏移。
    // 按文本匹配（同一个 trim 过的字符串）是唯一稳的做法，
    // 匹配不上的行就当它没有逐字 —— 退化成本来就支持的行级渲染。
    //
    // # 为什么不在 `result_from_lyric_resp` 里直接改成 `parse_yrc`
    //
    // YRC 的**行级时间戳**与 LRC 是同源的，但 YRC 里没有 `[offset:]`，
    // 也没有 media 端点那些兜底。LRC 是「主」、YRC 是「补充逐字信息」，
    // 这个主从关系不能反 —— 反了会让一批本来有词的歌变成没词。
    if let Some(raw) = resp.yrc.as_ref().map(|y| y.lyric.as_str())
        && !raw.trim().is_empty()
    {
        // YRC 用同一组过滤选项解析，保证与 LRC 的行文本对得上；
        // 行级文本去重在过滤后仍按文本匹配，不影响逐字挂载。
        let (yrc, _) = parse_yrc_with_options(raw, options);
        crate::lrc::merge_words(&mut lyrics, &yrc);
    }

    let (trans_raw, trans_tol) = match lyric_text(&resp.ytlrc) {
        Some(raw) => (raw, 500u64),
        None => (lyric_text(&resp.tlyric).unwrap_or_default(), 1u64),
    };
    let (roma_raw, roma_tol) = match lyric_text(&resp.yromalrc) {
        Some(raw) => (raw, 500u64),
        None => (lyric_text(&resp.romalrc).unwrap_or_default(), 1u64),
    };
    let translations = align_with_tolerance(&mut lyrics, trans_raw, trans_tol);
    let romanizations = align_with_tolerance(&mut lyrics, roma_raw, roma_tol);
    Some(FetchResult {
        lyrics,
        translations,
        romanizations,
        matched_title: matched_title.to_owned(),
        netease_song_id: None,
        score,
        line_decisions: report.decisions,
        ..Default::default()
    })
}

/// 问一次 `/api/song/media`。
async fn fetch_media_raw(c: &reqwest::Client, id: &str) -> Result<NeMediaResp, SourceError> {
    let url = NETEASE_LYRIC_MEDIA.replace("{id}", id);
    let body = c
        .get(&url)
        .header("Referer", "https://music.163.com/")
        .send()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?
        .text()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?;
    serde_json::from_str(&body).map_err(|e| SourceError::Shape(e.to_string()))
}

async fn fetch_netease(q: &LyricsQuery, options: &LineFilterOptions) -> Result<FetchResult, SourceError> {
    let c = client()?;

    // **快路径：有 songId 就直接取歌词**，跳过搜索与打分。
    // 这条路径既更快（一次请求 vs 两次）、又绝不会匹配错。
    if let Some(id) = q.netease_song_id.as_deref().filter(|s| !s.trim().is_empty()) {
        match fetch_netease_by_id(c, id, options).await {
            Ok(mut r) => {
                r.netease_song_id = Some(id.trim().to_owned());
                return Ok(r);
            }
            // **定性结论不退回搜索**。`NoLyrics` 是「三个端点都问遍了、
            // 都没有一行能上屏的」—— 再按标题搜一遍只会命中同一首歌，
            // 把这次尝试从 3 个请求变成 7 个（搜索 1 + 三级链 3 + 打分），
            // 而结论必然还是同一个。实测 `3433796240` 就是这种歌。
            Err(e @ SourceError::NoLyrics) => return Err(e),
            Err(e) => {
                // songId 失效（下架 / 区域限制）时**退回搜索**，不让用户没歌词。
                tracing::debug!(song_id = id, error = %e, "按 songId 取词失败，退回标题检索");
            }
        }
    }

    let keyword = format!("{} {}", q.title, q.artist);
    let search_url = format!(
        "https://music.163.com/api/search/get?s={}&type=1&limit=30",
        percent_encoding::utf8_percent_encode(&keyword, percent_encoding::NON_ALPHANUMERIC)
    );

    let body = c
        .get(&search_url)
        .header("Referer", "https://music.163.com/")
        .send()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?
        .text()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?;
    let search: NeSearch = serde_json::from_str(&body).map_err(|e| SourceError::Shape(e.to_string()))?;

    let songs = search.result.and_then(|r| r.songs).unwrap_or_default();
    if songs.is_empty() {
        return Err(SourceError::NoMatch);
    }

    // 严格匹配：宁漏配不误配
    // **必须把所有艺术家拼起来**，不能只取第一个：
    // 实测《晴天》的原曲在网易云里是 `artists = ["周杰伦"]`，但同类候选里
    // 常见 `["群星", "周杰伦"]` 这种「合作/合辑」写法 —— 只取第一个会把原曲判为不匹配。
    let candidates: Vec<(String, String)> = songs
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                s.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join("/"),
            )
        })
        .collect();
    let Some((idx, score)) = best_candidate(&q.title, &q.artist, &candidates) else {
        tracing::debug!(title = %q.title, "网易云搜索结果全部低于阈值，放弃");
        return Err(SourceError::NoMatch);
    };
    let song = &songs[idx];

    // 走与「按 songId 直接取」**同一条三级链**。不要在这里另拼老端点的 URL：
    // 老端点恰恰是对一部分歌返回空的那个，另拼一份就等于让搜索路径继续坏着。
    //
    // 搜索只选中了首个合格候选，并未确认整首歌没有歌词：该候选三级链都干净但
    // 无词时，后面的候选仍可能有完整歌词。因此搜索路径的 `NoLyrics` 降级为可重试的
    // `NoMatch`，不得把它当成「确认无歌词」写缓存并永久停止重试；直接 songId
    // 路径的 `NoLyrics` 仍是定性结论（见上方快路径）。
    let found = match fetch_netease_chain(c, &song.id.to_string(), &song.name, score.total, options).await {
        Ok(found) => found,
        Err(SourceError::NoLyrics) => {
            tracing::debug!(
                matched = %song.name,
                song_id = %song.id,
                "搜索命中的候选没有可显示歌词，按可重试失败处理（不确认整首无歌词）"
            );
            return Err(SourceError::NoMatch);
        }
        Err(e) => return Err(e),
    };
    finalize_search_hit(&q.title, song.id, &song.name, found)
}

/// 标题+歌手搜索命中后，歌词的**非空行数**至少要有这么多，才可作为最终结果。
///
/// 正常歌曲的 LRC 远多于此；伴奏 / 纯音乐版常常只剩一行提示
/// （实测《爱似水仙》的伴奏候选 `lines=1`）。这是 `best_candidate` 版本标记
/// 防护之外的第二道闸：候选标题即使没带标记，行数明显过少也不直接采用。
const MIN_SEARCH_PLAYABLE_LINES: usize = 3;

/// 搜索得到的歌词是否足够可信（不是明显过短的伴奏 / 提示行）。
///
/// 请求标题本身带「伴奏 / 纯音乐 / Instrumental / 消音 / 卡拉OK」等标记时
/// 不套这个下限：用户点播的就是那个版本，一行「纯音乐，请欣赏」是合法结果。
fn search_lyrics_is_plausible(want_title: &str, lyrics: &Lyrics) -> bool {
    if has_version_marker(want_title) {
        return true;
    }
    lyrics.lines.iter().filter(|l| !l.is_blank()).count() >= MIN_SEARCH_PLAYABLE_LINES
}

/// 搜索命中后的收尾：行数过少 ⇒ 可重试的 `NoMatch`；合格则记下候选网易云 id
/// （worker 用它调 [`fetch_duration_ms`] 补总时长）。
///
/// 这里只拒绝明显不可信的短结果，**不换下一个候选再试**：换候选可能把
/// 一个真·纯音乐精确命中的歌换成别的版本的完整歌词，那是另一种错配。
fn finalize_search_hit(
    want_title: &str,
    song_id: i64,
    song_name: &str,
    mut found: FetchResult,
) -> Result<FetchResult, SourceError> {
    if !search_lyrics_is_plausible(want_title, &found.lyrics) {
        let lines = found.lyrics.lines.iter().filter(|l| !l.is_blank()).count();
        tracing::debug!(
            title = %want_title,
            matched = %song_name,
            lines,
            "网易云搜索命中的歌词行数明显过少，拒绝采用（按可重试失败处理）"
        );
        return Err(SourceError::NoMatch);
    }
    found.netease_song_id = Some(song_id.to_string());
    Ok(found)
}

// ---------------------------------------------------------------------------
// QQ 音乐
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct QqSearchEnvelope {
    req: Option<QqSearchReq>,
}

#[derive(Deserialize)]
struct QqSearchReq {
    /// 响应码（0 = 成功；2001 = 缺 `comm.format` 时返回的空列表）。
    /// 保留字段便于诊断，`#[allow(dead_code)]` 是因为只在反序列化时用到。
    #[allow(dead_code)]
    code: i64,
    data: Option<QqSearchData>,
}

#[derive(Deserialize)]
struct QqSearchData {
    body: Option<QqSearchBody>,
}

#[derive(Deserialize)]
struct QqSearchBody {
    song: Option<QqSongList>,
}

#[derive(Deserialize)]
struct QqSongList {
    list: Option<Vec<QqSong>>,
}

#[derive(Deserialize)]
struct QqSong {
    mid: String,
    name: String,
    #[serde(default)]
    singer: Vec<QqSinger>,
}

#[derive(Deserialize)]
struct QqSinger {
    name: String,
}

#[derive(Deserialize)]
struct QqLyricEnvelope {
    req: Option<QqLyricReq>,
}

#[derive(Deserialize)]
struct QqLyricReq {
    data: Option<QqLyricData>,
}

#[derive(Deserialize)]
struct QqLyricData {
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    lyric: String,
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    trans: String,
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    roma: String,
    #[serde(default, deserialize_with = "deserialize_loose_string")]
    qrc: String,
}

/// QQ `GetPlayLyricInfo` 的字段类型不稳定：`lyric`/`trans`/`roma` 通常是 base64 字符串，
/// 但 `qrc` 实测返回**整数 `0`**。
/// `#[serde(default)]` 只处理字段缺失，救不了类型不匹配：serde 会报
/// `invalid type: integer 0, expected a string`，整条响应反序列化失败 → 歌词静默降级成空白。
/// 这里统一把 string/number/bool/null 归一成 String，**只有真正的字符串载荷被保留**，
/// 数字/布尔/null 一律视为「无」（`qrc:0` 归空，避免误报有加密歌词）。
fn deserialize_loose_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(loose_string_from_value(&value))
}

/// 纯函数：`serde_json::Value` → 归一字符串。分离出来供单测与证伪直接覆盖。
fn loose_string_from_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

async fn fetch_qq(q: &LyricsQuery, options: &LineFilterOptions) -> Result<FetchResult, SourceError> {
    let c = client()?;

    // 搜索：**必须带 comm.format = "json"**（实测不带会得到 code:2001 / 空列表）
    let body = serde_json::json!({
        "comm": {"ct": "19", "cv": "1859", "uin": "0", "format": "json"},
        "req": {
            "method": "DoSearchForQQMusicDesktop",
            "module": "music.search.SearchCgiService",
            "param": {
                "num_per_page": 30,
                "page_num": 1,
                "query": format!("{} {}", q.title, q.artist),
                "search_type": 0
            }
        }
    });
    let text = c
        .post("https://u.y.qq.com/cgi-bin/musicu.fcg")
        .header("Referer", "https://y.qq.com/")
        .header("User-Agent", QQ_UA)
        .json(&body)
        .send()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?
        .text()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?;
    let env: QqSearchEnvelope = serde_json::from_str(&text).map_err(|e| SourceError::Shape(e.to_string()))?;
    let songs = env
        .req
        .and_then(|r| r.data)
        .and_then(|d| d.body)
        .and_then(|b| b.song)
        .and_then(|s| s.list)
        .unwrap_or_default();
    if songs.is_empty() {
        return Err(SourceError::NoMatch);
    }

    // 同网易云：把所有歌手拼起来（QQ 的合唱曲目常见 `["A", "B"]`）。
    let candidates: Vec<(String, String)> = songs
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                s.singer.iter().map(|x| x.name.as_str()).collect::<Vec<_>>().join("/"),
            )
        })
        .collect();
    let Some((idx, score)) = best_candidate(&q.title, &q.artist, &candidates) else {
        tracing::debug!(title = %q.title, "QQ 搜索结果全部低于阈值，放弃");
        return Err(SourceError::NoMatch);
    };
    let song = &songs[idx];

    let body = serde_json::json!({
        "comm": {"ct": "24", "cv": "0"},
        "req": {
            "module": "music.musichallSong.PlayLyricInfo",
            "method": "GetPlayLyricInfo",
            "param": {"songMID": song.mid, "songID": 0, "type": 0}
        }
    });
    let text = c
        .post("https://u.y.qq.com/cgi-bin/musicu.fcg")
        .header("Referer", "https://y.qq.com/")
        .header("User-Agent", QQ_UA)
        .json(&body)
        .send()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?
        .text()
        .await
        .map_err(|e| SourceError::Http(e.to_string()))?;
    let env: QqLyricEnvelope = serde_json::from_str(&text).map_err(|e| SourceError::Shape(e.to_string()))?;
    let data = env
        .req
        .and_then(|r| r.data)
        .ok_or_else(|| SourceError::Shape("缺 req.data".into()))?;

    let (mut lyrics, report) = parse_qq_lyric_data(&data, options)?;
    // 译文/音译走 raw 解析：它们不能被主歌词的署名/占位规则误过滤。
    let translations = align(&mut lyrics, &decode_base64_lrc(&data.trans));
    let romanizations = align(&mut lyrics, &decode_base64_lrc(&data.roma));

    Ok(FetchResult {
        lyrics,
        translations,
        romanizations,
        matched_title: song.name.clone(),
        netease_song_id: None,
        score: score.total,
        line_decisions: report.decisions,
        ..Default::default()
    })
}

/// 解析 QQ `req.data` 的主歌词：`qrc`（QRC / KRC 逐字载荷）优先，其次 `lyric`（base64 LRC）。
///
/// # 回退规则
///
/// - `qrc` 非空且能解出可显示歌词 ⇒ 用它（保留逐字 `words`）；
/// - `qrc` 为空、不是可识别载荷、解码失败、或解出来只有署名/占位 ⇒ 回退 `lyric`；
/// - `lyric` base64 解码后本身也可能是特殊载荷（明文 QRC 等）⇒ 走
///   [`parse_primary_lyrics`] 统一识别；
/// - **绝不**把密文原文交给 LRC 解析器；两条路都拿不到可显示歌词 ⇒ [`SourceError::NoMatch`]。
fn parse_qq_lyric_data(
    data: &QqLyricData,
    options: &LineFilterOptions,
) -> Result<(Lyrics, LineFilterReport), SourceError> {
    if !data.qrc.trim().is_empty() {
        match crate::encrypted::decode_special_payload(&data.qrc) {
            Some(Ok(decoded)) => {
                let mut lyrics = decoded.lyrics;
                let report = apply_line_filters(&mut lyrics, options);
                lyrics.resolve_ends(None);
                if !lyrics.is_empty() && !lyrics.is_credit_only() {
                    tracing::debug!(
                        kind = decoded.kind.label(),
                        lines = lyrics.lines.len(),
                        "QQ qrc 字段已解码为逐字歌词"
                    );
                    return Ok((lyrics, report));
                }
                tracing::debug!(
                    kind = decoded.kind.label(),
                    lines = lyrics.lines.len(),
                    "QQ qrc 字段解码后只有署名/占位，回退 lyric 字段"
                );
            }
            Some(Err(e)) => {
                tracing::debug!(error = %e, qrc_len = data.qrc.len(), "QQ qrc 字段解码失败，回退 lyric 字段");
            }
            None => {
                tracing::debug!(
                    qrc_len = data.qrc.len(),
                    "QQ qrc 字段不是可识别的 QRC/KRC 载荷，回退 lyric 字段"
                );
            }
        }
    }

    let main = decode_base64_lrc(&data.lyric);
    if main.trim().is_empty() {
        return Err(SourceError::NoMatch);
    }
    let (lyrics, report) = parse_primary_lyrics(&main, options).ok_or(SourceError::NoMatch)?;
    if lyrics.is_empty() || lyrics.is_credit_only() {
        return Err(SourceError::NoMatch);
    }
    Ok((lyrics, report))
}

/// 解析「主歌词字段」：先认加密 / 特殊编码载荷（QRC / KRC），再按普通 LRC 处理。
///
/// # 返回值
///
/// - `Some((lyrics, report))`：解出来了（特殊载荷或普通 LRC）；
/// - `None`：**看起来像** QRC / KRC 密文却解不出来 —— 调用方绝不能把这段原文
///   交给 LRC 解析器（否则界面可能显示一屏密文），应回退到其它字段或当作没拿到。
///
/// 特殊载荷解出后按 `options` 做行过滤（署名 / 占位 / 纯音乐提示），
/// 返回与 `parse_with_options` 同形的 `LineFilterReport`。
fn parse_primary_lyrics(main: &str, options: &LineFilterOptions) -> Option<(Lyrics, LineFilterReport)> {
    match crate::encrypted::decode_special_payload(main) {
        Some(Ok(decoded)) => {
            let mut lyrics = decoded.lyrics;
            let report = apply_line_filters(&mut lyrics, options);
            lyrics.resolve_ends(None);
            tracing::debug!(
                kind = decoded.kind.label(),
                lines = lyrics.lines.len(),
                "主歌词为 QRC/KRC 特殊载荷，已解码"
            );
            Some((lyrics, report))
        }
        Some(Err(e)) => {
            tracing::debug!(error = %e, "主歌词看起来是加密/特殊载荷但解码失败");
            None
        }
        None => Some(parse_with_options(main, options)),
    }
}

/// QQ 的 `lyric`/`trans`/`roma` 是 base64 编码的 LRC。
fn decode_base64_lrc(s: &str) -> String {
    use base64::Engine;
    let s = s.trim();
    if s.is_empty() {
        return String::new();
    }
    match base64::engine::general_purpose::STANDARD.decode(s) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

/// 把译文按时间对齐到主歌词，返回每行的译文。
///
/// 对齐用时间戳（容差 1 ms），与测试里的 `lrc::merge_by_time` 同口径但**不修改主文本**——
/// 因为 §2.4 L1 要求译文可以**独立作为第二行来源**，与「下一句」互斥选择。
fn align(base: &mut Lyrics, other_raw: &str) -> Vec<Option<String>> {
    align_with_tolerance(base, other_raw, 1)
}

/// 同 [`align`]，但允许指定时间戳对齐容差（毫秒）。
///
/// 伴随译文/音译使用 [`crate::af_lyrics`] 的 500ms 外部伴随容差，避免 YRC 行头与
/// LRC 行头不同源时整首译文/音译错位；行级伴随仍用 1ms 精确匹配。
fn align_with_tolerance(base: &mut Lyrics, other_raw: &str, tolerance_ms: u64) -> Vec<Option<String>> {
    if other_raw.trim().is_empty() {
        return vec![None; base.lines.len()];
    }
    // 译文/音译不参与主歌词的署名/占位过滤（批次 1 第 14 项）。
    let other = parse_raw(other_raw);
    base.lines
        .iter()
        .map(|l| {
            if l.is_blank() {
                return None;
            }
            other
                .lines
                .iter()
                .find(|o| {
                    !o.is_blank() && o.start.as_millis().abs_diff(l.start.as_millis()) <= u128::from(tolerance_ms)
                })
                .map(|o| o.text.clone())
                .filter(|t| !t.trim().is_empty())
        })
        .collect()
}

/// 进程内常驻的「兜底」runtime（单测 / 探针用）。
///
/// # 为什么必须是**常驻**而不是临时建一个
///
/// `reqwest` 的超时实现是 `tokio::time::Sleep`，它绑在**创建它的那个 runtime** 上。
/// 如果每次 `block()` 都新建一个 runtime、用完就 drop，那后续对同一个 client 的
/// poll 会访问一个已关闭的 runtime 并 panic：
///
/// ```text
/// A Tokio 1.x context was found, but it is being shutdown.
/// ```
///
/// 本批实测撞到过这个 panic。用一个 `OnceLock` 常驻 runtime 就没有生命周期问题。
fn fallback_runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("meowody-lyrics-fallback")
            .build()
            .expect("建兜底 tokio runtime")
    })
}

/// 在**当前线程**上同步跑一次完整的检索。
///
/// # 为什么整条链路（建 client → 请求 → 读 body → 解析）必须在同一个 runtime 里
///
/// `reqwest` 的超时是 `tokio::time::Sleep`，绑在创建时刻的 runtime 上。
/// 在 A runtime 里建 client、在 B runtime（或已 drop 的 runtime）里 poll，
/// `tokio` 会 panic：`A Tokio 1.x context was found, but it is being shutdown.`
///
/// 本批实测连续撞到两个相关 panic（先是「没有 crypto provider」，再是这条）。
/// 因此这里接收的是**整个检索的 future**，而不是单个 `reqwest` 调用。
///
/// 两种情形：
/// - **已在 tokio runtime 线程上**（产品的 `lyrics-rt`）：`block_in_place` +
///   `Handle::block_on`，不嵌套建 runtime；
/// - **不在 runtime 上**（单测 / 验收探针）：用 [`fallback_runtime`] 那个常驻实例。
fn block<F>(fut: F) -> Result<FetchResult, SourceError>
where
    F: std::future::Future<Output = Result<FetchResult, SourceError>>,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(fut)),
        Err(_) => fallback_runtime().block_on(fut),
    }
}

/// 同 [`block`]，但走「取不到就 `None`」的路径（时长查询用）。
fn block_option<F>(fut: F) -> Option<u64>
where
    F: std::future::Future<Output = Option<u64>>,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(fut)),
        Err(_) => fallback_runtime().block_on(fut),
    }
}

/// 歌词层自检（仅测试用）。
#[cfg(test)]
pub fn source_layer_ready() -> i32 {
    SHORT_EDGE_EPX
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lrc::parse;

    // ---- v0.4 应用类型判定（§3.8.6）----

    /// 音乐类：查。
    #[test]
    fn music_apps_should_lookup() {
        for a in [
            "cloudmusic.exe",
            "QQMusic.exe",
            "com.tencent.qqmusic",
            "AppleMusic.exe",
            "com.apple.Music",
            "Kugou.exe",
        ] {
            assert_eq!(LyricSource::lookup_policy(a), AppKind::Music, "aumid={a} 应判成音乐类");
            assert!(LyricSource::lookup_policy(a).should_lookup());
        }
    }

    /// 视频类：不查（用户要求「视频类不查」）。
    #[test]
    fn video_apps_should_not_lookup() {
        for a in [
            "com.ss.android.ugc.aweme",
            "Douyin.exe",
            "bilibili.exe",
            "com.bilibili.pc",
        ] {
            assert_eq!(LyricSource::lookup_policy(a), AppKind::Video, "aumid={a} 应判成视频类");
            assert!(!LyricSource::lookup_policy(a).should_lookup());
        }
    }

    /// **视频类必须先判**（顺序契约）。
    ///
    /// # 为什么这个测试要用一个人造的 AUMID
    ///
    /// 真实 AUMID 里没有「同时匹配两类」的写法 —— 我第一版用
    /// `com.bilibili.music` 测这件事，证伪「把视频判定挪到音乐之后」
    /// 时**测试没红**：那个串不含任何音乐关键词（`cloudmusic`/`qqmusic`/…），
    /// 所以顺序怎么排都落到 `Video`。这条测试当时是**假的**。
    ///
    /// 现在用 `com.bilibili.qqmusic`（同时含 `bilibili` 与 `qqmusic`）
    /// 来钉顺序契约。它不现实，但顺序本来就是「万一将来判据写宽了」的防线，
    /// 只能靠人造输入验证。证伪已确认：把视频判定挪到音乐判定之后 ⇒ 本测试红。
    #[test]
    fn video_check_precedes_music_check() {
        let both = "com.bilibili.qqmusic";
        assert_eq!(
            LyricSource::lookup_policy(both),
            AppKind::Video,
            "同时匹配两类时必须判成视频类（不查）—— 视频判定必须在音乐判定之前"
        );
        // 反证：这个串确实也匹配音乐类（否则上面的断言测不出顺序）
        assert!(both.contains("qqmusic"), "前提：该串也含音乐类关键词");
    }

    /// 其它 / 未知：不查。
    #[test]
    fn unknown_apps_should_not_lookup() {
        for a in ["Spotify.exe", "chrome.exe", "vlc.exe", "", "msedge.exe"] {
            assert_eq!(LyricSource::lookup_policy(a), AppKind::Unknown, "aumid={a} 应判成未知");
            assert!(!LyricSource::lookup_policy(a).should_lookup());
        }
    }

    /// 大小写不敏感（AUMID 各版本写法不统一）。
    #[test]
    fn lookup_policy_is_case_insensitive() {
        for a in ["CLOUDMUSIC.EXE", "CloudMusic.Exe", "bIlIbIlI.exe", "DOUYIN.exe"] {
            let kind = LyricSource::lookup_policy(a);
            assert_ne!(kind, AppKind::Unknown, "aumid={a} 不该判成未知");
        }
    }

    // ---- 歌词端点的三级链判据 ----

    fn resp(code: i64, lrc: Option<&str>) -> NeLyricResp {
        NeLyricResp {
            code,
            lrc: lrc.map(|s| NeLyricField { lyric: s.to_string() }),
            tlyric: None,
            yrc: None,
            ..Default::default()
        }
    }

    /// 带 YRC 的响应构造器（v0.4 逐字）。
    fn resp_with_yrc(code: i64, lrc: &str, yrc: &str) -> NeLyricResp {
        NeLyricResp {
            code,
            lrc: Some(NeLyricField { lyric: lrc.to_string() }),
            tlyric: None,
            yrc: Some(NeLyricField { lyric: yrc.to_string() }),
            ..Default::default()
        }
    }

    /// M-02 回归：非 200 `code`（风控 `-460` / 限流 503）必须让这次「没取到」
    /// 定性为可重试的 `NoMatch`，而不是「确认无歌词」的 `NoLyrics`——
    /// 否则一次风控后，这首歌本会话内永远不再请求。
    #[test]
    fn non_200_code_is_treated_as_error_not_no_lyrics() {
        let mut had_error = false;
        assert!(!note_resp_code(-460, &mut had_error), "风控 code 必须判异常");
        assert!(had_error, "异常必须记账（否则三级链会误定性为 NoLyrics）");

        let mut had_error = false;
        assert!(!note_resp_code(503, &mut had_error), "限流 code 必须判异常");
        assert!(had_error);

        let mut had_error = false;
        assert!(note_resp_code(200, &mut had_error), "200 是正常载荷");
        assert!(!had_error, "正常响应不该记账");

        // 定性判据：有任何异常 ⇒ NoMatch（可重试）；全干净 ⇒ NoLyrics。
        assert!(matches!(classify_chain_outcome(true), SourceError::NoMatch));
        assert!(matches!(classify_chain_outcome(false), SourceError::NoLyrics));
    }

    /// M-04 式接线锁：三级链的三个端点分支都必须检查 `code`（M-02）。
    #[test]
    fn netease_chain_checks_code_on_all_three_endpoints() {
        let src = include_str!("sources.rs");
        // 锚在真正的测试模块（文件里另有零散的 `#[cfg(test)]`，不能用它们切）。
        let prod = &src[..src.find("mod tests").unwrap_or(src.len())];
        assert!(
            prod.matches("note_resp_code(").count() >= 4,
            "v1 / 老端点 / media 三个分支都必须检查 code（含定义共 4 处）"
        );
    }

    // ---- v0.4 临时占位（Transient，§3.8.4 第 ② 条）----

    /// 三条 Transient 标记都要认出来（含繁体的那条）。
    #[test]
    fn transient_markers_are_recognized() {
        for raw in [
            "[00:00.00]歌词加载中\n",
            "[00:00.00]歌詞載入中\n",
            "[00:00.00]歌词制作中\n",
            // 没有时间戳的裸行也要认
            "歌词加载中\n",
        ] {
            assert!(has_transient_marker(raw), "应认出占位：{raw:?}");
        }
    }

    /// 真歌词里恰好出现这些字、但整行很长 ⇒ **不当占位**。
    ///
    /// # 这条挡的是什么
    ///
    /// 有歌的歌词里可能出现「（歌词加载中请稍候）」这种**真的写进词里的句子**。
    /// AF 的 `MaximumContainedMarkerLength = 24` 就是为这种情况设的：
    /// 只有短行才可能是纯占位。
    #[test]
    fn long_lines_containing_markers_are_not_transient() {
        // 刻意写长（> 24 字）：我第一版这句只有 24 字，恰好落在阈值上，
        // 测试红了 —— 边界判得住，但样本没踩到「超过」。这条注释留在这里，
        // 免得后人以为阈值写错了。
        let raw = "[00:05.00]这是一句相当长的真歌词它的中间恰好夹着歌词加载中这几个字所以整行远超过阈值\n";
        assert!(
            !has_transient_marker(raw),
            "超过 24 字符的行不该被当成占位（可能是真歌词）"
        );
        // 反证：同样含标记词但很短的行**要**被认出来（否则就退化成「永不判占位」）
        assert!(has_transient_marker("[00:00.00]歌词加载中\n"), "前提：短行要能认出来");
    }

    /// **Transient 载荷不能算「有可显示歌词」**。
    ///
    /// # 这条是「两头堵」的那一头
    ///
    /// `[00:00.00]歌词加载中` 能被 `parse` 解出一行。若 `has_playable_lines`
    /// 放它过去，界面会把「歌词加载中」当成真歌词显示 —— 用户看到的是
    /// 一行永远不变的假歌词，比没歌词更糟。
    #[test]
    fn transient_payload_is_not_playable() {
        assert!(!has_playable_lines("[00:00.00]歌词加载中\n"));
        assert!(!has_playable_lines("[00:00.00]歌詞載入中\n"));
        // 反证：正常歌词必须仍然算有
        assert!(has_playable_lines("[00:00.00]真歌词\n"));
    }

    /// 空载荷不是 Transient（不能因为「没有标记」就误判）。
    #[test]
    fn empty_payload_is_not_transient() {
        assert!(!has_transient_marker(""));
        assert!(!has_transient_marker("   \n\n"));
    }

    /// **`yv=-1` 是回归钉子**（§4.1 第 23 条）。
    ///
    /// # 这条守的是「静默失效」
    ///
    /// 请求里少了 `yv=-1`，源站返回的 `yrc` 恒为空 —— 界面不报错，
    /// 只是逐字擦亮永远不生效。若不把 URL 参数钉在测试里，
    /// 这个缺陷可以完整活过一次发版。
    ///
    /// 注意 `yv` 的值是 `-1` 而不是 `1`（实测 `yv=1` 返回空串），
    /// 与 `lv`/`kv`/`tv` 的语义不一致，所以单独钉。
    #[test]
    fn v1_endpoint_requests_yrc_and_roma_companions() {
        assert!(
            NETEASE_LYRIC_V1.contains("yv=-1"),
            "v1 端点必须带 yv=-1，否则拿不到 YRC"
        );
        assert!(NETEASE_LYRIC_V1.contains("lv=-1"), "不能因为加 yv 把原有的 lv 参数挤掉");
        assert!(NETEASE_LYRIC_V1.contains("rv=-1"), "rv=-1 打开 romalrc 音译");
    }

    /// 有 YRC 时逐字要真的挂到歌词行上。
    #[test]
    fn result_carries_yrc_words() {
        let r = resp_with_yrc(
            200,
            "[00:00.00]天黑了\n[00:03.00]我走了\n",
            "[0,3000](0,600,0)天(600,600,0)黑(1200,900,0)了\n[3000,2000](0,1000,0)我(1000,1000,0)走\n",
        );
        let found = result_from_lyric_resp(&r, "t", 1.0).expect("应解析成功");
        assert!(found.lyrics.lines[0].words.is_some(), "第一行应带上 YRC 的逐字信息");
        // 第二行 LRC 是「我走了」而 YRC 是「我走」⇒ 文本不等，不硬配
        assert!(found.lyrics.lines[1].words.is_none());
    }

    /// 没有 YRC（字段缺席 / 空串）时行为与 v0.3 完全一致。
    #[test]
    fn missing_yrc_falls_back_to_line_level() {
        for yrc in ["", "   ", "\n"] {
            let r = resp_with_yrc(200, "[00:00.00]天黑了\n", yrc);
            let found = result_from_lyric_resp(&r, "t", 1.0).expect("应解析成功");
            assert!(found.lyrics.lines[0].words.is_none(), "YRC 为空 {yrc:?} 时不该挂逐字");
        }
        // 字段完全缺席
        let r = resp(200, Some("[00:00.00]天黑了\n"));
        let found = result_from_lyric_resp(&r, "t", 1.0).expect("应解析成功");
        assert!(found.lyrics.lines[0].words.is_none());
    }

    /// **真实缺陷的回归**：`2118471364`（爱是雪地写诗）在老端点是空的、
    /// 在 v1 有 76 行。只要 v1 给了词，就不该继续问后面的端点。
    ///
    /// 证伪方式：把 `has_playable_lines` 改成恒 `false` ⇒ 本测试失败。
    #[test]
    fn v1_with_lyrics_is_accepted() {
        assert!(has_playable_lines("[00:14.86]\n[00:24.64]歌词\n"));
        let got = result_from_lyric_resp(&resp(200, Some("[00:24.64]歌词\n")), "", 0.0)
            .expect("v1 给了真歌词 ⇒ 必须产出 FetchResult");
        assert_eq!(got.lyrics.lines.len(), 1, "只应保留带时间戳的歌词行");
        assert_eq!(got.lyrics.lines[0].text, "歌词");
    }

    /// **v1 的响应里混着 JSON 制作人员行**（`{"t":0,"c":[...]}`），
    /// LRC 解析器必须把它们整行丢掉、只留 `[mm:ss.xx]` 行。
    ///
    /// 这是接入 v1 的直接风险点：漏掉一条，歌词区就会显示 `{"tx":"作词: "}`。
    #[test]
    fn v1_credit_json_lines_are_dropped_by_parser() {
        let raw = concat!(
            "{\"t\":0,\"c\":[{\"tx\":\"作词: \"},{\"tx\":\"张三\"}]}\n",
            "{\"t\":1000,\"c\":[{\"tx\":\"作曲: \"},{\"tx\":\"李四\"}]}\n",
            "[00:14.86]\n",
            "[00:24.64]第一句\n",
        );
        let l = parse(raw);
        assert!(
            l.lines.iter().all(|x| !x.text.contains("tx")),
            "JSON 制作人员行漏进了歌词：{:?}",
            l.lines.iter().map(|x| x.text.clone()).collect::<Vec<_>>()
        );
        assert_eq!(l.lines.len(), 2, "只应保留两条带时间戳的行");
        assert_eq!(l.lines[1].text, "第一句");
        assert_eq!(l.lines[1].start.as_millis(), 24640);
    }

    /// **本段修掉的核心缺陷**：只有制作人员行、零个时间戳时，
    /// 必须判为「没有可显示歌词」——否则会被当成「检索成功但歌词为空」，
    /// 主线程按 10 秒间隔无限重试（实测 `1945303945` 连试 13 次）。
    ///
    /// 证伪方式：把 `has_playable_lines` 改成 `!raw.trim().is_empty()`
    /// （也就是修之前的判据）⇒ 本测试立刻失败。
    #[test]
    fn credit_only_payload_is_not_playable() {
        // 实测 `3433796240` 的 v1 响应原样：3 行 JSON 制作人员、零时间戳。
        let credit_only = concat!(
            "{\"c\":[{\"tx\":\"作词: \"},{\"tx\":\"柚子\"}]}\n",
            "{\"c\":[{\"tx\":\"作曲: \"},{\"tx\":\"柚子\"}]}\n",
            "{\"c\":[{\"tx\":\"编曲: \"},{\"tx\":\"柚子\"}]}\n\n",
        );
        assert!(
            !credit_only.trim().is_empty(),
            "原始文本确实非空白（这就是旧判据被骗的原因）"
        );
        assert!(!has_playable_lines(credit_only), "零时间戳 ⇒ 不可播放");
        // 老端点对同一首的响应：3 行纯文本制作人员，同样零时间戳。
        assert!(!has_playable_lines("作词 : 柚子\n作曲 : 柚子\n编曲 : 柚子\n\n"));
    }

    /// 属性行（`[ti:]` / `[offset:]`）不是歌词。判据交给解析器，
    /// 不要自己在文本里找 `[` 字符。
    #[test]
    fn attribute_only_payload_is_not_playable() {
        assert!(!has_playable_lines("[ti:晴天]\n[ar:周杰伦]\n[offset:0]\n"));
        // 真歌词夹在属性行里 ⇒ 仍然可播放。
        assert!(has_playable_lines("[ti:晴天]\n[00:01.00]词\n"));
    }

    /// 空的 / 纯空白 / `None` 三种都要判「没有」。
    #[test]
    fn empty_payloads_are_not_playable() {
        assert!(!has_playable_lines(""));
        assert!(!has_playable_lines("   \n\t "));
        assert!(resp(200, None).lrc.is_none());
    }

    /// `code` 与「歌词内容是否可播放」是两个正交判据：
    /// `has_playable_lines` 只看内容、不受 `code` 影响（v1 对没歌词的歌也回 200）；
    /// `result_from_lyric_resp` 另设 `code != 200` 的错误门（M-02）。
    #[test]
    fn judgement_ignores_status_code() {
        let lrc = "[00:01.00]歌词\n";
        assert_eq!(
            has_playable_lines(&resp(200, Some(lrc)).lrc.unwrap().lyric),
            has_playable_lines(&resp(-460, Some(lrc)).lrc.unwrap().lyric),
            "内容判据必须与 code 无关"
        );
        assert!(result_from_lyric_resp(&resp(200, Some(lrc)), "", 0.0).is_some());
        assert!(result_from_lyric_resp(&resp(-460, Some(lrc)), "", 0.0).is_none());
    }

    /// **纯音乐的占位行算不算歌词？算。** 这条测试锁的是「不要自作主张删掉它」。
    ///
    /// 一开始我以为它该被当成「无歌词」，因为「为一句『请欣赏』占满歌词区」看着像 bug。
    /// 但实测下来两条理由都指向「保留」：
    /// 1. 占位行**有**时间戳 ⇒ `Lyrics::is_empty()` 为假 ⇒ 不会触发重试风暴，
    ///    它不产生任何实际成本；
    /// 2. 网易云客户端自己对纯音乐显示的就是这句（`492833245` 的 `pureMusic=true`
    ///    且 media 端点回 `nolyric: true`，但 v1 仍给这一行）—— 删掉它等于
    ///    「用户能在客户端看到、在我们这儿看不到」，是信息丢失而不是修缺陷。
    ///
    /// 真歌里出现「纯音乐」三个字更不该被误杀，所以判据里不能有内容黑名单。
    #[test]
    fn placeholder_line_still_counts_as_lyrics() {
        assert!(has_playable_lines("[00:05.00]纯音乐，请欣赏\n"));
        assert!(has_playable_lines("[00:01.00]纯音乐，请欣赏\n[00:09.00]第二句\n"));
    }

    /// `/api/song/media` 的 `nolyric` / `uncollected` 才是「确认没歌词」
    /// 的唯一依据 —— 有了它主线程才知道不必重试。
    #[test]
    fn media_flags_say_no_lyrics() {
        let m = |nolyric: bool, uncollected: bool| NeMediaResp {
            code: 200,
            lyric: String::new(),
            nolyric,
            uncollected,
        };
        assert!(m(true, false).says_no_lyrics());
        assert!(m(false, true).says_no_lyrics());
        assert!(!m(false, false).says_no_lyrics());
        // 非 200 时不能凭字段定性（可能是错误页）。
        assert!(
            !NeMediaResp {
                code: 503,
                lyric: String::new(),
                nolyric: true,
                uncollected: false,
            }
            .says_no_lyrics()
        );
    }

    // ---- 来源判定（AC-5.2）----

    #[test]
    fn recognises_netease_aumids() {
        for a in [
            "cloudmusic.exe",
            "CloudMusic",
            "netease-cloud-music",
            "com.netease.cloudmusic",
            "music.163.com",
            "163music",
        ] {
            assert_eq!(LyricSource::from_aumid(a), Some(LyricSource::Netease), "aumid={a}");
        }
    }

    #[test]
    fn recognises_qq_aumids() {
        for a in ["QQMusic.exe", "qqmusic", "com.tencent.qqmusic", "qq_music"] {
            assert_eq!(LyricSource::from_aumid(a), Some(LyricSource::Qq), "aumid={a}");
        }
    }

    /// **AC-5.2**：非网易云/QQ 的来源必须返回 `None`（歌词区留空）。
    #[test]
    fn rejects_other_sources() {
        for a in [
            "Spotify.exe",
            "chrome.exe",
            "msedge.exe",
            "vlc.exe",
            "foobar2000.exe",
            "smtc-self-test.exe",
            "",
            "unknown",
        ] {
            assert_eq!(LyricSource::from_aumid(a), None, "aumid={a} 不该被认成歌词源");
        }
    }

    #[test]
    fn source_display_names() {
        assert_eq!(LyricSource::Netease.display_name(), "网易云音乐");
        assert_eq!(LyricSource::Qq.display_name(), "QQ 音乐");
    }

    #[test]
    fn source_for_aumid_is_public_alias() {
        assert_eq!(source_for_aumid("cloudmusic.exe"), Some(LyricSource::Netease));
    }

    // ---- QQ 歌词字段容错（qrc=0 真 bug）----

    /// 纯函数：只有 string 保留，number/bool/null/array/object 一律空串。
    #[test]
    fn loose_string_keeps_only_real_strings() {
        assert_eq!(loose_string_from_value(&serde_json::json!("base64==")), "base64==");
        assert_eq!(loose_string_from_value(&serde_json::json!("")), "");
        assert_eq!(loose_string_from_value(&serde_json::json!(0)), "");
        assert_eq!(loose_string_from_value(&serde_json::json!(123)), "");
        assert_eq!(loose_string_from_value(&serde_json::json!(true)), "");
        assert_eq!(loose_string_from_value(&serde_json::Value::Null), "");
        assert_eq!(loose_string_from_value(&serde_json::json!(["x"])), "");
    }

    /// **真实 QQ 响应形态**：`qrc` 是整数 0（抓包样本实测）。
    /// 这条测试在修复前会红：serde 报 `invalid type: integer 0, expected a string`，
    /// 整条响应 from_str 失败 → 歌词空白。
    #[test]
    fn qq_lyric_response_with_integer_qrc_deserializes() {
        // 结构照抄真实响应；lyric 是 base64("[00:01.00]hello\n")
        let payload = r#"{
            "code":0,
            "req":{
                "code":0,
                "data":{
                    "singerName":"",
                    "qrc":0,
                    "crypt":0,
                    "lyric":"WzAwOjAxLjAwXWhlbGxvCg==",
                    "trans":"",
                    "roma":""
                }
            }
        }"#;
        let env: QqLyricEnvelope = serde_json::from_str(payload).expect("qrc=0 不应让整条响应反序列化失败");
        let data = env.req.and_then(|r| r.data).expect("data 应存在");
        assert_eq!(data.qrc, "", "整数 qrc:0 应归一成空串（无加密歌词）");
        assert_eq!(decode_base64_lrc(&data.lyric), "[00:01.00]hello\n");
    }

    /// qrc 是真正的字符串时仍原样保留（将来 API 真返回 QRC 载荷不误伤）。
    #[test]
    fn qq_lyric_response_with_string_qrc_preserved() {
        let payload = r#"{"req":{"data":{"qrc":"V2FzIGVuY3J5cHRlZA==","lyric":"","trans":"","roma":""}}}"#;
        let env: QqLyricEnvelope = serde_json::from_str(payload).unwrap();
        let data = env.req.and_then(|r| r.data).unwrap();
        assert_eq!(data.qrc, "V2FzIGVuY3J5cHRlZA==");
    }

    // ---- base64 ----

    #[test]
    fn decodes_base64_lrc() {
        // 用 Python 生成的已知值：base64("[00:01.00]hi\n") = "WzAwOjAxLjAwXWhpCg=="
        let out = decode_base64_lrc("WzAwOjAxLjAwXWhpCg==");
        assert_eq!(out, "[00:01.00]hi\n");
    }

    #[test]
    fn empty_base64_is_empty_string() {
        assert_eq!(decode_base64_lrc(""), "");
        assert_eq!(decode_base64_lrc("   "), "");
    }

    #[test]
    fn invalid_base64_degrades_to_empty() {
        // 不应 panic，也不应返回垃圾
        assert_eq!(decode_base64_lrc("!!!not base64!!!"), "");
    }

    // ---- 对齐（纯逻辑）----

    #[test]
    fn align_maps_translations_by_time() {
        let mut base = parse("[00:01.00]one\n[00:05.00]two\n");
        let tr = align(&mut base, "[00:01.00]一\n[00:05.00]二\n");
        assert_eq!(tr, vec![Some("一".to_string()), Some("二".to_string())]);
    }

    #[test]
    fn align_leaves_missing_as_none() {
        let mut base = parse("[00:01.00]one\n[00:05.00]two\n");
        let tr = align(&mut base, "[00:05.00]二\n");
        assert_eq!(tr[0], None);
        assert_eq!(tr[1], Some("二".to_string()));
    }

    #[test]
    fn align_empty_translation_gives_all_none() {
        let mut base = parse("[00:01.00]a\n[00:02.00]b\n");
        let tr = align(&mut base, "");
        assert_eq!(tr, vec![None, None]);
    }

    #[test]
    fn align_tolerates_1ms_drift() {
        let mut base = parse("[00:01.00]a\n");
        let tr = align(&mut base, "[00:01.001]A\n");
        assert_eq!(tr[0], Some("A".to_string()));
    }

    /// 批次 1 第 14 项：译文/音译行不参与主歌词的署名/占位过滤。
    #[test]
    fn translation_looking_like_credit_or_placeholder_is_kept() {
        let mut base = parse("[00:01.00]真歌词\n");
        let tr = align(&mut base, "[00:01.00]作词：张三\n");
        assert_eq!(tr[0], Some("作词：张三".to_string()));

        let mut base2 = parse("[00:01.00]真歌词\n");
        let tr2 = align(&mut base2, "[00:01.00]暂无歌词\n");
        assert_eq!(tr2[0], Some("暂无歌词".to_string()));
    }

    /// 空行不该被匹配到译文（间奏没有歌词）。
    #[test]
    fn align_skips_blank_lines() {
        let mut base = parse("[00:01.00]a\n[00:05.00]\n");
        let tr = align(&mut base, "[00:05.00]不该出现\n");
        assert_eq!(tr[0], None);
        assert_eq!(tr[1], None, "空行不该有译文");
    }

    // ---- 超时常量 ----

    #[test]
    fn timeout_is_three_seconds() {
        assert_eq!(TIMEOUT, Duration::from_secs(3));
    }

    #[test]
    fn layer_ready() {
        assert_eq!(source_layer_ready(), SHORT_EDGE_EPX);
    }

    // ---- 批次 6：QRC / KRC 加密歌词接入 ----

    /// 测试用：合成 QRC 密文（明文 → zlib → 3DES-ECB → hex），与 `qrc::tests::encrypt_qrc` 同算法。
    ///
    /// **不是真样本** —— 只证明 `sources.rs` 的「识别 → 解密 → 行过滤 → 统一 Lyrics」接线自洽。
    fn encrypt_qrc_hex(plain: &str) -> String {
        use des::TdesEde3;
        use des::cipher::{BlockCipherEncrypt, KeyInit, array::Array};
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write;

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(plain.as_bytes()).unwrap();
        let mut data = enc.finish().unwrap();
        let rem = data.len() % 8;
        if rem != 0 {
            data.resize(data.len() + (8 - rem), 0);
        }
        let key = Array::try_from(&crate::qrc::QRC_KEY[..]).unwrap();
        let cipher = TdesEde3::new(&key);
        for chunk in data.as_chunks_mut::<8>().0 {
            let mut block = Array::try_from(&chunk[..]).unwrap();
            cipher.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
        }
        data.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn b64(s: &str) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
    }

    fn qq_data(qrc: &str, lyric: &str) -> QqLyricData {
        QqLyricData {
            lyric: lyric.to_string(),
            trans: String::new(),
            roma: String::new(),
            qrc: qrc.to_string(),
        }
    }

    const QRC_PLAIN_SAMPLE: &str = "[1000]天(0,300)黑(300,300)了(600,400)\n[3000]我(0,500)走(500,500)了(1000,300)\n";

    /// 网易云 `lrc.lyric` 是 QRC 密文 ⇒ 解出带逐字时间的主歌词。
    #[test]
    fn netease_encrypted_qrc_lrc_field_yields_word_timed_lyrics() {
        let hex = encrypt_qrc_hex(QRC_PLAIN_SAMPLE);
        let r = resp(200, Some(&hex));
        let got = result_from_lyric_resp_with(&r, "测试", 0.9, &LineFilterOptions::default())
            .expect("加密 QRC 应能解出可显示歌词");
        assert_eq!(got.lyrics.lines.len(), 2);
        assert_eq!(got.lyrics.lines[0].text, "天黑了");
        let w = got.lyrics.lines[0].words.as_ref().expect("QRC 必须保留逐字");
        assert_eq!(
            (w[0].start, w[2].end),
            (Duration::from_millis(1000), Duration::from_millis(2000))
        );
        assert_eq!(got.lyrics.lines[1].end, Duration::from_millis(4300));
        assert_eq!(got.line_decisions.len(), 2, "行过滤报告应与解码后的行一一对应");
    }

    /// 明文 QRC 直接放在 `lrc.lyric` 里也要认（不用非得加密）。
    #[test]
    fn netease_plain_qrc_in_lrc_field_is_recognized() {
        let r = resp(200, Some(QRC_PLAIN_SAMPLE));
        let got =
            result_from_lyric_resp_with(&r, "测试", 0.9, &LineFilterOptions::default()).expect("明文 QRC 应能解出");
        assert_eq!(got.lyrics.lines.len(), 2);
        assert!(got.lyrics.lines[0].words.is_some(), "明文 QRC 也带逐字");
    }

    /// **看起来是 QRC 密文却解不出来** ⇒ 不能把它当 LRC 显示；没有 YRC 时按没拿到歌词。
    #[test]
    fn netease_undecodable_qrc_cipher_without_yrc_returns_none() {
        let garbage = "00000000000000000000000000000000";
        let r = resp(200, Some(garbage));
        assert!(
            result_from_lyric_resp_with(&r, "测试", 0.9, &LineFilterOptions::default()).is_none(),
            "坏掉的 QRC 密文不能当普通 LRC 处理"
        );
    }

    /// 主歌词是坏密文、但同一响应带 YRC ⇒ 用 YRC 顶上（不当场判成无歌词）。
    #[test]
    fn netease_corrupt_qrc_falls_back_to_yrc() {
        let garbage = "00000000000000000000000000000000";
        let yrc = "[0,3000](0,600,0)天(600,600,0)黑\n[3000,2000](0,500,0)我(500,500,0)走\n";
        let r = resp_with_yrc(200, garbage, yrc);
        let got =
            result_from_lyric_resp_with(&r, "测试", 0.9, &LineFilterOptions::default()).expect("YRC 兜底应能给出歌词");
        assert_eq!(got.lyrics.lines.len(), 2);
        assert_eq!(got.lyrics.lines[0].text, "天黑");
        assert!(got.lyrics.lines[0].words.is_some());
    }

    /// 网易云：QRC 自己带逐字时，YRC 合并**不能覆盖**已有的 QRC 逐字时间轴。
    #[test]
    fn netease_qrc_words_are_not_overwritten_by_yrc_merge() {
        let hex = encrypt_qrc_hex(QRC_PLAIN_SAMPLE);
        let yrc = "[0,3000](0,100,0)天(100,100,0)黑(200,100,0)了\n[3000,2000](0,100,0)我(100,100,0)走(200,100,0)了\n";
        let r = resp_with_yrc(200, &hex, yrc);
        let got = result_from_lyric_resp_with(&r, "测试", 0.9, &LineFilterOptions::default()).unwrap();
        let w = got.lyrics.lines[0].words.as_ref().unwrap();
        assert_eq!(
            (w[0].start, w[2].end),
            (Duration::from_millis(1000), Duration::from_millis(2000))
        );
    }

    /// QQ：`qrc` 可解 ⇒ 优先于 `lyric`，并保留逐字。
    #[test]
    fn qq_prefers_qrc_payload_over_lyric() {
        let hex = encrypt_qrc_hex(QRC_PLAIN_SAMPLE);
        let data = qq_data(&hex, &b64("[00:01.00]行级歌词\n[00:03.00]第二行\n"));
        let (lyrics, report) = parse_qq_lyric_data(&data, &LineFilterOptions::default()).expect("qrc 应解码成功");
        assert_eq!(lyrics.lines.len(), 2);
        assert_eq!(lyrics.lines[0].text, "天黑了");
        assert!(lyrics.lines[0].words.is_some(), "QQ qrc 解出的逐字必须保留");
        assert_eq!(report.decisions.len(), 2);
    }

    /// QQ：`qrc` 是坏密文 ⇒ 回退 `lyric`（base64 LRC），且不 panic。
    #[test]
    fn qq_falls_back_to_base64_lyric_when_qrc_undecodable() {
        let garbage = "00000000000000000000000000000000";
        let data = qq_data(garbage, &b64("[00:01.00]行级歌词\n[00:03.00]第二行\n"));
        let (lyrics, _) = parse_qq_lyric_data(&data, &LineFilterOptions::default()).expect("应回退到 lyric 字段");
        assert_eq!(lyrics.lines.len(), 2);
        assert_eq!(lyrics.lines[0].text, "行级歌词");
        assert!(lyrics.lines[0].words.is_none(), "回退的是行级 LRC，不该凭空生成逐字");
    }

    /// QQ：`qrc` 坏密文且 `lyric` 为空 ⇒ NoMatch（绝不显示密文）。
    #[test]
    fn qq_rejects_when_qrc_undecodable_and_lyric_empty() {
        let garbage = "00000000000000000000000000000000";
        let data = qq_data(garbage, "");
        let err = parse_qq_lyric_data(&data, &LineFilterOptions::default()).expect_err("没有可显示歌词");
        assert!(matches!(err, SourceError::NoMatch), "应报 NoMatch，实际 {err:?}");
    }

    /// QQ：`lyric` 字段 base64 解出来本身就是明文 QRC ⇒ 也能识别出逐字。
    #[test]
    fn qq_recognizes_plain_qrc_inside_base64_lyric() {
        let data = qq_data("", &b64(QRC_PLAIN_SAMPLE));
        let (lyrics, _) = parse_qq_lyric_data(&data, &LineFilterOptions::default()).expect("明文 QRC 应被识别");
        assert_eq!(lyrics.lines.len(), 2);
        assert!(lyrics.lines[0].words.is_some());
    }

    /// QQ：`qrc` 可以是 `[krc:...]` 的 KRC 密文（`krc1` + XOR `0x6c` 的 base64）。
    #[test]
    fn qq_decodes_marked_krc_payload() {
        use base64::Engine;
        let krc_plain = "[1000,2000]<0,500,0>天<500,500,0>黑<1000,500,0>了\n[4000,1500]<0,700,0>我<700,800,0>走\n";
        let mut bytes = b"krc1".to_vec();
        bytes.extend(krc_plain.as_bytes().iter().map(|b| b ^ crate::krc::KRC_XOR_KEY));
        let marked = format!("[krc:{}]", base64::engine::general_purpose::STANDARD.encode(&bytes));
        let data = qq_data(&marked, "");
        let (lyrics, _) = parse_qq_lyric_data(&data, &LineFilterOptions::default()).expect("KRC 应解码成功");
        assert_eq!(lyrics.lines.len(), 2);
        assert_eq!(lyrics.lines[0].text, "天黑了");
        let w = lyrics.lines[0].words.as_ref().unwrap();
        assert_eq!(
            (w[0].start, w[2].end),
            (Duration::from_millis(1000), Duration::from_millis(2500))
        );
    }

    // ---- 网易云标题+歌手搜索：版本防护 / 行数闸 / 候选 id ----

    fn full_lyrics_fixture() -> String {
        let mut raw = String::new();
        for i in 1..=47 {
            raw.push_str(&format!("[00:{i:02}.00]第{i}句\n"));
        }
        raw
    }

    /// 真实搜索响应形态：首条是伴奏（id 111），原版（id 222）在第二条。
    /// 候选选择必须跳过伴奏、选中原版，并留下原版的 id 供后续取词/补时长。
    #[test]
    fn netease_search_candidates_prefer_original_over_earlier_accompaniment() {
        let payload = r#"{
            "result": {
                "songs": [
                    {"id": 111, "name": "爱似水仙(盛开在冬天的水仙) (伴奏)", "artists": [{"name": "李雨霏_晚饭"}]},
                    {"id": 222, "name": "爱似水仙(盛开在冬天的水仙)", "artists": [{"name": "李雨霏_晚饭"}]}
                ]
            }
        }"#;
        let search: NeSearch = serde_json::from_str(payload).expect("搜索响应应能反序列化");
        let songs = search.result.and_then(|r| r.songs).expect("应有 songs");
        let candidates: Vec<(String, String)> = songs
            .iter()
            .map(|s| {
                (
                    s.name.clone(),
                    s.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join("/"),
                )
            })
            .collect();
        let (idx, _) =
            best_candidate("爱似水仙(盛开在冬天的水仙)", "李雨霏_晚饭", &candidates).expect("应选中原版而非伴奏");
        assert_eq!(songs[idx].id, 222, "必须选中后面的原版候选");
        assert!(!has_version_marker(&songs[idx].name));
        // 仅伴奏可选时没有合格候选（调用方会得到 NoMatch，稍后重试）。
        assert!(best_candidate("爱似水仙(盛开在冬天的水仙)", "李雨霏_晚饭", &candidates[..1]).is_none());
    }

    /// 一行伴奏结果（实测《爱似水仙》伴奏 `lines=1`）不得作为最终命中：
    /// 必须是可重试的 `NoMatch`（worker 会变成 `no_lyrics_confirmed=false`）。
    #[test]
    fn search_hit_with_one_accompaniment_line_is_rejected_as_retryable() {
        let one_line = FetchResult {
            lyrics: parse("[00:00.00]纯音乐，请欣赏\n"),
            ..Default::default()
        };
        let err = finalize_search_hit(
            "爱似水仙(盛开在冬天的水仙)",
            111,
            "爱似水仙(盛开在冬天的水仙) (伴奏)",
            one_line,
        )
        .expect_err("一行伴奏不得作为最终命中");
        assert!(
            matches!(err, SourceError::NoMatch),
            "应返回可重试的 NoMatch，实际 {err:?}"
        );

        // 请求标题本身带版本标记时，一行提示是合法结果。
        let one_line = FetchResult {
            lyrics: parse("[00:00.00]纯音乐，请欣赏\n"),
            ..Default::default()
        };
        let ok = finalize_search_hit("爱似水仙 (伴奏)", 111, "爱似水仙 (伴奏)", one_line)
            .expect("标题本身要求伴奏版本时一行纯音乐提示应允许");
        assert_eq!(ok.netease_song_id.as_deref(), Some("111"));
    }

    /// 47 行原版通过行数闸，并携带候选网易云 id（worker 用它补查时长）。
    #[test]
    fn search_hit_with_full_original_lyrics_carries_candidate_song_id_for_duration() {
        let full = FetchResult {
            lyrics: parse(&full_lyrics_fixture()),
            ..Default::default()
        };
        let got = finalize_search_hit("爱似水仙(盛开在冬天的水仙)", 222, "爱似水仙(盛开在冬天的水仙)", full)
            .expect("47 行原版应被采用");
        assert_eq!(got.lyrics.lines.iter().filter(|l| !l.is_blank()).count(), 47);
        assert_eq!(
            got.netease_song_id.as_deref(),
            Some("222"),
            "搜索命中必须带上候选网易云 id，供 worker 补查时长"
        );
    }

    /// 行数闸只数非空行，并钉住「明显过少」的边界（普通标题至少 3 个非空行）。
    #[test]
    fn search_plausibility_counts_only_nonblank_lines() {
        let mostly_blank = parse("[00:00.00]\n[00:02.00]\n[00:04.00]\n[00:05.00]纯音乐，请欣赏\n");
        assert!(
            !search_lyrics_is_plausible("晴天", &mostly_blank),
            "空时间戳行不能凑行数：4 条时间戳只有 1 个非空行"
        );
        assert!(!search_lyrics_is_plausible(
            "晴天",
            &parse("[00:01.00]一\n[00:02.00]二\n")
        ));
        assert!(search_lyrics_is_plausible(
            "晴天",
            &parse("[00:01.00]一\n[00:02.00]二\n[00:03.00]三\n")
        ));
        // 标题本身带版本标记时不套行数下限。
        assert!(search_lyrics_is_plausible(
            "Song (Instrumental)",
            &parse("[00:00.00]纯音乐，请欣赏\n")
        ));
    }

    #[test]
    fn word_level_companions_and_roma_are_aligned_with_tolerance() {
        let resp = NeLyricResp {
            code: 200,
            lrc: Some(NeLyricField {
                lyric: "[00:01.00]君のことが好き\n[00:05.00]ありがとう\n".into(),
            }),
            tlyric: Some(NeLyricField {
                lyric: "[00:01.00]旧译文\n[00:05.00]旧译文2\n".into(),
            }),
            romalrc: Some(NeLyricField {
                lyric: "[00:01.00]行级罗马音\n[00:05.00]行级罗马音2\n".into(),
            }),
            ytlrc: Some(NeLyricField {
                lyric: "[00:00.80]逐字译文\n[00:04.80]逐字译文2\n".into(),
            }),
            yromalrc: Some(NeLyricField {
                lyric: "[00:00.80]逐字罗马音\n[00:04.80]逐字罗马音2\n".into(),
            }),
            yrc: None,
        };
        let got = result_from_lyric_resp(&resp, "t", 1.0).unwrap();
        assert_eq!(
            got.translations[0].as_deref(),
            Some("逐字译文"),
            "ytlrc 优先且 500ms 容差对齐"
        );
        assert_eq!(
            got.romanizations[0].as_deref(),
            Some("逐字罗马音"),
            "yromalrc 优先且 500ms 容差对齐"
        );

        let fallback = NeLyricResp {
            ytlrc: None,
            yromalrc: None,
            ..resp
        };
        let got = result_from_lyric_resp(&fallback, "t", 1.0).unwrap();
        assert_eq!(got.translations[0].as_deref(), Some("旧译文"), "ytlrc 缺失回落 tlyric");
        assert_eq!(
            got.romanizations[0].as_deref(),
            Some("行级罗马音"),
            "yromalrc 缺失回落 romalrc"
        );
    }
}
