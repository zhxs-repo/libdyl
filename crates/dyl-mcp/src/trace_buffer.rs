//! 结构化 tracing 缓冲区 — 按会话隔离的日志捕获
//!
//! 复用 bench_matrix.rs 的 WarnLog Layer 模式，但泛化为可查询的结构化缓冲区。
//! 每个 Session 持有自己的 TraceBuffer，通过 install() 注册为全局 tracing Layer。

use std::cell::Cell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use serde_json::{json, Value};
use tracing_subscriber::registry::LookupSpan;

/// 单条 tracing 记录
#[derive(Debug, Clone)]
struct TraceEntry {
    level: String,
    target: String,
    message: String,
    fields: Vec<(String, String)>,
}

/// 会话级 tracing 缓冲区
pub struct TraceBuffer {
    entries: Mutex<Vec<TraceEntry>>,
    capacity: usize,
}

impl TraceBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(Vec::with_capacity(capacity)),
            capacity,
        }
    }

    fn push(&self, entry: TraceEntry) {
        let mut entries = self.entries.lock();
        if entries.len() >= self.capacity {
            entries.remove(0);
        }
        entries.push(entry);
    }

    /// 取出指定级别以上的日志，保留低于该级别的条目供后续 drain
    pub fn drain(&self, min_level: &str) -> Vec<Value> {
        let threshold = match min_level.to_ascii_lowercase().as_str() {
            "error" => 0,
            "warn" => 1,
            "info" => 2,
            "debug" => 3,
            "trace" => 4,
            _ => 1,
        };
        let mut entries = self.entries.lock();
        let (matching, rest): (Vec<_>, Vec<_>) = entries
            .drain(..)
            .partition(|e| level_num(&e.level) <= threshold);
        *entries = rest;
        matching
            .into_iter()
            .map(|e| {
                json!({
                    "level": e.level,
                    "target": e.target,
                    "message": e.message,
                    "fields": e.fields.into_iter()
                        .map(|(k, v)| (k, json!(v)))
                        .collect::<serde_json::Map<String, Value>>(),
                })
            })
            .collect()
    }
}

/// 全局 tracing Layer 路由：将事件分发到显式路由的 TraceBuffer
pub struct TraceRouter {
    buffers: Mutex<HashMap<u64, Arc<TraceBuffer>>>,
}

thread_local! {
    static CURRENT_TRACE_ID: Cell<Option<u64>> = const { Cell::new(None) };
}

/// 当前线程的显式 trace 路由守卫。离开作用域时恢复上一路由。
///
/// 不实现 `Send`：trace 路由是线程本地状态，守卫不能跨线程释放。
pub struct TraceScope {
    previous: Option<u64>,
    _not_send: PhantomData<Rc<()>>,
}

impl TraceScope {
    pub fn enter(trace_id: u64) -> Self {
        let previous = CURRENT_TRACE_ID.with(|current| current.replace(Some(trace_id)));
        Self {
            previous,
            _not_send: PhantomData,
        }
    }
}

impl Drop for TraceScope {
    fn drop(&mut self) {
        CURRENT_TRACE_ID.with(|current| current.set(self.previous));
    }
}

/// 在显式 trace 路由下执行闭包；嵌套调用会恢复外层路由。
pub fn with_trace_id<T>(trace_id: u64, f: impl FnOnce() -> T) -> T {
    let _scope = TraceScope::enter(trace_id);
    f()
}

/// 为当前工作线程安装显式路由，守卫存活期间持续生效。
///
/// pipeline、renderer 或宿主渲染线程应在自己的闭包入口调用；不要从 OS 线程名反推会话。
pub fn route_current_thread(trace_id: u64) -> TraceScope {
    TraceScope::enter(trace_id)
}

fn current_trace_id() -> Option<u64> {
    CURRENT_TRACE_ID.with(|current| current.get())
}

#[derive(Clone, Copy)]
struct TraceId(u64);

#[derive(Default)]
struct TraceIdVisitor(Option<u64>);

