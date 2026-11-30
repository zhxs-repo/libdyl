//! 会话管理 — 每个 Session 持有一个独立的 Engine 实例

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{after, select, unbounded, Receiver, Sender, TryRecvError};
use dyl_core::contract::{Command, CommandEnvelope, Event, EventEnvelope, SCHEMA_VERSION};
use dyl_engine::{ControlDiag, Engine};
use parking_lot::{Condvar, Mutex, MutexGuard};
use serde::Serialize;
use serde_json::Value;

use crate::trace_buffer;

const MAX_SESSIONS: usize = 8;
const MAX_EVENTS_PER_DRAIN: usize = 100;
const MAX_WAIT_MS: u64 = 30_000;
const EVENT_CONSUMER_BUSY: &str = "event stream already has an active consumer";

#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    senders: Mutex<Vec<Sender<()>>>,
}

/// 可唤醒阻塞事件等待的取消信号，用于取消 `spawn_blocking` 工具调用。
#[derive(Clone, Default)]
pub struct CancellationToken {
    state: Arc<CancelState>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::Release);
        let senders = std::mem::take(&mut *self.state.senders.lock());
        for sender in senders {
            let _ = sender.send(());
        }
    }

    pub fn cancel_on_drop(self) -> CancelOnDrop {
        CancelOnDrop { token: self }
    }

    fn subscribe(&self) -> Receiver<()> {
        let (sender, receiver) = unbounded();
        let mut senders = self.state.senders.lock();
        if self.is_cancelled() {
            let _ = sender.send(());
        } else {
            senders.push(sender);
        }
        receiver
    }
}

/// Drop 时发出取消信号；调用方 future 被丢弃时也会触发。
pub struct CancelOnDrop {
    token: CancellationToken,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

struct ConsumerState {
    active: bool,
    closed: bool,
}

pub struct Session {
    engine: Mutex<Engine>,
    trace_id: u64,
    pub trace_buffer: Arc<trace_buffer::TraceBuffer>,
    events: Mutex<Receiver<EventEnvelope>>,
    consumer: Mutex<ConsumerState>,
    consumer_done: Condvar,
    close_tx: Sender<()>,
    close_rx: Receiver<()>,
}

struct EventConsumer<'a> {
    session: &'a Session,
    events: Option<MutexGuard<'a, Receiver<EventEnvelope>>>,
}

impl<'a> EventConsumer<'a> {
    fn events(&self) -> &Receiver<EventEnvelope> {
        self.events.as_ref().expect("event receiver guard is held")
    }
}

impl Drop for EventConsumer<'_> {
    fn drop(&mut self) {
        // 先释放事件锁，再告知 destroy 已无消费者，避免与后续接收竞争。
        drop(self.events.take());
        let mut state = self.session.consumer.lock();
        state.active = false;
        self.session.consumer_done.notify_one();
    }
}

impl Session {
    fn new(
        engine: Engine,
        events: Receiver<EventEnvelope>,
        trace_buffer: Arc<trace_buffer::TraceBuffer>,
    ) -> Self {
        let trace_id = engine.trace_id();
        let (close_tx, close_rx) = unbounded();
        Self {
            engine: Mutex::new(engine),
            trace_id,
            trace_buffer,
            events: Mutex::new(events),
            consumer: Mutex::new(ConsumerState {
                active: false,
                closed: false,
            }),
            consumer_done: Condvar::new(),
            close_tx,
            close_rx,
        }
    }

    /// 供 pipeline、renderer 或宿主线程在自己的闭包入口显式安装日志路由。
    pub fn trace_scope(&self) -> trace_buffer::TraceScope {
        trace_buffer::route_current_thread(self.trace_id)
    }

    fn acquire_consumer(&self) -> Result<EventConsumer<'_>, String> {
        let mut state = self.consumer.lock();
        if state.closed {
            return Err("session is closed".to_string());
        }
        if state.active {
            return Err(EVENT_CONSUMER_BUSY.to_string());
        }
        state.active = true;
        drop(state);

