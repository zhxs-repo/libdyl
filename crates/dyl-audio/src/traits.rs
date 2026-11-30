//! 音频输出抽象
//!
//! trait 单独成模块，是为了让平台实现可以被 cfg 掉：
//! `CpalOutput` 需要 cpal（cpal 在 Android 上会拖进 oboe + CMake 构建），
//! `AaudioOutput` 只在 Android 编译。两边共用这里的 trait 签名，
//! 于是 `cpal_output` 整个模块可以加 `#[cfg(not(target_os = "android"))]`，
//! 而 `dyl-pipeline` 等调用方不需要任何条件编译。

use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use dyl_core::{AudioFormat, DylError, Result};

use crate::clock::AudioClock;
use dyl_ffmpeg::{AudioFrame, CompressedAudioFrame};

/// AudioOutput trait — 音频输出抽象
pub trait AudioOutput: Send {
    /// 初始化音频输出（采样率、声道数、真实声道布局）
    fn init(&mut self, format: &AudioFormat) -> Result<()>;

    /// 写入 PCM 音频
    fn write(&mut self, frame: &AudioFrame) -> Result<()>;

    /// 写入压缩音频（bitstream 直通）。默认拒绝：PCM 后端不应被误用。
    fn write_compressed(&mut self, _frame: &CompressedAudioFrame) -> Result<()> {
        Err(DylError::NotSupported(
            "compressed audio passthrough not supported by this output".into(),
        ))
    }

    /// 把后端本地缓冲中剩余的采样继续推给设备。
    ///
    /// push 模式的单次写入可能只接受一部分采样；调用方在无新帧和 EOF 排空时
    /// 反复调用此方法，避免残余采样永远留在本地缓冲里。
    fn write_buffered(&mut self) -> Result<()> {
        Ok(())
    }

    /// 设置音量（0.0 ~ 1.0）
    fn set_volume(&mut self, volume: f32);

    /// 获取当前音量
    fn volume(&self) -> f32;

    /// 现在写入这一帧放得下吗？
    ///
    /// 供调用方做背压：装不下就先不取新帧，而不是在 `write` 里丢采样。
    /// 默认 `true`：无法预知缓冲容量的实现不拦写入。
    fn accepts(&self, _frame: &AudioFrame) -> bool {
        true
    }

    /// 音频主时钟句柄；输出实现无法提供位置信息时返回 `None`
    ///
    /// 返回的句柄与输出侧共享同一份状态，`AVSync` 用它替代挂钟做主时钟。
    fn clock(&self) -> Option<AudioClock> {
        None
    }

    /// 冻结设备消费（暂停播放时必须调用，否则设备会把缓冲里的采样继续放完）
    fn pause(&mut self) -> Result<()> {
        Ok(())
    }

    /// 恢复设备消费
    fn resume(&mut self) -> Result<()> {
        Ok(())
    }

    /// 丢弃缓冲里尚未播放的采样（seek / stop）
    ///
    /// 同时清空主时钟的未播计数：这些采样永远不会到达扬声器。
    fn flush(&mut self) {}

    /// 本地缓冲或设备队列中是否仍有尚未播放完的音频？
    ///
    /// 音频流读到末尾时调用方要等它排空再退出：只看本地缓冲会在设备仍握着
    /// 最后一帧时提前 drop，导致结尾截断、主时钟停在片长之前。
    /// 默认 `false`：不维护缓冲的实现无需等待。
    fn has_pending_audio(&self) -> bool {
        false
    }

    /// 注入播放速率的共享 Arc（由 Pipeline 在 start 时调用）
    fn set_speed_arc(&mut self, _speed: Arc<AtomicU32>) {}

    /// 设备是否需要重建（热插拔、设备断开等）
    ///
    /// 由实现内部用 atomic flag 驱动：cpal/AAudio 的 error callback 设置 flag，
    /// `audio_output_loop` 每轮检查并调用 [`reinit`](Self::reinit)。
    fn needs_reinit(&self) -> bool {
        false
    }

    /// 重建音频输出连接（设备变化后）
    ///
    /// 销毁旧设备连接，重新获取默认输出设备并建立新连接。
    /// 缓冲、转换器、时钟全部重置——新设备的采样率/声道数可能与旧设备不同。
    /// 失败时 `needs_reinit` flag 保持 true，调用方会在下一轮重试。
    fn reinit(&mut self) -> Result<()> {
        Err(DylError::Audio("reinit not supported".into()))
    }
}
