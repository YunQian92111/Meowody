// SPDX-License-Identifier: GPL-3.0-only
//! wgpu 设备 + 离屏渲染 + GPU→CPU 回读（R-1 方案 (a) 的渲染半段）。
//!
//! # 链路
//!
//! ```text
//! Scene ──► 顶点缓冲 ──► 离屏纹理 (Bgra8Unorm, 预乘) ──► copy_texture_to_buffer
//!                                                          │
//!                                              map_async + poll(wait) ──► Frame
//! ```
//!
//! # 关键实现约束（全部实测过）
//!
//! 1. `copy_texture_to_buffer` 的 `bytes_per_row` **必须是 256 的倍数**（wgpu-types 的
//!    `TexelCopyBufferLayout` 文档明写）。108 Px 宽 → 432 字节 → 必须 pad 到 512。
//!    因此回读缓冲每行比 `Frame` 多 `padding` 字节，拷出来时要逐行裁掉。
//! 2. `map_async` 的回调只有在 `device.poll(PollType::Wait)` 之后（或之后某次 poll）
//!    才会被调用。测试里用 `PollType::wait_indefinitely()`，这与 R-1 的「同步拿一帧」
//!    语义一致（渲染线程独占设备，不与其他线程共享队列）。
//! 3. 纹理尺寸变化（DPI 切换、任务栏旋转）必须重建纹理、视图与回读缓冲；本结构把
//!    「尺寸」作为缓存键，`resize()` 惰性重建。
//! 4. `Queue::submit` 返回的 `SubmissionIndex` 传进 `PollType::Wait` 可避免等待后续提交。

mod shader;

use std::sync::mpsc;

use wgpu::util::DeviceExt as _;

use crate::color::Rgba8;
use crate::frame::{Frame, FrameStats};
use crate::scene::{GpuVertex, Scene};
use crate::text::{TextItem, TextLayer};

/// 等待 GPU 完成并回读的策略。
///
/// # 为什么不是简单地 `PollType::Wait`
///
/// `PollType::Wait` 在 DX12 后端会**自旋**等 fence（实测 20 Hz 节奏下每帧烧 0.7% 单核）。
/// 我们的帧只要 0.5 ms 就算完，而预算
/// 有 50 ms，没必要自旋。改成「非阻塞 poll + 短睡眠让出 CPU」，实测降到 0.5%。
///
/// `SleepPoll` 的粒度取 100 µs：比一次 `Sleep(1)` 的 15.6 ms 定时器精度好得多
/// （Windows 的 `Sleep(1)` 实际 >1 ms，会把每帧额外拖慢），又比纯自旋省 CPU。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WaitStrategy {
    /// 非阻塞 `poll(Poll)` + `sleep(100µs)` 轮询（默认）。
    #[default]
    SleepPoll,
    /// `poll(PollType::Wait)` 阻塞/自旋等待（仅用于对照测量）。
    Blocking,
}

impl WaitStrategy {
    /// 短睡眠的粒度（微秒）。
    pub const SLEEP_POLL_MICROS: u64 = 100;
}

/// M-08：`wait_for_map` 在 SleepPoll 分支容忍的**连续** poll 错误次数。
///
/// 设备丢失后 `device.poll` 会持续报错而 map 回调永远不来——原实现吞掉错误
/// 无限自旋。超过这个次数就返回 `GpuError::MapFailed`，交由上层恢复流程。
const WAIT_FOR_MAP_MAX_POLL_ERRORS: u32 = 5;

/// 渲染层错误。
#[derive(Debug)]
pub enum GpuError {
    /// 没有可用的 DX12 适配器（无显卡 / 驱动异常 / 远程会话）。
    NoAdapter(String),
    /// 请求设备失败（特性或限制不满足）。
    NoDevice(String),
    /// 回读缓冲映射失败。
    MapFailed(String),
    /// 尺寸为 0（调用方应跳过这一帧而不是报错；这里保留变体用于断言）。
    EmptyTarget,
}

impl std::fmt::Display for GpuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAdapter(m) => write!(f, "没有可用的 wgpu 适配器：{m}"),
            Self::NoDevice(m) => write!(f, "无法创建 wgpu 设备：{m}"),
            Self::MapFailed(m) => write!(f, "回读缓冲映射失败：{m}"),
            Self::EmptyTarget => write!(f, "渲染目标尺寸为 0"),
        }
    }
}

impl std::error::Error for GpuError {}

/// 回读耗时的统计（微秒），累计自最近一次 [`GpuContext::reset_stats`]。
///
/// R-1 的出口条件「回读 <2 ms/帧」直接用 `p50_us` / `p95_us` / `max_us` 与 2000 比较。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadbackStats {
    pub frames: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
    /// `readback_us` 的总和，用于算平均值。
    pub total_readback_us: u64,
}

impl ReadbackStats {
    /// 从一组样本算统计（样本为微秒）。空样本返回全 0。
    pub fn from_samples(mut samples: Vec<u64>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        samples.sort_unstable();
        let n = samples.len();
        let percentile = |q: f64| -> u64 {
            let idx = ((n as f64 - 1.0) * q).round() as usize;
            samples[idx.min(n - 1)]
        };
        Self {
            frames: n as u64,
            p50_us: percentile(0.50),
            p95_us: percentile(0.95),
            max_us: samples[n - 1],
            total_readback_us: samples.iter().sum(),
        }
    }

    /// R-1 出口条件是否满足：`p95 < 2000 µs`。
    ///
    /// 用 p95 而不是 max 作为判据：偶发的单帧抖动（调度、电源管理）不应否定整条路径，
    /// 但 p95 必须稳定达标；`max_us` 仍会原样写进证据。
    pub fn meets_r1_threshold(&self) -> bool {
        self.frames > 0 && self.p95_us < 2000
    }
}

/// wgpu 设备与离屏渲染目标。
///
/// **必须在单一线程上使用**（`wgpu::Device` 是 Send+Sync，但本结构按 §8.2 由 render
/// 线程独占，避免加锁）。
impl GpuContext {
    /// 渲染目标的像素格式。**必须是 `Bgra8Unorm`（非 sRGB）**，理由见 crate 文档：
    /// `UpdateLayeredWindow` 要的是「已编码的 BGRA」，用 sRGB 格式会二次编码偏亮。
    pub const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
}

/// 按有效旋转方向分组的旋转层文字项。
///
/// 同一帧里可能同时出现**顺时针**和**逆时针**两种旋转项（右侧任务栏的英文歌词
/// 旋转段为 `+90`，hover 时间小字跟随场景为 `-90`），而一个 `TextLayer` 的
/// glyphon 顶点缓冲只能装一种排版，所以必须分组到 `text_rot_cw` / `text_rot_ccw`
/// 两层分别 prepare、分别经 `ROTATE_BLIT` 贴回。
struct RotatedGroups<'a> {
    cw: Vec<&'a TextItem>,
    ccw: Vec<&'a TextItem>,
}

pub struct GpuContext {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    vertex_buffer: wgpu::Buffer,
    vertex_capacity: u64,
    target: Option<Target>,
    /// 单调计时器：`Instant` 差值统一转微秒。
    stats: Vec<u64>,
    adapter_name: String,
    /// 等 GPU 完成的策略（默认 [`WaitStrategy::SleepPoll`]，见其文档）。
    wait_strategy: WaitStrategy,
    /// 已提交但尚未取走的帧（流水线化回读，见 [`Self::submit_frame`]）。
    pending: Option<PendingFrame>,
    /// **常驻**的 map 回执通道。
    ///
    /// 每帧新建 `mpsc::channel()` 要一次堆分配 + Arc 初始化，实测在 20 Hz 下
    /// 值几十 µs/帧。通道可以复用：每次 `map_async` 前把发送端克隆一份
    /// （只是 Arc 引用计数 +1），接收端 `try_recv` 取到结果后自然清空。
    map_tx: mpsc::Sender<Result<(), wgpu::BufferAsyncError>>,
    map_rx: mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
    /// 文字绘制层（M7）。`None` 表示初始化失败 —— 此时图元照常画，
    /// **只是没有文字**（功能降级，不是崩溃）。
    ///
    /// # v0.4 起拆成两层
    ///
    /// 竖排混排要求「同一帧里有的字转、有的字不转」：CJK 直立、拉丁整段躺下。
    /// 原来只有一个 `text` 加一个全帧布尔装不下，所以拆成多层：
    /// - `text_upright`：**不转**的那一层，直接画进主目标（含全部横排项与所有
    ///   `TextItem::vertical == true` 的直立段）。
    /// - `text_rot_cw`：**顺时针 `+90°`** 旋转层，画进横向中间纹理再 `ROTATE_BLIT` 贴回。
    ///   左侧任务栏的全部旋转项、以及英文歌词旋转段（见
    ///   `TextItem::rotation_override_deg`）都走这一层。
    /// - `text_rot_ccw`：**逆时针 `-90°`** 旋转层。右侧任务栏的旋转层默认逆时针，
    ///   用于 hover 时间小字等跟随任务栏朝向的文字；与英文歌词旋转段同帧出现时
    ///   必须分两层各自排版/贴回，不能混在同一个 glyphon 顶点缓冲里。
    ///
    /// 横排任务栏上旋转项恒空，这两层只做一次空 prepare（清顶点/裁剪图集），
    /// 不执行 `ROTATE_BLIT`。
    text_upright: Option<TextLayer>,
    /// 见 [`Self::text_upright`]。顺时针 +90 旋转层。
    text_rot_cw: Option<TextLayer>,
    /// 见 [`Self::text_upright`]。逆时针 -90 旋转层。
    text_rot_ccw: Option<TextLayer>,
    /// 右缘渐隐层（批次 6）：横排且带 [`TextItem::edge_fade_px`] 的文字项先画进
    /// 整幅离屏纹理，再由 `blit_faded_text` 用 [`shader::UPRIGHT_FADE`] 贴回主目标
    /// 并在屏幕 x 方向逐像素渐隐。
    ///
    /// 为什么单独一层而不是复用 `text_upright`：直立层直接画在主目标上，glyphon
    /// 只能整项一个颜色，没法在合成阶段改 alpha；而渐隐必须按「屏幕 x」逐像素做。
    /// 只在真有带渐隐带的横排项时才会 `prepare` 出内容并执行一次 blit ——
    /// 普通文字（无渐隐）不经过这一层，零额外开销。
    text_fade: Option<TextLayer>,
    /// 右缘渐隐合成管线（见 [`Self::text_fade`]）。构造时必定建好。
    fade: FadeBlit,
    /// 右缘渐隐用的整幅离屏纹理（与主目标同尺寸，预乘 alpha）。
    fade_tex: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// 离屏纹理尺寸（惰性重建的缓存键）。
    fade_size: (u32, u32),
    /// 旋转合成管线（竖排任务栏用）：把横向文字纹理按 90° 贴进主目标。
    /// 构造时必定建好；竖排是否画字只取决于旋转层是否建得起来。
    rot: RotBlit,
    /// 竖排时的「横向中间纹理」（含 view）。
    mid: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// 中间纹理的尺寸（作为惰性重建的缓存键）。
    mid_size: (u32, u32),
    /// 封面纹理：1×1 白图兜底，或最近一次 `set_cover` 上传的圆角封面。
    ///
    /// 构造时就必须存在（哪怕还是白图）：`@group(0)` 的纹理绑定不能为空，
    /// 否则整帧图元（包括纯色顶点）都会因为没有绑定组而被校验层丢弃。
    cover_tex: wgpu::Texture,
    /// 任务栏背景纹理：1×1 全透明兜底，或最近一次 `set_backdrop` 上传的预乘背景。
    ///
    /// 与封面同处一个 `@group(0)`（binding 2/3），所以即使这一帧没有背景顶点，
    /// 绑定组也始终完整。
    backdrop_tex: wgpu::Texture,
    /// 封面与背景共用的线性采样器（`linear` + `clamp-to-edge`）。
    ///
    /// 两者要求相同（覆盖整张纹理 / 1:1 或整数倍缩放）：线性过滤避免缩小和 DPI
    /// 缩放下出毛刺，clamp-to-edge 让 uv=1 的边不会采到另一侧的像素。
    texture_sampler: wgpu::Sampler,
    /// `@group(0)` 的唯一纹理绑定组：封面（binding 0/1）+ 背景（binding 2/3）。
    ///
    /// 非 `Option`：构造时就建好并始终有效，`set_cover` / `set_backdrop` 只换纹理
    /// 后重建它。这样三个 `render_*` 路径都不必判空，也不会出现「漏绑」。
    bind_group: wgpu::BindGroup,
    /// 已经上传过的封面的内容指纹（`0` = 未上传封面或最近一次上传用了 key == 0）。
    cover_key: u64,
    /// 当前 `cover_tex` 是否是一张上传过的封面（含 key == 0 的兜底上传）。
    ///
    /// 单靠 `cover_key != 0` 判断不够：`set_cover(Some(.., 0))` 按「总是上传」
    /// 兜底后 key 仍是 0，此时再调 `set_cover(None)` 也必须把纹理换回 1×1 白色。
    cover_uploaded: bool,
    /// 已经上传过的背景的内容指纹（`0` = 未上传自定义背景）。
    backdrop_key: u64,
    /// 当前 `backdrop_tex` 是否是一张上传过的自定义背景（含 key == 0 的兜底上传）。
    ///
    /// 单靠 `backdrop_key != 0` 判断不够：`set_backdrop(Some(.., 0))` 按「总是上传」
    /// 兜底后 key 仍是 0，此时再调 `set_backdrop(None)` 也必须把纹理换回 1×1 透明。
    backdrop_uploaded: bool,
    /// 封面 + 背景的绑定组布局（建管线时一起建，重建绑定组时复用）。
    texture_layout: wgpu::BindGroupLayout,
}

/// 旋转合成：把「横向」文字纹理按 90° 贴进主目标（竖排任务栏）。
///
/// # 为什么要有这一层
///
/// 竖排 host 是 48 宽 × 360 高。直接在窄条里排版会让 cosmic-text 逐字折行
/// （实测：「作词：胡如虹」被拆成一列竖字）。正确做法是先把文字排在
/// **360×48 的横向中间纹理**上，再整体旋转 90° 贴回——这也符合需求 §5.3
/// 「横竖为同一结构沿中心点旋转 90 度」。
struct RotBlit {
    pipeline: wgpu::RenderPipeline,
    bind_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// 顺时针（`+90`）参数缓冲。
    params_cw: wgpu::Buffer,
    /// 逆时针（`-90`）参数缓冲。
    ///
    /// 两个方向必须各用一份：同一帧里可能先录顺时针组、再录逆时针组，而
    /// `queue.write_buffer` 要等 `queue.submit` 时才真正落到 GPU —— 共用一份
    /// 缓冲时后写的 `dir` 会覆盖先录的那次 pass 读到的值（实证：右侧同时有
    /// 英文歌词段与 hover 时间时，英文段被按 `-90` 贴到了下半屏）。
    params_ccw: wgpu::Buffer,
}

