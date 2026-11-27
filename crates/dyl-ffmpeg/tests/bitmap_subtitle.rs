//! 位图字幕（PGS）真实文件回归。
//!
//! 资产不入库，本机生成后放 `tmp_verify/`（见文件末尾）；缺资产时 SKIP。
//! 样本来自 FFmpeg 官方 samples 的 `sub/PGS/supsample.mkv`，先抽成 `.sup`
//! 再与本地 test_video 重封装 —— 原始 MKV 对字幕轨做了 zlib 压缩，而 vcpkg 的
//! FFmpeg 构建没有 zlib，解出来仍是压缩字节（会误判成解码失败）。

mod common;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use dyl_ffmpeg::{open_bitmap_subtitle_decoder, Demuxer, FfmpegDemuxer, TrackSelection};

#[test]
fn pgs_bitmap_decodes_and_then_clears() {
    let Some(path) =
        common::asset_or_skip("pgs_sample2.mkv", "需要 PGS 样本；见本文件末尾的生成命令")
    else {
        return;
    };

    let mut demuxer = FfmpegDemuxer::new();
    demuxer
        .open(
            &path,
            &TrackSelection::default(),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("open pgs mkv");
    let info = demuxer.info().cloned().expect("media info");
    assert_eq!(
        info.subtitle_stream_index,
        Some(2),
        "PGS 轨应被自动选中：{info:?}"
    );
    assert!(info.subtitle_codec_id.is_some_and(|c| c.is_bitmap()));

    let ctx = demuxer.take_subtitle_codec_context().expect("subtitle ctx");
    let mut decoder = open_bitmap_subtitle_decoder(ctx, (info.display_width, info.display_height))
        .expect("open bitmap decoder");
    assert_eq!(decoder.canvas(), (1280, 720), "PGS 画布应来自 codecpar");

    let mut shown = false;
    let mut cleared = false;
    for _ in 0..10_000 {
        let Some(pkt) = demuxer.read_packet().expect("read packet") else {
            break;
        };
        if Some(pkt.stream_index) != info.subtitle_stream_index {
            continue;
        }
        let Some(frame) = decoder
            .decode(&pkt.data, pkt.pts.unwrap_or(0))
            .expect("decode bitmap subtitle")
        else {
            continue;
        };
        if !shown {
            assert_eq!(frame.bitmaps.len(), 1, "样本应只有一张位图");
            let bitmap = &frame.bitmaps[0];
            assert_eq!((bitmap.x, bitmap.y), (299, 656));
            assert_eq!((bitmap.width, bitmap.height), (689, 56));
            assert_eq!(bitmap.rgba.len(), 689 * 56 * 4);
            let painted = bitmap.rgba.chunks(4).filter(|px| px[3] > 0).count();
            assert!(
                painted > 1000,
                "位图应有可见像素，实际 {painted}/{}",
                689 * 56
            );
            shown = true;
        } else {
            assert!(
                frame.bitmaps.is_empty(),
                "第二个 display set 应是清屏，实际 {} 张",
                frame.bitmaps.len()
            );
            cleared = true;
            break;
        }
    }
    assert!(shown, "没有解出任何 PGS 位图");
    assert!(cleared, "没有遇到清屏 display set");
}

// 生成样本（Windows / Git Bash）：
//   curl -L -o tmp_verify/pgs_sample.mkv https://samples.ffmpeg.org/sub/PGS/supsample.mkv
//   ffmpeg -y -i tmp_verify/pgs_sample.mkv -map 0:s -c:s copy -f sup tmp_verify/pgs_sample.sup
//   ffmpeg -y -i tmp_verify/test_video.mp4 -i tmp_verify/pgs_sample.sup \
//     -map 0:v -map 0:a? -map 1:s -c copy tmp_verify/pgs_sample2.mkv
