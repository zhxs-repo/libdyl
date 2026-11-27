//! FrameCompositor — YUV 上传、叠加层合成与节拍状态。
//!
//! 由 `ExternalRenderer`（external_surface）与 `dyl-player`（host_compositor）
//! 共用：GPU 资源只由持有者所在
//! 线程访问（external 是渲染线程，host 是 shell 主线程），本类型不碰 Surface，
//! 也不决定 present 时机。调用方负责 acquire / submit / present，`render_tick`
//! 只把视频与叠加层画进传入的 encoder。

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use dyl_core::{DylError, Result};
#[cfg(target_os = "windows")]
use dyl_ffmpeg::{GpuPixelFormat, GpuTextureHandle, GpuTextureResource};
use dyl_ffmpeg::{PixelFormat, VideoFrame};
use wgpu;

use crate::clock::OverlayClock;
use crate::overlay::{Overlay, OverlayArea, OverlayFrame, OverlayStack};
use crate::video_output::{OutputStats, OutputStatsSnapshot};
use crate::yuv_pipeline::{
    color_params_bytes, interleave_uv_planes, setup_yuv_pipeline, HdrTarget,
};

/// pending 帧队列深度：一个节拍只用一帧，多余的帧保最新
pub const FRAME_QUEUE_CAPACITY: usize = 2;

/// 视频帧尺寸是否落在设备纹理上限内（ADR-14）
///
/// 合成通路按视频原生分辨率建 Y/UV 纹理，既不缩放也不分块，所以超限必须是
/// `render` 错误而不是悄悄把画面缩小。external 与 host 两条路径都调这个判断，
/// 天花板同源于 `device.limits()`，不存在一条路能播、另一条路不能播。
/// UV 平面是 `width/2 x height/2`，因此绑定约束的永远是 Y 的边长。
pub fn frame_size_error(width: u32, height: u32, max_dimension: u32) -> Option<DylError> {
    if max_dimension == 0 {
        // 设备还没创建（无 Surface 的输出通路），无从判断
        return None;
    }
    if width > max_dimension || height > max_dimension {
        return Some(DylError::Render(format!(
            "video frame {width}x{height} exceeds the device texture limit {max_dimension}x{max_dimension}; \
             the compositor neither scales nor splits frames"
        )));
    }
    None
}

/// v2 GPU 纹理零拷贝路径所需的 wgpu features（NV12/P010 multi-planar 格式）
///
/// 只请求 adapter 实际支持的 features，避免在 Vulkan/GLES 后端上 request_device 失败。
pub fn gpu_texture_features(adapter: &wgpu::Adapter) -> wgpu::Features {
    let mut features = wgpu::Features::empty();
    if adapter
        .features()
        .contains(wgpu::Features::TEXTURE_FORMAT_NV12)
    {
        features |= wgpu::Features::TEXTURE_FORMAT_NV12;
    }
    if adapter
        .features()
        .contains(wgpu::Features::TEXTURE_FORMAT_P010)
    {
        features |= wgpu::Features::TEXTURE_FORMAT_P010;
    }
    features
}

fn frame_display_size(frame: &VideoFrame) -> (u32, u32) {
    (
        if frame.display_width > 0 {
            frame.display_width
        } else {
            frame.width
        },
        if frame.display_height > 0 {
            frame.display_height
        } else {
            frame.height
        },
    )
}

struct FrameQueue {
    frames: VecDeque<Arc<VideoFrame>>,
}

impl FrameQueue {
    fn new() -> Self {
        Self {
            frames: VecDeque::with_capacity(FRAME_QUEUE_CAPACITY),
        }
    }

    /// 队列满时丢最旧的一帧，返回是否发生了丢弃
    fn push(&mut self, frame: Arc<VideoFrame>) -> bool {
        let dropped = if self.frames.len() == FRAME_QUEUE_CAPACITY {
            self.frames.pop_front();
            true
        } else {
            false
        };
        self.frames.push_back(frame);
        dropped
    }

