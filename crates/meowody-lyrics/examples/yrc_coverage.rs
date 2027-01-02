// SPDX-License-Identifier: GPL-3.0-only
//! 逐字覆盖率抽样（不需要真机）。
//!
//! # 这条验的是什么
//!
//! 「网易云 YRC 到底有多少歌有」—— 这是决定「逐字擦亮对用户来说值不值得」的
//! 唯一数据。方法上要求「抽 10 首统计有 `yrc` 的比例」。
//!
//! # 为什么走 `fetch_lyrics` 而不是自己发 HTTP
//!
//! 第一版我用 `reqwest` 直接请求，**立刻 panic**：
//!
//! ```text
//! No rustls crypto provider is configured. When using the `rustls-no-provider`
//! feature you must install a crypto provider before building a Client.
//! ```
//!
//! 因为 workspace 用的是 `reqwest` 的 `rustls-no-provider` 特性（省 3–5 MB），
//! 必须在建 `Client` 前显式装 provider —— 而那个安装函数
//! （`sources.rs` 的 `install_crypto_provider`）是**私有的**。
//!
//! 绕过它有两种写法：①把那个函数 `pub` 掉；②走公共入口 `fetch_lyrics`。
//! 选 ②：它本来就装了 provider（`client()` 第一行就调），而且它走的是
//! **产品真实路径**（三级端点链 + YRC 合并），比手搓请求更有意义 ——
//! 这个工具顺便验了「真网络下 YRC 能不能挂到歌词行上」。
//!
//! # 用法
//!
//! ```bash
//! cargo run --release -p meowody-lyrics --example yrc_coverage
//! cargo run --release -p meowody-lyrics --example yrc_coverage -- 5257138 108473
//! ```

use meowody_lyrics::{LyricSource, LyricsQuery, fetch_lyrics};

/// 抽样用的 songId。
///
/// # 这批是怎么选的（如实记：**不是随机抽样**）
///
/// - 前两个是已知有 YRC 的样本（`5257138` 屋顶已验证有 YRC）。
/// - 其余来自实测过的样本（`sources.rs` 注释里记录的三个端点各空洞的那几首）。
///
/// 真随机抽样要调「搜索接口拿一批歌」，会引入一次搜索依赖；而这里只想回答
/// 「YRC 常见不常见」。所以偏向「肯定有歌词的歌」——
/// **若连这批的覆盖率都低，说明 YRC 更稀缺；反之不能反推整体覆盖率。**
/// 这个偏差必须一并写明，不能只说一个百分比。
const SAMPLE: &[&str] = &[
    "5257138",    // 屋顶（已知有逐字的样本）
    "108473",     // 黑武士
    "1945303945", // 你的答案（老端点恒空、v1 有）
    "2118471364", // 爱是雪地写诗（老端点恒空）
    "1351520305", // sources.rs 注释里 43 行 LRC 的那首
    "492833245",  // 纯音乐（预期无）
    "139774",     // 纯音乐
    "509720124",  // 纯音乐
    "2704217902", // 纯音乐
    "3433796240", // 只有制作人员
];

/// 手动建 runtime 而不是 `#[tokio::main]`。
///
/// workspace 的 `tokio` 只开了 `rt-multi-thread`/`sync`/`time`，**没开 `macros`**
/// —— 那是刻意的（库代码不需要 `#[tokio::main]`）。为一个一次性证据工具
/// 去给整个 workspace 加 `macros` 特性不值得。
fn main() {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("建 tokio runtime 失败：{e}");
            return;
        }
    };
    rt.block_on(run());
}

async fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let ids: Vec<String> = if args.is_empty() {
        SAMPLE.iter().map(|s| s.to_string()).collect()
    } else {
        args
    };

    println!("# 逐字（YRC）覆盖率抽样");
    println!("# 抽样方式：**非随机**，偏向「已知有歌词的歌」（见 example 源码注释）");
    println!();
    println!("{:<14} {:<8} {:<8} {:<10} 备注", "songId", "行数", "有逐字", "逐字段数");
    println!("{}", "-".repeat(76));

    let mut with_lyrics = 0usize;
    let mut with_words = 0usize;
    let mut total = 0usize;

    for id in ids {
        total += 1;
        let q = LyricsQuery {
            title: String::new(),
            artist: String::new(),
            netease_song_id: Some(id.clone()),
            ..Default::default()
        };
        match tokio::task::block_in_place(|| fetch_lyrics(LyricSource::Netease, &q)) {
            Ok(found) => {
                let lines = found.lyrics.lines.len();
                let word_lines = found
                    .lyrics
                    .lines
                    .iter()
                    .filter(|l| l.words.as_ref().is_some_and(|w| !w.is_empty()))
                    .count();
                let spans: usize = found
                    .lyrics
                    .lines
                    .iter()
                    .filter_map(|l| l.words.as_ref())
                    .map(|w| w.len())
                    .sum();
                if lines > 0 {
                    with_lyrics += 1;
                }
                if word_lines > 0 {
                    with_words += 1;
                }
                let note = if lines == 0 {
                    "无歌词".to_string()
                } else if word_lines == 0 {
                    "有歌词但无逐字（走行级）".to_string()
                } else if word_lines < lines {
                    format!("部分逐字 {word_lines}/{lines} 行")
                } else {
                    "全部逐字".to_string()
                };
                println!(
                    "{id:<14} {lines:<8} {:<8} {spans:<10} {note}",
                    if word_lines > 0 { "是" } else { "否" }
                );
            }
            Err(e) => {
                println!("{id:<14} {:<8} {:<8} {:<10} 取失败：{e}", "-", "-", "-");
            }
        }
    }

    println!();
    println!("合计 {total} 首：有歌词 {with_lyrics}，其中有逐字 {with_words}");
    if with_lyrics > 0 {
        println!(
            "**在有歌词的歌里，逐字覆盖率 = {with_words}/{with_lyrics} = {:.0}%**",
            with_words as f64 / with_lyrics as f64 * 100.0
        );
        println!("（注意：样本偏向「已知有歌词」，不能反推全库覆盖率）");
    }
}
