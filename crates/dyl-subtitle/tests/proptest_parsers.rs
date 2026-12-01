//! G-41 属性测试：字幕解析器面对不可信输入的行为。
//!
//! 三条性质，都是“进程不能死、内存不能炸、数据不能悄悄丢”：
//! 1. 任意字节 + 任意扩展名都不 panic —— 外挂字幕来自用户和网络；
//! 2. 任何 `Ok` 的结果都落在声明的资源上限内（事件数、单条文本长度、有限时间）；
//! 3. 合法输入不丢数据 —— 生成的 N 条 SRT 必须解析回 N 条且时间对齐。

use proptest::prelude::*;

use dyl_subtitle::parse_subtitle;
use dyl_subtitle::parser::{MAX_EVENTS, MAX_TEXT_CHARS};

fn config() -> ProptestConfig {
    ProptestConfig {
        // 解析是纯 CPU 逻辑，48 例足够覆盖边界，CI 上也不会跑成几分钟
        cases: 48,
        // 不往仓库里写 regression 文件：这条测试只守住性质，不留具体样本
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// `HH:MM:SS,mmm`
fn srt_time(ms: u32) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    )
}

proptest! {
    #![proptest_config(config())]

    /// 任意字节喂给所有入口都不能 panic；能解析出来的结果必须自洽。
    #[test]
    fn arbitrary_bytes_never_panic(data in prop::collection::vec(any::<u8>(), 0..2048)) {
        for ext in [None, Some("srt"), Some("ass"), Some("ssa"), Some("vtt"), Some("lrc")] {
            let Ok(parsed) = parse_subtitle(&data, ext) else {
                continue;
            };

            prop_assert!(
                parsed.events.len() <= MAX_EVENTS,
                "ext={ext:?} 事件数 {} 超过上限",
                parsed.events.len()
            );
            prop_assert!(parsed.ass_events.len() <= MAX_EVENTS);
            prop_assert!(parsed.play_res.0.is_finite() && parsed.play_res.1.is_finite());

            for event in &parsed.events {
                prop_assert!(
                    event.text.chars().count() <= MAX_TEXT_CHARS,
                    "ext={ext:?} 单条文本超过 {MAX_TEXT_CHARS} 字符"
                );
                prop_assert!(event.start_time.is_finite() && event.end_time.is_finite());
                prop_assert!(
                    event.end_time > event.start_time,
                    "解析产出了非正时长的字幕: {}..{}",
                    event.start_time,
                    event.end_time
                );
            }
        }
    }

    /// 合法 SRT 必须一条不丢、时间不漂。
    #[test]
    fn generated_srt_keeps_every_cue(
        cues in prop::collection::vec(
            (0u32..3_000_000u32, 1u32..30_000u32, "[^<>{}\\n\\r\\s]{1,40}"),
            1..8,
        )
    ) {
        let mut text = String::new();
        for (index, (start, duration, body)) in cues.iter().enumerate() {
            text.push_str(&format!(
                "{}\n{} --> {}\n{}\n\n",
                index + 1,
                srt_time(*start),
                srt_time(start + duration),
                body
            ));
        }

        let parsed = parse_subtitle(text.as_bytes(), Some("srt")).expect("合法 SRT 必须解析成功");
        prop_assert_eq!(
            parsed.events.len(),
            cues.len(),
            "SRT 条数对不上，输入: {:?}",
            text
        );

        for (event, (start, _, _)) in parsed.events.iter().zip(cues.iter()) {
            let expected = f64::from(*start) / 1000.0;
            prop_assert!(
                (event.start_time - expected).abs() < 0.002,
                "起始时间漂了: 期望 {expected}，实际 {}",
                event.start_time
            );
        }
    }
}
