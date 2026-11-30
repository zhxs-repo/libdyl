//! 位图字幕（PGS）真实文件回归。
//!
//! 资产不入库，本机生成后放 `tmp_verify/`（见文件末尾）；缺资产时 SKIP。
//! 样本来自 FFmpeg 官方 samples 的 `sub/PGS/supsample.mkv`：
//!
//! - `pgs_sample2.mkv` 是把 `.sup` 抽出来后重封装的**未压缩**版，任何构建都能解；
//! - `pgs_sample.mkv` 是原始文件，字幕轨带 `ContentCompAlgo=0`（zlib）。只有
//!   FFmpeg 编入 zlib 时 matroskadec 才会解压，否则压缩字节会原样交给 PGS
//!   解析器，看起来像“字幕损坏”。这条用例就是 G-46 的验收点。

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

/// Matroska 压缩字幕轨（`ContentCompAlgo=0`，zlib）能被解出来。
///
/// 这条用例覆盖的是**构建配置**而不是解析逻辑：同一个 PGS payload，未压缩版由
/// `pgs_bitmap_decodes_and_then_clears` 覆盖，这里只证明 FFmpeg 带 zlib 时
/// matroskadec 真的会把压缩轨 inflate。没有 zlib 的构建（`avutil_configuration`
/// 里没有 `--enable-zlib`）显式跳过，并在 stderr 说明怎么补。
///
/// 本机实测的失败形态（用于确认这条断言真的有效）：matroskadec 打
/// `Unsupported encoding type` + `Could not find codec parameters ... unspecified size`，
/// 于是 `codecpar` 的 1280×720 丢失，画布退回容器显示尺寸 720×480。所以画布断言
/// 本身就是「解压没发生」的判据。
#[test]
fn zlib_compressed_pgs_track_is_inflated() {
    if !dyl_ffmpeg::capabilities::zlib_available() {
        eprintln!(
            "SKIP zlib_compressed_pgs_track_is_inflated: 本构建 FFmpeg 没有 --enable-zlib；\
             Windows 需 `vcpkg install ffmpeg[zlib]`，Android 见 scripts/build_ffmpeg_android.sh"
        );
        return;
    }
    let Some(path) = common::asset_or_skip(
        "pgs_sample.mkv",
        "需要原始 PGS 样本（字幕轨带 zlib 压缩）；见本文件末尾的生成命令",
    ) else {
        return;
    };

    let mut demuxer = FfmpegDemuxer::new();
    demuxer
        .open(
            &path,
            &TrackSelection::default(),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("open compressed pgs mkv");
    let info = demuxer.info().cloned().expect("media info");
    assert_eq!(
        info.subtitle_stream_index,
        Some(1),
        "样本只有 视频+字幕 两条流：{info:?}"
    );
    assert!(info.subtitle_codec_id.is_some_and(|c| c.is_bitmap()));

    let ctx = demuxer.take_subtitle_codec_context().expect("subtitle ctx");
    let mut decoder = open_bitmap_subtitle_decoder(ctx, (info.display_width, info.display_height))
        .expect("open bitmap decoder");
    assert_eq!(decoder.canvas(), (1280, 720));

    for _ in 0..10_000 {
        let Some(pkt) = demuxer.read_packet().expect("read packet") else {
            break;
        };
        if Some(pkt.stream_index) != info.subtitle_stream_index {
            continue;
        }
        // 上面那条画布断言已经在打开阶段抓到了「没解压」；这里再兜一层：
        // 就算某个构建侥幸留下了 codecpar 尺寸，deflate 字节送进 PGS 段解析也
        // 会失败。
        let Some(frame) = decoder
            .decode(&pkt.data, pkt.pts.unwrap_or(0))
            .expect("压缩轨未解压：PGS 段解析失败")
        else {
            continue;
        };
        if frame.bitmaps.is_empty() {
            continue;
        }
        let bitmap = &frame.bitmaps[0];
        assert_eq!(
            (bitmap.x, bitmap.y, bitmap.width, bitmap.height),
            (299, 656, 689, 56),
            "解压后的第一条 display set 应与未压缩版完全一致"
        );
        let painted = bitmap.rgba.chunks(4).filter(|px| px[3] > 0).count();
        assert!(painted > 1000, "位图应有可见像素，实际 {painted}");
        return;
    }
    panic!("压缩 PGS 轨没有解出任何帧");
}

// 生成样本（Windows / Git Bash）：
//   curl -L -o tmp_verify/pgs_sample.mkv https://samples.ffmpeg.org/sub/PGS/supsample.mkv
//   ffmpeg -y -i tmp_verify/pgs_sample.mkv -map 0:s -c:s copy -f sup tmp_verify/pgs_sample.sup
//   ffmpeg -y -i tmp_verify/test_video.mp4 -i tmp_verify/pgs_sample.sup \
//     -map 0:v -map 0:a? -map 1:s -c copy tmp_verify/pgs_sample2.mkv
//
// `pgs_sample.mkv` 保持原样：它的字幕轨带 zlib 压缩，是 zlib 支持的正样本。