        Ok(EventConsumer {
            session: self,
            events: Some(self.events.lock()),
        })
    }

    fn close(&self) {
        let mut state = self.consumer.lock();
        if state.closed {
            return;
        }
        state.closed = true;
        drop(state);
        let _ = self.close_tx.send(());
    }

    fn wait_for_consumers(&self) {
        let mut state = self.consumer.lock();
        while state.active {
            self.consumer_done.wait(&mut state);
        }
    }

    fn is_closed(&self) -> bool {
        self.consumer.lock().closed
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub state: String,
    pub source: Option<String>,
    pub position_ms: u64,
    pub duration_ms: u64,
}

pub struct SessionManager {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    next_id: Mutex<u64>,
    create_lock: Mutex<()>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            next_id: Mutex::new(1),
            create_lock: Mutex::new(()),
        }
    }

    pub fn create(&self, source: &str) -> Result<serde_json::Value, String> {
        let _create_guard = self.create_lock.lock();
        let count = self.sessions.lock().len();
        if count >= MAX_SESSIONS {
            return Err(format!(
                "session limit reached ({MAX_SESSIONS}); destroy an existing session first"
            ));
        }

        let (engine, events) = Engine::new().map_err(|e| format!("engine create: {e}"))?;
        let trace_id = engine.trace_id();
        let trace_buffer = Arc::new(trace_buffer::TraceBuffer::new(1024));
        trace_buffer::install(trace_buffer.clone(), trace_id);

        let envelope = CommandEnvelope {
            schema: SCHEMA_VERSION,
            request_id: None,
            command: Command::load_file(source.to_string()),
        };
        let load_request_id =
            match trace_buffer::with_trace_id(trace_id, || engine.command(envelope)) {
                Ok(request_id) => request_id,
                Err(e) => {
                    trace_buffer::uninstall(trace_id);
                    return Err(format!("load_file: {e}"));
                }
            };

        let id = {
            let mut next = self.next_id.lock();
            let v = *next;
            *next += 1;
            format!("sess-{v}")
        };

        let session = Arc::new(Session::new(engine, events, trace_buffer));

        let snap = trace_buffer::with_trace_id(trace_id, || session.engine.lock().snapshot());

        self.sessions.lock().insert(id.clone(), session);

        Ok(serde_json::json!({
            "session_id": id,
            "state": format!("{:?}", snap.state),
            "source": snap.source,
            "load_request_id": load_request_id,
            "note": "Loading is asynchronous. Call dyl_wait_event with request_id=load_request_id and event_type=command_completed."
        }))
    }

    pub fn command(&self, id: &str, command: Command) -> Result<u64, String> {
        let session = {
            let sessions = self.sessions.lock();
            sessions
                .get(id)
                .cloned()
                .ok_or_else(|| format!("session {id} not found"))?
        };
        let envelope = CommandEnvelope {
            schema: SCHEMA_VERSION,
            request_id: None,
            command,
        };
        let engine = session.engine.lock();
        trace_buffer::with_trace_id(session.trace_id, || engine.command(envelope))
            .map_err(|e| format!("command: {e}"))
    }

    pub fn snapshot(&self, id: &str) -> Result<serde_json::Value, String> {
        let session = {
            let sessions = self.sessions.lock();
            sessions
                .get(id)
                .cloned()
                .ok_or_else(|| format!("session {id} not found"))?
        };
        let snap =
            trace_buffer::with_trace_id(session.trace_id, || session.engine.lock().snapshot());
        serde_json::to_value(snap.as_ref()).map_err(|e| format!("snapshot serialize: {e}"))
    }

    pub fn inspect(&self, id: &str) -> Result<ControlDiag, String> {
        let session = {
            let sessions = self.sessions.lock();
            sessions
                .get(id)
                .cloned()
                .ok_or_else(|| format!("session {id} not found"))?
        };
        let engine = session.engine.lock();
        trace_buffer::with_trace_id(session.trace_id, || engine.inspect())
            .map_err(|e| format!("inspect: {e}"))
    }

    pub fn drain_events(&self, id: &str) -> Result<Vec<serde_json::Value>, String> {
        let session = {
            let sessions = self.sessions.lock();
            sessions
                .get(id)
                .cloned()
                .ok_or_else(|| format!("session {id} not found"))?
        };
        let consumer = session.acquire_consumer()?;
        let mut batch = EventBatch::default();
        loop {
            if consumer.session.is_closed() {
                break;
            }
            match consumer.events().try_recv() {
                Ok(event) => batch.push(event)?,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
            if batch.ordinary_len() >= MAX_EVENTS_PER_DRAIN {
                break;
            }
        }
        batch.finish()
    }

    pub fn wait_events(
        &self,
        id: &str,
        timeout_ms: u64,
        event_type: Option<&str>,
        request_id: Option<u64>,
    ) -> Result<serde_json::Value, String> {
        self.wait_events_inner(id, timeout_ms, event_type, request_id, None)
    }

    pub fn wait_events_with_cancellation(
        &self,
        id: &str,
        timeout_ms: u64,
        event_type: Option<&str>,
        request_id: Option<u64>,
        cancellation: Option<&CancellationToken>,
    ) -> Result<serde_json::Value, String> {
        self.wait_events_inner(id, timeout_ms, event_type, request_id, cancellation)
    }

    fn wait_events_inner(
        &self,
        id: &str,
        timeout_ms: u64,
        event_type: Option<&str>,
        request_id: Option<u64>,
        cancellation: Option<&CancellationToken>,
    ) -> Result<serde_json::Value, String> {
        if timeout_ms > MAX_WAIT_MS {
            return Err(format!("timeout_ms must be <= {MAX_WAIT_MS}"));
        }
        if let Some(event_type) = event_type {
            if !is_known_event_type(event_type) {
                return Err(format!("unknown event_type: {event_type}"));
            }
        }
        if request_id == Some(0) {
            return Err("request_id must be positive".to_string());
        }

        let session = {
            let sessions = self.sessions.lock();
            sessions
                .get(id)
                .cloned()
                .ok_or_else(|| format!("session {id} not found"))?
        };
        let consumer = session.acquire_consumer()?;
        let events = consumer.events();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let (_never_cancel_tx, cancel_rx) = unbounded();
        let cancel_rx = cancellation
            .map(|token| token.subscribe())
            .unwrap_or(cancel_rx);
        let mut batch = EventBatch::default();
        let mut matched = false;
        let mut timed_out = false;
        let mut limit_reached = false;
        let mut cancelled = false;
        let mut disconnected = false;

        loop {
            if session.is_closed() || cancellation.is_some_and(|token| token.is_cancelled()) {
                cancelled = true;
                break;
            }

            // 先取走已排队事件，避免 timeout_ms=0 时丢弃立即可用的事件。
            match events.try_recv() {
                Ok(event) => {
                    matched = record_wait_event(&mut batch, event, event_type, request_id)?;
                    limit_reached = batch.ordinary_len() >= MAX_EVENTS_PER_DRAIN;
                    if matched || limit_reached {
                        break;
                    }
                    continue;
                }
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
                Err(TryRecvError::Empty) => {}
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                break;
            }
            let timeout_rx = after(remaining);
            select! {
                recv(*events) -> message => match message {
                    Ok(event) => {
                        matched = record_wait_event(&mut batch, event, event_type, request_id)?;
                        limit_reached = batch.ordinary_len() >= MAX_EVENTS_PER_DRAIN;
                    }
                    Err(crossbeam_channel::RecvError) => disconnected = true,
                },
                recv(session.close_rx) -> _ => cancelled = true,
                recv(cancel_rx) -> _ => cancelled = true,
                recv(timeout_rx) -> _ => timed_out = true,
            }
            if matched || limit_reached || timed_out || cancelled || disconnected {
                break;
            }
        }

        Ok(serde_json::json!({
            "events": batch.finish()?,
            "matched": matched,
            "timed_out": timed_out,
            "limit_reached": limit_reached,
            "cancelled": cancelled,
            "disconnected": disconnected,
        }))
    }

    pub fn drain_trace(&self, id: &str, min_level: &str) -> Result<Vec<serde_json::Value>, String> {
        let session = {
            let sessions = self.sessions.lock();
            sessions
                .get(id)
                .cloned()
                .ok_or_else(|| format!("session {id} not found"))?
        };
        Ok(session.trace_buffer.drain(min_level))
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        self.sessions
            .lock()
            .iter()
            .map(|(id, session)| {
                let snap = trace_buffer::with_trace_id(session.trace_id, || {
                    session.engine.lock().snapshot()
                });
                SessionInfo {
                    session_id: id.clone(),
                    state: format!("{:?}", snap.state),
                    source: snap.source.clone(),
                    position_ms: snap.position_ms,
                    duration_ms: snap.duration_ms,
                }
            })
            .collect()
    }

    pub fn destroy(&self, id: &str) -> Result<(), String> {
        let session = {
            let mut sessions = self.sessions.lock();
            sessions
                .remove(id)
                .ok_or_else(|| format!("session {id} not found"))?
        };
        shutdown_session(&session);
        Ok(())
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        let sessions = std::mem::take(&mut *self.sessions.lock());
        for session in sessions.into_values() {
            shutdown_session(&session);
        }
    }
}

