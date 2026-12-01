//! 弹幕解析器 — 支持 B 站 XML 格式和 JSON 格式

use crate::types::{DanmakuItem, DanmakuMode};

/// 外挂弹幕输入上限：64 MiB，允许 R-10 的 49 MiB 基准 XML。
pub const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;
/// 单个弹幕文件最多保存的条目数。
pub const MAX_ITEMS: usize = 500_000;
/// 单条弹幕文本的 Unicode 字符上限。
pub const MAX_TEXT_CHARS: usize = 4096;
/// 弹幕源字号上限。
pub const MAX_FONT_SIZE: u32 = 128;
/// 时间上限留出一半 i64 空间，避免布局叠加 duration 时回绕。
const MAX_TIME_MS: u64 = i64::MAX as u64 / 2;

fn invalid(message: impl Into<String>) -> dyl_core::DylError {
    dyl_core::DylError::InvalidArgument(message.into())
}

fn validate_item(item: &DanmakuItem, index: usize) -> dyl_core::Result<()> {
    if item.time_ms > MAX_TIME_MS {
        return Err(invalid(format!(
            "danmaku item {} time is out of range: {}",
            index + 1,
            item.time_ms
        )));
    }
    if item.text.trim().is_empty() {
        return Err(invalid(format!(
            "danmaku item {} has empty text",
            index + 1
        )));
    }
    let chars = item.text.chars().take(MAX_TEXT_CHARS + 1).count();
    if chars > MAX_TEXT_CHARS {
        return Err(invalid(format!(
            "danmaku item {} exceeds {MAX_TEXT_CHARS} characters",
            index + 1
        )));
    }
    if item.font_size == 0 || item.font_size > MAX_FONT_SIZE {
        return Err(invalid(format!(
            "danmaku item {} has invalid font size: {} (max {MAX_FONT_SIZE})",
            index + 1,
            item.font_size
        )));
    }
    Ok(())
}

fn validate_item_count(next_count: usize) -> dyl_core::Result<()> {
    if next_count > MAX_ITEMS {
        Err(invalid(format!(
            "danmaku item limit exceeded: {next_count} > {MAX_ITEMS}"
        )))
    } else {
        Ok(())
    }
}

/// 弹幕解析器 trait — 可扩展的弹幕格式解析接口
pub trait DanmakuParser: Send {
    /// 解析弹幕数据，返回弹幕列表（按 time_ms 升序）
    fn parse(&self, data: &[u8]) -> Vec<DanmakuItem>;

    /// 严格入口：坏输入返回错误，供 engine/文件加载使用。
    fn parse_checked(&self, data: &[u8]) -> dyl_core::Result<Vec<DanmakuItem>> {
        Ok(self.parse(data))
    }
}

fn find_root_close(body: &str) -> dyl_core::Result<usize> {
    let mut pos = 0;
    loop {
        let close = body[pos..].find("</i>");
        let comment = body[pos..].find("<!--");
        match (close, comment) {
            (Some(close), Some(comment)) if comment < close => {
                let comment_start = pos + comment;
                let end = body[comment_start + 4..]
                    .find("-->")
                    .ok_or_else(|| invalid("danmaku XML has an unterminated comment"))?;
                pos = comment_start + 4 + end + 3;
            }
            (Some(close), _) => return Ok(pos + close),
            (None, Some(comment)) => {
                let comment_start = pos + comment;
                let end = body[comment_start + 4..]
                    .find("-->")
                    .ok_or_else(|| invalid("danmaku XML has an unterminated comment"))?;
                pos = comment_start + 4 + end + 3;
            }
            (None, None) => return Err(invalid("danmaku XML has an unterminated </i> tag")),
        }
    }
}

