use std::ffi::{c_int, c_void, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::orientation::Orientation;
use crate::source::{classify, SourceKind, SourceOptions};
use crate::types::*;
use dyl_core::{DylError, Result};
use ffmpeg_next::format::stream::Disposition;

/// 网络读取的 I/O 超时（微秒）：连接建立、读包、seek 都受它约束。
///
/// 中断回调保证 `Pipeline::stop()` 不会被这个超时拖住（shutdown 一置位，
/// 阻塞中的 FFmpeg IO 立刻返回），所以它可以给得比本地读取宽得多，
/// 让 CDN 的短暂抖动有机会自己恢复。
const NETWORK_RW_TIMEOUT_US: i64 = 15_000_000;

/// 网络错误后的重连间隔上限（秒）。配合 `reconnect_on_network_error`，
/// 连接中途断开时 FFmpeg 会带 Range 头重连，播放器不必从 0 重开。
const NETWORK_RECONNECT_DELAY_MAX: i64 = 4;

/// 探测升级的上限：`(probesize 字节, max_analyze_duration 微秒)`。
///
/// FFmpeg 的默认快速探测（5 MB / 5 s）对中途开录的文件、拼接的 TS、无索引
/// 裸流常常读不到宽高与帧率，表现为快照里 0×0 或 0 fps。升级只在快速探测
/// 确实缺参数时发生，正常文件不会多读一个字节。
///
/// 网络来源给得保守得多：probesize 直接等于"最多先下多少才开始播"，
/// 100 MB 会让起播等待变得不可接受。
const LOCAL_PROBE_ESCALATED: (i64, i64) = (100_000_000, 100_000_000);
const NETWORK_PROBE_ESCALATED: (i64, i64) = (16_000_000, 30_000_000);

/// 内嵌字体附件的资源上限。
///
/// MKV 的 `Attachment` 是不可信输入：字幕组正常只带 1-3 个字体，几十 MB；
/// 恶意/损坏文件可以塞几百个附件把内存吃光。这里同时限制个数与总字节，
/// 单个附件也设上限，超限只跳过并告警，不让整次加载失败。
const MAX_EMBEDDED_FONTS: usize = 64;
const MAX_EMBEDDED_FONT_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_EMBEDDED_FONT_BYTES: usize = 16 * 1024 * 1024;

/// 打开时的选轨意图。
///
/// 每一项 `None` 表示沿用内核自动选择（容器 default 标记优先，其次容器顺序）；
/// `Some(index)` 是容器内的流索引，必须与该流的实际类型相符且内核能解码。
/// [`TrackSelection::default`]（全 `None`）就是自动选轨，切轨时由引擎把「保持不变的
/// 那两条」显式填回来，否则重开会按 default 标记重新选一遍、把画面换掉。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrackSelection {
    pub video: Option<usize>,
    pub audio: Option<usize>,
    pub subtitle: Option<usize>,
}

/// Demuxer trait — 解复用器抽象
pub trait Demuxer: Send {
    /// 打开媒体来源并按 `selection` 选轨。
    ///
    /// `shutdown` 是管线的停止标志：实现方在阻塞 IO（网络打开/读包/seek）
    /// 期间必须观察它，置位后尽快返回，否则 `Pipeline::stop()` 会卡在
    /// `read_packet` 里等网络超时。
    fn open(
        &mut self,
        url: &str,
        selection: &TrackSelection,
        shutdown: Arc<AtomicBool>,
    ) -> Result<()>;

    /// 读取下一个数据包
    fn read_packet(&mut self) -> Result<Option<Packet>>;

    /// 跳转到指定时间（秒）
    fn seek(&mut self, target: f64) -> Result<()>;

    /// 获取媒体信息（open 后可用）
    fn info(&self) -> Option<&MediaInfo>;

    /// 取出容器内嵌的字体附件（MKV `Attachment`）。
    ///
    /// 只在 `open` 成功后可用，且是消费式的：调用方拿到后由字幕引擎装入字体索引。
    /// 默认空实现，方便测试用的脚本化 demuxer 不必关心附件。
    fn take_embedded_fonts(&mut self) -> Vec<EmbeddedFont> {
        Vec::new()
    }

    /// 获取视频流的 CodecContext（用于解码器初始化）
    fn take_video_codec_context(&mut self) -> Option<ffmpeg_next::codec::Context>;

    /// 获取音频流的 CodecContext
    fn take_audio_codec_context(&mut self) -> Option<ffmpeg_next::codec::Context>;

    /// 获取字幕流的 CodecContext
    fn take_subtitle_codec_context(&mut self) -> Option<ffmpeg_next::codec::Context>;

    /// 关闭文件
    fn close(&mut self);
}

/// FFmpeg 解复用器实现
///
/// 使用 `Packet::read()` API 直接读取数据包，无需 PacketIter 生命周期 transmute。
pub struct FfmpegDemuxer {
    info: Option<MediaInfo>,
    video_codec_context: Option<ffmpeg_next::codec::Context>,
    audio_codec_context: Option<ffmpeg_next::codec::Context>,
    subtitle_codec_context: Option<ffmpeg_next::codec::Context>,
    input: Option<ffmpeg_next::format::context::Input>,
    /// 中断回调闭包的所有权：`AVFormatContext` 只存裸指针，闭包必须活到
    /// context 关闭之后（字段顺序保证 `input` 先 drop）
    interrupt: Option<InterruptHandle>,
    /// 缓存每个流的 time_base，避免每个 packet 查找
    time_bases: Vec<ffmpeg_next::Rational>,
    /// 容器内嵌字体附件；`open` 时收集，`take_embedded_fonts` 取走
    embedded_fonts: Vec<EmbeddedFont>,
}

// Safety: FfmpegDemuxer is only used from one thread at a time
unsafe impl Send for FfmpegDemuxer {}

impl FfmpegDemuxer {
    pub fn new() -> Self {
        Self {
            info: None,
            video_codec_context: None,
            audio_codec_context: None,
            subtitle_codec_context: None,
            input: None,
            interrupt: None,
            time_bases: Vec::new(),
            embedded_fonts: Vec::new(),
        }
    }
}

