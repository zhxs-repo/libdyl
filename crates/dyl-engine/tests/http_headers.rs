//! `load_file` 的 HTTP 请求头/代理回归（ABI 0.9.0）。
//!
//! 用进程内的最小 HTTP 服务器验证三件会静默退化的事：
//! - 头真的进了请求（`Referer` 缺失时服务器返回 403，加载必须失败）；
//! - 头在重开管线后仍在（`set_decode_mode` 会带着同一份头重新 open，不能丢）；
//! - 坏头在同步校验阶段就被拒绝（CRLF 注入、非法头名、代理缺端口），
//!   既不发请求也不产生事件。
//!
//! 服务器只实现 GET/HEAD 与单区间 Range，够 FFmpeg 的 http 协议打开与 seek。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use dyl_core::contract::{
    Command, CommandEnvelope, CommandOp, CommandStatus, DecodeMode, ErrorCode, Event, EventEnvelope,
};
use dyl_engine::Engine;

const WAIT: Duration = Duration::from_secs(20);
/// 服务器要求的 Referer；只有带这个值的请求才算通过
const REQUIRED_REFERER: &str = "https://example.com/player";

mod common;

fn asset_path() -> Option<PathBuf> {
    common::asset("test_video.mp4")
}

fn drain_until_completed(
    rx: &Receiver<EventEnvelope>,
    request_id: u64,
    op: CommandOp,
) -> (CommandStatus, Vec<Event>) {
    let deadline = Instant::now() + WAIT;
    let mut events = Vec::new();
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for command_completed");
        let envelope = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("event channel closed before request {request_id}"));
        if let Event::CommandCompleted(completed) = &envelope.event {
            if completed.request_id == request_id {
                assert_eq!(completed.op, op);
                return (completed.status, events);
            }
        }
        events.push(envelope.event);
    }
}

/// 一次被服务器看到的请求，用于断言头确实发出、且重开后又发了一次。
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    referer: Option<String>,
    user_agent: Option<String>,
}

struct TestServer {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl TestServer {
    /// `body` 是 `/open` 与 `/gated` 共同提供的字节；`/gated` 额外要求 Referer。
    fn start(body: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let recorder = recorder.clone();
                let body = body.clone();
                std::thread::spawn(move || {
                    let _ = handle(stream, &body, &recorder);
                });
            }
        });

        Self {
            base: format!("http://{addr}"),
            seen,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn handle(mut stream: TcpStream, body: &[u8], seen: &Arc<Mutex<Vec<Seen>>>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    seen.lock().unwrap().push(Seen {
        path: path.clone(),
        referer: headers.get("referer").cloned(),
        user_agent: headers.get("user-agent").cloned(),
    });

    let gated = path.starts_with("/gated");
    if gated && headers.get("referer").map(String::as_str) != Some(REQUIRED_REFERER) {
        let message = b"missing referer";
        write!(
            stream,
            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            message.len()
        )?;
        stream.write_all(message)?;
        return stream.flush();
    }

    // 单区间 Range：FFmpeg 的 seek 依赖 206 + Content-Range
    let (status, payload, extra) = match headers.get("range") {
        Some(range) => match parse_range(range, body.len() as u64) {
            Some((start, end)) => (
                "206 Partial Content",
                &body[start as usize..=end as usize],
                format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()),
            ),
            None => ("416 Range Not Satisfiable", &body[..0], String::new()),
        },
        None => ("200 OK", body, String::new()),
    };

    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n{extra}Connection: close\r\n\r\n",
        payload.len()
    )?;
    if method != "HEAD" {
        stream.write_all(payload)?;
    }
    stream.flush()
}

fn parse_range(value: &str, len: u64) -> Option<(u64, u64)> {
    let spec = value.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    if start >= len {
        return None;
    }
    let end = if end.trim().is_empty() {
        len - 1
    } else {
        end.trim().parse::<u64>().ok()?.min(len - 1)
    };
    Some((start, end))
}

fn make_engine() -> (Engine, Receiver<EventEnvelope>) {
    let (engine, rx) = Engine::new().expect("engine must start");
    (engine, rx)
}