fn validate_xml_envelope(xml: &str) -> dyl_core::Result<&str> {
    let mut rest = xml.trim_start_matches('\u{FEFF}').trim_start();
    if let Some(declaration) = rest.strip_prefix("<?xml") {
        let end = declaration
            .find("?>")
            .ok_or_else(|| invalid("danmaku XML has an unterminated declaration"))?;
        rest = declaration[end + 2..].trim_start();
    }
    while let Some(comment) = rest.strip_prefix("<!--") {
        let end = comment
            .find("-->")
            .ok_or_else(|| invalid("danmaku XML has an unterminated comment"))?;
        rest = comment[end + 3..].trim_start();
    }
    let after_name = rest
        .strip_prefix("<i")
        .ok_or_else(|| invalid("danmaku XML root must be <i>"))?;
    if !after_name
        .chars()
        .next()
        .is_some_and(|ch| ch == '>' || ch.is_whitespace())
    {
        return Err(invalid("danmaku XML root must be <i>"));
    }
    let open_end = rest
        .find('>')
        .ok_or_else(|| invalid("danmaku XML has an unterminated <i> tag"))?;
    let body = &rest[open_end + 1..];
    let close = find_root_close(body)?;
    if next_danmaku_start(&body[close + 4..], 0)?.is_some() {
        return Err(invalid(
            "danmaku XML has a <d> tag outside the root element",
        ));
    }
    Ok(&body[..close])
}

fn next_danmaku_start(xml: &str, mut pos: usize) -> dyl_core::Result<Option<usize>> {
    loop {
        let item = xml[pos..].find("<d p=\"");
        let comment = xml[pos..].find("<!--");
        match (item, comment) {
            (Some(item), Some(comment)) if comment < item => {
                let comment_start = pos + comment;
                let end = xml[comment_start + 4..]
                    .find("-->")
                    .ok_or_else(|| invalid("danmaku XML has an unterminated comment"))?;
                pos = comment_start + 4 + end + 3;
            }
            (Some(item), _) => return Ok(Some(pos + item)),
            (None, Some(comment)) => {
                let comment_start = pos + comment;
                let end = xml[comment_start + 4..]
                    .find("-->")
                    .ok_or_else(|| invalid("danmaku XML has an unterminated comment"))?;
                pos = comment_start + 4 + end + 3;
            }
            (None, None) => return Ok(None),
        }
    }
}

/// B 站 XML 弹幕解析器
///
/// 格式示例：
/// ```xml
/// <i>
///   <d p="1.23,1,25,16777215,1234567890,0,abc123,12345">弹幕文本</d>
/// </i>
/// ```
/// p 属性字段：time(秒),mode,size,color,timestamp,pool,userid,rowid
pub struct BilibiliXmlParser;

impl BilibiliXmlParser {
    pub fn new() -> Self {
        Self
    }