impl Default for FfmpegDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl FfmpegDemuxer {
    /// 打开来源并按 `selection` 选轨，附带请求头与代理。
    ///
    /// `options` 只对 http/https 生效（[`SourceKind::accepts_http_options`]）；
    /// 其余来源即使带了头也不会被静默塞进请求 —— 那些协议没有统一的头语义。
    /// 这里不打印头的值：`Authorization` 之类的凭据不该进日志。
    pub fn open_with(
        &mut self,
        url: &str,
        selection: &TrackSelection,
        shutdown: Arc<AtomicBool>,
        options: &SourceOptions,
    ) -> Result<()> {
        tracing::info!(
            "FfmpegDemuxer::open({}) {:?} headers={} proxy={}",
            url,
            selection,
            options.headers().len(),
            options.proxy().is_some()
        );
        self.embedded_fonts.clear();

        let kind = classify(url)?;
        let (mut input, interrupt) = open_input(url, kind, shutdown, options)?;

        // 快速探测没拿到视频的宽高/帧率时升级一次再读。中途开录的文件、
        // 拼接 TS、无索引裸流都会这样。升级会原地补齐 codecpar，所以必须在
        // 任何地方读取流参数之前做。
        if probe_needs_escalation(&input) {
            tracing::info!("demuxer: 视频参数不完整，升级 probesize 后重探");
            if escalate_probe(&mut input, kind) {
                if probe_needs_escalation(&input) {
                    tracing::warn!(
                        "demuxer: 升级探测后视频宽高/帧率仍缺失，渲染端将以解码首帧的尺寸为准"
                    );
                } else {
                    tracing::info!("demuxer: 升级探测补齐了视频参数");
                }
            } else {
                tracing::warn!("demuxer: 升级探测失败，沿用快速探测的结果");
            }
        }

        // duration is in AV_TIME_BASE (microseconds)
        let duration = input.duration() as f64 / 1_000_000.0;

        // 第一遍：只看元数据，把轨道表整个建出来（UI 要能枚举，选轨要能读 default 标记）
        let mut probes: Vec<StreamProbe> = Vec::new();
        for (i, stream) in input.streams().enumerate() {
            let params = stream.parameters();
            let kind = match params.medium() {
                ffmpeg_next::media::Type::Video => TrackKind::Video,
                ffmpeg_next::media::Type::Audio => TrackKind::Audio,
                ffmpeg_next::media::Type::Subtitle => TrackKind::Subtitle,
                // 附件（字体/封面）与数据流不是可播放轨道
                _ => continue,
            };
            // 封面图在容器里就是一条 video 流（一张 JPEG/PNG），但它不是可播放
            // 视频：选中它会让播放器把一张静止图当视频解，宽高与时长都对不上。
            // m4a / mp3 / flac 带封面是极常见的组合。
            if kind == TrackKind::Video && stream.disposition().contains(Disposition::ATTACHED_PIC)
            {
                tracing::info!("demuxer: 跳过封面图流 {}（attached_pic）", i);
                continue;
            }
            probes.push(StreamProbe {
                index: i,
                kind,
                codec_id: params.id(),
                default: stream.disposition().contains(Disposition::DEFAULT),
                language: dict_text(&stream, "language"),
                title: dict_text(&stream, "title"),
            });
        }

        // 附件（字体）不是可播放轨道，单独收集；超过预算的跳过并告警。
        self.embedded_fonts = collect_embedded_fonts(&input);

        // 第二遍：显式指定的轨必须校验，未指定的按 default 标记优先、其余容器顺序；
        // 内核只渲染文本字幕，位图字幕（PGS/DVB）选了解码线程也出不了字，宁可不选
        let video_stream_index = resolve_track(&probes, TrackKind::Video, selection.video)?;
        let audio_stream_index = resolve_track(&probes, TrackKind::Audio, selection.audio)?;
        let subtitle_stream_index =
            resolve_track(&probes, TrackKind::Subtitle, selection.subtitle)?;
        if subtitle_stream_index.is_none() {
            if let Some(p) = probes.iter().find(|p| p.kind == TrackKind::Subtitle) {
                tracing::info!(
                    "demuxer: subtitle stream {} ({:?}) is not a text format, skipped",
                    p.index,
                    p.codec_id
                );
            }
        }

        let mut width = 0u32;
        let mut height = 0u32;
        let mut display_width = 0u32;
        let mut display_height = 0u32;
        let mut pixel_format = PixelFormat::Unknown;
        let mut fps = 0.0;
        let mut video_codec_id = None;
        let mut audio_codec_id = None;
        let mut subtitle_codec_id = None;
        let mut sample_rate = 0u32;
        let mut channels = 0u32;
        let mut audio_channel_layout = dyl_core::ChannelLayout::Unspecified;
        let mut sample_format = SampleFormat::Unknown;
        let mut subtitle_script: Option<Vec<u8>> = None;
        let mut subtitle_width = 0u32;
        let mut subtitle_height = 0u32;
        let mut orientation = Orientation::IDENTITY;

        // 第三遍：只为选中的流取参数并建解码上下文
        for (i, stream) in input.streams().enumerate() {
            let params = stream.parameters();
            match selected_kind(
                i,
                video_stream_index,
                audio_stream_index,
                subtitle_stream_index,
            ) {
                Some(TrackKind::Video) => {
                    video_codec_id = Some(VideoCodecId::from(params.id()));

                    // Extract video params from raw AVCodecParameters
                    let video_sar;
                    unsafe {
                        let codecpar = (*stream.as_ptr()).codecpar;
                        width = (*codecpar).width as u32;
                        height = (*codecpar).height as u32;
                        // 像素宽高比：容器级 AVStream 优先，其次码流级 codecpar
                        //（与 av_guess_sample_aspect_ratio 的取值顺序一致）
                        let stream_sar = (*stream.as_ptr()).sample_aspect_ratio;
                        let codec_sar = (*codecpar).sample_aspect_ratio;
                        let sar = if stream_sar.num > 0 && stream_sar.den > 0 {
                            stream_sar
                        } else {
                            codec_sar
                        };
                        video_sar = (sar.num, sar.den);
                        (display_width, display_height) =
                            display_size(width, height, sar.num, sar.den);
                        // 竖拍视频的编码尺寸是横的：几何必须按旋转后的宽高算，
                        // 否则画面会被塞进横向矩形，字幕坐标也跟着错
                        orientation = stream_orientation(codecpar).unwrap_or_default();
                        (display_width, display_height) =
                            orientation.apply_to_size(display_width, display_height);
                        let av_fmt: ffmpeg_next::ffi::AVPixelFormat =
                            std::mem::transmute((*codecpar).format);
                        pixel_format = PixelFormat::from(ffmpeg_next::format::Pixel::from(av_fmt));
                    }

                    fps = stream_fps(&stream);

                    // Create codec context for decoder initialization
                    let mut ctx = ffmpeg_next::codec::Context::from_parameters(params)
                        .map_err(|e| DylError::Demux(format!("video context: {e}")))?;
                    if video_sar.0 > 0 && video_sar.1 > 0 {
                        // 容器 SAR 必须覆盖 codecpar；部分 Android 解码链路会把高度误报成 SAR。
                        unsafe {
                            (*ctx.as_mut_ptr()).sample_aspect_ratio =
                                ffmpeg_next::ffi::AVRational {
                                    num: video_sar.0,
                                    den: video_sar.1,
                                };
                        }
                    }
                    self.video_codec_context = Some(ctx);
                }
                Some(TrackKind::Audio) => {
                    audio_codec_id = Some(AudioCodecId::from(params.id()));

                    // Extract audio params from raw AVCodecParameters
                    unsafe {
                        let codecpar = (*stream.as_ptr()).codecpar;
                        sample_rate = (*codecpar).sample_rate as u32;
                        channels = (*codecpar).ch_layout.nb_channels as u32;
                        audio_channel_layout =
                            crate::channel_layout::from_av(&(*codecpar).ch_layout);
                        let av_fmt: ffmpeg_next::ffi::AVSampleFormat =
                            std::mem::transmute((*codecpar).format);
                        sample_format =
                            SampleFormat::from(ffmpeg_next::format::Sample::from(av_fmt));
                    }

                    let ctx = ffmpeg_next::codec::Context::from_parameters(params)
                        .map_err(|e| DylError::Demux(format!("audio context: {e}")))?;
                    self.audio_codec_context = Some(ctx);
                }
                Some(TrackKind::Subtitle) => {
                    subtitle_codec_id = Some(SubtitleCodecId::from(params.id()));

                    // ASS/SSA 轨的 CodecPrivate 是完整脚本头（样式表 + PlayResX/Y），
                    // 字幕引擎要靠它把内封事件按作者样式排版；ffmpeg-next 没有
                    // 安全接口，取法与上面的视频/音频参数一致
                    unsafe {
                        let codecpar = (*stream.as_ptr()).codecpar;
                        subtitle_width = (*codecpar).width.max(0) as u32;
                        subtitle_height = (*codecpar).height.max(0) as u32;
                        let size = (*codecpar).extradata_size;
                        let ptr = (*codecpar).extradata;
                        if !ptr.is_null() && size > 0 {
                            subtitle_script = Some(
                                std::slice::from_raw_parts(ptr as *const u8, size as usize)
                                    .to_vec(),
                            );
                        }
                    }

                    let ctx = ffmpeg_next::codec::Context::from_parameters(params)
                        .map_err(|e| DylError::Demux(format!("subtitle context: {e}")))?;
                    self.subtitle_codec_context = Some(ctx);

                    tracing::info!(
                        "demuxer: detected subtitle stream {} ({:?}, script={}B)",
                        i,
                        subtitle_codec_id,
                        subtitle_script.as_ref().map_or(0, |s| s.len())
                    );
                }
                _ => {}
            }
        }

        let selected = [
            video_stream_index,
            audio_stream_index,
            subtitle_stream_index,
        ];
        let tracks: Vec<StreamTrack> = probes
            .iter()
            .map(|p| StreamTrack {
                index: p.index,
                kind: p.kind,
                codec: track_codec_label(p.kind, p.codec_id).to_string(),
                language: p.language.clone(),
                title: p.title.clone(),
                default: p.default,
                selected: selected.contains(&Some(p.index)),
            })
            .collect();

        let chapters = parse_chapters(&input);

        let info = MediaInfo {
            duration,
            video_stream_index,
            audio_stream_index,
            subtitle_stream_index,
            video_codec_id,
            audio_codec_id,
            subtitle_codec_id,
            subtitle_width,
            subtitle_height,
            orientation,
            width,
            height,
            display_width,
            display_height,
            pixel_format,
            fps,
            sample_rate,
            channels,
            audio_channel_layout,
            sample_format,
            tracks,
            subtitle_script,
            chapters,
        };

        tracing::info!(
            "opened media: duration={:.2}s, video={}x{} (display {}x{}), audio={}Hz {}ch",
            info.duration,
            if video_stream_index.is_some() {
                width
            } else {
                0
            },
            if video_stream_index.is_some() {
                height
            } else {
                0
            },
            if video_stream_index.is_some() {
                display_width
            } else {
                0
            },
            if video_stream_index.is_some() {
                display_height
            } else {
                0
            },
            if audio_stream_index.is_some() {
                sample_rate
            } else {
                0
            },
            if audio_stream_index.is_some() {
                channels
            } else {
                0
            },
        );

        self.info = Some(info);

        // 缓存每个流的 time_base
        self.time_bases = input.streams().map(|s| s.time_base()).collect();

        self.input = Some(input);
        self.interrupt = Some(interrupt);
        Ok(())
    }
}

