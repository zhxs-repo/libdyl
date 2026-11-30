//! AaudioOutput — Android AAudio 原生音频输出实现
//!
//! 使用 Android NDK 的 AAudio C API 实现低延迟音频输出。
//! 仅在 `target_os = "android"` 上编译；其他平台此模块不可用。
//!
//! 与 `CpalOutput` 的对比：
//! - **延迟**: AAudio 原生支持低延迟模式（AAUDIO_PERFORMANCE_MODE_LOW_LATENCY）
//! - **音频焦点**: 可通过 `setAudioFocus` 管理（Android 8.0+）
//! - **兼容性**: AAudio 需要 Android 8.0 (API 26+)，因此 `build.gradle.kts` 的
//!   minSdk 与 `.cargo/config.toml` 的 NDK target 都锁在 26；Android 上不再引入
//!   cpal/oboe（见 `dyl-audio/Cargo.toml` 的 target 门控）

#[cfg(target_os = "android")]
mod aaudio_sys {
    //! Raw FFI bindings to Android AAudio C API
    //!
    //! These are defined in `<aaudio/AAudio.h>` in the Android NDK.
    //! Link with `-laaudio`.

    #![allow(non_camel_case_types, non_snake_case, dead_code)]

    use std::os::raw::c_void;

    pub type aaudio_result_t = i32;
    pub type aaudio_stream_state_t = i32;
    pub type aaudio_direction_t = i32;
    pub type aaudio_format_t = i32;
    pub type aaudio_performance_mode_t = i32;
    pub type aaudio_sharing_mode_t = i32;
    pub type aaudio_data_callback_result_t = i32;

    pub const AAUDIO_OK: aaudio_result_t = 0;
    pub const AAUDIO_ERROR_BASE: aaudio_result_t = -900;

    pub const AAUDIO_DIRECTION_OUTPUT: aaudio_direction_t = 0;

    pub const AAUDIO_FORMAT_PCM_I16: aaudio_format_t = 1;
    pub const AAUDIO_FORMAT_PCM_FLOAT: aaudio_format_t = 2;

    pub const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: aaudio_performance_mode_t = 12;
    pub const AAUDIO_PERFORMANCE_MODE_NONE: aaudio_performance_mode_t = 10;

    pub const AAUDIO_SHARING_MODE_SHARED: aaudio_sharing_mode_t = 0;

    // 与 NDK AAudio.h 的 aaudio_stream_state_t 一致（UNINITIALIZED = 0 起算）
    pub const AAUDIO_STREAM_STATE_UNKNOWN: aaudio_stream_state_t = 1;
    pub const AAUDIO_STREAM_STATE_OPEN: aaudio_stream_state_t = 2;
    pub const AAUDIO_STREAM_STATE_STARTING: aaudio_stream_state_t = 3;
    pub const AAUDIO_STREAM_STATE_STARTED: aaudio_stream_state_t = 4;
    pub const AAUDIO_STREAM_STATE_PAUSING: aaudio_stream_state_t = 5;
    pub const AAUDIO_STREAM_STATE_PAUSED: aaudio_stream_state_t = 6;
    pub const AAUDIO_STREAM_STATE_FLUSHING: aaudio_stream_state_t = 7;
    pub const AAUDIO_STREAM_STATE_FLUSHED: aaudio_stream_state_t = 8;
    pub const AAUDIO_STREAM_STATE_STOPPING: aaudio_stream_state_t = 9;
    pub const AAUDIO_STREAM_STATE_STOPPED: aaudio_stream_state_t = 10;
    pub const AAUDIO_STREAM_STATE_CLOSING: aaudio_stream_state_t = 11;
    pub const AAUDIO_STREAM_STATE_CLOSED: aaudio_stream_state_t = 12;

    pub const AAUDIO_CALLBACK_RESULT_CONTINUE: aaudio_data_callback_result_t = 0;
    pub const AAUDIO_CALLBACK_RESULT_STOP: aaudio_data_callback_result_t = 1;

    pub const AAUDIO_UNSPECIFIED: i32 = 0;