    fn pop(&mut self) -> Option<Arc<VideoFrame>> {
        self.frames.pop_front()
    }

    fn len(&self) -> usize {
        self.frames.len()
    }

    fn clear(&mut self) {
        self.frames.clear();
    }
}

pub struct FrameCompositor {
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_format: wgpu::TextureFormat,
    render_pipeline: wgpu::RenderPipeline,
    yuv_bind_group_layout: wgpu::BindGroupLayout,
    /// YUV→RGB pipeline 目标格式为 Rgba16Float，供 FSR 的 YUV→src pass 使用
    fsr_yuv_pipeline: wgpu::RenderPipeline,
    y_texture: wgpu::Texture,
    uv_texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    color_params: wgpu::Buffer,
    video_width: u32,
    video_height: u32,
    /// 显示尺寸（SAR 已应用、旋转已交换宽高）；几何与叠加层用这份，纹理仍按编码尺寸
    display_width: u32,
    display_height: u32,
    /// 当前帧是否旋转了 90/270：此时编码尺寸与画面矩形不同轴，放大链路
    /// （FSR/SGSR）的中间纹理按编码尺寸分配，会把画面拉变形，必须跳过
    swaps_axes: bool,
    pending_frames: FrameQueue,
    last_frame: Option<Arc<VideoFrame>>,
    overlay_stack: OverlayStack,
    overlay_clock: Arc<OverlayClock>,
    stats: Arc<OutputStats>,
    /// 本合成器（= 本 wgpu 设备）的代号，叠加层据此丢弃上一设备的缓存
    gpu_epoch: u64,
    /// 上一次绘制的叠加层时间，用于跳过静止帧
    last_pts: f64,
    /// 内容变化（加载字幕/弹幕等）强制重绘一次
    invalidated: bool,
    /// FSR 1.0 上采样阶段（默认关闭）
    fsr: crate::upscale::FsrStage,
    /// SGSR 1.0 上采样阶段（默认关闭）
    sgsr: crate::upscale::SgsrStage,
    upscale: crate::upscale::UpscaleConfig,
    /// HDR→SDR 映射参数（默认 1000 nit 内容峰值 → 85 nit 电平）
    hdr: HdrTarget,
    /// YUV 采样器（与 setup_yuv_pipeline 创建的 sampler 参数一致，
    /// 用于 GPU 路径 bind group）
    sampler: wgpu::Sampler,
    /// v2 GPU 导入纹理 — 保持 wgpu Texture 存活，Drop 时 Release D3D12 resource
    #[cfg(target_os = "windows")]
    gpu_imported_texture: Option<wgpu::Texture>,
    /// v2 GPU bind group — 使用导入纹理的 Plane0/Plane1 视图
    #[cfg(target_os = "windows")]
    gpu_bind_group: Option<wgpu::BindGroup>,
    /// v2 GPU 纹理导入失败标志 — 渲染线程设置，解码线程检查。
    /// 一旦 `texture_from_raw` 失败就置位，后续帧不再尝试 GPU 导入，
    /// 解码线程检测到后清除 `hw_v2` 回退到 v1 回传路径。
    gpu_texture_disabled: Arc<AtomicBool>,
    /// 延迟释放队列 — 保留旧帧的 `Arc<VideoFrame>`，确保 v2 路径下
    /// `FrameBufGuard`（持有 `AVBufferRef`）不在 GPU 提交完成前被释放。
    /// 阈值 3 帧：60fps 下 ~50ms，足够 wgpu 完成 command queue 提交。
    retired_frames: VecDeque<Arc<VideoFrame>>,
}

