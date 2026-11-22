//! Android MediaCodec 可行性探针（临时工具，验证用）。
//!
//! 回答一个决定架构的问题：FFmpeg 7.1 的 `h264_mediacodec` / `hevc_mediacodec`
//! 独立解码器在**不传 surface / 不建 hw_device_ctx**时，能否把解码帧以 CPU 像素
//! 格式（YUV420P / NV12）交出来。若能，内核现有的 `VideoFrame.planes` CPU 通路
//! 零改动即可用上 Android 硬解，无需 Flutter Texture 共享。
//!
//! 背景：`hwcontext_mediacodec` 没有 `transfer_data`/`map`，所以传统的
//! `Policy::Auto` + `av_hwframe_transfer_data` 回传路线走不通。但 mediacodec
//! 解码器本身有第二条路径（`mediacodecdec_common.c` 的 `mediacodec_wrap_sw_buffer`）：
//! 无 surface 时 `getOutputBuffer` → `memcpy` 到 `ff_get_buffer` 的 CPU 帧。
//! 本探针实测那条路径在真机上是否真的产出可用 CPU 帧。
//!
//! 交叉编译并上机：
//!   FFMPEG_DIR_aarch64_linux_android=... cargo build --target aarch64-linux-android \
//!       --release -p dyl-ffmpeg --example mediacodec_probe
//!   adb push target/aarch64-linux-android/release/examples/mediacodec_probe /data/local/tmp/
//!   adb shell /data/local/tmp/mediacodec_probe /sdcard/Movies/dyl_test.mp4

use std::env;
use std::ffi::CStr;
use std::os::raw::c_char;

use ffmpeg_next::ffi;

fn cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return "(null)".into();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn pix_name(fmt: ffi::AVPixelFormat) -> String {
    cstr(unsafe { ffi::av_get_pix_fmt_name(fmt) })
}

/// ffmpeg-sys-next 的 AVPixelFormat 是 repr(i32) 枚举；从 AVFrame.format (c_int) 转
unsafe fn as_pix_fmt(raw: i32) -> ffi::AVPixelFormat {
    std::mem::transmute::<i32, ffi::AVPixelFormat>(raw)
}

fn is_hw_format(raw: i32) -> bool {
    let desc = unsafe { ffi::av_pix_fmt_desc_get(as_pix_fmt(raw)) };
    if desc.is_null() {
        return false;
    }
    ((unsafe { (*desc).flags }) as u64 & ffi::AV_PIX_FMT_FLAG_HWACCEL as u64) != 0
}