impl Demuxer for FfmpegDemuxer {
    fn open(
        &mut self,
        url: &str,
        selection: &TrackSelection,
        shutdown: Arc<AtomicBool>,
    ) -> Result<()> {
        self.open_with(url, selection, shutdown, &SourceOptions::default())
    }

    fn read_packet(&mut self) -> Result<Option<Packet>> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| DylError::InvalidState("demuxer not opened".into()))?;

        let mut av_packet = ffmpeg_next::Packet::empty();
        match av_packet.read(input) {
            Ok(()) => {
                let stream_idx = av_packet.stream();
                // 流的 time_base 未知（0/x）时保留无效基，让换算返回 None 而非伪造秒数
                let time_base = self
                    .time_bases
                    .get(stream_idx)
                    .copied()
                    .unwrap_or_else(|| ffmpeg_next::Rational::new(0, 1));

                // 保留原始 tick 与 NOPTS 语义：无时间戳的包不得伪装成 ts=0
                let pkt = Packet {
                    data: av_packet.data().unwrap_or_default().to_vec(),
                    stream_index: stream_idx,
                    pts: av_packet.pts(),
                    dts: av_packet.dts(),
                    // duration <= 0 是 FFmpeg 的"未知"约定（字幕轨靠它给出显示时长）
                    duration: Some(av_packet.duration()).filter(|d| *d > 0),
                    time_base,
                    is_key: av_packet.is_key(),
                };
                Ok(Some(pkt))
            }
            Err(ffmpeg_next::Error::Eof) => Ok(None),
            Err(e) => Err(DylError::Demux(format!("read_packet: {e}"))),
        }
    }

    fn seek(&mut self, target: f64) -> Result<()> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| DylError::InvalidState("demuxer not opened".into()))?;

        let ts = (target * 1_000_000.0) as i64;
        input
            .seek(ts, i64::MIN..i64::MAX)
            .map_err(|e| DylError::Demux(format!("seek: {e}")))?;
        Ok(())
    }

    fn info(&self) -> Option<&MediaInfo> {
        self.info.as_ref()
    }

    fn take_embedded_fonts(&mut self) -> Vec<EmbeddedFont> {
        std::mem::take(&mut self.embedded_fonts)
    }

    fn take_video_codec_context(&mut self) -> Option<ffmpeg_next::codec::Context> {
        self.video_codec_context.take()
    }

    fn take_audio_codec_context(&mut self) -> Option<ffmpeg_next::codec::Context> {
        self.audio_codec_context.take()
    }

    fn take_subtitle_codec_context(&mut self) -> Option<ffmpeg_next::codec::Context> {
        self.subtitle_codec_context.take()
    }

    fn close(&mut self) {
        tracing::info!("FfmpegDemuxer::close");
        // 先关 context，再释放中断闭包：回调的裸指针只在 context 存活期间有效
        self.input = None;
        self.interrupt = None;
        self.info = None;
        self.video_codec_context = None;
        self.audio_codec_context = None;
        self.subtitle_codec_context = None;
        self.time_bases.clear();
    }
}

