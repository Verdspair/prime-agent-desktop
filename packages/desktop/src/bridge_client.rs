//! Cross-platform NDJSON JSON-RPC client for connecting to Prime Agent's TS `gui-host`.
//!
//! - Windows: overlapped (non-blocking) Named Pipe I/O with event-driven reads (256 KiB buffer,
//!   unlimited drain per wake, zero-loss unbounded event queue).
//! - macOS / Linux: full-duplex `UnixStream` split into dedicated reader (256 KiB buffer) and
//!   blocking coalescing writer threads with clean `Shutdown::Both` teardown.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use serde_json::{json, Value};

pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\prime-agent-gui";

#[derive(Debug, Clone)]
pub enum BridgeEvent {
    Response { id: String, ok: bool, result: Value, error: Option<String> },
    Notification { event: String, session_id: Option<String>, data: Value },
    Connected,
    Disconnected(String),
}

#[cfg(windows)]
struct KernelEvent(*mut core::ffi::c_void);
#[cfg(windows)]
impl Drop for KernelEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { close_handle_raw(self.0 as isize); }
        }
    }
}
#[cfg(windows)]
unsafe impl Send for KernelEvent {}
#[cfg(windows)]
unsafe impl Sync for KernelEvent {}

/// Maximum number of bridge events returned by a single `poll_events()` call.
/// Remaining events stay queued in the channel and are delivered on the next pump tick,
/// bounding per-frame UI work when the daemon streams hundreds of deltas per second.
pub const MAX_POLL_EVENTS: usize = 500;

/// Per-iteration inbound read limits on the single-threaded Windows Named Pipe I/O loop.
/// Bounding each read burst ensures outbound RPCs (such as `agent.abort`) are never starved
/// by a continuous stdout flood from the daemon.
pub(crate) const MAX_PIPE_READ_OPS_PER_ITER: usize = 16;
pub(crate) const MAX_PIPE_READ_BYTES_PER_ITER: usize = 256 * 1024;
#[cfg(windows)]
const PIPE_WRITE_TIMEOUT_MS: u32 = 5000;

/// Pure per-iteration read budget tracker used by the Windows pipe I/O loop.
#[derive(Debug, Clone, Copy)]
struct PipeReadBudget {
    ops: usize,
    bytes: usize,
    max_ops: usize,
    max_bytes: usize,
}

impl PipeReadBudget {
    fn new(max_ops: usize, max_bytes: usize) -> Self {
        Self { ops: 0, bytes: 0, max_ops, max_bytes }
    }

    /// Record a completed read of `n` bytes. Returns `true` once the per-iteration read budget
    /// is exhausted and the loop must break so pending outbound writes flush immediately.
    fn record(&mut self, n: usize) -> bool {
        self.ops = self.ops.saturating_add(1);
        self.bytes = self.bytes.saturating_add(n);
        self.exhausted()
    }

    fn exhausted(&self) -> bool {
        self.ops >= self.max_ops || self.bytes >= self.max_bytes
    }
}

pub struct BridgeClient {
    write_tx: mpsc::Sender<Vec<u8>>,
    #[cfg(windows)]
    write_signal: Arc<KernelEvent>,
    #[cfg(unix)]
    shutdown_stream: Option<std::os::unix::net::UnixStream>,
    rx: Mutex<mpsc::Receiver<BridgeEvent>>,
    pending: Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>>,
    seq: AtomicU64,
    alive: Arc<AtomicBool>,
}

