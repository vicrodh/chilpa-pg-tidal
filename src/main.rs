//! Bounded concurrent JSON-RPC worker. Stdout belongs exclusively to the host.

use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use tidal_plugin::service::Service;

const WORKERS: usize = 8;
const IN_FLIGHT: usize = 32;
/// Requests read and not yet started, past those in flight: the host's own
/// queue of lines for a plugin holds as many. A request past them is
/// answered busy at once, so reading the input never stops.
const BACKLOG: usize = 256;
/// `stream.read` runs on workers of its own: a player waits on it, and it
/// never queues behind catalog calls.
const STREAM_WORKERS: usize = 4;
const STREAM_BACKLOG: usize = 16;
const MAX_LINE: usize = 4 * 1024 * 1024;

struct Slots {
    used: Mutex<usize>,
    freed: Condvar,
}

impl Slots {
    fn acquire(&self) {
        let mut used = self.used.lock().unwrap();
        while *used >= IN_FLIGHT {
            used = self.freed.wait(used).unwrap();
        }
        *used += 1;
    }

    fn release(&self) {
        *self.used.lock().unwrap() -= 1;
        self.freed.notify_one();
    }
}

/// The data folder the host names: `data_dir` in `initialize`, else the
/// environment's `CHILPA_PLUGIN_DATA_DIR`. A missing or relative folder is an
/// error; no default is substituted. `cache_dir` is checked the same way.
fn folders(params: &Value) -> Result<PathBuf, String> {
    let folder = |key: &str, variable: &str| {
        let named = match params.get(key) {
            None | Some(Value::Null) => std::env::var_os(variable).map(PathBuf::from),
            Some(found) => found.as_str().map(PathBuf::from),
        };
        named.filter(|path| path.is_absolute())
            .ok_or_else(|| format!("initialize did not name an absolute {key}, and {variable} is not set to one"))
    };
    folder("cache_dir", "CHILPA_PLUGIN_CACHE_DIR")?;
    folder("data_dir", "CHILPA_PLUGIN_DATA_DIR")
}

type Handler = Arc<dyn Fn(&Value) + Send + Sync>;

fn method(message: &Value) -> Option<&str> {
    message.get("method").and_then(Value::as_str)
}

/// The two queues requests run from, each with its own threads.
struct Lanes {
    general: mpsc::SyncSender<Value>,
    stream: mpsc::SyncSender<Value>,
    threads: Vec<JoinHandle<()>>,
}

impl Lanes {
    fn start(handle: Handler) -> Lanes {
        let spawn = |name: String, work: Box<dyn FnOnce() + Send>| std::thread::Builder::new().name(name).spawn(work).expect("worker threads start");
        let slots = Arc::new(Slots { used: Mutex::new(0), freed: Condvar::new() });
        let (admitted, running) = mpsc::channel::<Value>();
        let running = Arc::new(Mutex::new(running));
        let mut threads: Vec<_> = (0..WORKERS).map(|index| {
            let (handle, slots, running) = (handle.clone(), slots.clone(), running.clone());
            spawn(format!("rpc-{index}"), Box::new(move || loop {
                let next = running.lock().unwrap().recv();
                let Ok(message) = next else { return };
                handle(&message);
                slots.release();
            }))
        }).collect();
        // Admits a request once fewer than IN_FLIGHT run, off the reading thread.
        let (general, intake) = mpsc::sync_channel::<Value>(BACKLOG);
        let admitting = handle.clone();
        threads.push(spawn("rpc-admit".into(), Box::new(move || {
            for message in intake {
                slots.acquire();
                // Playback events keep their order: they run as they arrive.
                if method(&message) == Some("playback.event") {
                    admitting(&message);
                    slots.release();
                } else if admitted.send(message).is_err() {
                    slots.release();
                    return;
                }
            }
        })));
        let (stream, reads) = mpsc::sync_channel::<Value>(STREAM_BACKLOG);
        let reads = Arc::new(Mutex::new(reads));
        threads.extend((0..STREAM_WORKERS).map(|index| {
            let (handle, reads) = (handle.clone(), reads.clone());
            spawn(format!("stream-{index}"), Box::new(move || loop {
                let next = reads.lock().unwrap().recv();
                let Ok(message) = next else { return };
                handle(&message);
            }))
        }));
        Lanes { general, stream, threads }
    }

    /// Queues a request in its lane without waiting. A full lane hands it back.
    fn submit(&self, message: Value) -> std::result::Result<(), Value> {
        let lane = if method(&message) == Some("stream.read") { &self.stream } else { &self.general };
        lane.try_send(message).map_err(|refused| match refused {
            mpsc::TrySendError::Full(message) | mpsc::TrySendError::Disconnected(message) => message,
        })
    }

    /// Runs what is queued, then ends the threads.
    fn finish(self) {
        let Lanes { general, stream, threads } = self;
        drop((general, stream));
        for thread in threads {
            let _ = thread.join();
        }
    }
}

fn reply_error(output: &Mutex<std::io::Stdout>, message: &Value, code: i64, text: &str) {
    if let Some(id) = message.get("id") {
        let line = json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}});
        let mut stdout = output.lock().unwrap();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

