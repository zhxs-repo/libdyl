//! 引擎控制线程 — 串行处理命令、pipeline 内部事件、load 结果与 10Hz tick。
//!
//! 这里只做状态校验、非阻塞调用与事件/快照发布；打开文件、加载字体、创建 GPU
//! 输出都在 worker 线程，避免把 UI 线程的控制通道堵在 I/O 上。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Receiver;
use dyl_core::contract::{
    AbLoop, Chapter, Command, CommandCompleted, CommandOp, CommandStatus, DanmakuSnapshot,
    DecodeBackend, DecodeMode, DecodeSnapshot, ErrorCode, ErrorEvent, ErrorInfo, Event, FileLoaded,
    MediaInfo, PlayerState, PositionChanged, SeekCompleted, SeekMode, SettingsChanged, Snapshot,
    SnapshotError, StateChangeReason, StateChanged, StatsSnapshot, SubtitleSnapshot,
    SurfaceDetached, SurfaceStatus, SyncConfig, TrackKind, Upscaler, Warning, SCHEMA_VERSION,
};
use dyl_ffmpeg::{SourceOptions, TrackSelection};
use dyl_pipeline::pipeline::SeekRequest;
use dyl_pipeline::{PipelineEvent, PipelineEventMsg, PipelineHandle};
use dyl_render::UpscaleConfig;

use crate::engine::{ControlDiag, ControlMsg, EngineShared, OverlayOutcome};
use crate::error::EngineError;
use crate::events::EventBus;
use crate::load::{spawn as spawn_load, LoadJob, LoadOutcome, LoadPurpose};
use crate::output::render_upscaler;
use crate::overlays::{OverlayKind, PreparedOverlay};
use crate::state;

const TICK: Duration = Duration::from_millis(100);

struct PendingLoad {
    request_id: u64,
    op: CommandOp,
}

struct PendingRestart {
    request_id: u64,
    op: CommandOp,
}

#[derive(Clone, Copy)]
struct PendingOverlay {
    request_id: u64,
    op: CommandOp,
    generation: u64,
}

#[derive(Clone)]
struct PendingSeek {
    request_id: u64,
    op: CommandOp,
    tag: u64,
    from_ms: u64,
    to_ms: u64,
    mode: SeekMode,
}

/// 换轨后待恢复的播放状态。
///
/// `seek_tag` 非 `None` 时位置钉在这里，直到新管线把恢复用的 seek 真正应用：
/// 刚重开的管线一个画面都没出，`live_position_ms()` 会读到 0，不钉住的话进度条
/// 会在换轨瞬间掉回 00:00 再弹回来——正是 seek storm 盯着的那个回跳。
#[derive(Clone)]
struct PendingSwitch {
    resume: PlayerState,
    position_ms: u64,
    seek_tag: Option<u64>,
}

pub(crate) struct ControlState {
    shared: Arc<EngineShared>,
    events: EventBus,

    state: PlayerState,
    source: Option<String>,
    /// 当前来源的请求头/代理（ABI 0.9.0）。seek、切轨、切解码都会重开管线，
    /// 每次都从这里取，保证带鉴权的 URL 在重开后仍然有凭据。
    source_options: SourceOptions,
    media: Option<MediaInfo>,
    duration_ms: u64,
    position_ms: u64,
    volume: u8,
    muted: bool,
    speed: f64,
    /// 解码方式设置；实际后端由活管线的 `decode_device()` 决定
    decode_mode: DecodeMode,
    subtitle_visible: bool,
    subtitle_delay_ms: i64,
    audio_delay_ms: i64,
    danmaku_visible: bool,
    danmaku_opacity: u8,
    subtitle_loaded: bool,
    subtitle_source: Option<String>,
    danmaku_loaded: bool,
    danmaku_source: Option<String>,
    danmaku_count: u64,
    ab_loop: Option<AbLoop>,
    chapters: Vec<Chapter>,
    sync_config: SyncConfig,
    last_error: Option<SnapshotError>,

    pipeline: Option<PipelineHandle>,
    session: u64,
    next_session: u64,
    load_generation: u64,
    seek_tag_seq: u64,

    pending_load: Option<PendingLoad>,
    pending_restart: Option<PendingRestart>,
    pending_subtitle_overlay: Option<PendingOverlay>,
    pending_danmaku_overlay: Option<PendingOverlay>,
    subtitle_generation: u64,
    danmaku_generation: u64,
    pending_seek: Option<PendingSeek>,
    pending_switch: Option<PendingSwitch>,
    superseded_seeks: Vec<PendingSeek>,
    /// AB 循环在途的内部 seek（不建 pending_seek：它不对应任何命令，
    /// 落地时只更新位置，不发 SeekCompleted / command_completed）
    ab_seek_tag: Option<u64>,
}

impl ControlState {
    fn new(
        shared: Arc<EngineShared>,
        event_tx: crossbeam_channel::Sender<dyl_core::contract::EventEnvelope>,
    ) -> Self {
        Self {
            shared,
            events: EventBus::new(event_tx),
            state: PlayerState::Idle,
            source: None,
            source_options: SourceOptions::default(),
            media: None,
            duration_ms: 0,
            position_ms: 0,
            volume: 100,
            muted: false,
            speed: 1.0,
            // 默认 `auto`：硬解优先、失败或平台未实测回退软解（映射见 load.rs）
            decode_mode: DecodeMode::Auto,
            subtitle_visible: true,
            subtitle_delay_ms: 0,
            audio_delay_ms: 0,
            danmaku_visible: true,
            danmaku_opacity: 100,
            subtitle_loaded: false,
            subtitle_source: None,
            danmaku_loaded: false,
            danmaku_source: None,
            danmaku_count: 0,
            ab_loop: None,
            chapters: Vec::new(),
            sync_config: SyncConfig::default(),
            last_error: None,
            pipeline: None,
            session: 0,
            next_session: 0,
            load_generation: 0,
            seek_tag_seq: 0,
            pending_load: None,
            pending_restart: None,
            pending_subtitle_overlay: None,
            pending_danmaku_overlay: None,
            subtitle_generation: 0,
            danmaku_generation: 0,
            pending_seek: None,
            pending_switch: None,
            superseded_seeks: Vec::new(),
            ab_seek_tag: None,
        }
    }

    fn run(mut self, cmd_rx: Receiver<ControlMsg>, pipe_rx: Receiver<PipelineEventMsg>) {
        loop {
            crossbeam_channel::select! {
                recv(cmd_rx) -> msg => match msg {
                    Ok(ControlMsg::Shutdown) => break,
                    Ok(msg) => self.handle(msg),
                    Err(_) => break,
                },
                recv(pipe_rx) -> msg => {
                    if let Ok(msg) = msg {
                        self.handle_pipeline_event(msg);
                    }
                }
                default(TICK) => self.on_tick(),
            }
        }
        self.retire_current_pipeline();
    }