    /// AAudio data callback function type
    pub type AAudioStream_dataCallback = Option<
        unsafe extern "C" fn(
            stream: *mut AAudioStreamStruct,
            userData: *mut c_void,
            audioData: *mut c_void,
            numFrames: i32,
        ) -> aaudio_data_callback_result_t,
    >;

    /// AAudio error callback function type
    pub type AAudioStream_errorCallback = Option<
        unsafe extern "C" fn(
            stream: *mut AAudioStreamStruct,
            userData: *mut c_void,
            error: aaudio_result_t,
        ),
    >;

    /// Opaque stream struct
    #[repr(C)]
    pub struct AAudioStreamStruct {
        _opaque: [u8; 0],
    }

    /// Opaque builder struct
    #[repr(C)]
    pub struct AAudioStreamBuilderStruct {
        _opaque: [u8; 0],
    }

    pub type AAudioStream = AAudioStreamStruct;
    pub type AAudioStreamBuilder = AAudioStreamBuilderStruct;

    // FFI function declarations
    //
    // `libaaudio.so` ships in the NDK's sysroot from API 26 onwards, so the
    // link attribute is what actually resolves these symbols at cdylib link
    // time. `-Wl,--no-undefined` (see dyl-ffmpeg/build.rs) makes a name
    // typo here a *build* failure instead of a runtime dlopen crash.
    #[link(name = "aaudio")]
    extern "C" {
        pub fn AAudio_createStreamBuilder(
            builder: *mut *mut AAudioStreamBuilder,
        ) -> aaudio_result_t;

        pub fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder);

        pub fn AAudioStreamBuilder_setDirection(
            builder: *mut AAudioStreamBuilder,
            direction: aaudio_direction_t,
        );

        pub fn AAudioStreamBuilder_setSampleRate(
            builder: *mut AAudioStreamBuilder,
            sampleRate: i32,
        );

        pub fn AAudioStreamBuilder_setChannelCount(
            builder: *mut AAudioStreamBuilder,
            channelCount: i32,
        );

        // NOTE: the NDK spells this `setFormat`, not `setSampleFormat`. A wrong
        // name here would link silently (undefined symbols are allowed in a
        // cdylib) and only fail on the device as
        // `dlopen failed: undefined symbol: AAudioStreamBuilder_setSampleFormat`.
        pub fn AAudioStreamBuilder_setFormat(
            builder: *mut AAudioStreamBuilder,
            format: aaudio_format_t,
        );

        pub fn AAudioStreamBuilder_setPerformanceMode(
            builder: *mut AAudioStreamBuilder,
            mode: aaudio_performance_mode_t,
        );

        pub fn AAudioStreamBuilder_setSharingMode(
            builder: *mut AAudioStreamBuilder,
            sharingMode: aaudio_sharing_mode_t,
        );

        pub fn AAudioStreamBuilder_setDataCallback(
            builder: *mut AAudioStreamBuilder,
            callback: AAudioStream_dataCallback,
            userData: *mut c_void,
        );

        pub fn AAudioStreamBuilder_setErrorCallback(
            builder: *mut AAudioStreamBuilder,
            callback: AAudioStream_errorCallback,
            userData: *mut c_void,
        );

        pub fn AAudioStreamBuilder_openStream(
            builder: *mut AAudioStreamBuilder,
            stream: *mut *mut AAudioStream,
        ) -> aaudio_result_t;

        pub fn AAudioStream_requestStart(stream: *mut AAudioStream) -> aaudio_result_t;

        pub fn AAudioStream_requestPause(stream: *mut AAudioStream) -> aaudio_result_t;

        pub fn AAudioStream_requestStop(stream: *mut AAudioStream) -> aaudio_result_t;

        pub fn AAudioStream_close(stream: *mut AAudioStream) -> aaudio_result_t;

        pub fn AAudioStream_getState(stream: *mut AAudioStream) -> aaudio_stream_state_t;

        pub fn AAudioStream_waitForStateChange(
            stream: *mut AAudioStream,
            inputState: aaudio_stream_state_t,
            nextState: *mut aaudio_stream_state_t,
            timeoutNanoseconds: i64,
        ) -> aaudio_result_t;