fn shutdown_session(session: &Session) {
    session.close();
    session.wait_for_consumers();
    trace_buffer::uninstall(session.trace_id);
    session.engine.lock().destroy();
}

#[derive(Default)]
struct EventBatch {
    out: Vec<Value>,
    pending_position: Option<EventEnvelope>,
    ordinary_len: usize,
}

impl EventBatch {
    fn push(&mut self, event: EventEnvelope) -> Result<(), String> {
        if position_ms(&event.event).is_some() {
            // 只合并连续的位置事件；遇到其他事件时先把最后一条位置按原顺序写出。
            self.pending_position = Some(event);
            return Ok(());
        }
        self.flush_position()?;
        self.out.push(serialize_event(event)?);
        self.ordinary_len += 1;
        Ok(())
    }

    fn flush_position(&mut self) -> Result<(), String> {
        if let Some(event) = self.pending_position.take() {
            self.out.push(serialize_event(event)?);
        }
        Ok(())
    }

    fn ordinary_len(&self) -> usize {
        self.ordinary_len
    }

    fn finish(mut self) -> Result<Vec<Value>, String> {
        self.flush_position()?;
        Ok(self.out)
    }
}

fn serialize_event(event: EventEnvelope) -> Result<Value, String> {
    serde_json::to_value(&event).map_err(|e| format!("event serialize: {e}"))
}

