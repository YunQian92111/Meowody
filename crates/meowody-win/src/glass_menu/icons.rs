// SPDX-License-Identifier: GPL-3.0-only
//! 右键菜单图标：把 mockup 里的 SVG path 直接光栅化成覆盖率遮罩。
//!
//! 设计稿里 6 个图标（上一首 / 暂停 / 下一首 / 设置 / 隐藏媒体条 / 退出）都是
//! Lucide 风格的 24×24 线性路径或简单的填充图形。旧实现用 `Segoe Fluent Icons`
//! 字形代替，和稿面的形状对不上；这里自带一个小解析器（支持 `M L H V C S Q T A Z`
//! 的绝对/相对形式与隐式重复）与光栅器：
//!
//! * 填充：4×4 超采样的多边形并集点内判定；
//! * 描边：像素中心到线段集合的最短距离 → 解析覆盖率（圆头圆角，等价于胶囊并集）。
//!
//! 输出 `[0, 1]` 的覆盖率数组，由 painter 按当前态的颜色/透明度去叠。
//! 不依赖字体、不读磁盘、纯函数，方便单元测试。

/// 24×24 viewBox 内的一条路径。
pub(crate) struct PathDef {
    pub d: &'static str,
    /// 描边宽度（viewBox 单位）；0 表示不描边。
    pub stroke: f32,
    /// 是否填充。
    pub fill: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Icon {
    Previous,
    Next,
    Pause,
    Play,
    Settings,
    EyeOff,
    Power,
    Note,
    /// 批次 11：托盘菜单「关于…」。
    Info,
    /// 批次 11：托盘菜单「诊断信息…」。
    Activity,
    /// 批次 11：托盘菜单「打开日志文件夹」。
    Folder,
    /// 批次 11：托盘菜单「显示媒体条」勾选勾。
    Check,
}

impl Icon {
    /// 按 [`super::ACTIONS`] 下标取图标；播放/暂停按钮随 `playing` 切换。
    pub(crate) fn for_item(index: usize, playing: bool) -> Icon {
        match super::ACTIONS.get(index) {
            Some(super::GlassMenuAction::Previous) => Icon::Previous,
            Some(super::GlassMenuAction::TogglePlayPause) => {
                if playing {
                    Icon::Pause
                } else {
                    Icon::Play
                }
            }
            Some(super::GlassMenuAction::Next) => Icon::Next,
            Some(super::GlassMenuAction::OpenSettings) => Icon::Settings,
            Some(super::GlassMenuAction::HideMediaBar) => Icon::EyeOff,
            Some(super::GlassMenuAction::Quit) | None => Icon::Power,
        }
    }
}

const STROKE: f32 = 1.7;
const STROKE_BOLD: f32 = 2.2;

const PREV_LINE: &str = "M5.6 5.2v13.6";
const PREV_FILL: &str =
    "M19.1 6.05v11.9c0 .82-.92 1.3-1.58.82l-8.34-5.95a1 1 0 0 1 0-1.64l8.34-5.95c.66-.48 1.58 0 1.58.82Z";
const NEXT_LINE: &str = "M18.4 5.2v13.6";
const NEXT_FILL: &str =
    "M4.9 6.05v11.9c0 .82.92 1.3 1.58.82l8.34-5.95a1 1 0 0 0 0-1.64L6.48 5.23c-.66-.48-1.58 0-1.58.82Z";
const PAUSE_A: &str =
    "M7.8 5h1.3a1.4 1.4 0 0 1 1.4 1.4v11.2a1.4 1.4 0 0 1-1.4 1.4H7.8a1.4 1.4 0 0 1-1.4-1.4V6.4A1.4 1.4 0 0 1 7.8 5Z";
const PAUSE_B: &str =
    "M14.9 5h1.3a1.4 1.4 0 0 1 1.4 1.4v11.2a1.4 1.4 0 0 1-1.4 1.4h-1.3a1.4 1.4 0 0 1-1.4-1.4V6.4A1.4 1.4 0 0 1 14.9 5Z";
const PLAY_FILL: &str =
    "M8.8 5.2v13.6c0 .9.98 1.42 1.72.95l10.2-6.8a1.13 1.13 0 0 0 0-1.9l-10.2-6.8c-.74-.47-1.72.05-1.72.95Z";
const GEAR_BODY: &str = "M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z";
const GEAR_HUB: &str = "M15 12a3 3 0 1 1-6 0a3 3 0 1 1 6 0Z";

const EYE_A: &str = "M10.73 5.08A10.43 10.43 0 0 1 12 5c7 0 10 7 10 7a13.16 13.16 0 0 1-1.67 2.68";
const EYE_B: &str = "M6.61 6.61A13.526 13.526 0 0 0 2 12s3 7 10 7a9.74 9.74 0 0 0 5.39-1.61";
const EYE_SLASH: &str = "m2 2 20 20";
const EYE_PUPIL: &str = "M14.12 14.12a3 3 0 1 1-4.24-4.24";

const POWER_STEM: &str = "M12 2.5v9.5";
const POWER_ARC: &str = "M18.2 6.4a9 9 0 1 1-12.4 0";

const NOTE_STEM: &str = "M9 18V5l12-2v13";
const NOTE_DOT_A: &str = "M9 18a3 3 0 1 1-6 0a3 3 0 1 1 6 0Z";
const NOTE_DOT_B: &str = "M21 16a3 3 0 1 1-6 0a3 3 0 1 1 6 0Z";

const ICONS_PREV: &[PathDef] = &[
    PathDef {
        d: PREV_LINE,
        stroke: STROKE_BOLD,
        fill: false,
    },
    PathDef {
        d: PREV_FILL,
        stroke: 0.0,
        fill: true,
    },
];
const ICONS_NEXT: &[PathDef] = &[
    PathDef {
        d: NEXT_LINE,
        stroke: STROKE_BOLD,
        fill: false,
    },
    PathDef {
        d: NEXT_FILL,
        stroke: 0.0,
        fill: true,
    },
];
const ICONS_PAUSE: &[PathDef] = &[
    PathDef {
        d: PAUSE_A,
        stroke: 0.0,
        fill: true,
    },
    PathDef {
        d: PAUSE_B,
        stroke: 0.0,
        fill: true,
    },
];
const ICONS_PLAY: &[PathDef] = &[PathDef {
    d: PLAY_FILL,
    stroke: 0.0,
    fill: true,
}];
const ICONS_SETTINGS: &[PathDef] = &[
    PathDef {
        d: GEAR_BODY,
        stroke: STROKE,
        fill: false,
    },
    PathDef {
        d: GEAR_HUB,
        stroke: STROKE,
        fill: false,
    },
];
const ICONS_EYE_OFF: &[PathDef] = &[
    PathDef {
        d: EYE_A,
        stroke: STROKE,
        fill: false,
    },
    PathDef {
        d: EYE_B,
        stroke: STROKE,
        fill: false,
    },
    PathDef {
        d: EYE_SLASH,
        stroke: STROKE,
        fill: false,
    },
    PathDef {
        d: EYE_PUPIL,
        stroke: STROKE,
        fill: false,
    },
];
const ICONS_POWER: &[PathDef] = &[
    PathDef {
        d: POWER_STEM,
        stroke: STROKE,
        fill: false,
    },
    PathDef {
        d: POWER_ARC,
        stroke: STROKE,
        fill: false,
    },
];
const ICONS_NOTE: &[PathDef] = &[
    PathDef {
        d: NOTE_STEM,
        stroke: 1.8,
        fill: false,
    },
    PathDef {
        d: NOTE_DOT_A,
        stroke: 1.8,
        fill: false,
    },
    PathDef {
        d: NOTE_DOT_B,
        stroke: 1.8,
        fill: false,
    },
];
const INFO_CIRCLE: &str = "M12 3.3a8.7 8.7 0 1 1 0 17.4a8.7 8.7 0 1 1 0-17.4Z";
const INFO_STEM: &str = "M12 11.1v5.2";
const INFO_DOT: &str = "M12 7.6v0.01";
const ACTIVITY_LINE: &str = "M2.8 12.5h4.2l2.3-6 4.2 11.6 2.5-5.6h5.2";
const FOLDER_BODY: &str = "M3.4 7.5a2 2 0 0 1 2-2h3.5l2.1 2.3h7.6a2 2 0 0 1 2 2v7.2a2 2 0 0 1-2 2H5.4a2 2 0 0 1-2-2Z";
const FOLDER_FLAP: &str = "M3.6 10.6h16.8";
const CHECK_MARK: &str = "m5.2 12.7 4.5 4.6L18.9 7.4";

const ICONS_INFO: &[PathDef] = &[
    PathDef {
        d: INFO_CIRCLE,
        stroke: STROKE,
        fill: false,
    },
    PathDef {
        d: INFO_STEM,
        stroke: STROKE,
        fill: false,
    },
    PathDef {
        d: INFO_DOT,
        stroke: 2.4,
        fill: false,
    },
];
const ICONS_ACTIVITY: &[PathDef] = &[PathDef {
    d: ACTIVITY_LINE,
    stroke: STROKE,
    fill: false,
}];
const ICONS_FOLDER: &[PathDef] = &[
    PathDef {
        d: FOLDER_BODY,
        stroke: STROKE,
        fill: false,
    },
    PathDef {
        d: FOLDER_FLAP,
        stroke: 1.5,
        fill: false,
    },
];
const ICONS_CHECK: &[PathDef] = &[PathDef {
    d: CHECK_MARK,
    stroke: 3.4,
    fill: false,
}];

pub(crate) fn paths(icon: Icon) -> &'static [PathDef] {
    match icon {
        Icon::Previous => ICONS_PREV,
        Icon::Next => ICONS_NEXT,
        Icon::Pause => ICONS_PAUSE,
        Icon::Play => ICONS_PLAY,
        Icon::Settings => ICONS_SETTINGS,
        Icon::EyeOff => ICONS_EYE_OFF,
        Icon::Power => ICONS_POWER,
        Icon::Note => ICONS_NOTE,
        Icon::Info => ICONS_INFO,
        Icon::Activity => ICONS_ACTIVITY,
        Icon::Folder => ICONS_FOLDER,
        Icon::Check => ICONS_CHECK,
    }
}

