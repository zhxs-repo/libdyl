//! 视频输出抽象与 OutputSlot — pipeline 与呈现层之间的唯一交换点
//!
//! Pipeline 只认识 [`OutputSlot`]：它把同步后的帧提交进去，不关心背后是
//! 外部 Surface 渲染器、宿主合成器还是无 Surface 时的 [`NullOutput`]。
//! Surface 的创建、替换、分离由引擎在 slot 上原子换出。
//!
//! **前置条件**：`zero_copy` 解码模式需要 `attach_surface` 先于 `load_file`，
//! 因为 v2 零拷贝路径依赖 `attach_surface` 提取的 GPU 设备句柄。若 `load`
//! 早于 `attach`，引擎会告警并回退到 `auto` 模式（v1 硬解 + 回传）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use dyl_core::Result;
use dyl_ffmpeg::VideoFrame;
use parking_lot::Mutex;

use crate::overlay::Overlay;

/// 呈现统计。由输出实现与宿主合成器共享同一份原子计数。
#[derive(Debug, Default)]
pub struct OutputStats {
    rendered_frames: AtomicU64,
    dropped_frames: AtomicU64,
}

impl OutputStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_rendered(&self) {
        self.rendered_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_dropped(&self) {
        self.dropped_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_dropped(&self, count: u64) {
        self.dropped_frames.fetch_add(count, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> OutputStatsSnapshot {
        OutputStatsSnapshot {
            rendered_frames: self.rendered_frames.load(Ordering::Relaxed),
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
        }
    }
}

/// `OutputStats` 某一时刻的值，用于快照上报。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputStatsSnapshot {
    pub rendered_frames: u64,
    pub dropped_frames: u64,
}

/// 平台原生 Surface 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeSurfaceKind {
    AndroidNativeWindow,
    WindowsHwnd,
    MacosNsview,
    X11Window,
    WaylandSurface,
}

/// 平台原生 Surface 句柄。
///
/// 字段含义随 `kind` 变化：
/// - Android: `native_window` = `ANativeWindow*`
/// - Windows: `native_window` = `HWND`
/// - macOS: `native_window` = `NSView*`
/// - X11: `native_window` = `Window`，`native_display` = `Display*`
/// - Wayland: `native_window` = `wl_surface*`，`native_display` = `wl_display*`
#[derive(Debug, Clone, Copy)]
pub struct SurfaceHandle {
    pub kind: NativeSurfaceKind,
    pub native_window: u64,
    pub native_display: u64,
    pub width: u32,
    pub height: u32,
    /// 逻辑像素 → 物理像素倍率（宿主窗口的 DPR）；1.0 = 宿主没告知
    ///
    /// `width`/`height` 是物理像素，而这个倍率是给**固定参考字号**用的：弹幕基准
    /// 字号按逻辑像素定义，上屏要乘它，否则高分屏上字只有一半大。
    pub scale_factor: f32,
}

impl SurfaceHandle {
    pub fn new(
        kind: NativeSurfaceKind,
        native_window: u64,
        native_display: u64,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            kind,
            native_window,
            native_display,
            width,
            height,
            scale_factor: 1.0,
        }
    }

    /// 补上宿主 DPR；非有限值或非正数按 1.0 处理
    pub fn with_scale_factor(mut self, scale_factor: f32) -> Self {
        self.scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        self
    }

    pub fn android(native_window: u64, width: u32, height: u32) -> Self {
        Self::new(
            NativeSurfaceKind::AndroidNativeWindow,
            native_window,
            0,
            width,
            height,
        )
    }

    pub fn windows_hwnd(hwnd: u64, width: u32, height: u32) -> Self {
        Self::new(NativeSurfaceKind::WindowsHwnd, hwnd, 0, width, height)
    }

    pub fn macos_nsview(view: u64, width: u32, height: u32) -> Self {
        Self::new(NativeSurfaceKind::MacosNsview, view, 0, width, height)
    }

    pub fn x11_window(window: u64, display: u64, width: u32, height: u32) -> Self {
        Self::new(NativeSurfaceKind::X11Window, window, display, width, height)
    }

    pub fn wayland_surface(surface: u64, display: u64, width: u32, height: u32) -> Self {
        Self::new(
            NativeSurfaceKind::WaylandSurface,
            surface,
            display,
            width,
            height,
        )
    }
}

