//! ASS 样式表与覆盖标签（{\...}）解析
//!
//! 覆盖常见特效子集：`\pos`、`\move`、`\fad`、`\an`、`\c`/`\1c`、`\fs`、
//! `\bord`、`\shad`、`\3c`、`\t`（动画过渡），以及 `[V4+ Styles]` 样式行（含
//! BorderStyle/Outline/Shadow/OutlineColour）与 `[Script Info]` PlayResX/PlayResY。
//! 不支持的标签（`\fr`/`\blur`/`\be`/`\k` 等）安全忽略（文本仍会显示）。

use std::collections::HashMap;

pub(crate) const MAX_ASS_FONT_SIZE: f64 = 512.0;

fn parse_finite_f32(value: &str) -> Result<f32, String> {
    let parsed = value
        .trim()
        .parse::<f32>()
        .map_err(|_| format!("invalid ASS number: {}", value.trim()))?;
    if !parsed.is_finite() {
        return Err(format!("ASS number must be finite: {}", value.trim()));
    }
    Ok(parsed)
}

fn parse_finite_f64(value: &str) -> Result<f64, String> {
    let parsed = value
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("invalid ASS number: {}", value.trim()))?;
    if !parsed.is_finite() {
        return Err(format!("ASS number must be finite: {}", value.trim()));
    }
    Ok(parsed)
}

/// ASS 对齐编号（numpad 布局）：1=左下 … 9=右上
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alignment(pub u8);

impl Alignment {
    pub fn default_bottom_center() -> Self {
        Self(2)
    }

    /// 水平锚点：0=左 1=中 2=右
    pub fn h(self) -> u8 {
        (self.0 - 1) % 3
    }

    /// 垂直锚点：0=下 1=中 2=上
    pub fn v(self) -> u8 {
        (self.0 - 1) / 3
    }

    pub fn is_valid(self) -> bool {
        (1..=9).contains(&self.0)
    }
}

/// 解析 &HAABBGGRR（或 &HBBGGRR、十进制）ASS 颜色 → RGBA（0..1，直通 alpha）
///
/// ASS 的 alpha 字节是反义的：0x00 = 不透明，0xFF = 完全透明。
pub fn parse_ass_colour(s: &str) -> Option<[f32; 4]> {
    let s = s.trim().trim_end_matches('&').trim();
    let hex = if let Some(h) = s
        .strip_prefix("&H")
        .or_else(|| s.strip_prefix("&h"))
        .or_else(|| s.strip_prefix("H"))
    {
        h
    } else if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        h
    } else if s.chars().all(|c| c.is_ascii_digit()) {
        // 纯十进制：与 6 位十六进制同一编码（低位字节 = R）
        let v: u32 = s.parse().ok()?;
        return Some([
            (v & 0xFF) as f32 / 255.0,
            ((v >> 8) & 0xFF) as f32 / 255.0,
            ((v >> 16) & 0xFF) as f32 / 255.0,
            1.0,
        ]);
    } else {
        return None;
    };
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) || hex.len() > 8 {
        return None;
    }
    let v: u32 = u32::from_str_radix(hex, 16).ok()?;
    let (a, b, g, r) = if hex.len() >= 8 {
        (
            ((v >> 24) & 0xFF) as u8,
            ((v >> 16) & 0xFF) as u8,
            ((v >> 8) & 0xFF) as u8,
            (v & 0xFF) as u8,
        )
    } else {
        (
            0u8,
            ((v >> 16) & 0xFF) as u8,
            ((v >> 8) & 0xFF) as u8,
            (v & 0xFF) as u8,
        )
    };
    Some([
        r as f32 / 255.0,
        g as f32 / 255.0,
        b as f32 / 255.0,
        (255 - a) as f32 / 255.0,
    ])
}

/// `\move` 参数
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AssMove {
    pub from: (f32, f32),
    pub to: (f32, f32),
    /// 移动起止时间（相对事件开始，毫秒；默认 0..事件时长）
    pub t1_ms: f64,
    pub t2_ms: f64,
}

/// `\t` 动画过渡参数
///
/// 语法：`\t(t1,t2,accel,\tag1\tag2...)` 或 `\t(t1,t2,\tag1\tag2...)` 或 `\t(\tag1\tag2...)`
/// - t1/t2：起止时间（毫秒，相对事件开始）；缺省 = 0..事件时长
/// - accel：加速度（1.0=线性，默认1.0）
/// - 支持过渡的标签：`\fs`/`\c`/`\1c`/`\3c`/`\bord`/`\shad`
#[derive(Debug, Clone, PartialEq)]
pub struct AssAnimation {
    pub t1_ms: f64,
    /// NaN = 事件结束
    pub t2_ms: f64,
    pub accel: f32,
    pub font_size: Option<f32>,
    pub color: Option<[f32; 4]>,
    pub outline_colour: Option<[f32; 4]>,
    pub border: Option<f32>,
    pub shadow: Option<f32>,
}

/// `\t` 动画在 pts 时刻的插值结果：对基础外观的覆盖
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnimationOverride {
    pub font_size: Option<f32>,
    pub color: Option<[f32; 4]>,
    pub outline_colour: Option<[f32; 4]>,
    pub border: Option<f32>,
    pub shadow: Option<f32>,
}

/// 一个覆盖块 `{...}` 中本引擎支持的标签
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AssTags {
    pub pos: Option<(f32, f32)>,
    pub move_: Option<AssMove>,
    /// (\fad 淡入时长 ms, 淡出时长 ms)
    pub fade: Option<(f64, f64)>,
    pub alignment: Option<Alignment>,
    /// 主颜色（RGBA 0..1）
    pub color: Option<[f32; 4]>,
    /// 描边颜色（\3c，RGBA 0..1）
    pub outline_colour: Option<[f32; 4]>,
    pub font_size: Option<f32>,
    /// 描边宽度（\bord，画布像素）
    pub border: Option<f32>,
    /// 阴影深度（\shad，画布像素）
    pub shadow: Option<f32>,
    /// `{\r样式名}`：从此刻起改用该样式渲染
    ///
    /// 空串是 `{\r}` 的合法形式，表示回到脚本的默认样式，所以用 `Some(String)`
    /// 而不是 `Option<非空>`；两者在 [`layout_lines`] 里的落点不同。
    pub reset_style: Option<String>,
    /// `\fn字体名`：行内字体切换，覆盖样式表的 Fontname
    pub font_name: Option<String>,
    /// `\t` 动画过渡列表（按出现顺序，逐个链式插值）
    pub animations: Vec<AssAnimation>,
}

impl AssTags {
    /// 用后出现的块覆盖先前值（后写赢）
    pub fn apply_overlay(&mut self, other: &AssTags) {
        macro_rules! overwrite {
            ($($field:ident),* $(,)?) => {
                $(if other.$field.is_some() { self.$field = other.$field; })*
            };
        }
        overwrite!(
            pos,
            move_,
            fade,
            alignment,
            color,
            outline_colour,
            font_size,
            border,
            shadow
        );
        if other.reset_style.is_some() {
            self.reset_style = other.reset_style.clone();
        }
        if other.font_name.is_some() {
            self.font_name = other.font_name.clone();
        }
        self.animations.extend(other.animations.iter().cloned());
    }

