use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const NORMAL: u8 = 0;
pub const WRONG_UUID: u8 = 1;
pub const NO_ABSOLUTE: u8 = 2;
pub const PAUSED: u8 = 3;
pub const REJECT_DRAG: u8 = 4;
pub const DISCONNECT_KEY: u8 = 5;
pub const TIMEOUT_KEY: u8 = 6;
pub const BAD_ID: u8 = 7;
pub const LARGE_FRAME: u8 = 8;
pub const SLOW_INPUT: u8 = 9;
pub const ACTION_TIMEOUT: u8 = 10;
pub const GREETING_TIMEOUT: u8 = 11;

pub const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 100, 0, 0, 0, 80, 8, 2,
    0, 0, 0, 96, 107, 71, 184, 0, 0, 0, 152, 73, 68, 65, 84, 120, 156, 237, 208, 65, 9, 0, 32, 16,
    0, 193, 235, 255, 50, 146, 81, 140, 98, 5, 127, 139, 48, 176, 1, 150, 153, 181, 143, 30, 155,
    252, 224, 163, 96, 193, 130, 149, 7, 11, 22, 172, 60, 88, 176, 96, 229, 193, 130, 5, 43, 15,
    22, 44, 88, 121, 176, 96, 193, 202, 131, 5, 11, 86, 30, 44, 88, 176, 242, 96, 193, 130, 149, 7,
    11, 22, 172, 60, 88, 176, 96, 229, 193, 130, 5, 43, 15, 22, 44, 88, 121, 176, 96, 193, 202,
    131, 5, 11, 86, 30, 44, 88, 176, 242, 96, 193, 130, 149, 7, 11, 22, 172, 60, 88, 176, 96, 229,
    193, 130, 5, 43, 15, 22, 44, 88, 121, 176, 96, 193, 202, 131, 5, 11, 86, 30, 44, 88, 176, 242,
    96, 193, 130, 149, 7, 11, 22, 172, 60, 88, 176, 96, 229, 193, 130, 5, 43, 15, 22, 44, 88, 121,
    176, 96, 193, 202, 131, 5, 11, 86, 30, 44, 88, 176, 242, 96, 193, 130, 149, 7, 11, 22, 172,
    188, 11, 229, 231, 95, 253, 124, 206, 115, 143, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[derive(Default)]
pub struct Observed {
    pub commands: Vec<Value>,
    pub held: BTreeSet<String>,
    pub pointer: (u64, u64),
    pub drag_positions: Vec<(u64, u64)>,
}

