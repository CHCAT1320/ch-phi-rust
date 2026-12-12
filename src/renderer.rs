use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use bytemuck::{Pod, Zeroable};
use winit::window::Window;

use crate::fps::Fps;
use crate::line::{self, Line, Vertex, SHADER, VERTICES_PER_LINE};

const INITIAL_VERTEX_CAPACITY: usize = VERTICES_PER_LINE as usize;
const INITIAL_BLOCK_CAPACITY: usize = 6;
/// 音符顶点初始容量（每音符 2 个三角形 = 6 顶点）。
const INITIAL_NOTE_CAPACITY: usize = 6;

/// 播放模式的批大小：一次提交内最多容纳这么多帧。
pub const PLAY_BATCH: usize = 4;

/// 播放模式的环形帧槽数量（2 批在飞：当前批 + 上一批）。
pub const PLAY_SLOTS: usize = PLAY_BATCH * 2;

/// block uniform 每槽的字节跨度（≥ 结构体大小，且满足 256 字节对齐）。
const BLOCK_UNIFORM_STRIDE: u64 = 512;

/// 文本/UI 图集尺寸（RGBA8，字体字形与 UI 图片共用）。
const TEXT_ATLAS_SIZE: u32 = 1024;

const BLOCK_MASK_KEY: &str = "block/Block.png";
const BLOCK_DISPLACE_KEY: &str = "block/BlockNoise1.png";
const BLOCK_SPARK_KEY: &str = "block/PointNoise.png";

/// 块遮罩 RT 相对屏幕的降采样（文档为 8，但边界台阶过粗 → 提高精度）。
const MASK_DOWNSCALE: u32 = 2;
/// 边缘/辉光 RT 相对屏幕的降采样（文档为 4，同步提高）。
const EFFECT_DOWNSCALE: u32 = 2;
/// `RenderTextureFormat` 16 = `R8`：单通道 8bit UNorm。
/// 用于 `normalBlockRT` / `subtractBlockRT` / `composedEnabledBlockRT` / `touchBlockRT`。
/// （`sceneColorRT` 例外，见下。）
const MASK_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
/// `RenderTextureFormat` 25 = `RG16`（= `R8G8`）：双通道 8bit UNorm。
/// 用于 `disabled*BlockRT` / `composedDisabledBlockRT` / `effectRT` / `pingA`/`pingB`。
///
/// 与 Unity 一致：1/2 通道 8bit UNorm 会把 >1 的中间值钳到 1、丢弃 alpha，
/// 因此 `SubtractBlockBlender` 的 `v∈[0,2]`、覆盖度 `ds.y` 等都会在写入时归一到 `[0,1]`。
///
/// 注意：`sceneColorRT` 虽在反汇编里也是 fmt16，但 ActiveBlock 的 `_SceneColor` 需要
/// **RGB** 才能让块体呈现被覆盖内容/UI 的颜色（HSV 偏移），单通道会退化成 `(r,0,0)`，
/// 因此这里 `rt_scene` 仍用 `config.format`（全彩）。
const MASK2_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg8Unorm;
/// MSAA 采样数：块遮罩光栅化 与 场景（背景/线/Disabled）都用 4×，随后 resolve。
const MSAA_SAMPLES: u32 = 4;

/// 导出回读槽位数：主线程最多可领先写盘线程这么多帧（互不覆盖）。
pub const EXPORT_SLOTS: usize = 3;

pub const PHASE_NORMAL: f32 = 0.0;
pub const PHASE_SUBTRACT: f32 = 1.0;
pub const PHASE_DISABLED_NORMAL: f32 = 2.0;
pub const PHASE_DISABLED_SUBTRACT: f32 = 3.0;
pub const PHASE_READY_NORMAL: f32 = 4.0;
pub const PHASE_READY_SUBTRACT: f32 = 5.0;

/// `glowRadius = 6`、`glowWeightFalloff = 2.65` 时的环权重。
const GLOW_RADIUS: i32 = 6;
const GLOW_FALLOFF: f32 = 2.65;
const GLOW_THRESHOLD: f32 = 0.01;

#[derive(Clone, Copy, Debug, Default)]
pub enum Fit {
    #[default]
    Stretch,
    Contain,
}

/// 2D 仿射矩阵（canvas 的 6 参数形式）：
/// `x' = a·x + c·y + e`，`y' = b·x + d·y + f`。
///
/// 作为 [`Renderer`] 的当前变换（CTM），语义与 HTML Canvas 2D 的
/// `ctx.translate` / `rotate` / `scale` 一致：变换按调用顺序**后乘**，
/// 且作用于之后所有 `draw_line` / `draw_block` 的用户坐标。
#[derive(Clone, Copy)]
struct Affine2 {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Affine2 {
    /// 恒等变换。
    const IDENTITY: Self = Self { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: 0.0 };

    /// `self * other`：先应用 `other`，再应用 `self`（canvas 后乘语义）。
    fn mul(self, o: Self) -> Self {
        Self {
            a: self.a * o.a + self.c * o.b,
            b: self.b * o.a + self.d * o.b,
            c: self.a * o.c + self.c * o.d,
            d: self.b * o.c + self.d * o.d,
            e: self.a * o.e + self.c * o.f + self.e,
            f: self.b * o.e + self.d * o.f + self.f,
        }
    }

    fn translate(x: f32, y: f32) -> Self {
        Self { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: x, f: y }
    }

    /// 旋转，角度单位为度，逆时针为正（与 `draw_line` 的角度一致）。
    fn rotate(deg: f32) -> Self {
        let (sin, cos) = deg.to_radians().sin_cos();
        Self { a: cos, b: sin, c: -sin, d: cos, e: 0.0, f: 0.0 }
    }

    fn scale(sx: f32, sy: f32) -> Self {
        Self { a: sx, b: 0.0, c: 0.0, d: sy, e: 0.0, f: 0.0 }
    }

    /// 变换一个点（含平移分量）。
    fn apply(self, p: [f32; 2]) -> [f32; 2] {
        [self.a * p[0] + self.c * p[1] + self.e, self.b * p[0] + self.d * p[1] + self.f]
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BlockVertex {
    position: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
    phase: f32,
}

impl BlockVertex {
    const ATTRIBS: [wgpu::VertexAttribute; 4] = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4, 3 => Float32];
    fn layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<Self>() as wgpu::BufferAddress, step_mode: wgpu::VertexStepMode::Vertex, attributes: &Self::ATTRIBS }
    }
}

/// 一条待绘制线段 + 绘制时所处的坐标系变换（canvas 语义：变换在 `draw_line` 时捕获）。
#[derive(Clone, Copy)]
struct LineDraw {
    line: Line,
    transform: Affine2,
}

/// 音符顶点：NDC 位置 + UV + 颜色。
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct NoteVertex {
    position: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
}

impl NoteVertex {
    const ATTRIBS: [wgpu::VertexAttribute; 3] = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32x4];
    fn layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout { array_stride: std::mem::size_of::<Self>() as wgpu::BufferAddress, step_mode: wgpu::VertexStepMode::Vertex, attributes: &Self::ATTRIBS }
    }
}

/// 音符贴图种类（含高亮 HL 版本）。索引与 [`NOTE_TEXTURE_PATHS`] 一一对应。
/// 简约画面版改用线条绘制音符，此贴图枚举保留给完整画面模式。
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub enum NoteTexture {
    /// Tap（普通）。
    Tap,
    /// Tap（高亮）。
    TapHl,
    /// Drag（普通）。
    Drag,
    /// Drag（高亮）。
    DragHl,
    /// Flick（普通）。
    Flick,
    /// Flick（高亮）。
    FlickHl,
    /// Hold 主体（普通）。
    HoldBody,
    /// Hold 主体（高亮）。
    HoldBodyHl,
    /// Hold 头（普通）。
    HoldHead,
    /// Hold 头（高亮）。
    HoldHeadHl,
    /// Hold 尾。
    HoldEnd,
}

impl NoteTexture {
    #[allow(dead_code)]
    fn index(self) -> usize {
        match self {
            NoteTexture::Tap => 0,
            NoteTexture::TapHl => 1,
            NoteTexture::Drag => 2,
            NoteTexture::DragHl => 3,
            NoteTexture::Flick => 4,
            NoteTexture::FlickHl => 5,
            NoteTexture::HoldBody => 6,
            NoteTexture::HoldBodyHl => 7,
            NoteTexture::HoldHead => 8,
            NoteTexture::HoldHeadHl => 9,
            NoteTexture::HoldEnd => 10,
        }
    }
}

/// 音符贴图数量（索引与 [`NoteTexture`] 对应）。
const NOTE_TEXTURE_COUNT: usize = 11;

/// 打击特效图集：`hit/hit.png`，一行 6 帧、共 5 行（= 30 帧），每格等分。
const HIT_ATLAS_KEY: &str = "hit/hit.png";
const HIT_ATLAS_COLS: usize = 6;
const HIT_ATLAS_ROWS: usize = 5;
const HIT_FRAME_COUNT: usize = HIT_ATLAS_COLS * HIT_ATLAS_ROWS;

/// 音符贴图文件（`HL` 为高亮版本）；键为相对 `assets/` 的路径。
const NOTE_TEXTURE_PATHS: [&str; NOTE_TEXTURE_COUNT] = [
    "notes/Tap2.png",
    "notes/Tap2HL.png",
    "notes/Drag2.png",
    "notes/DragHL.png",
    "notes/Flick2.png",
    "notes/Flick2HL.png",
    "notes/Hold.png",
    "notes/HoldHL.png",
    "notes/HoldHead.png",
    "notes/HoldHeadHL.png",
    "notes/HoldEnd.png",
];

/// 一个待绘制音符：`center` 为其所在判定线**局部坐标系**中的中心，`angle` 为局部角度（弧度），
/// 宽高为设计像素；`texture` 为 [`NoteTexture`] 索引。
#[derive(Clone, Copy)]
struct NoteSprite {
    center: [f32; 2],
    width: f32,
    height: f32,
    angle: f32,
    texture: usize,
    color: [f32; 4],
    /// 横向 UV 范围（裁剪贴图左右透明留白）。
    uv_x: [f32; 2],
    /// 纵向 UV 范围（默认 `[0,1]`；打击特效图集按帧裁剪）。
    uv_y: [f32; 2],
    transform: Affine2,
    /// 绘制层：`0` = Hold（位于所有note最下面）、`1` = 普通note、`2` = 打击特效。
    layer: u8,
}

/// 音符贴图着色器：直接采样贴图并乘以顶点色（顶点色含全局透明度）。
const NOTE_SHADER: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
}

@vertex
fn vs_main(
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
) -> VsOut {
    var o: VsOut;
    o.pos = vec4<f32>(position, 0.0, 1.0);
    o.uv = uv;
    o.color = color;
    return o;
}

@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(tex, samp, in.uv) * in.color;
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BlockUniform {
    fill: [f32; 4],        // _FillColor.rgb, _FillOpacity
    edge: [f32; 4],        // _EdgeColor.rgb, _EdgeOpacity
    glow: [f32; 4],        // _GlowColor.rgb, _GlowIntensity
    params: [f32; 4],      // time, _FillStrength, _DisplaceBlendIntensity, _BackgroundPixelScale
    displace: [f32; 4],    // _DisplaceSpeed, _DisplaceStrength, dir.xy
    texel: [f32; 4],       // 1/ew,1/eh,ew,eh
    dis_fill: [f32; 4],    // disabled _FillColor.rgb, _FillOpacity
    spark: [f32; 4],       // _SparkTint.rgb, _SparkMapOpacity
    spark2: [f32; 4],      // _SparkDisplaceIntensity, _SparkHueShiftAmount
    st_spark: [f32; 4],    // _SparkMap_ST
    displace_compose: [f32; 4],
    st_compose: [f32; 4],
    st_active: [f32; 4],
    screen: [f32; 4],
    blend: [f32; 4],       // _ClampThresholdLow, _ClampThresholdHigh, 0, 0
    dis_spark: [f32; 4],   // disabled _SparkTint.rgb, _SparkMapOpacity
    dis_params: [f32; 4],  // disabled _DisplaceSpeed, _SparkDisplaceIntensity, 0, 0
    st_disabled: [f32; 4], // disabled _DisplaceMap_ST.xy, 0, 0
}

/// 所有块着色器共用的 uniform 结构声明。
const U_STRUCT: &str = r#"
struct Uniforms {
    fill: vec4<f32>, edge: vec4<f32>, glow: vec4<f32>, params: vec4<f32>,
    displace: vec4<f32>, texel: vec4<f32>, dis_fill: vec4<f32>, spark: vec4<f32>,
    spark2: vec4<f32>, st_spark: vec4<f32>, displace_compose: vec4<f32>,
    st_compose: vec4<f32>, st_active: vec4<f32>, screen: vec4<f32>,
    blend: vec4<f32>, dis_spark: vec4<f32>, dis_params: vec4<f32>, st_disabled: vec4<f32>,
};
@group(0) @binding(0) var<uniform> u: Uniforms;
"#;

const FULLSCREEN_VS: &str = r#"
struct VsOut { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VsOut {
    var pts = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    let xy = pts[index];
    var o: VsOut;
    o.pos = vec4<f32>(xy, 0.0, 1.0);
    o.uv = vec2<f32>((xy.x + 1.0) * 0.5, 1.0 - (xy.y + 1.0) * 0.5);
    return o;
}
"#;

/// 纯拷贝 / 下采样（对应 Unity `Graphics.Blit(CameraTarget, sceneColorRT)`）。
const COPY_SHADER: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
struct VsOut { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VsOut {
    var pts = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
    let xy = pts[index];
    var o: VsOut;
    o.pos = vec4<f32>(xy, 0.0, 1.0);
    o.uv = vec2<f32>((xy.x + 1.0) * 0.5, 1.0 - (xy.y + 1.0) * 0.5);
    return o;
}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, samp, in.uv);
}
"#;

fn sprite_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var mask_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
struct VsOut {{ @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32>, @location(1) color: vec4<f32> }};
@vertex
fn vs_main(@location(0) position: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>, @location(3) phase: f32) -> VsOut {{
    var o: VsOut; o.pos = vec4<f32>(position, 0.0, 1.0); o.uv = uv; o.color = color; return o;
}}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let cov = textureSample(mask_tex, samp, in.uv).r;
    return vec4<f32>(cov * in.color.rgb, in.color.a);
}}"
    )
}

fn sprite_mrt_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var mask_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
struct VsOut {{ @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32>, @location(1) color: vec4<f32> }};
@vertex
fn vs_main(@location(0) position: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>, @location(3) phase: f32) -> VsOut {{
    var o: VsOut; o.pos = vec4<f32>(position, 0.0, 1.0); o.uv = uv; o.color = color; return o;
}}
struct FragOut {{ @location(0) a: vec4<f32>, @location(1) b: vec4<f32> }};
@fragment
fn fs_main(in: VsOut) -> FragOut {{
    let cov = textureSample(mask_tex, samp, in.uv).r;
    var o: FragOut;
    o.a = vec4<f32>(cov * in.color.rgb, in.color.a);
    o.b = vec4<f32>(0.0);
    return o;
}}"
    )
}

fn compose1_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var normal_tex: texture_2d<f32>;
@group(0) @binding(2) var subtract_tex: texture_2d<f32>;
@group(0) @binding(3) var disp_tex: texture_2d<f32>;
@group(0) @binding(4) var samp: sampler;
@group(0) @binding(5) var disp_samp: sampler;
{FULLSCREEN_VS}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let dir = normalize(u.displace_compose.zw);
    let t = u.params.x * u.displace_compose.x * 0.05;
    let rot = vec2<f32>(-dir.y * t, dir.x * t);
    let st = in.uv * u.st_compose.xy;
    let d1 = textureSample(disp_tex, disp_samp, dir * t + st).r - 0.5;
    let d2 = textureSample(disp_tex, disp_samp, rot + st).r - 0.5;
    let disp = dir * d1 + vec2<f32>(-dir.y, dir.x) * d2;
    let uv = in.uv + disp * u.displace_compose.y;
    let n = textureSample(normal_tex, samp, uv).x;
    let s = textureSample(subtract_tex, samp, uv).x;
    return vec4<f32>(abs(s - n), 0.0, 0.0, 1.0);
}}"
    )
}

fn compose2_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var dn_tex: texture_2d<f32>;
@group(0) @binding(2) var ds_tex: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
{FULLSCREEN_VS}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let dn = textureSample(dn_tex, samp, in.uv).x;
    let ds = textureSample(ds_tex, samp, in.uv).xy;
    let t = ds.x * ds.y - dn;
    // 目标为 RG16（R8G8）：只写 `.x`/`.y`，alpha 被丢弃（与原版一致）。
    return vec4<f32>(abs(t), ds.y, 0.0, 1.0);
}}"
    )
}

fn edge_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var main_tex: texture_2d<f32>;
@group(0) @binding(2) var compose_tex: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
{FULLSCREEN_VS}
fn max9(uv: vec2<f32>) -> f32 {{
    let t = u.texel.xy;
    var m = textureSample(main_tex, samp, uv).x;
    m = max(m, textureSample(main_tex, samp, uv + vec2<f32>( t.x, 0.0)).x);
    m = max(m, textureSample(main_tex, samp, uv + vec2<f32>(-t.x, 0.0)).x);
    m = max(m, textureSample(main_tex, samp, uv + vec2<f32>(0.0,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, uv + vec2<f32>(0.0, -t.y)).x);
    m = max(m, textureSample(main_tex, samp, uv + vec2<f32>( t.x,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, uv + vec2<f32>( t.x, -t.y)).x);
    m = max(m, textureSample(main_tex, samp, uv + vec2<f32>(-t.x,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, uv + vec2<f32>(-t.x, -t.y)).x);
    return m;
}}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let m = max9(in.uv) - textureSample(compose_tex, samp, in.uv).x;
    let e = clamp(m, 0.0, 1.0);
    return vec4<f32>(e, 0.0, 0.0, 0.0);
}}"
    )
}