impl RotBlit {
    fn new(device: &wgpu::Device) -> Self {
        const WGSL: &str = crate::gpu::shader::ROTATE_BLIT;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rotate-blit"),
            source: wgpu::ShaderSource::Wgsl(WGSL.into()),
        });

        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rotate-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rotate-pl"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rotate"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: GpuContext::TARGET_FORMAT,
                    // 文字纹理是**预乘 alpha**，所以用预乘混合把「透明区」留在原地。
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("rotate-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        let make_params = |label: &str| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                // `RotParams`：vec2<f32> dst(8) + f32 dir(4) + f32 fade_px(4)
                // + vec2<f32> fade_cross(8) = 24，按 16 对齐取 32。
                size: 32,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let params_cw = make_params("rotate-params-cw");
        let params_ccw = make_params("rotate-params-ccw");

        Self {
            pipeline,
            bind_layout,
            sampler,
            params_cw,
            params_ccw,
        }
    }
}

/// 右缘渐隐合成：把整幅直立文字离屏纹理 1:1 贴回主目标，并按屏幕 x 逐像素渐隐。
///
/// 与 [`RotBlit`] 同构（同一套 bind group 布局、同样的预乘混合），只是不旋转、
/// 参数换成 `(dst, fade_px, fade_end)`。见 [`shader::UPRIGHT_FADE`]。
struct FadeBlit {
    pipeline: wgpu::RenderPipeline,
    bind_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
}

impl FadeBlit {
    fn new(device: &wgpu::Device) -> Self {
        const WGSL: &str = crate::gpu::shader::UPRIGHT_FADE;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("upright-fade"),
            source: wgpu::ShaderSource::Wgsl(WGSL.into()),
        });
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fade-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fade-pl"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("upright-fade"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: GpuContext::TARGET_FORMAT,
                    // 与 RotBlit 同口径：文字纹理是预乘 alpha。
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("fade-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fade-params"),
            // `FadeParams`：dst vec2(8) + fade_px(4) + fade_end(4) = 16，按 16 对齐取 16。
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            bind_layout,
            sampler,
            params,
        }
    }
}

/// 已提交、等待取像素的一帧。
struct PendingFrame {
    width: u32,
    height: u32,
    padded: u32,
    unpadded: u32,
    /// 从开始编码到 `queue.submit()` 返回的 CPU 提交耗时（微秒）。
    ///
    /// 契约见 [`FrameStats::cpu_submit_us`]：这里只算提交，**不含** map 等待。
    cpu_submit_us: u64,
    /// `submit()` 返回的时刻，用于算「提交 → 像素可读」的真实回读耗时。
    submit_at: std::time::Instant,
}

impl PendingFrame {
    /// 汇总本帧耗时（`mapped_at` = 观察到 `map_async` 回调完成的时刻）。
    ///
    /// `cpu_submit_us` 取提交时实测值，`readback_us` 才是「提交返回到像素可读」。
    fn stats(&self, mapped_at: std::time::Instant, copy_us: u64) -> FrameStats {
        FrameStats {
            cpu_submit_us: self.cpu_submit_us,
            readback_us: probe_delta_us(self.submit_at, mapped_at),
            copy_us,
        }
    }
}

/// 微秒差（饱和到 u64）。
fn probe_delta_us(start: std::time::Instant, end: std::time::Instant) -> u64 {
    end.saturating_duration_since(start).as_micros() as u64
}

impl std::fmt::Debug for GpuContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuContext")
            .field("adapter", &self.adapter_name)
            .field("target", &self.target.as_ref().map(|t| (t.width, t.height)))
            .field("frames", &self.stats.len())
            .finish()
    }
}

/// 与渲染尺寸绑定的资源（纹理 / 视图 / 回读缓冲 / padding）。
struct Target {
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    readback: wgpu::Buffer,
    padded_bytes_per_row: u32,
    unpadded_bytes_per_row: u32,
}

impl GpuContext {
    /// 同步创建实例 + 适配器 + 设备 + 管线（低功耗优先）。
    ///
    /// # 选哪个 GPU 不是随便定的（M2 实测）
    ///
    /// 本机是混合显卡：144 dpi 的副屏（`\\.\DISPLAY1`）由 **NVIDIA RTX 4060** 驱动，
    /// Intel UHD 在该屏上**没有任何输出**。
    /// 任务栏媒体条就画在那块屏上，所以呈现链路的每一帧都要过 NVIDIA。
    ///
    /// `LowPower` 在这种拓扑下会选 Intel，导致每帧的 `UpdateLayeredWindow`
    /// 都要跨 GPU 传位图，CPU 增量实测 1.5%（超出 R-1 的 <1%）。
    /// 因此产品的默认值是 [`PowerPreference::HighPerformance`]，
    /// 低功耗路径只作为对照保留（[`Self::new_low_power`]）。
    pub fn new() -> Result<Self, GpuError> {
        Self::with_power_preference(wgpu::PowerPreference::HighPerformance)
    }

    /// 低功耗优先（核显）。仅用于 M2 的 A/B 对照测量。
    pub fn new_low_power() -> Result<Self, GpuError> {
        Self::with_power_preference(wgpu::PowerPreference::LowPower)
    }

    /// 高功耗优先（独显）。等价于 [`Self::new`]，名字更直白，供探针调用。
    pub fn new_high_performance() -> Result<Self, GpuError> {
        Self::with_power_preference(wgpu::PowerPreference::HighPerformance)
    }

    /// 按指定电源偏好创建。
    pub fn with_power_preference(power_preference: wgpu::PowerPreference) -> Result<Self, GpuError> {
        Self::with_fonts(power_preference, || None)
    }

    /// 按指定电源偏好创建，并可注入**已经建好**的字体系统。
    ///
    /// # 为什么允许注入（AC-NF4.3）
    ///
    /// `FontSystem::new()` 要扫描全部系统字体，本机实测 387 ms，而它原本
    /// 同步跑在这里，把首帧推到 487 ms（预算 400 ms）。调用方可以先用
    /// [`crate::FontPreload`] 在后台线程开始扫描，等这里需要时再取，
    /// 让字体扫描与 GPU 设备创建**并发**。
    ///
    /// `fonts` 是**延迟求值**的闭包，在 `request_device` 完成之后才调用。
    /// 这一点很关键：如果写成 `Option<FontSystem>` 参数，调用方就得先
    /// `take()`（阻塞等扫描）再进来，GPU 创建反而是后发生的，依然串行 ——
    /// 第一版正是这样，测出来首帧没变。
    ///
    /// 传 `|| None` 表示「就在这里同步建」——测试与探针走这条路，行为不变。
    pub fn with_fonts(
        power_preference: wgpu::PowerPreference,
        fonts: impl FnOnce() -> Option<cosmic_text::FontSystem>,
    ) -> Result<Self, GpuError> {
        Self::with_fonts_inner(power_preference, fonts)
    }

    /// 产品默认配置：高功耗优先 + 从后台预加载取字体。
    ///
    /// 把 `wgpu::PowerPreference` 挡在渲染层里，应用层不必依赖 wgpu
    /// （AC-NF7.6 的依赖边界）。
    pub fn new_with_preload(preload: crate::FontPreload) -> Result<Self, GpuError> {
        Self::with_fonts(wgpu::PowerPreference::HighPerformance, move || preload.take())
    }