// ===========================================================================
// SVG path 解析（只需要 polyline 近似）
// ===========================================================================

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SubPath {
    pub pts: Vec<(f32, f32)>,
    pub closed: bool,
}

struct Scanner<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Scanner<'a> {
    fn new(s: &'a str) -> Self {
        Self { b: s.as_bytes(), i: 0 }
    }

    fn skip(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b',' | b'\n' | b'\t' | b'\r') {
            self.i += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip();
        self.b.get(self.i).copied()
    }

    fn number(&mut self) -> Option<f32> {
        self.skip();
        let start = self.i;
        if self.i < self.b.len() && (self.b[self.i] == b'+' || self.b[self.i] == b'-') {
            self.i += 1;
        }
        let mut digits = false;
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
            digits = true;
        }
        if self.i < self.b.len() && self.b[self.i] == b'.' {
            self.i += 1;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
                digits = true;
            }
        }
        if !digits {
            self.i = start;
            return None;
        }
        if self.i < self.b.len() && (self.b[self.i] == b'e' || self.b[self.i] == b'E') {
            let save = self.i;
            self.i += 1;
            if self.i < self.b.len() && (self.b[self.i] == b'+' || self.b[self.i] == b'-') {
                self.i += 1;
            }
            let mut exp_digits = false;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
                exp_digits = true;
            }
            if !exp_digits {
                self.i = save;
            }
        }
        std::str::from_utf8(&self.b[start..self.i]).ok()?.parse::<f32>().ok()
    }

    /// 弧标志位：`0` / `1`，允许与后续数字紧贴（如 `a3 3 0 1 1-4.24-4.24`）。
    fn flag(&mut self) -> Option<bool> {
        self.skip();
        match self.b.get(self.i).copied()? {
            b'0' => {
                self.i += 1;
                Some(false)
            }
            b'1' => {
                self.i += 1;
                Some(true)
            }
            _ => None,
        }
    }
}

