//! 引擎门面 — 创建控制线程、命令入队、Surface 串行化与销毁。
//!
//! 控制线程独占状态写入；本文件只做同步校验、通道投递和 Surface 生命周期。
//! Surface 操作会阻塞在 GPU 初始化 / 渲染线程 ack 上，因此必须与命令通道
//! 分离：`attach_surface` 创建成功后才换入 `OutputSlot`，失败保留旧输出。

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TrySendError};
use dyl_core::contract::{
    Command, CommandEnvelope, CommandOp, DanmakuSnapshot, DecodeBackend, DecodeMode,
    DecodeSnapshot, ErrorCode, Event, EventEnvelope, PlayerState, Snapshot, StatsSnapshot,
    SubtitleSnapshot, SurfaceAttached, SurfaceDescriptor, SurfaceDetached, SurfaceResized,
    SurfaceStatus, SyncConfig, Upscaler, SCHEMA_VERSION,
};
use dyl_ffmpeg::GpuDeviceHandle;
use dyl_pipeline::{Pipeline, PipelineEventMsg};
use dyl_render::{NullOutput, OutputSlot, OutputStats, OverlayClock, VideoOutput};
use parking_lot::{Mutex, RwLock};

use crate::control::spawn_control;
use crate::error::EngineError;
use crate::load::LoadOutcome;
use crate::output::{
    create_output, ensure_supported, surface_handle, HostFrameSink, HostOutputHandles,
    HostVideoOutput, SurfaceRuntime,
};
use crate::overlays::{OverlayEngines, OverlayHandles, OverlayKind, PreparedOverlay};

/// Surface 事件发布后等待控制线程确认的预算
const SURFACE_PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);

static NEXT_ENGINE_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn worker_span(trace_id: u64) -> tracing::Span {
    tracing::info_span!("dyl_worker", trace_id)
}

pub(crate) enum ControlMsg {
    Command {
        request_id: u64,
        command: Command,
    },
    LoadDone(LoadOutcome),
    OverlayDone(OverlayOutcome),
    ScreenshotDone {
        request_id: u64,
        result: Result<String, EngineError>,
    },
    /// Surface 操作已改完 `OutputSlot` 与运行时状态；控制线程负责发布快照与事件
    SurfaceChanged {
        event: Option<Event>,
        ack: Option<Sender<()>>,
    },
    /// 诊断探针：控制线程填充 `ControlDiag` 后通过 responder 返回
    Inspect {
        responder: Sender<ControlDiag>,
    },
    Shutdown,
}

pub(crate) struct OverlayOutcome {
    pub request_id: u64,
    pub generation: u64,
    pub op: CommandOp,
    pub path: String,
    pub kind: OverlayKind,
    pub result: Result<(usize, PreparedOverlay), EngineError>,
}

pub(crate) struct EngineShared {
    pub(crate) trace_id: u64,
    pub(crate) control_tx: Sender<ControlMsg>,
    pub(crate) pipe_tx: Sender<PipelineEventMsg>,
    pub(crate) output: Arc<OutputSlot>,
    pub(crate) overlays: OverlayEngines,
    pub(crate) font_loaded: AtomicBool,
    pub(crate) font_data: Mutex<Option<Arc<Vec<u8>>>>,
    /// host 模式下 engine 与 shell 共享的叠加层时钟与统计
    host_clock: Arc<OverlayClock>,
    host_stats: Arc<OutputStats>,
    snapshot: RwLock<Arc<Snapshot>>,
    pub(crate) surface: Mutex<SurfaceRuntime>,
    /// attach/detach/resize 必须串行：三者都改 `OutputSlot` 与 Surface 运行时状态
    surface_lock: Mutex<()>,
    /// 当前上采样算法（原子 u8：0=off, 1=fsr1, 2=sgsr1）。Surface 重建时
    /// 新渲染线程从这里继承设置，避免 Android Activity 重建后偷偷回到 off。
    upscaler: AtomicU8,
    in_flight: Mutex<HashSet<u64>>,
    next_request_id: AtomicU64,
    retired: Mutex<Vec<JoinHandle<()>>>,
    /// 起不了 retire 线程时的兜底：销毁阶段统一 stop，绝不在控制线程上 join
    orphan_pipelines: Mutex<Vec<Arc<Pipeline>>>,
    /// detach 失败时原生句柄仍归内核所有，留到销毁阶段再释放
    retired_outputs: Mutex<Vec<Box<dyn VideoOutput>>>,
    /// v2 零拷贝路径：从 ExternalRenderer 的 wgpu Dx12 后端提取的 GPU 设备句柄。
    /// `attach_surface()` 时写入，`load.rs build()` 时读取传给 `Pipeline::prepare()`。
    pub(crate) gpu_device: Mutex<Option<GpuDeviceHandle>>,
    /// 当前管线的 GPU 纹理导入失败标志。
    ///
    /// `PreparedPipeline` 创建标志，控制线程校验 job 后写入此处；`attach_surface()`
    /// reattach 时把它传给新 `ExternalRenderer`，使新渲染线程仍能通知解码线程
    /// 回退。标志属于当前 pipeline，detach 不清空。
    pub(crate) gpu_texture_disabled: Mutex<Option<Arc<AtomicBool>>>,
    shutting_down: AtomicBool,
}

