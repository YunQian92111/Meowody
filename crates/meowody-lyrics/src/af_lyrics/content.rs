// SPDX-License-Identifier: GPL-3.0-only
// 源自/改编自 af-desktop/AF-Desktop commit 4551aff 的 crates/af-lyrics/src/content.rs
//! 信息行过滤与无歌词判定。直接分类用于确认，位置推断仅用于呈现过滤。

use crate::af_lyrics::simplified::to_simplified;

use super::{Content, Draft, ParseOptions};

/// 信息行（署名/制作人员）关键词小写字典。
const INFO_KEYWORDS_LOWER: &[&str] = &[
    "音",
    "声",
    "词",
    "曲",
    "鼓",
    "笛",
    "编曲",
    "吉他",
    "吉它",
    "贝斯",
    "缩混",
    "胡琴",
    "扬琴",
    "提琴",
    "录音",
    "弦乐",
    "键盘",
    "钢琴",
    "童声",
    "助理",
    "古筝",
    "琵琶",
    "笛子",
    "二胡",
    "唢呐",
    "出品",
    "和声",
    "和音",
    "编写",
    "混音",
    "封面",
    "营销",
    "发行",
    "制作",
    "监制",
    "策划",
    "企划",
    "推广",
    "母带",
    "文案",
    "编辑",
    "统筹",
    "总监",
    "鸣谢",
    "感谢",
    "设计",
    "视觉",
    "小号",
    "长号",
    "管乐",
    "管弦",
    "工程",
    "簧管",
    "巴松",
    "原唱",
    "配唱",
    "伴唱",
    "轨道",
    "演唱",
    "尺八",
    "乐队",
    "调校",
    "伴奏",
    "主唱",
    "曲绘",
    "呼麦",
    "校对",
    "商务",
    "合作",
    "合唱",
    "指挥",
    "经纪",
    "戏腔",
    "团队",
    "协作",
    "顾问",
    "翻译",
    "摄影",
    "协力",
    "艺人",
    "行销",
    "媒介",
    "运营",
    "宣传",
    "管理",
    "单位",
    "支持",
    "平台",
    "录混",
    "宣发",
    "念白",
    "厂牌",
    "分轨",
    "贴混",
    "古琴",
    "调教",
    "题字",
    "海报",
    "图绘",
    "影像",
    "导演",
    "造型",
    "妆发",
    "单簧管",
    "萨克斯",
    "打击乐",
    "合成器",
    "马头琴",
    "热瓦普",
    "葫芦丝",
    "冬不拉",
    "工作室",
    "科布兹",
    "专辑介绍",
    "巴拉莱卡",
    "oa",
    "op",
    "ot",
    "pv",
    "sp",
    "a&r",
    "pgm",
    "isrc",
    "bass",
    "drum",
    "pads",
    "brass",
    "cello",
    "choir",
    "horns",
    "mixed",
    "mixer",
    "piano",
    "synth",
    "viola",
    "vocal",
    "winds",
    "kobza",
    "assist",
    "violin",
    "mixing",
    "string",
    "guitar",
    "master",
    "chorus",
    "record",
    "violins",
    "arrange",
    "conduct",
    "editing",
    "hormony",
    "ocarina",
    "produce",
    "strings",
    "whistle",
    "stylist",
    "engineer",
    "keyboard",
    "director",
    "harmonica",
    "mastering",
    "recording",
    "balalaika",
    "percussion",
    "programing",
    "production",
    "programming",
    "additional programming",
    "irish whistle",
];

const CREDIT_BY_MARKERS_LOWER: [&str; 4] = ["st:", "or:", "lyrics:", " by:"];
const COPYRIGHT_KEYWORDS: [&str; 7] = ["未经", "许可", "授权", "不得", "请勿", "使用", "版权"];

