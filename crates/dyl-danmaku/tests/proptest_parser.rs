//! G-41 属性测试：弹幕解析器面对不可信输入的行为。
//!
//! 与字幕同构的三条性质：任意字节不 panic、`Ok` 结果落在上限内、合法输入不丢数据。
//! B 站 XML 来自网络（弹幕站导出），比本地字幕更容易被构造出畸形输入。

use proptest::prelude::*;

use dyl_danmaku::parse_danmaku;
use dyl_danmaku::parser::{MAX_ITEMS, MAX_TEXT_CHARS};

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: 48,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(config())]

    /// 任意字节喂给 XML / JSON 两个入口都不能 panic。
    #[test]
    fn arbitrary_bytes_never_panic(data in prop::collection::vec(any::<u8>(), 0..2048)) {
        for ext in ["xml", "json"] {
            let Ok(items) = parse_danmaku(&data, ext) else {
                continue;
            };

            prop_assert!(
                items.len() <= MAX_ITEMS,
                "ext={ext} 条目数 {} 超过上限",
                items.len()
            );
            for item in &items {
                prop_assert!(!item.text.trim().is_empty(), "ext={ext} 产出了空文本条目");
                prop_assert!(
                    item.text.chars().count() <= MAX_TEXT_CHARS,
                    "ext={ext} 单条文本超过 {MAX_TEXT_CHARS} 字符"
                );
                // 时间上限由解析器保证在半数 i64 空间内，布局叠加 duration 才不会回绕
                prop_assert!(item.time_ms <= i64::MAX as u64 / 2);
            }
        }
    }

    /// 合法 XML 必须一条不丢，时间/字号/文本原样还原。
    #[test]
    fn generated_xml_keeps_every_item(
        items in prop::collection::vec(
            (0u64..3_600_000u64, 1u32..64u32, "[^<>{}\\n\\r&\"\\s]{1,40}"),
            1..10,
        )
    ) {
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><i>");
        for (time_ms, size, text) in &items {
            xml.push_str(&format!(
                "<d p=\"{}.{:03},1,{},16777215,0,0,0,0\">{}</d>",
                time_ms / 1000,
                time_ms % 1000,
                size,
                text
            ));
        }
        xml.push_str("</i>");

        let parsed = parse_danmaku(xml.as_bytes(), "xml").expect("合法弹幕 XML 必须解析成功");
        prop_assert_eq!(parsed.len(), items.len(), "条目数对不上，输入: {:?}", xml);

        // 解析器会按 time_ms 升序重排，因此不能按下标比；按 (时间, 文本) 排序后
        // 比较两个多重集，同时间的条目顺序差异也算通过。
        let mut expected: Vec<(u64, u32, String)> = items
            .iter()
            .map(|(time_ms, size, text)| (*time_ms, *size, text.clone()))
            .collect();
        expected.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

        let mut actual: Vec<(u64, u32, String)> = parsed
            .iter()
            .map(|item| (item.time_ms, item.font_size, item.text.clone()))
            .collect();
        actual.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

        prop_assert_eq!(actual, expected);
    }
}