        pub fn AAudioStream_getSampleRate(stream: *mut AAudioStream) -> i32;

        pub fn AAudioStream_getChannelCount(stream: *mut AAudioStream) -> i32;

        pub fn AAudioStream_getFramesPerBurst(stream: *mut AAudioStream) -> i32;

        pub fn AAudioStream_getFramesRead(stream: *mut AAudioStream) -> i64;

        pub fn AAudioStream_getFramesWritten(stream: *mut AAudioStream) -> i64;

        pub fn AAudioStream_write(
            stream: *mut AAudioStream,
            buffer: *const c_void,
            numFrames: i32,
            timeoutNanoseconds: i64,
        ) -> i32; // returns frames written or negative error
    }
}

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dyl_core::{AudioFormat, ChannelLayout, DylError, Result};
use dyl_ffmpeg::AudioFrame;
use parking_lot::Mutex;

use crate::resample::AudioConverter;
use crate::traits::AudioOutput;

/// AAudio ring buffer 容量上限：约 1 秒的立体声 48kHz 采样
const MAX_BUFFER_SAMPLES: usize = 48000 * 2;
const STATE_TIMEOUT: Duration = Duration::from_secs(1);
const BUFFERED_WRITE_TIMEOUT: Duration = Duration::from_millis(10);

/// AAudio 音频输出实现（仅 Android）
///
/// 使用 AAudio C API 的 push 模式（`AAudioStream_write`）输出音频。
/// 与 `CpalOutput` 的 pull 模式（回调）不同，push 模式由调用方主动写入数据。
///
/// 优势：
/// - 低延迟（`AAUDIO_PERFORMANCE_MODE_LOW_LATENCY`）
/// - 原生音频焦点管理
/// - 无需 cpal 中间层
#[cfg(target_os = "android")]
pub struct AaudioOutput {
    stream: Option<*mut aaudio_sys::AAudioStream>,
    /// 设备声道布局的待播采样：写入 AAudio 前的本地缓冲
    buffer: Arc<Mutex<VecDeque<f32>>>,
    volume: Arc<std::sync::atomic::AtomicU32>,
    /// 播放速率（存储为 speed×1000 的定点数；1000 = 1.0x）
    speed: Arc<AtomicU32>,
    /// 声道映射 + 重采样 + 限幅：设备音道/采样率与源不一致时全部在这里完成
    converter: AudioConverter,
    /// 转换结果的复用缓冲（音频路径上不允许逐帧分配）
    scratch: Vec<f32>,
    /// 写设备前的音量 scratch，同样复用
    device_scratch: Vec<f32>,
    /// 设备变化标志：AAudio error callback 设置，audio_output_loop 检测并调用 reinit
    needs_reinit: Arc<AtomicBool>,
    /// 源格式：reinit 时用它们重新初始化，布局不能丢
    src_sample_rate: u32,
    src_channels: u32,
    src_layout: ChannelLayout,
}

// SAFETY: AaudioOutput is only used from a dedicated audio thread.
// The AAudioStream pointer is not accessed concurrently.
#[cfg(target_os = "android")]
unsafe impl Send for AaudioOutput {}

/// AAudio error callback：设备断开/重连时设置 needs_reinit flag
///
/// user_data 指向 AaudioOutput.needs_reinit 的 AtomicBool（通过 Arc::as_ptr）。
/// 安全性：AaudioOutput 持有 Arc 的 clone，stream close 后 callback 不再被调用，
/// 故指针在 callback 使用期间始终有效。AtomicBool 是 Sync 的，多线程访问安全。
#[cfg(target_os = "android")]
unsafe extern "C" fn aaudio_error_callback(
    _stream: *mut aaudio_sys::AAudioStream,
    user_data: *mut std::os::raw::c_void,
    error: aaudio_sys::aaudio_result_t,
) {
    let needs_reinit = &*(user_data as *const AtomicBool);
    tracing::warn!("AAudio error callback: error={}, requesting reinit", error);
    needs_reinit.store(true, Ordering::Release);
}