impl EngineShared {
    pub(crate) fn new(control_tx: Sender<ControlMsg>, pipe_tx: Sender<PipelineEventMsg>) -> Self {
        let snapshot = Snapshot {
            schema: SCHEMA_VERSION,
            state: PlayerState::Idle,
            position_ms: 0,
            duration_ms: 0,
            volume: 100,
            muted: false,
            speed: 1.0,
            decode: DecodeSnapshot {
                mode: DecodeMode::Auto,
                backend: DecodeBackend::Software,
                device: None,
            },
            source: None,
            media: None,
            subtitle: SubtitleSnapshot {
                loaded: false,
                visible: true,
                source: None,
            },
            subtitle_delay_ms: 0,
            audio_delay_ms: 0,
            danmaku: DanmakuSnapshot {
                loaded: false,
                visible: true,
                opacity: 100,
                count: 0,
                source: None,
            },
            ab_loop: None,
            chapters: Vec::new(),
            sync_config: SyncConfig::default(),
            surface: SurfaceRuntime::default().snapshot(),
            stats: StatsSnapshot {
                rendered_frames: 0,
                dropped_frames: 0,
            },
            last_error: None,
        };
        Self {
            trace_id: NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed),
            control_tx,
            pipe_tx,
            output: OutputSlot::null(),
            overlays: OverlayEngines::new(),
            font_loaded: AtomicBool::new(false),
            font_data: Mutex::new(None),
            host_clock: Arc::new(OverlayClock::new()),
            host_stats: Arc::new(OutputStats::new()),
            snapshot: RwLock::new(Arc::new(snapshot)),
            surface: Mutex::new(SurfaceRuntime::default()),
            surface_lock: Mutex::new(()),
            upscaler: AtomicU8::new(0),
            in_flight: Mutex::new(HashSet::new()),
            next_request_id: AtomicU64::new(0),
            retired: Mutex::new(Vec::new()),
            orphan_pipelines: Mutex::new(Vec::new()),
            retired_outputs: Mutex::new(Vec::new()),
            gpu_device: Mutex::new(None),
            gpu_texture_disabled: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub(crate) fn publish(&self, snapshot: Snapshot) {
        *self.snapshot.write() = Arc::new(snapshot);
    }

    pub(crate) fn upscaler(&self) -> Upscaler {
        match self.upscaler.load(Ordering::Acquire) {
            1 => Upscaler::Fsr1,
            2 => Upscaler::Sgsr1,
            _ => Upscaler::Off,
        }
    }

    pub(crate) fn set_upscaler(&self, upscaler: Upscaler) {
        let value = match upscaler {
            Upscaler::Off => 0,
            Upscaler::Fsr1 => 1,
            Upscaler::Sgsr1 => 2,
        };
        self.upscaler.store(value, Ordering::Release);
    }

    pub(crate) fn finish_command(&self, request_id: u64) {
        self.in_flight.lock().remove(&request_id);
    }

    /// 在后台线程停止旧管线，控制线程不做阻塞 join
    pub(crate) fn retire_pipeline(&self, pipeline: Arc<Pipeline>) {
        let worker = pipeline.clone();
        let trace_id = self.trace_id;
        let trace = worker_span(trace_id);
        let spawned = std::thread::Builder::new()
            .name(format!("dyl-retire-{trace_id}"))
            .spawn(move || {
                let _trace = trace.enter();
                worker.stop()
            });
        match spawned {
            Ok(handle) => {
                let mut retired = self.retired.lock();
                retired.retain(|handle| !handle.is_finished());
                retired.push(handle);
            }
            Err(e) => {
                tracing::warn!("spawn pipeline retire thread failed: {e}");
                self.orphan_pipelines.lock().push(pipeline);
            }
        }
    }
}

pub struct Engine {
    shared: Arc<EngineShared>,
    control: Mutex<Option<JoinHandle<()>>>,
}

impl Engine {
    /// 创建引擎并返回公开事件流；事件流由 FFI / shell 独占消费
    pub fn new() -> Result<(Self, Receiver<EventEnvelope>), EngineError> {
        let (control_tx, control_rx) = bounded(64);
        let (pipe_tx, pipe_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();

        let shared = Arc::new(EngineShared::new(control_tx, pipe_tx));
        let control =
            spawn_control(shared.clone(), control_rx, pipe_rx, event_tx).map_err(|e| {
                EngineError::new(
                    ErrorCode::Internal,
                    format!("spawn engine control thread: {e}"),
                )
            })?;

        Ok((
            Self {
                shared,
                control: Mutex::new(Some(control)),
            },
            event_rx,
        ))
    }

    pub fn trace_id(&self) -> u64 {
        self.shared.trace_id
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.shared.snapshot.read().clone()
    }

    /// 切换到 host compositor：pipeline 的帧交给 `sink`，内核不再负责 present。
    ///
    /// 若已有 external Surface，会先拆掉它并发布 `surface_detached`；
    /// 两种呈现模式互斥。
    pub fn set_host_frame_sink(&self, sink: Arc<dyn HostFrameSink>) {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            tracing::warn!("set_host_frame_sink ignored: engine is shutting down");
            return;
        }
        let _guard = self.shared.surface_lock.lock();
        let output = HostVideoOutput::new(
            sink,
            self.shared.host_clock.clone(),
            self.shared.host_stats.clone(),
        );
        let old = self.shared.output.replace(Box::new(output));
        let was_attached = {
            let mut runtime = self.shared.surface.lock();
            if runtime.status == SurfaceStatus::Attached {
                runtime.status = SurfaceStatus::Detached;
                true
            } else {
                false
            }
        };
        let kind = self.shared.surface.lock().kind;
        self.retire_replaced_output(old, "host_sink");
        if was_attached {
            if let Some(kind) = kind {
                self.notify_control(Some(Event::SurfaceDetached(SurfaceDetached { kind })));
            }
        }
    }

