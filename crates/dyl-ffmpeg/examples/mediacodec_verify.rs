//! Android MediaCodec 解码质量验证（临时工具）。
//!
//! mediacodec_probe 已证明它能输出 CPU 帧；本工具回答"画面是否正确"：
//! 同一文件分别用 h264_mediacodec(NV12) 与 h264(YUV420P) 解码，逐帧提取
//! 亮度 Y 平面（两种格式的第一平面布局一致），按 PTS 对齐算 PSNR 与平均误差。
//! 同时打印首帧 Y 的采样值，肉眼可核对有没有花屏/色度错位。
//!
//! 判定：PSNR ≥ 30 dB 且平均误差 ≤ 5 视为"同一画面"（硬软解 IDCT/去块不同，
//! 不会位精确）；若 PSNR < 20 或首帧数据全 0/乱序，说明 sw_buffer 的
//! stride/crop 处理有问题，不能接入。

use std::env;
use std::ffi::CStr;
use std::os::raw::c_char;

use ffmpeg_next::ffi;

#[allow(dead_code)]
fn cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return "(null)".into();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}
fn strerror(rc: i32) -> String {
    let mut buf = [0u8; 256];
    unsafe { ffi::av_strerror(rc, buf.as_mut_ptr() as *mut c_char, buf.len()) };
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// 一帧的亮度平面 + 时间戳（微秒）
struct YFrame {
    pts_us: i64,
    y: Vec<u8>,
    linesize: usize,
    width: usize,
    height: usize,
}

/// 用指定解码器解出所有帧的 Y 平面
fn decode_y(codec_name: &str, path: &str) -> Result<Vec<YFrame>, String> {
    let mut fmt: *mut ffi::AVFormatContext = std::ptr::null_mut();
    let cp = std::ffi::CString::new(path).map_err(|_| "bad path")?;
    let rc = unsafe {
        ffi::avformat_open_input(
            &mut fmt,
            cp.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc < 0 {
        return Err(format!("open_input: {}", strerror(rc)));
    }
    unsafe { ffi::avformat_find_stream_info(fmt, std::ptr::null_mut()) };

    let mut vi = -1i32;
    for i in 0..unsafe { (*fmt).nb_streams } {
        let s = unsafe { **(*fmt).streams.add(i as usize) };
        if unsafe { (*s.codecpar).codec_type } == ffi::AVMediaType::AVMEDIA_TYPE_VIDEO {
            vi = i as i32;
            break;
        }
    }
    if vi < 0 {
        unsafe { ffi::avformat_close_input(&mut fmt) };
        return Err("no video stream".into());
    }
    let s = unsafe { **(*fmt).streams.add(vi as usize) };
    let cn = std::ffi::CString::new(codec_name).unwrap();
    let dec = unsafe { ffi::avcodec_find_decoder_by_name(cn.as_ptr()) };
    if dec.is_null() {
        unsafe { ffi::avformat_close_input(&mut fmt) };
        return Err(format!("no decoder {codec_name}"));
    }
    let ctx = unsafe { ffi::avcodec_alloc_context3(dec) };
    unsafe { ffi::avcodec_parameters_to_context(ctx, s.codecpar) };
    let rc = unsafe { ffi::avcodec_open2(ctx, dec, std::ptr::null_mut()) };
    if rc < 0 {
        unsafe {
            ffi::avcodec_free_context(&mut (ctx as *mut _));
            ffi::avformat_close_input(&mut fmt)
        };
        return Err(format!("open2: {}", strerror(rc)));
    }

    let frame = unsafe { ffi::av_frame_alloc() };
    let pkt = unsafe { ffi::av_packet_alloc() };
    let mut out = Vec::new();
    let mut drain = || loop {
        let r = unsafe { ffi::avcodec_receive_frame(ctx, frame) };
        if r == -11 || r == -541478725 {
            break;
        }
        if r < 0 {
            break;
        }
        let w = unsafe { (*frame).width as usize };
        let h = unsafe { (*frame).height as usize };
        let ls = unsafe { (*frame).linesize[0] as usize };
        let ptr = unsafe { (*frame).data[0] };
        let mut y = vec![0u8; w * h];
        for row in 0..h {
            unsafe {
                std::ptr::copy_nonoverlapping(ptr.add(row * ls), y.as_mut_ptr().add(row * w), w)
            }
        }
        out.push(YFrame {
            pts_us: unsafe { (*frame).best_effort_timestamp },
            y,
            linesize: ls,
            width: w,
            height: h,
        });
        unsafe { ffi::av_frame_unref(frame) };
    };

    loop {
        let rc = unsafe { ffi::av_read_frame(fmt, pkt) };
        if rc < 0 {
            break;
        }
        if unsafe { (*pkt).stream_index } == vi {
            unsafe { ffi::avcodec_send_packet(ctx, pkt) };
            drain();
        }
        unsafe { ffi::av_packet_unref(pkt) };
    }
    unsafe { ffi::avcodec_send_packet(ctx, std::ptr::null()) };
    drain();

    unsafe {
        ffi::av_frame_free(&mut (frame as *mut _));
        ffi::av_packet_free(&mut (pkt as *mut _));
        ffi::avcodec_free_context(&mut (ctx as *mut _));
        ffi::avformat_close_input(&mut fmt);
    }
    Ok(out)
}

fn psnr(a: &[u8], b: &[u8]) -> (f64, f64) {
    let n = a.len().min(b.len());
    if n == 0 {
        return (0.0, 0.0);
    }
    let mut se = 0f64;
    let mut ae = 0f64;
    for i in 0..n {
        let d = a[i] as f64 - b[i] as f64;
        se += d * d;
        ae += d.abs();
    }
    let mse = se / n as f64;
    let p = if mse <= 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    };
    (p, ae / n as f64)
}

fn main() {
    let path = env::args()
        .nth(1)
        .unwrap_or_else(|| "/sdcard/Movies/dyl_test.mp4".into());
    println!("=== 解码质量对比: {path} ===");
    let hw = match decode_y("h264_mediacodec", &path) {
        Ok(v) => v,
        Err(e) => {
            println!("h264_mediacodec 失败: {e}");
            return;
        }
    };
    let sw = match decode_y("h264", &path) {
        Ok(v) => v,
        Err(e) => {
            println!("h264 软解失败: {e}");
            return;
        }
    };
    println!("硬解帧数={} 软解帧数={}", hw.len(), sw.len());

    // 按序配对（PTS 可能有 0 值，用帧序号对齐更稳）
    let n = hw.len().min(sw.len());
    let mut psnrs = Vec::new();
    let mut maes = Vec::new();
    for i in 0..n {
        if hw[i].width != sw[i].width || hw[i].height != sw[i].height {
            println!(
                "第 {i} 帧尺寸不一致: {}x{} vs {}x{}",
                hw[i].width, hw[i].height, sw[i].width, sw[i].height
            );
            continue;
        }
        let (p, mae) = psnr(&hw[i].y, &sw[i].y);
        psnrs.push(p);
        maes.push(mae);
    }
    if psnrs.is_empty() {
        println!("没有可比帧");
        return;
    }
    let identical = psnrs.iter().filter(|p| p.is_infinite()).count();
    // PSNR=∞（位精确）按 60dB 计入平均，避免把最好的帧过滤掉反而算出 0
    let capped: Vec<f64> = psnrs
        .iter()
        .copied()
        .map(|p| if p.is_finite() { p.min(60.0) } else { 60.0 })
        .collect();
    let avg_p = capped.iter().sum::<f64>() / capped.len().max(1) as f64;
    let min_p = capped.iter().cloned().fold(f64::INFINITY, f64::min);
    let avg_mae = maes.iter().sum::<f64>() / maes.len() as f64;
    println!(
        "Y 平面: 平均 PSNR≈{avg_p:.2}dB(∞按60计) 最低={min_p:.2}dB 平均绝对误差={avg_mae:.3} 位精确帧={identical}/{n}"
    );
    println!(
        "帧 {}: 硬解 pts={} {}x{} linesize={} Y前16={:?}",
        0,
        hw[0].pts_us,
        hw[0].width,
        hw[0].height,
        hw[0].linesize,
        &hw[0].y[..16.min(hw[0].y.len())]
    );
    println!(
        "帧 {}: 软解 pts={} {}x{} linesize={} Y前16={:?}",
        0,
        sw[0].pts_us,
        sw[0].width,
        sw[0].height,
        sw[0].linesize,
        &sw[0].y[..16.min(sw[0].y.len())]
    );
    println!(
        "\n判定: {}",
        if avg_p >= 30.0 && avg_mae <= 5.0 {
            "通过 —— 硬解画面与软解一致，可接入内核 CPU 通路"
        } else {
            "未通过 —— 画面差异过大，需排查 stride/crop/UV 顺序"
        }
    );
}
