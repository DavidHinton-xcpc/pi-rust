#![forbid(unsafe_code)]

use rpi_plugin_sdk::{EventTag, PluginApi, RuntimeActionId, StbStringRef};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    ffi::c_void,
    sync::{mpsc, Arc, LazyLock, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const KEY: &str = "rpi.run-stats";
mod lifecycle;
pub use lifecycle::rpi_plugin_shared_sessions_v1;

// The preview host passes the same opaque registration identity to commands
// and in PluginApi. Event callbacks carry that identity explicitly.
static REGISTRATIONS: LazyLock<Mutex<HashMap<usize, Arc<Registration>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Registration {
    runtime: PluginApi,
    stats: Mutex<Stats>,
    timer: Mutex<Option<Timer>>,
    loader_cleanup: bool,
}

struct Timer {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl Registration {
    fn lookup(owner: *mut c_void) -> Option<Arc<Self>> {
        let registrations = REGISTRATIONS.lock().unwrap_or_else(|p| p.into_inner());
        registrations.get(&(owner as usize)).cloned()
    }

    fn for_command(owner: *mut c_void) -> Option<Arc<Self>> {
        if !owner.is_null() {
            return Self::lookup(owner);
        }
        // Older isolated hosts can supply null to commands. The shared-image
        // host always binds commands when the registration has an action bridge.
        let registrations = REGISTRATIONS.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(registration) = registrations.get(&0) {
            return Some(registration.clone());
        }
        (registrations.len() == 1).then(|| registrations.values().next().unwrap().clone())
    }

    fn remove(owner: *mut c_void) -> Option<Arc<Self>> {
        REGISTRATIONS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(owner as usize))
    }

    fn start_timer(self: &Arc<Self>) -> std::io::Result<()> {
        let mut timer = self.timer.lock().unwrap_or_else(|p| p.into_inner());
        let (stop, receiver) = mpsc::channel();
        let owner = self.clone();
        let thread = thread::Builder::new()
            .name("rpi-run-stats-refresh".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    receiver.recv_timeout(Duration::from_secs(1))
                {
                    let mut stats = owner.stats.lock().unwrap_or_else(|p| p.into_inner());
                    if stats.publish_attempted {
                        publish(&owner.runtime, &mut stats);
                    }
                }
            })?;
        *timer = Some(Timer { stop, thread });
        Ok(())
    }

    fn signal_stop(&self) {
        if let Some(timer) = self
            .timer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = timer.stop.send(());
        }
    }

    fn stop_and_join(&self) {
        let timer = self.timer.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(Timer { stop, thread }) = timer {
            let _ = stop.send(());
            let _ = thread.join();
        }
    }
}

extern "C" fn begin_shutdown(owner: *mut c_void) {
    if let Some(registration) = Registration::lookup(owner) {
        registration.signal_stop();
    }
}

extern "C" fn finish_shutdown(owner: *mut c_void) -> i32 {
    if let Some(registration) = Registration::remove(owner) {
        registration.stop_and_join();
    }
    0
}

