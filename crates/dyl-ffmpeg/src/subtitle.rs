//! 位图字幕解码（PGS / VobSub / DVB / XSUB）→ RGBA。
//!
//! 文本字幕的 packet 本身就是可读文本，`dyl-pipeline` 直接解析；位图字幕必须走
//! FFmpeg 的 subtitle 解码器，输出 `AVSubtitle` 里的 PAL8 位图。这里把那层 FFI
//! 收在 `dyl-ffmpeg` 内，向上只暴露 `BitmapSubtitleFrame`/`BitmapSubtitle`。
//!
//! 坐标系：rect 的 `x/y/w/h` 由解码器给出，基准是字幕流自己的画布
//! （PGS 通常是 1280x720/1920x1080，VobSub 常是 720x480/576）。画布尺寸从
//! codec context 取，取不到时用调用方给的回退值（视频显示尺寸）。

use dyl_core::{DylError, Result};
use ffmpeg_next::ffi;
use ffmpeg_next::subtitle::Rect;

/// 一张解码后的位图字幕贴图。
#[derive(Debug, Clone)]
pub struct BitmapSubtitle {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// RGBA8，长度 = width × height × 4
    pub rgba: Vec<u8>,
}

/// 一次 display set 的解码结果。
///
/// `end_offset_ms == u32::MAX` 是 PGS 的“无显式结束时间”：一直显示到下一条
/// display set（通常是清屏包）。调用方据此把 `end` 记为无穷，等下一个包关闭。
#[derive(Debug, Clone)]
pub struct BitmapSubtitleFrame {
    pub start_offset_ms: u32,
    pub end_offset_ms: u32,
    /// 空表示清屏（display set 没有对象）
    pub bitmaps: Vec<BitmapSubtitle>,
}

/// 位图字幕解码器抽象：pipeline 只认这个 trait，不接触 FFmpeg 类型。
pub trait BitmapSubtitleDecoder: Send {
    /// 字幕画布尺寸（PGS/VobSub 的坐标系基准）。
    fn canvas(&self) -> (u32, u32);

    /// 解码一个 packet。`pts` 是容器时间基下的原始时间戳（仅用于回填
    /// `AVSubtitle.pts`，多数位图解码器不依赖它定位）。
    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Option<BitmapSubtitleFrame>>;
}

/// 打开位图字幕解码器。
///
/// `fallback_canvas` 在 codec context 没带尺寸时使用（视频显示尺寸）。
pub fn open_bitmap_subtitle_decoder(
    ctx: ffmpeg_next::codec::Context,
    fallback_canvas: (u32, u32),
) -> Result<Box<dyn BitmapSubtitleDecoder>> {
    let (ctx_w, ctx_h) = unsafe {
        (
            (*ctx.as_ptr()).width.max(0) as u32,
            (*ctx.as_ptr()).height.max(0) as u32,
        )
    };
    let canvas = if ctx_w > 0 && ctx_h > 0 {
        (ctx_w, ctx_h)
    } else {
        fallback_canvas
    };

    let decoder = ctx
        .decoder()
        .subtitle()
        .map_err(|e| DylError::Decode(format!("open bitmap subtitle decoder: {e}")))?;
    tracing::info!(
        "bitmap subtitle: decoder opened, canvas={}x{} (ctx={}x{})",
        canvas.0,
        canvas.1,
        ctx_w,
        ctx_h
    );
    Ok(Box::new(FfmpegBitmapDecoder { decoder, canvas }))
}

struct FfmpegBitmapDecoder {
    decoder: ffmpeg_next::decoder::Subtitle,
    canvas: (u32, u32),
}

impl BitmapSubtitleDecoder for FfmpegBitmapDecoder {
    fn canvas(&self) -> (u32, u32) {
        self.canvas
    }

    fn decode(&mut self, data: &[u8], pts: i64) -> Result<Option<BitmapSubtitleFrame>> {
        if data.is_empty() {
            return Ok(None);
        }

        let mut packet = ffmpeg_next::Packet::copy(data);
        packet.set_pts(Some(pts));

        let mut subtitle = ffmpeg_next::Subtitle::new();
        let got = self
            .decoder
            .decode(&packet, &mut subtitle)
            .map_err(|e| DylError::Decode(format!("bitmap subtitle decode: {e}")))?;

        let frame = if got {
            Some(unsafe { extract_frame(&subtitle) })
        } else {
            None
        };

        // ffmpeg-next 的 Subtitle 没有 Drop：不释放会泄漏 rect/palette/位图。
        unsafe {
            ffi::avsubtitle_free(subtitle.as_mut_ptr());
        }
        Ok(frame)
    }
}

/// 读取 `AVSubtitle` 并转成自有类型；调用方负责 `avsubtitle_free`。
unsafe fn extract_frame(subtitle: &ffmpeg_next::Subtitle) -> BitmapSubtitleFrame {
    let mut bitmaps = Vec::new();

    for rect in subtitle.rects() {
        let Rect::Bitmap(bitmap) = rect else {
            continue;
        };
        let width = bitmap.width();
        let height = bitmap.height();
        if width == 0 || height == 0 {
            continue;
        }

        let raw = bitmap.as_ptr();
        let indices = (*raw).data[0];
        let palette = (*raw).data[1];
        let stride = (*raw).linesize[0];
        if indices.is_null() || palette.is_null() || stride == 0 {
            continue;
        }

        let Some(rgba) = pal8_to_rgba(indices, palette, stride, width, height) else {
            continue;
        };
        bitmaps.push(BitmapSubtitle {
            x: bitmap.x() as u32,
            y: bitmap.y() as u32,
            width,
            height,
            rgba,
        });
    }

    BitmapSubtitleFrame {
        start_offset_ms: subtitle.start(),
        end_offset_ms: subtitle.end(),
        bitmaps,
    }
}

/// PAL8（调色板索引 + `uint32_t[256]` 调色板）→ RGBA8。
///
/// 调色板项由 FFmpeg 的 `RGBA(r,g,b,a)` 宏生成，数值布局是
/// `(a << 24) | (r << 16) | (g << 8) | b`，与主机字节序无关。
unsafe fn pal8_to_rgba(
    indices: *const u8,
    palette: *const u8,
    stride: i32,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let palette = std::slice::from_raw_parts(palette as *const u32, 256);
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];

    for y in 0..height as usize {
        // 负 linesize 表示位图自下而上存储；按行反着取。
        let row = if stride > 0 {
            indices.add(y * stride as usize)
        } else {
            indices.offset((height as isize - 1 - y as isize) * stride as isize)
        };
        for x in 0..width as usize {
            let index = *row.add(x) as usize;
            let colour = palette[index];
            let out = (y * width as usize + x) * 4;
            rgba[out] = ((colour >> 16) & 0xFF) as u8;
            rgba[out + 1] = ((colour >> 8) & 0xFF) as u8;
            rgba[out + 2] = (colour & 0xFF) as u8;
            rgba[out + 3] = ((colour >> 24) & 0xFF) as u8;
        }
    }
    Some(rgba)
}
