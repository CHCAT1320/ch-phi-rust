//! 谱面渲染：按时间绘制判定线（移动 / 旋转 / 消失）。
//!
//! 坐标与时间语义参考 <https://docs.lchzh.net/learning/phigros/>：
//! - 移动事件位置为 `formatVersion = 3` 的归一化坐标（左下角为原点，右上角为 (1, 1)）；
//! - 旋转事件值为逆时针角度（单位：度）；
//! - 时间单位为 T，1 T = 1.875 / BPM 秒。

use std::collections::HashMap;

use sasa::{PlaySfxParams, Sfx};

use crate::chart_fv::{Chart, DisappearEvent, JudgeLine, MoveEvent, Note, RotateEvent, SpeedEvent};
use crate::renderer::Renderer;

/// 判定线默认归一化位置（画面中心）。
const DEFAULT_POS: [f32; 2] = [0.5, 0.5];

/// 判定线线宽（像素）。
const LINE_WIDTH: f32 = 5.0;

/// 秒 -> T 的换算系数（每 BPM）：1 T = 1.875 / BPM 秒，故 1 秒 = BPM / 1.875 T。
const T_PER_SECOND: f32 = 1.0 / 1.875;

/// 音符贴图宽度（占屏幕宽度比例）。参考实现为 `100 / 720`，其余尺寸由贴图宽高比推导。
const NOTE_WIDTH: f32 = 100.0 / 640.0;

/// `Note.position_x` 的横向单位（占屏幕宽度比例）。
const NOTE_X_UNIT: f32 = 0.05625;

/// 音符纵向距离单位（占屏幕高度比例）：非 Hold `Y = η·(pN − PJ(t))·0.6H`，`η = note.speed`。
const NOTE_Y_UNIT: f32 = 0.6;

/// 打击特效显示时长（秒）。
const HIT_DURATION: f32 = 0.5;

/// 主打击特效（空心矩形）基准边长（相对 `note_width`）。
const HIT_SIZE: f32 = 0.95;

/// 打击特效金色小方块（sparks）的飞散距离与边长（相对 `note_width`）。
const SPARK_OFFSET: f32 = 120.0 / 100.0;
const SPARK_SIZE: f32 = 15.0 / 100.0;

/// 音符「实时垂直距离」上限：`speed·currentFloorPosition` 超过它即不可见（2H，docs 实测）。
const FAR_LIMIT: f32 = 3.3333336;

/// 默认打击音效在 [`ChartRuntime::sfx`] 中的下标。
const SFX_TAP: usize = 0;
const SFX_DRAG: usize = 1;
const SFX_FLICK: usize = 2;

/// 打击音效播放模式。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SfxMode {
    /// 默认：按音符类型选 `tap`/`drag`/`flick`。
    Default,
    /// 随机：每次命中从 `assets/audio/idk/` 随机取一个。
    Random,
}

/// 已加载的打击音效集合（实时播放用）。
pub enum SfxSet {
    Default([Sfx; 3]),
    Random(Vec<Sfx>),
}

impl SfxSet {
    pub fn mode(&self) -> SfxMode {
        match self {
            SfxSet::Default(_) => SfxMode::Default,
            SfxSet::Random(_) => SfxMode::Random,
        }
    }
}

/// `assets/audio/idk/` 下的随机打击音效资源键（按路径排序，保证播放与导出取序一致）。
pub fn random_sfx_keys() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = crate::embedded::FILES
        .iter()
        .map(|(k, _)| *k)
        .filter(|k| k.starts_with("audio/idk/"))
        .collect();
    v.sort_unstable();
    v
}

/// 默认打击音效（tap / drag / flick）改为三种哔声，运行时合成 16-bit PCM WAV。
///
/// `kind`：0 = tap（A5）、1 = drag（D5）、2 = flick（D6）。三种音高/时长略有区别，
/// 便于区分音符类型；带淡入淡出，避免爆音。
pub fn beep_wav(kind: usize) -> Vec<u8> {
    const RATE: u32 = 44_100;
    let (freq, dur, vol) = match kind {
        1 => (587.33_f32, 0.09_f32, 0.90_f32), // drag：D5
        2 => (1174.66_f32, 0.07_f32, 0.85_f32), // flick：D6
        _ => (880.0_f32, 0.08_f32, 0.95_f32),  // tap：A5
    };
    let n = (RATE as f32 * dur) as usize;
    let mut pcm = Vec::with_capacity(n * 4);
    for i in 0..n {
        let t = i as f32 / RATE as f32;
        let phase = std::f32::consts::TAU * freq * t;
        // 3ms 淡入 + 末 20ms 淡出，中间保持满幅（梯形包络），比整体衰减更响且不增加峰值。
        let attack = (t / 0.003).min(1.0);
        let release = ((dur - t) / 0.02).clamp(0.0, 1.0);
        let env = attack.min(release);
        let s = (phase.sin() * env * vol * i16::MAX as f32) as i16;
        let bytes = s.to_le_bytes();
        // 双声道（左右相同），与内嵌打击音效格式保持一致。
        pcm.extend_from_slice(&bytes);
        pcm.extend_from_slice(&bytes);
    }
    wav_pcm16_stereo(&pcm, RATE)
}

