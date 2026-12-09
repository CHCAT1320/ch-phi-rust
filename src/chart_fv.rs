//! Phigros 谱面格式（formatVersion 3）的类型定义。
//!
//! 对应 `Chart*.json` 文件，可用 serde 直接反序列化。

use serde::{Deserialize, Serialize};

/// 谱面根结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chart {
    /// 格式版本（当前为 3）。
    pub format_version: i32,
    /// 音画偏移（秒）。
    pub offset: f32,
    /// 判定线列表。
    pub judge_line_list: Vec<JudgeLine>,
    /// 遮罩区域列表（部分谱面没有该字段）。
    #[serde(default)]
    pub block_area_list: Vec<BlockArea>,
}

impl Chart {
    /// 语义校验：结构解析成功后，拦截明显无效/不支持的谱面，返回可读错误。
    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.format_version, 1 | 2 | 3) {
            return Err(format!(
                "不支持的 formatVersion：{}（仅支持 1/2/3）",
                self.format_version
            ));
        }
        if !self.offset.is_finite() {
            return Err(format!("offset 无效：{}", self.offset));
        }
        if self.judge_line_list.is_empty() {
            return Err("judgeLineList 为空".to_string());
        }

        for (i, line) in self.judge_line_list.iter().enumerate() {
            if !line.bpm.is_finite() || line.bpm <= 0.0 {
                return Err(format!("第 {i} 条判定线 bpm 无效：{}", line.bpm));
            }

            for (side, notes) in [
                ("notesAbove", &line.notes_above),
                ("notesBelow", &line.notes_below),
            ] {
                for (j, n) in notes.iter().enumerate() {
                    if !matches!(n.note_type, 1..=4) {
                        return Err(format!(
                            "第 {i} 条判定线 {side}[{j}] 的音符类型无效：{}（应为 1~4）",
                            n.note_type
                        ));
                    }
                    if !(n.time.is_finite()
                        && n.position_x.is_finite()
                        && n.hold_time.is_finite()
                        && n.speed.is_finite()
                        && n.floor_position.is_finite())
                    {
                        return Err(format!(
                            "第 {i} 条判定线 {side}[{j}] 含 NaN/Inf 数值"
                        ));
                    }
                    if n.note_type == 3 && n.hold_time < 0.0 {
                        return Err(format!(
                            "第 {i} 条判定线 {side}[{j}] 的 Hold holdTime 为负：{}",
                            n.hold_time
                        ));
                    }
                }
            }

            for (j, e) in line.speed_events.iter().enumerate() {
                if !e.start_time.is_finite() || !e.value.is_finite() {
                    return Err(format!("第 {i} 条判定线 speedEvents[{j}] 含 NaN/Inf 数值"));
                }
            }
            for (j, e) in line.judge_line_move_events.iter().enumerate() {
                if !(e.start_time.is_finite()
                    && e.end_time.is_finite()
                    && e.start.is_finite()
                    && e.end.is_finite()
                    && e.start2.is_finite()
                    && e.end2.is_finite())
                {
                    return Err(format!(
                        "第 {i} 条判定线 judgeLineMoveEvents[{j}] 含 NaN/Inf 数值"
                    ));
                }
            }
            for (j, e) in line.judge_line_rotate_events.iter().enumerate() {
                if !(e.start_time.is_finite()
                    && e.end_time.is_finite()
                    && e.start.is_finite()
                    && e.end.is_finite())
                {
                    return Err(format!(
                        "第 {i} 条判定线 judgeLineRotateEvents[{j}] 含 NaN/Inf 数值"
                    ));
                }
            }
            for (j, e) in line.judge_line_disappear_events.iter().enumerate() {
                if !(e.start_time.is_finite()
                    && e.end_time.is_finite()
                    && e.start.is_finite()
                    && e.end.is_finite())
                {
                    return Err(format!(
                        "第 {i} 条判定线 judgeLineDisappearEvents[{j}] 含 NaN/Inf 数值"
                    ));
                }
            }
        }

        Ok(())
    }
}

/// 一条判定线及其所有事件与音符。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JudgeLine {
    /// 该判定线的 BPM。
    pub bpm: f32,
    /// 线上方音符。
    pub notes_above: Vec<Note>,
    /// 线下方音符。
    pub notes_below: Vec<Note>,
    /// 速度事件。
    pub speed_events: Vec<SpeedEvent>,
    /// 判定线移动事件。
    pub judge_line_move_events: Vec<MoveEvent>,
    /// 判定线旋转事件。
    pub judge_line_rotate_events: Vec<RotateEvent>,
    /// 判定线消失（透明度）事件。
    pub judge_line_disappear_events: Vec<DisappearEvent>,
}