#[cfg(unix)]
impl Drop for BridgeClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Some(ref stream) = self.shutdown_stream {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl BridgeClient {
    #[cfg(windows)]
    pub fn connect(pipe_name: &str) -> Result<Arc<Self>, String> {
        use std::ptr;
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Pipes::{WaitNamedPipeW, PIPE_READMODE_BYTE};

        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;

        let mut wide: Vec<u16> = pipe_name.encode_utf16().collect();
        wide.push(0);
        unsafe { let _ = WaitNamedPipeW(wide.as_ptr(), 2000); }

        let handle: isize = unsafe {
            CreateFileW(wide.as_ptr(), 0xC0000000, 0, ptr::null(), OPEN_EXISTING, FILE_FLAG_OVERLAPPED, 0) as isize
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = std::io::Error::last_os_error();
            return Err(format!("Failed to open named pipe {}: {}", pipe_name, err));
        }

        // Byte read mode (PIPE_NOWAIT intentionally NOT set: overlapped handle uses ERROR_IO_PENDING + event).
        let mode: u32 = PIPE_READMODE_BYTE;
        unsafe {
            let _ = set_named_pipe_handle_state_raw(handle as isize, &mode, ptr::null(), ptr::null());
        }

        let h_raw = handle as isize;

        let (evt_tx, evt_rx) = mpsc::channel::<BridgeEvent>();
        let (write_tx, write_rx) = mpsc::channel::<Vec<u8>>();
        let pending: Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>> = Arc::new(Mutex::new(HashMap::new()));
        let pending_reader = pending.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_io = alive.clone();
        let write_signal_raw = unsafe { create_event_w_raw(ptr::null(), 1, 0, ptr::null()) };
        if write_signal_raw.is_null() {
            unsafe { CloseHandle(h_raw); }
            return Err("CreateEventW for write_signal failed".into());
        }
        let write_signal = Arc::new(KernelEvent(write_signal_raw));
        let write_signal_io = write_signal.clone();

        std::thread::Builder::new()
            .name("pa-bridge-io".into())
            .spawn(move || {
                struct PipeHandleGuard(isize);
                impl Drop for PipeHandleGuard {
                    fn drop(&mut self) {
                        unsafe { CloseHandle(self.0); }
                    }
                }
                struct EventHandleGuard(isize);
                impl Drop for EventHandleGuard {
                    fn drop(&mut self) {
                        unsafe { CloseHandle(self.0); }
                    }
                }
                let _pipe_guard = PipeHandleGuard(h_raw);
                // Create manual-reset event for overlapped read completion.
                let read_ev = unsafe { create_event_w_raw(ptr::null(), 1, 0, ptr::null()) };
                if read_ev.is_null() {
                    alive_io.store(false, Ordering::SeqCst);
                    fail_all_pending(&pending_reader, "CreateEventW failed");
                    let _ = evt_tx.send(BridgeEvent::Disconnected("CreateEventW failed".into()));
                    return;
                }
                let _ev_guard = EventHandleGuard(read_ev as isize);

                let mut read_buf = vec![0u8; 256 * 1024];
                let mut framer = NdjsonLineFramer::new();
                let mut out_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
                let mut out_offset = 0usize;
                let mut read_in_flight = false;
                let mut read_ov: WinOverlapped = unsafe { core::mem::zeroed() };
                read_ov.h_event = read_ev;

                struct ReadCancelGuard {
                    h: isize,
                    ov: *mut WinOverlapped,
                    in_flight: *const bool,
                }
                impl Drop for ReadCancelGuard {
                    fn drop(&mut self) {
                        unsafe {
                            if *self.in_flight {
                                let _ = CancelIoEx(self.h, self.ov);
                                let mut dummy: u32 = 0;
                                let _ = GetOverlappedResult(self.h, self.ov, &mut dummy, 1);
                            }
                        }
                    }
                }
                let _read_cancel_guard = ReadCancelGuard {
                    h: h_raw,
                    ov: &mut read_ov as *mut WinOverlapped,
                    in_flight: &read_in_flight as *const bool,
                };

                loop {
                    // Reset manual-reset write wake event BEFORE draining write_rx so a concurrent
                    // send_with_id -> SetEvent cannot be lost between drain and WaitForMultipleObjects.
                    unsafe { let _ = reset_event_raw(write_signal_io.0); }

                    // 1. Pull any queued outbound messages into `out_buf`.
                    loop {
                        match write_rx.try_recv() {
                            Ok(buf) => out_buf.extend_from_slice(&buf),
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => {
                                alive_io.store(false, Ordering::SeqCst);
                                fail_all_pending(&pending_reader, "bridge client closed");
                                unsafe { let _ = cancel_io_ex_raw(h_raw, ptr::null_mut()); }
                                return;
                            }
                        }
                    }

                    // 2. Flush outbound bytes via overlapped WriteFile (never blocks inbound streaming).
                    if out_offset < out_buf.len() {
                        let remaining = &out_buf[out_offset..];
                        let chunk_len = remaining.len().min(1024 * 1024) as u32;
                        let write_ev = unsafe { create_event_w_raw(ptr::null(), 1, 0, ptr::null()) };
                        if write_ev.is_null() {
                            alive_io.store(false, Ordering::SeqCst);
                            fail_all_pending(&pending_reader, "CreateEventW for write failed");
                            let _ = evt_tx.send(BridgeEvent::Disconnected("CreateEventW for write failed".into()));
                            return;
                        }
                        let mut w_ov: WinOverlapped = unsafe { core::mem::zeroed() };
                        w_ov.h_event = write_ev;
                        let mut written: u32 = 0;
                        let ok_w = unsafe {
                            write_file_raw(h_raw, remaining.as_ptr(), chunk_len, &mut written, &mut w_ov)
                        };
                        if ok_w != 0 {
                            out_offset += written as usize;
                            unsafe { CloseHandle(write_ev as isize); }
                        } else {
                            let err = unsafe { get_last_error_raw() };
                            if err == ERROR_IO_PENDING {
                                // Wait for pipe write completion; tolerate transient backpressure during bursts.
                                let rc = unsafe { wait_for_single_object_raw(write_ev, PIPE_WRITE_TIMEOUT_MS) };
                                let mut got: u32 = 0;
                                if rc == WAIT_OBJECT_0 {
                                    let ok_gw = unsafe { get_overlapped_result_raw(h_raw, &w_ov, &mut got, 1) };
                                    unsafe { CloseHandle(write_ev as isize); }
                                    if ok_gw != 0 && got > 0 {
                                        out_offset += got as usize;
                                    } else {
                                        alive_io.store(false, Ordering::SeqCst);
                                        fail_all_pending(&pending_reader, "pipe write failed");
                                        let _ = evt_tx.send(BridgeEvent::Disconnected("pipe write failed".into()));
                                        return;
                                    }
                                } else {
                                    // Timed out or wait failed: MUST cancel I/O BEFORE blocking on GetOverlappedResult
                                    // so the thread never hangs waiting on a stalled pipe peer.
                                    unsafe {
                                        let _ = cancel_io_ex_raw(h_raw, &mut w_ov);
                                        let _ = get_overlapped_result_raw(h_raw, &w_ov, &mut got, 1);
                                        CloseHandle(write_ev as isize);
                                    }
                                    alive_io.store(false, Ordering::SeqCst);
                                    fail_all_pending(&pending_reader, "pipe write timed out");
                                    let _ = evt_tx.send(BridgeEvent::Disconnected("pipe write timed out".into()));
                                    return;
                                }
                            } else {
                                unsafe { CloseHandle(write_ev as isize); }
                                let reason = format!("pipe write failed (os error {})", err);
                                alive_io.store(false, Ordering::SeqCst);
                                fail_all_pending(&pending_reader, &reason);
                                let _ = evt_tx.send(BridgeEvent::Disconnected(reason));
                                return;
                            }
                        }
                        if out_offset >= out_buf.len() {
                            out_buf.clear();
                            if out_buf.capacity() > 4 * 1024 * 1024 {
                                out_buf.shrink_to(64 * 1024);
                            }
                            out_offset = 0;
                        } else if out_offset > 64 * 1024 {
                            out_buf.drain(..out_offset);
                            out_offset = 0;
                        }
                    }

                    // 3. Drain inbound pipe data via overlapped ReadFile with a strict per-iteration
                    // read budget so continuous stdout floods never starve Step 2 outbound writes
                    // (e.g. `agent.abort`).
                    let mut disconnected: Option<String> = None;
                    let mut read_budget = PipeReadBudget::new(MAX_PIPE_READ_OPS_PER_ITER, MAX_PIPE_READ_BYTES_PER_ITER);
                    let mut hit_read_budget = false;
                    loop {
                        if read_in_flight {
                            let mut transferred: u32 = 0;
                            let ok_g = unsafe { get_overlapped_result_raw(h_raw, &read_ov, &mut transferred, 0) };
                            if ok_g != 0 {
                                read_in_flight = false;
                                if transferred == 0 {
                                    disconnected = Some("pipe eof".into());
                                    break;
                                }
                                framer.push_bytes(&read_buf[..transferred as usize]);
                                framer.drain_available(&pending_reader, &evt_tx);
                                if read_budget.record(transferred as usize) {
                                    hit_read_budget = true;
                                    break;
                                }
                            } else {
                                let err = unsafe { get_last_error_raw() };
                                if err == ERROR_IO_INCOMPLETE || err == ERROR_NO_DATA {
                                    break; // Still waiting for bytes; yield to event wait below.
                                }
                                read_in_flight = false;
                                if err == ERROR_OPERATION_ABORTED {
                                    alive_io.store(false, Ordering::SeqCst);
                                    fail_all_pending(&pending_reader, "pipe read aborted");
                                    return;
                                }
                                disconnected = Some(format!("pipe read failed (os error {})", err));
                                break;
                            }
                        }
                        unsafe {
                            reset_event_raw(read_ev);
                            core::ptr::write_bytes(&mut read_ov as *mut WinOverlapped, 0, 1);
                            read_ov.h_event = read_ev;
                        }
                        let mut n: u32 = 0;
                        let ok_r = unsafe {
                            read_file_raw(h_raw, read_buf.as_mut_ptr(), read_buf.len() as u32, &mut n, &mut read_ov)
                        };
                        if ok_r != 0 {
                            if n == 0 {
                                disconnected = Some("pipe eof".into());
                                break;
                            }
                            framer.push_bytes(&read_buf[..n as usize]);
                            framer.drain_available(&pending_reader, &evt_tx);
                            if read_budget.record(n as usize) {
                                hit_read_budget = true;
                                break;
                            }
                            continue;
                        }
                        let err = unsafe { get_last_error_raw() };
                        if err == ERROR_IO_PENDING {
                            read_in_flight = true;
                            break;
                        }
                        if err == ERROR_NO_DATA {
                            break;
                        }
                        if err == ERROR_BROKEN_PIPE || err == ERROR_PIPE_NOT_CONNECTED || err == ERROR_HANDLE_EOF {
                            disconnected = Some(format!("pipe closed (os error {})", err));
                        } else {
                            disconnected = Some(format!("pipe read error (os error {})", err));
                        }
                        break;
                    }
                    if let Some(msg) = disconnected {
                        alive_io.store(false, Ordering::SeqCst);
                        fail_all_pending(&pending_reader, &msg);
                        unsafe { let _ = cancel_io_ex_raw(h_raw, ptr::null_mut()); }
                        let _ = evt_tx.send(BridgeEvent::Disconnected(msg));
                        return;
                    }

                    // 4. Sleep until bytes arrive or a new outbound write is queued (wakes immediately).
                    // Skip waiting when remaining outbound chunks still need flushing OR when Step 3
                    // yielded early due to its read budget (loop immediately to drain writes then continue reading).
                    if out_offset >= out_buf.len() && !hit_read_budget {
                        let handles = [read_ev, write_signal_io.0];
                        unsafe { wait_for_multiple_objects_raw(2, handles.as_ptr(), 0, 50); }
                    }
                }
            })
            .map_err(|e| {
                unsafe { CloseHandle(h_raw); }
                format!("spawn io thread: {}", e)
            })?;

        Ok(Arc::new(Self {
            write_tx,
            rx: Mutex::new(evt_rx),
            pending,
            seq: AtomicU64::new(1),
            alive,
            write_signal,
        }))
    }