/// 把 16-bit 立体声 PCM 数据封装成标准 WAV。
fn wav_pcm16_stereo(pcm: &[u8], rate: u32) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // stereo
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes()); // byte rate
    out.extend_from_slice(&4u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// 判定线事件共有的时间字段（单位 T）。
trait TimeEvent {
    fn start_time(&self) -> f32;
    fn end_time(&self) -> f32;
}

impl TimeEvent for MoveEvent {
    fn start_time(&self) -> f32 {
        self.start_time
    }
    fn end_time(&self) -> f32 {
        self.end_time
    }
}

impl TimeEvent for RotateEvent {
    fn start_time(&self) -> f32 {
        self.start_time
    }
    fn end_time(&self) -> f32 {
        self.end_time
    }
}

impl TimeEvent for DisappearEvent {
    fn start_time(&self) -> f32 {
        self.start_time
    }
    fn end_time(&self) -> f32 {
        self.end_time
    }
}

/// `formatVersion = 2` 编辑器谱面事件的缓动字段。
///
/// 该格式（Re:PhiEdit / PhigrosPlayer 系导出）的判定线事件在官谱 v3 的
/// `startTime` / `start` / `end` 之外，还带 `easeType` / `easeType2` / `useEndNode`：
/// 区间内按缓动曲线取值，`useEndNode` 决定区间终点取本事件的 `end` 还是下一事件的 `start`。
trait V2Event {
    fn ev_start_time(&self) -> f32;
    fn ev_start(&self) -> f32;
    fn ev_end(&self) -> f32;
    fn ev_start2(&self) -> f32;
    fn ev_end2(&self) -> f32;
    fn ev_ease_type(&self) -> i32;
    fn ev_ease_type2(&self) -> i32;
    fn ev_use_end_node(&self) -> bool;
}

impl V2Event for MoveEvent {
    fn ev_start_time(&self) -> f32 {
        self.start_time
    }
    fn ev_start(&self) -> f32 {
        self.start
    }
    fn ev_end(&self) -> f32 {
        self.end
    }
    fn ev_start2(&self) -> f32 {
        self.start2
    }
    fn ev_end2(&self) -> f32 {
        self.end2
    }
    fn ev_ease_type(&self) -> i32 {
        self.ease_type
    }
    fn ev_ease_type2(&self) -> i32 {
        self.ease_type2
    }
    fn ev_use_end_node(&self) -> bool {
        self.use_end_node.unwrap_or(false)
    }
}

impl V2Event for RotateEvent {
    fn ev_start_time(&self) -> f32 {
        self.start_time
    }
    fn ev_start(&self) -> f32 {
        self.start
    }
    fn ev_end(&self) -> f32 {
        self.end
    }
    fn ev_start2(&self) -> f32 {
        0.0
    }
    fn ev_end2(&self) -> f32 {
        0.0
    }
    fn ev_ease_type(&self) -> i32 {
        self.ease_type
    }
    fn ev_ease_type2(&self) -> i32 {
        0
    }
    fn ev_use_end_node(&self) -> bool {
        self.use_end_node.unwrap_or(false)
    }
}

impl V2Event for DisappearEvent {
    fn ev_start_time(&self) -> f32 {
        self.start_time
    }
    fn ev_start(&self) -> f32 {
        self.start
    }
    fn ev_end(&self) -> f32 {
        self.end
    }
    fn ev_start2(&self) -> f32 {
        0.0
    }
    fn ev_end2(&self) -> f32 {
        0.0
    }
    fn ev_ease_type(&self) -> i32 {
        self.ease_type
    }
    fn ev_ease_type2(&self) -> i32 {
        0
    }
    fn ev_use_end_node(&self) -> bool {
        self.use_end_node.unwrap_or(false)
    }
}

/// 采样后的线性事件（与官谱 v3 事件同构）。
#[derive(Clone, Copy)]
struct CompatEvent {
    start_time: f32,
    end_time: f32,
    start: f32,
    end: f32,
    start2: f32,
    end2: f32,
}

impl From<CompatEvent> for MoveEvent {
    fn from(e: CompatEvent) -> Self {
        Self {
            start_time: e.start_time,
            end_time: e.end_time,
            start: e.start,
            end: e.end,
            start2: e.start2,
            end2: e.end2,
            ease_type: 0,
            ease_type2: 0,
            use_end_node: None,
        }
    }
}

/// 缓动取值：区间外分别钳到起止值（对应 `GetEaseProgress`）。
fn get_ease_progress(ease_type: i32, progress: f32) -> f32 {
    if progress < 0.0 {
        0.0
    } else if progress > 1.0 {
        1.0
    } else {
        crate::render_block::ease(ease_type, progress)
    }
}

/// 把带缓动的 v2 事件列表采样为线性事件列表（与 `SaveAsNewFormat` 的
/// `ToCompatibilityEvents` 语义一致）。
///
/// 每个原始事件覆盖 `[startTime, next.startTime)`：终点值由 `useEndNode` 决定
/// （本事件 `end` 或下一事件 `start`），并按 `easeType` / `easeType2` 采样。
fn to_compat_events<T: V2Event>(events: &[T], is_move: bool) -> Vec<CompatEvent> {
    let (init, init2) = if is_move { (0.5, 0.5) } else { (0.0, 0.0) };
    let mut result = vec![CompatEvent {
        start_time: -999999.0,
        end_time: 1e9,
        start: init,
        end: init,
        start2: init2,
        end2: init2,
    }];

    for (k, thise) in events.iter().enumerate() {
        let uen = thise.ev_use_end_node();

        if k == 0 {
            let s = thise.ev_start();
            result[0].start = s;
            result[0].end = s;
            result[0].end_time = thise.ev_start_time();
            if is_move {
                let s2 = thise.ev_start2();
                result[0].start2 = s2;
                result[0].end2 = s2;
            }
        }

        if k + 1 < events.len() {
            let nexte = &events[k + 1];
            let next_start_time = nexte.ev_start_time();
            let this_start_time = thise.ev_start_time();

            if thise.ev_ease_type() == 0 && (!is_move || thise.ev_ease_type2() == 0) {
                result.push(CompatEvent {
                    start_time: this_start_time,
                    end_time: next_start_time,
                    start: thise.ev_start(),
                    end: if uen { thise.ev_end() } else { nexte.ev_start() },
                    start2: if is_move { thise.ev_start2() } else { 0.0 },
                    end2: if is_move {
                        if uen { thise.ev_end2() } else { nexte.ev_start2() }
                    } else {
                        0.0
                    },
                });
            } else {
                let target = if uen { thise.ev_end() } else { nexte.ev_start() };
                let target2 = if uen { thise.ev_end2() } else { nexte.ev_start2() };
                let dt = next_start_time - this_start_time;
                let mut num2 = 0.0f32;
                let mut last_sample_idx = None;

                while num2 + this_start_time < next_start_time {
                    let progress = if dt != 0.0 { num2 / dt } else { 0.0 };
                    let ce = CompatEvent {
                        start_time: num2 + this_start_time,
                        start: get_ease_progress(thise.ev_ease_type(), progress)
                            * (target - thise.ev_start())
                            + thise.ev_start(),
                        end: target,
                        end2: if is_move { target2 } else { 0.0 },
                        start2: if is_move {
                            get_ease_progress(thise.ev_ease_type2(), progress)
                                * (target2 - thise.ev_start2())
                                + thise.ev_start2()
                        } else {
                            0.0
                        },
                        end_time: next_start_time,
                    };

                    // 新采样点接管上一段的终点，使相邻采样段首尾相接。
                    if ce.start_time != this_start_time {
                        if let Some(prev) = result.last_mut() {
                            prev.end_time = ce.start_time;
                            prev.end = ce.start;
                            if is_move {
                                prev.end2 = ce.start2;
                            }
                        }
                    }

                    result.push(ce);
                    last_sample_idx = Some(result.len() - 1);

                    if dt >= 512.0 {
                        num2 += 16.0;
                    } else if dt >= 256.0 {
                        num2 += 8.0;
                    } else if dt >= 128.0 {
                        num2 += 4.0;
                    } else {
                        num2 += 1.0;
                    }
                }

                // 最后一个采样点若未到达区间终点，则保持采样值直到下一事件，
                // 让跳变发生在 `next_start_time` 处（与 `SaveAsNewFormat` 的修复点一致）。
                if let Some(idx) = last_sample_idx {
                    let last = &mut result[idx];
                    if last.start != target {
                        last.end = last.start;
                    }
                    if is_move && last.start2 != target2 {
                        last.end2 = last.start2;
                    }
                }
            }
        } else {
            result.push(CompatEvent {
                start_time: thise.ev_start_time(),
                end_time: 1e9,
                start: thise.ev_start(),
                end: thise.ev_start(),
                start2: if is_move { thise.ev_start2() } else { 0.0 },
                end2: if is_move { thise.ev_start2() } else { 0.0 },
            });
        }
    }

    if !is_move {
        for e in &mut result {
            e.start2 = 0.0;
            e.end2 = 0.0;
        }
    }

    result
}

/// 将 `formatVersion = 2` 编辑器谱面适配为内部使用的 v3 归一化线性事件。
///
/// 该格式与官谱 v3 的差异：事件带 `easeType` / `useEndNode`（需采样成线性事件）、
/// Hold 头部速度存放在 `headSpeed`；移动坐标则与 v3 相同为归一化坐标。
/// 适配后把 `formatVersion` 置为 3，下游渲染无需再区分版本。
///
/// 通过 `useEndNode` / `headSpeed` 是否存在识别编辑器 v2；官谱 v2（非 1/3 版本的
/// 中心原点、0.1H 坐标）不带这些字段，保持原有处理方式。
pub fn adapt_format_v2(chart: &mut Chart) {
    if chart.format_version != 2 {
        return;
    }

    let is_editor_v2 = chart.judge_line_list.iter().any(|line| {
        line.judge_line_move_events
            .iter()
            .any(|e| e.use_end_node.is_some())
            || line
                .judge_line_rotate_events
                .iter()
                .any(|e| e.use_end_node.is_some())
            || line
                .judge_line_disappear_events
                .iter()
                .any(|e| e.use_end_node.is_some())
            || line
                .notes_above
                .iter()
                .chain(line.notes_below.iter())
                .any(|n| n.head_speed.is_some())
    });
    if !is_editor_v2 {
        return;
    }

    for line in &mut chart.judge_line_list {
        let moves = to_compat_events(&line.judge_line_move_events, true);
        line.judge_line_move_events = moves.into_iter().map(MoveEvent::from).collect();

        let rotates = to_compat_events(&line.judge_line_rotate_events, false);
        line.judge_line_rotate_events = rotates
            .into_iter()
            .map(|e| RotateEvent {
                start_time: e.start_time,
                end_time: e.end_time,
                start: e.start,
                end: e.end,
                ease_type: 0,
                use_end_node: None,
            })
            .collect();

        let disappears = to_compat_events(&line.judge_line_disappear_events, false);
        line.judge_line_disappear_events = disappears
            .into_iter()
            .map(|e| DisappearEvent {
                start_time: e.start_time,
                end_time: e.end_time,
                start: e.start,
                end: e.end,
                ease_type: 0,
                use_end_node: None,
            })
            .collect();

        for note in line.notes_above.iter_mut().chain(line.notes_below.iter_mut()) {
            if note.note_type == 3 {
                if let Some(head_speed) = note.head_speed {
                    note.speed = head_speed;
                }
            }
        }
    }

    chart.format_version = 3;
}

/// 按当前音乐时间（秒）绘制判定线、音符与打击特效。
///
/// `time` 为音乐播放时间（秒），内部用 `chart.offset` 校正为谱面时间。
pub fn render(renderer: &mut Renderer, chart: &Chart, runtime: &mut ChartRuntime, time: f32) {
    let size = renderer.render_size();
    let (w, h) = (size[0], size[1]);
    let chart_time = time - chart.offset;
    // 判定线长度 = 窗口宽度的 3 倍（与参考实现 `game.html` 的 `3×LW` 一致）。
    let line_len = w * 3.0;
    let note_width = NOTE_WIDTH * w;

    // 到时的音符：播放打击音效并生成特效；随后绘制仍活动的特效
    runtime.update(chart, chart_time, w, h);
    runtime.draw_hits(renderer, chart_time, note_width);
    // HUD：分数/连击/暂停/进度（在块之下，会被块影响）
    runtime.draw_hud(renderer, chart_time);
    // 水印：最上层（在块之上，不受块影响）
    runtime.draw_watermark(renderer);

    for (line_index, line) in chart.judge_line_list.iter().enumerate() {
        // 谱面时间（秒）换算到该判定线的时间单位 T（每线只算一次）
        let time_t = chart_time * line.bpm * T_PER_SECOND;
        // 时间单调前进时复用上次索引；首帧或时间回退（音频抖动/跳转）时重新二分。
        let cache = &mut runtime.line_cache[line_index];
        let reset = !cache.init || time_t < cache.time;
        if reset {
            cache.init = true;
        }
        cache.time = time_t;

        let (center, angle) = line_pose(chart, line, time_t, w, h, cache, reset);

        // 透明度
        let alpha = match locate_cached(&line.judge_line_disappear_events, time_t, &mut cache.alpha, reset) {
            Some((e, f)) => lerp(e.start, e.end, f),
            None => 1.0,
        }
        .clamp(0.0, 1.0);

        // 判定线本身按透明度绘制；音符不受判定线透明度影响（与原版一致）。
        // 简约画面版：白底，判定线用黑色。
        if alpha > 0.0 {
            renderer.draw_line(
                center,
                line_len,
                angle,
                LINE_WIDTH,
                [0.0, 0.0, 0.0, alpha],
            );
        }

        // 音符：平移到判定线中心、旋转到判定线角度后，按线局部坐标绘制。
        if !line.notes_above.is_empty() || !line.notes_below.is_empty() {
            let fp_sampler = &runtime.line_fp[line_index];
            let speed_idx = if reset {
                fp_sampler.speed_index(time_t)
            } else {
                let mut i = cache.speed;
                while i < fp_sampler.speed_events.len() && fp_sampler.speed_events[i].start_time <= time_t {
                    i += 1;
                }
                i
            };
            cache.speed = speed_idx;
            let line_fp = fp_sampler.fp_at(time_t, speed_idx);
            let sorted = runtime.notes_sorted[line_index];
            let holds = &runtime.hold_indices[line_index];
            renderer.save();
            renderer.translate(center[0], center[1]);
            renderer.rotate(angle);
            for (side_idx, (side, notes)) in [(1.0f32, &line.notes_above), (-1.0f32, &line.notes_below)].into_iter().enumerate() {
                if sorted[side_idx] {
                    // 二分出第一个 time > time_t；之前的非 Hold 必被 `draw_note` 剔除，
                    // 只需补画其中的 Hold（可能仍在持续/未被线越过）。
                    let mut idx = cache.notes[side_idx];
                    if reset {
                        idx = notes.partition_point(|n| n.time <= time_t);
                    } else {
                        while idx < notes.len() && notes[idx].time <= time_t {
                            idx += 1;
                        }
                    }
                    cache.notes[side_idx] = idx;
                    for &hold_idx in &holds[side_idx] {
                        if hold_idx >= idx {
                            break;
                        }
                        let note = &notes[hold_idx];
                        draw_hold(renderer, note, side, time_t, line_fp, w, h, note_width, note.highlight, line.bpm);
                    }
                    for note in &notes[idx..] {
                        let highlight = note.highlight;
                        if note.note_type == 3 {
                            draw_hold(renderer, note, side, time_t, line_fp, w, h, note_width, highlight, line.bpm);
                        } else {
                            draw_note(renderer, note, side, time_t, line_fp, w, h, note_width, highlight);
                        }
                    }
                } else {
                    for note in notes {
                        let highlight = note.highlight;
                        if note.note_type == 3 {
                            draw_hold(renderer, note, side, time_t, line_fp, w, h, note_width, highlight, line.bpm);
                        } else {
                            draw_note(renderer, note, side, time_t, line_fp, w, h, note_width, highlight);
                        }
                    }
                }
            }
            renderer.restore();
        }
    }
}

/// 判定线在给定时刻的世界位姿：中心（用户坐标，像素）与逆时针角度（度）。
fn line_pose(chart: &Chart, line: &JudgeLine, time_t: f32, w: f32, h: f32, cache: &mut LineCache, reset: bool) -> ([f32; 2], f32) {
    let pos = match locate_cached(&line.judge_line_move_events, time_t, &mut cache.mv, reset) {
        Some((e, f)) => unpack_move(chart.format_version, e, f),
        None => {
            if chart.format_version == 1 || chart.format_version == 3 {
                DEFAULT_POS
            } else {
                [0.0, 0.0]
            }
        }
    };
    let angle = match locate_cached(&line.judge_line_rotate_events, time_t, &mut cache.rot, reset) {
        Some((e, f)) => lerp(e.start, e.end, f),
        None => 0.0,
    };
    let center = if chart.format_version == 1 || chart.format_version == 3 {
        [(pos[0] - 0.5) * w, (pos[1] - 0.5) * h]
    } else {
        [pos[0] * 0.1 * h, pos[1] * 0.1 * h]
    };
    (center, angle)
}

/// 一个待触发的非 Hold 打击事件（按谱面绝对时间升序）。
#[derive(Clone, Copy)]
struct HitEvent {
    /// 谱面时间（秒）。
    time: f32,
    /// 所属判定线下标。
    line: usize,
    /// 音符的 `position_x`。
    x: f32,
    /// 音符横向镜像系数（判定线下方为 -1，其余为 1），与音符绘制保持一致。
    mirror: f32,
    /// 音符类型（1 tap / 2 drag / 4 flick）。
    note_type: i32,
}

/// 一个 Hold 音符的打击事件：头在 `time`，尾在 `end`，期间每 `interval` 秒生成一次打击特效。
#[derive(Clone, Copy)]
struct HoldEvent {
    /// 头部判定时间（秒）。
    time: f32,
    /// 结束时间（秒）。
    end: f32,
    /// 所属判定线下标。
    line: usize,
    /// 音符的 `position_x`。
    x: f32,
    /// 音符横向镜像系数（判定线下方为 -1，上方为 1），与音符绘制保持一致。
    mirror: f32,
    /// 连续的打击特效生成间隔（秒）：CHCAT 为 `30 / bpm`。
    interval: f32,
}

/// 正在持续的 Hold：记录下一次生成打击特效的时间。
#[derive(Clone, Copy)]
struct ActiveHold {
    event: HoldEvent,
    /// 下一次生成打击特效的谱面时间（秒）。
    next: f32,
    /// 是否已计入连击/分数（Hold 在接近结束时计一次）。
    counted: bool,
}

/// 一个正在播放的打击特效。
#[derive(Clone, Copy)]
struct ActiveHit {
    /// 特效中心（用户坐标，像素）。
    center: [f32; 2],
    /// 生成时刻（谱面秒）。
    spawn: f32,
    /// 4 个金色小方块的随机初始方向（弧度）。
    block_r: [f32; 4],
}

/// 谱面运行时状态：打击音效、到时的打击事件与活动的打击特效。
pub struct ChartRuntime {
    /// 非 Hold 打击事件（按时间升序）。
    events: Vec<HitEvent>,
    cursor: usize,
    /// Hold 头部事件（按时间升序）。
    holds: Vec<HoldEvent>,
    hold_cursor: usize,
    /// 当前正在持续的 Hold（周期性生成打击特效）。
    active_holds: Vec<ActiveHold>,
    hits: Vec<ActiveHit>,
    /// 打击音效；导出模式（`--recorder`）为 `None`（不实时播放）。
    sfx: Option<SfxSet>,
    /// 打击音效模式（导出时无 `sfx`，但仍需据此生成音轨）。
    sfx_mode: SfxMode,
    /// 简易 LCG，用于生成小方块的随机方向。
    rng: u32,
    /// 总音符数（用于计分）。
    note_count: usize,
    /// 连击数。
    combo: u32,
    /// 当前分数（满分 1000000）。用 f64 累加，避免 2026 次相加的 f32 精度误差。
    score: f64,
    /// 音乐总时长（秒），用于进度条。
    music_len: f32,
    /// 各判定线预积分后的 `floorPosition` 采样器（与 `judge_line_list` 一一对应）。
    line_fp: Vec<LineFloorPosition>,
    /// 各判定线 `[上, 下]` 音符是否按 `time` 升序（只有升序才能二分跳过已过非 Hold）。
    notes_sorted: Vec<[bool; 2]>,
    /// 各判定线 `[上, 下]` 的 Hold 音符下标（随 `time` 升序），用于补画已过 Hold。
    hold_indices: Vec<[Vec<usize>; 2]>,
    /// 各判定线的查找游标：时间单调前进时在旧索引上步进，回退时重新二分。
    line_cache: Vec<LineCache>,
}

/// 单条判定线的查找缓存（时间单位与 `time_t` 一致）。
#[derive(Clone, Copy)]
struct LineCache {
    /// 是否已建立过索引；首帧或时间回退后置 false，强制二分。
    init: bool,
    /// 上一次查询的谱面时间（该线的单位 T）。
    time: f32,
    /// move / rotate / disappear 事件中 `start <= last_time` 的数量。
    mv: usize,
    rot: usize,
    alpha: usize,
    /// speed 事件中 `start <= last_time` 的数量。
    speed: usize,
    /// `[上, 下]` 音符中 `time <= last_time` 的数量。
    notes: [usize; 2],
}

impl ChartRuntime {
    /// 构建运行时：收集所有音符的打击事件（按时间排序），并接收已加载的打击音效与音乐时长。
    pub fn new(chart: &Chart, sfx: SfxSet, music_len: f32) -> Self {
        let mode = sfx.mode();
        Self::build(chart, Some(sfx), mode, music_len)
    }

    /// 导出模式（`--recorder`）：不实时播放打击音效（音效由 ffmpeg 与音乐混合）。
    /// `mode` 决定 [`Self::sfx_times`] 返回的音效索引空间。
    pub fn new_silent(chart: &Chart, mode: SfxMode, music_len: f32) -> Self {
        Self::build(chart, None, mode, music_len)
    }

    fn build(chart: &Chart, sfx: Option<SfxSet>, sfx_mode: SfxMode, music_len: f32) -> Self {
        let mut events = Vec::new();
        let mut holds = Vec::new();
        let mut note_count = 0usize;
        for (line_index, line) in chart.judge_line_list.iter().enumerate() {
            let seconds_per_t = 1.875 / line.bpm;
            for (side, notes) in [(1.0f32, &line.notes_above), (-1.0f32, &line.notes_below)] {
                for note in notes {
                    note_count += 1;
                    let time = note.time * seconds_per_t;
                    if note.note_type == 3 {
                        // Hold：下方为 180° 放置（x 镜像），故打击特效也取镜像后的 x。
                        holds.push(HoldEvent {
                            time,
                            end: time + note.hold_time * seconds_per_t,
                            line: line_index,
                            x: note.position_x,
                            mirror: side,
                            interval: if line.bpm.abs() > f32::EPSILON { 30.0 / line.bpm } else { 0.0 },
                        });
                    } else {
                        // 非 Hold 音符不镜像（与 `draw_note` 一致）。
                        events.push(HitEvent {
                            time,
                            line: line_index,
                            x: note.position_x,
                            mirror: 1.0,
                            note_type: note.note_type,
                        });
                    }
                }
            }
        }
        events.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(std::cmp::Ordering::Equal));
        holds.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(std::cmp::Ordering::Equal));
        // 预积分各判定线的速度事件，渲染时只需采样，避免每帧重建。
        let line_fp = chart
            .judge_line_list
            .iter()
            .map(|line| LineFloorPosition::new(&line.speed_events, line.bpm))
            .collect();
        // 记录音符是否按 time 升序，以及 Hold 下标（用于二分跳过已过非 Hold）。
        let mut notes_sorted = Vec::with_capacity(chart.judge_line_list.len());
        let mut hold_indices = Vec::with_capacity(chart.judge_line_list.len());
        for line in &chart.judge_line_list {
            // 仅当按 time 升序、且非 Hold 的 hold_time 为 0 时，才能用二分安全跳过已过非 Hold。
            let sorted = |notes: &[Note]| {
                notes.windows(2).all(|w| w[0].time <= w[1].time)
                    && notes.iter().all(|n| n.note_type == 3 || n.hold_time <= 0.0)
            };
            let holds = |notes: &[Note]| {
                notes
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| n.note_type == 3)
                    .map(|(i, _)| i)
                    .collect::<Vec<usize>>()
            };
            notes_sorted.push([sorted(&line.notes_above), sorted(&line.notes_below)]);
            hold_indices.push([holds(&line.notes_above), holds(&line.notes_below)]);
        }
        Self {
            events,
            cursor: 0,
            holds,
            hold_cursor: 0,
            active_holds: Vec::new(),
            hits: Vec::new(),
            sfx,
            sfx_mode,
            rng: 0x1234_5678,
            note_count,
            combo: 0,
            score: 0.0,
            music_len,
            line_fp,
            notes_sorted,
            hold_indices,
            line_cache: vec![LineCache { init: false, time: f32::NEG_INFINITY, mv: 0, rot: 0, alpha: 0, speed: 0, notes: [0, 0] }; chart.judge_line_list.len()],
        }
    }

    /// 供导出混音使用：全部打击音效事件 `(谱面秒, 音效索引)`。
    ///
    /// - 默认模式：索引 `0=tap / 1=drag / 2=flick`（对应 `audio/*.wav`）。
    /// - 随机模式：索引用作 `random_sfx_keys()` 的下标，每次随机取一个；
    ///   用固定种子的 LCG 生成，保证导出可复现。
    pub fn sfx_times(&self) -> Vec<(f32, usize)> {
        let mut out: Vec<(f32, usize)> = Vec::with_capacity(self.events.len() + self.holds.len());
        let random_n = random_sfx_keys().len();
        let mut rng: u32 = 0x9E37_79B9;
        let pick_random = |rng: &mut u32| -> usize {
            *rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if random_n == 0 { 0 } else { ((*rng >> 8) as usize) % random_n }
        };
        for e in &self.events {
            let idx = match self.sfx_mode {
                SfxMode::Default => match e.note_type { 2 => SFX_DRAG, 4 => SFX_FLICK, _ => SFX_TAP },
                SfxMode::Random => pick_random(&mut rng),
            };
            out.push((e.time, idx));
        }
        for h in &self.holds {
            let idx = match self.sfx_mode {
                SfxMode::Default => SFX_TAP,
                SfxMode::Random => pick_random(&mut rng),
            };
            out.push((h.time, idx));
        }
        out.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        out
    }

    /// 播放一次打击音效：默认模式按 `default_idx`，随机模式随机取一个。
    fn play_sfx(&mut self, default_idx: usize) {
        if matches!(self.sfx, Some(SfxSet::Random(_))) {
            let r = self.next_rand();
            if let Some(SfxSet::Random(v)) = self.sfx.as_mut() {
                if v.is_empty() { return; }
                let i = ((r * v.len() as f32) as usize).min(v.len() - 1);
                let _ = v[i].play(PlaySfxParams::default());
            }
        } else if let Some(SfxSet::Default(arr)) = self.sfx.as_mut() {
            // 默认哔声再放大一档，避免被音乐盖住。
            let _ = arr[default_idx.min(arr.len() - 1)].play(PlaySfxParams { amplifier: 2.0 });
        }
    }

    /// 简易 LCG 随机数（0..1）。
    fn next_rand(&mut self) -> f32 {
        self.rng = self.rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((self.rng >> 8) & 0x00FF_FFFF) as f32 / 16_777_216.0
    }

    /// 记一次命中：连击 +1，分数按满分均分累加（无输入判定，参考 CHCAT 在音符到时计分）。
    fn hit_score(&mut self) {
        self.combo += 1;
        if self.note_count > 0 {
            self.score += 1_000_000.0 / self.note_count as f64;
        }
    }

    /// 在 `line` 上 `position_x = x`（按 `mirror` 镜像）处、按 `now` 时刻的判定线位姿生成打击特效。
    fn spawn_hit(&mut self, chart: &Chart, line_index: usize, x: f32, mirror: f32, now: f32, w: f32, h: f32) {
        let line = &chart.judge_line_list[line_index];
        // 打击特效生成频率远低于逐帧绘制，直接用一次二分，不与主循环的游标缓存共享。
        let mut cache = LineCache { init: false, time: f32::NEG_INFINITY, mv: 0, rot: 0, alpha: 0, speed: 0, notes: [0, 0] };
        let (center, angle) = line_pose(chart, line, now * line.bpm * T_PER_SECOND, w, h, &mut cache, true);
        let px = mirror * x * NOTE_X_UNIT * w;
        let rad = angle.to_radians();
        let tau = std::f32::consts::TAU;
        let block_r = [
            self.next_rand() * tau,
            self.next_rand() * tau,
            self.next_rand() * tau,
            self.next_rand() * tau,
        ];
        self.hits.push(ActiveHit {
            center: [center[0] + px * rad.cos(), center[1] + px * rad.sin()],
            spawn: now,
            block_r,
        });
    }

    /// 处理到时的打击事件：生成特效并播放音效。
    fn update(&mut self, chart: &Chart, chart_time: f32, w: f32, h: f32) {
        // 非 Hold：到点即触发一次。
        while self.cursor < self.events.len() && self.events[self.cursor].time <= chart_time {
            let e = self.events[self.cursor];
            self.spawn_hit(chart, e.line, e.x, e.mirror, chart_time, w, h);
            let idx = match e.note_type {
                2 => SFX_DRAG,
                4 => SFX_FLICK,
                _ => SFX_TAP,
            };
            self.play_sfx(idx);
            self.hit_score();
            self.cursor += 1;
        }

        // Hold 头：播放一次音效，并登记其周期性打击（首次在头部时刻触发）。
        while self.hold_cursor < self.holds.len() && self.holds[self.hold_cursor].time <= chart_time {
            let event = self.holds[self.hold_cursor];
            self.play_sfx(SFX_TAP);
            self.active_holds.push(ActiveHold { next: event.time, event, counted: false });
            self.hold_cursor += 1;
        }

        // Hold：在持续期间每 `interval` 秒生成一次打击特效（CHCAT 逻辑）。
        let mut i = 0;
        while i < self.active_holds.len() {
            if chart_time >= self.active_holds[i].event.end {
                // 兜底：若因帧步长跨过 `end-0.2` 窗口（或短 Hold）导致移除时仍未计数，
                // 在此补记一次，保证每个音符恰好贡献 1 连击/分数（上限 = 音符数）。
                if !self.active_holds[i].counted {
                    self.active_holds[i].counted = true;
                    self.hit_score();
                }
                self.active_holds.swap_remove(i);
                continue;
            }
            // 接近结束（`end - 0.2`）时计一次连击/分数（参考 CHCAT）。
            if !self.active_holds[i].counted && chart_time > self.active_holds[i].event.end - 0.2 {
                self.active_holds[i].counted = true;
                self.hit_score();
            }
            let line = self.active_holds[i].event.line;
            let x = self.active_holds[i].event.x;
            let mirror = self.active_holds[i].event.mirror;
            let interval = self.active_holds[i].event.interval;
            if interval <= 0.0 {
                i += 1;
                continue;
            }
            while self.active_holds[i].next <= chart_time {
                self.active_holds[i].next += interval;
                self.spawn_hit(chart, line, x, mirror, chart_time, w, h);
            }
            i += 1;
        }
    }

    /// 绘制所有活动的打击特效，并移除已过期的。
    fn draw_hits(&mut self, renderer: &mut Renderer, chart_time: f32, note_width: f32) {
        // 参考实现为 6×5 共 30 帧；贴图缺失时不绘制。
        let frames = renderer.hit_frame_count().min(30);
        if frames == 0 {
            self.hits.clear();
            return;
        }
        let size = note_width * HIT_SIZE;
        let scale = note_width / 100.0;
        // 金色（RGB 0..=255，`draw_line` 内部会归一化）。
        let gold = [255.0, 236.0, 160.0];
        let mut i = 0;
        while i < self.hits.len() {
            let hit = self.hits[i];
            let age = chart_time - hit.spawn;
            if age >= HIT_DURATION {
                self.hits.swap_remove(i);
                continue;
            }
            let k = (age / HIT_DURATION).clamp(0.0, 0.999);
            let alpha = 1.0 - ease_in_cubic(k);
            let color = [gold[0], gold[1], gold[2], alpha];

            // 简约画面版：主打击特效改为向外扩张的空心金色矩形，与粒子一起淡出。
            let side = size * (0.6 + 0.4 * ease_out_cubic(k));
            let t = (side * 0.03).max(1.5);
            draw_hollow_rect(renderer, hit.center, side, side, t, color);

            // 金色小方块（sparks）：起点为 CHCAT `drawBlock` 的 `(hitX+256/4·size, hitY+256/3·size)`，
            // 相对特效中心约为 `(-10, -10)·size`（用户坐标 y 向上）。每个方块以**左上角**锚定
            // （CHCAT 用 `fillRect(x, y, w, h)`），故绘制中心再偏移 `(+bs/2, -bs/2)`。
            // 位移沿屏幕径向：`(cos, -sin)`（屏幕 y 向下，换算到用户坐标 y 向上取负）。
            // 缓动严格对应 CHCAT：`easeFuncs[7]`=out cubic（偏移）、`easeFuncs[8]`=in cubic（透明度）、
            // `easeFuncs[11]`=io cubic（边长）。
            let off = ease_out_cubic(k) * SPARK_OFFSET * note_width;
            let bs = SPARK_SIZE * note_width - ease_io_cubic(k);
            let ox = hit.center[0] - 10.0 * scale;
            let oy = hit.center[1] - 10.0 * scale;
            for ang in hit.block_r {
                let px = ox + off * ang.cos();
                let py = oy - off * ang.sin();
                if bs > 0.0 {
                    // 简约画面版：粒子方块改为空心。
                    let t = (bs * 0.12).max(1.0);
                    draw_hollow_rect(renderer, [px + bs * 0.5, py - bs * 0.5], bs, bs, t, color);
                }
            }
            i += 1;
        }
    }

    /// 绘制 HUD（参考 CHCAT `rpe.js`：暂停图标、进度线、水印、连击、分数）。
    fn draw_hud(&self, renderer: &mut Renderer, chart_time: f32) {
        let size = renderer.render_size();
        let (w, h) = (size[0], size[1]);
        // 参考画布为 720×540，按 contain 比例缩放，保证与实际画面比例一致。
        let s = (w / 720.0).min(h / 540.0);
        // 简约画面版：白底，UI 与文字统一用黑色。
        let black = [0.0, 0.0, 0.0, 1.0];

        // 暂停图标：左上角，20×20。用两条黑色竖条绘制（不依赖图片资源）。
        let pc = [-w / 2.0 + 30.0 * s, h / 2.0 - 30.0 * s];
        let ph = 20.0 * s;
        let bw = 5.0 * s;
        let gap = 6.0 * s;
        renderer.draw_rect([pc[0] - gap / 2.0 - bw / 2.0, pc[1]], [bw, ph], black);
        renderer.draw_rect([pc[0] + gap / 2.0 + bw / 2.0, pc[1]], [bw, ph], black);

        // 进度线：顶部细线，白点随进度从左到右（timerLine 图 960×5，绘制 1.5×）。
        if self.music_len > 0.0 {
            let p = (chart_time / self.music_len).clamp(0.0, 1.0);
            let (dw, dh) = (960.0 * 1.5 * s, 5.0 * 1.5 * s);
            renderer.draw_ui_image_color(
                "ui/timerLine.png",
                [-w / 2.0 + p * w - dw / 2.0, h / 2.0 - dh / 2.0],
                [dw, dh],
                black,
            );
        }

        // 连击：顶部居中，仅 combo > 2（数字 40px，文本 12px）。
        // 用白色描边压住判定线/音符，避免黑字与黑线叠在一起看不清。
        if self.combo > 2 {
            let combo_px = 40.0 * s;
            let combo_s = self.combo.to_string();
            let cw = renderer.measure_text(&combo_s, combo_px);
            renderer.draw_text_outlined(&combo_s, -cw / 2.0, h / 2.0 - 45.0 * s, combo_px, black, [1.0, 1.0, 1.0, 1.0], (2.0 * s).max(1.0));
            let cat_px = 12.0 * s;
            let tw = renderer.measure_text("CATPLAY", cat_px);
            renderer.draw_text_outlined("CATPLAY", -tw / 2.0, h / 2.0 - 60.0 * s, cat_px, black, [1.0, 1.0, 1.0, 1.0], (1.2 * s).max(0.8));
        }

        // 分数：右上角，24px（参考 CHCAT `getScoreText`）。
        let score_px = 24.0 * s;
        let score_text = score_to_text(self.score);
        let sw = renderer.measure_text(&score_text, score_px);
        renderer.draw_text_outlined(&score_text, w / 2.0 - sw - 25.0 * s, h / 2.0 - 35.0 * s, score_px, black, [1.0, 1.0, 1.0, 1.0], (1.5 * s).max(1.0));
    }

    /// 水印：右下角，12px（项目名 + 版本号）。在 active 块**之上**绘制（`draw_text_top`），
    /// 因此不受块效果影响。
    fn draw_watermark(&self, renderer: &mut Renderer) {
        let size = renderer.render_size();
        let (w, h) = (size[0], size[1]);
        let s = (w / 720.0).min(h / 540.0);
        // 简约画面版：白底，水印用黑色。
        let black = [0.0, 0.0, 0.0, 1.0];
        let watermark = concat!(env!("CARGO_PKG_NAME"), " v", env!("CARGO_PKG_VERSION"), " all code by CHCAT1320");
        let wm_px = 12.0 * s;
        let key = [w.to_bits(), h.to_bits(), wm_px.to_bits()];
        renderer.draw_text_top_cached(key, watermark, w / 2.0 - 10.0 * s, -h / 2.0 + 5.0 * s, wm_px, black);
    }
}

