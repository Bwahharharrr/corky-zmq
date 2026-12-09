use std::io::IsTerminal;
use std::fs;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use log::{debug, error, info, warn, Level, LevelFilter, Metadata, Record};
use serde::Deserialize;
use serde_json::{self, Value};

//
// ------------------------------- Constants -----------------------------------
//

const POLL_TIMEOUT_MS: i64 = 10; // poll timeout for low latency
const RETRY_BACKOFF_MS: u64 = 3000; // initial backoff between connection retries (ms)
const MAX_RETRIES: u32 = 10; // maximum retry attempts before giving up
const MAX_BACKOFF_MS: u64 = 30_000; // maximum backoff interval (ms)

const TRACE_CHART_BYTE_LIMIT: usize = 64 * 1024;

const DEFAULT_PROXY_XSUB_ENDPOINT: &str = "tcp://*:5557";
const DEFAULT_PROXY_XPUB_ENDPOINT: &str = "tcp://*:5558";
const DEFAULT_CLIENT_TO_CLIENT_ENDPOINT: &str = "tcp://*:6565";
const DEFAULT_CLIENT_FACING_ENDPOINT: &str = "tcp://*:5559";
const DEFAULT_WORKER_FACING_ENDPOINT: &str = "tcp://*:5560";

const PROXY_CONTROL_ENDPOINT: &str = "inproc://proxy-control";

// Poll index constants for broker
const IDX_DIRECT_ROUTER: usize = 0;
const IDX_CLIENT_ROUTER: usize = 1;
const IDX_WORKER_ROUTER: usize = 2;

//
// ------------------------------- Config --------------------------------------
//

#[derive(Deserialize, Clone, Default)]
struct Config {
    #[serde(default)]
    logging: LoggingConfig,
    #[serde(default)]
    network: NetworkConfig,
}

#[derive(Deserialize, Clone)]
struct LoggingConfig {
    level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
        }
    }
}

#[derive(Deserialize, Clone)]
#[serde(default)] // missing fields inherit from NetworkConfig::default()
struct NetworkConfig {
    proxy_xsub_endpoint: String,
    proxy_xpub_endpoint: String,
    client_to_client_endpoint: String,
    client_facing_endpoint: String,
    worker_facing_endpoint: String,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            proxy_xsub_endpoint: DEFAULT_PROXY_XSUB_ENDPOINT.to_string(),
            proxy_xpub_endpoint: DEFAULT_PROXY_XPUB_ENDPOINT.to_string(),
            client_to_client_endpoint: DEFAULT_CLIENT_TO_CLIENT_ENDPOINT.to_string(),
            client_facing_endpoint: DEFAULT_CLIENT_FACING_ENDPOINT.to_string(),
            worker_facing_endpoint: DEFAULT_WORKER_FACING_ENDPOINT.to_string(),
        }
    }
}

fn load_config() -> Result<Config, String> {
    let home_dir = match dirs::home_dir() {
        Some(dir) => dir,
        None => return Err("Could not determine home directory".to_string()),
    };
    let config_path = home_dir.join(".corky").join("config.toml");

    if !config_path.exists() {
        return Err(format!(
            "Configuration file not found at: {}",
            config_path.display()
        ));
    }

    let config_content = fs::read_to_string(&config_path)
        .map_err(|e| format!("Failed to read config: {}", e))?;
    parse_config(&config_content)
}

fn parse_config(contents: &str) -> Result<Config, String> {
    toml::from_str(contents).map_err(|error| {
        let offset = error
            .span()
            .map_or(0, |span| span.start)
            .min(contents.len());
        let line = 1 + contents.as_bytes()[..offset]
            .iter()
            .filter(|&&c| c == b'\n')
            .count();
        format!("invalid broker configuration at line {line}")
    })
}

//
// ----------------------------- Logger setup ----------------------------------
//