fn angle_between(ux: f32, uy: f32, vx: f32, vy: f32) -> f32 {
    let dot = ux * vx + uy * vy;
    let len = ((ux * ux + uy * uy) * (vx * vx + vy * vy)).sqrt();
    if len == 0.0 {
        return 0.0;
    }
    let a = (dot / len).clamp(-1.0, 1.0).acos();
    if ux * vy - uy * vx < 0.0 { -a } else { a }
}

/// SVG 端点式椭圆弧 → 采样点（不含起点）。
#[allow(clippy::too_many_arguments)]
fn arc_points(
    x1: f32,
    y1: f32,
    mut rx: f32,
    mut ry: f32,
    phi_deg: f32,
    large_arc: bool,
    sweep: bool,
    x2: f32,
    y2: f32,
) -> Vec<(f32, f32)> {
    rx = rx.abs();
    ry = ry.abs();
    if rx < 1e-6 || ry < 1e-6 || (x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6 {
        return vec![(x2, y2)];
    }
    let phi = phi_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx2 = (x1 - x2) * 0.5;
    let dy2 = (y1 - y2) * 0.5;
    let x1p = cos_phi * dx2 + sin_phi * dy2;
    let y1p = -sin_phi * dx2 + cos_phi * dy2;

    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let k = lambda.sqrt();
        rx *= k;
        ry *= k;
    }
    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = rx2 * y1p2 + ry2 * x1p2;
    let coef = if den <= 1e-12 {
        0.0
    } else {
        let sign = if large_arc != sweep { 1.0 } else { -1.0 };
        sign * (num / den).sqrt()
    };
    let cxp = coef * rx * y1p / ry;
    let cyp = -coef * ry * x1p / rx;
    let cx = cos_phi * cxp - sin_phi * cyp + (x1 + x2) * 0.5;
    let cy = sin_phi * cxp + cos_phi * cyp + (y1 + y2) * 0.5;

    let theta1 = angle_between(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut dtheta = angle_between((x1p - cxp) / rx, (y1p - cyp) / ry, (-x1p - cxp) / rx, (-y1p - cyp) / ry);
    if !sweep && dtheta > 0.0 {
        dtheta -= std::f32::consts::TAU;
    }
    if sweep && dtheta < 0.0 {
        dtheta += std::f32::consts::TAU;
    }
    let n = ((dtheta.abs() / (std::f32::consts::PI / 12.0)).ceil() as usize).max(2);
    let mut out = Vec::with_capacity(n);
    for k in 1..=n {
        let t = theta1 + dtheta * (k as f32 / n as f32);
        let (st, ct) = t.sin_cos();
        let x = cx + rx * ct * cos_phi - ry * st * sin_phi;
        let y = cy + rx * ct * sin_phi + ry * st * cos_phi;
        out.push((x, y));
    }
    out
}

fn push_cubic(out: &mut Vec<(f32, f32)>, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32)) {
    let n = 12usize;
    for k in 1..=n {
        let t = k as f32 / n as f32;
        let mt = 1.0 - t;
        let x = mt * mt * mt * p0.0 + 3.0 * mt * mt * t * p1.0 + 3.0 * mt * t * t * p2.0 + t * t * t * p3.0;
        let y = mt * mt * mt * p0.1 + 3.0 * mt * mt * t * p1.1 + 3.0 * mt * t * t * p2.1 + t * t * t * p3.1;
        out.push((x, y));
    }
}