/// 分数显示文本（移植 CHCAT `getScoreText`）：
/// `score += 0.5` 后取整；`>= 1e6` 显示 `1000000`，否则 `0` + `(score/1e5)` 的 5 位小数拼接。
fn score_to_text(score: f64) -> String {
    let s = (score + 0.5).floor().max(0.0) as i64;
    if s >= 1_000_000 {
        "1000000".to_string()
    } else {
        format!("0{s:06}")
    }
}

/// 缓动：out cubic（对应 CHCAT `easeFuncs[7]`，用于小方块偏移）。
fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// 缓动：in cubic（对应 CHCAT `easeFuncs[8]`，用于小方块淡出）。
fn ease_in_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t.powi(3)
}

/// 缓动：in-out cubic（对应 CHCAT `easeFuncs[11]`，用于小方块边长）。
fn ease_io_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 { 4.0 * t.powi(3) } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
}

/// 模拟 Phigros 对 `Hold.holdTime` 的取整（负数的表现特殊：`-0.999→0`、`-1.001→-1`）。
fn floor_hold_time(t: f32) -> i32 {
    let t = t.floor();
    if t < 0.0 {
        (t + 1.0) as i32
    } else {
        t as i32
    }
}

/// 音符最大可见位置：判定线实时位置超过它后音符不再渲染（docs 实测数据 v2.3.1）。
///
/// 对应 JS `getMaxVisiblePos`：在大数值下按 2 的幂缩放，精确处理 f32 浮点误差。
fn get_max_visible_pos(x: f32) -> f32 {    if !x.is_finite() {
        return x;
    }
    const MAGIC: f64 = 11718.75;
    let n = x as f64;
    let prime: f64 = if n >= MAGIC {
        2f64.powi((1.0 + (n / MAGIC).log2()).floor() as i32)
    } else {
        1.0
    };
    let a = n / prime + 0.001;
    let r = a as f32;
    if (r as f64) <= a {
        return (r as f64 * prime) as f32;
    }
    let bits = r.to_bits();
    let bits = if r <= 0.0 {
        bits.wrapping_add(1)
    } else {
        bits.wrapping_sub(1)
    };
    (f32::from_bits(bits) as f64 * prime) as f32
}

