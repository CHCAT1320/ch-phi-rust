//! ch-phi-rust：用 wgpu 绘制谱面判定线，并用 sasa 播放音乐。
//!
//! 模块划分：
//! - `main`：初始化音频、谱面并启动应用
//! - [`app`]：窗口管理与事件循环，并在**独立线程**中持续渲染
//! - [`renderer`]：wgpu 资源、绘制 API、坐标/视口与渲染逻辑
//! - [`render_block`]：按 `blockAreaList` 绘制块（阶段/缓动/变换）
//! - [`render_chart`]：按 `judgeLineList` 绘制判定线
//! - [`export`]：`--recorder` 视频导出（ffmpeg）
//! - [`chart_fv`]：谱面类型定义
//! - [`line`]：线段参数、顶点数据与着色器
//! - [`fps`]：帧率统计

// 发布版作为纯 GUI 程序（无控制台窗口），任务栏才会使用窗口自身的大图标。
// 若从终端启动（存在父控制台），`windows_console::ensure_output()` 会把 stdout/stderr 接回该终端，
// 因此 release 下仍能看到全部输出；双击启动则静默（无控制台），不弹黑框。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Windows 控制台输出：GUI 子系统（release）默认无控制台，导致 `println!`/`eprintln!` 无处可去。
/// 这里在启动时尝试挂回**父进程的控制台**（从终端启动时存在），使所有构建都有输出。
#[cfg(windows)]
mod windows_console {
    use std::os::windows::io::FromRawHandle;

    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // (DWORD)-11
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // (DWORD)-12

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
        fn SetConsoleOutputCP(w_code_page_id: u32) -> i32;
    }

    /// 若进程无控制台且存在父控制台，则挂接并把 stdout/stderr 指向它；随后把控制台代码页设为 UTF-8。
    /// 无父控制台（如双击）时静默返回，保持纯 GUI 行为。
    pub fn ensure_output() {
        unsafe {
            // 已连接到终端（例如 debug 或从管道启动）时无需处理。
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                return;
            }
            // 让中文输出在控制台正确显示。
            SetConsoleOutputCP(65001);
            for (std_handle, fd) in [(STD_OUTPUT_HANDLE, 1), (STD_ERROR_HANDLE, 2)] {
                let h = GetStdHandle(std_handle);
                if h.is_null() || h as isize == -1 {
                    continue;
                }
                // 用 CRT 的 `_open_osfhandle` + `_dup2` 把该句柄绑定到 fd 1/2，
                // 使 Rust 的 `std::io::stdout()/stderr()` 真正写到父控制台。
                let osfd = _open_osfhandle(h as isize, 0);
                if osfd != -1 {
                    let _ = _dup2(osfd, fd);
                }
            }
        }
    }

    #[link(name = "ucrt")]
    unsafe extern "C" {
        fn _open_osfhandle(osfhandle: isize, flags: i32) -> i32;
        fn _dup2(fd1: i32, fd2: i32) -> i32;
    }

    /// 保留：便于将来用 `File::from_raw_handle` 直接构造句柄（当前未使用）。
    #[allow(dead_code)]
    fn _raw_handle_roundtrip(h: *mut core::ffi::c_void) -> std::fs::File {
        unsafe { std::fs::File::from_raw_handle(h) }
    }
}

/// 非 Windows 平台无操作。
#[cfg(not(windows))]
mod windows_console {
    pub fn ensure_output() {}
}

mod app;
mod chart_fv;
mod embedded;
mod export;
mod fps;
mod line;
mod render_block;
mod render_chart;
mod renderer;

use std::path::{Path, PathBuf};

use sasa::backend::cpal::{CpalBackend, CpalSettings};
use sasa::{AudioClip, AudioManager, MusicParams, Sfx};
use winit::event_loop::EventLoop;

/// 默认音乐文件路径（当谱面目录内找不到 `Music.*` 时使用）。
const MUSIC_PATH: &str = "assets/charts/DesultorySignals.technoplanet.0/Music.0.wav";

/// 默认谱面文件路径（相对项目根目录）。
const CHART_PATH: &str = "assets/charts/DesultorySignals.technoplanet.0/Chart.EZ.json";