/// 中断回调闭包的所有权。
///
/// ffmpeg-next 的 `interrupt::new` 会 `Box::into_raw` 之后永不回收 —— 对一次性
/// 进程无所谓，但切轨/重开每次都会打开一个新 demuxer，闭包必须跟着 context
/// 一起释放。
struct InterruptHandle {
    closure: *mut Box<dyn FnMut() -> bool + Send>,
}

// Safety: 闭包只捕获 `Arc<AtomicBool>`，从 demux 线程调用；context 归 demuxer 独占
unsafe impl Send for InterruptHandle {}

impl InterruptHandle {
    fn new(shutdown: Arc<AtomicBool>) -> Self {
        let closure: Box<dyn FnMut() -> bool + Send> =
            Box::new(move || shutdown.load(Ordering::Acquire));
        Self {
            closure: Box::into_raw(Box::new(closure)),
        }
    }

    fn callback(&self) -> ffmpeg_next::ffi::AVIOInterruptCB {
        ffmpeg_next::ffi::AVIOInterruptCB {
            callback: Some(interrupt_trampoline),
            opaque: self.closure as *mut c_void,
        }
    }
}

impl Drop for InterruptHandle {
    fn drop(&mut self) {
        // Safety: 只在本结构体里创建并在 drop 时回收一次，且 context 已先关闭
        unsafe { drop(Box::from_raw(self.closure)) };
    }
}

extern "C" fn interrupt_trampoline(opaque: *mut c_void) -> c_int {
    if opaque.is_null() {
        return 0;
    }
    // 回调跨 FFI 边界：panic 不得展开进 C；真出了异常按"要求中断"处理
    let closure = unsafe { &mut *(opaque as *mut Box<dyn FnMut() -> bool + Send>) };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(closure)) {
        Ok(stop) => stop as c_int,
        Err(_) => 1,
    }
}

/// 网络来源的 AVOptions。`rw_timeout` 同时约束连接建立与每次读；
/// `reconnect` 让中途断开的连接带 Range 头续上，而不是把整场播放判死。
///
/// 刻意不开 `reconnect_on_network_error`：它连"首次连接失败"也重试，实测一个
/// 拒绝连接的 URL 从 5.5s 变成 26s（4 次尝试 0/1/3s 退避）才报错，加载阶段
/// 等待过久。中途硬断由 `rw_timeout` 兜底成 demux 错误。
fn open_options(kind: SourceKind, options: &SourceOptions) -> Vec<(&'static str, String)> {
    if !kind.is_network() {
        return Vec::new();
    }
    let mut dict = vec![
        ("rw_timeout", NETWORK_RW_TIMEOUT_US.to_string()),
        ("reconnect", "1".to_string()),
        (
            "reconnect_delay_max",
            NETWORK_RECONNECT_DELAY_MAX.to_string(),
        ),
    ];

    if kind.accepts_http_options() {
        // User-Agent / Referer 有专用 AVOption，重复放进 headers 会让服务器
        // 收到两行同名头（FFmpeg 自己的默认值在前），行为取决于服务器实现。
        if let Some(ua) = options.header("user-agent") {
            dict.push(("user_agent", ua.to_string()));
        }
        if let Some(referer) = options.header("referer") {
            dict.push(("referer", referer.to_string()));
        }
        if let Some(block) = options.header_block() {
            dict.push(("headers", block));
        }
        if let Some(proxy) = options.proxy() {
            dict.push(("http_proxy", proxy.to_string()));
        }
    }
    dict
}

/// 打开来源并安装中断回调。
///
/// ffmpeg-next 只提供 `input_with_dictionary`（无中断）或 `input_with_interrupt`
/// （无选项），网络来源两样都需要，所以这里直接走一遍
/// `avformat_open_input` + `avformat_find_stream_info`。
fn open_input(
    url: &str,
    kind: SourceKind,
    shutdown: Arc<AtomicBool>,
    options: &SourceOptions,
) -> Result<(ffmpeg_next::format::context::Input, InterruptHandle)> {
    use ffmpeg_next::ffi;

    let url_c = CString::new(url)
        .map_err(|_| DylError::InvalidArgument("source URL contains NUL".into()))?;

    let mut dict: *mut ffi::AVDictionary = std::ptr::null_mut();
    for (key, value) in open_options(kind, options) {
        let key = CString::new(key).expect("option key has no NUL");
        let value = CString::new(value).expect("option value has no NUL");
        unsafe { ffi::av_dict_set(&mut dict, key.as_ptr(), value.as_ptr(), 0) };
    }

    let interrupt = InterruptHandle::new(shutdown);
    let mut ctx = unsafe { ffi::avformat_alloc_context() };
    if ctx.is_null() {
        unsafe { ffi::av_dict_free(&mut dict) };
        return Err(DylError::Internal("avformat_alloc_context failed".into()));
    }
    unsafe { (*ctx).interrupt_callback = interrupt.callback() };

    let opened =
        unsafe { ffi::avformat_open_input(&mut ctx, url_c.as_ptr(), std::ptr::null(), &mut dict) };
    // 未识别的选项会留在 dict 里；这里直接释放，FFmpeg 不会因此失败
    unsafe { ffi::av_dict_free(&mut dict) };
    if opened < 0 {
        // 失败时 avformat_open_input 已释放传入的 context（含 interrupt_callback）
        return Err(open_error(url, opened));
    }

    let probed = unsafe { ffi::avformat_find_stream_info(ctx, std::ptr::null_mut()) };
    if probed < 0 {
        unsafe { ffi::avformat_close_input(&mut ctx) };
        return Err(open_error(url, probed));
    }

    let input = unsafe { ffmpeg_next::format::context::Input::wrap(ctx) };
    Ok((input, interrupt))
}

