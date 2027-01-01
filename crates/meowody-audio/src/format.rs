// SPDX-License-Identifier: GPL-3.0-only
//! 采样格式解码与下混。
//!
//! 本模块是**纯函数**（NF-6.1）：输入是一段原始字节 + 一个 [`MixFormat`]，
//! 输出是单声道 `f32` 样本。没有设备、没有线程、没有 `unsafe`。
//!
//! # 为什么要自己写
//!
//! `wasapi` crate 只给原始字节（`read_from_device`），解码是调用方的事。
//! 已排除 `dasp` / `audioadapter` —— 我们只需四种容器格式
//! （16 位 int / 24 位 int（3 字节或 24-in-32）/ 32 位 int / 32 位 float），
//! 各写 6~10 行比引一个框架更可控，也更容易钉死单测。
//!
//! # 容器与有效位
//!
//! 24 位音频在 WASAPI 里有两种常见容器（AC-4.2 要求 16/24/32float 都支持）：
//!
//! - **24-in-24**：每样本 3 字节（`blockalign / channels == 3`）。少见但存在。
//! - **24-in-32**：每样本 4 字节，低 8 位是填充（`wValidBitsPerSample == 24`、
//!   `wBitsPerSample == 32`）。这是 Windows 混音器最常见的 24 位形式。
//!
//! 两者必须用**有效位**做缩放，否则 24-in-32 会比实际响 256 倍。

/// WASAPI 混音格式（`GetMixFormat` 的结果，运行时读取，不硬编码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixFormat {
    /// 采样率（Hz）。
    pub sample_rate: u32,
    /// 声道数。
    pub channels: u16,
    /// 每个样本占用的容器字节数（`blockalign / channels`）。
    pub bytes_per_sample: u16,
    /// 有效位深（24-in-32 时是 24）。
    pub valid_bits: u16,
    /// `true` = IEEE float，`false` = 整数 PCM。
    pub is_float: bool,
}

impl MixFormat {
    /// 每帧字节数。
    pub fn block_align(&self) -> usize {
        self.bytes_per_sample as usize * self.channels as usize
    }

    /// 判断该格式能否被本模块解码。
    pub fn is_supported(&self) -> bool {
        if self.channels == 0 || self.sample_rate == 0 {
            return false;
        }
        if self.is_float {
            // 只支持 32 位 float（WASAPI 混音器的标准浮点格式）。
            // 16 位 float 不存在；64 位 float 不是 GetMixFormat 的输出。
            self.bytes_per_sample == 4
        } else {
            // 整数：容器 16 / 24 / 32 字节宽，有效位必须 <= 容器位宽。
            let container_bits = self.bytes_per_sample as u32 * 8;
            matches!(self.bytes_per_sample, 2..=4) && self.valid_bits as u32 <= container_bits
        }
    }

    /// 把一帧的 `channels` 个样本解码成 `f32`（满刻度 = 1.0）。
    ///
    /// `frame` 必须至少 `block_align()` 字节；不足时返回全零（不 panic）。
    pub fn decode_frame(&self, frame: &[u8], out: &mut Vec<f32>) {
        out.clear();
        let n = self.channels as usize;
        if frame.len() < self.block_align() {
            out.resize(n, 0.0);
            return;
        }
        let bps = self.bytes_per_sample as usize;
        for ch in 0..n {
            let s = &frame[ch * bps..(ch + 1) * bps];
            out.push(self.decode_sample(s));
        }
    }

