//! 真实 AC3 素材的 IEC 61937 封帧回归。

use dyl_ffmpeg::{Demuxer, FfmpegDemuxer, Iec61937Framer, TrackSelection};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

mod common;

#[test]
fn ac3_packets_become_fixed_size_bursts() {
    let path = common::asset_or_skip(
        "ac3_test.mkv",
        "ffmpeg -f lavfi -i sine -ac 2 -ar 48000 -c:a ac3 tmp_verify/ac3_test.mkv",
    );
    let Some(path) = path else {
        return;
    };
    ffmpeg_next::init().expect("ffmpeg init");
    let mut demuxer = FfmpegDemuxer::new();
    demuxer
        .open(
            &path,
            &TrackSelection::default(),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("open AC3 sample");
    let audio_idx = demuxer.info().unwrap().audio_stream_index.unwrap();
    let mut framer = Iec61937Framer::new();
    let mut bursts = 0usize;
    while bursts < 10 {
        let pkt = match demuxer.read_packet().expect("read_packet") {
            Some(p) => p,
            None => break,
        };
        if pkt.stream_index != audio_idx {
            continue;
        }
        let burst = framer
            .frame(dyl_ffmpeg::AudioCodecId::Ac3, &pkt.data)
            .expect("frame AC3")
            .expect("AC3 emits one burst per packet");
        assert_eq!(burst.len(), 6144);
        assert_eq!(&burst[..4], &[0x72, 0xF8, 0x1F, 0x4E]);
        bursts += 1;
    }
    assert!(
        bursts >= 10,
        "sample should contain at least 10 AC3 packets"
    );
}
