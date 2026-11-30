//! Windows WASAPI bitstream passthrough（独占模式 IEC 61937）。
//!
//! cpal 只暴露共享模式的 PCM 流，无法请求 `KSDATAFORMAT_SUBTYPE_IEC61937_*`；
//! 这里直接走 IMMDeviceEnumerator → IAudioClient → IAudioRenderClient。
//! 设备不接受该子格式时 [`passthrough_supported`] 返回 false，上层必须回退
//! PCM 并告警，不能静默降级。

use std::ptr;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use dyl_core::{AudioFormat, AudioOutputMode, DylError, PassthroughCodec, Result};
use dyl_ffmpeg::{CompressedAudioFrame, Iec61937Framer};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_EXCLUSIVE, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL, KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL_PLUS,
    KSDATAFORMAT_SUBTYPE_IEC61937_DTS, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::clock::AudioClock;
use crate::traits::AudioOutput;

/// 独占模式缓冲时长：200 ms（100 ns 单位）
const BUFFER_DURATION_100NS: i64 = 200 * 10_000;
/// IEC 61937 载体固定 48 kHz / 2ch / 16-bit → 每帧 4 字节
const BYTES_PER_FRAME: usize = 4;
const SAMPLE_RATE: u32 = 48_000;
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);

fn subtype(codec: PassthroughCodec) -> windows::core::GUID {
    match codec {
        PassthroughCodec::Ac3 => KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL,
        PassthroughCodec::Eac3 => KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL_PLUS,
        PassthroughCodec::Dts => KSDATAFORMAT_SUBTYPE_IEC61937_DTS,
    }
}

fn wave_format(codec: PassthroughCodec) -> WAVEFORMATEXTENSIBLE {
    let mut format = WAVEFORMATEXTENSIBLE::default();
    format.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE as u16;
    format.Format.nChannels = 2;
    format.Format.nSamplesPerSec = SAMPLE_RATE;
    format.Format.nAvgBytesPerSec = SAMPLE_RATE * BYTES_PER_FRAME as u32;
    format.Format.nBlockAlign = BYTES_PER_FRAME as u16;
    format.Format.wBitsPerSample = 16;
    format.Format.cbSize = 22;
    format.Samples.wValidBitsPerSample = 16;
    format.dwChannelMask = 0x3; // FRONT_LEFT | FRONT_RIGHT
    format.SubFormat = subtype(codec);
    format
}

struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    fn new() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_FALSE 表示本线程已经是 MTA，调用方仍可继续用 COM，但不应由我们释放。
        if hr.0 < 0 {
            return Err(DylError::Audio(format!("CoInitializeEx failed: {hr:?}")));
        }
        Ok(Self {
            initialized: hr.0 == 0,
        })
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

fn open_client(codec: PassthroughCodec) -> Result<(ComGuard, IAudioClient, WAVEFORMATEXTENSIBLE)> {
    let com = ComGuard::new()?;
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|e| DylError::Audio(format!("MMDeviceEnumerator: {e}")))?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(|e| DylError::Audio(format!("default render endpoint: {e}")))?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| DylError::Audio(format!("IAudioClient: {e}")))?;
    Ok((com, client, wave_format(codec)))
}

/// 默认渲染设备能否接受该编码的 IEC 61937 独占流。
pub fn passthrough_supported(codec: PassthroughCodec) -> bool {
    let Ok((_com, client, format)) = open_client(codec) else {
        return false;
    };
    let hr = unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &format.Format, None) };
    // S_FALSE 表示只有“近似格式”可用；那会静默变成 PCM，必须当作不支持。
    hr.0 == 0
}

/// WASAPI 直通输出。仅由 `create_passthrough` 在探测成功后构造。
pub struct WasapiPassthroughOutput {
    codec: PassthroughCodec,
    /// COM 必须在整个音频线程生命周期内保持初始化，不能只活到 init 结束。
    _com: Option<ComGuard>,
    client: Option<IAudioClient>,
    render: Option<IAudioRenderClient>,
    buffer_frames: u32,
    framer: Iec61937Framer,
    clock: AudioClock,
    paused: bool,
}

// COM 接口只在专属音频线程上创建并使用，不跨线程共享。
unsafe impl Send for WasapiPassthroughOutput {}

impl WasapiPassthroughOutput {
    pub fn new(codec: PassthroughCodec) -> Self {
        Self {
            codec,
            _com: None,
            client: None,
            render: None,
            buffer_frames: 0,
            framer: Iec61937Framer::new(),
            clock: AudioClock::new(),
            paused: false,
        }
    }
}

