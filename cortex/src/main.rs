//! Cortex — host-side process for PureMind OS.
//!
//! Sends Ethernet frames (EtherType 0x88B5, magic "PMOS") to a QEMU guest
//! over QEMU's `-netdev socket,listen=127.0.0.1:1234` TCP channel.
//!
//! Two action modes:
//!   * frame mode (`--count`, the default)   — sends `CortexRequest` frames
//!     (signal_type = 8) with a text payload.
//!   * task mode (`--task FILE` / `--tasks DIR`) — executes shell tasks from
//!     JSON task files and sends one `TaskResult` frame (signal_type = 10)
//!     per task.
//!
//! Std only, no async, no external crates: one persistent `TcpStream` carries
//! every frame.

use std::env;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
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

/// How long to wait for the kernel's reply frame before failing in
/// `--receive` mode. The kernel polls e1000 and wakes the cortex neuron on
/// the scheduler's tick, so a couple of seconds is a comfortable budget.
const RX_TIMEOUT: Duration = Duration::from_secs(5);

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
const SIGNAL_TASK_RESULT: u8 = 10;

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

// TaskResult payload layout (bytes 0..2 of the 32-byte payload).
const PAYLOAD_TASK_ID: usize = 0;
const PAYLOAD_SUCCESS: usize = 1;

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
    /// Action mode: `--task` single task file path, or `None`.
    task_file: Option<String>,
    /// Action mode: `--tasks` directory of `*.json` task files, or `None`.
    tasks_dir: Option<String>,
    /// True only if `--count` was explicitly given (default is not an action
    /// conflict).
    count_specified: bool,
    /// `--receive` mode: send request frame(s), then read and print the
    /// kernel's CortexSignal response(s) on the same TCP connection.
    receive: bool,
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
            task_file: None,
            tasks_dir: None,
            count_specified: false,
            receive: false,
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
                "--count" => {
                    cfg.count = parse_u32("--count", &value("--count")?)?;
                    cfg.count_specified = true;
                }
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
                "--task" => cfg.task_file = Some(value("--task")?),
                "--tasks" => cfg.tasks_dir = Some(value("--tasks")?),
                "--receive" => cfg.receive = true,
                "--help" | "-h" => {
                    print_usage();
                    process::exit(0);
                }
                other => return Err(format!("unknown option: {other}")),
            }
        }

        // Action-mode conflict checks.
        if cfg.task_file.is_some() && cfg.tasks_dir.is_some() {
            return Err("--task and --tasks cannot be used together".into());
        }
        if cfg.count_specified && (cfg.task_file.is_some() || cfg.tasks_dir.is_some()) {
            return Err("--count cannot be combined with --task/--tasks".into());
        }

        Ok(cfg)
    }

    fn addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    fn in_task_mode(&self) -> bool {
        self.task_file.is_some() || self.tasks_dir.is_some()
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
// Task file (hand-rolled JSON parsing, std only, no serde)
// ---------------------------------------------------------------------------

struct TaskFile {
    task_id: u32,
    command: String,
    /// Exit code considered success (default 0).
    expect: u32,
    /// Informational only (not used to execute).
    weight: u32,
}

impl Default for TaskFile {
    fn default() -> Self {
        TaskFile {
            task_id: 0,
            command: String::new(),
            expect: 0,
            weight: 1,
        }
    }
}

/// Parse a single task object from JSON.
///
/// Accepted schema: `{"task_id":u32,"command":str,"expect":u32,"weight":u32}`
/// (expect/weight optional). Unknown fields are ignored, typical JSON
/// whitespace is accepted. Returns a clear error (never panics) on malformed
/// input or a missing required field (`task_id`, `command`).
fn parse_task_json(input: &str) -> Result<TaskFile, String> {
    let b = input.as_bytes();
    let mut pos = 0usize;
    skip_ws(b, &mut pos);

    if pos >= b.len() || b[pos] != b'{' {
        return Err(format!("expected a JSON object ('{{'), found trailing garbage at byte offset {pos}"));
    }
    pos += 1;

    let mut task = TaskFile::default();
    let mut seen_task_id = false;
    let mut seen_command = false;

    loop {
        skip_ws(b, &mut pos);
        if pos >= b.len() {
            return Err("unterminated JSON object: end of input before '}'".into());
        }
        if b[pos] == b'}' {
            pos += 1;
            break;
        }
        if b[pos] != b'"' {
            return Err(format!("expected a quoted field name at byte offset {pos}"));
        }

        let key = read_string(b, &mut pos)?;
        skip_ws(b, &mut pos);
        if pos >= b.len() || b[pos] != b':' {
            return Err(format!("expected ':' after field {key:?} at byte offset {pos}"));
        }
        pos += 1;
        skip_ws(b, &mut pos);

        match key.as_str() {
            "task_id" => {
                task.task_id = read_u32(b, &mut pos, &key)?;
                seen_task_id = true;
            }
            "command" => {
                task.command = read_string(b, &mut pos)?;
                seen_command = true;
            }
            "expect" => task.expect = read_u32(b, &mut pos, &key)?,
            "weight" => task.weight = read_u32(b, &mut pos, &key)?,
            _ => skip_value(b, &mut pos)?,
        }

        skip_ws(b, &mut pos);
        match b.get(pos) {
            Some(b',') => pos += 1,
            Some(b'}') => {
                pos += 1;
                break;
            }
            Some(&c) => return Err(format!("expected ',' or '}}' after field {key:?}, found byte 0x{c:02X} at offset {pos}")),
            None => return Err(format!("unterminated JSON object after field {key:?}: end of input before '}}'")),
        }
    }

    skip_ws(b, &mut pos);
    if pos < b.len() {
        return Err(format!("trailing content after JSON object at byte offset {pos}"));
    }
    if !seen_task_id {
        return Err("missing required field 'task_id'".into());
    }
    if !seen_command {
        return Err("missing required field 'command'".into());
    }
    Ok(task)
}

fn skip_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() && matches!(b[*pos], b' ' | b'\t' | b'\n' | b'\r') {
        *pos += 1;
    }
}