fn open_error(url: &str, code: c_int) -> DylError {
    let error = ffmpeg_next::Error::from(code);
    // 中断回调触发的"错误"其实是 shutdown：给日志一个能看懂的原因
    if matches!(error, ffmpeg_next::Error::Exit) {
        return DylError::Demux(format!("interrupted while opening {url}"));
    }
    DylError::Demux(format!("failed to open {url}: {error}"))
}

/// 帧率取信：1..=240 fps 之外的一律当作「没探测到」。
///
/// 容器时基是 1000/1 的流（部分 TS / FLV / 裸流）会把 `r_frame_rate` 报成
/// 1000 fps；`avg_frame_rate` 在无索引的流上又常常是 0/0。两种都不能拿去
/// 驱动播放时钟。
fn sane_fps(num: i64, den: i64) -> Option<f64> {
    if num <= 0 || den <= 0 {
        return None;
    }
    let f = num as f64 / den as f64;
    (1.0..=240.0).contains(&f).then_some(f)
}

/// 帧率：优先流级 `r_frame_rate`，退回 `avg_frame_rate`，两者都不可信则 0。
fn stream_fps(stream: &ffmpeg_next::format::stream::Stream) -> f64 {
    let rate = stream.rate();
    let avg = stream.avg_frame_rate();
    sane_fps(rate.numerator() as i64, rate.denominator() as i64)
        .or_else(|| sane_fps(avg.numerator() as i64, avg.denominator() as i64))
        .unwrap_or(0.0)
}

/// 视频流的宽高与帧率是否都已探测到。
fn video_params_complete(stream: &ffmpeg_next::format::stream::Stream) -> bool {
    let codecpar = unsafe { (*stream.as_ptr()).codecpar };
    if codecpar.is_null() {
        return false;
    }
    let (w, h) = unsafe { ((*codecpar).width, (*codecpar).height) };
    w > 0 && h > 0 && stream_fps(stream) > 0.0
}

/// 是否有一条**可播放**的视频流缺关键参数。
///
/// 封面图流（`attached_pic`）不参与：它的宽高对播放没有意义，也不该因为
/// 它触发一次 100 MB 的重探。
fn probe_needs_escalation(input: &ffmpeg_next::format::context::Input) -> bool {
    for stream in input.streams() {
        if stream.parameters().medium() != ffmpeg_next::media::Type::Video {
            continue;
        }
        if stream.disposition().contains(Disposition::ATTACHED_PIC) {
            continue;
        }
        if !video_params_complete(&stream) {
            return true;
        }
    }
    false
}

/// 抬升 `probesize` / `max_analyze_duration` 后重跑 `avformat_find_stream_info`。
///
/// 返回重探是否成功。这里用 `av_opt_set_int` 而不是打开时的字典：上下文已经
/// 开着，重新 open 会丢掉已读的数据与中断回调，而这两个选项是 `AVFormatContext`
/// 的 AVOption，重探时直接生效。
fn escalate_probe(input: &mut ffmpeg_next::format::context::Input, kind: SourceKind) -> bool {
    use ffmpeg_next::ffi;

    let (probesize, analyze_us) = if kind.is_network() {
        NETWORK_PROBE_ESCALATED
    } else {
        LOCAL_PROBE_ESCALATED
    };
    // Safety: ctx 由 input 持有，input 在本函数内不会移动/释放
    let ctx = unsafe { input.as_mut_ptr() };
    if ctx.is_null() {
        return false;
    }
    let probesize_key = CString::new("probesize").expect("no NUL");
    let analyze_key = CString::new("max_analyze_duration").expect("no NUL");
    unsafe {
        ffi::av_opt_set_int(ctx as *mut c_void, probesize_key.as_ptr(), probesize, 0);
        ffi::av_opt_set_int(ctx as *mut c_void, analyze_key.as_ptr(), analyze_us, 0);
        ffi::avformat_find_stream_info(ctx, std::ptr::null_mut()) >= 0
    }
}

/// open() 第一遍收集的选轨依据
#[derive(Debug, Clone)]
struct StreamProbe {
    index: usize,
    kind: TrackKind,
    codec_id: ffmpeg_next::codec::Id,
    default: bool,
    language: Option<String>,
    title: Option<String>,
}

/// 同类轨道里选一条：容器标了 default 的优先，否则取顺序上的第一条
fn pick(
    probes: &[StreamProbe],
    kind: TrackKind,
    accept: impl Fn(&StreamProbe) -> bool,
) -> Option<usize> {
    let candidates: Vec<&StreamProbe> = probes
        .iter()
        .filter(|p| p.kind == kind && accept(p))
        .collect();
    candidates
        .iter()
        .find(|p| p.default)
        .or_else(|| candidates.first())
        .map(|p| p.index)
}

/// 显式指定的轨道必须真实存在、类型对得上、内核解得动；`None` 回退自动选择。
///
/// 字幕门对显式选择和自动选择是同一条规则：文本轨与位图轨都可选，
/// 未知/不支持的字幕编码才拒绝。
fn resolve_track(
    probes: &[StreamProbe],
    kind: TrackKind,
    requested: Option<usize>,
) -> Result<Option<usize>> {
    let accepts = |p: &StreamProbe| match kind {
        TrackKind::Subtitle => {
            let codec = SubtitleCodecId::from(p.codec_id);
            codec.is_text() || codec.is_bitmap()
        }
        _ => true,
    };
    let Some(index) = requested else {
        return Ok(pick(probes, kind, accepts));
    };
    let Some(probe) = probes.iter().find(|p| p.index == index) else {
        return Err(DylError::InvalidArgument(format!(
            "stream {index} is not a selectable track in this file"
        )));
    };
    if probe.kind != kind {
        return Err(DylError::InvalidArgument(format!(
            "stream {index} is {} but {} selection was requested",
            kind_label(probe.kind),
            kind_label(kind)
        )));
    }
    if !accepts(probe) {
        return Err(DylError::NotSupported(format!(
            "stream {index} subtitle codec {} is not a supported subtitle format",
            track_codec_label(probe.kind, probe.codec_id)
        )));
    }
    Ok(Some(index))
}