fn edge_glow0_shader() -> String {
    format!(
        "{U_STRUCT}
struct GlowConfig {{ data: vec4<f32> }};
@group(0) @binding(1) var<uniform> config: GlowConfig;
@group(0) @binding(2) var main_tex: texture_2d<f32>;
@group(0) @binding(3) var compose_tex: texture_2d<f32>;
@group(0) @binding(4) var samp: sampler;
{FULLSCREEN_VS}
struct FragOut {{ @location(0) edge: vec4<f32>, @location(1) glow: vec4<f32> }};
@fragment
fn fs_main(in: VsOut) -> FragOut {{
    // edge 与 glow 第一轮共用同一张 composedEnabled 与同一组 9 邻域采样。
    let t = u.texel.xy;
    let c = textureSample(main_tex, samp, in.uv);
    var m = c.x;
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>( t.x, 0.0)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(-t.x, 0.0)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(0.0,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(0.0, -t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>( t.x,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>( t.x, -t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(-t.x,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(-t.x, -t.y)).x);
    let raw = m - c.x;
    let e = clamp(raw, 0.0, 1.0);
    let ring = clamp(m - textureSample(compose_tex, samp, in.uv).x, 0.0, 1.0) * (1.0 - c.x);
    let y = clamp(config.data.x * ring, 0.0, 1.0);
    var o: FragOut;
    o.edge = vec4<f32>(e, 0.0, 0.0, 0.0);
    o.glow = vec4<f32>(m, y, 0.0, 0.0);
    return o;
}}"
    )
}

fn glow_shader() -> String {
    format!(
        "{U_STRUCT}
struct GlowConfig {{ data: vec4<f32> }};
@group(0) @binding(1) var<uniform> config: GlowConfig;
@group(0) @binding(2) var main_tex: texture_2d<f32>;
@group(0) @binding(3) var compose_tex: texture_2d<f32>;
@group(0) @binding(4) var samp: sampler;
{FULLSCREEN_VS}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let t = u.texel.xy;
    let c = textureSample(main_tex, samp, in.uv);
    var m = c.x;
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>( t.x, 0.0)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(-t.x, 0.0)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(0.0,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(0.0, -t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>( t.x,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>( t.x, -t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(-t.x,  t.y)).x);
    m = max(m, textureSample(main_tex, samp, in.uv + vec2<f32>(-t.x, -t.y)).x);
    // Unlit/GlowMask：ring = max×(1−_ComposeRT)；末轮只写 .y
    var ring = clamp(m - c.x, 0.0, 1.0);
    ring = (1.0 - textureSample(compose_tex, samp, in.uv).x) * ring;
    let first = config.data.y > 0.5;
    var y = select(config.data.x * ring + c.y, config.data.x * ring, first);
    y = clamp(y, 0.0, 1.0);
    return vec4<f32>(m, y, 0.0, 0.0);
}}"
    )
}

fn glow_final_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var main_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
{FULLSCREEN_VS}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    // 只写 .y（ColorWrites::GREEN），保留 effectRT 的 .x（边缘）
    let glow = textureSample(main_tex, samp, in.uv).y;
    return vec4<f32>(0.0, glow, 0.0, 0.0);
}}"
    )
}

fn disabled_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var compose_tex: texture_2d<f32>;
@group(0) @binding(2) var disp_tex: texture_2d<f32>;
@group(0) @binding(3) var spark_tex: texture_2d<f32>;
@group(0) @binding(4) var samp: sampler;
@group(0) @binding(5) var disp_samp: sampler;
@group(0) @binding(6) var spark_samp: sampler;
{FULLSCREEN_VS}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    // Unlit/DisabledBlock：填充 + 火花（无像素化；ST 与 active 不同）
    let comp = textureSample(compose_tex, samp, in.uv).x;
    if (comp - 1e-4 < 0.0) {{ discard; }}
    let dir = normalize(u.displace.zw);
    let t = u.params.x * u.dis_params.x * 0.05;
    let st = in.uv * u.st_disabled.xy;
    let a1 = textureSample(disp_tex, disp_samp, dir * t + st).x;
    let a2 = textureSample(disp_tex, disp_samp, vec2<f32>(-dir.y * t, dir.x * t) + st).x;
    let avg = (a1 + a2) * 0.5;
    let disp = dir * (a1 - 0.5) + vec2<f32>(-dir.y, dir.x) * (a2 - 0.5);
    let spark = textureSample(spark_tex, spark_samp, disp * u.dis_params.y + in.uv * u.st_spark.xy).x;
    let col = spark * u.dis_spark.rgb * avg * u.dis_spark.w;
    // 原版 DisabledBlock 写入 RG16（R8G8）遮罩，`SV_Target0.w = vs_COLOR0.w` 会被丢弃；
    // 这里直接合成到 `scene_full`。
    // 简约画面版：背景为白色，改用普通 alpha 混合输出半透明红色块；
    // 若继续使用加法混合，会与白底相加后整体饱和成白色而完全看不见。
    let alpha = clamp(comp * u.dis_fill.w, 0.0, 1.0);
    return vec4<f32>(u.dis_fill.rgb + col, alpha);
}}"
    )
}

/// `Unlit/ReadyBlock`：独立的预备态呼吸 pass。
///
/// 读纯预备遮罩（`ready_n.x` / `ready_s.y`）与 `_ComposeRT`（= `rt_composed_disabled`），
/// 完全在块外时 `discard`，否则输出 `vec4(a·pulse·_ShineColor·_ShineBrightness, a)`，
/// 其中 `a = _ComposeRT.x · |ready_s.y − ready_n.x|`（对应原版 ReadyBlock 的呼吸脉冲）。
fn ready_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var ready_n_tex: texture_2d<f32>;
@group(0) @binding(2) var ready_s_tex: texture_2d<f32>;
@group(0) @binding(3) var compose_tex: texture_2d<f32>;
@group(0) @binding(4) var samp: sampler;
{FULLSCREEN_VS}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let dn = textureSample(ready_n_tex, samp, in.uv).x;
    let ds = textureSample(ready_s_tex, samp, in.uv).y;
    let c = textureSample(compose_tex, samp, in.uv).x;
    let m = ds - dn;
    let a = c * abs(m);
    if (a - 1e-4 < 0.0) {{ discard; }}
    let pulse = sin(u.params.x * u.spark2.z) * 0.5 + 1.0;   // sin(_Time.y·_ShineSpeed)·0.5+1
    let tint = vec3<f32>(1.0) * u.spark2.w;                 // _ShineColor(白)·_ShineBrightness
    return vec4<f32>(vec3<f32>(a) * pulse * tint, a);
}}"
    )
}

/// `SubtractBlockPostProcessor` 的等价物：把生效减块从场景色中扣除（挖洞）。
///
/// 原版 3 个后处理器挂在相机上，在 `targetPass 0/1` 处用 `subtractBlockMaterial`
/// 对场景色与减块遮罩做扣除。此处等价为在 `scene_full → sceneColorRT` 拷贝时，
/// 用 `rt_subtract`（生效减块归属 `v`）衰减场景色，供 active 的 `_SceneColor` 使用。
fn scene_shader() -> String {
    format!(
        "@group(0) @binding(0) var scene_tex: texture_2d<f32>;
@group(0) @binding(1) var subtract_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
{FULLSCREEN_VS}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let c = textureSample(scene_tex, samp, in.uv);
    let s = clamp(textureSample(subtract_tex, samp, in.uv).x, 0.0, 1.0);
    return vec4<f32>(c.rgb * (1.0 - s), c.a);
}}"
    )
}

/// `Unlit/SubtractBlockBlender` 作为**减块 sprite 材质**（逐 quad 光栅化；`_MainTex` = `Block.png`）。
/// 输出 `(归属 v, 覆盖度 cov*v*10)`；块外不写，避免全屏背景被 `v=1` 污染。
fn subtract_blender_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var mask_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
struct VsOut {{ @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> }};
@vertex
fn vs_main(@location(0) position: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>, @location(3) phase: f32) -> VsOut {{
    var o: VsOut; o.pos = vec4<f32>(position, 0.0, 1.0); o.uv = uv; return o;
}}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    // Unlit/SubtractBlockBlender：双阈值阶跃 × smoothstep
    let t = textureSample(mask_tex, samp, in.uv).xy;
    let lo = select(0.0, 1.0, t.x >= u.blend.x);
    let hi = select(0.0, -1.0, t.x >= u.blend.y);
    let st = lo + hi;
    let k = clamp((t.y - 0.2) * -10.0, 0.0, 1.0);
    let v = (k * -2.0 + 3.0) * (k * k) + st;
    // 目标为 R8 或 RG16（R8G8）：`.x`=归属、`.y`=覆盖度，alpha 被丢弃。
    return vec4<f32>(v, t.y * v * 10.0, 0.0, 1.0);
}}"
    )
}

fn subtract_mrt_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var mask_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
struct VsOut {{ @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> }};
@vertex
fn vs_main(@location(0) position: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>, @location(3) phase: f32) -> VsOut {{
    var o: VsOut; o.pos = vec4<f32>(position, 0.0, 1.0); o.uv = uv; return o;
}}
struct FragOut {{ @location(0) a: vec4<f32>, @location(1) b: vec4<f32> }};
@fragment
fn fs_main(in: VsOut) -> FragOut {{
    let t = textureSample(mask_tex, samp, in.uv).xy;
    let lo = select(0.0, 1.0, t.x >= u.blend.x);
    let hi = select(0.0, -1.0, t.x >= u.blend.y);
    let st = lo + hi;
    let k = clamp((t.y - 0.2) * -10.0, 0.0, 1.0);
    let v = (k * -2.0 + 3.0) * (k * k) + st;
    var o: FragOut;
    o.a = vec4<f32>(0.0);
    o.b = vec4<f32>(v, t.y * v * 10.0, 0.0, 1.0);
    return o;
}}"
    )
}

fn active_shader() -> String {
    format!(
        "{U_STRUCT}
@group(0) @binding(1) var compose_tex: texture_2d<f32>;
@group(0) @binding(2) var effect_tex: texture_2d<f32>;
@group(0) @binding(3) var ready_tex: texture_2d<f32>;
@group(0) @binding(4) var disp_tex: texture_2d<f32>;
@group(0) @binding(5) var spark_tex: texture_2d<f32>;
@group(0) @binding(6) var samp: sampler;
@group(0) @binding(7) var disp_samp: sampler;
@group(0) @binding(8) var spark_samp: sampler;
@group(0) @binding(9) var scene_tex: texture_2d<f32>;
@group(0) @binding(10) var effect_samp: sampler;
@group(0) @binding(11) var scene_samp: sampler;
{FULLSCREEN_VS}
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    // 入口水平 discard
    let t6 = u.screen.y * 0.8888889 / u.screen.x;
    if (-abs(in.uv.x - 0.5) + t6 < 0.0) {{ discard; }}

    let comp = textureSample(compose_tex, samp, in.uv).x;
    let ep = (floor(in.uv * u.texel.zw) + 0.5) * u.texel.xy;
    let edge = textureSample(effect_tex, effect_samp, ep).x;
    let glow = textureSample(effect_tex, effect_samp, in.uv).y;
    // 预备态呼吸由独立的 `Unlit/ReadyBlock` pass 预计算（rt_ready_out，RG16）。
    // `_ShineColor` 为白色，故 `.x`/`.y` 即三通道同值的呼吸亮度（`.b` 不存在，写 0）。
    let ready = textureSample(ready_tex, samp, in.uv);
    let rd = ready.x;
    let sum_enabled = edge + comp;
    let total50 = glow + sum_enabled;
    let total = rd + total50;
    if (total - 1e-4 < 0.0) {{ discard; }}

    var rgb = vec3<f32>(0.0);
    var alpha = 0.0;
    if (1e-4 < total50) {{
        let edge_term = edge * u.edge.w;
        let glow_adj = sum_enabled * (-glow) + glow;
        let glow_term = glow_adj * u.glow.w;
        let dir = normalize(u.displace.zw);
        let t = u.params.x * u.displace.x * 0.05;
        let pix = max(u.params.w, 1.0);
        let pixv = vec2<f32>(pix, pix);
        let s1 = (floor(((dir * t + in.uv * u.st_active.xy) * u.screen.xy) / pixv) * pixv + pixv * 0.5) / u.screen.xy;
        let rot = vec2<f32>(-dir.y * t, dir.x * t);
        let s2 = (floor(((rot + in.uv * u.st_active.xy) * u.screen.xy) / pixv) * pixv + pixv * 0.5) / u.screen.xy;
        let a1 = textureSample(disp_tex, disp_samp, s1).x;
        let a2 = textureSample(disp_tex, disp_samp, s2).x;
        let avg = (a1 + a2) * 0.5;
        let d1 = a1 - 0.5;
        let d2 = a2 - 0.5;
        let disp = dir * d1 + vec2<f32>(-dir.y, dir.x) * d2;
        let spark = textureSample(spark_tex, spark_samp, disp * u.spark2.x + in.uv * u.st_spark.xy).x * u.spark.rgb;
        let spark_term = avg * spark * u.spark.w;
        // _SceneColor = sceneColorRT（C# `activeBlockMaterial._SceneColor`）。原版在
        // 像素化基 UV + disp*_DisplaceStrength 处采样（u_xlat16.xy）。
        let base = (floor((in.uv * u.screen.xy) / pixv) * pixv + pixv * 0.5) / u.screen.xy + disp * u.displace.y;
        let scene = textureSample(scene_tex, scene_samp, base).rgb;
        let k = vec4<f32>(0.0, -1.0 / 3.0, 2.0 / 3.0, -1.0);
        let p = select(vec4<f32>(scene.b, scene.g, k.w, k.z), vec4<f32>(scene.g, scene.b, k.x, k.y), scene.g >= scene.b);
        let q = select(vec4<f32>(p.x, p.y, p.w, scene.r), vec4<f32>(scene.r, p.y, p.z, p.x), scene.r >= p.x);
        let d = q.x - min(q.w, q.y);
        let e = 1.0e-10;
        let h = abs(q.z + (q.w - q.y) / (6.0 * d + e));
        let s = d / (q.x + e);
        let v = q.x;
        let hh = spark_term.x * u.spark2.y + h;
        let ss = spark_term.y * u.spark2.y + s;
        let vv = spark_term.z * u.spark2.y + v;
        var rgbh = abs((fract(vec3<f32>(hh, hh, hh) + vec3<f32>(1.0, 2.0 / 3.0, 1.0 / 3.0))) * 6.0 - 3.0) - 1.0;
        rgbh = clamp(rgbh, vec3<f32>(0.0), vec3<f32>(1.0));
        let hsv_rgb = (mix(vec3<f32>(1.0), rgbh, ss)) * vv;
        let lo = hsv_rgb * spark_term * 2.0;
        let hi = 1.0 - (1.0 - hsv_rgb) * 2.0 * (1.0 - spark_term);
        let shifted = clamp(select(lo, hi, hsv_rgb >= vec3<f32>(0.5)), vec3<f32>(0.0), vec3<f32>(1.0));
        let fill_base = u.fill.rgb - avg * u.params.z;
        // 简约画面版：背景为白色，若继续用场景色相（HSV）决定块体颜色，白色场景会把
        // 块体混成白色（只剩红色描边）。这里直接用块自身的填充色，保证块体清晰可见。
        let fill_mix = fill_base;
        rgb = fill_mix * comp + u.edge.rgb * edge_term + u.glow.rgb * glow_term;
        alpha = glow_term + comp * u.fill.w + edge_term;
    }}

    // 预备态呼吸由 ReadyBlock pass 写入 rt_ready_out 的 `.x`（含 pulse × _ShineBrightness）；
    // `_ShineColor` 为白，三通道同值。原版只在 rgb 上叠加、不加 alpha。
    return vec4<f32>(rgb + vec3<f32>(ready.x), alpha);
}}"
    )
}

// ---- 主结构 ----

/// 打包进文本图集的一张 UI 图片。
#[derive(Clone, Copy)]
struct UiImage {
    uv: [f32; 4],
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,

    pipeline: wgpu::RenderPipeline,
    vertex_buffer: wgpu::Buffer,
    vertex_capacity: usize,

    sprite_pipeline: wgpu::RenderPipeline,
    /// 普通/减块遮罩合并（双渲染目标：rt_normal + rt_subtract）。
    sprite_mrt_pipeline: wgpu::RenderPipeline,
    subtract_mrt_pipeline: wgpu::RenderPipeline,
    sprite_pipeline_rg8: wgpu::RenderPipeline,
    compose1_pipeline: wgpu::RenderPipeline,
    compose2_pipeline: wgpu::RenderPipeline,
    edge_pipeline: wgpu::RenderPipeline,
    /// edge 与 glow 第一轮合并（双渲染目标）。
    edge_glow0_pipeline: wgpu::RenderPipeline,
    glow_pipeline: wgpu::RenderPipeline,
    glow_final_pipeline: wgpu::RenderPipeline,
    subtract_pipeline: wgpu::RenderPipeline,
    subtract_pipeline_rg8: wgpu::RenderPipeline,
    disabled_pipeline: wgpu::RenderPipeline,
    ready_pipeline: wgpu::RenderPipeline,
    active_pipeline: wgpu::RenderPipeline,
    scene_pipeline: wgpu::RenderPipeline,
    copy_pipeline: wgpu::RenderPipeline,
    overlay_pipeline: wgpu::RenderPipeline,

    sprite_bg: wgpu::BindGroup,
    compose1_bg: wgpu::BindGroup,
    compose2_bg: wgpu::BindGroup,
    edge_bg: wgpu::BindGroup,
    glow_bgs: Vec<wgpu::BindGroup>,
    glow_final_bg: wgpu::BindGroup,
    disabled_bg: wgpu::BindGroup,
    ready_bg: wgpu::BindGroup,
    /// ready 的零 compose 变体：本帧没有 disabled 块时用它。
    ready_bg_zero: wgpu::BindGroup,
    active_bg: wgpu::BindGroup,
    /// active 的零覆盖变体：本帧没有 ready 块时用它（避免采样到上一帧的残留）。
    active_bg_zero: wgpu::BindGroup,
    scene_bg: wgpu::BindGroup,
    copy_bg: wgpu::BindGroup,
    /// 1×1 全零纹理（RG8），供“本帧无该阶段”时绑定。
    zero_view: wgpu::TextureView,
    /// 仅性能评估：按位跳过某些 pass（`CH_PHI_SKIP`，默认 0）。
    debug_skip: u32,
    bg_bg: wgpu::BindGroup,
    overlay_bg_a: wgpu::BindGroup,
    overlay_bg_b: wgpu::BindGroup,

    block_vertex_buffer: wgpu::Buffer,
    block_capacity: usize,
    block_uniform: wgpu::Buffer,
    glow_configs: Vec<wgpu::Buffer>,
    rt_sampler: wgpu::Sampler,
    /// 场景色专用采样器：active 位移后的 UV 可能越界，越界时夹到边缘（不 wrap）。
    scene_sampler: wgpu::Sampler,
    /// 播放模式的离屏目标（未 present 的帧渲染到这里）。
    play_rt: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// 离屏目标的尺寸。
    play_size: [u32; 2],
    disp_sampler: wgpu::Sampler,
    spark_sampler: wgpu::Sampler,
    effect_sampler: wgpu::Sampler,
    disp_view: wgpu::TextureView,
    spark_view: wgpu::TextureView,

    rt_normal: (wgpu::Texture, wgpu::TextureView),
    rt_subtract: (wgpu::Texture, wgpu::TextureView),
    rt_disabled_normal: (wgpu::Texture, wgpu::TextureView),
    rt_disabled_subtract: (wgpu::Texture, wgpu::TextureView),
    rt_ready_normal: (wgpu::Texture, wgpu::TextureView),
    rt_ready_subtract: (wgpu::Texture, wgpu::TextureView),
    rt_ready_out: (wgpu::Texture, wgpu::TextureView),
    rt_composed_enabled: (wgpu::Texture, wgpu::TextureView),
    rt_composed_disabled: (wgpu::Texture, wgpu::TextureView),
    rt_effect: (wgpu::Texture, wgpu::TextureView),
    ping_a: (wgpu::Texture, wgpu::TextureView),
    ping_b: (wgpu::Texture, wgpu::TextureView),
    rt_scene_full: (wgpu::Texture, wgpu::TextureView),
    rt_scene: (wgpu::Texture, wgpu::TextureView),
    mask_msaa: Vec<(wgpu::Texture, wgpu::TextureView)>,
    scene_full_msaa: (wgpu::Texture, wgpu::TextureView),

