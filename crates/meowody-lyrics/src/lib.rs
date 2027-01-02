// SPDX-License-Identifier: GPL-3.0-only
//! meowody-lyrics —— 歌词解析 / 检索 / 呈现选择（M7）。
//!
//! # 范围（需求 §4 FR-5 + §2.4）
//!
//! | 模块 | 内容 |
//! |---|---|
//! | [`lrc`] | LRC 逐字符状态机（移植 Lyricify 的算法） |
//! | [`multilingual`] | §2.4 的 L1（翻译行）/ L2（音译行）/ L4（假名标注过滤） |
//! | [`convert`] | §2.4 L3 繁简转换（opencc-jieba-rs + 后台线程 + 有界缓存） |
//! | [`encrypted`] | 加密 / 特殊编码载荷（QRC / KRC）的统一识别与解码（批次 6） |
//! | [`qrc`] / [`krc`] | QQ QRC、酷狗 KRC 的解密与逐字解析（批次 6，合成样本验证） |
//! | [`match`] | 标题 + 艺术家的严格匹配打分（宁漏配不误配） |
//! | [`sources`] | 网易云 / QQ 的检索实现（唯一使用 `reqwest` 的地方） |
//! | [`worker`] | tokio runtime + 有界通道，检索永不在 UI 线程 |
//!
//! # 分层（AC-L5：纯文本对，不依赖网络/UI）
//!
//! [`lrc`] / [`multilingual`] / [`match`] 全部是纯函数，单测覆盖。
//! 只有 [`sources`] 与 [`worker`] 碰网络，且它们不参与「输入输出纯文本对」的断言。
//!
//! # 依赖边界（AC-NF7.6）
//!
//! 本 crate 是**唯一**允许依赖 `reqwest` 的地方。
//! `meowody-core` / `win` / `render` / `media` / `audio` 的依赖图里出现 `reqwest` 即为架构违规。
//!
//! 也**不依赖** `meowody-render`：本层只吐纯文本，排版与上屏在渲染层。

/// AF-Desktop `af-lyrics`（commit `4551aff`）的纯逻辑移植：统一时间轴文档模型、编码/容器、
/// SRT/ASS/TTML/Lyricify 解析、内容分类、相似度/在线元数据、仲裁、调度、本地库与在线源纯解析。
/// 只做移植，不含网络/UI；文件头保留 SPDX 与来源标注（GPL-3.0-only）。
pub mod af_lyrics;
pub mod convert;
/// 歌词升级 L6：取词诊断契约（Snapshot/State/SourceTestResult）与本地中文诊断文本渲染。
pub mod diagnostics;
/// 统一歌词文档引擎：AF 纯逻辑库 → Meowody `Lyrics` 模型的桥接（格式/编码/容器/内容分类）。
pub mod document;
/// 加密 / 特殊编码歌词载荷的统一识别与解码（批次 6：QRC / KRC）。
pub mod encrypted;
/// QQ 音乐 KRC 解密与逐字解析（批次 6）。
pub mod krc;
/// 署名 / 占位行识别与过滤（批次 1）。
pub mod line_filter;
pub mod lrc;
pub mod r#match;
pub mod multilingual;
/// 在线歌词源（QQ / 酷狗 / 汽水）匿名端点实现（歌词升级 L2）。
pub(crate) mod online;
/// 歌词升级 L2/L3：多源取词协调器（提前收口/逐字优先/本地兜底/渐进发布回调）。
pub(crate) mod pipeline;
/// QQ 音乐 QRC 解密与逐字解析。
///
/// 批次 6 已接入 `sources.rs`；因拿不到真实 QRC 载荷，用合成密文往返验证
/// （见模块文档的「验证边界」）。
pub mod qrc;
/// 歌词升级 L6：检索状态机（`af_lyrics::retrieval::Retrieval`）的 JSON fixture 确定性回放。
pub mod retrieval_replay;
pub mod sources;
pub mod worker;