fn record_wait_event(
    batch: &mut EventBatch,
    event: EventEnvelope,
    event_type: Option<&str>,
    request_id: Option<u64>,
) -> Result<bool, String> {
    let matched = event_matches(&event.event, event_type, request_id);
    batch.push(event)?;
    Ok(matched)
}

fn event_matches(event: &Event, event_type: Option<&str>, request_id: Option<u64>) -> bool {
    let type_matches = event_type
        .map(|wanted| event_type_name(event) == wanted)
        .unwrap_or(true);
    if !type_matches {
        return false;
    }
    match request_id {
        None => true,
        Some(wanted) => match event {
            // 仅给 request_id 时视为等待命令终态；FileLoaded/SeekCompleted 只是中间事件。
            Event::CommandCompleted(_) => event_request_id(event) == Some(wanted),
            Event::FileLoaded(_) | Event::SeekCompleted(_) => event_type.is_some(),
            _ => false,
        },
    }
}

fn position_ms(event: &Event) -> Option<u64> {
    match event {
        Event::PositionChanged(position) => Some(position.position_ms),
        _ => None,
    }
}

fn event_request_id(event: &Event) -> Option<u64> {
    match event {
        Event::FileLoaded(event) => Some(event.request_id),
        Event::SeekCompleted(event) => Some(event.request_id),
        Event::CommandCompleted(event) => Some(event.request_id),
        _ => None,
    }
}

fn event_type_name(event: &Event) -> &'static str {
    match event {
        Event::StateChanged(_) => "state_changed",
        Event::FileLoaded(_) => "file_loaded",
        Event::SeekCompleted(_) => "seek_completed",
        Event::SettingsChanged(_) => "settings_changed",
        Event::PositionChanged(_) => "position_changed",
        Event::SurfaceAttached(_) => "surface_attached",
        Event::SurfaceDetached(_) => "surface_detached",
        Event::SurfaceResized(_) => "surface_resized",
        Event::CommandCompleted(_) => "command_completed",
        Event::Warning(_) => "warning",
        Event::Error(_) => "error",
    }
}

