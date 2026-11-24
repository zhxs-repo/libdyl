//! 会话管理 — 每个 Session 持有一个独立的 Engine 实例

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use dyl_core::contract::{Command, CommandEnvelope, Event, EventEnvelope, SCHEMA_VERSION};
use dyl_engine::{ControlDiag, Engine};
use parking_lot::Mutex;
use serde::Serialize;

use crate::trace_buffer;

const MAX_SESSIONS: usize = 8;
const MAX_EVENTS_PER_DRAIN: usize = 100;
const MAX_WAIT_MS: u64 = 30_000;

pub struct Session {
    pub engine: Engine,
    pub events: Mutex<Receiver<EventEnvelope>>,
    pub trace_buffer: Arc<trace_buffer::TraceBuffer>,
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
            command: Command::LoadFile {
                url: source.to_string(),
            },
        };
        let load_request_id = match engine.command(envelope) {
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

        let session = Arc::new(Session {
            engine,
            events: Mutex::new(events),
            trace_buffer,
        });

        let snap = session.engine.snapshot();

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
        session
            .engine
            .command(envelope)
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
        let snap = session.engine.snapshot();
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
        session
            .engine
            .inspect()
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
        let mut out = Vec::new();
        let mut last_position: Option<EventEnvelope> = None;
        let events = session.events.lock();
        while let Ok(evt) = events.try_recv() {
            if position_ms(&evt.event).is_some() {
                last_position = Some(evt);
                continue;
            }
            let v = serde_json::to_value(&evt).map_err(|e| format!("event serialize: {e}"))?;
            out.push(v);
            if out.len() >= MAX_EVENTS_PER_DRAIN {
                break;
            }
        }
        if let Some(evt) = last_position {
            out.push(serde_json::to_value(&evt).map_err(|e| format!("event serialize: {e}"))?);
        }
        Ok(out)
    }

    pub fn wait_events(
        &self,
        id: &str,
        timeout_ms: u64,
        event_type: Option<&str>,
        request_id: Option<u64>,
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
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let events = session.events.lock();
        let mut out = Vec::new();
        let mut last_position: Option<EventEnvelope> = None;
        let mut matched = false;
        let mut timed_out = false;
        let mut limit_reached = false;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(remaining) {
                Ok(evt) => {
                    let type_matches = event_type
                        .map(|wanted| event_type_name(&evt.event) == wanted)
                        .unwrap_or(true);
                    let request_matches = request_id
                        .map(|wanted| event_request_id(&evt.event) == Some(wanted))
                        .unwrap_or(true);
                    if position_ms(&evt.event).is_some() {
                        last_position = Some(evt);
                    } else {
                        out.push(
                            serde_json::to_value(&evt)
                                .map_err(|e| format!("event serialize: {e}"))?,
                        );
                    }
                    if type_matches && request_matches {
                        matched = true;
                        break;
                    }
                    if out.len() >= MAX_EVENTS_PER_DRAIN {
                        limit_reached = true;
                        break;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    timed_out = true;
                    break;
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    return Err("event channel closed".to_string());
                }
            }
        }

        if let Some(evt) = last_position {
            out.push(serde_json::to_value(&evt).map_err(|e| format!("event serialize: {e}"))?);
        }
        Ok(serde_json::json!({
            "events": out,
            "matched": matched,
            "timed_out": timed_out,
            "limit_reached": limit_reached,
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
            .map(|(id, s)| {
                let snap = s.engine.snapshot();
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
        trace_buffer::uninstall(session.engine.trace_id());
        Ok(())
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
    use dyl_core::contract::PositionChanged;

    #[test]
    fn position_event_uses_contract_shape() {
        let event = EventEnvelope {
            schema: SCHEMA_VERSION,
            seq: 17,
            event: Event::PositionChanged(PositionChanged { position_ms: 1234 }),
        };
        assert_eq!(position_ms(&event.event), Some(1234));
        assert_eq!(event_type_name(&event.event), "position_changed");

        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["seq"], 17);
        assert_eq!(value["type"], "position_changed");
        assert_eq!(value["data"]["position_ms"], 1234);
    }
}
