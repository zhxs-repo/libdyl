use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver, Sender};
use dyl_audio::{
    create_default_output, create_passthrough_output, passthrough_supported, AudioOutput,
    NullAudioOutput,
};
use dyl_core::contract::ErrorCode;
use dyl_core::{AudioFormat, AudioInfo, AudioOutputMode, VideoInfo};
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
    /// 串行化 seek 状态发布与最终帧/采样提交，消除“检查后、提交前”的竞态。
    pub(crate) seek_commit: Arc<Mutex<()>>,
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
    /// 已有工作线程报告致命错误；渲染线程不得再竞争发布正常 EOF。
    pub(crate) failure_reported: Arc<AtomicBool>,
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

/// 已在 worker 线程完成 I/O、解码器和音频设备初始化，但尚未启动的管线。
///
/// 只有控制线程确认 generation/request_id 仍有效后才能调用 [`PreparedPipeline::start`]。
pub struct PreparedPipeline {
    pipeline: Pipeline,
    url: String,
    duration_secs: f64,
    has_video: bool,
    demuxer: Box<dyn Demuxer>,
    video_decoder: Option<Box<dyn VideoDecoder>>,
    audio_decoder: Option<Box<dyn AudioDecoder>>,
    audio_output: Box<dyn AudioOutput>,
    audio_mode: AudioOutputMode,
    video_pkt_tx: Sender<Stamped<dyl_ffmpeg::Packet>>,
    audio_pkt_tx: Sender<Stamped<dyl_ffmpeg::Packet>>,
    video_pkt_rx: Receiver<Stamped<dyl_ffmpeg::Packet>>,
    audio_pkt_rx: Receiver<Stamped<dyl_ffmpeg::Packet>>,
    video_frame_tx: Sender<Stamped<Arc<dyl_ffmpeg::VideoFrame>>>,
    video_frame_rx: Receiver<Stamped<Arc<dyl_ffmpeg::VideoFrame>>>,
    audio_frame_tx: Sender<Stamped<AudioData>>,
    audio_frame_rx: Receiver<Stamped<AudioData>>,
    subtitle_pkt_tx: Option<Sender<Stamped<dyl_ffmpeg::Packet>>>,
    subtitle_pkt_rx: Option<Receiver<Stamped<dyl_ffmpeg::Packet>>>,
    subtitle_engine: Option<Arc<Mutex<SubtitleEngine>>>,
    subtitle_codec: Option<dyl_ffmpeg::SubtitleCodecId>,
    bitmap_decoder: Option<Box<dyn dyl_ffmpeg::BitmapSubtitleDecoder>>,
    prepared_fonts: Option<dyl_subtitle::PreparedSubtitleFonts>,
    subtitle_script: Option<Vec<u8>>,
}

/// 已启动管线的唯一所有者；drop 时 stop，工作线程只持有内部的 `Arc<Pipeline>`。
pub struct PipelineHandle {
    pipeline: Option<Arc<Pipeline>>,
}

impl PipelineHandle {
    pub fn clone_arc(&self) -> Arc<Pipeline> {
        self.pipeline
            .as_ref()
            .expect("pipeline handle is active")
            .clone()
    }

    pub fn into_arc(mut self) -> Arc<Pipeline> {
        self.pipeline.take().expect("pipeline handle is active")
    }
}

impl std::ops::Deref for PipelineHandle {
    type Target = Pipeline;

    fn deref(&self) -> &Self::Target {
        self.pipeline.as_ref().expect("pipeline handle is active")
    }
}

impl Drop for PipelineHandle {
    fn drop(&mut self) {
        if let Some(pipeline) = self.pipeline.take() {
            pipeline.stop();
        }
    }
}

struct PipelineStopGuard(Option<Arc<Pipeline>>);

impl Drop for PipelineStopGuard {
    fn drop(&mut self) {
        if let Some(pipeline) = self.0.take() {
            pipeline.stop();
        }
    }
}

