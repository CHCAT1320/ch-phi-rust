//! 视频导出（`--recorder`）：离屏渲染每帧 → 管道给 ffmpeg，并把打击音效与音乐混合。
//!
//! - ffmpeg 必须位于运行目录（`ffmpeg.exe`）。
//! - 音乐可为任意格式（交由 ffmpeg 解码）；打击音效为内嵌 wav，自行解码后按事件时间铺成一条音轨，
//!   再由 ffmpeg `amix` 与音乐混合。
//! - 导出期间窗口显示进度（标题/百分比/进度条），控制台输出详细进度。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::Window;

use crate::chart_fv::Chart;
use crate::renderer::{Fit, Renderer};
use crate::{render_block, render_chart};

/// 导出帧率。
const FPS: u32 = 60;
/// 打击音轨采样率。
const SFX_RATE: u32 = 44100;
/// 进度窗口固定物理尺寸。
const PROGRESS_W: u32 = 960;
const PROGRESS_H: u32 = 540;

/// 在 `PATH` 环境变量中查找可执行文件（Windows 会自动补 `.exe`）。
fn find_in_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
        #[cfg(windows)]
        {
            if Path::new(name).extension().is_none() {
                let cand = dir.join(format!("{name}.exe"));
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// 在运行目录/可执行文件目录/`PATH` 查找 ffmpeg。
pub fn available_ffmpeg() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![PathBuf::from("ffmpeg.exe"), PathBuf::from("ffmpeg")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("ffmpeg.exe"));
            candidates.push(dir.join("ffmpeg"));
        }
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    // 最后再查 PATH（`std::env::consts::EXE_SUFFIX`：Windows 为 ".exe"，其它平台为空）。
    let exe_name = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
    find_in_path(&exe_name)
}

/// 推导输出视频路径：以谱面所在目录名命名，放在当前目录。
fn output_path(chart_path: &str) -> String {
    let name = Path::new(chart_path)
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    format!("{name}.mp4")
}