impl tracing::field::Visit for TraceIdVisitor {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "trace_id" {
            self.0 = Some(value);
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        if field.name() == "trace_id" && value >= 0 {
            self.0 = Some(value as u64);
        }
    }

    fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn std::fmt::Debug) {}
}

static ROUTER: OnceLock<TraceRouter> = OnceLock::new();

pub fn router() -> &'static TraceRouter {
    ROUTER.get_or_init(|| TraceRouter {
        buffers: Mutex::new(HashMap::new()),
    })
}

/// 注册一个 TraceBuffer 到全局路由
pub fn install(buffer: Arc<TraceBuffer>, trace_id: u64) {
    router().buffers.lock().insert(trace_id, buffer);
}

/// 从全局路由注销一个 TraceBuffer
pub fn uninstall(trace_id: u64) {
    router().buffers.lock().remove(&trace_id);
}

impl<S> tracing_subscriber::Layer<S> for &'static TraceRouter
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        (**self).on_new_span(attrs, id, ctx)
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        (**self).on_event(event, ctx)
    }
}

impl<S> tracing_subscriber::Layer<S> for TraceRouter
where
    S: tracing::Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = TraceIdVisitor::default();
        attrs.record(&mut visitor);
        if let Some(trace_id) = visitor.0 {
            if let Some(span) = ctx.span(id) {
                span.extensions_mut().insert(TraceId(trace_id));
            }
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let trace_id = current_trace_id().or_else(|| {
            let mut scope = ctx.event_scope(event)?;
            scope.find_map(|span| span.extensions().get::<TraceId>().map(|id| id.0))
        });
        let Some(trace_id) = trace_id else {
            return;
        };
        let buffer = self.buffers.lock().get(&trace_id).cloned();
        let Some(buffer) = buffer else {
            return;
        };

        let level = event.metadata().level().as_str().to_ascii_lowercase();
        let target = event.metadata().target().to_string();
        let mut message = String::new();
        let mut fields = Vec::new();
        event.record(&mut TraceVisitor {
            message: &mut message,
            fields: &mut fields,
        });
        let entry = TraceEntry {
            level,
            target,
            message,
            fields,
        };
        buffer.push(entry);
    }
}

struct TraceVisitor<'a> {
    message: &'a mut String,
    fields: &'a mut Vec<(String, String)>,
}

impl tracing::field::Visit for TraceVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message.push_str(&format!("{value:?}"));
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }
}