fn push_quad(out: &mut Vec<(f32, f32)>, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) {
    let n = 10usize;
    for k in 1..=n {
        let t = k as f32 / n as f32;
        let mt = 1.0 - t;
        let x = mt * mt * p0.0 + 2.0 * mt * t * p1.0 + t * t * p2.0;
        let y = mt * mt * p0.1 + 2.0 * mt * t * p1.1 + t * t * p2.1;
        out.push((x, y));
    }
}

/// 解析一条 SVG path 的 `d`，返回折线近似后的子路径。
pub(crate) fn parse_path(d: &str) -> Vec<SubPath> {
    let mut sc = Scanner::new(d);
    let mut subs: Vec<SubPath> = Vec::new();
    let mut cur: Vec<(f32, f32)> = Vec::new();
    let mut pos = (0.0f32, 0.0f32);
    let mut start = (0.0f32, 0.0f32);
    let mut last_cmd = 0u8;
    let mut last_cubic: Option<(f32, f32)> = None;
    let mut last_quad: Option<(f32, f32)> = None;
    let mut cmd = 0u8;

    let abs = |c: u8| c.is_ascii_uppercase();

    while let Some(c) = sc.peek() {
        if c.is_ascii_alphabetic() {
            cmd = c;
            sc.i += 1;
        } else if cmd == 0 {
            break;
        } else if last_cmd == b'M' {
            cmd = b'L';
        } else if last_cmd == b'm' {
            cmd = b'l';
        }
        last_cmd = cmd;
        let upper = cmd.to_ascii_uppercase();
        match upper {
            b'Z' => {
                if !cur.is_empty() {
                    subs.push(SubPath {
                        pts: std::mem::take(&mut cur),
                        closed: true,
                    });
                }
                pos = start;
                last_cubic = None;
                last_quad = None;
                continue;
            }
            b'M' => {
                let Some(x) = sc.number() else { break };
                let Some(y) = sc.number() else { break };
                let p = if abs(cmd) { (x, y) } else { (pos.0 + x, pos.1 + y) };
                if !cur.is_empty() {
                    subs.push(SubPath {
                        pts: std::mem::take(&mut cur),
                        closed: false,
                    });
                }
                cur = vec![p];
                pos = p;
                start = p;
                last_cubic = None;
                last_quad = None;
                continue;
            }
            b'L' => {
                let Some(x) = sc.number() else { break };
                let Some(y) = sc.number() else { break };
                let p = if abs(cmd) { (x, y) } else { (pos.0 + x, pos.1 + y) };
                if cur.is_empty() {
                    cur.push(pos);
                }
                cur.push(p);
                pos = p;
                last_cubic = None;
                last_quad = None;
            }
            b'H' => {
                let Some(x) = sc.number() else { break };
                let nx = if abs(cmd) { x } else { pos.0 + x };
                if cur.is_empty() {
                    cur.push(pos);
                }
                pos = (nx, pos.1);
                cur.push(pos);
                last_cubic = None;
                last_quad = None;
            }
            b'V' => {
                let Some(y) = sc.number() else { break };
                let ny = if abs(cmd) { y } else { pos.1 + y };
                if cur.is_empty() {
                    cur.push(pos);
                }
                pos = (pos.0, ny);
                cur.push(pos);
                last_cubic = None;
                last_quad = None;
            }
            b'C' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    sc.number(),
                    sc.number(),
                    sc.number(),
                    sc.number(),
                    sc.number(),
                    sc.number(),
                ) else {
                    break;
                };
                let p1 = if abs(cmd) { (x1, y1) } else { (pos.0 + x1, pos.1 + y1) };
                let p2 = if abs(cmd) { (x2, y2) } else { (pos.0 + x2, pos.1 + y2) };
                let p3 = if abs(cmd) { (x, y) } else { (pos.0 + x, pos.1 + y) };
                if cur.is_empty() {
                    cur.push(pos);
                }
                push_cubic(&mut cur, pos, p1, p2, p3);
                pos = p3;
                last_cubic = Some(p2);
                last_quad = None;
            }
            b'S' => {
                let (Some(x2), Some(y2), Some(x), Some(y)) = (sc.number(), sc.number(), sc.number(), sc.number())
                else {
                    break;
                };
                let p1 = match last_cubic {
                    Some(c) => (2.0 * pos.0 - c.0, 2.0 * pos.1 - c.1),
                    None => pos,
                };
                let p2 = if abs(cmd) { (x2, y2) } else { (pos.0 + x2, pos.1 + y2) };
                let p3 = if abs(cmd) { (x, y) } else { (pos.0 + x, pos.1 + y) };
                if cur.is_empty() {
                    cur.push(pos);
                }
                push_cubic(&mut cur, pos, p1, p2, p3);
                pos = p3;
                last_cubic = Some(p2);
                last_quad = None;
            }
            b'Q' => {
                let (Some(x1), Some(y1), Some(x), Some(y)) = (sc.number(), sc.number(), sc.number(), sc.number())
                else {
                    break;
                };
                let p1 = if abs(cmd) { (x1, y1) } else { (pos.0 + x1, pos.1 + y1) };
                let p2 = if abs(cmd) { (x, y) } else { (pos.0 + x, pos.1 + y) };
                if cur.is_empty() {
                    cur.push(pos);
                }
                push_quad(&mut cur, pos, p1, p2);
                pos = p2;
                last_quad = Some(p1);
                last_cubic = None;
            }
            b'T' => {
                let (Some(x), Some(y)) = (sc.number(), sc.number()) else {
                    break;
                };
                let p1 = match last_quad {
                    Some(c) => (2.0 * pos.0 - c.0, 2.0 * pos.1 - c.1),
                    None => pos,
                };
                let p2 = if abs(cmd) { (x, y) } else { (pos.0 + x, pos.1 + y) };
                if cur.is_empty() {
                    cur.push(pos);
                }
                push_quad(&mut cur, pos, p1, p2);
                pos = p2;
                last_quad = Some(p1);
                last_cubic = None;
            }
            b'A' => {
                let (Some(rx), Some(ry), Some(rot)) = (sc.number(), sc.number(), sc.number()) else {
                    break;
                };
                let (Some(large), Some(sweep)) = (sc.flag(), sc.flag()) else {
                    break;
                };
                let (Some(x), Some(y)) = (sc.number(), sc.number()) else {
                    break;
                };
                let p = if abs(cmd) { (x, y) } else { (pos.0 + x, pos.1 + y) };
                if cur.is_empty() {
                    cur.push(pos);
                }
                cur.extend(arc_points(pos.0, pos.1, rx, ry, rot, large, sweep, p.0, p.1));
                pos = p;
                last_cubic = None;
                last_quad = None;
            }
            _ => break,
        }
    }
    if !cur.is_empty() {
        subs.push(SubPath {
            pts: cur,
            closed: false,
        });
    }
    subs
}