struct Stats {
    publish_attempted: bool,
    last_publication: Option<String>,
    last_visibility: Option<bool>,
    supports_highlights: Option<bool>,
    enabled: bool,
    anchor: String,
    running: bool,
    rounds: u64,
    steps: u64,
    tools: u64,
    errors: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost: Option<f64>,
    pricing_available: Option<bool>,
    request: Option<Instant>,
    first: Option<Instant>,
    ttft: Option<f64>,
    latency: Option<f64>,
    speed: Option<f64>,
    recent: VecDeque<(Instant, u64)>,
}
impl Default for Stats {
    fn default() -> Self {
        Self {
            publish_attempted: false,
            last_publication: None,
            last_visibility: None,
            supports_highlights: None,
            enabled: false,
            anchor: "top-right".into(),
            running: false,
            rounds: 0,
            steps: 0,
            tools: 0,
            errors: 0,
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cost: None,
            pricing_available: None,
            request: None,
            first: None,
            ttft: None,
            latency: None,
            speed: None,
            recent: VecDeque::new(),
        }
    }
}
fn count(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}
fn assistant(v: &Value) -> bool {
    v.get("role")
        .or_else(|| v.get("kind"))
        .and_then(Value::as_str)
        == Some("assistant")
}
impl Stats {
    fn update(&mut self, tag: EventTag, v: &Value, now: Instant) {
        match tag {
            EventTag::SessionStart => {
                let enabled = self.enabled;
                let anchor = self.anchor.clone();
                *self = Self::default();
                self.enabled = enabled;
                self.anchor = anchor;
            }
            EventTag::AgentStart => {
                self.rounds += 1;
                self.running = true;
            }
            EventTag::AgentEnd => {
                self.running = false;
                self.request = None;
                self.first = None;
            }
            EventTag::BeforeProviderRequest => {
                self.steps += 1;
                self.pricing_available = v.get("pricingAvailable").and_then(Value::as_bool);
                if self.pricing_available == Some(true) {
                    self.cost.get_or_insert(0.0);
                }
                self.request = Some(now);
                self.first = None;
                // Keep the latest measured values until this request supplies
                // replacements. Reset only the current request's clock/latch.
            }
            EventTag::ToolExecutionStart => self.tools += 1,
            EventTag::MessageUpdate => {
                let event = v.get("assistantMessageEvent").unwrap_or(v);
                let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
                if self.first.is_none()
                    && matches!(ty, "text_delta" | "thinking_delta" | "toolcall_delta")
                    && event
                        .get("delta")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                {
                    if let Some(start) = self.request {
                        self.first = Some(now);
                        self.ttft = Some(now.duration_since(start).as_secs_f64());
                    }
                }
            }
            EventTag::MessageEnd if assistant(v) => {
                // Only finalize an open request; duplicate terminal events cannot double count.
                let Some(start) = self.request.take() else {
                    return;
                };
                self.latency = Some(now.duration_since(start).as_secs_f64());
                if matches!(
                    v.get("stopReason").and_then(Value::as_str),
                    Some("error" | "aborted")
                ) {
                    self.errors += 1;
                }
                if let Some(usage) = v.get("usage") {
                    let output = count(usage, "output");
                    self.input += count(usage, "input");
                    self.output += output;
                    self.cache_read += count(usage, "cacheRead");
                    self.cache_write += count(usage, "cacheWrite");
                    if let Some(cost) = usage
                        .pointer("/cost/total")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && *v >= 0.0)
                    {
                        // Older hosts lack the pricing flag: only a positive
                        // reported cost proves that their model has pricing.
                        if self.pricing_available.unwrap_or(cost > 0.0) {
                            self.cost = Some(self.cost.unwrap_or(0.0) + cost);
                            self.pricing_available = Some(true);
                        }
                    }
                    let total = usage
                        .get("totalTokens")
                        .and_then(Value::as_u64)
                        .unwrap_or_else(|| {
                            count(usage, "input")
                                + output
                                + count(usage, "cacheRead")
                                + count(usage, "cacheWrite")
                        });
                    self.recent.push_back((now, total));
                    // Include TTFT in throughput: true end-to-end output tokens / request second.
                    if let Some(seconds) = self.latency.filter(|seconds| *seconds > 0.0) {
                        if let Some(output) = usage.get("output").and_then(Value::as_u64) {
                            self.speed = Some(output as f64 / seconds);
                        }
                    }
                }
                self.first = None;
            }
            _ => {}
        }
    }
    fn prune_recent(&mut self, now: Instant) {
        while self
            .recent
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at).as_secs_f64() >= 60.0)
        {
            self.recent.pop_front();
        }
    }
    fn snapshot(&mut self, now: Instant) -> Value {
        self.prune_recent(now);
        json!({"version":1,"running":self.running,"rounds":self.rounds,"steps":self.steps,"tools":self.tools,
            "errors":self.errors,"input":self.input,"output":self.output,"cacheRead":self.cache_read,
            "cacheWrite":self.cache_write,"cost":self.cost,"ttft":self.ttft,"latency":self.latency,
            "pricingAvailable":self.pricing_available.unwrap_or(false),
            "speed":self.speed,"tpm":self.recent.iter().map(|(_,tokens)|tokens).sum::<u64>(),
            "waiting":self.request.filter(|_|self.first.is_none())
                .map(|start|now.duration_since(start).as_secs_f64())})
    }
}
fn metric(v: &Value, key: &str, precision: usize, suffix: &str, width: usize) -> String {
    let text = v[key]
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| {
            let text = format!("{n:.precision$}{suffix}");
            if text.chars().count() <= width {
                text
            } else {
                // Bound unusually large values without reserving blank columns.
                format!("{n:.0e}{suffix}")
            }
        })
        .unwrap_or_else(|| "—".into());
    text
}
fn panel(snapshot: &Value, _anchor: &str) -> Value {
    let cost = if snapshot["pricingAvailable"].as_bool() == Some(true) {
        format!(" ${}", metric(snapshot, "cost", 3, "", 7))
    } else {
        String::new()
    };
    // Single-cell text symbols share a quiet monochrome style. Give each
    // symbol its own cell and a space before the value, especially tools.
    let errors = format!("! {}", compact(count(snapshot, "errors")));
    // Until the first measurement exists, show the current first-token wait.
    // Later requests retain measured TTFT and use a separate slow-wait hint.
    let mut timing = snapshot.clone();
    if timing["ttft"].is_null() && timing["waiting"].as_f64().is_some() {
        timing["ttft"] = timing["waiting"].clone();
    }
    let ttft = format!("◴ {}", metric(&timing, "ttft", 1, "s", 6));
    let mut highlights = Vec::new();
    if count(snapshot, "errors") > 0 {
        highlights.push(json!({"text":errors,"color":"error"}));
    }
    if let Some(seconds) = timing["ttft"]
        .as_f64()
        .filter(|s| s.is_finite() && *s >= 10.0)
    {
        highlights.push(json!({"text":ttft,"color":if seconds >= 30.0 {"error"} else {"warning"}}));
    }
    let waiting = snapshot["waiting"]
        .as_f64()
        .filter(|s| s.is_finite() && *s >= 10.0 && snapshot["ttft"].as_f64().is_some());
    let wait_hint = if let Some(seconds) = waiting {
        let hint = format!("…{}", metric(snapshot, "waiting", 0, "s", 6));
        highlights.push(json!({"text":hint,"color":if seconds >= 30.0 {"error"} else {"warning"}}));
        format!(" {hint}")
    } else {
        String::new()
    };
    json!({"version":1,"layout":"footer","width":240,"maxHeight":1,"border":false,
        "highlights":highlights,
        // Separate counts, response performance, and usage with only two dividers.
        "lines":[format!("↻ {} ◇ {} ⌘ {}{} │ {}t/s {} ◷ {}{} │ {}/m{}",
            compact(count(snapshot,"rounds")),compact(count(snapshot,"steps")),
            compact(count(snapshot,"tools")),
            if count(snapshot,"errors") > 0 { format!(" {errors}") } else { String::new() },
            metric(snapshot,"speed",0,"",5),ttft,
            metric(snapshot,"latency",1,"s",6),wait_hint,compact(count(snapshot,"tpm")),cost)]})
}
fn compact(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let mut value = n as f64 / 1_000.0;
    let units = ["k", "M", "G", "T", "P", "E"];
    let mut unit = 0;
    // Promote before rounding would exceed the four-column counter budget.
    while value >= 999.5 && unit + 1 < units.len() {
        value /= 1_000.0;
        unit += 1;
    }
    if value < 9.95 {
        format!("{value:.1}{}", units[unit])
    } else {
        format!("{value:.0}{}", units[unit])
    }
}
fn component_action(runtime: &PluginApi, args: &str) -> bool {
    let (rc, _) = rpi_plugin_sdk::call_action!(runtime, RuntimeActionId::UiComponent, args);
    rc == 0
}
fn publish(runtime: &PluginApi, stats: &mut Stats) {
    stats.publish_attempted = true;
    let now = Instant::now();
    if stats.last_visibility.is_none() {
        let register = json!({"op":"register","id":KEY,"type":"text","slot":"footer.after","width":240,"maxHeight":1,"border":false,"visible":false});
        if !component_action(runtime, &register.to_string()) {
            stats.prune_recent(now);
            return;
        }
        stats.last_visibility = Some(false);
    }
    if !stats.enabled {
        stats.prune_recent(now);
        if stats.last_visibility == Some(true)
            && component_action(runtime, &json!({"op":"hide","id":KEY}).to_string())
        {
            stats.last_visibility = Some(false);
        }
        return;
    }

    let value = panel(&stats.snapshot(now), &stats.anchor);
    let mut args = json!({"op":"update","id":KEY,"text":value["lines"][0]});
    if stats.supports_highlights != Some(false) {
        args["highlights"] = value["highlights"].clone();
    }
    let payload = args.to_string();
    if stats.last_publication.as_deref() != Some(payload.as_str()) {
        if component_action(runtime, &payload) {
            stats.supports_highlights.get_or_insert(true);
            stats.last_publication = Some(payload);
        } else if stats.supports_highlights.is_none() {
            // Older text-component hosts can still display the compact plain row.
            args.as_object_mut().unwrap().remove("highlights");
            let payload = args.to_string();
            if !component_action(runtime, &payload) {
                return;
            }
            stats.supports_highlights = Some(false);
            stats.last_publication = Some(payload);
        } else {
            return;
        }
    }
    if stats.last_visibility != Some(true)
        && component_action(runtime, &json!({"op":"show","id":KEY}).to_string())
    {
        stats.last_visibility = Some(true);
    }
}
rpi_plugin_sdk::event_handler! {
fn event(event, owner) {
    let Some(registration) = Registration::lookup(owner) else {
        return 0;
    };
    if event.tag() == EventTag::SessionShutdown {
        registration.stop_and_join();
        let mut stats = registration.stats.lock().unwrap_or_else(|p| p.into_inner());
        stats.enabled = false;
        publish(&registration.runtime, &mut stats);
        if !registration.loader_cleanup {
            Registration::remove(owner);
        }
        return 0;
    }
    // Events are borrowed during host fan-out; the host frees their payloads
    // once all subscribers have returned (dispatch_to_handlers contract).
    let payload = match event.tag() {
        EventTag::MessageUpdate | EventTag::MessageEnd => {
            event.message_text()
        }
        EventTag::BeforeProviderRequest => event.data_text(),
        _ => None,
    };
    let value = payload
        .map(|s| serde_json::from_str(&s).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    let mut stats = registration.stats.lock().unwrap_or_else(|p| p.into_inner());
    stats.update(event.tag(), &value, Instant::now());
    // Stream deltas only latch TTFT. The one-second timer publishes ongoing
    // timing; request/lifecycle boundaries still publish immediately.
    if event.tag() != EventTag::MessageUpdate {
        publish(&registration.runtime, &mut stats);
    }
    0
}
}
fn shortcut(stats: &mut Stats, value: &Value) -> i32 {
    use rpi_plugin_sdk::{EVENT_HANDLER_CLAIMED, EVENT_HANDLER_CONTINUE};
    if value["type"] != "key"
        || value["key"] != "f8"
        || ["ctrl", "alt", "shift"]
            .iter()
            .any(|key| value[*key].as_bool().unwrap_or(false))
    {
        return EVENT_HANDLER_CONTINUE;
    }
    match value["kind"].as_str() {
        Some("press") => {
            stats.enabled = !stats.enabled;
            EVENT_HANDLER_CLAIMED
        }
        Some("repeat" | "release") => EVENT_HANDLER_CLAIMED,
        _ => EVENT_HANDLER_CONTINUE,
    }
}
rpi_plugin_sdk::event_handler! {
fn input(event, owner) {
    let Some(registration) = Registration::lookup(owner) else {
        return 0;
    };
    let raw = event.data_text().unwrap_or_default();
    let value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let mut stats = registration.stats.lock().unwrap_or_else(|p| p.into_inner());
    let enabled = stats.enabled;
    let result = shortcut(&mut stats, &value);
    if stats.enabled != enabled {
        publish(&registration.runtime, &mut stats);
    }
    result
}
}
rpi_plugin_sdk::string_handler! {
fn command(args, out, owner) {
    if !out.is_available() {
        return 1;
    }
    let Some(registration) = Registration::for_command(owner) else {
        return 1;
    };
    let mut stats = registration.stats.lock().unwrap_or_else(|p| p.into_inner());
    let envelope: Value = serde_json::from_str(args).unwrap_or(Value::Null);
    let text = match envelope
        .get("args")
        .and_then(Value::as_str)
        .unwrap_or("help")
        .trim()
    {
        "on" => {
            stats.enabled = true;
            "运行监控已打开"
        }
        "off" => {
            stats.enabled = false;
            "运行监控已关闭（继续统计）"
        }
        "" | "toggle" => {
            stats.enabled = !stats.enabled;
            if stats.enabled {
                "运行监控已打开"
            } else {
                "运行监控已关闭（继续统计）"
            }
        }
        position if position.starts_with("position ") => {
            "监控固定显示在用量统计下方，无需设置位置。"
        }
        _ => "用法：/stats [on|off|toggle]，也可使用 F8 切换",
    };
    publish(&registration.runtime, &mut stats);
    out.write(json!({"kind":"message","text":text}).to_string());
    0
}
}
fn register(api: &PluginApi, cleanup: Option<lifecycle::Register>) -> i32 {
    let Some(register) = api.register_event_handler else {
        return 1;
    };
    for tag in [
        EventTag::SessionStart,
        EventTag::SessionShutdown,
        EventTag::AgentStart,
        EventTag::AgentEnd,
        EventTag::BeforeProviderRequest,
        EventTag::ToolExecutionStart,
        EventTag::MessageUpdate,
        EventTag::MessageEnd,
    ] {
        if register(tag, event, api.user_data) != 0 {
            return 1;
        }
    }
    if register(EventTag::Input, input, api.user_data) != 0 {
        return 1;
    }
    let Some(register_shortcut) = api.register_shortcut else {
        return 1;
    };
    if register_shortcut(
        StbStringRef::from_str("f8"),
        StbStringRef::from_str("Toggle runtime monitor (F8)"),
    ) != 0
    {
        return 1;
    }
    let Some(register) = api.register_command else {
        return 1;
    };
    if register(
        StbStringRef::from_str("stats"),
        StbStringRef::from_str("Footer runtime monitor: /stats on|off|toggle (F8)"),
        command,
    ) != 0
    {
        return 1;
    }
    let registration = Arc::new(Registration {
        runtime: *api,
        stats: Mutex::new(Stats::default()),
        timer: Mutex::new(None),
        loader_cleanup: cleanup.is_some(),
    });
    {
        let mut registrations = REGISTRATIONS.lock().unwrap_or_else(|p| p.into_inner());
        let std::collections::hash_map::Entry::Vacant(entry) =
            registrations.entry(api.user_data as usize)
        else {
            return 1;
        };
        entry.insert(registration.clone());
    }
    // A registered finish hook runs even for an unpublished or failed load.
    // Install it before starting the refresh thread or publishing the UI.
    if let Some(cleanup) = cleanup {
        let rc = cleanup(begin_shutdown, finish_shutdown, api.user_data);
        if rc != 0 {
            Registration::remove(api.user_data);
            return rc;
        }
    }
    if registration.start_timer().is_err() {
        if cleanup.is_none() {
            Registration::remove(api.user_data);
        }
        return 1;
    }
    // Managed reload candidates may never become live. Wait for their first
    // event or command before publishing to the session's UI mailbox.
    if cleanup.is_none() {
        publish(
            api,
            &mut registration.stats.lock().unwrap_or_else(|p| p.into_inner()),
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_plugin_sdk::StbString;
    #[test]
    fn f8_toggles_once_and_modified_or_unrelated_keys_are_not_claimed() {
        use rpi_plugin_sdk::{EVENT_HANDLER_CLAIMED, EVENT_HANDLER_CONTINUE};
        let mut stats = Stats::default();
        for kind in ["press", "repeat", "release"] {
            assert_eq!(
                shortcut(&mut stats, &json!({"type":"key","key":"f8","kind":kind})),
                EVENT_HANDLER_CLAIMED
            );
            assert!(stats.enabled);
        }
        for value in [
            json!({"type":"key","key":"f8","kind":"press","ctrl":true}),
            json!({"type":"key","key":"f7","kind":"press"}),
            json!({"type":"key","key":"f8","kind":"invalid"}),
        ] {
            assert_eq!(shortcut(&mut stats, &value), EVENT_HANDLER_CONTINUE);
            assert!(stats.enabled);
        }
        assert_eq!(
            shortcut(&mut stats, &json!({"type":"key","key":"f8","kind":"press"})),
            EVENT_HANDLER_CLAIMED
        );
        assert!(!stats.enabled);
    }
    #[test]
    fn monitor_defaults_to_off_and_uses_compact_docked_metrics() {
        let mut stats = Stats::default();
        assert!(!stats.enabled);
        let view = panel(&stats.snapshot(Instant::now()), "top-right");
        assert_eq!(view["layout"], "footer");
        assert_eq!(view["maxHeight"], 1);
        assert_eq!(view["lines"].as_array().unwrap().len(), 1);
        assert!(view["lines"][0]
            .as_str()
            .unwrap()
            .starts_with("↻ 0 ◇ 0 ⌘ 0"));
    }
    #[test]
    fn compact_row_uses_theme_highlights_for_errors_and_first_token_wait() {
        let view = panel(
            &json!({"rounds":7,"steps":12,"tools":18,"cost":0.086,
            "pricingAvailable":true,"speed":42,"ttft":1.2,"latency":8.4,"tpm":192_000}),
            "top-right",
        );
        let line = view["lines"][0].as_str().unwrap();
        assert_eq!(line, "↻ 7 ◇ 12 ⌘ 18 │ 42t/s ◴ 1.2s ◷ 8.4s │ 192k/m $0.086");
        assert_eq!(view["highlights"], json!([]));
        for (wait, color) in [(10.0, "warning"), (30.0, "error")] {
            let view = panel(&json!({"waiting":wait,"errors":1}), "top-right");
            assert_eq!(view["highlights"][0], json!({"text":"! 1","color":"error"}));
            assert_eq!(view["highlights"][1]["color"], color);
            assert!(view["lines"][0]
                .as_str()
                .unwrap()
                .contains(view["highlights"][1]["text"].as_str().unwrap()));
        }
        // A long streaming response is not a long first-token wait.
        let view = panel(
            &json!({"waiting":null,"ttft":1.2,"latency":90}),
            "top-right",
        );
        assert_eq!(view["highlights"], json!([]));
    }
    #[test]
    fn monitor_has_no_padding_and_bounds_large_or_missing_values() {
        let check = |snapshot: &Value| {
            let view = panel(snapshot, "top-right");
            let line = view["lines"][0].as_str().unwrap();
            assert_eq!(line, line.trim());
            assert!(!line.contains("  "));
            assert!(line.chars().count() <= 80, "row too long: {line}");
            assert_eq!(line.contains('$'), snapshot["pricingAvailable"] == true);
            assert_eq!(line.contains(" ! "), count(snapshot, "errors") > 0);
            let groups: Vec<_> = line.split(" │ ").collect();
            assert_eq!(groups.len(), 3);
            assert!(
                groups[0].contains("↻ ") && groups[0].contains("◇ ") && groups[0].contains("⌘ ")
            );
            assert!(
                groups[1].contains("t/s") && groups[1].contains("◴ ") && groups[1].contains("◷ ")
            );
            assert!(groups[2].contains("/m"));
            assert!(!groups[0].contains('$') && !groups[1].contains('$'));
            assert_eq!(
                line.split_whitespace().count(),
                14 + usize::from(snapshot["pricingAvailable"] == true)
                    + 2 * usize::from(count(snapshot, "errors") > 0)
            );
        };
        for priced in [false, true] {
            check(&json!({"pricingAvailable":priced}));
            for n in [0, 9, 10, 999, 1_000, 999_949, 999_950, 1_000_000, u64::MAX] {
                check(&json!({"rounds":n,"steps":n,"tools":n,"speed":n,"ttft":n,
                    "latency":n,"tpm":n,"errors":n,"cost":n,"pricingAvailable":priced}));
            }
            check(&json!({"speed":f64::MAX,"ttft":f64::MAX,
                "latency":f64::MAX,"cost":f64::MAX,"pricingAvailable":priced}));
        }
        assert_eq!(metric(&json!({"ttft":1.25}), "ttft", 2, "s", 7), "1.25s");
        assert_eq!(metric(&json!({}), "ttft", 2, "s", 7), "—");
        assert_eq!(compact(999_499), "999k");
        assert_eq!(compact(999_500), "1.0M");
        assert_eq!(compact(999_950), "1.0M");
        assert_eq!(compact(u64::MAX), "18E");
    }
    static UI: Mutex<Vec<(usize, Value)>> = Mutex::new(Vec::new());
    static HOOKS: Mutex<
        Vec<(
            usize,
            extern "C" fn(*mut c_void),
            extern "C" fn(*mut c_void) -> i32,
        )>,
    > = Mutex::new(Vec::new());

    rpi_plugin_sdk::string_handler! {
    fn runtime(action, args, _out, owner) {
        assert_eq!(action, RuntimeActionId::UiComponent as u32);
        UI.lock().unwrap().push((owner as usize, serde_json::from_str(args).unwrap()));
        0
    }
    }

    extern "C" fn register_event(
        _: EventTag,
        _: rpi_plugin_sdk::EventHandlerFn,
        _: *mut c_void,
    ) -> i32 {
        0
    }
    extern "C" fn register_command(
        _: StbStringRef,
        _: StbStringRef,
        _: rpi_plugin_sdk::CommandHandlerFn,
    ) -> i32 {
        0
    }
    extern "C" fn register_shortcut(_: StbStringRef, _: StbStringRef) -> i32 {
        0
    }
    extern "C" fn register_cleanup(
        begin: extern "C" fn(*mut c_void),
        finish: extern "C" fn(*mut c_void) -> i32,
        owner: *mut c_void,
    ) -> i32 {
        if owner as usize == 4 {
            return 5;
        }
        HOOKS.lock().unwrap().push((owner as usize, begin, finish));
        0
    }

    fn api(owner: usize) -> PluginApi {
        PluginApi {
            abi_version: rpi_plugin_sdk::RPI_PLUGIN_ABI_VERSION_UNIFIED,
            struct_size: std::mem::size_of::<PluginApi>() as u32,
            free_string: rpi_plugin_sdk::callbacks::free_string,
            runtime_action: runtime,
            user_data: owner as *mut c_void,
            register_tool: None,
            register_command: Some(register_command),
            register_shortcut: Some(register_shortcut),
            register_flag: None,
            register_provider: None,
            register_message_renderer: None,
            register_markdown_transformer: None,
            register_entry_renderer: None,
            register_event_handler: Some(register_event),
            register_resources_discover: None,
            dispatch_event: None,
            declare: None,
            register_before_agent_start: None,
            register_oauth_provider: None,
            register_streaming_provider: None,
            register_tool_with_wake: None,
            register_plugin_lifecycle: None,
            register_tool_prompt: None,
            register_oauth_provider_cancellable: None,
            register_tool_result: None,
            register_autocomplete_provider: None,
            register_command_completions: None,
            register_argument_suggester: None,
        }
    }

    fn run_command(owner: usize, args: &str) -> Value {
        let input = json!({"args":args,"command":"stats"}).to_string();
        let mut out = StbString::empty();
        assert_eq!(
            command(
                StbStringRef::from_str(&input),
                &mut out,
                owner as *mut c_void
            ),
            0
        );
        let response: Value = serde_json::from_str(&rpi_plugin_sdk::stb_take!(
            out,
            Some(rpi_plugin_sdk::callbacks::free_string)
        ))
        .unwrap();
        assert_eq!(response["kind"], "message");
        response
    }

    #[test]
    fn registrations_isolate_commands_events_and_loader_cleanup() {
        use rpi_plugin_sdk::StablePluginEvent;
        let register = |owner| {
            let mut vtable = api(owner);
            vtable.register_plugin_lifecycle = Some(register_cleanup);
            lifecycle::rpi_plugin_register(&vtable)
        };
        thread::scope(|scope| {
            let first = scope.spawn(|| register(1));
            assert_eq!(register(2), 0);
            assert_eq!(first.join().unwrap(), 0);
        });
        assert_eq!(register(3), 0); // Unpublished candidate.
        assert_eq!(register(4), 5); // Lifecycle registration refused.
        assert!(Registration::lookup(4_usize as *mut c_void).is_none());
        assert!(UI.lock().unwrap().is_empty());
        let first = Registration::lookup(api(1).user_data).unwrap();
        let second = Registration::lookup(2_usize as *mut c_void).unwrap();
        let candidate = Registration::lookup(3_usize as *mut c_void).unwrap();
        let cleanup = |owner| {
            let (_, begin, finish) = HOOKS
                .lock()
                .unwrap()
                .iter()
                .find(|hook| hook.0 == owner)
                .copied()
                .unwrap();
            begin(owner as *mut c_void);
            assert_eq!(finish(owner as *mut c_void), 0);
        };

        for (args, enabled) in [
            ("off", false),
            ("on", true),
            ("toggle", false),
            ("", true),
            ("unknown", true),
            ("position bottom-left", true),
            ("position invalid", true),
        ] {
            let response = run_command(1, args);
            let stats = first.stats.lock().unwrap();
            assert_eq!(stats.enabled, enabled);
            assert_eq!(stats.anchor, "top-right");
            assert!(!second.stats.lock().unwrap().enabled);
            if args == "unknown" {
                assert!(response["text"].as_str().unwrap().contains("用法"));
            }
        }
        assert_eq!(
            event(
                StablePluginEvent::empty(EventTag::AgentStart),
                2_usize as *mut c_void
            ),
            0
        );
        assert_eq!(first.stats.lock().unwrap().rounds, 0);
        assert_eq!(second.stats.lock().unwrap().rounds, 1);
        second
            .stats
            .lock()
            .unwrap()
            .recent
            .push_back((Instant::now() - Duration::from_secs(61), 500));
        for _ in 0..10 {
            assert_eq!(
                event(
                    StablePluginEvent::empty(EventTag::ToolExecutionStart),
                    2_usize as *mut c_void
                ),
                0
            );
        }
        {
            let stats = second.stats.lock().unwrap();
            assert_eq!(stats.tools, 10);
            assert!(stats.recent.is_empty());
        }
        let ui = UI.lock().unwrap();
        assert!(ui
            .iter()
            .any(|(owner, args)| *owner == 1 && args["op"] == "show"));
        assert!(ui
            .iter()
            .any(|(owner, args)| *owner == 2 && args["op"] == "register"));
        let hidden_updates = ui
            .iter()
            .filter(|(owner, args)| *owner == 2 && args["op"] == "update")
            .count();
        assert_eq!(hidden_updates, 0, "the hidden monitor still sent UI updates");
        assert!(!ui
            .iter()
            .any(|(owner, args)| *owner == 2 && args["op"] == "show"));
        drop(ui);

        run_command(2, "on");
        let ui = UI.lock().unwrap();
        let visible_actions: Vec<_> = ui
            .iter()
            .filter(|(owner, args)| *owner == 2 && args["op"] != "register")
            .map(|(_, args)| args)
            .collect();
        assert_eq!(visible_actions.len(), 2, "{visible_actions:?}");
        assert_eq!(visible_actions[0]["op"], "update");
        assert!(visible_actions[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("↻ 1 ◇ 0 ⌘ 10"));
        assert_eq!(visible_actions[1]["op"], "show");
        drop(ui);

        cleanup(3);
        assert!(candidate.timer.lock().unwrap().is_none());
        assert!(Registration::lookup(3_usize as *mut c_void).is_none());
        cleanup(1);
        assert!(first.timer.lock().unwrap().is_none());
        assert!(second.timer.lock().unwrap().is_some());
        assert_eq!(
            event(
                StablePluginEvent::empty(EventTag::SessionShutdown),
                2_usize as *mut c_void
            ),
            0
        );
        assert!(second.timer.lock().unwrap().is_none());
        cleanup(2);
        assert!(REGISTRATIONS.lock().unwrap().is_empty());

        // Simulate an older host with a shorter vtable and a null command owner.
        let mut legacy = api(5);
        legacy.struct_size = std::mem::offset_of!(PluginApi, register_streaming_provider) as u32;
        assert_eq!(lifecycle::rpi_plugin_register(&legacy), 0);
        run_command(0, "on");
        assert!(
            Registration::lookup(legacy.user_data)
                .unwrap()
                .stats
                .lock()
                .unwrap()
                .enabled
        );
        assert_eq!(
            event(
                StablePluginEvent::empty(EventTag::SessionShutdown),
                legacy.user_data
            ),
            0
        );
        assert!(REGISTRATIONS.lock().unwrap().is_empty());
    }
    #[test]
    fn counts_requests_and_real_usage_without_counting_tool_messages_or_duplicate_ends() {
        let mut s = Stats::default();
        let now = Instant::now();
        s.update(EventTag::AgentStart, &Value::Null, now);
        s.update(EventTag::BeforeProviderRequest, &Value::Null, now);
        s.update(
            EventTag::MessageUpdate,
            &json!({"assistantMessageEvent":{"type":"start"}}),
            now,
        );
        assert_eq!(s.ttft, None);
        s.update(
            EventTag::MessageUpdate,
            &json!({"assistantMessageEvent":{"type":"thinking_delta","delta":"x"}}),
            now + std::time::Duration::from_secs(1),
        );
        let message = json!({"role":"assistant","usage":{"input":100,"output":252,"cacheRead":20,"cacheWrite":0,"cost":{"total":0.01}}});
        s.update(EventTag::MessageEnd, &json!({"role":"toolResult"}), now);
        s.update(
            EventTag::MessageEnd,
            &message,
            now + std::time::Duration::from_secs(2),
        );
        s.update(
            EventTag::MessageEnd,
            &message,
            now + std::time::Duration::from_secs(2),
        );
        assert_eq!((s.rounds, s.steps, s.input, s.output), (1, 1, 100, 252));
        assert_eq!(s.ttft, Some(1.0));
        assert_eq!(s.speed, Some(126.0));
        assert_eq!(s.cost, Some(0.01));
        assert_eq!(
            s.snapshot(now + std::time::Duration::from_secs(3))["tpm"],
            372
        );
        assert_eq!(
            s.snapshot(now + std::time::Duration::from_secs(62))["tpm"],
            0
        );
    }
    #[test]
    fn measurements_persist_across_turns_and_tool_continuations_until_replaced() {
        let mut s = Stats::default();
        let start = Instant::now();
        let at = |seconds| start + std::time::Duration::from_secs(seconds);
        let delta = json!({"type":"text_delta","delta":"hello"});
        s.update(EventTag::AgentStart, &Value::Null, at(0));
        s.update(EventTag::BeforeProviderRequest, &Value::Null, at(0));
        s.update(EventTag::MessageUpdate, &delta, at(1));
        s.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","usage":{"output":120}}),
            at(4),
        );
        s.update(EventTag::AgentEnd, &Value::Null, at(4));
        let previous = panel(&s.snapshot(at(4)), "top-right");
        let previous_metrics = previous["lines"][0]
            .as_str()
            .unwrap()
            .split(" │ ")
            .nth(1)
            .unwrap();

        s.update(EventTag::AgentStart, &Value::Null, at(5));
        s.update(EventTag::BeforeProviderRequest, &Value::Null, at(6));
        for seconds in [6, 15] {
            assert_eq!(
                (s.ttft, s.latency, s.speed),
                (Some(1.0), Some(4.0), Some(30.0))
            );
            let view = panel(&s.snapshot(at(seconds)), "top-right");
            assert_eq!(
                view["lines"][0]
                    .as_str()
                    .unwrap()
                    .split(" │ ")
                    .nth(1)
                    .unwrap(),
                previous_metrics
            );
        }
        let waiting = panel(&s.snapshot(at(18)), "top-right");
        assert!(waiting["lines"][0]
            .as_str()
            .unwrap()
            .contains("30t/s ◴ 1.0s ◷ 4.0s …12s"));
        assert_eq!(
            waiting["highlights"],
            json!([{"text":"…12s","color":"warning"}])
        );
        s.update(EventTag::MessageUpdate, &delta, at(19));
        assert_eq!(
            (s.ttft, s.latency, s.speed),
            (Some(13.0), Some(4.0), Some(30.0))
        );
        assert!(s.snapshot(at(25))["waiting"].is_null());
        s.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","usage":{"output":100}}),
            at(26),
        );
        assert_eq!(
            (s.ttft, s.latency, s.speed),
            (Some(13.0), Some(20.0), Some(5.0))
        );

        // A tool continuation without streamed deltas or output usage retains
        // the latest measured TTFT/speed while updating known duration.
        s.update(EventTag::ToolExecutionStart, &Value::Null, at(27));
        s.update(EventTag::BeforeProviderRequest, &Value::Null, at(27));
        assert_eq!(
            (s.ttft, s.latency, s.speed),
            (Some(13.0), Some(20.0), Some(5.0))
        );
        s.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","usage":{}}),
            at(30),
        );
        assert_eq!(
            (s.ttft, s.latency, s.speed),
            (Some(13.0), Some(3.0), Some(5.0))
        );
        s.update(EventTag::BeforeProviderRequest, &Value::Null, at(31));
        s.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","usage":{"output":100}}),
            at(31),
        );
        assert_eq!(s.speed, Some(5.0));
        s.update(EventTag::BeforeProviderRequest, &Value::Null, at(32));
        s.update(EventTag::AgentEnd, &Value::Null, at(33));
        assert!(s.snapshot(at(33))["waiting"].is_null());
        assert_eq!(
            (s.ttft, s.latency, s.speed),
            (Some(13.0), Some(0.0), Some(5.0))
        );
        s.update(EventTag::SessionStart, &Value::Null, at(34));
        assert_eq!((s.ttft, s.latency, s.speed), (None, None, None));
    }
    #[test]
    fn tool_executions_count_once_per_start_including_failures_and_reset_with_the_session() {
        let mut stats = Stats::default();
        let now = Instant::now();
        stats.update(EventTag::AgentStart, &Value::Null, now);
        stats.update(EventTag::BeforeProviderRequest, &Value::Null, now);
        for id in ["a", "b"] {
            stats.update(EventTag::ToolExecutionStart, &json!({"toolCallId":id}), now);
        }
        for id in ["a", "b"] {
            stats.update(
                EventTag::ToolExecutionEnd,
                &json!({"toolCallId":id,"isError":true}),
                now,
            );
        }
        let snapshot = stats.snapshot(now);
        assert_eq!((stats.rounds, stats.steps, stats.tools), (1, 1, 2));
        assert_eq!(snapshot["tools"], 2);
        let view = panel(&snapshot, "top-right");
        let line = view["lines"][0].as_str().unwrap();
        assert!(line.contains("◇ 1 ⌘ 2"));
        stats.update(EventTag::SessionStart, &Value::Null, now);
        assert_eq!(stats.snapshot(now)["tools"], 0);
    }
    #[test]
    fn reported_model_costs_accumulate_without_double_counting_terminal_events() {
        let mut stats = Stats::default();
        let now = Instant::now();
        assert!(stats.snapshot(now)["cost"].is_null());
        for cost in [Some(0.0123), None, Some(0.0), Some(-1.0), Some(0.01)] {
            stats.update(EventTag::BeforeProviderRequest, &Value::Null, now);
            let message = json!({"role":"assistant", "usage":{"output":5,"cost":{"total":cost}}});
            stats.update(EventTag::MessageEnd, &message, now);
            stats.update(EventTag::MessageEnd, &message, now);
        }
        assert!((stats.cost.unwrap() - 0.0223).abs() < 1e-12);
        let view = panel(&stats.snapshot(now), "top-right");
        let line = view["lines"][0].as_str().unwrap();
        assert!(line.contains("$0.022"));
        // Keep costs visible even when a narrow terminal clips later metrics.
        assert!(line[..line.find("0.022").unwrap()].chars().count() + 6 <= 80);
        stats.update(EventTag::SessionStart, &Value::Null, now);
        assert!(stats.snapshot(now)["cost"].is_null());
    }
    #[test]
    fn usd_is_hidden_without_pricing_and_tracks_model_switches_including_free_models() {
        let mut stats = Stats::default();
        let now = Instant::now();
        let shows_usd = |stats: &mut Stats| {
            let view = panel(&stats.snapshot(now), "top-right");
            view["lines"][0].as_str().unwrap().contains('$')
        };
        assert!(!shows_usd(&mut stats));
        // Default zero usage from an older host is not evidence of pricing.
        stats.update(EventTag::BeforeProviderRequest, &Value::Null, now);
        stats.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","usage":{"cost":{"total":0}}}),
            now,
        );
        assert!(!shows_usd(&mut stats));
        assert_eq!(stats.cost, None);
        // Explicit zero rates are configured prices and remain visible.
        stats.update(
            EventTag::BeforeProviderRequest,
            &json!({"pricingAvailable":true}),
            now,
        );
        assert!(shows_usd(&mut stats));
        assert_eq!(stats.cost, Some(0.0));
        stats.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","usage":{"cost":{"total":0}}}),
            now,
        );
        assert!(shows_usd(&mut stats));
        stats.update(
            EventTag::BeforeProviderRequest,
            &json!({"pricingAvailable":true}),
            now,
        );
        stats.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","usage":{"cost":{"total":0.0123}}}),
            now,
        );
        // Previous spending must not leave USD visible on an unpriced model.
        stats.update(
            EventTag::BeforeProviderRequest,
            &json!({"pricingAvailable":false}),
            now,
        );
        assert!(!shows_usd(&mut stats));
        stats.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","usage":{"cost":{"total":0}}}),
            now,
        );
        assert!(!shows_usd(&mut stats));
        stats.update(
            EventTag::BeforeProviderRequest,
            &json!({"pricingAvailable":true}),
            now,
        );
        assert!(shows_usd(&mut stats));
        assert_eq!(stats.cost, Some(0.0123));
        stats.update(EventTag::SessionStart, &Value::Null, now);
        assert!(!shows_usd(&mut stats));
    }
    #[test]
    fn session_reset_preserves_off_and_nonstreaming_has_no_invented_ttft() {
        let mut s = Stats::default();
        let now = Instant::now();
        s.enabled = false;
        s.anchor = "bottom-left".into();
        s.update(EventTag::BeforeProviderRequest, &Value::Null, now);
        s.update(
            EventTag::MessageEnd,
            &json!({"role":"assistant","stopReason":"error"}),
            now,
        );
        assert_eq!(s.ttft, None);
        assert_eq!(s.errors, 1);
        s.update(EventTag::SessionStart, &Value::Null, now);
        assert!(!s.enabled);
        assert_eq!(s.anchor, "bottom-left");
        assert_eq!(s.steps, 0);
    }
}