/// 绘制单个非 Hold 音符（tap/drag/flick）。`side`：1 = 线上方，-1 = 线下方。
///
/// 局部坐标取自 docs「音符的实时参数」：x 为 `positionX·0.05625W`，y 为
/// `side·η·(pN − PJ(t))·0.6H`（η = `note.speed`）；`highlight` 为真时使用 HL 贴图。
fn draw_note(
    renderer: &mut Renderer,
    note: &Note,
    side: f32,
    time_t: f32,
    line_fp: f32,
    w: f32,
    h: f32,
    note_width: f32,
    highlight: bool,
) {
    // 仅处理 tap / drag / flick；Hold（3）由 `draw_hold` 单独绘制。
    if !matches!(note.note_type, 1 | 2 | 4) {
        return;
    }
    // 已过判定时刻（含 Hold 尾部）→ 不再显示
    if time_t >= note.time + note.hold_time {
        return;
    }
    // 已越过判定线（未打击）：判定线实时位置超过音符最大可见位置 → 不渲染
    let current = note.floor_position - line_fp;
    if line_fp > get_max_visible_pos(note.floor_position) {
        return;
    }
    // 实时垂直距离 Y(t) = η·current 超过 2H（η·current > 3.3333336）：不渲染
    if note.speed * current > FAR_LIMIT && note.time - time_t > 0.0 {
        return;
    }

    // docs 非 Hold 音符：Y = η·(pN − PJ(t))，η = note.speed
    let y = side * note.speed * current * NOTE_Y_UNIT * h;
    let x = note.position_x * NOTE_X_UNIT * w;

    // 简约画面版：tap / drag / flick 画成横线，按种类使用不同颜色；高亮时略加粗。
    let thickness = note_line_width(note_width, highlight);
    renderer.draw_line([x, y], note_width, 0.0, thickness, note_color(note.note_type));
}

