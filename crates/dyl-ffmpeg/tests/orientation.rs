//! 显示方向（display matrix）回归。
//!
//! 手机竖拍的视频在编码层是横的，方向写在 MP4 的 `tkhd` 矩阵里。这里就地把
//! `test_video.mp4` 的矩阵改写成 8 种正交方向，验证两件事：
//!
//! 1. `MediaInfo` 的显示尺寸按旋转交换宽高（几何层）；
//! 2. 解码帧带同一个方向（渲染层靠它转 UV）。
//!
//! 方向的符号以 `ffmpeg -i` 的实际输出为准：矩阵 `[0,1,-1,0]` 是顺时针 90°，
//! 它在 `ffprobe` 里报 `rotation=-90`。改错符号会让竖拍视频躺倒 180°。

mod common;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use dyl_ffmpeg::hwaccel::Policy;
use dyl_ffmpeg::{
    Demuxer, FfmpegDemuxer, FfmpegVideoDecoder, Mirror, Orientation, TrackSelection, VideoDecoder,
};

const FP: i32 = 1 << 16;

/// `tkhd` 里 2×2 线性部分的常见写法：`(m0, m1, m3, m4)`，行主序 9 元矩阵
/// 的其余项固定为单位阵尾巴。
fn matrix(m0: i32, m1: i32, m3: i32, m4: i32) -> [i32; 9] {
    [m0, m1, 0, m3, m4, 0, 0, 0, 0x4000_0000]
}

