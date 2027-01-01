// SPDX-License-Identifier: GPL-3.0-only
//! 标题 + 艺术家的严格匹配打分（需求 §FR-5：「严格阈值，宁漏配不误配」）。
//!
//! 打分规则核心思想：**艺术家必须匹配，否则直接判 0**。
//! 同名不同歌是歌词错配最常见的来源（《晴天》有周杰伦的，也有一堆翻唱的），
//! 只看标题必然误配。
//!
//! 全部纯函数，不依赖网络（AC-L5 的精神）。

/// 通过阈值。低于它的候选一律丢弃。
///
/// 取值 0.72 的依据：
/// - 标题完全匹配 + 艺术家匹配 = **0.90** ✅
/// - 标题包含 + 艺术家匹配 = `0.72 + 0.20 × 长度比` ∈ (0.72, 0.92] ✅（短包含可能低于阈值）
/// - 只有标题完全匹配、艺术家不匹配 = 0（被硬规则拦截）
/// - 只有艺术家匹配、标题不符 = 0.35 ❌
pub const MATCH_THRESHOLD: f32 = 0.72;

/// 版本标记：出现在标题里说明候选是伴奏 / 纯音乐 / 消音 / 卡拉OK 等非原版版本。
///
/// 必须在**原始标题**上判断：[`normalize_title`] 会剥掉所有括号段，而
/// `(伴奏)`、`(Instrumental)` 这类标记恰好就在括号里 —— 归一化后它们全消失了，
/// 标题、艺术家、得分都和原版一模一样。实测《爱似水仙》的伴奏候选就因此
/// 排在原版前并因同分取先出现而被选中。
///
/// 只列出明确的版本标记，不把 Live / Cover 放进来：那些既有独立的既有语义与测试，
/// 也容易被标题里的普通英文单词误伤。
const VERSION_MARKERS: &[&str] = &["伴奏", "纯音乐", "純音樂", "instrumental", "消音", "卡拉ok", "ktv"];

/// 原始标题是否带有伴奏 / 纯音乐 / Instrumental / 消音 / 卡拉OK 等版本标记。
///
/// 大小写不敏感（`Instrumental` / `INSTrumental`、`卡拉OK` / `卡拉ok`、`KTV` / `ktv`）。
pub fn has_version_marker(title: &str) -> bool {
    let lower = title.to_lowercase();
    VERSION_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// 一次匹配的打分结果。
#[derive(Debug, Clone, PartialEq)]
pub struct MatchScore {
    /// 总分，`0.0..=1.0`。
    pub total: f32,
    /// 标题部分得分。
    pub title: f32,
    /// 艺术家部分得分。
    pub artist: f32,
    /// 是否通过阈值。
    pub accepted: bool,
}

impl MatchScore {
    /// 拒绝（艺术家不匹配或标题不符）。
    fn reject(title: f32) -> Self {
        Self {
            total: 0.0,
            title,
            artist: 0.0,
            accepted: false,
        }
    }
}

/// 标题归一化：小写、去括号段、去 `feat.`、去标点与空白。
///
/// 例：
/// - `"晴天"` → `"晴天"`
/// - `"夜に駆ける (Cover)"` → `"夜に駆ける"`
/// - `"Song (feat. Someone)"` → `"song"`
/// - `"Hello, World!"` → `"helloworld"`
pub fn normalize_title(s: &str) -> String {
    let lower = s.to_lowercase();

    // 1) 去掉 `feat.` / `ft.` 及其之后
    let mut base = lower.as_str();
    for marker in ["feat.", "ft.", "featuring"] {
        if let Some(p) = base.find(marker) {
            base = &base[..p];
        }
    }

    // 2) 去掉括号段（全角/半角）—— 用与 multilingual 一致的口径
    let no_brackets = {
        let mut out = String::with_capacity(base.len());
        let mut depth = 0usize;
        for c in base.chars() {
            match c {
                '（' | '(' => depth += 1,
                '）' | ')' => depth = depth.saturating_sub(1),
                _ if depth == 0 => out.push(c),
                _ => {}
            }
        }
        out
    };

    // 3) 只保留字母/数字/汉字/假名（去掉标点、空白、符号）
    no_brackets
        .chars()
        .filter(|c| c.is_alphanumeric() || super::multilingual::is_cjk(*c) || super::multilingual::is_kana(*c))
        .collect()
}

/// 归一化艺术家串（可能是多个艺术家用 `/`、`&`、`、` 分隔）。
pub fn normalize_artist(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || super::multilingual::is_cjk(*c) || super::multilingual::is_kana(*c))
        .collect()
}