impl FrameCompositor {
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_format: wgpu::TextureFormat,
        overlay_clock: Arc<OverlayClock>,
        stats: Arc<OutputStats>,
    ) -> Self {
        // 1x1 占位纹理；真实尺寸在首帧上传时重建
        let (
            render_pipeline,
            bind_group,
            y_texture,
            uv_texture,
            color_params,
            yuv_bind_group_layout,
        ) = setup_yuv_pipeline(device, surface_format, 1, 1, "compositor");
        let fsr_yuv_pipeline = crate::yuv_pipeline::create_yuv_pipeline(
            device,
            &yuv_bind_group_layout,
            wgpu::TextureFormat::Rgba16Float,
            "compositor_fsr_yuv",
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("compositor_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            device: device.clone(),
            queue: queue.clone(),
            surface_format,
            render_pipeline,
            yuv_bind_group_layout,
            fsr_yuv_pipeline,
            y_texture,
            uv_texture,
            bind_group,
            color_params,
            video_width: 0,
            video_height: 0,
            display_width: 0,
            display_height: 0,
            swaps_axes: false,
            pending_frames: FrameQueue::new(),
            last_frame: None,
            overlay_stack: OverlayStack::new(),
            overlay_clock,
            stats,
            gpu_epoch: crate::overlay::next_gpu_epoch(),
            last_pts: 0.0,
            invalidated: false,
            fsr: crate::upscale::FsrStage::new(device, surface_format),
            sgsr: crate::upscale::SgsrStage::new(device, surface_format),
            upscale: crate::upscale::UpscaleConfig::default(),
            hdr: HdrTarget::default(),
            sampler,
            #[cfg(target_os = "windows")]
            gpu_imported_texture: None,
            #[cfg(target_os = "windows")]
            gpu_bind_group: None,
            gpu_texture_disabled: Arc::new(AtomicBool::new(false)),
            retired_frames: VecDeque::new(),
        }
    }

    /// 设置从 `Pipeline` 传来的共享标志，使渲染线程能通知解码线程回退 v2
    pub fn set_gpu_texture_disabled_flag(&mut self, flag: Arc<AtomicBool>) {
        self.gpu_texture_disabled = flag;
    }

    /// HDR 映射参数：内容峰值（默认 1000 nit）压到 `dst_peak_nits` 电平
    /// （默认 85，即留 15% 高光余量；100 = 顶到 SDR 白，高光会被裁掉）。
    ///
    /// 归一化基准固定是 SDR 白 100 nit，所以调高 `dst_peak_nits` 一定更亮。
    /// 只在 PQ 帧上起作用；SDR 帧的取值不影响任何像素。改完立即重写
    /// 色彩 uniform，暂停状态下也会按新参数重绘一次。
    pub fn set_hdr_target(&mut self, hdr: HdrTarget) {
        let hdr = hdr.sanitized();
        if hdr != self.hdr {
            self.hdr = hdr;
            if let Some(frame) = self.last_frame.as_ref() {
                self.queue.write_buffer(
                    &self.color_params,
                    0,
                    &color_params_bytes(frame, self.hdr),
                );
            }
            self.invalidated = true;
        }
    }

    pub fn hdr_target(&self) -> HdrTarget {
        self.hdr
    }

    /// 设置上采样策略（默认 `Upscaler::Off`：保持原有单趟双线性）。
    ///
    /// 只在显示矩形明显大于视频尺寸时生效；切到 `Fsr1` 后下一帧就会走
    /// EASU + RCAS 三趟链，切回 `Off` 则立即回到单趟路径。
    pub fn set_upscale(&mut self, cfg: crate::upscale::UpscaleConfig) {
        let cfg = cfg.sanitized();
        if cfg != self.upscale {
            self.upscale = cfg;
            self.invalidated = true;
        }
    }

    pub fn upscale(&self) -> crate::upscale::UpscaleConfig {
        self.upscale
    }

    pub fn set_overlays(&mut self, overlays: Vec<Box<dyn Overlay>>) {
        self.overlay_stack = OverlayStack::new();
        for overlay in overlays {
            self.overlay_stack.push(overlay);
        }
        self.invalidated = true;
    }

    /// 收下 pipeline 提交的视频帧，等下一个节拍再上屏；不在此处 reanchor
    ///
    /// 超过设备纹理上限的帧直接拒绝：宁可报错，也不建一张建不出来的纹理，
    /// 也不把画面悄悄缩放（ADR-14）
    pub fn enqueue_frame(&mut self, frame: Arc<VideoFrame>) -> Result<()> {
        if let Some(err) = frame_size_error(
            frame.width,
            frame.height,
            self.device.limits().max_texture_dimension_2d,
        ) {
            return Err(err);
        }
        if self.pending_frames.push(frame) {
            self.stats.record_dropped();
        }
        Ok(())
    }

    /// 强制下一拍重绘（加载字幕/弹幕、窗口内容变化等）
    pub fn invalidate(&mut self) {
        self.invalidated = true;
    }

    /// 视频显示分辨率（像素宽高比 SAR 已应用）；0x0 表示尚未收到任何帧
    ///
    /// 纹理与上传仍按编码分辨率（`frame.width/height`），这里只回答
    /// "画面该按什么宽高比摆放"——非方形像素的视频两者不相等。
    pub fn video_size(&self) -> (u32, u32) {
        (self.display_width, self.display_height)
    }

    pub fn has_frame(&self) -> bool {
        self.last_frame.is_some()
    }

    pub fn pending_len(&self) -> usize {
        self.pending_frames.len()
    }

    /// 是否需要一次 acquire + present
    pub fn needs_present(&self) -> bool {
        if self.invalidated || !self.pending_frames.frames.is_empty() {
            return true;
        }
        if self.last_frame.is_none()
            || self.overlay_stack.is_empty()
            || !self.overlay_clock.is_live()
        {
            return false;
        }
        self.overlay_clock.now_pts() != self.last_pts
    }

    /// 把视频与叠加层画进 `encoder`；返回是否真的记录了绘制。
    ///
    /// 新帧先上传再绘制；没有新帧时按挂钟外推叠加层时间，静止则返回 `false`。
    pub fn render_tick(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        area: OverlayArea,
    ) -> bool {
        let pts = match self.pending_frames.pop() {
            Some(frame) => {
                self.upload_frame(&frame);
                let frame_pts = frame.pts_secs().unwrap_or(self.last_pts);
                self.retired_frames.extend(self.last_frame.take());
                self.last_frame = Some(frame);
                while self.retired_frames.len() > 3 {
                    self.retired_frames.pop_front();
                }
                self.overlay_clock.now_pts().max(frame_pts)
            }
            None if self.invalidated => self.overlay_clock.now_pts().max(self.last_pts),
            None => {
                if self.last_frame.is_none()
                    || self.overlay_stack.is_empty()
                    || !self.overlay_clock.is_live()
                {
                    return false;
                }
                let pts = self.overlay_clock.now_pts();
                if pts == self.last_pts {
                    return false;
                }
                pts
            }
        };

        let area = area.with_video_size(self.display_width, self.display_height);
        self.render_scene(encoder, view, area, pts);
        self.last_pts = pts;
        self.invalidated = false;
        self.stats.record_rendered();
        true
    }

    pub fn freeze_overlay_clock(&self) {
        self.overlay_clock.freeze();
    }

    pub fn stats(&self) -> OutputStatsSnapshot {
        self.stats.snapshot()
    }

    /// Surface 分离：丢弃上一帧，避免在已失效的窗口上重绘
    pub fn clear_frame(&mut self) {
        self.pending_frames.clear();
        self.last_frame = None;
        self.retired_frames.clear();
        self.last_pts = 0.0;
        self.invalidated = false;
        #[cfg(target_os = "windows")]
        {
            self.gpu_imported_texture = None;
            self.gpu_bind_group = None;
        }
    }

    fn upload_frame(&mut self, frame: &Arc<VideoFrame>) {
        if frame.width != self.video_width || frame.height != self.video_height {
            self.video_width = frame.width;
            self.video_height = frame.height;
            let (pipeline, bg, yt, uvt, cp, bgl) = setup_yuv_pipeline(
                &self.device,
                self.surface_format,
                frame.width,
                frame.height,
                "compositor",
            );
            self.render_pipeline = pipeline;
            self.bind_group = bg;
            self.y_texture = yt;
            self.uv_texture = uvt;
            self.color_params = cp;
            self.yuv_bind_group_layout = bgl;
            self.fsr_yuv_pipeline = crate::yuv_pipeline::create_yuv_pipeline(
                &self.device,
                &self.yuv_bind_group_layout,
                wgpu::TextureFormat::Rgba16Float,
                "compositor_fsr_yuv",
            );
        }
        // 显示尺寸可能只随 SAR 变化（编码尺寸不变），每次上帧都同步
        let (display_width, display_height) = frame_display_size(frame);
        self.display_width = display_width;
        self.display_height = display_height;
        self.swaps_axes = frame.orientation.swaps_axes();

        // 矩阵系数与量程每帧更新：写错是画质错误而不是抖动
        self.queue
            .write_buffer(&self.color_params, 0, &color_params_bytes(frame, self.hdr));

        #[cfg(target_os = "windows")]
        if let Some(gpu_texture) = &frame.gpu_texture {
            if self.gpu_texture_disabled.load(Ordering::Acquire) {
                self.gpu_imported_texture = None;
                self.gpu_bind_group = None;
                return;
            }
            match self.use_gpu_texture(gpu_texture) {
                Ok(()) => return,
                Err(e) => {
                    tracing::error!("FrameCompositor: GPU 纹理导入失败，回退 v1: {e}");
                    self.gpu_texture_disabled.store(true, Ordering::Release);
                    self.gpu_imported_texture = None;
                    self.gpu_bind_group = None;
                    return;
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            self.gpu_imported_texture = None;
            self.gpu_bind_group = None;
        }

        if let Some(y_plane) = frame.planes.first() {
            let (y_data, y_pitch) = aligned_rows(
                &y_plane.data,
                y_plane.stride,
                frame.width as usize,
                frame.height as usize,
            );
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.y_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &y_data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(y_pitch as u32),
                    rows_per_image: Some(frame.height),
                },
                wgpu::Extent3d {
                    width: frame.width,
                    height: frame.height,
                    depth_or_array_layers: 1,
                },
            );
        }

        match frame.format {
            PixelFormat::Nv12 => {
                if let Some(uv_plane) = frame.planes.get(1) {
                    let (uv_data, uv_pitch) = aligned_rows(
                        &uv_plane.data,
                        uv_plane.stride,
                        (frame.width / 2) as usize * 2,
                        (frame.height / 2) as usize,
                    );
                    self.queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &self.uv_texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        &uv_data,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(uv_pitch as u32),
                            rows_per_image: Some(frame.height / 2),
                        },
                        wgpu::Extent3d {
                            width: frame.width / 2,
                            height: frame.height / 2,
                            depth_or_array_layers: 1,
                        },
                    );
                }
            }
            _ => {
                let (u_data, u_stride) = frame
                    .planes
                    .get(1)
                    .map(|p| (p.data.as_slice(), p.stride))
                    .unwrap_or((&[], 0));
                let (v_data, v_stride) = frame
                    .planes
                    .get(2)
                    .map(|p| (p.data.as_slice(), p.stride))
                    .unwrap_or((&[], 0));
                let uv_w = (frame.width / 2) as usize;
                let uv_h = (frame.height / 2) as usize;
                let uv_interleaved =
                    interleave_uv_planes(u_data, u_stride, v_data, v_stride, uv_w, uv_h);
                // 交织结果是紧凑行（pitch = 宽度），仍需补齐到 wgpu 的行对齐
                let (uv_data, uv_pitch) = aligned_rows(&uv_interleaved, uv_w * 2, uv_w * 2, uv_h);
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.uv_texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &uv_data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(uv_pitch as u32),
                        rows_per_image: Some(frame.height / 2),
                    },
                    wgpu::Extent3d {
                        width: frame.width / 2,
                        height: frame.height / 2,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
    }

    /// v2 零拷贝路径：从 D3D12VA 解码的 `ID3D12Resource` 创建 wgpu Texture，
    /// 用 NV12/P010 multi-planar Plane0/Plane1 视图替换 Y/UV bind group。
    ///
    /// 同步流程（每帧）：
    /// 1. `ID3D12CommandQueue::Wait(fence, fence_value)` — GPU 端等待解码完成
    /// 2. `texture_from_raw` + `create_texture_from_hal` — 导入为 wgpu Texture
    ///
    /// 不需要 ResourceBarrier：FFmpeg 8.1 `ff_d3d12va_common_end_frame()` 在
    /// DecodeFrame 后已将纹理从 `VIDEO_DECODE_WRITE` 切回 `COMMON`。fence 等待
    /// 保证该屏障已在 GPU 端完成，故导入时纹理已处于 `COMMON` 状态。
    ///
    /// 引用计数：`resource.clone()` AddRef 一次，`texture_from_raw` 接管这个
    /// clone 的所有权。wgpu Texture Drop → hal Texture Drop → `ID3D12Resource`
    /// Drop → Release 一次。净效果：wgpu 持有的引用是 clone 出来的额外引用，
    /// FFmpeg 帧池的原始引用不受影响。
    #[cfg(target_os = "windows")]
    fn use_gpu_texture(&mut self, handle: &GpuTextureHandle) -> Result<()> {
        let GpuTextureResource::D3D12Resource {
            resource,
            fence,
            fence_value,
            ..
        } = &handle.resource;

        // 1. GPU 端 fence 等待：让 wgpu 命令队列等待解码 fence 达到 fence_value
        {
            let hal_queue_guard = unsafe { self.queue.as_hal::<wgpu_hal::dx12::Api>() }
                .ok_or_else(|| DylError::Render("wgpu queue is not Dx12 backend".into()))?;
            let raw_queue = hal_queue_guard.as_raw();
            unsafe {
                raw_queue
                    .Wait(fence, *fence_value)
                    .map_err(|e| DylError::Render(format!("ID3D12CommandQueue::Wait: {e}")))?;
            }
        }

        // 2. 导入纹理到 wgpu
        let wgpu_format = match handle.format {
            GpuPixelFormat::Nv12 => wgpu::TextureFormat::NV12,
            GpuPixelFormat::P010 => wgpu::TextureFormat::P010,
        };

        let hal_texture = {
            let _hal_device_guard = unsafe { self.device.as_hal::<wgpu_hal::dx12::Api>() }
                .ok_or_else(|| DylError::Render("wgpu device is not Dx12 backend".into()))?;

            unsafe {
                wgpu_hal::dx12::Device::texture_from_raw(
                    resource.clone(),
                    wgpu_format,
                    wgpu::TextureDimension::D2,
                    wgpu::Extent3d {
                        width: handle.width,
                        height: handle.height,
                        depth_or_array_layers: 1,
                    },
                    1,
                    1,
                )
            }
        };

        let texture = unsafe {
            self.device.create_texture_from_hal::<wgpu_hal::dx12::Api>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("gpu_imported_texture"),
                    size: wgpu::Extent3d {
                        width: handle.width,
                        height: handle.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu_format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
            )
        };

        let y_view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("gpu_y_view"),
            aspect: wgpu::TextureAspect::Plane0,
            ..Default::default()
        });
        let uv_view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("gpu_uv_view"),
            aspect: wgpu::TextureAspect::Plane1,
            ..Default::default()
        });

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("gpu_bind_group"),
            layout: &self.yuv_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.color_params.as_entire_binding(),
                },
            ],
        });

        self.gpu_imported_texture = Some(texture);
        self.gpu_bind_group = Some(bind_group);
        Ok(())
    }

    fn render_scene(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        area: OverlayArea,
        pts: f64,
    ) {
        let rect = area.video_rect;
        // 放大到 1.15 倍以上才值得多跑两趟全屏 pass；1:1 与缩小仍走原路径
        // 旋转 90/270 时编码帧与画面矩形不同轴：放大链路的中间纹理按编码尺寸
        // 分配，继续走会把画面拉扁。宁可这一帧不放大，也不能画错。
        let upscale = !self.swaps_axes
            && self.upscale.upscaler != crate::upscale::Upscaler::Off
            && crate::upscale::should_upscale(
                (self.video_width, self.video_height),
                (rect.2 as u32, rect.3 as u32),
            );

        #[cfg(target_os = "windows")]
        let bind_group = self.gpu_bind_group.as_ref().unwrap_or(&self.bind_group);
        #[cfg(not(target_os = "windows"))]
        let bind_group = &self.bind_group;

        if upscale && self.video_width > 0 && self.video_height > 0 {
            match self.upscale.upscaler {
                crate::upscale::Upscaler::Fsr1 => {
                    self.fsr.render(
                        &self.device,
                        &self.queue,
                        encoder,
                        view,
                        &self.fsr_yuv_pipeline,
                        bind_group,
                        (self.video_width, self.video_height),
                        rect,
                        self.upscale.rcas_stops,
                    );
                }
                crate::upscale::Upscaler::Sgsr1 => {
                    self.sgsr.render(
                        &self.device,
                        &self.queue,
                        encoder,
                        view,
                        &self.fsr_yuv_pipeline,
                        bind_group,
                        (self.video_width, self.video_height),
                        rect,
                        self.upscale.edge_sharpness,
                    );
                }
                crate::upscale::Upscaler::Off => {}
            }
        } else {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("compositor_video_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            if self.video_width > 0 && self.video_height > 0 {
                let (x, y, w, h) = rect;
                pass.set_pipeline(&self.render_pipeline);
                pass.set_bind_group(0, bind_group, &[]);
                pass.set_viewport(x, y, w, h, 0.0, 1.0);
                pass.draw(0..4, 0..1);
            }
        }

        self.overlay_stack.update_all(pts);
        if !self.overlay_stack.is_empty() {
            let frame = OverlayFrame {
                device: &self.device,
                queue: &self.queue,
                target: view,
                surface_format: self.surface_format,
                gpu_epoch: self.gpu_epoch,
            };
            self.overlay_stack.render_all(&frame, encoder, area);
        }
    }
}