    block_time: f32,
    size: [f32; 2],
    /// 实际渲染尺寸（导出时为视频尺寸；窗口播放时等于 `size`）。RT 与坐标映射基于它。
    render_size: [f32; 2],
    /// 游戏画面缩放比例（`--size`，1.0 = 铺满渲染尺寸）。
    render_scale: f32,
    design: [f32; 2],
    fit: Fit,
    origin: [f32; 2],
    y_up: bool,
    /// 当前用户空间变换（canvas 风格），由 `translate` / `rotate` / `scale` 修改。
    ctm: Affine2,
    /// `save()` 压入的变换栈。
    #[allow(dead_code)]
    transform_stack: Vec<Affine2>,
    fps: Fps,
    vsync: bool,
    /// MSAA 采样数（1/2/4）。
    msaa: u32,
    lines: Vec<LineDraw>,
    vertices: Vec<Vertex>,
    block_vertices: [Vec<BlockVertex>; 6],
    /// 帧内复用的音符绘制区间（按贴图分组）。
    note_draws: Vec<(usize, u32, u32)>,
    /// 帧内复用的音符绘制顺序（按 `layer`/`texture` 排序）。
    note_order: Vec<usize>,
    /// 帧内复用的文本顶点暂存（避免每次 `draw_text` 新建 `Vec`）。
    text_scratch: Vec<NoteVertex>,

    note_pipeline: wgpu::RenderPipeline,
    note_bind_groups: Vec<wgpu::BindGroup>,
    #[allow(dead_code)]
    note_tex_size: [[f32; 2]; NOTE_TEXTURE_COUNT],
    #[allow(dead_code)]
    note_tex_alpha: [f32; NOTE_TEXTURE_COUNT],
    #[allow(dead_code)]
    note_tex_blue: [f32; NOTE_TEXTURE_COUNT],
    note_buffer: wgpu::Buffer,
    note_capacity: usize,
    note_vertices: Vec<NoteVertex>,
    note_sprites: Vec<NoteSprite>,
    /// 打击特效帧数量（`assets/hit/img-*.png`）。
    hit_frame_count: usize,

    /// 打包进文本图集的 UI 图片（键为资源键）。
    ui_images: HashMap<String, UiImage>,
    /// 文本图集 CPU 数据（RGBA8）。
    atlas_data: Vec<u8>,
    atlas_dirty: bool,
    /// 文本图集纹理（首帧及其后有新字形时整张上传）。
    text_atlas_tex: wgpu::Texture,
    text_bg: wgpu::BindGroup,
    text_pipeline: wgpu::RenderPipeline,
    text_buffer: wgpu::Buffer,
    text_capacity: usize,
    text_vertices: Vec<NoteVertex>,
    /// 最上层文本（水印）：在 active 块合成之后绘制，不受块影响。
    top_text_buffer: wgpu::Buffer,
    top_text_capacity: usize,
    top_text_vertices: Vec<NoteVertex>,
    /// 静态最上层文本缓存：`([w,h,字号] 的 bits, 宽度, 顶点)`，避免每帧重建水印。
    static_top_text: Option<([u32; 3], f32, Vec<NoteVertex>)>,

    /// 视频导出的离屏渲染目标（`RENDER_ATTACHMENT | COPY_SRC`）。
    export_rt: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// 视频导出的回读缓冲（`COPY_DST | MAP_READ`）。主线程写入空闲槽位，
    /// 写盘线程负责 map + 直接写管道，写完后归还槽位。
    export_buffers: [Option<wgpu::Buffer>; EXPORT_SLOTS],
    /// 回读缓冲每行对齐后的字节数（`COPY_BYTES_PER_ROW_ALIGNMENT` 对齐）。
    export_padded_bytes_per_row: u32,
    /// 导出尺寸 `[w, h]`。
    export_size: [u32; 2],
    /// 性能统计：`render_export` 中 `prepare_frame` 累计毫秒。
    pub stat_prepare_ms: f64,
    /// 性能统计：`render_export` 中 `encode_scene`（录制 pass）累计毫秒。
    pub stat_encode_ms: f64,
    /// 性能统计：`render_export` 中 `copy_texture_to_buffer` + `encoder.finish` + `queue.submit` 累计毫秒。
    pub stat_copycmd_ms: f64,
    /// 性能统计：`render_export` 中 `encoder.finish` 累计毫秒。
    pub stat_finish_ms: f64,
    /// 性能统计：`render_export` 中 `queue.submit` 累计毫秒。
    pub stat_submit_ms: f64,
    /// 性能统计：播放路径中 `surface.get_current_texture` 累计毫秒。
    pub stat_acquire_ms: f64,
    /// 性能统计：播放路径中 `queue.present` 累计毫秒。
    pub stat_present_ms: f64,
}

/// 导出回读资源（跨线程）：写盘线程用它等待提交、map 缓冲并直接写管道。
pub struct ExportTargets {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub buffers: Vec<wgpu::Buffer>,
    pub padded_bytes_per_row: u32,
    pub height: u32,
}

/// 播放模式的一帧渲染目标：交换链图像（需要 present）或离屏纹理。
pub struct PlayTarget {
    pub view: wgpu::TextureView,
    surface: Option<wgpu::SurfaceTexture>,
}

impl PlayTarget {
    pub fn is_surface(&self) -> bool {
        self.surface.is_some()
    }
}

