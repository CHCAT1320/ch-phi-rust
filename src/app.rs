use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sasa::{AudioManager, Music};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowId};

use crate::chart_fv::Chart;
use crate::render_block;
use crate::render_chart::{self, ChartRuntime};
use crate::renderer::{Fit, Renderer};

/// 窗口标题。
const WINDOW_TITLE: &str = "ch-phi-rust";

/// 窗口逻辑宽度（4:3 比例）。
const WINDOW_WIDTH: f64 = 800.0;

/// 窗口逻辑高度（4:3 比例）。
const WINDOW_HEIGHT: f64 = 600.0;

/// 渲染线程句柄：主线程通过它把窗口尺寸变化发给渲染线程，并在退出时停止它。
struct Engine {
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Engine {
    /// 停止并等待渲染线程结束（会随之释放 surface）。
    fn stop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 应用主体：主线程只负责窗口与事件；实际渲染在独立线程中持续进行。
///
/// 这样即使 Windows 在拖动/缩放窗口时进入系统模态循环阻塞主线程，
/// 渲染线程仍能继续绘制与呈现，画面不会停住。
pub struct App {
    /// 应用窗口；在 `resumed` 中创建。
    window: Option<Arc<Window>>,
    /// 渲染线程句柄。
    engine: Option<Engine>,
    /// 音频管理器（用于设备异常恢复）。
    audio: Option<AudioManager>,
    /// 待交给渲染线程的谱面。
    chart: Option<Chart>,
    /// 待交给渲染线程的音乐。
    music: Option<Music>,
    /// 待交给渲染线程的谱面运行时（打击音效/特效状态）。
    runtime: Option<ChartRuntime>,
    /// 背景图路径（`IllustrationBlur.0.png`，可能不存在）。
    illustration: Option<String>,
    /// 窗口图标（内嵌 `assets/icon/icon.jpg` 解码而来）。
    icon: Option<winit::window::Icon>,
    /// 游戏画面缩放比例（`--size`，1.0 = 铺满）。
    render_scale: f32,
    /// MSAA 采样数（`--msaa`）。
    msaa: u32,
    /// 播放目标帧率（`--fps`，`None`/0 = 不限制）。
    target_fps: Option<u32>,
    /// 播放是否开启垂直同步（`--vsync`）。
    vsync: bool,
}

impl App {
    /// 创建应用，接收已初始化的音频、谱面、音乐与谱面运行时。
    pub fn new(
        audio: AudioManager,
        chart: Chart,
        music: Music,
        runtime: ChartRuntime,
        illustration: Option<String>,
        icon: Option<winit::window::Icon>,
        render_scale: Option<f32>,
        msaa: u32,
        target_fps: Option<u32>,
        vsync: bool,
    ) -> Self {
        Self {
            window: None,
            engine: None,
            audio: Some(audio),
            chart: Some(chart),
            music: Some(music),
            runtime: Some(runtime),
            illustration,
            icon,
            render_scale: render_scale.unwrap_or(1.0).max(0.01),
            msaa,
            target_fps: target_fps.filter(|&n| n > 0),
            vsync,
        }
    }
}

impl ApplicationHandler for App {
    /// 窗口系统就绪时创建窗口与渲染器，并启动渲染线程。
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // 已初始化则直接返回，避免重复创建
        if self.window.is_some() {
            return;
        }

        // 可任意缩放的窗口
        #[allow(unused_mut)]
        let mut attributes = Window::default_attributes()
            .with_title(WINDOW_TITLE)
            .with_inner_size(LogicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT))
            .with_window_icon(self.icon.clone());
        // `with_window_icon` 在 Windows 上只设置小图标（标题栏）；任务栏用的是大图标，
        // 需通过平台扩展单独设置 `taskbar_icon`。
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes = attributes.with_taskbar_icon(self.icon.clone());
        }

