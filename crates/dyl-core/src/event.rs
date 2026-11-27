use serde::{Deserialize, Serialize};

use crate::contract::MirrorAxis;

/// 视频流信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoInfo {
    /// 显示宽度（SAR 已应用，旋转 90/270 时已对调）
    pub width: u32,
    /// 显示高度（SAR 已应用，旋转 90/270 时已对调）
    pub height: u32,
    pub codec: String,
    pub fps: f64,
    /// 顺时针旋转角（0/90/180/270）；`width`/`height` 已按它调整过
    #[serde(default)]
    pub rotation: u16,
    /// 镜像轴；`null` 表示无镜像
    #[serde(default)]
    pub mirror: Option<MirrorAxis>,
}

/// 音频流信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioInfo {
    pub codec: String,
    pub channels: u32,
    pub sample_rate: u32,
}
