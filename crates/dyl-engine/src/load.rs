//! `dyl-load` worker — 打开文件、读媒体信息、准备字体/解码器/音频设备。
//!
//! worker 只产生 job-local 的 [`PreparedPipeline`]；共享 overlay/output/GPU 标志
//! 由控制线程在 generation/request_id 校验后提交，过期结果直接丢弃。

use std::sync::atomic::Ordering;
use std::sync::Arc;

use dyl_core::contract::{
    AudioStreamInfo, CommandOp, DecodeMode, MediaInfo, MirrorAxis, TrackInfo,
    TrackKind as ContractTrackKind, VideoStreamInfo,
};
use dyl_core::{AudioInfo, VideoInfo};
use dyl_ffmpeg::{
    AudioCodecId, Demuxer, FfmpegDemuxer, StreamTrack, TrackKind, TrackSelection, VideoCodecId,
};
use dyl_pipeline::{Pipeline, PreparedPipeline};

use crate::engine::{ControlMsg, EngineShared};
use crate::error::EngineError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadPurpose {
    /// `load_file` 命令：换新文件，字幕/弹幕全部重置
    LoadFile,
    /// `play` 从 ended/stopped 重启：同一文件，保留外挂叠加层
    RestartPlay,
    /// `seek` 从 ended/stopped 重开管线：加载完成后由控制线程下发 seek
    RestartSeek,
    /// `select_track`：同一文件按新的轨道组合重开，加载完成后由控制线程恢复位置与状态
    SwitchTrack,
    /// `set_decode_mode`：同一文件按新的解码策略重开。不重发 `file_loaded`，
    /// 完成后由控制线程恢复位置与状态
    SwitchDecode,
}

pub(crate) struct LoadJob {
    pub generation: u64,
    pub request_id: u64,
    pub op: CommandOp,
    pub source: String,
    /// 本次加载的请求头/代理；重开管线时由控制线程原样带回来
    pub source_options: dyl_ffmpeg::SourceOptions,
    pub purpose: LoadPurpose,
    pub session: u64,
    /// 重开时用哪几条轨。全 `None` 即自动选轨；切轨必须把不想换的那几条显式带上，
    /// 否则 default 标记会让重开悄悄改掉画面
    pub selection: TrackSelection,
    /// 本 job 解视频用什么策略；每个 job 都显式携带，切解码方式立即生效
    pub decode_mode: DecodeMode,
}

pub(crate) struct LoadReady {
    pub generation: u64,
    pub request_id: u64,
    pub op: CommandOp,
    pub purpose: LoadPurpose,
    pub source: String,
    pub session: u64,
    pub prepared: Option<PreparedPipeline>,
    pub media: MediaInfo,
    pub duration_ms: u64,
    pub system_font: Option<Arc<Vec<u8>>>,
    pub font_missing: bool,
    pub chapters: Vec<dyl_core::contract::Chapter>,
}

pub(crate) enum LoadOutcome {
    Ready(Box<LoadReady>),
    Failed {
        generation: u64,
        request_id: u64,
        op: CommandOp,
        purpose: LoadPurpose,
        error: EngineError,
    },
}

pub(crate) fn spawn(shared: Arc<EngineShared>, job: LoadJob) {
    let fallback = (job.generation, job.request_id, job.op, job.purpose);
    let worker_shared = shared.clone();
    let trace_id = shared.trace_id;
    let trace = crate::engine::worker_span(trace_id);
    let spawned = std::thread::Builder::new()
        .name(format!("dyl-load-{trace_id}"))
        .spawn(move || {
            let _trace = trace.enter();
            let outcome = match build(&worker_shared, &job) {
                Ok(ready) => LoadOutcome::Ready(Box::new(ready)),
                Err(error) => LoadOutcome::Failed {
                    generation: job.generation,
                    request_id: job.request_id,
                    op: job.op,
                    purpose: job.purpose,
                    error,
                },
            };
            let _ = worker_shared.control_tx.send(ControlMsg::LoadDone(outcome));
        });

    if let Err(e) = spawned {
        let _ = shared
            .control_tx
            .send(ControlMsg::LoadDone(LoadOutcome::Failed {
                generation: fallback.0,
                request_id: fallback.1,
                op: fallback.2,
                purpose: fallback.3,
                error: EngineError::new(
                    dyl_core::contract::ErrorCode::Internal,
                    format!("spawn load worker: {e}"),
                ),
            }));
    }
}