fn init_pcm_output(
    pipeline: &Pipeline,
    mut output: Box<dyn AudioOutput>,
    format: &AudioFormat,
) -> Box<dyn AudioOutput> {
    if let Err(e) = output.init(format) {
        let message = format!("audio init failed ({e}); using NullAudioOutput");
        tracing::warn!("{}", message);
        pipeline.emit(PipelineEvent::Warning {
            code: "audio_output".into(),
            message,
        });
        Box::new(NullAudioOutput::new())
    } else {
        output
    }
}

impl PreparedPipeline {
    /// 当前 job 的 GPU 纹理回退标志，供控制线程在启动前发布给 surface reattach。
    pub fn gpu_texture_disabled_flag(&self) -> Arc<AtomicBool> {
        self.pipeline.gpu_texture_disabled.clone()
    }

    /// 提交当前 job：应用共享副作用并启动所有工作线程。
    pub fn start(self, output: Arc<OutputSlot>) -> dyl_core::Result<PipelineHandle> {
        let Self {
            pipeline: owned,
            url,
            duration_secs,
            has_video,
            demuxer,
            video_decoder,
            audio_decoder,
            mut audio_output,
            audio_mode,
            video_pkt_tx,
            audio_pkt_tx,
            video_pkt_rx,
            audio_pkt_rx,
            video_frame_tx,
            video_frame_rx,
            audio_frame_tx,
            audio_frame_rx,
            subtitle_pkt_tx,
            subtitle_pkt_rx,
            subtitle_engine,
            subtitle_codec,
            bitmap_decoder,
            prepared_fonts,
            subtitle_script,
        } = self;

        tracing::info!("PreparedPipeline::start: url={url}");
        output.clear_last_cpu_frame();
        if let Some(engine) = subtitle_engine.as_ref() {
            let mut engine = engine.lock();
            engine.clear_bitmap_cues();
            if let Some(prepared_fonts) = prepared_fonts {
                engine.install_prepared_fonts(prepared_fonts);
            }
        }

        let pipeline = Arc::new(owned);
        let mut stop_guard = PipelineStopGuard(Some(pipeline.clone()));
        let trace_id = pipeline.trace_id;
        output.set_gpu_texture_disabled_flag(pipeline.gpu_texture_disabled.clone());

        let spawn_result = (|| -> dyl_core::Result<()> {
            let p = pipeline.clone();
            let reporter = pipeline.clone();
            let trace = tracing::info_span!("dyl_worker", trace_id);
            let handle = std::thread::Builder::new()
                .name(format!("dyl-demux-{trace_id}"))
                .spawn(move || {
                    let _trace = trace.enter();
                    Self::run_thread(|| {
                        demux_loop(p, demuxer, video_pkt_tx, audio_pkt_tx, subtitle_pkt_tx)
                    })
                    .unwrap_or_else(|e| reporter.report_failure("demux thread", &e));
                })
                .map_err(|e| dyl_core::DylError::Internal(format!("spawn demux: {e}")))?;
            pipeline.thread_handles.lock().push(handle);

            if let Some(video_decoder) = video_decoder {
                let p = pipeline.clone();
                let reporter = pipeline.clone();
                let trace = tracing::info_span!("dyl_worker", trace_id);
                let handle = std::thread::Builder::new()
                    .name(format!("dyl-vdecode-{trace_id}"))
                    .spawn(move || {
                        let _trace = trace.enter();
                        Self::run_thread(|| {
                            video_decode_loop(p, video_decoder, video_pkt_rx, video_frame_tx)
                        })
                        .unwrap_or_else(|e| reporter.report_failure("video decode thread", &e));
                    })
                    .map_err(|e| dyl_core::DylError::Internal(format!("spawn vdecode: {e}")))?;
                pipeline.thread_handles.lock().push(handle);
            }

            if let Some(audio_decoder) = audio_decoder {
                let p = pipeline.clone();
                let reporter = pipeline.clone();
                let trace = tracing::info_span!("dyl_worker", trace_id);
                let handle = std::thread::Builder::new()
                    .name(format!("dyl-adecode-{trace_id}"))
                    .spawn(move || {
                        let _trace = trace.enter();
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
                pipeline.thread_handles.lock().push(handle);
            }

            {
                let p = pipeline.clone();
                let reporter = pipeline.clone();
                let output = output.clone();
                let trace = tracing::info_span!("dyl_worker", trace_id);
                let handle = std::thread::Builder::new()
                    .name(format!("dyl-render-{trace_id}"))
                    .spawn(move || {
                        let _trace = trace.enter();
                        Self::run_thread(|| {
                            render_loop(p, output, video_frame_rx, duration_secs, has_video)
                        })
                        .unwrap_or_else(|e| reporter.report_failure("render thread", &e));
                    })
                    .map_err(|e| dyl_core::DylError::Internal(format!("spawn render: {e}")))?;
                pipeline.thread_handles.lock().push(handle);
            }

            {
                audio_output.set_speed_arc(pipeline.speed.clone());
                pipeline.avsync.set_audio_clock(audio_output.clock());
                pipeline.avsync.set_speed_arc(pipeline.speed.clone());
                let p = pipeline.clone();
                let reporter = pipeline.clone();
                let trace = tracing::info_span!("dyl_worker", trace_id);
                let handle = std::thread::Builder::new()
                    .name(format!("dyl-audio-{trace_id}"))
                    .spawn(move || {
                        let _trace = trace.enter();
                        Self::run_thread(|| {
                            audio_output_loop(
                                p,
                                audio_output,
                                audio_frame_rx,
                                has_video,
                                audio_mode,
                            )
                        })
                        .unwrap_or_else(|e| reporter.report_failure("audio output thread", &e));
                    })
                    .map_err(|e| dyl_core::DylError::Internal(format!("spawn audio: {e}")))?;
                pipeline.thread_handles.lock().push(handle);
            }

            if let (Some(subtitle_pkt_rx), Some(sub_engine)) = (subtitle_pkt_rx, subtitle_engine) {
                if let Some(script) = subtitle_script.as_deref() {
                    sub_engine.lock().apply_embedded_script(script);
                }
                let p = pipeline.clone();
                let reporter = pipeline.clone();
                let trace = tracing::info_span!("dyl_worker", trace_id);
                let handle = std::thread::Builder::new()
                    .name(format!("dyl-subtitle-{trace_id}"))
                    .spawn(move || {
                        let _trace = trace.enter();
                        Self::run_thread(|| {
                            subtitle_decode_loop(
                                p,
                                subtitle_pkt_rx,
                                sub_engine,
                                subtitle_codec,
                                bitmap_decoder,
                            )
                        })
                        .unwrap_or_else(|e| reporter.report_failure("subtitle thread", &e));
                    })
                    .map_err(|e| dyl_core::DylError::Internal(format!("spawn subtitle: {e}")))?;
                pipeline.thread_handles.lock().push(handle);
            }

            Ok(())
        })();
        spawn_result?;
        tracing::info!(
            "Pipeline started: {} threads",
            pipeline.thread_handles.lock().len()
        );
        stop_guard.0.take();
        Ok(PipelineHandle {
            pipeline: Some(pipeline),
        })
    }

    fn run_thread<F>(f: F) -> dyl_core::Result<()>
    where
        F: FnOnce() -> dyl_core::Result<()>,
    {
        Pipeline::run_thread(f)
    }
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
            seek_commit: Arc::new(Mutex::new(())),
            seek_generation,
            position_us: Arc::new(AtomicU64::new(0)),
            seek_target_us: Arc::new(AtomicU64::new(0)),
            duration_us: Arc::new(AtomicU64::new(0)),
            demux_complete: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(AtomicBool::new(false)),
            failure_reported: Arc::new(AtomicBool::new(false)),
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

    /// 准备 pipeline — 打开解码器与音频设备，但不触碰共享输出、字幕引擎或启动线程。
    ///
    /// 控制线程校验 load generation/request_id 后调用 [`PreparedPipeline::start`]，
    /// 过期 worker 的结果只会被丢弃，不会污染当前会话。
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        mut self,
        url: &str,
        mut demuxer: Box<dyn Demuxer>,
        duration_secs: f64,
        video_info: Option<VideoInfo>,
        audio_info: Option<AudioInfo>,
        subtitle_engine: Option<Arc<Mutex<SubtitleEngine>>>,
        prepared_fonts: Option<dyl_subtitle::PreparedSubtitleFonts>,
        decode_policy: dyl_ffmpeg::hwaccel::Policy,
        gpu_device: Option<dyl_ffmpeg::GpuDeviceHandle>,
    ) -> dyl_core::Result<PreparedPipeline> {
        tracing::info!(
            "Pipeline::prepare: url={}, duration={:.2}s",
            url,
            duration_secs
        );

        // 设置 duration
        self.duration_us
            .store((duration_secs * 1_000_000.0) as u64, Ordering::Release);

        // 网络来源的缓冲/重连不该触发本地的 2s 停滞判定
        self.input_stall_timeout = input_stall_grace(url);

        // 重置状态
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
        let subtitle_script = info.subtitle_script.clone();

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

        // 1. 视频解码器（线程由控制线程在提交后启动）
        let video_decoder: Option<Box<dyn VideoDecoder>> = if has_video {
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
            Some(Box::new(decoder))
        } else {
            None
        };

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
        let (audio_mode, audio_output): (AudioOutputMode, Box<dyn AudioOutput>) =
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
                            let message = format!(
                                "{} passthrough init failed ({e}); falling back to PCM",
                                codec.as_str()
                            );
                            tracing::warn!("{}", message);
                            self.emit(crate::event::PipelineEvent::Warning {
                                code: "audio_passthrough".into(),
                                message,
                            });
                            let pcm = create_default_output();
                            let pcm_format = dyl_core::AudioFormat::new(
                                rate,
                                channels,
                                info.audio_channel_layout.clone(),
                            );
                            let out = init_pcm_output(&self, pcm, &pcm_format);
                            (AudioOutputMode::Pcm, out)
                        }
                    }
                }
                None => {
                    if let Some(codec) = info.audio_codec_id.and_then(|c| c.passthrough_codec()) {
                        // 设备不接受 IEC 61937 时不静默降级：客户端看到 mode=pcm
                        // 却不知道原因，只能猜是内核没做直通。这条告警与 init 失败
                        // 那条对称，错误码也用同一个。
                        let message = format!(
                            "{} passthrough is not accepted by the audio device; falling back to PCM",
                            codec.as_str()
                        );
                        tracing::warn!("{}", message);
                        self.emit(crate::event::PipelineEvent::Warning {
                            code: "audio_passthrough".into(),
                            message,
                        });
                    }
                    let out = create_default_output();
                    let format = dyl_core::AudioFormat::new(
                        rate,
                        channels,
                        info.audio_channel_layout.clone(),
                    );
                    let out = init_pcm_output(&self, out, &format);
                    (AudioOutputMode::Pcm, out)
                }
            };
        *self.audio_mode.lock() = audio_mode;

        // 2. 音频解码器
        let audio_decoder: Option<Box<dyn AudioDecoder>> =
            if audio_codec_ctx.is_some() || audio_info.is_some() {
                let decoder = if let Some(ctx) = audio_codec_ctx {
                    Box::new(FfmpegAudioDecoder::from_stream_context(ctx)?)
                } else {
                    Box::new(FfmpegAudioDecoder::new())
                };
                Some(decoder)
            } else {
                None
            };

        Ok(PreparedPipeline {
            pipeline: self,
            url: url.to_string(),
            duration_secs,
            has_video,
            demuxer,
            video_decoder,
            audio_decoder,
            audio_output,
            audio_mode,
            video_pkt_tx,
            audio_pkt_tx,
            video_pkt_rx,
            audio_pkt_rx,
            video_frame_tx,
            video_frame_rx,
            audio_frame_tx,
            audio_frame_rx,
            subtitle_pkt_tx,
            subtitle_pkt_rx,
            subtitle_engine,
            subtitle_codec: info.subtitle_codec_id,
            bitmap_decoder,
            prepared_fonts,
            subtitle_script,
        })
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

        // 取出 thread handles 并逐一 join；若 stop 意外由工作线程触发，绝不 self-join。
        let handles: Vec<_> = self.thread_handles.lock().drain(..).collect();
        let current = std::thread::current();
        for handle in handles {
            if handle.thread().id() == current.id() {
                tracing::warn!("Pipeline::stop: skipping self-join");
                continue;
            }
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
    pub(crate) fn report_failure(&self, stage: &str, e: &dyl_core::DylError) {
        self.failure_reported.store(true, Ordering::Release);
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
        self.failure_reported.store(true, Ordering::Release);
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

    struct FailingAudioOutput;

    impl AudioOutput for FailingAudioOutput {
        fn init(&mut self, _format: &AudioFormat) -> dyl_core::Result<()> {
            Err(dyl_core::DylError::Audio("no output device".into()))
        }

        fn write(&mut self, _frame: &dyl_ffmpeg::AudioFrame) -> dyl_core::Result<()> {
            Ok(())
        }

        fn set_volume(&mut self, _volume: f32) {}

        fn volume(&self) -> f32 {
            1.0
        }
    }

    #[test]
    fn silent_audio_fallback_emits_a_warning() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let pipeline = Pipeline::new(tx, 7);
        let format = AudioFormat::new(48_000, 2, dyl_core::ChannelLayout::Unspecified);
        let output = init_pcm_output(&pipeline, Box::new(FailingAudioOutput), &format);

        assert_eq!(output.volume(), 1.0);
        match rx.recv().expect("silent fallback must be visible") {
            PipelineEventMsg {
                session: 7,
                event: PipelineEvent::Warning { code, message },
            } => {
                assert_eq!(code, "audio_output");
                assert!(message.contains("NullAudioOutput"), "{message}");
                assert!(message.contains("no output device"), "{message}");
            }
            other => panic!("期望音频 Warning，got {other:?}"),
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
    fn pipeline_handle_drop_stops_and_joins_workers() {
        let (tx, _rx) = crossbeam_channel::bounded(8);
        let pipeline = Arc::new(Pipeline::new(tx, 0));
        let worker_pipeline = pipeline.clone();
        let worker = std::thread::spawn(move || {
            while !worker_pipeline.shutdown.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        pipeline.thread_handles.lock().push(worker);

        drop(PipelineHandle {
            pipeline: Some(pipeline.clone()),
        });

        assert!(pipeline.shutdown.load(Ordering::Acquire));
        assert!(pipeline.thread_handles.lock().is_empty());
    }

    #[test]
    fn stop_from_a_worker_never_self_joins() {
        let (event_tx, _event_rx) = crossbeam_channel::bounded(8);
        let (ready_tx, ready_rx) = crossbeam_channel::bounded(1);
        let (go_tx, go_rx) = crossbeam_channel::bounded(1);
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let worker = std::thread::spawn(move || {
            let pipeline = Arc::new(Pipeline::new(event_tx, 0));
            ready_tx.send(pipeline.clone()).unwrap();
            go_rx.recv().unwrap();
            pipeline.stop();
            done_tx.send(()).unwrap();
        });
        let pipeline = ready_rx.recv().unwrap();
        pipeline.thread_handles.lock().push(worker);
        go_tx.send(()).unwrap();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("worker must return without joining itself");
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