/// 在谱面目录内查找音乐与插画（大小写不敏感，单次目录扫描）。
///
/// - 音乐：文件名以 `music.` 开头（`Music.0.wav`、`music.ogg`、`MUSIC.mp3` 均可），
///   多个时按名称（小写）排序取第一个。
/// - 插画：文件名以 `illustration` 开头，优先 `IllustrationBlur*`，其次其他插画。
fn find_chart_resources(chart_path: &str) -> (Option<String>, Option<String>) {
    let dir = Path::new(chart_path)
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let files = list_files(dir);

    let mut music: Vec<(String, PathBuf)> = files
        .iter()
        .filter(|(n, _)| n.to_lowercase().starts_with("music."))
        .cloned()
        .collect();
    music.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let music = music
        .into_iter()
        .next()
        .map(|(_, p)| p.to_string_lossy().into_owned());

    let mut illustrations: Vec<(u8, String, PathBuf)> = files
        .into_iter()
        .filter_map(|(n, p)| {
            let lower = n.to_lowercase();
            if lower.starts_with("illustration") {
                let rank = if lower.contains("blur") { 0 } else { 1 };
                Some((rank, lower, p))
            } else {
                None
            }
        })
        .collect();
    illustrations.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let illustration = illustrations
        .into_iter()
        .next()
        .map(|(_, _, p)| p.to_string_lossy().into_owned());

    (music, illustration)
}

/// 列出目录内的文件（名称 + 完整路径，非递归）。读取失败时返回空。
fn list_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            let is_file = entry.metadata().map(|m| m.is_file()).unwrap_or(false);
            if !is_file {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            out.push((name, entry.path()));
        }
    }
    out
}