fn build(shared: &Arc<EngineShared>, job: &LoadJob) -> Result<LoadReady, EngineError> {
    // 只有本地路径才做存在性预检：URL 由 FFmpeg 的协议层打开，连不上会在
    // `demuxer.open` 里变成 demux 错误；不认识的 scheme 在这里就是 not_supported，
    // 不会被 `Path::exists()` 误报成 file_not_found
    match dyl_ffmpeg::classify_source(&job.source) {
        Ok(dyl_ffmpeg::SourceKind::LocalPath) => {
            if !std::path::Path::new(&job.source).exists() {
                return Err(EngineError::new(
                    dyl_core::contract::ErrorCode::FileNotFound,
                    format!("file not found: {}", job.source),
                ));
            }
        }
        Ok(_) => {}
        Err(e) => return Err(e.into()),
    }

    // 先建 pipeline 再打开来源：demuxer 的阻塞 IO 观察它的 shutdown 标志，
    // 播放中 stop/destroy 不会被卡到 rw_timeout。加载阶段这次 open 还没有
    // 控制线程可知的 pipeline，中断位无人置位，网络连接由 rw_timeout（15s）兜底
    let pipeline =
        Pipeline::new_with_trace_id(shared.pipe_tx.clone(), job.session, shared.trace_id);
    pipeline.pause();

    let mut demuxer = FfmpegDemuxer::new();
    demuxer.open_with(
        &job.source,
        &job.selection,
        pipeline.shutdown.clone(),
        &job.source_options,
    )?;
    let info = demuxer
        .info()
        .cloned()
        .ok_or_else(|| EngineError::new(dyl_core::contract::ErrorCode::Demux, "no media info"))?;

    let font_loaded = shared.font_loaded.load(Ordering::Acquire);
    let system_font = shared.font_data.lock().clone().or_else(|| {
        if font_loaded {
            None
        } else {
            dyl_subtitle::load_system_font().map(Arc::new)
        }
    });
    let font_missing = system_font.is_none();
    let embedded_fonts = demuxer.take_embedded_fonts();
    let prepared_fonts = dyl_subtitle::SubtitleEngine::prepare_fonts(
        system_font.as_deref().map(|data| data.to_vec()),
        embedded_fonts
            .into_iter()
            .map(|font| (font.name, font.data))
            .collect(),
    );

    let media = build_media(&info);
    let duration_secs = if info.duration.is_finite() {
        info.duration.max(0.0)
    } else {
        0.0
    };
    let duration_ms = (duration_secs * 1000.0).round() as u64;
    let video_info = info.video_stream_index.map(|_| VideoInfo {
        // 显示尺寸（SAR 已应用、旋转已交换宽高）：客户端拿 width/height 算宽高比
        // 时应当得到真实显示比例，而不是编码尺寸或躺倒的横向比例
        width: info.display_width,
        height: info.display_height,
        codec: video_codec_name(info.video_codec_id).to_string(),
        fps: info.fps,
        rotation: info.orientation.rotation,
        mirror: mirror_axis(info.orientation.mirror),
    });
    let audio_info = info.audio_stream_index.map(|_| AudioInfo {
        codec: audio_codec_name(info.audio_codec_id).to_string(),
        channels: info.channels,
        sample_rate: info.sample_rate,
    });

    let gpu_device = shared.gpu_device.lock().clone();

    // ZeroCopy 需要 attach_surface 提供的 GPU 设备句柄；若 load 早于 attach，
    // gpu_device 为 None，v2 无法激活。此时告警并回退到 Auto（v1 硬解）。
    let effective_decode_mode = if job.decode_mode == DecodeMode::ZeroCopy && gpu_device.is_none() {
        tracing::warn!(
            "zero_copy 模式需要先 attach_surface 提供 GPU 设备句柄； \
             当前未 attach，回退到 auto 模式"
        );
        DecodeMode::Auto
    } else {
        job.decode_mode
    };

    let prepared = pipeline.prepare(
        &job.source,
        Box::new(demuxer) as Box<dyn Demuxer>,
        duration_secs,
        video_info,
        audio_info,
        Some(shared.overlays.subtitle.clone()),
        Some(prepared_fonts),
        decode_policy(effective_decode_mode),
        gpu_device,
    )?;

    let chapters = build_chapters(&info);

    Ok(LoadReady {
        generation: job.generation,
        request_id: job.request_id,
        op: job.op,
        purpose: job.purpose,
        source: job.source.clone(),
        session: job.session,
        prepared: Some(prepared),
        media,
        duration_ms,
        system_font,
        font_missing,
        chapters,
    })
}