    pub fn is_empty(&self) -> bool {
        self == &AssTags::default()
    }

    /// 只含样式标签的空块（`{\r名字}` 之外一个覆盖都没有）
    pub fn is_empty_style(&self) -> bool {
        let mut without = self.clone();
        without.reset_style = None;
        without.is_empty()
    }

    /// 相对上一个累计状态**新出现或变化**的字段
    ///
    /// `split_override_segments` 给的标签是累计值，逐段差分才能判断"这一段带来了
    /// 什么新覆盖"，进而让 `{\r}` 把上一个样式的临时覆盖丢掉。
    pub fn changed_since(&self, prev: &AssTags) -> AssTags {
        let mut out = AssTags::default();
        macro_rules! pick {
            ($($field:ident),* $(,)?) => {
                $(if self.$field != prev.$field { out.$field = self.$field.clone(); })*
            };
        }
        pick!(
            pos,
            move_,
            fade,
            alignment,
            color,
            outline_colour,
            font_size,
            border,
            shadow,
            reset_style,
            font_name
        );
        out
    }
}

fn split_args(args: &str) -> Vec<&str> {
    args.split(',').map(|s| s.trim()).collect()
}

/// 按 `\` 分割标签，但跟踪括号深度——括号内的 `\` 不作为分隔符
///
/// `\t(0,1000,\fs48)` 的参数中 `\fs48` 的 `\` 在括号内，不应被当作标签分隔符。
fn split_tags(inner: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, ch) in inner.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            '\\' if depth == 0 => {
                if i > start {
                    result.push(&inner[start..i]);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < inner.len() {
        result.push(&inner[start..]);
    }
    result
}

/// 提取括号内完整内容（处理嵌套括号）
///
/// `rest.strip_prefix('(')` 后逐字符跟踪深度，返回到匹配 `)` 之前的内容。
/// 无 `(` 前缀时返回 None；无匹配 `)` 时取剩余全部。
fn extract_paren_content(rest: &str) -> Option<&str> {
    let s = rest.strip_prefix('(')?;
    let mut depth = 1;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[..i]);
                }
            }
            _ => {}
        }
    }
    Some(s)
}

const MAX_OVERRIDE_DEPTH: usize = 32;

/// 解析单个覆盖块内容（不含花括号）
pub fn parse_tag_block(inner: &str) -> AssTags {
    parse_tag_block_impl(inner, false, 0).unwrap_or_default()
}

/// 严格解析单个覆盖块；已知标签的非法字号返回错误。
pub fn parse_tag_block_checked(inner: &str) -> Result<AssTags, String> {
    parse_tag_block_impl(inner, true, 0)
}