/// 允许位置参数直接给目录：目录内恰好一个 `Chart*.json` 时自动使用，否则提示用 `--chart`。
fn resolve_chart_input(input: String) -> String {
    let path = Path::new(&input);
    if !path.is_dir() {
        return input;
    }
    let mut charts: Vec<PathBuf> = list_files(path)
        .into_iter()
        .filter(|(n, _)| {
            let lower = n.to_lowercase();
            lower.starts_with("chart") && lower.ends_with(".json")
        })
        .map(|(_, p)| p)
        .collect();
    charts.sort_by_key(|p| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    match charts.len() {
        1 => {
            let found = charts.remove(0);
            println!("目录中找到谱面：{}", found.display());
            found.to_string_lossy().into_owned()
        }
        0 => {
            eprintln!("目录中没有 Chart*.json：{input}");
            std::process::exit(1);
        }
        _ => {
            eprintln!("目录中有多个谱面，请用 --chart 指定其中之一：");
            for chart in charts {
                eprintln!("  {}", chart.display());
            }
            std::process::exit(1);
        }
    }
}

/// 解析 `WxH`（支持 `x`/`X`/`*`/`×` 分隔）。
fn parse_size(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.trim().split_once(['x', 'X', '*', '×'])?;
    let w: u32 = a.trim().parse().ok()?;
    let h: u32 = b.trim().parse().ok()?;
    if w >= 2 && h >= 2 { Some((w, h)) } else { None }
}

/// 规范化用户传入的路径：绝对路径原样返回，相对路径按当前工作目录补全。
fn resolve_path(p: &str) -> String {
    let path = Path::new(p);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    resolved.to_string_lossy().into_owned()
}

/// 命令行用法帮助。
const USAGE: &str = "\
ch-phi-rust —— 用 wgpu 绘制谱面判定线并播放音乐

用法:
    ch-phi-rust [谱面路径或目录] [选项]

选项:
    --recorder [WxH]        视频导出（需要 ffmpeg.exe）；可选导出尺寸，默认 1440x1080
    --random-sfx, --idk     随机打击音效：每次命中从 assets/audio/idk/ 随机取一个
    --size <比例>           游戏画面缩放比例（> 0，1.0 表示铺满），播放与导出均生效
    --msaa <1|2|4>          MSAA 采样数（默认 4；降到 1/2 可提升性能）
    --fps <0~1000>          播放目标帧率（0/省略 = 不限制）
    --vsync                 播放开启垂直同步（无撕裂，按显示器刷新率）
    --chart <路径>          谱面 JSON 文件（等价于直接给出位置参数）
    --music <路径>          音乐文件（默认自动查找谱面目录下的 Music.*）
    --output, --out <路径>  导出视频的输出路径（仅 --recorder 有效）
    --ffmpeg <路径>         ffmpeg 路径（省略时自动查运行目录/可执行目录/PATH）
    --frames <数量>         最多导出的帧数（仅 --recorder 有效）
    --nvenc-preset <p1..p7> NVENC 预设（默认 p5；p1 更快、画质略变，仅导出）
    --nvenc-cq <0..51>      NVENC VBR CQ（默认 19；越小画质越高/体积越大，仅导出）
    --fast-encode           等价 --nvenc-preset p1 --nvenc-cq 16（仅导出）
    -h, --help              显示本帮助

路径:
    --chart/--music/--output/--ffmpeg 均可使用绝对路径或相对路径（相对当前工作目录）。
    位置参数也可以给谱面目录：若目录内只有一个 Chart*.json 会自动使用。
    未指定 --music 时，会在谱面目录内大小写不敏感地查找 music.*；
    插画同理查找 illustration*（优先 IllustrationBlur）。

示例:
    ch-phi-rust --recorder 1440x1080 --chart x.json --music x.wav --output out.mp4
";

/// 已解析并通过合法性检查的命令行选项。
#[derive(Default)]
struct Options {
    /// 是否导出视频（`--recorder`）。
    recorder: bool,
    /// 导出视频尺寸（`--recorder [WxH]`）。
    size: Option<(u32, u32)>,
    /// 游戏画面缩放比例（`--size`）。
    scale: Option<f32>,
    /// 谱面路径（位置参数或 `--chart`）。
    chart: Option<String>,
    /// 音乐路径（`--music`）。
    music: Option<String>,
    /// 导出输出路径（`--output`/`--out`）。
    output: Option<String>,
    /// ffmpeg 路径（`--ffmpeg`）。
    ffmpeg: Option<String>,
    /// 最大导出帧数（`--frames`）。
    frames: Option<usize>,
    /// 随机打击音效（`--random-sfx`/`--idk`）。
    random_sfx: bool,
    /// MSAA 采样数（`--msaa`，1/2/4）。
    msaa: u32,
    /// 播放目标帧率（`--fps`，0 = 不限制）。
    fps: Option<u32>,
    /// 播放是否开启垂直同步（`--vsync`）。
    vsync: bool,
    /// NVENC 预设（`--nvenc-preset`，p1..p7）。
    nvenc_preset: Option<String>,
    /// NVENC VBR CQ（`--nvenc-cq`，0..51）。
    nvenc_cq: Option<u32>,
    /// 快速编码：等价 `--nvenc-preset p1 --nvenc-cq 16`。
    fast_encode: bool,
}

/// 取出选项取值：优先 `--flag=value`，否则消费后一个参数。
fn take_value(
    args: &[String],
    i: &mut usize,
    inline: Option<String>,
    flag: &str,
) -> Result<String, String> {
    if let Some(v) = inline {
        if v.is_empty() {
            return Err(format!("选项 {flag} 缺少取值"));
        }
        return Ok(v);
    }
    match args.get(*i + 1) {
        Some(v) if !v.starts_with("--") => {
            *i += 1;
            Ok(v.clone())
        }
        Some(v) => Err(format!("选项 {flag} 缺少取值（其后为 {v}）")),
        None => Err(format!("选项 {flag} 缺少取值")),
    }
}

/// 判断一个词是否「看起来像尺寸」，用于识别 `--recorder` 后误写的尺寸。
fn looks_like_size(s: &str) -> bool {
    s.chars().any(|c| matches!(c, 'x' | 'X' | '*' | '×'))
        || (!s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
}

/// 解析并校验命令行参数；`--help` 会打印帮助后退出。
fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut o = Options { msaa: 4, ..Default::default() };
    let mut positional: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        // 拆分 `--flag=value` 形式。
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a, None),
        };
        match flag {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--recorder" => {
                o.recorder = true;
                if let Some(v) = inline {
                    o.size = Some(parse_size(&v).ok_or_else(|| {
                        format!("无效的导出尺寸：{v}（应为 WxH，如 1440x1080）")
                    })?);
                } else if let Some(next) = args.get(i + 1) {
                    // 仅当后一个参数确实能解析为尺寸时才消费，兼容「后跟谱面路径」的写法。
                    if !next.starts_with('-') {
                        if let Some(s) = parse_size(next) {
                            o.size = Some(s);
                            i += 1;
                        } else if looks_like_size(next) {
                            return Err(format!("无效的导出尺寸：{next}（应为 WxH，如 1440x1080）"));
                        }
                    }
                }
            }
            "--size" => {
                let v = take_value(args, &mut i, inline, "--size")?;
                let n: f32 = v
                    .parse()
                    .map_err(|_| format!("无效的缩放比例：{v}（应为 > 0 的数值）"))?;
                if !n.is_finite() || n <= 0.0 {
                    return Err(format!("无效的缩放比例：{v}（应为 > 0 的数值）"));
                }
                o.scale = Some(n);
            }
            "--random-sfx" | "--idk" => o.random_sfx = true,
            "--msaa" => {
                let v = take_value(args, &mut i, inline, "--msaa")?;
                let n: u32 = v
                    .parse()
                    .map_err(|_| format!("无效的 MSAA：{v}（应为 1、2 或 4）"))?;
                if !matches!(n, 1 | 2 | 4) {
                    return Err(format!("无效的 MSAA：{v}（应为 1、2 或 4）"));
                }
                o.msaa = n;
            }
            "--chart" => o.chart = Some(take_value(args, &mut i, inline, "--chart")?),
            "--music" => o.music = Some(take_value(args, &mut i, inline, "--music")?),
            "--output" | "--out" => o.output = Some(take_value(args, &mut i, inline, "--output")?),
            "--ffmpeg" => o.ffmpeg = Some(take_value(args, &mut i, inline, "--ffmpeg")?),
            "--frames" => {
                let v = take_value(args, &mut i, inline, "--frames")?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("无效的帧数：{v}（应为正整数）"))?;
                if n == 0 {
                    return Err("无效的帧数：0（应为正整数）".to_string());
                }
                o.frames = Some(n);
            }
            "--fps" => {
                let v = take_value(args, &mut i, inline, "--fps")?;
                let n: u32 = v
                    .parse()
                    .map_err(|_| format!("无效的帧率：{v}（应为 0~1000，0 表示不限制）"))?;
                if n > 1000 {
                    return Err(format!("无效的帧率：{v}（应为 0~1000，0 表示不限制）"));
                }
                o.fps = Some(n);
            }
            "--vsync" => o.vsync = true,
            "--nvenc-preset" => {
                let v = take_value(args, &mut i, inline, "--nvenc-preset")?;
                let lower = v.to_ascii_lowercase();
                if !matches!(lower.as_str(), "p1" | "p2" | "p3" | "p4" | "p5" | "p6" | "p7") {
                    return Err(format!("无效的 NVENC 预设：{v}（应为 p1..p7）"));
                }
                o.nvenc_preset = Some(lower);
            }
            "--nvenc-cq" => {
                let v = take_value(args, &mut i, inline, "--nvenc-cq")?;
                let n: u32 = v
                    .parse()
                    .map_err(|_| format!("无效的 NVENC CQ：{v}（应为 0..51）"))?;
                if n > 51 {
                    return Err(format!("无效的 NVENC CQ：{v}（应为 0..51）"));
                }
                o.nvenc_cq = Some(n);
            }
            "--fast-encode" => o.fast_encode = true,
            "--" => {
                // 之后所有参数都视为位置参数。
                for extra in &args[i + 1..] {
                    if positional.is_some() {
                        return Err(format!("多余的参数：{extra}（只能指定一个谱面路径）"));
                    }
                    positional = Some(extra.clone());
                }
                break;
            }
            _ if a.starts_with('-') => {
                return Err(format!("未知选项：{a}（运行 ch-phi-rust --help 查看用法）"));
            }
            _ => {
                if positional.is_some() {
                    return Err(format!("多余的参数：{a}（只能指定一个谱面路径）"));
                }
                positional = Some(a.to_string());
            }
        }
        i += 1;
    }
    if o.chart.is_some() && positional.is_some() {
        return Err("同时用位置参数和 --chart 指定了谱面，请只保留一个".to_string());
    }
    if o.chart.is_none() {
        o.chart = positional;
    }
    // 仅与视频导出有关的选项在非导出模式下提示并忽略，避免被静默丢弃。
    if !o.recorder {
        if o.output.is_some() {
            eprintln!("提示：--output/--out 仅在 --recorder 模式下生效，已忽略。");
            o.output = None;
        }
        if o.frames.is_some() {
            eprintln!("提示：--frames 仅在 --recorder 模式下生效，已忽略。");
            o.frames = None;
        }
        if o.ffmpeg.is_some() {
            eprintln!("提示：--ffmpeg 仅在 --recorder 模式下生效，已忽略。");
            o.ffmpeg = None;
        }
        if o.nvenc_preset.is_some() || o.nvenc_cq.is_some() || o.fast_encode {
            eprintln!("提示：--nvenc-preset/--nvenc-cq/--fast-encode 仅在 --recorder 模式下生效，已忽略。");
            o.nvenc_preset = None;
            o.nvenc_cq = None;
            o.fast_encode = false;
        }
    }
    Ok(o)
}

