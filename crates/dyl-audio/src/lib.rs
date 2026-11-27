pub mod clock;
pub mod null_output;
pub mod resample;
pub mod traits;

#[cfg(not(target_os = "android"))]
pub mod cpal_output;

#[cfg(target_os = "android")]
pub mod aaudio_output;

#[cfg(target_os = "windows")]
pub mod wasapi_passthrough;

pub use clock::{AudioClock, AudioClockObservation};
use dyl_core::PassthroughCodec;
pub use null_output::NullAudioOutput;
pub use resample::{AudioConverter, ChannelMix, Speaker};
pub use traits::AudioOutput;

#[cfg(not(target_os = "android"))]
pub use cpal_output::CpalOutput;

#[cfg(target_os = "android")]
pub use aaudio_output::AaudioOutput;

#[cfg(target_os = "windows")]
pub use wasapi_passthrough::{passthrough_supported, WasapiPassthroughOutput};

/// 非 Windows 构建没有 IEC 61937 后端；上层据此回退 PCM 并告警。
#[cfg(not(target_os = "windows"))]
pub fn passthrough_supported(_codec: PassthroughCodec) -> bool {
    false
}

/// 探测通过后创建直通输出；不应在探测失败时调用。
pub fn create_passthrough_output(codec: PassthroughCodec) -> Box<dyn AudioOutput> {
    #[cfg(target_os = "windows")]
    {
        Box::new(WasapiPassthroughOutput::new(codec))
    }
    #[cfg(not(target_os = "windows"))]
    {
        tracing::warn!("passthrough unavailable on this platform, using NullAudioOutput");
        Box::new(NullAudioOutput::new())
    }
}

/// 根据平台选择默认音频输出
///
/// - Android: 优先使用 AAudio（低延迟）
/// - 其他平台: 使用 cpal
pub fn create_default_output() -> Box<dyn AudioOutput> {
    #[cfg(target_os = "android")]
    {
        Box::new(AaudioOutput::new())
    }
    #[cfg(not(target_os = "android"))]
    {
        Box::new(CpalOutput::new())
    }
}

/// 应用音量（线性）到 f32 采样
pub fn apply_volume(samples: &mut [f32], volume: f32) {
    let vol = volume.clamp(0.0, 1.0);
    for s in samples.iter_mut() {
        *s *= vol;
    }
}