fn kind_label(kind: TrackKind) -> &'static str {
    match kind {
        TrackKind::Video => "video",
        TrackKind::Audio => "audio",
        TrackKind::Subtitle => "subtitle",
    }
}

/// 该流是否为本次选中的轨道，是哪一类
fn selected_kind(
    index: usize,
    video: Option<usize>,
    audio: Option<usize>,
    subtitle: Option<usize>,
) -> Option<TrackKind> {
    if Some(index) == video {
        Some(TrackKind::Video)
    } else if Some(index) == audio {
        Some(TrackKind::Audio)
    } else if Some(index) == subtitle {
        Some(TrackKind::Subtitle)
    } else {
        None
    }
}

/// 轨道标签，与快照里 `media.video.codec` / `media.audio.codec` 用同一套映射
fn track_codec_label(kind: TrackKind, id: ffmpeg_next::codec::Id) -> &'static str {
    match kind {
        TrackKind::Video => VideoCodecId::from(id).label(),
        TrackKind::Audio => AudioCodecId::from(id).label(),
        TrackKind::Subtitle => SubtitleCodecId::from(id).label(),
    }
}

/// 读流元数据里的一个键；空值与 `und`（未标注语言）按缺失处理
fn dict_text(stream: &ffmpeg_next::format::stream::Stream<'_>, key: &str) -> Option<String> {
    let metadata = stream.metadata();
    let value = metadata.get(key)?.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("und") {
        return None;
    }
    Some(value.to_string())
}

/// 收集容器内嵌字体附件（MKV `Attachment`）。
///
/// 字体字节在 `codecpar.extradata` 里，和字幕的 CodecPrivate 是同一套取法。
/// 只认字体：封面图、普通附件不读；超过个数/字节预算的跳过并告警，不影响播放。
fn collect_embedded_fonts(input: &ffmpeg_next::format::context::Input) -> Vec<EmbeddedFont> {
    let mut fonts = Vec::new();
    let mut total = 0usize;

    for (index, stream) in input.streams().enumerate() {
        if stream.parameters().medium() != ffmpeg_next::media::Type::Attachment {
            continue;
        }
        if fonts.len() >= MAX_EMBEDDED_FONTS {
            tracing::warn!("demuxer: 内嵌字体超过 {} 个，其余跳过", MAX_EMBEDDED_FONTS);
            break;
        }

        let filename = dict_text(&stream, "filename");
        let mimetype = dict_text(&stream, "mimetype");
        if !looks_like_font(
            filename.as_deref(),
            mimetype.as_deref(),
            stream.parameters().id(),
        ) {
            tracing::debug!(
                "demuxer: 跳过非字体附件 {} (name={:?}, mime={:?})",
                index,
                filename,
                mimetype
            );
            continue;
        }

        let (size, ptr) = unsafe {
            let codecpar = (*stream.as_ptr()).codecpar;
            (
                (*codecpar).extradata_size.max(0) as usize,
                (*codecpar).extradata,
            )
        };
        if size == 0 || ptr.is_null() {
            tracing::debug!("demuxer: 字体附件 {} 没有数据，跳过", index);
            continue;
        }
        if size > MAX_EMBEDDED_FONT_BYTES {
            tracing::warn!(
                "demuxer: 字体附件 {} 过大（{}B > {}B），跳过",
                index,
                size,
                MAX_EMBEDDED_FONT_BYTES
            );
            continue;
        }
        if total + size > MAX_EMBEDDED_FONT_TOTAL_BYTES {
            tracing::warn!(
                "demuxer: 内嵌字体总量超过 {}B，其余跳过",
                MAX_EMBEDDED_FONT_TOTAL_BYTES
            );
            break;
        }

        let data = unsafe { std::slice::from_raw_parts(ptr as *const u8, size).to_vec() };
        total += size;
        let name = filename.unwrap_or_else(|| format!("attachment-{index}.ttf"));
        tracing::info!("demuxer: 内嵌字体附件 {:?}（{}B）", name, size);
        fonts.push(EmbeddedFont { name, data });
    }

    if !fonts.is_empty() {
        tracing::info!("demuxer: 共 {} 个内嵌字体附件，{}B", fonts.len(), total);
    }
    fonts
}

/// 附件是不是字体：codec id / mimetype / 文件名后缀，任一命中即可。
///
/// MKV 的附件 codec id 常是 `none`，只能靠 `mimetype`/`filename` 兜底；
/// 命名不规范时宁可漏收（回退系统字体），也不把图片当字体塞进字体索引。
fn looks_like_font(
    filename: Option<&str>,
    mimetype: Option<&str>,
    codec: ffmpeg_next::codec::Id,
) -> bool {
    if matches!(
        codec,
        ffmpeg_next::codec::Id::TTF | ffmpeg_next::codec::Id::OTF
    ) {
        return true;
    }
    if let Some(mime) = mimetype {
        let lower = mime.to_ascii_lowercase();
        if lower.contains("font") || lower.contains("truetype") || lower.contains("opentype") {
            return true;
        }
    }
    filename
        .map(|name| {
            let lower = name.to_ascii_lowercase();
            [".ttf", ".otf", ".ttc", ".otc"]
                .iter()
                .any(|ext| lower.ends_with(ext))
        })
        .unwrap_or(false)
}

/// 读流级 display matrix（9 个 16.16 定点 int32）。
///
/// FFmpeg 7 起侧数据挂在 `AVCodecParameters::coded_side_data`（`AVStream::side_data`
/// 已删除）。矩阵缺失或表达不了（斜角/带缩放）时返回 `None`，调用方按"不旋转"处理。
unsafe fn stream_orientation(
    codecpar: *const ffmpeg_next::ffi::AVCodecParameters,
) -> Option<Orientation> {
    use ffmpeg_next::ffi;

    if codecpar.is_null() {
        return None;
    }
    let count = (*codecpar).nb_coded_side_data;
    if count <= 0 || (*codecpar).coded_side_data.is_null() {
        return None;
    }
    let items = std::slice::from_raw_parts((*codecpar).coded_side_data, count as usize);
    for item in items {
        if item.type_ != ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX {
            continue;
        }
        // 只认完整的 9 元矩阵：尺寸不对说明布局变了，猜等于画错
        if item.size < 9 * std::mem::size_of::<i32>() || item.data.is_null() {
            tracing::warn!(
                "demuxer: display matrix 侧数据长度异常 ({} bytes)，忽略",
                item.size
            );
            return None;
        }
        let matrix = std::slice::from_raw_parts(item.data as *const i32, 9);
        let orientation = Orientation::from_display_matrix(matrix);
        if orientation.is_none() {
            tracing::warn!("demuxer: display matrix 不是 90° 的整数倍，按不旋转处理");
        }
        return orientation;
    }
    None
}