/// 绘制 Hold（type 3）：头/尾贴图 + 长度随剩余时间变化的主体四边形。
///
/// - 判定前（`t < tN`）：头按 `PN(t)` 接近判定线（不含 η），主体长度 `η·tH`，尾在头外侧；
/// - 判定后（`tN ≤ t < tN+tH`）：头停在判定线上，主体按 `η·(tN+tH−t)` 收缩。
/// 判定线下方的 Hold 水平镜像并上下翻转贴图（对应参考实现的 180° 旋转）。
fn draw_hold(
    renderer: &mut Renderer,
    note: &Note,
    side: f32,
    time_t: f32,
    line_fp: f32,
    w: f32,
    h: f32,
    note_width: f32,
    highlight: bool,
    bpm: f32,
) {
    // 长度为 0 的 Hold 不渲染：`speed` 为 0，或 `holdTime` 取整后为 0（docs 实测）
    if note.speed == 0.0 || floor_hold_time(note.hold_time) == 0 {
        return;
    }
    let t_end = note.time + note.hold_time;
    if time_t >= t_end {
        return;
    }

    let seconds_per_t = 1.875 / bpm;
    let unit = NOTE_Y_UNIT * h * note.speed;
    let current = note.floor_position - line_fp;
    let (head_y, tail_y) = if time_t < note.time {
        let head_y = side * current * NOTE_Y_UNIT * h;
        (head_y, head_y + side * unit * note.hold_time * seconds_per_t)
    } else {
        let remaining = t_end - time_t;
        (0.0, side * unit * remaining * seconds_per_t)
    };

    // 实时垂直距离 Y(t) = current 超过 2H（3.3333336）：不渲染
    if time_t < note.time && current > FAR_LIMIT {
        return;
    }

    let flip = side < 0.0;
    let x = note.position_x * NOTE_X_UNIT * w * if flip { -1.0 } else { 1.0 };

    // 简约画面版：Hold 用空心矩形表示，高度随头尾位置变化。
    let thickness = note_line_width(note_width, highlight);
    let top = head_y.max(tail_y);
    let bottom = head_y.min(tail_y);
    let cy = (top + bottom) * 0.5;
    let len = top - bottom;
    draw_hollow_rect(renderer, [x, cy], note_width, len, thickness, note_color(note.note_type));
}