impl Renderer {
    pub fn new(window: Arc<Window>, bg_path: Option<String>, msaa: u32) -> Self {
        // 只启用 WebGPU 保证支持的采样数：1 或 4。`--msaa 2` 视为 1（2× 需要
        // TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES，设备默认未开启，会在建管线时报错）。
        let requested_msaa = if msaa <= 2 { 1 } else { MSAA_SAMPLES };
        if msaa == 2 {
            eprintln!("提示：2× MSAA 需要设备特性支持，默认回退到 1×（可用 --msaa 4 恢复抗锯齿）");
        }
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let surface = instance.create_surface(window.clone()).unwrap();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, compatible_surface: Some(&surface), ..Default::default() })).unwrap();
        if std::env::var_os("CH_PHI_PROFILE").is_some() {
            eprintln!("GPU: {:?}", adapter.get_info());
        }
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { label: Some("device"), ..Default::default() })).unwrap();

        let size = window.inner_size();
        let caps = surface.get_capabilities(&adapter);
        let mut config = surface.get_default_config(&adapter, size.width, size.height).unwrap();
        // Phigros 为 Gamma 色彩空间：材质色（`_FillColor 0.713/0.235` 等）本身就是显示值。
        // 用非 sRGB 目标，避免线性→sRGB 编码把红色洗浅/发白。
        if let Some(f) = caps.formats.iter().copied().find(|f| !f.is_srgb()) {
            config.format = f;
        }
        // 部分设备/格式不支持 2× MSAA（WebGPU 只保证 1/4）；不支持则回退到 1。
        let mut msaa = requested_msaa;
        if msaa > 1 {
            let supported = |fmt| adapter.get_texture_format_features(fmt).flags.sample_count_supported(msaa);
            if !(supported(config.format) && supported(MASK_FORMAT) && supported(MASK2_FORMAT)) {
                eprintln!("MSAA {msaa}× 不受设备/格式支持，已回退到 1×");
                msaa = 1;
            }
        }
        // 仅供性能评估：调整交换链允许的未完成帧数（越大越不容易在 acquire 处等待）。
        if let Some(v) = std::env::var_os("CH_PHI_LATENCY").and_then(|s| s.to_str().and_then(|s| s.parse::<u32>().ok())) {
            config.desired_maximum_frame_latency = v.max(1);
        }
        surface.configure(&device, &config);

        let pipeline = build_line_pipeline(&device, config.format, msaa);
        let vertex_buffer = create_vertex_buffer(&device, INITIAL_VERTEX_CAPACITY * PLAY_SLOTS);
        let block_vertex_buffer = create_block_vertex_buffer(&device, INITIAL_BLOCK_CAPACITY * PLAY_SLOTS);

        // 贴图 colorSpace（`materials.md` §1）：`Block`(16)/`BlockNoise1`(30) 标记为 sRGB，
        // `PointNoise`(17) 为 Linear。但本渲染器整体工作在 **Gamma 空间**（非 sRGB 目标、材质色
        // 即显示值），此时 sRGB 贴图**不**做 sRGB→线性转换，故这里统一按线性加载。
        //
        // 若把 `BlockNoise1` 改成 `Rgba8UnormSrgb`，线性化会使其均值从 ~0.5 降到 ~0.2，
        // 而 `compose1` 用 `(noise-0.5)·_DisplaceStrength` 位移块遮罩 → 会把整个红区推移几个
        // 百分点。要正确线性化，必须同时把整条管线切到 Linear（sRGB 目标 + 输出编码）。
        let mask_tex = load_texture(&device, &queue, BLOCK_MASK_KEY, false);
        let disp_tex = load_texture(&device, &queue, BLOCK_DISPLACE_KEY, false);
        let spark_tex = load_texture(&device, &queue, BLOCK_SPARK_KEY, false);
        // 背景图（`IllustrationBlur.0.png`）：随谱面一起提供，运行时从磁盘读取。
        let bg_view = match &bg_path {
            Some(p) if std::path::Path::new(p).exists() => load_texture_file(&device, &queue, p, false).view,
            _ => solid_texture(&device, &queue, [0, 0, 0, 255]),
        };
        let bg_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("bg sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge, address_mode_v: wgpu::AddressMode::ClampToEdge, address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear, min_filter: wgpu::FilterMode::Linear, mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        // 贴图导入设置（`materials.md`）：Block=Clamp/sRGB、BlockNoise1=Mirror/sRGB、PointNoise=Repeat/Linear
        let mask_sampler = make_sampler(&device, "mask sampler", wgpu::AddressMode::ClampToEdge);
        let rt_sampler = make_sampler(&device, "rt sampler", wgpu::AddressMode::Repeat);
        // `_SceneColor` 用 Clamp：active 的位移 UV 越界时不要平铺采样（否则会取到画面另一端的像素）。
        let scene_sampler = make_sampler(&device, "scene sampler", wgpu::AddressMode::ClampToEdge);
        let disp_sampler = make_sampler(&device, "disp sampler", wgpu::AddressMode::MirrorRepeat);
        let spark_sampler = make_sampler(&device, "spark sampler", wgpu::AddressMode::Repeat);
        // 1×1 全零遮罩：本帧没有 ready 块时绑定给 active，避免读到上一帧残留。
        let zero_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("zero mask"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
            format: MASK2_FORMAT, usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            zero_tex.as_image_copy(),
            &[0u8; 256],
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: Some(1) },
            wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
        );
        let zero_view = zero_tex.create_view(&wgpu::TextureViewDescriptor::default());
        // effectRT 是 13 张 RT 中唯一的 Bilinear（其余含所有块遮罩均为 Point）
        let effect_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("effect sampler"),
            address_mode_u: wgpu::AddressMode::Repeat, address_mode_v: wgpu::AddressMode::Repeat, address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear, min_filter: wgpu::FilterMode::Linear, mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let block_uniform = device.create_buffer(&wgpu::BufferDescriptor { label: Some("block uniform"), size: BLOCK_UNIFORM_STRIDE * PLAY_SLOTS as u64, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });

        // 音符贴图（普通 + HL 高亮）、采样器、绑定组与管线。
        let note_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("note sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge, address_mode_v: wgpu::AddressMode::ClampToEdge, address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear, min_filter: wgpu::FilterMode::Linear, mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let note_bgl = create_note_bgl(&device);
        let mut note_tex_size = [[1.0f32, 1.0f32]; NOTE_TEXTURE_COUNT];
        let mut note_tex_alpha = [1.0f32; NOTE_TEXTURE_COUNT];
        let mut note_tex_blue = [1.0f32; NOTE_TEXTURE_COUNT];
        let mut note_bind_groups = Vec::with_capacity(NOTE_TEXTURE_COUNT);
        for (i, path) in NOTE_TEXTURE_PATHS.iter().enumerate() {
            let t = load_texture(&device, &queue, path, false);
            note_tex_size[i] = [t.size[0] as f32, t.size[1] as f32];
            note_tex_alpha[i] = t.alpha_width;
            note_tex_blue[i] = t.blue_width;
            note_bind_groups.push(bg_note(&device, &note_bgl, &t.view, &note_sampler));
        }
        // 打击特效图集（内嵌 `hit/hit.png`，一行 `HIT_ATLAS_COLS` 帧 × `HIT_ATLAS_ROWS` 行），
        // 索引紧跟在音符贴图之后；统一染成金色，各帧通过 `NoteSprite::uv_x/uv_y` 裁剪。
        let hit_frame_count = HIT_FRAME_COUNT;
        {
            let t = load_texture_tinted(&device, &queue, HIT_ATLAS_KEY, false, Some([255, 236, 160]));
            note_bind_groups.push(bg_note(&device, &note_bgl, &t.view, &note_sampler));
        }
        // 打击特效的小方块：纯白贴图，绘制时用顶点色染成金色（索引 = 音符贴图数 + 1）。
        let spark_view = solid_texture(&device, &queue, [255, 255, 255, 255]);
        note_bind_groups.push(bg_note(&device, &note_bgl, &spark_view, &note_sampler));
        let note_pipeline = build_note_pipeline(&device, config.format, msaa, &note_bgl);
        let note_buffer = create_note_vertex_buffer(&device, INITIAL_NOTE_CAPACITY * PLAY_SLOTS);

        // ---- 文本/UI 图集（UI 图片与纯白块；文字用内置线段字模，不需要字体文件）----
        let mut atlas_data = vec![0u8; (TEXT_ATLAS_SIZE as usize) * (TEXT_ATLAS_SIZE as usize) * 4];
        let mut atlas_cursor = (0u32, 0u32, 0u32);
        let mut ui_images: HashMap<String, UiImage> = HashMap::new();
        for key in ["ui/timerLine.png"] {
            let img = image::load_from_memory(crate::embedded::expect(key)).expect("解码 UI 图片失败").to_rgba8();
            let (iw, ih) = (img.width(), img.height());
            let (ax, ay) = atlas_pack(&mut atlas_cursor, iw + 2, ih + 2);
            atlas_blit(&mut atlas_data, ax + 1, ay + 1, &img);
            ui_images.insert(
                key.to_string(),
                UiImage {
                    uv: [
                        (ax + 1) as f32 / TEXT_ATLAS_SIZE as f32,
                        (ay + 1) as f32 / TEXT_ATLAS_SIZE as f32,
                        (ax + 1 + iw) as f32 / TEXT_ATLAS_SIZE as f32,
                        (ay + 1 + ih) as f32 / TEXT_ATLAS_SIZE as f32,
                    ],
                },
            );
        }
        // 16×16 纯白，供绘制纯色矩形（进度条等）；足够大以免线性过滤把边缘滤空。
        {
            let (ax, ay) = atlas_pack(&mut atlas_cursor, 18, 18);
            for yy in 0..16u32 {
                for xx in 0..16u32 {
                    let idx = (((ay + 1 + yy) * TEXT_ATLAS_SIZE + (ax + 1 + xx)) * 4) as usize;
                    atlas_data[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
            ui_images.insert(
                "ui/white".to_string(),
                UiImage {
                    uv: [
                        (ax + 1) as f32 / TEXT_ATLAS_SIZE as f32,
                        (ay + 1) as f32 / TEXT_ATLAS_SIZE as f32,
                        (ax + 17) as f32 / TEXT_ATLAS_SIZE as f32,
                        (ay + 17) as f32 / TEXT_ATLAS_SIZE as f32,
                    ],
                },
            );
        }
        let text_atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("text atlas"),
            size: wgpu::Extent3d { width: TEXT_ATLAS_SIZE, height: TEXT_ATLAS_SIZE, depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm, usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST, view_formats: &[],
        });
        let text_atlas_view = text_atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let text_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("text sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge, address_mode_v: wgpu::AddressMode::ClampToEdge, address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest, min_filter: wgpu::FilterMode::Nearest, mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let text_bg = bg_note(&device, &note_bgl, &text_atlas_view, &text_sampler);
        let text_pipeline = build_note_pipeline(&device, config.format, 1, &note_bgl);
        let text_buffer = create_note_vertex_buffer(&device, INITIAL_NOTE_CAPACITY * PLAY_SLOTS);
        let top_text_buffer = create_note_vertex_buffer(&device, INITIAL_NOTE_CAPACITY * PLAY_SLOTS);

        let all = wgpu::ColorWrites::ALL;
        // Unlit/BlockSprite 固定状态：Blend SrcAlpha, One（加性）
        let sprite_blend = wgpu::BlendState {
            color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::SrcAlpha, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
            alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::SrcAlpha, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
        };
        // 遮罩 RT 分两种格式：fmt16=R8Unorm（单通道）、fmt25=Rg8Unorm（双通道）；
        // wgpu 管线与目标格式绑定，故同时写 R8 / Rg8 的 sprite/subtract 各需两个变体。
        let sprite_pipeline = build_fullscreen(&device, "sprite", &sprite_shader(), "fs_main", MASK_FORMAT, &create_sprite_bgl(&device), sprite_blend, true, all, msaa);
        let sprite_pipeline_rg8 = build_fullscreen(&device, "sprite_rg8", &sprite_shader(), "fs_main", MASK2_FORMAT, &create_sprite_bgl(&device), sprite_blend, true, all, msaa);
        let compose1_pipeline = build_fullscreen(&device, "compose1", &compose1_shader(), "fs_main", MASK_FORMAT, &create_compose1_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let compose2_pipeline = build_fullscreen(&device, "compose2", &compose2_shader(), "fs_main", MASK2_FORMAT, &create_compose2_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let edge_pipeline = build_fullscreen(&device, "edge", &edge_shader(), "fs_main", MASK2_FORMAT, &create_edge_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let edge_glow0_pipeline = build_fullscreen_mrt(&device, "edge_glow0", &edge_glow0_shader(), "fs_main", [MASK2_FORMAT, MASK2_FORMAT], &create_glow_bgl(&device), wgpu::BlendState::REPLACE, 1);
        let glow_pipeline = build_fullscreen(&device, "glow", &glow_shader(), "fs_main", MASK2_FORMAT, &create_glow_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let glow_final_pipeline = build_fullscreen(&device, "glow_final", &glow_final_shader(), "fs_main", MASK2_FORMAT, &create_glow_final_bgl(&device), wgpu::BlendState::REPLACE, false, wgpu::ColorWrites::GREEN, 1);
        let subtract_pipeline = build_fullscreen(&device, "subtract_blender", &subtract_blender_shader(), "fs_main", MASK_FORMAT, &create_sprite_bgl(&device), wgpu::BlendState::REPLACE, true, all, msaa);
        // 普通/减块遮罩一次 pass 同时写两张 R8（write_mask 各自只开一个目标）。
        let sprite_mrt_pipeline = build_block_mrt(&device, "sprite_mrt", &sprite_mrt_shader(), MASK_FORMAT, &create_sprite_bgl(&device), sprite_blend, [wgpu::ColorWrites::ALL, wgpu::ColorWrites::empty()], msaa);
        let subtract_mrt_pipeline = build_block_mrt(&device, "subtract_mrt", &subtract_mrt_shader(), MASK_FORMAT, &create_sprite_bgl(&device), wgpu::BlendState::REPLACE, [wgpu::ColorWrites::empty(), wgpu::ColorWrites::ALL], msaa);
        let subtract_pipeline_rg8 = build_fullscreen(&device, "subtract_blender_rg8", &subtract_blender_shader(), "fs_main", MASK2_FORMAT, &create_sprite_bgl(&device), wgpu::BlendState::REPLACE, true, all, msaa);
        // 未激活块（DisabledBlock）：白底上改用普通 alpha 混合，避免加法混合与白色饱和后不可见。
        let disabled_pipeline = build_fullscreen(&device, "disabled", &disabled_shader(), "fs_main", config.format, &create_disabled_bgl(&device), wgpu::BlendState::ALPHA_BLENDING, false, all, msaa);
        let ready_pipeline = build_fullscreen(&device, "ready", &ready_shader(), "fs_main", MASK2_FORMAT, &create_ready_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let active_pipeline = build_fullscreen(&device, "active", &active_shader(), "fs_main", config.format, &create_active_bgl(&device), wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING, false, all, 1);
        let scene_pipeline = build_fullscreen(&device, "scene", &scene_shader(), "fs_main", config.format, &create_scene_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let copy_pipeline = build_fullscreen(&device, "copy", COPY_SHADER, "fs_main", config.format, &create_copy_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        // 背景压暗：叠两张黑色矩形（alpha 0.5 / 0.1），SrcAlpha, OneMinusSrcAlpha
        let overlay_blend = wgpu::BlendState {
            color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::SrcAlpha, dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha, operation: wgpu::BlendOperation::Add },
            alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::SrcAlpha, dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha, operation: wgpu::BlendOperation::Add },
        };
        let overlay_pipeline = build_fullscreen(&device, "overlay", COPY_SHADER, "fs_main", config.format, &create_copy_bgl(&device), overlay_blend, false, all, msaa);

        let mask_size = mask_dimensions(config.width, config.height);
        let effect_size = effect_dimensions(config.width, config.height);
        let (m_normal, rt_normal) = create_rt_msaa(&device, mask_size, "normal", MASK_FORMAT, msaa);
        let (m_subtract, rt_subtract) = create_rt_msaa(&device, mask_size, "subtract", MASK_FORMAT, msaa);
        let (m_disabled_normal, rt_disabled_normal) = create_rt_msaa(&device, mask_size, "disabled_normal", MASK2_FORMAT, msaa);
        let (m_disabled_subtract, rt_disabled_subtract) = create_rt_msaa(&device, mask_size, "disabled_subtract", MASK2_FORMAT, msaa);
        let (m_ready_normal, rt_ready_normal) = create_rt_msaa(&device, mask_size, "ready_normal", MASK2_FORMAT, msaa);
        let (m_ready_subtract, rt_ready_subtract) = create_rt_msaa(&device, mask_size, "ready_subtract", MASK2_FORMAT, msaa);
        let mask_msaa = vec![m_normal, m_subtract, m_disabled_normal, m_disabled_subtract, m_ready_normal, m_ready_subtract];
        let rt_composed_enabled = create_rt_fmt(&device, mask_size, "composed_enabled", MASK_FORMAT);
        let rt_composed_disabled = create_rt(&device, mask_size, "composed_disabled");
        let rt_ready_out = create_rt(&device, mask_size, "ready_out");
        let rt_effect = create_rt(&device, effect_size, "effect");
        let ping_a = create_rt(&device, effect_size, "pingA");
        let ping_b = create_rt(&device, effect_size, "pingB");
        // sceneColorRT = Screen/6（Point）；保留全彩（见 `MASK2_FORMAT` 注释）
        let scene_size = scene_dimensions(config.width, config.height);
        let rt_scene = create_rt_fmt(&device, scene_size, "scene", config.format);
        let (scene_full_msaa, rt_scene_full) = create_rt_msaa(&device, [config.width, config.height], "scene_full", config.format, msaa);

        let sprite_bg = bg_sprite(&device, &block_uniform, &mask_tex.view, &mask_sampler);
        let compose1_bg = bg_compose1(&device, &block_uniform, &rt_normal.1, &rt_subtract.1, &disp_tex.view, &rt_sampler, &disp_sampler);
        let compose2_bg = bg_compose2(&device, &block_uniform, &rt_disabled_normal.1, &rt_disabled_subtract.1, &rt_sampler);
        let edge_bg = bg_edge(&device, &block_uniform, &rt_composed_enabled.1, &rt_composed_enabled.1, &rt_sampler);

        let weights = glow_weights();
        let mut glow_configs = Vec::new();
        let mut glow_bgs = Vec::new();
        // round0: in=composedEnabled -> pingA; round1: pingA->pingB; round2: pingB->pingA; round3: pingA->pingB; round4: pingB->pingA
        let inputs = [&rt_composed_enabled.1, &ping_a.1, &ping_b.1, &ping_a.1, &ping_b.1];
        for (i, w) in weights.iter().enumerate() {
            let first = if i == 0 { 1.0 } else { 0.0 };
            let cfg = device.create_buffer(&wgpu::BufferDescriptor { label: Some("glow cfg"), size: 16, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
            queue.write_buffer(&cfg, 0, bytemuck::cast_slice(&[*w, first, 0.0, 0.0]));
            let bg = bg_glow(&device, &block_uniform, &cfg, inputs[i], &rt_composed_enabled.1, &rt_sampler);
            glow_configs.push(cfg);
            glow_bgs.push(bg);
        }
        let glow_final_bg = bg_glow_final(&device, &block_uniform, &ping_a.1, &rt_sampler);
        let disabled_bg = bg_disabled(&device, &block_uniform, &rt_composed_disabled.1, &disp_tex.view, &spark_tex.view, &rt_sampler, &disp_sampler, &spark_sampler);
        let ready_bg = bg_ready(&device, &block_uniform, &rt_ready_normal.1, &rt_ready_subtract.1, &rt_composed_disabled.1, &rt_sampler);
        let ready_bg_zero = bg_ready(&device, &block_uniform, &rt_ready_normal.1, &rt_ready_subtract.1, &zero_view, &rt_sampler);
        let active_bg = bg_active(&device, &block_uniform, &rt_composed_enabled.1, &rt_effect.1, &rt_ready_out.1, &disp_tex.view, &spark_tex.view, &rt_scene.1, &scene_sampler, &rt_sampler, &disp_sampler, &spark_sampler, &effect_sampler);
        let active_bg_zero = bg_active(&device, &block_uniform, &rt_composed_enabled.1, &rt_effect.1, &zero_view, &disp_tex.view, &spark_tex.view, &rt_scene.1, &scene_sampler, &rt_sampler, &disp_sampler, &spark_sampler, &effect_sampler);
        let scene_bg = bg_scene(&device, &rt_scene_full.1, &rt_subtract.1, &rt_sampler);
        let copy_bg = bg_copy(&device, &rt_scene_full.1, &rt_sampler);
        let bg_bg = bg_copy(&device, &bg_view, &bg_sampler);
        // 简约画面版：背景固定为纯白（不透明度 1 的白色层覆盖插画），不再叠加黑色压暗。
        let overlay_tex_a = solid_texture(&device, &queue, [255, 255, 255, 255]);
        let overlay_tex_b = solid_texture(&device, &queue, [255, 255, 255, 0]);
        let overlay_bg_a = bg_copy(&device, &overlay_tex_a, &bg_sampler);
        let overlay_bg_b = bg_copy(&device, &overlay_tex_b, &bg_sampler);

        let scale = window.scale_factor() as f32;
        let surface_size = [config.width as f32, config.height as f32];
        let design = [surface_size[0] / scale, surface_size[1] / scale];
        let vsync = config.present_mode == wgpu::PresentMode::Fifo;

        Self {
            surface, device, queue, config,
            pipeline, vertex_buffer, vertex_capacity: INITIAL_VERTEX_CAPACITY,
            sprite_pipeline, sprite_mrt_pipeline, subtract_mrt_pipeline, sprite_pipeline_rg8, compose1_pipeline, compose2_pipeline, edge_pipeline, edge_glow0_pipeline, glow_pipeline, glow_final_pipeline, subtract_pipeline, subtract_pipeline_rg8, disabled_pipeline, ready_pipeline, active_pipeline, scene_pipeline, copy_pipeline, overlay_pipeline,
            sprite_bg, compose1_bg, compose2_bg, edge_bg, glow_bgs, glow_final_bg, disabled_bg, ready_bg, ready_bg_zero, active_bg, active_bg_zero, scene_bg, copy_bg, zero_view, bg_bg, overlay_bg_a, overlay_bg_b,
            block_vertex_buffer, block_capacity: INITIAL_BLOCK_CAPACITY, block_uniform, glow_configs, rt_sampler, scene_sampler, disp_sampler, spark_sampler, effect_sampler,
            debug_skip: std::env::var("CH_PHI_SKIP").ok().and_then(|s| s.parse().ok()).unwrap_or(0),
            play_rt: None, play_size: [0, 0],
            disp_view: disp_tex.view, spark_view: spark_tex.view,
            rt_normal, rt_subtract, rt_disabled_normal, rt_disabled_subtract, rt_ready_normal, rt_ready_subtract, rt_ready_out, rt_composed_enabled, rt_composed_disabled, rt_effect, ping_a, ping_b, rt_scene_full, rt_scene, mask_msaa, scene_full_msaa,
            block_time: 0.0, size: surface_size, render_size: surface_size, render_scale: 1.0, design, fit: Fit::default(), origin: [0.0, 0.0], y_up: false, ctm: Affine2::IDENTITY, transform_stack: Vec::new(), fps: Fps::new(), vsync, msaa,
            lines: Vec::new(), vertices: Vec::new(), block_vertices: std::array::from_fn(|_| Vec::new()),
            note_draws: Vec::new(), note_order: Vec::new(), text_scratch: Vec::new(),
            note_pipeline, note_bind_groups, note_tex_size, note_tex_alpha, note_tex_blue, note_buffer, note_capacity: INITIAL_NOTE_CAPACITY, note_vertices: Vec::new(), note_sprites: Vec::new(), hit_frame_count,
            ui_images, atlas_data, atlas_dirty: true,
            text_atlas_tex, text_bg, text_pipeline, text_buffer, text_capacity: INITIAL_NOTE_CAPACITY, text_vertices: Vec::new(), top_text_buffer, top_text_capacity: INITIAL_NOTE_CAPACITY, top_text_vertices: Vec::new(), static_top_text: None,
            export_rt: None, export_buffers: std::array::from_fn(|_| None), export_padded_bytes_per_row: 0, export_size: [0, 0],
            stat_prepare_ms: 0.0, stat_encode_ms: 0.0, stat_copycmd_ms: 0.0, stat_finish_ms: 0.0, stat_submit_ms: 0.0,
            stat_acquire_ms: 0.0, stat_present_ms: 0.0,
        }
    }

    pub fn set_vsync(&mut self, enabled: bool) {
        if self.vsync == enabled { return; }
        self.vsync = enabled;
        self.config.present_mode = if enabled { wgpu::PresentMode::Fifo } else { wgpu::PresentMode::AutoNoVsync };
        self.surface.configure(&self.device, &self.config);
    }
    pub fn fps(&self) -> f32 { self.fps.value() }
    pub fn set_coordinate_system(&mut self, origin: [f32; 2], y_up: bool) { self.origin = origin; self.y_up = y_up; }

    /// 保存当前用户坐标系变换（对应 canvas `ctx.save()`）。
    #[allow(dead_code)]
    pub fn save(&mut self) { self.transform_stack.push(self.ctm); }
    /// 恢复到最近一次 [`Self::save`] 的变换（对应 canvas `ctx.restore()`）。
    #[allow(dead_code)]
    pub fn restore(&mut self) { if let Some(m) = self.transform_stack.pop() { self.ctm = m; } }
    /// 把用户坐标系变换重置为恒等。
    #[allow(dead_code)]
    pub fn reset_transform(&mut self) { self.ctm = Affine2::IDENTITY; }
    /// 平移用户坐标系（对应 canvas `ctx.translate(x, y)`）。
    #[allow(dead_code)]
    pub fn translate(&mut self, x: f32, y: f32) { self.ctm = self.ctm.mul(Affine2::translate(x, y)); }
    /// 旋转用户坐标系，角度单位为度、逆时针为正（对应 canvas `ctx.rotate`，但用度）。
    #[allow(dead_code)]
    pub fn rotate(&mut self, deg: f32) { self.ctm = self.ctm.mul(Affine2::rotate(deg)); }
    /// 缩放用户坐标系（对应 canvas `ctx.scale(sx, sy)`）。
    #[allow(dead_code)]
    pub fn scale(&mut self, sx: f32, sy: f32) { self.ctm = self.ctm.mul(Affine2::scale(sx, sy)); }

    pub fn window_size(&self) -> [f32; 2] { self.size }
    /// 实际渲染尺寸（导出时为视频尺寸）。
    pub fn render_size(&self) -> [f32; 2] { self.render_size }
    /// 设置游戏画面缩放比例（`--size`）。
    pub fn set_render_scale(&mut self, s: f32) { self.render_scale = s.max(0.01); }
    pub fn set_viewport(&mut self, design: [f32; 2], fit: Fit) { self.design = design; self.fit = fit; }
    pub fn set_time(&mut self, time: f32) { self.block_time = time; }

    pub fn draw_line(&mut self, center: [f32; 2], length: f32, angle: f32, width: f32, color: [f32; 4]) {
        let line = Line { center, length, angle: angle.to_radians(), width, color: [color[0] / 255.0, color[1] / 255.0, color[2] / 255.0, color[3]] };
        self.lines.push(LineDraw { line, transform: self.ctm });
    }

    /// 绘制一个音符（tap/drag/flick）。`center`、`angle` 与当前用户坐标系一致，通常配合
    /// `translate` / `rotate` 放到判定线局部坐标里使用；`width` 为设计像素宽度，高度按
    /// `texture` 的贴图宽高比自动换算，`color` 的 alpha 用于整体淡入淡出。
    #[allow(dead_code)]
    pub fn draw_note(&mut self, center: [f32; 2], width: f32, angle: f32, texture: NoteTexture, color: [f32; 4]) {
        self.draw_note_flip(center, width, angle, texture, color, false);
    }

    /// 同 [`Self::draw_note`]，但 `flip_v` 为真时上下翻转贴图（判定线下方的 Hold 使用）。
    #[allow(dead_code)]
    pub fn draw_note_flip(&mut self, center: [f32; 2], width: f32, angle: f32, texture: NoteTexture, color: [f32; 4], flip_v: bool) {
        let tex = texture.index();
        let size = self.note_tex_size[tex];
        let height = width * size[1] / size[0] * if flip_v { -1.0 } else { 1.0 };
        self.note_sprites.push(NoteSprite { center, width, height, angle: angle.to_radians(), texture: tex, color, uv_x: [0.0, 1.0], uv_y: [0.0, 1.0], transform: self.ctm, layer: 1 });
    }

    /// 绘制指定宽高的音符四边形（Hold 主体用，高度随 Hold 长度变化）。`uv_x` 用于裁剪贴图左右留白。
    #[allow(dead_code)]
    pub fn draw_note_sized(&mut self, center: [f32; 2], width: f32, height: f32, angle: f32, texture: NoteTexture, color: [f32; 4], uv_x: [f32; 2]) {
        self.note_sprites.push(NoteSprite { center, width, height, angle: angle.to_radians(), texture: texture.index(), color, uv_x, uv_y: [0.0, 1.0], transform: self.ctm, layer: 0 });
    }

    /// 打击特效帧数量（`assets/hit/img-*.png`）。
    pub fn hit_frame_count(&self) -> usize {
        self.hit_frame_count
    }

    /// 绘制一帧打击特效（从 `hit/hit.png` 图集裁剪；正方形、轴对齐，不随判定线旋转）。
    /// `frame` 会被裁剪到有效范围；图集一行 [`HIT_ATLAS_COLS`] 帧、共 [`HIT_ATLAS_ROWS`] 行。
    #[allow(dead_code)]
    pub fn draw_hit(&mut self, center: [f32; 2], size: f32, frame: usize, color: [f32; 4]) {
        if self.hit_frame_count == 0 { return; }
        let frame = frame.min(self.hit_frame_count - 1);
        let col = frame % HIT_ATLAS_COLS;
        let row = frame / HIT_ATLAS_COLS;
        let uv_x = [col as f32 / HIT_ATLAS_COLS as f32, (col + 1) as f32 / HIT_ATLAS_COLS as f32];
        let uv_y = [row as f32 / HIT_ATLAS_ROWS as f32, (row + 1) as f32 / HIT_ATLAS_ROWS as f32];
        self.note_sprites.push(NoteSprite { center, width: size, height: size, angle: 0.0, texture: NOTE_TEXTURE_COUNT, color, uv_x, uv_y, transform: self.ctm, layer: 2 });
    }

    /// 绘制打击特效的金色小方块（轴对齐正方形，用顶点色染色）。
    #[allow(dead_code)]
    pub fn draw_spark(&mut self, center: [f32; 2], size: f32, color: [f32; 4]) {
        let texture = NOTE_TEXTURE_COUNT + 1;
        self.note_sprites.push(NoteSprite { center, width: size, height: size, angle: 0.0, texture, color, uv_x: [0.0, 1.0], uv_y: [0.0, 1.0], transform: self.ctm, layer: 2 });
    }

    /// 文本渲染宽度（像素）：内置单线笔画字模，字高 `px`，每字符步进 1·`px`（含字间距）。
    pub fn measure_text(&self, text: &str, px: f32) -> f32 {
        text.chars().count() as f32 * px
    }

    /// 内置单线笔画字模（线段端点，坐标范围 x∈0..=4、y∈0..=6，基线 y=0），
    /// 不依赖任何字体文件。小写按大写绘制；未收录字符为空。
    fn glyph_segments(ch: char) -> &'static [(u8, u8, u8, u8)] {
        match ch.to_ascii_uppercase() {
            '0' => &[(0, 0, 4, 0), (4, 0, 4, 6), (4, 6, 0, 6), (0, 6, 0, 0)],
            '1' => &[(2, 0, 2, 6)],
            '2' => &[(0, 6, 4, 6), (4, 3, 4, 6), (0, 3, 4, 3), (0, 0, 0, 3), (0, 0, 4, 0)],
            '3' => &[(0, 6, 4, 6), (4, 3, 4, 6), (0, 3, 4, 3), (4, 0, 4, 3), (0, 0, 4, 0)],
            '4' => &[(0, 3, 0, 6), (0, 3, 4, 3), (4, 0, 4, 6)],
            '5' => &[(0, 6, 4, 6), (0, 3, 0, 6), (0, 3, 4, 3), (4, 0, 4, 3), (0, 0, 4, 0)],
            '6' => &[(0, 0, 0, 6), (0, 6, 4, 6), (0, 3, 4, 3), (4, 0, 4, 3), (0, 0, 4, 0)],
            '7' => &[(0, 6, 4, 6), (4, 0, 4, 6)],
            '8' => &[(0, 0, 4, 0), (4, 0, 4, 6), (4, 6, 0, 6), (0, 6, 0, 0), (0, 3, 4, 3)],
            '9' => &[(0, 6, 4, 6), (4, 0, 4, 6), (0, 3, 4, 3), (0, 3, 0, 6), (0, 0, 4, 0)],
            'A' => &[(0, 0, 0, 6), (4, 0, 4, 6), (0, 6, 4, 6), (0, 3, 4, 3)],
            'B' => &[(0, 0, 0, 6), (0, 6, 3, 6), (3, 3, 3, 6), (0, 3, 4, 3), (4, 0, 4, 3), (0, 0, 4, 0)],
            'C' => &[(0, 6, 4, 6), (0, 0, 0, 6), (0, 0, 4, 0)],
            'D' => &[(0, 0, 0, 6), (0, 6, 4, 6), (4, 0, 4, 6), (0, 0, 4, 0)],
            'E' => &[(0, 0, 0, 6), (0, 6, 4, 6), (0, 3, 3, 3), (0, 0, 4, 0)],
            'F' => &[(0, 0, 0, 6), (0, 6, 4, 6), (0, 3, 3, 3)],
            'G' => &[(0, 6, 4, 6), (0, 0, 0, 6), (0, 0, 4, 0), (4, 0, 4, 3), (2, 3, 4, 3)],
            'H' => &[(0, 0, 0, 6), (4, 0, 4, 6), (0, 3, 4, 3)],
            'I' => &[(1, 6, 3, 6), (2, 0, 2, 6), (1, 0, 3, 0)],
            'J' => &[(4, 6, 4, 0), (4, 0, 0, 0), (0, 0, 0, 1)],
            'K' => &[(0, 0, 0, 6), (0, 3, 4, 6), (0, 3, 4, 0)],
            'L' => &[(0, 0, 0, 6), (0, 0, 4, 0)],
            'M' => &[(0, 0, 0, 6), (4, 0, 4, 6), (0, 6, 4, 6), (2, 3, 2, 6)],
            'N' => &[(0, 0, 0, 6), (4, 0, 4, 6), (0, 6, 4, 0)],
            'O' => &[(0, 0, 4, 0), (4, 0, 4, 6), (4, 6, 0, 6), (0, 6, 0, 0)],
            'P' => &[(0, 0, 0, 6), (0, 6, 4, 6), (4, 3, 4, 6), (0, 3, 4, 3)],
            'Q' => &[(0, 0, 4, 0), (4, 0, 4, 6), (4, 6, 0, 6), (0, 6, 0, 0), (2, 1, 4, 0)],
            'R' => &[(0, 0, 0, 6), (0, 6, 4, 6), (4, 3, 4, 6), (0, 3, 4, 3), (2, 3, 4, 0)],
            'S' => &[(0, 6, 4, 6), (0, 3, 0, 6), (0, 3, 4, 3), (4, 0, 4, 3), (0, 0, 4, 0)],
            'T' => &[(0, 6, 4, 6), (2, 0, 2, 6)],
            'U' => &[(0, 0, 0, 6), (4, 0, 4, 6), (0, 0, 4, 0)],
            'V' => &[(0, 6, 2, 0), (2, 0, 4, 6)],
            'W' => &[(0, 6, 0, 0), (0, 0, 4, 0), (4, 0, 4, 6), (2, 0, 2, 3)],
            'X' => &[(0, 0, 4, 6), (0, 6, 4, 0)],
            'Y' => &[(0, 6, 2, 3), (4, 6, 2, 3), (2, 3, 2, 0)],
            'Z' => &[(0, 6, 4, 6), (4, 6, 0, 0), (0, 0, 4, 0)],
            '-' => &[(0, 3, 4, 3)],
            '_' => &[(0, 0, 4, 0)],
            '.' => &[],
            '/' => &[(0, 0, 4, 6)],
            ':' => &[],
            '%' => &[(0, 5, 1, 5), (1, 5, 1, 6), (1, 6, 0, 6), (0, 6, 0, 5), (3, 0, 4, 0), (4, 0, 4, 1), (4, 1, 3, 1), (3, 1, 3, 0), (0, 0, 4, 6)],
            '(' => &[(2, 6, 1, 4), (1, 4, 1, 2), (1, 2, 2, 0)],
            ')' => &[(2, 6, 3, 4), (3, 4, 3, 2), (3, 2, 2, 0)],
            '+' => &[(0, 3, 4, 3), (2, 1, 2, 5)],
            '!' => &[(2, 6, 2, 2), (2, 0, 2, 1)],
            '?' => &[(0, 5, 1, 6), (1, 6, 3, 6), (3, 6, 4, 5), (4, 5, 4, 4), (4, 4, 2, 3), (2, 3, 2, 2), (2, 0, 2, 1)],
            '=' => &[(0, 2, 4, 2), (0, 4, 4, 4)],
            _ => &[],
        }
    }

    /// 实心矩形字形（点号等）：`(x0, y0, x1, y1)`，坐标同线段字模。
    fn glyph_rects(ch: char) -> &'static [(u8, u8, u8, u8)] {
        match ch {
            '.' => &[(1, 0, 2, 1)],
            ':' => &[(1, 1, 2, 2), (1, 4, 2, 5)],
            _ => &[],
        }
    }

    /// 以 `(x, baseline_y)` 为基线、`px` 为字号绘制文本（用户空间，y 向上）。
    /// 该层在 active 块合成**之前**绘制，会被块效果影响（`_SceneColor` / 覆盖）。
    pub fn draw_text(&mut self, text: &str, x: f32, baseline_y: f32, px: f32, color: [f32; 4]) {
        self.draw_text_impl(text, x, baseline_y, px, color, false);
    }

    /// 与水印等「最上层」文本：在 active 块合成**之后**绘制，不受块影响。
    pub fn draw_text_top(&mut self, text: &str, x: f32, baseline_y: f32, px: f32, color: [f32; 4]) {
        self.draw_text_impl(text, x, baseline_y, px, color, true);
    }

    /// 绘制带缓存的静态最上层文本（水印）：`key` 变化（窗口尺寸/字号）时重建。
    /// `right_x` 为文本右边界；返回文本宽度。缓存命中时只追加已生成的顶点。
    pub fn draw_text_top_cached(&mut self, key: [u32; 3], text: &str, right_x: f32, baseline_y: f32, px: f32, color: [f32; 4]) -> f32 {
        if self.static_top_text.as_ref().map(|(k, _, _)| *k) == Some(key) {
            let (_, w, verts) = self.static_top_text.take().unwrap();
            self.top_text_vertices.extend_from_slice(&verts);
            self.static_top_text = Some((key, w, verts));
            return w;
        }
        let w = self.measure_text(text, px);
        let start = self.top_text_vertices.len();
        self.draw_text_top(text, right_x - w, baseline_y, px, color);
        let verts = self.top_text_vertices[start..].to_vec();
        self.static_top_text = Some((key, w, verts));
        w
    }

    fn draw_text_impl(&mut self, text: &str, x: f32, baseline_y: f32, px: f32, color: [f32; 4], top: bool) {
        let half = (px * 0.045).max(0.5);
        self.draw_text_strokes(text, x, baseline_y, px, color, top, half);
    }

    /// 带描边的文本：先画一圈更粗的 `outline` 色笔画，再画正文，用于压住黑色判定线/音符。
    pub fn draw_text_outlined(&mut self, text: &str, x: f32, baseline_y: f32, px: f32, color: [f32; 4], outline: [f32; 4], outline_width: f32) {
        let half = (px * 0.045).max(0.5);
        self.draw_text_strokes(text, x, baseline_y, px, outline, false, half + outline_width);
        self.draw_text_strokes(text, x, baseline_y, px, color, false, half);
    }

    fn draw_text_strokes(&mut self, text: &str, x: f32, baseline_y: f32, px: f32, color: [f32; 4], top: bool, half: f32) {
        // 文字用内置单线笔画字模绘制：每段笔画画成一个有宽度的线段四边形，
        // 端点各延长半个线宽使转角自然衔接，不使用任何字体文件。
        let Some(white) = self.ui_images.get("ui/white").copied() else { return };
        let base = self.to_ndc();
        let (u0, v0, u1, v1) = (white.uv[0], white.uv[1], white.uv[2], white.uv[3]);
        let unit = px / 6.0;
        let advance = unit * 6.0;
        let mut pen = x;
        let mut quads = std::mem::take(&mut self.text_scratch);
        quads.clear();
        for ch in text.chars() {
            for &(sx0, sy0, sx1, sy1) in Self::glyph_segments(ch) {
                let ax = pen + sx0 as f32 * unit;
                let ay = baseline_y + sy0 as f32 * unit;
                let bx = pen + sx1 as f32 * unit;
                let by = baseline_y + sy1 as f32 * unit;
                let dx = bx - ax;
                let dy = by - ay;
                let len = (dx * dx + dy * dy).sqrt();
                if len < 1e-4 {
                    continue;
                }
                let ux = dx / len;
                let uy = dy / len;
                // 端点延长半个线宽，使相邻笔画在转角处重叠、不出现缺口。
                let (ax, ay, bx, by) = (ax - ux * half, ay - uy * half, bx + ux * half, by + uy * half);
                let (ox, oy) = (-uy * half, ux * half);
                let p1 = base([ax + ox, ay + oy]);
                let p2 = base([ax - ox, ay - oy]);
                let p3 = base([bx - ox, by - oy]);
                let p4 = base([bx + ox, by + oy]);
                for (p, uv) in [(p1, [u0, v0]), (p2, [u0, v1]), (p3, [u1, v1]), (p1, [u0, v0]), (p3, [u1, v1]), (p4, [u1, v0])] {
                    quads.push(NoteVertex { position: p, uv, color });
                }
            }
            // 实心矩形字形（点号等）。
            for &(rx0, ry0, rx1, ry1) in Self::glyph_rects(ch) {
                let x0 = pen + rx0 as f32 * unit;
                let y0 = baseline_y + ry0 as f32 * unit;
                let x1 = pen + rx1 as f32 * unit;
                let y1 = baseline_y + ry1 as f32 * unit;
                let p1 = base([x0, y1]);
                let p2 = base([x1, y1]);
                let p3 = base([x1, y0]);
                let p4 = base([x0, y0]);
                for (p, uv) in [(p1, [u0, v0]), (p2, [u1, v0]), (p3, [u1, v1]), (p1, [u0, v0]), (p3, [u1, v1]), (p4, [u0, v1])] {
                    quads.push(NoteVertex { position: p, uv, color });
                }
            }
            pen += advance;
        }
        if top { self.top_text_vertices.extend_from_slice(&quads); } else { self.text_vertices.extend_from_slice(&quads); }
        self.text_scratch = quads;
    }

    /// 绘制一张打包进文本图集的 UI 图片（在用户空间中按 `center`/`size` 居中），
    /// 用 `color` 着色（简约画面版用它把白色 UI 染成黑色）。
    pub fn draw_ui_image_color(&mut self, key: &str, center: [f32; 2], size: [f32; 2], color: [f32; 4]) {
        let Some(img) = self.ui_images.get(key).copied() else { return };
        let base = self.to_ndc();
        let (hw, hh) = (size[0] / 2.0, size[1] / 2.0);
        let (u0, v0, u1, v1) = (img.uv[0], img.uv[1], img.uv[2], img.uv[3]);
        let tl = base([center[0] - hw, center[1] + hh]);
        let tr = base([center[0] + hw, center[1] + hh]);
        let br = base([center[0] + hw, center[1] - hh]);
        let bl = base([center[0] - hw, center[1] - hh]);
        for (p, uv) in [(tl, [u0, v0]), (tr, [u1, v0]), (br, [u1, v1]), (tl, [u0, v0]), (br, [u1, v1]), (bl, [u0, v1])] {
            self.text_vertices.push(NoteVertex { position: p, uv, color });
        }
    }

    /// 绘制纯色矩形（基于图集内的 1×1 白色块）。
    pub fn draw_rect(&mut self, center: [f32; 2], size: [f32; 2], color: [f32; 4]) {
        self.draw_ui_image_color("ui/white", center, size, color);
    }

    /// 直接以 NDC 坐标绘制纯色矩形（不受坐标缩放影响，用于视口边框等叠加）。
    pub fn draw_rect_ndc(&mut self, center: [f32; 2], size: [f32; 2], color: [f32; 4]) {
        let Some(img) = self.ui_images.get("ui/white").copied() else { return };
        let (hw, hh) = (size[0] / 2.0, size[1] / 2.0);
        let (u0, v0, u1, v1) = (img.uv[0], img.uv[1], img.uv[2], img.uv[3]);
        let tl = [center[0] - hw, center[1] + hh];
        let tr = [center[0] + hw, center[1] + hh];
        let br = [center[0] + hw, center[1] - hh];
        let bl = [center[0] - hw, center[1] - hh];
        for (p, uv) in [(tl, [u0, v0]), (tr, [u1, v0]), (br, [u1, v1]), (tl, [u0, v0]), (br, [u1, v1]), (bl, [u0, v1])] {
            self.text_vertices.push(NoteVertex { position: p, uv, color });
        }
    }

    /// 音符贴图的高宽比（`height / width`），用于按宽度推算高度。
    #[allow(dead_code)]
    pub fn note_aspect(&self, texture: NoteTexture) -> f32 {
        let size = self.note_tex_size[texture.index()];
        size[1] / size[0]
    }

    /// 贴图非透明内容的横向范围占全宽比例。
    #[allow(dead_code)]
    pub fn note_alpha_width(&self, texture: NoteTexture) -> f32 {
        self.note_tex_alpha[texture.index()]
    }

    /// 贴图蓝色主色内容的横向范围占全宽比例（无蓝色时退回 alpha 宽度）。
    #[allow(dead_code)]
    pub fn note_blue_width(&self, texture: NoteTexture) -> f32 {
        self.note_tex_blue[texture.index()]
    }

    pub fn draw_block(&mut self, center: [f32; 2], width: f32, height: f32, angle: f32, color: [f32; 4], phase: f32) {
        let ctm = self.ctm;
        let map = self.to_ndc();
        let (hx, hy) = (width / 2.0, height / 2.0);
        let rad = angle.to_radians();
        // 单位 quad 的局部轴：Unity `eulerAngles.z` 逆时针时，局部 X = (cos, sin)、
        // 局部 Y = (-sin, cos)。`map`（`to_ndc`）再统一做屏幕 y 轴翻转。
        let dir = [rad.cos(), rad.sin()];
        let perp = [-rad.sin(), rad.cos()];
        let corner = |dx: f32, dy: f32| map(ctm.apply([center[0] + dir[0] * dx + perp[0] * dy, center[1] + dir[1] * dx + perp[1] * dy]));
        let a0 = corner(-hx, -hy); let a1 = corner(-hx, hy); let b1 = corner(hx, hy); let b0 = corner(hx, -hy);
        let v = |position: [f32; 2], uv: [f32; 2]| BlockVertex { position, uv, color, phase };
        let bucket = (phase.round().max(0.0) as usize).min(5);
        for (pos, uv) in [(a0, [0.0, 1.0]), (a1, [0.0, 0.0]), (b1, [1.0, 0.0]), (a0, [0.0, 1.0]), (b1, [1.0, 0.0]), (b0, [1.0, 1.0])] {
            self.block_vertices[bucket].push(v(pos, uv));
        }
    }

    pub fn clear(&mut self) { self.lines.clear(); for b in &mut self.block_vertices { b.clear(); } self.note_sprites.clear(); self.text_vertices.clear(); self.top_text_vertices.clear(); }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 { return; }
        self.config.width = width; self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        self.size = [width as f32, height as f32];
        self.render_size = [width as f32, height as f32];
        self.recreate_targets(width, height);
    }

    /// 设定实际渲染/导出尺寸（不改动窗口 surface）。导出时窗口与视频尺寸分离。
    pub fn set_render_size(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 { return; }
        self.render_size = [width as f32, height as f32];
        self.recreate_targets(width, height);
    }

    /// 按给定尺寸重建全部离屏 RT 与相关绑定。
    fn recreate_targets(&mut self, width: u32, height: u32) {
        let mask_size = mask_dimensions(width, height);
        let effect_size = effect_dimensions(width, height);
        let (m_normal, rt_normal) = create_rt_msaa(&self.device, mask_size, "normal", MASK_FORMAT, self.msaa);
        let (m_subtract, rt_subtract) = create_rt_msaa(&self.device, mask_size, "subtract", MASK_FORMAT, self.msaa);
        let (m_disabled_normal, rt_disabled_normal) = create_rt_msaa(&self.device, mask_size, "disabled_normal", MASK2_FORMAT, self.msaa);
        let (m_disabled_subtract, rt_disabled_subtract) = create_rt_msaa(&self.device, mask_size, "disabled_subtract", MASK2_FORMAT, self.msaa);
        let (m_ready_normal, rt_ready_normal) = create_rt_msaa(&self.device, mask_size, "ready_normal", MASK2_FORMAT, self.msaa);
        let (m_ready_subtract, rt_ready_subtract) = create_rt_msaa(&self.device, mask_size, "ready_subtract", MASK2_FORMAT, self.msaa);
        self.rt_normal = rt_normal; self.rt_subtract = rt_subtract; self.rt_disabled_normal = rt_disabled_normal; self.rt_disabled_subtract = rt_disabled_subtract; self.rt_ready_normal = rt_ready_normal; self.rt_ready_subtract = rt_ready_subtract;
        self.mask_msaa = vec![m_normal, m_subtract, m_disabled_normal, m_disabled_subtract, m_ready_normal, m_ready_subtract];
        self.rt_composed_enabled = create_rt_fmt(&self.device, mask_size, "composed_enabled", MASK_FORMAT);
        self.rt_composed_disabled = create_rt(&self.device, mask_size, "composed_disabled");
        self.rt_ready_out = create_rt(&self.device, mask_size, "ready_out");
        self.rt_effect = create_rt(&self.device, effect_size, "effect");
        self.ping_a = create_rt(&self.device, effect_size, "pingA");
        self.ping_b = create_rt(&self.device, effect_size, "pingB");
        let scene_size = scene_dimensions(width, height);
        self.rt_scene = create_rt_fmt(&self.device, scene_size, "scene", self.config.format);
        let (scene_full_msaa, rt_scene_full) = create_rt_msaa(&self.device, [width, height], "scene_full", self.config.format, self.msaa);
        self.scene_full_msaa = scene_full_msaa;
        self.rt_scene_full = rt_scene_full;

        let disp = self.disp_view.clone();
        let spark = self.spark_view.clone();
        let c1 = bg_compose1(&self.device, &self.block_uniform, &self.rt_normal.1, &self.rt_subtract.1, &disp, &self.rt_sampler, &self.disp_sampler);
        let c2 = bg_compose2(&self.device, &self.block_uniform, &self.rt_disabled_normal.1, &self.rt_disabled_subtract.1, &self.rt_sampler);
        let eb = bg_edge(&self.device, &self.block_uniform, &self.rt_composed_enabled.1, &self.rt_composed_enabled.1, &self.rt_sampler);
        self.compose1_bg = c1;
        self.compose2_bg = c2;
        self.edge_bg = eb;
        let weights = glow_weights();
        let inputs = [&self.rt_composed_enabled.1, &self.ping_a.1, &self.ping_b.1, &self.ping_a.1, &self.ping_b.1];
        for (i, w) in weights.iter().enumerate() {
            let first = if i == 0 { 1.0 } else { 0.0 };
            self.queue.write_buffer(&self.glow_configs[i], 0, bytemuck::cast_slice(&[*w, first, 0.0, 0.0]));
            let bg = bg_glow(&self.device, &self.block_uniform, &self.glow_configs[i], inputs[i], &self.rt_composed_enabled.1, &self.rt_sampler);
            self.glow_bgs[i] = bg;
        }
        let gf = bg_glow_final(&self.device, &self.block_uniform, &self.ping_a.1, &self.rt_sampler);
        let db = bg_disabled(&self.device, &self.block_uniform, &self.rt_composed_disabled.1, &disp, &spark, &self.rt_sampler, &self.disp_sampler, &self.spark_sampler);
        let rb = bg_ready(&self.device, &self.block_uniform, &self.rt_ready_normal.1, &self.rt_ready_subtract.1, &self.rt_composed_disabled.1, &self.rt_sampler);
        let rbz = bg_ready(&self.device, &self.block_uniform, &self.rt_ready_normal.1, &self.rt_ready_subtract.1, &self.zero_view, &self.rt_sampler);
        let ab = bg_active(&self.device, &self.block_uniform, &self.rt_composed_enabled.1, &self.rt_effect.1, &self.rt_ready_out.1, &disp, &spark, &self.rt_scene.1, &self.scene_sampler, &self.rt_sampler, &self.disp_sampler, &self.spark_sampler, &self.effect_sampler);
        let abz = bg_active(&self.device, &self.block_uniform, &self.rt_composed_enabled.1, &self.rt_effect.1, &self.zero_view, &disp, &spark, &self.rt_scene.1, &self.scene_sampler, &self.rt_sampler, &self.disp_sampler, &self.spark_sampler, &self.effect_sampler);
        let sb = bg_scene(&self.device, &self.rt_scene_full.1, &self.rt_subtract.1, &self.rt_sampler);
        self.copy_bg = bg_copy(&self.device, &self.rt_scene_full.1, &self.rt_sampler);
        self.glow_final_bg = gf;
        self.disabled_bg = db;
        self.ready_bg = rb;
        self.ready_bg_zero = rbz;
        self.active_bg = ab;
        self.active_bg_zero = abz;
        self.scene_bg = sb;
    }

    fn viewport(&self) -> (f32, f32, f32, f32) {
        let (win_w, win_h) = (self.render_size[0], self.render_size[1]);
        let (design_w, design_h) = (self.design[0], self.design[1]);
        let (mut sx, mut sy) = match self.fit {
            Fit::Stretch => (win_w / design_w, win_h / design_h),
            Fit::Contain => { let s = (win_w / design_w).min(win_h / design_h); (s, s) }
        };
        sx *= self.render_scale;
        sy *= self.render_scale;
        let ox = (win_w - design_w * sx) / 2.0;
        let oy = (win_h - design_h * sy) / 2.0;
        (sx, sy, ox, oy)
    }

    /// 返回「用户坐标 -> NDC」的基础映射：按原点、y 轴方向（y 上时翻转 y）与视口缩放映射。
    /// 不含 `ctm`——变换在 `draw_*` 时已捕获进各图元，绘制时对顶点应用。闭包只捕获副本。
    fn to_ndc(&self) -> impl Fn([f32; 2]) -> [f32; 2] + use<> {
        let origin = self.origin;
        let y_up = self.y_up;
        let size = self.render_size;
        let (sx, sy, ox, oy) = self.viewport();
        move |p: [f32; 2]| {
            let px = ox + (origin[0] + p[0]) * sx;
            let py = oy + (origin[1] + if y_up { -p[1] } else { p[1] }) * sy;
            [px / size[0] * 2.0 - 1.0, 1.0 - py / size[1] * 2.0]
        }
    }

    pub fn render(&mut self) { self.render_impl(); }

    /// 仅用于性能评估：等待队列中所有提交完成。
    pub fn wait_idle(&self) {
        let _ = self.device.poll(wgpu::PollType::Wait { submission_index: None, timeout: None });
    }

    /// 取一帧播放目标：`present=true` 时获取交换链图像，否则用离屏纹理。
    pub fn acquire_play_target(&mut self, present: bool) -> Option<PlayTarget> {
        if present {
            match self.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => {
                    let view = f.texture.create_view(&wgpu::TextureViewDescriptor::default());
                    Some(PlayTarget { view, surface: Some(f) })
                }
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    self.surface.configure(&self.device, &self.config);
                    None
                }
                wgpu::CurrentSurfaceTexture::Timeout
                | wgpu::CurrentSurfaceTexture::Occluded
                | wgpu::CurrentSurfaceTexture::Validation => None,
            }
        } else {
            let size = [self.size[0] as u32, self.size[1] as u32];
            if self.play_rt.is_none() || self.play_size != size {
                let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("play offscreen"),
                    size: wgpu::Extent3d { width: size[0].max(1), height: size[1].max(1), depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.config.format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                });
                let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
                self.play_rt = Some((tex, view));
                self.play_size = size;
            }
            let view = self.play_rt.as_ref().unwrap().1.clone();
            Some(PlayTarget { view, surface: None })
        }
    }

    /// 批处理用的命令编码器。
    pub fn make_encoder(&self) -> wgpu::CommandEncoder {
        self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("play batch") })
    }

    /// 把当前帧的顶点/Uniform/文本写入指定环形槽，返回 `(块顶点数, 线段顶点数)`。
    pub fn prepare_slot(&mut self, slot: usize) -> (u32, u32) {
        self.prepare_frame(slot)
    }

    /// 把指定槽的绘制命令编码到 `encoder`，最终写入 `view`。
    pub fn record_slot(&self, encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView, slot: usize, block_count: u32, line_count: u32) {
        self.encode_scene(encoder, view, block_count, line_count, slot);
    }

    /// 提交一批帧。
    pub fn submit_batch(&self, encoder: wgpu::CommandEncoder) -> wgpu::SubmissionIndex {
        self.queue.submit(std::iter::once(encoder.finish()))
    }

    /// 呈现交换链帧（离屏目标什么也不做）。
    pub fn present_target(&self, target: PlayTarget) {
        if let Some(frame) = target.surface {
            self.queue.present(frame);
        }
    }

    /// 等待指定提交完成（用于环形槽复用）。
    pub fn wait_submission(&self, sub: wgpu::SubmissionIndex) {
        let _ = self.device.poll(wgpu::PollType::Wait { submission_index: Some(sub), timeout: None });
    }

    /// 非阻塞回收已完成的提交。
    pub fn reap(&self) {
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    /// 按帧数推进 fps 统计（批处理时一次提交多帧）。
    pub fn tick_frames(&mut self, n: u32) {
        for _ in 0..n {
            self.fps.tick();
        }
    }

    /// 仅用于性能评估：渲染到离屏纹理并等待 GPU 完成，不做 surface acquire/present。
    pub fn render_offscreen(&mut self) {
        let (block_count, line_count) = self.prepare_frame(0);
        self.ensure_export();
        let view = self.export_rt.as_ref().unwrap().1.clone();
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("bench") });
        self.encode_scene(&mut encoder, &view, block_count, line_count, 0);
        let sub = self.queue.submit(std::iter::once(encoder.finish()));
        // 流水线模式：不逐帧等待 GPU；偶尔非阻塞 poll 回收已完成提交。
        let _ = sub;
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    fn render_impl(&mut self) {
        let t0 = Instant::now();
        self.fps.tick();
        let (block_count, line_count) = self.prepare_frame(0);
        let t1 = Instant::now();
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => { self.surface.configure(&self.device, &self.config); return; }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded | wgpu::CurrentSurfaceTexture::Validation => return,
        };
        let t2 = Instant::now();
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        self.encode_scene(&mut encoder, &view, block_count, line_count, 0);
        let t3 = Instant::now();
        let cmd = encoder.finish();
        let t4 = Instant::now();
        self.queue.submit(std::iter::once(cmd));
        let t5 = Instant::now();
        self.queue.present(frame);
        let t6 = Instant::now();
        self.stat_prepare_ms += (t1 - t0).as_secs_f64() * 1000.0;
        self.stat_acquire_ms += (t2 - t1).as_secs_f64() * 1000.0;
        self.stat_encode_ms += (t3 - t2).as_secs_f64() * 1000.0;
        self.stat_finish_ms += (t4 - t3).as_secs_f64() * 1000.0;
        self.stat_submit_ms += (t5 - t4).as_secs_f64() * 1000.0;
        self.stat_present_ms += (t6 - t5).as_secs_f64() * 1000.0;
    }

    /// 构建本帧全部顶点/贴图上传，返回 `(块顶点数, 线段顶点数)`。
    fn prepare_frame(&mut self, slot: usize) -> (u32, u32) {
        let base = self.to_ndc();

        self.vertices.clear();
        for d in &self.lines {
            let l = d.line;
            let corners = line::corners(l.center, l.length, l.angle, l.width);
            let c0 = base(d.transform.apply(corners[0])); let c1 = base(d.transform.apply(corners[1])); let c2 = base(d.transform.apply(corners[2])); let c3 = base(d.transform.apply(corners[3]));
            let (mut min_x, mut max_x) = (c0[0], c0[0]); let (mut min_y, mut max_y) = (c0[1], c0[1]);
            for p in [c1, c2, c3] { min_x = min_x.min(p[0]); max_x = max_x.max(p[0]); min_y = min_y.min(p[1]); max_y = max_y.max(p[1]); }
            if max_x < -1.0 || min_x > 1.0 || max_y < -1.0 || min_y > 1.0 { continue; }
            let color = l.color;
            for p in [c0, c1, c2, c0, c2, c3] { self.vertices.push(Vertex { position: p, color }); }
        }

        // 音符：按贴图分组生成顶点，记录每张贴图的连续绘制区间，避免逐个音符切换 bind group。
        self.note_vertices.clear();
        self.note_draws.clear();
        if !self.note_sprites.is_empty() {
            self.note_order.clear();
            self.note_order.extend(0..self.note_sprites.len());
            self.note_order
                .sort_by_key(|&i| (self.note_sprites[i].layer, self.note_sprites[i].texture));
            for &i in &self.note_order {
                let s = self.note_sprites[i];
                let start = self.note_vertices.len() as u32;
                let (hw, hh) = (s.width / 2.0, s.height / 2.0);
                let dir = [s.angle.cos(), s.angle.sin()];
                let perp = [-dir[1], dir[0]];
                let corner = |dx: f32, dy: f32| base(s.transform.apply([s.center[0] + dir[0] * dx + perp[0] * dy, s.center[1] + dir[1] * dx + perp[1] * dy]));
                let a0 = corner(-hw, -hh); let a1 = corner(-hw, hh); let b1 = corner(hw, hh); let b0 = corner(hw, -hh);
                let v = |position: [f32; 2], uv: [f32; 2]| NoteVertex { position, uv, color: s.color };
                let (u0, u1) = (s.uv_x[0], s.uv_x[1]);
                let (v0, v1) = (s.uv_y[0], s.uv_y[1]);
                for (pos, uv) in [(a0, [u0, v1]), (a1, [u0, v0]), (b1, [u1, v0]), (a0, [u0, v1]), (b1, [u1, v0]), (b0, [u1, v1])] {
                    self.note_vertices.push(v(pos, uv));
                }
                match self.note_draws.last_mut() {
                    Some((t, _, count)) if *t == s.texture => *count += 6,
                    _ => self.note_draws.push((s.texture, start, 6)),
                }
            }
            self.ensure_note_capacity(self.note_vertices.len());
            let off = slot_off(slot, self.note_capacity, std::mem::size_of::<NoteVertex>());
            self.queue.write_buffer(&self.note_buffer, off, bytemuck::cast_slice(&self.note_vertices));
        }

        let line_count = self.vertices.len() as u32;
        if line_count > 0 {
            self.ensure_vertex_capacity(self.vertices.len());
            let off = slot_off(slot, self.vertex_capacity, std::mem::size_of::<Vertex>());
            self.queue.write_buffer(&self.vertex_buffer, off, bytemuck::cast_slice(&self.vertices));
        }

        let block_count: u32 = self.block_vertices.iter().map(|b| b.len() as u32).sum();
        if block_count > 0 {
            self.ensure_block_capacity(block_count as usize);
            let mut byte_offset = slot_off(slot, self.block_capacity, std::mem::size_of::<BlockVertex>());
            for bucket in &self.block_vertices {
                if bucket.is_empty() { continue; }
                self.queue.write_buffer(&self.block_vertex_buffer, byte_offset, bytemuck::cast_slice(bucket));
                byte_offset += std::mem::size_of_val(bucket.as_slice()) as u64;
            }
            let rw = self.render_size[0] as u32;
            let rh = self.render_size[1] as u32;
            let ew = (rw / EFFECT_DOWNSCALE).max(1);
            let eh = (rh / EFFECT_DOWNSCALE).max(1);
            let uniform = BlockUniform {
                fill: [0.713, 0.235, 0.235, 0.667],
                edge: [1.0, 0.330, 0.330, 0.80],
                glow: [1.0, 0.179, 0.179, 0.80],
                params: [self.block_time, 0.667, 0.411, 6.0],
                displace: [1.5, 0.15, 0.7071, 0.7071],
                texel: [1.0 / ew as f32, 1.0 / eh as f32, ew as f32, eh as f32],
                dis_fill: [0.497, 0.138, 0.138, 0.40],
                spark: [1.0, 0.285, 0.285, 5.69],
                spark2: [2.39, 0.20, 37.9, 0.12],   // _SparkDisplaceIntensity, _SparkHueShiftAmount, _ShineSpeed, _ShineBrightness
                st_spark: [3.0, 1.2, 0.0, 0.0],
                displace_compose: [2.59, 0.10, 0.5, 0.5],
                st_compose: [2.13, 1.02, 0.0, 0.0],
                st_active: [0.80, 0.30, 0.0, 0.0],
                screen: [self.render_size[0], self.render_size[1], 1.0 / self.render_size[0], 1.0 / self.render_size[1]],
                blend: [0.09, 0.12, 0.0, 0.0],
                dis_spark: [0.311, 0.078, 0.078, 3.5],
                dis_params: [0.30, 2.29, 0.0, 0.0],
                st_disabled: [0.50, 0.20, 0.0, 0.0],
            };
            self.queue.write_buffer(&self.block_uniform, slot as u64 * BLOCK_UNIFORM_STRIDE, bytemuck::bytes_of(&uniform));
        }

        self.upload_text(slot);
        (block_count, line_count)
    }

    /// 上传文本图集（有变化时）与文本顶点。
    fn upload_text(&mut self, slot: usize) {
        if self.atlas_dirty {
            self.queue.write_texture(
                self.text_atlas_tex.as_image_copy(),
                &self.atlas_data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * TEXT_ATLAS_SIZE), rows_per_image: Some(TEXT_ATLAS_SIZE) },
                wgpu::Extent3d { width: TEXT_ATLAS_SIZE, height: TEXT_ATLAS_SIZE, depth_or_array_layers: 1 },
            );
            self.atlas_dirty = false;
        }
        if !self.text_vertices.is_empty() {
            self.ensure_text_capacity(self.text_vertices.len());
            let off = slot_off(slot, self.text_capacity, std::mem::size_of::<NoteVertex>());
            self.queue.write_buffer(&self.text_buffer, off, bytemuck::cast_slice(&self.text_vertices));
        }
        if !self.top_text_vertices.is_empty() {
            self.ensure_top_text_capacity(self.top_text_vertices.len());
            let off = slot_off(slot, self.top_text_capacity, std::mem::size_of::<NoteVertex>());
            self.queue.write_buffer(&self.top_text_buffer, off, bytemuck::cast_slice(&self.top_text_vertices));
        }
    }

    fn ensure_vertex_capacity(&mut self, needed: usize) { if needed <= self.vertex_capacity { return; } let c = needed.next_power_of_two(); self.vertex_buffer = create_vertex_buffer(&self.device, c * PLAY_SLOTS); self.vertex_capacity = c; }
    fn ensure_block_capacity(&mut self, needed: usize) { if needed <= self.block_capacity { return; } let c = needed.next_power_of_two(); self.block_vertex_buffer = create_block_vertex_buffer(&self.device, c * PLAY_SLOTS); self.block_capacity = c; }
    fn ensure_note_capacity(&mut self, needed: usize) { if needed <= self.note_capacity { return; } let c = needed.next_power_of_two(); self.note_buffer = create_note_vertex_buffer(&self.device, c * PLAY_SLOTS); self.note_capacity = c; }
    fn ensure_text_capacity(&mut self, needed: usize) { if needed <= self.text_capacity { return; } let c = needed.next_power_of_two(); self.text_buffer = create_note_vertex_buffer(&self.device, c * PLAY_SLOTS); self.text_capacity = c; }
    fn ensure_top_text_capacity(&mut self, needed: usize) { if needed <= self.top_text_capacity { return; } let c = needed.next_power_of_two(); self.top_text_buffer = create_note_vertex_buffer(&self.device, c * PLAY_SLOTS); self.top_text_capacity = c; }

    /// 各 phase 在块顶点缓冲中的 `[start, end)`（按 phase 顺序连续写入）。
    fn block_phase_ranges(&self) -> [(u32, u32); 6] {
        let mut ranges = [(0u32, 0u32); 6];
        let mut acc = 0u32;
        for (i, bucket) in self.block_vertices.iter().enumerate() {
            let len = bucket.len() as u32;
            ranges[i] = (acc, acc + len);
            acc += len;
        }
        ranges
    }

    fn encode_scene(&self, encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView, block_count: u32, line_count: u32, slot: usize) {
        // 本槽在环形缓冲中的偏移。
        let voff = slot_off(slot, self.vertex_capacity, std::mem::size_of::<Vertex>());
        let noff = slot_off(slot, self.note_capacity, std::mem::size_of::<NoteVertex>());
        let boff = slot_off(slot, self.block_capacity, std::mem::size_of::<BlockVertex>());
        let toff = slot_off(slot, self.text_capacity, std::mem::size_of::<NoteVertex>());
        let ttoff = slot_off(slot, self.top_text_capacity, std::mem::size_of::<NoteVertex>());
        let uoff = (slot as u64 * BLOCK_UNIFORM_STRIDE) as u32;
        let sk = |b: u32| self.debug_skip & b != 0;
        // 各阶段是否有块，用于跳过无意义的重型 pass。
        let ranges = self.block_phase_ranges();
        let has = |i: usize| ranges[i].1 > ranges[i].0;
        let enabled = has(0) || has(1);
        let ready = has(4) || has(5);
        // ready 阶段会同时写入 disabled RT，故 disabled 内容还包含 ready。
        let disabled = has(2) || has(3) || ready;
        // compose2 / ready 只在真的有对应阶段几何时执行；对应 RT 会被 sprite pass 先清空。
        let need_disabled = disabled;
        let need_ready = ready;

        if block_count > 0 {
            // 6 张遮罩：普通块用 BlockSprite，减块用 SubtractBlockBlender（逐 quad）
            let targets = [&self.rt_normal.1, &self.rt_subtract.1, &self.rt_disabled_normal.1, &self.rt_disabled_subtract.1, &self.rt_ready_normal.1, &self.rt_ready_subtract.1];
            // 管线与目标格式一一对应：rt_normal/subtract 为 R8，其余遮罩为 RG16（Rg8）。
            let pipes = [&self.sprite_pipeline, &self.subtract_pipeline, &self.sprite_pipeline_rg8, &self.subtract_pipeline_rg8, &self.sprite_pipeline_rg8, &self.subtract_pipeline_rg8];
            // ready 阶段同时写入 merged（disabled_*）与 ready_* 两张
            let extra = [(4usize, 2usize), (5usize, 3usize)];
            if !sk(1) {
                if enabled {
                    // 普通块与减块遮罩合并到一次 pass（两个 R8 目标，各自 write mask）。
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("sprite_mrt"),
                        color_attachments: &[
                            Some(wgpu::RenderPassColorAttachment { view: &self.mask_msaa[0].1, depth_slice: None, resolve_target: if self.msaa > 1 { Some(&self.rt_normal.1) } else { None }, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } }),
                            Some(wgpu::RenderPassColorAttachment { view: &self.mask_msaa[1].1, depth_slice: None, resolve_target: if self.msaa > 1 { Some(&self.rt_subtract.1) } else { None }, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } }),
                        ],
                        ..Default::default()
                    });
                    pass.set_vertex_buffer(0, self.block_vertex_buffer.slice(boff..));
                    pass.set_pipeline(&self.sprite_mrt_pipeline);
                    pass.set_bind_group(0, &self.sprite_bg, &[uoff]);
                    if ranges[0].1 > ranges[0].0 { pass.draw(ranges[0].0..ranges[0].1, 0..1); }
                    pass.set_pipeline(&self.subtract_mrt_pipeline);
                    pass.set_bind_group(0, &self.sprite_bg, &[uoff]);
                    if ranges[1].1 > ranges[1].0 { pass.draw(ranges[1].0..ranges[1].1, 0..1); }
                }
                for (i, target) in targets.iter().enumerate().skip(2) {
                    let needed = match i {
                        2 | 3 => need_disabled,
                        4 | 5 => need_ready,
                        _ => false,
                    };
                    if !needed { continue; }
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("sprite"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &self.mask_msaa[i].1, depth_slice: None, resolve_target: if self.msaa > 1 { Some(target) } else { None }, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } })],
                        ..Default::default()
                    });
                    // merged 额外接收对应的 ready 阶段
                    let mut draw_ranges = [ranges[i], (0u32, 0u32), (0u32, 0u32)];
                    let mut nr = 1usize;
                    for (r, m) in extra {
                        if m == i {
                            draw_ranges[nr] = ranges[r];
                            nr += 1;
                        }
                    }
                    pass.set_pipeline(pipes[i]);
                    pass.set_bind_group(0, &self.sprite_bg, &[uoff]);
                    pass.set_vertex_buffer(0, self.block_vertex_buffer.slice(boff..));
                    for r in &draw_ranges[..nr] { if r.1 > r.0 { pass.draw(r.0..r.1, 0..1); } }
                }
            }

            // compose1 / compose2
            if enabled && !sk(2) {
                self.fullscreen_pass(encoder, &self.rt_composed_enabled.1, &self.compose1_pipeline, &self.compose1_bg, &[uoff]);
            }
            if need_disabled {
                self.fullscreen_pass(encoder, &self.rt_composed_disabled.1, &self.compose2_pipeline, &self.compose2_bg, &[uoff]);
            }
            // Unlit/ReadyBlock：纯预备遮罩 + 禁用合成 -> 呼吸脉冲（rt_ready_out）
            if need_ready {
                let bg = if need_disabled { &self.ready_bg } else { &self.ready_bg_zero };
                self.fullscreen_pass(encoder, &self.rt_ready_out.1, &self.ready_pipeline, bg, &[uoff]);
            }
            if enabled {
                let edge_on = !sk(4);
                let glow_on = !sk(8);
                if edge_on && glow_on {
                    // 合并：一次写 effect(R) 与 pingA（glow 第一轮）。
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("edge_glow0"),
                        color_attachments: &[
                            Some(wgpu::RenderPassColorAttachment { view: &self.rt_effect.1, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } }),
                            Some(wgpu::RenderPassColorAttachment { view: &self.ping_a.1, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } }),
                        ],
                        ..Default::default()
                    });
                    pass.set_pipeline(&self.edge_glow0_pipeline);
                    pass.set_bind_group(0, &self.glow_bgs[0], &[uoff]);
                    pass.draw(0..3, 0..1);
                } else if edge_on {
                    self.fullscreen_pass(encoder, &self.rt_effect.1, &self.edge_pipeline, &self.edge_bg, &[uoff]);
                }
                if glow_on {
                    let outputs = [&self.ping_a.1, &self.ping_b.1, &self.ping_a.1, &self.ping_b.1, &self.ping_a.1];
                    let start = if edge_on { 1 } else { 0 };
                    for i in start..self.glow_bgs.len() {
                        self.fullscreen_pass(encoder, outputs[i], &self.glow_pipeline, &self.glow_bgs[i], &[uoff]);
                    }
                }
                // 末轮只写 effect.G（保留 effect.R 的边缘），故必须 load 而非 clear
                if !sk(16) {
                    self.fullscreen_pass_load(encoder, &self.rt_effect.1, &self.glow_final_pipeline, &self.glow_final_bg, &[uoff]);
                }
            }
        }

        // 1) 背景 + 压暗 + 判定线 + DisabledBlock：一次 4×MSAA 渲染到 scene_full_msaa，
        //    resolve 到 scene_full（= CameraTarget 内容），供 active 的 `_SceneColor`。
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("scene_msaa"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &self.scene_full_msaa.1, depth_slice: None, resolve_target: if self.msaa > 1 { Some(&self.rt_scene_full.1) } else { None }, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }), store: wgpu::StoreOp::Store } })],
                ..Default::default()
            });
            // 背景（IllustrationBlur）+ 两层黑色压暗
            pass.set_pipeline(&self.overlay_pipeline);
            pass.set_bind_group(0, &self.bg_bg, &[]);
            pass.draw(0..3, 0..1);
            pass.set_bind_group(0, &self.overlay_bg_a, &[]);
            pass.draw(0..3, 0..1);
            pass.set_bind_group(0, &self.overlay_bg_b, &[]);
            pass.draw(0..3, 0..1);
            if line_count > 0 {
                pass.set_pipeline(&self.pipeline);
                pass.set_vertex_buffer(0, self.vertex_buffer.slice(voff..));
                pass.draw(0..line_count, 0..1);
            }
            // 音符（在判定线之上、DisabledBlock 之下）
            if !self.note_draws.is_empty() {
                pass.set_pipeline(&self.note_pipeline);
                pass.set_vertex_buffer(0, self.note_buffer.slice(noff..));
                for &(tex, start, count) in &self.note_draws {
                    pass.set_bind_group(0, &self.note_bind_groups[tex], &[]);
                    pass.draw(start..start + count, 0..1);
                }
            }
            if disabled {
                pass.set_pipeline(&self.disabled_pipeline);
                pass.set_bind_group(0, &self.disabled_bg, &[uoff]);
                pass.draw(0..3, 0..1);
            }
        }
        // 1.5) HUD（暂停/连击/分数/进度）：在场景快照之前绘制，故会被 active 块通过
        //      `_SceneColor` 与覆盖影响；水印不在此列（见步骤 3.5）。
        if !self.text_vertices.is_empty() {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("hud_under_blocks"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &self.rt_scene_full.1, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store } })],
                ..Default::default()
            });
            pass.set_pipeline(&self.text_pipeline);
            pass.set_bind_group(0, &self.text_bg, &[]);
            pass.set_vertex_buffer(0, self.text_buffer.slice(toff..));
            pass.draw(0..self.text_vertices.len() as u32, 0..1);
        }
        // 2) Blit(CameraTarget -> sceneColorRT)：由 scene pass 同时把生效减块从场景色中
        //    扣除（等价 `SubtractBlockPostProcessor`），供 ActiveBlock 的 `_SceneColor`。
        if enabled && !sk(32) {
            self.fullscreen_pass(encoder, &self.rt_scene.1, &self.scene_pipeline, &self.scene_bg, &[]);
        }
        // 3) ActiveBlock 预乘覆盖到 scene_full（此时 `_SceneColor` 已就绪）
        if enabled && !sk(64) {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("active"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &self.rt_scene_full.1, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store } })],
                ..Default::default()
            });
            pass.set_pipeline(&self.active_pipeline);
            let bg = if ready { &self.active_bg } else { &self.active_bg_zero };
            pass.set_bind_group(0, bg, &[uoff]);
            pass.draw(0..3, 0..1);
        }
        // 3.5) 水印并入最终拷贝 pass（拷贝是恒等 REPLACE，之后叠文字与先画进 scene_full 再拷贝一致）。
        // 4) 合成结果拷贝到目标（交换链或离屏导出纹理），并在同一 pass 叠加最上层水印。
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("present"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } })],
                ..Default::default()
            });
            pass.set_pipeline(&self.copy_pipeline);
            pass.set_bind_group(0, &self.copy_bg, &[]);
            pass.draw(0..3, 0..1);
            if !self.top_text_vertices.is_empty() {
                pass.set_pipeline(&self.text_pipeline);
                pass.set_bind_group(0, &self.text_bg, &[]);
                pass.set_vertex_buffer(0, self.top_text_buffer.slice(ttoff..));
                pass.draw(0..self.top_text_vertices.len() as u32, 0..1);
            }
        }
    }

    /// 渲染一帧到离屏导出纹理并拷贝到第 `slot` 个回读缓冲（供视频导出），不触碰窗口交换链。
    /// 只提交、不等待，返回提交序号；由写盘线程 `map` 后直接写管道（零拷贝）。
    pub fn render_export(&mut self, slot: usize) -> wgpu::SubmissionIndex {
        let t0 = Instant::now();
        let (block_count, line_count) = self.prepare_frame(0);
        let t1 = Instant::now();
        self.ensure_export();
        let (tex, view) = self.export_rt.clone().unwrap();
        let [w, h] = self.export_size;
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("export") });
        self.encode_scene(&mut encoder, &view, block_count, line_count, 0);
        let t2 = Instant::now();
        encoder.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: self.export_buffers[slot].as_ref().unwrap(),
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(self.export_padded_bytes_per_row), rows_per_image: Some(h) },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        let t2a = Instant::now();
        let cmd = encoder.finish();
        let t2b = Instant::now();
        let idx = self.queue.submit(std::iter::once(cmd));
        let t3 = Instant::now();
        self.stat_prepare_ms += (t1 - t0).as_secs_f64() * 1000.0;
        self.stat_encode_ms += (t2 - t1).as_secs_f64() * 1000.0;
        self.stat_copycmd_ms += (t2a - t2).as_secs_f64() * 1000.0;
        self.stat_finish_ms += (t2b - t2a).as_secs_f64() * 1000.0;
        self.stat_submit_ms += (t3 - t2b).as_secs_f64() * 1000.0;
        idx
    }

    /// 准备导出回读资源（需先 `set_render_size`），返回可跨线程使用的句柄。
    pub fn export_targets(&mut self) -> ExportTargets {
        self.ensure_export();
        ExportTargets {
            device: self.device.clone(),
            queue: self.queue.clone(),
            buffers: self
                .export_buffers
                .iter()
                .map(|b| b.as_ref().unwrap().clone())
                .collect(),
            padded_bytes_per_row: self.export_padded_bytes_per_row,
            height: self.export_size[1],
        }
    }

    /// 确保离屏导出纹理/回读缓冲与当前尺寸一致。
    fn ensure_export(&mut self) {
        let (w, h) = ((self.render_size[0] as u32).max(1), (self.render_size[1] as u32).max(1));
        if self.export_rt.is_some() && self.export_size == [w, h] { return; }
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("export"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
            format: self.config.format, usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC, view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let padded = ((w * 4 + wgpu::COPY_BYTES_PER_ROW_ALIGNMENT - 1) / wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let make = |label: &str| self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label), size: padded as u64 * h as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
        });
        self.export_rt = Some((tex, view));
        self.export_buffers = std::array::from_fn(|i| Some(make(&format!("export readback {i}"))));
        self.export_padded_bytes_per_row = padded;
        self.export_size = [w, h];
    }

    /// 导出期间在窗口上显示进度。直接以窗口尺寸绘制，避免被拉伸。
    pub fn present_progress(&mut self, title: &str, lines: &[String], pct: f32) {
        self.text_vertices.clear();
        // 临时切到「窗口尺寸、1:1」的坐标系来排版进度。
        let saved = (self.render_size, self.design, self.fit, self.origin, self.y_up, self.render_scale);
        let (w, h) = (self.size[0], self.size[1]);
        self.render_size = [w, h];
        self.design = [w, h];
        self.fit = Fit::Stretch;
        self.origin = [w / 2.0, h / 2.0];
        self.y_up = true;
        self.render_scale = 1.0;

        let fg = [0.92, 0.92, 0.92, 1.0];
        let green = [0.30, 0.85, 0.42, 1.0]; // 绿色进度填充
        let p = pct.clamp(0.0, 1.0);
        let s = (w / 960.0).min(h / 540.0).max(0.6);
        let px = 40.0 * s;

        // 全部文本同一字号、同一颜色（不区分标题/正文）。
        let mut items: Vec<String> = Vec::with_capacity(lines.len() + 2);
        items.push(title.to_string());
        items.extend(lines.iter().cloned());
        items.push(format!("{:.1}%", p * 100.0));
        let mut y = h / 2.0 - 46.0 * s;
        for it in &items {
            let tw = self.measure_text(it, px);
            self.draw_text(it, -tw / 2.0, y, px, fg);
            y -= px * 1.6;
        }

        // 进度条：白色边框 + 深槽 + 绿色填充。
        let bw = w * 0.86;
        let bh = 40.0 * s;
        let bx = -bw / 2.0;
        let by = -h / 2.0 + 92.0 * s;
        self.draw_rect([0.0, by], [bw + 8.0 * s, bh + 8.0 * s], [0.95, 0.95, 0.95, 1.0]);
        self.draw_rect([0.0, by], [bw, bh], [0.06, 0.07, 0.07, 1.0]);
        if p > 0.0 {
            self.draw_rect([bx + bw * p / 2.0, by], [bw * p, bh], green);
        }
        self.upload_text(0);
        // 还原渲染坐标系。
        (self.render_size, self.design, self.fit, self.origin, self.y_up, self.render_scale) = saved;

        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => { self.surface.configure(&self.device, &self.config); return; }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded | wgpu::CurrentSurfaceTexture::Validation => return,
        };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("progress") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("progress"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.04, g: 0.05, b: 0.07, a: 1.0 }), store: wgpu::StoreOp::Store } })],
                ..Default::default()
            });
            if !self.text_vertices.is_empty() {
                pass.set_pipeline(&self.text_pipeline);
                pass.set_bind_group(0, &self.text_bg, &[]);
                pass.set_vertex_buffer(0, self.text_buffer.slice(..));
                pass.draw(0..self.text_vertices.len() as u32, 0..1);
            }
        }
        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(frame);
    }

    fn fullscreen_pass(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView, pipeline: &wgpu::RenderPipeline, bg: &wgpu::BindGroup, offsets: &[u32]) {
        self.fullscreen_pass_op(encoder, target, pipeline, bg, offsets, wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT));
    }

    fn fullscreen_pass_load(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView, pipeline: &wgpu::RenderPipeline, bg: &wgpu::BindGroup, offsets: &[u32]) {
        self.fullscreen_pass_op(encoder, target, pipeline, bg, offsets, wgpu::LoadOp::Load);
    }

    fn fullscreen_pass_op(&self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView, pipeline: &wgpu::RenderPipeline, bg: &wgpu::BindGroup, offsets: &[u32], load: wgpu::LoadOp<wgpu::Color>) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fullscreen"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: target, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load, store: wgpu::StoreOp::Store } })],
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bg, offsets);
        pass.draw(0..3, 0..1);
    }
}