/// 瞬态提示行（歌词加载中/制作中）。与 [`apply`] 的 `Kind::Transient` 共用。
const TRANSIENT_MARKERS: &[&str] = &["歌词加载中", "歌詞載入中", "歌词制作中"];
/// 纯音乐提示行。与 [`apply`] 的 `Kind::Instrumental` 共用。
const INSTRUMENTAL_MARKERS: &[&str] = &[
    "純音樂，請欣賞",
    "纯音乐，请欣赏",
    "纯音乐请欣赏",
    "此歌曲为没有填词的纯音乐",
    "此歌曲為沒有填詞的純音樂",
    "instrumental",
];
/// 无歌词占位文本。与 [`apply`] 的 `Kind::Placeholder` 共用。
const PLACEHOLDER_MARKERS: &[&str] = &[
    "暂无歌词",
    "暫無歌詞",
    "该歌曲暂无歌词",
    "該歌曲暫無歌詞",
    "此歌曲暂无歌词",
    "nolyrics",
    "lyricsnotavailable",
    "nolyricsavailable",
    "lyricsunavailable",
];

/// 信息行的命中原因（只读诊断用；供 Meowody `line_filter` 复用，不改变 [`apply`] 语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InfoLineKind {
    /// 含信息行关键词 + 冒号（制作人员/演奏/录音等）。
    Keyword,
    /// 腾讯/TME 翻译权声明。
    TencentClaim,
    /// `Lyrics:` / `st:` / `or:` / ` by:` 等署名标记。
    CreditBy,
    /// 版权声明（未经许可不得使用等）。
    Copyright,
}

struct TrackInfo<'a> {
    title: Option<&'a str>,
    artist: Option<&'a str>,
    artists: Vec<&'a str>,
}

impl<'a> TrackInfo<'a> {
    fn from_options(options: &ParseOptions<'a>) -> Self {
        let artists = options
            .artist
            .map(|artist| artist.split(", ").collect())
            .unwrap_or_default();
        Self {
            title: options.title,
            artist: options.artist,
            artists,
        }
    }