    /// 解码单个样本。
    ///
    /// 缩放口径：**满刻度 = 1.0**。
    ///
    /// - float32：直接取值（WASAPI 的 float 已经是 −1.0..1.0）。
    /// - int：除以 `2^(valid_bits-1)`。16 位时 −32768 → −1.0、32767 → 0.99997。
    ///   这是标准写法（`i16 as f32 / 32768.0`），不是「除以 32767」——
    ///   后者会让 −1.0 无法表示，且正负不对称。
    fn decode_sample(&self, s: &[u8]) -> f32 {
        match (self.is_float, self.bytes_per_sample) {
            (true, 4) => f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
            (false, 2) => {
                let v = i16::from_le_bytes([s[0], s[1]]) as f32;
                let scale = 2f32.powi(self.valid_bits.min(16) as i32 - 1);
                v / scale
            }
            (false, 3) => {
                // 24 位小端、3 字节容器：s[0] 最低、s[2] 最高。
                // 拼接后左移再算术右移 8 位，把 bit23 符号扩展到 i32。
                let packed = (s[0] as i32) | ((s[1] as i32) << 8) | ((s[2] as i32) << 16);
                let v = ((packed << 8) >> 8) as f32;
                let scale = 2f32.powi(self.valid_bits.min(24) as i32 - 1);
                v / scale
            }
            (false, 4) => {
                // 4 字节容器（可能是 24-in-32，也可能是 32 位整数）。
                // 先按容器读成完整 i32，再右移掉填充位，得到有效位下的有符号值。
                let raw = i32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                let valid = self.valid_bits.clamp(1, 32) as u32;
                let shift = 32 - valid;
                let v = (raw >> shift) as f32;
                let scale = 2f32.powi(valid as i32 - 1);
                v / scale
            }
            _ => 0.0,
        }
    }
}