/// 画一个无接缝的空心矩形：上下边贯通整个宽度，左右边夹在两者之间，
/// 四条边正好拼成画框（既无缺口也不重叠，避免转角处出现断裂感）。
fn draw_hollow_rect(
    renderer: &mut Renderer,
    center: [f32; 2],
    width: f32,
    height: f32,
    thickness: f32,
    color: [f32; 4],
) {
    let t = thickness;
    let hw = width * 0.5;
    let hh = height * 0.5;
    renderer.draw_line([center[0], center[1] + hh - t * 0.5], width, 0.0, t, color);
    renderer.draw_line([center[0], center[1] - hh + t * 0.5], width, 0.0, t, color);
    let vlen = height - 2.0 * t;
    if vlen > 0.0 {
        renderer.draw_line([center[0] - hw + t * 0.5, center[1]], vlen, 90.0, t, color);
        renderer.draw_line([center[0] + hw - t * 0.5, center[1]], vlen, 90.0, t, color);
    }
}

/// 简约画面版的音符线宽（比完整贴图更细）；高亮时略加粗。
fn note_line_width(note_width: f32, highlight: bool) -> f32 {
    let base = (note_width * 0.04).max(2.0);
    base * if highlight { 1.33 } else { 1.0 }
}

/// 简约画面版的音符颜色（tap / drag / flick / hold 各不相同）。
/// 注意 [`Renderer::draw_line`] 的 RGB 取 `0..=255`，alpha 取 `0..=1`。
fn note_color(note_type: i32) -> [f32; 4] {
    match note_type {
        1 => [51.0, 153.0, 255.0, 1.0],  // tap：蓝
        2 => [255.0, 179.0, 26.0, 1.0],  // drag：橙
        4 => [255.0, 64.0, 64.0, 1.0],   // flick：红
        3 => [51.0, 153.0, 255.0, 1.0],  // hold：与 tap 同色
        _ => [0.0, 0.0, 0.0, 1.0],
    }
}

