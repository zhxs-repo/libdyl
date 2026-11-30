//! 字幕解析器 — 支持 SRT 和 ASS/SSA 格式

use crate::ass::{
    parse_ass_colour, split_override_segments_checked, Alignment, AssDocument, AssEvent, AssStyle,
    MAX_ASS_FONT_SIZE,
};
use crate::text::{self, TextEncoding};
use crate::types::{
    normalize_whitespace, parse_ass_time, parse_srt_time, strip_ass_tags, SubtitleEvent,
};
use std::collections::HashMap;

/// 外挂字幕输入上限：64 MiB，允许 R-10 的 49 MiB 基准弹幕/字幕量级。
pub const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;
/// 单个字幕文件最多保存的事件数。
pub const MAX_EVENTS: usize = 500_000;
/// 单条字幕文本的 Unicode 字符上限。
pub const MAX_TEXT_CHARS: usize = 4096;
/// ASS 样式与覆盖标签允许的最大字号。
pub const MAX_FONT_SIZE: f32 = MAX_ASS_FONT_SIZE as f32;
/// ASS PlayRes 单边上限，避免异常画布导致渲染缩放失真。
pub const MAX_PLAY_RES: f32 = 16_384.0;
/// ASS Format 行最多接受的字段数，避免逗号风暴放大为大型字段向量。
const MAX_FORMAT_FIELDS: usize = 64;

fn invalid(message: impl Into<String>) -> dyl_core::DylError {
    dyl_core::DylError::InvalidArgument(message.into())
}

fn validate_event_count(next_count: usize) -> dyl_core::Result<()> {
    if next_count > MAX_EVENTS {
        Err(invalid(format!(
            "subtitle event limit exceeded: {next_count} > {MAX_EVENTS}"
        )))
    } else {
        Ok(())
    }
}

fn validate_text(text: &str) -> dyl_core::Result<()> {
    let chars = text.chars().take(MAX_TEXT_CHARS + 1).count();
    if chars > MAX_TEXT_CHARS {
        Err(invalid(format!(
            "subtitle text exceeds {MAX_TEXT_CHARS} characters"
        )))
    } else {
        Ok(())
    }
}

fn validate_time_range(start: f64, end: f64) -> dyl_core::Result<()> {
    if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
        Err(invalid(format!(
            "invalid subtitle time range: start={start}, end={end}"
        )))
    } else {
        Ok(())
    }
}

fn validate_font_size(size: f32, allow_zero: bool) -> dyl_core::Result<()> {
    if !size.is_finite() || size < 0.0 || (!allow_zero && size == 0.0) || size > MAX_FONT_SIZE {
        Err(invalid(format!(
            "invalid subtitle font size: {size} (max {MAX_FONT_SIZE})"
        )))
    } else {
        Ok(())
    }
}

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
        parse_srt_text(text, false).unwrap_or_else(|error| {
            tracing::warn!("SRT parser: {error}");
            Vec::new()
        })
    }

    pub fn parse_str_checked(&self, text: &str) -> dyl_core::Result<Vec<SubtitleEvent>> {
        parse_srt_text(text, true)
    }
}