fn level_num(level: &str) -> u8 {
    match level {
        "error" => 0,
        "warn" => 1,
        "info" => 2,
        "debug" => 3,
        "trace" => 4,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::Registry;

    fn emit(message: &str) {
        let subscriber = Registry::default().with(router());
        tracing::subscriber::with_default(subscriber, || tracing::info!("{message}"));
    }

    #[test]
    fn routes_explicit_scopes_across_worker_threads() {
        const PIPELINE_ID: u64 = 1_100_001;
        const RENDERER_ID: u64 = 1_100_002;
        let pipeline = Arc::new(TraceBuffer::new(8));
        let renderer = Arc::new(TraceBuffer::new(8));
        install(pipeline.clone(), PIPELINE_ID);
        install(renderer.clone(), RENDERER_ID);

        // 线程名故意不含 trace_id：路由只能来自闭包内的显式 scope。
        std::thread::Builder::new()
            .name("dyl-vdecode".into())
            .spawn(|| {
                let _route = route_current_thread(PIPELINE_ID);
                emit("pipeline-worker");
            })
            .unwrap()
            .join()
            .unwrap();
        std::thread::Builder::new()
            .name("dyl-ext-render".into())
            .spawn(|| {
                let _route = route_current_thread(RENDERER_ID);
                emit("external-renderer");
            })
            .unwrap()
            .join()
            .unwrap();

        uninstall(PIPELINE_ID);
        uninstall(RENDERER_ID);
        let pipeline_entries = pipeline.drain("info");
        let renderer_entries = renderer.drain("info");
        assert_eq!(pipeline_entries.len(), 1);
        assert_eq!(renderer_entries.len(), 1);
        assert_eq!(pipeline_entries[0]["message"], "pipeline-worker");
        assert_eq!(renderer_entries[0]["message"], "external-renderer");
    }

    #[test]
    fn routes_span_fields_from_plain_worker_threads() {
        const PIPELINE_ID: u64 = 1_100_008;
        const RENDERER_ID: u64 = 1_100_009;
        let pipeline = Arc::new(TraceBuffer::new(8));
        let renderer = Arc::new(TraceBuffer::new(8));
        install(pipeline.clone(), PIPELINE_ID);
        install(renderer.clone(), RENDERER_ID);

        let emit_in_span = |message: &'static str, trace_id| {
            let subscriber = Registry::default().with(router());
            tracing::subscriber::with_default(subscriber, || {
                let span = tracing::info_span!("dyl_worker", trace_id);
                let _entered = span.enter();
                tracing::info!("{message}");
            });
        };
        std::thread::Builder::new()
            .name("dyl-vdecode".into())
            .spawn(move || emit_in_span("pipeline-worker", PIPELINE_ID))
            .unwrap()
            .join()
            .unwrap();
        std::thread::Builder::new()
            .name("dyl-ext-render".into())
            .spawn(move || emit_in_span("external-renderer", RENDERER_ID))
            .unwrap()
            .join()
            .unwrap();

        uninstall(PIPELINE_ID);
        uninstall(RENDERER_ID);
        assert_eq!(pipeline.drain("info")[0]["message"], "pipeline-worker");
        assert_eq!(renderer.drain("info")[0]["message"], "external-renderer");
    }

    #[test]
    fn nested_scopes_restore_the_outer_session() {
        const LEFT_ID: u64 = 1_100_003;
        const RIGHT_ID: u64 = 1_100_004;
        let left = Arc::new(TraceBuffer::new(8));
        let right = Arc::new(TraceBuffer::new(8));
        install(left.clone(), LEFT_ID);
        install(right.clone(), RIGHT_ID);

        with_trace_id(LEFT_ID, || {
            emit("left-before");
            with_trace_id(RIGHT_ID, || emit("right-inner"));
            emit("left-after");
        });

        uninstall(LEFT_ID);
        uninstall(RIGHT_ID);
        let left_entries = left.drain("info");
        let right_entries = right.drain("info");
        assert_eq!(left_entries.len(), 2);
        assert_eq!(left_entries[0]["message"], "left-before");
        assert_eq!(left_entries[1]["message"], "left-after");
        assert_eq!(right_entries.len(), 1);
        assert_eq!(right_entries[0]["message"], "right-inner");
    }

    #[test]
    fn uninstall_stops_routing_without_affecting_other_sessions() {
        const LEFT_ID: u64 = 1_100_005;
        const RIGHT_ID: u64 = 1_100_006;
        let left = Arc::new(TraceBuffer::new(8));
        let right = Arc::new(TraceBuffer::new(8));
        install(left.clone(), LEFT_ID);
        install(right.clone(), RIGHT_ID);

        with_trace_id(LEFT_ID, || emit("left-kept"));
        uninstall(LEFT_ID);
        with_trace_id(LEFT_ID, || emit("left-dropped"));
        with_trace_id(RIGHT_ID, || emit("right-kept"));

        uninstall(RIGHT_ID);
        let left_entries = left.drain("info");
        let right_entries = right.drain("info");
        assert_eq!(left_entries.len(), 1);
        assert_eq!(left_entries[0]["message"], "left-kept");
        assert_eq!(right_entries.len(), 1);
        assert_eq!(right_entries[0]["message"], "right-kept");
    }

    #[test]
    fn thread_names_do_not_route_events() {
        const ID: u64 = 1_100_007;
        let buffer = Arc::new(TraceBuffer::new(8));
        install(buffer.clone(), ID);

        std::thread::Builder::new()
            .name(format!("dyl-engine-{ID}"))
            .spawn(|| emit("unrouted"))
            .unwrap()
            .join()
            .unwrap();

        uninstall(ID);
        assert!(buffer.drain("info").is_empty());
    }
}
