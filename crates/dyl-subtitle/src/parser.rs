//! 字幕解析器 — 支持 SRT 和 ASS/SSA 格式

use crate::ass::{
    parse_ass_colour, split_override_segments, Alignment, AssDocument, AssEvent, AssStyle,
};
use crate::text::{self, TextEncoding};
use crate::types::{
    normalize_whitespace, parse_ass_time, parse_srt_time, strip_ass_tags, SubtitleEvent,
};
use std::collections::HashMap;

/// 字幕解析器 trait
pub trait SubtitleParser: Send {
    fn parse(&self, data: &[u8]) -> Vec<SubtitleEvent>;
}

/// SRT 字幕解析器
///
/// 格式：
/// ```text
/// 1
/// 00:00:01,000 --> 00:00:05,000
/// 第一行字幕
/// 第二行字幕
///
/// 2
/// ...
/// ```
pub struct SrtParser;

impl SrtParser {
    pub fn new() -> Self {
        Self
    }

    /// 从已解码文本解析。换行已由 [`crate::text::decode`] 统一成 `\n`；
    /// 这里仍按 `\n\n` 分块，额外容忍块间多余空行与缺失的序号行。
    pub fn parse_str(&self, text: &str) -> Vec<SubtitleEvent> {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

        let mut events = Vec::new();
        for block in text.split("\n\n") {
            let lines: Vec<&str> = block
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            if lines.len() < 2 {
                continue;
            }

            // 序号行可以缺失（部分工具直接以时间轴开头），所以在前两行里找 `-->`。
            let Some(time_idx) = lines.iter().take(2).position(|line| line.contains("-->")) else {
                continue;
            };
            let time_line = lines[time_idx];
            let Some((start_part, rest)) = time_line.split_once("-->") else {
                continue;
            };
            // 结束时间后面可能跟着位置/坐标等 SRT 扩展字段，取第一个 token。
            let Some(end_part) = rest.split_whitespace().next() else {
                continue;
            };

            let start = match parse_srt_time(start_part.trim()) {
                Some(t) => t,
                None => continue,
            };
            let end = match parse_srt_time(end_part) {
                Some(t) => t,
                None => continue,
            };

            // 时间轴之后的行都是字幕文本（可能多行）。
            let subtitle_text: String = strip_srt_html_tags(&lines[time_idx + 1..].join("\n"));
            if !subtitle_text.is_empty() {
                events.push(SubtitleEvent {
                    start_time: start,
                    end_time: end,
                    text: subtitle_text,
                    style: "Default".to_string(),
                });
            }
        }

        tracing::info!("SRT parser: {} events parsed", events.len());
        events
    }
}

impl Default for SrtParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitleParser for SrtParser {
    fn parse(&self, data: &[u8]) -> Vec<SubtitleEvent> {
        let decoded = text::decode(data);
        self.parse_str(&decoded.text)
    }
}

/// ASS/SSA 字幕解析器
///
/// 完整解析 [Script Info]（PlayResX/Y）、[V4+ Styles]（样式表）与
/// [Events]（Dialogue 行，含覆盖标签）；见 `AssParser::parse_document`。
pub struct AssParser;

#[derive(PartialEq)]
enum Section {
    None,
    ScriptInfo,
    Styles,
    Events,
}

fn default_style_fields() -> Vec<String> {
    "Name,Fontname,Fontsize,PrimaryColour,SecondaryColour,OutlineColour,BackColour,\
     Bold,Italic,Underline,StrikeOut,ScaleX,ScaleY,Spacing,Angle,BorderStyle,Outline,\
     Shadow,Alignment,MarginL,MarginR,MarginV,Encoding"
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .collect()
}

fn default_event_fields() -> Vec<String> {
    "Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text"
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .collect()
}

fn parse_field_list(rest: &str) -> Vec<String> {
    rest.split(',').map(|s| s.trim().to_lowercase()).collect()
}