fn parse_srt_text(text: &str, strict: bool) -> dyl_core::Result<Vec<SubtitleEvent>> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut events = Vec::new();
    for (index, block) in text.split("\n\n").enumerate() {
        let mut time_line = None;
        let mut raw_text = String::new();
        let mut line_count = 0;
        for line in block.lines().filter(|line| !line.trim().is_empty()) {
            if time_line.is_none() {
                if line_count < 2 && line.contains("-->") {
                    time_line = Some(line);
                }
            } else {
                if !raw_text.is_empty() {
                    raw_text.push('\n');
                }
                raw_text.push_str(line);
            }
            line_count += 1;
        }
        if line_count == 0 {
            continue;
        }

        // 序号行可以缺失（部分工具直接以时间轴开头），所以在前两行里找 `-->`。
        let Some(time_line) = time_line else {
            if strict {
                return Err(invalid(format!(
                    "SRT block {} has no timing line",
                    index + 1
                )));
            }
            continue;
        };
        let Some((start_part, rest)) = time_line.split_once("-->") else {
            if strict {
                return Err(invalid(format!(
                    "SRT block {} has an invalid timing line",
                    index + 1
                )));
            }
            continue;
        };
        // 结束时间后面可能跟着位置/坐标等 SRT 扩展字段，取第一个 token。
        let Some(end_part) = rest.split_whitespace().next() else {
            if strict {
                return Err(invalid(format!("SRT block {} has no end time", index + 1)));
            }
            continue;
        };

        let Some(start) = parse_srt_time(start_part.trim()) else {
            if strict {
                return Err(invalid(format!(
                    "SRT block {} has an invalid start time: {}",
                    index + 1,
                    start_part.trim()
                )));
            }
            continue;
        };
        let Some(end) = parse_srt_time(end_part) else {
            if strict {
                return Err(invalid(format!(
                    "SRT block {} has an invalid end time: {end_part}",
                    index + 1
                )));
            }
            continue;
        };
        if let Err(error) = validate_time_range(start, end) {
            if strict {
                return Err(invalid(format!("SRT block {}: {error}", index + 1)));
            }
            continue;
        }

        // 时间轴之后的行都是字幕文本（可能多行）。
        let subtitle_text: String = strip_srt_html_tags(&raw_text);
        if subtitle_text.is_empty() {
            if strict {
                return Err(invalid(format!("SRT block {} has empty text", index + 1)));
            }
            continue;
        }
        if let Err(error) = validate_text(&subtitle_text) {
            if strict {
                return Err(invalid(format!("SRT block {}: {error}", index + 1)));
            }
            continue;
        }
        if let Err(error) = validate_event_count(events.len() + 1) {
            if strict {
                return Err(error);
            }
            break;
        }
        events.push(SubtitleEvent {
            start_time: start,
            end_time: end,
            text: subtitle_text,
            style: "Default".to_string(),
        });
    }

    tracing::info!("SRT parser: {} events parsed", events.len());
    Ok(events)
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
    rest.split(',')
        .take(MAX_FORMAT_FIELDS)
        .map(|s| s.trim().to_lowercase())
        .collect()
}

fn format_field_count_is_valid(rest: &str) -> bool {
    rest.split(',').take(MAX_FORMAT_FIELDS + 1).count() <= MAX_FORMAT_FIELDS
}

fn parse_style_number(value: Option<&str>, default: f32, field: &str) -> dyl_core::Result<f32> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(default);
    };
    value
        .parse::<f32>()
        .ok()
        .filter(|number| number.is_finite())
        .ok_or_else(|| invalid(format!("invalid ASS {field}: {value}")))
}

fn parse_style_line(rest: &str, format: &[String]) -> dyl_core::Result<AssStyle> {
    let fields: Vec<&str> = rest.splitn(format.len().max(1), ',').collect();
    let get = |name: &str| {
        format
            .iter()
            .position(|f| f == name)
            .and_then(|i| fields.get(i).map(|s| s.trim()))
    };

    let name = get("name")
        .filter(|name| !name.is_empty())
        .ok_or_else(|| invalid("ASS style is missing a non-empty Name field"))?;
    let font_size = match get("fontsize") {
        Some(value) => {
            let parsed = value
                .parse::<f64>()
                .map_err(|_| invalid(format!("invalid ASS font size: {value}")))?;
            if !parsed.is_finite() || parsed < 0.0 || parsed > MAX_ASS_FONT_SIZE {
                return Err(invalid(format!(
                    "invalid ASS font size: {value} (max {MAX_ASS_FONT_SIZE})"
                )));
            }
            parsed as f32
        }
        None => 0.0,
    };
    validate_font_size(font_size, true)?;

    let alignment = get("alignment")
        .and_then(|v| v.parse::<u8>().ok())
        .map(Alignment)
        .filter(|a| a.is_valid())
        .unwrap_or_else(Alignment::default_bottom_center);

    let fallback = AssStyle::default();
    Ok(AssStyle {
        name: name.to_string(),
        font_name: get("fontname").unwrap_or("").to_string(),
        font_size,
        primary_colour: get("primarycolour")
            .and_then(parse_ass_colour)
            .unwrap_or([1.0, 1.0, 1.0, 1.0]),
        outline_colour: get("outlinecolour")
            .and_then(parse_ass_colour)
            .unwrap_or(fallback.outline_colour),
        outline: parse_style_number(get("outline"), fallback.outline, "outline")?,
        shadow: parse_style_number(get("shadow"), fallback.shadow, "shadow")?,
        border_style: get("borderstyle").and_then(|v| v.parse().ok()).unwrap_or(1),
        alignment,
        margin_l: parse_style_number(get("marginl"), 0.0, "marginL")?,
        margin_r: parse_style_number(get("marginr"), 0.0, "marginR")?,
        margin_v: parse_style_number(get("marginv"), 0.0, "marginV")?,
    })
}