    /// host 模式下 shell 与 `HostVideoOutput` 共用的时钟与统计句柄。
    pub fn host_output_handles(&self) -> HostOutputHandles {
        HostOutputHandles {
            overlay_clock: self.shared.host_clock.clone(),
            stats: self.shared.host_stats.clone(),
        }
    }

    /// shell 构建 OverlayStack 用的共享字幕/弹幕引擎。
    pub fn overlay_handles(&self) -> OverlayHandles {
        self.shared.overlays.handles()
    }

    pub fn output_stats(&self) -> Arc<OutputStats> {
        self.shared.host_stats.clone()
    }

    /// 命令入队。同步只校验形状、范围与静态能力；状态错误异步经 `command_completed` 报告。
    pub fn command(&self, envelope: CommandEnvelope) -> Result<u64, EngineError> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(EngineError::invalid_state("engine is shutting down"));
        }
        if envelope.schema != SCHEMA_VERSION {
            return Err(EngineError::invalid_argument(format!(
                "schema must be {SCHEMA_VERSION}, got {}",
                envelope.schema
            )));
        }
        let command = envelope.command;
        validate(&command)?;
        let request_id = self.reserve_request_id(envelope.request_id)?;

        match self.shared.control_tx.try_send(ControlMsg::Command {
            request_id,
            command,
        }) {
            Ok(()) => Ok(request_id),
            Err(TrySendError::Full(_)) => {
                self.shared.finish_command(request_id);
                Err(EngineError::new(ErrorCode::Busy, "command queue is full"))
            }
            Err(TrySendError::Disconnected(_)) => {
                self.shared.finish_command(request_id);
                Err(EngineError::invalid_state("engine control thread is gone"))
            }
        }
    }

    fn reserve_request_id(&self, requested: Option<u64>) -> Result<u64, EngineError> {
        let mut in_flight = self.shared.in_flight.lock();
        let request_id = match requested {
            Some(id) => {
                if id == 0 || id > i64::MAX as u64 {
                    return Err(EngineError::invalid_argument(
                        "request_id must be a positive int64",
                    ));
                }
                if in_flight.contains(&id) {
                    return Err(EngineError::invalid_argument(format!(
                        "request_id {id} is already in flight"
                    )));
                }
                id
            }
            None => loop {
                let id = self
                    .shared
                    .next_request_id
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                if id != 0 && !in_flight.contains(&id) {
                    break id;
                }
            },
        };
        in_flight.insert(request_id);
        Ok(request_id)
    }

    /// 事务性 attach：先建新输出，成功后再换入并 detach 旧输出
    pub fn attach_surface(&self, desc: SurfaceDescriptor) -> Result<(), EngineError> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(EngineError::invalid_state("engine is shutting down"));
        }
        let kind = desc.kind();
        ensure_supported(kind)?;
        let handle = surface_handle(&desc)?;
        let (width, height) = desc.size();
        let scale_factor = desc.scale_factor();

        let _guard = self.shared.surface_lock.lock();
        let mut renderer = create_output(
            handle,
            &self.shared.overlays,
            self.shared.upscaler(),
            self.shared.trace_id,
        )?;
        let gpu_device = renderer.gpu_device_handle();

        // reattach：在 replace 之前注入标志，消除竞态窗口——
        // 渲染线程先处理 ctrl_rx 通道命令再处理帧提交，故在 replace 前发 SetGpuTextureDisabledFlag
        // 可保证渲染线程在处理任何帧之前收到正确的标志
        if let Some(flag) = self.shared.gpu_texture_disabled.lock().clone() {
            renderer.set_gpu_texture_disabled_flag(flag);
        }

        let old = self.shared.output.replace(Box::new(renderer));
        *self.shared.gpu_device.lock() = gpu_device;
        *self.shared.surface.lock() = SurfaceRuntime::attached(kind, width, height, scale_factor);
        if let Some(frame) = self.shared.output.last_cpu_frame() {
            if let Err(e) = self.shared.output.submit(&frame) {
                tracing::warn!("reattach: restore last CPU frame failed: {e}");
            }
        }
        self.retire_replaced_output(old, "attach");

        self.notify_control(Some(Event::SurfaceAttached(SurfaceAttached {
            kind,
            width,
            height,
            scale_factor,
        })));
        Ok(())
    }

    /// 同步 detach：返回 Ok 表示渲染线程已释放 `wgpu::Surface`
    pub fn detach_surface(&self) -> Result<(), EngineError> {
        let _guard = self.shared.surface_lock.lock();
        if self.shared.surface.lock().status != SurfaceStatus::Attached {
            return Ok(());
        }

        let mut old = self.shared.output.replace(Box::new(NullOutput::new()));
        match old.detach() {
            Ok(()) => {
                drop(old);
                let kind = {
                    let mut runtime = self.shared.surface.lock();
                    runtime.status = SurfaceStatus::Detached;
                    runtime.kind
                };
                *self.shared.gpu_device.lock() = None;
                if let Some(kind) = kind {
                    self.notify_control(Some(Event::SurfaceDetached(SurfaceDetached { kind })));
                }
                Ok(())
            }
            Err(e) => {
                self.shared.surface.lock().status = SurfaceStatus::Error;
                // detach 失败意味着渲染线程没有确认释放，句柄仍归内核
                self.shared.retired_outputs.lock().push(old);
                self.notify_control(None);
                Err(detach_error(e))
            }
        }
    }

    pub fn resize_surface(&self, width: u32, height: u32) -> Result<(), EngineError> {
        if width == 0 || height == 0 {
            return Err(EngineError::invalid_argument(format!(
                "surface size must be non-zero, got {width}x{height}"
            )));
        }
        let _guard = self.shared.surface_lock.lock();
        if self.shared.surface.lock().status != SurfaceStatus::Attached {
            return Err(EngineError::invalid_state(
                "surface_resize requires an attached surface",
            ));
        }

        self.shared
            .output
            .resize(width, height)
            .map_err(EngineError::from)?;
        {
            let mut runtime = self.shared.surface.lock();
            runtime.width = width;
            runtime.height = height;
        }
        self.notify_control(Some(Event::SurfaceResized(SurfaceResized {
            width,
            height,
        })));
        Ok(())
    }

    /// 请求把当前画面重新上屏一次。
    ///
    /// 暂停/EOF 后渲染线程不再 present；宿主窗口若被系统擦除（Windows 子窗口
    /// 重绘、窗口恢复等），需要显式触发一次重绘才能恢复静止画面。未 attach
    /// Surface 时为 no-op。
    pub fn redraw_surface(&self) -> Result<(), EngineError> {
        let _guard = self.shared.surface_lock.lock();
        if self.shared.surface.lock().status != SurfaceStatus::Attached {
            return Ok(());
        }
        self.shared.output.redraw().map_err(EngineError::from)
    }

    /// 停止控制线程、拆除输出并回收所有后台线程（幂等）
    pub fn destroy(&mut self) {
        if self.shared.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.shared.control_tx.send(ControlMsg::Shutdown);
        if let Some(handle) = self.control.lock().take() {
            let _ = handle.join();
        }

        {
            let _guard = self.shared.surface_lock.lock();
            let mut old = self.shared.output.replace(Box::new(NullOutput::new()));
            if let Err(e) = old.detach() {
                tracing::warn!("destroy: detach current output failed: {e}");
            }
            drop(old);
            self.shared.surface.lock().status = SurfaceStatus::Detached;
        }

        let retired: Vec<_> = self.shared.retired.lock().drain(..).collect();
        for handle in retired {
            let _ = handle.join();
        }
        let orphans: Vec<_> = self.shared.orphan_pipelines.lock().drain(..).collect();
        for pipeline in orphans {
            pipeline.stop();
        }
        let mut outputs = self.shared.retired_outputs.lock();
        for mut output in outputs.drain(..) {
            if let Err(e) = output.detach() {
                tracing::warn!("destroy: retired output detach failed: {e}");
            }
        }
    }

    fn retire_replaced_output(&self, mut old: Box<dyn VideoOutput>, what: &str) {
        match old.detach() {
            Ok(()) => drop(old),
            Err(e) => {
                tracing::warn!("{what}: old output detach failed: {e}; retaining until destroy");
                self.shared.retired_outputs.lock().push(old);
            }
        }
    }

    /// Surface 操作返回前让控制线程发布快照与事件；超时只告警，操作本身已生效
    fn notify_control(&self, event: Option<Event>) {
        let (ack_tx, ack_rx) = bounded(1);
        let sent = self.shared.control_tx.send(ControlMsg::SurfaceChanged {
            event,
            ack: Some(ack_tx),
        });
        if sent.is_err() {
            return;
        }
        if ack_rx.recv_timeout(SURFACE_PUBLISH_TIMEOUT).is_err() {
            tracing::warn!("surface change: control thread did not publish within 5s");
        }
    }

    /// 诊断探针：向控制线程请求 `ControlDiag`，带 2s 超时兜底
    pub fn inspect(&self) -> Result<ControlDiag, EngineError> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(EngineError::invalid_state("engine is shutting down"));
        }
        let (tx, rx) = bounded(1);
        self.shared
            .control_tx
            .try_send(ControlMsg::Inspect { responder: tx })
            .map_err(|_| EngineError::invalid_state("engine control channel is full or gone"))?;
        rx.recv_timeout(Duration::from_secs(2)).map_err(|_| {
            EngineError::new(
                ErrorCode::Timeout,
                "inspect: control thread did not respond within 2s",
            )
        })
    }
}

