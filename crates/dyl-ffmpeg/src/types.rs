use dyl_core::{ChannelLayout, PassthroughCodec};
use serde::{Deserialize, Serialize};

use crate::orientation::Orientation;

/// 像素格式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    Yuv420p,
    Nv12,
    P010,
    Rgb24,
    Bgra,
    Unknown,
}

impl From<ffmpeg_next::format::Pixel> for PixelFormat {
    fn from(p: ffmpeg_next::format::Pixel) -> Self {
        match p {
            ffmpeg_next::format::Pixel::YUV420P => PixelFormat::Yuv420p,
            ffmpeg_next::format::Pixel::NV12 => PixelFormat::Nv12,
            ffmpeg_next::format::Pixel::P010LE => PixelFormat::P010,
            ffmpeg_next::format::Pixel::RGB24 => PixelFormat::Rgb24,
            ffmpeg_next::format::Pixel::BGRA => PixelFormat::Bgra,
            _ => PixelFormat::Unknown,
        }
    }
}

impl From<PixelFormat> for ffmpeg_next::format::Pixel {
    fn from(p: PixelFormat) -> Self {
        match p {
            PixelFormat::Yuv420p => ffmpeg_next::format::Pixel::YUV420P,
            PixelFormat::Nv12 => ffmpeg_next::format::Pixel::NV12,
            PixelFormat::P010 => ffmpeg_next::format::Pixel::P010LE,
            PixelFormat::Rgb24 => ffmpeg_next::format::Pixel::RGB24,
            PixelFormat::Bgra => ffmpeg_next::format::Pixel::BGRA,
            PixelFormat::Unknown => ffmpeg_next::format::Pixel::None,
        }
    }
}

/// FFmpeg 像素格式是否是硬件（GPU 驻留）格式
///
/// 硬件格式的 `AVFrame.data[i]` 装的是平台句柄（`ID3D11Texture2D*`、
/// `AV_DRM_OBJECT*`…）而不是像素字节，按 CPU 平面拷出去只会得到垃圾或崩溃，
/// 而且一路都不会报错。所以判定不能靠手抄格式清单（`PixelFormat::from` 把它们
/// 折叠成 `Unknown`，正是这个坑），要读 `AVPixFmtDescriptor.flags` 的
/// `AV_PIX_FMT_FLAG_HWACCEL`——FFmpeg 新增的硬件格式因此自动被覆盖。
pub fn is_hw_pixel(pixel: ffmpeg_next::format::Pixel) -> bool {
    // `AVPixFmtDescriptor.flags` 的整型宽度随 FFmpeg 版本变化（unsigned int → uint64_t），
    // 统一加宽到 i64 再位与；HWACCEL 是第 3 位，不会溢出
    const AV_PIX_FMT_FLAG_HWACCEL: i64 = ffmpeg_next::ffi::AV_PIX_FMT_FLAG_HWACCEL as i64;
    match pixel.descriptor() {
        Some(descriptor) => unsafe {
            (*descriptor.as_ptr()).flags as i64 & AV_PIX_FMT_FLAG_HWACCEL != 0
        },
        None => false,
    }
}

/// 视频编解码器 ID
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodecId {
    H264,
    H265,
    Vp9,
    Av1,
    Mpeg2,
    Vc1,
    Wmv3,
    Vp8,
    Mpeg4,
    H263,
    Mjpeg,
    Dv,
    ProRes,
    Theora,
    Unknown,
}

impl From<ffmpeg_next::codec::Id> for VideoCodecId {
    fn from(id: ffmpeg_next::codec::Id) -> Self {
        match id {
            ffmpeg_next::codec::Id::H264 => VideoCodecId::H264,
            // ffmpeg_next::codec::Id::H265 只是 AV_CODEC_ID_HEVC 的反向别名，
            // `From<AVCodecID>` 永远不会产出它；匹配它会漏掉所有真实 HEVC 流
            ffmpeg_next::codec::Id::HEVC => VideoCodecId::H265,
            ffmpeg_next::codec::Id::VP9 => VideoCodecId::Vp9,
            ffmpeg_next::codec::Id::AV1 => VideoCodecId::Av1,
            ffmpeg_next::codec::Id::MPEG2VIDEO => VideoCodecId::Mpeg2,
            ffmpeg_next::codec::Id::VC1 => VideoCodecId::Vc1,
            ffmpeg_next::codec::Id::WMV3 => VideoCodecId::Wmv3,
            ffmpeg_next::codec::Id::VP8 => VideoCodecId::Vp8,
            ffmpeg_next::codec::Id::MPEG4 => VideoCodecId::Mpeg4,
            ffmpeg_next::codec::Id::H263 => VideoCodecId::H263,
            ffmpeg_next::codec::Id::MJPEG => VideoCodecId::Mjpeg,
            ffmpeg_next::codec::Id::DVVIDEO => VideoCodecId::Dv,
            ffmpeg_next::codec::Id::PRORES => VideoCodecId::ProRes,
            ffmpeg_next::codec::Id::THEORA => VideoCodecId::Theora,
            _ => VideoCodecId::Unknown,
        }
    }
}

impl From<VideoCodecId> for ffmpeg_next::codec::Id {
    fn from(id: VideoCodecId) -> Self {
        match id {
            VideoCodecId::H264 => ffmpeg_next::codec::Id::H264,
            VideoCodecId::H265 => ffmpeg_next::codec::Id::HEVC,
            VideoCodecId::Vp9 => ffmpeg_next::codec::Id::VP9,
            VideoCodecId::Av1 => ffmpeg_next::codec::Id::AV1,
            VideoCodecId::Mpeg2 => ffmpeg_next::codec::Id::MPEG2VIDEO,
            VideoCodecId::Vc1 => ffmpeg_next::codec::Id::VC1,
            VideoCodecId::Wmv3 => ffmpeg_next::codec::Id::WMV3,
            VideoCodecId::Vp8 => ffmpeg_next::codec::Id::VP8,
            VideoCodecId::Mpeg4 => ffmpeg_next::codec::Id::MPEG4,
            VideoCodecId::H263 => ffmpeg_next::codec::Id::H263,
            VideoCodecId::Mjpeg => ffmpeg_next::codec::Id::MJPEG,
            VideoCodecId::Dv => ffmpeg_next::codec::Id::DVVIDEO,
            VideoCodecId::ProRes => ffmpeg_next::codec::Id::PRORES,
            VideoCodecId::Theora => ffmpeg_next::codec::Id::THEORA,
            VideoCodecId::Unknown => ffmpeg_next::codec::Id::None,
        }
    }
}

impl VideoCodecId {
    /// 契约里的 codec 字符串
    pub fn label(self) -> &'static str {
        match self {
            VideoCodecId::H264 => "h264",
            VideoCodecId::H265 => "h265",
            VideoCodecId::Vp9 => "vp9",
            VideoCodecId::Av1 => "av1",
            VideoCodecId::Mpeg2 => "mpeg2video",
            VideoCodecId::Vc1 => "vc1",
            VideoCodecId::Wmv3 => "wmv3",
            VideoCodecId::Vp8 => "vp8",
            VideoCodecId::Mpeg4 => "mpeg4",
            VideoCodecId::H263 => "h263",
            VideoCodecId::Mjpeg => "mjpeg",
            VideoCodecId::Dv => "dv",
            VideoCodecId::ProRes => "prores",
            VideoCodecId::Theora => "theora",
            VideoCodecId::Unknown => "unknown",
        }
    }
}