fn parse_chapters(input: &ffmpeg_next::format::context::Input) -> Vec<ChapterInfo> {
    input
        .chapters()
        .map(|ch| {
            let start_ms = (ch.start() as f64 / 1_000.0) as u64;
            let end_ms = (ch.end() as f64 / 1_000.0) as u64;
            let title = ch.metadata().get("title").map(|s| s.to_string());
            ChapterInfo {
                index: ch.id() as u32,
                title,
                start_ms,
                end_ms,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_demuxer_new() {
        let d = FfmpegDemuxer::new();
        assert!(d.info.is_none());
        assert!(d.input.is_none());
    }

    #[test]
    fn test_demuxer_default() {
        let d = FfmpegDemuxer::default();
        assert!(d.info.is_none());
    }

    #[test]
    fn test_demuxer_open_nonexistent() {
        let mut d = FfmpegDemuxer::new();
        let result = d.open(
            "nonexistent_file_12345.mp4",
            &TrackSelection::default(),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_demuxer_read_packet_not_ready() {
        let mut d = FfmpegDemuxer::new();
        let result = d.read_packet();
        assert!(result.is_err());
    }

    /// 中断回调必须真的接到 pipeline 的 shutdown 位：这是网络读卡住时
    /// stop/destroy 能返回的唯一通道
    #[test]
    fn interrupt_callback_reflects_the_shutdown_flag() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let handle = InterruptHandle::new(shutdown.clone());
        let cb = handle.callback();
        let trip = || unsafe { (cb.callback.expect("callback installed"))(cb.opaque) };
        assert_eq!(trip(), 0);
        shutdown.store(true, Ordering::Release);
        assert_eq!(trip(), 1);
    }

    /// 本地文件不吃网络 AVOptions；网络来源必须带超时与重连
    #[test]
    fn network_options_are_only_set_for_urls() {
        let none = SourceOptions::default();
        assert!(open_options(SourceKind::LocalPath, &none).is_empty());
        for kind in [SourceKind::Http, SourceKind::Https, SourceKind::Remote] {
            let options = open_options(kind, &none);
            assert!(
                options
                    .iter()
                    .any(|(k, v)| *k == "rw_timeout" && v == "15000000"),
                "{kind:?} 缺少 rw_timeout"
            );
            assert!(
                options.iter().any(|(k, _)| *k == "reconnect"),
                "{kind:?} 缺少 reconnect"
            );
            // 没有头的时候不要塞空的 headers 选项
            assert!(
                !options.iter().any(|(k, _)| *k == "headers"),
                "{kind:?} 不该有空的 headers"
            );
        }
    }

    /// 请求头映射：UA/Referer 走专用选项，其余拼进 headers；代理只在 http(s) 生效
    #[test]
    fn http_options_map_headers_and_proxy() {
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("User-Agent".to_string(), "dyl/1.0".to_string());
        headers.insert("Referer".to_string(), "https://example.com/".to_string());
        headers.insert("Authorization".to_string(), "Bearer t".to_string());
        let opts = SourceOptions::new(Some(&headers), Some("http://127.0.0.1:7890")).unwrap();

        let http = open_options(SourceKind::Http, &opts);
        assert!(http
            .iter()
            .any(|(k, v)| *k == "user_agent" && v == "dyl/1.0"));
        assert!(http
            .iter()
            .any(|(k, v)| *k == "referer" && v == "https://example.com/"));
        assert!(http
            .iter()
            .any(|(k, v)| *k == "headers" && v == "Authorization: Bearer t"));
        assert!(http
            .iter()
            .any(|(k, v)| *k == "http_proxy" && v == "http://127.0.0.1:7890"));

        // 非 HTTP 来源：头与代理都没有意义，不能偷偷塞进 AVIO
        let remote = open_options(SourceKind::Remote, &opts);
        assert!(!remote.iter().any(|(k, _)| *k == "headers"));
        assert!(!remote.iter().any(|(k, _)| *k == "http_proxy"));
        assert!(!remote.iter().any(|(k, _)| *k == "user_agent"));
    }

    /// 走一遍自建的 avformat_open_input 路径：连接被拒绝要变成 demux 错误，
    /// 而不是 panic 或 file_not_found
    #[test]
    fn refused_http_port_reports_a_demux_error() {
        if !crate::capabilities::protocol_available("http") {
            return;
        }
        let mut d = FfmpegDemuxer::new();
        let err = d
            .open(
                "http://127.0.0.1:1/never.mp4",
                &TrackSelection::default(),
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err("nothing listens on port 1");
        assert!(matches!(err, DylError::Demux(_)), "{err}");
        assert!(err.to_string().contains("failed to open"), "{err}");
    }

    /// 已经置位的 shutdown 让打开立刻中断，日志里是可读的原因
    #[test]
    fn already_stopped_open_is_reported_as_interrupted() {
        if !crate::capabilities::protocol_available("http") {
            return;
        }
        let mut d = FfmpegDemuxer::new();
        let started = std::time::Instant::now();
        let err = d
            .open(
                "http://127.0.0.1:1/never.mp4",
                &TrackSelection::default(),
                Arc::new(AtomicBool::new(true)),
            )
            .expect_err("shutdown flag is already set");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "中断没有生效，耗时 {:?}",
            started.elapsed()
        );
        assert!(matches!(err, DylError::Demux(_)), "{err}");
    }

    #[test]
    fn test_demuxer_seek_not_ready() {
        let mut d = FfmpegDemuxer::new();
        let result = d.seek(1.0);
        assert!(result.is_err());
    }

    fn probe(index: usize, kind: TrackKind, default: bool) -> StreamProbe {
        StreamProbe {
            index,
            kind,
            codec_id: ffmpeg_next::codec::Id::AAC,
            default,
            language: None,
            title: None,
        }
    }

    fn probe_codec(index: usize, kind: TrackKind, codec_id: ffmpeg_next::codec::Id) -> StreamProbe {
        StreamProbe {
            index,
            kind,
            codec_id,
            default: false,
            language: None,
            title: None,
        }
    }

    /// 容器标了 default 的轨必须赢过容器顺序，否则多音轨文件会随机命中
    #[test]
    fn pick_prefers_default_track_over_container_order() {
        let probes = vec![
            probe(0, TrackKind::Audio, false),
            probe(1, TrackKind::Audio, true),
            probe(2, TrackKind::Audio, false),
        ];
        assert_eq!(pick(&probes, TrackKind::Audio, |_| true), Some(1));
    }

    #[test]
    fn pick_falls_back_to_first_track_without_default_flag() {
        let probes = vec![
            probe(0, TrackKind::Subtitle, false),
            probe(1, TrackKind::Subtitle, false),
        ];
        assert_eq!(pick(&probes, TrackKind::Subtitle, |_| true), Some(0));
        assert_eq!(pick(&[], TrackKind::Subtitle, |_| true), None);
    }

    /// accept 过滤掉的轨道即使带 default 也不能选（位图字幕选了也出不了字）
    #[test]
    fn pick_skips_rejected_tracks_even_when_default() {
        let probes = vec![
            probe(3, TrackKind::Subtitle, true),
            probe(4, TrackKind::Subtitle, false),
        ];
        assert_eq!(
            pick(&probes, TrackKind::Subtitle, |p| p.index != 3),
            Some(4)
        );
        assert_eq!(pick(&probes, TrackKind::Subtitle, |_| false), None);
    }

    /// 显式选轨就是切轨的入口：必须用调用方给的索引，不能重跑 default 优先
    #[test]
    fn resolve_track_honours_explicit_index_over_default_flag() {
        let probes = vec![
            probe(0, TrackKind::Audio, true),
            probe(1, TrackKind::Audio, false),
        ];
        assert_eq!(
            resolve_track(&probes, TrackKind::Audio, Some(1)).unwrap(),
            Some(1)
        );
        // 只有未指定时才回退自动选择
        assert_eq!(
            resolve_track(&probes, TrackKind::Audio, None).unwrap(),
            Some(probes[0].index)
        );
        assert_eq!(
            resolve_track(&probes, TrackKind::Video, None).unwrap(),
            None
        );
    }

    /// 指到别的类型的流是调用方的错，内核不能擅自改选一条
    #[test]
    fn resolve_track_rejects_wrong_kind_and_missing_stream() {
        let probes = vec![probe(0, TrackKind::Video, true)];
        let err = resolve_track(&probes, TrackKind::Audio, Some(0)).unwrap_err();
        assert!(matches!(err, DylError::InvalidArgument(_)), "{err}");
        assert!(err.to_string().contains("video"), "{err}");
        assert!(matches!(
            resolve_track(&probes, TrackKind::Audio, Some(7)).unwrap_err(),
            DylError::InvalidArgument(_)
        ));
    }

    /// 位图字幕可选（解码线程走位图路径）；未知字幕编码仍必须拒绝，
    /// 不能建一条静默不出字的管线。
    #[test]
    fn resolve_track_accepts_bitmap_subtitle_and_rejects_unknown() {
        let pgs = vec![probe_codec(
            0,
            TrackKind::Subtitle,
            ffmpeg_next::codec::Id::HDMV_PGS_SUBTITLE,
        )];
        assert_eq!(
            resolve_track(&pgs, TrackKind::Subtitle, Some(0)).unwrap(),
            Some(0)
        );

        let unknown = vec![probe(0, TrackKind::Subtitle, true)];
        let err = resolve_track(&unknown, TrackKind::Subtitle, Some(0)).unwrap_err();
        assert!(matches!(err, DylError::NotSupported(_)), "{err}");
        assert!(
            err.to_string().contains("supported subtitle format"),
            "{err}"
        );
    }

    /// 文本字幕（ASS/SSA/SRT）是唯一切得动的字幕轨
    #[test]
    fn resolve_track_accepts_text_subtitle_explicitly() {
        let probes = vec![
            probe_codec(2, TrackKind::Subtitle, ffmpeg_next::codec::Id::ASS),
            probe_codec(3, TrackKind::Subtitle, ffmpeg_next::codec::Id::SUBRIP),
        ];
        assert_eq!(
            resolve_track(&probes, TrackKind::Subtitle, Some(3)).unwrap(),
            Some(3)
        );
    }

    #[test]
    fn selected_kind_marks_only_chosen_streams() {
        assert_eq!(
            selected_kind(1, Some(1), Some(2), Some(3)),
            Some(TrackKind::Video)
        );
        assert_eq!(
            selected_kind(2, Some(1), Some(2), Some(3)),
            Some(TrackKind::Audio)
        );
        assert_eq!(
            selected_kind(3, Some(1), Some(2), Some(3)),
            Some(TrackKind::Subtitle)
        );
        assert_eq!(selected_kind(9, Some(1), Some(2), Some(3)), None);
        // 未选中的字幕流不能被误认成选中
        assert_eq!(selected_kind(3, Some(1), Some(2), None), None);
    }

    #[test]
    fn track_labels_match_snapshot_codec_strings() {
        assert_eq!(
            track_codec_label(
                TrackKind::Video,
                ffmpeg_next::codec::Id::from(ffmpeg_next::ffi::AVCodecID::AV_CODEC_ID_HEVC)
            ),
            "h265"
        );
        assert_eq!(
            track_codec_label(TrackKind::Audio, ffmpeg_next::codec::Id::AAC),
            "aac"
        );
        assert_eq!(
            track_codec_label(TrackKind::Subtitle, ffmpeg_next::codec::Id::ASS),
            "ass"
        );
    }

    /// 1000/1 是容器时基伪装成帧率的典型值；0/0 是「没探测到」。
    /// 两者都不能拿去驱动播放时钟，必须当作缺失。
    #[test]
    fn fps_sanity_rejects_timebase_artifacts() {
        assert_eq!(sane_fps(25, 1), Some(25.0));
        assert_eq!(sane_fps(30000, 1001), Some(30_000.0 / 1001.0));
        assert_eq!(sane_fps(24, 1), Some(24.0));
        assert_eq!(sane_fps(1000, 1), None, "1000/1 是时基，不是帧率");
        assert_eq!(sane_fps(0, 0), None);
        assert_eq!(sane_fps(0, 1), None);
        assert_eq!(sane_fps(-30, 1), None);
        assert_eq!(sane_fps(1, 1000), None, "0.001 fps 不可信");
    }
}