/// 把基准 MP4 的 tkhd 矩阵替换成 `m`，返回新文件字节。
///
/// 只支持 `tkhd` version 0（本项目测试素材由 FFmpeg 生成，就是 version 0）。
fn patch_display_matrix(src: &[u8], m: [i32; 9], transpose: bool) -> Option<Vec<u8>> {
    let mut data = src.to_vec();
    let idx = data.windows(4).position(|w| w == b"tkhd")?;
    let box_start = idx.checked_sub(4)?;
    if *data.get(box_start + 8)? != 0 {
        return None; // version 1 的字段偏移不同
    }
    let matrix_at = box_start + 48;
    if matrix_at + 36 > data.len() {
        return None;
    }
    for (i, v) in m.iter().enumerate() {
        data[matrix_at + i * 4..matrix_at + i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    // tkhd 的宽高是 16.16 定点的显示尺寸，旋转 90/270 时要跟着换
    let size_at = box_start + 84;
    if transpose && size_at + 8 <= data.len() {
        let w = u32::from_be_bytes(data[size_at..size_at + 4].try_into().ok()?);
        let h = u32::from_be_bytes(data[size_at + 4..size_at + 8].try_into().ok()?);
        data[size_at..size_at + 4].copy_from_slice(&h.to_be_bytes());
        data[size_at + 4..size_at + 8].copy_from_slice(&w.to_be_bytes());
    }
    Some(data)
}

struct Case {
    name: &'static str,
    matrix: [i32; 9],
    rotation: u16,
    mirror: Mirror,
}

const CASES: &[Case] = &[
    Case {
        name: "identity",
        matrix: [FP, 0, 0, 0, FP, 0, 0, 0, 0x4000_0000],
        rotation: 0,
        mirror: Mirror::None,
    },
    Case {
        name: "rotate90",
        matrix: [0, FP, 0, -FP, 0, 0, 0, 0, 0x4000_0000],
        rotation: 90,
        mirror: Mirror::None,
    },
    Case {
        name: "rotate180",
        matrix: [-FP, 0, 0, 0, -FP, 0, 0, 0, 0x4000_0000],
        rotation: 180,
        mirror: Mirror::None,
    },
    Case {
        name: "rotate270",
        matrix: [0, -FP, 0, FP, 0, 0, 0, 0, 0x4000_0000],
        rotation: 270,
        mirror: Mirror::None,
    },
    Case {
        name: "hflip",
        matrix: [-FP, 0, 0, 0, FP, 0, 0, 0, 0x4000_0000],
        rotation: 0,
        mirror: Mirror::Horizontal,
    },
    Case {
        name: "vflip",
        matrix: [FP, 0, 0, 0, -FP, 0, 0, 0, 0x4000_0000],
        rotation: 0,
        mirror: Mirror::Vertical,
    },
    Case {
        name: "hflip_rotate90",
        matrix: [0, -FP, 0, -FP, 0, 0, 0, 0, 0x4000_0000],
        rotation: 90,
        mirror: Mirror::Horizontal,
    },
    Case {
        name: "transpose",
        matrix: [0, FP, 0, FP, 0, 0, 0, 0, 0x4000_0000],
        rotation: 270,
        mirror: Mirror::Horizontal,
    },
];

#[test]
fn display_matrix_drives_geometry_and_decoded_frames() {
    let Some(base) = common::asset_or_skip(
        "test_video.mp4",
        "需要一段普通 MP4；测试会在内存里改写它的 tkhd 矩阵",
    ) else {
        return;
    };
    ffmpeg_next::init().expect("ffmpeg init");
    let bytes = std::fs::read(&base).expect("read base video");
    let dir = std::env::temp_dir().join("dyl_orientation");
    std::fs::create_dir_all(&dir).expect("create temp dir");

    for case in CASES {
        let Some(patched) = patch_display_matrix(&bytes, case.matrix, false) else {
            eprintln!("SKIP: {} 的 tkhd 不是 version 0，改不了矩阵", case.name);
            return;
        };
        let path = dir.join(format!("{}.mp4", case.name));
        std::fs::write(&path, &patched).expect("write sample");

        let mut demuxer = FfmpegDemuxer::new();
        demuxer
            .open(
                path.to_str().unwrap(),
                &TrackSelection::default(),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap_or_else(|e| panic!("open {}: {e}", case.name));
        let info = demuxer.info().cloned().expect("media info");

        let expected = Orientation {
            rotation: case.rotation,
            mirror: case.mirror,
        };
        assert_eq!(
            info.orientation, expected,
            "{} 的容器方向解错了（矩阵 {:?}）",
            case.name, case.matrix
        );
        let (dw, dh) = expected.apply_to_size(info.width, info.height);
        assert_eq!(
            (info.display_width, info.display_height),
            (dw, dh),
            "{} 的显示尺寸没有按旋转交换",
            case.name
        );
        if expected.swaps_axes() {
            assert_ne!(
                (info.display_width, info.display_height),
                (info.width, info.height),
                "{} 旋转 90/270 必须交换宽高",
                case.name
            );
        }

        // 解码帧必须带上同一个方向：渲染器的 UV 旋转读的就是这个字段
        let video_idx = info.video_stream_index.expect("video stream");
        let ctx = demuxer.take_video_codec_context().expect("video context");
        let mut decoder = FfmpegVideoDecoder::with_policy(ctx, Policy::SoftwareOnly, None)
            .expect("video decoder")
            .with_orientation(info.orientation);
        let mut decoded = None;
        while decoded.is_none() {
            let Some(packet) = demuxer.read_packet().expect("read packet") else {
                decoder.send_eof().expect("send eof");
                match decoder.receive_frame() {
                    Ok(Some(frame)) => decoded = Some(frame),
                    _ => break,
                }
                break;
            };
            if packet.stream_index != video_idx {
                continue;
            }
            decoder.submit_packet(&packet).expect("submit packet");
            while let Ok(Some(frame)) = decoder.receive_frame() {
                decoded.get_or_insert(frame);
            }
        }
        let frame = decoded.unwrap_or_else(|| panic!("{} 没解出帧", case.name));
        assert_eq!(
            frame.orientation, expected,
            "{} 的解码帧方向与容器不一致",
            case.name
        );
        assert_eq!(
            (frame.display_width, frame.display_height),
            (info.display_width, info.display_height),
            "{} 的帧显示尺寸与容器信息不一致",
            case.name
        );
        assert_eq!(
            (frame.width, frame.height),
            (info.width, info.height),
            "{} 的平面尺寸不该被旋转改动",
            case.name
        );
    }
}

/// 矩阵表达不了的方向（斜角）必须安静地退回不旋转，而不是画歪
#[test]
fn odd_matrix_falls_back_to_identity() {
    let Some(base) = common::asset_or_skip(
        "test_video.mp4",
        "需要一段普通 MP4；测试会在内存里改写它的 tkhd 矩阵",
    ) else {
        return;
    };
    ffmpeg_next::init().expect("ffmpeg init");
    let bytes = std::fs::read(&base).expect("read base video");
    let c = (std::f64::consts::FRAC_PI_4.cos() * 65536.0) as i32;
    let s = (std::f64::consts::FRAC_PI_4.sin() * 65536.0) as i32;
    let patched = patch_display_matrix(&bytes, matrix(c, -s, s, c), false).expect("patch matrix");

    let dir = std::env::temp_dir().join("dyl_orientation");
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("odd.mp4");
    std::fs::write(&path, patched).expect("write sample");

    let mut demuxer = FfmpegDemuxer::new();
    demuxer
        .open(
            path.to_str().unwrap(),
            &TrackSelection::default(),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("open odd.mp4");
    let info = demuxer.info().cloned().expect("media info");
    assert!(
        info.orientation.is_identity(),
        "45° 矩阵应退回不旋转，实际 {:?}",
        info.orientation
    );
    assert_eq!(
        (info.display_width, info.display_height),
        (info.width, info.height)
    );
}