fn strerror(rc: i32) -> String {
    let mut buf = [0u8; 256];
    unsafe { ffi::av_strerror(rc, buf.as_mut_ptr() as *mut c_char, buf.len()) };
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// 判断解码器是否编进了这套 FFmpeg（按名字查）
fn has_decoder(name: &str) -> bool {
    let cname = std::ffi::CString::new(name).unwrap();
    !unsafe { ffi::avcodec_find_decoder_by_name(cname.as_ptr()) }.is_null()
}

/// 用指定名字的解码器解码文件里第一路视频，统计输出帧的像素格式与数据量。
/// 返回 (成功解码帧数, 首帧格式, 首帧 linesize, 是否所有帧都是 CPU 格式)
fn decode_with(codec_name: &str, path: &str) -> Result<(usize, String, usize, bool), String> {
    let mut fmt_ctx: *mut ffi::AVFormatContext = std::ptr::null_mut();
    let cpath = std::ffi::CString::new(path).map_err(|_| "路径含 NUL".to_string())?;
    let rc = unsafe {
        ffi::avformat_open_input(
            &mut fmt_ctx,
            cpath.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc < 0 {
        return Err(format!("avformat_open_input: {}", strerror(rc)));
    }
    if unsafe { ffi::avformat_find_stream_info(fmt_ctx, std::ptr::null_mut()) } < 0 {
        unsafe { ffi::avformat_close_input(&mut fmt_ctx) };
        return Err("avformat_find_stream_info 失败".into());
    }

    // 找第一路视频流
    let mut video_idx = -1i32;
    for i in 0..unsafe { (*fmt_ctx).nb_streams } {
        let stream = unsafe { **(*fmt_ctx).streams.add(i as usize) };
        if unsafe { (*stream.codecpar).codec_type } == ffi::AVMediaType::AVMEDIA_TYPE_VIDEO {
            video_idx = i as i32;
            break;
        }
    }
    if video_idx < 0 {
        unsafe { ffi::avformat_close_input(&mut fmt_ctx) };
        return Err("文件里没有视频轨".into());
    }

    let stream = unsafe { **(*fmt_ctx).streams.add(video_idx as usize) };
    let par = stream.codecpar;
    let codec_id = unsafe { (*par).codec_id };
    let cname = std::ffi::CString::new(codec_name).unwrap();
    let decoder = unsafe { ffi::avcodec_find_decoder_by_name(cname.as_ptr()) };
    if decoder.is_null() {
        unsafe { ffi::avformat_close_input(&mut fmt_ctx) };
        return Err(format!("本构建没有解码器 `{codec_name}`"));
    }

    let ctx = unsafe { ffi::avcodec_alloc_context3(decoder) };
    if ctx.is_null() {
        unsafe { ffi::avformat_close_input(&mut fmt_ctx) };
        return Err("avcodec_alloc_context3 失败".into());
    }
    let rc = unsafe { ffi::avcodec_parameters_to_context(ctx, par) };
    if rc < 0 {
        unsafe {
            ffi::avcodec_free_context(&mut (ctx as *mut _));
            ffi::avformat_close_input(&mut fmt_ctx)
        };
        return Err(format!("avcodec_parameters_to_context: {}", strerror(rc)));
    }
    // 关键：不设 hw_device_ctx、不设 hwaccel_context（surface）。
    // mediacodec 解码器因此走 sw_buffer 路径，期望输出 CPU 像素。
    let rc = unsafe { ffi::avcodec_open2(ctx, decoder, std::ptr::null_mut()) };
    if rc < 0 {
        unsafe {
            ffi::avcodec_free_context(&mut (ctx as *mut _));
            ffi::avformat_close_input(&mut fmt_ctx)
        };
        return Err(format!("avcodec_open2({codec_name}): {}", strerror(rc)));
    }
    let opened_name = cstr(unsafe { (*decoder).name });
    println!("  打开解码器: {opened_name} (codec_id={:?})", codec_id);

    let frame = unsafe { ffi::av_frame_alloc() };
    let packet = unsafe { ffi::av_packet_alloc() };
    let mut count = 0usize;
    let mut first_fmt = String::new();
    let mut first_linesize = 0usize;
    let mut all_cpu = true;

    loop {
        let rc = unsafe { ffi::av_read_frame(fmt_ctx, packet) };
        if rc < 0 {
            break;
        }
        let is_video = unsafe { (*packet).stream_index } == video_idx;
        if is_video {
            let _ = unsafe { ffi::avcodec_send_packet(ctx, packet) };
            loop {
                let r = unsafe { ffi::avcodec_receive_frame(ctx, frame) };
                // AVERROR(EAGAIN) = -11, AVERROR_EOF = -541478725
                if r == -11 || r == -541478725 {
                    break;
                }
                if r < 0 {
                    println!("  receive_frame 错误: {}", strerror(r));
                    break;
                }
                let fmt = unsafe { (*frame).format };
                let name = pix_name(unsafe { as_pix_fmt(fmt) });
                if is_hw_format(fmt) {
                    all_cpu = false;
                }
                if count == 0 {
                    first_fmt = name.clone();
                    first_linesize = unsafe { (*frame).linesize[0] as usize };
                }
                count += 1;
                unsafe { ffi::av_frame_unref(frame) };
            }
        }
        unsafe { ffi::av_packet_unref(packet) };
    }
    // flush
    let _ = unsafe { ffi::avcodec_send_packet(ctx, std::ptr::null()) };
    loop {
        let r = unsafe { ffi::avcodec_receive_frame(ctx, frame) };
        if r < 0 {
            break;
        }
        let fmt = unsafe { (*frame).format };
        if is_hw_format(fmt) {
            all_cpu = false;
        }
        count += 1;
        unsafe { ffi::av_frame_unref(frame) };
    }

    unsafe {
        ffi::av_frame_free(&mut (frame as *mut _));
        ffi::av_packet_free(&mut (packet as *mut _));
        ffi::avcodec_free_context(&mut (ctx as *mut _));
        ffi::avformat_close_input(&mut fmt_ctx);
    }
    Ok((count, first_fmt, first_linesize, all_cpu))
}

fn main() {
    println!("=== FFmpeg 版本/配置 ===");
    println!(
        "avcodec={} avformat={}",
        cstr(unsafe { ffi::av_version_info() }),
        cstr(unsafe { ffi::avcodec_configuration() })
            .split_whitespace()
            .filter(|s| s.contains("mediacodec") || s.contains("jni") || s.contains("hwaccel"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    println!("（若上面没有 --enable-mediacodec，说明这套库没编进 MediaCodec）");

    println!("\n=== 解码器可用性 ===");
    for name in [
        "h264_mediacodec",
        "hevc_mediacodec",
        "h264",
        "hevc",
        "libdav1d",
    ] {
        println!(
            "  {name}: {}",
            if has_decoder(name) {
                "存在"
            } else {
                "不存在"
            }
        );
    }

    println!("\n=== 设备类型 ===");
    let mut prev = ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE;
    loop {
        let t = unsafe { ffi::av_hwdevice_iterate_types(prev) };
        if t == ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE {
            break;
        }
        println!("  {}", cstr(unsafe { ffi::av_hwdevice_get_type_name(t) }));
        prev = t;
    }

    let path = env::args()
        .nth(1)
        .unwrap_or_else(|| "/sdcard/Movies/dyl_test.mp4".into());
    println!("\n=== 实际解码测试: {path} ===");
    for name in ["h264_mediacodec", "h264"] {
        if !has_decoder(name) {
            println!("\n[{name}] 跳过（解码器不存在）");
            continue;
        }
        println!("\n[{name}]");
        match decode_with(name, &path) {
            Ok((n, fmt, ls, cpu)) => {
                println!("  解码 {n} 帧，首帧格式={fmt} linesize[0]={ls}，全是CPU像素={cpu}")
            }
            Err(e) => println!("  失败: {e}"),
        }
    }
    println!("\n=== 判定 ===");
    println!("若 h264_mediacodec 解出 >0 帧且全是 CPU 像素 → 内核 CPU 通路可直接接入 Android 硬解");
    println!("若解码 0 帧 / 报错 / 输出 GPU 格式 → 需走解到 Surface 的架构改造");
}