/// 解析 ffmpeg 输出的 `Duration: HH:MM:SS.cc`。
fn ffmpeg_duration(ffmpeg: &Path, music: &str) -> Option<f32> {
    let out = Command::new(ffmpeg).args(["-hide_banner", "-i"]).arg(music).output().ok()?;
    let s = String::from_utf8_lossy(&out.stderr);
    let idx = s.find("Duration:")?;
    let rest = &s[idx + "Duration:".len()..];
    let token = rest.trim_start().split([',', '\n']).next()?.trim();
    let parts: Vec<&str> = token.split(':').collect();
    if parts.len() < 3 { return None; }
    let h: f32 = parts[0].trim().parse().ok()?;
    let m: f32 = parts[1].parse().ok()?;
    let sec: f32 = parts[2].parse().ok()?;
    if !(h.is_finite() && m.is_finite() && sec.is_finite()) { return None; }
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// 入口：构建运行时、生成音轨、启动事件循环。
pub fn run(
    chart_path: String,
    music_path: String,
    chart: Chart,
    illustration: Option<String>,
    icon: Option<winit::window::Icon>,
    size: Option<(u32, u32)>,
    scale: Option<f32>,
    output: Option<String>,
    ffmpeg_arg: Option<PathBuf>,
    max_frames: Option<usize>,
    random_sfx: bool,
    msaa: u32,
    nvenc_preset: Option<String>,
    nvenc_cq: Option<u32>,
) {
    let ffmpeg = match ffmpeg_arg {
        Some(p) if p.is_file() => p,
        Some(p) => {
            // 允许 `--ffmpeg ffmpeg` 这种裸命令名：按文件名在 PATH 中查找。
            let resolved = if p.components().count() == 1 {
                p.file_name().and_then(|s| s.to_str()).and_then(find_in_path)
            } else {
                None
            };
            match resolved {
                Some(found) => found,
                None => {
                    eprintln!("未找到 ffmpeg：{}（已查 PATH；可用 --ffmpeg 指定路径）。已取消导出。", p.display());
                    return;
                }
            }
        }
        None => match available_ffmpeg() {
            Some(p) => p,
            None => {
                eprintln!("未找到 ffmpeg（已查运行目录、可执行文件目录与 PATH；可用 --ffmpeg 指定路径）。已取消导出。");
                return;
            }
        },
    };
    let abs_ffmpeg = ffmpeg.canonicalize().unwrap_or(ffmpeg);
    let (enc_name, enc_args) = pick_video_encoder(&abs_ffmpeg, nvenc_preset.as_deref(), nvenc_cq);
    if enc_name == "h264_nvenc" {
        println!(
            "视频编码器：{enc_name}（preset={}, cq={}）",
            nvenc_preset.as_deref().unwrap_or("p5"),
            nvenc_cq.unwrap_or(19)
        );
    } else {
        println!("视频编码器：{enc_name}（优先硬件加速）");
    }
    let music_len = ffmpeg_duration(&abs_ffmpeg, &music_path).unwrap_or(0.0);
    if music_len <= 0.0 {
        eprintln!("无法读取音乐时长：{music_path}");
        return;
    }
    println!("导出：谱面={chart_path} 音乐={music_path} 时长={music_len:.2}s FPS={FPS} 缩放={:.2}", scale.unwrap_or(1.0));

    let sfx_mode = if random_sfx { render_chart::SfxMode::Random } else { render_chart::SfxMode::Default };
    let runtime = render_chart::ChartRuntime::new_silent(&chart, sfx_mode, music_len);
    let sfx_wav = match generate_sfx_wav(&runtime.sfx_times(), music_len, sfx_mode) {
        Ok(p) => p,
        Err(e) => { eprintln!("生成打击音效轨失败：{e}"); return; }
    };
    let out = output.unwrap_or_else(|| output_path(&chart_path));
    let full_total = (music_len * FPS as f32).ceil() as usize;
    let total = max_frames.map(|m| m.clamp(1, full_total)).unwrap_or(full_total);

    let event_loop = EventLoop::new().unwrap();
    let mut rec = Recorder {
        ffmpeg: abs_ffmpeg,
        enc_args,
        music_path,
        sfx_wav,
        out: out.clone(),
        chart,
        runtime,
        illustration,
        icon,
        window: None,
        renderer: None,
        child: None,
        frame_tx: None,
        free_rx: None,
        written_rx: None,
        writer: None,
        writer_stats: None,
        size: size.unwrap_or((1440, 1080)),
        scale: scale.unwrap_or(1.0),
        msaa,
        prof_build_ms: 0.0, prof_submit_ms: 0.0, prof_present_ms: 0.0, prof_pool_ms: 0.0, prof_frames: 0,
        total: total.max(1),
        frame: 0,
        written: 0,
        start: Instant::now(),
        last_report: Instant::now(),
        done: false,
    };
    println!("输出：{}（{} 帧）", out, rec.total);
    event_loop.run_app(&mut rec).unwrap();
}

#[derive(Default)]
struct WriterStats {
    /// 等待 GPU 提交完成。
    poll_ms: f64,
    /// 直接写 ffmpeg 管道。
    write_ms: f64,
    frames: u64,
}

struct Recorder {
    ffmpeg: PathBuf,
    /// 视频编码参数（硬件优先，见 [`pick_video_encoder`]）。
    enc_args: Vec<String>,
    music_path: String,
    sfx_wav: PathBuf,
    out: String,
    chart: Chart,
    runtime: render_chart::ChartRuntime,
    illustration: Option<String>,
    icon: Option<winit::window::Icon>,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    child: Option<Child>,
    /// 主线程 → 写盘线程：`(槽位, 提交序号)`（有界，ffmpeg 慢时反压）。
    frame_tx: Option<std::sync::mpsc::SyncSender<(usize, wgpu::SubmissionIndex)>>,
    /// 写盘线程归还的空槽位。
    free_rx: Option<std::sync::mpsc::Receiver<usize>>,
    /// 写盘线程每写完一帧发送一次（用于进度与结束判断）。
    written_rx: Option<std::sync::mpsc::Receiver<()>>,
    /// 写盘线程句柄（持有 ffmpeg stdin；负责等待提交、map、直接写管道）。
    writer: Option<std::thread::JoinHandle<()>>,
    /// 写盘线程耗时统计。
    writer_stats: Option<Arc<Mutex<WriterStats>>>,
    /// 导出画面/窗口物理尺寸。
    size: (u32, u32),
    /// 游戏画面缩放比例（`--size`）。
    scale: f32,
    /// MSAA 采样数（`--msaa`）。
    msaa: u32,
    /// 性能统计（毫秒累计）。
    prof_build_ms: f64,
    prof_submit_ms: f64,
    prof_present_ms: f64,
    /// 等待写盘线程归还空槽位的时间（ffmpeg 反压）。
    prof_pool_ms: f64,
    prof_frames: u64,
    total: usize,
    frame: usize,
    /// 已写入管道的帧数。
    written: usize,
    start: Instant,
    last_report: Instant,
    done: bool,
}

impl Recorder {
    /// 渲染一帧 -> 管道给 ffmpeg -> 更新进度。
    fn step(&mut self, event_loop: &ActiveEventLoop) {
        if self.done { return; }
        let Self { chart, runtime, renderer, window, frame_tx, free_rx, written_rx, .. } = self;
        let renderer = renderer.as_mut().unwrap();
        let window = window.as_ref().unwrap();
        let frame_tx = frame_tx.as_ref().unwrap();
        let free_rx = free_rx.as_ref().unwrap();
        let written_rx = written_rx.as_ref().unwrap();
        let mut prof_build = 0.0f64;
        let mut prof_submit = 0.0f64;
        let mut pipe_failed = false;

        // 先回收写盘线程已完成的帧数。
        while written_rx.try_recv().is_ok() {
            self.written += 1;
        }

        if self.frame < self.total {
            // 取一个空闲回读槽；全部在写/在飞时在此反压。
            let tpool = Instant::now();
            let slot = match free_rx.recv() {
                Ok(s) => Some(s),
                Err(_) => { pipe_failed = true; None }
            };
            self.prof_pool_ms += tpool.elapsed().as_secs_f64() * 1000.0;

            if let Some(slot) = slot {
                let t = self.frame as f32 / FPS as f32;
                let prof0 = Instant::now();
                renderer.clear();
                let size = renderer.render_size();
                renderer.set_viewport(size, Fit::Contain);
                renderer.set_coordinate_system([size[0] / 2.0, size[1] / 2.0], true);
                render_block::render(renderer, &chart.block_area_list, t, t);
                render_chart::render(renderer, chart, runtime, t);
                // `--size < 1` 时用绿色矩形标出「原视口」= 视频尺寸 × size。
                if self.scale < 1.0 {
                    let sc = self.scale;
                    let green = [0.30, 0.85, 0.42, 1.0];
                    let th = 4.0;
                    let tw = 2.0 * th / size[0];
                    let thh = 2.0 * th / size[1];
                    renderer.draw_rect_ndc([0.0, sc - thh / 2.0], [2.0 * sc, thh], green);
                    renderer.draw_rect_ndc([0.0, -sc + thh / 2.0], [2.0 * sc, thh], green);
                    renderer.draw_rect_ndc([-sc + tw / 2.0, 0.0], [tw, 2.0 * sc], green);
                    renderer.draw_rect_ndc([sc - tw / 2.0, 0.0], [tw, 2.0 * sc], green);
                }
                prof_build = prof0.elapsed().as_secs_f64() * 1000.0;

                let prof1 = Instant::now();
                let sub = renderer.render_export(slot);
                prof_submit = prof1.elapsed().as_secs_f64() * 1000.0;

                if frame_tx.send((slot, sub)).is_err() {
                    pipe_failed = true;
                } else {
                    self.frame += 1;
                }
            }
        }

        // 所有帧已提交后，等写盘线程收尾（避免空转）。
        if !pipe_failed && self.frame >= self.total && self.written < self.total {
            match written_rx.recv() {
                Ok(_) => self.written += 1,
                Err(_) => pipe_failed = true,
            }
        }
        while written_rx.try_recv().is_ok() {
            self.written += 1;
        }

        self.prof_build_ms += prof_build;
        self.prof_submit_ms += prof_submit;
        self.prof_frames += 1;

        // 进度：按已写出帧数统计；进度窗每 8 帧更新一次（省一次额外渲染）。
        let pct = (self.written as f32 / self.total as f32).clamp(0.0, 1.0);
        let elapsed = self.start.elapsed().as_secs_f32();
        let enc_fps = if elapsed > 0.0 { self.written as f32 / elapsed } else { 0.0 };
        let eta = if enc_fps > 0.0 { (self.total - self.written) as f32 / enc_fps } else { 0.0 };
        if !pipe_failed && (self.written % 8 == 0 || self.written >= self.total) {
            let title = "ch-phi-rust 视频导出";
            let lines = vec![
                format!("{:>6}/{} 帧  {:.1}%", self.written, self.total, pct * 100.0),
                format!("{:.1} fps  已用 {:.0}s  剩余 {:.0}s", enc_fps, elapsed, eta),
                format!("{}", self.out),
            ];
            let prof4 = Instant::now();
            renderer.present_progress(title, &lines, pct);
            window.set_title(&format!("ch-phi-rust 导出 {:.1}%", pct * 100.0));
            self.prof_present_ms += prof4.elapsed().as_secs_f64() * 1000.0;
        }

        if self.last_report.elapsed() >= Duration::from_millis(500) || self.written >= self.total {
            println!(
                "[导出] {:>6}/{} 帧  {:6.2}%  编码 {:.1} fps  已用 {:.1}s  剩余 {:.1}s",
                self.written, self.total, pct * 100.0, enc_fps, elapsed, eta
            );
            self.last_report = Instant::now();
        }

        if pipe_failed {
            eprintln!("ffmpeg 管道写入失败，提前结束。");
            self.finish();
            event_loop.exit();
            return;
        }

        if self.written >= self.total {
            self.finish();
            event_loop.exit();
        } else {
            window.request_redraw();
        }
    }

    /// 关闭管道并等待 ffmpeg 收尾。
    fn finish(&mut self) {
        if self.done { return; }
        self.done = true;
        // 关闭帧队列 → 写盘线程写完队列后退出；再等待 ffmpeg 收尾。
        drop(self.frame_tx.take());
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        drop(self.free_rx.take());
        if let Some(mut child) = self.child.take() {
            match child.wait() {
                Ok(st) if st.success() => println!("导出完成：{}", self.out),
                Ok(st) => eprintln!("ffmpeg 退出码：{st}"),
                Err(e) => eprintln!("等待 ffmpeg 失败：{e}"),
            }
        }
        let secs = self.start.elapsed().as_secs_f32();
        let fps = if secs > 0.0 { self.written as f32 / secs } else { 0.0 };
        println!("渲染总耗时：{secs:.2}s（{} 帧，平均 {fps:.1} fps）", self.written);
        if self.prof_frames > 0 {
            let n = self.prof_frames as f64;
            let rf_render = self.frame.max(1) as f64;
            let (prep, enc, ccmd, fin, sub) = self
                .renderer
                .as_ref()
                .map(|r| (r.stat_prepare_ms, r.stat_encode_ms, r.stat_copycmd_ms, r.stat_finish_ms, r.stat_submit_ms))
                .unwrap_or((0.0, 0.0, 0.0, 0.0, 0.0));
            let (wpoll, wwrite, wframes) = self
                .writer_stats
                .as_ref()
                .map(|s| {
                    let s = s.lock().unwrap();
                    (s.poll_ms, s.write_ms, s.frames)
                })
                .unwrap_or((0.0, 0.0, 0));
            let wf = wframes.max(1) as f64;
            println!(
                "[profile] 每帧 构建={:.2}ms 提交={:.2}ms（准备={:.2} 录制={:.2} 拷贝cmd={:.2} finish={:.2} submit={:.2}） | 写盘线程：等GPU={:.2} 写管道={:.2} | 主线程等空槽={:.2} 进度窗={:.2}",
                self.prof_build_ms / n,
                self.prof_submit_ms / n,
                prep / rf_render,
                enc / rf_render,
                ccmd / rf_render,
                fin / rf_render,
                sub / rf_render,
                wpoll / wf,
                wwrite / wf,
                self.prof_pool_ms / n,
                self.prof_present_ms / n,
            );
        }
    }
}

impl ApplicationHandler for Recorder {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let (vw, vh) = self.size;
        // 进度窗口固定尺寸（与视频尺寸解耦，避免随画面比例变化）。
        let (ww, wh) = (PROGRESS_W, PROGRESS_H);
        #[allow(unused_mut)]
        let mut attrs = Window::default_attributes()
            .with_title("ch-phi-rust 导出")
            .with_inner_size(winit::dpi::PhysicalSize::new(ww, wh))
            .with_window_icon(self.icon.clone());
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs = attrs.with_taskbar_icon(self.icon.clone());
        }
        let window = Arc::new(event_loop.create_window(attrs).unwrap());
        let mut renderer = Renderer::new(window.clone(), self.illustration.take(), self.msaa);
        renderer.set_vsync(false);
        // 窗口与视频尺寸解耦：RT 按视频尺寸渲染，窗口仅显示进度。
        renderer.set_render_size(vw, vh);
        renderer.set_render_scale(self.scale);
        let rsize = [vw as f32, vh as f32];
        renderer.set_viewport(rsize, Fit::Contain);
        renderer.set_coordinate_system([rsize[0] / 2.0, rsize[1] / 2.0], true);

        let (child, stdin) = spawn_ffmpeg(&self.ffmpeg, &self.enc_args, &self.music_path, &self.sfx_wav, &self.out, FPS, vw, vh, self.total as f32 / FPS as f32);
        self.child = Some(child);
        // 零拷贝导出：主线程只渲染/提交；写盘线程等待提交、map 回读缓冲并直接写管道。
        let targets = renderer.export_targets();
        let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel::<(usize, wgpu::SubmissionIndex)>(crate::renderer::EXPORT_SLOTS);
        let (free_tx, free_rx) = std::sync::mpsc::channel::<usize>();
        for i in 0..targets.buffers.len() {
            let _ = free_tx.send(i);
        }
        let (written_tx, written_rx) = std::sync::mpsc::channel::<()>();
        let stats = Arc::new(Mutex::new(WriterStats::default()));
        let stats_thread = stats.clone();
        self.writer = Some(std::thread::spawn(move || {
            let mut sin = stdin;
            let device = targets.device;
            let _queue = targets.queue; // 保持 Queue 存活
            let buffers = targets.buffers;
            let padded = targets.padded_bytes_per_row as usize;
            let h = targets.height as usize;
            while let Ok((slot, sub)) = frame_rx.recv() {
                let t0 = Instant::now();
                let buffer = &buffers[slot];
                let slice = buffer.slice(..);
                let (mtx, mrx) = std::sync::mpsc::channel();
                slice.map_async(wgpu::MapMode::Read, move |r| { let _ = mtx.send(r); });
                // 只等这一帧的提交，不阻塞后续帧的 GPU 执行。
                let _ = device.poll(wgpu::PollType::Wait { submission_index: Some(sub), timeout: None });
                let _ = mrx.recv();
                let t1 = Instant::now();
                let mut ok = true;
                {
                    let data = slice.get_mapped_range().unwrap();
                    // 直接从映射内存写管道（含 padding，ffmpeg 用 crop 裁回原宽）。
                    if sin.write_all(&data[..padded * h]).is_err() {
                        ok = false;
                    }
                }
                buffer.unmap();
                let t2 = Instant::now();
                {
                    let mut s = stats_thread.lock().unwrap();
                    s.poll_ms += (t1 - t0).as_secs_f64() * 1000.0;
                    s.write_ms += (t2 - t1).as_secs_f64() * 1000.0;
                    s.frames += 1;
                }
                let _ = free_tx.send(slot);
                let _ = written_tx.send(());
                if !ok {
                    break;
                }
            }
        }));
        self.frame_tx = Some(frame_tx);
        self.free_rx = Some(free_rx);
        self.written_rx = Some(written_rx);
        self.writer_stats = Some(stats);
        self.start = Instant::now();
        self.last_report = Instant::now();
        self.window = Some(window.clone());
        self.renderer = Some(renderer);
        window.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: winit::window::WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => { self.finish(); event_loop.exit(); }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed {
                    if let Key::Named(NamedKey::Escape) = event.logical_key { self.finish(); event_loop.exit(); }
                }
            }
            WindowEvent::RedrawRequested => self.step(event_loop),
            _ => {}
        }
    }
}

