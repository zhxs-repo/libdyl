use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{bounded, Sender};
use dyl_audio::{
    create_default_output, create_passthrough_output, passthrough_supported, AudioOutput,
    NullAudioOutput,
};
use dyl_core::contract::ErrorCode;
use dyl_core::{AudioInfo, AudioOutputMode, VideoInfo};
use dyl_ffmpeg::{
    AudioData, AudioDecoder, Demuxer, FfmpegAudioDecoder, FfmpegVideoDecoder, VideoDecoder,
};
use dyl_render::OutputSlot;
use dyl_subtitle::SubtitleEngine;
use parking_lot::Mutex;

use crate::avsync::AVSync;
use crate::decode::{audio_decode_loop, video_decode_loop};
use crate::demux::demux_loop;
use crate::event::{PipelineEvent, PipelineEventMsg};
use crate::output::{audio_output_loop, render_loop};
use crate::seek::Stamped;
use crate::subtitle::subtitle_decode_loop;

/// Seek 请求
pub struct SeekRequest {
    pub target: f64,
    pub from: f64,
    /// 引擎分配的不透明标记：SeekApplied/SeekFailed 原样带回，
    /// 合并 seek 时用于丢弃已被新请求覆盖的旧结局
    pub tag: u64,
    /// `true` = 精确 seek：解到目标并丢弃 pre-roll；
    /// `false` = 关键帧 seek：停在目标前最近的关键帧并完整播放
    pub exact: bool,
}

/// 看门狗预算 · 输入停滞（本地来源）
pub(crate) const INPUT_STALL_TIMEOUT: Duration = Duration::from_secs(2);

/// 看门狗预算 · 输入停滞（网络来源）
///
/// http 读包要经过 CDN、TLS 和 TCP 重连，缓冲几秒是常态；用本地的 2s
/// 会把一次正常抖动误判成卡死并终止播放。读取本身有 `rw_timeout` 兜底，
/// 这里放宽不会让真正的断网一直挂着不报。
pub(crate) const NETWORK_INPUT_STALL_TIMEOUT: Duration = Duration::from_secs(20);

/// 按来源挑输入停滞预算
pub(crate) fn input_stall_grace(url: &str) -> Duration {
    if dyl_ffmpeg::source::is_network_url(url) {
        NETWORK_INPUT_STALL_TIMEOUT
    } else {
        INPUT_STALL_TIMEOUT
    }
}

/// Pipeline — 管理所有播放线程和共享状态
pub struct Pipeline {
    pub avsync: Arc<AVSync>,
    pub seek_request: Arc<Mutex<Option<SeekRequest>>>,
    pub seek_generation: Arc<AtomicU64>,
    pub position_us: Arc<AtomicU64>,
    /// 最近一次 seek 的目标（微秒）；`0` 表示不丢 pre-roll（keyframe seek）
    ///
    /// exact seek 从目标之前的关键帧解起，解码器会吐出目标之前的 pre-roll。
    /// 呈现端据此丢弃这些帧/采样，否则画面会先跳回关键帧、进度条往回拽，
    /// 声音也会先响一段本不该播的内容。
    pub seek_target_us: Arc<AtomicU64>,
    pub duration_us: Arc<AtomicU64>,
    pub demux_complete: Arc<AtomicBool>,
    /// 已跑到自然结尾（render_loop 判定 EOF 后置位）
    ///
    /// 与 `shutdown` 分开：shutdown 是外部要求停，ended 是自己播完了。
    /// 播完之后所有工作线程都退出了，seek 请求没有消费者。
    pub ended: Arc<AtomicBool>,
    /// demux 读出的包总数 — 看门狗的"上游还在动"心跳
    ///
    /// 解码线程只看自己收不到数据，分不清是"这条流恰好没数据了"还是"上游
    /// read_packet 卡死了"。计数不变且自己也无进展才算真卡死。
    pub demux_progress: Arc<AtomicU64>,
    pub shutdown: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    /// 输入停滞看门狗的预算；`start` 按 URL 是本地还是网络选值
    pub(crate) input_stall_timeout: Duration,
    /// 渲染线程已交出第一个视频帧 — 音频输出等它再启动设备，起播音画对齐
    first_frame_ready: Arc<AtomicBool>,
    pub volume: Arc<AtomicU32>,
    pub muted: Arc<AtomicBool>,
    /// 播放速率（存储为 speed×1000 的定点数；1000 = 1.0x）
    pub speed: Arc<AtomicU32>,
    /// 变速序号：每次 set_speed +1，音频输出据此 flush 掉按旧速率重采样的缓冲
    pub speed_generation: Arc<AtomicU64>,
    /// 本次会话实际启用的音频输出模式（探测后写入，供引擎快照上报）
    audio_mode: Arc<Mutex<AudioOutputMode>>,
    pub event_tx: Sender<PipelineEventMsg>,
    /// 本次播放会话标识：引擎据此丢弃重载后迟到的旧管线事件
    pub session: u64,
    /// 诊断日志路由标识：`0` 表示不参与 MCP 会话隔离
    trace_id: u64,
    /// 本次管线当前实际启用的硬件设备名；`None` = 软解
    ///
    /// 共享是因为解码线程可能在运行中回退软解（`DecoderNotice`），引擎据此
    /// 把快照 `decode.backend` 从 hardware 改成 software
    decode_device: Arc<Mutex<Option<String>>>,
    /// v2 GPU 纹理导入失败标志 — 渲染线程设置，解码线程检查。
    /// 一旦 `texture_from_raw` 失败就置位，解码线程检测后清除 `hw_v2` 回退 v1。
    pub(crate) gpu_texture_disabled: Arc<AtomicBool>,
    /// v2 零拷贝路径当前是否生效 — 快照 `decode.backend` 用
    decode_is_zero_copy: Arc<AtomicBool>,
    thread_handles: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
}