pub use af_lyrics::retrieval::retry_delay_ms;
pub use convert::{ChineseConversion, ChineseConverter};
pub use document::{
    ParsedLyrics, parse_bytes as parse_lyrics_bytes, parse_local_bytes, parse_text as parse_lyrics_text,
};
pub use encrypted::{DecodedSpecialLyrics, SpecialPayloadError, SpecialPayloadKind, decode_special_payload};
pub use line_filter::{
    LineDecision, LineDecisionKind, LineFilterOptions, LineFilterReport, apply_line_filters, is_credit_line,
    is_instrumental_prompt, is_placeholder_line,
};
pub use lrc::{Line, Lyrics, parse, parse_raw, parse_with_options, parse_yrc, parse_yrc_with_options};
pub use r#match::{MATCH_THRESHOLD, MatchScore, normalize_title, score_candidate};
use meowody_core::SHORT_EDGE_EPX;
pub use multilingual::{
    LineVariants, SecondaryOrder, SecondarySource, StripResult, contains_kana, filter_display_text, is_kana,
    select_secondary, strip_all_bracket_annotations, strip_annotations,
};
pub use sources::{LyricSource, LyricsQuery, SourceError, fetch_lyrics, source_for_aumid};
pub use worker::{LyricsRequest, LyricsWorker, WorkerHandle};

/// 歌词层领到的基准值：必须是 `meowody-core` 的唯一定义（`SHORT_EDGE_EPX`）。
pub fn lyrics_layer_ready() -> i32 {
    SHORT_EDGE_EPX
}

/// 一次检索的完整结果（检索 + 解析 + 多语言合并后的成品）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LyricsBundle {
    /// 原文（含每行的译文/音译，用 [`LineVariants`] 取值）。
    pub lyrics: Lyrics,
    /// 每行的译文（与 `lyrics.lines` 等长时按索引对应；否则为空）。
    pub translations: Vec<Option<String>>,
    /// 每行的音译（同上）。
    pub romanizations: Vec<Option<String>>,
    /// 命中的来源。
    pub source: Option<LyricSource>,
    /// 命中的曲目标题（诊断用，AC-NF5.1）。
    pub matched_title: String,
    /// 匹配得分（诊断用）。
    pub score: f32,
    /// 曲目总时长（毫秒，0 = 未知）。
    ///
    /// # 为什么时长跟着歌词一起回来
    ///
    /// 网易云不往 SMTC 报 `EndTime`（恒 0），所以主程序自己拿不到总长。
    /// 而按 `songId` 查曲目详情能拿到它，并且**与查歌词是同一次检索的机会**
    /// （同一个 songId、同一个源）。放在歌词包里一起回传，主程序不必再开一条通道、
    /// 也不必为「刚切歌时先有时长后没有」这种中间态做特判。
    pub duration_ms: u64,
    /// 这份歌词**属于哪首歌**（检索时用的曲目身份）。
    ///
    /// # 为什么必须有
    ///
    /// 检索在后台线程跑（实测网易云单次 300 ms ~ 3 s），而用户切歌只要一下。
    /// 没有身份标记时，主线程拿到什么就显示什么 —— 结果是
    /// **界面上的歌词滞后于正在播放的歌**（实测滞后一整首：界面在放 A 的歌词，
    /// 而 B 已经播了 4 分钟，直到 C 切进来才被 A 的结果顶掉）。
    ///
    /// 加了它，主线程就能丢弃「不属于当前曲目」的迟到结果，
    /// 而不是把上一首的歌词贴到这一首上。
    pub identity: TrackIdentity,
    /// 这次检索是否**已经定性**：源站明确表示「这首没有歌词」。
    ///
    /// # 为什么主线程需要知道这个
    ///
    /// 主线程有一条重试策略：「同一首歌、但 `!has_lyrics()` ⇒ 过 10 秒再试一次」，
    /// 用来兜住网络抖动 / 源站限流。但那套策略的前提是「没拿到 ≠ 没有」。
    ///
    /// 真机上「有」这一类曲目：`3433796240` 三个端点上全都没有带时间轴的歌词
    /// （只有 3 行制作人员），但每次检索都「成功」返回。于是主线程看到
    /// `!has_lyrics()`、认定是失败，**每 10 秒重试一次直到这首播完**，
    /// 每次还多打一到两个 HTTP 请求。实测 `1945303945` 连试 13 次、跨 2 分多钟。
    ///
    /// 有了这个标记，主线程就能把「确认没有」与「暂时没取到」分开：
    /// 前者不重试，后者照常重试。
    pub no_lyrics_confirmed: bool,
    /// 逐行判定（包含被过滤的行，供诊断页显示「被过滤 / 被保留」）。
    pub line_decisions: Vec<LineDecision>,
    /// 内容五态分类（正文 / 仅署名 / 纯音乐 / 确认无歌词 / 缺失）。
    pub content: crate::af_lyrics::Content,
    /// 是否含逐字时间轴（逐字源才有）。
    pub has_word_timing: bool,
    /// 主歌词格式（诊断用）。
    pub format: Option<crate::af_lyrics::Format>,
    /// 是否是渐进发布的临时结果（歌词升级 L3）：临时结果不写入无歌词缓存、
    /// 不结算重试失败计数，等最终包到达再原地升级。
    pub provisional: bool,
}