/// 音频编解码器 ID
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodecId {
    Aac,
    Mp3,
    Opus,
    Flac,
    Mp2,
    Ac3,
    Eac3,
    Dts,
    TrueHd,
    Vorbis,
    WmaV2,
    Alac,
    Ape,
    PcmS16Le,
    PcmS24Le,
    PcmF32Le,
    Unknown,
}

impl AudioCodecId {
    /// 本内核能封成 IEC 61937 的编码；TrueHD/AAC/FLAC 等仍走 PCM。
    pub fn passthrough_codec(self) -> Option<PassthroughCodec> {
        match self {
            Self::Ac3 => Some(PassthroughCodec::Ac3),
            Self::Eac3 => Some(PassthroughCodec::Eac3),
            Self::Dts => Some(PassthroughCodec::Dts),
            _ => None,
        }
    }
}

impl From<PassthroughCodec> for AudioCodecId {
    fn from(value: PassthroughCodec) -> Self {
        match value {
            PassthroughCodec::Ac3 => Self::Ac3,
            PassthroughCodec::Eac3 => Self::Eac3,
            PassthroughCodec::Dts => Self::Dts,
        }
    }
}

impl From<ffmpeg_next::codec::Id> for AudioCodecId {
    fn from(id: ffmpeg_next::codec::Id) -> Self {
        match id {
            ffmpeg_next::codec::Id::AAC => AudioCodecId::Aac,
            ffmpeg_next::codec::Id::MP3 => AudioCodecId::Mp3,
            ffmpeg_next::codec::Id::OPUS => AudioCodecId::Opus,
            ffmpeg_next::codec::Id::FLAC => AudioCodecId::Flac,
            ffmpeg_next::codec::Id::MP2 => AudioCodecId::Mp2,
            ffmpeg_next::codec::Id::AC3 => AudioCodecId::Ac3,
            ffmpeg_next::codec::Id::EAC3 => AudioCodecId::Eac3,
            ffmpeg_next::codec::Id::DTS => AudioCodecId::Dts,
            ffmpeg_next::codec::Id::TRUEHD => AudioCodecId::TrueHd,
            ffmpeg_next::codec::Id::VORBIS => AudioCodecId::Vorbis,
            ffmpeg_next::codec::Id::WMAV2 => AudioCodecId::WmaV2,
            ffmpeg_next::codec::Id::ALAC => AudioCodecId::Alac,
            ffmpeg_next::codec::Id::APE => AudioCodecId::Ape,
            ffmpeg_next::codec::Id::PCM_S16LE => AudioCodecId::PcmS16Le,
            ffmpeg_next::codec::Id::PCM_S24LE => AudioCodecId::PcmS24Le,
            ffmpeg_next::codec::Id::PCM_F32LE => AudioCodecId::PcmF32Le,
            _ => AudioCodecId::Unknown,
        }
    }
}

impl From<AudioCodecId> for ffmpeg_next::codec::Id {
    fn from(id: AudioCodecId) -> Self {
        match id {
            AudioCodecId::Aac => ffmpeg_next::codec::Id::AAC,
            AudioCodecId::Mp3 => ffmpeg_next::codec::Id::MP3,
            AudioCodecId::Opus => ffmpeg_next::codec::Id::OPUS,
            AudioCodecId::Flac => ffmpeg_next::codec::Id::FLAC,
            AudioCodecId::Mp2 => ffmpeg_next::codec::Id::MP2,
            AudioCodecId::Ac3 => ffmpeg_next::codec::Id::AC3,
            AudioCodecId::Eac3 => ffmpeg_next::codec::Id::EAC3,
            AudioCodecId::Dts => ffmpeg_next::codec::Id::DTS,
            AudioCodecId::TrueHd => ffmpeg_next::codec::Id::TRUEHD,
            AudioCodecId::Vorbis => ffmpeg_next::codec::Id::VORBIS,
            AudioCodecId::WmaV2 => ffmpeg_next::codec::Id::WMAV2,
            AudioCodecId::Alac => ffmpeg_next::codec::Id::ALAC,
            AudioCodecId::Ape => ffmpeg_next::codec::Id::APE,
            AudioCodecId::PcmS16Le => ffmpeg_next::codec::Id::PCM_S16LE,
            AudioCodecId::PcmS24Le => ffmpeg_next::codec::Id::PCM_S24LE,
            AudioCodecId::PcmF32Le => ffmpeg_next::codec::Id::PCM_F32LE,
            AudioCodecId::Unknown => ffmpeg_next::codec::Id::None,
        }
    }
}

impl AudioCodecId {
    /// 契约里的 codec 字符串
    pub fn label(self) -> &'static str {
        match self {
            AudioCodecId::Aac => "aac",
            AudioCodecId::Mp3 => "mp3",
            AudioCodecId::Opus => "opus",
            AudioCodecId::Flac => "flac",
            AudioCodecId::Mp2 => "mp2",
            AudioCodecId::Ac3 => "ac3",
            AudioCodecId::Eac3 => "eac3",
            AudioCodecId::Dts => "dts",
            AudioCodecId::TrueHd => "truehd",
            AudioCodecId::Vorbis => "vorbis",
            AudioCodecId::WmaV2 => "wmav2",
            AudioCodecId::Alac => "alac",
            AudioCodecId::Ape => "ape",
            AudioCodecId::PcmS16Le => "pcm_s16le",
            AudioCodecId::PcmS24Le => "pcm_s24le",
            AudioCodecId::PcmF32Le => "pcm_f32le",
            AudioCodecId::Unknown => "unknown",
        }
    }
}

/// 采样格式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SampleFormat {
    U8,
    I16,
    I32,
    F32,
    F64,
    U8Planar,
    I16Planar,
    I32Planar,
    F32Planar,
    F64Planar,
    Unknown,
}

impl From<ffmpeg_next::format::Sample> for SampleFormat {
    fn from(s: ffmpeg_next::format::Sample) -> Self {
        use ffmpeg_next::format::sample::Type;
        match s {
            ffmpeg_next::format::Sample::U8(Type::Packed) => SampleFormat::U8,
            ffmpeg_next::format::Sample::I16(Type::Packed) => SampleFormat::I16,
            ffmpeg_next::format::Sample::I32(Type::Packed) => SampleFormat::I32,
            ffmpeg_next::format::Sample::F32(Type::Packed) => SampleFormat::F32,
            ffmpeg_next::format::Sample::F64(Type::Packed) => SampleFormat::F64,
            ffmpeg_next::format::Sample::U8(Type::Planar) => SampleFormat::U8Planar,
            ffmpeg_next::format::Sample::I16(Type::Planar) => SampleFormat::I16Planar,
            ffmpeg_next::format::Sample::I32(Type::Planar) => SampleFormat::I32Planar,
            ffmpeg_next::format::Sample::F32(Type::Planar) => SampleFormat::F32Planar,
            ffmpeg_next::format::Sample::F64(Type::Planar) => SampleFormat::F64Planar,
            _ => SampleFormat::Unknown,
        }
    }
}