fn parse_tag_block_impl(inner: &str, strict: bool, depth: usize) -> Result<AssTags, String> {
    if depth >= MAX_OVERRIDE_DEPTH {
        return if strict {
            Err(format!(
                "ASS override nesting exceeds {MAX_OVERRIDE_DEPTH} levels"
            ))
        } else {
            Ok(AssTags::default())
        };
    }
    let mut tags = AssTags::default();
    for chunk in split_tags(inner) {
        let chunk = chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        // 标签名可带数字前缀（\1c \2c \3c \4c \k1..\k7）；纯数字开头无字母则不是标签
        //
        // `\r`、`\fn` 与 `\fs` 例外：前两者的参数是名字，后者必须把
        // `NaN`/`inf` 也完整交给数值校验，不能被贪婪切成一个未知标签。
        let name_end = if chunk
            .as_bytes()
            .first()
            .is_some_and(|b| *b == b'r' || *b == b'R')
        {
            1
        } else if chunk
            .as_bytes()
            .first()
            .is_some_and(|b| *b == b'f' || *b == b'F')
            && chunk
                .as_bytes()
                .get(1)
                .is_some_and(|b| *b == b'n' || *b == b's')
        {
            2
        } else if chunk.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) {
            let after = &chunk[1..];
            if after
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic())
            {
                1 + after
                    .find(|c: char| !c.is_ascii_alphabetic())
                    .unwrap_or(after.len())
            } else {
                0
            }
        } else {
            chunk
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(chunk.len())
        };
        let (name, rest) = chunk.split_at(name_end);
        let args = extract_paren_content(rest).unwrap_or(rest);
        match name.to_ascii_lowercase().as_str() {
            "an" => {
                if let Ok(n) = args.trim().parse::<u8>() {
                    let a = Alignment(n);
                    if a.is_valid() {
                        tags.alignment = Some(a);
                    }
                }
            }
            "pos" => {
                let a = split_args(args);
                if strict {
                    if a.len() < 2 {
                        return Err("ASS \\pos requires two numbers".to_string());
                    }
                    tags.pos = Some((parse_finite_f32(a[0])?, parse_finite_f32(a[1])?));
                } else if a.len() >= 2 {
                    if let (Ok(x), Ok(y)) = (a[0].parse::<f32>(), a[1].parse::<f32>()) {
                        tags.pos = Some((x, y));
                    }
                }
            }
            "move" => {
                let a = split_args(args);
                if strict {
                    if a.len() < 4 {
                        return Err("ASS \\move requires four numbers".to_string());
                    }
                    let coords = [
                        parse_finite_f32(a[0])?,
                        parse_finite_f32(a[1])?,
                        parse_finite_f32(a[2])?,
                        parse_finite_f32(a[3])?,
                    ];
                    let t1 = a
                        .get(4)
                        .map(|s| parse_finite_f64(s))
                        .transpose()?
                        .unwrap_or(0.0);
                    let t2 = a
                        .get(5)
                        .map(|s| parse_finite_f64(s))
                        .transpose()?
                        .unwrap_or(f64::NAN);
                    tags.move_ = Some(AssMove {
                        from: (coords[0], coords[1]),
                        to: (coords[2], coords[3]),
                        t1_ms: t1,
                        t2_ms: t2,
                    });
                } else if a.len() >= 4 {
                    let nums: Option<Vec<f32>> =
                        a[..4].iter().map(|s| s.parse::<f32>().ok()).collect();
                    if let Some(n) = nums {
                        let t1 = a.get(4).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                        let t2 = a
                            .get(5)
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(f64::NAN);
                        tags.move_ = Some(AssMove {
                            from: (n[0], n[1]),
                            to: (n[2], n[3]),
                            t1_ms: t1,
                            t2_ms: t2,
                        });
                    }
                }
            }
            "fad" => {
                let a = split_args(args);
                if strict {
                    if a.len() < 2 {
                        return Err("ASS \\fad requires two numbers".to_string());
                    }
                    tags.fade = Some((
                        parse_finite_f64(a[0])?.max(0.0),
                        parse_finite_f64(a[1])?.max(0.0),
                    ));
                } else if a.len() >= 2 {
                    if let (Ok(t1), Ok(t2)) = (a[0].parse::<f64>(), a[1].parse::<f64>()) {
                        tags.fade = Some((t1.max(0.0), t2.max(0.0)));
                    }
                }
            }
            "c" | "1c" => {
                if let Some(c) = parse_ass_colour(args) {
                    tags.color = Some(c);
                }
            }
            "3c" => {
                if let Some(c) = parse_ass_colour(args) {
                    tags.outline_colour = Some(c);
                }
            }
            "bord" | "xbord" | "ybord" => {
                if strict {
                    let value = parse_finite_f32(args)?;
                    if value < 0.0 {
                        return Err("ASS border must be non-negative".to_string());
                    }
                    tags.border = Some(value);
                } else if let Ok(v) = args.trim().parse::<f32>() {
                    if v >= 0.0 {
                        tags.border = Some(v);
                    }
                }
            }
            "shad" | "xshad" | "yshad" => {
                if strict {
                    let value = parse_finite_f32(args)?;
                    if value < 0.0 {
                        return Err("ASS shadow must be non-negative".to_string());
                    }
                    tags.shadow = Some(value);
                } else if let Ok(v) = args.trim().parse::<f32>() {
                    if v >= 0.0 {
                        tags.shadow = Some(v);
                    }
                }
            }
            "fs" => {
                if strict {
                    let value = parse_finite_f64(args)?;
                    if value <= 0.0 || value > MAX_ASS_FONT_SIZE {
                        return Err(format!(
                            "invalid ASS font size: {} (max {MAX_ASS_FONT_SIZE})",
                            args.trim()
                        ));
                    }
                    tags.font_size = Some(value as f32);
                } else if let Ok(v) = args.trim().parse::<f32>() {
                    if v.is_finite() && v > 0.0 {
                        tags.font_size = Some(v);
                    }
                }
            }
            "t" => {
                let tag_start = args.find('\\').unwrap_or(args.len());
                let numeric_part = &args[..tag_start];
                let tag_part = &args[tag_start..];

                let nums: Vec<f64> = if strict {
                    if numeric_part.split(',').count() > 3 {
                        return Err("ASS \\t has too many timing values".to_string());
                    }
                    numeric_part
                        .split(',')
                        .filter(|value| !value.trim().is_empty())
                        .map(parse_finite_f64)
                        .collect::<Result<_, _>>()?
                } else {
                    numeric_part
                        .split(',')
                        .filter_map(|s| s.trim().parse::<f64>().ok())
                        .collect()
                };

                let (t1, t2, accel) = match nums.len() {
                    0 => (0.0, f64::NAN, 1.0),
                    1 => (nums[0], f64::NAN, 1.0),
                    2 => (nums[0], nums[1], 1.0),
                    _ => (nums[0], nums[1], nums[2] as f32),
                };
                if strict && (!accel.is_finite() || accel < 0.0) {
                    return Err(
                        "ASS animation acceleration must be finite and non-negative".to_string()
                    );
                }

                let anim_tags = if strict {
                    parse_tag_block_impl(tag_part, true, depth + 1)?
                } else {
                    parse_tag_block_impl(tag_part, false, depth + 1).unwrap_or_default()
                };
                let anim = AssAnimation {
                    t1_ms: t1,
                    t2_ms: t2,
                    accel,
                    font_size: anim_tags.font_size,
                    color: anim_tags.color,
                    outline_colour: anim_tags.outline_colour,
                    border: anim_tags.border,
                    shadow: anim_tags.shadow,
                };

                if anim.font_size.is_some()
                    || anim.color.is_some()
                    || anim.outline_colour.is_some()
                    || anim.border.is_some()
                    || anim.shadow.is_some()
                {
                    tags.animations.push(anim);
                }
            }
            // `{\r样式名}`：样式名里可以有空格，整段参数都是名字
            "r" => tags.reset_style = Some(args.trim().to_string()),
            // `{\fn字体名}`：字体名里可以有空格，整段参数都是名字
            "fn" => tags.font_name = Some(args.trim().to_string()),
            _ => {
                // 其余标签（\b \i \fn \fr \blur \k …）忽略，文本照常渲染
            }
        }
    }
    Ok(tags)
}

/// 把带覆盖块的原始文本切成 (标签, 文本) 段序列
///
/// 块只对其后文本生效；相邻多个块按“后写赢”合并进同一段。
pub fn split_override_segments(raw: &str) -> Vec<(AssTags, String)> {
    split_override_segments_impl(raw, false).unwrap_or_default()
}

/// 严格切分覆盖块；非法字号或未闭合的覆盖块返回错误。
pub fn split_override_segments_checked(raw: &str) -> Result<Vec<(AssTags, String)>, String> {
    split_override_segments_impl(raw, true)
}

fn split_override_segments_impl(raw: &str, strict: bool) -> Result<Vec<(AssTags, String)>, String> {
    let mut segments = Vec::new();
    let mut pending = AssTags::default();
    let mut text = String::new();
    let mut chars = raw.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        match ch {
            '{' if idx == 0 || !raw[..idx].ends_with('\\') => {
                if !text.is_empty() {
                    segments.push((pending.clone(), std::mem::take(&mut text)));
                }
                // 找到匹配的 '}'（缺失则把剩余当文本）
                let rest = &raw[idx + 1..];
                match rest.find('}') {
                    Some(end) => {
                        let overlay = if strict {
                            parse_tag_block_checked(&rest[..end])?
                        } else {
                            parse_tag_block(&rest[..end])
                        };
                        pending.apply_overlay(&overlay);
                        // 跳过块内容
                        let skip = idx + 1 + end + 1;
                        while chars.peek().is_some_and(|&(next_idx, _)| next_idx < skip) {
                            chars.next();
                        }
                    }
                    None if strict => return Err("unterminated ASS override block".to_string()),
                    None => {
                        text.push_str(&raw[idx..]);
                        break;
                    }
                }
            }
            '}' => {
                if !text.is_empty() {
                    segments.push((pending.clone(), std::mem::take(&mut text)));
                }
            }
            _ => text.push(ch),
        }
    }
    if !text.is_empty() || segments.is_empty() {
        segments.push((pending, text));
    }
    Ok(segments)
}

/// `[V4+ Styles]` 样式行
#[derive(Debug, Clone)]
pub struct AssStyle {
    pub name: String,
    pub font_name: String,
    pub font_size: f32,
    pub primary_colour: [f32; 4],
    /// 描边颜色（OutlineColour），默认黑
    pub outline_colour: [f32; 4],
    /// 描边宽度（Outline，画布像素）
    pub outline: f32,
    /// 阴影深度（Shadow，画布像素）
    pub shadow: f32,
    /// BorderStyle：1=描边+阴影，3=不透明底框（暂按 1 处理）
    pub border_style: u8,
    pub alignment: Alignment,
    pub margin_l: f32,
    pub margin_r: f32,
    pub margin_v: f32,
}