fn parse_style_line(rest: &str, format: &[String]) -> Option<AssStyle> {
    let fields: Vec<&str> = rest.splitn(format.len().max(1), ',').collect();
    let get = |name: &str| {
        format
            .iter()
            .position(|f| f == name)
            .and_then(|i| fields.get(i).map(|s| s.trim()))
    };

    let alignment = get("alignment")
        .and_then(|v| v.parse::<u8>().ok())
        .map(Alignment)
        .filter(|a| a.is_valid())
        .unwrap_or_else(Alignment::default_bottom_center);

    let fallback = AssStyle::default();
    Some(AssStyle {
        name: get("name")?.to_string(),
        font_name: get("fontname").unwrap_or("").to_string(),
        font_size: get("fontsize").and_then(|v| v.parse().ok()).unwrap_or(0.0),
        primary_colour: get("primarycolour")
            .and_then(parse_ass_colour)
            .unwrap_or([1.0, 1.0, 1.0, 1.0]),
        outline_colour: get("outlinecolour")
            .and_then(parse_ass_colour)
            .unwrap_or(fallback.outline_colour),
        outline: get("outline")
            .and_then(|v| v.parse().ok())
            .unwrap_or(fallback.outline),
        shadow: get("shadow")
            .and_then(|v| v.parse().ok())
            .unwrap_or(fallback.shadow),
        border_style: get("borderstyle").and_then(|v| v.parse().ok()).unwrap_or(1),
        alignment,
        margin_l: get("marginl").and_then(|v| v.parse().ok()).unwrap_or(0.0),
        margin_r: get("marginr").and_then(|v| v.parse().ok()).unwrap_or(0.0),
        margin_v: get("marginv").and_then(|v| v.parse().ok()).unwrap_or(0.0),
    })
}

fn parse_dialogue(rest: &str, format: &[String]) -> Option<AssEvent> {
    let fields: Vec<&str> = rest.splitn(10.max(format.len()), ',').collect();
    let get = |name: &str, fallback: usize| -> &str {
        let i = format.iter().position(|f| f == name).unwrap_or(fallback);
        fields.get(i).copied().unwrap_or("").trim()
    };

    let start = parse_ass_time(get("start", 1))?;
    let end = parse_ass_time(get("end", 2))?;
    let style = get("style", 3).to_string();
    let raw_text = get("text", 9);
    assemble_event(start, end, style, get("layer", 0), raw_text)
        .map(|ev| ev.with_margins(get("marginl", 5), get("marginr", 6), get("marginv", 7)))
}

/// 一条对话行的公共构造：去标签纯文本 + 覆盖标签段 + layer
///
/// layer/边距都写成字符串由调用方提供，因为文件里的 `.ass` 与容器包里的对话行
/// 字段数不同（见 [`parse_embedded_dialogue`]），索引只有调用方知道。
fn assemble_event(
    start: f64,
    end: f64,
    style: String,
    layer: &str,
    raw_text: &str,
) -> Option<AssEvent> {
    let plain = normalize_whitespace(&strip_ass_tags(raw_text).replace("\\N", "\n"));
    if plain.trim().is_empty() {
        return None;
    }
    Some(AssEvent {
        base: SubtitleEvent {
            start_time: start,
            end_time: end,
            text: plain,
            style,
        },
        segments: split_override_segments(raw_text),
        layer: layer.trim().parse().unwrap_or(0),
        margin_l: 0.0,
        margin_r: 0.0,
        margin_v: 0.0,
    })
}

/// ASS 的 Margin 字段允许留空（空 = 用样式表的值）
fn parse_margin(field: &str) -> f32 {
    field.trim().parse().unwrap_or(0.0)
}

impl AssEvent {
    /// 补上事件级边距（0 = 未设置，渲染时回退到样式/config）
    fn with_margins(mut self, margin_l: &str, margin_r: &str, margin_v: &str) -> Self {
        self.margin_l = parse_margin(margin_l);
        self.margin_r = parse_margin(margin_r);
        self.margin_v = parse_margin(margin_v);
        self
    }
}

/// 前导字段：Layer 是整数，Start/End 是 `H:MM:SS.cc`
fn is_lead_field(field: &str) -> bool {
    let t = field.trim();
    !t.is_empty() && (t.parse::<i32>().is_ok() || parse_ass_time(t).is_some())
}