/// 把平面行宽补齐到 wgpu 要求的 `bytes_per_row` 对齐（256 的倍数）
///
/// FFmpeg 只把 linesize 对齐到 32/64，所以 1080p 的 Y 行宽正好是 1920 —— 不是
/// 256 的倍数，直接交给 `write_texture` 会触发校验失败。已对齐时零拷贝返回。
fn aligned_rows(
    data: &[u8],
    stride: usize,
    row_bytes: usize,
    rows: usize,
) -> (Cow<'_, [u8]>, usize) {
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
    let pitch = stride.max(row_bytes).div_ceil(align) * align;
    if pitch == stride {
        return (Cow::Borrowed(data), stride);
    }
    let mut padded = vec![0u8; pitch * rows];
    for row in 0..rows {
        let src = row * stride;
        let end = (src + row_bytes).min(data.len());
        if src < end {
            padded[row * pitch..row * pitch + (end - src)].copy_from_slice(&data[src..end]);
        }
    }
    (Cow::Owned(padded), pitch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dyl_ffmpeg::{ColorPrimaries, ColorRange, ColorSpace};

    fn frame(pts: Option<i64>) -> VideoFrame {
        VideoFrame {
            width: 2,
            height: 2,
            display_width: 2,
            display_height: 2,
            orientation: Default::default(),
            format: PixelFormat::Nv12,
            color_space: ColorSpace::Unspecified,
            color_primaries: ColorPrimaries::Unspecified,
            color_range: ColorRange::Unspecified,
            color_transfer: dyl_ffmpeg::ColorTransfer::Sdr,
            planes: vec![],
            gpu_texture: None,
            pts,
            time_base: dyl_ffmpeg::time_base(1, 1000),
        }
    }

    /// 1080p 的 Y 行宽是 1920（FFmpeg 只按 32/64 对齐），不补齐会被 wgpu 拒绝
    #[test]
    fn unaligned_rows_are_padded_to_wgpu_alignment() {
        let stride = 1920usize;
        let rows = 4usize;
        let mut data = vec![0u8; stride * rows];
        for (r, row) in data.chunks_mut(stride).enumerate() {
            row[0] = 10 + r as u8;
            row[1919] = 200;
        }

        let (padded, pitch) = aligned_rows(&data, stride, 1920, rows);
        assert_eq!(pitch, 2048);
        assert_eq!(padded.len(), 2048 * rows);
        for (r, row) in padded.chunks_exact(pitch).enumerate() {
            assert_eq!(row[0], 10 + r as u8, "行首像素被错位");
            assert_eq!(row[1919], 200, "行尾像素被错位");
            assert!(row[1920..].iter().all(|&b| b == 0), "填充区必须为 0");
        }
    }

    /// 已经对齐的行不能白白拷一遍
    #[test]
    fn aligned_rows_are_passed_through_without_copy() {
        let data = vec![7u8; 1536 * 2];
        let (out, pitch) = aligned_rows(&data, 1536, 1470, 2);
        assert_eq!(pitch, 1536);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(&*out, &data[..]);
    }

    #[test]
    fn frame_queue_keeps_newest_and_counts_overflow() {
        let mut queue = FrameQueue::new();
        assert!(!queue.push(Arc::new(frame(Some(1)))));
        assert!(!queue.push(Arc::new(frame(Some(2)))));
        assert!(queue.push(Arc::new(frame(Some(3)))));
        assert_eq!(queue.len(), FRAME_QUEUE_CAPACITY);
        assert_eq!(queue.pop().and_then(|f| f.pts), Some(2));
        assert_eq!(queue.pop().and_then(|f| f.pts), Some(3));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn frame_display_size_applies_sar_and_falls_back_to_coded_size() {
        let mut video = frame(None);
        video.width = 1920;
        video.height = 1080;
        video.display_width = 0;
        video.display_height = 0;
        assert_eq!(frame_display_size(&video), (1920, 1080));

        video.display_width = 608;
        video.display_height = 1080;
        assert_eq!(frame_display_size(&video), (608, 1080));
    }

    /// ADR-14：帧尺寸超出设备纹理上限时报错，而不是缩放或让 wgpu 在建纹理时炸
    #[test]
    fn oversized_frame_is_reported_not_scaled_down() {
        assert!(frame_size_error(1920, 1080, 2048).is_none());
        assert!(
            frame_size_error(2048, 2048, 2048).is_none(),
            "边界内等于上限"
        );
        let err = frame_size_error(3840, 2160, 2048).expect("4K over a 2048 ceiling");
        assert!(matches!(err, DylError::Render(_)), "{err}");
        // 绑定约束的是 Y 平面边长；UV 是半尺寸，永远不会先越界
        assert!(frame_size_error(4096, 8, 2048).is_some());
        assert!(frame_size_error(8, 4096, 2048).is_some());
        // 没有设备（NullOutput 通路）时无从判断，不能因此拒绝帧
        assert!(frame_size_error(3840, 2160, 0).is_none());
    }

    #[test]
    fn output_stats_are_shared_through_arc() {
        let stats = Arc::new(OutputStats::new());
        let clone = Arc::clone(&stats);
        clone.record_rendered();
        clone.add_dropped(2);
        assert_eq!(
            stats.snapshot(),
            OutputStatsSnapshot {
                rendered_frames: 1,
                dropped_frames: 2
            }
        );
    }
}
