//! Single-client localhost TCP JSON-line servers for Calc-Probe (47600) and Calc-Auto (47601).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

use crate::live_bridge::HELLO_ACK_LINE;
pub use crate::live_bridge::PROBE_PORT;

pub const AUTO_PORT: u16 = 47601;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkKind {
    Probe,
    Auto,
}

impl LinkKind {
    fn tag(self) -> &'static str {
        match self {
            LinkKind::Probe => "BRIDGE",
            LinkKind::Auto => "AUTO",
        }
    }

    fn peer(self) -> &'static str {
        match self {
            LinkKind::Probe => "game",
            LinkKind::Auto => "executor",
        }
    }
}

struct ConnState {
    stream: Option<TcpStream>,
    next_id: u64,
}

/// Shared handle to a background TCP JSON-line server.
#[derive(Clone)]
pub struct TcpLink {
    state: Arc<Mutex<ConnState>>,
    connected: Arc<AtomicBool>,
}

impl TcpLink {
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Force-close the active connection so the Godot mod reconnects.
    pub fn drop_conn(&self) {
        let guard = self.state.lock().unwrap();
        if let Some(ref stream) = guard.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// Send one JSON command object (injecting sequential `"id"`). Returns `false` if disconnected.
    pub fn send(&self, cmd: Value) -> bool {
        let mut state = self.state.lock().unwrap();
        let ConnState { stream, next_id } = &mut *state;
        stream
            .as_mut()
            .is_some_and(|stream| write_command(stream, next_id, cmd))
    }
}

fn write_command(writer: &mut impl Write, next_id: &mut u64, mut cmd: Value) -> bool {
    if let Some(obj) = cmd.as_object_mut() {
        obj.insert("id".to_string(), json!(*next_id + 1));
    }
    let Ok(mut payload) = serde_json::to_vec(&cmd) else {
        return false;
    };
    payload.push(b'\n');
    *next_id += 1;
    writer.write_all(&payload).is_ok()
}

fn receive_events(
    reader: impl Read,
    kind: LinkKind,
    on_event: impl Fn(Value),
    mut hello_ack: impl FnMut(),
) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) && line.ends_with(b"\n") {
        if let Ok(val) = serde_json::from_slice::<Value>(&line) {
            if val.is_object() {
                if kind == LinkKind::Probe && val["ev"] == "hello" {
                    hello_ack();
                }
                on_event(val);
            }
        }
        line.clear();
    }
}

/// Start the Calc-Probe listener on `127.0.0.1:port` (default 47600).
pub fn start_live_bridge<F>(port: u16, on_event: F) -> TcpLink
where
    F: Fn(Value) + Send + 'static,
{
    start_server(LinkKind::Probe, port, on_event)
}

/// Start the Calc-Auto listener on `127.0.0.1:port` (default 47601).
pub fn start_auto_link<F>(port: u16, on_event: F) -> TcpLink
where
    F: Fn(Value) + Send + 'static,
{
    start_server(LinkKind::Auto, port, on_event)
}

fn start_server<F>(kind: LinkKind, port: u16, on_event: F) -> TcpLink
where
    F: Fn(Value) + Send + 'static,
{
    let state = Arc::new(Mutex::new(ConnState {
        stream: None,
        next_id: 0,
    }));
    let connected = Arc::new(AtomicBool::new(false));
    let link = TcpLink {
        state: Arc::clone(&state),
        connected: Arc::clone(&connected),
    };

    let tag = kind.tag();
    let peer = kind.peer();
    thread::Builder::new()
        .name(format!("tcp-{tag}"))
        .spawn(move || {
            let listener = match TcpListener::bind(("127.0.0.1", port)) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("[{tag}] cannot listen on {port}: {e}");
                    return;
                }
            };
            println!("[{tag}] listening on 127.0.0.1:{port}");

            for incoming in listener.incoming() {
                let reader = match incoming {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let _ = reader.set_nodelay(true);
                let Ok(writer) = reader.try_clone() else {
                    continue;
                };
                {
                    let mut guard = state.lock().unwrap();
                    guard.stream = Some(writer);
                }
                connected.store(true, Ordering::Release);
                println!("[{tag}] {peer} connected");
                if kind == LinkKind::Auto {
                    on_event(json!({"ev": "connected"}));
                }

                receive_events(reader, kind, &on_event, || {
                    let mut guard = state.lock().unwrap();
                    if let Some(ref mut writer) = guard.stream {
                        let _ = writer.write_all(HELLO_ACK_LINE);
                    }
                });

                {
                    let mut guard = state.lock().unwrap();
                    guard.stream = None;
                }
                connected.store(false, Ordering::Release);
                println!("[{tag}] {peer} disconnected");
                if kind == LinkKind::Auto {
                    on_event(json!({"ev": "disconnected"}));
                }
            }
        })
        .expect("spawn TCP listener thread");

    link
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn socket_pair() -> (UnixStream, UnixStream) {
        let pair = UnixStream::pair().unwrap();
        for stream in [&pair.0, &pair.1] {
            let timeout = Some(std::time::Duration::from_secs(2));
            stream.set_read_timeout(timeout).unwrap();
            stream.set_write_timeout(timeout).unwrap();
        }
        pair
    }

    #[test]
    fn probe_acknowledges_hello_and_dispatches_events() {
        let (mut probe, mut server) = socket_pair();
        let events = Mutex::new(Vec::new());
        probe.write_all(b"{\"ev\":\"hello\",\"seq\":1}\n").unwrap();
        probe
            .write_all(b"{\"ev\":\"turn\",\"who\":\"player\"}\n")
            .unwrap();
        probe.shutdown(Shutdown::Write).unwrap();
        receive_events(
            server.try_clone().unwrap(),
            LinkKind::Probe,
            |m| events.lock().unwrap().push(m),
            || server.write_all(HELLO_ACK_LINE).unwrap(),
        );
        let mut ack = vec![0; HELLO_ACK_LINE.len()];
        probe.read_exact(&mut ack).unwrap();
        assert_eq!(ack, HELLO_ACK_LINE);
        assert_eq!(
            events.into_inner().unwrap(),
            [
                json!({"ev":"hello","seq":1}),
                json!({"ev":"turn","who":"player"})
            ]
        );
    }

    #[test]
    fn autoplay_roundtrips_command_and_acknowledgement() {
        let (mut peer, mut server) = socket_pair();
        let mut next_id = 0;
        assert!(write_command(
            &mut server,
            &mut next_id,
            json!({"cmd":"shoot","target":"dealer"})
        ));
        let mut line = String::new();
        BufReader::new(&mut peer).read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"cmd":"shoot","target":"dealer","id":1})
        );
        peer.write_all(b"{\"ev\":\"done\",\"cmd\":\"shoot\"}\n")
            .unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let events = Mutex::new(Vec::new());
        receive_events(
            server,
            LinkKind::Auto,
            |m| events.lock().unwrap().push(m),
            || {
                panic!("unexpected hello acknowledgement");
            },
        );
        assert_eq!(
            events.into_inner().unwrap(),
            [json!({"ev":"done","cmd":"shoot"})]
        );
    }
}