/// 选择视频编码器：优先硬件加速（NVENC → QSV → AMF），不可用则回退 libx264。
/// `preset`/`cq` 仅作用于 NVENC；未指定时保持原有的 p5/cq19。
fn pick_video_encoder(ffmpeg: &Path, preset: Option<&str>, cq: Option<u32>) -> (&'static str, Vec<String>) {
    let nv_preset = preset.unwrap_or("p5");
    let nv_cq = cq.unwrap_or(19).to_string();
    let nvenc: Vec<String> = ["-c:v", "h264_nvenc", "-preset", nv_preset, "-rc", "vbr", "-cq", nv_cq.as_str(), "-b:v", "0", "-pix_fmt", "yuv420p"]
        .iter().map(|s| s.to_string()).collect();
    let qsv: Vec<String> = ["-c:v", "h264_qsv", "-global_quality", "19", "-pix_fmt", "nv12"].iter().map(|s| s.to_string()).collect();
    let amf: Vec<String> = ["-c:v", "h264_amf", "-quality", "balanced", "-qp_i", "18", "-qp_p", "18", "-pix_fmt", "yuv420p"].iter().map(|s| s.to_string()).collect();
    let candidates: [(&'static str, Vec<String>); 3] = [("h264_nvenc", nvenc), ("h264_qsv", qsv), ("h264_amf", amf)];
    for (name, args) in candidates {
        if encoder_works(ffmpeg, &args) {
            return (name, args);
        }
    }
    ("libx264", vec!["-c:v", "libx264", "-preset", "medium", "-crf", "18", "-pix_fmt", "yuv420p"].iter().map(|s| s.to_string()).collect())
}

/// 用候选参数试编码一小段，判断该编码器与参数是否真的可用（列出≠运行时可用）。
fn encoder_works(ffmpeg: &Path, enc_args: &[String]) -> bool {
    Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=black:s=256x256:d=0.1"])
        .args(enc_args)
        .args(["-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// 启动 ffmpeg：stdin = 原始 BGR0 帧（回读缓冲的 BGRA，仅 alpha 被忽略；
/// 实测与 bgra 输入编码结果逐字节一致，但 swscale 路径更快），音频 = 音乐文件 + 打击音轨，`amix` 混合后编码。
fn spawn_ffmpeg(ffmpeg: &Path, enc_args: &[String], music: &str, sfx_wav: &Path, out: &str, fps: u32, w: u32, h: u32, dur: f32) -> (Child, Box<dyn Write + Send>) {
    // 回读缓冲每行按 256 字节对齐，实际宽度会大于 w；用 crop 裁回 w（x=0，丢弃行尾 padding），
    // 可见像素与原来逐行剥离完全一致，但省掉主线程的逐行拷贝。
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded = ((w * 4 + align - 1) / align) * align;
    let padded_w = padded / 4;
    // 偶数尺寸时 scale 是恒等变换，省掉；奇数才需要补成偶数。两者都为空时用 null 占位，
    // 保证 `[0:v]...[v]` 滤波器链合法。
    let mut video_filters: Vec<String> = Vec::new();
    if padded_w != w {
        video_filters.push(format!("crop={w}:{h}:0:0"));
    }
    if w % 2 != 0 || h % 2 != 0 {
        video_filters.push("scale=trunc(iw/2)*2:trunc(ih/2)*2".to_string());
    }
    if video_filters.is_empty() {
        video_filters.push("null".to_string());
    }
    let filter = format!(
        "[0:v]{}[v];[1:a][2:a]amix=inputs=2:duration=first:normalize=0[a]",
        video_filters.join(",")
    );
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-loglevel", "warning"])
        .args(["-f", "rawvideo", "-pixel_format", "bgr0", "-video_size", &format!("{padded_w}x{h}"), "-framerate", &fps.to_string(), "-i", "pipe:0"])
        .arg("-i").arg(music)
        .arg("-i").arg(sfx_wav)
        .args(["-filter_complex", &filter])
        .args(["-map", "[v]"]);
    // 仅性能诊断：跳过编码与封装，直接丢弃（测管道/读取上限）。
    if std::env::var_os("CH_PHI_NULL_SINK").is_some() {
        cmd.args(["-map", "[a]", "-c:a", "pcm_s16le", "-f", "null", "-"]);
    } else {
        cmd.args(["-map", "[a]"])
            .args(enc_args)
            .args(["-fps_mode", "passthrough", "-c:a", "aac", "-b:a", "192k"])
            .args(["-t", &format!("{dur:.6}")])
            .arg(out);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // 可选的大缓冲匿名管道：标准库管道默认只有几 KB，1440p 每帧 6MB 会产生上千次 WriteFile。
    #[cfg(windows)]
    let big = std::env::var("CH_PHI_PIPE_MB")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .and_then(|mb| create_big_pipe(mb.saturating_mul(1024 * 1024)));
    #[cfg(not(windows))]
    let big: Option<(std::fs::File, std::fs::File)> = None;
    if let Some((read, write)) = big {
        cmd.stdin(Stdio::from(read));
        let child = cmd.spawn().expect("启动 ffmpeg 失败（请确认 ffmpeg.exe 可用）");
        (child, Box::new(write))
    } else {
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn().expect("启动 ffmpeg 失败（请确认 ffmpeg.exe 可用）");
        let stdin = child.stdin.take().expect("无法获取 ffmpeg stdin");
        (child, Box::new(stdin))
    }
}

/// 创建带指定建议缓冲区的匿名管道，仅读端可被 ffmpeg 继承；返回 `(读端, 写端)`。
#[cfg(windows)]
fn create_big_pipe(size: u32) -> Option<(std::fs::File, std::fs::File)> {
    use std::os::windows::io::FromRawHandle;
    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        security_descriptor: *mut core::ffi::c_void,
        inherit_handle: i32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreatePipe(read: *mut *mut core::ffi::c_void, write: *mut *mut core::ffi::c_void, attrs: *const SecurityAttributes, size: u32) -> i32;
        fn SetHandleInformation(handle: *mut core::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    unsafe {
        let attrs = SecurityAttributes {
            n_length: std::mem::size_of::<SecurityAttributes>() as u32,
            security_descriptor: std::ptr::null_mut(),
            inherit_handle: 0,
        };
        let mut read: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut write: *mut core::ffi::c_void = std::ptr::null_mut();
        if CreatePipe(&mut read, &mut write, &attrs, size) == 0 {
            return None;
        }
        // 只让子进程继承读端，写端留在本进程（否则子进程也持写端，EOF 永远不到）。
        if SetHandleInformation(read, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
            return None;
        }
        Some((std::fs::File::from_raw_handle(read), std::fs::File::from_raw_handle(write)))
    }
}

// ---- 打击音轨生成 ----

/// 一段解码后的音频（交错立体声 f32，采样率 `SFX_RATE`）。
struct Clip {
    data: Vec<f32>,
}

impl Clip {
    fn frames(&self) -> usize { self.data.len() / 2 }
}

/// 解码一段 wav（PCM/float），输出交错立体声 f32（必要时重采样到 `SFX_RATE`）。
fn decode_wav(bytes: &[u8]) -> Clip {
    let mut pos = 12usize;
    let mut fmt = (1u16, 1u16, 0u32, 16u16);
    let mut data: &[u8] = &[];
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]]) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= bytes.len() {
            fmt.0 = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
            fmt.1 = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
            fmt.2 = u32::from_le_bytes([bytes[body + 4], bytes[body + 5], bytes[body + 6], bytes[body + 7]]);
            fmt.3 = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
        } else if id == b"data" {
            let end = (body + size).min(bytes.len());
            data = &bytes[body..end];
        }
        pos = body + size + (size & 1);
    }
    let (ch, rate, bits, afmt) = (fmt.1.max(1) as usize, fmt.2.max(1), fmt.3 as usize, fmt.0);
    let bytes_per = (bits / 8).max(1);
    let stride = ch * bytes_per;
    let n = if stride > 0 { data.len() / stride } else { 0 };
    let mut src: Vec<f32> = Vec::with_capacity(n * ch);
    for i in 0..n {
        for c in 0..ch {
            let o = i * stride + c * bytes_per;
            let s = match (afmt, bits) {
                (3, 32) => f32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]),
                (1, 8) => (data[o] as f32 - 128.0) / 128.0,
                (1, 16) => i16::from_le_bytes([data[o], data[o + 1]]) as f32 / 32768.0,
                (1, 24) => {
                    let v = ((data[o + 2] as i32) << 16 | (data[o + 1] as i32) << 8 | data[o] as i32) << 8;
                    (v >> 8) as f32 / 8_388_608.0
                }
                (1, 32) => i32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]) as f32 / 2_147_483_648.0,
                _ => 0.0,
            };
            src.push(s);
        }
    }
    // 统一为立体声
    let mut stereo: Vec<f32> = Vec::with_capacity(n * 2);
    for i in 0..n {
        let l = src[i * ch];
        let r = if ch >= 2 { src[i * ch + 1] } else { l };
        stereo.push(l);
        stereo.push(r);
    }
    resample_to_sfx(stereo, rate, n)
}