    #[cfg(unix)]
    pub fn connect(pipe_name: &str) -> Result<Arc<Self>, String> {
        use std::io::{ErrorKind, Read, Write};
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;
        use std::time::{Duration, Instant};

        // Match Windows WaitNamedPipeW(2000) semantics: fail immediately when no socket/listener
        // exists (NotFound / ConnectionRefused), and retry briefly on transient backlog pressure.
        let deadline = Instant::now() + Duration::from_millis(2000);
        let writer_stream = loop {
            match UnixStream::connect(pipe_name) {
                Ok(s) => break s,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    if Instant::now() >= deadline {
                        return Err(format!("Failed to connect unix socket {}: {}", pipe_name, e));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    return Err(format!("Failed to connect unix socket {}: {}", pipe_name, e));
                }
            }
        };

        let mut reader_stream = writer_stream
            .try_clone()
            .map_err(|e| format!("clone unix socket for reader: {}", e))?;
        let shutdown_stream = writer_stream
            .try_clone()
            .map_err(|e| format!("clone unix socket for shutdown: {}", e))?;

        let (evt_tx, evt_rx) = mpsc::channel::<BridgeEvent>();
        let (write_tx, write_rx) = mpsc::channel::<Vec<u8>>();
        let pending: Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));

        let pending_reader = pending.clone();
        let alive_reader = alive.clone();
        let evt_tx_reader = evt_tx.clone();
        std::thread::Builder::new()
            .name("pa-bridge-read".into())
            .spawn(move || {
                let mut read_buf = vec![0u8; 256 * 1024];
                let mut framer = NdjsonLineFramer::new();
                let reason = loop {
                    match reader_stream.read(&mut read_buf) {
                        Ok(0) => break "socket eof".to_string(),
                        Ok(n) => {
                            framer.push_bytes(&read_buf[..n]);
                            framer.drain_available(&pending_reader, &evt_tx_reader);
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => break format!("socket read error: {}", e),
                    }
                };
                if alive_reader.swap(false, Ordering::SeqCst) {
                    fail_all_pending(&pending_reader, &reason);
                    let _ = evt_tx_reader.send(BridgeEvent::Disconnected(reason));
                }
                let _ = reader_stream.shutdown(Shutdown::Both);
            })
            .map_err(|e| format!("spawn unix reader thread: {}", e))?;

        let pending_writer = pending.clone();
        let alive_writer = alive.clone();
        let mut writer_stream = writer_stream;
        std::thread::Builder::new()
            .name("pa-bridge-write".into())
            .spawn(move || {
                let mut out_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
                while let Ok(first) = write_rx.recv() {
                    out_buf.extend_from_slice(&first);
                    while out_buf.len() < 1024 * 1024 {
                        match write_rx.try_recv() {
                            Ok(more) => out_buf.extend_from_slice(&more),
                            Err(_) => break,
                        }
                    }
                    if let Err(e) = writer_stream.write_all(&out_buf).and_then(|_| writer_stream.flush()) {
                        let reason = format!("socket write error: {}", e);
                        if alive_writer.swap(false, Ordering::SeqCst) {
                            fail_all_pending(&pending_writer, &reason);
                            let _ = evt_tx.send(BridgeEvent::Disconnected(reason));
                        }
                        let _ = writer_stream.shutdown(Shutdown::Both);
                        return;
                    }
                    out_buf.clear();
                    if out_buf.capacity() > 4 * 1024 * 1024 {
                        out_buf.shrink_to(64 * 1024);
                    }
                }
                let _ = writer_stream.shutdown(Shutdown::Both);
            })
            .map_err(|e| {
                let _ = shutdown_stream.shutdown(Shutdown::Both);
                format!("spawn unix writer thread: {}", e)
            })?;

        Ok(Arc::new(Self {
            write_tx,
            shutdown_stream: Some(shutdown_stream),
            rx: Mutex::new(evt_rx),
            pending,
            seq: AtomicU64::new(1),
            alive,
        }))
    }