/// 解析容器内封的 ASS/SSA 对话行（`Dialogue:` 前缀可有可无）
///
/// 时间轴在包本身（pts + duration），所以 payload 里没有 Start/End；而不同 muxer
/// 还会额外塞一个事件序号 —— 实测同一轨的 payload 形如 `0,0,Default,,0,0,0,,正文`，
/// 第一个 `0` 是随包递增的序号，第二个才是 Layer。前导字段数因此**不可靠**，
/// 但 Text 之前固定隔着 `Name, MarginL, MarginR, MarginV, Effect` 五个字段，
/// 而 Layer/Start/End 都是纯数字或时间戳，所以按形状定位：跳过前导数字字段，
/// 第一个非数字字段即 Style。Text 里允许逗号，因此只能从头对齐、尾段重新拼回。
///
/// 校验失败（Margin 不是数字或空）时返回 `None`：muxer 会把 `[Events] Format:`
/// 这类脚本头也当字幕包投递，那种包没有正文，不能当字幕显示。
pub fn parse_embedded_dialogue(raw: &str, start: f64, end: f64) -> Option<AssEvent> {
    let line = raw.trim();
    let line = match line.get(..9) {
        Some(prefix) if prefix.eq_ignore_ascii_case("Dialogue:") => &line[9..],
        _ => line,
    }
    .trim_start();

    let fields: Vec<&str> = line.split(',').collect();
    let style = fields.iter().position(|f| !is_lead_field(f))?;
    // Style 之后是 Name, MarginL, MarginR, MarginV, Effect, Text
    if style + 6 >= fields.len() {
        return None;
    }
    let margins = [&fields[style + 2], &fields[style + 3], &fields[style + 4]];
    if !margins
        .iter()
        .all(|f| f.trim().is_empty() || f.trim().parse::<f32>().is_ok())
    {
        return None;
    }
    // Layer 紧挨 Style（无时间戳的容器布局）；有 Start/End 时 Layer 在首字段
    let has_times = style >= 3
        && fields[1..3]
            .iter()
            .all(|f| parse_ass_time(f.trim()).is_some());
    let layer = if has_times {
        fields[0]
    } else {
        fields.get(style.saturating_sub(1)).copied().unwrap_or("0")
    };
    let text = fields[style + 6..].join(",");
    let ev = assemble_event(
        start,
        end,
        fields[style].trim().to_string(),
        layer,
        text.trim(),
    )?;
    Some(ev.with_margins(fields[style + 2], fields[style + 3], fields[style + 4]))
}

impl AssParser {
    pub fn new() -> Self {
        Self
    }

    /// 解析完整 ASS 文档（字节入口）：先解码再解析。
    pub fn parse_document(&self, data: &[u8]) -> AssDocument {
        let decoded = text::decode(data);
        self.parse_document_str(&decoded.text)
    }

    /// 解析完整 ASS 文档：画布分辨率、样式表、事件（含覆盖标签段）
    pub fn parse_document_str(&self, text: &str) -> AssDocument {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

        let mut doc = AssDocument::default();
        let mut section = Section::None;
        let mut style_format = default_style_fields();
        let mut event_format = default_event_fields();

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(';') {
                continue;
            }

            if trimmed.starts_with('[') {
                let lower = trimmed.to_lowercase();
                section = if lower == "[script info]" {
                    Section::ScriptInfo
                } else if lower.starts_with("[v4") && lower.contains("styles") {
                    Section::Styles
                } else if lower == "[events]" {
                    Section::Events
                } else {
                    Section::None
                };
                continue;
            }

            match section {
                Section::ScriptInfo => {
                    if let Some((key, value)) = trimmed.split_once(':') {
                        let value = value.trim();
                        match key.trim().to_lowercase().as_str() {
                            "playresx" => doc.play_res_x = value.parse().unwrap_or(0.0),
                            "playresy" => doc.play_res_y = value.parse().unwrap_or(0.0),
                            _ => {}
                        }
                    }
                }
                Section::Styles => {
                    if let Some(rest) = trimmed.strip_prefix("Format:") {
                        style_format = parse_field_list(rest);
                    } else if let Some(rest) = trimmed.strip_prefix("Style:") {
                        if let Some(style) = parse_style_line(rest, &style_format) {
                            doc.styles.insert(style.name.clone(), style);
                        }
                    }
                }
                Section::Events => {
                    if let Some(rest) = trimmed.strip_prefix("Format:") {
                        event_format = parse_field_list(rest);
                    } else if let Some(rest) = trimmed.strip_prefix("Dialogue:") {
                        if let Some(event) = parse_dialogue(rest, &event_format) {
                            doc.events.push(event);
                        }
                    }
                }
                Section::None => {}
            }
        }

        tracing::info!(
            "ASS parser: {} events, {} styles, play_res={:.0}x{:.0}",
            doc.events.len(),
            doc.styles.len(),
            doc.play_res_x,
            doc.play_res_y
        );
        doc
    }
}