fn stdout_is_journal() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let Some(stream) = std::env::var_os("JOURNAL_STREAM") else {
            return false;
        };
        let Ok(fd) = std::fs::metadata("/proc/self/fd/1") else {
            return false;
        };
        stream
            .to_str()
            .is_some_and(|s| s == format!("{}:{}", fd.dev(), fd.ino()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn journal_prefix(journal: bool, level: Level) -> &'static str {
    if !journal {
        return "";
    }
    match level {
        Level::Error => "<3>",
        Level::Warn => "<4>",
        Level::Info => "<6>",
        Level::Debug | Level::Trace => "<7>",
    }
}

fn setup_logger(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    struct CorkyLogger {
        max_level: LevelFilter,
        color: bool,
        journal: bool,
    }

    impl log::Log for CorkyLogger {
        fn enabled(&self, metadata: &Metadata) -> bool {
            metadata.level() <= self.max_level
        }

        fn log(&self, record: &Record) {
            if !self.enabled(record.metadata()) {
                return;
            }

            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let secs = now.as_secs() % 86400;
            let h = secs / 3600;
            let m = (secs % 3600) / 60;
            let s = secs % 60;
            let timestamp = if self.color {
                format!("{h:02}:{m:02}:{s:02} UTC")
            } else {
                format!("unix_ms={}", now.as_millis())
            };

            let msg = record.args().to_string();

            const RESET: &str = "\x1b[0m";
            const GRAY: &str = "\x1b[90m";
            const RED: &str = "\x1b[31m";
            const YELLOW: &str = "\x1b[33m";
            const CYAN: &str = "\x1b[36m";
            const GREEN: &str = "\x1b[32m";
            const BLUE: &str = "\x1b[34m";

            let (color, prefix) = match record.level() {
                Level::Error => (RED, "ERROR"),
                Level::Warn => (YELLOW, "WARN "),
                Level::Info => {
                    if msg.contains("Starting") || msg.contains("started") {
                        (GREEN, "START")
                    } else if msg.contains("Shutdown")
                        || msg.contains("shutdown")
                        || msg.contains("TERMINATE")
                    {
                        (BLUE, "STOP ")
                    } else if msg.contains("bound to") || msg.contains("Broker loop started") {
                        (CYAN, "BIND ")
                    } else if msg.contains("Forwarding") || msg.contains("Received from") {
                        (CYAN, "MSG  ")
                    } else {
                        (GRAY, "INFO ")
                    }
                }
                Level::Debug => (GRAY, "DEBUG"),
                Level::Trace => (GRAY, "TRACE"),
            };

            if self.color {
                println!("{color}{timestamp} [{prefix}] {msg}{RESET}");
            } else {
                println!(
                    "{}{timestamp} [{prefix}] {msg}",
                    journal_prefix(self.journal, record.level())
                );
            }
        }

        fn flush(&self) {}
    }

    let level = if std::env::var("RUST_LOG").is_ok() {
        // Respect RUST_LOG if set
        match std::env::var("RUST_LOG")
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "trace" => LevelFilter::Trace,
            "debug" => LevelFilter::Debug,
            "info" => LevelFilter::Info,
            "warn" => LevelFilter::Warn,
            "error" => LevelFilter::Error,
            _ => LevelFilter::Info,
        }
    } else {
        match config.logging.level.to_lowercase().as_str() {
            "trace" => LevelFilter::Trace,
            "debug" => LevelFilter::Debug,
            "info" => LevelFilter::Info,
            "warn" => LevelFilter::Warn,
            "error" => LevelFilter::Error,
            _ => LevelFilter::Info,
        }
    };

    log::set_boxed_logger(Box::new(CorkyLogger {
        max_level: level,
        color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        journal: stdout_is_journal(),
    }))
    .map(|()| log::set_max_level(level))?;
    Ok(())
}

//
// -------------------------- Socket configuration -----------------------------
//

fn configure_socket(socket: &zmq::Socket) -> Result<(), zmq::Error> {
    socket.set_sndhwm(10_000)?; // Send high water mark (default 1000)
    socket.set_rcvhwm(10_000)?; // Receive high water mark
    socket.set_linger(1000)?; // 1s linger on close
    socket.set_tcp_keepalive(1)?; // Enable TCP keepalive
    socket.set_tcp_keepalive_idle(60)?;
    socket.set_tcp_keepalive_intvl(10)?;
    Ok(())
}

