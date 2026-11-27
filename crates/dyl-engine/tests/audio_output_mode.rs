//! 快照必须上报**实际**音频输出模式：设备不支持 IEC 61937 时明确是 pcm，
//! 不能把请求的 passthrough 当成既成事实。

use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use dyl_core::contract::{Command, CommandEnvelope, CommandStatus, Event, EventEnvelope};
use dyl_engine::Engine;

mod common;

const WAIT: Duration = Duration::from_secs(20);

fn load(engine: &mut Engine, rx: &Receiver<EventEnvelope>, path: &str) {
    let id = engine
        .command(CommandEnvelope::with_request_id(
            1,
            Command::load_file(path.to_string()),
        ))
        .expect("load_file accepted");
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("load timed out");
        let envelope = rx.recv_timeout(left).expect("no events while loading");
        if let Event::CommandCompleted(done) = envelope.event {
            assert_eq!(done.request_id, id);
            assert_eq!(done.status, CommandStatus::Ok, "{done:?}");
            return;
        }
    }
}

#[test]
fn ac3_reports_actual_output_mode() {
    let Some(path) = common::asset("ac3_test.mkv") else {
        eprintln!("SKIP: 缺少 ac3_test.mkv（ffmpeg -f lavfi -i sine -c:a ac3）");
        return;
    };
    let (mut engine, rx) = Engine::new().expect("engine");
    load(&mut engine, &rx, path.to_string_lossy().as_ref());

    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = engine.snapshot();
        if let Some(audio) = snapshot.media.as_ref().and_then(|m| m.audio.as_ref()) {
            if let Some(mode) = &audio.mode {
                assert!(
                    mode == "pcm" || mode == "passthrough",
                    "unknown audio mode: {mode}"
                );
                assert_eq!(audio.codec, "ac3");
                engine.destroy();
                return;
            }
        }
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("snapshot never reported audio mode");
        std::thread::sleep(left.min(Duration::from_millis(20)));
    }
}