pub struct Fixture {
    _dir: tempfile::TempDir,
    pub socket: PathBuf,
    pub uuid: String,
    pub fault: Arc<AtomicU8>,
    pub seen: Arc<Mutex<Observed>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fixture {
    pub fn new(fault: u8) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let uuid = format!(
            "550e8400-e29b-41d4-a716-{:012x}",
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let dir = tempfile::Builder::new().prefix("qv").tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().canonicalize().unwrap().join("qmp.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Observed::default()));
        let fault = Arc::new(AtomicU8::new(fault));
        let (worker_stop, worker_seen, worker_fault, worker_uuid) =
            (stop.clone(), seen.clone(), fault.clone(), uuid.clone());
        let thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !worker_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                let (stream, _) = match listener.accept() {
                    Ok(value) => value,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                stream
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut stream = BufReader::new(stream);
                if worker_fault.load(Ordering::SeqCst) == GREETING_TIMEOUT {
                    std::thread::sleep(Duration::from_millis(300));
                }
                if writeln!(
                    stream.get_mut(),
                    "{}",
                    json!({"QMP":{"version":{},"capabilities":[]}})
                )
                .is_err()
                {
                    break;
                }
                loop {
                    if worker_stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        return;
                    }
                    let mut line = String::new();
                    match stream.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let mode = worker_fault.load(Ordering::SeqCst);
                    let command = request["execute"].as_str().unwrap();
                    let mut observed = worker_seen.lock().unwrap();
                    observed.commands.push(request.clone());
                    let mut rejected = false;
                    let result = match command {
                        "qmp_capabilities" => json!({}),
                        "query-uuid" => {
                            json!({"UUID":if mode == WRONG_UUID { "ffffffff-ffff-ffff-ffff-ffffffffffff" } else { &worker_uuid }})
                        }
                        "query-status" => {
                            json!({"running":mode != PAUSED,"status":if mode == PAUSED {"paused"} else {"running"}})
                        }
                        "query-mice" => json!([{"current":true,"absolute":mode != NO_ABSOLUTE}]),
                        "screendump" => {
                            let path = request["arguments"]["filename"].as_str().unwrap();
                            std::fs::write(path, PNG).unwrap();
                            json!({})
                        }
                        "input-send-event" => {
                            let events = request["arguments"]["events"].as_array().unwrap();
                            if mode == REJECT_DRAG
                                && observed.held.contains("btn:left")
                                && events.iter().any(|e| e["type"] == "abs")
                            {
                                rejected = true;
                                worker_fault.store(NORMAL, Ordering::SeqCst);
                            } else {
                                for event in events {
                                    let data = &event["data"];
                                    let code = if event["type"] == "key" {
                                        Some(format!(
                                            "key:{}",
                                            data["key"]["data"].as_str().unwrap()
                                        ))
                                    } else if event["type"] == "btn" {
                                        Some(format!("btn:{}", data["button"].as_str().unwrap()))
                                    } else {
                                        None
                                    };
                                    if let Some(code) = code {
                                        if data["down"] == true {
                                            observed.held.insert(code);
                                        } else {
                                            observed.held.remove(&code);
                                        }
                                    }
                                    if event["type"] == "abs" {
                                        if data["axis"] == "x" {
                                            observed.pointer.0 = data["value"].as_u64().unwrap();
                                        } else {
                                            observed.pointer.1 = data["value"].as_u64().unwrap();
                                        }
                                        if observed.held.contains("btn:left") {
                                            let point = observed.pointer;
                                            observed.drag_positions.push(point);
                                        }
                                    }
                                }
                            }
                            if matches!(mode, DISCONNECT_KEY | TIMEOUT_KEY)
                                && events
                                    .iter()
                                    .any(|e| e["type"] == "key" && e["data"]["down"] == true)
                            {
                                drop(observed);
                                if mode == DISCONNECT_KEY {
                                    return;
                                }
                                worker_fault.store(NORMAL, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_millis(300));
                                observed = worker_seen.lock().unwrap();
                            }
                            json!({})
                        }
                        other => panic!("unexpected command {other}"),
                    };
                    drop(observed);
                    if command == "input-send-event" && matches!(mode, SLOW_INPUT | ACTION_TIMEOUT)
                    {
                        std::thread::sleep(Duration::from_millis(if mode == SLOW_INPUT {
                            8
                        } else {
                            40
                        }));
                    }
                    if mode == LARGE_FRAME {
                        let _ = stream.get_mut().write_all(&vec![b'x'; 1_048_578]);
                        return;
                    }
                    let id = if mode == BAD_ID {
                        json!(-1)
                    } else {
                        request["id"].clone()
                    };
                    let response = if rejected {
                        json!({"id":id,"error":{"class":"GenericError","desc":"synthetic rejection"}})
                    } else {
                        json!({"id":id,"return":result})
                    };
                    if writeln!(stream.get_mut(), "{}", json!({"event":"SYNTHETIC"})).is_err()
                        || writeln!(stream.get_mut(), "{response}").is_err()
                    {
                        break;
                    }
                }
            }
        });
        Self {
            _dir: dir,
            socket,
            uuid,
            fault,
            seen,
            stop,
            thread: Some(thread),
        }
    }

    pub fn config(&self) -> Value {
        let timeout = if matches!(
            self.fault.load(Ordering::SeqCst),
            SLOW_INPUT | ACTION_TIMEOUT
        ) {
            500
        } else {
            100
        };
        json!({"socket":self.socket,"uuid":self.uuid,"guest_os":"windows","timeout_ms":timeout})
    }

    pub fn input_count(&self) -> usize {
        self.seen
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|r| r["execute"] == "input-send-event")
            .count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        self.thread.take().unwrap().join().unwrap();
    }
}