impl Default for AssParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitleParser for AssParser {
    /// 向后兼容入口：只返回去标签的纯文本事件
    fn parse(&self, data: &[u8]) -> Vec<SubtitleEvent> {
        self.parse_document(data)
            .events
            .into_iter()
            .map(|e| e.base)
            .collect()
    }
}

/// 剥离 SRT 文本中的 HTML 样式标签
///
/// SRT 的 HTML 子集非常有限：`<i>`/`<b>`/`<u>`/`<s>`/`<font>` 为样式标签（删除标签保留内容），
/// `<br>` 为换行（替换为 `\n`），其余 `<...>` 安全删除。不引入 HTML 解析库。
fn strip_srt_html_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' && i + 1 < bytes.len() {
            if let Some(rel) = bytes[i + 1..].iter().position(|&b| b == b'>') {
                let tag_end = i + 1 + rel;
                let tag = &text[i + 1..tag_end];
                let lower = tag.to_lowercase();
                if lower == "br" || lower == "br/" || lower == "br /" {
                    out.push('\n');
                }
                i = tag_end + 1;
                continue;
            }
        }
        let next_lt = bytes[i..]
            .iter()
            .position(|&b| b == b'<')
            .map(|p| i + p)
            .unwrap_or(bytes.len());
        out.push_str(&text[i..next_lt]);
        i = next_lt;
    }
    out
}

/// WebVTT 字幕解析器（基础子集）。
///
/// 只处理最常见的 `WEBVTT` + cue 块：可选 cue id、`HH:MM:SS.mmm` 或 `MM:SS.mmm`
/// 时间轴、时间轴后的 cue settings 忽略、文本里的 HTML 标签剥离与基础实体反转义。
/// `NOTE` / `STYLE` / `REGION` 块没有时间轴，自然被跳过。
pub struct VttParser;

impl VttParser {
    pub fn new() -> Self {
        Self
    }

    pub fn parse_str(&self, text: &str) -> Vec<SubtitleEvent> {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        let mut events = Vec::new();

        for block in text.split("\n\n") {
            let lines: Vec<&str> = block
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            if lines.is_empty() {
                continue;
            }
            let Some(time_idx) = lines.iter().position(|line| line.contains("-->")) else {
                continue;
            };
            let time_line = lines[time_idx];
            let Some((start_part, rest)) = time_line.split_once("-->") else {
                continue;
            };
            let Some(end_part) = rest.split_whitespace().next() else {
                continue;
            };
            let (Some(start), Some(end)) =
                (parse_vtt_time(start_part.trim()), parse_vtt_time(end_part))
            else {
                continue;
            };

            let body = strip_srt_html_tags(&lines[time_idx + 1..].join("\n"));
            let body = unescape_basic_entities(&body);
            if !body.is_empty() {
                events.push(SubtitleEvent {
                    start_time: start,
                    end_time: end,
                    text: body,
                    style: "Default".to_string(),
                });
            }
        }

        tracing::info!("WebVTT parser: {} events parsed", events.len());
        events
    }
}

impl Default for VttParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitleParser for VttParser {
    fn parse(&self, data: &[u8]) -> Vec<SubtitleEvent> {
        let decoded = text::decode(data);
        self.parse_str(&decoded.text)
    }
}

/// WebVTT 时间轴：`HH:MM:SS.mmm` 或 `MM:SS.mmm`（小时可省略）。
fn parse_vtt_time(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [h, m, sec] => (h.parse::<f64>().ok()?, m.parse::<f64>().ok()?, *sec),
        [m, sec] => (0.0, m.parse::<f64>().ok()?, *sec),
        _ => return None,
    };
    let seconds: f64 = match seconds.split_once('.') {
        Some((whole, frac)) => {
            let whole: f64 = whole.parse().ok()?;
            // 位数取原始字符串长度：`.050` 是 50ms，不是 500ms。
            let scale = 10f64.powi(frac.len() as i32);
            let frac: f64 = frac.parse().ok()?;
            whole + frac / scale
        }
        None => seconds.parse().ok()?,
    };
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

/// WebVTT/SRT 文本里的基础 XML 实体。
///
/// 不做完整 HTML 解析：字幕里出现的实体就这几个，数值实体按十进制/十六进制还原。
fn unescape_basic_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let Some(end) = after.find(';').filter(|end| *end <= 8) else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{00A0}'),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 外挂字幕的文件格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    Srt,
    Ass,
    Ssa,
    Vtt,
}