/// 视频输出抽象。
///
/// 只负责配置、提交、统计与生命周期；窗口、事件循环、标题栏都归 shell。
pub trait VideoOutput: Send {
    /// 提交一帧；实现自行决定排队/上屏节拍。
    fn submit_frame(&mut self, frame: &Arc<VideoFrame>) -> Result<()>;

    /// 宿主窗口尺寸变化。
    fn resize(&mut self, width: u32, height: u32) -> Result<()>;

    /// 替换叠加层栈（字幕、弹幕）。
    fn set_overlays(&mut self, _overlays: Vec<Box<dyn Overlay>>) {}

    /// 切换空间上采样算法。默认无操作：只有真正持有合成器的输出
    /// （`ExternalRenderer` / shell 自己处理）才需要响应。
    fn set_upscale(&mut self, _cfg: crate::upscale::UpscaleConfig) {}

    /// 冻结叠加层挂钟（暂停/EOF）。
    fn freeze_overlay_clock(&self) {}

    /// 强制重绘一帧（宿主窗口内容被系统擦除时）。默认无操作。
    ///
    /// 暂停/EOF 后渲染线程不再 present，宿主若被 GDI/DWM 擦除画面就没有
    /// 下一次上屏可依赖；宿主可调用此方法把 `last_frame` 重新合成一次。
    fn redraw(&mut self) -> Result<()> {
        Ok(())
    }

    fn stats(&self) -> OutputStatsSnapshot {
        OutputStatsSnapshot::default()
    }

    /// 同步释放原生 Surface 引用；返回 Ok 表示宿主可以销毁窗口。
    fn detach(&mut self) -> Result<()> {
        Ok(())
    }

    /// 截图：把当前帧（可选含字幕/弹幕叠加层）编码为 PNG 并保存到临时文件，
    /// 返回文件路径。默认实现返回 `NotSupported`。
    fn capture_screenshot(&mut self, _with_subtitle: bool, _with_danmaku: bool) -> Result<String> {
        Err(dyl_core::DylError::NotSupported(
            "screenshot is not supported by this output".into(),
        ))
    }

    /// 检查 Surface 是否因 GPU 设备移除/窗口销毁等丢失，并复位标志。
    ///
    /// 返回 `true` 表示 Surface 已不可用，引擎应将状态收敛到 `Lost` 并通知 Shell。
    /// 默认实现返回 `false`（NullOutput / HostVideoOutput 不持有 GPU Surface）。
    fn take_surface_lost(&mut self) -> bool {
        false
    }

    /// 设置 v2 GPU 纹理导入失败的共享标志。
    ///
    /// 渲染线程发现 `texture_from_raw` 失败时设置此标志，解码线程检测到后
    /// 清除 `hw_v2` 回退到 v1 回传路径。只有持有 `FrameCompositor` 的输出
    /// （`ExternalRenderer`）需要响应。
    fn set_gpu_texture_disabled_flag(&mut self, _flag: Arc<AtomicBool>) {}
}

/// 无 Surface 时的输出：丢帧，音频与主时钟照常前进。
#[derive(Debug, Default)]
pub struct NullOutput {
    dropped_frames: u64,
}

impl NullOutput {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VideoOutput for NullOutput {
    fn submit_frame(&mut self, _frame: &Arc<VideoFrame>) -> Result<()> {
        self.dropped_frames += 1;
        Ok(())
    }

    fn resize(&mut self, _width: u32, _height: u32) -> Result<()> {
        Ok(())
    }

    fn stats(&self) -> OutputStatsSnapshot {
        OutputStatsSnapshot {
            rendered_frames: 0,
            dropped_frames: self.dropped_frames,
        }
    }
}

/// Pipeline 与呈现层之间的唯一交换点。
///
/// 引擎持有 slot，Surface attach/detach 通过 [`OutputSlot::replace`] 原子换出；
/// pipeline 只在本对象上提交帧，不感知 Surface 生命周期。
pub struct OutputSlot {
    output: Mutex<Box<dyn VideoOutput>>,
    /// Surface 重建时恢复暂停/EOF 画面；只缓存 CPU 帧，GPU 句柄跨设备无效。
    last_cpu_frame: Mutex<Option<Arc<VideoFrame>>>,
}

impl OutputSlot {
    pub fn new(output: Box<dyn VideoOutput>) -> Arc<Self> {
        Arc::new(Self {
            output: Mutex::new(output),
            last_cpu_frame: Mutex::new(None),
        })
    }