    /// 按指定电源偏好创建。
    fn with_fonts_inner(
        power_preference: wgpu::PowerPreference,
        fonts: impl FnOnce() -> Option<cosmic_text::FontSystem>,
    ) -> Result<Self, GpuError> {
        // 分段计时（AC-NF4.3）：首帧超预算时必须知道到底慢在哪一段，
        // 否则只能猜。这些时间戳汇聚成一条 info 日志，正常运行时也留着——
        // 它每进程只打一次，成本可以忽略，而现场排障价值很大。
        let t0 = std::time::Instant::now();

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference,
            force_fallback_adapter: false,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .map_err(|e| GpuError::NoAdapter(e.to_string()))?;
        let t_adapter = t0.elapsed();

        let info = adapter.get_info();
        let adapter_name = format!("{} ({:?}, {})", info.name, info.device_type, info.backend);

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("meowody"),
            ..Default::default()
        }))
        .map_err(|e| GpuError::NoDevice(e.to_string()))?;
        let t_device = t0.elapsed();

        let (pipeline, vertex_buffer, vertex_capacity, texture_layout) = Self::build_pipeline(&device, &queue);
        let texture_sampler = Self::linear_clamp_sampler(&device);
        // 兜底纹理：封面 1×1 白（未上传封面时贴图模式的「颜色 = tint」），
        // 背景 1×1 全透明（未上传 / 已关闭背景时完全看不见）。两张都必须从构造起
        // 就在 `@group(0)` 里占好位，否则管线缺绑定、整次 draw 会被拒绝。
        let cover_tex = Self::upload_texture(&device, &queue, "cover", &[255, 255, 255, 255], 1, 1);
        let backdrop_tex = Self::upload_texture(&device, &queue, "backdrop", &[0, 0, 0, 0], 1, 1);
        let bind_group = Self::make_bind_group(&device, &texture_layout, &cover_tex, &backdrop_tex, &texture_sampler);
        let t_pipeline = t0.elapsed();
        let (map_tx, map_rx) = mpsc::channel();

        // 文字层：建不起来不影响图元渲染（M7 的降级路径）。
        //
        // 字体系统在这里才取（`fonts()` 是闭包）：此时 `request_device` 已经
        // 完成，后台扫描与本段 GPU 初始化真正并行过了。见 `Self::with_fonts`。
        // 两层文字：各自一份 `TextLayer`（各自的 atlas 与顶点缓冲）。
        //
        // # 为什么要两份而不是一份画两次
        //
        // `TextLayer::prepare` 内部会 `clear()` 掉 glyphon 的顶点，同一层没法
        // 「先画一半到主目标、再画另一半到中间纹理」。两份 atlas 的内存代价
        // 是可控的（glyphon 的 atlas 按需增长，歌词只有两行十几个字）。
        //
        // `catch_unwind` 包住是因为字体系统初始化在没有字体目录的环境里会 panic，
        // 那时宁可没有文字也不能让整个 host 起不来。
        //
        // 两层**共用同一个 `FontSystem`**（包在 `Rc<RefCell<>>` 里）：各建一份要
        // 各扫一遍系统字体（387 ms/次），首帧直接翻倍。
        let fs = std::panic::catch_unwind(std::panic::AssertUnwindSafe(fonts))
            .ok()
            .flatten();
        // M-09：`fonts()` 没给（设备丢失重建走 `GpuContext::new()`）时也要先建
        // **一个**共享 `FontSystem`，而不是让下面三个 `TextLayer::new` 各扫一遍
        // 系统字体（实测 387 ms/次，重建路径 ≈ +0.8 s 卡顿，与 3 s 重建目标相悖）。
        // `FontSystem::new()` 在没有字体目录的环境里会 panic —— 那时回退到
        // 「每层各自建」（`TextLayer::new` 内部同样 catch_unwind），宁可没文字。
        let shared = fs.map(|f| std::rc::Rc::new(std::cell::RefCell::new(f))).or_else(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                std::rc::Rc::new(std::cell::RefCell::new(cosmic_text::FontSystem::new()))
            }))
            .ok()
        });
        let make = |shared: Option<std::rc::Rc<std::cell::RefCell<cosmic_text::FontSystem>>>| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match shared {
                Some(fs) => TextLayer::new_with_fonts(&device, &queue, Self::TARGET_FORMAT, fs),
                None => TextLayer::new(&device, &queue, Self::TARGET_FORMAT),
            }))
            .ok()
        };
        let text_upright = make(shared.clone());
        let text_rot_cw = make(shared.clone());
        let text_rot_ccw = make(shared.clone());
        let text_fade = make(shared);
        if text_upright.is_none() || text_rot_cw.is_none() || text_rot_ccw.is_none() {
            tracing::warn!("文字层初始化失败，歌词将不显示（其余功能正常）");
        }
        let t_text = t0.elapsed();

        let rot = RotBlit::new(&device);
        let fade = FadeBlit::new(&device);
        let t_done = t0.elapsed();

        tracing::info!(
            adapter_ms = t_adapter.as_millis() as u64,
            device_ms = t_device.as_millis() as u64,
            pipeline_ms = t_pipeline.as_millis() as u64,
            text_ms = t_text.as_millis() as u64,
            total_ms = t_done.as_millis() as u64,
            adapter = %adapter_name,
            "GPU 初始化分段耗时（AC-NF4.3 诊断）"
        );

        let this = Self {
            text_upright,
            text_rot_cw,
            text_rot_ccw,
            text_fade,
            fade,
            fade_tex: None,
            fade_size: (0, 0),
            rot,
            mid: None,
            mid_size: (0, 0),
            cover_tex,
            backdrop_tex,
            texture_sampler,
            bind_group,
            cover_key: 0,
            cover_uploaded: false,
            backdrop_key: 0,
            backdrop_uploaded: false,
            texture_layout,
            device,
            queue,
            pipeline,
            vertex_buffer,
            vertex_capacity,
            target: None,
            stats: Vec::new(),
            adapter_name,
            wait_strategy: WaitStrategy::default(),
            pending: None,
            map_tx,
            map_rx,
        };
        Ok(this)
    }

    /// 圆角矩形封面相对短边的圆角比例。用比例而非绝对像素：纹理源分辨率
    /// 各异（96/256/…），按比例裁才能在任意源上得到一致的视觉圆角。
    /// 显示尺寸 ~40 Px ⇒ 圆角 ~10 Px（0.25 明显圆角）。
    const COVER_CORNER_RATIO: f32 = meowody_core::appearance::COVER_CORNER_RATIO;

    /// 把一张 RGBA8 贴图裁成**圆角矩形**（原地修改，圆角外的像素抹成透明）。
    ///
    /// # 为什么在 CPU 侧一次性做，而不是在着色器里逐像素求交
    ///
    /// 1. **每帧只算一次**。上传由 `cover_key` 挡住（一首歌一次），
    ///    着色器方案则是每帧每个像素都要算 SDF。
    /// 2. **可以在没有 GPU 的环境里单测**。圆角矩形遮罩的正确性
    ///    （四角抹干净、中心不动、边缘抗锯齿）完全可以在纯 CPU 上钉死 ——
    ///    见 `round_rect_mask_*` 那几个测试。
    ///
    /// # 抗锯齿
    ///
    /// 用圆角矩形的解析 SDF：`q = |p| − (half − r)`，
    /// `d = length(max(q,0)) + min(max(q.x,q.y),0) − r`。1 Px 线性覆盖率
    /// `coverage = clamp(0.5 − d, 0, 1)`（盒式滤波），避免硬切锯齿。
    ///
    /// # 为什么 RGB 也要一起乘覆盖率
    ///
    /// 管线是 `PREMULTIPLIED_ALPHA_BLENDING`，着色器把采样当预乘值用
    /// （`tex.rgb * straight.rgb * a`）。预乘下 rgb 必须 ≤ alpha，否则
    /// 边缘会出现「alpha 低但 rgb 很亮」的白边。
    pub(crate) fn apply_round_rect_mask(pixels: &mut [u8], w: u32, h: u32) {
        if w < 2 || h < 2 {
            return;
        }
        let expect = (w as usize) * (h as usize) * 4;
        if pixels.len() != expect {
            return;
        }
        let (fw, fh) = (w as f32, h as f32);
        // 半尺寸减 0.5：外沿贴到像素中心线，最外一圈正好被覆盖率 0.5 切一半。
        let hx = fw / 2.0 - 0.5;
        let hy = fh / 2.0 - 0.5;
        let radius = (fw.min(fh) * Self::COVER_CORNER_RATIO).min(hx.min(hy));
        let (cx, cy) = (fw / 2.0, fh / 2.0);
        for y in 0..h {
            for x in 0..w {
                let px = x as f32 + 0.5 - cx;
                let py = y as f32 + 0.5 - cy;
                let qx = px.abs() - (hx - radius);
                let qy = py.abs() - (hy - radius);
                let d = qx.max(qy).min(0.0) + (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() - radius;
                let coverage = (0.5 - d).clamp(0.0, 1.0);
                if coverage >= 1.0 {
                    continue;
                }
                let idx = ((y as usize) * (w as usize) + x as usize) * 4;
                let scale = |v: u8| (v as f32 * coverage).round() as u8;
                pixels[idx] = scale(pixels[idx]);
                pixels[idx + 1] = scale(pixels[idx + 1]);
                pixels[idx + 2] = scale(pixels[idx + 2]);
                pixels[idx + 3] = scale(pixels[idx + 3]);
            }
        }
    }

    /// 上传封面纹理（RGBA8，宽×高自定）；`None` 换回 1×1 白色兜底。
    ///
    /// `render_into` 里 `set_bind_group` 用的是始终有效的 `self.bind_group`；
    /// 每次换图 / 重置都会重建它，所以 `set_cover(None)` 之后不会残留上一张封面，
    /// 也不会影响同一绑定组里的背景槽位。这里换成一张 **1×1 白色**兜底纹理：
    /// 白色意味着「贴图模式下颜色 = tint」，不会画出黑块。
    ///
    /// 重复上传的代价用 `key` 挡住：封面每首歌只变一次，**非 0** 且与上次相同的
    /// `key` 直接返回。`key == 0` 没有去重含义（调用方用 0 表示「没有封面」哨兵），
    /// 按「总是上传」兜底，每次调用都重建绑定组（与 [`Self::set_backdrop`] 同口径）。
    /// 不这样做的后果是 20 Hz × 96×96×4 字节 = 每秒 700 KB 的无谓上传。
    pub fn set_cover(&mut self, rgba: Option<(&[u8], u32, u32, u64)>) {
        let Some((pixels, w, h, key)) = rgba else {
            if self.cover_key != 0 || self.cover_uploaded {
                self.cover_key = 0;
                self.cover_uploaded = false;
                self.cover_tex = Self::upload_texture(&self.device, &self.queue, "cover", &[255, 255, 255, 255], 1, 1);
                self.rebuild_bind_group();
            }
            return;
        };
        // 非 0 的相同 key 才跳过；key == 0 是「总是上传」兜底。
        if key != 0 && key == self.cover_key {
            return;
        }
        if w == 0 || h == 0 || pixels.len() != (w as usize) * (h as usize) * 4 {
            return;
        }
        // 用户 2026-12-14：封面从「旋转圆盘」改成**圆角矩形**，所以上传时
        // **一次性**把圆角矩形之外的像素抹成透明。放在这里而不是着色器里，
        // 理由见 [`apply_round_rect_mask`]。
        let mut masked = pixels.to_vec();
        Self::apply_round_rect_mask(&mut masked, w, h);
        self.cover_tex = Self::upload_texture(&self.device, &self.queue, "cover", &masked, w, h);
        self.cover_key = key;
        self.cover_uploaded = true;
        self.rebuild_bind_group();
    }

    /// 上传任务栏背景纹理（**预乘** RGBA8，宽×高自定）；`None` 换回 1×1 全透明。
    ///
    /// `rgba` 的参数形状与 [`Self::set_cover`] 相同：`None` = 关闭背景，`Some` =
    /// 换图；`key` 是内容指纹，非 0 且相同就跳过上传。与封面不同的地方：
    /// - 背景**不做**形状遮罩：形状/羽化是 CPU 烘背景时按整帧画好的
    ///   （见 [`crate::scene::Scene::push_backdrop`]），这里只负责原样上传；
    /// - 允许 `pixels.len() >= w * h * 4`（多出来的尾巴忽略，便于行对齐缓冲）；
    ///   `w`/`h` 为 0 或长度不够则静默忽略（与 `set_cover` 一样不改状态）；
    /// - `key == 0` 没有去重含义（调用方用 0 表示 none）：`Some(.., 0)` 按
    ///   「总是上传」兜底，每次调用都重建绑定组。
    ///
    /// 纹理格式与封面同为 `Rgba8Unorm`（非 sRGB，理由见 crate 文档）；采样器为
    /// 线性过滤 + clamp-to-edge（与封面共用一份）。
    pub fn set_backdrop(&mut self, rgba: Option<(&[u8], u32, u32, u64)>) {
        let Some((pixels, w, h, key)) = rgba else {
            if self.backdrop_key != 0 || self.backdrop_uploaded {
                self.backdrop_key = 0;
                self.backdrop_uploaded = false;
                self.backdrop_tex = Self::upload_texture(&self.device, &self.queue, "backdrop", &[0, 0, 0, 0], 1, 1);
                self.rebuild_bind_group();
            }
            return;
        };
        // 非 0 的相同 key 才跳过；key == 0 是「总是上传」兜底。
        if key != 0 && key == self.backdrop_key {
            return;
        }
        if !backdrop_pixels_valid(pixels, w, h) {
            return;
        }
        self.backdrop_tex = Self::upload_texture(&self.device, &self.queue, "backdrop", pixels, w, h);
        self.backdrop_key = key;
        self.backdrop_uploaded = true;
        self.rebuild_bind_group();
    }

    /// 把 `pixels` 上传成一张 RGBA8 的 2D 纹理（不建视图 / 绑定组）。
    ///
    /// 封面与背景共用：`Rgba8Unorm`（与 `TARGET_FORMAT` 的非 sRGB 口径一致，见
    /// crate 文档）、`TEXTURE_BINDING | COPY_DST`、单 mip、单采样。
    fn upload_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        label: &'static str,
        pixels: &[u8],
        w: u32,
        h: u32,
    ) -> wgpu::Texture {
        let texture = device.create_texture(&rgba_texture_descriptor(label, w, h));
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        texture
    }

    /// 建封面 / 背景共用的线性采样器：`linear` + `clamp-to-edge`。
    fn linear_clamp_sampler(device: &wgpu::Device) -> wgpu::Sampler {
        device.create_sampler(&linear_clamp_sampler_descriptor())
    }

    /// 用当前的封面 / 背景纹理与采样器重建 `@group(0)` 的唯一绑定组。
    ///
    /// 上传路径（`set_cover` / `set_backdrop`）与构造路径共用同一个 builder，
    /// 保证「绑定号 ↔ 布局 ↔ 着色器」三处永远一致。
    fn rebuild_bind_group(&mut self) {
        self.bind_group = Self::make_bind_group(
            &self.device,
            &self.texture_layout,
            &self.cover_tex,
            &self.backdrop_tex,
            &self.texture_sampler,
        );
    }

    /// 建 `@group(0)` 绑定组：0 = `cover_tex`，1 = `cover_sampler`，
    /// 2 = `backdrop_tex`，3 = `backdrop_sampler`（与 `shader::PRIMITIVES` 一一对应）。
    fn make_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        cover_tex: &wgpu::Texture,
        backdrop_tex: &wgpu::Texture,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        let cover_view = cover_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let backdrop_view = backdrop_tex.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("primitives-textures"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&cover_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&backdrop_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    /// 当前等待策略。
    pub fn wait_strategy(&self) -> WaitStrategy {
        self.wait_strategy
    }

    /// 切换等待策略（对照测量用；产品始终用默认值）。
    pub fn set_wait_strategy(&mut self, strategy: WaitStrategy) {
        self.wait_strategy = strategy;
    }

    /// 提交一帧，**不等待**；结果由 [`Self::take_previous_frame_into`] 在下一帧取走。
    ///
    /// # 为什么这样切开
    ///
    /// 任务栏媒体条每帧预算 50 ms（20 Hz），而「GPU 渲染 + 回读传输」只要 0.6 ms。
    /// 若提交后立刻原地等本帧，就要在 50 ms 里的前 0.6 ms 反复 poll，等不到就自旋。
    /// 改成「提交 N，取 N-1」后，取 N-1 时它早已完成，一次 poll 即可拿到。
    /// 代价是**画面延迟一帧（50 ms）**——对任务栏媒体条不可感知。
    ///
    /// 注意：这**不改变 R-1 的「回读 <2 ms/帧」判据**。该判据由
    /// [`Self::render_into`] 的 inline 测量给出（submit→像素可读的真实耗时），
    /// 本方法只是把这段等待挪到帧间隔里，没有缩短它。
    ///
    /// 若上一帧还没取走，会**丢弃**它（不再分配 `Frame` 去读），保证环形缓冲只有一个槽位。
    ///
    /// 耗时口径与 [`FrameStats`] 一致：`cpu_submit_us` 在本方法内实测到
    /// `queue.submit()` 返回为止，`submit_at` 记的是 `submit()` **返回之后**的时刻，
    /// 供 [`Self::take_previous_frame_into`] 计算 `readback_us`（`submit()` 返回到
    /// map 回调被观察到的真实回读耗时，含等待 GPU 完成）。
    pub fn submit_frame(&mut self, scene: &Scene) -> Result<(), GpuError> {
        let (width, height) = (scene.width, scene.height);
        if width == 0 || height == 0 {
            return Err(GpuError::EmptyTarget);
        }
        // 丢弃未取走的上一帧（正常交替调用时不会发生）。
        if self.pending.take().is_some() {
            let _ = self.wait_for_map(&self.map_rx, self.wait_strategy);
            if let Some(t) = self.target.as_ref() {
                t.readback.unmap();
            }
        }

        self.ensure_target(width, height);
        self.ensure_vertex_capacity(scene.vertices.len() as u64);
        if !scene.vertices.is_empty() {
            self.queue
                .write_buffer(&self.vertex_buffer, 0, bytemuck::cast_slice(&scene.vertices));
        }
        // 文字各层（直立 / 两个方向的旋转层 / 横排右缘渐隐）在开 pass 之前 prepare。
        let (rotated, faded) = self.prepare_text_layers(scene, width, height);
        // 先把要用的字段**拷成局部变量**，否则后面 `blit_rotated_text(&mut self)`
        // 会和 `target` 的不可变借用冲突（`wgpu::Texture` 是 Arc 语义，clone 很便宜）。
        let (target_view, target_texture, target_readback, target_padded, unpadded_bytes_per_row) = {
            let t = self.target.as_ref().expect("ensure_target 之后必然存在");
            (
                t.view.clone(),
                t.texture.clone(),
                t.readback.clone(),
                t.padded_bytes_per_row,
                t.unpadded_bytes_per_row,
            )
        };
        let t_start = std::time::Instant::now();
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame-async"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("bar-async"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if !scene.vertices.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
                // 必须在 draw 之前绑定：封面 / 背景纹理共用 @group(0) 一个绑定组，
                // 漏绑会让整次 draw 被校验层拒绝（表现为「什么都没画」）。
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.draw(0..scene.vertices.len() as u32, 0..1);
            }
            // 直立层：横排项与真竖排项，**始终**画在主目标上（在图元之后，盖住背景块）。
            //
            // v0.4 之前这里有个 `!should_rotate_text(scene)` 的前置条件 ——
            // 那个条件在「整帧一刀切」时代是对的（要么全画主目标、要么全画中间纹理），
            // 混排之后必须去掉：竖排下直立段也要画在主目标上。
            if let Some(text) = self.text_upright.as_ref()
                && let Err(e) = text.render(&mut pass)
            {
                tracing::debug!("直立文字绘制失败：{e}");
            }
        }
        // 竖排（走整幅旋转的文字）：先渲染到横向中间纹理，再整体旋转 90° 贴回。
        // 旋转层：把要躺下的那段画进横向中间纹理，再 90° 贴回主目标。
        //
        // 判据从「整帧有非竖排项」收紧成「旋转层真的有内容」：混排之后
        // 直立层可能非空而旋转层为空（纯中文的竖排歌词就是这样），
        // 那时不该白跑一次中间纹理 + blit。
        self.render_rotated_groups(
            &mut encoder,
            width,
            height,
            &rotated,
            scene.rot_edge_fade_px,
            scene.rot_edge_fade_cross,
        );
        // 横排右缘渐隐（批次 6）：带渐隐带的直立项先画进离屏纹理，再按屏幕 x 渐隐贴回。
        if !faded.is_empty() {
            let (band_px, band_end) = Self::fade_band(&faded);
            if !self.blit_faded_text(&mut encoder, width, height, band_px, band_end) {
                tracing::warn!("横排右缘渐隐贴回失败，本帧渐隐歌词不可见");
            }
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &target_readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target_padded),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let _ = self.queue.submit(Some(encoder.finish()));
        let submit_at = std::time::Instant::now();
        let cpu_submit_us = probe_delta_us(t_start, submit_at);

        // 复用常驻通道的发送端克隆（Arc 计数 +1，无堆分配）。
        let tx = self.map_tx.clone();
        target_readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        self.pending = Some(PendingFrame {
            width,
            height,
            padded: target_padded,
            unpadded: unpadded_bytes_per_row,
            cpu_submit_us,
            submit_at,
        });
        Ok(())
    }

    /// 取上一帧的像素，写进调用方持有的 `out`（**复用其内存**）。未提交过则返回 `None`。
    ///
    /// 返回的 `FrameStats.readback_us` 是**从提交到像素可读**的真实耗时
    /// （提交时间戳记在 [`Self::submit_frame`] 里）。
    ///
    /// # 为什么要求调用方传缓冲区
    ///
    /// 每帧 `vec![0u8; 155_520]` 的分配+清零实测 ~70 µs
    /// （实测 `alloc` vs `reuse`：0.936% → 0.702%），
    /// 20 Hz 下就是 0.23% 的单核占用——在 1% 的预算里不能忽视。
    /// 产品的渲染线程持有一个常驻 `Frame` 逐帧复用。
    pub fn take_previous_frame_into(&mut self, out: &mut Frame) -> Option<Result<FrameStats, GpuError>> {
        let pending = self.pending.take()?;
        let wait = self.wait_for_map(&self.map_rx, self.wait_strategy);
        match wait {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Some(Err(GpuError::MapFailed(format!("map async: {e:?}")))),
            Err(e) => return Some(Err(e)),
        }
        let now = std::time::Instant::now();

        let target = self.target.as_ref()?;
        let t_copy = std::time::Instant::now();
        out.ensure_size(pending.width, pending.height);
        {
            let mapped = match target.readback.slice(..).get_mapped_range() {
                Ok(m) => m,
                Err(e) => return Some(Err(GpuError::MapFailed(format!("get_mapped_range: {e}")))),
            };
            let src_stride = pending.padded as usize;
            let dst_stride = pending.unpadded as usize;
            for y in 0..pending.height as usize {
                let src_at = y * src_stride;
                let dst_at = y * dst_stride;
                out.pixels[dst_at..dst_at + dst_stride].copy_from_slice(&mapped[src_at..src_at + dst_stride]);
            }
        }
        if let Some(t) = self.target.as_ref() {
            t.readback.unmap();
        }
        let copy_us = t_copy.elapsed().as_micros() as u64;
        let stats = pending.stats(now, copy_us);
        self.stats.push(stats.readback_us);
        Some(Ok(stats))
    }

    /// 取上一帧的像素（**每次分配新 `Frame`**）。仅在探针/测试里用；
    /// 产品循环请用 [`Self::take_previous_frame_into`] 复用缓冲区。
    pub fn take_previous_frame(&mut self) -> Option<Result<(Frame, FrameStats), GpuError>> {
        let (w, h) = self.target_size()?;
        let mut frame = Frame::new(w, h);
        match self.take_previous_frame_into(&mut frame) {
            Some(Ok(stats)) => Some(Ok((frame, stats))),
            Some(Err(e)) => Some(Err(e)),
            None => None,
        }
    }

    /// 是否有已提交未取走的帧。
    pub fn has_pending_frame(&self) -> bool {
        self.pending.is_some()
    }

    /// 驱动一次设备 poll（诊断用：在测量前把队列清空）。
    pub fn device_poll_idle(&self) {
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    /// 适配器名（写进诊断，AC-NF5.1）。
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    /// 注册设备丢失回调（AC-NF2.4）。
    ///
    /// 回调可能**来自 wgpu 的任意内部线程**，所以这里只往调用方给的
    /// `AtomicBool` 里置位，并补一条 `tracing::warn!` 诊断日志（tracing 内部
    /// 可能分配或取锁，但不会重入 wgpu）；不在回调里碰任何 wgpu 对象，
    /// 也不做重建。真正的重建由主线程在下一轮 tick 里做（见 `meowody-app::session`）。
    ///
    /// 用 `Arc<AtomicBool>` 而不是 `&self`：`set_device_lost_callback` 要求
    /// `'static`，闭包活到设备销毁为止，借用会编不过。
    pub fn watch_device_lost(&self, flag: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.device.set_device_lost_callback(move |reason, message| {
            // 只记一条：wgpu 会把 message 带上，可能是驱动原文。
            tracing::warn!(?reason, message = %message, "GPU 设备丢失");
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    }

    /// 主动销毁底层设备（**只用于验收与测试**）。
    ///
    /// AC-NF2.4 要求「GPU 设备丢失后 3 秒内重建」。真实的丢失成因（驱动 TDR、
    /// 显卡拔出、驱动升级）都无法在自动化里稳定复现，所以验收探针用这个入口
    /// 主动触发：wgpu 在销毁一个没有排队工作的设备时，会以
    /// `DeviceLostReason::Destroyed` 调用已注册的丢失回调
    /// （`wgpu-core-30.0.2/src/device/resource.rs:975-1000`），
    /// 而对会话层来说这与真实丢失**走同一条恢复路径**。
    ///
    /// 调用之后本对象的所有渲染操作都会返回错误，必须由调用方丢弃它并
    /// 新建一个 [`GpuContext`]——这正是 `Session::poll_gpu` 做的事。
    pub fn destroy_device_for_test(&self) {
        self.device.destroy();
    }

    /// 当前渲染目标尺寸；尚未渲染过则为 None。
    pub fn target_size(&self) -> Option<(u32, u32)> {
        self.target.as_ref().map(|t| (t.width, t.height))
    }

    /// 清空回读样本（R-1 计时前调用，避开启动抖动）。
    pub fn reset_stats(&mut self) {
        self.stats.clear();
    }

    /// 已采集的帧数。
    pub fn sampled_frames(&self) -> usize {
        self.stats.len()
    }

    /// 汇总回读耗时统计。
    pub fn readback_stats(&self) -> ReadbackStats {
        ReadbackStats::from_samples(self.stats.clone())
    }

    /// 只渲染 + 提交，**不回读**。
    ///
    /// 用途：诊断对照（把「回读」的 CPU 成本单独隔离出来），以及将来可能的
    /// 「不需要 CPU 侧像素」
    /// 的呈现方案（R-1 的 (b)/(c)）。返回值是提交是否成功。
    pub fn render_no_readback(&mut self, scene: &Scene) -> Result<(), GpuError> {
        let (width, height) = (scene.width, scene.height);
        if width == 0 || height == 0 {
            return Err(GpuError::EmptyTarget);
        }
        self.ensure_target(width, height);
        self.ensure_vertex_capacity(scene.vertices.len() as u64);
        if !scene.vertices.is_empty() {
            self.queue
                .write_buffer(&self.vertex_buffer, 0, bytemuck::cast_slice(&scene.vertices));
        }
        // 文字各层（直立 / 两个方向的旋转层 / 横排右缘渐隐）在开 pass 之前 prepare。
        let (rotated, faded) = self.prepare_text_layers(scene, width, height);
        let target = self.target.as_ref().expect("ensure_target 之后必然存在");
        let target_view = target.view.clone();
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame-norb"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("bar-norb"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if !scene.vertices.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
                // 管线布局要求 @group(0) 有绑定；漏设会让整个 draw 被校验层拒绝
                // （表现是「画面上什么都没有」，而且只在运行时才看得见）。
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.draw(0..scene.vertices.len() as u32, 0..1);
            }
            // 文字画在图元**之后**：歌词盖在背景块上，而不是被背景盖住。
            //
            // 这里是直立层（横排项 + 真竖排项）。旋转层在 `blit_rotated_text` 里画。
            if let Some(text) = self.text_upright.as_ref()
                && let Err(e) = text.render(&mut pass)
            {
                tracing::debug!("直立文字绘制失败：{e}");
            }
        }
        // 旋转层：顺时针组（英文歌词旋转段等）与逆时针组（右侧 hover 时间等）分别贴回。
        self.render_rotated_groups(
            &mut encoder,
            width,
            height,
            &rotated,
            scene.rot_edge_fade_px,
            scene.rot_edge_fade_cross,
        );
        // 横排右缘渐隐（批次 6）：带渐隐带的直立项先画进离屏纹理，再按屏幕 x 渐隐贴回。
        if !faded.is_empty() {
            let (band_px, band_end) = Self::fade_band(&faded);
            if !self.blit_faded_text(&mut encoder, width, height, band_px, band_end) {
                tracing::warn!("横排右缘渐隐贴回失败，本帧渐隐歌词不可见");
            }
        }
        self.queue.submit(Some(encoder.finish()));
        Ok(())
    }

    /// 一项文字在旋转层里的**有效旋转方向**（`None` = 不进旋转层）。
    ///
    /// - 横排任务栏（`rotation_deg == 0`）与真竖排项（`item.vertical`）不旋转。
    /// - 其余项默认跟随 `Scene::rotation_deg`（右侧任务栏为逆时针 `-90`，hover 时间
    ///   小字等保持原朝向）；带 [`TextItem::rotation_override_deg`] 的项使用覆盖值
    ///   （英文歌词旋转段固定为顺时针 `+90`，所以在左右任务栏上都与左侧阅读方向一致）。
    fn rotated_direction(scene: &Scene, item: &TextItem) -> Option<i32> {
        if scene.rotation_deg == 0 || item.vertical {
            return None;
        }
        Some(item.rotation_override_deg.unwrap_or(scene.rotation_deg))
    }

    /// 判定一款文字项该不该进「右缘渐隐层」（批次 6）。
    ///
    /// 条件：**横排**场景 + 该项带渐隐带（[`TextItem::edge_fade_px`] > 0）+ 渐隐层
    /// 建得起来（合成管线 [`FadeBlit`] 构造时必定存在，无需判空）。
    ///
    /// - 竖排场景不走这条路：旋转层用 `ROTATE_BLIT` 的主轴渐隐，真竖排项用逐格
    ///   `edge_fade_px`（`push_vertical_mixed_*`）；
    /// - 渐隐层建不起来时退回直立层硬裁 —— 至少字还在，不会整行消失。
    fn goes_to_fade_layer(&self, scene: &Scene, item: &TextItem) -> bool {
        scene.rotation_deg == 0 && item.edge_fade_px > 0.0 && self.text_fade.is_some()
    }

    /// 按层拆分文字项：直立 / 旋转（按方向分两组） / 右缘渐隐。
    ///
    /// 返回 `(upright, rotated, faded)`；`faded` 里的项**不会**再进直立层，
    /// 它们由 [`Self::blit_faded_text`] 统一贴回。
    fn partition_text_layers<'a>(&self, scene: &'a Scene) -> (Vec<&'a TextItem>, RotatedGroups<'a>, Vec<&'a TextItem>) {
        let mut upright: Vec<&TextItem> = Vec::new();
        let mut rotated = RotatedGroups {
            cw: Vec::new(),
            ccw: Vec::new(),
        };
        let mut faded: Vec<&TextItem> = Vec::new();
        for item in &scene.texts {
            if let Some(deg) = Self::rotated_direction(scene, item) {
                if deg > 0 {
                    rotated.cw.push(item);
                } else {
                    rotated.ccw.push(item);
                }
            } else if self.goes_to_fade_layer(scene, item) {
                faded.push(item);
            } else {
                upright.push(item);
            }
        }
        (upright, rotated, faded)
    }

    /// 准备直立层、两个方向的旋转层、渐隐层（必须在 `begin_render_pass` **之前**调用）。
    /// 返回旋转分组与渐隐分组，供合成阶段判断要不要跑对应方向的 `ROTATE_BLIT` /
    /// 渐隐 blit。
    fn prepare_text_layers<'a>(
        &mut self,
        scene: &'a Scene,
        width: u32,
        height: u32,
    ) -> (RotatedGroups<'a>, Vec<&'a TextItem>) {
        let (upright, rotated, faded) = self.partition_text_layers(scene);
        if let Some(text) = self.text_upright.as_mut() {
            // 直立层恒按目标本身给尺寸：它在最终坐标系里排版。
            text.resize(&self.queue, width, height, width, height);
            if let Err(e) = text.prepare(&self.device, &self.queue, &upright, 0) {
                // 文字画不出来不能拖垮整帧：记一次 debug 就继续画图元。
                tracing::debug!("直立文字准备失败：{e}");
            }
        }
        // 旋转层在**中间纹理坐标系**里排版，故宽高互换。两层都要 prepare（空组也
        // prepare 一次以清空上帧顶点并裁图集），但只有非空组才执行贴回。
        if let Some(text) = self.text_rot_cw.as_mut() {
            text.resize(&self.queue, width, height, height, width);
            if let Err(e) = text.prepare(&self.device, &self.queue, &rotated.cw, 90) {
                tracing::debug!("顺时针旋转文字准备失败：{e}");
            }
        }
        if let Some(text) = self.text_rot_ccw.as_mut() {
            text.resize(&self.queue, width, height, height, width);
            if let Err(e) = text.prepare(&self.device, &self.queue, &rotated.ccw, -90) {
                tracing::debug!("逆时针旋转文字准备失败：{e}");
            }
        }
        if let Some(text) = self.text_fade.as_mut() {
            // 渐隐层与直立层同尺寸（不旋转，1:1 贴回）。空分组也要 prepare：
            // 它会清空顶点并 trim 图集，否则上一帧的字形会被钉在图集里。
            text.resize(&self.queue, width, height, width, height);
            if let Err(e) = text.prepare(&self.device, &self.queue, &faded, 0) {
                tracing::debug!("渐隐文字准备失败：{e}");
            }
        }
        (rotated, faded)
    }

    /// 从渐隐层分组里取这一帧的渐隐带：带宽取最宽项、右端取最右项。
    ///
    /// 歌词两行共用同一个歌词槽（同 `x`/`w`），实际永远只有一组值；取 max 只是让
    /// 「混入不同宽度的项」时行为确定、不随遍历顺序变化。
    fn fade_band(faded: &[&TextItem]) -> (f32, f32) {
        let mut band_px = 0.0f32;
        let mut band_end = 0.0f32;
        for item in faded {
            band_px = band_px.max(item.edge_fade_px);
            band_end = band_end.max((item.rect.x + item.rect.w) as f32);
        }
        (band_px, band_end)
    }

    /// 渲染一帧并把像素读回 CPU。
    ///
    /// 每次调用都会更新内部计时样本（`readback_us`）。
    /// `width`/`height` 为 0 时返回 [`GpuError::EmptyTarget`]，调用方应跳过该帧
    /// （任务栏窗口被隐藏 / 未定位时会出现）。
    ///
    /// 便利方法，内部每次分配一个 `Frame`。产品循环请用 [`Self::render_into`]。
    pub fn render(&mut self, scene: &Scene) -> Result<Frame, GpuError> {
        let mut frame = Frame::new(scene.width, scene.height);
        self.render_into(&mut frame, scene)?;
        Ok(frame)
    }

    /// 渲染一帧并把像素写进调用方持有的 `out`（**复用其内存**）。
    ///
    /// 这是产品路径：渲染线程持有一个常驻 `Frame`，逐帧复用，避免每帧
    /// `vec![0u8; ~150 KB]` 的分配（实测 ~70 µs/帧）。
    pub fn render_into(&mut self, out: &mut Frame, scene: &Scene) -> Result<FrameStats, GpuError> {
        self.render_with_wait_into(out, scene, self.wait_strategy)
    }

    /// 同 [`Self::render`]，但显式指定等待策略（对照测量用）。
    pub fn render_with_wait(&mut self, scene: &Scene, wait: WaitStrategy) -> Result<Frame, GpuError> {
        let mut frame = Frame::new(scene.width, scene.height);
        self.render_with_wait_into(&mut frame, scene, wait)?;
        Ok(frame)
    }

    /// 核心实现：渲染 + 等回读 + 写进 `out`。
    pub fn render_with_wait_into(
        &mut self,
        out: &mut Frame,
        scene: &Scene,
        wait: WaitStrategy,
    ) -> Result<FrameStats, GpuError> {
        let (width, height) = (scene.width, scene.height);
        if width == 0 || height == 0 {
            return Err(GpuError::EmptyTarget);
        }

        self.ensure_target(width, height);
        self.ensure_vertex_capacity(scene.vertices.len() as u64);

        if !scene.vertices.is_empty() {
            self.queue
                .write_buffer(&self.vertex_buffer, 0, bytemuck::cast_slice(&scene.vertices));
        }

        let (target_view, target_texture, target_readback, target_padded, unpadded_bytes_per_row) = {
            let t = self.target.as_ref().expect("ensure_target 之后必然存在");
            (
                t.view.clone(),
                t.texture.clone(),
                t.readback.clone(),
                t.padded_bytes_per_row,
                t.unpadded_bytes_per_row,
            )
        };

        // ---- 文字：在 begin_render_pass **之前** prepare（glyphon 的要求）----
        //
        // 文字层必须跟着 target 尺寸走（DPI / 方向变化时会变），否则 viewport 与
        // 裁剪边界会错位。`resize` 内部是幂等的（尺寸没变就直接返回）。
        //
        // # v0.4：两层各自 prepare；v1.10（批次 6）起多一层「横排右缘渐隐」。
        //
        // 直立层画进**主目标**（尺寸 = 目标尺寸），旋转层画进**横向中间纹理**
        // （宽高互换），渐隐层画进同尺寸离屏纹理后再按屏幕 x 渐隐贴回。
        // 三层的 `resize` 尺寸因此不同，不能共用一次调用。
        let (rotated, faded) = self.prepare_text_layers(scene, width, height);

        let t_start = std::time::Instant::now();
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("bar"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // 全透明清屏：任务栏背景透出，只有我们画的内容不透明。
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if !scene.vertices.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
                // 管线布局要求 @group(0) 有绑定；漏设会让整个 draw 被校验层拒绝
                // （表现是「画面上什么都没有」，而且只在运行时才看得见）。
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.draw(0..scene.vertices.len() as u32, 0..1);
            }
            // 直立层：横排项与真竖排项，**始终**画在主目标上（在图元之后，盖住背景块）。
            //
            // v0.4 之前这里有个 `!should_rotate_text(scene)` 的前置条件 ——
            // 那个条件在「整帧一刀切」时代是对的（要么全画主目标、要么全画中间纹理），
            // 混排之后必须去掉：竖排下直立段也要画在主目标上。
            if let Some(text) = self.text_upright.as_ref()
                && let Err(e) = text.render(&mut pass)
            {
                tracing::debug!("直立文字绘制失败：{e}");
            }
        }
        // 竖排（走整幅旋转的文字）：先渲染到横向中间纹理，再整体旋转 90° 贴回。
        // 旋转层：把要躺下的那段画进横向中间纹理，再 90° 贴回主目标。
        //
        // 判据从「整帧有非竖排项」收紧成「旋转层真的有内容」：混排之后
        // 直立层可能非空而旋转层为空（纯中文的竖排歌词就是这样），
        // 那时不该白跑一次中间纹理 + blit。
        self.render_rotated_groups(
            &mut encoder,
            width,
            height,
            &rotated,
            scene.rot_edge_fade_px,
            scene.rot_edge_fade_cross,
        );

        // 横排右缘渐隐（批次 6）：带渐隐带的直立项先画进离屏纹理，再按屏幕 x 渐隐贴回。
        if !faded.is_empty() {
            let (band_px, band_end) = Self::fade_band(&faded);
            if !self.blit_faded_text(&mut encoder, width, height, band_px, band_end) {
                tracing::warn!("横排右缘渐隐贴回失败，本帧渐隐歌词不可见");
            }
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &target_readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target_padded),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let submission = self.queue.submit(Some(encoder.finish()));
        // `submission` 只在 Blocking 策略下用于精确等待；SleepPoll 不按 index 等待，
        // 而是等内容算出结果。留着它便于将来切换策略时复用。
        let _ = submission;
        let cpu_submit_us = t_start.elapsed().as_micros() as u64;

        // ---- 回读 ----
        let t_readback = std::time::Instant::now();
        let tx = self.map_tx.clone();
        target_readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            // 发送失败只可能是接收端已不再等待（超时返回），静默即可。
            let _ = tx.send(result);
        });
        self.wait_for_map(&self.map_rx, wait)?
            .map_err(|e| GpuError::MapFailed(format!("map async: {e:?}")))?;
        let readback_us = t_readback.elapsed().as_micros() as u64;
        self.stats.push(readback_us);

        // ---- 逐行裁掉 padding ----
        let t_copy = std::time::Instant::now();
        // 目标 stride 取自重读缓冲的「未 padding」宽度，与 Frame::new 算出的 stride 同源；
        // 这里显式核对一次，防止将来有人改动其中一侧导致逐行错位（画面会整体斜切）。
        let dst_stride = unpadded_bytes_per_row as usize;
        debug_assert_eq!(dst_stride, frame_stride(width));
        // 复用调用方的缓冲：尺寸不变时不分配、不清零（下面每行都会被完整覆盖）。
        out.ensure_size(width, height);
        {
            let mapped = target_readback
                .slice(..)
                .get_mapped_range()
                .map_err(|e| GpuError::MapFailed(format!("get_mapped_range: {e}")))?;
            let src_stride = target_padded as usize;
            for y in 0..height as usize {
                let src_at = y * src_stride;
                let dst_at = y * dst_stride;
                out.pixels[dst_at..dst_at + dst_stride].copy_from_slice(&mapped[src_at..src_at + dst_stride]);
            }
        }
        target_readback.unmap();
        let copy_us = t_copy.elapsed().as_micros() as u64;

        Ok(FrameStats {
            cpu_submit_us,
            readback_us,
            copy_us,
        })
    }

    /// 渲染一帧并返回 `(Frame, FrameStats)`（诊断用，每次分配）。
    pub fn render_with_stats(&mut self, scene: &Scene) -> Result<(Frame, FrameStats), GpuError> {
        let before = self.stats.len();
        let t0 = std::time::Instant::now();
        let frame = self.render(scene)?;
        let readback_us = self.stats.get(before).copied().unwrap_or(0);
        let total_us = t0.elapsed().as_micros() as u64;
        let stats = FrameStats {
            cpu_submit_us: total_us.saturating_sub(readback_us),
            readback_us,
            copy_us: 0,
        };
        Ok((frame, stats))
    }

    /// 等 `map_async` 的回调触发（按 [`WaitStrategy`]）。
    ///
    /// 返回 `Ok(Ok(()))` 表示回调报告映射成功；`Ok(Err(_))` 是 wgpu 报告的映射失败；
    /// `Err(_)` 是通道异常。**不要**在这里吞掉 wgpu 的错误——那会让调用方去读一块
    /// 未映射的内存。
    fn wait_for_map(
        &self,
        rx: &mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
        strategy: WaitStrategy,
    ) -> Result<Result<(), wgpu::BufferAsyncError>, GpuError> {
        match strategy {
            WaitStrategy::SleepPoll => {
                let step = std::time::Duration::from_micros(WaitStrategy::SLEEP_POLL_MICROS);
                // M-08：`poll` 出错（设备丢失）不能被吞掉——设备丢失后 wgpu 可能
                // 永远不触发 map 回调，原实现会在这里无限自旋（渲染线程永久挂起）。
                // 容忍少量瞬态错误后向上报 `MapFailed`，交由上层 `poll_gpu` 的
                // 设备丢失恢复流程处理；`Blocking` 分支本就映射 poll 错误，两分支对齐。
                let mut poll_errors = 0u32;
                loop {
                    // 非阻塞推进设备状态（触发已完成的回调）。
                    match self.device.poll(wgpu::PollType::Poll) {
                        Ok(_) => poll_errors = 0,
                        Err(e) => {
                            poll_errors += 1;
                            if poll_errors >= WAIT_FOR_MAP_MAX_POLL_ERRORS {
                                return Err(GpuError::MapFailed(format!(
                                    "设备 poll 连续失败 {poll_errors} 次（疑似设备丢失）：{e:?}"
                                )));
                            }
                        }
                    }
                    match rx.try_recv() {
                        Ok(result) => return Ok(result),
                        Err(mpsc::TryRecvError::Empty) => std::thread::sleep(step),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            return Err(GpuError::MapFailed("map 回调通道断开".into()));
                        }
                    }
                }
            }
            WaitStrategy::Blocking => {
                self.device
                    .poll(wgpu::PollType::wait_indefinitely())
                    .map_err(|e| GpuError::MapFailed(format!("poll: {e:?}")))?;
                rx.recv()
                    .map_err(|e| GpuError::MapFailed(format!("map callback 未触发：{e}")))
            }
        }
    }

    fn ensure_target(&mut self, width: u32, height: u32) {
        if let Some(t) = &self.target
            && t.width == width
            && t.height == height
        {
            return;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // 见 crate 文档：必须非 sRGB，才能让回读的字节直接喂给 UpdateLayeredWindow。
            format: Self::TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let unpadded = width * 4;
        // wgpu 要求 bytes_per_row 是 256 的倍数（copy_texture_to_buffer）。
        let padded = unpadded.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: (padded as u64) * (height as u64),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        self.target = Some(Target {
            width,
            height,
            texture,
            view,
            readback,
            padded_bytes_per_row: padded,
            unpadded_bytes_per_row: unpadded,
        });
    }

    /// 把旋转层的分组依次贴回主目标：先顺时针 +90 组，再逆时针 -90 组。
    ///
    /// 两个方向各自有独立的 `TextLayer`（各自的 glyphon 顶点缓冲/图集），
    /// 共用同一张中间纹理按顺序渲染+贴回；同一帧内两者都非空时（右侧任务栏的
    /// 英文歌词旋转段 + hover 时间小字）都能画出来，且互不覆盖顶点缓冲。
    fn render_rotated_groups(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        width: u32,
        height: u32,
        groups: &RotatedGroups<'_>,
        band_px: f32,
        fade_cross: Option<(i32, i32)>,
    ) {
        for (deg, items) in [(90, &groups.cw), (-90, &groups.ccw)] {
            if items.is_empty() {
                continue;
            }
            if !self.blit_rotated_text(encoder, width, height, deg, band_px, fade_cross) {
                // 中间纹理创建失败会让整块旋转文字消失，必须留下 warn —— 这是
                // 用户能看见的「歌词没了」，不能只写 debug 日志。
                tracing::warn!(rot = deg, n = items.len(), "竖排文字旋转贴回失败，本帧旋转文字不可见");
            }
        }
    }

    /// 竖排：把文字渲染到「横向中间纹理」，再旋转 90° 贴进 `target`。
    ///
    /// `rotation_deg > 0` 使用顺时针层（`text_rot_cw`，`+90`）；`< 0` 使用逆时针层
    /// （`text_rot_ccw`，`-90`）。层里的文字项已在 `prepare_text_layers` 按同一方向排版。
    ///
    /// 返回 `false` 表示没做（旋转文字层没建起来、中间纹理没建起来、或文字绘制失败）——
    /// 调用方无需关心。旋转合成管线 [`RotBlit`] 构造时必定存在。
    ///
    /// # 尺寸
    ///
    /// 主目标 `(W, H)`（如 48×360）⇒ 中间纹理 `(H, W)`（360×48）。
    /// 排版在中间纹理的坐标系里进行（见 `TextLayer::prepare` 的 `unrotate_rect`）。
    /// # 主轴尾端渐隐
    ///
    /// 旋转层里一段英文歌词可能是**一段** `TextItem`，单个 `color.a` 无法表达
    /// 「段尾淡出」，所以渐隐放在片元着色器里按**屏幕 y 逐像素**做（B2'）。
    ///
    /// 参数由调用方从 `Scene::rot_edge_fade_px` / `Scene::rot_edge_fade_cross`
    /// 传进来；`band_px <= 0` 表示这一帧不渐隐（shader 里直接跳过）。
    fn blit_rotated_text(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        width: u32,
        height: u32,
        rotation_deg: i32,
        band_px: f32,
        fade_cross: Option<(i32, i32)>,
    ) -> bool {
        let text = if rotation_deg > 0 {
            self.text_rot_cw.as_ref()
        } else {
            self.text_rot_ccw.as_ref()
        };
        let Some(text) = text else {
            return false;
        };
        let rot = &self.rot;
        // 方向在写完参数、建绑定组之前就定下来：两个方向各用一份参数缓冲，
        // 同一 encoder 里连续录两次 blit 时互不覆盖（见 `RotBlit::params_ccw`）。
        let (dir, params_buf) = if rotation_deg > 0 {
            (1.0f32, &rot.params_cw)
        } else {
            (-1.0f32, &rot.params_ccw)
        };
        // 中间纹理（横向）
        let mid_w = height;
        let mid_h = width;
        if mid_w == 0 || mid_h == 0 {
            return false;
        }
        if self.mid.is_none() || self.mid_size != (mid_w, mid_h) {
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("text-mid"),
                size: wgpu::Extent3d {
                    width: mid_w,
                    height: mid_h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: Self::TARGET_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            self.mid = Some((tex, view));
            self.mid_size = (mid_w, mid_h);
        }
        let Some((_, mid_view)) = self.mid.as_ref() else {
            return false;
        };

        // 1) 把文字画到中间纹理（清成全透明）
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("text-mid"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: mid_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Err(e) = text.render(&mut pass) {
                tracing::debug!("竖排文字绘制失败：{e}");
                return false;
            }
        }

        // 2) 旋转合成进主目标
        let Some(target) = self.target.as_ref() else {
            return false;
        };
        let target_view = target.view.clone();
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rotate-bg"),
            layout: &rot.bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(mid_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&rot.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params_buf.as_entire_binding(),
                },
            ],
        });
        // dir: +1 顺时针（+90 层）、-1 逆时针（-90 层），已在上方选定；必须与
        // `TextLayer::unrotate_rect` 用**同一个方向**，否则文字会转反（字形上下
        // 颠倒/左右镜像）。右侧任务栏的英文歌词旋转段也走 +90 层
        // （`TextItem::rotation_override_deg = Some(90)`），只有跟随场景朝向的
        // hover 时间等仍走 -90 层。
        // 渐隐的交叉轴区间在**屏幕朝向坐标系**（= 主目标像素）里，着色器直接拿
        // `dst_px.x` 比对，不需要换算到中间纹理。`None` / 空区间 = 整宽不限。
        let (cross_lo, cross_hi) = match fade_cross {
            Some((lo, hi)) => (lo as f32, hi as f32),
            None => (0.0f32, 0.0f32),
        };
        // `RotParams`：dst(2) + dir(1) + fade_px(1) + fade_cross(2) = 6，
        // 后面补 2 个占位凑成 32 B（与 buffer 大小一致）。
        let params: [f32; 8] = [
            width as f32,
            height as f32,
            dir,
            if band_px > 0.0 { band_px } else { 0.0 },
            cross_lo,
            cross_hi,
            0.0,
            0.0,
        ];
        self.queue.write_buffer(params_buf, 0, bytemuck::cast_slice(&params));

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rotate-blit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load, // 保留已画的图元
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&rot.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..6, 0..1);
        }
        true
    }

    /// 横排右缘渐隐（批次 6）：把 `text_fade` 层画进整幅离屏纹理，再按屏幕 x 渐隐贴回主目标。
    ///
    /// `band_px <= 0` 或 `band_end <= 0` 时整幅 1:1 贴回（等价于不渐隐）。
    /// 返回 `false` 表示没做（渐隐文字层没建起来、离屏纹理没建起来、或文字绘制失败）——
    /// 调用方会留一条 warn，因为这是用户能看见的「渐隐歌词没了」。
    fn blit_faded_text(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        width: u32,
        height: u32,
        band_px: f32,
        band_end: f32,
    ) -> bool {
        let Some(text) = self.text_fade.as_ref() else {
            return false;
        };
        let fade = &self.fade;
        if width == 0 || height == 0 {
            return false;
        }
        // 离屏纹理：与主目标同尺寸、同格式（预乘 alpha 的直立文字）。
        if self.fade_tex.is_none() || self.fade_size != (width, height) {
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("text-fade"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: Self::TARGET_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            self.fade_tex = Some((tex, view));
            self.fade_size = (width, height);
        }
        let Some((_, fade_view)) = self.fade_tex.as_ref() else {
            return false;
        };

        // 1) 把渐隐文字画到离屏纹理（清成全透明）
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("text-fade"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: fade_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Err(e) = text.render(&mut pass) {
                tracing::debug!("横排渐隐文字绘制失败：{e}");
                return false;
            }
        }

        // 2) 渐隐合成进主目标（保留已画的图元与其他文字）
        let Some(target) = self.target.as_ref() else {
            return false;
        };
        let target_view = target.view.clone();
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fade-bg"),
            layout: &fade.bind_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(fade_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&fade.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: fade.params.as_entire_binding(),
                },
            ],
        });
        // `FadeParams`：dst(2) + fade_px(1) + fade_end(1) = 4 个 f32（16 B）。
        let params: [f32; 4] = [width as f32, height as f32, band_px.max(0.0), band_end.max(0.0)];
        self.queue.write_buffer(&fade.params, 0, bytemuck::cast_slice(&params));

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("fade-blit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load, // 保留已画的图元
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&fade.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..6, 0..1);
        }
        true
    }

    fn ensure_vertex_capacity(&mut self, needed_vertices: u64) {
        if needed_vertices <= self.vertex_capacity {
            return;
        }
        // 一次翻倍，避免逐帧重建。
        let capacity = needed_vertices.next_power_of_two().max(256);
        self.vertex_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vertices"),
            size: capacity * std::mem::size_of::<GpuVertex>() as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.vertex_capacity = capacity;
    }

    fn build_pipeline(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> (wgpu::RenderPipeline, wgpu::Buffer, u64, wgpu::BindGroupLayout) {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("primitives"),
            source: wgpu::ShaderSource::Wgsl(shader::PRIMITIVES.into()),
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("primitives-textures"),
            entries: &primitives_bind_group_layout_entries(),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("primitives"),
            // @group(0)：封面（0/1）与任务栏背景（2/3）两对纹理绑定，见 `make_bind_group`。
            bind_group_layouts: &[Some(&texture_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("primitives"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<GpuVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x2,
                            offset: 0,
                            shader_location: 0,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x4,
                            offset: 8,
                            shader_location: 1,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32x2,
                            offset: 24,
                            shader_location: 2,
                        },
                        wgpu::VertexAttribute {
                            format: wgpu::VertexFormat::Float32,
                            offset: 32,
                            shader_location: 3,
                        },
                    ],
                })],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: Self::TARGET_FORMAT,
                    // 颜色已经是预乘的（见 Scene::push_rect），所以用预乘混合。
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let capacity = 256u64;
        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("vertices"),
            contents: bytemuck::cast_slice(&vec![GpuVertex::ZERO; capacity as usize]),
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        });
        let _ = queue;
        (pipeline, vertex_buffer, capacity, texture_layout)
    }
}