/// Read a JSON string. Handles the common escapes; `\uXXXX` is rejected.
fn read_string(b: &[u8], pos: &mut usize) -> Result<String, String> {
    if *pos >= b.len() || b[*pos] != b'"' {
        return Err(format!("expected a string at byte offset {pos}"));
    }
    *pos += 1;
    let mut out = String::new();
    loop {
        if *pos >= b.len() {
            return Err("unterminated string".into());
        }
        let c = b[*pos];
        match c {
            b'"' => {
                *pos += 1;
                return Ok(out);
            }
            b'\\' => {
                *pos += 1;
                if *pos >= b.len() {
                    return Err("unterminated escape sequence".into());
                }
                let e = b[*pos];
                let ch = match e {
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'/' => b'/',
                    b'b' => 0x08,
                    b'f' => 0x0C,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'u' => {
                        return Err("unsupported \\u escape in JSON string".into());
                    }
                    _ => return Err(format!("bad escape '\\{}' in JSON string", e as char)),
                };
                out.push(ch as char);
                *pos += 1;
            }
            _ => {
                out.push(c as char);
                *pos += 1;
            }
        }
    }
}

/// Read an unsigned integer value (schema numbers are u32). Detects overflow.
fn read_u32(b: &[u8], pos: &mut usize, field: &str) -> Result<u32, String> {
    let start = *pos;
    let mut val: u32 = 0;
    let mut any = false;
    while *pos < b.len() && b[*pos].is_ascii_digit() {
        let d = (b[*pos] - b'0') as u32;
        val = val
            .checked_mul(10)
            .and_then(|v| v.checked_add(d))
            .ok_or_else(|| format!("field {field:?} out of u32 range"))?;
        any = true;
        *pos += 1;
    }
    if !any {
        return Err(format!("expected a number for field {field:?} at byte offset {start}"));
    }
    Ok(val)
}

