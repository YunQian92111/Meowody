// SPDX-License-Identifier: GPL-3.0-only
//! 逐字擦亮端到端探针（真机缺陷取证，用户 2026-12-11「逐字擦亮没整好」）。
//!
//! # 这条验的是什么
//!
//! 前面三层单元测试各自都绿，但**串起来仍然坏** —— 因为「段时间是相对值」这个
//! 错误假设同时写进了实现和测试。要判定「逐字擦亮到底能不能用」，必须走
//! **产品真实路径**（三级端点链 → `parse_yrc` → `merge_words` → `word_progress`），
//! 然后模拟播放推进，看每一行的擦亮比例是不是**从 0 单调爬到 1**。
//!
//! # 判据
//!
//! 对每一行，在它自己的 `[start, end)` 区间内等分采样 `word_progress`：
//!
//! - **好**：比例从 ≈0 起、单调不减、到 ≈1 止 ⇒ 屏幕上会看到高亮逐字推进。
//! - **坏（修复前的形状）**：整行恒 0（段被推后 2×行头，播放位置永远追不上），
//!   或在行尾突然从 0 跳到 1（没有中间态 = 观感上「整句一起亮」，不是逐字）。
//!
//! # 用法
//!
//! ```bash
//! cargo run --release -p meowody-lyrics --example karaoke_probe
//! cargo run --release -p meowody-lyrics --example karaoke_probe -- 1945303945 5257138
//! ```

use meowody_lyrics::{LyricSource, LyricsQuery, fetch_lyrics};

const SAMPLE: &[&str] = &[
    "1945303945", // 你的答案 —— 实测 YRC 比 LRC 晚 10.16s
    "5257138",    // 屋顶 —— 已知有逐字的样本
    "437856411",  // catch my breath —— 行头差中位 3.87s
    "409647737",  // morning —— 行头差中位 −0.22s
    "1901371647", // 行数不等（yrc 57 / lrc 69）的那首
];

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

    println!("# 逐字擦亮端到端探针");
    println!("# 路径：fetch_lyrics（真实网络 + 三级端点链 + merge_words）→ word_progress");
    println!();

    let mut grand_ok = 0usize;
    let mut grand_bad = 0usize;

    for id in ids {
        let q = LyricsQuery {
            title: String::new(),
            artist: String::new(),
            netease_song_id: Some(id.clone()),
            ..Default::default()
        };
        let found = match tokio::task::block_in_place(|| fetch_lyrics(LyricSource::Netease, &q)) {
            Ok(f) => f,
            Err(e) => {
                println!("songId={id}: 取词失败 {e}");
                continue;
            }
        };

        let lines = &found.lyrics.lines;
        let word_lines: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.words.as_ref().is_some_and(|w| !w.is_empty()))
            .map(|(i, _)| i)
            .collect();

        println!(
            "== songId={id}  行数={}  带逐字的行={} ==",
            lines.len(),
            word_lines.len()
        );

        if word_lines.is_empty() {
            println!("   （这首没有逐字，跳过 —— 行级回落本来就不擦亮）\n");
            continue;
        }

        // 每行在自己的 [start, end) 内取 9 个采样点，看比例轨迹。
        let mut bad_rows = 0usize;
        for &i in word_lines.iter().take(6) {
            let l = &lines[i];
            let dur = l.end.saturating_sub(l.start);
            if dur.is_zero() {
                continue;
            }
            let mut trace = Vec::with_capacity(9);
            let mut mono = true;
            let mut prev = 0.0f32;
            for s in 0..9 {
                let at = l.start + dur.mul_f32(s as f32 / 8.0);
                let p = found.lyrics.word_progress(i, at).unwrap_or(0.0);
                if p + 1e-6 < prev {
                    mono = false;
                }
                prev = p;
                trace.push(p);
            }
            let first = trace[0];
            let last = trace[8];
            let mid = trace[4];
            // 坏：恒 0（追不上）、或中间没有过渡（整句一起亮）、或倒退。
            let is_bad = !mono || last < 0.9 || first > 0.1 || (mid <= 0.001 || mid >= 0.999);
            if is_bad {
                bad_rows += 1;
            }
            let bar: String = trace
                .iter()
                .map(|p| match (*p * 8.0) as i32 {
                    0..=1 => '·',
                    2..=3 => '-',
                    4..=5 => '=',
                    6..=7 => '+',
                    _ => '#',
                })
                .collect();
            println!(
                "   [{}] {:>6.2}s..{:>6.2}s {} 首={:.2} 中={:.2} 末={:.2} {}",
                if is_bad { "坏" } else { "好" },
                l.start.as_secs_f32(),
                l.end.as_secs_f32(),
                bar,
                first,
                mid,
                last,
                l.text.chars().take(10).collect::<String>()
            );
        }
        grand_ok += word_lines.len().saturating_sub(bad_rows);
        grand_bad += bad_rows;
        println!("   小计：抽检 {} 行，坏 {} 行\n", word_lines.len().min(6), bad_rows);
    }

    println!("# 汇总：好 {grand_ok} 行 / 坏 {grand_bad} 行");
}