/// 视频帧平面数据
#[derive(Debug, Clone)]
pub struct PlaneData {
    pub data: Vec<u8>,
    pub stride: usize,
}

/// Y′CbCr → R′G′B′ 矩阵系数（帧上未标注时为 `Unspecified`，见 `VideoFrame::yuv_matrix`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpace {
    #[default]
    Unspecified,
    Bt601,
    Bt709,
    Bt2020,
}

/// 色域 primaries — 只保留矩阵回退判定需要的区分
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorPrimaries {
    #[default]
    Unspecified,
    Bt601,
    Bt709,
    Bt2020,
    /// 其余（Film / SMPTE 240M / P3 等）：不足以决定矩阵，交给分辨率启发式
    Other,
}

/// 采样量程
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorRange {
    #[default]
    Unspecified,
    /// 16..235 / 128±112（MPEG / TV）
    Limited,
    /// 0..255（JPEG / PC）
    Full,
}

/// 传输函数（EOTF/OETF）— 渲染端据此决定 SDR 直通还是 HDR 色调映射
///
/// 只区分渲染通路真正分叉的两种：SDR gamma 曲线原样上屏，PQ 需要先在
/// 线性光里映射到 SDR 才能显示。HLG（`ARIB_STD_B67`）暂未实现映射，
/// 与其它传输函数一样按 SDR 直通（画面偏灰，但不会比不识别更差）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorTransfer {
    /// SDR gamma 曲线（BT.709/601/2020、sRGB、未标注）
    #[default]
    Sdr,
    /// SMPTE ST 2084 (PQ)，HDR10 的传输函数
    Pq,
}

impl ColorTransfer {
    /// 与 `yuv_to_rgb.wgsl` 里 `ColorParams.transfer` 的取值一一对应
    pub fn shader_index(self) -> u32 {
        match self {
            ColorTransfer::Sdr => 0,
            ColorTransfer::Pq => 1,
        }
    }
}

impl From<ffmpeg_next::color::TransferCharacteristic> for ColorTransfer {
    fn from(t: ffmpeg_next::color::TransferCharacteristic) -> Self {
        use ffmpeg_next::color::TransferCharacteristic as T;
        match t {
            T::SMPTE2084 => ColorTransfer::Pq,
            _ => ColorTransfer::Sdr,
        }
    }
}

/// 解析后的矩阵 — 渲染端唯一需要的形式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    Bt601,
    Bt709,
    Bt2020,
}

impl YuvMatrix {
    /// 与 `yuv_to_rgb.wgsl` 里 `ColorParams.matrix` 的取值一一对应
    pub fn shader_index(self) -> u32 {
        match self {
            YuvMatrix::Bt601 => 0,
            YuvMatrix::Bt709 => 1,
            YuvMatrix::Bt2020 => 2,
        }
    }
}

impl From<ffmpeg_next::color::Space> for ColorSpace {
    fn from(space: ffmpeg_next::color::Space) -> Self {
        use ffmpeg_next::color::Space as S;
        match space {
            S::BT709 => ColorSpace::Bt709,
            S::BT470BG | S::SMPTE170M | S::FCC => ColorSpace::Bt601,
            S::BT2020NCL | S::BT2020CL => ColorSpace::Bt2020,
            _ => ColorSpace::Unspecified,
        }
    }
}

impl From<ffmpeg_next::color::Primaries> for ColorPrimaries {
    fn from(p: ffmpeg_next::color::Primaries) -> Self {
        use ffmpeg_next::color::Primaries as P;
        match p {
            P::BT709 => ColorPrimaries::Bt709,
            P::BT470BG | P::SMPTE170M => ColorPrimaries::Bt601,
            P::BT2020 => ColorPrimaries::Bt2020,
            P::Unspecified => ColorPrimaries::Unspecified,
            _ => ColorPrimaries::Other,
        }
    }
}

impl ColorPrimaries {
    /// 与 `yuv_to_rgb.wgsl` 里 `ColorParams.primaries` 的取值对应：
    /// `2` = BT.2020（PQ 路径下做 2020→709 色域转换），其余为 `0`（不转换）
    pub fn shader_index(self) -> u32 {
        match self {
            ColorPrimaries::Bt2020 => 2,
            _ => 0,
        }
    }
}

impl From<ffmpeg_next::color::Range> for ColorRange {
    fn from(r: ffmpeg_next::color::Range) -> Self {
        match r {
            ffmpeg_next::color::Range::MPEG => ColorRange::Limited,
            ffmpeg_next::color::Range::JPEG => ColorRange::Full,
            _ => ColorRange::Unspecified,
        }
    }
}

/// 显示宽高：编码宽高按像素宽高比（SAR）横向拉伸
///
/// SAR 是"单个像素的宽高比"，不一定是方形。容器里常见 `1080x1080` + SAR
/// `9:16` 的竖屏视频，编码分辨率是正方形，但每个像素窄而高；播放器必须
/// 横向缩到显示宽度，否则画面会被拉成正方形。
///
/// 只缩放宽度、高度保持编码高度：渲染目标按方形像素呈现，纵向拉伸只会
/// 改变字幕/弹幕的字号基准，且对应不上任何真实显示设备。SAR 无效
///（分子/分母 ≤ 0）时原样返回编码宽高。
pub fn display_size(width: u32, height: u32, sar_num: i32, sar_den: i32) -> (u32, u32) {
    if width == 0 || height == 0 || sar_num <= 0 || sar_den <= 0 {
        return (width, height);
    }
    let num = sar_num as u64;
    let den = sar_den as u64;
    let scaled = (width as u64 * num + den / 2) / den;
    (scaled.max(1).min(u32::MAX as u64) as u32, height)
}

/// GPU 纹理像素格式 — 对应 wgpu multi-planar 格式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuPixelFormat {
    /// 8-bit NV12：Plane0=R8Unorm(Y), Plane1=Rg8Unorm(UV)
    Nv12,
    /// 10-bit P010：Plane0=R16Unorm(Y), Plane1=Rg16Unorm(UV)
    P010,
}

/// GPU 纹理资源 — 跨 crate 传递的零拷贝纹理引用
#[cfg(target_os = "windows")]
#[derive(Debug, Clone)]
pub enum GpuTextureResource {
    /// D3D12VA 解码输出的 ID3D12Resource（同一 ID3D12Device 上）
    D3D12Resource {
        resource: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        fence: windows::Win32::Graphics::Direct3D12::ID3D12Fence,
        fence_value: u64,
        /// 持有 FFmpeg 帧池 `AVBufferRef`，防止帧池复用同一 surface 导致花屏
        frame_buf: crate::hwaccel::FrameBufGuard,
    },
}

#[cfg(not(target_os = "windows"))]
#[derive(Debug, Clone)]
pub enum GpuTextureResource {
    Unavailable,
}

/// GPU 纹理句柄 — 当 `VideoFrame.gpu_texture` 为 `Some` 时，
/// 渲染通路直接使用此句柄导入的 wgpu Texture，不读 `planes`
#[derive(Debug, Clone)]
pub struct GpuTextureHandle {
    pub width: u32,
    pub height: u32,
    pub format: GpuPixelFormat,
    pub resource: GpuTextureResource,
}

