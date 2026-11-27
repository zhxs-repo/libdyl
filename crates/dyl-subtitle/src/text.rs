//! 字幕文本解码与换行规范化。
//!
//! 外挂字幕不是都从 UTF-8 来的：国内 SRT 大量是 GBK/GB18030，港台常见 BIG5，
//! 日文字幕常见 Shift-JIS，Windows 记事本另存为“Unicode”则是带 BOM 的 UTF-16。
//! 过去解析器直接 `from_utf8`，失败就返回空——用户看到的是“加载成功但没有字幕”。
//!
//! 这里只做“把字节变成可解析的 Unicode 文本”这一件事，并记录判定结果，
//! 让上层能把编码写进日志与错误消息。检测是启发式的：先看 BOM 与 UTF-8 合法性，
//! 再对候选编码打分；单字节乱码不会被当成“成功加载”。
//!
//! 换行在这里一并规范化（`\r\n` / 孤立 `\r` → `\n`）。SRT/ASS 的分块与 `lines()`
//! 都假定 `\n`，在入口统一比在每个解析器里各修一次可靠。

use encoding_rs::{BIG5, GB18030, SHIFT_JIS, UTF_16BE, UTF_16LE, WINDOWS_1252};

/// 实际使用的字符集。
///
/// 只列本模块会主动判定的编码；未命中的字节一律走 Windows-1252 兜底，
/// 保证“能读出字符”而不是直接失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Gb18030,
    Big5,
    ShiftJis,
    Windows1252,
}

impl TextEncoding {
    /// 稳定的诊断名，进日志与错误消息；不要用它做逻辑分支。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16Le => "utf-16le",
            Self::Utf16Be => "utf-16be",
            Self::Gb18030 => "gb18030",
            Self::Big5 => "big5",
            Self::ShiftJis => "shift_jis",
            Self::Windows1252 => "windows-1252",
        }
    }
}

/// 解码结果。
#[derive(Debug, Clone)]
pub struct DecodedText {
    /// 已去掉 BOM、已把换行统一成 `\n` 的文本。
    pub text: String,
    pub encoding: TextEncoding,
    /// 解码器报告过不可映射字节（仍会产出替换字符）。
    pub had_errors: bool,
}

/// 把字幕文件字节解码成文本。
///
/// 判定顺序：
/// 1. BOM（UTF-8 / UTF-16LE / UTF-16BE）——最强信号，直接采信。
/// 2. 零字节分布像 UTF-16 时按 UTF-16 解（无 BOM 的“Unicode”文件）。
/// 3. 严格 UTF-8。
/// 4. 候选编码打分：GB18030 / BIG5 / Shift-JIS / Windows-1252。
///
/// 第 4 步是启发式：GB18030 几乎能解任何字节序列，所以不能只看 `had_errors`，
/// 还要看解出来的字符是否像正常文本（常用汉字、假名、ASCII 加分；替换字符、
/// 控制字符、私用区减分）。平票时 GB18030 优先，因为简体中文语料最多。
pub fn decode(data: &[u8]) -> DecodedText {
    if data.is_empty() {
        return DecodedText {
            text: String::new(),
            encoding: TextEncoding::Utf8,
            had_errors: false,
        };
    }

    if let Some(rest) = data.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return finish(decode_lossy(rest, TextEncoding::Utf8), TextEncoding::Utf8);
    }
    if let Some(rest) = data.strip_prefix(&[0xFF, 0xFE]) {
        return finish(
            decode_lossy(rest, TextEncoding::Utf16Le),
            TextEncoding::Utf16Le,
        );
    }
    if let Some(rest) = data.strip_prefix(&[0xFE, 0xFF]) {
        return finish(
            decode_lossy(rest, TextEncoding::Utf16Be),
            TextEncoding::Utf16Be,
        );
    }

    if let Some(encoding) = sniff_utf16_without_bom(data) {
        return finish(decode_lossy(data, encoding), encoding);
    }

    if let Ok(text) = std::str::from_utf8(data) {
        return finish((text.to_string(), false), TextEncoding::Utf8);
    }

    // 不是 UTF-8：对所有候选打分，取最高。`finish` 会再规范化换行。
    let mut best: Option<(i64, TextEncoding, String, bool)> = None;
    for (encoding, decoder) in [
        (TextEncoding::Gb18030, GB18030),
        (TextEncoding::Big5, BIG5),
        (TextEncoding::ShiftJis, SHIFT_JIS),
        (TextEncoding::Windows1252, WINDOWS_1252),
    ] {
        let (cow, had_errors) = decoder.decode_without_bom_handling(data);
        let candidate = cow.into_owned();
        let score = score_text(&candidate) - if had_errors { 200 } else { 0 };
        let replace = best
            .as_ref()
            .map(|(best_score, ..)| score > *best_score)
            .unwrap_or(true);
        if replace {
            best = Some((score, encoding, candidate, had_errors));
        }
    }

    let (_, encoding, text, had_errors) = best.expect("候选编码表非空");
    finish((text, had_errors), encoding)
}