    pub fn null() -> Arc<Self> {
        Self::new(Box::new(NullOutput::new()))
    }

    pub fn submit(&self, frame: &Arc<VideoFrame>) -> Result<()> {
        self.output.lock().submit_frame(frame)?;
        if frame.gpu_texture.is_none() {
            *self.last_cpu_frame.lock() = Some(Arc::clone(frame));
        }
        Ok(())
    }

    pub fn last_cpu_frame(&self) -> Option<Arc<VideoFrame>> {
        self.last_cpu_frame.lock().clone()
    }

    pub fn clear_last_cpu_frame(&self) {
        *self.last_cpu_frame.lock() = None;
    }

    pub fn resize(&self, width: u32, height: u32) -> Result<()> {
        self.output.lock().resize(width, height)
    }

    pub fn set_overlays(&self, overlays: Vec<Box<dyn Overlay>>) {
        self.output.lock().set_overlays(overlays);
    }

    pub fn set_upscale(&self, cfg: crate::upscale::UpscaleConfig) {
        self.output.lock().set_upscale(cfg);
    }

    pub fn freeze_overlay_clock(&self) {
        self.output.lock().freeze_overlay_clock();
    }

    pub fn redraw(&self) -> Result<()> {
        self.output.lock().redraw()
    }

    pub fn stats(&self) -> OutputStatsSnapshot {
        self.output.lock().stats()
    }

    pub fn capture_screenshot(&self, with_subtitle: bool, with_danmaku: bool) -> Result<String> {
        self.output
            .lock()
            .capture_screenshot(with_subtitle, with_danmaku)
    }

    pub fn take_surface_lost(&self) -> bool {
        self.output.lock().take_surface_lost()
    }

    /// 设置 v2 GPU 纹理导入失败的共享标志（由 `Pipeline::start` 调用）
    pub fn set_gpu_texture_disabled_flag(&self, flag: Arc<AtomicBool>) {
        self.output.lock().set_gpu_texture_disabled_flag(flag);
    }

    /// 换出新输出。返回的旧输出由调用方决定 `detach` 与 drop 时机。
    pub fn replace(&self, next: Box<dyn VideoOutput>) -> Box<dyn VideoOutput> {
        std::mem::replace(&mut *self.output.lock(), next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dyl_ffmpeg::{ColorPrimaries, ColorRange, ColorSpace, PixelFormat, VideoFrame};

    fn frame() -> VideoFrame {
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
            pts: Some(0),
            time_base: dyl_ffmpeg::time_base(1, 1000),
        }
    }

    #[test]
    fn null_output_drops_frames_and_counts_them() {
        let f = Arc::new(frame());
        let mut out = NullOutput::new();
        for _ in 0..3 {
            out.submit_frame(&f).unwrap();
        }
        assert_eq!(
            out.stats(),
            OutputStatsSnapshot {
                rendered_frames: 0,
                dropped_frames: 3
            }
        );
    }

    #[test]
    fn slot_replaces_output_atomically() {
        let slot = OutputSlot::null();
        slot.submit(&Arc::new(frame())).unwrap();
        assert_eq!(slot.stats().dropped_frames, 1);

        let old = slot.replace(Box::new(NullOutput::new()));
        assert_eq!(old.stats().dropped_frames, 1);
        slot.submit(&Arc::new(frame())).unwrap();
        assert_eq!(slot.stats().dropped_frames, 1);
    }

    #[test]
    fn slot_retains_last_cpu_frame_across_output_replace() {
        let slot = OutputSlot::null();
        let frame = Arc::new(frame());
        slot.submit(&frame).unwrap();
        slot.replace(Box::new(NullOutput::new()));
        let restored = slot.last_cpu_frame().expect("last CPU frame");
        assert!(Arc::ptr_eq(&frame, &restored));
        slot.clear_last_cpu_frame();
        assert!(slot.last_cpu_frame().is_none());
    }

    #[test]
    fn surface_handle_carries_kind_and_geometry() {
        let h = SurfaceHandle::windows_hwnd(0x1234, 1280, 720);
        assert_eq!(h.kind, NativeSurfaceKind::WindowsHwnd);
        assert_eq!(h.native_window, 0x1234);
        assert_eq!((h.width, h.height), (1280, 720));
    }
}