/// Opens storage in the folders `initialize` names, then answers it. It runs
/// on the reading thread, so no later request starts before storage exists.
fn initialize(started: &OnceLock<(PathBuf, Service)>, output: &Mutex<std::io::Stdout>, message: &Value) {
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let opened = folders(&params).and_then(|data| {
        if let Some((open, service)) = started.get() {
            return if *open == data { Ok(service) } else { Err(format!("its storage is already open in {}", open.display())) };
        }
        let service = Service::new(&data).map_err(|error| format!("{} could not be opened: {error}", data.display()))?;
        Ok(&started.get_or_init(|| (data, service)).1)
    });
    match opened {
        Ok(service) => call(service, output, message),
        Err(reason) => {
            eprintln!("The plugin could not start: {reason}");
            reply_error(output, message, -32602, &format!("The plugin could not start: {reason}"));
        }
    }
}

/// Every other request needs the storage `initialize` opened.
fn dispatch(started: &OnceLock<(PathBuf, Service)>, output: &Mutex<std::io::Stdout>, message: &Value) {
    match started.get() {
        Some((_, service)) => call(service, output, message),
        None => reply_error(output, message, -32002, "The plugin has not been initialized."),
    }
}

fn call(service: &Service, output: &Mutex<std::io::Stdout>, message: &Value) {
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = match message.get("params") { Some(Value::Null) | None => json!({}), Some(params) => params.clone() };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| service.handle(method, &params)));
    let reply = match outcome {
        Ok(Ok(result)) => json!({"result": result}),
        Ok(Err(failure)) => {
            let mut error = json!({"code": failure.code, "message": failure.message});
            let mut detail = match failure.data { Some(Value::Object(fields)) => fields, _ => serde_json::Map::new() };
            if let Some(status) = failure.status {
                detail.insert("status".into(), json!(status));
            }
            if !detail.is_empty() {
                error["data"] = Value::Object(detail);
            }
            json!({"error": error})
        }
        Err(_) => json!({"error": {"code": -32000, "message": "The plugin could not complete this request. Refresh and try again."}}),
    };
    if let Some(id) = message.get("id") {
        let mut line = json!({"jsonrpc": "2.0", "id": id});
        if let (Value::Object(target), Value::Object(fields)) = (&mut line, reply) {
            target.extend(fields);
        }
        let mut stdout = output.lock().unwrap();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

fn main() {
    let started = Arc::new(OnceLock::<(PathBuf, Service)>::new());
    let output = Arc::new(Mutex::new(std::io::stdout()));
    let lanes = {
        let (started, output) = (started.clone(), output.clone());
        Lanes::start(Arc::new(move |message: &Value| dispatch(&started, &output, message)))
    };
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.len() > MAX_LINE {
            continue;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else { continue };
        if !message.is_object() {
            continue;
        }
        if method(&message) == Some("initialize") {
            initialize(&started, &output, &message);
            continue;
        }
        if let Err(message) = lanes.submit(message) {
            eprintln!("The plugin is busy: {} was refused.", method(&message).unwrap_or("a request"));
            reply_error(&output, &message, -32000, "The plugin is busy. Try again.");
        }
    }
    lanes.finish();
    if let Some((_, service)) = started.get() {
        service.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A handler whose general calls wait until `open`, and that says what ran.
    fn held() -> (Handler, Arc<(Mutex<bool>, Condvar)>, mpsc::Receiver<Value>) {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (ran, runs) = mpsc::channel();
        let ran = Mutex::new(ran);
        let waiting = gate.clone();
        let handle: Handler = Arc::new(move |message: &Value| {
            if method(message) != Some("stream.read") {
                let (open, opened) = &*waiting;
                let mut open = open.lock().unwrap();
                while !*open {
                    open = opened.wait(open).unwrap();
                }
            }
            let _ = ran.lock().unwrap().send(message["id"].clone());
        });
        (handle, gate, runs)
    }

    fn open(gate: &(Mutex<bool>, Condvar)) {
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
    }

    #[test]
    fn a_stream_read_runs_while_catalog_calls_hold_every_worker() {
        let (handle, gate, runs) = held();
        let lanes = Lanes::start(handle);
        let slow = IN_FLIGHT + 12;
        for id in 0..slow {
            lanes.submit(json!({"id": id, "method": "page.get"})).unwrap();
        }
        lanes.submit(json!({"id": "read", "method": "stream.read"})).unwrap();
        assert_eq!(runs.recv_timeout(Duration::from_secs(5)).unwrap(), "read");
        open(&gate);
        for _ in 0..slow {
            assert!(runs.recv_timeout(Duration::from_secs(5)).unwrap().is_u64());
        }
        lanes.finish();
    }

    #[test]
    fn a_full_lane_hands_a_request_back_and_a_stream_read_still_runs() {
        let (handle, gate, runs) = held();
        let lanes = Lanes::start(handle);
        // In flight, the one waiting to be admitted, and the backlog.
        let room = IN_FLIGHT + 1 + BACKLOG;
        let refused: Vec<_> = (0..=room).filter_map(|id| lanes.submit(json!({"id": id, "method": "page.get"})).err()).collect();
        assert!(!refused.is_empty() && refused.len() <= 1 + IN_FLIGHT + 1, "{}", refused.len());
        assert!(refused.iter().all(|message| message["method"] == "page.get" && message["id"].is_u64()), "handed back whole");
        lanes.submit(json!({"id": "read", "method": "stream.read"})).unwrap();
        assert_eq!(runs.recv_timeout(Duration::from_secs(5)).unwrap(), "read");
        open(&gate);
        for _ in 0..=room - refused.len() {
            runs.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        lanes.finish();
    }
}
