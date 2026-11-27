//! 与后端无关的音频格式元数据。
//!
//! `AVChannelLayout` 不能越过 crate 边界，但「5.1(side) 与 5.1(back) 不同」
//! 这件事必须越过：否则 `dyl-audio` 只能按声道数猜布局，2/6/8 声道的下混
//! 会把中置、侧环绕与后环绕放错位置。这里用自有类型承载说话人身份与顺序。

/// 扬声器身份。取值与 FFmpeg `AVChannel` 的前 9 个常用位置一一对应。
///
/// `Other` 表示布局里有我们尚不支持混音系数的位置（顶层、双极等）。
/// 遇到它时按「布局未知」回退到按声道数推断，而不是猜一个错误位置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaker {
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    BackLeft,
    BackRight,
    BackCenter,
    SideLeft,
    SideRight,
    Other,
}

/// 与 FFmpeg `av_channel_layout_default` 等价的默认布局。
///
/// 超过 8 声道没有公认默认值，返回 `None`，由调用方按位置一一对应。
pub fn default_speakers(channels: usize) -> Option<&'static [Speaker]> {
    use Speaker::*;
    const MONO: &[Speaker] = &[FrontCenter];
    const STEREO: &[Speaker] = &[FrontLeft, FrontRight];
    const TWO_ONE: &[Speaker] = &[FrontLeft, FrontRight, Lfe];
    const QUAD: &[Speaker] = &[FrontLeft, FrontRight, BackLeft, BackRight];
    const FIVE_ZERO: &[Speaker] = &[FrontLeft, FrontRight, FrontCenter, BackLeft, BackRight];
    const FIVE_ONE: &[Speaker] = &[FrontLeft, FrontRight, FrontCenter, Lfe, BackLeft, BackRight];
    const SIX_ONE: &[Speaker] = &[
        FrontLeft,
        FrontRight,
        FrontCenter,
        Lfe,
        BackCenter,
        SideLeft,
        SideRight,
    ];
    const SEVEN_ONE: &[Speaker] = &[
        FrontLeft,
        FrontRight,
        FrontCenter,
        Lfe,
        BackLeft,
        BackRight,
        SideLeft,
        SideRight,
    ];
    match channels {
        1 => Some(MONO),
        2 => Some(STEREO),
        3 => Some(TWO_ONE),
        4 => Some(QUAD),
        5 => Some(FIVE_ZERO),
        6 => Some(FIVE_ONE),
        7 => Some(SIX_ONE),
        8 => Some(SEVEN_ONE),
        _ => None,
    }
}

/// 声道布局。
///
/// - `Unspecified`：容器/解码器没给布局，按 [`default_speakers`] 推断；
/// - `Custom`：明确的声道身份与**存储顺序**，长度必须等于声道数；
/// - `Unknown`：布局存在但包含当前不支持的位置，与 `Unspecified` 一样
///   按声道数回退（仍无法推断的，例如 22.2，再由混音器按位置对应）。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ChannelLayout {
    #[default]
    Unspecified,
    Custom(Vec<Speaker>),
    Unknown(u32),
}

impl ChannelLayout {
    pub fn custom(speakers: impl IntoIterator<Item = Speaker>) -> Self {
        Self::Custom(speakers.into_iter().collect())
    }

    /// 可用于混音的扬声器顺序；未知/长度不符时返回 `None`。
    pub fn speakers(&self, channels: usize) -> Option<Vec<Speaker>> {
        match self {
            Self::Unspecified => default_speakers(channels).map(|s| s.to_vec()),
            Self::Unknown(_) => default_speakers(channels).map(|s| s.to_vec()),
            Self::Custom(v) if v.len() == channels && !v.contains(&Speaker::Other) => {
                Some(v.clone())
            }
            Self::Custom(_) => None,
        }
    }

    /// 布局是否携带可用的位置信息。
    pub fn is_specified(&self) -> bool {
        matches!(self, Self::Custom(_))
    }
}

/// 可走 bitstream 直通的压缩编码。TrueHD 尚未实现 IEC 61937 封帧，不在此列。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassthroughCodec {
    Ac3,
    Eac3,
    Dts,
}

impl PassthroughCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ac3 => "ac3",
            Self::Eac3 => "eac3",
            Self::Dts => "dts",
        }
    }
}

/// 音频输出模式。PCM 是默认路径；直通时不做重采样/混音/音量。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioOutputMode {
    Pcm,
    Passthrough(PassthroughCodec),
}

impl AudioOutputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pcm => "pcm",
            Self::Passthrough(_) => "passthrough",
        }
    }

    pub fn codec(self) -> Option<PassthroughCodec> {
        match self {
            Self::Pcm => None,
            Self::Passthrough(codec) => Some(codec),
        }
    }
}

/// 音频输出初始化参数。
///
/// `channel_layout` 与 `channels` 同时存在：前者给混音矩阵用，后者在前者
/// 不可用时作为兜底，并用于缓冲尺寸计算。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u32,
    pub channel_layout: ChannelLayout,
    pub mode: AudioOutputMode,
}

impl AudioFormat {
    pub fn new(sample_rate: u32, channels: u32, channel_layout: ChannelLayout) -> Self {
        Self::with_mode(sample_rate, channels, channel_layout, AudioOutputMode::Pcm)
    }

    pub fn with_mode(
        sample_rate: u32,
        channels: u32,
        channel_layout: ChannelLayout,
        mode: AudioOutputMode,
    ) -> Self {
        Self {
            sample_rate,
            channels,
            channel_layout,
            mode,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_one_side_and_back_are_distinct() {
        let side = ChannelLayout::custom([
            Speaker::FrontLeft,
            Speaker::FrontRight,
            Speaker::FrontCenter,
            Speaker::Lfe,
            Speaker::SideLeft,
            Speaker::SideRight,
        ]);
        let back = ChannelLayout::custom([
            Speaker::FrontLeft,
            Speaker::FrontRight,
            Speaker::FrontCenter,
            Speaker::Lfe,
            Speaker::BackLeft,
            Speaker::BackRight,
        ]);
        assert_ne!(side, back);
        assert_eq!(side.speakers(6).unwrap()[4], Speaker::SideLeft);
        assert_eq!(back.speakers(6).unwrap()[4], Speaker::BackLeft);
    }

    #[test]
    fn malformed_and_unknown_layouts_fall_back_to_none() {
        assert_eq!(
            ChannelLayout::custom([Speaker::FrontLeft]).speakers(2),
            None
        );
        assert_eq!(
            ChannelLayout::custom([Speaker::FrontLeft, Speaker::Other]).speakers(2),
            None
        );
        assert_eq!(
            ChannelLayout::Unknown(6).speakers(6),
            Some(default_speakers(6).unwrap().to_vec())
        );
        assert_eq!(
            ChannelLayout::Unknown(24).speakers(24),
            None,
            "22.2 无法按声道数推断"
        );
        assert_eq!(
            ChannelLayout::Unspecified.speakers(8),
            Some(default_speakers(8).unwrap().to_vec())
        );
    }
}