impl Pipeline {
    pub fn new(event_tx: Sender<PipelineEventMsg>, session: u64) -> Self {
        Self::new_with_trace_id(event_tx, session, 0)
    }

    pub fn new_with_trace_id(
        event_tx: Sender<PipelineEventMsg>,
        session: u64,
        trace_id: u64,
    ) -> Self {
        let seek_generation = Arc::new(AtomicU64::new(0));
        let paused = Arc::new(AtomicBool::new(false));
        let avsync = Arc::new(AVSync::new());
        // 主时钟门控要实时观察播放状态与 seek generation
        avsync.set_clock_context(paused.clone(), seek_generation.clone());
        Self {
            avsync,
            seek_request: Arc::new(Mutex::new(None)),
            seek_generation,
            position_us: Arc::new(AtomicU64::new(0)),
            seek_target_us: Arc::new(AtomicU64::new(0)),
            duration_us: Arc::new(AtomicU64::new(0)),
            demux_complete: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(AtomicBool::new(false)),
            demux_progress: Arc::new(AtomicU64::new(0)),
            shutdown: Arc::new(AtomicBool::new(false)),
            paused,
            input_stall_timeout: INPUT_STALL_TIMEOUT,
            first_frame_ready: Arc::new(AtomicBool::new(false)),
            volume: Arc::new(AtomicU32::new(100)),
            muted: Arc::new(AtomicBool::new(false)),
            speed: Arc::new(AtomicU32::new(1000)),
            speed_generation: Arc::new(AtomicU64::new(0)),
            audio_mode: Arc::new(Mutex::new(AudioOutputMode::Pcm)),
            event_tx,
            session,
            trace_id,
            decode_device: Arc::new(Mutex::new(None)),
            gpu_texture_disabled: Arc::new(AtomicBool::new(false)),
            decode_is_zero_copy: Arc::new(AtomicBool::new(false)),
            thread_handles: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 渲染线程已交出第一个视频帧
    ///
    /// 音频设备若先启动，音频主时钟会跑到首帧之前，视频只能丢帧追赶 —
    /// 起播的前两秒就是这样跳过去的。音频输出等这个标志再写设备。
    pub fn first_frame_ready(&self) -> bool {
        self.first_frame_ready.load(Ordering::Acquire)
    }

    pub fn mark_first_frame_ready(&self) {
        self.first_frame_ready.store(true, Ordering::Release);
    }

    /// 本次管线当前实际启用的硬件设备名；`None` = 软解（或没有视频轨）
    pub fn decode_device(&self) -> Option<String> {
        self.decode_device.lock().clone()
    }

    /// 解码后端变化（运行中回退软解）时更新
    pub fn set_decode_device(&self, device: Option<String>) {
        *self.decode_device.lock() = device;
    }

    /// 本次会话实际启用的音频输出模式（直通设备探测后可能回退 PCM）
    pub fn audio_mode(&self) -> AudioOutputMode {
        *self.audio_mode.lock()
    }

    /// v2 零拷贝路径是否当前生效
    pub fn decode_is_zero_copy(&self) -> bool {
        self.decode_is_zero_copy.load(Ordering::Acquire)
    }

    /// v2 GPU 纹理导入失败标志的共享句柄。
    ///
    /// 引擎在 `attach_surface` 时把它传给新 `ExternalRenderer`，使 reattach 后
    /// 新渲染线程仍能把导入失败通知解码线程。
    pub fn gpu_texture_disabled_flag(&self) -> Arc<AtomicBool> {
        self.gpu_texture_disabled.clone()
    }

    /// 设置 v2 零拷贝标志
    pub(crate) fn set_decode_is_zero_copy(&self, value: bool) {
        self.decode_is_zero_copy.store(value, Ordering::Release);
    }

    /// 向引擎报告内部事件
    pub fn emit(&self, event: PipelineEvent) {
        let _ = self.event_tx.send(PipelineEventMsg {
            session: self.session,
            event,
        });
    }

    /// 获取当前播放位置（秒）
    pub fn current_position_secs(&self) -> f64 {
        self.position_us.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    /// 最近一次 seek 的目标（秒）；0 表示尚未 seek
    pub fn seek_target_secs(&self) -> f64 {
        self.seek_target_us.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    /// 获取总时长（秒）
    pub fn duration_secs(&self) -> f64 {
        self.duration_us.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    /// 暂停 pipeline
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        tracing::info!("pipeline: paused");
    }

    /// 恢复 pipeline
    pub fn resume(&self) {
        let current_pos = self.current_position_secs();
        self.avsync.reset(current_pos);
        self.paused.store(false, Ordering::Release);
        tracing::info!("pipeline: resumed at {:.3}s", current_pos);
    }

    /// 检查是否暂停
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// 设置音量 (0-100)
    pub fn set_volume(&self, vol: u8) {
        self.volume.store(vol as u32, Ordering::Relaxed);
    }

    /// 获取音量 (0-100)
    pub fn get_volume(&self) -> u32 {
        self.volume.load(Ordering::Relaxed)
    }

    /// 设置静音开关（不影响已存的音量值，取消静音即回到原音量）
    pub fn set_mute(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// 当前是否静音
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// 设置播放速率（0.25–4.0）
    ///
    /// 三件事必须一起做：挂钟按旧速率结算重锚（否则位置瞬间回跳）、写入新速率、
    /// 推进变速序号让音频输出 flush 掉按旧速率重采样的缓冲。
    pub fn set_speed(&self, speed: f64) {
        let speed = if speed.is_finite() {
            speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        let milli = (speed * 1000.0).round() as u32;
        self.avsync.reanchor_speed(milli);
        self.speed.store(milli, Ordering::Relaxed);
        self.speed_generation.fetch_add(1, Ordering::Release);
    }

    /// 设置音频延迟（毫秒，正数推迟、负数提前）
    pub fn set_audio_delay(&self, delay_ms: i64) {
        self.avsync.set_audio_delay(delay_ms);
    }

    /// 设置 AV 同步参数
    pub fn set_sync_config(&self, config: &dyl_core::contract::SyncConfig) {
        self.avsync.set_sync_config(config);
    }

    /// 实际送给他音频输出的增益：静音时为 0，否则为音量的 0.0-1.0 形式
    pub fn effective_volume(&self) -> f32 {
        if self.is_muted() {
            0.0
        } else {
            self.get_volume() as f32 / 100.0
        }
    }

    /// 启动 pipeline — 创建 demux/decode/render/audio/subtitle 线程
    ///
    /// 接受已打开的 demuxer，避免重复打开文件。
    /// `subtitle_engine` 用于内嵌字幕流的解码和渲染。
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        url: &str,
        mut demuxer: Box<dyn Demuxer>,
        output: Arc<OutputSlot>,
        duration_secs: f64,
        video_info: Option<VideoInfo>,
        audio_info: Option<AudioInfo>,
        subtitle_engine: Option<Arc<Mutex<SubtitleEngine>>>,
        decode_policy: dyl_ffmpeg::hwaccel::Policy,
        gpu_device: Option<dyl_ffmpeg::GpuDeviceHandle>,
    ) -> dyl_core::Result<()> {
        tracing::info!(
            "Pipeline::start: url={}, duration={:.2}s",
            url,
            duration_secs
        );

        // 设置 duration
        self.duration_us
            .store((duration_secs * 1_000_000.0) as u64, Ordering::Release);

        // 网络来源的缓冲/重连不该触发本地的 2s 停滞判定
        self.input_stall_timeout = input_stall_grace(url);

        // 重置状态
        output.clear_last_cpu_frame();
        self.shutdown.store(false, Ordering::Release);
        self.demux_complete.store(false, Ordering::Release);
        self.demux_progress.store(0, Ordering::Release);
        self.seek_generation.store(0, Ordering::Release);
        self.position_us.store(0, Ordering::Release);
        self.seek_target_us.store(0, Ordering::Release);
        self.ended.store(false, Ordering::Release);
        self.speed_generation.store(0, Ordering::Release);
        self.first_frame_ready.store(false, Ordering::Release);
        self.set_decode_device(None);
        // 主时钟按新文件从零开始：AVSync 与本 pipeline 同生命周期，但 start 可能
        // 被同一实例再次调用，不重置就会拿着上一个文件的锚点与已接受的音频读数
        self.avsync.reset(0.0);

        let info = demuxer
            .info()
            .cloned()
            .ok_or_else(|| dyl_core::DylError::Demux("no media info".into()))?;

        // 获取 codec contexts
        let video_codec_ctx = demuxer.take_video_codec_context();
        let audio_codec_ctx = demuxer.take_audio_codec_context();
        let subtitle_codec_ctx = demuxer.take_subtitle_codec_context();
        let bitmap_decoder = match info.subtitle_codec_id {
            Some(codec) if codec.is_bitmap() => {
                let ctx = subtitle_codec_ctx.ok_or_else(|| {
                    dyl_core::DylError::Pipeline(
                        "bitmap subtitle stream has no codec context".into(),
                    )
                })?;
                let canvas = if info.subtitle_width > 0 && info.subtitle_height > 0 {
                    (info.subtitle_width, info.subtitle_height)
                } else {
                    (info.display_width, info.display_height)
                };
                Some(dyl_ffmpeg::open_bitmap_subtitle_decoder(ctx, canvas)?)
            }
            _ => None,
        };
        let has_video = video_codec_ctx.is_some() || video_info.is_some();
        let has_subtitle = info.subtitle_stream_index.is_some() && subtitle_engine.is_some();

        // 新管线从 0 开始喂字幕；上一位置的位图 cue 不能留到这一次播放。
        if let Some(engine) = subtitle_engine.as_ref() {
            engine.lock().clear_bitmap_cues();
        }

        // 内嵌字体附件（MKV Attachment）先装进字幕字体索引，再开始喂字幕包：
        // ASS 的 `Fontname` 可能在第一条字幕出现时就要求这个 face。即使当前没有
        // 选中内嵌字幕轨，也要装——外挂 ASS 同样可能引用字体组的字体。
        let embedded_fonts = demuxer.take_embedded_fonts();
        if let Some(engine) = subtitle_engine.as_ref() {
            if !embedded_fonts.is_empty() {
                let mut engine = engine.lock();
                for font in embedded_fonts {
                    engine.register_embedded_font(&font.name, font.data);
                }
            }
        }

        // 创建 channels
        // 载荷带 seek generation：seek 后在途的旧 generation 数据由消费端直接丢弃，
        // 无需排空通道也无法把旧位置的画面/声音播出来
        let (video_pkt_tx, video_pkt_rx) = bounded::<Stamped<dyl_ffmpeg::Packet>>(512);
        let (audio_pkt_tx, audio_pkt_rx) = bounded::<Stamped<dyl_ffmpeg::Packet>>(1024);
        let (video_frame_tx, video_frame_rx) = bounded::<Stamped<Arc<dyl_ffmpeg::VideoFrame>>>(32);
        let (audio_frame_tx, audio_frame_rx) = bounded::<Stamped<AudioData>>(64);

        // 字幕 packet channel（仅在有内嵌字幕时创建）
        let (subtitle_pkt_tx, subtitle_pkt_rx) = if has_subtitle {
            let (tx, rx) = bounded::<Stamped<dyl_ffmpeg::Packet>>(256);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        // 构建线程共享的 Pipeline 引用
        // thread_handles 通过 Arc<Mutex<Vec>> 共享，stop() 可从 &self 调用
        let pipeline = Arc::new(Pipeline {
            avsync: self.avsync.clone(),
            seek_request: self.seek_request.clone(),
            seek_generation: self.seek_generation.clone(),
            position_us: self.position_us.clone(),
            seek_target_us: self.seek_target_us.clone(),
            duration_us: self.duration_us.clone(),
            demux_complete: self.demux_complete.clone(),
            ended: self.ended.clone(),
            demux_progress: self.demux_progress.clone(),
            shutdown: self.shutdown.clone(),
            paused: self.paused.clone(),
            input_stall_timeout: self.input_stall_timeout,
            first_frame_ready: self.first_frame_ready.clone(),
            volume: self.volume.clone(),
            muted: self.muted.clone(),
            speed: self.speed.clone(),
            speed_generation: self.speed_generation.clone(),
            audio_mode: self.audio_mode.clone(),
            event_tx: self.event_tx.clone(),
            session: self.session,
            trace_id: self.trace_id,
            // 解码线程在运行中回退软解时要改这里，引擎 publish 时读到新后端
            decode_device: self.decode_device.clone(),
            gpu_texture_disabled: self.gpu_texture_disabled.clone(),
            decode_is_zero_copy: self.decode_is_zero_copy.clone(),
            thread_handles: self.thread_handles.clone(),
        });

        // 将 GPU 纹理导入失败标志传递给渲染线程（通过 OutputSlot → ExternalRenderer）
        output.set_gpu_texture_disabled_flag(self.gpu_texture_disabled.clone());

        // 1. Demux 线程
        let p = pipeline.clone();
        let reporter = pipeline.clone();
        let h = std::thread::Builder::new()
            .name(format!("dyl-demux-{}", self.trace_id))
            .spawn(move || {
                Self::run_thread(|| {
                    demux_loop(p, demuxer, video_pkt_tx, audio_pkt_tx, subtitle_pkt_tx)
                })
                .unwrap_or_else(|e| reporter.report_failure("demux thread", &e));
            })
            .map_err(|e| dyl_core::DylError::Internal(format!("spawn demux: {e}")))?;
        self.thread_handles.lock().push(h);

        // 2. Video decode 线程
        if has_video {
            let hw_v2 = if matches!(decode_policy, dyl_ffmpeg::hwaccel::Policy::ZeroCopy) {
                gpu_device.and_then(|dev| {
                    dyl_ffmpeg::HwDeviceV2::from_gpu_device(dev)
                        .map(Some)
                        .map_err(|e| {
                            tracing::warn!("HwDeviceV2 创建失败，回退 v1: {e}");
                        })
                        .ok()
                        .flatten()
                })
            } else {
                None
            };
            // 方向要在第一帧之前就位：解码器用它算显示宽高，渲染器靠它摆画面。
            // 流级缺失时解码器还会再看帧侧 display matrix。
            let decoder = if let Some(ctx) = video_codec_ctx {
                FfmpegVideoDecoder::with_policy(ctx, decode_policy, hw_v2)?
                    .with_orientation(info.orientation)
            } else {
                FfmpegVideoDecoder::new().with_orientation(info.orientation)
            };
            self.set_decode_is_zero_copy(decoder.is_zero_copy());
            self.set_decode_device(decoder.hardware_device());
            let video_decoder: Box<dyn VideoDecoder> = Box::new(decoder);
            let p = pipeline.clone();
            let reporter = pipeline.clone();
            let h = std::thread::Builder::new()
                .name(format!("dyl-vdecode-{}", self.trace_id))
                .spawn(move || {
                    Self::run_thread(|| {
                        video_decode_loop(p, video_decoder, video_pkt_rx, video_frame_tx)
                    })
                    .unwrap_or_else(|e| reporter.report_failure("video decode thread", &e));
                })
                .map_err(|e| dyl_core::DylError::Internal(format!("spawn vdecode: {e}")))?;
            self.thread_handles.lock().push(h);
        }

        // 输出模式：只在设备真的接受 IEC 61937 子格式时才走直通；
        // 否则必须明确告警并回退 PCM，不能静默把压缩流交给 PCM 后端。
        // 必须在启动解码线程之前完成探测与 init —— 直通时解码线程会旁路。
        let (rate, channels) = match audio_info.as_ref() {
            Some(ai) => (ai.sample_rate, ai.channels),
            None => (info.sample_rate, info.channels),
        };
        let supported_codec = info
            .audio_codec_id
            .and_then(|codec| codec.passthrough_codec())
            .filter(|codec| passthrough_supported(*codec));
        let (audio_mode, mut audio_output): (AudioOutputMode, Box<dyn AudioOutput>) =
            match supported_codec {
                Some(codec) => {
                    let mut out = create_passthrough_output(codec);
                    let format = dyl_core::AudioFormat::with_mode(
                        rate,
                        channels,
                        info.audio_channel_layout.clone(),
                        AudioOutputMode::Passthrough(codec),
                    );
                    match out.init(&format) {
                        Ok(()) => (AudioOutputMode::Passthrough(codec), out),
                        Err(e) => {
                            tracing::warn!(
                                "{} passthrough init failed ({e}); falling back to PCM",
                                codec.as_str()
                            );
                            let mut pcm = create_default_output();
                            let pcm_format = dyl_core::AudioFormat::new(
                                rate,
                                channels,
                                info.audio_channel_layout.clone(),
                            );
                            let out: Box<dyn AudioOutput> = if let Err(e) = pcm.init(&pcm_format) {
                                tracing::warn!("audio init failed ({e}); using NullAudioOutput");
                                Box::new(NullAudioOutput::new())
                            } else {
                                pcm
                            };
                            (AudioOutputMode::Pcm, out)
                        }
                    }
                }
                None => {
                    if let Some(codec) = info.audio_codec_id.and_then(|c| c.passthrough_codec()) {
                        tracing::warn!(
                            "{} passthrough unsupported on this device; falling back to PCM",
                            codec.as_str()
                        );
                    }
                    let mut out = create_default_output();
                    let format = dyl_core::AudioFormat::new(
                        rate,
                        channels,
                        info.audio_channel_layout.clone(),
                    );
                    let out: Box<dyn AudioOutput> = if let Err(e) = out.init(&format) {
                        tracing::warn!("audio init failed ({e}); using NullAudioOutput");
                        Box::new(NullAudioOutput::new())
                    } else {
                        out
                    };
                    (AudioOutputMode::Pcm, out)
                }
            };
        *self.audio_mode.lock() = audio_mode;

        // 3. Audio decode 线程
        if audio_codec_ctx.is_some() || audio_info.is_some() {
            let audio_decoder: Box<dyn AudioDecoder> = if let Some(ctx) = audio_codec_ctx {
                Box::new(FfmpegAudioDecoder::from_stream_context(ctx)?)
            } else {
                Box::new(FfmpegAudioDecoder::new())
            };
            let p = pipeline.clone();
            let reporter = pipeline.clone();
            let h = std::thread::Builder::new()
                .name(format!("dyl-adecode-{}", self.trace_id))
                .spawn(move || {
                    Self::run_thread(|| {
                        audio_decode_loop(
                            p,
                            audio_decoder,
                            audio_pkt_rx,
                            audio_frame_tx,
                            audio_mode,
                        )
                    })
                    .unwrap_or_else(|e| reporter.report_failure("audio decode thread", &e));
                })
                .map_err(|e| dyl_core::DylError::Internal(format!("spawn adecode: {e}")))?;
            self.thread_handles.lock().push(h);
        }

        // 4. Render 线程
        {
            let p = pipeline.clone();
            let reporter = pipeline.clone();
            let output = output.clone();
            let h = std::thread::Builder::new()
                .name(format!("dyl-render-{}", self.trace_id))
                .spawn(move || {
                    Self::run_thread(|| {
                        render_loop(p, output, video_frame_rx, duration_secs, has_video)
                    })
                    .unwrap_or_else(|e| reporter.report_failure("render thread", &e));
                })
                .map_err(|e| dyl_core::DylError::Internal(format!("spawn render: {e}")))?;
            self.thread_handles.lock().push(h);
        }

        // 5. Audio output 线程
        {
            tracing::info!(
                "Pipeline::start: audio output initialized ({:?}), spawning thread...",
                audio_mode
            );
            audio_output.set_speed_arc(self.speed.clone());
            self.avsync.set_audio_clock(audio_output.clock());
            self.avsync.set_speed_arc(self.speed.clone());
            let p = pipeline.clone();
            let reporter = pipeline.clone();
            let h = std::thread::Builder::new()
                .name(format!("dyl-audio-{}", self.trace_id))
                .spawn(move || {
                    tracing::info!("audio thread closure entered");
                    Self::run_thread(|| {
                        audio_output_loop(p, audio_output, audio_frame_rx, has_video, audio_mode)
                    })
                    .unwrap_or_else(|e| reporter.report_failure("audio output thread", &e));
                })
                .map_err(|e| dyl_core::DylError::Internal(format!("spawn audio: {e}")))?;
            self.thread_handles.lock().push(h);
            tracing::info!("Pipeline::start: audio thread spawned");
        }

        // 6. Subtitle decode 线程（仅在有内嵌字幕时启动）
        if let (Some(subtitle_pkt_rx), Some(sub_engine)) = (subtitle_pkt_rx, subtitle_engine) {
            // 内封 ASS/SSA 的样式表与 PlayRes 在字幕流的 CodecPrivate（脚本头）里，
            // 事件本身由解码线程逐包喂入。不先装样式，自建渲染器只能落回 config
            // 默认值 —— 字号、颜色、描边、边距就不是字幕作者设定的那套。
            if let Some(script) = info.subtitle_script.as_deref() {
                sub_engine.lock().apply_embedded_script(script);
            }
            let codec = info.subtitle_codec_id;
            let p = pipeline.clone();
            let reporter = pipeline.clone();
            let h = std::thread::Builder::new()
                .name(format!("dyl-subtitle-{}", self.trace_id))
                .spawn(move || {
                    Self::run_thread(|| {
                        subtitle_decode_loop(p, subtitle_pkt_rx, sub_engine, codec, bitmap_decoder)
                    })
                    .unwrap_or_else(|e| reporter.report_failure("subtitle thread", &e));
                })
                .map_err(|e| dyl_core::DylError::Internal(format!("spawn subtitle: {e}")))?;
            self.thread_handles.lock().push(h);
            tracing::info!("Pipeline::start: subtitle thread spawned");
        }

        tracing::info!(
            "Pipeline started: {} threads",
            self.thread_handles.lock().len()
        );
        Ok(())
    }

    /// 仅置位 shutdown 标志，不 join 线程
    ///
    /// 供 FFI 层使用：position reporter 等后台线程依赖 shutdown 退出，必须在
    /// join 它们之前发出信号，否则 join 会永久阻塞（stop() 内部才置位就太晚了）。
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    /// 停止 pipeline — 设置 shutdown 标志并等待所有线程退出
    ///
    /// 可通过 `&self` 调用，因为 thread_handles 通过 `Arc<Mutex<Vec>>` 共享。
    pub fn stop(&self) {
        tracing::info!("Pipeline::stop");
        self.request_shutdown();

        // 取出 thread handles 并逐一 join
        let handles: Vec<_> = self.thread_handles.lock().drain(..).collect();
        for handle in handles {
            let _ = handle.join();
        }
        tracing::info!("Pipeline::stop: all threads joined");
    }

    /// 线程运行包装器 — 捕获 panic
    fn run_thread<F>(f: F) -> dyl_core::Result<()>
    where
        F: FnOnce() -> dyl_core::Result<()>,
    {
        match std::panic::catch_unwind(AssertUnwindSafe(f)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(panic_payload) => {
                let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                    s.to_string()
                } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                tracing::error!("thread panic: {}", msg);
                Err(dyl_core::DylError::Internal(format!(
                    "thread panic: {}",
                    msg
                )))
            }
        }
    }

    /// 工作线程失败上报
    ///
    /// 只写日志的话，前端看到的状态还停在 `Playing`，画面却早已静止；错误必须
    /// 作为事件出去，GUI 才能显示错误界面并把状态收敛到 `Error`。
    fn report_failure(&self, stage: &str, e: &dyl_core::DylError) {
        tracing::error!("{stage} error: {e}");
        self.emit(PipelineEvent::Error {
            code: ErrorCode::from(e),
            message: format!("{stage}: {e}"),
        });
    }

    /// 看门狗上报：某级流水线在较长时间内毫无进展
    ///
    /// 卡死在 GUI 上的表现只是"画面静止"：线程还活着、状态还是 `Playing`、命令
    /// 也都返回成功。停滞必须自己成为错误事件，否则前端只能永远等下去。
    pub(crate) fn report_stall(&self, stage: &str, stalled: std::time::Duration) {
        let message = format!("{stage}: stalled for {:.1}s", stalled.as_secs_f64());
        tracing::error!("watchdog: {message}");
        self.emit(PipelineEvent::Error {
            code: ErrorCode::Pipeline,
            message,
        });
    }

    /// Pipeline 内部诊断快照 — 供调试工具（MCP inspect）读取
    pub fn inspect(&self) -> PipelineDiag {
        PipelineDiag {
            seek_generation: self.seek_generation.load(Ordering::Acquire),
            demux_progress: self.demux_progress.load(Ordering::Acquire),
            first_frame_ready: self.first_frame_ready.load(Ordering::Acquire),
            ended: self.ended.load(Ordering::Acquire),
            demux_complete: self.demux_complete.load(Ordering::Acquire),
            speed: self.speed.load(Ordering::Relaxed) as f64 / 1000.0,
            speed_generation: self.speed_generation.load(Ordering::Acquire),
            decode_device: self.decode_device.lock().clone(),
            session: self.session,
        }
    }
}

/// Pipeline 内部诊断快照
#[derive(Debug, Clone, serde::Serialize)]
pub struct PipelineDiag {
    pub seek_generation: u64,
    pub demux_progress: u64,
    pub first_frame_ready: bool,
    pub ended: bool,
    pub demux_complete: bool,
    pub speed: f64,
    pub speed_generation: u64,
    pub decode_device: Option<String>,
    pub session: u64,
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // stop() 已经是 &self 方法，直接调用
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pipeline() -> Pipeline {
        let (tx, _rx) = crossbeam_channel::bounded(64);
        Pipeline::new(tx, 0)
    }

    /// 线程失败必须成为事件：日志只给开发者，前端需要能看见
    #[test]
    fn report_failure_emits_error_event() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let p = Pipeline::new(tx, 7);
        p.report_failure(
            "video decode thread",
            &dyl_core::DylError::Decode("boom".into()),
        );
        match rx.recv().expect("必须发出一个事件") {
            PipelineEventMsg {
                session: 7,
                event: PipelineEvent::Error { code, message },
            } => {
                assert_eq!(code, ErrorCode::Decode);
                assert!(message.contains("video decode thread"), "{message}");
                assert!(message.contains("boom"), "{message}");
            }
            other => panic!("期望 Error 事件，got {other:?}"),
        }
    }

    /// 看门狗上报：停滞同样要成为可见的错误事件
    #[test]
    fn report_stall_emits_pipeline_error_event() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let p = Pipeline::new(tx, 0);
        p.report_stall("video decode", std::time::Duration::from_millis(2_100));
        match rx.recv().expect("必须发出一个事件") {
            PipelineEventMsg {
                event: PipelineEvent::Error { code, message },
                ..
            } => {
                assert_eq!(code, ErrorCode::Pipeline);
                assert!(message.contains("video decode"), "{message}");
                assert!(message.contains("2.1"), "{message}");
            }
            other => panic!("期望 Error 事件，got {other:?}"),
        }
    }

    #[test]
    fn test_new_pipeline_defaults() {
        let p = make_pipeline();
        assert!((p.current_position_secs() - 0.0).abs() < f64::EPSILON);
        assert!((p.duration_secs() - 0.0).abs() < f64::EPSILON);
        assert!(!p.is_paused());
        assert_eq!(p.get_volume(), 100);
        assert!(!p.is_muted());
        assert!((p.effective_volume() - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_set_mute_keeps_volume() {
        let p = make_pipeline();
        p.set_volume(60);
        p.set_mute(true);
        assert!(p.is_muted());
        assert_eq!(p.get_volume(), 60);
        assert_eq!(p.effective_volume(), 0.0);

        p.set_mute(false);
        assert!(!p.is_muted());
        assert!((p.effective_volume() - 0.6).abs() < f32::EPSILON);
    }

    #[test]
    fn test_pause_resume() {
        let p = make_pipeline();
        assert!(!p.is_paused());

        p.pause();
        assert!(p.is_paused());

        p.resume();
        assert!(!p.is_paused());
    }

    #[test]
    fn test_set_volume() {
        let p = make_pipeline();
        p.set_volume(50);
        assert_eq!(p.get_volume(), 50);

        p.set_volume(0);
        assert_eq!(p.get_volume(), 0);

        p.set_volume(100);
        assert_eq!(p.get_volume(), 100);
    }

    #[test]
    fn test_position_tracking() {
        let p = make_pipeline();
        // 模拟位置更新 (5秒 = 5_000_000 微秒)
        p.position_us.store(5_000_000, Ordering::Release);
        assert!((p.current_position_secs() - 5.0).abs() < 0.001);
    }

    #[test]
    fn test_duration_tracking() {
        let p = make_pipeline();
        // 模拟时长 (120秒 = 120_000_000 微秒)
        p.duration_us.store(120_000_000, Ordering::Release);
        assert!((p.duration_secs() - 120.0).abs() < 0.001);
    }

    #[test]
    fn test_seek_request() {
        let p = make_pipeline();
        assert!(p.seek_request.lock().is_none());

        *p.seek_request.lock() = Some(SeekRequest {
            target: 30.0,
            from: 10.0,
            tag: 7,
            exact: true,
        });
        let req = p.seek_request.lock().take();
        let req = req.expect("seek request must be stored");
        assert!((req.target - 30.0).abs() < f64::EPSILON);
        assert_eq!(req.tag, 7);
    }

    #[test]
    fn test_seek_generation() {
        let p = make_pipeline();
        assert_eq!(p.seek_generation.load(Ordering::Acquire), 0);

        p.seek_generation.fetch_add(1, Ordering::Release);
        assert_eq!(p.seek_generation.load(Ordering::Acquire), 1);

        p.seek_generation.fetch_add(1, Ordering::Release);
        assert_eq!(p.seek_generation.load(Ordering::Acquire), 2);
    }

    #[test]
    fn test_shutdown_flag() {
        let p = make_pipeline();
        assert!(!p.shutdown.load(Ordering::Acquire));

        p.shutdown.store(true, Ordering::Release);
        assert!(p.shutdown.load(Ordering::Acquire));
    }

    #[test]
    fn test_stop_with_no_threads() {
        // 没有线程的 pipeline 调用 stop 不应 panic
        let p = make_pipeline();
        p.stop();
    }

    #[test]
    fn test_resume_resets_avsync() {
        let p = make_pipeline();
        p.position_us.store(10_000_000, Ordering::Release); // 10s
        p.resume(); // 应重置 avsync 到当前位置
                    // resume 后 is_paused 应为 false
        assert!(!p.is_paused());
    }
}