/// 把交错立体声从 `rate` 重采样到 [`SFX_RATE`]。
fn resample_to_sfx(stereo: Vec<f32>, rate: u32, n: usize) -> Clip {
    if rate == SFX_RATE || n == 0 {
        return Clip { data: stereo };
    }
    let out_frames = ((n as f64) * SFX_RATE as f64 / rate as f64).round() as usize;
    let mut out = vec![0f32; out_frames * 2];
    for i in 0..out_frames {
        let src_pos = i as f64 * rate as f64 / SFX_RATE as f64;
        let i0 = src_pos.floor() as usize;
        let i1 = (i0 + 1).min(n - 1);
        let f = (src_pos - i0 as f64) as f32;
        for c in 0..2 {
            let a = stereo[i0.min(n - 1) * 2 + c];
            let b = stereo[i1 * 2 + c];
            out[i * 2 + c] = a + (b - a) * f;
        }
    }
    Clip { data: out }
}

/// 解码一段内嵌音频（wav 自解；mp3/aac 等交给 `sasa` 的 symphonia 解码），
/// 输出交错立体声 f32 并重采样到 [`SFX_RATE`]。
fn decode_audio(key: &str) -> Clip {
    let bytes = crate::embedded::expect(key);
    if key.ends_with(".wav") {
        return decode_wav(bytes);
    }
    let (frames, rate) = sasa::AudioClip::decode(bytes.to_vec())
        .unwrap_or_else(|e| panic!("解码打击音效 {key} 失败: {e}"));
    let n = frames.len();
    let mut stereo = Vec::with_capacity(n * 2);
    for f in &frames {
        stereo.push(f.0);
        stereo.push(f.1);
    }
    resample_to_sfx(stereo, rate, n)
}