/// 解码后的视频帧
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// PTS（`time_base` 单位的 tick）；`None` 表示无时间戳（AV_NOPTS_VALUE）
    pub pts: Option<i64>,
    /// `pts` 的时间基 — 视频解码帧透传输入 Packet 的时间基
    pub time_base: ffmpeg_next::Rational,
    /// 编码宽度（平面数据的实际宽度）
    pub width: u32,
    /// 编码高度（平面数据的实际高度）
    pub height: u32,
    /// 显示宽度（编码宽度 × SAR）；渲染几何必须用它，而不是 `width`
    pub display_width: u32,
    /// 显示高度（按 SAR 缩放后再按方向交换宽高）
    pub display_height: u32,
    /// 容器声明的显示方向（旋转 + 镜像）；未声明时为恒等
    pub orientation: Orientation,
    /// 像素格式
    pub format: PixelFormat,
    /// Y′CbCr 矩阵系数（未标注为 `Unspecified`）
    pub color_space: ColorSpace,
    /// 色域 primaries（未标注为 `Unspecified`）
    pub color_primaries: ColorPrimaries,
    /// 采样量程（未标注为 `Unspecified`）
    pub color_range: ColorRange,
    /// 传输函数（未标注按 SDR）；PQ 帧在渲染端做 HDR→SDR 色调映射
    pub color_transfer: ColorTransfer,
    /// CPU 平面数据（Y, U, V 或 Y, UV）— v1 路径使用，v2 路径为空
    pub planes: Vec<PlaneData>,
    /// GPU 纹理句柄 — v2 零拷贝路径使用，v1 路径为 `None`
    pub gpu_texture: Option<GpuTextureHandle>,
}

/// 解码后的音频帧
#[derive(Debug, Clone)]
pub struct AudioFrame {
    /// PTS（`time_base` 单位的 tick）；`None` 表示无时间戳（AV_NOPTS_VALUE）
    pub pts: Option<i64>,
    /// `pts` 的时间基 — FFmpeg 音频解码器以 `1/sample_rate` 输出帧时间戳，
    /// 与 Packet 的时间基无关
    pub time_base: ffmpeg_next::Rational,
    /// 采样率
    pub sample_rate: u32,
    /// 声道数
    pub channels: u32,
    /// 容器/解码器声明的声道布局；`Unspecified` 表示只能按声道数推断
    pub channel_layout: ChannelLayout,
    /// 采样格式
    pub format: SampleFormat,
    /// 交错采样数据（f32）
    pub samples: Vec<f32>,
}

/// 准备送往 bitstream 直通输出的压缩音频帧。
///
/// 它携带容器给的时间戳与时长；IEC 61937 封帧在输出侧完成，
/// 这里不依赖任何平台格式。
#[derive(Debug, Clone)]
pub struct CompressedAudioFrame {
    pub pts: Option<i64>,
    pub time_base: ffmpeg_next::Rational,
    /// 本包对应的媒体时长（`time_base` 单位）
    pub duration: Option<i64>,
    pub sample_rate: u32,
    pub codec: AudioCodecId,
    pub data: Vec<u8>,
}

impl CompressedAudioFrame {
    pub fn pts_secs(&self) -> Option<f64> {
        self.pts.map(|pts| {
            pts as f64 * self.time_base.numerator() as f64 / self.time_base.denominator() as f64
        })
    }

    pub fn duration_secs(&self) -> Option<f64> {
        self.duration.map(|d| {
            d as f64 * self.time_base.numerator() as f64 / self.time_base.denominator() as f64
        })
    }
}

/// 音频输出线程的统一载荷：PCM 帧或压缩帧（直通）。
#[derive(Debug, Clone)]
pub enum AudioData {
    Pcm(AudioFrame),
    Compressed(CompressedAudioFrame),
}

/// 压缩数据包
#[derive(Debug, Clone)]
pub struct Packet {
    /// 原始数据
    pub data: Vec<u8>,
    /// 流索引
    pub stream_index: usize,
    /// PTS（`time_base` 单位的 tick）；`None` 表示无时间戳（AV_NOPTS_VALUE）
    pub pts: Option<i64>,
    /// DTS（`time_base` 单位的 tick）；`None` 表示无时间戳（AV_NOPTS_VALUE）
    pub dts: Option<i64>,
    /// `time_base` 单位的持续时长；`None` 表示容器没给出（AV_DURATION_UNKNOWN）
    pub duration: Option<i64>,
    /// `pts`/`dts` 的时间基（流的 time_base）
    pub time_base: ffmpeg_next::Rational,
    /// 是否为关键帧
    pub is_key: bool,
}

/// 字幕编解码器 ID
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubtitleCodecId {
    /// 文本字幕（SRT / SubRip）
    SubRip,
    /// MP4 容器内文本字幕
    MovText,
    /// ASS 字幕
    Ass,
    /// SSA（ASS v4.0 前身，对话行字段布局相同）
    Ssa,
    /// Blu-ray PGS（位图，当前只做识别与展示，不可选）
    Pgs,
    /// DVD VobSub（位图）
    DvdSub,
    /// DVB 图文电视字幕（位图）
    DvbSub,
    /// XSUB（DivX 位图字幕）
    Xsub,
    /// 其他 / 未知
    Unknown,
}

impl From<ffmpeg_next::codec::Id> for SubtitleCodecId {
    fn from(id: ffmpeg_next::codec::Id) -> Self {
        match id {
            ffmpeg_next::codec::Id::SUBRIP => SubtitleCodecId::SubRip,
            ffmpeg_next::codec::Id::MOV_TEXT => SubtitleCodecId::MovText,
            ffmpeg_next::codec::Id::ASS => SubtitleCodecId::Ass,
            ffmpeg_next::codec::Id::SSA => SubtitleCodecId::Ssa,
            ffmpeg_next::codec::Id::HDMV_PGS_SUBTITLE => SubtitleCodecId::Pgs,
            ffmpeg_next::codec::Id::DVD_SUBTITLE => SubtitleCodecId::DvdSub,
            ffmpeg_next::codec::Id::DVB_SUBTITLE => SubtitleCodecId::DvbSub,
            ffmpeg_next::codec::Id::XSUB => SubtitleCodecId::Xsub,
            _ => SubtitleCodecId::Unknown,
        }
    }
}

impl SubtitleCodecId {
    /// 契约里的 codec 字符串
    pub fn label(self) -> &'static str {
        match self {
            SubtitleCodecId::SubRip => "subrip",
            SubtitleCodecId::MovText => "mov_text",
            SubtitleCodecId::Ass => "ass",
            SubtitleCodecId::Ssa => "ssa",
            SubtitleCodecId::Pgs => "hdmv_pgs_subtitle",
            SubtitleCodecId::DvdSub => "dvd_subtitle",
            SubtitleCodecId::DvbSub => "dvb_subtitle",
            SubtitleCodecId::Xsub => "xsub",
            SubtitleCodecId::Unknown => "unknown",
        }
    }

    /// 内核只做文本字幕；PGS/DVB 之类位图轨选了解码线程也出不了字。
    ///
    /// 位图编码现在能报出名字（供客户端解释“为什么这条轨不可选”），但**不是**
    /// 文本，必须显式排除 —— 曾经这里写的是 `!= Unknown`，新增位图变体后会把
    /// 它们误放进解码路径。
    pub fn is_text(self) -> bool {
        matches!(
            self,
            SubtitleCodecId::SubRip
                | SubtitleCodecId::MovText
                | SubtitleCodecId::Ass
                | SubtitleCodecId::Ssa
        )
    }

    /// 位图字幕：能解码成 RGBA 位图，走 overlay 纹理路径，不经过文字排版。
    pub fn is_bitmap(self) -> bool {
        matches!(
            self,
            SubtitleCodecId::Pgs
                | SubtitleCodecId::DvdSub
                | SubtitleCodecId::DvbSub
                | SubtitleCodecId::Xsub
        )
    }

    /// 对话行带 ASS 字段布局（`Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`）
    pub fn is_ass_like(self) -> bool {
        matches!(self, SubtitleCodecId::Ass | SubtitleCodecId::Ssa)
    }
}