// ---- 辅助 ----

/// 文本图集货架式打包：返回左上角，并推进游标 `(x, y, 行高)`。
fn atlas_pack(cursor: &mut (u32, u32, u32), w: u32, h: u32) -> (u32, u32) {
    let (mut x, mut y, mut row_h) = *cursor;
    if x + w > TEXT_ATLAS_SIZE { x = 0; y += row_h; row_h = 0; }
    if y + h > TEXT_ATLAS_SIZE { panic!("文本图集已满"); }
    let pos = (x, y);
    x += w;
    row_h = row_h.max(h);
    *cursor = (x, y, row_h);
    pos
}

/// 把一张 RGBA 图片写入图集数据（不处理 alpha 预乘）。
fn atlas_blit(data: &mut [u8], x: u32, y: u32, img: &image::RgbaImage) {
    let (w, h) = (img.width(), img.height());
    for yy in 0..h {
        for xx in 0..w {
            let px = img.get_pixel(xx, yy).0;
            let idx = (((y + yy) * TEXT_ATLAS_SIZE + (x + xx)) * 4) as usize;
            data[idx..idx + 4].copy_from_slice(&px);
        }
    }
}

fn glow_weights() -> Vec<f32> {
    let mut sum = 0.0f32;
    for i in 1..=GLOW_RADIUS { sum += (i as f32).powf(GLOW_FALLOFF); }
    let mut w = Vec::new();
    for p in 0..GLOW_RADIUS {
        let v = ((GLOW_RADIUS - p) as f32).powf(GLOW_FALLOFF) / sum;
        if v < GLOW_THRESHOLD { break; }
        w.push(v);
    }
    w
}