/// 把打击音效按事件时间铺成一条与音乐等长的立体声轨，写入临时 f32 wav。
fn generate_sfx_wav(events: &[(f32, usize)], music_len: f32, mode: render_chart::SfxMode) -> std::io::Result<PathBuf> {
    let clips: Vec<Clip> = match mode {
        render_chart::SfxMode::Default => vec![
            decode_wav(crate::embedded::expect("audio/tap.wav")),
            decode_wav(crate::embedded::expect("audio/drag.wav")),
            decode_wav(crate::embedded::expect("audio/flick.wav")),
        ],
        render_chart::SfxMode::Random => {
            let keys = render_chart::random_sfx_keys();
            println!("随机打击音效：{} 个音频（audio/idk/）", keys.len());
            keys.iter().map(|k| decode_audio(k)).collect()
        }
    };
    let total_frames = ((music_len * SFX_RATE as f32).ceil() as usize) + SFX_RATE as usize; // 多留 1s
    let mut buf = vec![0f32; total_frames * 2];
    let mut placed = 0usize;
    if !clips.is_empty() {
        for &(t, kind) in events {
            let clip = &clips[kind.min(clips.len() - 1)];
            let start = (t.max(0.0) * SFX_RATE as f32).round() as usize;
            for i in 0..clip.frames() {
                let d = (start + i) * 2;
                if d + 1 >= buf.len() { break; }
                buf[d] += clip.data[i * 2];
                buf[d + 1] += clip.data[i * 2 + 1];
            }
            placed += 1;
        }
    }
    println!("打击音效：{} 个事件，已混入音轨。", placed);
    let path = std::env::temp_dir().join("ch_phi_sfx_track.wav");
    write_wav_f32(&path, &buf, 2, SFX_RATE)?;
    Ok(path)
}

/// 写 32-bit float WAV。
fn write_wav_f32(path: &Path, samples: &[f32], channels: u16, rate: u32) -> std::io::Result<()> {
    let bits = 32u16;
    let block_align = channels * bits / 8;
    let byte_rate = rate * block_align as u32;
    let data_len = (samples.len() * 4) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 4);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples { out.extend_from_slice(&s.to_le_bytes()); }
    std::fs::write(path, out)
}
