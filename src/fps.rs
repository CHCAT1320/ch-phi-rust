//! 简单的帧率统计。

use std::time::{Duration, Instant};

/// 帧率统计器：按固定时间窗计算真实帧数/秒（不再是 `1/dt` 的指数平均，
/// 后者在帧时间波动时会明显高估）。
pub struct Fps {
    /// 当前统计窗口的起点。
    window_start: Instant,
    /// 本窗口内已记录的帧数。
    frames: u32,
    /// 最近一个完整窗口的帧率（每秒帧数）。
    value: f32,
}

impl Default for Fps {
    fn default() -> Self {
        Self {
            window_start: Instant::now(),
            frames: 0,
            value: 0.0,
        }
    }
}

impl Fps {
    /// 创建统计器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一帧并更新帧率；每帧调用一次。
    pub fn tick(&mut self) {
        self.frames += 1;
        const WINDOW: Duration = Duration::from_millis(500);
        let elapsed = self.window_start.elapsed();
        if elapsed >= WINDOW {
            self.value = self.frames as f32 / elapsed.as_secs_f32();
            self.frames = 0;
            self.window_start = Instant::now();
        }
    }

    /// 当前帧率（最近一个完整窗口的每秒帧数）。
    pub fn value(&self) -> f32 {
        self.value
    }
}
