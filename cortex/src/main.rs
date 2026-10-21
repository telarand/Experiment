//! Cortex — host-side process for PureMind OS.
//!
//! Sends `CortexRequest` frames (EtherType 0x88B5, magic "PMOS") to a QEMU
//! guest over QEMU's `-netdev socket,listen=127.0.0.1:1234` TCP channel.
//!
//! Std only, no async: one persistent `TcpStream` carries every frame.

use std::env;
use std::io::{self, Write};
use std::net::TcpStream;
use std::process;
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Defaults
// ---------------------------------------------------------------------------

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 1234;
const DEFAULT_COUNT: u32 = 1;
const DEFAULT_INTERVAL_MS: u64 = 1000;
const DEFAULT_PAYLOAD: &str = "PMOS-CORTEX";
const DEFAULT_SOURCE: u32 = 192;
const DEFAULT_TARGET: u32 = 1;
const DEFAULT_PRIORITY: u32 = 10;

/// QEMU may not be listening yet, so keep retrying for ~30 s.
const CONNECT_ATTEMPTS: u32 = 60;
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

/// Total Ethernet frame length (no FCS), including the 32-byte payload.
const FRAME_LEN: usize = 66;
/// Ethernet minimum frame size without FCS; shorter frames must be padded.
const MIN_FRAME_LEN: usize = 60;
const _: () = assert!(FRAME_LEN >= MIN_FRAME_LEN);

const DST_MAC: [u8; 6] = [0xFF; 6]; // broadcast: e1000 RX filter accepts only this
const SRC_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x57];
const ETHERTYPE: u16 = 0x88B5;
const MAGIC: [u8; 4] = *b"PMOS";
const VERSION: u8 = 1;
const SIGNAL_CORTEX_REQUEST: u8 = 8;

const OFF_ETHERTYPE: usize = 12;
const OFF_MAGIC: usize = 14;
const OFF_VERSION: usize = 18;
const OFF_SIGNAL: usize = 19;
const OFF_RESERVED: usize = 20;
const OFF_SOURCE_ID: usize = 22;
const OFF_TARGET_ID: usize = 26;
const OFF_PRIORITY: usize = 30;
const OFF_PAYLOAD: usize = 34;
const PAYLOAD_LEN: usize = 32;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

struct Config {
    host: String,
    port: u16,
    count: u32,
    interval_ms: u64,
    /// The payload text, already truncated to `PAYLOAD_LEN` bytes.
    payload_text: String,
    source: u32,
    target: u32,
    priority: u32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            host: DEFAULT_HOST.to_string(),
            port: DEFAULT_PORT,
            count: DEFAULT_COUNT,
            interval_ms: DEFAULT_INTERVAL_MS,
            payload_text: DEFAULT_PAYLOAD.to_string(),
            source: DEFAULT_SOURCE,
            target: DEFAULT_TARGET,
            priority: DEFAULT_PRIORITY,
        }
    }
}

impl Config {
    fn from_args(args: Vec<String>) -> Result<Config, String> {
        let mut cfg = Config::default();
        let mut it = args.into_iter();

        while let Some(arg) = it.next() {
            // Accept both `--key value` and `--key=value`.
            let (key, inline) = match arg.split_once('=') {
                Some((k, v)) => (k.to_string(), Some(v.to_string())),
                None => (arg.clone(), None),
            };

            let mut value = |key: &str| -> Result<String, String> {
                match inline.clone() {
                    Some(v) => Ok(v),
                    None => it
                        .next()
                        .ok_or_else(|| format!("option {key} needs a value")),
                }
            };

            match key.as_str() {
                "--count" => cfg.count = parse_u32("--count", &value("--count")?)?,
                "--interval" => {
                    cfg.interval_ms = parse_u64("--interval", &value("--interval")?)?
                }
                "--payload" => cfg.payload_text = truncate_text(&value("--payload")?),
                "--port" => {
                    let raw = value("--port")?;
                    let p = parse_u64("--port", &raw)?;
                    if p == 0 || p > u16::MAX as u64 {
                        return Err(format!("--port out of range (1..=65535): {p}"));
                    }
                    cfg.port = p as u16;
                }
                "--host" => cfg.host = value("--host")?,
                "--source" => cfg.source = parse_u32("--source", &value("--source")?)?,
                "--target" => cfg.target = parse_u32("--target", &value("--target")?)?,
                "--priority" => cfg.priority = parse_u32("--priority", &value("--priority")?)?,
                "--help" | "-h" => {
                    print_usage();
                    process::exit(0);
                }
                other => return Err(format!("unknown option: {other}")),
            }
        }

        Ok(cfg)
    }

    fn addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

fn parse_u32(what: &str, raw: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .map_err(|_| format!("invalid value for {what}: {raw:?} (expected u32)"))
}

fn parse_u64(what: &str, raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("invalid value for {what}: {raw:?} (expected unsigned integer)"))
}