#[cfg(target_os = "android")]
impl AaudioOutput {
    pub fn new() -> Self {
        Self {
            stream: None,
            buffer: Arc::new(Mutex::new(VecDeque::new())),
            volume: Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits())),
            speed: Arc::new(AtomicU32::new(1000)),
            // 未 init 前按 1:1 透传
            converter: AudioConverter::new(0, 1, 0, 1),
            scratch: Vec::new(),
            device_scratch: Vec::new(),
            needs_reinit: Arc::new(AtomicBool::new(false)),
            src_sample_rate: 0,
            src_channels: 0,
            src_layout: ChannelLayout::Unspecified,
        }
    }

    /// 这一帧写入后会占用多少**设备帧**（含声道映射、重采样与变速）
    ///
    /// 与 `CpalOutput::device_frames_for` 同一判据，`accepts` 与 `write` 共用，
    /// 背压记账和实际写入才不会错位。
    fn device_frames_for(&self, frame: &AudioFrame) -> usize {
        let src_ch = self.converter.mix().in_ch().max(1);
        let src_frames = frame.samples.len() / src_ch;
        self.converter
            .frames_for(src_frames, self.speed.load(Ordering::Relaxed))
    }

    fn wait_for_state(
        stream: *mut aaudio_sys::AAudioStream,
        target: aaudio_sys::aaudio_stream_state_t,
    ) -> Result<()> {
        let deadline = Instant::now() + STATE_TIMEOUT;
        let mut input = unsafe { aaudio_sys::AAudioStream_getState(stream) };
        loop {
            if input == target {
                return Ok(());
            }
            if matches!(
                input,
                aaudio_sys::AAUDIO_STREAM_STATE_CLOSING | aaudio_sys::AAUDIO_STREAM_STATE_CLOSED
            ) {
                return Err(DylError::Audio(format!(
                    "AAudio stream closed while waiting for state {target}, got {input}"
                )));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DylError::Audio(format!(
                    "AAudio stream timed out waiting for state {target}, got {input}"
                )));
            }
            let mut next = input;
            let result = unsafe {
                aaudio_sys::AAudioStream_waitForStateChange(
                    stream,
                    input,
                    &mut next,
                    remaining.as_nanos().min(i64::MAX as u128) as i64,
                )
            };
            if result != aaudio_sys::AAUDIO_OK {
                return Err(DylError::Audio(format!(
                    "AAudioStream_waitForStateChange({target}) failed: {result}"
                )));
            }
            input = next;
        }
    }

    fn start_stream(stream: *mut aaudio_sys::AAudioStream) -> Result<()> {
        let result = unsafe { aaudio_sys::AAudioStream_requestStart(stream) };
        if result != aaudio_sys::AAUDIO_OK {
            return Err(DylError::Audio(format!(
                "AAudioStream_requestStart failed: {result}"
            )));
        }
        Self::wait_for_state(stream, aaudio_sys::AAUDIO_STREAM_STATE_STARTED)
    }

    fn pause_stream(stream: *mut aaudio_sys::AAudioStream) -> Result<()> {
        let result = unsafe { aaudio_sys::AAudioStream_requestPause(stream) };
        if result != aaudio_sys::AAUDIO_OK {
            return Err(DylError::Audio(format!(
                "AAudioStream_requestPause failed: {result}"
            )));
        }
        Self::wait_for_state(stream, aaudio_sys::AAUDIO_STREAM_STATE_PAUSED)
    }

    fn stop_stream(stream: *mut aaudio_sys::AAudioStream) -> Result<()> {
        if unsafe { aaudio_sys::AAudioStream_getState(stream) }
            == aaudio_sys::AAUDIO_STREAM_STATE_STOPPED
        {
            return Ok(());
        }
        let result = unsafe { aaudio_sys::AAudioStream_requestStop(stream) };
        if result != aaudio_sys::AAUDIO_OK {
            return Err(DylError::Audio(format!(
                "AAudioStream_requestStop failed: {result}"
            )));
        }
        Self::wait_for_state(stream, aaudio_sys::AAUDIO_STREAM_STATE_STOPPED)
    }

    fn write_buffer(&mut self, timeout: Duration) -> Result<()> {
        let Some(stream) = self.stream else {
            return Ok(());
        };
        let out_ch = self.converter.mix().out_ch().max(1);
        let burst = unsafe { aaudio_sys::AAudioStream_getFramesPerBurst(stream) }.max(1) as usize;
        let max_frames = burst * 4;
        let vol = f32::from_bits(self.volume.load(std::sync::atomic::Ordering::Relaxed));
        let mut buf = self.buffer.lock();
        let mut device = std::mem::take(&mut self.device_scratch);
        let deadline = Instant::now() + timeout;
        let mut result = Ok(());

        loop {
            let writable_frames = (buf.len() / out_ch).min(max_frames);
            if writable_frames == 0 {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let sample_count = writable_frames * out_ch;
            device.clear();
            device.extend(buf.iter().take(sample_count).map(|s| *s * vol));
            let written = unsafe {
                aaudio_sys::AAudioStream_write(
                    stream,
                    device.as_ptr() as *const std::ffi::c_void,
                    writable_frames as i32,
                    remaining.as_nanos().min(i64::MAX as u128) as i64,
                )
            };
            if written > 0 {
                let frames = (written as usize).min(writable_frames);
                for _ in 0..frames * out_ch {
                    buf.pop_front();
                }
            } else if written < 0 {
                self.needs_reinit.store(true, Ordering::Release);
                result = Err(DylError::Audio(format!(
                    "AAudioStream_write error: {written}"
                )));
                break;
            } else {
                break;
            }
        }

        self.device_scratch = device;
        result
    }
}