fn main() {
    // 必须在任何输出之前调用：release 下把 stdout/stderr 接回父终端控制台（若存在）。
    windows_console::ensure_output();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = parse_args(&args).unwrap_or_else(|e| {
        eprintln!("参数错误：{e}");
        eprintln!("运行 ch-phi-rust --help 查看用法。");
        std::process::exit(2);
    });

    // 路径参数同时支持绝对路径与相对路径；相对路径按当前工作目录补全。
    let chart_path = resolve_chart_input(resolve_path(&opts.chart.take().unwrap_or_else(|| CHART_PATH.to_owned())));
    let ffmpeg_arg = opts.ffmpeg.take().map(|p| {
        // 裸命令名（无目录分隔符，如 `ffmpeg`）交给 export 在 PATH 中解析；
        // 含路径的仍按当前工作目录补全为绝对路径。
        if Path::new(&p).components().count() <= 1 {
            p
        } else {
            resolve_path(&p)
        }
    });
    let output_arg = opts.output.take().map(|p| resolve_path(&p));

    // 提前校验文件/目录是否存在，给出可读提示而不是读取时 panic。
    if !Path::new(&chart_path).is_file() {
        eprintln!("找不到谱面文件：{chart_path}");
        std::process::exit(1);
    }
    if let Some(f) = &ffmpeg_arg {
        let bare = Path::new(f).components().count() <= 1;
        if !bare && !Path::new(f).is_file() {
            eprintln!("--ffmpeg 指定的文件不存在：{f}");
            std::process::exit(1);
        }
    }
    if let Some(o) = &output_arg {
        if let Some(dir) = Path::new(o).parent() {
            if !dir.as_os_str().is_empty() && !dir.is_dir() {
                eprintln!("输出目录不存在：{}", dir.display());
                std::process::exit(1);
            }
        }
    }

    // ---- 读取并解析谱面 ----
    let chart_data = std::fs::read_to_string(&chart_path).unwrap_or_else(|e| {
        eprintln!("读取谱面文件失败：{chart_path}（{e}）");
        std::process::exit(1);
    });
    let mut chart: chart_fv::Chart = serde_json::from_str(&chart_data).unwrap_or_else(|e| {
        eprintln!("解析谱面失败：{chart_path}（{e}）");
        std::process::exit(1);
    });
    if let Err(msg) = chart.validate() {
        eprintln!("解析谱面失败：{chart_path}（{msg}）");
        std::process::exit(1);
    }
    let format_version = chart.format_version;
    // formatVersion=2 编辑器谱面：先把缓动事件采样为线性事件、修正 Hold 头速度
    render_chart::adapt_format_v2(&mut chart);
    // 加载音符：按各判定线速度事件重算所有音符的 floorPosition
    render_chart::load_notes(&mut chart);
    let note_count: usize = chart
        .judge_line_list
        .iter()
        .map(|line| line.notes_above.len() + line.notes_below.len())
        .sum();
    println!(
        "谱面: {} | formatVersion={}, offset={}, 判定线={}, 音符={}, 遮罩区域={}",
        chart_path,
        format_version,
        chart.offset,
        chart.judge_line_list.len(),
        note_count,
        chart.block_area_list.len(),
    );

    let (auto_music, auto_illustration) = find_chart_resources(&chart_path);
    let music_path = resolve_path(&opts.music.take().unwrap_or_else(|| {
        auto_music.unwrap_or_else(|| {
            eprintln!("提示：谱面目录内未找到 Music.*，回退到默认音乐 {MUSIC_PATH}");
            MUSIC_PATH.to_owned()
        })
    }));
    if !Path::new(&music_path).is_file() {
        eprintln!("找不到音乐文件：{music_path}（可用 --music 指定）");
        std::process::exit(1);
    }
    println!(
        "资源: music={} | illustration={}",
        music_path,
        auto_illustration.as_deref().unwrap_or("(none)")
    );

    // ---- 窗口图标（内嵌 `assets/icon/icon.jpg`）----
    // 缩放到 256×256：Windows 任务栏/标题栏对超大尺寸图标支持不佳，会退回默认图标。
    let icon = {
        let bytes = crate::embedded::expect("icon/icon.jpg");
        let decoded = image::load_from_memory(bytes).expect("解码窗口图标失败");
        let rgba = decoded
            .resize_exact(256, 256, image::imageops::FilterType::Lanczos3)
            .to_rgba8();
        winit::window::Icon::from_rgba(rgba.into_raw(), 256, 256).ok()
    };

    let illustration = auto_illustration;

    // ---- 视频导出模式 ----
    if opts.recorder {
        let mut nvenc_preset = opts.nvenc_preset.take();
        let mut nvenc_cq = opts.nvenc_cq.take();
        if opts.fast_encode {
            nvenc_preset.get_or_insert_with(|| "p1".to_string());
            nvenc_cq.get_or_insert(16);
        }
        export::run(chart_path, music_path, chart, illustration, icon, opts.size, opts.scale, output_arg, ffmpeg_arg.map(std::path::PathBuf::from), opts.frames, opts.random_sfx, opts.msaa, nvenc_preset, nvenc_cq);
        return;
    }

    // ---- 初始化音频并播放音乐 ----
    let event_loop = EventLoop::new().unwrap();
    let mut audio =
        AudioManager::new(CpalBackend::new(CpalSettings::default())).expect("初始化音频后端失败");
    let music_data = std::fs::read(&music_path).unwrap_or_else(|e| {
        eprintln!("读取音乐文件失败：{music_path}（{e}）");
        std::process::exit(1);
    });
    let clip = AudioClip::new(music_data).expect("解码音乐失败");
    let music_len = clip.length();
    let mut music = audio
        .create_music(clip, MusicParams::default())
        .expect("创建音乐播放器失败");
    music.play().expect("播放音乐失败");

    // ---- 打击音效（内嵌资源）----
    fn load_sfx_bytes(audio: &mut AudioManager, data: Vec<u8>, name: &str) -> Sfx {
        let clip = AudioClip::new(data).unwrap_or_else(|e| panic!("解码打击音效 {name} 失败: {e}"));
        audio.create_sfx(clip, None).expect("创建打击音效失败")
    }
    fn load_sfx(audio: &mut AudioManager, key: &str) -> Sfx {
        load_sfx_bytes(audio, crate::embedded::expect(key).to_vec(), key)
    }
    // 默认打击音效改为三种哔声（tap / drag / flick 音高不同），运行时合成。
    let default_sfx = |audio: &mut AudioManager| {
        render_chart::SfxSet::Default([
            load_sfx_bytes(audio, render_chart::beep_wav(0), "tap beep"),
            load_sfx_bytes(audio, render_chart::beep_wav(1), "drag beep"),
            load_sfx_bytes(audio, render_chart::beep_wav(2), "flick beep"),
        ])
    };
    let sfx = if opts.random_sfx {
        let keys = render_chart::random_sfx_keys();
        if keys.is_empty() {
            eprintln!("随机打击音效：assets/audio/idk/ 下没有可用音频，回退默认音效。");
            default_sfx(&mut audio)
        } else {
            println!("随机打击音效：{} 个音频（audio/idk/）", keys.len());
            render_chart::SfxSet::Random(keys.iter().map(|k| load_sfx(&mut audio, k)).collect())
        }
    } else {
        default_sfx(&mut audio)
    };
    let runtime = render_chart::ChartRuntime::new(&chart, sfx, music_len);

    // 窗口与渲染由 app 负责；渲染在独立线程中进行，拖动窗口时也不会停。
    let mut app = app::App::new(audio, chart, music, runtime, illustration, icon, opts.scale, opts.msaa, opts.fps, opts.vsync);
    event_loop.run_app(&mut app).unwrap();
}