impl SubtitleFormat {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Ass => "ass",
            Self::Ssa => "ssa",
            Self::Vtt => "vtt",
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "srt" => Some(Self::Srt),
            "ass" => Some(Self::Ass),
            "ssa" => Some(Self::Ssa),
            "vtt" | "webvtt" => Some(Self::Vtt),
            _ => None,
        }
    }
}

/// 按内容判断格式，扩展名只作回退。
///
/// 顺序很重要：`WEBVTT` 头与 ASS 段名是强特征；`-->` 放最后，因为 SRT/VTT 都有。
/// 这样 `.txt` 里的 ASS、无扩展名的 VTT 都能正确走对应解析器。
pub fn detect_format(text: &str, ext: Option<&str>) -> SubtitleFormat {
    let trimmed = text.trim_start_matches('\u{FEFF}').trim_start();
    if trimmed.starts_with("WEBVTT") {
        return SubtitleFormat::Vtt;
    }

    let lower = text.to_ascii_lowercase();
    let looks_ass = lower.contains("[script info]")
        || (lower.contains("[events]") && lower.contains("dialogue:"));
    if looks_ass {
        return match ext.map(str::to_ascii_lowercase).as_deref() {
            Some("ssa") => SubtitleFormat::Ssa,
            _ => SubtitleFormat::Ass,
        };
    }

    if text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(5)
        .any(|line| line.contains("-->"))
    {
        return SubtitleFormat::Srt;
    }

    ext.and_then(SubtitleFormat::from_extension)
        .unwrap_or(SubtitleFormat::Srt)
}

/// 一次解析的完整结果：纯文本事件与 ASS 样式/画布一起返回，加载方不必二次解析。
#[derive(Debug)]
pub struct ParsedSubtitleData {
    pub events: Vec<SubtitleEvent>,
    pub ass_events: Vec<AssEvent>,
    pub styles: HashMap<String, AssStyle>,
    pub play_res: (f32, f32),
    pub format: SubtitleFormat,
    pub encoding: TextEncoding,
}

/// `load_subtitle` 的统一入口：解码 → 嗅探格式 → 解析 → 空结果检查。
///
/// 0 条事件不是“成功加载了一个空字幕”，而是输入不可用：文件可能是空的、
/// 扩展名与内容不符、或用了尚未支持的格式。返回 `InvalidArgument` 让上层
/// 如实报错，而不是把 `subtitle.loaded` 置真后让用户面对一块空白。
pub fn parse_subtitle(data: &[u8], ext: Option<&str>) -> dyl_core::Result<ParsedSubtitleData> {
    let decoded = text::decode(data);
    let format = detect_format(&decoded.text, ext);

    let mut parsed = ParsedSubtitleData {
        events: Vec::new(),
        ass_events: Vec::new(),
        styles: HashMap::new(),
        play_res: (0.0, 0.0),
        format,
        encoding: decoded.encoding,
    };

    match format {
        SubtitleFormat::Srt => {
            let events = SrtParser::new().parse_str(&decoded.text);
            parsed.ass_events = events.iter().cloned().map(AssEvent::plain).collect();
            parsed.events = events;
        }
        SubtitleFormat::Vtt => {
            let events = VttParser::new().parse_str(&decoded.text);
            parsed.ass_events = events.iter().cloned().map(AssEvent::plain).collect();
            parsed.events = events;
        }
        SubtitleFormat::Ass | SubtitleFormat::Ssa => {
            let doc = AssParser::new().parse_document_str(&decoded.text);
            parsed.events = doc.events.iter().map(|e| e.base.clone()).collect();
            parsed.ass_events = doc.events;
            parsed.styles = doc.styles;
            parsed.play_res = (doc.play_res_x, doc.play_res_y);
        }
    }

    tracing::info!(
        "subtitle: format={} encoding={}{} events={} bytes={}",
        format.label(),
        decoded.encoding.label(),
        if decoded.had_errors { " lossy" } else { "" },
        parsed.events.len(),
        data.len()
    );

    if parsed.events.is_empty() && parsed.ass_events.is_empty() {
        return Err(dyl_core::DylError::InvalidArgument(format!(
            "subtitle parsed 0 events (format={}, encoding={}{}, bytes={}); \
             the file may be empty, mislabeled, or an unsupported subtitle format",
            format.label(),
            decoded.encoding.label(),
            if decoded.had_errors { ", lossy" } else { "" },
            data.len()
        )));
    }

    Ok(parsed)
}