/// 容器方向里的镜像轴映射到契约词汇；`None` 就是没有镜像
fn mirror_axis(mirror: dyl_ffmpeg::Mirror) -> Option<MirrorAxis> {
    match mirror {
        dyl_ffmpeg::Mirror::None => None,
        dyl_ffmpeg::Mirror::Horizontal => Some(MirrorAxis::Horizontal),
        dyl_ffmpeg::Mirror::Vertical => Some(MirrorAxis::Vertical),
    }
}

fn build_media(info: &dyl_ffmpeg::MediaInfo) -> MediaInfo {
    MediaInfo {
        video: info.video_stream_index.map(|_| VideoStreamInfo {
            // 契约里的 width/height 是显示尺寸（SAR 已应用）。容器编码分辨率
            // 对客户端没有几何意义，非方形像素流（如 1080x1080 + SAR 9:16）
            // 若上报编码尺寸，UI 会按正方形展示并给出错误的宽高比
            width: info.display_width,
            height: info.display_height,
            codec: video_codec_name(info.video_codec_id).to_string(),
            fps: info.fps,
            rotation: info.orientation.rotation,
            mirror: mirror_axis(info.orientation.mirror),
        }),
        audio: info.audio_stream_index.map(|_| AudioStreamInfo {
            codec: audio_codec_name(info.audio_codec_id).to_string(),
            channels: info.channels,
            sample_rate: info.sample_rate,
            // 实际模式由活管线在 publish_snapshot 时按设备探测结果填写
            mode: None,
        }),
        tracks: info.tracks.iter().map(contract_track).collect(),
    }
}

fn contract_track(track: &StreamTrack) -> TrackInfo {
    TrackInfo {
        index: track.index as u32,
        kind: match track.kind {
            TrackKind::Video => ContractTrackKind::Video,
            TrackKind::Audio => ContractTrackKind::Audio,
            TrackKind::Subtitle => ContractTrackKind::Subtitle,
        },
        codec: track.codec.clone(),
        language: track.language.clone(),
        title: track.title.clone(),
        default: track.default,
        selected: track.selected,
    }
}

fn video_codec_name(codec: Option<VideoCodecId>) -> &'static str {
    codec.map_or("unknown", VideoCodecId::label)
}

fn decode_policy(mode: DecodeMode) -> dyl_ffmpeg::hwaccel::Policy {
    match mode {
        // `auto` = 硬解优先、建不出设备/解码器不支持就软解。设备枚举与回退都在
        // `hwaccel::select` 里，这里只决定要不要去试：未实测平台
        //（`features.hw_decode=false`）一条硬解通路都没验收过，`auto` 在那里
        // 等价于软解——快照的 `mode` 仍报请求值，`backend` 报实际
        DecodeMode::Auto if dyl_ffmpeg::capabilities::HW_DECODE_VERIFIED => {
            dyl_ffmpeg::hwaccel::Policy::Auto
        }
        DecodeMode::ZeroCopy if dyl_ffmpeg::capabilities::HW_DECODE_VERIFIED => {
            dyl_ffmpeg::hwaccel::Policy::ZeroCopy
        }
        DecodeMode::Software | DecodeMode::Auto | DecodeMode::ZeroCopy => {
            dyl_ffmpeg::hwaccel::Policy::SoftwareOnly
        }
    }
}

fn audio_codec_name(codec: Option<AudioCodecId>) -> &'static str {
    codec.map_or("unknown", AudioCodecId::label)
}
fn build_chapters(info: &dyl_ffmpeg::MediaInfo) -> Vec<dyl_core::contract::Chapter> {
    info.chapters
        .iter()
        .map(|ch| dyl_core::contract::Chapter {
            index: ch.index,
            title: ch.title.clone(),
            start_ms: ch.start_ms,
            end_ms: ch.end_ms,
        })
        .collect()
}