        let window = Arc::new(event_loop.create_window(attributes).unwrap());
        // 窗口创建后再设置一次图标：部分 Windows 版本在创建时设置的任务栏大图标会被外壳忽略。
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowExtWindows;
            window.set_window_icon(self.icon.clone());
            window.set_taskbar_icon(self.icon.clone());
        }
        let renderer = Renderer::new(window.clone(), self.illustration.take(), self.msaa);

        // 启动渲染线程
        let running = Arc::new(AtomicBool::new(true));
        let chart = self.chart.take().unwrap();
        let music = self.music.take().unwrap();
        let runtime = self.runtime.take().unwrap();
        let running_thread = Arc::clone(&running);
        let render_window = Arc::clone(&window);
        let render_scale = self.render_scale;
        let target_fps = self.target_fps;
        let vsync = self.vsync;
        let handle = thread::spawn(move || {
            render_loop(renderer, chart, music, runtime, render_window, running_thread, render_scale, target_fps, vsync);
        });

        self.window = Some(window);
        self.engine = Some(Engine {
            running,
            handle: Some(handle),
        });
    }

    /// 处理窗口事件：关闭与尺寸变化（尺寸变化仅用于音频恢复）。
    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            // 用户关闭窗口：先停渲染线程再退出
            WindowEvent::CloseRequested => {
                if let Some(engine) = &mut self.engine {
                    engine.stop();
                }
                event_loop.exit();
            }
            // 尺寸变化只用于音频恢复；渲染线程自行轮询窗口大小（见 `render_loop`），
            // 因为拖动/缩放窗口期间 winit 会把 `Resized` 缓冲到松开鼠标后才派发。
            WindowEvent::Resized(_) => {
                if let Some(audio) = &mut self.audio {
                    audio.recover_if_needed().ok();
                }
            }
            _ => {}
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // 确保渲染线程先结束，再释放窗口
        if let Some(engine) = &mut self.engine {
            engine.stop();
        }
    }
}