struct LoadedTexture { view: wgpu::TextureView, size: [u32; 2], alpha_width: f32, blue_width: f32 }

/// 加载内嵌资源（键相对 `assets/`、正斜杠）为贴图。
fn load_texture(device: &wgpu::Device, queue: &wgpu::Queue, key: &str, srgb: bool) -> LoadedTexture {
    load_texture_tinted(device, queue, key, srgb, None)
}

/// 同 [`load_texture`]，但可把像素 RGB 统一替换为 `tint`（保留 alpha），用于把打击特效
/// 贴图染成金色（参考 CHCAT_Phi 的 `applyGoldenEffect`）。
fn load_texture_tinted(device: &wgpu::Device, queue: &wgpu::Queue, key: &str, srgb: bool, tint: Option<[u8; 3]>) -> LoadedTexture {
    load_texture_bytes(device, queue, key, crate::embedded::expect(key), srgb, tint)
}

/// 从磁盘文件加载贴图（背景图随谱面提供，不内嵌）。
fn load_texture_file(device: &wgpu::Device, queue: &wgpu::Queue, path: &str, srgb: bool) -> LoadedTexture {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("读取贴图 {path} 失败: {e}"));
    load_texture_bytes(device, queue, path, &bytes, srgb, None)
}

/// 从内存字节解码并创建贴图。
fn load_texture_bytes(device: &wgpu::Device, queue: &wgpu::Queue, label: &str, bytes: &[u8], srgb: bool, tint: Option<[u8; 3]>) -> LoadedTexture {
    let dyn_image = image::load_from_memory(bytes).unwrap_or_else(|e| panic!("解码贴图 {label} 失败: {e}"));
    let (width, height) = (dyn_image.width(), dyn_image.height());
    let mut data = dyn_image.to_rgba8();
    if let Some([r, g, b]) = tint {
        for px in data.pixels_mut() {
            px[0] = r;
            px[1] = g;
            px[2] = b;
        }
    }
    // 贴图左右往往有透明留白。`alpha_width` 为非透明内容的横向范围；
    // `blue_width` 为「蓝色主色（B 明显大于 R、G）」内容的横向范围（排除 HL 的黄色辉光），
    // 供 Hold 头/尾按颜色与主体对齐。
    let mut vmin = width;
    let mut vmax = 0u32;
    let mut bmin = width;
    let mut bmax = 0u32;
    for x in 0..width {
        for y in 0..height {
            let px = data.get_pixel(x, y);
            if px[3] > 8 {
                if x < vmin { vmin = x; }
                if x > vmax { vmax = x; }
                if px[2] > px[0].saturating_add(24) && px[2] > px[1] {
                    if x < bmin { bmin = x; }
                    if x > bmax { bmax = x; }
                }
                break;
            }
        }
    }
    let ratio = |lo: u32, hi: u32| if hi >= lo && lo < width { (hi - lo + 1) as f32 / width as f32 } else { 0.0 };
    let alpha_width = ratio(vmin, vmax).max(0.01);
    let blue = ratio(bmin, bmax);
    let blue_width = if blue > 0.0 { blue } else { alpha_width };
    let format = if srgb { wgpu::TextureFormat::Rgba8UnormSrgb } else { wgpu::TextureFormat::Rgba8Unorm };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label), size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 }, mip_level_count: 1, sample_count: 1,
        dimension: wgpu::TextureDimension::D2, format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST, view_formats: &[],
    });
    queue.write_texture(texture.as_image_copy(), data.as_raw().as_slice(), wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * width), rows_per_image: Some(height) }, wgpu::Extent3d { width, height, depth_or_array_layers: 1 });
    LoadedTexture { view: texture.create_view(&wgpu::TextureViewDescriptor::default()), size: [width, height], alpha_width, blue_width }
}