fn is_known_event_type(event_type: &str) -> bool {
    matches!(
        event_type,
        "state_changed"
            | "file_loaded"
            | "seek_completed"
            | "settings_changed"
            | "position_changed"
            | "surface_attached"
            | "surface_detached"
            | "surface_resized"
            | "command_completed"
            | "warning"
            | "error"
    )
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dyl_core::contract::{
        CommandCompleted, CommandOp, CommandStatus, ErrorCode, ErrorEvent, FileLoaded, MediaInfo,
        PlayerState, SeekCompleted, SeekMode, StateChangeReason, StateChanged,
    };
    use std::thread;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::Registry;

    const TEST_ID: &str = "sess-test";

    fn test_manager() -> (Arc<SessionManager>, Arc<Session>, Sender<EventEnvelope>) {
        let (engine, engine_events) = Engine::new().unwrap();
        drop(engine_events);
        let trace_buffer = Arc::new(trace_buffer::TraceBuffer::new(32));
        trace_buffer::install(trace_buffer.clone(), engine.trace_id());
        let (event_tx, event_rx) = unbounded();
        let session = Arc::new(Session::new(engine, event_rx, trace_buffer));
        let manager = Arc::new(SessionManager::new());
        manager
            .sessions
            .lock()
            .insert(TEST_ID.into(), session.clone());
        (manager, session, event_tx)
    }

    fn envelope(seq: u64, event: Event) -> EventEnvelope {
        EventEnvelope {
            schema: SCHEMA_VERSION,
            seq,
            event,
        }
    }

    fn position(seq: u64, position_ms: u64) -> EventEnvelope {
        envelope(
            seq,
            Event::PositionChanged(dyl_core::contract::PositionChanged { position_ms }),
        )
    }

    fn completed(seq: u64, request_id: u64, status: CommandStatus) -> EventEnvelope {
        envelope(
            seq,
            Event::CommandCompleted(CommandCompleted {
                request_id,
                op: CommandOp::LoadFile,
                status,
                error: None,
                result: None,
            }),
        )
    }

    fn file_loaded(seq: u64, request_id: u64) -> EventEnvelope {
        envelope(
            seq,
            Event::FileLoaded(FileLoaded {
                request_id,
                source: "test".into(),
                duration_ms: 1000,
                media: MediaInfo {
                    video: None,
                    audio: None,
                    tracks: Vec::new(),
                },
            }),
        )
    }

    fn seek_completed(seq: u64, request_id: u64) -> EventEnvelope {
        envelope(
            seq,
            Event::SeekCompleted(SeekCompleted {
                request_id,
                from_ms: 0,
                to_ms: 500,
                actual_ms: 500,
                mode: SeekMode::Exact,
            }),
        )
    }

    fn state_changed(seq: u64) -> EventEnvelope {
        envelope(
            seq,
            Event::StateChanged(StateChanged {
                from: PlayerState::Idle,
                to: PlayerState::Loading,
                reason: StateChangeReason::Load,
            }),
        )
    }

    fn wait_for_active(session: &Session) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if session.consumer.lock().active {
                return;
            }
            thread::yield_now();
        }
        panic!("event consumer did not become active");
    }

    fn event_types(value: &Value) -> Vec<&str> {
        value["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn position_event_uses_contract_shape() {
        let event = position(17, 1234);
        assert_eq!(position_ms(&event.event), Some(1234));
        assert_eq!(event_type_name(&event.event), "position_changed");

        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["seq"], 17);
        assert_eq!(value["type"], "position_changed");
        assert_eq!(value["data"]["position_ms"], 1234);
    }

    #[test]
    fn drain_coalesces_only_consecutive_positions_in_seq_order() {
        let (manager, _session, tx) = test_manager();
        tx.send(position(1, 10)).unwrap();
        tx.send(position(2, 20)).unwrap();
        tx.send(state_changed(3)).unwrap();
        tx.send(position(4, 30)).unwrap();
        tx.send(position(5, 40)).unwrap();

        let events = manager.drain_events(TEST_ID).unwrap();
        let seqs: Vec<u64> = events
            .iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![2, 3, 5]);
        assert_eq!(events[0]["type"], "position_changed");
        assert_eq!(events[0]["data"]["position_ms"], 20);
        assert_eq!(events[1]["type"], "state_changed");
        assert_eq!(events[2]["data"]["position_ms"], 40);
    }

    #[test]
    fn wait_flushes_pending_position_before_matching_terminal_event() {
        let (manager, _session, tx) = test_manager();
        tx.send(position(1, 10)).unwrap();
        tx.send(position(2, 20)).unwrap();
        tx.send(completed(3, 77, CommandStatus::Ok)).unwrap();

        let result = manager
            .wait_events(TEST_ID, 1000, Some("command_completed"), Some(77))
            .unwrap();
        assert_eq!(result["matched"], true);
        let seqs: Vec<u64> = result["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![2, 3]);
        assert_eq!(
            event_types(&result),
            vec!["position_changed", "command_completed"]
        );
    }

    #[test]
    fn request_id_wait_ignores_nonterminal_file_and_seek_events() {
        let (manager, _session, tx) = test_manager();
        tx.send(file_loaded(1, 77)).unwrap();
        tx.send(seek_completed(2, 77)).unwrap();
        tx.send(completed(3, 78, CommandStatus::Ok)).unwrap();
        tx.send(completed(4, 77, CommandStatus::Error)).unwrap();

        let result = manager.wait_events(TEST_ID, 1000, None, Some(77)).unwrap();
        assert_eq!(result["matched"], true);
        assert_eq!(
            event_types(&result),
            vec![
                "file_loaded",
                "seek_completed",
                "command_completed",
                "command_completed"
            ]
        );
        assert_eq!(result["events"][3]["data"]["request_id"], 77);
        assert_eq!(result["events"][3]["data"]["status"], "error");
    }

    #[test]
    fn zero_timeout_still_checks_queued_terminal_event() {
        let (manager, _session, tx) = test_manager();
        tx.send(file_loaded(1, 77)).unwrap();
        tx.send(completed(2, 77, CommandStatus::Ok)).unwrap();

        let result = manager.wait_events(TEST_ID, 0, None, Some(77)).unwrap();
        assert_eq!(result["matched"], true);
        assert_eq!(result["timed_out"], false);
        assert_eq!(
            event_types(&result),
            vec!["file_loaded", "command_completed"]
        );
    }

    #[test]
    fn explicit_file_loaded_filter_still_matches_request_id() {
        let (manager, _session, tx) = test_manager();
        tx.send(file_loaded(1, 77)).unwrap();
        tx.send(completed(2, 77, CommandStatus::Ok)).unwrap();

        let result = manager
            .wait_events(TEST_ID, 1000, Some("file_loaded"), Some(77))
            .unwrap();
        assert_eq!(result["matched"], true);
        assert_eq!(event_types(&result), vec!["file_loaded"]);
        let remaining = manager.drain_events(TEST_ID).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["type"], "command_completed");
    }

    #[test]
    fn concurrent_wait_and_drain_are_rejected() {
        let (manager, session, tx) = test_manager();
        let waiter_manager = manager.clone();
        let waiter = thread::spawn(move || {
            waiter_manager.wait_events(TEST_ID, 30_000, Some("command_completed"), Some(77))
        });
        wait_for_active(&session);

        let drain_error = manager.drain_events(TEST_ID).unwrap_err();
        assert!(drain_error.contains(EVENT_CONSUMER_BUSY));
        let wait_error = manager.wait_events(TEST_ID, 1000, None, None).unwrap_err();
        assert!(wait_error.contains(EVENT_CONSUMER_BUSY));

        tx.send(completed(1, 77, CommandStatus::Ok)).unwrap();
        let result = waiter.join().unwrap().unwrap();
        assert_eq!(result["matched"], true);
        assert!(manager.drain_events(TEST_ID).unwrap().is_empty());
    }

    #[test]
    fn destroy_wakes_waiter_and_cleans_up_before_returning() {
        let (manager, session, _tx) = test_manager();
        let waiter_manager = manager.clone();
        let waiter = thread::spawn(move || {
            waiter_manager.wait_events(TEST_ID, 30_000, Some("command_completed"), Some(77))
        });
        wait_for_active(&session);

        let started = Instant::now();
        manager.destroy(TEST_ID).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        let result = waiter.join().unwrap().unwrap();
        assert_eq!(result["cancelled"], true);
        assert_eq!(result["matched"], false);
        assert_eq!(result["timed_out"], false);
        assert!(manager
            .wait_events(TEST_ID, 0, None, None)
            .unwrap_err()
            .contains("not found"));
    }

    #[test]
    fn manager_drop_uninstalls_trace_routes() {
        let (manager, session, _tx) = test_manager();
        let subscriber = Registry::default().with(trace_buffer::router());
        tracing::subscriber::with_default(subscriber, || {
            let _route = session.trace_scope();
            tracing::info!("before-manager-drop");
        });
        assert_eq!(session.trace_buffer.drain("info").len(), 1);

        drop(manager);
        let subscriber = Registry::default().with(trace_buffer::router());
        tracing::subscriber::with_default(subscriber, || {
            let _route = session.trace_scope();
            tracing::info!("after-manager-drop");
        });
        assert!(session.trace_buffer.drain("info").is_empty());
    }

    #[test]
    fn timeout_returns_status_and_releases_consumer() {
        let (manager, _session, _tx) = test_manager();
        let result = manager
            .wait_events(TEST_ID, 10, Some("command_completed"), Some(77))
            .unwrap();
        assert_eq!(result["matched"], false);
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["cancelled"], false);
        assert_eq!(result["disconnected"], false);
        assert!(manager.drain_events(TEST_ID).is_ok());
        assert!(manager
            .wait_events(TEST_ID, MAX_WAIT_MS + 1, None, None)
            .is_err());
    }

    #[test]
    fn disconnect_preserves_queued_events_and_reports_status() {
        let (manager, _session, tx) = test_manager();
        tx.send(position(1, 10)).unwrap();
        tx.send(state_changed(2)).unwrap();
        drop(tx);

        let result = manager
            .wait_events(TEST_ID, 1000, Some("command_completed"), None)
            .unwrap();
        assert_eq!(result["disconnected"], true);
        assert_eq!(result["timed_out"], false);
        assert_eq!(result["matched"], false);
        assert_eq!(
            event_types(&result),
            vec!["position_changed", "state_changed"]
        );
        assert!(manager.drain_events(TEST_ID).unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancellation_wakes_spawn_blocking_worker_promptly() {
        let (manager, session, _tx) = test_manager();
        let cancellation = CancellationToken::new();
        let worker_manager = manager.clone();
        let worker_cancellation = cancellation.clone();
        let worker = tokio::task::spawn_blocking(move || {
            worker_manager.wait_events_with_cancellation(
                TEST_ID,
                30_000,
                Some("command_completed"),
                Some(77),
                Some(&worker_cancellation),
            )
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if session.consumer.lock().active {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(session.consumer.lock().active);

        let started = Instant::now();
        drop(cancellation.clone().cancel_on_drop());
        let result = worker.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(result["cancelled"], true);
        assert_eq!(result["timed_out"], false);
        assert!(!session.consumer.lock().active);
    }

    #[tokio::test]
    async fn dropping_wait_future_cancels_detached_blocking_worker() {
        let (manager, session, _tx) = test_manager();
        let outer_manager = manager.clone();
        let cancellation = CancellationToken::new();
        let outer = tokio::spawn(async move {
            let _cancel_on_drop = cancellation.clone().cancel_on_drop();
            tokio::task::spawn_blocking(move || {
                outer_manager.wait_events_with_cancellation(
                    TEST_ID,
                    30_000,
                    Some("command_completed"),
                    Some(77),
                    Some(&cancellation),
                )
            })
            .await
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if session.consumer.lock().active {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(session.consumer.lock().active);

        outer.abort();
        let exit_deadline = Instant::now() + Duration::from_secs(1);
        let mut exited = false;
        while Instant::now() < exit_deadline {
            if !session.consumer.lock().active {
                exited = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        if !exited {
            // 防止回归时让 detached worker 拖满 30 秒。
            manager.destroy(TEST_ID).unwrap();
        }
        assert!(exited, "cancelled blocking worker did not exit promptly");
        assert!(outer.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn error_event_can_be_waited_explicitly() {
        let (manager, _session, tx) = test_manager();
        tx.send(envelope(
            1,
            Event::Error(ErrorEvent {
                code: ErrorCode::Pipeline,
                code_num: ErrorCode::Pipeline.as_i32(),
                message: "failed".into(),
                fatal: true,
            }),
        ))
        .unwrap();

        let result = manager
            .wait_events(TEST_ID, 1000, Some("error"), None)
            .unwrap();
        assert_eq!(result["matched"], true);
        assert_eq!(event_types(&result), vec!["error"]);
    }
}