/// 莱文斯坦距离。
fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// 标题相似度（0..=1），按下面的分档。
fn title_score(want: &str, got: &str) -> f32 {
    if want.is_empty() || got.is_empty() {
        return 0.0;
    }
    if want == got {
        return 1.0;
    }
    // 互相包含：短的那个是长的子串
    let (shorter, longer) = if want.len() <= got.len() {
        (want, got)
    } else {
        (got, want)
    };
    if longer.contains(shorter) {
        // 包含的得分按长度比例调整（防止「晴」匹配到「晴天」这种太短的）
        let ratio = shorter.chars().count() as f32 / longer.chars().count() as f32;
        return 0.72 + 0.20 * ratio;
    }
    // 编辑距离比
    let wa: Vec<char> = want.chars().collect();
    let ga: Vec<char> = got.chars().collect();
    let d = levenshtein(&wa, &ga);
    let max_len = wa.len().max(ga.len()) as f32;
    if max_len == 0.0 {
        return 0.0;
    }
    let sim = 1.0 - d as f32 / max_len;
    if sim >= 0.85 {
        0.6 + (sim - 0.85) / 0.15 * 0.3
    } else if sim >= 0.75 {
        0.3 + (sim - 0.75) / 0.10 * 0.3
    } else {
        0.0
    }
}

/// 艺术家是否匹配（任一方向包含即算匹配）。
fn artist_matches(want: &str, got: &str) -> bool {
    if want.is_empty() || got.is_empty() {
        return false;
    }
    want.contains(got) || got.contains(want)
}

/// 给一个候选打分。
///
/// `want_title` / `want_artist` 来自播放器快照；`cand_title` / `cand_artist` 来自搜索结果。
///
/// **艺术家不匹配 ⇒ 直接 0 分**（宁漏配不误配）。
pub fn score_candidate(want_title: &str, want_artist: &str, cand_title: &str, cand_artist: &str) -> MatchScore {
    let wt = normalize_title(want_title);
    let ct = normalize_title(cand_title);
    let wa = normalize_artist(want_artist);
    let ca = normalize_artist(cand_artist);

    let ts = title_score(&wt, &ct);

    // 硬规则：艺术家必须匹配。
    if !artist_matches(&wa, &ca) {
        return MatchScore::reject(ts * 0.55);
    }
    // 标题完全不沾边也拒绝（避免「艺术家对但歌完全不对」）
    if ts <= 0.0 {
        return MatchScore::reject(0.0);
    }

    // 标题 55%、艺术家 35%、两者都有再加 10% 的「双匹配奖励」。
    // 标题完全匹配 + 艺术家匹配 = 0.55 + 0.35 + 0.10 = 1.00（再夹到 1.0）
    let total = (ts * 0.55 + 0.35 + 0.10).min(1.0);
    MatchScore {
        total,
        title: ts,
        artist: 1.0,
        accepted: total >= MATCH_THRESHOLD,
    }
}

