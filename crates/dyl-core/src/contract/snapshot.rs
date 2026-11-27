use serde::{Deserialize, Serialize};

use super::{DecodeBackend, DecodeMode, ErrorCode, PlayerState, SurfaceKind, SurfaceStatus};

/// 只读快照。所有修改必须走命令。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub schema: u32,
    pub state: PlayerState,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub volume: u8,
    pub muted: bool,
    pub speed: f64,
    pub decode: DecodeSnapshot,
    pub source: Option<String>,
    pub media: Option<MediaInfo>,
    pub subtitle: SubtitleSnapshot,
    pub subtitle_delay_ms: i64,
    pub audio_delay_ms: i64,
    pub danmaku: DanmakuSnapshot,
    pub ab_loop: Option<AbLoop>,
    pub chapters: Vec<Chapter>,
    pub sync_config: SyncConfig,
    pub surface: SurfaceSnapshot,
    pub stats: StatsSnapshot,
    pub last_error: Option<SnapshotError>,
}

/// 解码设置与实际生效的后端。
///
/// `mode` 是用户设置（`software` / `auto`）；`backend` 是本次管线真实使用的后端。
/// 没有打开管线时 `backend` 为 `software`：此刻没有任何解放在跑，硬解无从谈起。
/// 硬解生效时 `device` 是实际设备名（如 `d3d11va`），软解时为 `null`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodeSnapshot {
    pub mode: DecodeMode,
    pub backend: DecodeBackend,
    pub device: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub video: Option<VideoStreamInfo>,
    pub audio: Option<AudioStreamInfo>,
    /// 容器里全部视频/音频/字幕轨道；`selected` 标出本次实际使用的那几条。
    /// `select_track` 换轨后内核重发 `file_loaded`，所以这个列表也是切轨的真相来源：
    /// 视频轨不可切换，位图字幕轨会以 `selected: false` 出现在这里。
    pub tracks: Vec<TrackInfo>,
}

/// 轨道种类
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
}

/// 一条可播放轨道的元数据
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    /// 容器内的流索引
    pub index: u32,
    pub kind: TrackKind,
    pub codec: String,
    /// 语言标签；容器未标注时为 `null`
    pub language: Option<String>,
    pub title: Option<String>,
    /// 容器自带的 default 标记
    pub default: bool,
    /// 本次播放实际选中的轨道
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoStreamInfo {
    /// 显示宽度（SAR 已应用，旋转 90/270 时已与高度对调）
    pub width: u32,
    /// 显示高度（SAR 已应用，旋转 90/270 时已与宽度对调）
    pub height: u32,
    pub codec: String,
    pub fps: f64,
    /// 容器 display matrix 的顺时针旋转角：0 / 90 / 180 / 270
    ///
    /// `width`/`height` **已经**是旋转后的尺寸；客户端自己画纹理时才需要这个
    /// 值，直接把 Rust 侧渲染结果贴上去的客户端可以忽略。
    pub rotation: u16,
    /// 与旋转叠加的镜像轴；`null` 表示无镜像
    pub mirror: Option<MirrorAxis>,
}

/// 显示矩阵里的镜像轴
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorAxis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioStreamInfo {
    pub codec: String,
    pub channels: u32,
    pub sample_rate: u32,
    /// 实际启用的输出模式：`pcm` 或 `passthrough`。旧契约夹具没有该字段，
    /// 因此默认缺失表示 `pcm`，不破坏已有客户端。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleSnapshot {
    pub loaded: bool,
    pub visible: bool,
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DanmakuSnapshot {
    pub loaded: bool,
    pub visible: bool,
    pub opacity: u8,
    pub count: u64,
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceSnapshot {
    pub status: SurfaceStatus,
    pub kind: Option<SurfaceKind>,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub rendered_frames: u64,
    pub dropped_frames: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotError {
    pub code: ErrorCode,
    pub code_num: i32,
    pub message: String,
}
/// AV 同步参数。所有字段都有合理默认值，与硬编码时期行为一致。
///
/// 通过 `Command::SetSyncConfig` 运行时调整；`None` 字段表示"沿用当前值"。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncConfig {
    /// 帧落后主时钟超过此阈值（秒）时丢弃该帧。默认 0.1（100ms）。
    pub max_sync_threshold: f64,
    /// 连续丢帧超过此数时强制显示一帧，打破死亡螺旋。默认 5。
    pub max_consecutive_drops: u32,
    /// 帧与主时钟漂移超过此值（秒）时强制重新同步。默认 2.0。
    pub max_drift_secs: f64,
    /// 音频读数超过此时长（毫秒）未推进即视为设备停摆。默认 500。
    pub gate_max_age_ms: u64,
    /// 音频读数倒退超过此幅度（秒）才算回退；更小的是正常抖动。默认 0.05。
    pub gate_regression_tolerance: f64,
    /// 地板余量（秒）：ring buffer 最多积压约 1 秒未播采样。默认 1.0。
    pub gate_floor_slack: f64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            max_sync_threshold: 0.1,
            max_consecutive_drops: 5,
            max_drift_secs: 2.0,
            gate_max_age_ms: 500,
            gate_regression_tolerance: 0.05,
            gate_floor_slack: 1.0,
        }
    }
}

/// AB 循环区间。播放到 `b_ms` 时自动跳回 `a_ms`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbLoop {
    pub a_ms: u64,
    pub b_ms: u64,
}

/// 章节标记。`start_ms`/`end_ms` 是章节的起止时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub index: u32,
    pub title: Option<String>,
    pub start_ms: u64,
    pub end_ms: u64,
}