//
// Application frames can contain chart captions, authenticated commands or opaque binary
// data. Only the protocol verb and frame lengths belong in routine broker diagnostics.
fn known_command(payload: &[u8]) -> Option<&'static str> {
    fn trim(bytes: &[u8]) -> &[u8] {
        bytes.trim_ascii_start()
    }
    fn token(bytes: &[u8]) -> Option<(&str, &[u8])> {
        let mut value = serde_json::Deserializer::from_slice(trim(bytes)).into_iter::<&str>();
        let word = value.next()?.ok()?;
        Some((word, trim(&trim(bytes)[value.byte_offset()..])))
    }
    let prefix = &payload[..payload.len().min(256)];
    let (status, tail) = token(trim(prefix).strip_prefix(b"[")?)?;
    let (command, tail) = token(tail.strip_prefix(b",")?)?;
    if status != "ok" || !tail.starts_with(b",") {
        return None;
    }
    match command {
        "render_chart" => Some("render_chart"),
        "send_message" => Some("send_message"),
        "delivery_ack" => Some("delivery_ack"),
        _ => None,
    }
}

// At trace level a bounded public OHLCV/color sample remains available for chart debugging.
// The allowlist applies to every displayed value, including malformed rows or color entries.
fn chart_preview(chart: &Value) -> String {
    fn sample(
        values: &[Value],
        head: usize,
        tail: usize,
        clean: impl Fn(&Value) -> Value,
    ) -> Value {
        if values.len() <= head + tail {
            return Value::Array(values.iter().map(clean).collect());
        }
        let mut result: Vec<_> = values[..head].iter().map(&clean).collect();
        result.push(Value::String(format!(
            "... ({} more) ...",
            values.len() - head - tail
        )));
        result.extend(values[values.len() - tail..].iter().map(clean));
        Value::Array(result)
    }
    let mut view = serde_json::Map::new();
    if let Some(rows) = chart.get("data").and_then(Value::as_array) {
        view.insert(
            "data".into(),
            sample(rows, 1, 1, |row| {
                row.as_array().map_or(Value::Null, |r| {
                    Value::Array(
                        r.iter()
                            .take(6)
                            .map(|v| {
                                if v.is_number() {
                                    v.clone()
                                } else {
                                    Value::Null
                                }
                            })
                            .collect(),
                    )
                })
            }),
        );
    }
    for field in ["candle_colors", "volume_colors"] {
        if let Some(colors) = chart.get(field).and_then(Value::as_array) {
            view.insert(
                field.into(),
                sample(colors, 3, 1, |v| {
                    v.as_str()
                        .filter(|s| {
                            (s.len() == 7 || s.len() == 9)
                                && s.starts_with('#')
                                && s.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
                        })
                        .map_or(Value::Null, |s| Value::String(s.into()))
                }),
            );
        }
    }
    Value::Object(view).to_string()
}

fn message_diagnostic(parts: &[Vec<u8>], trace: bool) -> String {
    let bytes: usize = parts.iter().map(Vec::len).sum();
    let body = parts.last().map_or(&[][..], Vec::as_slice);
    let command = known_command(body).unwrap_or("unknown");
    let mut summary = format!("frames={} bytes={bytes} command={command}", parts.len());
    if trace && command == "render_chart" && body.len() <= TRACE_CHART_BYTE_LIMIT {
        if let Some(view) = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|value| value.get(2).map(chart_preview))
        {
            summary.push_str(" chart=");
            summary.push_str(&view);
        }
    }
    summary
}

fn format_message(parts: &[Vec<u8>]) -> String {
    message_diagnostic(parts, log::log_enabled!(log::Level::Trace))
}

//
// ------------------------------ Proxy ----------------------------------------
//

fn run_proxy(
    context: &zmq::Context,
    config: &Config,
    control_endpoint: &str,
) -> Result<(), zmq::Error> {
    let mut xsub_socket = context.socket(zmq::XSUB)?;
    configure_socket(&xsub_socket)?;
    xsub_socket.bind(&config.network.proxy_xsub_endpoint)?;
    info!("(Proxy) XSUB bound to {}", config.network.proxy_xsub_endpoint);

    let mut xpub_socket = context.socket(zmq::XPUB)?;
    configure_socket(&xpub_socket)?;
    xpub_socket.bind(&config.network.proxy_xpub_endpoint)?;
    info!("(Proxy) XPUB bound to {}", config.network.proxy_xpub_endpoint);

    // Control socket for steerable proxy
    let mut control_socket = context.socket(zmq::PAIR)?;
    control_socket.set_linger(0)?;
    control_socket.bind(control_endpoint)?;

    info!("(Proxy) Starting XSUB/XPUB forwarder...");
    zmq::proxy_steerable(&mut xpub_socket, &mut xsub_socket, &mut control_socket)
}

//
// ------------------------------ Broker ---------------------------------------
//