/// 控制线程内部诊断快照 — 供调试工具（MCP inspect）读取
#[derive(Debug, Clone, serde::Serialize)]
pub struct ControlDiag {
    pub state: PlayerState,
    pub session: u64,
    pub load_generation: u64,
    pub has_pending_load: bool,
    pub has_pending_restart: bool,
    pub has_pending_seek: bool,
    pub has_pending_switch: bool,
    pub pending_seek_tag: Option<u64>,
    pub pending_seek_to_ms: Option<u64>,
    pub superseded_seeks_len: usize,
    pub ab_seek_tag: Option<u64>,
    pub has_pipeline: bool,
    pub pipeline: Option<dyl_pipeline::PipelineDiag>,
    pub avsync: Option<dyl_pipeline::AvsyncDiag>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn validate(command: &Command) -> Result<(), EngineError> {
    match command {
        Command::LoadFile { url, .. } if url.trim().is_empty() => Err(
            EngineError::invalid_argument("load_file.url must not be empty"),
        ),
        // 来源协议是静态能力（`capabilities.protocols`），和 seek 模式一样在同步阶段
        // 拒绝：不认识的 scheme / 本构建没有 TLS 时报 not_supported，而不是等到
        // load worker 里被文件存在性预检误报成 file_not_found
        Command::LoadFile {
            url,
            headers,
            proxy,
        } => {
            let kind = dyl_ffmpeg::classify_source(url)?;
            // 请求头写错是调用方的静态错误：CRLF 注入、非法头名、代理缺端口
            // 都要在命令返回时就报 invalid_argument，不能拖到网络往返之后
            let options =
                dyl_ffmpeg::source::SourceOptions::new(headers.as_ref(), proxy.as_deref())?;
            // ftp/smb/rtsp 没有统一的请求头语义：收下再默默丢掉，等于让客户端
            // 以为自己带了鉴权。宁可在这里说清楚。
            if !options.is_empty() && !kind.accepts_http_options() {
                return Err(EngineError::invalid_argument(
                    "load_file.headers/proxy only apply to http(s) sources",
                ));
            }
            Ok(())
        }
        Command::LoadSubtitle { path } if path.trim().is_empty() => Err(
            EngineError::invalid_argument("load_subtitle.path must not be empty"),
        ),
        Command::LoadDanmaku { path } if path.trim().is_empty() => Err(
            EngineError::invalid_argument("load_danmaku.path must not be empty"),
        ),
        Command::SetVolume { volume } if *volume > 100 => Err(EngineError::invalid_argument(
            format!("volume must be 0-100, got {volume}"),
        )),
        Command::SetDanmakuOpacity { opacity } if *opacity > 100 => Err(
            EngineError::invalid_argument(format!("opacity must be 0-100, got {opacity}")),
        ),
        Command::Seek { mode, .. } | Command::SeekRelative { mode, .. } => {
            if !dyl_pipeline::capabilities::SEEK_MODES.contains(mode) {
                Err(EngineError::new(
                    ErrorCode::NotSupported,
                    format!("seek mode {mode:?} is not declared by dyl-pipeline"),
                ))
            } else {
                Ok(())
            }
        }
        // `auto` 在任何平台都被接受：它的语义是"硬解优先，不支持就软解"。
        // 未实测平台（`features.hw_decode=false`）由 load.rs 直接映射成软解策略，
        // 快照照常报告请求值 `auto` 与实际后端 `software`
        _ => Ok(()),
    }
}

fn detach_error(e: dyl_core::DylError) -> EngineError {
    let mut error = EngineError::from(e);
    // 渲染线程未在预算内确认 = 超时；句柄所有权仍在内核
    if error.message.contains("did not acknowledge within") {
        error.code = ErrorCode::Timeout;
    }
    error
}