fn solid_texture(device: &wgpu::Device, queue: &wgpu::Queue, rgba: [u8; 4]) -> wgpu::TextureView {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("solid"), size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 }, mip_level_count: 1, sample_count: 1,
        dimension: wgpu::TextureDimension::D2, format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST, view_formats: &[],
    });
    queue.write_texture(texture.as_image_copy(), &rgba, wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: Some(1) }, wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 });
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

/// 贴图导入设置的 Wrap/Filter（`materials.md`）：全部 Point；Block=Clamp，BlockNoise1=Mirror，PointNoise=Repeat，RT=Repeat。
fn make_sampler(device: &wgpu::Device, label: &str, address: wgpu::AddressMode) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some(label),
        address_mode_u: address, address_mode_v: address, address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Nearest, min_filter: wgpu::FilterMode::Nearest, mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        ..Default::default()
    })
}

fn mask_dimensions(w: u32, h: u32) -> [u32; 2] { [(w / MASK_DOWNSCALE).max(1), (h / MASK_DOWNSCALE).max(1)] }
fn effect_dimensions(w: u32, h: u32) -> [u32; 2] { [(w / EFFECT_DOWNSCALE).max(1), (h / EFFECT_DOWNSCALE).max(1)] }
/// `sceneColorRT` 尺寸：`Screen/6`。
fn scene_dimensions(w: u32, h: u32) -> [u32; 2] { [(w / 6).max(1), (h / 6).max(1)] }