    fn handle(&mut self, msg: ControlMsg) {
        match msg {
            ControlMsg::Command {
                request_id,
                command,
            } => self.handle_command(request_id, command),
            ControlMsg::LoadDone(outcome) => self.handle_load_done(outcome),
            ControlMsg::OverlayDone(outcome) => self.handle_overlay_done(outcome),
            ControlMsg::ScreenshotDone { request_id, result } => {
                self.handle_screenshot_done(request_id, result);
            }
            ControlMsg::SurfaceChanged { event, ack } => {
                self.publish();
                if let Some(event) = event {
                    self.events.emit(event);
                }
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
            ControlMsg::Inspect { responder } => {
                let diag = self.build_diag();
                let _ = responder.send(diag);
            }
            ControlMsg::Shutdown => {}
        }
    }

    // ── 命令 ────────────────────────────────────────────────────

    fn handle_command(&mut self, request_id: u64, command: Command) {
        let op = command.op();
        if !state::accepts(op, self.state) {
            let error = EngineError::invalid_state(format!(
                "{} is not allowed in {:?}",
                op.as_str(),
                self.state
            ));
            self.complete_error(request_id, op, &error);
            return;
        }

        match command {
            Command::LoadFile {
                url,
                headers,
                proxy,
            } => self.cmd_load_file(request_id, url, headers, proxy),
            Command::Play => self.cmd_play(request_id),
            Command::Pause => self.cmd_pause(request_id),
            Command::Stop => self.cmd_stop(request_id),
            Command::Seek { position_ms, mode } => {
                self.cmd_seek(request_id, CommandOp::Seek, Some(position_ms), None, mode)
            }
            Command::SeekRelative { delta_ms, mode } => self.cmd_seek(
                request_id,
                CommandOp::SeekRelative,
                None,
                Some(delta_ms),
                mode,
            ),
            Command::SetVolume { volume } => {
                self.volume = volume;
                if let Some(pipeline) = &self.pipeline {
                    pipeline.set_volume(volume);
                }
                self.publish();
                self.emit_settings();
                self.complete_ok(request_id, CommandOp::SetVolume);
            }
            Command::SetMute { muted } => {
                self.muted = muted;
                if let Some(pipeline) = &self.pipeline {
                    pipeline.set_mute(muted);
                }
                self.publish();
                self.emit_settings();
                self.complete_ok(request_id, CommandOp::SetMute);
            }
            Command::SetSubtitleVisible { visible } => {
                self.subtitle_visible = visible;
                self.shared.overlays.set_subtitle_visible(visible);
                self.publish();
                self.emit_settings();
                self.complete_ok(request_id, CommandOp::SetSubtitleVisible);
            }
            Command::SetDanmakuVisible { visible } => {
                self.danmaku_visible = visible;
                self.shared.overlays.set_danmaku_visible(visible);
                self.publish();
                self.emit_settings();
                self.complete_ok(request_id, CommandOp::SetDanmakuVisible);
            }
            Command::SetDanmakuOpacity { opacity } => {
                self.danmaku_opacity = opacity;
                self.shared.overlays.set_danmaku_opacity(opacity);
                self.publish();
                self.emit_settings();
                self.complete_ok(request_id, CommandOp::SetDanmakuOpacity);
            }
            Command::LoadSubtitle { path } => self.cmd_load_overlay(
                request_id,
                CommandOp::LoadSubtitle,
                path,
                OverlayKind::Subtitle,
            ),
            Command::LoadDanmaku { path } => self.cmd_load_overlay(
                request_id,
                CommandOp::LoadDanmaku,
                path,
                OverlayKind::Danmaku,
            ),
            Command::SelectTrack { kind, index } => self.cmd_select_track(request_id, kind, index),
            Command::SetDecodeMode { mode } => self.cmd_set_decode_mode(request_id, mode),
            Command::SetSpeed { speed } => self.cmd_set_speed(request_id, speed),
            Command::Screenshot {
                with_subtitle,
                with_danmaku,
            } => self.cmd_screenshot(request_id, with_subtitle, with_danmaku),
            Command::SetSubtitleDelay { delay_ms } => {
                self.cmd_set_subtitle_delay(request_id, delay_ms)
            }
            Command::SetAudioDelay { delay_ms } => self.cmd_set_audio_delay(request_id, delay_ms),
            Command::SetAbLoop { a_ms, b_ms } => self.cmd_set_ab_loop(request_id, a_ms, b_ms),
            Command::SeekChapter { index } => self.cmd_seek_chapter(request_id, index),
            Command::SetSyncConfig { config } => self.cmd_set_sync_config(request_id, config),
            Command::SetUpscale { upscaler } => self.cmd_set_upscale(request_id, upscaler),
        }
    }

    fn cmd_load_file(
        &mut self,
        request_id: u64,
        url: String,
        headers: Option<BTreeMap<String, String>>,
        proxy: Option<String>,
    ) {
        // `validate` 已同步拒绝过非法头；这里再构造一次是为了拿到归一化
        // （去重/排序）后的结果存进状态 —— 重启管线必须复用同一份头，
        // 否则 seek 之后带鉴权的源会突然 403。
        let options =
            match dyl_ffmpeg::source::SourceOptions::new(headers.as_ref(), proxy.as_deref()) {
                Ok(options) => options,
                Err(error) => {
                    let error = EngineError::from(error);
                    self.record_error(&error);
                    self.complete_error(request_id, CommandOp::LoadFile, &error);
                    return;
                }
            };

        self.cancel_pending_load(CommandStatus::Superseded);
        self.cancel_pending_restart(CommandStatus::Cancelled);
        self.cancel_pending_seek(CommandStatus::Cancelled);
        self.supersede_overlay_load(OverlayKind::Subtitle, CommandStatus::Superseded);
        self.supersede_overlay_load(OverlayKind::Danmaku, CommandStatus::Superseded);
        self.retire_current_pipeline();

        self.load_generation += 1;
        self.source = Some(url.clone());
        self.source_options = options;
        self.media = None;
        self.duration_ms = 0;
        self.position_ms = 0;
        self.subtitle_loaded = false;
        self.subtitle_source = None;
        self.danmaku_loaded = false;
        self.danmaku_source = None;
        self.danmaku_count = 0;

        self.pending_load = Some(PendingLoad {
            request_id,
            op: CommandOp::LoadFile,
        });
        self.start_load_job(
            request_id,
            CommandOp::LoadFile,
            url,
            LoadPurpose::LoadFile,
            TrackSelection::default(),
        );

        self.set_state(PlayerState::Loading, StateChangeReason::Load);
        self.publish();
    }

    fn cmd_play(&mut self, request_id: u64) {
        match self.state {
            PlayerState::Playing => self.complete_ok(request_id, CommandOp::Play),
            PlayerState::Ready | PlayerState::Paused => {
                if let Some(pipeline) = &self.pipeline {
                    pipeline.resume();
                }
                self.set_state(PlayerState::Playing, StateChangeReason::Play);
                self.publish();
                self.complete_ok(request_id, CommandOp::Play);
            }
            PlayerState::Ended | PlayerState::Stopped => {
                let Some(source) = self.source.clone() else {
                    let error = EngineError::invalid_state("cannot restart: no source loaded");
                    self.complete_error(request_id, CommandOp::Play, &error);
                    return;
                };
                self.cancel_pending_restart(CommandStatus::Superseded);
                self.retire_current_pipeline();
                self.load_generation += 1;
                self.pending_restart = Some(PendingRestart {
                    request_id,
                    op: CommandOp::Play,
                });
                self.start_load_job(
                    request_id,
                    CommandOp::Play,
                    source,
                    LoadPurpose::RestartPlay,
                    current_selection(self.media.as_ref()),
                );
            }
            _ => unreachable!("matrix already rejected play in {:?}", self.state),
        }
    }

    fn cmd_pause(&mut self, request_id: u64) {
        if self.state == PlayerState::Paused {
            self.complete_ok(request_id, CommandOp::Pause);
            return;
        }
        let position_ms = self.pinned_position_ms();
        if let Some(pipeline) = &self.pipeline {
            pipeline.pause();
        }
        self.shared.output.freeze_overlay_clock();
        self.position_ms = position_ms;
        self.set_state(PlayerState::Paused, StateChangeReason::Pause);
        self.publish();
        self.emit_position(position_ms);
        self.complete_ok(request_id, CommandOp::Pause);
    }

    fn cmd_stop(&mut self, request_id: u64) {
        let was_loading = self.state == PlayerState::Loading;
        let had_pipeline = self.pipeline.is_some();

        self.cancel_pending_load(CommandStatus::Cancelled);
        self.cancel_pending_restart(CommandStatus::Cancelled);
        self.cancel_pending_seek(CommandStatus::Cancelled);
        self.supersede_overlay_load(OverlayKind::Subtitle, CommandStatus::Cancelled);
        self.supersede_overlay_load(OverlayKind::Danmaku, CommandStatus::Cancelled);
        self.load_generation += 1;
        self.retire_current_pipeline();

        if was_loading {
            self.source = None;
            self.media = None;
            self.duration_ms = 0;
        }
        self.position_ms = 0;

        let changed = !matches!(self.state, PlayerState::Idle | PlayerState::Stopped);
        if self.state != PlayerState::Idle {
            self.set_state(PlayerState::Stopped, StateChangeReason::Stop);
        }
        self.publish();
        if changed || had_pipeline {
            self.emit_position(0);
        }
        self.complete_ok(request_id, CommandOp::Stop);
    }

    fn cmd_seek(
        &mut self,
        request_id: u64,
        op: CommandOp,
        position_ms: Option<u64>,
        delta_ms: Option<i64>,
        mode: SeekMode,
    ) {
        let target = self.seek_target(position_ms, delta_ms);

        match self.state {
            PlayerState::Ready | PlayerState::Playing | PlayerState::Paused => {
                let Some(pipeline) = self.pipeline.as_ref().map(PipelineHandle::clone_arc) else {
                    let error = EngineError::invalid_state("no pipeline for seek");
                    self.complete_error(request_id, op, &error);
                    return;
                };
                let from_ms = self.pinned_position_ms();
                if let Some(previous) = self.pending_seek.take() {
                    self.superseded_seeks.push(previous);
                }
                // 用户 seek 优先：在途的 AB 内部 seek 作废（其 SeekApplied 会被忽略）
                self.ab_seek_tag = None;
                let tag = self.next_seek_tag();
                *pipeline.seek_request.lock() = Some(SeekRequest {
                    target: target as f64 / 1000.0,
                    from: from_ms as f64 / 1000.0,
                    tag,
                    exact: mode == SeekMode::Exact,
                });
                self.pending_seek = Some(PendingSeek {
                    request_id,
                    op,
                    tag,
                    from_ms,
                    to_ms: target,
                    mode,
                });
            }
            PlayerState::Ended | PlayerState::Stopped => {
                let Some(source) = self.source.clone() else {
                    let error = EngineError::invalid_state("cannot seek: no source loaded");
                    self.complete_error(request_id, op, &error);
                    return;
                };
                self.cancel_pending_restart(CommandStatus::Superseded);
                self.retire_current_pipeline();
                self.load_generation += 1;

                let tag = self.next_seek_tag();
                let from_ms = self.position_ms;
                self.pending_seek = Some(PendingSeek {
                    request_id,
                    op,
                    tag,
                    from_ms,
                    to_ms: target,
                    mode,
                });
                self.pending_restart = Some(PendingRestart { request_id, op });
                self.start_load_job(
                    request_id,
                    op,
                    source,
                    LoadPurpose::RestartSeek,
                    current_selection(self.media.as_ref()),
                );
            }
            _ => unreachable!("matrix already rejected seek in {:?}", self.state),
        }
    }

    fn cmd_load_overlay(
        &mut self,
        request_id: u64,
        op: CommandOp,
        path: String,
        kind: OverlayKind,
    ) {
        let generation = self.supersede_overlay_load(kind, CommandStatus::Superseded);
        let pending = PendingOverlay {
            request_id,
            op,
            generation,
        };
        match kind {
            OverlayKind::Subtitle => self.pending_subtitle_overlay = Some(pending),
            OverlayKind::Danmaku => self.pending_danmaku_overlay = Some(pending),
        }

        let shared = self.shared.clone();
        let trace_id = shared.trace_id;
        let trace = crate::engine::worker_span(trace_id);
        let spawned = std::thread::Builder::new()
            .name(format!("dyl-overlay-load-{trace_id}"))
            .spawn(move || {
                let _trace = trace.enter();
                let result = match kind {
                    OverlayKind::Subtitle => {
                        match crate::overlays::OverlayEngines::prepare_subtitle(&path) {
                            Ok(parsed) => {
                                let count = parsed.events.len();
                                Ok((count, PreparedOverlay::Subtitle(parsed)))
                            }
                            Err(error) => Err(error),
                        }
                    }
                    OverlayKind::Danmaku => {
                        match crate::overlays::OverlayEngines::prepare_danmaku(&path) {
                            Ok(items) => {
                                let prepared = shared.overlays.prepare_danmaku_layout(items);
                                let count = prepared.len();
                                Ok((count, PreparedOverlay::Danmaku(prepared)))
                            }
                            Err(error) => Err(error),
                        }
                    }
                };
                let _ = shared
                    .control_tx
                    .send(ControlMsg::OverlayDone(OverlayOutcome {
                        request_id,
                        generation,
                        op,
                        path,
                        kind,
                        result,
                    }));
            });
        if let Err(e) = spawned {
            self.clear_pending_overlay(kind, request_id);
            let error = EngineError::new(ErrorCode::Internal, format!("spawn overlay loader: {e}"));
            self.complete_error(request_id, op, &error);
        }
    }

    /// 换轨 = 带着新的轨道组合重开管线。不想换的那几条必须显式带上，否则 demuxer
    /// 会按 default 标记重新选一遍、把画面悄悄换掉。
    fn cmd_select_track(&mut self, request_id: u64, kind: TrackKind, index: u32) {
        let op = CommandOp::SelectTrack;
        let Some(media) = self.media.clone() else {
            let error = EngineError::invalid_state("cannot switch tracks: no media info");
            self.complete_error(request_id, op, &error);
            return;
        };
        let Some(source) = self.source.clone() else {
            let error = EngineError::invalid_state("cannot switch tracks: no source loaded");
            self.complete_error(request_id, op, &error);
            return;
        };
        let Some(target) = media
            .tracks
            .iter()
            .find(|track| track.index == index && track.kind == kind)
        else {
            // 轨道表是加载时才有的动态状态，按契约只能在异步阶段拒绝
            let error = EngineError::invalid_argument(format!(
                "select_track: no {:?} track with index {} in this file",
                kind, index
            ));
            self.complete_error(request_id, op, &error);
            return;
        };
        if target.selected {
            // 幂等：重复选同一条轨不重开管线，也不重发 file_loaded
            self.complete_ok(request_id, op);
            return;
        }

        let mut selection = current_selection(self.media.as_ref());
        match kind {
            // 视频轨与音轨走同一条重开路径：分辨率/像素格式的变化由渲染器在
            // 下一帧上传时按帧的 display_width/height 重建纹理与 OverlayArea，
            // Surface 属于宿主窗口，不因视频分辨率变化而自动 resize
            TrackKind::Video => selection.video = Some(index as usize),
            TrackKind::Audio => selection.audio = Some(index as usize),
            TrackKind::Subtitle => selection.subtitle = Some(index as usize),
        }

        // ended/stopped 的位置就是终点，重开只回到 0 才合理（与 play 重启同义）
        let (resume, position_ms) = match self.state {
            PlayerState::Ended | PlayerState::Stopped => (PlayerState::Paused, 0),
            current => (current, self.pinned_position_ms()),
        };

        self.cancel_pending_seek(CommandStatus::Cancelled);
        self.cancel_pending_restart(CommandStatus::Superseded);
        self.retire_current_pipeline();
        self.load_generation += 1;
        self.pending_switch = Some(PendingSwitch {
            resume,
            position_ms,
            seek_tag: None,
        });
        self.pending_restart = Some(PendingRestart { request_id, op });
        self.start_load_job(request_id, op, source, LoadPurpose::SwitchTrack, selection);

        self.set_state(PlayerState::Loading, StateChangeReason::Load);
        self.publish();
    }

    /// 切解码方式：有活管线（ready/playing/paused）时按新策略重开并落回原状态；
    /// 其余状态只持久化设置，下一次打开或重开时生效。
    ///
    /// 重开不重发 `file_loaded`（文件与轨道都没变），位置由 PendingSwitch 钉住，
    /// 恢复用内部 exact seek，客户端只为这条命令看到一个 `command_completed`。
    fn cmd_set_decode_mode(&mut self, request_id: u64, mode: DecodeMode) {
        let op = CommandOp::SetDecodeMode;
        if mode == self.decode_mode {
            // 幂等：重复设置同一种方式不重开管线
            // 例外：ZeroCopy 可能被降级为 Auto（如未 attach surface 时 load），
            // 此时 decode_mode 已是 ZeroCopy 但管线实际未运行零拷贝，需要重开
            if mode != DecodeMode::ZeroCopy
                || self
                    .pipeline
                    .as_ref()
                    .is_some_and(|p| p.decode_is_zero_copy())
            {
                self.complete_ok(request_id, op);
                return;
            }
        }
        self.decode_mode = mode;

        let reopen = matches!(
            self.state,
            PlayerState::Ready | PlayerState::Playing | PlayerState::Paused
        );
        if !reopen {
            self.publish();
            self.emit_settings();
            self.complete_ok(request_id, op);
            return;
        }

        let Some(source) = self.source.clone() else {
            let error = EngineError::invalid_state("cannot switch decode mode: no source loaded");
            self.complete_error(request_id, op, &error);
            return;
        };
        let resume = self.state;
        let position_ms = self.pinned_position_ms();

        self.cancel_pending_seek(CommandStatus::Cancelled);
        self.cancel_pending_restart(CommandStatus::Superseded);
        self.retire_current_pipeline();
        self.load_generation += 1;
        self.pending_switch = Some(PendingSwitch {
            resume,
            position_ms,
            seek_tag: None,
        });
        self.pending_restart = Some(PendingRestart { request_id, op });
        self.start_load_job(
            request_id,
            op,
            source,
            LoadPurpose::SwitchDecode,
            current_selection(self.media.as_ref()),
        );

        self.set_state(PlayerState::Loading, StateChangeReason::Load);
        self.publish();
    }

    fn cmd_set_speed(&mut self, request_id: u64, speed: f64) {
        let op = CommandOp::SetSpeed;
        let clamped = speed.clamp(0.25, 4.0);
        self.speed = clamped;
        if let Some(pipeline) = &self.pipeline {
            pipeline.set_speed(clamped);
        }
        self.publish();
        self.emit_settings();
        self.complete_ok(request_id, op);
    }

    fn cmd_screenshot(&mut self, request_id: u64, with_subtitle: bool, with_danmaku: bool) {
        let op = CommandOp::Screenshot;
        if self.pipeline.is_none() {
            self.complete_error(
                request_id,
                op,
                &EngineError::invalid_state("no pipeline for screenshot"),
            );
            return;
        }
        let shared = self.shared.clone();
        let trace_id = shared.trace_id;
        let trace = crate::engine::worker_span(trace_id);
        #[allow(clippy::result_large_err)]
        let result = std::thread::Builder::new()
            .name(format!("dyl-screenshot-{trace_id}"))
            .spawn(move || {
                let _trace = trace.enter();
                let result = shared
                    .output
                    .capture_screenshot(with_subtitle, with_danmaku)
                    .map_err(EngineError::from);
                shared
                    .control_tx
                    .send(ControlMsg::ScreenshotDone { request_id, result })
            });
        match result {
            Ok(_) => {}
            Err(e) => {
                self.complete_error(
                    request_id,
                    op,
                    &EngineError::new(ErrorCode::Internal, format!("spawn screenshot: {e}")),
                );
            }
        }
    }

    fn cmd_set_subtitle_delay(&mut self, request_id: u64, delay_ms: i64) {
        let op = CommandOp::SetSubtitleDelay;
        self.subtitle_delay_ms = delay_ms;
        self.shared
            .overlays
            .subtitle
            .lock()
            .set_subtitle_delay(delay_ms);
        self.publish();
        self.emit_settings();
        self.complete_ok(request_id, op);
    }

    fn cmd_set_audio_delay(&mut self, request_id: u64, delay_ms: i64) {
        let op = CommandOp::SetAudioDelay;
        self.audio_delay_ms = delay_ms;
        if let Some(pipeline) = &self.pipeline {
            pipeline.set_audio_delay(delay_ms);
        }
        self.publish();
        self.emit_settings();
        self.complete_ok(request_id, op);
    }

    fn cmd_set_ab_loop(&mut self, request_id: u64, a_ms: Option<u64>, b_ms: Option<u64>) {
        let op = CommandOp::SetAbLoop;
        let ab_loop = match (a_ms, b_ms) {
            (None, None) => None,
            (Some(a), Some(b)) if a < b => Some(AbLoop { a_ms: a, b_ms: b }),
            _ => {
                self.complete_error(
                    request_id,
                    op,
                    &EngineError::invalid_argument(
                        "ab_loop requires both a_ms and b_ms with a_ms < b_ms, or neither to clear",
                    ),
                );
                return;
            }
        };
        // 换区间或清除时，在途的内部 seek 作废，避免旧目标落地后污染位置
        self.ab_seek_tag = None;
        self.ab_loop = ab_loop;
        self.publish();
        self.emit_settings();
        self.complete_ok(request_id, op);
    }

    fn cmd_seek_chapter(&mut self, request_id: u64, index: u32) {
        let op = CommandOp::SeekChapter;
        let Some(chapter) = self.chapters.iter().find(|c| c.index == index) else {
            self.complete_error(
                request_id,
                op,
                &EngineError::invalid_argument(format!("chapter index {index} not found")),
            );
            return;
        };
        self.cmd_seek(
            request_id,
            op,
            Some(chapter.start_ms),
            None,
            SeekMode::Exact,
        );
    }

    fn cmd_set_sync_config(&mut self, request_id: u64, config: Option<SyncConfig>) {
        let op = CommandOp::SetSyncConfig;
        self.sync_config = config.unwrap_or_default();
        if let Some(pipeline) = &self.pipeline {
            pipeline.set_sync_config(&self.sync_config);
        }
        self.publish();
        self.emit_settings();
        self.complete_ok(request_id, op);
    }

    fn cmd_set_upscale(&mut self, request_id: u64, upscaler: Upscaler) {
        let op = CommandOp::SetUpscale;
        self.shared.set_upscaler(upscaler);
        self.shared.output.set_upscale(UpscaleConfig {
            upscaler: render_upscaler(upscaler),
            ..Default::default()
        });
        self.publish();
        self.emit_settings();
        self.complete_ok(request_id, op);
    }

    // ── Worker 回调 ─────────────────────────────────────────────

    fn handle_load_done(&mut self, outcome: LoadOutcome) {
        match outcome {
            LoadOutcome::Ready(mut ready) => {
                if ready.generation != self.load_generation || !self.pending_matches(&ready) {
                    return;
                }
                if let Err(error) = self.adopt_prepared(&mut ready) {
                    self.handle_load_failure(
                        ready.generation,
                        ready.request_id,
                        ready.op,
                        ready.purpose,
                        error,
                    );
                    return;
                }
                match ready.purpose {
                    LoadPurpose::LoadFile => {
                        self.pending_load = None;
                        self.position_ms = 0;
                        self.last_error = None;
                        // A/B 点属于旧文件的时间轴，新文件不带入
                        self.ab_loop = None;
                        self.ab_seek_tag = None;
                        self.events.emit(Event::FileLoaded(FileLoaded {
                            request_id: ready.request_id,
                            source: ready.source.clone(),
                            duration_ms: ready.duration_ms,
                            media: ready.media.clone(),
                        }));
                        if ready.font_missing {
                            self.events.emit(Event::Warning(Warning {
                                code: "font_missing".into(),
                                message: "no system font available: subtitles and danmaku will not render"
                                    .into(),
                            }));
                        }
                        self.set_state(PlayerState::Ready, StateChangeReason::Load);
                        self.publish();
                        self.complete_ok(ready.request_id, ready.op);
                    }
                    LoadPurpose::RestartPlay => {
                        self.pending_restart = None;
                        if let Some(pipeline) = &self.pipeline {
                            pipeline.resume();
                        }
                        self.position_ms = 0;
                        self.set_state(PlayerState::Playing, StateChangeReason::Restart);
                        self.publish();
                        self.emit_position(0);
                        self.complete_ok(ready.request_id, ready.op);
                    }
                    LoadPurpose::RestartSeek => {
                        self.pending_restart = None;
                        self.position_ms = self
                            .pending_seek
                            .as_ref()
                            .map(|pending| pending.from_ms)
                            .unwrap_or(self.position_ms);
                        self.set_state(PlayerState::Paused, StateChangeReason::Seek);
                        self.publish();

                        let request = self.pending_seek.as_ref().map(|pending| SeekRequest {
                            target: pending.to_ms as f64 / 1000.0,
                            from: 0.0,
                            tag: pending.tag,
                            exact: pending.mode == SeekMode::Exact,
                        });
                        match (request, self.pipeline.as_ref()) {
                            (Some(request), Some(pipeline)) => {
                                *pipeline.seek_request.lock() = Some(request);
                            }
                            _ => {
                                let error = EngineError::invalid_state(
                                    "restart seek lost its pending request",
                                );
                                self.complete_error(ready.request_id, ready.op, &error);
                            }
                        }
                    }
                    LoadPurpose::SwitchTrack => {
                        self.pending_restart = None;
                        let Some(switch) = self.pending_switch.clone() else {
                            let error =
                                EngineError::invalid_state("track switch lost its pending request");
                            self.complete_error(ready.request_id, ready.op, &error);
                            return;
                        };
                        // 换轨后的真相全在 media 里，所以复用 file_loaded 而不是新增事件类型
                        self.events.emit(Event::FileLoaded(FileLoaded {
                            request_id: ready.request_id,
                            source: ready.source.clone(),
                            duration_ms: ready.duration_ms,
                            media: ready.media.clone(),
                        }));
                        self.restore_switched_pipeline(&ready, switch);
                    }
                    LoadPurpose::SwitchDecode => {
                        self.pending_restart = None;
                        let Some(switch) = self.pending_switch.clone() else {
                            let error = EngineError::invalid_state(
                                "decode switch lost its pending request",
                            );
                            self.complete_error(ready.request_id, ready.op, &error);
                            return;
                        };
                        // 文件、轨道、时长全都没变，没有 file_loaded 可发；新真相是
                        // 快照里的 decode.backend
                        self.restore_switched_pipeline(&ready, switch);
                    }
                }
            }
            LoadOutcome::Failed {
                generation,
                request_id,
                op,
                purpose,
                error,
            } => self.handle_load_failure(generation, request_id, op, purpose, error),
        }
    }

    fn handle_load_failure(
        &mut self,
        generation: u64,
        request_id: u64,
        op: CommandOp,
        purpose: LoadPurpose,
        error: EngineError,
    ) {
        if generation != self.load_generation {
            return;
        }
        match purpose {
            LoadPurpose::LoadFile => {
                if !self
                    .pending_load
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == request_id)
                {
                    return;
                }
                self.pending_load = None;
                self.source = None;
                self.media = None;
                self.duration_ms = 0;
                self.position_ms = 0;
                self.record_error(&error);
                self.set_state(PlayerState::Error, StateChangeReason::Error);
                self.publish();
                self.complete_error(request_id, op, &error);
            }
            LoadPurpose::RestartPlay
            | LoadPurpose::RestartSeek
            | LoadPurpose::SwitchTrack
            | LoadPurpose::SwitchDecode => {
                if !self
                    .pending_restart
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == request_id)
                {
                    return;
                }
                self.pending_restart = None;
                self.pending_seek = None;
                // 新管线没起来，位置钉再无兑现可能；旧管线已退役，只能落 error
                self.pending_switch = None;
                self.record_error(&error);
                self.set_state(PlayerState::Error, StateChangeReason::Error);
                self.publish();
                self.complete_error(request_id, op, &error);
            }
        }
    }

    /// 重开（换轨/切解码方式）完成后的共同收尾：落回原状态、恢复位置、按需恢复播放。
    /// 调用方负责 `file_loaded` 之类与用途相关的语义事件。
    fn restore_switched_pipeline(&mut self, ready: &crate::load::LoadReady, switch: PendingSwitch) {
        let landing = switch.resume;
        self.position_ms = switch.position_ms;
        self.set_state(
            landing,
            if landing == PlayerState::Playing {
                StateChangeReason::Restart
            } else {
                StateChangeReason::Load
            },
        );
        // 位置恢复只是内部管道：注入 exact seek 但不建 pending_seek，
        // 客户端为这条命令只看到一个 command_completed
        if switch.position_ms > 0 {
            let tag = self.next_seek_tag();
            if let Some(pending) = self.pending_switch.as_mut() {
                pending.seek_tag = Some(tag);
            }
            if let Some(pipeline) = &self.pipeline {
                *pipeline.seek_request.lock() = Some(SeekRequest {
                    target: switch.position_ms as f64 / 1000.0,
                    from: 0.0,
                    tag,
                    exact: true,
                });
            } else {
                self.pending_switch = None;
            }
        } else {
            self.pending_switch = None;
        }
        if landing == PlayerState::Playing {
            if let Some(pipeline) = &self.pipeline {
                pipeline.resume();
            }
        }
        // 仍在钉住位置时发布：新管线一个画面都没出，live 读到的是 0
        self.publish();
        self.complete_ok(ready.request_id, ready.op);
    }

    fn pending_matches(&self, ready: &crate::load::LoadReady) -> bool {
        match ready.purpose {
            LoadPurpose::LoadFile => self
                .pending_load
                .as_ref()
                .is_some_and(|pending| pending.request_id == ready.request_id),
            LoadPurpose::RestartPlay
            | LoadPurpose::RestartSeek
            | LoadPurpose::SwitchTrack
            | LoadPurpose::SwitchDecode => self
                .pending_restart
                .as_ref()
                .is_some_and(|pending| pending.request_id == ready.request_id),
        }
    }

    fn adopt_prepared(&mut self, ready: &mut crate::load::LoadReady) -> Result<(), EngineError> {
        match ready.purpose {
            LoadPurpose::LoadFile => self.shared.overlays.reset_for_new_media(),
            // 同一文件重开：外挂字幕保留，内嵌字幕事件由新管线重新喂入
            LoadPurpose::RestartPlay
            | LoadPurpose::RestartSeek
            | LoadPurpose::SwitchTrack
            | LoadPurpose::SwitchDecode => self.shared.overlays.reset_embedded_subtitle(),
        }
        if let Some(font_data) = ready.system_font.take() {
            let first_font = !self
                .shared
                .font_loaded
                .swap(true, std::sync::atomic::Ordering::AcqRel);
            if first_font {
                self.shared
                    .overlays
                    .install_danmaku_font(font_data.as_slice());
            }
            *self.shared.font_data.lock() = Some(font_data);
        }
        self.shared
            .output
            .set_overlays(self.shared.overlays.overlays());
        let prepared = ready
            .prepared
            .take()
            .ok_or_else(|| EngineError::invalid_state("load result has no prepared pipeline"))?;
        let previous_gpu_flag = self.shared.gpu_texture_disabled.lock().clone();
        *self.shared.gpu_texture_disabled.lock() = Some(prepared.gpu_texture_disabled_flag());
        let pipeline = match prepared.start(self.shared.output.clone()) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                *self.shared.gpu_texture_disabled.lock() = previous_gpu_flag;
                return Err(error.into());
            }
        };

        self.session = ready.session;
        self.pipeline = Some(pipeline);
        self.source = Some(ready.source.clone());
        self.media = Some(ready.media.clone());
        self.duration_ms = ready.duration_ms;
        self.chapters = ready.chapters.clone();
        if let Some(pipeline) = &self.pipeline {
            pipeline.set_volume(self.volume);
            pipeline.set_mute(self.muted);
            pipeline.set_speed(self.speed);
            pipeline.set_audio_delay(self.audio_delay_ms);
            pipeline.set_sync_config(&self.sync_config);
        }
        Ok(())
    }

    fn handle_overlay_done(&mut self, outcome: OverlayOutcome) {
        if !self.overlay_pending_matches(outcome.kind, outcome.request_id, outcome.generation) {
            return;
        }
        self.clear_pending_overlay(outcome.kind, outcome.request_id);
        match outcome.result {
            Ok((_count, payload)) => {
                let count = match payload {
                    PreparedOverlay::Subtitle(parsed) => {
                        self.shared.overlays.apply_subtitle(parsed)
                    }
                    PreparedOverlay::Danmaku(prepared) => {
                        self.shared.overlays.apply_danmaku(prepared)
                    }
                };
                // 加载即展示：用户点了"加载字幕"却看不到内容会更困惑。
                // 只有可见性真的从 false 变 true 才算设置变化，避免多发 settings_changed
                let mut visibility_changed = false;
                match outcome.kind {
                    OverlayKind::Subtitle => {
                        self.subtitle_loaded = true;
                        self.subtitle_source = Some(outcome.path.clone());
                        if !self.subtitle_visible {
                            self.subtitle_visible = true;
                            self.shared.overlays.set_subtitle_visible(true);
                            visibility_changed = true;
                        }
                    }
                    OverlayKind::Danmaku => {
                        self.danmaku_loaded = true;
                        self.danmaku_source = Some(outcome.path.clone());
                        self.danmaku_count = count as u64;
                        if !self.danmaku_visible {
                            self.danmaku_visible = true;
                            self.shared.overlays.set_danmaku_visible(true);
                            visibility_changed = true;
                        }
                    }
                }
                self.publish();
                if visibility_changed {
                    self.emit_settings();
                }
                let result = match outcome.kind {
                    OverlayKind::Subtitle => serde_json::json!({ "events": count }),
                    OverlayKind::Danmaku => serde_json::json!({ "count": count }),
                };
                self.complete_with_result(outcome.request_id, outcome.op, result);
            }
            Err(error) => self.complete_error(outcome.request_id, outcome.op, &error),
        }
    }

    fn handle_screenshot_done(&mut self, request_id: u64, result: Result<String, EngineError>) {
        let op = CommandOp::Screenshot;
        match result {
            Ok(path) => {
                let result = serde_json::json!({ "path": path });
                self.complete_with_result(request_id, op, result);
            }
            Err(error) => self.complete_error(request_id, op, &error),
        }
    }

    // ── Pipeline 内部事件 ───────────────────────────────────────

    fn handle_pipeline_event(&mut self, msg: PipelineEventMsg) {
        if msg.session != self.session {
            return;
        }
        match msg.event {
            PipelineEvent::Ended => self.on_ended(),
            PipelineEvent::SeekApplied {
                tag, position_secs, ..
            } => self.on_seek_applied(tag, position_secs),
            PipelineEvent::SeekFailed { tag, message } => self.on_seek_failed(tag, message),
            PipelineEvent::Warning { code, message } => self.on_pipeline_warning(code, message),
            PipelineEvent::Error { code, message } => self.on_pipeline_error(code, message),
        }
    }

    fn on_ended(&mut self) {
        if self.state != PlayerState::Playing {
            return;
        }
        self.position_ms = self.duration_ms;
        self.set_state(PlayerState::Ended, StateChangeReason::Eof);
        self.publish();
        self.emit_position(self.duration_ms);
        if let Some(pending) = self.pending_seek.take() {
            let error = EngineError::new(ErrorCode::Pipeline, "seek did not complete before EOF");
            self.complete_error(pending.request_id, pending.op, &error);
        }
        self.flush_superseded();
        self.retire_current_pipeline();
    }

    fn on_seek_applied(&mut self, tag: u64, position_secs: f64) {
        // AB 循环的内部 seek：没有对应命令，只把位置更新到落地点，
        // 不发 SeekCompleted / command_completed
        if self.ab_seek_tag == Some(tag) {
            self.ab_seek_tag = None;
            let mut actual_ms = secs_to_ms(position_secs);
            if self.duration_ms > 0 {
                actual_ms = actual_ms.min(self.duration_ms);
            }
            self.position_ms = actual_ms;
            self.publish();
            self.emit_position(actual_ms);
            return;
        }

        // 换轨的位置恢复走的是内部 seek（不建 pending_seek）：它一落地就解除位置钉，
        // 快照改读真实位置。这条命令自己只有那一个 command_completed。
        if let Some(pending) = self.pending_switch.as_mut() {
            if pending.seek_tag == Some(tag) {
                // seek 落地：钉住目标位置而非 pipeline 报告的关键帧位置，
                // 等 publish 时 live 追上目标才解除位置钉
                pending.seek_tag = None;
                self.position_ms = pending.position_ms;
                self.publish();
            }
        }

        let Some(pending) = self
            .pending_seek
            .as_ref()
            .filter(|pending| pending.tag == tag)
            .cloned()
        else {
            return;
        };
        self.pending_seek = None;

        let mut actual_ms = secs_to_ms(position_secs);
        if self.duration_ms > 0 {
            actual_ms = actual_ms.min(self.duration_ms);
        }
        self.position_ms = actual_ms;
        self.events.emit(Event::SeekCompleted(SeekCompleted {
            request_id: pending.request_id,
            from_ms: pending.from_ms,
            to_ms: pending.to_ms,
            actual_ms,
            mode: pending.mode,
        }));
        self.complete_ok(pending.request_id, pending.op);
        self.flush_superseded();
        self.publish();
        self.emit_position(actual_ms);
    }

    fn on_seek_failed(&mut self, tag: u64, message: String) {
        // AB 循环内部 seek 失败：解除记账即可，下一次 tick 到 B 点会重试
        if self.ab_seek_tag == Some(tag) {
            self.ab_seek_tag = None;
            return;
        }
        let Some(pending) = self
            .pending_seek
            .as_ref()
            .filter(|pending| pending.tag == tag)
            .cloned()
        else {
            return;
        };
        self.pending_seek = None;
        let error = EngineError::new(ErrorCode::Pipeline, message);
        self.complete_error(pending.request_id, pending.op, &error);
        self.flush_superseded();
    }

    /// 非致命告警：解码器运行中回退软解等，播放继续，只通知并刷新快照
    fn on_pipeline_warning(&mut self, code: String, message: String) {
        self.events.emit(Event::Warning(Warning { code, message }));
        // 解码后端可能在告警之前刚变了（硬解 → 软解），快照必须说真话
        self.publish();
    }

    fn on_pipeline_error(&mut self, code: ErrorCode, message: String) {
        if !matches!(
            self.state,
            PlayerState::Ready | PlayerState::Playing | PlayerState::Paused | PlayerState::Ended
        ) {
            return;
        }
        self.position_ms = self.live_position_ms();
        self.set_state(PlayerState::Error, StateChangeReason::Error);
        self.record_error(&EngineError::new(code, message.clone()));
        self.events.emit(Event::Error(ErrorEvent {
            code,
            code_num: code.as_i32(),
            message,
            fatal: true,
        }));
        if let Some(pending) = self.pending_seek.take() {
            let error =
                EngineError::new(ErrorCode::Pipeline, "pipeline failed before seek completed");
            self.complete_error(pending.request_id, pending.op, &error);
        }
        self.flush_superseded();
        self.retire_current_pipeline();
        self.publish();
    }

    fn build_diag(&self) -> ControlDiag {
        let (pipeline_diag, avsync_diag) = match &self.pipeline {
            Some(p) => (Some(p.inspect()), Some(p.avsync.inspect())),
            None => (None, None),
        };
        ControlDiag {
            state: self.state,
            session: self.session,
            load_generation: self.load_generation,
            has_pending_load: self.pending_load.is_some(),
            has_pending_restart: self.pending_restart.is_some(),
            has_pending_seek: self.pending_seek.is_some(),
            has_pending_switch: self.pending_switch.is_some(),
            pending_seek_tag: self.pending_seek.as_ref().map(|s| s.tag),
            pending_seek_to_ms: self.pending_seek.as_ref().map(|s| s.to_ms),
            superseded_seeks_len: self.superseded_seeks.len(),
            ab_seek_tag: self.ab_seek_tag,
            has_pipeline: self.pipeline.is_some(),
            pipeline: pipeline_diag,
            avsync: avsync_diag,
        }
    }

    fn on_tick(&mut self) {
        if self.state != PlayerState::Playing || self.pipeline.is_none() {
            return;
        }
        // Surface lost 检测：仅在 Playing 状态下检查，因为渲染线程只在 Playing 时
        // present 帧（paused 时无 present 调用，不会触发 wgpu::CurrentSurfaceTexture::Lost）。
        if self.shared.output.take_surface_lost() {
            let kind = {
                let mut runtime = self.shared.surface.lock();
                runtime.status = SurfaceStatus::Lost;
                runtime.kind
            };
            tracing::error!("Surface lost detected (GPU device removed or window destroyed)");
            if let Some(kind) = kind {
                self.events
                    .emit(Event::SurfaceDetached(SurfaceDetached { kind }));
            }
            self.publish();
        }
        if let Some(ab) = self.ab_loop {
            if self.pending_seek.is_none()
                && self.pending_switch.is_none()
                && self.ab_seek_tag.is_none()
            {
                let live = self.live_position_ms();
                if live >= ab.b_ms {
                    let Some(pipeline) = self.pipeline.as_ref().map(PipelineHandle::clone_arc)
                    else {
                        return;
                    };
                    let tag = self.next_seek_tag();
                    *pipeline.seek_request.lock() = Some(SeekRequest {
                        target: ab.a_ms as f64 / 1000.0,
                        from: live as f64 / 1000.0,
                        tag,
                        exact: true,
                    });
                    self.ab_seek_tag = Some(tag);
                }
            }
        }
        self.publish();
        self.emit_position(self.position_ms);
    }

    // ── 待处理请求与 pipeline 生命周期 ─────────────────────────

    fn start_load_job(
        &mut self,
        request_id: u64,
        op: CommandOp,
        source: String,
        purpose: LoadPurpose,
        selection: TrackSelection,
    ) {
        self.next_session += 1;
        self.session = self.next_session;
        let job = LoadJob {
            generation: self.load_generation,
            request_id,
            op,
            source,
            source_options: self.source_options.clone(),
            purpose,
            session: self.session,
            selection,
            decode_mode: self.decode_mode,
        };
        spawn_load(self.shared.clone(), job);
    }

    fn retire_current_pipeline(&mut self) {
        // 退役的管线不可能再报告它在途的 seek，位置钉也就没了兑现对象
        self.pending_switch = None;
        self.ab_seek_tag = None;
        if let Some(pipeline) = self.pipeline.take() {
            self.shared.retire_pipeline(pipeline.into_arc());
        }
    }

    fn next_seek_tag(&mut self) -> u64 {
        self.seek_tag_seq += 1;
        self.seek_tag_seq
    }

    fn supersede_overlay_load(&mut self, kind: OverlayKind, status: CommandStatus) -> u64 {
        let generation = match kind {
            OverlayKind::Subtitle => {
                self.subtitle_generation += 1;
                self.subtitle_generation
            }
            OverlayKind::Danmaku => {
                self.danmaku_generation += 1;
                self.danmaku_generation
            }
        };
        let pending = match kind {
            OverlayKind::Subtitle => self.pending_subtitle_overlay.take(),
            OverlayKind::Danmaku => self.pending_danmaku_overlay.take(),
        };
        if let Some(pending) = pending {
            self.complete(pending.request_id, pending.op, status);
        }
        generation
    }

    fn clear_pending_overlay(&mut self, kind: OverlayKind, request_id: u64) {
        let pending = match kind {
            OverlayKind::Subtitle => self.pending_subtitle_overlay.as_mut(),
            OverlayKind::Danmaku => self.pending_danmaku_overlay.as_mut(),
        };
        if pending.is_some_and(|pending| pending.request_id == request_id) {
            match kind {
                OverlayKind::Subtitle => self.pending_subtitle_overlay = None,
                OverlayKind::Danmaku => self.pending_danmaku_overlay = None,
            }
        }
    }

    fn overlay_pending_matches(&self, kind: OverlayKind, request_id: u64, generation: u64) -> bool {
        let pending = match kind {
            OverlayKind::Subtitle => self.pending_subtitle_overlay,
            OverlayKind::Danmaku => self.pending_danmaku_overlay,
        };
        let current_generation = match kind {
            OverlayKind::Subtitle => self.subtitle_generation,
            OverlayKind::Danmaku => self.danmaku_generation,
        };
        pending.is_some_and(|pending| {
            pending.request_id == request_id && pending.generation == generation
        }) && current_generation == generation
    }

    fn cancel_pending_load(&mut self, status: CommandStatus) {
        if let Some(pending) = self.pending_load.take() {
            self.complete(pending.request_id, pending.op, status);
        }
    }

    fn cancel_pending_restart(&mut self, status: CommandStatus) {
        if let Some(pending) = self.pending_restart.take() {
            if self
                .pending_seek
                .as_ref()
                .is_some_and(|seek| seek.request_id == pending.request_id)
            {
                self.pending_seek = None;
            }
            self.complete(pending.request_id, pending.op, status);
        }
    }

    fn cancel_pending_seek(&mut self, status: CommandStatus) {
        if let Some(pending) = self.pending_seek.take() {
            self.complete(pending.request_id, pending.op, status);
        }
        let superseded = std::mem::take(&mut self.superseded_seeks);
        for pending in superseded {
            self.complete(pending.request_id, pending.op, status);
        }
    }

    fn flush_superseded(&mut self) {
        let pending = std::mem::take(&mut self.superseded_seeks);
        for seek in pending {
            self.complete(seek.request_id, seek.op, CommandStatus::Superseded);
        }
    }

    // ── 快照与事件 ─────────────────────────────────────────────

    fn live_position_ms(&self) -> u64 {
        self.pipeline
            .as_ref()
            .map(|pipeline| secs_to_ms(pipeline.current_position_secs()))
            .unwrap_or(self.position_ms)
    }

    /// 对外位置：重开后的位置钉未落地时不能读新管线（它还没出画面，live 是 0），
    /// 否则连续两次重开（如快切两次解码方式）会把恢复位置从钉住的进度改成 0
    fn pinned_position_ms(&self) -> u64 {
        if self.pending_switch.is_some() {
            self.position_ms
        } else {
            self.live_position_ms()
        }
    }

    fn seek_target(&self, position_ms: Option<u64>, delta_ms: Option<i64>) -> u64 {
        let upper: i128 = if self.duration_ms > 0 {
            self.duration_ms as i128
        } else {
            i64::MAX as i128
        };
        let raw: i128 = match (position_ms, delta_ms) {
            (Some(position), _) => position as i128,
            (None, Some(delta)) => self.pinned_position_ms() as i128 + delta as i128,
            _ => 0,
        };
        raw.clamp(0, upper) as u64
    }

    fn publish(&mut self) {
        let position_ms = match self.state {
            PlayerState::Ended => self.duration_ms,
            // 换轨刚重开时新管线还没出任何画面，live 会读到 0，进度条就会掉回开头
            // 再弹回来；位置钉一直到恢复用的 seek 落地才解除
            PlayerState::Ready | PlayerState::Playing | PlayerState::Paused
                if self.pending_switch.is_some() =>
            {
                // seek 已落地后，live 追上目标（或到 EOF）才解除位置钉，
                // 避免 exact seek 到关键帧的过渡中快照暴露关键帧位置
                let seek_landed = self
                    .pending_switch
                    .as_ref()
                    .is_some_and(|p| p.seek_tag.is_none());
                if seek_landed {
                    let live = self.live_position_ms();
                    let at_eof = self.duration_ms > 0 && live >= self.duration_ms;
                    if live >= self.position_ms || at_eof {
                        self.pending_switch = None;
                        self.position_ms = live;
                        live
                    } else {
                        self.position_ms
                    }
                } else {
                    self.position_ms
                }
            }
            PlayerState::Ready | PlayerState::Playing | PlayerState::Paused => {
                let live = self.live_position_ms();
                self.position_ms = live;
                live
            }
            _ => self.position_ms,
        };
        let surface = self.shared.surface.lock().snapshot();
        let stats = self.shared.output.stats();
        // 直通探测可能回退 PCM，快照必须报实际模式而不是请求模式。
        let mut media = self.media.clone();
        if let Some(pipeline) = &self.pipeline {
            if let Some(audio) = media.as_mut().and_then(|m| m.audio.as_mut()) {
                audio.mode = Some(pipeline.audio_mode().as_str().to_string());
            }
        }
        let (backend, device) = match self
            .pipeline
            .as_ref()
            .and_then(|pipeline| pipeline.decode_device())
        {
            Some(device) => {
                let is_zc = self
                    .pipeline
                    .as_ref()
                    .map(|p| p.decode_is_zero_copy())
                    .unwrap_or(false);
                if is_zc {
                    (DecodeBackend::ZeroCopy, Some(device))
                } else {
                    (DecodeBackend::Hardware, Some(device))
                }
            }
            None => (DecodeBackend::Software, None),
        };
        let snapshot = Snapshot {
            schema: SCHEMA_VERSION,
            state: self.state,
            position_ms,
            duration_ms: self.duration_ms,
            volume: self.volume,
            muted: self.muted,
            speed: self.speed,
            decode: DecodeSnapshot {
                mode: self.decode_mode,
                backend,
                device,
            },
            source: self.source.clone(),
            media,
            subtitle: SubtitleSnapshot {
                loaded: self.subtitle_loaded,
                visible: self.subtitle_visible,
                source: self.subtitle_source.clone(),
            },
            subtitle_delay_ms: self.subtitle_delay_ms,
            audio_delay_ms: self.audio_delay_ms,
            danmaku: DanmakuSnapshot {
                loaded: self.danmaku_loaded,
                visible: self.danmaku_visible,
                opacity: self.danmaku_opacity,
                count: self.danmaku_count,
                source: self.danmaku_source.clone(),
            },
            ab_loop: self.ab_loop,
            chapters: self.chapters.clone(),
            sync_config: self.sync_config.clone(),
            surface,
            stats: StatsSnapshot {
                rendered_frames: stats.rendered_frames,
                dropped_frames: stats.dropped_frames,
            },
            last_error: self.last_error.clone(),
        };
        self.shared.publish(snapshot);
    }

    fn set_state(&mut self, to: PlayerState, reason: StateChangeReason) {
        let from = self.state;
        if from == to {
            return;
        }
        self.state = to;
        self.events
            .emit(Event::StateChanged(StateChanged { from, to, reason }));
    }

    fn emit_position(&mut self, position_ms: u64) {
        self.events
            .emit(Event::PositionChanged(PositionChanged { position_ms }));
    }

    fn emit_settings(&mut self) {
        self.events.emit(Event::SettingsChanged(SettingsChanged {
            volume: self.volume,
            muted: self.muted,
            speed: self.speed,
            decode_mode: self.decode_mode,
            subtitle_visible: self.subtitle_visible,
            subtitle_delay_ms: self.subtitle_delay_ms,
            audio_delay_ms: self.audio_delay_ms,
            danmaku_visible: self.danmaku_visible,
            danmaku_opacity: self.danmaku_opacity,
            sync_config: self.sync_config.clone(),
        }));
    }

    fn record_error(&mut self, error: &EngineError) {
        self.last_error = Some(SnapshotError {
            code: error.code,
            code_num: error.code.as_i32(),
            message: error.message.clone(),
        });
    }

    // ── command_completed ──────────────────────────────────────

    fn complete(&mut self, request_id: u64, op: CommandOp, status: CommandStatus) {
        self.shared.finish_command(request_id);
        self.events.emit(Event::CommandCompleted(CommandCompleted {
            request_id,
            op,
            status,
            error: None,
            result: None,
        }));
    }

    fn complete_ok(&mut self, request_id: u64, op: CommandOp) {
        self.complete(request_id, op, CommandStatus::Ok);
    }

    fn complete_with_result(&mut self, request_id: u64, op: CommandOp, result: serde_json::Value) {
        self.shared.finish_command(request_id);
        self.events.emit(Event::CommandCompleted(CommandCompleted {
            request_id,
            op,
            status: CommandStatus::Ok,
            error: None,
            result: Some(result),
        }));
    }

    fn complete_error(&mut self, request_id: u64, op: CommandOp, error: &EngineError) {
        self.shared.finish_command(request_id);
        self.events.emit(Event::CommandCompleted(CommandCompleted {
            request_id,
            op,
            status: CommandStatus::Error,
            error: Some(ErrorInfo::new(error.code)),
            result: None,
        }));
    }
}