#[cfg(target_os = "android")]
impl Default for AaudioOutput {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "android")]
impl AudioOutput for AaudioOutput {
    fn init(&mut self, format: &AudioFormat) -> Result<()> {
        let AudioFormat {
            sample_rate,
            channels,
            channel_layout,
            ..
        } = format;
        let sample_rate = *sample_rate;
        let channels = *channels;
        tracing::info!(
            "AaudioOutput::init: {}Hz {}ch layout={:?}",
            sample_rate,
            channels,
            channel_layout
        );

        self.src_sample_rate = sample_rate;
        self.src_channels = channels;
        self.src_layout = channel_layout.clone();

        // 流的实际格式（设备可能不接受请求的采样率/声道数）
        let mut dev_rate = sample_rate;
        let mut dev_ch = channels;

        unsafe {
            let mut builder: *mut aaudio_sys::AAudioStreamBuilder = std::ptr::null_mut();
            let result = aaudio_sys::AAudio_createStreamBuilder(&mut builder);
            if result != aaudio_sys::AAUDIO_OK {
                return Err(DylError::Audio(format!(
                    "AAudio_createStreamBuilder failed: {}",
                    result
                )));
            }

            aaudio_sys::AAudioStreamBuilder_setDirection(
                builder,
                aaudio_sys::AAUDIO_DIRECTION_OUTPUT,
            );
            aaudio_sys::AAudioStreamBuilder_setSampleRate(builder, sample_rate as i32);
            aaudio_sys::AAudioStreamBuilder_setChannelCount(builder, channels as i32);
            aaudio_sys::AAudioStreamBuilder_setFormat(builder, aaudio_sys::AAUDIO_FORMAT_PCM_FLOAT);
            aaudio_sys::AAudioStreamBuilder_setPerformanceMode(
                builder,
                aaudio_sys::AAUDIO_PERFORMANCE_MODE_LOW_LATENCY,
            );
            aaudio_sys::AAudioStreamBuilder_setSharingMode(
                builder,
                aaudio_sys::AAUDIO_SHARING_MODE_SHARED,
            );

            // 注册 error callback：设备断开/重连时设置 needs_reinit flag
            let needs_reinit_ptr = Arc::as_ptr(&self.needs_reinit) as *mut std::os::raw::c_void;
            aaudio_sys::AAudioStreamBuilder_setErrorCallback(
                builder,
                Some(aaudio_error_callback),
                needs_reinit_ptr,
            );

            let mut stream: *mut aaudio_sys::AAudioStream = std::ptr::null_mut();
            let result = aaudio_sys::AAudioStreamBuilder_openStream(builder, &mut stream);

            // 清理 builder（无论成功失败）
            aaudio_sys::AAudioStreamBuilder_delete(builder);

            if result != aaudio_sys::AAUDIO_OK || stream.is_null() {
                return Err(DylError::Audio(format!(
                    "AAudioStreamBuilder_openStream failed: {}",
                    result
                )));
            }

            // 获取实际采样率（可能与请求的不同）
            let actual_rate = aaudio_sys::AAudioStream_getSampleRate(stream);
            if actual_rate > 0 {
                dev_rate = actual_rate as u32;
                tracing::info!(
                    "AaudioOutput: actual sample rate = {}Hz (requested {}Hz)",
                    actual_rate,
                    sample_rate
                );
            }

            // 单声道流在部分设备上会被 AAudio 自行改开立体声（openStream 返回
            // -889 后 MONO → STEREO 重试）。写入按流的真实声道排布，否则
            // AAudioStream_write 会按立体声解释单声道缓冲，多读出一倍采样。
            let actual_channels = aaudio_sys::AAudioStream_getChannelCount(stream);
            if actual_channels > 0 {
                dev_ch = actual_channels as u32;
                if actual_channels as u32 != channels {
                    tracing::info!(
                        "AaudioOutput: actual channel count = {} (requested {})",
                        actual_channels,
                        channels
                    );
                }
            }

            // 启动流并等待异步状态落地后才允许写入。
            if let Err(error) = Self::start_stream(stream) {
                aaudio_sys::AAudioStream_close(stream);
                return Err(error);
            }

            self.stream = Some(stream);
        }

        // 转换器按流的**实际**格式建：设备改了声道数而转换器仍按源声道写入，
        // AAudioStream_write 会按设备的声道数解释缓冲区，越界读或静音。
        self.converter = AudioConverter::with_layout(
            sample_rate,
            channels,
            dev_rate,
            dev_ch,
            channel_layout.clone(),
        );
        tracing::info!(
            "AaudioOutput: stream started ({}Hz {}ch → 设备 {}Hz {}ch)",
            sample_rate,
            channels,
            dev_rate,
            dev_ch
        );

        Ok(())
    }