/// Truncate the payload text to `PAYLOAD_LEN` bytes on a char boundary and
/// keep only the leading NUL-free portion for display.
fn truncate_text(text: &str) -> String {
    let mut end = text.len().min(PAYLOAD_LEN);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

// ---------------------------------------------------------------------------
// Frame building
// ---------------------------------------------------------------------------

fn build_frame(cfg: &Config) -> [u8; FRAME_LEN] {
    // All-zero buffer: reserved field stays 0, payload tail is zero-filled.
    let mut f = [0u8; FRAME_LEN];

    f[0..6].copy_from_slice(&DST_MAC);
    f[6..12].copy_from_slice(&SRC_MAC);
    f[OFF_ETHERTYPE..OFF_ETHERTYPE + 2].copy_from_slice(&ETHERTYPE.to_be_bytes());
    f[OFF_MAGIC..OFF_MAGIC + 4].copy_from_slice(&MAGIC);
    f[OFF_VERSION] = VERSION;
    f[OFF_SIGNAL] = SIGNAL_CORTEX_REQUEST;
    f[OFF_RESERVED..OFF_RESERVED + 2].copy_from_slice(&0u16.to_be_bytes());
    f[OFF_SOURCE_ID..OFF_SOURCE_ID + 4].copy_from_slice(&cfg.source.to_be_bytes());
    f[OFF_TARGET_ID..OFF_TARGET_ID + 4].copy_from_slice(&cfg.target.to_be_bytes());
    f[OFF_PRIORITY..OFF_PRIORITY + 4].copy_from_slice(&cfg.priority.to_be_bytes());

    let bytes = cfg.payload_text.as_bytes();
    let n = bytes.len().min(PAYLOAD_LEN);
    f[OFF_PAYLOAD..OFF_PAYLOAD + n].copy_from_slice(&bytes[..n]);

    // FRAME_LEN (66) already exceeds MIN_FRAME_LEN (60), so the frame is
    // never padded beyond its natural size; the tail is zero-filled above.
    f
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn main() {
    let cfg = match Config::from_args(env::args().skip(1).collect()) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("cortex: {e}");
            print_usage();
            process::exit(1);
        }
    };

    if let Err(e) = run(&cfg) {
        eprintln!("cortex: {e}");
        process::exit(1);
    }
}

fn run(cfg: &Config) -> Result<(), String> {
    let addr = cfg.addr();
    let mut stream = connect_with_retry(&addr)?;

    // Small frames; don't let Nagle delay them.
    let _ = stream.set_nodelay(true);

    let frame = build_frame(cfg);

    for i in 1..=cfg.count {
        // 4-byte big-endian length prefix (Ethernet frame length only).
        let mut out = Vec::with_capacity(4 + FRAME_LEN);
        out.extend_from_slice(&(FRAME_LEN as u32).to_be_bytes());
        out.extend_from_slice(&frame);

        if let Err(e) = stream.write_all(&out).and_then(|_| stream.flush()) {
            return Err(match e.kind() {
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted => format!(
                    "connection to {addr} closed by the guest while sending frame {i}/{} (broken pipe)",
                    cfg.count
                ),
                _ => format!("write failed on frame {i}/{} to {addr}: {e}", cfg.count),
            });
        }

        println!(
            "cortex: frame {}/{} sent ({} bytes, payload=\"{}\")",
            i, cfg.count, FRAME_LEN, cfg.payload_text
        );

        if i < cfg.count && cfg.interval_ms > 0 {
            thread::sleep(Duration::from_millis(cfg.interval_ms));
        }
    }

    Ok(())
}

fn connect_with_retry(addr: &str) -> Result<TcpStream, String> {
    for attempt in 1..=CONNECT_ATTEMPTS {
        match TcpStream::connect(addr) {
            Ok(s) => {
                println!("cortex: connected to {addr} (attempt {attempt}/{CONNECT_ATTEMPTS})");
                return Ok(s);
            }
            Err(e) => {
                eprintln!("cortex: connect attempt {attempt}/{CONNECT_ATTEMPTS} to {addr} failed: {e}");
                if attempt < CONNECT_ATTEMPTS {
                    thread::sleep(CONNECT_RETRY_DELAY);
                }
            }
        }
    }
    Err(format!(
        "could not connect to {addr} after {CONNECT_ATTEMPTS} attempts (is QEMU listening?)"
    ))
}

fn print_usage() {
    println!(
        "\
cortex — PureMind OS host process (CortexRequest sender)

USAGE:
    cortex [OPTIONS]

OPTIONS:
    --host H        TCP host of the QEMU socket netdev      [default: {host}]
    --port P        TCP port of the QEMU socket netdev      [default: {port}]
    --count N       number of frames to send                [default: {count}]
    --interval MS   delay between frames, milliseconds      [default: {interval}]
    --payload TEXT  text placed into payload[0..32]         [default: {payload}]
    --source ID     source_id (host logical id, u32 BE)     [default: {source}]
    --target ID     target_id (1 = Thalamus, u32 BE)        [default: {target}]
    --priority P    priority (u32 BE)                       [default: {priority}]
    -h, --help      show this help

EXIT CODE:
    0 on success, 1 if the connection or a write failed.",
        host = DEFAULT_HOST,
        port = DEFAULT_PORT,
        count = DEFAULT_COUNT,
        interval = DEFAULT_INTERVAL_MS,
        payload = DEFAULT_PAYLOAD,
        source = DEFAULT_SOURCE,
        target = DEFAULT_TARGET,
        priority = DEFAULT_PRIORITY,
    );
}