/// `load_subtitle` 认的文件格式（规范 5.2 的 `features.subtitle_formats`）。
///
/// 值写在这里是因为下面这个函数就是实现：新增格式要同时改分支和这张表，
/// `capabilities` 测试会拿每种格式的样例真正走一遍解析器，缺样例或走不通就红。
///
/// 注意这与 `media.tracks[].codec` 是两套词汇：后者是容器内轨的**编码名**
/// （`subrip` / `mov_text` / `ass` / `ssa`），由 `dyl-ffmpeg` 声明。
pub const SUPPORTED_FILE_FORMATS: &[&str] = &["srt", "ass", "ssa", "vtt"];

/// 根据文件扩展名选择解析器（内容嗅探走 [`parse_subtitle`]）。
pub fn parser_for_extension(ext: &str) -> Box<dyn SubtitleParser> {
    match ext.to_ascii_lowercase().as_str() {
        "ass" | "ssa" => Box::new(AssParser::new()),
        "vtt" | "webvtt" => Box::new(VttParser::new()),
        _ => Box::new(SrtParser::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_srt_parser() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\nHello World\n\n2\n00:00:06,000 --> 00:00:10,000\nSecond subtitle\n";
        let parser = SrtParser::new();
        let events = parser.parse(srt.as_bytes());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].start_time, 1.0);
        assert_eq!(events[0].end_time, 5.0);
        assert_eq!(events[0].text, "Hello World");
        assert_eq!(events[1].text, "Second subtitle");
    }

    #[test]
    fn test_srt_parser_multiline() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\nLine 1\nLine 2\n";
        let parser = SrtParser::new();
        let events = parser.parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert!(events[0].text.contains("Line 1"));
        assert!(events[0].text.contains("Line 2"));
    }

    #[test]
    fn test_ass_parser() {
        let ass = r#"[Script Info]
Title: Test

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour
Style: Default,Arial,20,&H00FFFFFF

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,Hello World
Dialogue: 0,0:00:06.00,0:00:10.00,Default,,0,0,0,,{\b1}Bold text
"#;
        let parser = AssParser::new();
        let events = parser.parse(ass.as_bytes());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].text, "Hello World");
        assert_eq!(events[1].text, "Bold text"); // tags stripped
        assert_eq!(events[0].style, "Default");
    }

    #[test]
    fn test_ass_parser_line_break() {
        let ass = r#"[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,Line 1\NLine 2
"#;
        let parser = AssParser::new();
        let events = parser.parse(ass.as_bytes());
        assert_eq!(events.len(), 1);
        assert!(events[0].text.contains('\n'));
    }

    #[test]
    fn test_style_outline_shadow_colour_fields() {
        let ass = r#"[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,40,&H00FFFFFF,&H000000FF,&H00FF0000,&H80000000,0,0,0,0,100,100,0,0,1,4,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,x
"#;
        let doc = AssParser::new().parse_document(ass.as_bytes());
        let st = doc.styles.get("Default").expect("style present");
        assert!((st.outline - 4.0).abs() < f32::EPSILON);
        assert!((st.shadow - 2.0).abs() < f32::EPSILON);
        assert_eq!(st.border_style, 1);
        // &H00FF0000 = BBGGRR → B=FF → blue
        assert_eq!(st.outline_colour, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn test_style_missing_outline_fields_fall_back_to_readable_default() {
        // 只给前 4 列的简陋样式表：描边宽度必须回退为可读性默认（>0），
        // 而不是 0（白字白边在浅色画面上不可见）
        let ass = r#"[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour
Style: Sparse,Arial,40,&H00FFFFFF

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:05.00,Sparse,,0,0,0,,x
"#;
        let doc = AssParser::new().parse_document(ass.as_bytes());
        let st = doc.styles.get("Sparse").unwrap();
        assert!(st.outline > 0.0, "default outline should be non-zero");
        assert_eq!(st.outline_colour, [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn test_parser_for_extension() {
        let _srt = parser_for_extension("srt");
        let _ass = parser_for_extension("ass");
        let _ssa = parser_for_extension("ssa");
    }

    #[test]
    fn test_srt_parser_chinese() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\n你好世界\n";
        let parser = SrtParser::new();
        let events = parser.parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "你好世界");
    }

    /// 内封轨 payload：去掉 muxer 序号与字段，留下正文与真实样式名
    #[test]
    fn embedded_dialogue_keeps_style_and_clean_text() {
        let raw = "0,0,Default,,0,0,0,,\t\t祝大家新年快乐\t\\N{\\rDefault-JP}\t\tHappy New Year";
        let ev = parse_embedded_dialogue(raw, 4.1, 7.86).expect("parses");
        assert_eq!(ev.base.style, "Default");
        assert_eq!(ev.base.text, "祝大家新年快乐\nHappy New Year");
        assert_eq!(ev.base.start_time, 4.1);
        assert_eq!(ev.base.end_time, 7.86);
        assert_eq!(ev.layer, 0);
        // 覆盖标签段保留给渲染端求值（样式复位标签暂不逐段生效，但不能再出现在文本里）
        assert!(!ev.segments.is_empty(), "覆盖标签段应保留");
    }

    /// 带 `Dialogue:` 前缀与内联时间戳的布局（如 .ass 裸流经 FFmpeg 封包）
    #[test]
    fn embedded_dialogue_handles_canonical_prefix_and_times() {
        let raw = "Dialogue: 2,0:00:01.00,0:00:05.00,Graphics,,0,0,0,,第一行";
        // 时间轴以包为准（容器给的 pts/duration），Layer 仍取首字段
        let ev = parse_embedded_dialogue(raw, 9.0, 11.5).expect("parses");
        assert_eq!(ev.layer, 2);
        assert_eq!(ev.base.style, "Graphics");
        assert_eq!(ev.base.text, "第一行");
        assert_eq!((ev.base.start_time, ev.base.end_time), (9.0, 11.5));
    }

    /// 事件级边距要带给渲染端（0 = 交给样式表）
    #[test]
    fn embedded_dialogue_reads_event_margins() {
        let raw = "0,0,Default,,10,20,30,,正文";
        let ev = parse_embedded_dialogue(raw, 0.0, 1.0).expect("parses");
        assert_eq!((ev.margin_l, ev.margin_r, ev.margin_v), (10.0, 20.0, 30.0));
    }

    /// 正文里的逗号属于文本，不能被当字段分隔
    #[test]
    fn embedded_dialogue_keeps_commas_in_text() {
        let raw = "3,0,Default,,0,0,0,,你好，世界,再见";
        let ev = parse_embedded_dialogue(raw, 0.0, 1.0).expect("parses");
        assert_eq!(ev.base.text, "你好，世界,再见");
    }

    /// muxer 会把脚本头也当字幕包投递：字段对不上就不许当字幕
    #[test]
    fn embedded_dialogue_rejects_script_header_lines() {
        for raw in [
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
            "[Events]",
            "Title: 只有一行",
            "0,0",
        ] {
            assert!(
                parse_embedded_dialogue(raw, 0.0, 1.0).is_none(),
                "脚本头/残行不得被解析成字幕：{raw:?}"
            );
        }
    }

    /// 纯覆盖标签（无正文）的事件不应进入事件表
    #[test]
    fn embedded_dialogue_drops_empty_text() {
        assert!(parse_embedded_dialogue("0,0,Default,,0,0,0,,{\\pos(1,2)}", 0.0, 1.0).is_none());
    }

    #[test]
    fn test_srt_bom_stripped() {
        let bom = "\u{FEFF}";
        let srt = format!("{bom}1\n00:00:01,000 --> 00:00:05,000\nHello\n");
        let events = SrtParser::new().parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "Hello");
    }

    #[test]
    fn test_ass_bom_stripped() {
        let bom = "\u{FEFF}";
        let ass = format!("{bom}[Script Info]\nPlayResX: 1920\n");
        let doc = AssParser::new().parse_document(ass.as_bytes());
        assert_eq!(doc.play_res_x, 1920.0);
    }

    #[test]
    fn test_srt_html_tags_stripped() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\n<i>Italic</i> <b>Bold</b>\n";
        let events = SrtParser::new().parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "Italic Bold");
    }

    #[test]
    fn test_srt_html_font_tag_stripped() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\n<font color=\"#ff0000\">Red</font>\n";
        let events = SrtParser::new().parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "Red");
    }

    #[test]
    fn test_srt_html_br_tag_replaced() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\nLine 1<br>Line 2<br/>Line 3\n";
        let events = SrtParser::new().parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "Line 1\nLine 2\nLine 3");
    }

    #[test]
    fn test_srt_html_nested_tags_stripped() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\n<b><i>Bold Italic</i></b>\n";
        let events = SrtParser::new().parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "Bold Italic");
    }

    #[test]
    fn test_srt_no_html_tags_unchanged() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\nPlain text\n";
        let events = SrtParser::new().parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "Plain text");
    }

    #[test]
    fn crlf_srt_keeps_every_cue() {
        // 修复前 `split("\n\n")` 在 CRLF 文件上不成立，整个文件被当成一个块，
        // 只有第一条 cue 能出来（R-04）。
        let srt = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n\
                   2\r\n00:00:03,000 --> 00:00:04,000\r\nsecond\r\n";
        let events = SrtParser::new().parse(srt.as_bytes());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].text, "first");
        assert_eq!(events[1].text, "second");
    }

    #[test]
    fn gbk_srt_decodes_end_to_end() {
        let mut data = Vec::new();
        data.extend_from_slice(b"1\r\n00:00:01,000 --> 00:00:02,000\r\n");
        data.extend_from_slice(&[0xC4, 0xE3, 0xBA, 0xC3]); // 你好
        data.extend_from_slice(b"\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\n");
        data.extend_from_slice(&[0xCA, 0xC0, 0xBD, 0xE7]); // 世界

        let parsed = parse_subtitle(&data, Some("srt")).expect("GBK SRT 应能解析");
        assert_eq!(parsed.encoding, TextEncoding::Gb18030);
        assert_eq!(parsed.events.len(), 2);
        assert_eq!(parsed.events[0].text, "你好");
        assert_eq!(parsed.events[1].text, "世界");
    }

    #[test]
    fn srt_without_index_line_is_accepted() {
        let srt = "00:00:01,000 --> 00:00:02,000\nno index\n";
        let events = SrtParser::new().parse(srt.as_bytes());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].text, "no index");
    }

    #[test]
    fn content_sniffing_prefers_ass_over_extension() {
        let ass = "[Script Info]\nPlayResX: 640\nPlayResY: 360\n\n\
                   [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,sniffed\n";
        let parsed = parse_subtitle(ass.as_bytes(), Some("txt")).expect("应按内容识别 ASS");
        assert_eq!(parsed.format, SubtitleFormat::Ass);
        assert_eq!(parsed.events.len(), 1);
        assert_eq!(parsed.events[0].text, "sniffed");
    }

    #[test]
    fn webvtt_parses_cues_settings_and_entities() {
        let vtt = "WEBVTT\n\nNOTE a comment\n\ncue-1\n\
                   00:00:01.000 --> 00:00:02.000 line:0\n\
                   Hello &amp; <i>world</i>\n\n\
                   00:01.500 --> 00:02.500\nSecond\n";
        let parsed = parse_subtitle(vtt.as_bytes(), Some("vtt")).expect("VTT 应能解析");
        assert_eq!(parsed.format, SubtitleFormat::Vtt);
        assert_eq!(parsed.events.len(), 2);
        assert_eq!(parsed.events[0].text, "Hello & world");
        assert_eq!(parsed.events[0].start_time, 1.0);
        assert_eq!(parsed.events[0].end_time, 2.0);
        assert_eq!(parsed.events[1].text, "Second");
        assert_eq!(parsed.events[1].start_time, 1.5);
    }

    #[test]
    fn vtt_time_keeps_leading_zero_millis() {
        assert_eq!(parse_vtt_time("00:00:01.050"), Some(1.05));
        assert_eq!(parse_vtt_time("00:01.500"), Some(1.5));
        assert_eq!(parse_vtt_time("01:02:03.004"), Some(3723.004));
    }

    #[test]
    fn empty_or_unparseable_input_is_an_error() {
        for data in [b"".as_slice(), b"not a subtitle at all".as_slice()] {
            match parse_subtitle(data, Some("srt")) {
                Err(dyl_core::DylError::InvalidArgument(message)) => {
                    assert!(
                        message.contains("0 events"),
                        "错误消息应说明 0 条：{message}"
                    );
                }
                other => panic!("期望 InvalidArgument，实际 {other:?}"),
            }
        }
    }
}