    /// 从 XML 字符串中解析弹幕（不依赖完整 XML 库，使用简单字符串解析）
    fn parse_xml_string(&self, xml: &str) -> dyl_core::Result<Vec<DanmakuItem>> {
        let xml = validate_xml_envelope(xml)?;
        let mut items = Vec::new();

        // 查找所有 <d p="...">...</d> 标签
        let mut pos = 0;
        while let Some(d_start) = next_danmaku_start(xml, pos)? {
            let p_start = d_start + 6; // 跳过 <d p="
            let p_end = match xml[p_start..].find('"') {
                Some(i) => p_start + i,
                None => return Err(invalid("danmaku XML has an unterminated p attribute")),
            };
            let p_str = &xml[p_start..p_end];

            // 查找文本内容：> ... </d>
            let text_start = match xml[p_end..].find('>') {
                Some(i) => p_end + i + 1,
                None => return Err(invalid("danmaku XML has an unterminated <d> tag")),
            };
            let text_end = match xml[text_start..].find("</d>") {
                Some(i) => text_start + i,
                None => return Err(invalid("danmaku XML has an unterminated </d> tag")),
            };
            let text = unescape_xml_text(xml[text_start..text_end].trim());

            // 解析 p 属性：time,mode,size,color,timestamp,pool,userid,rowid
            let fields: Vec<&str> = p_str.split(',').take(4).collect();
            if fields.len() < 4 {
                return Err(invalid(format!(
                    "danmaku item {} has fewer than 4 p fields",
                    items.len() + 1
                )));
            }
            let time_secs: f64 = fields[0].parse().map_err(|_| {
                invalid(format!(
                    "danmaku item {} has invalid time: {}",
                    items.len() + 1,
                    fields[0]
                ))
            })?;
            let mode_num: u8 = fields[1].parse().map_err(|_| {
                invalid(format!(
                    "danmaku item {} has invalid mode: {}",
                    items.len() + 1,
                    fields[1]
                ))
            })?;
            let size: u32 = fields[2].parse().map_err(|_| {
                invalid(format!(
                    "danmaku item {} has invalid font size: {}",
                    items.len() + 1,
                    fields[2]
                ))
            })?;
            let color = fields[3].parse::<u32>().map_err(|_| {
                invalid(format!(
                    "danmaku item {} has invalid color: {}",
                    items.len() + 1,
                    fields[3]
                ))
            })?;
            let color = color & 0xFFFFFF;
            if !time_secs.is_finite() || time_secs < 0.0 {
                return Err(invalid(format!(
                    "danmaku item {} has invalid time: {time_secs}",
                    items.len() + 1
                )));
            }
            if !(1..=7).contains(&mode_num) {
                return Err(invalid(format!(
                    "danmaku item {} has unsupported mode: {mode_num}",
                    items.len() + 1
                )));
            }
            let time_ms = time_secs * 1000.0;
            if !time_ms.is_finite() || time_ms >= MAX_TIME_MS as f64 {
                return Err(invalid(format!(
                    "danmaku item {} time is out of range: {time_secs}",
                    items.len() + 1
                )));
            }
            // 秒是浮点数（XML 里写作 "514.838"），直接截断会把 514837.9999 变成
            // 514837，凭空少 1 ms；四舍五入才是“这条弹幕本来的时间”。
            let item = DanmakuItem {
                time_ms: time_ms.round() as u64,
                mode: DanmakuMode::from_bilibili_mode(mode_num),
                font_size: size,
                color,
                text,
            };
            validate_item(&item, items.len())?;
            validate_item_count(items.len() + 1)?;
            items.push(item);

            pos = text_end + 4; // 跳过 </d>
        }

        if items.is_empty() {
            return Err(invalid("danmaku XML parsed 0 items"));
        }
        // 按时间升序排序
        items.sort_by_key(|item| item.time_ms);
        Ok(items)
    }

    fn parse_xml_string_lenient(&self, xml: &str) -> Vec<DanmakuItem> {
        let mut items = Vec::new();
        let mut pos = 0;
        while let Some(relative) = xml[pos..].find("<d p=\"") {
            let d_start = pos + relative;
            let p_start = d_start + 6;
            let Some(p_end) = xml[p_start..].find('"').map(|index| p_start + index) else {
                break;
            };
            let Some(text_start) = xml[p_end..].find('>').map(|index| p_end + index + 1) else {
                break;
            };
            let Some(text_end) = xml[text_start..]
                .find("</d>")
                .map(|index| text_start + index)
            else {
                break;
            };
            let text = unescape_xml_text(xml[text_start..text_end].trim());
            let fields: Vec<&str> = xml[p_start..p_end].split(',').take(4).collect();
            if fields.len() >= 4 && !text.is_empty() {
                let time_secs = fields[0].parse::<f64>().unwrap_or(0.0);
                let time_ms = time_secs * 1000.0;
                let time_ms = if time_ms.is_finite() && (0.0..MAX_TIME_MS as f64).contains(&time_ms)
                {
                    // 同严格路径：浮点秒转毫秒要四舍五入，否则 514.838 会丢 1 ms
                    time_ms.round() as u64
                } else {
                    0
                };
                let font_size = fields[2].parse::<u32>().unwrap_or(25);
                let chars = text.chars().take(MAX_TEXT_CHARS + 1).count();
                if chars <= MAX_TEXT_CHARS && font_size <= MAX_FONT_SIZE {
                    if validate_item_count(items.len() + 1).is_err() {
                        break;
                    }
                    items.push(DanmakuItem {
                        time_ms,
                        mode: DanmakuMode::from_bilibili_mode(fields[1].parse::<u8>().unwrap_or(1)),
                        font_size,
                        color: fields[3].parse::<u32>().unwrap_or(0xFFFFFF) & 0xFFFFFF,
                        text,
                    });
                }
            }
            pos = text_end + 4;
        }
        items.sort_by_key(|item| item.time_ms);
        items
    }
}

impl Default for BilibiliXmlParser {
    fn default() -> Self {
        Self::new()
    }
}