/// 一次检索所对应的曲目身份（用于把**异步结果**与**当前曲目**对上）。
///
/// # 判据的组合方式
///
/// 优先比 `netease_song_id`：它对网易云是唯一主键，同名不同版本（原版/Live/伴奏）
/// 也能分开。没有 songId 时（别的播放器、或 elog 还没写出第一首）退回
/// 「标题 + 艺术家」——那是这个软件在拿不到强主键时唯一能用的弱主键。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackIdentity {
    /// 网易云曲目 ID（`None` = 这个源没有强主键）。
    pub netease_song_id: Option<String>,
    /// 标题（已 trim + 小写，便于比较）。
    pub title: String,
    /// 艺术家（同上）。
    pub artist: String,
}

impl TrackIdentity {
    /// 从请求字段构造。
    pub fn new(netease_song_id: Option<String>, title: &str, artist: &str) -> Self {
        Self {
            netease_song_id: netease_song_id.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()),
            title: title.trim().to_lowercase(),
            artist: artist.trim().to_lowercase(),
        }
    }

    /// 这份结果是否属于「当前正在播放的这首歌」。
    ///
    /// # 为什么两边都有 songId 时必须比 songId，而不是「也允许标题相同」
    ///
    /// 标题会重名，而且**网易云在切歌瞬间会短暂报上一首的标题**
    /// （元数据比实际播放晚一个心跳）。若在 songId 两边都有时还退让到标题，
    /// 那个短暂的旧标题窗口就会把上一首的歌词又放进来。
    /// 所以：有强主键就只认强主键。
    pub fn matches(&self, current: &Self) -> bool {
        match (&self.netease_song_id, &current.netease_song_id) {
            (Some(a), Some(b)) => a == b,
            // 一边有强主键、另一边没有 ⇒ 无法确认是同一首，按「不是」处理。
            // 宁可让用户短暂看不到歌词，也不能显示错的歌词。
            (Some(_), None) | (None, Some(_)) => false,
            (None, None) => self.title == current.title && self.artist == current.artist,
        }
    }
}

impl LyricsBundle {
    /// 是否真的拿到歌词。
    pub fn has_lyrics(&self) -> bool {
        !self.lyrics.is_empty()
    }

    /// 这次结果是否值得**重试**。
    ///
    /// 只有「什么都没有、而且不是源站确认的无歌词」才值得再试一次。
    /// 「确认没有」重试一万次也还是那样，纯属白烧流量。
    ///
    /// # 为什么单独抽成一个方法
    ///
    /// 判据要同时看两个字段（`has_lyrics` 与 `no_lyrics_confirmed`），
    /// 写散在主线程里迟早会漏掉一半。抽出来之后 `poll_lyrics` 只有一处调用点，
    /// 测试也能直接断言「确认无歌词不该重试」这个行为本身。
    pub fn wants_retry(&self) -> bool {
        !self.has_lyrics() && !self.no_lyrics_confirmed
    }

    /// 组装某一行的 [`LineVariants`]（给 [`select_secondary`] 用）。
    pub fn variants_at(&self, at: std::time::Duration) -> LineVariants {
        let (cur, next) = self.lyrics.current_and_next(at);
        let idx = self.lyrics.index_at(at);
        let pick = |v: &Vec<Option<String>>| idx.and_then(|i| v.get(i).cloned()).flatten();
        LineVariants {
            current: cur.map(|l| l.text.clone()),
            next: next.map(|l| l.text.clone()),
            translation: pick(&self.translations),
            romanization: pick(&self.romanizations),
        }
    }