/// Skip over an arbitrary JSON value for an unknown field name. Only the
/// structural shape matters (nesting, strings, numbers, bare literals).
fn skip_value(b: &[u8], pos: &mut usize) -> Result<(), String> {
    if *pos >= b.len() {
        return Err("expected a value, reached end of input".into());
    }
    match b[*pos] {
        b'"' => {
            let _ = read_string(b, pos)?;
        }
        b'{' | b'[' => {
            // We are standing on an opening bracket; consume the whole
            // matching container. depth starts at 1 for this opening.
            let mut depth = 1usize;
            *pos += 1;
            loop {
                if *pos >= b.len() {
                    return Err("unterminated value".into());
                }
                match b[*pos] {
                    b'"' => {
                        let _ = read_string(b, pos)?;
                    }
                    b'{' | b'[' => {
                        depth += 1;
                        *pos += 1;
                    }
                    b'}' | b']' => {
                        *pos += 1;
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => *pos += 1,
                }
            }
        }
        b't' | b'f' | b'n' => {
            // true / false / null.
            while *pos < b.len() && b[*pos].is_ascii_alphabetic() {
                *pos += 1;
            }
        }
        c if c.is_ascii_digit() || c == b'-' => {
            // Number literal (integer or floating-point).
            while *pos < b.len()
                && (b[*pos].is_ascii_digit()
                    || matches!(b[*pos], b'-' | b'+' | b'.' | b'e' | b'E'))
            {
                *pos += 1;
            }
        }
        c => return Err(format!("unexpected character 0x{c:02X} in value at byte offset {pos}")),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Frame building
// ---------------------------------------------------------------------------

/// Build a frame from a common 14/20-byte header plus a caller-supplied
/// signal_type and payload (zero-padded to `PAYLOAD_LEN`).
fn frame_with_signal_and_payload(cfg: &Config, signal: u8, payload: &[u8]) -> [u8; FRAME_LEN] {
    // All-zero buffer: reserved field stays 0, payload tail is zero-filled.
    let mut f = [0u8; FRAME_LEN];

    f[0..6].copy_from_slice(&DST_MAC);
    f[6..12].copy_from_slice(&SRC_MAC);
    f[OFF_ETHERTYPE..OFF_ETHERTYPE + 2].copy_from_slice(&ETHERTYPE.to_be_bytes());
    f[OFF_MAGIC..OFF_MAGIC + 4].copy_from_slice(&MAGIC);
    f[OFF_VERSION] = VERSION;
    f[OFF_SIGNAL] = signal;
    f[OFF_RESERVED..OFF_RESERVED + 2].copy_from_slice(&0u16.to_be_bytes());
    f[OFF_SOURCE_ID..OFF_SOURCE_ID + 4].copy_from_slice(&cfg.source.to_be_bytes());
    f[OFF_TARGET_ID..OFF_TARGET_ID + 4].copy_from_slice(&cfg.target.to_be_bytes());
    f[OFF_PRIORITY..OFF_PRIORITY + 4].copy_from_slice(&cfg.priority.to_be_bytes());

    let n = payload.len().min(PAYLOAD_LEN);
    f[OFF_PAYLOAD..OFF_PAYLOAD + n].copy_from_slice(&payload[..n]);

    // FRAME_LEN (66) already exceeds MIN_FRAME_LEN (60), so the frame is
    // never padded beyond its natural size; the tail is zero-filled above.
    f
}

/// `CortexRequest` frame (signal_type = 8) with a text payload.
fn build_frame(cfg: &Config) -> [u8; FRAME_LEN] {
    frame_with_signal_and_payload(cfg, SIGNAL_CORTEX_REQUEST, cfg.payload_text.as_bytes())
}

/// `TaskResult` frame (signal_type = 10).
///
/// Payload: byte 0 = task_id (low byte of the u32), byte 1 = success (`1` if
/// the task succeeded else `0`), remaining payload bytes zero.
fn build_task_result_frame(cfg: &Config, task_id: u32, success: u8) -> [u8; FRAME_LEN] {
    let mut payload = [0u8; PAYLOAD_LEN];
    payload[PAYLOAD_TASK_ID] = task_id as u8;
    payload[PAYLOAD_SUCCESS] = success;
    frame_with_signal_and_payload(cfg, SIGNAL_TASK_RESULT, &payload)
}

// ---------------------------------------------------------------------------
// Task execution
// ---------------------------------------------------------------------------

/// Run a task's command through the Windows shell (`cmd /C <command>`).
///
/// Returns (exit code, success). Success is `true` only when the process
/// actually ran and its exit code equals `expect`. A spawn failure is an
/// error (-1, false).
fn execute_task(t: &TaskFile) -> (i64, bool) {
    match process::Command::new("cmd").args(["/C", &t.command]).status() {
        Ok(status) => {
            let code = status.code().unwrap_or(-1);
            let success = code >= 0 && (code as u32) == t.expect;
            (code as i64, success)
        }
        Err(_) => (-1, false),
    }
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

    if cfg.in_task_mode() {
        run_tasks(cfg, &mut stream)
    } else if cfg.receive {
        run_receive(cfg, &mut stream)
    } else {
        run_frames(cfg, &mut stream)
    }
}

/// Frame mode: send `CortexRequest` frames with an `--interval` delay.
fn run_frames(cfg: &Config, stream: &mut TcpStream) -> Result<(), String> {
    let addr = cfg.addr();
    let frame = build_frame(cfg);

    for i in 1..=cfg.count {
        send_frame_labelled(
            stream,
            &addr,
            &frame,
            &format!("frame {i}/{}", cfg.count),
        )?;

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

/// Task mode: load task files, execute each sequentially (`--interval` delay
/// between frames), and send one `TaskResult` frame per task.
fn run_tasks(cfg: &Config, stream: &mut TcpStream) -> Result<(), String> {
    let addr = cfg.addr();
    let tasks = load_tasks(cfg)?;

    for (idx, t) in tasks.iter().enumerate() {
        let success: u8 = {
            let (code, ok) = execute_task(t);
            println!(
                "cortex: task {} executed: {} -> exit {}, success={}",
                t.task_id, t.command, code, ok as u8
            );
            ok as u8
        };

        let frame = build_task_result_frame(cfg, t.task_id, success);
        send_frame_labelled(
            stream,
            &addr,
            &frame,
            &format!("task {} result", t.task_id),
        )?;

        println!(
            "cortex: task {} result sent ({} bytes, signal_type=10, task_id={}, success={})",
            t.task_id, FRAME_LEN, t.task_id, success
        );

        if idx + 1 < tasks.len() && cfg.interval_ms > 0 {
            thread::sleep(Duration::from_millis(cfg.interval_ms));
        }
    }

    Ok(())
}

/// Receive mode: send a `CortexRequest`, then read the kernel's
/// `CortexSignal` reply on the same connection and print it. Repeats
/// `--count` times with an `--interval` delay.
fn run_receive(cfg: &Config, stream: &mut TcpStream) -> Result<(), String> {
    let addr = cfg.addr();
    let request = build_frame(cfg);

    // A missing reply must not hang forever — fail clearly after a timeout.
    stream
        .set_read_timeout(Some(RX_TIMEOUT))
        .map_err(|e| format!("failed to set read timeout: {e}"))?;

    for i in 1..=cfg.count {
        send_frame_labelled(
            stream,
            &addr,
            &request,
            &format!("request {i}/{}", cfg.count),
        )?;
        println!(
            "cortex: request {}/{} sent (payload=\"{}\")",
            i, cfg.count, cfg.payload_text
        );

        let resp = read_frame(stream).map_err(|e| format!("waiting for reply {i}: {e}"))?;
        print_reply(i, cfg.count, &resp);

        if i < cfg.count && cfg.interval_ms > 0 {
            thread::sleep(Duration::from_millis(cfg.interval_ms));
        }
    }

    Ok(())
}

/// Read one `[4-byte BE length][frame]` record from the socket.
fn read_frame(stream: &mut TcpStream) -> Result<[u8; FRAME_LEN], String> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .map_err(|e| format!("read length prefix: {e}"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len != FRAME_LEN {
        return Err(format!("unexpected frame length {len} (expected {FRAME_LEN})"));
    }
    let mut frame = [0u8; FRAME_LEN];
    stream
        .read_exact(&mut frame)
        .map_err(|e| format!("read frame body: {e}"))?;
    Ok(frame)
}

/// Decode the fixed fields of a `CortexSignal` reply frame.
///
/// Returns `(signal, source_id, target_id, priority, payload)` where the
/// payload is stripped to the leading non-NUL, printable bytes.
fn decode_reply(frame: &[u8; FRAME_LEN]) -> (u8, u32, u32, u32, String) {
    let signal = frame[OFF_SIGNAL];
    let source = u32::from_be_bytes([
        frame[OFF_SOURCE_ID],
        frame[OFF_SOURCE_ID + 1],
        frame[OFF_SOURCE_ID + 2],
        frame[OFF_SOURCE_ID + 3],
    ]);
    let target = u32::from_be_bytes([
        frame[OFF_TARGET_ID],
        frame[OFF_TARGET_ID + 1],
        frame[OFF_TARGET_ID + 2],
        frame[OFF_TARGET_ID + 3],
    ]);
    let priority = u32::from_be_bytes([
        frame[OFF_PRIORITY],
        frame[OFF_PRIORITY + 1],
        frame[OFF_PRIORITY + 2],
        frame[OFF_PRIORITY + 3],
    ]);
    let payload: String = frame[OFF_PAYLOAD..OFF_PAYLOAD + PAYLOAD_LEN]
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '.'
            }
        })
        .collect();
    (signal, source, target, priority, payload)
}

/// Decode and print a `CortexSignal` reply frame.
fn print_reply(index: u32, total: u32, frame: &[u8; FRAME_LEN]) {
    let (signal, source, target, priority, payload) = decode_reply(frame);
    println!(
        "cortex: reply {}/{}: signal={}, source={}, target={}, priority={}, payload=\"{}\"",
        index, total, signal, source, target, priority, payload
    );
}

/// Resolve the ordered list of task file paths: a single `--task` file, or
/// every `*.json` in a `--tasks` directory (sorted for deterministic order).
fn task_file_paths(cfg: &Config) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    if let Some(file) = &cfg.task_file {
        if !Path::new(file).is_file() {
            return Err(format!("task file not found: {file}"));
        }
        paths.push(file.clone());
    }
    if let Some(dir) = &cfg.tasks_dir {
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("cannot read tasks dir {dir:?}: {e}"))?;
        let mut names: Vec<(String, String)> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("error reading tasks dir {dir:?}: {e}"))?;
            if entry
                .file_type()
                .map(|t| t.is_file())
                .unwrap_or(false)
                && entry
                    .file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .ends_with(".json")
            {
                let name = entry.file_name().to_string_lossy().to_string();
                names.push((entry.path().to_string_lossy().to_string(), name));
            }
        }
        names.sort_by(|a, b| a.1.cmp(&b.1));
        paths.extend(names.iter().map(|(p, _)| p.clone()));
    }
    Ok(paths)
}