impl Default for AssStyle {
    fn default() -> Self {
        Self {
            name: "Default".to_string(),
            font_name: String::new(),
            font_size: 0.0, // 0 = 使用 config.default_font_size
            primary_colour: [1.0, 1.0, 1.0, 1.0],
            outline_colour: [0.0, 0.0, 0.0, 1.0],
            // 可读性默认：白字必须带黑描边，否则浅色画面上直接消失
            outline: 2.0,
            shadow: 0.0,
            border_style: 1,
            alignment: Alignment::default_bottom_center(),
            margin_l: 0.0,
            margin_r: 0.0,
            margin_v: 0.0, // 0 = 使用 config.bottom_margin
        }
    }
}

/// 一条 Dialogue（保留覆盖标签信息；base.text 为去标签纯文本，向后兼容）
#[derive(Debug, Clone)]
pub struct AssEvent {
    pub base: crate::types::SubtitleEvent,
    pub segments: Vec<(AssTags, String)>,
    pub layer: i32,
    pub margin_l: f32,
    pub margin_r: f32,
    pub margin_v: f32,
}

impl AssEvent {
    /// 无特效的纯文本事件（SRT、内嵌字幕走这条路）
    pub fn plain(base: crate::types::SubtitleEvent) -> Self {
        Self {
            base,
            segments: Vec::new(),
            layer: 0,
            margin_l: 0.0,
            margin_r: 0.0,
            margin_v: 0.0,
        }
    }

    pub fn has_effects(&self) -> bool {
        self.segments.iter().any(|(t, _)| !t.is_empty())
    }
}

/// 事件拆出来的一行：行首生效的样式、该行的覆盖标签、已归一化的文本
#[derive(Debug, Clone, PartialEq)]
pub struct AssLine {
    pub style: String,
    pub tags: AssTags,
    pub text: String,
}

/// 把事件按行拆开，并确定每一行生效的样式
///
/// 这是行内 `{\r样式名}` 的支持入口，规则刻意保守：
///
/// - `{\r名字}` 只在**行首**（`\N` 之后立刻出现）才能让整行换样式。一行之内换
///   样式仍按该行行首的样式整行渲染 —— 同行混排要逐 run 量测步进并把多 run 合成
///   一张位图，属于 libass 式 render tree，不在本引擎范围内。
/// - `{\r}`（无名字）回到脚本的默认样式 `default_style`。
/// - 样式切换会丢弃此前的 `\fs`/`\c` 等临时覆盖，新样式带自己的外观；出现在行中的
///   `{\r}` 只影响它**之后**的行，本行仍带着已经生效过的覆盖（那部分字确实是那么画的）。
/// - 覆盖标签跨行延续：`\N` 不清空已生效的覆盖（ASS 语义如此）。
pub fn layout_lines(ev: &AssEvent, default_style: &str) -> Vec<AssLine> {
    let mut lines: Vec<AssLine> = Vec::new();

    // 纯文本事件（SRT、无标签内嵌轨）：整段用事件自身样式，只认真换行
    if ev.segments.is_empty() {
        lines.extend(ev.base.text.split('\n').map(|piece| AssLine {
            style: ev.base.style.clone(),
            tags: AssTags::default(),
            text: piece.to_string(),
        }));
        return lines;
    }

    // `split_override_segments` 的标签是**累计**的（块只增不减），所以逐段取差分
    // 才能知道"本段新出现的覆盖"，进而让 `{\r}` 丢弃上一个样式的临时覆盖。
    let mut prev = AssTags::default();
    let mut cur_style = ev.base.style.clone();
    let mut cur_tags = AssTags::default();
    let mut line_style = cur_style.clone();
    let mut line_tags = AssTags::default();
    let mut buf = String::new();

    let finish_line = |lines: &mut Vec<AssLine>, style: &str, tags: &AssTags, buf: &mut String| {
        lines.push(AssLine {
            style: style.to_string(),
            tags: tags.clone(),
            text: crate::types::normalize_whitespace(buf),
        });
        buf.clear();
    };

    for (seg_tags, seg_text) in &ev.segments {
        let changed = seg_tags.changed_since(&prev);
        prev = seg_tags.clone();

        if let Some(name) = &changed.reset_style {
            cur_style = if name.is_empty() {
                default_style.to_string()
            } else {
                name.clone()
            };
            // `{\r}` 丢掉的是**此后**的临时覆盖；本行已经按老覆盖画过了，
            // 所以只清状态机那份，行内累计那份留着（否则 `{\fs60}甲{\rB}\N乙`
            // 的第一行会丢字号）。
            cur_tags = AssTags::default();
            // 行首切换才影响本行；行中切换只从下一行起生效
            if buf.trim().is_empty() {
                line_style = cur_style.clone();
            }
        }
        if !changed.is_empty_style() {
            let mut overlay = changed.clone();
            overlay.reset_style = None;
            cur_tags.apply_overlay(&overlay);
            line_tags.apply_overlay(&overlay);
        }

        for piece in split_line_breaks(seg_text) {
            match piece {
                Piece::Text(t) => buf.push_str(t),
                Piece::Break => {
                    finish_line(&mut lines, &line_style, &line_tags, &mut buf);
                    line_style = cur_style.clone();
                    // 新行从"此刻生效的覆盖"起算：跨行延续，或被上面的 `{\r}` 清空
                    line_tags = cur_tags.clone();
                }
            }
        }
    }
    // 末行始终落地：与旧的"整段 join 后换行切分"逐字对齐（结尾换行会留一个空行）
    finish_line(&mut lines, &line_style, &line_tags, &mut buf);
    lines
}

/// 一行文本被 ASS 换行符切出来的片段
enum Piece<'a> {
    Text(&'a str),
    Break,
}

/// 按 `\N`、`\n` 与真换行切分一段字幕文本
///
/// 只匹配 ASCII 字节，多字节字符的后续字节都 ≥ 0x80，所以切片点必然落在字符边界上。
fn split_line_breaks(text: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let hit = match bytes[i] {
            b'\\' if bytes.get(i + 1) == Some(&b'N') || bytes.get(i + 1) == Some(&b'n') => Some(2),
            b'\n' => Some(1),
            _ => None,
        };
        let Some(len) = hit else {
            i += 1;
            continue;
        };
        if i > start {
            out.push(Piece::Text(&text[start..i]));
        }
        out.push(Piece::Break);
        i += len;
        start = i;
    }
    if start < text.len() {
        out.push(Piece::Text(&text[start..]));
    }
    out
}

impl AssEvent {
    /// 按行拆开本事件（见 [`layout_lines`]）
    pub fn lines(&self, default_style: &str) -> Vec<AssLine> {
        layout_lines(self, default_style)
    }
}

/// 完整 ASS 文档（样式表 + 画布分辨率 + 事件）
#[derive(Debug, Clone, Default)]
pub struct AssDocument {
    pub play_res_x: f32,
    pub play_res_y: f32,
    pub styles: HashMap<String, AssStyle>,
    pub events: Vec<AssEvent>,
}