fn forward_message(src: &zmq::Socket, dst: &zmq::Socket, src_name: &str, dst_name: &str) {
    match src.recv_multipart(0) {
        Ok(message) => {
            if log::log_enabled!(log::Level::Debug) {
                debug!(
                    "(Broker) Forwarding {} -> {}: {}",
                    src_name,
                    dst_name,
                    format_message(&message)
                );
            }
            match dst.send_multipart(&message, zmq::DONTWAIT) {
                Ok(_) => {}
                Err(zmq::Error::EAGAIN) => {
                    warn!("(Broker) send would block source={src_name} target={dst_name} {}", format_message(&message));
                }
                Err(e) => {
                    error!(
                        "(Broker) Error forwarding {} -> {}: {}",
                        src_name, dst_name, e
                    );
                }
            }
        }
        Err(zmq::Error::EINTR) => {
            // Interrupted by signal, not an error
        }
        Err(e) => error!("(Broker) Error receiving from {}: {}", src_name, e),
    }
}

fn route_worker_message(worker_router: &zmq::Socket, client_router: &zmq::Socket) {
    match worker_router.recv_multipart(0) {
        Ok(message) => {
            if message.len() < 2 {
                warn!(
                    "(Broker) Worker message too short ({} frames): {}",
                    message.len(),
                    format_message(&message)
                );
                return;
            }

            // The original multipart message already includes the ROUTER identity for its echo.
            let payload = &message[1..];

            if log::log_enabled!(log::Level::Debug) {
                debug!(
                    "(Broker) Received from worker_router: {}",
                    format_message(&message)
                );
            }

            // Echo back to the worker (for testing/acknowledgment)
            match worker_router.send_multipart(&message, zmq::DONTWAIT) {
                Ok(_) => {}
                Err(zmq::Error::EAGAIN) => {
                    warn!("(Broker) send would block route=worker_echo {}", format_message(&message));
                }
                Err(e) => {
                    error!("(Broker) Error echoing to worker: {}", e);
                }
            }

            // Forward to client_router if there's a valid routing identity
            if payload.len() >= 2 {
                match client_router.send_multipart(payload, zmq::DONTWAIT) {
                    Ok(_) => {}
                    Err(zmq::Error::EAGAIN) => {
                        warn!("(Broker) send would block route=client_router {}", format_message(&message));
                    }
                    Err(e) => {
                        debug!("(Broker) Cannot forward to client: {}", e);
                    }
                }
            }
        }
        Err(zmq::Error::EINTR) => {
            // Interrupted by signal, not an error
        }
        Err(e) => error!("(Broker) Error receiving from worker_router: {}", e),
    }
}

fn route_direct_message(router: &zmq::Socket) {
    match router.recv_multipart(0) {
        Ok(msg) => {
            if log::log_enabled!(log::Level::Debug) {
                debug!(
                    "(Broker) Received from direct_router: {}",
                    format_message(&msg)
                );
            }

            if msg.len() == 3 {
                // Protocol: client sends [target_id, payload] via DEALER.
                // ROUTER prepends sender identity → [sender_id, target_id, payload].
                let sender_id = &msg[0];
                let target_id = &msg[1];
                let payload = &msg[2];

                match router.send_multipart([target_id, sender_id, payload], zmq::DONTWAIT) {
                    Ok(_) => {}
                    Err(zmq::Error::EAGAIN) => {
                        warn!("(Broker) send would block route=direct_router {}", format_message(&msg));
                    }
                    Err(e) => {
                        error!("(Broker) Error sending to direct_router: {}", e);
                    }
                }
            } else {
                warn!(
                    "(Broker) Unexpected direct_router message ({} frames): {}",
                    msg.len(),
                    format_message(&msg)
                );
            }
        }
        Err(zmq::Error::EINTR) => {
            // Interrupted by signal, not an error
        }
        Err(e) => error!("(Broker) Error receiving from direct_router: {}", e),
    }
}