// ===========================================================================
// 光栅化
// ===========================================================================

pub(crate) struct IconMask {
    pub w: usize,
    pub h: usize,
    pub cov: Vec<f32>,
}

fn point_in_poly(pts: &[(f32, f32)], x: f32, y: f32) -> bool {
    let mut inside = false;
    let n = pts.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if (yi > y) != (yj > y) {
            let x_cross = (xj - xi) * (y - yi) / (yj - yi) + xi;
            if x < x_cross {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

fn dist_point_seg(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let abx = b.0 - a.0;
    let aby = b.1 - a.1;
    let len2 = abx * abx + aby * aby;
    if len2 <= 1e-12 {
        return ((px - a.0).powi(2) + (py - a.1).powi(2)).sqrt();
    }
    let t = (((px - a.0) * abx + (py - a.1) * aby) / len2).clamp(0.0, 1.0);
    let qx = a.0 + abx * t;
    let qy = a.1 + aby * t;
    ((px - qx).powi(2) + (py - qy).powi(2)).sqrt()
}

fn bbox_of(subs: &[SubPath], pad: f32) -> (f32, f32, f32, f32) {
    let mut minx = f32::MAX;
    let mut maxx = f32::MIN;
    let mut miny = f32::MAX;
    let mut maxy = f32::MIN;
    for sp in subs {
        for &(x, y) in &sp.pts {
            minx = minx.min(x);
            maxx = maxx.max(x);
            miny = miny.min(y);
            maxy = maxy.max(y);
        }
    }
    (minx - pad, miny - pad, maxx + pad, maxy + pad)
}

/// 把图标光栅化到 `size_dev × size_dev` 的覆盖率遮罩（设备像素）。
pub(crate) fn rasterize(icon: Icon, size_dev: f32) -> IconMask {
    let n = size_dev.ceil().max(1.0) as usize;
    let mut cov = vec![0f32; n * n];
    let u = 24.0 / size_dev; // 每个设备像素对应的 viewBox 单位
    for def in paths(icon) {
        let subs = parse_path(def.d);
        if subs.is_empty() {
            continue;
        }
        let pad = if def.stroke > 0.0 { def.stroke * 0.5 + u } else { 0.0 };
        let (vx0, vy0, vx1, vy1) = bbox_of(&subs, pad);
        let x0 = ((vx0 / u).floor() as i32).clamp(0, n as i32) as usize;
        let y0 = ((vy0 / u).floor() as i32).clamp(0, n as i32) as usize;
        let x1 = ((vx1 / u).ceil() as i32).clamp(0, n as i32) as usize;
        let y1 = ((vy1 / u).ceil() as i32).clamp(0, n as i32) as usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let mut c = 0.0f32;
                if def.fill {
                    // 4×4 超采样填充（各闭合子路径取并集）。
                    let mut hits = 0u32;
                    for sy in 0..4 {
                        for sx in 0..4 {
                            let vx = (x as f32 + (sx as f32 + 0.5) / 4.0) * u;
                            let vy = (y as f32 + (sy as f32 + 0.5) / 4.0) * u;
                            if subs.iter().any(|sp| sp.closed && point_in_poly(&sp.pts, vx, vy)) {
                                hits += 1;
                            }
                        }
                    }
                    c = hits as f32 / 16.0;
                }
                if def.stroke > 0.0 {
                    let px = (x as f32 + 0.5) * u;
                    let py = (y as f32 + 0.5) * u;
                    let half = def.stroke * 0.5;
                    let mut dmin = f32::MAX;
                    for sp in &subs {
                        let m = sp.pts.len();
                        if m < 2 {
                            continue;
                        }
                        for i in 0..m - 1 {
                            dmin = dmin.min(dist_point_seg(px, py, sp.pts[i], sp.pts[i + 1]));
                        }
                        if sp.closed {
                            dmin = dmin.min(dist_point_seg(px, py, sp.pts[m - 1], sp.pts[0]));
                        }
                    }
                    let sc = (0.5 - (dmin - half) / u).clamp(0.0, 1.0);
                    c = c.max(sc);
                }
                if c > 0.0 {
                    let idx = y * n + x;
                    cov[idx] = cov[idx].max(c);
                }
            }
        }
    }
    IconMask { w: n, h: n, cov }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bbox(mask: &IconMask) -> (usize, usize, usize, usize) {
        let mut x0 = mask.w;
        let mut y0 = mask.h;
        let mut x1 = 0usize;
        let mut y1 = 0usize;
        for y in 0..mask.h {
            for x in 0..mask.w {
                if mask.cov[y * mask.w + x] > 0.05 {
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x + 1);
                    y1 = y1.max(y + 1);
                }
            }
        }
        (x0, y0, x1, y1)
    }

    #[test]
    fn parses_basic_shapes_and_implicit_repeats() {
        let subs = parse_path("M2 3h4v5H2z");
        assert_eq!(subs.len(), 1);
        assert!(subs[0].closed);
        assert_eq!(subs[0].pts.first().copied(), Some((2.0, 3.0)));
        // `z` 是隐式闭合：`pts` 不重复首点（闭合边由 `closed` 标记，末点 → 首点）。
        assert_eq!(subs[0].pts.last().copied(), Some((2.0, 8.0)));

        // 隐式重复：M 后第二对坐标按 L 处理。
        let subs = parse_path("M0 0 10 0 10 10z");
        assert_eq!(subs.len(), 1);
        assert!(subs[0].pts.len() >= 3);
        assert_eq!(subs[0].pts[1], (10.0, 0.0));
        assert_eq!(subs[0].pts[2], (10.0, 10.0));
    }

    #[test]
    fn parses_arcs_into_a_closed_circle_like_loop() {
        // 设置齿轮的中心圆：两段 180° 弧拼成整圆。
        let subs = parse_path(GEAR_HUB);
        assert_eq!(subs.len(), 1);
        assert!(subs[0].closed);
        let (x0, y0, x1, y1) = bbox_of(&subs, 0.0);
        assert!((x0 - 9.0).abs() < 0.05, "x0={x0}");
        assert!((x1 - 15.0).abs() < 0.05, "x1={x1}");
        assert!((y0 - 9.0).abs() < 0.05, "y0={y0}");
        assert!((y1 - 15.0).abs() < 0.05, "y1={y1}");
    }

    #[test]
    fn all_icons_parse_to_non_empty_paths() {
        let icons = [
            Icon::Previous,
            Icon::Next,
            Icon::Pause,
            Icon::Play,
            Icon::Settings,
            Icon::EyeOff,
            Icon::Power,
            Icon::Note,
            Icon::Info,
            Icon::Activity,
            Icon::Folder,
            Icon::Check,
        ];
        for icon in icons {
            for def in paths(icon) {
                let subs = parse_path(def.d);
                assert!(!subs.is_empty(), "{icon:?} 的路径解析为空: {}", def.d);
                for sp in &subs {
                    for &(x, y) in &sp.pts {
                        assert!(x.is_finite() && y.is_finite(), "{icon:?} 出现非有限坐标");
                        assert!((-2.0..=26.0).contains(&x), "{icon:?} x={x} 超出 viewBox");
                        assert!((-2.0..=26.0).contains(&y), "{icon:?} y={y} 超出 viewBox");
                    }
                }
            }
        }
    }

    #[test]
    fn rasterized_icons_have_reasonable_ink() {
        for icon in [
            Icon::Previous,
            Icon::Next,
            Icon::Pause,
            Icon::Play,
            Icon::Settings,
            Icon::EyeOff,
            Icon::Power,
        ] {
            let mask = rasterize(icon, 21.25);
            let ink = mask.cov.iter().filter(|c| **c > 0.05).count();
            let (x0, y0, x1, y1) = bbox(&mask);
            assert!(ink > 20, "{icon:?} 几乎没有像素: {ink}");
            assert!(ink < mask.w * mask.h / 2, "{icon:?} 覆盖过大: {ink}");
            let (w, h) = (x1 - x0, y1 - y0);
            assert!(w >= 10 && h >= 10, "{icon:?} 墨迹范围太小: {w}x{h}");
            assert!(w <= 22 && h <= 22, "{icon:?} 墨迹超出 17px 逻辑盒: {w}x{h}");
        }
    }

    #[test]
    fn pause_and_play_differ_measurably() {
        let pause = rasterize(Icon::Pause, 21.25);
        let play = rasterize(Icon::Play, 21.25);
        let pi: f32 = pause.cov.iter().sum();
        let pl: f32 = play.cov.iter().sum();
        assert!(pi > 0.0 && pl > 0.0);
        assert!((pi - pl).abs() > 5.0, "暂停与播放的墨量太接近: {pi} vs {pl}");
    }

    #[test]
    fn icon_for_item_matches_order_and_play_state() {
        assert_eq!(Icon::for_item(0, true), Icon::Previous);
        assert_eq!(Icon::for_item(1, true), Icon::Pause);
        assert_eq!(Icon::for_item(1, false), Icon::Play);
        assert_eq!(Icon::for_item(2, false), Icon::Next);
        assert_eq!(Icon::for_item(3, false), Icon::Settings);
        assert_eq!(Icon::for_item(4, false), Icon::EyeOff);
        assert_eq!(Icon::for_item(5, false), Icon::Power);
        assert_eq!(super::super::ACTIONS.len(), 6);
        assert_eq!(Icon::for_item(6, false), Icon::Power);
    }
}