/// 把多声道样本下混成单声道（**取平均**，不是求和）。
///
/// # 为什么是平均而不是求和
///
/// 需求 §FR-4 的原文是「多声道求和下混单声道」，这是一处**有意的偏离**：
///
/// - **求和**：5.1 的 6 个声道各 0.5 幅度时，和是 3.0。0 dBFS 对应 1.0，直接溢出 9.5 dB；
///   7.1（8 声道）溢出 12 dB。AC-4.2 明确要求 6/8 声道都能跑，求和会让这两档的频谱
///   **永远顶格**（所有柱子贴在 1.0），等于测不出内容。
/// - **平均**：对立体声且 L=R 的音乐（绝大多数情况），平均 = 单声道的正确幅度；
///   对不相关的内容，平均比求和低 3 dB，仍在 −60 dB 的动态范围里。
///
/// 它不是「更弱」，而是把满刻度定义在「所有声道都满幅」这个物理上限上。
///
/// 空输入返回 0.0（不除零）。
pub fn downmix(channels: &[f32]) -> f32 {
    if channels.is_empty() {
        return 0.0;
    }
    let mut sum = 0.0f32;
    for &c in channels {
        sum += if c.is_finite() { c } else { 0.0 };
    }
    let v = sum / channels.len() as f32;
    if v.is_finite() { v } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt_16(sr: u32, ch: u16) -> MixFormat {
        MixFormat {
            sample_rate: sr,
            channels: ch,
            bytes_per_sample: 2,
            valid_bits: 16,
            is_float: false,
        }
    }

    fn fmt_f32(sr: u32, ch: u16) -> MixFormat {
        MixFormat {
            sample_rate: sr,
            channels: ch,
            bytes_per_sample: 4,
            valid_bits: 32,
            is_float: true,
        }
    }

    fn fmt_24in32(sr: u32, ch: u16) -> MixFormat {
        MixFormat {
            sample_rate: sr,
            channels: ch,
            bytes_per_sample: 4,
            valid_bits: 24,
            is_float: false,
        }
    }

    // ---- 格式判定 ----

    #[test]
    fn supported_formats_match_ac_4_2() {
        for sr in [44_100u32, 48_000, 96_000] {
            for ch in [1u16, 2, 6, 8] {
                assert!(fmt_16(sr, ch).is_supported(), "16bit {sr}/{ch}ch 应支持");
                assert!(fmt_f32(sr, ch).is_supported(), "f32 {sr}/{ch}ch 应支持");
                assert!(fmt_24in32(sr, ch).is_supported(), "24in32 {sr}/{ch}ch 应支持");
            }
        }
    }

    #[test]
    fn unsupported_formats_are_rejected() {
        let mut f = fmt_f32(48000, 2);
        f.bytes_per_sample = 8;
        assert!(!f.is_supported(), "float64 不支持");
        let mut f = fmt_16(48000, 2);
        f.valid_bits = 24;
        assert!(!f.is_supported(), "16 位容器装 24 位有效位不合法");
        let mut f = fmt_16(48000, 0);
        f.channels = 0;
        assert!(!f.is_supported(), "0 声道不支持");
        let mut f = fmt_16(0, 2);
        f.sample_rate = 0;
        assert!(!f.is_supported(), "0 采样率不支持");
    }

    #[test]
    fn block_align_is_bytes_times_channels() {
        assert_eq!(fmt_16(48000, 2).block_align(), 4);
        assert_eq!(fmt_f32(48000, 6).block_align(), 24);
        assert_eq!(fmt_16(44100, 8).block_align(), 16);
    }

    // ---- 解码：16 位 ----

    #[test]
    fn decode_i16_full_scale() {
        let f = fmt_16(48000, 2);
        // L = -32768（负满幅）, R = 32767（正满幅 - 1LSB）
        let mut frame = Vec::new();
        frame.extend_from_slice(&(-32768i16).to_le_bytes());
        frame.extend_from_slice(&32767i16.to_le_bytes());
        let mut out = Vec::new();
        f.decode_frame(&frame, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] + 1.0).abs() < 1e-6, "负满幅应为 -1.0，实际 {}", out[0]);
        assert!((out[1] - 0.999_969_5).abs() < 1e-6, "正满幅应接近 1.0，实际 {}", out[1]);
    }

    #[test]
    fn decode_i16_silence_is_zero() {
        let f = fmt_16(48000, 2);
        let frame = [0u8; 4];
        let mut out = Vec::new();
        f.decode_frame(&frame, &mut out);
        assert_eq!(out, vec![0.0, 0.0]);
    }

    // ---- 解码：24-in-32 ----

    #[test]
    fn decode_24_in_32_uses_valid_bits() {
        let f = fmt_24in32(48000, 1);
        // 24 位满幅左移 8 位放进 32 位容器：0x7FFFFF00
        let raw: i32 = 0x7FFF_FF00;
        let frame = raw.to_le_bytes();
        let mut out = Vec::new();
        f.decode_frame(&frame, &mut out);
        // 有效位 24 ⇒ 除 2^23 = 8388608；0x7FFFFF00 >> 8 = 0x7FFFFF = 8388607
        assert!((out[0] - 0.999_999_9).abs() < 1e-5, "实际 {}", out[0]);
        // 关键判据：如果误按 32 位缩放（除 2^31），结果会是 0.0039 —— 差 256 倍。
        assert!(out[0] > 0.99, "24-in-32 必须按有效位缩放，实际 {}", out[0]);
    }

    #[test]
    fn decode_24_in_32_negative_full_scale() {
        let f = fmt_24in32(48000, 1);
        let raw: i32 = i32::MIN; // 0x80000000 >> 8 = 0xFF800000 = -8388608
        let frame = raw.to_le_bytes();
        let mut out = Vec::new();
        f.decode_frame(&frame, &mut out);
        assert!((out[0] + 1.0).abs() < 1e-5, "实际 {}", out[0]);
    }

    // ---- 解码：24-in-24（3 字节容器）----

    #[test]
    fn decode_packed_24_byte_container() {
        let f = MixFormat {
            sample_rate: 48000,
            channels: 1,
            bytes_per_sample: 3,
            valid_bits: 24,
            is_float: false,
        };
        // 最大正 24 位：0xFF FF 7F（小端 3 字节）
        let frame = [0xFFu8, 0xFF, 0x7F];
        let mut out = Vec::new();
        f.decode_frame(&frame, &mut out);
        assert!((out[0] - 0.999_999_9).abs() < 1e-5, "实际 {}", out[0]);

        // 最小负 24 位：0x00 00 80
        let frame = [0x00u8, 0x00, 0x80];
        f.decode_frame(&frame, &mut out);
        assert!((out[0] + 1.0).abs() < 1e-5, "实际 {}", out[0]);
    }

    // ---- 解码：float32 ----

    #[test]
    fn decode_f32_passthrough() {
        let f = fmt_f32(96000, 2);
        let mut frame = Vec::new();
        frame.extend_from_slice(&0.5f32.to_le_bytes());
        frame.extend_from_slice(&(-0.25f32).to_le_bytes());
        let mut out = Vec::new();
        f.decode_frame(&frame, &mut out);
        assert_eq!(out, vec![0.5, -0.25]);
    }

    /// 全零帧必须正常处理，不能除零（任务书点名要求）。
    #[test]
    fn decode_all_zero_frame_is_fine() {
        for f in [fmt_16(44100, 2), fmt_f32(48000, 6), fmt_24in32(96000, 8)] {
            let frame = vec![0u8; f.block_align()];
            let mut out = Vec::new();
            f.decode_frame(&frame, &mut out);
            assert_eq!(out.len(), f.channels as usize);
            assert!(out.iter().all(|&v| v == 0.0), "全零帧必须解出全零");
            assert_eq!(downmix(&out), 0.0, "全零帧下混必须是 0，不能 NaN");
        }
    }

    /// 帧长不足时返回静音而不是 panic（设备刚拔时会读到短包）。
    #[test]
    fn short_frame_yields_silence_without_panic() {
        let f = fmt_16(48000, 2);
        let mut out = Vec::new();
        f.decode_frame(&[0x01], &mut out);
        assert_eq!(out, vec![0.0, 0.0]);
    }

    // ---- 下混 ----

    /// 任务书点名的用例：stereo L/R 相同 → 平均后等于原值（不是两倍）。
    #[test]
    fn downmix_stereo_equal_channels_preserves_amplitude() {
        assert!((downmix(&[0.5, 0.5]) - 0.5).abs() < 1e-6);
        assert!((downmix(&[-0.5, -0.5]) + 0.5).abs() < 1e-6);
    }

    /// 立体声反相（L = -R）会抵消 —— 这是「求和」和「平均」都会得到 0，属正确行为。
    #[test]
    fn downmix_stereo_out_of_phase_cancels() {
        assert!(downmix(&[0.5, -0.5]).abs() < 1e-6);
    }

    /// 6 / 8 声道都满幅时，下混结果仍是 -1.0..1.0（不溢出）。
    #[test]
    fn downmix_multichannel_does_not_overflow() {
        for n in [1usize, 2, 6, 8] {
            let ch = vec![1.0f32; n];
            let v = downmix(&ch);
            assert!((v - 1.0).abs() < 1e-6, "{n} 声道全满幅应得到 1.0，实际 {v}");
            let ch = vec![0.5f32; n];
            assert!((downmix(&ch) - 0.5).abs() < 1e-6);
        }
    }

    #[test]
    fn downmix_handles_empty_and_nan() {
        assert_eq!(downmix(&[]), 0.0);
        assert_eq!(downmix(&[f32::NAN, 0.5]), 0.25);
        assert!(downmix(&[f32::INFINITY, 0.5]).is_finite());
    }

    // ---- 跟解码联动的整体口径 ----

    /// 16 位立体声、左右都满幅 → 下混 1.0（不是 2.0）。
    #[test]
    fn end_to_end_i16_stereo_full_scale_is_unity() {
        let f = fmt_16(48000, 2);
        let mut frame = Vec::new();
        frame.extend_from_slice(&(-32768i16).to_le_bytes());
        frame.extend_from_slice(&(-32768i16).to_le_bytes());
        let mut out = Vec::new();
        f.decode_frame(&frame, &mut out);
        assert!((downmix(&out) + 1.0).abs() < 1e-6);
    }
}