/// 还原 XML 文本实体：`&amp;`、`&lt;`、`&#39;`、`&#x4F60;` 等
///
/// B 站导出的弹幕正文直接嵌在 XML 里，转义序列不还原就会原样画到屏幕上。
/// 未知实体保持原文，避免把正常文本误吞掉。
fn unescape_xml_text(text: &str) -> String {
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
        let decoded =
            next_semicolon.and_then(|semi| decode_entity(&text[after..semi]).map(|ch| (ch, semi)));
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

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some('\u{00A0}'),
        _ => {
            let code = if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                entity.strip_prefix('#')?.parse::<u32>().ok()?
            };
            char::from_u32(code)
        }
    }
}

impl DanmakuParser for BilibiliXmlParser {
    fn parse(&self, data: &[u8]) -> Vec<DanmakuItem> {
        if data.len() > MAX_FILE_BYTES {
            tracing::warn!("BilibiliXmlParser: input exceeds {MAX_FILE_BYTES} bytes");
            return Vec::new();
        }
        let Ok(xml) = std::str::from_utf8(data) else {
            tracing::warn!("BilibiliXmlParser: input is not valid UTF-8");
            return Vec::new();
        };
        self.parse_xml_string_lenient(xml)
    }

    fn parse_checked(&self, data: &[u8]) -> dyl_core::Result<Vec<DanmakuItem>> {
        if data.len() > MAX_FILE_BYTES {
            return Err(invalid(format!(
                "danmaku file exceeds {MAX_FILE_BYTES} bytes (got {})",
                data.len()
            )));
        }
        let xml = std::str::from_utf8(data)
            .map_err(|e| invalid(format!("danmaku XML is not valid UTF-8: {e}")))?;
        self.parse_xml_string(xml)
    }
}

/// JSON 弹幕解析器
///
/// 格式：JSON 数组，每个元素包含 time_ms/mode/font_size/color/text
/// ```json
/// [
///   {"time_ms": 1000, "mode": "ScrollRight", "font_size": 25, "color": 16777215, "text": "弹幕"}
/// ]
/// ```
pub struct JsonParser;

impl JsonParser {
    pub fn new() -> Self {
        Self
    }
}

impl Default for JsonParser {
    fn default() -> Self {
        Self::new()
    }
}

impl DanmakuParser for JsonParser {
    fn parse(&self, data: &[u8]) -> Vec<DanmakuItem> {
        self.parse_checked(data).unwrap_or_else(|error| {
            tracing::warn!("JsonParser: {error}");
            Vec::new()
        })
    }

    fn parse_checked(&self, data: &[u8]) -> dyl_core::Result<Vec<DanmakuItem>> {
        if data.len() > MAX_FILE_BYTES {
            return Err(invalid(format!(
                "danmaku file exceeds {MAX_FILE_BYTES} bytes (got {})",
                data.len()
            )));
        }
        let mut items = parse_json_items(data, MAX_ITEMS)
            .map_err(|e| invalid(format!("danmaku JSON parse error: {e}")))?;
        if items.is_empty() {
            return Err(invalid("danmaku JSON parsed 0 items"));
        }
        for (index, item) in items.iter().enumerate() {
            validate_item(item, index)?;
        }
        items.sort_by_key(|item| item.time_ms);
        Ok(items)
    }
}

fn parse_json_items(data: &[u8], max_items: usize) -> Result<Vec<DanmakuItem>, serde_json::Error> {
    use serde::de::{self, Deserializer, Visitor};
    use std::fmt;

    struct ItemSeqVisitor {
        max_items: usize,
    }

    impl<'de> Visitor<'de> for ItemSeqVisitor {
        type Value = Vec<DanmakuItem>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON array of danmaku items")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: de::SeqAccess<'de>,
        {
            let mut items = Vec::new();
            while let Some(item) = seq.next_element()? {
                if items.len() == self.max_items {
                    return Err(de::Error::custom(format!(
                        "danmaku item limit exceeded: more than {}",
                        self.max_items
                    )));
                }
                items.push(item);
            }
            Ok(items)
        }
    }

    let mut deserializer = serde_json::Deserializer::from_slice(data);
    let items = deserializer.deserialize_seq(ItemSeqVisitor { max_items })?;
    deserializer.end()?;
    Ok(items)
}