/// 音符。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    /// 音符类型：1 = Tap，2 = Drag，3 = Hold，4 = Flick。
    #[serde(rename = "type")]
    pub note_type: i32,
    /// 判定时间（单位：1/32 拍）。
    pub time: f32,
    /// 横向位置。
    pub position_x: f32,
    /// Hold 音符的持续时间（单位：1/32 拍）。
    pub hold_time: f32,
    /// 速度倍率。
    pub speed: f32,
    /// 下落位置。
    pub floor_position: f32,
    /// Hold 头部速度倍率（`formatVersion=2` 编辑器格式；官谱 v3 无此字段）。
    #[serde(default)]
    pub head_speed: Option<f32>,
    /// 是否与其他音符共享同一判定时刻（决定使用 HL 高亮贴图）。
    /// 由 [`crate::render_chart::load_notes`] 预计算，非谱面字段。
    #[serde(skip)]
    pub highlight: bool,
}

/// 速度事件。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedEvent {
    /// 起始时间。
    pub start_time: f32,
    /// 结束时间。
    pub end_time: f32,
    /// 速度值。
    pub value: f32,
}

/// 判定线移动事件。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveEvent {
    /// 起始时间。
    pub start_time: f32,
    /// 结束时间。
    pub end_time: f32,
    /// 起点 x。
    pub start: f32,
    /// 终点 x。
    pub end: f32,
    /// 起点 y（`formatVersion=3`；v1 无此字段）。
    #[serde(default)]
    pub start2: f32,
    /// 终点 y（`formatVersion=3`；v1 无此字段）。
    #[serde(default)]
    pub end2: f32,
    /// x 轴缓动类型（`formatVersion=2` 编辑器格式；官谱 v3 无此字段）。
    #[serde(default)]
    pub ease_type: i32,
    /// y 轴缓动类型（`formatVersion=2` 编辑器格式）。
    #[serde(default)]
    pub ease_type2: i32,
    /// 区间终点是否取本事件的 `end`（`formatVersion=2` 编辑器格式）。
    ///
    /// 用 `Option` 区分字段是否存在：存在即说明是编辑器 v2（坐标与 v3 同为
    /// 归一化坐标，但事件带缓动），需要先采样为线性事件。
    #[serde(default)]
    pub use_end_node: Option<bool>,
}

/// 判定线旋转事件。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateEvent {
    /// 起始时间。
    pub start_time: f32,
    /// 结束时间。
    pub end_time: f32,
    /// 起始角度（度，逆时针）。
    pub start: f32,
    /// 结束角度（度，逆时针）。
    pub end: f32,
    /// 缓动类型（`formatVersion=2` 编辑器格式；官谱 v3 无此字段）。
    #[serde(default)]
    pub ease_type: i32,
    /// 区间终点是否取本事件的 `end`（`formatVersion=2` 编辑器格式）。
    #[serde(default)]
    pub use_end_node: Option<bool>,
}

/// 判定线消失（透明度）事件。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisappearEvent {
    /// 起始时间。
    pub start_time: f32,
    /// 结束时间。
    pub end_time: f32,
    /// 起始透明度。
    pub start: f32,
    /// 结束透明度。
    pub end: f32,
    /// 缓动类型（`formatVersion=2` 编辑器格式；官谱 v3 无此字段）。
    #[serde(default)]
    pub ease_type: i32,
    /// 区间终点是否取本事件的 `end`（`formatVersion=2` 编辑器格式）。
    #[serde(default)]
    pub use_end_node: Option<bool>,
}

/// 二维坐标点。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Point {
    /// 横坐标。
    pub x: f32,
    /// 纵坐标。
    pub y: f32,
}

/// 遮罩区域（`blockAreaList` 元素）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockArea {
    /// 右上角百分比坐标。
    pub top_right_percentage: Point,
    /// 左下角百分比坐标。
    pub bottom_left_percentage: Point,
    /// 出现时间。
    pub appear_time: f32,
    /// 启用时间。
    pub enable_time: f32,
    /// 禁用时间。
    pub disable_time: f32,
    /// 消失时间。
    pub disappear_time: f32,
    /// 是否为减集。
    pub is_subtract: bool,
    /// 旋转事件。
    pub rotate_events: Vec<BlockRotateEvent>,
    /// 移动事件。
    pub move_events: Vec<BlockMoveEvent>,
    /// 缩放事件。
    pub scale_events: Vec<BlockScaleEvent>,
}

/// 遮罩区域移动事件。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockMoveEvent {
    /// 目标位置。
    pub end_position: Point,
    /// 时间。
    pub time: f32,
    /// x 缓动类型。
    pub ease_type_x: i32,
    /// y 缓动类型。
    pub ease_type_y: i32,
}

/// 遮罩区域旋转事件。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockRotateEvent {
    /// 旋转锚点。
    pub anchor: Point,
    /// 时间。
    pub time: f32,
    /// 缓动类型。
    pub ease_type: i32,
    /// 旋转角度。
    pub rotation: f32,
}

/// 遮罩区域缩放事件。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockScaleEvent {
    /// 缩放锚点。
    pub anchor: Point,
    /// 时间。
    pub time: f32,
    /// x 缓动类型。
    pub ease_type_x: i32,
    /// y 缓动类型。
    pub ease_type_y: i32,
    /// 缩放比例。
    pub scale: Point,
}