fn parse_dialogue(rest: &str, format: &[String]) -> dyl_core::Result<AssEvent> {
    let fields: Vec<&str> = rest.splitn(10.max(format.len()), ',').collect();
    let get = |name: &str, fallback: usize| -> &str {
        let i = format.iter().position(|f| f == name).unwrap_or(fallback);
        fields.get(i).copied().unwrap_or("").trim()
    };

    let start = parse_ass_time(get("start", 1))
        .ok_or_else(|| invalid(format!("invalid ASS start time: {}", get("start", 1))))?;
    let end = parse_ass_time(get("end", 2))
        .ok_or_else(|| invalid(format!("invalid ASS end time: {}", get("end", 2))))?;
    let style = get("style", 3).to_string();
    let raw_text = get("text", 9);
    let event = assemble_event(start, end, style, get("layer", 0), raw_text)?;
    for margin in [get("marginl", 5), get("marginr", 6), get("marginv", 7)] {
        parse_style_number(Some(margin), 0.0, "event margin")?;
    }
    Ok(event.with_margins(get("marginl", 5), get("marginr", 6), get("marginv", 7)))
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
) -> dyl_core::Result<AssEvent> {
    validate_time_range(start, end)?;
    validate_text(raw_text)?;
    let plain = normalize_whitespace(&strip_ass_tags(raw_text).replace("\\N", "\n"));
    if plain.trim().is_empty() {
        return Err(invalid("ASS dialogue has empty text"));
    }
    validate_text(&plain)?;
    let segments = split_override_segments_checked(raw_text)
        .map_err(|message| invalid(format!("ASS dialogue: {message}")))?;
    for (tags, _) in &segments {
        if let Some(size) = tags.font_size {
            validate_font_size(size, false)?;
        }
        for animation in &tags.animations {
            if let Some(size) = animation.font_size {
                validate_font_size(size, false)?;
            }
        }
    }
    Ok(AssEvent {
        base: SubtitleEvent {
            start_time: start,
            end_time: end,
            text: plain,
            style,
        },
        segments,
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

    let fields: Vec<&str> = line.splitn(MAX_FORMAT_FIELDS, ',').collect();
    let style = fields.iter().position(|f| !is_lead_field(f))?;
    // Style 之后是 Name, MarginL, MarginR, MarginV, Effect, Text
    if style + 6 >= fields.len() {
        return None;
    }
    let margins = [&fields[style + 2], &fields[style + 3], &fields[style + 4]];
    if !margins.iter().all(|f| {
        f.trim().is_empty()
            || f.trim()
                .parse::<f32>()
                .is_ok_and(|number| number.is_finite())
    }) {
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
    )
    .ok()?;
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

    pub fn parse_document_checked(&self, data: &[u8]) -> dyl_core::Result<AssDocument> {
        if data.len() > MAX_FILE_BYTES {
            return Err(invalid(format!(
                "subtitle file exceeds {MAX_FILE_BYTES} bytes (got {})",
                data.len()
            )));
        }
        let decoded = text::decode(data);
        self.parse_document_str_checked(&decoded.text)
    }

    /// 解析完整 ASS 文档：画布分辨率、样式表、事件（含覆盖标签段）
    pub fn parse_document_str(&self, text: &str) -> AssDocument {
        self.parse_document_impl(text, false)
            .expect("lenient ASS parser must return a document")
    }

    pub fn parse_document_str_checked(&self, text: &str) -> dyl_core::Result<AssDocument> {
        self.parse_document_impl(text, true)
    }

    fn parse_document_impl(&self, text: &str, strict: bool) -> dyl_core::Result<AssDocument> {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

        let mut doc = AssDocument::default();
        let mut section = Section::None;
        let mut style_format = default_style_fields();
        let mut event_format = default_event_fields();

        'lines: for (line_index, line) in text.lines().enumerate() {
            let line_number = line_index + 1;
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
                        let target = match key.trim().to_lowercase().as_str() {
                            "playresx" => &mut doc.play_res_x,
                            "playresy" => &mut doc.play_res_y,
                            _ => continue,
                        };
                        match value.parse::<f32>() {
                            Ok(parsed)
                                if parsed.is_finite() && (0.0..=MAX_PLAY_RES).contains(&parsed) =>
                            {
                                *target = parsed;
                            }
                            _ if strict => {
                                return Err(invalid(format!(
                                    "ASS line {line_number} has invalid PlayRes: {value}"
                                )));
                            }
                            _ => *target = 0.0,
                        }
                    }
                }
                Section::Styles => {
                    if let Some(rest) = trimmed.strip_prefix("Format:") {
                        if strict && !format_field_count_is_valid(rest) {
                            return Err(invalid(format!(
                                "ASS line {line_number} Format exceeds {MAX_FORMAT_FIELDS} fields"
                            )));
                        }
                        style_format = parse_field_list(rest);
                    } else if let Some(rest) = trimmed.strip_prefix("Style:") {
                        match parse_style_line(rest, &style_format) {
                            Ok(style) => {
                                doc.styles.insert(style.name.clone(), style);
                            }
                            Err(error) if strict => {
                                return Err(invalid(format!("ASS line {line_number}: {error}")));
                            }
                            Err(error) => tracing::warn!("ASS line {line_number}: {error}"),
                        }
                    }
                }
                Section::Events => {
                    if let Some(rest) = trimmed.strip_prefix("Format:") {
                        if strict && !format_field_count_is_valid(rest) {
                            return Err(invalid(format!(
                                "ASS line {line_number} Format exceeds {MAX_FORMAT_FIELDS} fields"
                            )));
                        }
                        event_format = parse_field_list(rest);
                    } else if let Some(rest) = trimmed.strip_prefix("Dialogue:") {
                        match parse_dialogue(rest, &event_format) {
                            Ok(event) => {
                                if let Err(error) = validate_event_count(doc.events.len() + 1) {
                                    if strict {
                                        return Err(error);
                                    }
                                    break 'lines;
                                }
                                doc.events.push(event);
                            }
                            Err(error) if strict => {
                                return Err(invalid(format!("ASS line {line_number}: {error}")));
                            }
                            Err(error) => tracing::warn!("ASS line {line_number}: {error}"),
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
        Ok(doc)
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
                if tag.eq_ignore_ascii_case("br")
                    || tag.eq_ignore_ascii_case("br/")
                    || tag.eq_ignore_ascii_case("br /")
                {
                    out.push('\n');
                }
                i = tag_end + 1;
                continue;
            }
            out.push_str(&text[i..]);
            break;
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
        parse_vtt_text(text, false).unwrap_or_else(|error| {
            tracing::warn!("WebVTT parser: {error}");
            Vec::new()
        })
    }

    pub fn parse_str_checked(&self, text: &str) -> dyl_core::Result<Vec<SubtitleEvent>> {
        parse_vtt_text(text, true)
    }
}

fn parse_vtt_text(text: &str, strict: bool) -> dyl_core::Result<Vec<SubtitleEvent>> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut events = Vec::new();

    for (index, block) in text.split("\n\n").enumerate() {
        let mut first = None;
        let mut time_line = None;
        let mut raw_text = String::new();
        for line in block.lines().filter(|line| !line.trim().is_empty()) {
            if first.is_none() {
                first = Some(line.trim());
            }
            if time_line.is_none() {
                if line.contains("-->") {
                    time_line = Some(line);
                }
            } else {
                if !raw_text.is_empty() {
                    raw_text.push('\n');
                }
                raw_text.push_str(line);
            }
        }
        let Some(first) = first else {
            continue;
        };
        if first.starts_with("WEBVTT")
            || first.starts_with("NOTE")
            || first.starts_with("STYLE")
            || first.starts_with("REGION")
        {
            continue;
        }
        let Some(time_line) = time_line else {
            if strict {
                return Err(invalid(format!(
                    "WebVTT block {} has no timing line",
                    index + 1
                )));
            }
            continue;
        };
        let Some((start_part, rest)) = time_line.split_once("-->") else {
            if strict {
                return Err(invalid(format!(
                    "WebVTT block {} has an invalid timing line",
                    index + 1
                )));
            }
            continue;
        };
        let Some(end_part) = rest.split_whitespace().next() else {
            if strict {
                return Err(invalid(format!(
                    "WebVTT block {} has no end time",
                    index + 1
                )));
            }
            continue;
        };
        let (Some(start), Some(end)) =
            (parse_vtt_time(start_part.trim()), parse_vtt_time(end_part))
        else {
            if strict {
                return Err(invalid(format!(
                    "WebVTT block {} has an invalid time: {time_line}",
                    index + 1
                )));
            }
            continue;
        };
        if let Err(error) = validate_time_range(start, end) {
            if strict {
                return Err(invalid(format!("WebVTT block {}: {error}", index + 1)));
            }
            continue;
        }

        let body = strip_srt_html_tags(&raw_text);
        let body = unescape_basic_entities(&body);
        if body.is_empty() {
            if strict {
                return Err(invalid(format!(
                    "WebVTT block {} has empty text",
                    index + 1
                )));
            }
            continue;
        }
        if let Err(error) = validate_text(&body) {
            if strict {
                return Err(invalid(format!("WebVTT block {}: {error}", index + 1)));
            }
            continue;
        }
        if let Err(error) = validate_event_count(events.len() + 1) {
            if strict {
                return Err(error);
            }
            break;
        }
        events.push(SubtitleEvent {
            start_time: start,
            end_time: end,
            text: body,
            style: "Default".to_string(),
        });
    }

    tracing::info!("WebVTT parser: {} events parsed", events.len());
    Ok(events)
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
    let parts: Vec<&str> = s.splitn(4, ':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [h, m, sec] => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?, *sec),
        [m, sec] => (0, m.parse::<u32>().ok()?, *sec),
        _ => return None,
    };
    if parts[..parts.len() - 1]
        .iter()
        .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if minutes >= 60 {
        return None;
    }
    let (whole, fraction) = match seconds.split_once('.') {
        Some((whole, frac)) => (whole, Some(frac)),
        None => (seconds, None),
    };
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: u32 = whole.parse().ok()?;
    if whole >= 60 {
        return None;
    }
    let fraction = match fraction {
        Some(frac) => {
            if frac.is_empty() || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let value: u32 = frac.parse().ok()?;
            value as f64 / 10f64.powi(frac.len() as i32)
        }
        None => 0.0,
    };
    let total = hours as f64 * 3600.0 + minutes as f64 * 60.0 + whole as f64 + fraction;
    total.is_finite().then_some(total)
}

/// WebVTT/SRT 文本里的基础 XML 实体。
///
/// 不做完整 HTML 解析：字幕里出现的实体就这几个，数值实体按十进制/十六进制还原。
fn unescape_basic_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut next_semicolon = text.find(';');
    while let Some(relative) = text[cursor..].find('&') {
        let amp = cursor + relative;
        out.push_str(&text[cursor..amp]);
        let after = amp + 1;
        if next_semicolon.is_some_and(|semi| semi < after) {
            next_semicolon = text[after..].find(';').map(|index| after + index);
        }
        let decoded = next_semicolon
            .filter(|semi| semi - after <= 8)
            .and_then(|semi| {
                let entity = &text[after..semi];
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
                decoded.map(|ch| (ch, semi))
            });
        match decoded {
            Some((ch, semi)) => {
                out.push(ch);
                cursor = semi + 1;
                next_semicolon = text[cursor..].find(';').map(|index| cursor + index);
            }
            None => {
                out.push('&');
                cursor = after;
            }
        }
    }
    out.push_str(&text[cursor..]);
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
    if data.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "subtitle file exceeds {MAX_FILE_BYTES} bytes (got {})",
            data.len()
        )));
    }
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
            let events = SrtParser::new().parse_str_checked(&decoded.text)?;
            parsed.ass_events = events.iter().cloned().map(AssEvent::plain).collect();
            parsed.events = events;
        }
        SubtitleFormat::Vtt => {
            let events = VttParser::new().parse_str_checked(&decoded.text)?;
            parsed.ass_events = events.iter().cloned().map(AssEvent::plain).collect();
            parsed.events = events;
        }
        SubtitleFormat::Ass | SubtitleFormat::Ssa => {
            let doc = AssParser::new().parse_document_str_checked(&decoded.text)?;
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

fn read_bounded_file(path: &str) -> dyl_core::Result<Vec<u8>> {
    use std::io::Read;

    let file = std::fs::File::open(path)
        .map_err(|e| dyl_core::DylError::FileNotFound(format!("{path}: {e}")))?;
    let metadata = file
        .metadata()
        .map_err(|e| dyl_core::DylError::FileNotFound(format!("{path}: {e}")))?;
    if metadata.len() > MAX_FILE_BYTES as u64 {
        return Err(invalid(format!(
            "subtitle file exceeds {MAX_FILE_BYTES} bytes (got {})",
            metadata.len()
        )));
    }

    let mut data = Vec::with_capacity((metadata.len() as usize).min(MAX_FILE_BYTES));
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| dyl_core::DylError::FileNotFound(format!("{path}: {e}")))?;
    if data.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "subtitle file exceeds {MAX_FILE_BYTES} bytes (got more than {MAX_FILE_BYTES})"
        )));
    }
    Ok(data)
}

