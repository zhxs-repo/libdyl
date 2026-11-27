//! 内嵌字体附件（MKV `Attachment`）回归。
//!
//! 资产不入库，本机生成后放 `tmp_verify/`：
//! ```bash
//! ffmpeg -y -i tmp_verify/test_video.mp4 -map 0 -c copy \
//!   -attach C:/Windows/Fonts/arial.ttf \
//!   -metadata:s:t mimetype=application/x-truetype-font \
//!   -metadata:s:t filename=arial.ttf tmp_verify/embedded_font.mkv
//! ```
//! 缺资产时 SKIP；资产存在但读不到字体才是失败。

mod common;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use dyl_ffmpeg::{Demuxer, FfmpegDemuxer, TrackSelection};

#[test]
fn attachment_font_is_collected_once() {
    let Some(path) = common::asset_or_skip(
        "embedded_font.mkv",
        "需要带字体附件的 MKV；见本文件头部注释",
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
        .expect("open embedded-font mkv");

    let fonts = demuxer.take_embedded_fonts();
    assert_eq!(fonts.len(), 1, "应收集到 1 个字体附件：{fonts:?}");
    let font = &fonts[0];
    assert_eq!(font.name, "arial.ttf");
    assert!(
        font.data.len() > 10_000,
        "字体字节不像真实字体：{}B",
        font.data.len()
    );
    assert!(
        matches!(
            font.data.get(..4),
            Some([0x00, 0x01, 0x00, 0x00])
                | Some([b't', b'r', b'u', b'e'])
                | Some([b'O', b'T', b'T', b'O'])
        ),
        "字体头不是 TrueType/OpenType：{:02X?}",
        &font.data[..4.min(font.data.len())]
    );

    assert!(
        demuxer.take_embedded_fonts().is_empty(),
        "附件是消费式的，第二次取应为空"
    );
}
