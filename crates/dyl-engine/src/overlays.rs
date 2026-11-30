//! 字幕/弹幕引擎归 engine 所有：pipeline 只拿字幕引擎做 feed，
//! 输出层通过 `SharedOverlay` 共享同一实例。

use std::sync::Arc;

use dyl_danmaku::{DanmakuConfig, DanmakuEngine, DanmakuItem, PreparedDanmaku};
use dyl_render::{Overlay, SharedOverlay};
use dyl_subtitle::{parser::ParsedSubtitleData, SubtitleConfig, SubtitleEngine};
use parking_lot::Mutex;

use crate::error::EngineError;

/// shell 侧渲染叠加层用的共享引擎句柄。
///
/// 与 engine 是同一实例：加载/开关变化立即对渲染可见，无需换栈。
#[derive(Clone)]
pub struct OverlayHandles {
    pub subtitle: Arc<Mutex<SubtitleEngine>>,
    pub danmaku: Arc<Mutex<DanmakuEngine>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayKind {
    Subtitle,
    Danmaku,
}

pub(crate) enum PreparedOverlay {
    Subtitle(ParsedSubtitleData),
    Danmaku(PreparedDanmaku),
}

pub(crate) struct OverlayEngines {
    pub subtitle: Arc<Mutex<SubtitleEngine>>,
    pub danmaku: Arc<Mutex<DanmakuEngine>>,
}

impl OverlayEngines {
    pub(crate) fn new() -> Self {
        Self {
            subtitle: Arc::new(Mutex::new(SubtitleEngine::new(SubtitleConfig::default()))),
            danmaku: Arc::new(Mutex::new(DanmakuEngine::new(DanmakuConfig::default()))),
        }
    }

    pub(crate) fn install_danmaku_font(&self, font_data: &[u8]) {
        self.danmaku.lock().set_font(font_data.to_vec());
    }

    /// 换文件：字幕与弹幕都回到未加载状态（可见性设置保留）。
    pub(crate) fn reset_for_new_media(&self) {
        {
            let state = self.subtitle.lock().shared_state();
            let mut state = state.lock();
            state.events.clear();
            state.ass_events.clear();
            state.styles.clear();
            state.play_res = (0.0, 0.0);
            state.current_text.clear();
            state.external_source = false;
        }
        // 走 load_items 而不是直接改 state：revision 递增让字形放置缓存一起失效
        self.danmaku.lock().load_items(Vec::new());
        // 内嵌字体属于上一份媒体：换文件时连同字体索引一起清掉。
        self.subtitle.lock().clear_embedded_fonts();
    }

    /// 同一文件重开：外挂字幕保留，内嵌字幕事件清空后由新管线重新喂入。
    pub(crate) fn reset_embedded_subtitle(&self) {
        let state = self.subtitle.lock().shared_state();
        let mut state = state.lock();
        if state.external_source {
            return;
        }
        state.events.clear();
        state.ass_events.clear();
        state.styles.clear();
        state.play_res = (0.0, 0.0);
        state.current_text.clear();
    }

    pub(crate) fn overlays(&self) -> Vec<Box<dyn Overlay>> {
        vec![
            Box::new(SharedOverlay::new(self.subtitle.clone())),
            Box::new(SharedOverlay::new(self.danmaku.clone())),
        ]
    }

    pub(crate) fn handles(&self) -> OverlayHandles {
        OverlayHandles {
            subtitle: self.subtitle.clone(),
            danmaku: self.danmaku.clone(),
        }
    }

    pub(crate) fn set_subtitle_visible(&self, visible: bool) {
        self.subtitle.lock().shared_state().lock().enabled = visible;
    }

    pub(crate) fn set_danmaku_visible(&self, visible: bool) {
        self.danmaku.lock().shared_state().lock().enabled = visible;
    }

    pub(crate) fn set_danmaku_opacity(&self, opacity: u8) {
        self.danmaku.lock().shared_state().lock().opacity = opacity as f32 / 100.0;
    }