fn run_broker(
    context: &zmq::Context,
    config: &Config,
    shutdown: &Arc<AtomicBool>,
) -> Result<(), zmq::Error> {
    // (1) ROUTER for direct client<->client messaging
    let direct_router = context.socket(zmq::ROUTER)?;
    configure_socket(&direct_router)?;
    direct_router.bind(&config.network.client_to_client_endpoint)?;
    info!(
        "(Broker) direct_router (ROUTER) bound to {}",
        config.network.client_to_client_endpoint
    );

    // (2) Client-facing ROUTER (frontend)
    let client_router = context.socket(zmq::ROUTER)?;
    configure_socket(&client_router)?;
    client_router.set_router_mandatory(true)?; // Fail if routing identity doesn't exist
    client_router.bind(&config.network.client_facing_endpoint)?;
    info!(
        "(Broker) client_router (ROUTER) bound to {}",
        config.network.client_facing_endpoint
    );

    // (3) Worker-facing ROUTER (backend)
    let worker_router = context.socket(zmq::ROUTER)?;
    configure_socket(&worker_router)?;
    worker_router.bind(&config.network.worker_facing_endpoint)?;
    info!(
        "(Broker) worker_router (ROUTER) bound to {}",
        config.network.worker_facing_endpoint
    );

    info!("(Broker) Broker loop started. Polling for messages...");

    let mut poll_items = [
        direct_router.as_poll_item(zmq::POLLIN),
        client_router.as_poll_item(zmq::POLLIN),
        worker_router.as_poll_item(zmq::POLLIN),
    ];

    loop {
        if shutdown.load(Ordering::SeqCst) {
            info!("(Broker) Shutdown requested...");
            return Ok(());
        }

        match zmq::poll(&mut poll_items, POLL_TIMEOUT_MS) {
            Ok(_) => {}
            Err(zmq::Error::EINTR) => continue, // Signal interrupted, just retry
            Err(e) => return Err(e),
        }

        for (idx, poll_item) in poll_items.iter().enumerate() {
            if !poll_item.is_readable() {
                continue;
            }
            match idx {
                IDX_DIRECT_ROUTER => route_direct_message(&direct_router),
                IDX_CLIENT_ROUTER => forward_message(
                    &client_router,
                    &worker_router,
                    "client_router",
                    "worker_router",
                ),
                IDX_WORKER_ROUTER => route_worker_message(&worker_router, &client_router),
                unexpected => {
                    error!("(Broker) Unexpected poll index {}, skipping", unexpected);
                }
            }
        }
    }
}

//
// --------------------------------- main --------------------------------------
//

fn main() {
    let result = panic::catch_unwind(|| {
        run_main();
    });

    if let Err(e) = result {
        eprintln!("FATAL: Panic caught: {:?}", e);
        std::process::exit(1);
    }
}