/// 图元 `@group(0)` 绑定组的 4 个条目：0 封面贴图、1 封面采样器、
/// 2 背景贴图、3 背景采样器。
///
/// 抽成独立函数是为了在没有 GPU 设备的单测里钉住绑定号与类型 —— 它们必须与
/// `shader::PRIMITIVES` 的 `@binding(0..=3)` 及 [`GpuContext::make_bind_group`] 一致。
fn primitives_bind_group_layout_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    let texture = |binding: u32| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let sampler = |binding: u32| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    };
    [texture(0), sampler(1), texture(2), sampler(3)]
}

/// `set_backdrop` 的像素入参校验：`w`/`h` 必须非 0，且至少容纳 `w * h * 4` 字节。
///
/// 抽成纯函数是为了在没有 GPU 设备的单测里钉住边界（长度恰好 / 有多余尾巴 /
/// 长度不够 / 0 尺寸 / 乘法溢出）。
fn backdrop_pixels_valid(pixels: &[u8], w: u32, h: u32) -> bool {
    if w == 0 || h == 0 {
        return false;
    }
    match (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4)) {
        Some(need) => pixels.len() >= need,
        None => false,
    }
}

/// 封面 / 背景纹理共用的描述符：`Rgba8Unorm`、单 mip、单采样、
/// `TEXTURE_BINDING | COPY_DST`。
///
/// 必须是 `Rgba8Unorm` 而非 sRGB：目标是非 sRGB 的 `Bgra8Unorm`，用 sRGB 纹理
/// 会让封面 / 背景整体偏亮一档（理由同 crate 文档）。
fn rgba_texture_descriptor(label: &'static str, w: u32, h: u32) -> wgpu::TextureDescriptor<'static> {
    wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    }
}