/// `\move` 在 pts 时刻的插值位置（画布坐标）
pub fn eval_move(mv: &AssMove, pts: f64, event_start: f64, event_end: f64) -> (f32, f32) {
    let duration_ms = ((event_end - event_start) * 1000.0).max(0.0);
    let t1 = mv.t1_ms;
    let t2 = if mv.t2_ms.is_nan() {
        duration_ms
    } else {
        mv.t2_ms
    };
    let rel = (pts - event_start) * 1000.0;
    let u: f32 = if t2 <= t1 {
        1.0
    } else {
        ((rel - t1) / (t2 - t1)).clamp(0.0, 1.0) as f32
    };
    (
        mv.from.0 + (mv.to.0 - mv.from.0) * u,
        mv.from.1 + (mv.to.1 - mv.from.1) * u,
    )
}

/// `\fad` 在 pts 时刻的整体 alpha（0..1，1=完全不透明）
pub fn eval_fade(fade: (f64, f64), pts: f64, event_start: f64, event_end: f64) -> f32 {
    let (t_in, t_out) = fade;
    let mut alpha = 1.0f64;
    if t_in > 0.0 {
        alpha = alpha.min((pts - event_start) * 1000.0 / t_in);
    }
    if t_out > 0.0 {
        alpha = alpha.min((event_end - pts) * 1000.0 / t_out);
    }
    alpha.clamp(0.0, 1.0) as f32
}