fn run_main() {
    // 1) Load configuration and initialize logging
    let config = load_config().unwrap_or_else(|e| {
        eprintln!("Config error: {}. Using defaults.", e);
        Config::default()
    });
    if let Err(e) = setup_logger(&config) {
        eprintln!("Failed to initialize logger: {}", e);
        std::process::exit(1);
    }
    info!("ZMQ Combined Proxy & Broker (Rust Version) - Starting...");

    // 2) Set up signal handling for graceful shutdown
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_handler = Arc::clone(&shutdown);
    if let Err(e) = ctrlc::set_handler(move || {
        info!("Shutdown signal received...");
        shutdown_handler.store(true, Ordering::SeqCst);
    }) {
        error!("Failed to set Ctrl-C handler: {}. Graceful shutdown via Ctrl-C disabled.", e);
    }

    // 3) Create a global ZMQ context
    let context = zmq::Context::new();

    // 4) Start XSUB/XPUB proxy in a background thread
    let ctx_for_proxy = context.clone();
    let config_for_proxy = config.clone();
    let shutdown_proxy = Arc::clone(&shutdown);
    let control_endpoint = PROXY_CONTROL_ENDPOINT.to_string();
    let proxy_thread = thread::Builder::new()
        .name("proxy-thread".to_string())
        .spawn(move || {
            let mut retries = 0u32;
            while !shutdown_proxy.load(Ordering::SeqCst) {
                match run_proxy(&ctx_for_proxy, &config_for_proxy, &control_endpoint) {
                    Ok(_) => break,
                    Err(_) if shutdown_proxy.load(Ordering::SeqCst) => break,
                    Err(e) => {
                        retries += 1;
                        error!("(Proxy) Error: {} (attempt {}/{})", e, retries, MAX_RETRIES);
                        if retries >= MAX_RETRIES {
                            error!("(Proxy) Exceeded max retries, shutting down");
                            shutdown_proxy.store(true, Ordering::SeqCst);
                            break;
                        }
                        let backoff = (RETRY_BACKOFF_MS * 2u64.pow(retries - 1)).min(MAX_BACKOFF_MS);
                        thread::sleep(Duration::from_millis(backoff));
                    }
                }
            }
        });

    let proxy_handle = match proxy_thread {
        Ok(handle) => Some(handle),
        Err(e) => {
            error!("(Main) Failed to spawn proxy thread: {}. Running without proxy.", e);
            None
        }
    };

    // 5) Run the broker loop with auto-recovery
    let shutdown_broker = Arc::clone(&shutdown);
    let mut retries = 0u32;
    while !shutdown_broker.load(Ordering::SeqCst) {
        match run_broker(&context, &config, &shutdown_broker) {
            Ok(_) => break,
            Err(_) if shutdown_broker.load(Ordering::SeqCst) => break,
            Err(e) => {
                retries += 1;
                error!("(Broker) Error: {} (attempt {}/{})", e, retries, MAX_RETRIES);
                if retries >= MAX_RETRIES {
                    error!("(Broker) Exceeded max retries, shutting down");
                    shutdown.store(true, Ordering::SeqCst);
                    break;
                }
                let backoff = (RETRY_BACKOFF_MS * 2u64.pow(retries - 1)).min(MAX_BACKOFF_MS);
                thread::sleep(Duration::from_millis(backoff));
            }
        }
    }

    // 6) Signal proxy thread to terminate and join
    if let Some(handle) = proxy_handle {
        // Send TERMINATE command to steerable proxy
        match context.socket(zmq::PAIR) {
            Ok(control_socket) => {
                let _ = control_socket.set_linger(0);
                if let Err(e) = control_socket.connect(PROXY_CONTROL_ENDPOINT) {
                    warn!("(Main) Failed to connect to proxy control socket: {}", e);
                } else if let Err(e) = control_socket.send("TERMINATE", 0) {
                    warn!("(Main) Failed to send TERMINATE to proxy: {}", e);
                } else {
                    info!("(Main) Sent TERMINATE to proxy");
                }
            }
            Err(e) => {
                warn!("(Main) Failed to create proxy control socket: {}", e);
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if handle.is_finished() {
                match handle.join() {
                    Ok(_) => info!("(Main) Proxy thread exited cleanly"),
                    Err(e) => error!("(Main) Proxy thread panicked: {:?}", e),
                }
                break;
            }
            if std::time::Instant::now() >= deadline {
                warn!("(Main) Proxy thread did not exit within 5s, abandoning join");
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    info!("(Main) Graceful shutdown complete.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_malformed_shared_config_reports_its_location_without_echoing_private_fields() {
        let err = parse_config("[logging]\nlevel = \"private-fixture")
            .err()
            .unwrap();
        assert!(err.contains("line 2") && !err.contains("private-fixture"));
    }

    #[test]
    fn broker_diagnostics_are_bounded_and_do_not_log_message_contents_or_routing_identities() {
        let private = "PRIVATE-fixture\nnext-line";
        for body in [
            serde_json::to_vec(
                &json!(["ok", "send_message", {"text": private, "chat_id": 5559876}]),
            )
            .unwrap(),
            serde_json::to_vec(&json!(["ok", "delivery_ack", {"detail": private}])).unwrap(),
            private.as_bytes().to_vec(),
            vec![255; 4_000_000],
        ] {
            let frames = vec![private.as_bytes().to_vec(), vec![0; 4], body];
            let summary = format_message(&frames);
            assert!(
                summary.contains("frames=3") && summary.contains("bytes="),
                "{summary:.160}"
            );
            assert!(
                summary.len() < 256
                    && !summary.contains("PRIVATE")
                    && !summary.contains("5559876")
                    && !summary.contains('\n')
            );
        }
    }

    #[test]
    fn chart_and_ack_frames_keep_their_identity_order_and_binary_contents_across_the_broker() {
        let context = zmq::Context::new();
        let worker_router = context.socket(zmq::ROUTER).unwrap();
        let client_router = context.socket(zmq::ROUTER).unwrap();
        let worker = context.socket(zmq::DEALER).unwrap();
        let client = context.socket(zmq::DEALER).unwrap();
        for socket in [&worker_router, &client_router, &worker, &client] {
            socket.set_linger(0).unwrap();
            socket.set_rcvtimeo(2000).unwrap();
        }
        worker_router.bind("inproc://chart-workers").unwrap();
        client_router.bind("inproc://chart-clients").unwrap();
        client_router.set_router_mandatory(true).unwrap();
        worker.set_identity(b"render").unwrap();
        client.set_identity(b"alerts").unwrap();
        worker.connect("inproc://chart-workers").unwrap();
        client.connect("inproc://chart-clients").unwrap();
        client.send("ready", 0).unwrap();
        assert_eq!(client_router.recv_multipart(0).unwrap()[0], b"alerts");
        for body in [
            b"\x89PNG\r\n\x1a\n\0\xff".as_slice(),
            "blue → yellow · o".as_bytes(),
        ] {
            let frames = [b"alerts".as_slice(), b"", body];
            worker.send_multipart(frames, 0).unwrap();
            route_worker_message(&worker_router, &client_router);
            assert_eq!(worker.recv_multipart(0).unwrap(), frames);
            assert_eq!(client.recv_multipart(0).unwrap(), frames[1..]);
        }
        assert!(matches!(
            client.recv_multipart(zmq::DONTWAIT),
            Err(zmq::Error::EAGAIN)
        ));
        assert!(matches!(
            worker.recv_multipart(zmq::DONTWAIT),
            Err(zmq::Error::EAGAIN)
        ));
    }

    #[test]
    fn trace_only_exposes_bounded_numeric_chart_rows_and_valid_colors() {
        let secret = "PRIVATE-fixture";
        let chart = json!({"title":secret,"desc":secret, "chat_id":5559876,
            "data":[[1,2,3,4,5,6,secret],[secret,9]], "candle_colors":["#aa9881",secret],
            "volume_colors":[{"name":secret}], "studies":{"note":secret}});
        let raw = serde_json::to_vec(&json!(["ok", "render_chart", chart])).unwrap();
        let trace = message_diagnostic(&[raw.clone()], true);
        assert!(
            trace.contains("command=render_chart")
                && trace.contains("#aa9881")
                && trace.contains("[1,2,3,4,5,6]")
        );
        assert!(!trace.contains(secret) && !trace.contains("5559876") && !trace.contains('\n'));
        assert!(!message_diagnostic(&[raw.clone()], false).contains("#aa9881"));
        let large =
            serde_json::to_vec(&json!(["ok","render_chart",{"desc": "p".repeat(2_000_000)}]))
                .unwrap();
        assert!(message_diagnostic(&[large], true).ends_with("command=render_chart"));
        assert!(
            message_diagnostic(&[b" [ \"ok\" ,  \"send_message\" , {}".to_vec()], true)
                .contains("command=send_message")
        );
        assert!(
            message_diagnostic(&[b"[\"ok\",\"send_message\"x".to_vec()], true)
                .contains("command=unknown")
        );
    }

    #[test]
    fn a_small_chart_keeps_all_public_samples_and_an_unknown_triplet_only_records_its_shape() {
        let small =
            json!({"data":[[1,2,3,4,5,6],[7,8,9,10,11,12]], "candle_colors":["#000000","#ffffff"]});
        let view: Value = serde_json::from_str(&chart_preview(&small)).unwrap();
        assert_eq!(view, small);
        let nested = json!(["qb-python", "rustcharts", ["ok", {"x": 1}]]);
        let bytes = serde_json::to_vec(&nested).unwrap();
        assert_eq!(
            message_diagnostic(&[bytes.clone()], true),
            format!("frames=1 bytes={} command=unknown", bytes.len())
        );
    }

    #[test]
    fn crop_large_row_list_first_and_last() {
        // data: many rows -> expect 1 head, ellipsis, 1 tail
        let mut rows: Vec<Value> = Vec::new();
        for i in 0..35 {
            rows.push(json!([i, i + 1, i + 2, i + 3, i + 4, i + 5]));
        }
        let v = json!({ "data": rows });
        let s = chart_preview(&v);
        let rendered: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(
            rendered["data"],
            json!([
                [0, 1, 2, 3, 4, 5],
                "... (33 more) ...",
                [34, 35, 36, 37, 38, 39]
            ])
        );
    }

    #[test]
    fn crop_large_scalar_list_show_head_tail() {
        let colors: Vec<Value> = (0..64)
            .map(|i| Value::String(format!("#{:06X}", i)))
            .collect();
        let v = json!({ "candle_colors": colors });
        let s = chart_preview(&v);
        assert!(
            s.matches("... (").count() >= 1,
            "expected an ellipsis for large scalar arrays"
        );
    }
}