    /// 歌词升级 L4：第二行（伴随文本）候选列表。
    ///
    /// - `keep_translation_with_romanization = true`（配置 `[lyrics.bilingual]`）时，伴随译文与
    ///   伴随音译作为**相互独立**的行同时保留：先按 `order` 取首选来源（语言自适应），再把另一个
    ///   存在的译/音来源追加为次候选（不丢弃、不合并成一行文本）。
    /// - `false` 时退回旧行为：只返回按 `order` 选中的那一个来源。
    ///
    /// 任务栏只有「当前行 + 第二行」两个槽位，渲染层消费首选候选；独立行集合保留给布局允许时的
    /// 扩展，以及诊断页展示「译文=有 / 音译=有」。空串/纯空白不算存在。
    pub fn secondary_candidates(
        &self,
        at: std::time::Duration,
        order: &SecondaryOrder,
        keep_translation_with_romanization: bool,
    ) -> Vec<(SecondarySource, String)> {
        let variants = self.variants_at(at);
        let mut out: Vec<(SecondarySource, String)> = Vec::new();
        if let Some((src, text)) = select_secondary(&variants, order) {
            out.push((src, text.to_owned()));
        }
        if keep_translation_with_romanization {
            // 译文与音译并存：把首选之外的另一个伴随来源补成独立候选行。
            for src in [SecondarySource::Translation, SecondarySource::Romanization] {
                if out.iter().any(|(existing, _)| *existing == src) {
                    continue;
                }
                if let Some(text) = variants.get(src) {
                    out.push((src, text.to_owned()));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn lyrics_layer_uses_core_constants() {
        assert_eq!(lyrics_layer_ready(), meowody_core::SHORT_EDGE_EPX);
    }

    #[test]
    fn empty_bundle_has_no_lyrics() {
        let b = LyricsBundle::default();
        assert!(!b.has_lyrics());
        assert!(!b.variants_at(Duration::from_secs(1)).next.is_some());
    }

    // ---- 该不该重试（「重试风暴」的判据）----

    /// 空结果、且没有定性 ⇒ **要**重试（网络抖动可能只是这一次失败）。
    #[test]
    fn unconfirmed_empty_wants_retry() {
        let b = LyricsBundle::default();
        assert!(!b.has_lyrics());
        assert!(!b.no_lyrics_confirmed);
        assert!(b.wants_retry());
    }

    /// **本段修掉的核心缺陷**：源站确认「这首没有歌词」⇒ **不要**重试。
    ///
    /// 证伪方式：把 `wants_retry` 改成 `!self.has_lyrics()`（也就是修之前的判据）
    /// ⇒ 本测试立刻失败。
    #[test]
    fn confirmed_no_lyrics_does_not_want_retry() {
        let b = LyricsBundle {
            no_lyrics_confirmed: true,
            ..Default::default()
        };
        assert!(!b.has_lyrics());
        assert!(!b.wants_retry(), "确认没歌词还重试就是白烧流量");
    }

    /// 真有歌词时当然不重试（无论有无定性标记）。
    #[test]
    fn bundle_with_lyrics_does_not_want_retry() {
        let b = LyricsBundle {
            lyrics: lrc::parse("[00:01.00]one\n"),
            no_lyrics_confirmed: false,
            ..Default::default()
        };
        assert!(b.has_lyrics());
        assert!(!b.wants_retry());
    }

    #[test]
    fn bundle_variants_uses_index_wise_translations() {
        let b = LyricsBundle {
            lyrics: lrc::parse("[00:01.00]one\n[00:05.00]two\n"),
            translations: vec![Some("一".into()), Some("二".into())],
            ..Default::default()
        };
        let v = b.variants_at(Duration::from_millis(5500));
        assert_eq!(v.current.as_deref(), Some("two"));
        assert_eq!(v.translation.as_deref(), Some("二"));
        assert!(v.next.is_none());
    }

    #[test]
    fn bundle_variants_tolerates_short_translation_vec() {
        let b = LyricsBundle {
            lyrics: lrc::parse("[00:01.00]one\n[00:05.00]two\n"),
            translations: vec![Some("一".into())], // 少一项
            ..Default::default()
        };
        let v = b.variants_at(Duration::from_millis(5500));
        assert_eq!(v.current.as_deref(), Some("two"));
        assert!(v.translation.is_none(), "缺失的翻译必须是 None，不能 panic");
    }

    #[test]
    fn secondary_candidates_keep_translation_and_romanization_as_independent_lines() {
        let b = LyricsBundle {
            lyrics: lrc::parse("[00:01.00]君のことが好き\n[00:03.00]next\n"),
            translations: vec![Some("我喜欢你".into()), None],
            romanizations: vec![Some("kimi no koto ga suki".into()), None],
            ..Default::default()
        };
        let at = Duration::from_millis(1500);
        let order = SecondaryOrder::for_text("君のことが好き");
        // 并存开启：首选译文，音译仍作为独立候选保留。
        let both = b.secondary_candidates(at, &order, true);
        assert_eq!(both[0].0, SecondarySource::Translation);
        assert_eq!(both[0].1, "我喜欢你");
        assert!(
            both.iter()
                .any(|(src, text)| *src == SecondarySource::Romanization && text == "kimi no koto ga suki")
        );
        // 并存关闭：旧行为只选一个来源。
        let single = b.secondary_candidates(at, &order, false);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].0, SecondarySource::Translation);
        // 只有音译时不会凭空造出译文。
        let only_roma = LyricsBundle {
            lyrics: lrc::parse("[00:01.00]君のことが好き\n"),
            romanizations: vec![Some("kimi no koto ga suki".into())],
            ..Default::default()
        };
        let out = only_roma.secondary_candidates(at, &order, true);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, SecondarySource::Romanization);
    }
    // ---- 曲目身份判定（「歌词是上一首的」根因）----

    fn id(sid: Option<&str>, title: &str, artist: &str) -> TrackIdentity {
        TrackIdentity::new(sid.map(|s| s.to_owned()), title, artist)
    }

    /// **核心场景**：songId 不同 ⇒ 不是同一首。
    ///
    /// 这就是用户报的那个 bug：界面在放 A 的歌词，实际在播 B。
    /// 如果这里返回 `true`，迟到的 A 的歌词就会被贴到 B 上。
    #[test]
    fn different_song_ids_do_not_match() {
        let stale = id(Some("2032201541"), "该怎么办", "TC");
        let current = id(Some("1854142292"), "写你成歌", "王雨桐");
        assert!(!stale.matches(&current));
    }

    /// 同一个 songId ⇒ 匹配（哪怕标题因为切歌瞬间的滞后而对不上）。
    #[test]
    fn same_song_id_matches_even_if_title_differs() {
        let a = id(Some("1854142292"), "写你成歌", "王雨桐");
        let b = id(Some("1854142292"), "爱是雪地写诗", "窝窝");
        assert!(a.matches(&b), "songId 是强主键，标题不一致也必须认");
    }

    /// 两边都有 songId 时**只看** songId：同名不同版本也不会混淆。
    #[test]
    fn same_title_but_different_song_ids_do_not_match() {
        let a = id(Some("111"), "晴天", "周杰伦");
        let b = id(Some("222"), "晴天", "周杰伦");
        assert!(!a.matches(&b), "同名不同版本必须靠 songId 分开");
    }

    /// 一边有 songId、另一边没有 ⇒ 无法确认，按「不是」处理。
    #[test]
    fn half_known_song_id_does_not_match() {
        let a = id(Some("111"), "晴天", "周杰伦");
        let b = id(None, "晴天", "周杰伦");
        assert!(!a.matches(&b));
        assert!(!b.matches(&a));
    }

    /// 两边都没有 songId（非网易云源）⇒ 退回标题+艺术家。
    #[test]
    fn falls_back_to_title_and_artist_without_song_id() {
        let a = id(None, "晴天", "周杰伦");
        let b = id(None, "晴天", "周杰伦");
        assert!(a.matches(&b));
        let c = id(None, "晴天", "别人");
        assert!(!a.matches(&c), "艺术家不同必须判成不同曲目");
        let d = id(None, "雨天", "周杰伦");
        assert!(!a.matches(&d), "标题不同必须判成不同曲目");
    }

    /// 构造时做归一化：去空白、忽略大小写。
    #[test]
    fn identity_is_normalized() {
        let a = id(Some("  111  "), "  晴天 ", " 周杰伦 ");
        let b = id(Some("111"), "晴天", "周杰伦");
        assert_eq!(a, b);
        assert_eq!(a.netease_song_id.as_deref(), Some("111"));
    }

    /// 空白 songId 要当成「没有」而不是「有个空字符串」（否则永远匹配不上）。
    #[test]
    fn blank_song_id_is_treated_as_none() {
        let a = id(Some("   "), "晴天", "周杰伦");
        assert_eq!(a.netease_song_id, None);
        let b = id(None, "晴天", "周杰伦");
        assert!(a.matches(&b), "空 songId 与无 songId 是同一情形");
    }
}