impl AudioOutput for WasapiPassthroughOutput {
    fn init(&mut self, format: &AudioFormat) -> Result<()> {
        if format.mode != AudioOutputMode::Passthrough(self.codec) {
            return Err(DylError::InvalidArgument(
                "WasapiPassthroughOutput requires matching passthrough mode".into(),
            ));
        }
        let (com, client, wf) = open_client(self.codec)?;
        let hr = unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wf.Format, None) };
        if hr.0 != 0 {
            return Err(DylError::Audio(format!(
                "IEC 61937 format not supported for {}: {hr:?}",
                self.codec.as_str()
            )));
        }
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                0,
                BUFFER_DURATION_100NS,
                0,
                &wf.Format,
                None,
            )
        }
        .map_err(|e| DylError::Audio(format!("IAudioClient::Initialize: {e}")))?;
        let buffer_frames = unsafe { client.GetBufferSize() }
            .map_err(|e| DylError::Audio(format!("GetBufferSize: {e}")))?;
        let render: IAudioRenderClient = unsafe { client.GetService() }
            .map_err(|e| DylError::Audio(format!("IAudioRenderClient: {e}")))?;
        unsafe { client.Start() }
            .map_err(|e| DylError::Audio(format!("IAudioClient::Start: {e}")))?;

        self._com = Some(com);
        self.client = Some(client);
        self.render = Some(render);
        self.buffer_frames = buffer_frames;
        self.framer.reset();
        self.paused = false;
        self.clock.reset();
        tracing::info!(
            "WASAPI passthrough: {} IEC 61937, {}Hz 2ch, buffer={} frames",
            self.codec.as_str(),
            SAMPLE_RATE,
            buffer_frames
        );
        Ok(())
    }

    fn write(&mut self, _frame: &dyl_ffmpeg::AudioFrame) -> Result<()> {
        Err(DylError::InvalidState(
            "passthrough output cannot accept PCM frames".into(),
        ))
    }

    fn write_compressed(&mut self, frame: &CompressedAudioFrame) -> Result<()> {
        let Some(bytes) = self.framer.frame(frame.codec, &frame.data)? else {
            return Ok(());
        };
        let render = self
            .render
            .as_ref()
            .ok_or_else(|| DylError::InvalidState("passthrough output not initialized".into()))?;
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| DylError::InvalidState("passthrough output not initialized".into()))?;
        let frames = bytes.len().div_ceil(BYTES_PER_FRAME) as u32;

        let deadline = Instant::now() + WRITE_TIMEOUT;
        loop {
            let padding = unsafe { client.GetCurrentPadding() }
                .map_err(|e| DylError::Audio(format!("GetCurrentPadding: {e}")))?;
            if self.buffer_frames.saturating_sub(padding) >= frames {
                break;
            }
            if Instant::now() >= deadline {
                return Err(DylError::Audio("WASAPI passthrough buffer stalled".into()));
            }
            sleep(Duration::from_millis(2));
        }

        let ptr = unsafe { render.GetBuffer(frames) }
            .map_err(|e| DylError::Audio(format!("IAudioRenderClient::GetBuffer: {e}")))?;
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            let tail = frames as usize * BYTES_PER_FRAME - bytes.len();
            if tail > 0 {
                ptr::write_bytes(ptr.add(bytes.len()), 0, tail);
            }
            render.ReleaseBuffer(frames, 0)
        }
        .map_err(|e| DylError::Audio(format!("IAudioRenderClient::ReleaseBuffer: {e}")))?;

        let end_pts = frame
            .pts_secs()
            .map(|pts| pts + frames as f64 / SAMPLE_RATE as f64);
        self.clock.on_write(frames as u64, end_pts);
        Ok(())
    }

    fn set_volume(&mut self, _volume: f32) {
        // 直通时音量由 HDMI/SPDIF 接收端控制；这里不能改比特流。
    }

    fn volume(&self) -> f32 {
        1.0
    }

    fn clock(&self) -> Option<AudioClock> {
        Some(self.clock.clone())
    }

    fn pause(&mut self) -> Result<()> {
        if self.paused {
            return Ok(());
        }
        if let Some(client) = &self.client {
            unsafe { client.Stop() }
                .map_err(|e| DylError::Audio(format!("IAudioClient::Stop: {e}")))?;
        }
        self.paused = true;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if !self.paused {
            return Ok(());
        }
        if let Some(client) = &self.client {
            unsafe { client.Start() }
                .map_err(|e| DylError::Audio(format!("IAudioClient::Start: {e}")))?;
        }
        self.paused = false;
        Ok(())
    }

    fn flush(&mut self) {
        if let Some(client) = &self.client {
            let _ = unsafe { client.Reset() };
        }
        self.framer.reset();
        self.clock.reset();
    }

    fn has_pending_audio(&self) -> bool {
        let Some(client) = &self.client else {
            return false;
        };
        unsafe { client.GetCurrentPadding() }
            .map(|padding| padding > 0)
            .unwrap_or(true)
    }

    fn set_speed_arc(&mut self, _speed: Arc<AtomicU32>) {
        // 比特流不能变速不变调；宿主应把变速请求映射为 PCM 模式。
        tracing::warn!("WASAPI passthrough ignores speed changes");
    }

    fn needs_reinit(&self) -> bool {
        false
    }

    fn reinit(&mut self) -> Result<()> {
        let format = AudioFormat::with_mode(
            SAMPLE_RATE,
            2,
            dyl_core::ChannelLayout::Unspecified,
            AudioOutputMode::Passthrough(self.codec),
        );
        self.flush();
        // 先释放旧 COM 引用与接口，再在同一线程重新初始化。
        self.render = None;
        self.client = None;
        self._com = None;
        self.init(&format)
    }
}

impl Drop for WasapiPassthroughOutput {
    fn drop(&mut self) {
        if let Some(client) = &self.client {
            let _ = unsafe { client.Stop() };
        }
    }
}