    fn write(&mut self, frame: &AudioFrame) -> Result<()> {
        let out_ch = self.converter.mix().out_ch().max(1);

        // 声道映射 + 重采样 + 限幅都收在转换器里，缓冲里始终是设备帧的交错布局
        self.converter
            .convert(frame, self.speed.load(Ordering::Relaxed), &mut self.scratch);

        {
            let mut buf = self.buffer.lock();
            buf.extend(self.scratch.iter().copied());

            // Ring buffer 上限保护：按整帧丢弃保持交错布局的声道对齐。
            // 逐个 pop 会把左右声道错位，之后的音频全部变成噪声
            let excess = buf.len().saturating_sub(MAX_BUFFER_SAMPLES);
            let dropped_samples = excess - excess % out_ch;
            if dropped_samples > 0 {
                buf.drain(..dropped_samples);
                tracing::warn!("AaudioOutput: 缓冲超限，丢弃 {dropped_samples} 个采样");
            }
        }

        // 一次 burst 装不下整帧时继续写，直到本帧全部提交或 100ms 预算耗尽。
        // 残余采样由 write_buffered 在后续循环和 EOF 排空时继续推送。
        self.write_buffer(Duration::from_millis(100))
    }

    fn write_buffered(&mut self) -> Result<()> {
        self.write_buffer(BUFFERED_WRITE_TIMEOUT)
    }