fn create_rt(device: &wgpu::Device, size: [u32; 2], label: &str) -> (wgpu::Texture, wgpu::TextureView) {
    create_rt_fmt(device, size, label, MASK2_FORMAT)
}

fn create_rt_fmt(device: &wgpu::Device, size: [u32; 2], label: &str, format: wgpu::TextureFormat) -> (wgpu::Texture, wgpu::TextureView) {
    let t = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label), size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 }, mip_level_count: 1, sample_count: 1,
        dimension: wgpu::TextureDimension::D2, format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING, view_formats: &[],
    });
    let v = t.create_view(&wgpu::TextureViewDescriptor::default());
    (t, v)
}

/// 返回 `((msaa 纹理, msaa 视图), (resolve 纹理, resolve 视图))`。render pass 的
/// `view` 用 msaa 视图、`resolve_target` 用 resolve 视图，采样时用 resolve 视图。
/// `samples <= 1` 时不做 MSAA：两个句柄指向同一张可采样纹理，`resolve_target` 必须为 `None`。
fn create_rt_msaa(device: &wgpu::Device, size: [u32; 2], label: &str, format: wgpu::TextureFormat, samples: u32) -> ((wgpu::Texture, wgpu::TextureView), (wgpu::Texture, wgpu::TextureView)) {
    if samples <= 1 {
        let rt = create_rt_fmt(device, size, label, format);
        return ((rt.0.clone(), rt.1.clone()), rt);
    }
    let msaa = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label), size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 }, mip_level_count: 1, sample_count: samples,
        dimension: wgpu::TextureDimension::D2, format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT, view_formats: &[],
    });
    let msaa_view = msaa.create_view(&wgpu::TextureViewDescriptor::default());
    ((msaa, msaa_view), create_rt_fmt(device, size, label, format))
}

fn ub(binding: u32) -> wgpu::BindGroupLayoutEntry { wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::VERTEX_FRAGMENT, ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: true, min_binding_size: None }, count: None } }
fn tex(binding: u32) -> wgpu::BindGroupLayoutEntry { wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false }, count: None } }
fn smp(binding: u32) -> wgpu::BindGroupLayoutEntry { wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None } }
fn ubf(binding: u32) -> wgpu::BindGroupLayoutEntry { wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None }, count: None } }

fn bgl(device: &wgpu::Device, label: &str, entries: &[wgpu::BindGroupLayoutEntry]) -> wgpu::BindGroupLayout { device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some(label), entries }) }

/// block uniform 的绑定必须限定为单槽大小，才能真正使用动态偏移（否则 offset+整块 > 缓冲）。
fn block_uniform_binding(buffer: &wgpu::Buffer) -> wgpu::BindingResource<'_> {
    let size = std::num::NonZeroU64::new(std::mem::size_of::<BlockUniform>() as u64);
    wgpu::BindingResource::Buffer(wgpu::BufferBinding { buffer, offset: 0, size })
}

fn create_sprite_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "sprite", &[ub(0), tex(1), smp(2)]) }
fn create_compose1_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "compose1", &[ub(0), tex(1), tex(2), tex(3), smp(4), smp(5)]) }
fn create_compose2_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "compose2", &[ub(0), tex(1), tex(2), smp(3)]) }
fn create_edge_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "edge", &[ub(0), tex(1), tex(2), smp(3)]) }
fn create_glow_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "glow", &[ub(0), ubf(1), tex(2), tex(3), smp(4)]) }
fn create_glow_final_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "glow_final", &[ub(0), tex(1), smp(2)]) }
fn create_disabled_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "disabled", &[ub(0), tex(1), tex(2), tex(3), smp(4), smp(5), smp(6)]) }
fn create_ready_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "ready", &[ub(0), tex(1), tex(2), tex(3), smp(4)]) }
fn create_active_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "active", &[ub(0), tex(1), tex(2), tex(3), tex(4), tex(5), smp(6), smp(7), smp(8), tex(9), smp(10), smp(11)]) }
fn create_scene_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "scene", &[tex(0), tex(1), smp(2)]) }
fn create_copy_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "copy", &[tex(0), smp(1)]) }
fn create_note_bgl(d: &wgpu::Device) -> wgpu::BindGroupLayout { bgl(d, "note", &[tex(0), smp(1)]) }

fn bg_sprite(d: &wgpu::Device, u: &wgpu::Buffer, t0: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_sprite_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(s) }] })
}
fn bg_compose1(d: &wgpu::Device, u: &wgpu::Buffer, t0: &wgpu::TextureView, t1: &wgpu::TextureView, t2: &wgpu::TextureView, rt_s: &wgpu::Sampler, disp_s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_compose1_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(t1) }, wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(t2) }, wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(rt_s) }, wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Sampler(disp_s) }] })
}
fn bg_compose2(d: &wgpu::Device, u: &wgpu::Buffer, t0: &wgpu::TextureView, t1: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_compose2_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(t1) }, wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(s) }] })
}
fn bg_edge(d: &wgpu::Device, u: &wgpu::Buffer, t0: &wgpu::TextureView, t1: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_edge_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(t1) }, wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(s) }] })
}
fn bg_glow(d: &wgpu::Device, u: &wgpu::Buffer, cfg: &wgpu::Buffer, t0: &wgpu::TextureView, compose: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_glow_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: cfg.as_entire_binding() }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(compose) }, wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(s) }] })
}
fn bg_glow_final(d: &wgpu::Device, u: &wgpu::Buffer, t0: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_glow_final_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(s) }] })
}
fn bg_disabled(d: &wgpu::Device, u: &wgpu::Buffer, t0: &wgpu::TextureView, t1: &wgpu::TextureView, t2: &wgpu::TextureView, rt_s: &wgpu::Sampler, disp_s: &wgpu::Sampler, spark_s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_disabled_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(t1) }, wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(t2) }, wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(rt_s) }, wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::Sampler(disp_s) }, wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::Sampler(spark_s) }] })
}
fn bg_ready(d: &wgpu::Device, u: &wgpu::Buffer, ready_n: &wgpu::TextureView, ready_s: &wgpu::TextureView, compose: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_ready_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(ready_n) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(ready_s) }, wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(compose) }, wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(s) }] })
}
#[allow(clippy::too_many_arguments)]
fn bg_active(d: &wgpu::Device, u: &wgpu::Buffer, t0: &wgpu::TextureView, t1: &wgpu::TextureView, t2: &wgpu::TextureView, t3: &wgpu::TextureView, t4: &wgpu::TextureView, t5: &wgpu::TextureView, scene_s: &wgpu::Sampler, rt_s: &wgpu::Sampler, disp_s: &wgpu::Sampler, spark_s: &wgpu::Sampler, effect_s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_active_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: block_uniform_binding(u) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(t1) }, wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(t2) }, wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(t3) }, wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(t4) }, wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::Sampler(rt_s) }, wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::Sampler(disp_s) }, wgpu::BindGroupEntry { binding: 8, resource: wgpu::BindingResource::Sampler(spark_s) }, wgpu::BindGroupEntry { binding: 9, resource: wgpu::BindingResource::TextureView(t5) }, wgpu::BindGroupEntry { binding: 10, resource: wgpu::BindingResource::Sampler(effect_s) }, wgpu::BindGroupEntry { binding: 11, resource: wgpu::BindingResource::Sampler(scene_s) }] })
}
fn bg_scene(d: &wgpu::Device, scene: &wgpu::TextureView, subtract: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_scene_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(scene) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(subtract) }, wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(s) }] })
}
fn bg_copy(d: &wgpu::Device, t0: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &create_copy_bgl(d), entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(s) }] })
}

fn bg_note(d: &wgpu::Device, bgl: &wgpu::BindGroupLayout, t0: &wgpu::TextureView, s: &wgpu::Sampler) -> wgpu::BindGroup {
    d.create_bind_group(&wgpu::BindGroupDescriptor { label: Some("note"), layout: bgl, entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(t0) }, wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(s) }] })
}

fn pipeline_layout(device: &wgpu::Device, bgl: &wgpu::BindGroupLayout) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(bgl)], immediate_size: 0 })
}

fn build_line_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat, sample_count: u32) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("line"), source: wgpu::ShaderSource::Wgsl(SHADER.into()) });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("line"), layout: None,
        vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &[Some(Vertex::layout())] },
        primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
        depth_stencil: None, multisample: wgpu::MultisampleState { count: sample_count, ..Default::default() },
        fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some("fs_main"), compilation_options: Default::default(), targets: &[Some(wgpu::ColorTargetState { format, blend: Some(wgpu::BlendState::ALPHA_BLENDING), write_mask: wgpu::ColorWrites::ALL })] }),
        multiview_mask: None, cache: None,
    })
}

fn build_fullscreen(device: &wgpu::Device, label: &str, src: &str, entry: &str, format: wgpu::TextureFormat, bgl: &wgpu::BindGroupLayout, blend: wgpu::BlendState, vertex_blocks: bool, write_mask: wgpu::ColorWrites, sample_count: u32) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some(label), source: wgpu::ShaderSource::Wgsl(src.into()) });
    let layout = pipeline_layout(device, bgl);
    let buffers: &[Option<wgpu::VertexBufferLayout>] = if vertex_blocks { &[Some(BlockVertex::layout())] } else { &[] };
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label), layout: Some(&layout),
        vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers },
        primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
        depth_stencil: None, multisample: wgpu::MultisampleState { count: sample_count, ..Default::default() },
        fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some(entry), compilation_options: Default::default(), targets: &[Some(wgpu::ColorTargetState { format, blend: Some(blend), write_mask })] }),
        multiview_mask: None, cache: None,
    })
}

/// 双渲染目标版本（用于 edge + glow 第一轮合并）。
fn build_fullscreen_mrt(device: &wgpu::Device, label: &str, src: &str, entry: &str, formats: [wgpu::TextureFormat; 2], bgl: &wgpu::BindGroupLayout, blend: wgpu::BlendState, sample_count: u32) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some(label), source: wgpu::ShaderSource::Wgsl(src.into()) });
    let layout = pipeline_layout(device, bgl);
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label), layout: Some(&layout),
        vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &[] },
        primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
        depth_stencil: None, multisample: wgpu::MultisampleState { count: sample_count, ..Default::default() },
        fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some(entry), compilation_options: Default::default(), targets: &[
            Some(wgpu::ColorTargetState { format: formats[0], blend: Some(blend), write_mask: wgpu::ColorWrites::ALL }),
            Some(wgpu::ColorTargetState { format: formats[1], blend: Some(blend), write_mask: wgpu::ColorWrites::ALL }),
        ] }),
        multiview_mask: None, cache: None,
    })
}

/// 双渲染目标 + 块顶点布局（用于普通/减块遮罩合并）。
fn build_block_mrt(device: &wgpu::Device, label: &str, src: &str, format: wgpu::TextureFormat, bgl: &wgpu::BindGroupLayout, blend: wgpu::BlendState, masks: [wgpu::ColorWrites; 2], sample_count: u32) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some(label), source: wgpu::ShaderSource::Wgsl(src.into()) });
    let layout = pipeline_layout(device, bgl);
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label), layout: Some(&layout),
        vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &[Some(BlockVertex::layout())] },
        primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
        depth_stencil: None, multisample: wgpu::MultisampleState { count: sample_count, ..Default::default() },
        fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some("fs_main"), compilation_options: Default::default(), targets: &[
            Some(wgpu::ColorTargetState { format, blend: Some(blend), write_mask: masks[0] }),
            Some(wgpu::ColorTargetState { format, blend: Some(blend), write_mask: masks[1] }),
        ] }),
        multiview_mask: None, cache: None,
    })
}

/// 环形缓冲中第 `slot` 段的字节偏移（每段容量相同）。
fn slot_off(slot: usize, capacity: usize, elem_size: usize) -> u64 {
    (slot * capacity * elem_size) as u64
}

fn create_vertex_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor { label: Some("line vertices"), size: (std::mem::size_of::<Vertex>() * capacity) as wgpu::BufferAddress, usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false })
}
fn create_block_vertex_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor { label: Some("block vertices"), size: (std::mem::size_of::<BlockVertex>() * capacity) as wgpu::BufferAddress, usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false })
}
fn create_note_vertex_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor { label: Some("note vertices"), size: (std::mem::size_of::<NoteVertex>() * capacity) as wgpu::BufferAddress, usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false })
}

/// 音符精灵管线：采样贴图 × 顶点色，Alpha 混合，写入场景 MSAA RT。
fn build_note_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat, sample_count: u32, bgl: &wgpu::BindGroupLayout) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("note"), source: wgpu::ShaderSource::Wgsl(NOTE_SHADER.into()) });
    let layout = pipeline_layout(device, bgl);
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("note"), layout: Some(&layout),
        vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &[Some(NoteVertex::layout())] },
        primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
        depth_stencil: None, multisample: wgpu::MultisampleState { count: sample_count, ..Default::default() },
        fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some("fs_main"), compilation_options: Default::default(), targets: &[Some(wgpu::ColorTargetState { format, blend: Some(wgpu::BlendState::ALPHA_BLENDING), write_mask: wgpu::ColorWrites::ALL })] }),
        multiview_mask: None, cache: None,
    })
}

#[cfg(test)]
mod shader_tests {
    use super::*;

    fn headless_device() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { label: Some("shader-test"), ..Default::default() })).ok()
    }

    /// 无窗口构建全部着色器与管线，捕获 WGSL 解析/类型/绑定布局错误。
    #[test]
    fn builds_all_pipelines() {
        let Some((device, _queue)) = headless_device() else {
            eprintln!("跳过：无可用 GPU adapter");
            return;
        };
        let fmt = wgpu::TextureFormat::Rgba8Unorm;
        let all = wgpu::ColorWrites::ALL;
        let _ = build_line_pipeline(&device, fmt, MSAA_SAMPLES);
        let _ = build_fullscreen(&device, "sprite", &sprite_shader(), "fs_main", MASK_FORMAT, &create_sprite_bgl(&device), wgpu::BlendState::REPLACE, true, all, MSAA_SAMPLES);
        let _ = build_fullscreen(&device, "sprite_rg8", &sprite_shader(), "fs_main", MASK2_FORMAT, &create_sprite_bgl(&device), wgpu::BlendState::REPLACE, true, all, MSAA_SAMPLES);
        let _ = build_fullscreen(&device, "compose1", &compose1_shader(), "fs_main", MASK_FORMAT, &create_compose1_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let _ = build_fullscreen(&device, "compose2", &compose2_shader(), "fs_main", MASK2_FORMAT, &create_compose2_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let _ = build_fullscreen(&device, "edge", &edge_shader(), "fs_main", MASK2_FORMAT, &create_edge_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let _ = build_fullscreen(&device, "glow", &glow_shader(), "fs_main", MASK2_FORMAT, &create_glow_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let _ = build_fullscreen(&device, "glow_final", &glow_final_shader(), "fs_main", MASK2_FORMAT, &create_glow_final_bgl(&device), wgpu::BlendState::REPLACE, false, wgpu::ColorWrites::GREEN, 1);
        let _ = build_fullscreen(&device, "subtract", &subtract_blender_shader(), "fs_main", MASK_FORMAT, &create_sprite_bgl(&device), wgpu::BlendState::REPLACE, true, all, MSAA_SAMPLES);
        let _ = build_fullscreen(&device, "subtract_rg8", &subtract_blender_shader(), "fs_main", MASK2_FORMAT, &create_sprite_bgl(&device), wgpu::BlendState::REPLACE, true, all, MSAA_SAMPLES);
        let _ = build_fullscreen(&device, "disabled", &disabled_shader(), "fs_main", fmt, &create_disabled_bgl(&device), wgpu::BlendState::REPLACE, false, all, MSAA_SAMPLES);
        let _ = build_fullscreen(&device, "ready", &ready_shader(), "fs_main", MASK2_FORMAT, &create_ready_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let _ = build_fullscreen(&device, "active", &active_shader(), "fs_main", fmt, &create_active_bgl(&device), wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING, false, all, 1);
        let _ = build_fullscreen(&device, "scene", &scene_shader(), "fs_main", fmt, &create_scene_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
        let _ = build_fullscreen(&device, "copy", COPY_SHADER, "fs_main", fmt, &create_copy_bgl(&device), wgpu::BlendState::REPLACE, false, all, 1);
    }
}