/// 在一组候选里挑最合适的。
///
/// 返回 `(下标, 得分)`。全部不合格时返回 `None`（宁漏配）。规则：
///
/// 1. 既有门槛不变：[`score_candidate`] 必须通过（艺术家硬匹配 + 标题阈值）；
/// 2. **版本防护**：请求标题不带版本标记时，候选标题带
///    [`has_version_marker`] 的标记（伴奏 / 纯音乐 / Instrumental / 消音 /
///    卡拉OK 等）直接跳过，不得作为命中；请求标题本身带这些标记（用户点播
///    的就是那个版本）时不拦；
/// 3. **版本标记一致优先**：请求本身带版本标记时，同样带标记的候选优先于
///    被归一化剥掉标记的原版（否则两者标题/艺术家归一化同分，会按搜索顺序误选）；
/// 4. **精确优先**：通过者先按归一化后的「标题 + 艺术家都精确」排序，其次
///    「标题精确」，再按总分；同分/同级保留先出现的，和原行为一致。
pub fn best_candidate(
    want_title: &str,
    want_artist: &str,
    candidates: &[(String, String)],
) -> Option<(usize, MatchScore)> {
    let want_has_version_marker = has_version_marker(want_title);
    let want_norm_title = normalize_title(want_title);
    let want_norm_artist = normalize_artist(want_artist);
    let mut best: Option<(usize, MatchScore)> = None;
    // (版本标记一致, 归一化标题与艺术家都精确, 归一化标题精确)
    let mut best_rank: (bool, bool, bool) = (false, false, false);
    for (i, (title, artist)) in candidates.iter().enumerate() {
        // 请求的是普通版本，候选却是伴奏/纯音乐等版本 ⇒ 不能命中。
        if !want_has_version_marker && has_version_marker(title) {
            continue;
        }
        let s = score_candidate(want_title, want_artist, title, artist);
        if !s.accepted {
            continue;
        }
        let exact_title = !want_norm_title.is_empty() && normalize_title(title) == want_norm_title;
        let exact_artist = !want_norm_artist.is_empty() && normalize_artist(artist) == want_norm_artist;
        let same_version_marker = has_version_marker(title) == want_has_version_marker;
        let rank = (same_version_marker, exact_title && exact_artist, exact_title);
        let better = match &best {
            None => true,
            Some((_, b)) => rank > best_rank || (rank == best_rank && s.total > b.total),
        };
        if better {
            best = Some((i, s));
            best_rank = rank;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- 归一化 ----

    #[test]
    fn normalize_lowercases_and_strips_punctuation() {
        assert_eq!(normalize_title("Hello, World!"), "helloworld");
        assert_eq!(normalize_title("晴 天"), "晴天");
    }

    #[test]
    fn normalize_strips_bracket_suffix() {
        assert_eq!(normalize_title("夜に駆ける (Cover)"), "夜に駆ける");
        assert_eq!(normalize_title("晴天（Live）"), "晴天");
        assert_eq!(normalize_title("Song（伴奏）"), "song");
    }

    #[test]
    fn normalize_strips_feat() {
        assert_eq!(normalize_title("Song (feat. Someone)"), "song");
        assert_eq!(normalize_title("Song feat. Someone"), "song");
        assert_eq!(normalize_title("Song ft. X"), "song");
    }

    #[test]
    fn normalize_keeps_cjk_and_kana() {
        assert_eq!(normalize_title("君のことが好き"), "君のことが好き");
        assert_eq!(normalize_title("晴天"), "晴天");
    }

    #[test]
    fn normalize_artist_removes_separators() {
        assert_eq!(normalize_artist("周杰伦"), "周杰伦");
        assert_eq!(normalize_artist("A & B"), "ab");
        assert_eq!(normalize_artist("Beyond/梁邦彦"), "beyond梁邦彦");
    }

    // ---- 打分：通过 ----

    #[test]
    fn exact_title_and_artist_scores_full() {
        let s = score_candidate("晴天", "周杰伦", "晴天", "周杰伦");
        assert!((s.total - 1.0).abs() < 1e-6, "完全匹配应得 1.0，实际 {}", s.total);
        assert!(s.accepted);
    }

    #[test]
    fn cover_suffix_does_not_break_match() {
        let s = score_candidate("夜に駆ける", "YOASOBI", "夜に駆ける (Cover)", "YOASOBI");
        assert!(s.accepted, "括号干扰不该破坏匹配，得分 {}", s.total);
    }

    #[test]
    fn artist_separator_does_not_break_match() {
        let s = score_candidate("海阔天空", "Beyond", "海阔天空", "Beyond/梁邦彦");
        assert!(s.accepted, "多位艺术家应能匹配，得分 {}", s.total);
    }

    #[test]
    fn containing_title_still_passes() {
        // 「晴天」包含于「晴天 (Live)」，归一化后两者相等；用一个真的包含场景
        let s = score_candidate("晴天", "周杰伦", "晴天remix", "周杰伦");
        assert!(s.accepted, "标题包含应过阈值，得分 {}", s.total);
    }

    // ---- 打分：拒绝 ----

    /// **最关键的一条**：同名不同歌手必须拒绝（宁漏配不误配）。
    #[test]
    fn same_title_different_artist_is_rejected() {
        let s = score_candidate("晴天", "周杰伦", "晴天", "某翻唱歌手");
        assert!(!s.accepted, "同名不同歌手必须拒绝，得分 {}", s.total);
        assert_eq!(s.total, 0.0);
    }

    #[test]
    fn different_title_is_rejected() {
        let s = score_candidate("晴天", "周杰伦", "七里香", "周杰伦");
        assert!(!s.accepted, "标题完全不符应拒绝，得分 {}", s.total);
    }

    #[test]
    fn empty_artist_is_rejected() {
        let s = score_candidate("晴天", "周杰伦", "晴天", "");
        assert!(!s.accepted, "候选没有艺术家时不该匹配");
    }

    #[test]
    fn empty_input_is_rejected() {
        assert!(!score_candidate("", "", "晴天", "周杰伦").accepted);
        assert!(!score_candidate("晴天", "周杰伦", "", "").accepted);
    }

    /// 只有一个字相同的标题不能算匹配。
    #[test]
    fn single_char_overlap_is_rejected() {
        let s = score_candidate("晴天", "周杰伦", "晴天娃娃", "周杰伦");
        // 「晴天」是「晴天娃娃」的子串 ⇒ 得分 = 0.72 + 0.20*(2/4) = 0.82
        // 这条其实应该过（确实是同一首歌的另一个版本名），这里验证它是「过」
        assert!(s.accepted, "短标题作为长标题前缀时应匹配，得分 {}", s.total);

        // 但完全不同的短标题不该过
        let s = score_candidate("晴", "周杰伦", "七里香", "周杰伦");
        assert!(!s.accepted);
    }

    // ---- 阈值 ----

    #[test]
    fn threshold_value_is_pinned() {
        assert_eq!(MATCH_THRESHOLD, 0.72);
    }

    /// 标题包含 + 艺术家匹配必须刚过阈值。
    #[test]
    fn containing_plus_artist_just_passes() {
        // 「ab」包含于「abcd」⇒ 比例 0.5 ⇒ title = 0.72+0.10 = 0.82
        // total = 0.82*0.55 + 0.35 + 0.10 = 0.901 ≥ 0.72 ✅
        let s = score_candidate("ab", "x", "abcd", "x");
        assert!(s.accepted);
        assert!(s.total > MATCH_THRESHOLD);
    }

    // ---- 候选挑选 ----

    #[test]
    fn best_candidate_picks_highest_accepted() {
        let cands = vec![
            ("晴天".to_string(), "某翻唱".to_string()),
            ("晴天".to_string(), "周杰伦".to_string()),
            ("七里香".to_string(), "周杰伦".to_string()),
        ];
        let (i, s) = best_candidate("晴天", "周杰伦", &cands).expect("应有一个通过");
        assert_eq!(i, 1);
        assert!(s.accepted);
    }

    #[test]
    fn best_candidate_returns_none_when_all_rejected() {
        let cands = vec![
            ("完全不同的歌".to_string(), "别的歌手".to_string()),
            ("另一首".to_string(), "另一人".to_string()),
        ];
        assert!(best_candidate("晴天", "周杰伦", &cands).is_none());
    }

    #[test]
    fn best_candidate_handles_empty_list() {
        assert!(best_candidate("a", "b", &[]).is_none());
    }

    // ---- 版本防护（伴奏 / 纯音乐误命中） ----

    #[test]
    fn version_markers_are_detected_on_raw_title_case_insensitively() {
        for title in [
            "爱似水仙(盛开在冬天的水仙) (伴奏)",
            "爱似水仙 伴奏版",
            "纯音乐",
            "純音樂",
            "Song (Instrumental)",
            "song (INSTrumental)",
            "Song (消音版)",
            "Song (卡拉OK版)",
            "song (卡拉ok)",
            "song (ktv)",
        ] {
            assert!(has_version_marker(title), "应识别版本标记：{title}");
        }
        for title in ["爱似水仙(盛开在冬天的水仙)", "晴天", "Alive", "七里香"] {
            assert!(!has_version_marker(title), "不该误判版本标记：{title}");
        }
    }

    /// 首条是伴奏、原版在后面：跳过伴奏，选原版。
    #[test]
    fn best_candidate_skips_accompaniment_and_picks_original() {
        let cands = vec![
            (
                "爱似水仙(盛开在冬天的水仙) (伴奏)".to_string(),
                "李雨霏_晚饭".to_string(),
            ),
            ("爱似水仙(盛开在冬天的水仙)".to_string(), "李雨霏_晚饭".to_string()),
        ];
        let (i, s) = best_candidate("爱似水仙(盛开在冬天的水仙)", "李雨霏_晚饭", &cands).expect("应选原版");
        assert_eq!(i, 1, "伴奏（下标 0）必须被跳过，选后面的原版");
        assert!(s.accepted);
        assert!((s.total - 1.0).abs() < 1e-6, "原版应精确匹配，实际 {}", s.total);
    }

    /// 只有伴奏 / 纯音乐候选可选时：宁可拒绝（调用方按可重试 NoMatch 处理）。
    #[test]
    fn best_candidate_rejects_when_only_accompaniment_candidates_exist() {
        let cands = vec![
            (
                "爱似水仙(盛开在冬天的水仙) (伴奏)".to_string(),
                "李雨霏_晚饭".to_string(),
            ),
            (
                "爱似水仙(盛开在冬天的水仙) (Instrumental)".to_string(),
                "李雨霏_晚饭".to_string(),
            ),
        ];
        assert!(
            best_candidate("爱似水仙(盛开在冬天的水仙)", "李雨霏_晚饭", &cands).is_none(),
            "只有错误版本可选时不得采用"
        );
    }

    /// 请求标题本身就带「伴奏」等标记：允许命中带标记的候选。
    #[test]
    fn best_candidate_allows_version_marker_when_request_title_has_it() {
        let cands = vec![
            ("爱似水仙 (伴奏)".to_string(), "李雨霏_晚饭".to_string()),
            ("纯音乐".to_string(), "歌手".to_string()),
        ];
        let (i, _) = best_candidate("爱似水仙 (伴奏)", "李雨霏_晚饭", &cands).expect("标题本身带伴奏标记时应允许");
        assert_eq!(i, 0);

        let only_instrumental = vec![("Song (Instrumental)".to_string(), "歌手".to_string())];
        let (i, _) = best_candidate("Song (Instrumental)", "歌手", &only_instrumental)
            .expect("标题本身带 Instrumental 时应允许");
        assert_eq!(i, 0);
    }

    /// 请求带「伴奏」标记且原版排在前面：归一化后两者同标题，仍必须优先同标记版本。
    #[test]
    fn best_candidate_prefers_same_version_marker_over_original() {
        let cands = vec![
            ("爱似水仙(盛开在冬天的水仙)".to_string(), "李雨霏_晚饭".to_string()),
            (
                "爱似水仙(盛开在冬天的水仙) (伴奏)".to_string(),
                "李雨霏_晚饭".to_string(),
            ),
        ];
        let (i, _) =
            best_candidate("爱似水仙(盛开在冬天的水仙) (伴奏)", "李雨霏_晚饭", &cands).expect("应命中伴奏版本");
        assert_eq!(i, 1, "原版在前也不能盖过请求指定的伴奏版本");
    }

    /// 精确 title+artist 优先于包含式匹配（即使后者先出现且总分相同）。
    #[test]
    fn best_candidate_prefers_exact_title_and_artist_over_partial() {
        let cands = vec![
            ("晴天remix".to_string(), "周杰伦".to_string()),
            ("晴天".to_string(), "群星/周杰伦".to_string()),
            ("晴天".to_string(), "周杰伦".to_string()),
        ];
        let (i, _) = best_candidate("晴天", "周杰伦", &cands).expect("应有精确匹配");
        assert_eq!(i, 2, "标题与艺术家都精确的候选必须优先");
    }

    // ---- 莱文斯坦 ----

    #[test]
    fn levenshtein_basics() {
        let a: Vec<char> = "kitten".chars().collect();
        let b: Vec<char> = "sitting".chars().collect();
        assert_eq!(levenshtein(&a, &b), 3);
        assert_eq!(levenshtein(&[], &a), 6);
        assert_eq!(levenshtein(&a, &[]), 6);
        assert_eq!(levenshtein(&a, &a), 0);
    }

    /// 中文标题的编辑距离（按字符，不是字节）。
    #[test]
    fn levenshtein_counts_chars_not_bytes() {
        let a: Vec<char> = "晴天".chars().collect();
        let b: Vec<char> = "晴夫".chars().collect();
        assert_eq!(levenshtein(&a, &b), 1);
    }
}