/// Read and parse every task file into a Vec.
fn load_tasks(cfg: &Config) -> Result<Vec<TaskFile>, String> {
    let paths = task_file_paths(cfg)?;
    if paths.is_empty() {
        return Err("no task files to run: --task file missing or no *.json in --tasks dir".into());
    }
    let mut tasks = Vec::with_capacity(paths.len());
    for p in &paths {
        let text =
            std::fs::read_to_string(p).map_err(|e| format!("cannot read task file {p:?}: {e}"))?;
        let t = parse_task_json(&text).map_err(|e| format!("{p}: {e}"))?;
        tasks.push(t);
    }
    Ok(tasks)
}

/// Write one 4-byte big-endian length prefix + frame, reusing the existing
/// broken-pipe handling.
fn send_frame_labelled(
    stream: &mut TcpStream,
    addr: &str,
    frame: &[u8; FRAME_LEN],
    label: &str,
) -> Result<(), String> {
    // 4-byte big-endian length prefix (Ethernet frame length only).
    let mut out = Vec::with_capacity(4 + FRAME_LEN);
    out.extend_from_slice(&(FRAME_LEN as u32).to_be_bytes());
    out.extend_from_slice(frame);

    if let Err(e) = stream.write_all(&out).and_then(|_| stream.flush()) {
        return Err(match e.kind() {
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted => {
                format!("connection to {addr} closed by the guest while sending {label} (broken pipe)")
            }
            _ => format!("write failed while sending {label} to {addr}: {e}"),
        });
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
cortex — PureMind OS host process (CortexRequest / TaskResult sender)

USAGE:
    cortex [OPTIONS]
    cortex --task FILE [OPTIONS]
    cortex --tasks DIR [OPTIONS]

ACTION MODES (mutually exclusive):
    --count N       frames to send                          [default: {count}]
    --task FILE     run one JSON task file, send a TaskResult, exit
    --tasks DIR     run every *.json in DIR sequentially, one TaskResult each
    --receive       send CortexRequest(s), read the kernel's CortexSignal
                    reply on the same connection (with --count/--payload)

FRAME OPTIONS:
    --host H        TCP host of the QEMU socket netdev      [default: {host}]
    --port P        TCP port of the QEMU socket netdev      [default: {port}]
    --interval MS   delay between frames, milliseconds      [default: {interval}]
    --payload TEXT  text placed into payload[0..32]         [default: {payload}]
                    (frame/receive modes)
    --source ID     source_id (host logical id, u32 BE)     [default: {source}]
    --target ID     target_id (1 = Thalamus, u32 BE)        [default: {target}]
    --priority P    priority (u32 BE)                       [default: {priority}]
    -h, --help      show this help

TASK FILE FORMAT (JSON):
    {{ \"task_id\": u32, \"command\": \"cmd /C ...\", \"expect\": 0, \"weight\": 2 }}
    `task_id` and `command` are required; `expect` (exit code considered
    success, default 0) and `weight` (informational, default 1) are optional.
    Unknown fields are ignored. Commands run via `cmd /C <command>`.

EXIT CODE:
    0 on success, 1 on a connection/write failure or a bad (or failed)
    task/argument.",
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_task() {
        let t = parse_task_json(
            r#"{"task_id":1,"command":"cmd /C echo ok","expect":0,"weight":2}"#,
        )
        .unwrap();
        assert_eq!(t.task_id, 1);
        assert_eq!(t.command, "cmd /C echo ok");
        assert_eq!(t.expect, 0);
        assert_eq!(t.weight, 2);
    }

    #[test]
    fn parse_accepts_whitespace_and_missing_optionals() {
        let t = parse_task_json(" \n { \"task_id\" : 42 ,\n \"command\" : \"echo hi\" }\t ")
            .unwrap();
        assert_eq!(t.task_id, 42);
        assert_eq!(t.command, "echo hi");
        assert_eq!(t.expect, 0); // default
        assert_eq!(t.weight, 1); // default
    }

    #[test]
    fn parse_ignores_unknown_fields() {
        let t =
            parse_task_json(r#"{"task_id":7,"command":"dir","foo":{"bar":[1,2]},"extra":123}"#)
                .unwrap();
        assert_eq!(t.task_id, 7);
        assert_eq!(t.command, "dir");
        assert_eq!(t.weight, 1);
    }

    #[test]
    fn parse_escapes_in_command() {
        let t =
            parse_task_json(r#"{"task_id":2,"command":"echo \"a\\b\""}"#).unwrap();
        assert_eq!(t.task_id, 2);
        assert_eq!(t.command, "echo \"a\\b\"");
    }

    #[test]
    fn parse_missing_task_id() {
        assert!(parse_task_json(r#"{"command":"dir"}"#).is_err());
    }

    #[test]
    fn parse_missing_command() {
        assert!(parse_task_json(r#"{"task_id":1}"#).is_err());
    }

    #[test]
    fn parse_malformed_json() {
        // Unquoted key.
        assert!(parse_task_json(r#"{task_id:1}"#).is_err());
        // Missing value.
        assert!(parse_task_json(r#"{"task_id":1,"command":}"#).is_err());
        // Bare array instead of object.
        assert!(parse_task_json(r#"[]"#).is_err());
        // Not JSON at all, with trailing input after a valid object.
        assert!(parse_task_json(r#"garbage"#).is_err());
        assert!(parse_task_json(r#"{"task_id":1} extra"#).is_err());
        // Unterminated object.
        assert!(parse_task_json(r#"{"task_id":1,"command":"dir""#).is_err());
    }

    #[test]
    fn parse_task_id_value_zero_is_valid() {
        let t = parse_task_json(r#"{"task_id":0,"command":"exit"}"#).unwrap();
        assert_eq!(t.task_id, 0);
        assert_eq!(t.command, "exit");
    }

    #[test]
    fn build_task_result_frame_layout() {
        let cfg = Config {
            source: 192,
            target: 1,
            priority: 10,
            ..Config::default()
        };
        let f = build_task_result_frame(&cfg, 7, 1);
        assert_eq!(f[12..14], 0x88B5u16.to_be_bytes());
        assert_eq!(&f[14..18], b"PMOS");
        assert_eq!(f[18], VERSION);
        assert_eq!(f[OFF_SIGNAL], SIGNAL_TASK_RESULT); // byte 19 == 10
        assert_eq!(f[OFF_PAYLOAD + PAYLOAD_TASK_ID], 7); // payload[0] = task_id
        assert_eq!(f[OFF_PAYLOAD + PAYLOAD_SUCCESS], 1); // payload[1] = success
        assert!(f[OFF_PAYLOAD + 2..FRAME_LEN].iter().all(|&x| x == 0));
        // Failure path: success byte 0.
        let g = build_task_result_frame(&cfg, 3, 0);
        assert_eq!(g[OFF_SIGNAL], SIGNAL_TASK_RESULT);
        assert_eq!(g[OFF_PAYLOAD + PAYLOAD_TASK_ID], 3);
        assert_eq!(g[OFF_PAYLOAD + PAYLOAD_SUCCESS], 0);
    }

    #[test]
    fn decode_reply_fields_and_payload() {
        // Build a reply-shaped frame the way the kernel sends it: signal=9,
        // source=2, target=0, priority=20, payload="PMOS-RX-ECHO".
        let mut f = [0u8; FRAME_LEN];
        f[OFF_SIGNAL] = 9; // CortexSignal
        f[OFF_SOURCE_ID..OFF_SOURCE_ID + 4].copy_from_slice(&2u32.to_be_bytes());
        f[OFF_TARGET_ID..OFF_TARGET_ID + 4].copy_from_slice(&0u32.to_be_bytes());
        f[OFF_PRIORITY..OFF_PRIORITY + 4].copy_from_slice(&20u32.to_be_bytes());
        f[OFF_PAYLOAD..OFF_PAYLOAD + 12].copy_from_slice(b"PMOS-RX-ECHO");

        let (signal, source, target, priority, payload) = decode_reply(&f);
        assert_eq!(signal, 9);
        assert_eq!(source, 2);
        assert_eq!(target, 0);
        assert_eq!(priority, 20);
        assert_eq!(payload, "PMOS-RX-ECHO");
    }

    #[test]
    fn decode_reply_trims_nul_and_marks_nonprintable() {
        let mut f = [0u8; FRAME_LEN];
        f[OFF_PAYLOAD..OFF_PAYLOAD + 4].copy_from_slice(b"AB\x00C");
        f[OFF_PAYLOAD + 4] = 0x07; // BEL -> non-printable
        let (_, _, _, _, payload) = decode_reply(&f);
        // NUL terminates; the BEL after it is never reached.
        assert_eq!(payload, "AB");
    }
}