fn secs_to_ms(secs: f64) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        0
    } else {
        (secs * 1000.0).round() as u64
    }
}

/// 快照里当前选中的轨道索引，用于把不想换的那几条原样带回新的 `open`
fn selected_index(media: &MediaInfo, kind: TrackKind) -> Option<usize> {
    media
        .tracks
        .iter()
        .find(|track| track.kind == kind && track.selected)
        .map(|track| track.index as usize)
}

/// 从 ended/stopped 重开（play/seek 重启）时也要带上当前选择：给 `default()`
/// 会让 demuxer 按 default 标记重选一遍，把用户选的音轨/字幕悄悄换掉。
fn current_selection(media: Option<&MediaInfo>) -> TrackSelection {
    match media {
        Some(media) => TrackSelection {
            video: selected_index(media, TrackKind::Video),
            audio: selected_index(media, TrackKind::Audio),
            subtitle: selected_index(media, TrackKind::Subtitle),
        },
        None => TrackSelection::default(),
    }
}

pub(crate) fn spawn_control(
    shared: Arc<EngineShared>,
    cmd_rx: Receiver<ControlMsg>,
    pipe_rx: Receiver<PipelineEventMsg>,
    event_tx: crossbeam_channel::Sender<dyl_core::contract::EventEnvelope>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let trace_id = shared.trace_id;
    let trace = crate::engine::worker_span(trace_id);
    std::thread::Builder::new()
        .name(format!("dyl-engine-{trace_id}"))
        .spawn(move || {
            let _trace = trace.enter();
            ControlState::new(shared, event_tx).run(cmd_rx, pipe_rx)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlays::OverlayEngines;
    use dyl_danmaku::{DanmakuItem, DanmakuMode, PreparedDanmaku};
    use dyl_subtitle::parser::{ParsedSubtitleData, SubtitleFormat};
    use dyl_subtitle::{AssEvent, SubtitleEvent, TextEncoding};
    use std::sync::atomic::AtomicBool;

    fn control() -> (
        ControlState,
        Receiver<dyl_core::contract::EventEnvelope>,
        Arc<EngineShared>,
    ) {
        let (control_tx, _control_rx) = crossbeam_channel::bounded(8);
        let (pipe_tx, _pipe_rx) = crossbeam_channel::unbounded();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let shared = Arc::new(EngineShared::new(control_tx, pipe_tx));
        let control = ControlState::new(shared.clone(), event_tx);
        (control, event_rx, shared)
    }

    fn parsed_subtitle(text: &str) -> ParsedSubtitleData {
        let event = SubtitleEvent {
            start_time: 1.0,
            end_time: 2.0,
            text: text.into(),
            style: "Default".into(),
        };
        ParsedSubtitleData {
            events: vec![event.clone()],
            ass_events: vec![AssEvent::plain(event)],
            styles: std::collections::HashMap::new(),
            play_res: (640.0, 360.0),
            format: SubtitleFormat::Srt,
            encoding: TextEncoding::Utf8,
        }
    }

    fn prepared_danmaku(overlays: &OverlayEngines, text: &str) -> PreparedDanmaku {
        overlays.prepare_danmaku_layout(vec![DanmakuItem {
            time_ms: 1000,
            mode: DanmakuMode::ScrollRight,
            font_size: 25,
            color: 0xFFFFFF,
            text: text.into(),
        }])
    }

    #[test]
    fn stale_and_out_of_order_subtitle_results_do_not_commit() {
        let (mut control, events, shared) = control();
        control.state = PlayerState::Ready;
        shared.overlays.apply_subtitle(parsed_subtitle("current"));
        control.subtitle_loaded = true;
        control.subtitle_source = Some("current.srt".into());
        control.subtitle_generation = 2;
        control.pending_subtitle_overlay = Some(PendingOverlay {
            request_id: 2,
            op: CommandOp::LoadSubtitle,
            generation: 2,
        });

        control.handle_overlay_done(OverlayOutcome {
            request_id: 1,
            generation: 1,
            op: CommandOp::LoadSubtitle,
            path: "stale.srt".into(),
            kind: OverlayKind::Subtitle,
            result: Ok((1, PreparedOverlay::Subtitle(parsed_subtitle("stale")))),
        });
        assert_eq!(
            shared.overlays.subtitle.lock().shared_state().lock().events[0].text,
            "current"
        );
        assert_eq!(control.subtitle_source.as_deref(), Some("current.srt"));
        assert_eq!(
            control.pending_subtitle_overlay.unwrap().request_id,
            2,
            "旧结果不得清掉新请求"
        );
        assert!(
            events.try_recv().is_err(),
            "旧请求已 superseded，不得再发结局"
        );

        control.handle_overlay_done(OverlayOutcome {
            request_id: 2,
            generation: 2,
            op: CommandOp::LoadSubtitle,
            path: "latest.srt".into(),
            kind: OverlayKind::Subtitle,
            result: Ok((1, PreparedOverlay::Subtitle(parsed_subtitle("latest")))),
        });
        assert_eq!(
            shared.overlays.subtitle.lock().shared_state().lock().events[0].text,
            "latest"
        );
        assert_eq!(control.subtitle_source.as_deref(), Some("latest.srt"));
        assert!(control.pending_subtitle_overlay.is_none());
        assert!(matches!(
            events.try_recv().map(|envelope| envelope.event),
            Ok(Event::CommandCompleted(completed))
                if completed.request_id == 2 && completed.status == CommandStatus::Ok
        ));
    }

    #[test]
    fn stale_danmaku_result_does_not_replace_the_latest_accepted_load() {
        let (mut control, events, shared) = control();
        control.state = PlayerState::Ready;
        shared
            .overlays
            .apply_danmaku(prepared_danmaku(&shared.overlays, "current"));
        control.danmaku_loaded = true;
        control.danmaku_source = Some("current.xml".into());
        control.danmaku_generation = 2;
        control.pending_danmaku_overlay = Some(PendingOverlay {
            request_id: 2,
            op: CommandOp::LoadDanmaku,
            generation: 2,
        });

        control.handle_overlay_done(OverlayOutcome {
            request_id: 1,
            generation: 1,
            op: CommandOp::LoadDanmaku,
            path: "stale.xml".into(),
            kind: OverlayKind::Danmaku,
            result: Ok((
                1,
                PreparedOverlay::Danmaku(prepared_danmaku(&shared.overlays, "stale")),
            )),
        });
        assert_eq!(
            shared.overlays.danmaku.lock().shared_state().lock().items[0].text,
            "current"
        );
        assert_eq!(control.danmaku_source.as_deref(), Some("current.xml"));
        assert!(events.try_recv().is_err());

        control.handle_overlay_done(OverlayOutcome {
            request_id: 2,
            generation: 2,
            op: CommandOp::LoadDanmaku,
            path: "latest.xml".into(),
            kind: OverlayKind::Danmaku,
            result: Ok((
                1,
                PreparedOverlay::Danmaku(prepared_danmaku(&shared.overlays, "latest")),
            )),
        });
        assert_eq!(
            shared.overlays.danmaku.lock().shared_state().lock().items[0].text,
            "latest"
        );
        assert_eq!(control.danmaku_source.as_deref(), Some("latest.xml"));
        assert_eq!(control.danmaku_count, 1);
    }

    fn stale_prepared_pipeline() -> Option<crate::load::LoadReady> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tmp_verify/test_video.mp4");
        if !path.is_file() {
            return None;
        }
        let source = path.to_string_lossy().to_string();
        let mut demuxer = dyl_ffmpeg::FfmpegDemuxer::new();
        if demuxer
            .open_with(
                &source,
                &TrackSelection::default(),
                Arc::new(AtomicBool::new(false)),
                &SourceOptions::default(),
            )
            .is_err()
        {
            return None;
        }
        let (pipe_tx, _pipe_rx) = crossbeam_channel::bounded(8);
        let pipeline = dyl_pipeline::Pipeline::new_with_trace_id(pipe_tx, 1, 0);
        pipeline.pause();
        let prepared = pipeline
            .prepare(
                &source,
                Box::new(demuxer),
                1.0,
                None,
                None,
                None,
                None,
                dyl_ffmpeg::hwaccel::Policy::SoftwareOnly,
                None,
            )
            .expect("prepare sample pipeline");
        Some(crate::load::LoadReady {
            generation: 1,
            request_id: 1,
            op: CommandOp::LoadFile,
            purpose: LoadPurpose::LoadFile,
            source,
            session: 1,
            prepared: Some(prepared),
            media: MediaInfo {
                video: None,
                audio: None,
                tracks: vec![],
            },
            duration_ms: 1000,
            system_font: None,
            font_missing: false,
            chapters: vec![],
        })
    }

    #[test]
    fn stale_load_result_is_dropped_before_any_shared_commit() {
        let Some(ready) = stale_prepared_pipeline() else {
            return;
        };
        let (mut control, events, shared) = control();
        shared.overlays.apply_subtitle(parsed_subtitle("current"));
        let current_flag = Arc::new(AtomicBool::new(false));
        *shared.gpu_texture_disabled.lock() = Some(current_flag.clone());
        control.load_generation = 2;
        control.pending_load = Some(PendingLoad {
            request_id: 2,
            op: CommandOp::LoadFile,
        });

        control.handle_load_done(LoadOutcome::Ready(Box::new(ready)));

        assert_eq!(
            shared.overlays.subtitle.lock().shared_state().lock().events[0].text,
            "current"
        );
        assert!(Arc::ptr_eq(
            shared.gpu_texture_disabled.lock().as_ref().unwrap(),
            &current_flag
        ));
        assert_eq!(
            control.pending_load.unwrap().request_id,
            2,
            "旧 load 结果不得清掉新请求"
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn a_new_overlay_request_supersedes_the_previous_worker() {
        let (mut control, events, _shared) = control();
        control.pending_subtitle_overlay = Some(PendingOverlay {
            request_id: 7,
            op: CommandOp::LoadSubtitle,
            generation: 1,
        });
        control.subtitle_generation = 1;
        let generation =
            control.supersede_overlay_load(OverlayKind::Subtitle, CommandStatus::Superseded);
        assert_eq!(generation, 2);
        assert!(control.pending_subtitle_overlay.is_none());
        assert!(matches!(
            events.try_recv().map(|envelope| envelope.event),
            Ok(Event::CommandCompleted(completed))
                if completed.request_id == 7 && completed.status == CommandStatus::Superseded
        ));
    }
}
