//! 真实素材上的声道布局传递：容器 → 解码器 → AudioFrame。
//!
//! 单元测试覆盖了矩阵计算，这里钉住“布局真的越过了 FFmpeg 边界”：
//! 5.1(side) 素材不能被降级成只有 6 个声道的匿名帧。

use dyl_core::Speaker;
use dyl_ffmpeg::{AudioDecoder, Demuxer, FfmpegAudioDecoder, FfmpegDemuxer, TrackSelection};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

mod common;

fn open_five_one() -> Option<FfmpegDemuxer> {
    let path = common::asset_or_skip(
        "audio_51_dialogue.mka",
        "FFmpeg 生成 6 声道 FLAC：tmp_verify/audio_51_dialogue.mka",
    )?;
    ffmpeg_next::init().expect("ffmpeg init");
    let mut demuxer = FfmpegDemuxer::new();
    demuxer
        .open(
            &path,
            &TrackSelection::default(),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("open 5.1 sample");
    Some(demuxer)
}

#[test]
fn five_one_layout_survives_demux_and_decode() {
    let Some(mut demuxer) = open_five_one() else {
        return;
    };
    let info = demuxer.info().cloned().expect("media info");
    assert_eq!(info.channels, 6);
    let speakers = info
        .audio_channel_layout
        .speakers(6)
        .expect("real 5.1 layout must be available");
    assert_eq!(speakers[0], Speaker::FrontLeft);
    assert_eq!(speakers[2], Speaker::FrontCenter);
    // 这份素材由 FFmpeg 编码为 5.1(back)；侧/后变体由单元测试单独钉住。
    assert!(matches!(speakers[4], Speaker::SideLeft | Speaker::BackLeft));
    assert!(matches!(
        speakers[5],
        Speaker::SideRight | Speaker::BackRight
    ));

    let ctx = demuxer.take_audio_codec_context().expect("audio ctx");
    let mut decoder = FfmpegAudioDecoder::from_stream_context(ctx).expect("decoder");
    let audio_idx = info.audio_stream_index.expect("audio stream");
    let mut frames = 0usize;
    while frames < 4 {
        let pkt = match demuxer.read_packet().expect("read_packet") {
            Some(p) => p,
            None => break,
        };
        if pkt.stream_index != audio_idx {
            continue;
        }
        decoder.submit_packet(&pkt).expect("submit");
        while let Some(frame) = decoder.receive_frame().expect("receive") {
            assert_eq!(frame.channels, 6);
            assert_eq!(
                frame.channel_layout, info.audio_channel_layout,
                "解码帧必须带容器声明的布局，否则下游只能按声道数猜"
            );
            frames += 1;
        }
    }
    assert!(frames > 0, "sample should decode at least one audio frame");
}