/// 轨道种类（容器里的流类型）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
}

/// 容器里的一条可播放轨道
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamTrack {
    /// 容器内的流索引
    pub index: usize,
    pub kind: TrackKind,
    /// 契约 codec 标签（"h265" / "aac" / "ass"…）
    pub codec: String,
    /// 语言标签（Matroska/MP4 的 `language`），缺失或 `und` 时为 `None`
    pub language: Option<String>,
    pub title: Option<String>,
    /// 容器里的 default 标记（AV_DISPOSITION_DEFAULT）
    pub default: bool,
    /// 本次播放实际选中的轨道
    pub selected: bool,
}

/// 容器内嵌的字体附件（MKV `Attachment`，常见于字幕组发布的 ASS 作品）。
///
/// `name` 只是原始文件名，用于日志与去重；真正决定匹配的是字体内嵌的 family 名，
/// 由 `dyl-subtitle` 的字体索引解析。字体字节不进入公共快照：它是实现素材，
/// 不是客户端需要展示的元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedFont {
    pub name: String,
    pub data: Vec<u8>,
}

/// 媒体文件信息
#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub duration: f64,
    pub video_stream_index: Option<usize>,
    pub audio_stream_index: Option<usize>,
    pub subtitle_stream_index: Option<usize>,
    pub video_codec_id: Option<VideoCodecId>,
    pub audio_codec_id: Option<AudioCodecId>,
    pub subtitle_codec_id: Option<SubtitleCodecId>,
    /// 所选字幕流的画布尺寸（PGS/VobSub 的坐标基准）。文本轨或容器未标注时为 0。
    pub subtitle_width: u32,
    pub subtitle_height: u32,
    pub width: u32,
    pub height: u32,
    /// 显示宽度（编码宽度 × SAR）；容器信息与快照都报这个尺寸
    pub display_width: u32,
    /// 显示高度（按 SAR 缩放后再按方向交换宽高）
    pub display_height: u32,
    /// 容器声明的显示方向；快照与渲染几何都用它
    pub orientation: Orientation,
    pub pixel_format: PixelFormat,
    pub fps: f64,
    pub sample_rate: u32,
    pub channels: u32,
    /// 所选音频流的声道布局（供输出初始化时建立混音矩阵）
    pub audio_channel_layout: ChannelLayout,
    pub sample_format: SampleFormat,
    /// 容器里全部视频/音频/字幕轨道（含未选中的），索引顺序与容器一致
    pub tracks: Vec<StreamTrack>,
    /// 所选字幕流的 CodecPrivate：ASS/SSA 轨在这里带完整脚本头（`[V4+ Styles]` 与
    /// PlayResX/Y）。外挂字幕与纯文本字幕没有它，为 `None`。
    ///
    /// 只喂给字幕引擎做样式表，不进快照 —— 契约里没有任何字段承载原始脚本。
    pub subtitle_script: Option<Vec<u8>>,
    /// 容器章节标记（MKV/MP4 chapters）。空表示无章节。
    pub chapters: Vec<ChapterInfo>,
}