/// 封面 / 背景共用的采样器描述符：线性过滤 + clamp-to-edge。
fn linear_clamp_sampler_descriptor() -> wgpu::SamplerDescriptor<'static> {
    wgpu::SamplerDescriptor {
        label: Some("primitives-textures"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        ..Default::default()
    }
}

/// 把 `Rgba8` 转成预乘的 f32 四元组（与 [`Rgba8::to_premultiplied_bgra`] 同口径）。
pub(crate) fn premultiplied_f32(c: Rgba8) -> [f32; 4] {
    let a = c.a as f32 / 255.0;
    [
        (c.r as f32 / 255.0) * a,
        (c.g as f32 / 255.0) * a,
        (c.b as f32 / 255.0) * a,
        a,
    ]
}

/// 一行的未 padding 字节数（`width * 4`），与 [`crate::Frame::stride`] 同一定义。
fn frame_stride(width: u32) -> usize {
    width as usize * Frame::BYTES_PER_PIXEL
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M-08 回归：`wait_for_map` 的 SleepPoll 分支必须处理 poll 错误——
    /// 连续失败达上限时返回 `MapFailed`（交由上层设备丢失恢复流程），
    /// 原先 `let _ = self.device.poll(...)` 会无限自旋。
    #[test]
    fn wait_for_map_handles_poll_errors() {
        let src = include_str!("gpu.rs");
        let start = src.find("fn wait_for_map(").expect("wait_for_map 定义");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(
            body.contains("WAIT_FOR_MAP_MAX_POLL_ERRORS"),
            "poll 错误必须有上限判定（M-08）"
        );
        assert!(
            body.contains("GpuError::MapFailed"),
            "达到上限必须返回 MapFailed（M-08）"
        );
        // 上限必须是有限小值（设备丢失的错误是持续性的，瞬态容忍几次就够）。
        assert_eq!(WAIT_FOR_MAP_MAX_POLL_ERRORS, 5);
    }

    /// M-09 回归：`fonts()` 没给时（设备丢失重建）也必须先建**一个**共享
    /// `FontSystem` 给三层复用——原先三个 `TextLayer::new` 各扫一遍系统字体
    /// （387 ms/次，重建 ≈ +0.8 s）。
    #[test]
    fn font_fallback_builds_one_shared_font_system() {
        let src = include_str!("gpu.rs");
        let start = src.find("fn with_fonts_inner(").expect("with_fonts_inner 定义");
        let tail = &src[start..];
        let end = tail.find("\n    fn ").unwrap_or(tail.len());
        let body = &tail[..end];
        assert!(
            body.contains("or_else(") && body.contains("cosmic_text::FontSystem::new()"),
            "fonts() 为 None 时必须回退建一个共享 FontSystem（M-09）"
        );
        // 共享建层路径不得再有无条件回退：make 里 `None => TextLayer::new` 只在
        // FontSystem 构造 panic 时才可能走到。
        assert!(
            body.matches("TextLayer::new(&device").count() == 1,
            "TextLayer::new 只能作为 FontSystem 构造 panic 的兜底"
        );
    }

    /// 异步回读路径的耗时契约：`PendingFrame::stats` 必须原样报告提交时实测的
    /// `cpu_submit_us`，`readback_us` 才从 `submit()` 返回到 map 回调被观察到。
    #[test]
    fn pending_frame_stats_keep_submit_time_separate_from_map_wait() {
        let submit_at = std::time::Instant::now();
        let pending = PendingFrame {
            width: 8,
            height: 8,
            padded: 32,
            unpadded: 32,
            cpu_submit_us: 123,
            submit_at,
        };
        let stats = pending.stats(submit_at + std::time::Duration::from_millis(5), 7);
        assert_eq!(
            stats.cpu_submit_us, 123,
            "cpu_submit_us 必须是提交时实测值，不是 map 等待"
        );
        assert_eq!(stats.readback_us, 5_000, "readback_us 才是 submit 返回 → map 完成");
        assert_eq!(stats.copy_us, 7);
        assert_eq!(stats.total_us(), 123 + 5_000 + 7);
    }

    /// 接线锁（审计 Low）：原实现把 `wait_for_map` 的等待时长记成 `cpu_submit_us`。
    /// 现在必须在 `submit_frame` 里实测到 `queue.submit()` 返回并存入 `PendingFrame`，
    /// 由 `take_previous_frame_into` 经 `PendingFrame::stats` 原样报告。
    #[test]
    fn submit_frame_times_cpu_submit_to_queue_submit_and_take_reuses_it() {
        let src = include_str!("gpu.rs");
        let submit_start = src.find("pub fn submit_frame(").expect("submit_frame 定义");
        let submit_tail = &src[submit_start..];
        let submit_end = submit_tail
            .find("\n    /// 取上一帧的像素")
            .expect("submit_frame 结束锚点");
        let submit_body = &submit_tail[..submit_end];
        let queue_submit = submit_body.find("self.queue.submit(").expect("queue.submit 调用");
        let after_submit = &submit_body[queue_submit..];
        assert!(
            after_submit.contains("let submit_at = std::time::Instant::now();"),
            "submit_at 必须在 queue.submit() 返回之后记录"
        );
        assert!(
            after_submit.contains("probe_delta_us(t_start, submit_at)"),
            "cpu_submit_us 必须实测『开始编码 → queue.submit() 返回』"
        );
        assert!(
            after_submit.contains("cpu_submit_us,"),
            "PendingFrame 必须保存 cpu_submit_us"
        );

        let take_start = src
            .find("pub fn take_previous_frame_into(")
            .expect("take_previous_frame_into 定义");
        let take_tail = &src[take_start..];
        let take_end = take_tail
            .find("\n    /// 取上一帧的像素（**每次分配新")
            .expect("take_previous_frame_into 结束锚点");
        let take_body = &take_tail[..take_end];
        assert!(
            !take_body.contains("wait_us"),
            "不得再把 map 等待时长记成 cpu_submit_us"
        );
        assert!(
            take_body.contains("pending.stats("),
            "耗时汇总必须走 PendingFrame::stats"
        );
    }

    /// 旋转方向：默认跟随场景；英文歌词旋转段可用 `rotation_override_deg` 固定为
    /// 顺时针 +90（右侧任务栏也读到与左侧一致的方向）；横排与真竖排项不进旋转层。
    #[test]
    fn rotated_direction_follows_scene_unless_overridden() {
        let rect = meowody_core::Rect::from_xywh(10, 10, 40, 20);
        let default_item = TextItem::new("01:23 / 04:56", 11.0, 11.0, Rgba8::WHITE, rect);
        let run = TextItem::new("love", 18.0, 18.0, Rgba8::WHITE, rect).with_rotation_override(90);
        let upright = TextItem::new("词", 18.0, 18.0, Rgba8::WHITE, rect)
            .with_vertical(true)
            .with_rotation_override(90);

        let mut scene = Scene::new(48, 360);
        scene.rotation_deg = -90;
        assert_eq!(
            GpuContext::rotated_direction(&scene, &default_item),
            Some(-90),
            "右侧 hover 时间等默认仍跟随场景逆时针"
        );
        assert_eq!(
            GpuContext::rotated_direction(&scene, &run),
            Some(90),
            "英文歌词旋转段右侧也必须顺时针 +90"
        );
        assert_eq!(
            GpuContext::rotated_direction(&scene, &upright),
            None,
            "真竖排中文不进旋转层"
        );

        scene.rotation_deg = 90;
        assert_eq!(GpuContext::rotated_direction(&scene, &default_item), Some(90));
        assert_eq!(GpuContext::rotated_direction(&scene, &run), Some(90));

        scene.rotation_deg = 0;
        assert_eq!(
            GpuContext::rotated_direction(&scene, &run),
            None,
            "横排场景一律直立，覆盖值不生效"
        );
    }

    // ---------- 圆形遮罩（纯 CPU，不需要 GPU） ----------

    fn opaque_square(n: u32) -> Vec<u8> {
        let mut v = vec![0u8; (n * n * 4) as usize];
        for px in v.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[200, 100, 50, 255]);
        }
        v
    }

    fn alpha_at(px: &[u8], w: u32, x: u32, y: u32) -> u8 {
        px[((y * w + x) * 4 + 3) as usize]
    }

    /// 四个角必须被抹成**完全透明**（圆角矩形圆角之外）。
    #[test]
    fn round_rect_mask_clears_the_corners() {
        for n in [40u32, 48, 96] {
            let mut px = opaque_square(n);
            GpuContext::apply_round_rect_mask(&mut px, n, n);
            for (x, y) in [(0, 0), (n - 1, 0), (0, n - 1), (n - 1, n - 1)] {
                assert_eq!(alpha_at(&px, n, x, y), 0, "n={n} 角 ({x},{y}) 应完全透明");
            }
            // 角上那三个通道也必须一起归零（预乘格式下 rgb 必须 ≤ alpha）。
            assert_eq!(px[0], 0, "n={n}: 角上 R 通道未清零 —— 会出亮边");
        }
    }

    /// 中心附近必须**完全保留**原色（不能被遮罩改动）。
    #[test]
    fn round_rect_mask_keeps_the_center() {
        for n in [40u32, 96] {
            let mut px = opaque_square(n);
            GpuContext::apply_round_rect_mask(&mut px, n, n);
            let c = n / 2;
            assert_eq!(alpha_at(&px, n, c, c), 255, "n={n}: 中心 alpha 应满");
            let idx = ((c * n + c) * 4) as usize;
            assert_eq!(&px[idx..idx + 3], &[200, 100, 50], "n={n}: 中心颜色被改动");
        }
    }

    /// 边缘必须**部分透明**（抗锯齿生效，不是硬边），且圆角矩形比圆有更长的
    /// 直边——用「上边中点」验证直边也被羽化，而不只是四角。
    #[test]
    fn round_rect_mask_has_a_soft_edge() {
        let n = 96u32;
        let mut px = opaque_square(n);
        GpuContext::apply_round_rect_mask(&mut px, n, n);
        let mut partial = 0;
        for i in 0..n * n {
            let a = px[(i * 4 + 3) as usize];
            if a > 0 && a < 255 {
                partial += 1;
            }
        }
        // 圆角矩形周长 > 内切圆周长，1px 羽化至少覆盖上百像素。
        assert!(partial >= 100, "只有 {partial} 个半透明像素 —— 边缘硬切");
        // 上边中点（x=n/2, y=0）：圆角矩形的直边在这里，应半透明。
        let top_mid = alpha_at(&px, n, n / 2, 0);
        assert!(top_mid > 0 && top_mid < 255, "直边中点未羽化：alpha={top_mid}");
    }

    /// 圆角矩形是「圆角」不是「大圆」——用近角点区分两者。
    ///
    /// 圆角半径 ≈ 短边×0.25 ≈ 24px（用户 2026-12-14 从 0.14 调大），
    /// 近角点 (12,12) 距角 (0.5,0.5) 较近、但距中心 (48,48) 很远：
    /// 圆角矩形里**在内**（alpha≈255），内切圆（r≈48）里**在外**（alpha=0）。
    /// 这条专挡"radius 误用成短边一半"。
    #[test]
    fn round_rect_mask_is_rounded_rect_not_circle() {
        let n = 96u32;
        let mut px = opaque_square(n);
        GpuContext::apply_round_rect_mask(&mut px, n, n);
        // (12,12)：0.25 圆角矩形内（直边延伸到这里）；若退化成内切圆则 alpha=0。
        let near_corner = alpha_at(&px, n, 12, 12);
        assert!(near_corner > 200, "近角点应在圆角矩形内：alpha={near_corner}");
        // 边中点稍内 (n/2, 4)：两种形状都在内，作对照。
        let edge_mid = alpha_at(&px, n, n / 2, 4);
        assert!(edge_mid > 200, "直边内侧应几乎全满：alpha={edge_mid}");
    }

    /// 圆角比例锁定为 0.25（用户 2026-12-14 从 0.14 调大）。
    ///
    /// (6,6) 在 0.14 的圆角内（旧实现 alpha=255），在 0.25 的圆角外（alpha=0）。
    /// 把 `COVER_CORNER_RATIO` 改回 0.14 ⇒ 此点重新变满 ⇒ 红。
    #[test]
    fn round_rect_mask_corner_ratio_is_locked_at_025() {
        let n = 96u32;
        let mut px = opaque_square(n);
        GpuContext::apply_round_rect_mask(&mut px, n, n);
        assert_eq!(
            alpha_at(&px, n, 6, 6),
            0,
            "0.25 圆角下 (6,6) 应被切掉；若改回 0.14 会变满"
        );
    }

    /// 非正方形输入不 panic、不越界，四角仍被抹掉。
    #[test]
    fn round_rect_mask_handles_non_square() {
        let (w, h) = (80u32, 40u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        for p in px.as_chunks_mut::<4>().0 {
            p.copy_from_slice(&[10, 20, 30, 255]);
        }
        GpuContext::apply_round_rect_mask(&mut px, w, h);
        assert!(alpha_at(&px, w, w / 2, 0) > 0, "上边中点应部分可见");
        assert_eq!(alpha_at(&px, w, 0, 0), 0, "左上角应在圆角外");
        assert_eq!(alpha_at(&px, w, w / 2, h / 2), 255, "中心应全满");
    }

    /// 退化输入（0/1 边长、长度不符）必须静默返回，绝不 panic、绝不写越界。
    #[test]
    fn round_rect_mask_rejects_degenerate_input() {
        let mut px = vec![255u8; 4];
        GpuContext::apply_round_rect_mask(&mut px, 0, 0);
        GpuContext::apply_round_rect_mask(&mut px, 1, 1);
        GpuContext::apply_round_rect_mask(&mut px, 4, 4); // 长度不符
        assert_eq!(px, vec![255u8; 4], "退化输入不该改动像素");
    }

    #[test]
    fn stats_percentiles_of_even_sample() {
        let s = ReadbackStats::from_samples(vec![10, 20, 30, 40]);
        assert_eq!(s.frames, 4);
        assert_eq!(s.max_us, 40);
        assert_eq!(s.total_readback_us, 100);
        // (4-1)*0.5 = 1.5 -> round = 2 -> samples[2] = 30
        assert_eq!(s.p50_us, 30);
    }

    #[test]
    fn stats_of_empty_samples_is_zero() {
        let s = ReadbackStats::from_samples(vec![]);
        assert_eq!(s, ReadbackStats::default());
        assert!(!s.meets_r1_threshold());
    }

    #[test]
    fn r1_threshold_uses_p95() {
        let ok = ReadbackStats {
            frames: 100,
            p50_us: 300,
            p95_us: 900,
            max_us: 5000,
            total_readback_us: 0,
        };
        assert!(ok.meets_r1_threshold(), "偶发 max 超标不应否定 p95 达标");
        let bad = ReadbackStats {
            frames: 100,
            p50_us: 300,
            p95_us: 2000,
            max_us: 3000,
            total_readback_us: 0,
        };
        assert!(!bad.meets_r1_threshold(), "p95 == 2000 不满足 <2ms");
    }

    #[test]
    fn premultiplied_matches_byte_version() {
        let c = Rgba8::rgba(200, 100, 50, 128);
        let f = premultiplied_f32(c);
        let b = c.to_premultiplied_bgra();
        let approx = |x: f32, y: u8| (x - y as f32 / 255.0).abs() < 0.01;
        assert!(approx(f[0], b[2]), "r: {} vs {}", f[0], b[2]);
        assert!(approx(f[1], b[1]), "g: {} vs {}", f[1], b[1]);
        assert!(approx(f[2], b[0]), "b: {} vs {}", f[2], b[0]);
        assert!(approx(f[3], b[3]), "a: {} vs {}", f[3], b[3]);
    }

    // ---------- 背景纹理模式（mode 2）：纯 CPU 契约测试，不需要 GPU 设备 ----------

    /// 着色器必须把背景绑在 group 0 的 binding 2/3，并在 mode 1.5 以上走背景采样、
    /// 只乘 alpha（背景已预乘，不能再反预乘 / 再乘 rgb）。
    #[test]
    fn primitives_shader_has_backdrop_mode_branch_and_bindings() {
        let src = crate::gpu::shader::PRIMITIVES;
        for binding in [
            "@group(0) @binding(0) var cover_tex: texture_2d<f32>;",
            "@group(0) @binding(1) var cover_sampler: sampler;",
            "@group(0) @binding(2) var backdrop_tex: texture_2d<f32>;",
            "@group(0) @binding(3) var backdrop_sampler: sampler;",
        ] {
            assert!(src.contains(binding), "PRIMITIVES 缺绑定：{binding}");
        }
        assert!(
            src.contains("if (in.mode < 1.5)"),
            "应保留 mode 1 封面分支并把它与 mode 2 隔开"
        );
        assert!(
            src.contains("textureSampleLevel(backdrop_tex, backdrop_sampler, in.uv, 0.0)"),
            "mode 2 应采样 backdrop_tex"
        );
        assert!(
            src.contains("return vec4<f32>(tex.rgb * in.color.a, tex.a * in.color.a);"),
            "背景已预乘，只能按 color.a 整体缩放"
        );
    }

    /// 绑定号与类型：0/2 = 可过滤 2D float 贴图，1/3 = 过滤采样器，均只在片元阶段可见。
    #[test]
    fn bind_group_layout_has_cover_and_backdrop_pairs() {
        let entries = primitives_bind_group_layout_entries();
        let bindings: Vec<u32> = entries.iter().map(|e| e.binding).collect();
        assert_eq!(bindings, vec![0, 1, 2, 3]);
        for (i, e) in entries.iter().enumerate() {
            assert_eq!(e.visibility, wgpu::ShaderStages::FRAGMENT, "entry {i} 可见性");
            assert!(e.count.is_none());
            if i % 2 == 0 {
                assert!(
                    matches!(
                        e.ty,
                        wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        }
                    ),
                    "binding {i} 应为可过滤的 2D float 贴图"
                );
            } else {
                assert!(
                    matches!(e.ty, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
                    "binding {i} 应为过滤采样器"
                );
            }
        }
    }

    /// 采样器：线性过滤 + clamp-to-edge（封面与背景共用）。
    #[test]
    fn texture_sampler_is_linear_and_clamped() {
        let s = linear_clamp_sampler_descriptor();
        assert_eq!(s.mag_filter, wgpu::FilterMode::Linear);
        assert_eq!(s.min_filter, wgpu::FilterMode::Linear);
        assert_eq!(s.address_mode_u, wgpu::AddressMode::ClampToEdge);
        assert_eq!(s.address_mode_v, wgpu::AddressMode::ClampToEdge);
    }

    /// 纹理：Rgba8Unorm（非 sRGB）+ 绑定 / 拷贝用途（背景与封面同一套）。
    #[test]
    fn texture_descriptor_is_rgba8_unorm_and_uploadable() {
        let d = rgba_texture_descriptor("backdrop", 320, 48);
        assert_eq!(d.format, wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(d.size.width, 320);
        assert_eq!(d.size.height, 48);
        assert_eq!(d.size.depth_or_array_layers, 1);
        assert!(d.usage.contains(wgpu::TextureUsages::TEXTURE_BINDING));
        assert!(d.usage.contains(wgpu::TextureUsages::COPY_DST));
    }

    /// `set_backdrop` 的入参校验：允许多余尾巴（>= w*h*4），拒绝 0 尺寸 / 长度不够 / 溢出。
    #[test]
    fn backdrop_pixels_valid_accepts_correct_or_padded_length() {
        assert!(backdrop_pixels_valid(&[0u8; 4], 1, 1));
        assert!(backdrop_pixels_valid(&[0u8; 12], 1, 1), "多出来的尾巴应允许");
        assert!(backdrop_pixels_valid(&[0u8; 320 * 48 * 4], 320, 48));
        assert!(!backdrop_pixels_valid(&[0u8; 3], 1, 1), "少一个字节应拒绝");
        assert!(!backdrop_pixels_valid(&[], 1, 0), "0 高应拒绝");
        assert!(!backdrop_pixels_valid(&[], 0, 1), "0 宽应拒绝");
        assert!(
            !backdrop_pixels_valid(&[], u32::MAX, u32::MAX),
            "尺寸乘积溢出应拒绝而不是 panic"
        );
    }

    /// 公开 API 签名的编译期检查：不需要真实 GPU 设备。
    #[test]
    fn set_backdrop_has_the_expected_public_signature() {
        // 背景与封面共用同一上传签名：`(预乘像素, 宽, 高, 内容指纹)`。
        type SetImageFn = fn(&mut GpuContext, Option<(&[u8], u32, u32, u64)>);
        let _: SetImageFn = GpuContext::set_backdrop;
        // 原有封面 API 的签名不变。
        let _: SetImageFn = GpuContext::set_cover;
    }

    // ---------- 背景纹理模式（mode 2）：真 GPU 渲染冒烟 ----------
    // 与 tests/bar_shape.rs 等既有集成测试一样依赖本机可用的 GPU 适配器；
    // 上面的纯 CPU 契约测试不需要设备。

    /// 真渲染：8×8 预乘背景纹理经 `set_backdrop` + `push_backdrop` 画到 8×8 帧上。
    ///
    /// 覆盖四件事：
    /// 1. mode 2 确实采样 `backdrop_tex`，uv (0,0) 在左上（与 CPU 烘焙同向）；
    /// 2. 预乘纹理只按 `color.a`（opacity）整体缩放，不再乘 rgb、不反预乘；
    /// 3. 非 0 相同 key 跳过重传；换 key 才换图；
    /// 4. `set_backdrop(None)` 回到 1×1 全透明并重建绑定组；`Some(key=0)` 总是上传。
    #[test]
    fn backdrop_mode_renders_premultiplied_texture_with_opacity_and_resets() {
        use meowody_core::Rect;

        let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

        // 8×8 预乘 RGBA，四象限纯色（像素中心正好落在纹素中心，线性采样无混色）：
        // 左上红 50%、右上绿 ~78%、左下蓝满、右下灰 ~39%。
        let mut backdrop = Vec::with_capacity(8 * 8 * 4);
        for y in 0..8u32 {
            for x in 0..8u32 {
                let texel: [u8; 4] = match (x < 4, y < 4) {
                    (true, true) => [128, 0, 0, 128],
                    (false, true) => [0, 200, 0, 200],
                    (true, false) => [0, 0, 255, 255],
                    (false, false) => [100, 100, 100, 100],
                };
                backdrop.extend_from_slice(&texel);
            }
        }
        gpu.set_backdrop(Some((&backdrop, 8, 8, 7)));

        // Frame 像素是 BGRA 预乘；统一转成 RGBA 方便断言。
        fn px(frame: &Frame, x: u32, y: u32) -> [u8; 4] {
            let i = (y * frame.stride + x * 4) as usize;
            [
                frame.pixels[i + 2],
                frame.pixels[i + 1],
                frame.pixels[i],
                frame.pixels[i + 3],
            ]
        }
        fn close(got: [u8; 4], want: [u8; 4]) -> bool {
            got.iter()
                .zip(want.iter())
                .all(|(g, w)| (*g as i32 - *w as i32).abs() <= 2)
        }

        // 全帧 + opacity 0.5：输出 = 预乘纹理 × 0.5（混合在透明清屏上，无其它图元）。
        let mut scene = Scene::new(8, 8);
        scene.push_backdrop(Rect::from_xywh(0, 0, 8, 8), 0.5);
        let frame = gpu.render(&scene).expect("背景帧渲染失败");
        assert!(close(px(&frame, 1, 1), [64, 0, 0, 64]), "左上: {:?}", px(&frame, 1, 1));
        assert!(
            close(px(&frame, 6, 1), [0, 100, 0, 100]),
            "右上: {:?}",
            px(&frame, 6, 1)
        );
        assert!(
            close(px(&frame, 1, 6), [0, 0, 128, 128]),
            "左下: {:?}",
            px(&frame, 1, 6)
        );
        assert!(
            close(px(&frame, 6, 6), [50, 50, 50, 50]),
            "右下: {:?}",
            px(&frame, 6, 6)
        );
        assert!(
            close(px(&frame, 0, 0), [64, 0, 0, 64]),
            "左上角像素: {:?}",
            px(&frame, 0, 0)
        );
        assert!(
            close(px(&frame, 7, 7), [50, 50, 50, 50]),
            "右下角像素: {:?}",
            px(&frame, 7, 7)
        );

        // 子矩形 + opacity 1.0：矩形外全透明，矩形内 uv 仍铺满 (0,0)-(1,1)。
        let mut sub = Scene::new(8, 8);
        sub.push_backdrop(Rect::from_xywh(2, 2, 4, 4), 1.0);
        let frame = gpu.render(&sub).expect("子矩形背景帧渲染失败");
        assert_eq!(px(&frame, 1, 1), [0, 0, 0, 0], "矩形外应保持清屏透明");
        assert_eq!(px(&frame, 6, 6), [0, 0, 0, 0], "矩形外应保持清屏透明");
        assert!(
            close(px(&frame, 2, 2), [128, 0, 0, 128]),
            "子矩形左上: {:?}",
            px(&frame, 2, 2)
        );
        assert!(
            close(px(&frame, 5, 2), [0, 200, 0, 200]),
            "子矩形右上: {:?}",
            px(&frame, 5, 2)
        );
        assert!(
            close(px(&frame, 2, 5), [0, 0, 255, 255]),
            "子矩形左下: {:?}",
            px(&frame, 2, 5)
        );
        assert!(
            close(px(&frame, 5, 5), [100, 100, 100, 100]),
            "子矩形右下: {:?}",
            px(&frame, 5, 5)
        );

        // 同 key 早退：像素换成纯白但 key 不变 → 仍画旧纹理（证明没有重传）。
        let white = vec![255u8; 8 * 8 * 4];
        gpu.set_backdrop(Some((&white, 8, 8, 7)));
        let mut full = Scene::new(8, 8);
        full.push_backdrop(Rect::from_xywh(0, 0, 8, 8), 1.0);
        let frame = gpu.render(&full).expect("同 key 帧渲染失败");
        assert!(
            close(px(&frame, 1, 1), [128, 0, 0, 128]),
            "同 key 不应重传: {:?}",
            px(&frame, 1, 1)
        );
        assert!(
            close(px(&frame, 1, 6), [0, 0, 255, 255]),
            "opacity=1 应原样输出预乘纹理: {:?}",
            px(&frame, 1, 6)
        );

        // 换 key + 新纹理：应真正替换。
        gpu.set_backdrop(Some((&white, 8, 8, 8)));
        let frame = gpu.render(&full).expect("换 key 帧渲染失败");
        assert!(
            close(px(&frame, 1, 1), [255, 255, 255, 255]),
            "换 key 后应画新纹理: {:?}",
            px(&frame, 1, 1)
        );

        // 关闭背景：回到 1×1 全透明 → 整帧透明。
        gpu.set_backdrop(None);
        let frame = gpu.render(&full).expect("关闭背景帧渲染失败");
        assert!(frame.pixels.iter().all(|&b| b == 0), "set_backdrop(None) 后应全透明");

        // key == 0 是「总是上传」兜底：即使当前 key 也是 0（刚重置过）也要生效。
        let red = [255u8, 0, 0, 255];
        gpu.set_backdrop(Some((&red, 1, 1, 0)));
        let frame = gpu.render(&full).expect("key=0 帧渲染失败");
        assert!(
            close(px(&frame, 3, 3), [255, 0, 0, 255]),
            "Some(key=0) 应总是上传: {:?}",
            px(&frame, 3, 3)
        );

        // 非法输入静默忽略：不改状态、不 panic。
        gpu.set_backdrop(Some((&[1, 2, 3], 1, 1, 99)));
        gpu.set_backdrop(Some((&[1, 2, 3, 4], 0, 1, 99)));
        let frame = gpu.render(&full).expect("非法输入后帧渲染失败");
        assert!(
            close(px(&frame, 3, 3), [255, 0, 0, 255]),
            "非法输入不应改状态: {:?}",
            px(&frame, 3, 3)
        );
    }

    /// 封面 `key == 0` 的去重语义必须与背景一致：非 0 相同 key 才跳过；
    /// `key == 0` 是「总是上传」兜底；`Some(.., 0)` 上传后 `None` 仍须复位成白图。
    #[test]
    fn cover_key_zero_always_uploads_and_none_resets() {
        use meowody_core::Rect;
        let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
        let mut scene = Scene::new(8, 8);
        scene.push_image(Rect::from_xywh(0, 0, 8, 8), Rgba8::WHITE);

        fn px(frame: &Frame, x: u32, y: u32) -> [u8; 4] {
            let i = (y * frame.stride + x * 4) as usize;
            [
                frame.pixels[i + 2],
                frame.pixels[i + 1],
                frame.pixels[i],
                frame.pixels[i + 3],
            ]
        }
        fn is_rgb(frame: &Frame, rgb: [u8; 3]) -> bool {
            let p = px(frame, 3, 3);
            p[..3] == rgb && p[3] == 255
        }

        let white = [255u8, 255, 255];
        let red = [255u8, 0, 0];
        let green = [0u8, 255, 0];
        let red_px = [255u8, 0, 0, 255];
        let green_px = [0u8, 255, 0, 255];

        // 默认 1×1 白图 × 白 tint → 白。
        let frame = gpu.render(&scene).expect("默认封面帧渲染失败");
        assert!(is_rgb(&frame, white), "默认应为白色: {:?}", px(&frame, 3, 3));

        // 非 0 key 上传红色。
        gpu.set_cover(Some((&red_px, 1, 1, 7)));
        let frame = gpu.render(&scene).expect("红色封面帧渲染失败");
        assert!(is_rgb(&frame, red), "应画出红色封面: {:?}", px(&frame, 3, 3));

        // 相同非 0 key 不重传：内容换成绿色仍应显示旧红色。
        gpu.set_cover(Some((&green_px, 1, 1, 7)));
        let frame = gpu.render(&scene).expect("同 key 帧渲染失败");
        assert!(is_rgb(&frame, red), "相同非 0 key 不应重传: {:?}", px(&frame, 3, 3));

        // 换 key 上传绿色。
        gpu.set_cover(Some((&green_px, 1, 1, 8)));
        let frame = gpu.render(&scene).expect("换 key 帧渲染失败");
        assert!(is_rgb(&frame, green), "换 key 后应上传新图: {:?}", px(&frame, 3, 3));

        // None → 回 1×1 白图。
        gpu.set_cover(None);
        let frame = gpu.render(&scene).expect("None 复位帧渲染失败");
        assert!(
            is_rgb(&frame, white),
            "set_cover(None) 应回白图: {:?}",
            px(&frame, 3, 3)
        );

        // key == 0：重置后 cover_key 也是 0，但必须仍然上传（不是去重命中）。
        gpu.set_cover(Some((&red_px, 1, 1, 0)));
        let frame = gpu.render(&scene).expect("key=0 帧渲染失败");
        assert!(is_rgb(&frame, red), "Some(key=0) 必须总是上传: {:?}", px(&frame, 3, 3));

        // key == 0 上传后再 None：cover_key 仍是 0，但也必须复位白图。
        gpu.set_cover(None);
        let frame = gpu.render(&scene).expect("key=0 后 None 帧渲染失败");
        assert!(
            is_rgb(&frame, white),
            "key=0 上传后 set_cover(None) 也必须复位: {:?}",
            px(&frame, 3, 3)
        );

        // 非法输入静默忽略：不改状态（仍是白图）。
        gpu.set_cover(Some((&[1, 2, 3], 1, 1, 9)));
        gpu.set_cover(Some((&[1, 2, 3, 4], 0, 1, 9)));
        let frame = gpu.render(&scene).expect("非法输入后帧渲染失败");
        assert!(is_rgb(&frame, white), "非法输入不应改状态: {:?}", px(&frame, 3, 3));
    }

    /// 异步路径端到端冒烟：`submit_frame` → `take_previous_frame_into` 产出完整
    /// `FrameStats`（提交耗时 / 回读耗时 / 拷贝耗时各自独立、总和无溢出）。
    #[test]
    fn async_submit_and_take_reports_separate_cpu_and_readback_times() {
        let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");
        let mut scene = Scene::new(8, 8);
        scene.push_rect(0, 0, 8, 8, Rgba8::WHITE);
        gpu.submit_frame(&scene).expect("submit_frame 失败");
        assert!(gpu.has_pending_frame());
        let mut out = Frame::new(8, 8);
        let stats = gpu
            .take_previous_frame_into(&mut out)
            .expect("应有待取帧")
            .expect("take_previous_frame_into 失败");
        assert!(out.pixels.iter().all(|&b| b == 255), "8×8 白帧应全白");
        assert_eq!(
            stats.total_us(),
            stats.cpu_submit_us + stats.readback_us + stats.copy_us
        );
        // 只做上界保护：任何一段都不该长到秒级。
        assert!(
            stats.cpu_submit_us < 5_000_000,
            "cpu_submit_us 异常: {}",
            stats.cpu_submit_us
        );
        assert!(stats.readback_us < 5_000_000, "readback_us 异常: {}", stats.readback_us);
    }

    /// **真机缺陷的回归**（用户 2026-12-19「歌词随机显示别的歌的几个字」）：
    /// 文字 `prepare` 失败后，**不得**把上一帧留在 glyphon 顶点缓冲里的字形再画一遍。
    ///
    /// # 背景
    ///
    /// glyphon 的 `prepare` 在开头 `glyph_vertices.clear()`，中途出错（图集满）就提前
    /// return，不走后面的 `queue.write_buffer`；而 `render` 仍按新的（半截）
    /// `glyph_vertices.len()` 去画旧顶点缓冲的内容 ⇒ 屏幕上出现旧帧字形。
    /// 根因是 `TextLayer` 从没调用过 `atlas.trim()`（见 `text_atlas_trim.rs`），
    /// 图集填满后每帧都 `AtlasFull`，旧字形就一直钉在屏幕上。
    ///
    /// 这里用 `TextLayer::fail_next_prepare` 注入一次「`prepare` 失败」：
    /// 顶点缓冲与 `glyph_vertices.len()` 都还是上一帧的完整一份（原缺陷最坏情形）。
    /// 若 `TextLayer::render` 没有 `prepared_ok` 闸门，第二帧会把「旧字」原样画出来。
    #[test]
    fn failed_text_prepare_does_not_draw_previous_frames_glyphs() {
        fn ink(frame: &Frame) -> usize {
            (0..frame.height)
                .flat_map(|y| (0..frame.width).map(move |x| (x, y)))
                .filter(|&(x, y)| frame.pixels[(y * frame.stride + x * 4 + 3) as usize] > 40)
                .count()
        }
        fn text_scene(text: &str) -> Scene {
            let mut scene = Scene::new(200, 60);
            scene.push_text(TextItem::new(
                text.to_string(),
                20.0,
                20.0,
                Rgba8::rgba(255, 255, 255, 255),
                meowody_core::Rect::from_xywh(10, 10, 180, 40),
            ));
            scene
        }

        let mut gpu = GpuContext::new().expect("需要可用的 GPU 设备（AC-NF2.4）");

        // 第一帧：正常画「旧字」，glyphon 的顶点缓冲 / glyph_vertices 里都是它。
        let old = gpu.render(&text_scene("旧字")).expect("第一帧渲染失败");
        let old_ink = ink(&old);
        assert!(old_ink > 50, "前提：第一帧必须画出旧字（墨迹像素 {old_ink}）");

        // 注入一次 prepare 失败（顶点状态仍是上一帧的完整一份）。
        gpu.text_upright
            .as_mut()
            .expect("GpuContext::new 应建好直立文字层")
            .fail_next_prepare = true;
        let failed = gpu
            .render(&text_scene("新字"))
            .expect("准备失败不应让整帧 Err（只记日志）");
        assert_eq!(
            ink(&failed),
            0,
            "prepare 失败后不得拿上一帧的字形顶替（墨迹像素 {}）",
            ink(&failed)
        );

        // 下一帧恢复正常：新字必须画出来，且不是上一帧那份旧字。
        let fresh = gpu.render(&text_scene("新字")).expect("恢复后的渲染失败");
        let fresh_ink = ink(&fresh);
        assert!(fresh_ink > 50, "恢复后应画出新字（墨迹像素 {fresh_ink}）");
        assert_ne!(
            old.pixels, fresh.pixels,
            "恢复后应画「新字」，而不是把「旧字」的像素原样复用"
        );
    }
}
