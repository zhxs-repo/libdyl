//! dyl-subtitle — 字幕引擎
//!
//! 支持 SRT / ASS / SSA 字幕格式解析与 wgpu overlay 渲染。
//! 实现 dyl_render::Overlay trait，可集成到 OverlayStack。

pub mod ass;
pub mod capabilities;
pub mod font;
mod fonts;
pub mod parser;
pub mod renderer;
pub mod text;
pub mod types;

pub use ass::{Alignment, AssDocument, AssEvent, AssLine, AssStyle};
pub use font::load_system_font;
pub use parser::{
    detect_format, parse_embedded_dialogue, parse_subtitle, parse_subtitle_file, AssParser,
    ParsedSubtitleData, SrtParser, SubtitleFormat, SubtitleParser, VttParser,
};
pub use renderer::{PreparedSubtitleFonts, SubtitleEngine, SubtitleState};
pub use text::{DecodedText, TextEncoding};
pub use types::{BitmapCue, SubtitleConfig, SubtitleEvent, SubtitleTrack};