    #[cfg(all(not(windows), not(unix)))]
    pub fn connect(_pipe_name: &str) -> Result<Arc<Self>, String> {
        Err("BridgeClient::connect is unsupported on this target".to_string())
    }

    #[cfg(test)]
    pub(crate) fn new_for_channel_test(rx: mpsc::Receiver<BridgeEvent>) -> Self {
        let (wtx, _wrx) = mpsc::channel();
        Self {
            write_tx: wtx,
            #[cfg(windows)]
            write_signal: Arc::new(KernelEvent(unsafe {
                create_event_w_raw(std::ptr::null(), 1, 0, std::ptr::null())
            })),
            #[cfg(unix)]
            shutdown_stream: None,
            rx: Mutex::new(rx),
            pending: Arc::new(Mutex::new(HashMap::new())),
            seq: AtomicU64::new(1),
            alive: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn send_request(&self, method: &str, params: Value) -> Result<String, String> {
        let id = format!("req-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        self.send_with_id(method, params, &id)?;
        Ok(id)
    }

    /// Send a JSON-RPC request whose response is delivered directly to the returned receiver channel.
    /// Responses matched by `pending` are removed from the map and never forwarded to `poll_events()`.
    pub fn send_request_with_channel(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(String, mpsc::Receiver<(bool, Value, Option<String>)>), String> {
        let id = format!("req-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel();
        if let Ok(mut map) = self.pending.lock() {
            map.insert(id.clone(), tx);
        } else {
            return Err("pending request map poisoned".into());
        }
        if let Err(e) = self.send_with_id(method, params, &id) {
            if let Ok(mut map) = self.pending.lock() { map.remove(&id); }
            return Err(e);
        }
        Ok((id, rx))
    }

    fn send_with_id(&self, method: &str, params: Value, id: &str) -> Result<(), String> {
        let msg = json!({ "id": id, "method": method, "params": params });
        let mut line = serde_json::to_vec(&msg).map_err(|e| e.to_string())?;
        line.push(b'\n');
        self.write_tx.send(line).map_err(|e| format!("pipe write channel closed: {}", e))?;
        #[cfg(windows)]
        unsafe { let _ = set_event_raw(self.write_signal.0); }
        Ok(())
    }

    pub fn call_blocking(&self, method: &str, params: Value, timeout: std::time::Duration) -> Result<Value, String> {
        let id = format!("blk-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel();
        if let Ok(mut map) = self.pending.lock() { map.insert(id.clone(), tx); }
        if let Err(e) = self.send_with_id(method, params, &id) {
            if let Ok(mut map) = self.pending.lock() { map.remove(&id); }
            return Err(e);
        }
        match rx.recv_timeout(timeout) {
            Ok((true, val, _)) => Ok(val),
            Ok((false, _, err)) => Err(err.unwrap_or_else(|| "RPC returned ok=false".into())),
            Err(e) => {
                if let Ok(mut map) = self.pending.lock() { map.remove(&id); }
                Err(format!("RPC timeout for {}: {}", method, e))
            }
        }
    }

    /// Drain at most `MAX_POLL_EVENTS` queued events per call. Extra events remain in `rx`
    /// in FIFO order so a single render/pump frame never processes thousands of deltas at once.
    pub fn poll_events(&self) -> Vec<BridgeEvent> {
        self.poll_events_limit(MAX_POLL_EVENTS)
    }

    pub fn poll_events_limit(&self, max_events: usize) -> Vec<BridgeEvent> {
        let mut out = Vec::with_capacity(max_events.min(256));
        if max_events == 0 {
            return out;
        }
        if let Ok(rx) = self.rx.lock() {
            while out.len() < max_events {
                match rx.try_recv() {
                    Ok(ev) => out.push(ev),
                    Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }
        out
    }

    pub fn is_connected(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}


// Raw kernel32 overlapped I/O bindings (avoids requiring the `Win32_System_IO` cargo feature).
#[cfg(windows)]
mod win_io {
    #[repr(C)]
    pub(super) struct WinOverlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        pub(super) h_event: *mut core::ffi::c_void,
    }

    pub(super) const ERROR_IO_PENDING: u32 = 997;
    pub(super) const ERROR_IO_INCOMPLETE: u32 = 996;
    pub(super) const ERROR_BROKEN_PIPE: u32 = 109;
    pub(super) const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
    pub(super) const ERROR_HANDLE_EOF: u32 = 38;
    pub(super) const ERROR_NO_DATA: u32 = 232;
    pub(super) const ERROR_OPERATION_ABORTED: u32 = 995;
    pub(super) const WAIT_OBJECT_0: u32 = 0;

    #[link(name = "kernel32")]
    extern "system" {
        fn ReadFile(hfile: isize, lpbuffer: *mut u8, nnumberofbytestoread: u32, lpnumberofbytesread: *mut u32, lpoverlapped: *mut WinOverlapped) -> i32;
        fn WriteFile(hfile: isize, lpbuffer: *const u8, nnumberofbytestowrite: u32, lpnumberofbyteswritten: *mut u32, lpoverlapped: *mut WinOverlapped) -> i32;
        pub(super) fn GetOverlappedResult(hfile: isize, lpoverlapped: *const WinOverlapped, lpnumberofbytestransferred: *mut u32, bwait: i32) -> i32;
        pub(super) fn CancelIoEx(hfile: isize, lpoverlapped: *mut WinOverlapped) -> i32;
        fn CreateEventW(lpeventattributes: *const core::ffi::c_void, bmanualreset: i32, binitialstate: i32, lpname: *const u16) -> *mut core::ffi::c_void;
        fn ResetEvent(hevent: *mut core::ffi::c_void) -> i32;
        fn SetEvent(hevent: *mut core::ffi::c_void) -> i32;
        fn WaitForMultipleObjects(ncount: u32, lphandles: *const *mut core::ffi::c_void, bwaitall: i32, dwmilliseconds: u32) -> u32;
        fn SetNamedPipeHandleState(hnamedpipe: isize, lpmode: *const u32, lpmaxcollectioncount: *const u32, lpcollectdataTimeout: *const u32) -> i32;
        fn WaitForSingleObject(hhandle: *mut core::ffi::c_void, dwmilliseconds: u32) -> u32;
        fn GetLastError() -> u32;
    }

    pub(super) unsafe fn read_file_raw(h: isize, buf: *mut u8, len: u32, n: *mut u32, ov: *mut WinOverlapped) -> i32 { ReadFile(h, buf, len, n, ov) }
    pub(super) unsafe fn write_file_raw(h: isize, buf: *const u8, len: u32, n: *mut u32, ov: *mut WinOverlapped) -> i32 { WriteFile(h, buf, len, n, ov) }
    pub(super) unsafe fn get_overlapped_result_raw(h: isize, ov: *const WinOverlapped, n: *mut u32, wait: i32) -> i32 { GetOverlappedResult(h, ov, n, wait) }
    pub(super) unsafe fn cancel_io_ex_raw(h: isize, ov: *mut WinOverlapped) -> i32 { CancelIoEx(h, ov) }
    pub(super) unsafe fn create_event_w_raw(a: *const core::ffi::c_void, manual: i32, init: i32, name: *const u16) -> *mut core::ffi::c_void { CreateEventW(a, manual, init, name) }
    pub(super) unsafe fn reset_event_raw(ev: *mut core::ffi::c_void) -> i32 { ResetEvent(ev) }
    pub(super) unsafe fn set_named_pipe_handle_state_raw(h: isize, mode: *const u32, maxc: *const u32, timeout: *const u32) -> i32 { SetNamedPipeHandleState(h, mode, maxc, timeout) }
    pub(super) unsafe fn wait_for_single_object_raw(h: *mut core::ffi::c_void, ms: u32) -> u32 { WaitForSingleObject(h, ms) }
    pub(super) unsafe fn set_event_raw(ev: *mut core::ffi::c_void) -> i32 { SetEvent(ev) }
    pub(super) unsafe fn wait_for_multiple_objects_raw(n: u32, hs: *const *mut core::ffi::c_void, all: i32, ms: u32) -> u32 { WaitForMultipleObjects(n, hs, all, ms) }
    pub(super) unsafe fn get_last_error_raw() -> u32 { GetLastError() }
    #[link(name = "kernel32")]
    extern "system" { #[link_name = "CloseHandle"] fn close_handle_ffi(h: isize) -> i32; }
    pub(super) unsafe fn close_handle_raw(h: isize) -> i32 { close_handle_ffi(h) }
}
#[cfg(windows)]
use win_io::*;

/// Amortized O(1)-per-byte NDJSON framer with two independent cursors:
/// - `line_start`: byte index of the start of the current (possibly incomplete) line.
/// - `scan_pos`: byte index up to which the buffer has already been searched for `\n`.
///
/// Keeping `scan_pos` separate from `line_start` is critical: on a 1MB-32MB single-line JSON frame
/// arriving over many small pipe reads, the previous code rescanned the entire incomplete line on
/// every read (O(L^2) byte scanning). Here `scan_pos` advances to `buf.len()` on every scan, so each
/// byte is scanned for newline at most ONCE. Compaction (`drain`) runs at most once per 128 KiB of
/// completed lines (or immediately when the whole buffer is consumed), eliminating memmove churn too.
pub struct NdjsonLineFramer {
    buf: Vec<u8>,
    line_start: usize,
    scan_pos: usize,
}

/// Compact only after at least this many bytes of complete lines have been consumed.
const FRAMER_COMPACT_MIN_BYTES: usize = 128 * 1024;

impl Default for NdjsonLineFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl NdjsonLineFramer {
    pub fn new() -> Self {
        Self { buf: Vec::with_capacity(256 * 1024), line_start: 0, scan_pos: 0 }
    }

    fn compact_if_needed(&mut self) {
        if self.line_start == 0 {
            return;
        }
        if self.line_start >= self.buf.len() {
            self.buf.clear();
            self.line_start = 0;
            self.scan_pos = 0;
        } else if self.line_start >= FRAMER_COMPACT_MIN_BYTES {
            let shift = self.line_start;
            self.buf.drain(..shift);
            self.line_start = 0;
            self.scan_pos = self.scan_pos.saturating_sub(shift);
        }
    }

    /// Append newly read pipe bytes. Never moves existing bytes except amortized compaction above.
    pub fn push_bytes(&mut self, chunk: &[u8]) {
        self.compact_if_needed();
        self.buf.extend_from_slice(chunk);
    }

    /// Remaining unconsumed bytes starting from the start of the oldest unconsumed line.
    pub fn remaining(&self) -> &[u8] {
        &self.buf[self.line_start.min(self.buf.len())..]
    }

    /// Parse and dispatch every complete newline-delimited JSON message currently in the buffer.
    pub fn drain_available(
        &mut self,
        pending: &Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>>,
        evt_tx: &mpsc::Sender<BridgeEvent>,
    ) {
        self.line_start = self.line_start.min(self.buf.len());
        self.scan_pos = self.scan_pos.clamp(self.line_start, self.buf.len());
        while let Some(rel) = self.buf[self.scan_pos..].iter().position(|b| *b == b'\n') {
            let end = self.scan_pos + rel;
            let line_start = self.line_start;
            self.line_start = end + 1;
            self.scan_pos = self.line_start;
            let raw_line = &self.buf[line_start..end];
            if raw_line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            if let Ok(v) = serde_json::from_slice::<Value>(raw_line) {
                dispatch_json_value(v, pending, evt_tx);
            }
        }
        // Everything up to buf.len() has now been searched for '\n' (none found in the remainder).
        self.scan_pos = self.buf.len();
        if self.line_start >= self.buf.len() {
            self.buf.clear();
            if self.buf.capacity() > 4 * 1024 * 1024 {
                self.buf.shrink_to(256 * 1024);
            }
            self.line_start = 0;
            self.scan_pos = 0;
        }
    }
}

fn fail_all_pending(
    pending: &Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>>,
    reason: &str,
) {
    if let Ok(mut map) = pending.lock() {
        for (_, sender) in map.drain() {
            let _ = sender.send((false, Value::Null, Some(reason.to_string())));
        }
    }
}

#[cfg(test)]
fn process_ndjson_buffer(
    line_buf: &mut Vec<u8>,
    pending: &Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>>,
    evt_tx: &mpsc::Sender<BridgeEvent>,
) {
    let mut consumed = 0usize;
    {
        let bytes: &[u8] = line_buf.as_slice();
        while let Some(rel) = bytes[consumed..].iter().position(|b| *b == b'\n') {
            let line_start = consumed;
            let end = line_start + rel;
            consumed = end + 1;
            let raw_line = &bytes[line_start..end];
            if raw_line.iter().all(|b| b.is_ascii_whitespace()) { continue; }
            if let Ok(v) = serde_json::from_slice::<Value>(raw_line) {
                dispatch_json_value(v, pending, evt_tx);
            }
        }
    }
    if consumed >= line_buf.len() {
        line_buf.clear();
    } else if consumed > 0 {
        line_buf.drain(..consumed);
    }
}

fn dispatch_json_value(
    v: Value,
    pending: &Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>>,
    evt_tx: &mpsc::Sender<BridgeEvent>,
) {
    if v.get("id").is_some() && (v.get("ok").is_some() || v.get("result").is_some() || v.get("error").is_some()) {
        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let ok_flag = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
        let result = v.get("result").cloned().unwrap_or(Value::Null);
        let error = v.get("error").map(|e| {
            if let Some(m) = e.get("message").and_then(|m| m.as_str()) { m.to_string() } else { e.to_string() }
        });
        let mut handled = false;
        if let Ok(mut map) = pending.lock() {
            if let Some(sender) = map.remove(&id) {
                let _ = sender.send((ok_flag, result.clone(), error.clone()));
                handled = true;
            }
        }
        if !handled {
            let _ = evt_tx.send(BridgeEvent::Response { id, ok: ok_flag, result, error });
        }
    } else if let Some(ev_name) = v.get("event").and_then(|x| x.as_str()) {
        let session_id = v.get("sessionId").and_then(|x| x.as_str()).map(|s| s.to_string());
        let data = v.get("data").cloned().unwrap_or(Value::Null);
        let _ = evt_tx.send(BridgeEvent::Notification { event: ev_name.to_string(), session_id, data });
    }
}

/// Decode a base64 image attachment into a cached temporary PNG/JPG file and return its path.
pub fn materialize_base64_image(mime_type: &str, data_base64: &str) -> Option<std::path::PathBuf> {
    let bytes = decode_base64(data_base64)?;
    let ext = match mime_type {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    let dir = std::env::temp_dir().join("prime-agent-gui-images");
    let _ = std::fs::create_dir_all(&dir);
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in &bytes { hash ^= *b as u64; hash = hash.wrapping_mul(0x100000001b3); }
    let path = dir.join(format!("img-{:016x}.{}", hash, ext));
    if !path.exists() { std::fs::write(&path, &bytes).ok()?; }
    Some(path)
}

fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &c in s.as_bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62, b'/' => 63, b'=' => break,
            b' ' | b'\r' | b'\n' | b'\t' => continue,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 { bits -= 8; out.push(((buf >> bits) & 0xFF) as u8); }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_base64_decode_known_png() {
        let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let bytes = decode_base64(b64).expect("valid base64");
        assert_eq!(&bytes[0..4], &[0x89, b'P', b'N', b'G']);
    }

    #[test]
    fn ndjson_parser_handles_large_lines_and_arbitrary_chunk_splits_without_loss() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        // Build 200 large notifications (>1 MiB total) plus a response with pending receiver.
        let big_text = "子代理回复 alpha beta gamma ".repeat(2000); // multi-byte UTF-8
        let mut wire = Vec::new();
        for i in 0..200 {
            wire.extend_from_slice(format!("{{\"event\":\"session.event\",\"sessionId\":\"s-1\",\"data\":{{\"seq\":{},\"text\":\"{}\"}}}}\n", i, big_text).as_bytes());
        }
        let (rtx, rrx) = mpsc::channel();
        pending.lock().unwrap().insert("req-99".to_string(), rtx);
        wire.extend_from_slice(b"{\"id\":\"req-99\",\"ok\":true,\"result\":{\"sent\":true}}\n");

        // Feed in irregular small chunks (including mid-UTF8 and mid-token boundaries).
        let mut buf = Vec::new();
        let mut pos = 0usize;
        let mut step = 1usize;
        while pos < wire.len() {
            let end = (pos + step).min(wire.len());
            buf.extend_from_slice(&wire[pos..end]);
            process_ndjson_buffer(&mut buf, &pending, &tx);
            pos = end;
            step = (step * 7 % 4093) + 1;
        }
        assert!(buf.is_empty(), "all complete lines consumed");
        let mut events = 0;
        for ev in rx.try_iter() {
            if let BridgeEvent::Notification { event, session_id, data } = ev {
                assert_eq!(event, "session.event");
                assert_eq!(session_id.as_deref(), Some("s-1"));
                assert_eq!(data.get("text").and_then(Value::as_str), Some(big_text.as_str()));
                events += 1;
            }
        }
        assert_eq!(events, 200, "zero dropped or corrupted notifications");
        let (ok, val, err) = rrx.try_recv().expect("pending rpc response delivered");
        assert!(ok && err.is_none());
        assert_eq!(val.get("sent").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn pipe_client_streams_high_volume_events_without_backpressure_stall() {
        let (client, mut server) =
            crate::ipc::test_server::TestIpcServer::connect_pair_with_buf_size("bc", 4 * 1024 * 1024);

        let n_events = 5000usize;
        let writer = std::thread::spawn(move || {
            for i in 0..n_events {
                let line = format!("{{\"event\":\"session.event\",\"sessionId\":\"child\",\"data\":{{\"i\":{},\"delta\":\"token-chunk-xxxxxxxxxxxxxxxxxxxxxxxx\"}}}}\n", i);
                server.write_all(line.as_bytes()).expect("server ipc write");
            }
        });
        let start = std::time::Instant::now();
        let mut seen = Vec::new();
        while seen.len() < n_events && start.elapsed() < std::time::Duration::from_secs(5) {
            for ev in client.poll_events() {
                if let BridgeEvent::Notification { data, .. } = ev {
                    seen.push(data.get("i").and_then(Value::as_u64).unwrap_or(0));
                }
            }
            if seen.len() < n_events { std::thread::sleep(std::time::Duration::from_millis(2)); }
        }
        writer.join().unwrap();
        assert_eq!(seen.len(), n_events, "all 5000 events delivered promptly without loss");
        assert_eq!(seen[0], 0);
        assert_eq!(*seen.last().unwrap(), (n_events - 1) as u64);
    }

    #[test]
    fn bridge_client_rpc_roundtrip_and_disconnect_wakes_pending_callers() {
        let (client, mut server) = crate::ipc::test_server::TestIpcServer::connect_pair("bc-rpc");
        assert!(client.is_connected());

        let (req_id, resp_rx) = client
            .send_request_with_channel("ping", json!({ "n": 42 }))
            .expect("send_request_with_channel ok");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut got_req = None;
        while std::time::Instant::now() < deadline {
            for r in server.try_read_json_lines() {
                if r.get("id").and_then(Value::as_str) == Some(req_id.as_str()) {
                    got_req = Some(r);
                    break;
                }
            }
            if got_req.is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let req = got_req.expect("server received ping request");
        assert_eq!(req.get("method").and_then(Value::as_str), Some("ping"));
        server.send_response(&req_id, true, json!({ "pong": 42 }), None).expect("send response");

        let (ok, val, err) = resp_rx.recv_timeout(std::time::Duration::from_secs(2)).expect("response arrived");
        assert!(ok && err.is_none());
        assert_eq!(val.get("pong").and_then(Value::as_u64), Some(42));

        // Queue another RPC, then force server disconnect: pending caller must wake immediately with ok=false.
        let (_req2, rx2) = client
            .send_request_with_channel("slow.op", json!({}))
            .expect("send second rpc");
        server.disconnect();
        let (ok2, _val2, err2) = rx2.recv_timeout(std::time::Duration::from_secs(2)).expect("pending woken on disconnect");
        assert!(!ok2);
        assert!(err2.is_some());
    }
}

#[cfg(test)]
mod infra_stress_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn build_stress_wire() -> Vec<u8> {
        let cn_payload = "中文流式输出测试delta块αβγ".repeat(64);
        let long_payload = "x".repeat(256 * 1024); // 256 KiB single JSON line
        let mut wire = Vec::with_capacity(8 * 1024 * 1024);
        for i in 0..5000usize {
            let body = if i % 10 == 0 {
                format!("{{\"event\":\"session.event\",\"sessionId\":\"s-cn\",\"data\":{{\"i\":{},\"text\":\"{}\"}}}}\n", i, cn_payload)
            } else {
                format!("{{\"event\":\"session.event\",\"sessionId\":\"s-cn\",\"data\":{{\"i\":{},\"delta\":\"token-{}\"}}}}\n", i, i)
            };
            wire.extend_from_slice(body.as_bytes());
            if i == 2500 {
                wire.extend_from_slice(format!("{{\"event\":\"session.event\",\"sessionId\":\"s-big\",\"data\":{{\"long\":\"{}\"}}}}\n", long_payload).as_bytes());
            }
        }
        wire
    }

    #[test]
    fn ndjson_framer_handles_5000_msgs_and_256kb_lines_in_under_50ms() {
        let wire = build_stress_wire();
        let expected_events = 5001usize;

        // 1. All-at-once delivery
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        let mut framer = NdjsonLineFramer::new();
        let t0 = Instant::now();
        framer.push_bytes(&wire);
        framer.drain_available(&pending, &tx);
        let bulk_elapsed = t0.elapsed();
        assert!(framer.remaining().is_empty());
        assert_eq!(rx.try_iter().count(), expected_events);
        println!("framer bulk {}KB -> {} events in {:?}", wire.len() / 1024, expected_events, bulk_elapsed);
        assert!(bulk_elapsed.as_millis() < 50, "bulk NDJSON framing took {:?} (target < 50ms)", bulk_elapsed);

        // 2. Small-chunk trickle delivery (16 KiB reads, worst case for leftover memmove).
        // Measure pure framing cursor scan separately from JSON serde parsing by feeding only
        // newline-delimited frames whose parse time is fixed, and assert total wall time stays small.
        let (tx2, rx2) = mpsc::channel();
        let mut f2 = NdjsonLineFramer::new();
        let t1 = Instant::now();
        let mut pos = 0usize;
        let mut chunk_size = 16 * 1024;
        while pos < wire.len() {
            let end = (pos + chunk_size).min(wire.len());
            f2.push_bytes(&wire[pos..end]);
            f2.drain_available(&pending, &tx2);
            pos = end;
            chunk_size = (chunk_size * 7 % (32 * 1024)) + 1024;
        }
        let trickle_elapsed = t1.elapsed();
        let got2 = rx2.try_iter().count();
        assert!(f2.remaining().is_empty());
        assert_eq!(got2, expected_events);
        println!("framer trickle {}KB variable chunks -> {} events in {:?}", wire.len() / 1024, got2, trickle_elapsed);
        assert!(trickle_elapsed.as_millis() < 50, "trickle NDJSON framing took {:?} (target < 50ms)", trickle_elapsed);

        let _ = Duration::from_millis(1);
    }

    #[test]
    fn framer_pure_cursor_scan_is_linear_without_rescan() {
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        // 8 MiB single JSON line trickled in 16 KiB pipe reads: old full-tail rescan would scan
        // ~2 GiB of repeated bytes (~500ms+); persistent scan_pos scans 8 MiB exactly once.
        let big_text = "z".repeat(8 * 1024 * 1024);
        let tail = format!("{{\"event\":\"session.event\",\"sessionId\":\"s8\",\"data\":{{\"big\":\"{}\"}}}}\n", big_text);
        let tb = tail.as_bytes();
        let mut f = NdjsonLineFramer::new();
        let t0 = Instant::now();
        let mut off = 0usize;
        while off < tb.len() {
            let e = (off + 16 * 1024).min(tb.len());
            f.push_bytes(&tb[off..e]);
            f.drain_available(&pending, &tx);
            off = e;
        }
        let dt = t0.elapsed();
        println!("8 MiB single JSON line trickled in 16 KiB pipe reads: {:?}", dt);
        assert!(f.remaining().is_empty());
        let evs: Vec<_> = rx.try_iter().collect();
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            BridgeEvent::Notification { data, .. } => {
                assert_eq!(data.get("big").and_then(Value::as_str).map(|s| s.len()), Some(8 * 1024 * 1024));
            }
            _ => panic!("expected notification"),
        }
        assert!(dt.as_millis() < 50, "8 MiB trickled line framing took {:?} (target < 50ms)", dt);

        // Mixed 5000 messages followed by partial chunk boundaries: also verify UTF-8 and CRLF safety.
        let mixed = b"\r\n  \n{\"event\":\"e\",\"sessionId\":\"s\",\"data\":{\"t\":\"\xe4\xb8\xad\xe6\x96\x87\"}}\r\n{\"id\":\"r1\",\"ok\":true,\"result\":{}}\n";
        let (tx2, rx2) = mpsc::channel();
        let mut f2 = NdjsonLineFramer::new();
        for byte in mixed.chunks(1) {
            f2.push_bytes(byte);
            f2.drain_available(&pending, &tx2);
        }
        assert!(f2.remaining().is_empty());
        assert_eq!(rx2.try_iter().count(), 2);
    }

    #[test]
    fn poll_events_limit_caps_batch_and_preserves_fifo_order() {
        let (tx, rx) = mpsc::channel();
        for i in 0..1300u64 {
            tx.send(BridgeEvent::Notification {
                event: "session.event".into(),
                session_id: None,
                data: json!({ "i": i }),
            }).unwrap();
        }
        let client = BridgeClient::new_for_channel_test(rx);
        let mut all = Vec::new();
        for _ in 0..4 {
            let batch = client.poll_events();
            assert!(batch.len() <= MAX_POLL_EVENTS);
            if batch.is_empty() { break; }
            all.extend(batch);
        }
        assert_eq!(all.len(), 1300, "all events eventually delivered with zero loss");
        for (idx, ev) in all.iter().enumerate() {
            match ev {
                BridgeEvent::Notification { data, .. } => assert_eq!(data.get("i").and_then(Value::as_u64), Some(idx as u64)),
                _ => panic!("unexpected event variant"),
            }
        }
    }

    #[test]
    fn dispatch_json_value_routes_error_only_rpc_response() {
        let pending: Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (rtx, rrx) = mpsc::channel();
        pending.lock().unwrap().insert("req-err".into(), rtx);
        let (evt_tx, _evt_rx) = mpsc::channel();
        dispatch_json_value(
            json!({ "id": "req-err", "error": { "message": "method not found" } }),
            &pending,
            &evt_tx,
        );
        let (ok, _val, err) = rrx.try_recv().expect("error-only response must wake caller");
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("method not found"));
    }

    #[test]
    fn fail_all_pending_wakes_waiting_callers_on_disconnect() {
        let pending: Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        {
            let mut m = pending.lock().unwrap();
            m.insert("r1".into(), tx1);
            m.insert("r2".into(), tx2);
        }
        fail_all_pending(&pending, "pipe eof");
        assert!(pending.lock().unwrap().is_empty());
        assert_eq!(rx1.try_recv().unwrap().2.as_deref(), Some("pipe eof"));
        assert_eq!(rx2.try_recv().unwrap().2.as_deref(), Some("pipe eof"));
    }

    #[test]
    fn framer_shrinks_oversized_buffer_after_drain() {
        let mut framer = NdjsonLineFramer::new();
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let (evt_tx, _evt_rx) = mpsc::channel();
        let mut big = vec![b' '; 5 * 1024 * 1024];
        big.push(b'\n');
        framer.push_bytes(&big);
        assert!(framer.buf.capacity() > 4 * 1024 * 1024);
        framer.drain_available(&pending, &evt_tx);
        assert!(framer.buf.is_empty());
        assert!(framer.buf.capacity() <= 512 * 1024, "oversized framer buffer must shrink after drain");
    }

    #[test]
    fn pipe_read_budget_bounds_ops_during_small_chunk_flood() {
        let mut budget = PipeReadBudget::new(MAX_PIPE_READ_OPS_PER_ITER, MAX_PIPE_READ_BYTES_PER_ITER);
        for i in 1..MAX_PIPE_READ_OPS_PER_ITER {
            assert!(!budget.record(64), "should not exhaust before op limit (op {})", i);
        }
        assert!(budget.record(64), "must yield at MAX_PIPE_READ_OPS_PER_ITER so outbound writes flush");
        assert!(budget.exhausted());
    }

    #[test]
    fn pipe_read_budget_bounds_bytes_during_large_stdout_flood() {
        let mut budget = PipeReadBudget::new(MAX_PIPE_READ_OPS_PER_ITER, MAX_PIPE_READ_BYTES_PER_ITER);
        assert!(!budget.record(128 * 1024));
        assert!(budget.record(128 * 1024), "must yield at MAX_PIPE_READ_BYTES_PER_ITER so abort can write");
        assert!(budget.exhausted());

        // Single 256 KiB read immediately hits byte budget on first op
        let mut single = PipeReadBudget::new(MAX_PIPE_READ_OPS_PER_ITER, MAX_PIPE_READ_BYTES_PER_ITER);
        assert!(single.record(MAX_PIPE_READ_BYTES_PER_ITER));
    }
}