/// 容器章节标记
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterInfo {
    pub index: u32,
    pub title: Option<String>,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// AV 时间基转换
pub fn av_time_to_seconds(ts: i64, time_base: ffmpeg_next::Rational) -> f64 {
    ts as f64 * time_base.numerator() as f64 / time_base.denominator() as f64
}

/// 构造时间基（num/den），避免下游 crate 直接依赖 ffmpeg-next 类型
pub fn time_base(num: i32, den: i32) -> ffmpeg_next::Rational {
    ffmpeg_next::Rational::new(num, den)
}

/// tick → 秒；时间基无效（分子或分母为 0）时返回 `None`
pub fn ticks_to_seconds(ticks: i64, time_base: ffmpeg_next::Rational) -> Option<f64> {
    if time_base.numerator() == 0 || time_base.denominator() == 0 {
        return None;
    }
    Some(av_time_to_seconds(ticks, time_base))
}

/// 秒 → tick；时间基无效时返回 `None`
pub fn seconds_to_ticks(secs: f64, time_base: ffmpeg_next::Rational) -> Option<i64> {
    if time_base.numerator() == 0 || time_base.denominator() == 0 {
        return None;
    }
    Some((secs * time_base.denominator() as f64 / time_base.numerator() as f64) as i64)
}

impl VideoFrame {
    /// 以秒表示的 PTS；无时间戳或时间基无效时为 `None`
    pub fn pts_secs(&self) -> Option<f64> {
        self.pts.and_then(|t| ticks_to_seconds(t, self.time_base))
    }

    /// 渲染用矩阵：帧上的 matrix → primaries → 分辨率，逐层回退
    ///
    /// 码流经常只写 primaries 不写 matrix，或两者都不写（老 DVD、多数 MP4）。
    /// 这时按 ITU-R BT.1358 的惯例：高清用 BT.709，标清用 BT.601。
    pub fn yuv_matrix(&self) -> YuvMatrix {
        match self.color_space {
            ColorSpace::Bt601 => YuvMatrix::Bt601,
            ColorSpace::Bt709 => YuvMatrix::Bt709,
            ColorSpace::Bt2020 => YuvMatrix::Bt2020,
            ColorSpace::Unspecified => match self.color_primaries {
                ColorPrimaries::Bt601 => YuvMatrix::Bt601,
                ColorPrimaries::Bt709 => YuvMatrix::Bt709,
                ColorPrimaries::Bt2020 => YuvMatrix::Bt2020,
                ColorPrimaries::Unspecified | ColorPrimaries::Other => {
                    if self.width >= 1280 || self.height >= 720 {
                        YuvMatrix::Bt709
                    } else {
                        YuvMatrix::Bt601
                    }
                }
            },
        }
    }

    /// 是否 full range（0..255）。YUV 内容未标注时按 limited（16..235），
    /// 与 FFmpeg / ITU-R 的默认一致
    pub fn is_full_range(&self) -> bool {
        matches!(self.color_range, ColorRange::Full)
    }
}

impl AudioFrame {
    /// 以秒表示的 PTS；无时间戳或时间基无效时为 `None`
    pub fn pts_secs(&self) -> Option<f64> {
        self.pts.and_then(|t| ticks_to_seconds(t, self.time_base))
    }
}

impl Packet {
    /// 以秒表示的 PTS；无时间戳或时间基无效时为 `None`
    pub fn pts_secs(&self) -> Option<f64> {
        self.pts.and_then(|t| ticks_to_seconds(t, self.time_base))
    }

    /// 以秒表示的 DTS；无时间戳或时间基无效时为 `None`
    pub fn dts_secs(&self) -> Option<f64> {
        self.dts.and_then(|t| ticks_to_seconds(t, self.time_base))
    }

    /// 以秒表示的持续时长；容器未给出或时间基无效时为 `None`
    pub fn duration_secs(&self) -> Option<f64> {
        self.duration
            .and_then(|d| ticks_to_seconds(d, self.time_base))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非方形像素必须改变显示宽度而不是显示高度：1080x1080 + SAR 9:16 是
    /// 竖屏视频的正确表达（ffprobe 的 DAR 同为 9:16），只按编码宽高摆放会变正方形
    #[test]
    fn display_size_applies_non_square_sar() {
        assert_eq!(display_size(1080, 1080, 9, 16), (608, 1080));
        assert_eq!(display_size(720, 576, 16, 15), (768, 576));
        assert_eq!(display_size(1920, 1080, 1, 1), (1920, 1080));
        // 0 分子 / 0 分母是 FFmpeg 表达“未知”的方式，必须退回编码尺寸
        assert_eq!(display_size(1920, 1080, 0, 1), (1920, 1080));
        assert_eq!(display_size(1920, 1080, 1, 0), (1920, 1080));
        assert_eq!(display_size(0, 0, 9, 16), (0, 0));
    }

    #[test]
    fn test_video_codec_id_conversion() {
        assert_eq!(
            VideoCodecId::from(ffmpeg_next::codec::Id::H264),
            VideoCodecId::H264
        );
        assert_eq!(
            VideoCodecId::from(ffmpeg_next::codec::Id::HEVC),
            VideoCodecId::H265
        );
        assert_eq!(
            VideoCodecId::from(ffmpeg_next::codec::Id::None),
            VideoCodecId::Unknown
        );
    }

    /// 真实 HEVC 流给出的是 `AV_CODEC_ID_HEVC`，它在 ffmpeg_next 里映射成
    /// `Id::HEVC`；只按名字猜（`Id::H265` 是反向别名）会让所有 HEVC 流退化成
    /// `Unknown`，必须从 ffi 枚举出发断言
    #[test]
    fn hevc_stream_id_maps_to_h265() {
        let from_stream =
            ffmpeg_next::codec::Id::from(ffmpeg_next::ffi::AVCodecID::AV_CODEC_ID_HEVC);
        assert_eq!(from_stream, ffmpeg_next::codec::Id::HEVC);
        assert_eq!(VideoCodecId::from(from_stream), VideoCodecId::H265);
    }

    #[test]
    fn test_reverse_video_codec_id_conversion() {
        let id: ffmpeg_next::codec::Id = VideoCodecId::H264.into();
        assert_eq!(id, ffmpeg_next::codec::Id::H264);

        let hevc: ffmpeg_next::codec::Id = VideoCodecId::H265.into();
        assert_eq!(
            ffmpeg_next::ffi::AVCodecID::from(hevc),
            ffmpeg_next::ffi::AVCodecID::AV_CODEC_ID_HEVC
        );
    }

    #[test]
    fn test_audio_codec_id_conversion() {
        assert_eq!(
            AudioCodecId::from(ffmpeg_next::codec::Id::AAC),
            AudioCodecId::Aac
        );
        assert_eq!(
            AudioCodecId::from(ffmpeg_next::codec::Id::MP3),
            AudioCodecId::Mp3
        );
    }

    #[test]
    fn test_reverse_audio_codec_id_conversion() {
        let id: ffmpeg_next::codec::Id = AudioCodecId::Aac.into();
        assert_eq!(id, ffmpeg_next::codec::Id::AAC);
    }

    #[test]
    fn test_pixel_format_conversion() {
        assert_eq!(
            PixelFormat::from(ffmpeg_next::format::Pixel::YUV420P),
            PixelFormat::Yuv420p
        );
        assert_eq!(
            PixelFormat::from(ffmpeg_next::format::Pixel::NV12),
            PixelFormat::Nv12
        );
    }

    #[test]
    fn test_sample_format_conversion() {
        assert_eq!(
            SampleFormat::from(ffmpeg_next::format::Sample::F32(
                ffmpeg_next::format::sample::Type::Packed
            )),
            SampleFormat::F32
        );
        assert_eq!(
            SampleFormat::from(ffmpeg_next::format::Sample::F32(
                ffmpeg_next::format::sample::Type::Planar
            )),
            SampleFormat::F32Planar
        );
    }

    #[test]
    fn test_av_time_to_seconds() {
        let tb = ffmpeg_next::Rational::new(1, 1000);
        let secs = av_time_to_seconds(5000, tb);
        assert!((secs - 5.0).abs() < 0.001);
    }

    #[test]
    fn test_av_time_to_seconds_zero() {
        let tb = ffmpeg_next::Rational::new(1, 90000);
        assert!((av_time_to_seconds(0, tb)).abs() < f64::EPSILON);
    }

    #[test]
    fn test_reverse_pixel_format() {
        let p: ffmpeg_next::format::Pixel = PixelFormat::Yuv420p.into();
        assert_eq!(p, ffmpeg_next::format::Pixel::YUV420P);
        let p2: ffmpeg_next::format::Pixel = PixelFormat::Unknown.into();
        assert_eq!(p2, ffmpeg_next::format::Pixel::None);
    }

    #[test]
    fn test_subtitle_codec_id_conversion() {
        assert_eq!(
            SubtitleCodecId::from(ffmpeg_next::codec::Id::SUBRIP),
            SubtitleCodecId::SubRip
        );
        assert_eq!(
            SubtitleCodecId::from(ffmpeg_next::codec::Id::MOV_TEXT),
            SubtitleCodecId::MovText
        );
        assert_eq!(
            SubtitleCodecId::from(ffmpeg_next::codec::Id::None),
            SubtitleCodecId::Unknown
        );
    }

    /// 选轨只接受能解出文本的字幕；位图字幕（PGS/DVB/VOBSUB）不在此列
    #[test]
    fn only_text_subtitle_codecs_are_selectable() {
        for id in [
            ffmpeg_next::codec::Id::SUBRIP,
            ffmpeg_next::codec::Id::MOV_TEXT,
            ffmpeg_next::codec::Id::ASS,
            ffmpeg_next::codec::Id::SSA,
        ] {
            assert!(SubtitleCodecId::from(id).is_text(), "{id:?} 是文本字幕");
        }
        for id in [
            ffmpeg_next::codec::Id::DVD_SUBTITLE,
            ffmpeg_next::codec::Id::HDMV_PGS_SUBTITLE,
            ffmpeg_next::codec::Id::WEBVTT,
        ] {
            assert!(!SubtitleCodecId::from(id).is_text(), "{id:?} 不可选");
        }
        // SSA 与 ASS 共用对话行字段布局，走同一条解析路径
        assert!(SubtitleCodecId::from(ffmpeg_next::codec::Id::SSA).is_ass_like());
        assert!(!SubtitleCodecId::from(ffmpeg_next::codec::Id::SUBRIP).is_ass_like());
    }

    #[test]
    fn test_video_frame_construction() {
        let frame = VideoFrame {
            pts: Some(18432),
            time_base: ffmpeg_next::Rational::new(1, 12288),
            width: 1920,
            height: 1080,
            display_width: 1920,
            display_height: 1080,
            orientation: Default::default(),
            format: PixelFormat::Yuv420p,
            color_space: ColorSpace::Bt709,
            color_primaries: ColorPrimaries::Bt709,
            color_range: ColorRange::Limited,
            color_transfer: ColorTransfer::Sdr,
            planes: vec![
                PlaneData {
                    data: vec![0; 1920 * 1080],
                    stride: 1920,
                },
                PlaneData {
                    data: vec![0; 960 * 540],
                    stride: 960,
                },
                PlaneData {
                    data: vec![0; 960 * 540],
                    stride: 960,
                },
            ],
            gpu_texture: None,
        };
        assert_eq!(frame.planes.len(), 3);
        assert_eq!(frame.width, 1920);
        assert!((frame.pts_secs().unwrap() - 1.5).abs() < 0.001);
    }

    #[test]
    fn test_audio_frame_construction() {
        let frame = AudioFrame {
            pts: Some(4410),
            time_base: ffmpeg_next::Rational::new(1, 44100),
            sample_rate: 44100,
            channels: 2,
            channel_layout: ChannelLayout::Unspecified,
            format: SampleFormat::F32,
            samples: vec![0.0; 1024],
        };
        assert_eq!(frame.channels, 2);
        assert_eq!(frame.samples.len(), 1024);
        assert!((frame.pts_secs().unwrap() - 0.1).abs() < 0.001);
    }

    #[test]
    fn test_packet_construction() {
        let pkt = Packet {
            data: vec![1, 2, 3],
            stream_index: 0,
            pts: Some(6144),
            dts: Some(5120),
            duration: Some(1024),
            time_base: ffmpeg_next::Rational::new(1, 12288),
            is_key: true,
        };
        assert!(pkt.is_key);
        assert_eq!(pkt.data.len(), 3);
        assert!((pkt.pts_secs().unwrap() - 0.5).abs() < 0.001);
        assert!((pkt.dts_secs().unwrap() - 5120.0 / 12288.0).abs() < 0.001);
        assert!((pkt.duration_secs().unwrap() - 1024.0 / 12288.0).abs() < 0.001);
    }

    /// 回归：NOPTS 帧不能被兜底成 ts=0
    #[test]
    fn nopts_frame_has_no_seconds() {
        let frame = VideoFrame {
            pts: None,
            time_base: ffmpeg_next::Rational::new(1, 90000),
            width: 320,
            height: 240,
            display_width: 320,
            display_height: 240,
            orientation: Default::default(),
            format: PixelFormat::Yuv420p,
            color_space: ColorSpace::Unspecified,
            color_primaries: ColorPrimaries::Unspecified,
            color_range: ColorRange::Unspecified,
            color_transfer: ColorTransfer::Sdr,
            planes: vec![],
            gpu_texture: None,
        };
        assert_eq!(frame.pts, None);
        assert_eq!(frame.pts_secs(), None);

        let pkt = Packet {
            data: vec![0xAA],
            stream_index: 0,
            pts: None,
            dts: None,
            duration: None,
            time_base: ffmpeg_next::Rational::new(1, 90000),
            is_key: false,
        };
        assert_eq!(pkt.pts_secs(), None);
        assert_eq!(pkt.dts_secs(), None);
        assert_eq!(pkt.duration_secs(), None);
    }

    /// 真实 0 时间戳必须与 NOPTS 区分开
    #[test]
    fn zero_timestamp_is_not_nopts() {
        let frame = VideoFrame {
            pts: Some(0),
            time_base: ffmpeg_next::Rational::new(1, 90000),
            width: 320,
            height: 240,
            display_width: 320,
            display_height: 240,
            orientation: Default::default(),
            format: PixelFormat::Yuv420p,
            color_space: ColorSpace::Unspecified,
            color_primaries: ColorPrimaries::Unspecified,
            color_range: ColorRange::Unspecified,
            color_transfer: ColorTransfer::Sdr,
            planes: vec![],
            gpu_texture: None,
        };
        assert_eq!(frame.pts_secs(), Some(0.0));
    }

    /// 时间基无效（0/1，裸流常见）时不得产出 NaN/伪秒数
    #[test]
    fn invalid_time_base_yields_none() {
        let tb = ffmpeg_next::Rational::new(0, 1);
        assert_eq!(ticks_to_seconds(1000, tb), None);
        assert_eq!(seconds_to_ticks(1.0, tb), None);

        let pkt = Packet {
            data: vec![],
            stream_index: 0,
            pts: Some(1000),
            dts: Some(1000),
            duration: Some(500),
            time_base: tb,
            is_key: false,
        };
        assert_eq!(pkt.pts_secs(), None);
        assert_eq!(pkt.dts_secs(), None);
        assert_eq!(pkt.duration_secs(), None);
    }

    #[test]
    fn ticks_seconds_roundtrip() {
        let tb = ffmpeg_next::Rational::new(1, 15360);
        let secs = ticks_to_seconds(1536, tb).unwrap();
        assert!((secs - 0.1).abs() < 1e-9);
        assert_eq!(seconds_to_ticks(secs, tb), Some(1536));
    }

    #[test]
    fn test_pixel_format_serde_roundtrip() {
        let fmt = PixelFormat::Nv12;
        let json = serde_json::to_string(&fmt).unwrap();
        let fmt2: PixelFormat = serde_json::from_str(&json).unwrap();
        assert_eq!(fmt, fmt2);
    }

    #[test]
    fn test_video_codec_id_serde_roundtrip() {
        let id = VideoCodecId::H264;
        let json = serde_json::to_string(&id).unwrap();
        let id2: VideoCodecId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, id2);
    }

    #[test]
    fn test_unknown_codec_fallback() {
        let id = VideoCodecId::from(ffmpeg_next::codec::Id::None);
        assert_eq!(id, VideoCodecId::Unknown);
    }

    /// 常见老片/音乐编码必须报出真实名字，而不是一律 `unknown`：
    /// 快照、轨道菜单与 issue 诊断都依赖这个词表。
    #[test]
    fn common_legacy_codecs_are_named() {
        for (ffmpeg, label) in [
            (ffmpeg_next::codec::Id::MPEG2VIDEO, "mpeg2video"),
            (ffmpeg_next::codec::Id::VC1, "vc1"),
            (ffmpeg_next::codec::Id::MPEG4, "mpeg4"),
            (ffmpeg_next::codec::Id::PRORES, "prores"),
            (ffmpeg_next::codec::Id::DVVIDEO, "dv"),
            (ffmpeg_next::codec::Id::AC3, "ac3"),
            (ffmpeg_next::codec::Id::EAC3, "eac3"),
            (ffmpeg_next::codec::Id::DTS, "dts"),
            (ffmpeg_next::codec::Id::TRUEHD, "truehd"),
            (ffmpeg_next::codec::Id::ALAC, "alac"),
            (ffmpeg_next::codec::Id::PCM_S16LE, "pcm_s16le"),
        ] {
            let id = VideoCodecId::from(ffmpeg);
            let audio = AudioCodecId::from(ffmpeg);
            let actual = if id == VideoCodecId::Unknown {
                audio.label()
            } else {
                id.label()
            };
            assert_eq!(actual, label, "{ffmpeg:?} 的标签不对");
        }
    }

    /// 位图字幕能报名字（供 UI 解释不可选原因），但绝不能被当成文本轨。
    #[test]
    fn bitmap_subtitle_codecs_are_named_but_not_text() {
        for (ffmpeg, label) in [
            (
                ffmpeg_next::codec::Id::HDMV_PGS_SUBTITLE,
                "hdmv_pgs_subtitle",
            ),
            (ffmpeg_next::codec::Id::DVD_SUBTITLE, "dvd_subtitle"),
            (ffmpeg_next::codec::Id::DVB_SUBTITLE, "dvb_subtitle"),
            (ffmpeg_next::codec::Id::XSUB, "xsub"),
        ] {
            let id = SubtitleCodecId::from(ffmpeg);
            assert_eq!(id.label(), label);
            assert!(!id.is_text(), "{label} 是位图字幕，不能进解码路径");
        }
    }

    fn frame_with(
        width: u32,
        height: u32,
        space: ColorSpace,
        primaries: ColorPrimaries,
        range: ColorRange,
    ) -> VideoFrame {
        VideoFrame {
            pts: None,
            time_base: time_base(1, 90000),
            width,
            height,
            display_width: width,
            display_height: height,
            orientation: Default::default(),
            format: PixelFormat::Yuv420p,
            color_space: space,
            color_primaries: primaries,
            color_range: range,
            color_transfer: ColorTransfer::Sdr,
            planes: vec![],
            gpu_texture: None,
        }
    }

    /// 帧上写了 matrix 就直接用，不被 primaries 或分辨率覆盖
    #[test]
    fn yuv_matrix_prefers_frame_matrix() {
        let f = frame_with(
            1920,
            1080,
            ColorSpace::Bt601,
            ColorPrimaries::Bt709,
            ColorRange::Limited,
        );
        assert_eq!(f.yuv_matrix(), YuvMatrix::Bt601);
    }

    /// 缺 matrix 时按 primaries 回退（HD 流常只写 primaries）
    #[test]
    fn yuv_matrix_falls_back_to_primaries() {
        let f = frame_with(
            640,
            360,
            ColorSpace::Unspecified,
            ColorPrimaries::Bt709,
            ColorRange::Unspecified,
        );
        assert_eq!(f.yuv_matrix(), YuvMatrix::Bt709);

        let f = frame_with(
            1920,
            1080,
            ColorSpace::Unspecified,
            ColorPrimaries::Bt2020,
            ColorRange::Unspecified,
        );
        assert_eq!(f.yuv_matrix(), YuvMatrix::Bt2020);
    }

    /// matrix 与 primaries 都没写时用分辨率启发式：高清 709、标清 601
    #[test]
    fn yuv_matrix_falls_back_to_resolution() {
        let hd = frame_with(
            1280,
            720,
            ColorSpace::Unspecified,
            ColorPrimaries::Unspecified,
            ColorRange::Unspecified,
        );
        assert_eq!(hd.yuv_matrix(), YuvMatrix::Bt709);

        let sd = frame_with(
            640,
            480,
            ColorSpace::Unspecified,
            ColorPrimaries::Unspecified,
            ColorRange::Unspecified,
        );
        assert_eq!(sd.yuv_matrix(), YuvMatrix::Bt601);
    }

    /// 未标注量程按 limited（与 FFmpeg / ITU-R 默认一致），只有明确标 JPEG 才是 full
    #[test]
    fn full_range_only_when_marked() {
        for range in [ColorRange::Unspecified, ColorRange::Limited] {
            let f = frame_with(640, 480, ColorSpace::Bt601, ColorPrimaries::Bt601, range);
            assert!(!f.is_full_range(), "{range:?} 应按 limited 解释");
        }
        let f = frame_with(
            640,
            480,
            ColorSpace::Bt601,
            ColorPrimaries::Bt601,
            ColorRange::Full,
        );
        assert!(f.is_full_range());
    }

    /// FFmpeg 色彩枚举到内部枚举的映射：未覆盖的一律 Unspecified，交给回退链
    #[test]
    fn ffmpeg_color_enums_map_to_internal() {
        use ffmpeg_next::color::{Primaries as FP, Range as FR, Space as FS};
        assert_eq!(ColorSpace::from(FS::BT709), ColorSpace::Bt709);
        assert_eq!(ColorSpace::from(FS::SMPTE170M), ColorSpace::Bt601);
        assert_eq!(ColorSpace::from(FS::BT470BG), ColorSpace::Bt601);
        assert_eq!(ColorSpace::from(FS::BT2020NCL), ColorSpace::Bt2020);
        assert_eq!(ColorSpace::from(FS::BT2020CL), ColorSpace::Bt2020);
        assert_eq!(ColorSpace::from(FS::SMPTE240M), ColorSpace::Unspecified);
        assert_eq!(ColorSpace::from(FS::YCGCO), ColorSpace::Unspecified);

        assert_eq!(
            ColorPrimaries::from(FP::BT470BG),
            ColorPrimaries::Bt601,
            "PAL primaries 属 BT.601 系"
        );
        assert_eq!(ColorPrimaries::from(FP::SMPTE432), ColorPrimaries::Other);
        assert_eq!(
            ColorPrimaries::from(FP::Unspecified),
            ColorPrimaries::Unspecified
        );

        assert_eq!(ColorRange::from(FR::MPEG), ColorRange::Limited);
        assert_eq!(ColorRange::from(FR::JPEG), ColorRange::Full);
        assert_eq!(ColorRange::from(FR::Unspecified), ColorRange::Unspecified);
    }

    /// shader_index 是与 WGSL `ColorParams.matrix` 的约定，取值不得改动
    #[test]
    fn shader_index_matches_wgsl_contract() {
        assert_eq!(YuvMatrix::Bt601.shader_index(), 0);
        assert_eq!(YuvMatrix::Bt709.shader_index(), 1);
        assert_eq!(YuvMatrix::Bt2020.shader_index(), 2);
    }

    /// 只有 PQ 走 HDR 色调映射；HLG 与其它曲线暂按 SDR 直通
    #[test]
    fn only_pq_transfer_is_hdr_mapped() {
        use ffmpeg_next::color::TransferCharacteristic as FT;
        assert_eq!(ColorTransfer::from(FT::SMPTE2084), ColorTransfer::Pq);
        for t in [
            FT::Unspecified,
            FT::BT709,
            FT::SMPTE170M,
            FT::BT2020_10,
            FT::ARIB_STD_B67,
            FT::IEC61966_2_1,
            FT::Linear,
        ] {
            assert_eq!(ColorTransfer::from(t), ColorTransfer::Sdr, "{t:?}");
        }
        assert_eq!(ColorTransfer::Sdr.shader_index(), 0);
        assert_eq!(ColorTransfer::Pq.shader_index(), 1);
    }

    /// shader_index 是与 WGSL `ColorParams.primaries` 的约定：只有 BT.2020
    /// 触发 2020→709 色域转换
    #[test]
    fn primaries_shader_index_only_marks_bt2020() {
        assert_eq!(ColorPrimaries::Bt2020.shader_index(), 2);
        for p in [
            ColorPrimaries::Unspecified,
            ColorPrimaries::Bt601,
            ColorPrimaries::Bt709,
            ColorPrimaries::Other,
        ] {
            assert_eq!(p.shader_index(), 0, "{p:?}");
        }
    }
}