/// 根据文件扩展名自动选择解析器
pub fn parser_for_extension(ext: &str) -> Box<dyn DanmakuParser> {
    match ext.to_lowercase().as_str() {
        "xml" => Box::new(BilibiliXmlParser::new()),
        "json" => Box::new(JsonParser::new()),
        _ => Box::new(JsonParser::new()), // 默认 JSON
    }
}

/// 弹幕数据的统一严格入口：空列表与坏输入都返回错误。
pub fn parse_danmaku(data: &[u8], ext: &str) -> dyl_core::Result<Vec<DanmakuItem>> {
    if data.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "danmaku file exceeds {MAX_FILE_BYTES} bytes (got {})",
            data.len()
        )));
    }
    parser_for_extension(ext).parse_checked(data)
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
            "danmaku file exceeds {MAX_FILE_BYTES} bytes (got {})",
            metadata.len()
        )));
    }

    let mut data = Vec::with_capacity((metadata.len() as usize).min(MAX_FILE_BYTES));
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| dyl_core::DylError::FileNotFound(format!("{path}: {e}")))?;
    if data.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "danmaku file exceeds {MAX_FILE_BYTES} bytes (got more than {MAX_FILE_BYTES})"
        )));
    }
    Ok(data)
}

/// 有界读取并严格解析外挂弹幕；读取期间文件增长也会被截断并拒绝。
pub fn parse_danmaku_file(path: &str) -> dyl_core::Result<Vec<DanmakuItem>> {
    let data = read_bounded_file(path)?;
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("json");
    parse_danmaku(&data, ext).map_err(|error| match error {
        dyl_core::DylError::InvalidArgument(message) => {
            dyl_core::DylError::InvalidArgument(format!("{path}: {message}"))
        }
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 浮点秒转毫秒必须四舍五入：`514.838 * 1000.0` 在 f64 里是
    /// `514837.99999999994`，截断会凭空少 1 ms。属性测试
    /// （tests/proptest_parser.rs）就是靠这条性质发现它的。
    #[test]
    fn xml_time_rounds_to_nearest_millisecond() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<i><d p="514.838,1,25,16777215,0,0,0,0">t</d></i>"#;
        let items = parse_danmaku(xml.as_bytes(), "xml").expect("合法 XML");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].time_ms, 514_838);
    }

    #[test]
    fn test_bilibili_xml_parser() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<i>