/// 有界读取并严格解析外挂字幕；读取期间文件增长也会被截断并拒绝。
pub fn parse_subtitle_file(path: &str) -> dyl_core::Result<ParsedSubtitleData> {
    let data = read_bounded_file(path)?;
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("srt");
    parse_subtitle(&data, Some(ext)).map_err(|error| match error {
        dyl_core::DylError::InvalidArgument(message) => {
            dyl_core::DylError::InvalidArgument(format!("{path}: {message}"))
        }
        other => other,
    })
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
        assert!(parse_embedded_dialogue("0,0,Default,,NaN,20,30,,正文", 0.0, 1.0).is_none());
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
        assert_eq!(parse_vtt_time("+0:00:01.000"), None);
        assert_eq!(parse_vtt_time("00:+1:01.000"), None);
    }

    #[test]
    fn empty_or_unparseable_input_is_an_error() {
        for (data, expected) in [
            (b"".as_slice(), "0 events"),
            (b"not a subtitle at all".as_slice(), "no timing line"),
        ] {
            match parse_subtitle(data, Some("srt")) {
                Err(dyl_core::DylError::InvalidArgument(message)) => {
                    assert!(
                        message.contains(expected),
                        "错误消息应包含 {expected:?}：{message}"
                    );
                }
                other => panic!("期望 InvalidArgument，实际 {other:?}"),
            }
        }
    }

    #[test]
    fn malformed_text_markers_are_scanned_linearly() {
        let ampersands = "&".repeat(20_000);
        assert_eq!(unescape_basic_entities(&ampersands), ampersands);
        let angles = "<".repeat(20_000);
        assert_eq!(strip_srt_html_tags(&angles), angles);
        let srt = format!("1\n00:00:01,000 --> 00:00:02,000\n{angles}\n");
        assert_invalid(parse_subtitle(srt.as_bytes(), Some("srt")), "characters");
    }

    fn assert_invalid<T>(result: dyl_core::Result<T>, expected: &str) {
        match result {
            Err(dyl_core::DylError::InvalidArgument(message)) => {
                assert!(message.contains(expected), "错误消息不匹配：{message}");
            }
            Err(other) => panic!("期望 InvalidArgument，实际 {other:?}"),
            Ok(_) => panic!("期望包含 {expected:?} 的 InvalidArgument"),
        }
    }

    #[test]
    fn strict_srt_rejects_bad_times_empty_text_and_long_text() {
        for timing in [
            "00:60:00,000 --> 00:01:00,000",
            "00:00:00,000 --> 00:00:60,000",
            "00:00:02,000 --> 00:00:02,000",
            "00:00:03,000 --> 00:00:02,000",
            "NaN --> 00:00:02,000",
        ] {
            let srt = format!("1\n{timing}\nhello\n");
            assert_invalid(parse_subtitle(srt.as_bytes(), Some("srt")), "SRT block 1");
        }
        assert_invalid(
            parse_subtitle(b"1\n00:00:01,000 --> 00:00:02,000\n\n", Some("srt")),
            "empty text",
        );

        let at_limit = "x".repeat(MAX_TEXT_CHARS);
        let valid = format!("1\n00:00:01,000 --> 00:00:02,000\n{at_limit}\n");
        assert_eq!(
            parse_subtitle(valid.as_bytes(), Some("srt"))
                .expect("text at the limit is valid")
                .events
                .len(),
            1
        );
        let too_long = format!(
            "1\n00:00:01,000 --> 00:00:02,000\n{}\n",
            "x".repeat(MAX_TEXT_CHARS + 1)
        );
        assert_invalid(
            parse_subtitle(too_long.as_bytes(), Some("srt")),
            "characters",
        );
    }

    #[test]
    fn strict_srt_accepts_mixed_newlines() {
        let srt = b"1\r\n00:00:01,000 --> 00:00:02,000\rfirst\n\n2\r00:00:03,000 --> 00:00:04,000\nsecond\n";
        let parsed = parse_subtitle(srt, Some("srt")).expect("mixed newlines parse");
        assert_eq!(parsed.events.len(), 2);
        assert_eq!(parsed.events[0].text, "first");
        assert_eq!(parsed.events[1].text, "second");
    }

    #[test]
    fn strict_webvtt_rejects_bad_times_and_ranges() {
        for timing in [
            "00:60:01.000 --> 00:60:02.000",
            "00:00:01.000 --> 00:00:60.000",
            "00:00:02.000 --> 00:00:02.000",
            "00:00:03.000 --> 00:00:02.000",
            "00:00:01.0000 --> 00:00:02.000",
        ] {
            let vtt = format!("WEBVTT\n\n{timing}\nhello\n");
            assert_invalid(
                parse_subtitle(vtt.as_bytes(), Some("vtt")),
                "WebVTT block 2",
            );
        }
    }

    const ASS_HEAD: &str = "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n\
        [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour\n\
        Style: Default,Arial,20,&H00FFFFFF\n\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

    fn parse_ass_text(text: &str) -> dyl_core::Result<ParsedSubtitleData> {
        let ass = format!("{ASS_HEAD}Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{text}\n");
        parse_subtitle(ass.as_bytes(), Some("ass"))
    }

    #[test]
    fn strict_ass_accepts_font_and_canvas_boundaries() {
        let ass = ASS_HEAD
            .replace("PlayResX: 1920", "PlayResX: 16384")
            .replace("PlayResY: 1080", "PlayResY: 16384")
            .replace("Style: Default,Arial,20", "Style: Default,Arial,512");
        let ass = format!("{ass}Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{{\\fs512}}ok\n");
        assert_eq!(
            parse_subtitle(ass.as_bytes(), Some("ass"))
                .expect("boundary values are valid")
                .events
                .len(),
            1
        );
    }

    #[test]
    fn strict_ass_rejects_invalid_style_font_sizes() {
        for size in ["NaN", "inf", "-1", "513", "512.00001", "1e400"] {
            let ass = ASS_HEAD.replace(
                "Style: Default,Arial,20",
                &format!("Style: Default,Arial,{size}"),
            );
            assert_invalid(parse_subtitle(ass.as_bytes(), Some("ass")), "font size");
        }
    }

    #[test]
    fn strict_ass_rejects_non_finite_style_numbers_and_event_margins() {
        let ass = r#"[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,NaN,0,2,0,0,0,1
"#;
        assert_invalid(parse_subtitle(ass.as_bytes(), Some("ass")), "outline");

        let ass = format!("{ASS_HEAD}Dialogue: 0,0:00:01.00,0:00:02.00,Default,,NaN,0,0,,hello\n");
        assert_invalid(parse_subtitle(ass.as_bytes(), Some("ass")), "event margin");
    }

    #[test]
    fn strict_ass_rejects_oversized_format_rows() {
        let fields = vec!["Field"; MAX_FORMAT_FIELDS + 1].join(",");
        let ass = ASS_HEAD.replace(
            "Format: Name, Fontname, Fontsize, PrimaryColour",
            &format!("Format: {fields}"),
        );
        assert_invalid(
            parse_subtitle(ass.as_bytes(), Some("ass")),
            "Format exceeds",
        );
    }

    #[test]
    fn strict_ass_rejects_invalid_playres() {
        for value in ["NaN", "inf", "-1", "16385"] {
            let ass = ASS_HEAD.replace("PlayResX: 1920", &format!("PlayResX: {value}"));
            assert_invalid(parse_subtitle(ass.as_bytes(), Some("ass")), "PlayRes");
        }
    }

    #[test]
    fn strict_ass_rejects_invalid_override_font_sizes() {
        for tag in [
            r"{\fs0}",
            r"{\fs-1}",
            r"{\fsNaN}",
            r"{\fsinf}",
            r"{\fs513}",
            r"{\fs512.00001}",
            r"{\t(0,500,\fs513)}",
            r"{\t(0,500,-1,\fs20)}",
            r"{\t(NaN,500,\fs20)}",
            r"{\t(0,inf,\fs20)}",
            r"{\pos(NaN,0)}",
            r"{\move(0,0,inf,0)}",
            r"{\fad(NaN,1)}",
            r"{\bord(NaN)}",
            r"{\shad(inf)}",
            r"{\fs20",
        ] {
            let result = parse_ass_text(&format!("{tag}ok"));
            assert!(result.is_err(), "非法覆盖标签被接受：{tag:?}");
            assert_invalid(result, "ASS");
        }
    }

    #[test]
    fn strict_ass_rejects_bad_times_and_long_text() {
        for timing in [
            "0:60:00.00,0:00:02.00",
            "0:00:01.00,0:00:60.00",
            "0:00:02.00,0:00:02.00",
            "0:00:03.00,0:00:02.00",
        ] {
            let ass = format!("{ASS_HEAD}Dialogue: 0,{timing},Default,,0,0,0,,hello\n");
            assert_invalid(parse_subtitle(ass.as_bytes(), Some("ass")), "ASS line");
        }
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        assert_invalid(parse_ass_text(&long), "characters");
    }

    #[test]
    fn resource_count_boundaries_are_enforced() {
        assert!(validate_event_count(MAX_EVENTS).is_ok());
        assert_invalid(validate_event_count(MAX_EVENTS + 1), "event limit");
        assert!(validate_text(&"x".repeat(MAX_TEXT_CHARS)).is_ok());
        assert_invalid(validate_text(&"x".repeat(MAX_TEXT_CHARS + 1)), "characters");
    }

    #[test]
    fn oversized_subtitle_bytes_are_rejected_before_decoding() {
        let data = vec![b'x'; MAX_FILE_BYTES + 1];
        assert_invalid(parse_subtitle(&data, Some("srt")), "exceeds");
        assert_invalid(AssParser::new().parse_document_checked(&data), "exceeds");
    }

    #[test]
    fn oversized_subtitle_file_is_rejected_from_metadata() {
        let path =
            std::env::temp_dir().join(format!("dyl_subtitle_oversized_{}.srt", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create oversized sparse file");
        file.set_len(MAX_FILE_BYTES as u64 + 1)
            .expect("set oversized file length");
        drop(file);

        assert_invalid(
            parse_subtitle_file(path.to_str().expect("UTF-8 temp path")),
            "exceeds",
        );
        std::fs::remove_file(path).expect("remove oversized file");
    }
}