    pub(crate) fn prepare_subtitle(path: &str) -> Result<ParsedSubtitleData, EngineError> {
        dyl_subtitle::parse_subtitle_file(path).map_err(EngineError::from)
    }

    pub(crate) fn apply_subtitle(&self, parsed: ParsedSubtitleData) -> usize {
        let count = parsed.events.len();
        self.subtitle.lock().apply_parsed(parsed);
        count
    }

    pub(crate) fn prepare_danmaku(path: &str) -> Result<Vec<DanmakuItem>, EngineError> {
        let items = dyl_danmaku::parse_danmaku_file(path).map_err(EngineError::from)?;
        tracing::info!(
            "DanmakuEngine: prepared {} items from {}",
            items.len(),
            path
        );
        Ok(items)
    }

    pub(crate) fn prepare_danmaku_layout(&self, items: Vec<DanmakuItem>) -> PreparedDanmaku {
        self.danmaku.lock().prepare_items(items)
    }

    pub(crate) fn apply_danmaku(&self, prepared: PreparedDanmaku) -> usize {
        let count = prepared.len();
        self.danmaku.lock().apply_prepared(prepared);
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dyl_engine_overlay_{}_{}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// 空/无法解析的字幕必须报错，且不能把“已加载”置真或清掉旧字幕。
    #[test]
    fn empty_subtitle_is_rejected_and_keeps_previous_events() {
        let dir = temp_dir("empty_subtitle");
        let good = dir.join("good.srt");
        let bad = dir.join("bad.srt");
        std::fs::write(&good, "1\n00:00:01,000 --> 00:00:02,000\nhello\n").expect("write good srt");
        std::fs::write(&bad, "this is not a subtitle file\n").expect("write bad srt");

        let engines = OverlayEngines::new();
        let parsed =
            OverlayEngines::prepare_subtitle(good.to_str().unwrap()).expect("valid srt parses");
        assert_eq!(engines.apply_subtitle(parsed), 1);

        let error = OverlayEngines::prepare_subtitle(bad.to_str().unwrap())
            .expect_err("unparseable subtitle must fail");
        assert_eq!(
            error.code,
            dyl_core::contract::ErrorCode::InvalidArgument,
            "空字幕应是 invalid_argument，实际 {error:?}"
        );
        assert!(
            format!("{error:?}").contains("no timing line"),
            "错误消息应能定位原因：{error:?}"
        );

        let state = engines.subtitle.lock();
        let state = state.shared_state();
        let state = state.lock();
        assert_eq!(state.events.len(), 1, "失败加载不能破坏已加载的字幕");
        assert_eq!(state.events[0].text, "hello");

        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_or_bad_danmaku_is_rejected_and_keeps_previous_items() {
        let dir = temp_dir("bad_danmaku");
        let good = dir.join("good.xml");
        let empty = dir.join("empty.xml");
        let malformed = dir.join("malformed.xml");
        std::fs::write(
            &good,
            r#"<i><d p="1.0,1,25,16777215,0,0,u,0">keep me</d></i>"#,
        )
        .expect("write good xml");
        std::fs::write(&empty, "<i></i>").expect("write empty xml");
        std::fs::write(&malformed, r#"<i><d p="1,1,25">broken</d>"#).expect("write malformed xml");

        let engines = OverlayEngines::new();
        let items = OverlayEngines::prepare_danmaku(good.to_str().unwrap()).expect("valid xml");
        let prepared = engines.prepare_danmaku_layout(items);
        assert_eq!(engines.apply_danmaku(prepared), 1);

        for path in [&empty, &malformed] {
            let error = OverlayEngines::prepare_danmaku(path.to_str().unwrap())
                .expect_err("bad danmaku must fail before apply");
            assert_eq!(
                error.code,
                dyl_core::contract::ErrorCode::InvalidArgument,
                "坏弹幕应是 invalid_argument，实际 {error:?}"
            );
        }

        let engine = engines.danmaku.lock();
        let state = engine.shared_state();
        let state = state.lock();
        assert_eq!(state.items.len(), 1, "失败加载不能破坏已加载的弹幕");
        assert_eq!(state.items[0].text, "keep me");
    }
}