/// 渲染线程主循环：持续绘制并呈现，直到 `running` 置为 false。
fn render_loop(
    mut renderer: Renderer,
    chart: Chart,
    music: Music,
    mut     runtime: ChartRuntime,
    window: Arc<Window>,
    running: Arc<AtomicBool>,
    render_scale: f32,
    target_fps: Option<u32>,
    vsync: bool,
) {
    // `--size` 的游戏画面缩放（之前只在导出模式生效，播放模式被丢弃）。
    renderer.set_render_scale(render_scale);
    // 垂直同步只在启动时设置一次（`--vsync`）；默认关闭（不限帧）。
    renderer.set_vsync(vsync);
    // `--fps N`：按绝对时间轴对齐帧；`None`/0 表示不限制。
    let frame_dur = target_fps.map(|n| Duration::from_secs_f32(1.0 / n as f32));
    let profile = std::env::var_os("CH_PHI_PROFILE").is_some();
    let offscreen_bench = std::env::var_os("CH_PHI_BENCH").is_some();
    // 不限帧且不是离屏基准时启用「批处理提交 + 呈现解耦」。
    let batch_mode = frame_dur.is_none() && !offscreen_bench;
    let mut bench_frames = 0u64;
    // pos, block, chart, prep+record, acquire, submit, present（均为累计毫秒）
    let mut pf = [0f64; 7];
    let mut pframes = 0u64;
    let mut prof_win = Instant::now();
    let mut last_report = Instant::now();
    let mut in_flight: std::collections::VecDeque<wgpu::SubmissionIndex> = std::collections::VecDeque::new();
    let mut batch_no = 0usize;
    let mut last_present = Instant::now() - Duration::from_secs(1);
    const PRESENT_INTERVAL: Duration = Duration::from_millis(8);
    let start = Instant::now();
    let initial = renderer.window_size();
    let mut last_size = [initial[0] as u32, initial[1] as u32];

    while running.load(Ordering::Relaxed) {
        let frame_start = Instant::now();
        // 直接轮询窗口物理尺寸。Windows 在拖动/缩放时进入系统模态循环，winit 会把
        // `Resized` 缓冲到松手后才派发，若只依赖该事件，拖动期间判定线尺寸不变、
        // 交换链也不重配，看起来就是「窗口不刷新」。轮询可绕开这个缓冲。
        let physical = window.inner_size();
        let size = [physical.width, physical.height];
        if size[0] > 0 && size[1] > 0 && size != last_size {
            last_size = size;
            renderer.resize(size[0], size[1]);
        }

        if batch_mode {
            // 环形槽复用前，等待“两批之前”的提交完成（保持 CPU/GPU 重叠）。
            while in_flight.len() >= 2 {
                if let Some(old) = in_flight.pop_front() {
                    renderer.wait_submission(old);
                }
            }
            let base = (batch_no % 2) * crate::renderer::PLAY_BATCH;
            let mut encoder = renderer.make_encoder();
            let mut targets: Vec<crate::renderer::PlayTarget> = Vec::with_capacity(crate::renderer::PLAY_BATCH);
            let mut presented = false;
            for i in 0..crate::renderer::PLAY_BATCH {
                let slot = base + i;
                let want_present = i + 1 == crate::renderer::PLAY_BATCH
                    && last_present.elapsed() >= PRESENT_INTERVAL;
                let ta0 = Instant::now();
                let mut target = renderer.acquire_play_target(want_present);
                if target.is_none() {
                    target = renderer.acquire_play_target(false);
                }
                let Some(target) = target else { continue };
                let ta1 = Instant::now();

                renderer.clear();
                let size = renderer.window_size();
                renderer.set_viewport(size, Fit::Contain);
                renderer.set_coordinate_system([size[0] / 2.0, size[1] / 2.0], true);

                let tp0 = Instant::now();
                let music_pos = music.position();
                let tp1 = Instant::now();
                let chart_time = music_pos - chart.offset;
                let shader_time = start.elapsed().as_secs_f32();
                let tb0 = Instant::now();
                render_block::render(&mut renderer, &chart.block_area_list, chart_time, shader_time);
                let tb1 = Instant::now();
                let tc0 = Instant::now();
                render_chart::render(&mut renderer, &chart, &mut runtime, music_pos);
                let tc1 = Instant::now();

                if render_scale < 1.0 {
                    let sc = render_scale;
                    let green = [0.30, 0.85, 0.42, 1.0];
                    let th = 4.0;
                    let tw = 2.0 * th / size[0];
                    let thh = 2.0 * th / size[1];
                    renderer.draw_rect_ndc([0.0, sc - thh / 2.0], [2.0 * sc, thh], green);
                    renderer.draw_rect_ndc([0.0, -sc + thh / 2.0], [2.0 * sc, thh], green);
                    renderer.draw_rect_ndc([-sc + tw / 2.0, 0.0], [tw, 2.0 * sc], green);
                    renderer.draw_rect_ndc([sc - tw / 2.0, 0.0], [tw, 2.0 * sc], green);
                }

                let tpr0 = Instant::now();
                let (block_count, line_count) = renderer.prepare_slot(slot);
                renderer.record_slot(&mut encoder, &target.view, slot, block_count, line_count);
                let tpr1 = Instant::now();

                if profile {
                    pf[0] += (tp1 - tp0).as_secs_f64() * 1000.0;
                    pf[1] += (tb1 - tb0).as_secs_f64() * 1000.0;
                    pf[2] += (tc1 - tc0).as_secs_f64() * 1000.0;
                    pf[3] += (tpr1 - tpr0).as_secs_f64() * 1000.0;
                    pf[4] += (ta1 - ta0).as_secs_f64() * 1000.0;
                    pframes += 1;
                }
                presented |= target.is_surface();
                targets.push(target);
            }

            let ts0 = Instant::now();
            let sub = renderer.submit_batch(encoder);
            let ts1 = Instant::now();
            let tp0 = Instant::now();
            for target in targets {
                renderer.present_target(target);
            }
            let tp1 = Instant::now();
            if profile {
                pf[5] += (ts1 - ts0).as_secs_f64() * 1000.0;
                pf[6] += (tp1 - tp0).as_secs_f64() * 1000.0;
            }
            if presented {
                last_present = Instant::now();
            }
            in_flight.push_back(sub);
            renderer.reap();
            batch_no += 1;
            renderer.tick_frames(crate::renderer::PLAY_BATCH as u32);
        } else {
            // 旧单帧路径：限帧播放或离屏基准。
            renderer.clear();
            let size = renderer.window_size();
            renderer.set_viewport(size, Fit::Contain);
            renderer.set_coordinate_system([size[0] / 2.0, size[1] / 2.0], true);

            let tp0 = Instant::now();
            let music_pos = music.position();
            let tp1 = Instant::now();
            let chart_time = music_pos - chart.offset;
            let shader_time = start.elapsed().as_secs_f32();
            let tb0 = Instant::now();
            render_block::render(&mut renderer, &chart.block_area_list, chart_time, shader_time);
            let tb1 = Instant::now();
            let tc0 = Instant::now();
            render_chart::render(&mut renderer, &chart, &mut runtime, music_pos);
            let tc1 = Instant::now();

            if render_scale < 1.0 {
                let sc = render_scale;
                let green = [0.30, 0.85, 0.42, 1.0];
                let th = 4.0;
                let tw = 2.0 * th / size[0];
                let thh = 2.0 * th / size[1];
                renderer.draw_rect_ndc([0.0, sc - thh / 2.0], [2.0 * sc, thh], green);
                renderer.draw_rect_ndc([0.0, -sc + thh / 2.0], [2.0 * sc, thh], green);
                renderer.draw_rect_ndc([-sc + tw / 2.0, 0.0], [tw, 2.0 * sc], green);
                renderer.draw_rect_ndc([sc - tw / 2.0, 0.0], [tw, 2.0 * sc], green);
            }

            let tr0 = Instant::now();
            if offscreen_bench {
                renderer.render_offscreen();
                renderer.tick_frames(1);
                bench_frames += 1;
                if bench_frames % 16 == 15 {
                    renderer.wait_idle();
                }
            } else {
                renderer.render();
            }
            let tr1 = Instant::now();

            if profile {
                pf[0] += (tp1 - tp0).as_secs_f64() * 1000.0;
                pf[1] += (tb1 - tb0).as_secs_f64() * 1000.0;
                pf[2] += (tc1 - tc0).as_secs_f64() * 1000.0;
                pf[3] += (tr1 - tr0).as_secs_f64() * 1000.0;
                pframes += 1;
            }
        }

        // 每秒打印一次状态
        if last_report.elapsed().as_secs_f32() >= 1.0 {
            last_report = Instant::now();
            println!("time: {:.2}s, fps: {:.1}", music.position(), renderer.fps());
            if profile && pframes > 0 {
                let n = pframes as f64;
                let secs = prof_win.elapsed().as_secs_f64();
                prof_win = Instant::now();
                println!(
                    "[profile] 实测 {:.1} fps；帧均：pos={:.3} block={:.3} chart={:.3} 准备+录制={:.3} 取目标={:.3} 提交={:.3} 呈现={:.3}ms",
                    n / secs, pf[0] / n, pf[1] / n, pf[2] / n, pf[3] / n, pf[4] / n, pf[5] / n, pf[6] / n
                );
                pf = [0f64; 7];
                pframes = 0;
            }
        }

        // 帧步进：有限帧率时按截止时间 sleep + 自旋；不限帧时让出线程。
        match frame_dur {
            Some(dur) => {
                let deadline = frame_start + dur;
                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let remain = deadline - now;
                    if remain > Duration::from_millis(1) {
                        thread::sleep(remain - Duration::from_micros(500));
                    } else {
                        std::hint::spin_loop();
                    }
                }
            }
            None => {
                // 不限帧：先短暂自旋避开调度器往返，再让出线程（避免长期占满一个核）。
                let until = Instant::now() + Duration::from_micros(20);
                while Instant::now() < until {
                    std::hint::spin_loop();
                }
                std::thread::yield_now();
            }
        }
    }
}