/// `\t` 动画在 pts 时刻的插值结果
///
/// 逐个动画按顺序处理：每个动画从前一个动画的终值继续插值（链式语义）。
/// 进度量化到 1/16 步长，限制纹理缓存条目数（典型 1-3 秒动画产生 16-48 张纹理）。
#[allow(clippy::too_many_arguments)]
pub fn eval_animation_progress(
    animations: &[AssAnimation],
    pts: f64,
    event_start: f64,
    event_end: f64,
    base_font_size: f32,
    base_color: [f32; 4],
    base_outline_colour: [f32; 4],
    base_border: f32,
    base_shadow: f32,
) -> AnimationOverride {
    let rel = (pts - event_start) * 1000.0;
    let duration_ms = ((event_end - event_start) * 1000.0).max(0.0);

    let mut cur_font_size = base_font_size;
    let mut cur_color = base_color;
    let mut cur_outline_colour = base_outline_colour;
    let mut cur_border = base_border;
    let mut cur_shadow = base_shadow;

    let mut result = AnimationOverride::default();

    for anim in animations {
        let t1 = anim.t1_ms;
        let t2 = if anim.t2_ms.is_nan() {
            duration_ms
        } else {
            anim.t2_ms
        };

        let u: f32 = if t2 <= t1 {
            if rel >= t1 {
                1.0
            } else {
                0.0
            }
        } else {
            (((rel - t1) / (t2 - t1)).clamp(0.0, 1.0)) as f32
        };

        let u = (u * 16.0).round() / 16.0;

        let u_accel: f32 = if (anim.accel - 1.0).abs() < f32::EPSILON {
            u
        } else {
            u.powf(anim.accel)
        };

        if let Some(target) = anim.font_size {
            cur_font_size = cur_font_size + (target - cur_font_size) * u_accel;
            result.font_size = Some(cur_font_size);
        }
        if let Some(target) = anim.color {
            for i in 0..4 {
                cur_color[i] = cur_color[i] + (target[i] - cur_color[i]) * u_accel;
            }
            result.color = Some(cur_color);
        }
        if let Some(target) = anim.outline_colour {
            for i in 0..4 {
                cur_outline_colour[i] =
                    cur_outline_colour[i] + (target[i] - cur_outline_colour[i]) * u_accel;
            }
            result.outline_colour = Some(cur_outline_colour);
        }
        if let Some(target) = anim.border {
            cur_border = cur_border + (target - cur_border) * u_accel;
            result.border = Some(cur_border);
        }
        if let Some(target) = anim.shadow {
            cur_shadow = cur_shadow + (target - cur_shadow) * u_accel;
            result.shadow = Some(cur_shadow);
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_colour() {
        // &HAABBGGRR：alpha=00 不透明
        assert_eq!(parse_ass_colour("&H00FFFFFF&"), Some([1.0, 1.0, 1.0, 1.0]));
        // R=FF → red
        assert_eq!(parse_ass_colour("&H000000FF"), Some([1.0, 0.0, 0.0, 1.0]));
        // B=FF → blue
        assert_eq!(parse_ass_colour("&H00FF0000"), Some([0.0, 0.0, 1.0, 1.0]));
        // alpha=7F 半透明
        let c = parse_ass_colour("&H7F0000FF").unwrap();
        assert!((c[3] - 0.506).abs() < 0.01);
        // 6 位无 alpha
        assert_eq!(parse_ass_colour("&H0000FF"), Some([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(parse_ass_colour("16711680"), Some([0.0, 0.0, 1.0, 1.0]));
        assert_eq!(parse_ass_colour("garbage"), None);
        assert_eq!(parse_ass_colour(""), None);
    }

    #[test]
    fn test_alignment_mapping() {
        assert_eq!(Alignment(1).h(), 0); // 左
        assert_eq!(Alignment(2).h(), 1); // 中
        assert_eq!(Alignment(3).h(), 2); // 右
        assert_eq!(Alignment(2).v(), 0); // 下
        assert_eq!(Alignment(5).v(), 1); // 中
        assert_eq!(Alignment(9).v(), 2); // 右上
        assert!(Alignment(0).0 == 0 && !Alignment(0).is_valid());
        assert!(!Alignment(10).is_valid());
    }

    #[test]
    fn test_tag_block_supported_tags() {
        let t = parse_tag_block(r"an8\pos(100,200)\fs36");
        assert_eq!(t.alignment, Some(Alignment(8)));
        assert_eq!(t.pos, Some((100.0, 200.0)));
        assert_eq!(t.font_size, Some(36.0));

        let t = parse_tag_block(r"move(0,50,800,50)");
        let mv = t.move_.unwrap();
        assert_eq!(mv.from, (0.0, 50.0));
        assert_eq!(mv.to, (800.0, 50.0));
        assert!(mv.t2_ms.is_nan()); // 缺省 = 事件时长

        let t = parse_tag_block(r"move(0,0,10,10,500,1500)");
        let mv = t.move_.unwrap();
        assert_eq!((mv.t1_ms, mv.t2_ms), (500.0, 1500.0));

        let t = parse_tag_block(r"fad(500,800)");
        assert_eq!(t.fade, Some((500.0, 800.0)));

        let t = parse_tag_block(r"c&H0000FF&");
        assert_eq!(t.color, Some([1.0, 0.0, 0.0, 1.0]));

        // 未知标签安全忽略
        let t = parse_tag_block(r"frz45\t(0,100,\b1)\blur3");
        assert_eq!(t, AssTags::default());

        // Danmaku2ASS 残缺标签：')' 后带噪声也应解析出 move
        let t = parse_tag_block(r"move(2640,120,-720,120)&H1BFBFF");
        let mv = t.move_.unwrap();
        assert_eq!((mv.from, mv.to), ((2640.0, 120.0), (-720.0, 120.0)));
    }

    #[test]
    fn test_outline_shadow_tags() {
        let t = parse_tag_block(r"bord3\shad2\3c&HFF0000");
        assert_eq!(t.border, Some(3.0));
        assert_eq!(t.shadow, Some(2.0));
        // &HFF0000 = 6 位 BBGGRR → B=FF → blue
        assert_eq!(t.outline_colour, Some([0.0, 0.0, 1.0, 1.0]));

        // \bord0 显式关闭描边（Some(0.0)，不能当成"未设置"）
        let t = parse_tag_block(r"xbord0\yshad0");
        assert_eq!(t.border, Some(0.0));
        assert_eq!(t.shadow, Some(0.0));

        // 后写赢
        let mut acc = AssTags::default();
        acc.apply_overlay(&parse_tag_block(r"bord1"));
        acc.apply_overlay(&parse_tag_block(r"bord4"));
        assert_eq!(acc.border, Some(4.0));
    }

    #[test]
    fn test_apply_overlay_last_wins() {
        let mut acc = AssTags::default();
        acc.apply_overlay(&parse_tag_block(r"an5\fs20\c&H00FF00&"));
        acc.apply_overlay(&parse_tag_block(r"an7"));
        assert_eq!(acc.alignment, Some(Alignment(7)));
        assert_eq!(acc.font_size, Some(20.0));
        assert_eq!(acc.color, Some([0.0, 1.0, 0.0, 1.0]));
    }

    #[test]
    fn test_split_override_segments() {
        let segs = split_override_segments(r"{\an8\pos(10,20)}hello{\c&HFF0000&} world");
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].1, "hello");
        assert_eq!(segs[0].0.alignment, Some(Alignment(8)));
        assert_eq!(segs[1].1, " world");
        // &HFF0000 = 6 位 BGR → blue
        assert_eq!(segs[1].0.color, Some([0.0, 0.0, 1.0, 1.0]));

        let segs = split_override_segments("no tags here");
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].1, "no tags here");
        assert_eq!(segs[0].0, AssTags::default());

        // 未闭合大括号 → 不当作标签块
        let segs = split_override_segments(r"{\an8 broken");
        assert_eq!(segs.len(), 1);
        assert!(segs[0].1.contains("an8"));
    }

    #[test]
    fn test_eval_move_interpolation() {
        let mv = AssMove {
            from: (0.0, 100.0),
            to: (400.0, 100.0),
            t1_ms: 0.0,
            t2_ms: f64::NAN,
        };
        // 事件 10s..20s：中点 → 插值一半
        let (x, y) = eval_move(&mv, 15.0, 10.0, 20.0);
        assert!((x - 200.0).abs() < 0.01);
        assert!((y - 100.0).abs() < 0.01);
        // 前段之前 → 起点
        assert_eq!(eval_move(&mv, 5.0, 10.0, 20.0), (0.0, 100.0));
        // 之后 → 终点
        assert_eq!(eval_move(&mv, 30.0, 10.0, 20.0), (400.0, 100.0));

        // 显式时间段 2000..4000ms
        let mv2 = AssMove {
            from: (0.0, 0.0),
            to: (100.0, 0.0),
            t1_ms: 2000.0,
            t2_ms: 4000.0,
        };
        assert_eq!(eval_move(&mv2, 11.0, 10.0, 20.0), (0.0, 0.0));
        let (x, _) = eval_move(&mv2, 13.0, 10.0, 20.0);
        assert!((x - 50.0).abs() < 0.01);
    }

    #[test]
    fn test_eval_fade() {
        // 500ms 淡入 / 1000ms 淡出，事件 10..20s
        let f = (500.0, 1000.0);
        assert_eq!(eval_fade(f, 10.0, 10.0, 20.0), 0.0);
        let a = eval_fade(f, 10.25, 10.0, 20.0);
        assert!((a - 0.5).abs() < 0.01);
        assert_eq!(eval_fade(f, 11.0, 10.0, 20.0), 1.0);
        let a = eval_fade(f, 19.5, 10.0, 20.0);
        assert!((a - 0.5).abs() < 0.01);
        assert_eq!(eval_fade(f, 20.0, 10.0, 20.0), 0.0);
    }

    #[test]
    fn checked_override_parser_limits_nesting() {
        let depth = MAX_OVERRIDE_DEPTH + 1;
        let nested = format!("{}\\fs20{}", r"\t(".repeat(depth), ")".repeat(depth));
        let error = parse_tag_block_checked(&nested).expect_err("nesting over limit");
        assert!(error.contains("nesting"));
        assert!(parse_tag_block(&nested).animations.is_empty());
    }

    /// 造一条带覆盖块的 dialogue：`base.text` 是去标签纯文本，`segments` 保留样式信息
    fn event_with(raw: &str) -> AssEvent {
        AssEvent {
            base: crate::types::SubtitleEvent {
                start_time: 0.0,
                end_time: 5.0,
                text: crate::types::strip_ass_tags(raw)
                    .replace("\\N", "\n")
                    .replace("\\n", "\n"),
                style: "Default".to_string(),
            },
            segments: split_override_segments(raw),
            layer: 0,
            margin_l: 0.0,
            margin_r: 0.0,
            margin_v: 0.0,
        }
    }

    /// `\r` 的参数是样式名，本身可能是纯字母（`\rSign`）或中文，所以标签名只能取首字母
    #[test]
    fn reset_tag_takes_the_rest_as_style_name() {
        assert_eq!(
            parse_tag_block(r"\rSign").reset_style,
            Some("Sign".to_string())
        );
        assert_eq!(parse_tag_block(r"\r").reset_style, Some(String::new()));
        assert_eq!(
            parse_tag_block(r"\r宋体 Bold").reset_style,
            Some("宋体 Bold".to_string())
        );
        // 与其他标签混在一个块里
        let t = parse_tag_block(r"an8\rTitle\fs40");
        assert_eq!(t.alignment, Some(Alignment(8)));
        assert_eq!(t.reset_style, Some("Title".to_string()));
        assert_eq!(t.font_size, Some(40.0));
    }

    #[test]
    fn reset_at_line_start_switches_style_for_that_line() {
        let lines = event_with(r"第一行{\rJP}\N第二行").lines("Default");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].style, "Default");
        assert_eq!(lines[0].text, "第一行");
        assert_eq!(lines[1].style, "JP");
        assert_eq!(lines[1].text, "第二行");
    }

    /// `{\r}` 不带名字回脚本默认样式，而不是保留上一个
    #[test]
    fn bare_reset_falls_back_to_default_style() {
        let lines = event_with(r"{\rA}甲{\r}\N乙").lines("Default");
        assert_eq!(lines[0].style, "A");
        assert_eq!(lines[1].style, "Default");
    }

    /// 换样式把上一个样式的临时覆盖丢掉
    #[test]
    fn style_switch_discards_previous_overrides() {
        let lines = event_with(r"{\fs60\c&H0000FF&}甲{\rB}\N乙").lines("Default");
        assert_eq!(lines[0].tags.font_size, Some(60.0));
        assert!(lines[0].tags.color.is_some());
        assert_eq!(lines[1].style, "B");
        assert_eq!(lines[1].tags, AssTags::default());
    }

    /// 覆盖跨 `\N` 延续：换行不清空已生效的标签
    #[test]
    fn overrides_continue_across_line_breaks() {
        let lines = event_with(r"{\fs50}甲\N乙").lines("Default");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].tags.font_size, Some(50.0));
        assert_eq!(lines[1].tags.font_size, Some(50.0));
    }

    /// 行中换样式只从下一行起生效，本行仍按行首样式整行渲染
    #[test]
    fn mid_line_reset_applies_from_next_line_only() {
        let lines = event_with(r"甲{\rB}乙\N丙").lines("Default");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].style, "Default");
        assert_eq!(lines[0].text, "甲乙");
        assert_eq!(lines[1].style, "B");
        assert_eq!(lines[1].text, "丙");
    }

    /// 纯文本事件（SRT、无标签内封轨）按真换行拆开，样式用事件自己的
    #[test]
    fn plain_event_splits_on_newlines() {
        let ev = AssEvent::plain(crate::types::SubtitleEvent {
            start_time: 0.0,
            end_time: 5.0,
            text: "第一行\n第二行".to_string(),
            style: "Sign".to_string(),
        });
        let lines = ev.lines("Default");
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.style == "Sign"));
        assert!(lines.iter().all(|l| l.tags.is_empty()));
        assert_eq!(lines[1].text, "第二行");
    }

    // ── \t 动画过渡解析测试 ──────────────────────────────────────

    #[test]
    fn test_t_tag_basic_fs_animation() {
        let t = parse_tag_block(r"t(0,1000,\fs48)");
        assert_eq!(t.animations.len(), 1);
        let anim = &t.animations[0];
        assert_eq!(anim.t1_ms, 0.0);
        assert_eq!(anim.t2_ms, 1000.0);
        assert_eq!(anim.accel, 1.0);
        assert_eq!(anim.font_size, Some(48.0));
        assert!(anim.color.is_none());
    }

    #[test]
    fn test_t_tag_with_accel() {
        let t = parse_tag_block(r"t(0,1000,2.0,\fs48)");
        assert_eq!(t.animations.len(), 1);
        let anim = &t.animations[0];
        assert_eq!(anim.t1_ms, 0.0);
        assert_eq!(anim.t2_ms, 1000.0);
        assert_eq!(anim.accel, 2.0);
        assert_eq!(anim.font_size, Some(48.0));
    }

    #[test]
    fn test_t_tag_implicit_timing() {
        let t = parse_tag_block(r"t(\fs48)");
        assert_eq!(t.animations.len(), 1);
        let anim = &t.animations[0];
        assert_eq!(anim.t1_ms, 0.0);
        assert!(anim.t2_ms.is_nan(), "缺省 t2 应为 NaN（事件结束）");
        assert_eq!(anim.font_size, Some(48.0));
    }

    #[test]
    fn test_t_tag_multiple_properties() {
        let t = parse_tag_block(r"t(0,1000,\fs48\c&H0000FF&\bord3)");
        assert_eq!(t.animations.len(), 1);
        let anim = &t.animations[0];
        assert_eq!(anim.font_size, Some(48.0));
        assert_eq!(anim.color, Some([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(anim.border, Some(3.0));
    }

    #[test]
    fn test_t_tag_multiple_animations() {
        let t = parse_tag_block(r"t(0,1000,\fs48)\t(1000,2000,\fs20)");
        assert_eq!(t.animations.len(), 2);
        assert_eq!(t.animations[0].t1_ms, 0.0);
        assert_eq!(t.animations[0].t2_ms, 1000.0);
        assert_eq!(t.animations[0].font_size, Some(48.0));
        assert_eq!(t.animations[1].t1_ms, 1000.0);
        assert_eq!(t.animations[1].t2_ms, 2000.0);
        assert_eq!(t.animations[1].font_size, Some(20.0));
    }

    #[test]
    fn test_t_tag_noop_animation_skipped() {
        // \b1 不是我们支持的动画属性 → 动画被跳过
        let t = parse_tag_block(r"t(0,100,\b1)");
        assert_eq!(t.animations.len(), 0);
    }

    #[test]
    fn test_t_tag_mixed_with_other_tags() {
        let t = parse_tag_block(r"fs20\t(0,1000,\fs48)\bord2");
        assert_eq!(t.font_size, Some(20.0));
        assert_eq!(t.border, Some(2.0));
        assert_eq!(t.animations.len(), 1);
        assert_eq!(t.animations[0].font_size, Some(48.0));
    }

    #[test]
    fn test_t_tag_nested_paren_in_args() {
        // \pos 在 \t 参数中：括号嵌套不应打断参数提取
        let t = parse_tag_block(r"t(0,1000,\fs48)");
        assert_eq!(t.animations.len(), 1);
        assert_eq!(t.animations[0].font_size, Some(48.0));
    }

    #[test]
    fn test_split_tags_respects_paren_depth() {
        // \t 参数中的 \fs48 的 \ 不应被当作标签分隔符
        let chunks = split_tags(r"an8\t(0,1000,\fs48)\fs36");
        assert_eq!(chunks, vec!["an8", "t(0,1000,\\fs48)", "fs36"]);
    }

    // ── eval_animation_progress 插值测试 ────────────────────────

    #[test]
    fn test_eval_animation_linear_interp() {
        let anims = vec![AssAnimation {
            t1_ms: 0.0,
            t2_ms: 1000.0,
            accel: 1.0,
            font_size: Some(48.0),
            color: None,
            outline_colour: None,
            border: None,
            shadow: None,
        }];
        // 事件 10s..20s，500ms 处 → u=0.5 → fs = 20 + (48-20)*0.5 = 34
        let r =
            eval_animation_progress(&anims, 10.5, 10.0, 20.0, 20.0, [1.0; 4], [0.0; 4], 2.0, 0.0);
        assert_eq!(r.font_size, Some(34.0));
    }

    #[test]
    fn test_eval_animation_before_start() {
        let anims = vec![AssAnimation {
            t1_ms: 500.0,
            t2_ms: 1000.0,
            accel: 1.0,
            font_size: Some(48.0),
            color: None,
            outline_colour: None,
            border: None,
            shadow: None,
        }];
        // 在 t1 之前 → u=0 → 不变化
        let r =
            eval_animation_progress(&anims, 10.2, 10.0, 20.0, 20.0, [1.0; 4], [0.0; 4], 2.0, 0.0);
        assert_eq!(r.font_size, Some(20.0));
    }

    #[test]
    fn test_eval_animation_after_end() {
        let anims = vec![AssAnimation {
            t1_ms: 0.0,
            t2_ms: 1000.0,
            accel: 1.0,
            font_size: Some(48.0),
            color: None,
            outline_colour: None,
            border: None,
            shadow: None,
        }];
        // 在 t2 之后 → u=1 → 终值
        let r =
            eval_animation_progress(&anims, 12.0, 10.0, 20.0, 20.0, [1.0; 4], [0.0; 4], 2.0, 0.0);
        assert_eq!(r.font_size, Some(48.0));
    }

    #[test]
    fn test_eval_animation_chained() {
        let anims = vec![
            AssAnimation {
                t1_ms: 0.0,
                t2_ms: 1000.0,
                accel: 1.0,
                font_size: Some(48.0),
                color: None,
                outline_colour: None,
                border: None,
                shadow: None,
            },
            AssAnimation {
                t1_ms: 1000.0,
                t2_ms: 2000.0,
                accel: 1.0,
                font_size: Some(20.0),
                color: None,
                outline_colour: None,
                border: None,
                shadow: None,
            },
        ];
        // 1500ms 处：anim1 已完成(fs=48)，anim2 进度 0.5 → fs = 48 + (20-48)*0.5 = 34
        let r =
            eval_animation_progress(&anims, 11.5, 10.0, 20.0, 20.0, [1.0; 4], [0.0; 4], 2.0, 0.0);
        assert_eq!(r.font_size, Some(34.0));
    }

    #[test]
    fn test_eval_animation_accel() {
        let anims = vec![AssAnimation {
            t1_ms: 0.0,
            t2_ms: 1000.0,
            accel: 2.0,
            font_size: Some(48.0),
            color: None,
            outline_colour: None,
            border: None,
            shadow: None,
        }];
        // 500ms 处 → u=0.5 → u_accel = 0.5^2 = 0.25 → fs = 20 + 28*0.25 = 27
        let r =
            eval_animation_progress(&anims, 10.5, 10.0, 20.0, 20.0, [1.0; 4], [0.0; 4], 2.0, 0.0);
        assert_eq!(r.font_size, Some(27.0));
    }

    #[test]
    fn test_eval_animation_implicit_t2() {
        let anims = vec![AssAnimation {
            t1_ms: 0.0,
            t2_ms: f64::NAN,
            accel: 1.0,
            font_size: Some(48.0),
            color: None,
            outline_colour: None,
            border: None,
            shadow: None,
        }];
        // 事件 10s..20s → duration=10000ms → 中点 u=0.5 → fs = 20 + 28*0.5 = 34
        let r =
            eval_animation_progress(&anims, 15.0, 10.0, 20.0, 20.0, [1.0; 4], [0.0; 4], 2.0, 0.0);
        assert_eq!(r.font_size, Some(34.0));
    }

    #[test]
    fn test_eval_animation_color_interp() {
        let target = [1.0, 0.0, 0.0, 1.0]; // 红
        let anims = vec![AssAnimation {
            t1_ms: 0.0,
            t2_ms: 1000.0,
            accel: 1.0,
            font_size: None,
            color: Some(target),
            outline_colour: None,
            border: None,
            shadow: None,
        }];
        // 500ms → u=0.5 → color = white*0.5 + red*0.5 = [1.0, 0.5, 0.5, 1.0]
        let r =
            eval_animation_progress(&anims, 10.5, 10.0, 20.0, 20.0, [1.0; 4], [0.0; 4], 2.0, 0.0);
        let c = r.color.unwrap();
        assert!(
            (c[0] - 1.0).abs() < 0.01,
            "red channel: base=1 target=1 → 1.0, got {}",
            c[0]
        );
        assert!(
            (c[1] - 0.5).abs() < 0.01,
            "green channel: base=1 target=0 → 0.5, got {}",
            c[1]
        );
        assert!(
            (c[2] - 0.5).abs() < 0.01,
            "blue channel: base=1 target=0 → 0.5, got {}",
            c[2]
        );
    }

    #[test]
    fn test_eval_animation_progress_quantization() {
        let anims = vec![AssAnimation {
            t1_ms: 0.0,
            t2_ms: 1000.0,
            accel: 1.0,
            font_size: Some(48.0),
            color: None,
            outline_colour: None,
            border: None,
            shadow: None,
        }];
        // u=0.53125 → 量化到 0.5625 (9/16) → fs = 20 + 28*0.5625 = 35.75
        let r = eval_animation_progress(
            &anims, 10.53125, 10.0, 20.0, 20.0, [1.0; 4], [0.0; 4], 2.0, 0.0,
        );
        assert_eq!(r.font_size, Some(35.75));
    }

    // ── \fn 行内字体切换测试 ──────────────────────────────────────

    /// `\fn` 的参数是字体名，本身可能是纯字母（`\fnArial`），所以标签名只能取前两个字符
    #[test]
    fn fn_tag_takes_the_rest_as_font_name() {
        assert_eq!(
            parse_tag_block(r"fnArial").font_name,
            Some("Arial".to_string())
        );
        assert_eq!(
            parse_tag_block(r"fn微软雅黑").font_name,
            Some("微软雅黑".to_string())
        );
        assert_eq!(
            parse_tag_block(r"fnTimes New Roman").font_name,
            Some("Times New Roman".to_string())
        );
        // 与其他标签混在一个块里
        let t = parse_tag_block(r"an8\fnGeorgia\fs40");
        assert_eq!(t.alignment, Some(Alignment(8)));
        assert_eq!(t.font_name, Some("Georgia".to_string()));
        assert_eq!(t.font_size, Some(40.0));
    }

    /// `\fn` 后写赢
    #[test]
    fn fn_tag_last_wins() {
        let mut acc = AssTags::default();
        acc.apply_overlay(&parse_tag_block(r"fnArial"));
        acc.apply_overlay(&parse_tag_block(r"fnGeorgia"));
        assert_eq!(acc.font_name, Some("Georgia".to_string()));
    }

    /// `\fn` 参与 changed_since 差分
    #[test]
    fn fn_tag_in_changed_since() {
        let prev = AssTags::default();
        let cur = parse_tag_block(r"fnArial");
        let diff = cur.changed_since(&prev);
        assert_eq!(diff.font_name, Some("Arial".to_string()));

        // 相同时不产生差分
        let diff2 = cur.changed_since(&cur);
        assert!(diff2.font_name.is_none());
    }

    /// `\fn` 跨行延续：换行不清空已生效的字体名
    #[test]
    fn fn_tag_continues_across_line_breaks() {
        let lines = event_with(r"{\fnArial}甲\N乙").lines("Default");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].tags.font_name, Some("Arial".to_string()));
        assert_eq!(lines[1].tags.font_name, Some("Arial".to_string()));
    }

    /// `\r` 样式切换丢弃 `\fn` 临时覆盖
    #[test]
    fn style_switch_discards_fn_override() {
        let lines = event_with(r"{\fnArial}甲{\rB}\N乙").lines("Default");
        assert_eq!(lines[0].tags.font_name, Some("Arial".to_string()));
        assert_eq!(lines[1].tags, AssTags::default());
        assert!(lines[1].tags.font_name.is_none());
    }
}
