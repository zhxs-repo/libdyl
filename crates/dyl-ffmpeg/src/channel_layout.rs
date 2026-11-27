//! `AVChannelLayout` → `dyl_core::ChannelLayout` 的转换。
//!
//! 只在这里读取 FFmpeg 的声道枚举；`AudioFrame` 及下游只看到自有类型。
//! 无法识别的位置（顶层/双极/Ambisonic 等）不猜，标成 `Unknown` 让混音器
//! 回退到按声道数推断。

use dyl_core::{ChannelLayout, Speaker};
use ffmpeg_next::ffi;

/// 从 FFmpeg 布局提取说话人身份与存储顺序。
pub fn from_av(layout: &ffi::AVChannelLayout) -> ChannelLayout {
    let channels = layout.nb_channels.max(0) as usize;
    if channels == 0 {
        return ChannelLayout::Unspecified;
    }
    if layout.order == ffi::AVChannelOrder::AV_CHANNEL_ORDER_UNSPEC
        || layout.order == ffi::AVChannelOrder::AV_CHANNEL_ORDER_AMBISONIC
    {
        return ChannelLayout::Unspecified;
    }

    let mut speakers = Vec::with_capacity(channels);
    for i in 0..channels {
        // av_channel_layout_channel_from_index 对 NATIVE 与 CUSTOM 都返回
        // 存储顺序上的第 i 个声道；UNSPEC 上面已提前返回。
        let channel = unsafe { ffi::av_channel_layout_channel_from_index(layout, i as u32) };
        let speaker = match channel {
            ffi::AVChannel::AV_CHAN_FRONT_LEFT => Speaker::FrontLeft,
            ffi::AVChannel::AV_CHAN_FRONT_RIGHT => Speaker::FrontRight,
            ffi::AVChannel::AV_CHAN_FRONT_CENTER => Speaker::FrontCenter,
            ffi::AVChannel::AV_CHAN_LOW_FREQUENCY => Speaker::Lfe,
            ffi::AVChannel::AV_CHAN_BACK_LEFT => Speaker::BackLeft,
            ffi::AVChannel::AV_CHAN_BACK_RIGHT => Speaker::BackRight,
            ffi::AVChannel::AV_CHAN_BACK_CENTER => Speaker::BackCenter,
            ffi::AVChannel::AV_CHAN_SIDE_LEFT => Speaker::SideLeft,
            ffi::AVChannel::AV_CHAN_SIDE_RIGHT => Speaker::SideRight,
            _ => return ChannelLayout::Unknown(channels as u32),
        };
        speakers.push(speaker);
    }
    ChannelLayout::Custom(speakers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_mask(mask: u64) -> ChannelLayout {
        unsafe {
            let mut layout: ffi::AVChannelLayout = std::mem::zeroed();
            assert_eq!(ffi::av_channel_layout_from_mask(&mut layout, mask), 0);
            let converted = from_av(&layout);
            ffi::av_channel_layout_uninit(&mut layout);
            converted
        }
    }

    #[test]
    fn five_one_side_and_back_are_distinguished() {
        let side = from_mask(ffi::AV_CH_LAYOUT_5POINT1);
        let back = from_mask(ffi::AV_CH_LAYOUT_5POINT1_BACK);
        assert_eq!(side.speakers(6).unwrap()[4], Speaker::SideLeft);
        assert_eq!(back.speakers(6).unwrap()[4], Speaker::BackLeft);
        assert_ne!(side, back);
    }

    #[test]
    fn seven_one_keeps_native_order() {
        let layout = from_mask(ffi::AV_CH_LAYOUT_7POINT1);
        assert_eq!(
            layout.speakers(8).unwrap(),
            vec![
                Speaker::FrontLeft,
                Speaker::FrontRight,
                Speaker::FrontCenter,
                Speaker::Lfe,
                Speaker::BackLeft,
                Speaker::BackRight,
                Speaker::SideLeft,
                Speaker::SideRight,
            ]
        );
    }

    #[test]
    fn unsupported_positions_fall_back_to_unknown() {
        // 22.2 含顶层声道，不属于 dyl-audio 支持的混音位置。
        let layout = from_mask(ffi::AV_CH_LAYOUT_22POINT2);
        assert!(matches!(layout, ChannelLayout::Unknown(_)));
    }

    #[test]
    fn unspecified_layout_stays_unspecified() {
        unsafe {
            let mut layout: ffi::AVChannelLayout = std::mem::zeroed();
            layout.order = ffi::AVChannelOrder::AV_CHANNEL_ORDER_UNSPEC;
            layout.nb_channels = 2;
            assert_eq!(from_av(&layout), ChannelLayout::Unspecified);
        }
    }
}
