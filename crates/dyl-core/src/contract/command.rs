use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{CommandOp, DecodeMode, SeekMode, SyncConfig, TrackKind, SCHEMA_VERSION};

/// 空间上采样算法。默认 `off`（双线性）；`fsr1` / `sgsr1` 在显示矩形明显大于
/// 视频尺寸时生效，与具体输出实现无关，故定义在契约层。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Upscaler {
    Off,
    Fsr1,
    Sgsr1,
}

/// 命令统一信封。
///
/// 序列化为扁平对象：`{"schema":1,"request_id":101,"op":"play"}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandEnvelope {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<u64>,
    #[serde(flatten)]
    pub command: Command,
}

impl CommandEnvelope {
    pub fn new(command: Command) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            request_id: None,
            command,
        }
    }

    pub fn with_request_id(request_id: u64, command: Command) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            request_id: Some(request_id),
            command,
        }
    }
}

/// 命令集合。与旧版 v4 的外部标签不同，本契约使用 `op` 内部标签。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    LoadFile {
        url: String,
        /// 附加 HTTP 请求头（ABI 0.9.0），只对 `http(s)` 来源生效。
        ///
        /// 名字大小写不敏感，同名后者覆盖前者。值里不允许 CR/LF（否则等于让
        /// 调用方注入任意请求头），条数与总字节有上限；违规同步
        /// `invalid_argument`。`User-Agent` / `Referer` 会映射到 FFmpeg 的专用
        /// 选项，其余拼进自定义头。整份头随本次加载保存，seek/切轨重开时沿用。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headers: Option<BTreeMap<String, String>>,
        /// 显式 HTTP 代理（ABI 0.9.0），`http://host:port`。
        ///
        /// `None` 时沿用 FFmpeg 默认的 `http_proxy` 环境变量。同样只对 `http(s)` 生效。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proxy: Option<String>,
    },
    Play,
    Pause,
    Stop,
    Seek {
        position_ms: u64,
        mode: SeekMode,
    },
    SeekRelative {
        delta_ms: i64,
        mode: SeekMode,
    },
    SetVolume {
        volume: u8,
    },
    SetMute {
        muted: bool,
    },
    SetSubtitleVisible {
        visible: bool,
    },
    LoadSubtitle {
        path: String,
    },
    SetDanmakuVisible {
        visible: bool,
    },
    SetDanmakuOpacity {
        opacity: u8,
    },
    LoadDanmaku {
        path: String,
    },
    /// 换用另一条音轨或字幕轨。`index` 是 `media.tracks[].index`（容器流索引）。
    ///
    /// `kind: video` 未声明支持，同步返回 `not_supported`；选到已经选中的轨是幂等
    /// 的 `ok`，不会重开管线。关字幕走 `set_subtitle_visible`，这里没有「无」的选择。
    SelectTrack {
        kind: TrackKind,
        index: u32,
    },
    /// 切换解码方式。`auto` 只在本构建声明了 `features.hw_decode` 时可用，否则同步
    /// 返回 `not_supported`；切换本身是重开管线，快照里的 `decode.backend` 是实际结果。
    SetDecodeMode {
        mode: DecodeMode,
    },
    /// 设置播放速率。`speed` 范围 0.25–4.0；1.0 为正常速度。
    /// 音频按速率重采样（变调不补偿）；视频时钟按速率缩放。
    SetSpeed {
        speed: f64,
    },
    /// 截取当前画面。`with_subtitle` 含字幕层，`with_danmaku` 含弹幕层。
    /// 结果在 `command_completed.result` 里返回 `{"path": "..."}`。
    Screenshot {
        with_subtitle: bool,
        with_danmaku: bool,
    },
    /// 字幕延迟（毫秒，正数推迟、负数提前）。
    SetSubtitleDelay {
        delay_ms: i64,
    },
    /// 音频延迟（毫秒，正数推迟、负数提前）。
    SetAudioDelay {
        delay_ms: i64,
    },
    /// AB 循环：设置 A/B 点后播放到 B 自动跳回 A。`a_ms`/`b_ms` 都为 `None` 清除循环；
    /// 只给一个或 `a_ms >= b_ms` 为非法参数（`invalid_argument`）。循环是内部 seek，
    /// 不产生 `seek_completed` 事件；加载新文件时自动清除。
    SetAbLoop {
        a_ms: Option<u64>,
        b_ms: Option<u64>,
    },
    /// 跳转到指定章节。`index` 是 `snapshot.chapters[].index`。
    SeekChapter {
        index: u32,
    },
    /// 设置 AV 同步参数。`config` 为 `None` 时恢复默认值，`Some` 时全量替换当前配置。
    SetSyncConfig {
        config: Option<SyncConfig>,
    },
    /// 切换空间上采样算法。即时生效（下一帧），不重开管线；`off` 回到双线性。
    SetUpscale {
        upscaler: Upscaler,
    },
}

impl Command {
    /// 不带请求头/代理的 `load_file`。
    ///
    /// 构造器而不是结构体字面量：`LoadFile` 的可选字段每加一次都要改遍所有调用点，
    /// 而绝大多数调用点只关心 URL。
    pub fn load_file(url: impl Into<String>) -> Self {
        Self::LoadFile {
            url: url.into(),
            headers: None,
            proxy: None,
        }
    }

    /// 带 HTTP 请求头/代理的 `load_file`（ABI 0.9.0）。参数原样进入契约，
    /// 合法性由 `dyl-ffmpeg` 在同步校验阶段判定。
    pub fn load_file_with(
        url: impl Into<String>,
        headers: Option<BTreeMap<String, String>>,
        proxy: Option<String>,
    ) -> Self {
        Self::LoadFile {
            url: url.into(),
            headers,
            proxy,
        }
    }

    pub const fn op(&self) -> CommandOp {
        match self {
            Self::LoadFile { .. } => CommandOp::LoadFile,
            Self::Play => CommandOp::Play,
            Self::Pause => CommandOp::Pause,
            Self::Stop => CommandOp::Stop,
            Self::Seek { .. } => CommandOp::Seek,
            Self::SeekRelative { .. } => CommandOp::SeekRelative,
            Self::SetVolume { .. } => CommandOp::SetVolume,
            Self::SetMute { .. } => CommandOp::SetMute,
            Self::SetSubtitleVisible { .. } => CommandOp::SetSubtitleVisible,
            Self::LoadSubtitle { .. } => CommandOp::LoadSubtitle,
            Self::SetDanmakuVisible { .. } => CommandOp::SetDanmakuVisible,
            Self::SetDanmakuOpacity { .. } => CommandOp::SetDanmakuOpacity,
            Self::LoadDanmaku { .. } => CommandOp::LoadDanmaku,
            Self::SelectTrack { .. } => CommandOp::SelectTrack,
            Self::SetDecodeMode { .. } => CommandOp::SetDecodeMode,
            Self::SetSpeed { .. } => CommandOp::SetSpeed,
            Self::Screenshot { .. } => CommandOp::Screenshot,
            Self::SetSubtitleDelay { .. } => CommandOp::SetSubtitleDelay,
            Self::SetAudioDelay { .. } => CommandOp::SetAudioDelay,
            Self::SetAbLoop { .. } => CommandOp::SetAbLoop,
            Self::SeekChapter { .. } => CommandOp::SeekChapter,
            Self::SetSyncConfig { .. } => CommandOp::SetSyncConfig,
            Self::SetUpscale { .. } => CommandOp::SetUpscale,
        }
    }
}