    /// 从 Meowody 元数据构造：歌手按多种常见分隔符拆分，供多歌手/演讲者标签豁免。
    fn from_metadata(title: Option<&'a str>, artist: Option<&'a str>) -> Self {
        let artists = artist
            .map(|artist| {
                artist
                    .split(['/', '&', ',', '，', '、', ';', '；'])
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Self { title, artist, artists }
    }

    fn artist_text(&self) -> String {
        if let Some(artist) = self.artist {
            artist.to_owned()
        } else if !self.artists.is_empty() {
            self.artists.join(", ")
        } else {
            String::new()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Body,
    Credit,
    Blank,
    Placeholder,
    Instrumental,
    Transient,
}

pub(super) fn apply(drafts: &mut Vec<Draft>, options: &ParseOptions<'_>) -> Content {
    let track = TrackInfo::from_options(options);
    let kinds: Vec<_> = drafts.iter().map(|draft| classify(&draft.text, &track)).collect();
    let instrumental =
        kinds.contains(&Kind::Instrumental) && !kinds.iter().any(|kind| matches!(kind, Kind::Body | Kind::Transient));
    if instrumental {
        if options.hide_instrumental {
            drafts.clear();
            return Content::ConfirmedNoLyrics;
        }
        let mut kinds = kinds.into_iter();
        drafts.retain(|_| kinds.next() == Some(Kind::Instrumental));
        return Content::Instrumental;
    }

    let mask = if options.filter_info_lines {
        drop_mask(drafts, &track)
    } else {
        vec![false; drafts.len()]
    };
    let mut classified = kinds.into_iter().zip(mask);
    let mut has_body = false;
    drafts.retain(|_| {
        let (kind, drop) = classified.next().expect("classification for every line");
        let keep = !drop && matches!(kind, Kind::Body | Kind::Credit);
        has_body |= keep && kind == Kind::Body;
        keep
    });
    if has_body {
        Content::Lyrics
    } else if drafts.is_empty() {
        Content::Missing
    } else {
        Content::CreditsOnly
    }
}

fn drop_mask(drafts: &[Draft], track: &TrackInfo<'_>) -> Vec<bool> {
    let mut groups = Vec::new();
    let mut lines = Vec::new();
    let mut previous_blank = false;
    for (index, draft) in drafts.iter().enumerate() {
        let blank = draft.text.trim().is_empty();
        if !blank || !previous_blank {
            groups.push(index);
            lines.push(draft.text.as_str());
        }
        previous_blank = blank;
    }
    groups.push(drafts.len());
    let mut mask = vec![false; drafts.len()];
    // 连续空行只传一份给会前后查找的分类器。计算比例时恢复原行数。
    for (range, flagged) in groups.windows(2).zip(check_info_lines(&lines, Some(track))) {
        if flagged {
            mask[range[0]..range[1]].fill(true);
        }
    }
    if mask.iter().filter(|flag| **flag).count() > drafts.len() / 2 {
        mask.fill(false);
    }
    mask
}

fn classify(text: &str, track: &TrackInfo<'_>) -> Kind {
    let normalized = normalize_marker_text(text);
    if normalized.is_empty() {
        return Kind::Blank;
    }
    if marker_matches(&normalized, TRANSIENT_MARKERS) {
        Kind::Transient
    } else if marker_matches(&normalized, INSTRUMENTAL_MARKERS) {
        Kind::Instrumental
    } else if marker_matches(&normalized, PLACEHOLDER_MARKERS) {
        Kind::Placeholder
    } else if is_info_line(text, Some(track)) {
        Kind::Credit
    } else {
        Kind::Body
    }
}

/// 与 AF 相同的标记行归一化：去边、去空白、小写。
fn normalize_marker_text(text: &str) -> String {
    text.trim()
        .trim_matches([
            '（', '）', '(', ')', '[', ']', '【', '】', '《', '》', '，', ',', '。', '.', '、', '~', '～', '-', '—',
            ':', '：', ';', '；',
        ])
        .replace([' ', '\u{3000}', '\t'], "")
        .to_ascii_lowercase()
}

/// 短行（≤24 个 UTF-16 单元）包含判定，长行精确匹配。
fn marker_matches(normalized: &str, markers: &[&str]) -> bool {
    let short = normalized.encode_utf16().take(25).count() <= 24;
    markers
        .iter()
        .any(|marker| normalized == *marker || short && normalized.contains(marker))
}

/// 只读辅助：是否为瞬态提示行（歌词加载中/制作中）。
pub(crate) fn is_transient_marker(text: &str) -> bool {
    marker_matches(&normalize_marker_text(text), TRANSIENT_MARKERS)
}

/// 只读辅助：是否为无歌词占位文本。
pub(crate) fn is_placeholder_marker(text: &str) -> bool {
    marker_matches(&normalize_marker_text(text), PLACEHOLDER_MARKERS)
}

fn check_info_lines(lines: &[&str], track_info: Option<&TrackInfo<'_>>) -> Vec<bool> {
    let n = lines.len();
    let mut flags = vec![false; n];
    if n == 0 {
        return flags;
    }

    let start_count = heading_info_lines_count(lines, track_info);
    let end_count = ending_info_lines_count(lines, track_info);
    let mid_end_exclusive = n.saturating_sub(end_count);

    for flag in flags.iter_mut().take(start_count) {
        *flag = true;
    }
    for flag in flags.iter_mut().skip(mid_end_exclusive) {
        *flag = true;
    }
    for i in start_count..mid_end_exclusive {
        if is_info_line(lines[i], track_info) {
            flags[i] = true;
        }
    }
    flags
}

fn heading_info_lines_count(lines: &[&str], track_info: Option<&TrackInfo<'_>>) -> usize {
    if lines.is_empty() {
        return 0;
    }

    let mut i = 0usize;
    if let Some(track) = track_info {
        if looks_like_title_and_artist_line(lines[0], track) {
            i += 1;
        } else if lines.len() >= 3 && is_info_line(lines[1], track_info) {
            i += 2;
        }
    }

    while i < lines.len() {
        if lines[i].trim().is_empty() {
            if has_upcoming_info(lines, i, track_info) {
                i += 1;
                continue;
            }
            break;
        }
        if is_info_line(lines[i], track_info) {
            i += 1;
            continue;
        }
        if i + 1 < lines.len() && is_info_line(lines[i + 1], track_info) {
            i += 2;
            continue;
        }
        break;
    }
    i
}

fn ending_info_lines_count(lines: &[&str], track_info: Option<&TrackInfo<'_>>) -> usize {
    let mut count = 0usize;
    for i in (0..lines.len()).rev() {
        if lines[i].trim().is_empty() {
            if has_previous_info(lines, i, track_info) {
                count += 1;
                continue;
            }
            break;
        }
        if is_info_line(lines[i], track_info) {
            count += 1;
            continue;
        }
        break;
    }
    count
}

fn is_info_line(text: &str, track_info: Option<&TrackInfo<'_>>) -> bool {
    info_line_kind_with(text, |raw| looks_like_artist_speaker_label(raw, track_info)).is_some()
}

/// 信息行判定核心：返回命中原因；`is_speaker_label` 命中时不算信息行（演讲者标签豁免）。
fn info_line_kind_with(text: &str, is_speaker_label: impl Fn(&str) -> bool) -> Option<InfoLineKind> {
    if text.trim().is_empty() {
        return None;
    }

    let replaced = text.replace('：', ": ");
    let str_sc = to_simplified(&replaced);
    let s = str_sc.trim();

    if is_speaker_label(text) {
        return None;
    }
    if is_tencent_claiming(s) {
        return Some(InfoLineKind::TencentClaim);
    }
    if is_credit_by(s) {
        return Some(InfoLineKind::CreditBy);
    }
    if !s.contains(':') || !contains_any_keyword(s) {
        return is_copyright_claiming(s).then_some(InfoLineKind::Copyright);
    }
    Some(InfoLineKind::Keyword)
}

/// 只读辅助：用 AF 词表判定信息行并给出原因。
///
/// 歌手名支持多歌手拆分（`/`、`&`、`、`、`,` 等）与全角冒号 `：` 的演讲者标签豁免。
pub(crate) fn info_line_kind(text: &str, title: Option<&str>, artist: Option<&str>) -> Option<InfoLineKind> {
    let track = TrackInfo::from_metadata(title, artist);
    info_line_kind_with(text, |raw| is_metadata_speaker_label(raw, &track))
}

/// 只读辅助：信息行是否以词表关键词/署名标记开头（行首强匹配，不因歌手名而放宽）。
pub(crate) fn info_line_starts_strong(text: &str) -> bool {
    let replaced = text.trim().replace('：', ": ");
    let str_sc = to_simplified(&replaced);
    let lower = str_sc.trim().to_lowercase();
    if lower.starts_with("lyrics:") || lower.starts_with("st:") || lower.starts_with("or:") {
        return true;
    }
    INFO_KEYWORDS_LOWER.iter().any(|keyword| lower.starts_with(keyword))
}

/// 只读辅助：按 AF 的头尾/中段规则推断每一行是否为信息行。
///
/// 返回与 `lines` 等长的标记；连续空行保留原行数（与 `check_info_lines` 逐行对应）。
pub(crate) fn infer_info_lines(lines: &[&str], title: Option<&str>, artist: Option<&str>) -> Vec<bool> {
    let track = TrackInfo::from_metadata(title, artist);
    check_info_lines(lines, Some(&track))
}

fn contains_any_keyword(s: &str) -> bool {
    let lower = s.to_lowercase();
    INFO_KEYWORDS_LOWER.iter().any(|keyword| lower.contains(keyword))
}

fn has_upcoming_info(lines: &[&str], index: usize, track_info: Option<&TrackInfo<'_>>) -> bool {
    let mut seen = 0;
    let mut i = index + 1;
    while i < lines.len() && seen < 2 {
        let text = lines[i];
        i += 1;
        if text.trim().is_empty() {
            continue;
        }
        seen += 1;
        if is_info_line(text, track_info) {
            return true;
        }
    }
    false
}

fn has_previous_info(lines: &[&str], index: usize, track_info: Option<&TrackInfo<'_>>) -> bool {
    let mut seen = 0;
    let mut i = index;
    while i > 0 && seen < 2 {
        i -= 1;
        let text = lines[i];
        if text.trim().is_empty() {
            continue;
        }
        seen += 1;
        if is_info_line(text, track_info) {
            return true;
        }
    }
    false
}

fn looks_like_artist_speaker_label(raw: &str, track_info: Option<&TrackInfo<'_>>) -> bool {
    let trimmed = raw.trim();
    if !trimmed.ends_with(':') {
        return false;
    }
    let Some(track) = track_info else {
        return false;
    };
    let trimmed_lower = trimmed.to_lowercase();

    for artist in &track.artists {
        let artist = artist.trim();
        if !artist.is_empty() && format!("{artist}:").to_lowercase() == trimmed_lower {
            return true;
        }
    }
    let single = track.artist_text();
    let single = single.trim();
    !single.is_empty() && format!("{single}:").to_lowercase() == trimmed_lower
}

/// Meowody 元数据的演讲者标签豁免：支持多歌手拆分与全角冒号 `：`。
fn is_metadata_speaker_label(raw: &str, track: &TrackInfo<'_>) -> bool {
    if looks_like_artist_speaker_label(raw, Some(track)) {
        return true;
    }
    let trimmed = raw.trim();
    let Some(head) = trimmed.strip_suffix([':', '：']) else {
        return false;
    };
    let head = head.trim().to_lowercase();
    if head.is_empty() {
        return false;
    }
    let single = track.artist_text().trim().to_lowercase();
    if !single.is_empty() && single == head {
        return true;
    }
    track
        .artists
        .iter()
        .map(|artist| artist.trim().to_lowercase())
        .any(|artist| !artist.is_empty() && artist == head)
}

fn looks_like_title_and_artist_line(line: &str, track: &TrackInfo<'_>) -> bool {
    if line.trim().is_empty() {
        return false;
    }

    let title = track.title.unwrap_or_default();
    let artist = track.artist_text();
    let line_norm = line.to_lowercase().replace('’', "'");
    let title_norm = to_simplified_forced(&title.to_lowercase()).replace('’', "'");
    let artist_norm = to_simplified_forced(&artist.to_lowercase())
        .replace('’', "'")
        .replace(", ", "/");

    if contains_title(&line_norm, &title_norm) && contains_artists(&line_norm, track, &artist_norm) {
        return true;
    }

    if title.contains(" - ") {
        let lowered = title.to_lowercase().replace('’', "'");
        if let Some(first) = lowered.split(" - ").next()
            && !first.trim().is_empty()
            && line_norm.contains(first)
            && line_norm.contains(&artist_norm)
        {
            return true;
        }
    }

    title.chars().any(|ch| ('\u{4E00}'..='\u{9FFF}').contains(&ch))
        && line.contains(to_simplified(title).as_ref())
        && line.contains(to_simplified(&artist).as_ref())
}

fn contains_title(line_lower: &str, title_lower: &str) -> bool {
    if title_lower.trim().is_empty() {
        return false;
    }
    if line_lower.contains(title_lower) {
        return true;
    }
    if let Some(idx) = line_lower.find('(')
        && idx > 0
        && line_lower[..idx].contains(title_lower)
    {
        return true;
    }
    if let Some(title_idx) = title_lower.find('(')
        && title_idx > 0
    {
        let before = title_lower[..title_idx].trim();
        if !before.is_empty() && line_lower.contains(before) {
            return true;
        }
    }
    if let Some(dash) = title_lower.find(" - ")
        && dash > 0
    {
        let before = title_lower[..dash].trim();
        if !before.is_empty() && line_lower.contains(before) {
            return true;
        }
    }
    false
}

fn contains_artists(line_lower: &str, track: &TrackInfo<'_>, single_artist_norm: &str) -> bool {
    if !single_artist_norm.trim().is_empty() && line_lower.contains(single_artist_norm) {
        return true;
    }
    if !track.artists.is_empty() {
        let hit = track
            .artists
            .iter()
            .filter(|artist| !artist.trim().is_empty())
            .filter(|artist| {
                let norm = to_simplified_forced(&artist.to_lowercase())
                    .replace('’', "'")
                    .replace(", ", "/");
                !norm.is_empty() && line_lower.contains(&norm)
            })
            .count();
        if hit > 1 || (hit == 1 && track.artists.len() == 1) {
            return true;
        }
    }
    false
}

fn to_simplified_forced(text: &str) -> String {
    let converted = to_simplified(text);
    if !converted.contains(['藉', '咀', '昇', '髒']) {
        return converted.into_owned();
    }
    let replaced = converted
        .replace('藉', "借")
        .replace('咀', "嘴")
        .replace('昇', "升")
        .replace('髒', "脏");
    to_simplified(&replaced).into_owned()
}

fn is_tencent_claiming(s: &str) -> bool {
    (s.contains("腾讯") || s.contains("TME")) && s.contains("享有") && s.contains("翻译") && s.contains('权')
}

fn is_credit_by(s: &str) -> bool {
    let lower = s.to_lowercase();
    if CREDIT_BY_MARKERS_LOWER.iter().any(|marker| lower.contains(marker)) {
        return true;
    }
    lower.contains("er:") && !lower.contains("tedder:") && !lower.contains("bieber:")
}

fn is_copyright_claiming(s: &str) -> bool {
    COPYRIGHT_KEYWORDS
        .iter()
        .filter(|keyword| s.contains(**keyword))
        .count()
        >= 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_info_lines_credits_copyright_and_speaker_labels() {
        assert!(is_info_line("作词 : X", None));
        assert!(is_info_line("作词：X", None));
        assert!(!is_info_line("第一句歌词", None));
        assert!(!is_info_line("", None));
        assert!(is_info_line("℗ : Example Records", None));
        assert!(!is_info_line("℗ 2024 Example Records", None));
        assert!(is_info_line("Lyrics: someone", None));
        assert!(is_info_line("腾讯享有翻译权", None));
        assert!(is_info_line("未经许可不得使用本作品", None));
        assert!(!is_info_line("未经许可使用本作品", None));

        let opts = ParseOptions {
            title: Some("Song"),
            artist: Some("Mixer"),
            ..ParseOptions::default()
        };
        let track = TrackInfo::from_options(&opts);
        assert!(!is_info_line("Mixer:", Some(&track)));
        assert!(is_info_line("Mixer:", None));
        assert!(is_info_line("混音 : X", Some(&track)));
    }

    #[test]
    fn checks_heading_middle_and_ending_info_lines() {
        let opts = ParseOptions {
            title: Some("Song Title"),
            artist: Some("Artist Name"),
            ..ParseOptions::default()
        };
        let track = TrackInfo::from_options(&opts);
        let lines = [
            "Song Title - Artist Name",
            "第一句歌词",
            "第二句歌词",
            "混音 : D",
            "第三句歌词",
            "℗ : Example Records",
        ];
        assert_eq!(
            check_info_lines(&lines, Some(&track)),
            vec![true, false, false, true, false, true]
        );
    }
}