/// `formatVersion` 移动事件坐标解包（docs.lchzh.net）。
///
/// - `1`：`start/end = 1000x+y`，左下原点，右上 `(880,520)`；
/// - `3`：`start/end` 为 x、`start2/end2` 为 y，左下原点，右上 `(1,1)`；
/// - 其它：画面中心原点，单位 `0.1 H`。
fn unpack_move(format_version: i32, e: &MoveEvent, f: f32) -> [f32; 2] {
    match format_version {
        1 => {
            let packed = lerp(e.start, e.end, f);
            let x = (packed / 1000.0).trunc();
            let y = packed - x * 1000.0;
            [x / 880.0, y / 520.0]
        }
        3 => [lerp(e.start, e.end, f), lerp(e.start2, e.end2, f)],
        _ => [lerp(e.start, e.end, f), lerp(e.start2, e.end2, f)],
    }
}

/// 定位 `time_t`（单位 T）所在的事件，并返回其插值系数。
///
/// `idx` 是该事件表中 `startTime <= 上次时间` 的元素数量：时间单调前进时只需向后步进，
/// 避免每帧二分；`reset`（首帧或时间回退）时才重新二分。语义与二分版完全一致。
///
/// 分母用**下一事件**的 `startTime`（`docs.lchzh.net/learning/phigros/calc`：
/// `SJ(t)=sk+(t−tk)(ek−sk)/(tk+1−tk)`）。官谱事件连续时与 `endTime` 等价。
fn locate_cached<'a, T: TimeEvent>(events: &'a [T], time_t: f32, idx: &mut usize, reset: bool) -> Option<(&'a T, f32)> {
    if events.is_empty() {
        *idx = 0;
        return None;
    }
    let i = if reset {
        events.partition_point(|e| e.start_time() <= time_t)
    } else {
        let mut i = *idx;
        while i < events.len() && events[i].start_time() <= time_t {
            i += 1;
        }
        i
    };
    *idx = i;
    let i = i.saturating_sub(1);
    let e = &events[i];
    let s = e.start_time();
    let en = if i + 1 < events.len() {
        events[i + 1].start_time()
    } else {
        e.end_time()
    };
    let f = if en > s {
        ((time_t - s) / (en - s)).clamp(0.0, 1.0)
    } else {
        1.0
    };
    Some((e, f))
}