/// 解码单个字节序列；UTF-16 走 `encoding_rs` 的对应解码器。
fn decode_lossy(data: &[u8], encoding: TextEncoding) -> (String, bool) {
    let (cow, had_errors) = match encoding {
        TextEncoding::Utf8 => {
            // 已经过 BOM；非法字节用替换字符保住其余文本。
            let (cow, had_errors) = encoding_rs::UTF_8.decode_without_bom_handling(data);
            (cow, had_errors)
        }
        TextEncoding::Utf16Le => UTF_16LE.decode_without_bom_handling(data),
        TextEncoding::Utf16Be => UTF_16BE.decode_without_bom_handling(data),
        TextEncoding::Gb18030 => GB18030.decode_without_bom_handling(data),
        TextEncoding::Big5 => BIG5.decode_without_bom_handling(data),
        TextEncoding::ShiftJis => SHIFT_JIS.decode_without_bom_handling(data),
        TextEncoding::Windows1252 => WINDOWS_1252.decode_without_bom_handling(data),
    };
    (cow.into_owned(), had_errors)
}

/// 无 BOM 的 UTF-16 检测：ASCII 为主的文本每隔一个字节就是 0。
///
/// 阈值刻意保守（一侧零字节占多数、另一侧明显更少），避免把带 `\0` 的二进制
/// 误判成 UTF-16；真正的 UTF-16 字幕几乎都带 BOM，这里只兜底。
fn sniff_utf16_without_bom(data: &[u8]) -> Option<TextEncoding> {
    if data.len() < 8 {
        return None;
    }
    let pairs = data.len() / 2;
    let zeros_even = data.iter().step_by(2).filter(|&&b| b == 0).count();
    let zeros_odd = data.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();

    // LE：低位字节在前，ASCII 的 0 落在奇数位；BE 相反。
    let le = zeros_odd * 10 >= pairs * 3 && zeros_even * 10 <= pairs;
    let be = zeros_even * 10 >= pairs * 3 && zeros_odd * 10 <= pairs;
    match (le, be) {
        (true, false) => Some(TextEncoding::Utf16Le),
        (false, true) => Some(TextEncoding::Utf16Be),
        _ => None,
    }
}

/// 收尾：去尾部 NUL、去残留 BOM、统一换行。
fn finish((text, had_errors): (String, bool), encoding: TextEncoding) -> DecodedText {
    let text = text.trim_end_matches('\0');
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    DecodedText {
        text: normalize_newlines(text),
        encoding,
        had_errors,
    }
}

/// `\r\n` 与孤立 `\r` 一律变 `\n`。
///
/// 注意只动换行字节，不动文本里的 `\N`（ASS 的硬换行标记是两个字面字符）。
pub fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