<d p="1.23000,1,25,16777215,1234567890,0,abc123,12345">hello world</d>
<d p="2.50000,5,25,65280,1234567891,0,def456,12346">green top</d>
<d p="3.00000,4,30,16711680,1234567892,0,ghi789,12347">red bottom</d>
</i>"#;
        let parser = BilibiliXmlParser::new();
        let items = parser.parse(xml.as_bytes());
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].time_ms, 1230);
        assert_eq!(items[0].mode, DanmakuMode::ScrollRight);
        assert_eq!(items[0].text, "hello world");
        assert_eq!(items[1].time_ms, 2500);
        assert_eq!(items[1].mode, DanmakuMode::TopFixed);
        assert_eq!(items[1].color, 65280);
        assert_eq!(items[2].time_ms, 3000);
        assert_eq!(items[2].mode, DanmakuMode::BottomFixed);
        assert_eq!(items[2].font_size, 30);
    }

    #[test]
    fn test_bilibili_xml_empty() {
        let parser = BilibiliXmlParser::new();
        let items = parser.parse(b"<i></i>");
        assert!(items.is_empty());
    }

    #[test]
    fn test_bilibili_xml_invalid_utf8() {
        let parser = BilibiliXmlParser::new();
        let items = parser.parse(&[0xFF, 0xFE]);
        assert!(items.is_empty());
    }

    #[test]
    fn test_json_parser() {
        let json = r#"[
            {"time_ms": 500, "mode": "ScrollRight", "font_size": 25, "color": 16777215, "text": "first"},
            {"time_ms": 200, "mode": "TopFixed", "font_size": 20, "color": 65280, "text": "second"}
        ]"#;
        let parser = JsonParser::new();
        let items = parser.parse(json.as_bytes());
        assert_eq!(items.len(), 2);
        // 应按 time_ms 升序排序
        assert_eq!(items[0].time_ms, 200);
        assert_eq!(items[1].time_ms, 500);
    }

    #[test]
    fn test_json_parser_invalid() {
        let parser = JsonParser::new();
        let items = parser.parse(b"not json");
        assert!(items.is_empty());
    }

    #[test]
    fn test_parser_for_extension() {
        let _xml_parser = parser_for_extension("xml");
        let _json_parser = parser_for_extension("json");
        let _default_parser = parser_for_extension("txt");
    }

    #[test]
    fn test_bilibili_xml_chinese_text() {
        let xml = r#"<i><d p="1.0,1,25,16777215,0,0,u,0">你好世界</d></i>"#;
        let parser = BilibiliXmlParser::new();
        let items = parser.parse(xml.as_bytes());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "你好世界");
    }

    #[test]
    fn test_bilibili_xml_unescapes_entities() {
        let xml = r#"<i><d p="1.0,1,25,16777215,0,0,u,0">a &amp; b &lt;tag&gt; &quot;q&quot; &apos;s&apos; &#39;d&#39; &#x4F60;&#22909; &unknown; &nbsp;x</d></i>"#;
        let parser = BilibiliXmlParser::new();
        let items = parser.parse(xml.as_bytes());
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].text,
            "a & b <tag> \"q\" 's' 'd' 你好 &unknown; \u{00A0}x"
        );
    }

    #[test]
    fn test_unescape_xml_text_keeps_malformed_entities() {
        assert_eq!(unescape_xml_text("a & b"), "a & b");
        assert_eq!(unescape_xml_text("&amp"), "&amp");
        assert_eq!(unescape_xml_text("&#;"), "&#;");
        assert_eq!(unescape_xml_text("&#x110000;"), "&#x110000;");
        let ampersands = "&".repeat(20_000);
        assert_eq!(unescape_xml_text(&ampersands), ampersands);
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
    fn strict_xml_rejects_malformed_tags_and_fields() {
        for xml in [
            "<i></i>",
            r#"<i><d p="1,1,25,16777215">x</d>"#,
            r#"<i><d p="1,1,25,16777215>x</d>"#,
            r#"<i><d p="1,1,25">x</d></i>"#,
            r#"<i><d p="1,1,25,nope">x</d></i>"#,
        ] {
            assert_invalid(
                BilibiliXmlParser::new().parse_checked(xml.as_bytes()),
                "danmaku",
            );
        }
    }

    #[test]
    fn strict_xml_ignores_commented_items() {
        let xml = r#"<!-- <d p="0,1,25,16777215">before</d> -->
<i>
<!-- <d p="1,1,25,16777215">fake</d> </i> -->
<d p="2,1,25,16777215">real</d>
</i>
<!-- <d p="3,1,25,16777215">after</d> -->"#;
        let items = BilibiliXmlParser::new()
            .parse_checked(xml.as_bytes())
            .expect("commented items are ignored");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "real");
    }

    #[test]
    fn lenient_xml_keeps_valid_items_when_another_item_is_bad() {
        let xml = r#"<d p="1,1,25,16777215">fragment</d>
<i><d p="bad,fields">broken</d><d p="2,1,25,16777215">kept</d></i>"#;
        let items = BilibiliXmlParser::new().parse(xml.as_bytes());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "fragment");
        assert_eq!(items[1].text, "kept");
    }

    #[test]
    fn strict_xml_rejects_invalid_time_mode_and_font_size() {
        for p in [
            "NaN,1,25,16777215",
            "inf,1,25,16777215",
            "-1,1,25,16777215",
            "18446744073709551616,1,25,16777215",
            "4611686018427388,1,25,16777215",
            "1,0,25,16777215",
            "1,8,25,16777215",
            "1,1,0,16777215",
            "1,1,129,16777215",
            "1,1,NaN,16777215",
        ] {
            let xml = format!(r#"<i><d p="{p}">x</d></i>"#);
            assert_invalid(
                BilibiliXmlParser::new().parse_checked(xml.as_bytes()),
                "item 1",
            );
        }
    }

    #[test]
    fn strict_xml_enforces_text_boundaries() {
        let at_limit = "字".repeat(MAX_TEXT_CHARS);
        let xml = format!(r#"<i><d p="1,1,128,16777215">{at_limit}</d></i>"#);
        let items = BilibiliXmlParser::new()
            .parse_checked(xml.as_bytes())
            .expect("text and font size at the limit are valid");
        assert_eq!(items[0].text.chars().count(), MAX_TEXT_CHARS);

        for text in ["", "   "] {
            let xml = format!(r#"<i><d p="1,1,25,16777215">{text}</d></i>"#);
            assert_invalid(
                BilibiliXmlParser::new().parse_checked(xml.as_bytes()),
                "empty text",
            );
        }
        let too_long = "x".repeat(MAX_TEXT_CHARS + 1);
        let xml = format!(r#"<i><d p="1,1,25,16777215">{too_long}</d></i>"#);
        assert_invalid(
            BilibiliXmlParser::new().parse_checked(xml.as_bytes()),
            "characters",
        );
    }

    #[test]
    fn strict_json_rejects_bad_empty_and_invalid_items() {
        for json in [
            "not json",
            "[]",
            r#"[{"time_ms":1,"mode":"ScrollRight","font_size":25,"color":16777215,"text":""}]"#,
            r#"[{"time_ms":1,"mode":"ScrollRight","font_size":0,"color":16777215,"text":"x"}]"#,
            r#"[{"time_ms":1,"mode":"ScrollRight","font_size":129,"color":16777215,"text":"x"}]"#,
            r#"[{"time_ms":4611686018427387904,"mode":"ScrollRight","font_size":25,"color":16777215,"text":"x"}]"#,
            r#"[{"time_ms":1,"mode":"invalid","font_size":25,"color":16777215,"text":"x"}]"#,
        ] {
            assert_invalid(JsonParser::new().parse_checked(json.as_bytes()), "danmaku");
        }
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        let json = format!(
            r#"[{{"time_ms":1,"mode":"ScrollRight","font_size":25,"color":16777215,"text":"{long}"}}]"#
        );
        assert_invalid(
            JsonParser::new().parse_checked(json.as_bytes()),
            "characters",
        );
    }

    #[test]
    fn unified_danmaku_entry_uses_the_extension_and_strict_errors() {
        let xml = r#"<i><d p="1,1,25,16777215,0,0,u,0">x</d></i>"#;
        assert_eq!(parse_danmaku(xml.as_bytes(), "XML").unwrap().len(), 1);
        let json =
            r#"[{"time_ms":1,"mode":"ScrollRight","font_size":25,"color":16777215,"text":"x"}]"#;
        assert_eq!(parse_danmaku(json.as_bytes(), "json").unwrap().len(), 1);
        assert_invalid(parse_danmaku(b"[]", "json"), "0 items");
    }

    #[test]
    fn danmaku_count_boundaries_are_enforced() {
        assert!(validate_item_count(MAX_ITEMS).is_ok());
        assert_invalid(validate_item_count(MAX_ITEMS + 1), "item limit");

        let json = br#"[
            {"time_ms":1,"mode":"ScrollRight","font_size":25,"color":0,"text":"a"},
            {"time_ms":2,"mode":"ScrollRight","font_size":25,"color":0,"text":"b"}
        ]"#;
        assert_eq!(parse_json_items(json, 2).expect("at limit").len(), 2);
        let error = parse_json_items(json, 1).expect_err("over limit");
        assert!(error.to_string().contains("item limit"));
    }

    #[test]
    fn oversized_danmaku_bytes_are_rejected_before_parsing() {
        let data = vec![b'x'; MAX_FILE_BYTES + 1];
        assert_invalid(parse_danmaku(&data, "xml"), "exceeds");
        assert_invalid(parse_danmaku(&data, "json"), "exceeds");
    }

    #[test]
    fn oversized_danmaku_file_is_rejected_from_metadata() {
        let path =
            std::env::temp_dir().join(format!("dyl_danmaku_oversized_{}.xml", std::process::id()));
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
            parse_danmaku_file(path.to_str().expect("UTF-8 temp path")),
            "exceeds",
        );
        std::fs::remove_file(path).expect("remove oversized file");
    }
}