/// 线性插值。
#[inline]
fn lerp(a: f32, b: f32, f: f32) -> f32 {
    a + (b - a) * f
}

/// 判定线速度事件积分出的 `floorPosition` 采样器。
///
/// 参考 <https://docs.lchzh.net/learning/phigros/calc>「速度事件的 floorPosition」。
/// 设第 k 个事件的 `startTime` 为 `tk`、`value` 为 `vk`、`floorPosition` 为 `pk`，
/// 判定线 BPM 为 `B`，则（`t` 与 `tk` 单位均为 T）：
///
/// ```text
/// p1 = t1 * 1.875 / B = 0
/// pk = pk-1 + vk-1 * (tk - tk-1) * 1.875 / B,   k >= 2
///
/// PJ(t) = pk + vk * (t - tk) * 1.875 / B,       tk <= t < tk+1
/// ```
///
/// 其中 `1.875 / B` 即 1 T 对应的秒数。该值与谱面音符的 `floorPosition` 同为 Y 单位，
/// 可直接用于 `currentFloorPosition = pN - PJ(t)`。
pub struct LineFloorPosition {
    /// 速度事件（按 `startTime` 升序，首事件 `startTime = 0`，事件首尾相接）。
    /// 拷贝一份以便缓存到 [`ChartRuntime`]，避免每帧重建。
    speed_events: Vec<SpeedEvent>,
    /// 各事件 `startTime` 处的 `floorPosition` `pk`，与 `speed_events` 一一对应。
    start_floor: Vec<f32>,
    /// `1.875 / BPM`：把单位 T 的时间换算为秒。
    scale: f32,
}

impl LineFloorPosition {
    /// 按判定线 BPM 预积分速度事件，之后用 [`Self::fp`] 采样任意时刻的 `floorPosition`。
    pub fn new(speed_events: &[SpeedEvent], bpm: f32) -> Self {
        let scale = if bpm.abs() > f32::EPSILON {
            1.875 / bpm
        } else {
            0.0
        };
        let mut start_floor = Vec::with_capacity(speed_events.len());
        let mut p = 0.0;
        for (k, event) in speed_events.iter().enumerate() {
            if k > 0 {
                let prev = &speed_events[k - 1];
                p += prev.value * (event.start_time - prev.start_time) * scale;
            }
            start_floor.push(p);
        }
        Self {
            speed_events: speed_events.to_vec(),
            start_floor,
            scale,
        }
    }

    /// 传入时刻 `s`（单位 T，与 [`SpeedEvent::start_time`] 一致），返回判定线在该时刻的
    /// `floorPosition`（单位 Y）。`s` 早于首个事件时返回其初始值（规范谱面下为 `0`）。
    pub fn fp(&self, s: f32) -> f32 {
        self.fp_at(s, self.speed_index(s))
    }

    /// `speed_events` 中 `start_time <= s` 的数量（二分）。
    fn speed_index(&self, s: f32) -> usize {
        self.speed_events.partition_point(|e| e.start_time <= s)
    }

    /// 已知 `idx = speed_index(s)` 时直接取值，避免重复二分。
    fn fp_at(&self, s: f32, idx: usize) -> f32 {
        if self.speed_events.is_empty() || idx == 0 {
            return self.start_floor.first().copied().unwrap_or(0.0);
        }
        let k = idx - 1;
        let event = &self.speed_events[k];
        self.start_floor[k] + event.value * (s - event.start_time) * self.scale
    }
}

/// 加载谱面音符：用各判定线的速度事件重算所有音符的 `floorPosition`。
///
/// 谱面预存的 `floorPosition` 本应等于所在判定线在音符判定时刻的垂直位置
/// （`pN = PJ(tN)`，见 docs「音符的实时参数」）。此处按速度事件重新积分并覆写，
/// 使音符位置始终与渲染判定线所用的 [`LineFloorPosition`] 一致，不再依赖谱面存值。
///
/// [`Note::time`](crate::chart_fv::Note::time) 与速度事件同为 T 单位，可直接传入
/// [`LineFloorPosition::fp`]。
pub fn load_notes(chart: &mut Chart) {
    for line in &mut chart.judge_line_list {
        let fp = LineFloorPosition::new(&line.speed_events, line.bpm);
        // 先只读算出新值，再写回，避免同时借用 `line` 的不可变与可变字段。
        let above: Vec<f32> = line.notes_above.iter().map(|n| fp.fp(n.time)).collect();
        let below: Vec<f32> = line.notes_below.iter().map(|n| fp.fp(n.time)).collect();
        for (note, value) in line.notes_above.iter_mut().zip(above) {
            note.floor_position = value;
        }
        for (note, value) in line.notes_below.iter_mut().zip(below) {
            note.floor_position = value;
            // println!("note.floor_position: {}", note.floor_position);
        }
    }

    // 预计算 HL 高亮：同一判定时刻（按位比较，避免浮点误差）出现多个音符时使用 HL 贴图。
    let mut counts: HashMap<u32, u32> = HashMap::new();
    for line in &chart.judge_line_list {
        for note in line.notes_above.iter().chain(line.notes_below.iter()) {
            *counts.entry(note.time.to_bits()).or_insert(0) += 1;
        }
    }
    for line in &mut chart.judge_line_list {
        for note in line.notes_above.iter_mut().chain(line.notes_below.iter_mut()) {
            note.highlight = counts.get(&note.time.to_bits()).copied().unwrap_or(0) > 1;
        }
    }
}