/// 给候选解码结果打分：越像正常字幕文本分越高。
///
/// 这不是语言识别，只是把“整屏替换字符/控制字符/私用区”和“正常汉字+英文”
/// 区分开。平票时先出现的候选（GB18030）赢。
fn score_text(text: &str) -> i64 {
    const SIMPLIFIED: &str = "的一是不了在人有我他这为之大来以个中上们到说国和地也子时道出而要于就下得可你年生自会那后能对着事其里所去行过家十用发天如然作方成者多日都三小军二无同么经法当起与好看学进种将还分此心前面又定见只主没公从";
    const TRADITIONAL: &str = "的一是不了在人有我他這為之大來以個中上們到說國和地也子時道出而要於就下得可你年生自會那後能對著事其裡所去行過家十用發天如然作方成者多日都三小軍二無同麼經法當起與好看學進種將還分此心前面又定見只主沒公從";

    let mut score: i64 = 0;
    for ch in text.chars() {
        let c = ch as u32;
        score += match c {
            0xFFFD => -100,
            0x0000..=0x0008 | 0x000B | 0x000C | 0x000E..=0x001F => -20,
            0x4E00..=0x9FFF => 2,
            0x3040..=0x30FF | 0xAC00..=0xD7AF => 4,
            0x3000..=0x303F | 0xFF00..=0xFFEF => 1,
            0xD800..=0xF8FF => -10,
            _ if ch.is_ascii_graphic() || ch == ' ' || ch == '\n' || ch == '\t' => 1,
            _ => 0,
        };
        if SIMPLIFIED.contains(ch) || TRADITIONAL.contains(ch) {
            score += 2;
        }
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(bytes: &[u8]) -> String {
        decode(bytes).text
    }

    #[test]
    fn utf8_with_and_without_bom() {
        let plain = "1\n00:00:01,000 --> 00:00:02,000\n你好\n"
            .as_bytes()
            .to_vec();
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(&plain);

        assert_eq!(decode(&plain).encoding, TextEncoding::Utf8);
        assert_eq!(decode(&bom).encoding, TextEncoding::Utf8);
        assert!(text_of(&bom).starts_with("1\n"));
        assert_eq!(text_of(&bom), text_of(&plain));
    }

    #[test]
    fn gbk_with_comma_decodes_to_chinese() {
        // "你好，世界"
        let bytes = [0xC4, 0xE3, 0xBA, 0xC3, 0xA3, 0xAC, 0xCA, 0xC0, 0xBD, 0xE7];
        let decoded = decode(&bytes);
        assert_eq!(decoded.encoding, TextEncoding::Gb18030);
        assert_eq!(decoded.text, "你好，世界");
        assert!(!decoded.had_errors);
    }

    #[test]
    fn big5_decodes_to_traditional_chinese() {
        // "你好，世界"（BIG5）
        let bytes = [0xA7, 0x41, 0xA6, 0x6E, 0xA1, 0x41, 0xA5, 0x40, 0xAC, 0xC9];
        let decoded = decode(&bytes);
        assert_eq!(decoded.encoding, TextEncoding::Big5);
        assert_eq!(decoded.text, "你好，世界");
    }

    #[test]
    fn shift_jis_decodes_to_japanese() {
        // "こんにちは、世界"
        let bytes = [
            0x82, 0xB1, 0x82, 0xF1, 0x82, 0xC9, 0x82, 0xBF, 0x82, 0xCD, 0x81, 0x41, 0x90, 0xA2,
            0x8A, 0x45,
        ];
        let decoded = decode(&bytes);
        assert_eq!(decoded.encoding, TextEncoding::ShiftJis);
        assert_eq!(decoded.text, "こんにちは、世界");
    }

    #[test]
    fn utf16_with_bom_decodes_both_endianness() {
        let le = [
            0xFF, 0xFE, 0x60, 0x4F, 0x7D, 0x59, 0x0C, 0xFF, 0x16, 0x4E, 0x4C, 0x75,
        ];
        let be = [
            0xFE, 0xFF, 0x4F, 0x60, 0x59, 0x7D, 0xFF, 0x0C, 0x4E, 0x16, 0x75, 0x4C,
        ];
        assert_eq!(decode(&le).text, "你好，世界");
        assert_eq!(decode(&le).encoding, TextEncoding::Utf16Le);
        assert_eq!(decode(&be).text, "你好，世界");
        assert_eq!(decode(&be).encoding, TextEncoding::Utf16Be);
    }

    #[test]
    fn utf16_without_bom_is_sniffed() {
        // "1\n你好\n" 的 UTF-16LE 字节，无 BOM。真实字幕一定含 ASCII 时间码，
        // 零字节分布足够判定；纯 CJK 的无 BOM UTF-16 无法可靠嗅探，不在承诺内。
        let bytes = [0x31, 0x00, 0x0A, 0x00, 0x60, 0x4F, 0x7D, 0x59, 0x0A, 0x00];
        let decoded = decode(&bytes);
        assert_eq!(decoded.encoding, TextEncoding::Utf16Le);
        assert_eq!(decoded.text, "1\n你好\n");
    }

    #[test]
    fn crlf_and_lone_cr_become_lf() {
        assert_eq!(normalize_newlines("a\r\nb\rc\n"), "a\nb\nc\n");
        assert_eq!(normalize_newlines("plain\n"), "plain\n");
    }

    #[test]
    fn empty_input_is_empty_utf8() {
        let decoded = decode(&[]);
        assert!(decoded.text.is_empty());
        assert_eq!(decoded.encoding, TextEncoding::Utf8);
    }
}