#[test]
fn gated_source_fails_without_headers() {
    let Some(asset) = asset_path() else {
        eprintln!("SKIP: test_video.mp4 不存在");
        return;
    };
    let server = TestServer::start(std::fs::read(&asset).unwrap());
    let (mut engine, rx) = make_engine();

    engine
        .command(CommandEnvelope::with_request_id(
            1,
            Command::load_file(server.url("/gated")),
        ))
        .expect("command accepted");
    let (status, _) = drain_until_completed(&rx, 1, CommandOp::LoadFile);
    assert_eq!(
        status,
        CommandStatus::Error,
        "没有 Referer 时服务器返回 403，加载必须失败而不是静默成功"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "只应发生一次请求：403 之后不该无限重试");
    assert_eq!(requests[0].path, "/gated");
    engine.destroy();
}

#[test]
fn headers_are_sent_and_survive_a_pipeline_reopen() {
    let Some(asset) = asset_path() else {
        eprintln!("SKIP: test_video.mp4 不存在");
        return;
    };
    let server = TestServer::start(std::fs::read(&asset).unwrap());
    let (mut engine, rx) = make_engine();

    let mut headers = std::collections::BTreeMap::new();
    headers.insert("Referer".to_string(), REQUIRED_REFERER.to_string());
    headers.insert("User-Agent".to_string(), "dyl-test/1.0".to_string());
    engine
        .command(CommandEnvelope::with_request_id(
            1,
            Command::load_file_with(server.url("/gated"), Some(headers), None),
        ))
        .expect("command accepted");
    let (status, _) = drain_until_completed(&rx, 1, CommandOp::LoadFile);
    assert_eq!(status, CommandStatus::Ok, "带 Referer 的加载应当成功");
    assert!(
        engine.snapshot().media.is_some(),
        "加载成功后快照应有 media"
    );

    // 切解码方式会重开管线（新 demuxer 重新 open 同一个 URL）；头必须还在，
    // 否则这里会拿到一个 403 的 demux 错误。
    engine
        .command(CommandEnvelope::with_request_id(
            2,
            Command::SetDecodeMode {
                mode: DecodeMode::Software,
            },
        ))
        .expect("command accepted");
    let (status, _) = drain_until_completed(&rx, 2, CommandOp::SetDecodeMode);
    assert_eq!(status, CommandStatus::Ok, "重开管线必须复用同一份请求头");

    let requests = server.requests();
    assert!(
        requests.len() >= 2,
        "重开应当再请求一次，实际 {} 次",
        requests.len()
    );
    for seen in &requests {
        assert_eq!(seen.path, "/gated", "只应请求受控路径：{seen:?}");
        assert_eq!(
            seen.referer.as_deref(),
            Some(REQUIRED_REFERER),
            "每次请求都要带 Referer：{seen:?}"
        );
        assert_eq!(
            seen.user_agent.as_deref(),
            Some("dyl-test/1.0"),
            "User-Agent 不能被 FFmpeg 默认值覆盖：{seen:?}"
        );
    }
    engine.destroy();
}

#[test]
fn invalid_headers_are_rejected_synchronously() {
    let (mut engine, rx) = make_engine();

    let mut injected = std::collections::BTreeMap::new();
    injected.insert("X-Test".to_string(), "a\r\nX-Evil: 1".to_string());
    let mut bad_name = std::collections::BTreeMap::new();
    bad_name.insert("Bad Name".to_string(), "v".to_string());

    let cases: Vec<(&str, Command)> = vec![
        (
            "CRLF 注入",
            Command::load_file_with("http://127.0.0.1:9/a.mp4", Some(injected), None),
        ),
        (
            "非法头名",
            Command::load_file_with("http://127.0.0.1:9/a.mp4", Some(bad_name), None),
        ),
        (
            "代理缺端口",
            Command::load_file_with(
                "http://127.0.0.1:9/a.mp4",
                None,
                Some("http://proxy".to_string()),
            ),
        ),
        (
            "代理协议不对",
            Command::load_file_with(
                "http://127.0.0.1:9/a.mp4",
                None,
                Some("socks5://127.0.0.1:1080".to_string()),
            ),
        ),
        (
            "本地路径带头",
            Command::load_file_with(
                "local.mp4",
                Some([("Referer".to_string(), REQUIRED_REFERER.to_string())].into()),
                None,
            ),
        ),
    ];

    for (index, (label, command)) in cases.into_iter().enumerate() {
        let error = engine
            .command(CommandEnvelope::with_request_id(10 + index as u64, command))
            .expect_err(label);
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{label}: {error}");
    }

    assert!(
        rx.try_recv().is_err(),
        "同步拒绝不应产生任何事件（包括 load 失败）"
    );
    engine.destroy();
}