    fn set_volume(&mut self, volume: f32) {
        let v = volume.clamp(0.0, 1.0);
        self.volume
            .store(v.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// 本地 ring buffer 装得下这一帧（重采样、变速、按设备声道布局后）吗
    fn accepts(&self, frame: &AudioFrame) -> bool {
        let out_ch = self.converter.mix().out_ch().max(1);
        let needed = self.device_frames_for(frame) * out_ch;
        self.buffer.lock().len() + needed <= MAX_BUFFER_SAMPLES
    }

    /// 冻结设备消费：不暂停的话缓冲里的旧采样会在"已暂停"期间继续放完
    fn pause(&mut self) -> Result<()> {
        if let Some(stream) = self.stream {
            Self::pause_stream(stream)?;
        }
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if let Some(stream) = self.stream {
            Self::start_stream(stream)?;
        }
        Ok(())
    }

    /// 丢弃未播采样（seek / flush 语义）
    ///
    /// AAudio 没有独立的 flush 入口：`requestStop` 会同步停流并丢弃设备
    /// 内部队列里尚未播放的采样，随后 `requestStart` 复位供继续使用。
    /// 本地 ring buffer 同样要清空——两层里存的都是旧位置的采样。
    fn flush(&mut self) {
        self.buffer.lock().clear();
        // 重采样器的历史必须一起清：seek 后带着旧位置的尾巴会让新位置
        // 开头混进几十毫秒的旧音频
        self.converter.reset();
        if let Some(stream) = self.stream {
            if let Err(error) = Self::stop_stream(stream) {
                tracing::warn!("AaudioOutput: flush stop failed: {error}");
                self.needs_reinit.store(true, Ordering::Release);
                return;
            }
            if let Err(error) = Self::start_stream(stream) {
                tracing::warn!("AaudioOutput: flush start failed: {error}");
                self.needs_reinit.store(true, Ordering::Release);
            }
        }
    }

    /// EOF 排空判定：本地缓冲和设备队列都必须清空。
    fn has_pending_audio(&self) -> bool {
        if !self.buffer.lock().is_empty() {
            return true;
        }
        let Some(stream) = self.stream else {
            return false;
        };
        let written = unsafe { aaudio_sys::AAudioStream_getFramesWritten(stream) };
        let read = unsafe { aaudio_sys::AAudioStream_getFramesRead(stream) };
        written < 0 || read < 0 || written > read
    }

    /// 注入播放速率的共享 Arc（由 Pipeline 在 start 时调用）
    ///
    /// AAudio 走挂钟主时钟、没有音频时钟，故只需更新写入侧的重采样比例；
    /// 变速后 `audio_output_loop` 会 flush 掉按旧速率重采样的缓冲。
    fn set_speed_arc(&mut self, speed: Arc<AtomicU32>) {
        self.speed = speed;
    }

    fn needs_reinit(&self) -> bool {
        self.needs_reinit.load(Ordering::Acquire)
    }

    fn reinit(&mut self) -> Result<()> {
        tracing::info!("AaudioOutput::reinit: rebuilding after device change");
        if let Some(stream) = self.stream.take() {
            let stop_result = Self::stop_stream(stream);
            let close_result = unsafe { aaudio_sys::AAudioStream_close(stream) };
            stop_result?;
            if close_result != aaudio_sys::AAUDIO_OK {
                return Err(DylError::Audio(format!(
                    "AAudioStream_close failed: {close_result}"
                )));
            }
        }
        self.buffer.lock().clear();
        self.converter.reset();
        let format = AudioFormat::new(
            self.src_sample_rate,
            self.src_channels,
            self.src_layout.clone(),
        );
        match self.init(&format) {
            Ok(()) => {
                self.needs_reinit.store(false, Ordering::Release);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(target_os = "android")]
impl Drop for AaudioOutput {
    fn drop(&mut self) {
        tracing::info!("AaudioOutput::drop");
        if let Some(stream) = self.stream.take() {
            unsafe {
                let _ = Self::stop_stream(stream);
                let _ = aaudio_sys::AAudioStream_close(stream);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "android")]
    use super::*;

    #[test]
    #[cfg(target_os = "android")]
    fn test_aaudio_output_new() {
        let output = AaudioOutput::new();
        assert!((output.volume() - 1.0).abs() < 0.001);
        assert!(output.stream.is_none());
    }

    #[test]
    #[cfg(target_os = "android")]
    fn test_aaudio_set_volume() {
        let mut output = AaudioOutput::new();
        output.set_volume(0.5);
        assert!((output.volume() - 0.5).abs() < 0.001);
        output.set_volume(1.5);
        assert!((output.volume() - 1.0).abs() < 0.001);
    }
}
