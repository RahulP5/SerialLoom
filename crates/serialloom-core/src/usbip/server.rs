//! USB/IP server exporting virtual CDC-ACM devices on 127.0.0.1.
//!
//! A USB/IP client (the usbip-win2 virtual host controller on Windows)
//! "imports" a device by bus ID. From then on the TCP connection carries USB
//! requests (URBs). Bulk OUT data from the host is what the program wrote to
//! the COM port; bulk IN requests stay pending until SerialLoom has data for
//! the program. Neither side loses data to a full buffer while the other
//! keeps up: SerialLoom holds back the program's write until it has caught
//! up, and waits for a program that is still reading.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use super::cdc::{self, CdcState, ControlReply};
use super::protocol::{self as p, Command, DeviceInfo, OpRequest, Submit};
use crate::driver::{ControlChannel, ControlState};
use crate::model::ControlLines;

/// Bytes buffered in each direction. Past it, the program's writes wait
/// for SerialLoom, and SerialLoom's writes wait for the program.
const BUFFER_LIMIT: usize = 256 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long SerialLoom's writes wait for a program that has stopped
/// reading. After that, data for it is dropped until it reads again.
#[cfg(not(test))]
const READ_STALL: Duration = Duration::from_secs(2);
#[cfg(test)]
const READ_STALL: Duration = Duration::from_millis(300);
/// Control line changes kept for the hub. It takes them within
/// milliseconds; a program toggling faster than that loses the oldest.
const LINE_CHANGES_MAX: usize = 64;

struct Pending {
    seqnum: u32,
    length: u32,
}

struct DevState {
    cdc: CdcState,
    /// Data for the program (bulk IN).
    to_host: VecDeque<u8>,
    /// Data the program wrote (bulk OUT).
    from_host: VecDeque<u8>,
    pending_in: VecDeque<Pending>,
    pending_notify: VecDeque<Pending>,
    /// Bulk OUT requests held back while `from_host` is over the limit.
    /// Their data is already in `from_host`, in the same order. Holding the
    /// completion makes the program's write wait, as a busy device would.
    pending_out: VecDeque<Pending>,
    /// When usbser.sys last asked for data (the program is reading).
    last_read: Option<Instant>,
    /// Last SERIAL_STATE sent; `None` before the first one and after the
    /// program closed the port, so each program gets the lines at once.
    notified: Option<u16>,
    /// Writer half of the client connection while imported.
    conn: Option<TcpStream>,
    /// SerialLoom has the control side open.
    control_open: bool,
    /// One end of a null-modem pair: the other program's DTR, which the
    /// program here sees as DSR and DCD. `None`: they are on while
    /// SerialLoom has the control side open.
    peer_dtr: Option<bool>,
    /// A program has the COM port open. usbser.sys starts reading (bulk IN)
    /// and the notification pipe (interrupt IN) when a program opens the
    /// port, and cancels both when it closes the port. A read cancelled
    /// while the notification pipe runs is a pause: usbser.sys also stops
    /// reading while its receive buffer is full and reads again once the
    /// program does. DTR cannot tell: programs may read with DTR low.
    port_open: bool,
    /// usbser.sys has the notification pipe running (submitted, not cancelled).
    notify_active: bool,
    /// The last bulk IN request completed, with its data. A cancel can cross
    /// its completion; usbip-win2 then drops the data, so it is sent again.
    /// usbser.sys keeps one read outstanding, so the last one is enough.
    last_in: Option<(u32, Vec<u8>)>,
    /// The last notification request completed. Same as `last_in`.
    last_notify: Option<u32>,
    /// The program's control lines as last passed on (see [`output_lines`]).
    lines: ControlLines,
    /// Changes of `lines` the hub has not taken yet, oldest first. Kept only
    /// while SerialLoom has the control side open.
    line_changes: VecDeque<ControlLines>,
}

/// One exported virtual serial device.
pub struct VirtualDevice {
    pub info: DeviceInfo,
    state: Mutex<DevState>,
    data_ready: Condvar,
    /// Signalled when data for the program leaves `to_host`, or the port closes.
    room: Condvar,
}

impl VirtualDevice {
    fn new(info: DeviceInfo, serial: &str) -> Self {
        Self {
            info,
            state: Mutex::new(DevState {
                cdc: CdcState::new(serial),
                to_host: VecDeque::new(),
                from_host: VecDeque::new(),
                pending_in: VecDeque::new(),
                pending_notify: VecDeque::new(),
                pending_out: VecDeque::new(),
                last_read: None,
                notified: None,
                conn: None,
                control_open: false,
                peer_dtr: None,
                port_open: false,
                notify_active: false,
                last_in: None,
                last_notify: None,
                lines: ControlLines::OFF,
                line_changes: VecDeque::new(),
            }),
            data_ready: Condvar::new(),
            room: Condvar::new(),
        }
    }

    pub fn busid(&self) -> &str {
        &self.info.busid
    }

    /// Imported by a USB/IP client (i.e. plugged into Windows).
    pub fn is_attached(&self) -> bool {
        self.state.lock().conn.is_some()
    }

    /// A program has the COM port open.
    pub fn is_port_open(&self) -> bool {
        self.state.lock().port_open
    }

    /// Closes the client connection, which unplugs the device.
    pub fn disconnect(&self) {
        if let Some(conn) = self.state.lock().conn.take() {
            let _ = conn.shutdown(Shutdown::Both);
        }
    }

    /// Opens the SerialLoom side. Only one at a time.
    pub fn open_control(self: &Arc<Self>) -> io::Result<DeviceChannel> {
        self.open(None)
    }

    /// Opens the SerialLoom side as one end of a null-modem pair: DSR and
    /// DCD stay off until [`ControlChannel::set_peer_dtr`] says otherwise.
    pub fn open_paired(self: &Arc<Self>) -> io::Result<DeviceChannel> {
        self.open(Some(false))
    }

    fn open(self: &Arc<Self>, peer_dtr: Option<bool>) -> io::Result<DeviceChannel> {
        let mut st = self.state.lock();
        if st.control_open {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the port is already attached to another SerialLoom hub",
            ));
        }
        st.control_open = true;
        st.peer_dtr = peer_dtr;
        st.from_host.clear();
        // Changes from before the hub was there are history, not a pulse to replay.
        st.line_changes.clear();
        st.lines = output_lines(&st);
        flush_notify(&mut st);
        Ok(DeviceChannel(Arc::clone(self)))
    }

    fn attach(&self, conn: TcpStream) {
        let mut st = self.state.lock();
        st.conn = Some(conn);
        st.notified = None;
        st.to_host.clear();
        st.from_host.clear();
        st.pending_out.clear();
    }

    fn detach(&self) {
        let mut st = self.state.lock();
        st.conn = None;
        st.pending_in.clear();
        st.pending_notify.clear();
        st.pending_out.clear();
        st.last_read = None;
        self.room.notify_all();
        st.port_open = false;
        st.notify_active = false;
        st.last_in = None;
        st.last_notify = None;
        st.cdc.dtr = false;
        st.cdc.rts = false;
        st.cdc.configured = false;
        note_lines(&mut st);
        // The other end of a pair sees DTR drop.
        self.data_ready.notify_all();
    }

    fn on_submit(&self, s: Submit) {
        let mut st = self.state.lock();
        match s.ep {
            0 => {
                let reply = st.cdc.control(&s.setup, &s.data);
                if note_lines(&mut st) {
                    // RTS or DTR for the other end of a pair or a serial
                    // port: wake the hub, which waits in `read`.
                    self.data_ready.notify_all();
                }
                let msg = match reply {
                    ControlReply::Data(d) if s.direction == p::DIR_IN => {
                        p::encode_ret_submit(s.seqnum, 0, &d, d.len())
                    }
                    ControlReply::Data(_) => p::encode_ret_submit(s.seqnum, 0, &[], s.data.len()),
                    ControlReply::Stall => p::encode_ret_submit(s.seqnum, p::EPIPE, &[], 0),
                };
                send(&mut st, &msg);
                flush_notify(&mut st);
            }
            cdc::EP_DATA_OUT if s.direction == p::DIR_OUT => {
                let n = s.data.len();
                if !st.control_open {
                    // Nothing on SerialLoom's side: like a cable with nothing
                    // on the other end.
                    send(&mut st, &p::encode_ret_submit(s.seqnum, 0, &[], n));
                    return;
                }
                st.from_host.extend(&s.data);
                self.data_ready.notify_all();
                if st.pending_out.is_empty() && st.from_host.len() <= BUFFER_LIMIT {
                    send(&mut st, &p::encode_ret_submit(s.seqnum, 0, &[], n));
                } else {
                    // SerialLoom is behind: the write completes once it catches up.
                    st.pending_out.push_back(Pending {
                        seqnum: s.seqnum,
                        length: n as u32,
                    });
                }
            }
            cdc::EP_DATA_IN if s.direction == p::DIR_IN => {
                self.mark_open(&mut st);
                st.last_read = Some(Instant::now());
                st.pending_in.push_back(Pending {
                    seqnum: s.seqnum,
                    length: s.length,
                });
                flush_in(&mut st);
                self.room.notify_all();
            }
            cdc::EP_NOTIFY if s.direction == p::DIR_IN => {
                self.mark_open(&mut st);
                st.notify_active = true;
                st.pending_notify.push_back(Pending {
                    seqnum: s.seqnum,
                    length: s.length,
                });
                flush_notify(&mut st);
            }
            _ => send(&mut st, &p::encode_ret_submit(s.seqnum, p::EPIPE, &[], 0)),
        }
    }

    fn mark_open(&self, st: &mut DevState) {
        if !st.port_open {
            st.port_open = true;
            // Its lines now count for the other end of a pair.
            note_lines(st);
            self.data_ready.notify_all();
            tracing::info!("virtual device {}: a program opened the port", self.info.busid);
        }
    }

    fn on_unlink(&self, seqnum: u32, victim: u32) {
        let mut st = self.state.lock();
        let crossed_read = st.last_in.as_ref().is_some_and(|(seq, _)| *seq == victim);
        if crossed_read && let Some((_, data)) = st.last_in.take() {
            // The host cancelled this read before our completion reached it
            // and dropped the data: it goes out again with the next read.
            tracing::debug!(
                "virtual device {}: a read was cancelled as it completed; resending {} bytes",
                self.info.busid,
                data.len()
            );
            let mut again = VecDeque::from(data);
            again.append(&mut st.to_host);
            st.to_host = again;
        }
        let cancels_read = crossed_read || st.pending_in.iter().any(|q| q.seqnum == victim);
        let cancels_notify =
            st.last_notify == Some(victim) || st.pending_notify.iter().any(|q| q.seqnum == victim);
        let held_write = st.pending_out.iter().position(|q| q.seqnum == victim);
        if let Some(i) = held_write {
            // The program cancelled a write that was held back (a write
            // timeout, or closing the port): take back what SerialLoom has
            // not passed on yet. Held writes fill the end of `from_host`.
            let later: usize = st.pending_out.iter().skip(i + 1).map(|q| q.length as usize).sum();
            let end = st.from_host.len().saturating_sub(later);
            let start = end.saturating_sub(st.pending_out[i].length as usize);
            st.from_host.drain(start..end);
            st.pending_out.remove(i);
            release_out(&mut st);
        }
        let before = st.pending_in.len() + st.pending_notify.len();
        st.pending_in.retain(|q| q.seqnum != victim);
        st.pending_notify.retain(|q| q.seqnum != victim);
        let removed = held_write.is_some() || before != st.pending_in.len() + st.pending_notify.len();
        if cancels_notify && st.pending_notify.is_empty() {
            st.notify_active = false;
        }
        if (cancels_read || cancels_notify) && st.port_open && st.pending_in.is_empty() {
            if st.notify_active {
                // usbser.sys stopped reading because its buffer is full.
                // Keep the data: it reads again once the program does.
                tracing::debug!("virtual device {}: the program is not reading", self.info.busid);
            } else {
                // The program closed the port. Its successor must not get
                // old data, and gets DSR/DCD at once.
                st.port_open = false;
                st.to_host.clear();
                st.notified = None;
                note_lines(&mut st);
                self.room.notify_all();
                self.data_ready.notify_all();
                tracing::info!("virtual device {}: the program closed the port", self.info.busid);
            }
        }
        let status = if removed { p::ECONNRESET } else { 0 };
        send(&mut st, &p::encode_ret_unlink(seqnum, status));
    }
}

fn send(st: &mut DevState, bytes: &[u8]) {
    let failed = match st.conn.as_mut() {
        Some(conn) => p::write_all(conn, bytes).is_err(),
        None => false,
    };
    if failed && let Some(conn) = st.conn.take() {
        let _ = conn.shutdown(Shutdown::Both);
    }
}

/// Completes held-back writes once SerialLoom has caught up.
fn release_out(st: &mut DevState) {
    if st.from_host.len() > BUFFER_LIMIT {
        return;
    }
    while let Some(q) = st.pending_out.pop_front() {
        let msg = p::encode_ret_submit(q.seqnum, 0, &[], q.length as usize);
        send(st, &msg);
    }
}

/// Completes pending bulk IN requests with queued data.
fn flush_in(st: &mut DevState) {
    while !st.to_host.is_empty() {
        let Some(req) = st.pending_in.pop_front() else {
            break;
        };
        let n = (req.length as usize).min(st.to_host.len());
        let chunk: Vec<u8> = st.to_host.drain(..n).collect();
        let msg = p::encode_ret_submit(req.seqnum, 0, &chunk, n);
        send(st, &msg);
        st.last_in = Some((req.seqnum, chunk));
    }
}

/// The program's RTS and DTR as a cable passes them on: off while no
/// program has the port open, as on a real port.
fn output_lines(st: &DevState) -> ControlLines {
    ControlLines {
        rts: st.port_open && st.cdc.rts,
        dtr: st.port_open && st.cdc.dtr,
    }
}

/// Notes a change of [`output_lines`] for the hub. Returns whether they changed.
fn note_lines(st: &mut DevState) -> bool {
    let now = output_lines(st);
    if now == st.lines {
        return false;
    }
    st.lines = now;
    if st.control_open {
        if st.line_changes.len() == LINE_CHANGES_MAX {
            st.line_changes.pop_front();
        }
        st.line_changes.push_back(now);
    }
    true
}

/// Reports DCD/DSR when they change: on while SerialLoom is attached, or
/// for one end of a pair, while the other program has DTR on.
fn flush_notify(st: &mut DevState) {
    if !st.cdc.configured {
        return;
    }
    let up = st.control_open && st.peer_dtr.unwrap_or(true);
    let bits: u16 = if up { 0x3 } else { 0x0 };
    if st.notified == Some(bits) {
        return;
    }
    if let Some(req) = st.pending_notify.pop_front() {
        let mut data = cdc::serial_state_notification(bits & 1 != 0, bits & 2 != 0);
        data.truncate(req.length as usize);
        let msg = p::encode_ret_submit(req.seqnum, 0, &data, data.len());
        send(st, &msg);
        st.notified = Some(bits);
        st.last_notify = Some(req.seqnum);
    }
}

/// The SerialLoom side of a virtual USB serial device.
pub struct DeviceChannel(Arc<VirtualDevice>);

impl ControlChannel for DeviceChannel {
    fn read(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let mut st = self.0.state.lock();
        if st.from_host.is_empty() {
            self.0.data_ready.wait_for(&mut st, timeout);
        }
        let n = buf.len().min(st.from_host.len());
        for (slot, b) in buf.iter_mut().zip(st.from_host.drain(..n)) {
            *slot = b;
        }
        release_out(&mut st);
        Ok(n)
    }

    fn write(&self, data: &[u8]) -> io::Result<usize> {
        self.put(data, true)
    }

    fn write_now(&self, data: &[u8]) -> io::Result<usize> {
        self.put(data, false)
    }

    fn state(&self) -> Option<ControlState> {
        let st = self.0.state.lock();
        Some(ControlState {
            version: serialloom_proto::PORT_STATE_VERSION,
            com_open: u32::from(st.port_open),
            baud_rate: st.cdc.line.baud_rate,
            data_bits: st.cdc.line.data_bits,
            parity: st.cdc.line.parity,
            stop_bits: st.cdc.line.stop_bits,
            _reserved: 0,
            dtr_rts: u32::from(st.cdc.dtr) | (u32::from(st.cdc.rts) << 1),
            to_com_queued: st.to_host.len() as u32,
            from_com_queued: st.from_host.len() as u32,
            from_com_total: 0,
            to_com_total: 0,
        })
    }

    fn output_lines(&self) -> Option<ControlLines> {
        Some(output_lines(&self.0.state.lock()))
    }

    fn next_line_change(&self) -> Option<ControlLines> {
        self.0.state.lock().line_changes.pop_front()
    }

    fn set_peer_dtr(&self, dtr: bool) {
        let mut st = self.0.state.lock();
        if st.peer_dtr.is_some() {
            st.peer_dtr = Some(dtr);
            flush_notify(&mut st);
        }
    }
}

impl DeviceChannel {
    /// Queues data for the program. With `wait`, a full buffer waits while
    /// the program still reads now and then.
    fn put(&self, data: &[u8], wait: bool) -> io::Result<usize> {
        let mut st = self.0.state.lock();
        loop {
            if st.conn.is_none() || !st.port_open {
                // No program has the port open: accept and drop, like a cable
                // with nothing on the other end.
                return Ok(data.len());
            }
            let room = BUFFER_LIMIT.saturating_sub(st.to_host.len());
            if room > 0 {
                let n = room.min(data.len());
                st.to_host.extend(&data[..n]);
                flush_in(&mut st);
                return Ok(n);
            }
            // Full: wait while the program still reads now and then. Once it
            // has not read for READ_STALL, accept nothing (the hub counts it
            // as dropped) without waiting again until it reads.
            let idle = st.last_read.map_or(READ_STALL, |t| t.elapsed());
            if !wait || idle >= READ_STALL {
                return Ok(0);
            }
            self.0.room.wait_for(&mut st, READ_STALL - idle);
        }
    }
}

impl Drop for DeviceChannel {
    fn drop(&mut self) {
        let mut st = self.0.state.lock();
        st.control_open = false;
        st.peer_dtr = None;
        st.from_host.clear();
        st.line_changes.clear();
        release_out(&mut st);
        flush_notify(&mut st);
    }
}

/// Listens on 127.0.0.1 and serves the registered devices.
pub struct UsbipServer {
    port: u16,
    devices: Arc<Mutex<HashMap<String, Arc<VirtualDevice>>>>,
    next_devnum: AtomicU32,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl UsbipServer {
    /// Binds to a free port on the loopback interface (never the network).
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let devices: Arc<Mutex<HashMap<String, Arc<VirtualDevice>>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));

        let thread = {
            let devices = Arc::clone(&devices);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("usbip-server".into())
                .spawn(move || {
                    for conn in listener.incoming() {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let Ok(conn) = conn else { continue };
                        let devices = Arc::clone(&devices);
                        let _ = std::thread::Builder::new()
                            .name("usbip-conn".into())
                            .spawn(move || handle_connection(conn, &devices));
                    }
                })?
        };
        tracing::info!("USB/IP server listening on 127.0.0.1:{port}");
        Ok(Self {
            port,
            devices,
            next_devnum: AtomicU32::new(1),
            stop,
            thread: Some(thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Registers a new virtual serial device and returns it.
    pub fn add_device(&self, serial: &str) -> Arc<VirtualDevice> {
        let devnum = self.next_devnum.fetch_add(1, Ordering::Relaxed);
        let busid = format!("1-{devnum}");
        let info = DeviceInfo {
            path: format!("/sys/devices/serialloom/{busid}"),
            busid: busid.clone(),
            busnum: 1,
            devnum,
            speed: p::SPEED_FULL,
            vendor: cdc::VENDOR_ID,
            product: cdc::PRODUCT_ID,
            bcd_device: cdc::BCD_DEVICE,
            class: 0xEF,
            subclass: 0x02,
            protocol: 0x01,
            configuration_value: 1,
            num_configurations: 1,
            interfaces: vec![(0x02, 0x02, 0x01), (0x0A, 0x00, 0x00)],
        };
        let device = Arc::new(VirtualDevice::new(info, serial));
        self.devices.lock().insert(busid, Arc::clone(&device));
        device
    }

    /// Unplugs and forgets a device.
    pub fn remove_device(&self, busid: &str) {
        if let Some(d) = self.devices.lock().remove(busid) {
            d.disconnect();
        }
    }
}

impl Drop for UsbipServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for d in self.devices.lock().values() {
            d.disconnect();
        }
        // Wake the accept loop.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn handle_connection(mut conn: TcpStream, devices: &Mutex<HashMap<String, Arc<VirtualDevice>>>) {
    let _ = conn.set_nodelay(true);
    let _ = conn.set_write_timeout(Some(WRITE_TIMEOUT));
    let request = match p::read_op_request(&mut conn) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!("USB/IP handshake failed: {e}");
            return;
        }
    };
    match request {
        OpRequest::DevList => {
            let list: Vec<DeviceInfo> = devices
                .lock()
                .values()
                .filter(|d| !d.is_attached())
                .map(|d| d.info.clone())
                .collect();
            let _ = p::write_all(&mut conn, &p::encode_devlist(&list));
        }
        OpRequest::Import { busid } => {
            let device = devices.lock().get(&busid).cloned();
            let Some(device) = device.filter(|d| !d.is_attached()) else {
                let _ = p::write_all(&mut conn, &p::encode_import(None));
                return;
            };
            if p::write_all(&mut conn, &p::encode_import(Some(&device.info))).is_err() {
                return;
            }
            let Ok(writer) = conn.try_clone() else { return };
            device.attach(writer);
            tracing::info!("virtual device {busid} imported");
            loop {
                match p::read_command(&mut conn) {
                    Ok(Command::Submit(s)) => device.on_submit(s),
                    Ok(Command::Unlink { seqnum, victim }) => device.on_unlink(seqnum, victim),
                    Err(e) => {
                        tracing::info!("virtual device {busid} disconnected: {e}");
                        break;
                    }
                }
            }
            device.detach();
        }
    }
    let _ = conn.flush();
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    /// A tiny USB/IP client playing the role of Windows.
    struct Client(TcpStream);

    impl Client {
        fn import(port: u16, busid: &str) -> Self {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut req = Vec::new();
            p::encode_op_header(&mut req, p::OP_REQ_IMPORT, 0);
            let mut b = [0u8; 32];
            b[..busid.len()].copy_from_slice(busid.as_bytes());
            req.extend_from_slice(&b);
            c.write_all(&req).unwrap();
            let mut rep = [0u8; 8 + 312];
            c.read_exact(&mut rep).unwrap();
            assert_eq!(&rep[4..8], &[0, 0, 0, 0], "import refused");
            Self(c)
        }

        fn submit(&mut self, seq: u32, dir: u32, ep: u32, len: u32, setup: [u8; 8], data: &[u8]) {
            let mut b = Vec::new();
            for v in [p::CMD_SUBMIT, seq, 0x0001_0001, dir, ep, 0, len, 0, 0, 0] {
                b.extend_from_slice(&v.to_be_bytes());
            }
            b.extend_from_slice(&setup);
            b.extend_from_slice(data);
            self.0.write_all(&b).unwrap();
        }

        /// Reads the completion of an IN transfer: (seqnum, status, data).
        fn ret(&mut self) -> (u32, i32, Vec<u8>) {
            let mut h = [0u8; 48];
            self.0.read_exact(&mut h).unwrap();
            let seq = u32::from_be_bytes(h[4..8].try_into().unwrap());
            let status = i32::from_be_bytes(h[20..24].try_into().unwrap());
            let len = i32::from_be_bytes(h[24..28].try_into().unwrap()) as usize;
            let mut data = vec![0u8; len];
            self.0.read_exact(&mut data).unwrap();
            (seq, status, data)
        }

        /// Cancels request `victim`, as the host does when a program closes the port.
        fn unlink(&mut self, seq: u32, victim: u32) {
            let mut b = Vec::new();
            for v in [p::CMD_UNLINK, seq, 0, 0, 0, victim] {
                b.extend_from_slice(&v.to_be_bytes());
            }
            b.extend_from_slice(&[0u8; 24]);
            self.0.write_all(&b).unwrap();
        }

        /// Returns once the server has handled everything sent before (GET_STATUS round trip).
        fn sync(&mut self, seq: u32) {
            self.submit(seq, p::DIR_IN, 0, 2, [0x80, 0, 0, 0, 0, 0, 2, 0], &[]);
            assert_eq!(self.ret(), (seq, 0, vec![0, 0]));
        }
    }

    /// Reads the completion of an OUT transfer (no payload follows).
    fn ret_out(c: &mut Client) -> (u32, i32) {
        let mut h = [0u8; 48];
        c.0.read_exact(&mut h).unwrap();
        (
            u32::from_be_bytes(h[4..8].try_into().unwrap()),
            i32::from_be_bytes(h[20..24].try_into().unwrap()),
        )
    }

    #[test]
    fn end_to_end_serial_data() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST1");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = dev.open_control().unwrap();

        // Enumerate: device descriptor, then configure.
        host.submit(1, p::DIR_IN, 0, 18, [0x80, 6, 0, 1, 0, 0, 18, 0], &[]);
        let (seq, status, desc) = host.ret();
        assert_eq!((seq, status, desc.len()), (1, 0, 18));
        host.submit(2, p::DIR_OUT, 0, 0, [0x00, 9, 1, 0, 0, 0, 0, 0], &[]);
        assert_eq!(ret_out(&mut host), (2, 0));

        // Program opens the port and leaves DTR low (Xshell does): it is
        // open as soon as the host reads.
        assert!(!dev.is_port_open());
        host.submit(3, p::DIR_OUT, 0, 0, [0x21, 0x22, 0, 0, 0, 0, 0, 0], &[]);
        assert_eq!(ret_out(&mut host), (3, 0));
        host.submit(4, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.sync(5);
        assert!(dev.is_port_open());
        let state = channel.state().unwrap();
        assert_eq!((state.com_open, state.dtr_rts), (1, 0));

        // SerialLoom writes "yo": it completes the pending read.
        assert_eq!(channel.write(b"yo").unwrap(), 2);
        assert_eq!(host.ret(), (4, 0, b"yo".to_vec()));

        // Program writes "hi": SerialLoom reads it.
        host.submit(6, p::DIR_OUT, cdc::EP_DATA_OUT, 2, [0; 8], b"hi");
        assert_eq!(ret_out(&mut host), (6, 0));
        let mut buf = [0u8; 8];
        let n = channel.read(&mut buf, Duration::from_secs(2)).unwrap();
        assert_eq!(&buf[..n], b"hi");

        // Program closes the port: the host cancels its pending read.
        host.submit(7, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.unlink(8, 7);
        assert_eq!(ret_out(&mut host), (8, p::ECONNRESET));
        assert!(!dev.is_port_open());
        assert_eq!(channel.state().unwrap().com_open, 0);

        // Unsupported request stalls.
        host.submit(9, p::DIR_IN, 0, 10, [0x80, 6, 0, 6, 0, 0, 10, 0], &[]);
        assert_eq!(ret_out(&mut host), (9, p::EPIPE));
    }

    #[test]
    fn closed_port_gets_no_stale_data() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST4");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = dev.open_control().unwrap();

        // No program yet: dropped.
        assert_eq!(channel.write(b"early").unwrap(), 5);

        host.submit(1, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.sync(2);
        assert_eq!(channel.write(b"ab").unwrap(), 2);
        assert_eq!(host.ret(), (1, 0, b"ab".to_vec()));

        // Between two reads, data waits for the next one.
        assert_eq!(channel.write(b"cd").unwrap(), 2);
        host.submit(3, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        assert_eq!(host.ret(), (3, 0, b"cd".to_vec()));

        // Program closes while data waits; the cancel crosses the completion of read 3.
        assert_eq!(channel.write(b"ef").unwrap(), 2);
        host.unlink(4, 3);
        assert_eq!(ret_out(&mut host), (4, 0));
        assert!(!dev.is_port_open());
        assert_eq!(channel.write(b"lost").unwrap(), 4);

        // The next program starts clean.
        host.submit(5, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.sync(6);
        assert!(dev.is_port_open());
        assert_eq!(channel.write(b"new").unwrap(), 3);
        assert_eq!(host.ret(), (5, 0, b"new".to_vec()));
    }

    /// Issue #14: usbser.sys cancels its read while its receive buffer is
    /// full and keeps the notification pipe running. Only a close cancels both.
    #[test]
    fn full_receive_buffer_is_not_a_close() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST5");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = dev.open_control().unwrap();

        // Program opens the port: a read and the notification pipe.
        host.submit(1, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(2, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        host.sync(3);
        assert!(dev.is_port_open());

        // The buffer is full: only the read is cancelled. Data waits.
        host.unlink(4, 1);
        assert_eq!(ret_out(&mut host), (4, p::ECONNRESET));
        assert!(dev.is_port_open());
        assert_eq!(channel.write(b"kept").unwrap(), 4);
        assert_eq!(channel.state().unwrap().to_com_queued, 4);

        // The program reads again and gets it.
        host.submit(5, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        assert_eq!(host.ret(), (5, 0, b"kept".to_vec()));

        // Closing cancels the read, then the notification pipe.
        host.submit(6, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.unlink(7, 6);
        assert_eq!(ret_out(&mut host), (7, p::ECONNRESET));
        assert_eq!(channel.write(b"stale").unwrap(), 5);
        host.unlink(8, 2);
        assert_eq!(ret_out(&mut host), (8, p::ECONNRESET));
        assert!(!dev.is_port_open());
        assert_eq!(channel.state().unwrap().to_com_queued, 0);
    }

    /// The buffer fills just as SerialLoom completes the read: usbip-win2
    /// drops that completion, so its data must go out again, in order.
    #[test]
    fn pause_crossing_a_completion_sends_it_again() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST7");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = dev.open_control().unwrap();

        host.submit(1, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(2, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        host.sync(3);
        assert_eq!(channel.write(b"abcd").unwrap(), 4);
        assert_eq!(host.ret(), (1, 0, b"abcd".to_vec()));

        // The cancel crosses that completion; more data arrives meanwhile.
        host.unlink(4, 1);
        assert_eq!(ret_out(&mut host), (4, 0));
        assert!(dev.is_port_open());
        assert_eq!(channel.write(b"ef").unwrap(), 2);

        host.submit(5, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        assert_eq!(host.ret(), (5, 0, b"abcdef".to_vec()));
    }

    #[test]
    fn close_crossing_a_notification_is_seen() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST6");
        let mut host = Client::import(server.port(), dev.busid());
        host.submit(1, p::DIR_OUT, 0, 0, [0x00, 9, 1, 0, 0, 0, 0, 0], &[]);
        assert_eq!(ret_out(&mut host), (1, 0));

        // Program opens the port; the first notification completes at once.
        host.submit(2, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(3, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        let (seq, status, data) = host.ret();
        assert_eq!((seq, status, data.len()), (3, 0, 10));
        assert!(dev.is_port_open());

        // It closes before usbser.sys resubmits: the cancel crosses that completion.
        host.unlink(4, 2);
        assert_eq!(ret_out(&mut host), (4, p::ECONNRESET));
        assert!(dev.is_port_open());
        host.unlink(5, 3);
        assert_eq!(ret_out(&mut host), (5, 0));
        assert!(!dev.is_port_open());
    }

    const SET_CONFIGURATION: [u8; 8] = [0x00, 9, 1, 0, 0, 0, 0, 0];

    /// SET_CONTROL_LINE_STATE with DTR on or off (RTS on).
    fn set_dtr(dtr: bool) -> [u8; 8] {
        [0x21, 0x22, 0x2 | u8::from(dtr), 0, 0, 0, 0, 0]
    }

    /// SET_CONTROL_LINE_STATE with these RTS and DTR.
    fn set_lines(rts: bool, dtr: bool) -> [u8; 8] {
        [0x21, 0x22, u8::from(rts) << 1 | u8::from(dtr), 0, 0, 0, 0, 0]
    }

    fn lines(rts: bool, dtr: bool) -> ControlLines {
        ControlLines { rts, dtr }
    }

    fn dtr_of(channel: &DeviceChannel) -> Option<bool> {
        channel.output_lines().map(|l| l.dtr)
    }

    fn line_changes(channel: &DeviceChannel) -> Vec<ControlLines> {
        std::iter::from_fn(|| channel.next_line_change()).collect()
    }

    /// Reads a SERIAL_STATE notification: (seqnum, DCD/DSR bits).
    fn serial_state(host: &mut Client) -> (u32, u16) {
        let (seq, status, data) = host.ret();
        assert_eq!((status, data.len(), &data[..2]), (0, 10, &[0xA1, 0x20][..]));
        (seq, u16::from_le_bytes([data[8], data[9]]))
    }

    /// Issue #17: one end of a null-modem pair sees the other end's DTR as
    /// DSR and DCD.
    #[test]
    fn paired_port_follows_peer_dtr() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST14");
        let mut host = Client::import(server.port(), dev.busid());
        host.submit(1, p::DIR_OUT, 0, 0, SET_CONFIGURATION, &[]);
        assert_eq!(ret_out(&mut host), (1, 0));
        let channel = dev.open_paired().unwrap();

        // DTR before the port counts as open is not passed on.
        host.submit(2, p::DIR_OUT, 0, 0, set_dtr(true), &[]);
        assert_eq!(ret_out(&mut host), (2, 0));
        assert_eq!(dtr_of(&channel), Some(false));

        // Program opens the port. Nothing at the other end: DSR/DCD off.
        host.submit(3, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(4, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        assert_eq!(serial_state(&mut host), (4, 0));
        assert_eq!(dtr_of(&channel), Some(true));

        // The other program raises DTR, then drops it.
        host.submit(5, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        channel.set_peer_dtr(true);
        assert_eq!(serial_state(&mut host), (5, 0x3));
        host.submit(6, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        channel.set_peer_dtr(true); // no change, no notification
        host.sync(7);
        channel.set_peer_dtr(false);
        assert_eq!(serial_state(&mut host), (6, 0));

        // The program drops DTR (usbser.sys leaves RTS on).
        host.submit(8, p::DIR_OUT, 0, 0, set_dtr(false), &[]);
        assert_eq!(ret_out(&mut host), (8, 0));
        assert_eq!(dtr_of(&channel), Some(false));
        host.submit(9, p::DIR_OUT, 0, 0, set_dtr(true), &[]);
        assert_eq!(ret_out(&mut host), (9, 0));

        // Closing the port drops its DTR for the other end, and the next
        // program gets DSR/DCD at once.
        host.submit(10, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        host.unlink(11, 3);
        assert_eq!(ret_out(&mut host), (11, p::ECONNRESET));
        assert!(dev.is_port_open(), "only the read: a pause");
        assert_eq!(dtr_of(&channel), Some(true));
        host.unlink(12, 10);
        assert_eq!(ret_out(&mut host), (12, p::ECONNRESET));
        assert!(!dev.is_port_open());
        assert_eq!(dtr_of(&channel), Some(false));
        channel.set_peer_dtr(true);
        host.submit(13, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(14, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        assert_eq!(serial_state(&mut host), (14, 0x3));
        assert_eq!(dtr_of(&channel), Some(true));

        // SerialLoom lets go of the port: DSR/DCD off.
        host.submit(15, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        drop(channel);
        assert_eq!(serial_state(&mut host), (15, 0));
    }

    /// Ports outside a pair keep DSR/DCD on while SerialLoom is attached.
    #[test]
    fn unpaired_port_ignores_peer_dtr() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST15");
        let mut host = Client::import(server.port(), dev.busid());
        host.submit(1, p::DIR_OUT, 0, 0, SET_CONFIGURATION, &[]);
        assert_eq!(ret_out(&mut host), (1, 0));
        let channel = dev.open_control().unwrap();
        host.submit(2, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(3, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        assert_eq!(serial_state(&mut host), (3, 0x3));

        host.submit(4, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        channel.set_peer_dtr(false);
        host.sync(5);

        // Reopening the port reports DSR/DCD again.
        host.unlink(6, 2);
        assert_eq!(ret_out(&mut host), (6, p::ECONNRESET));
        host.unlink(7, 4);
        assert_eq!(ret_out(&mut host), (7, p::ECONNRESET));
        host.submit(8, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(9, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        assert_eq!(serial_state(&mut host), (9, 0x3));
    }

    /// The hub waits in `read`; a DTR change ends that wait, so the other
    /// end of a pair sees it at once.
    #[test]
    fn dtr_changes_wake_the_hub() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST16");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = Arc::new(dev.open_paired().unwrap());
        host.submit(1, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.sync(2);

        for (seq, dtr) in [(3, true), (4, false)] {
            let reader = {
                let channel = Arc::clone(&channel);
                std::thread::spawn(move || {
                    let t = Instant::now();
                    let mut buf = [0u8; 8];
                    (
                        channel.read(&mut buf, Duration::from_secs(5)).unwrap(),
                        t.elapsed(),
                    )
                })
            };
            std::thread::sleep(Duration::from_millis(50));
            host.submit(seq, p::DIR_OUT, 0, 0, set_dtr(dtr), &[]);
            assert_eq!(ret_out(&mut host), (seq, 0));
            let (n, waited) = reader.join().unwrap();
            assert_eq!(n, 0);
            assert!(waited < Duration::from_secs(2), "waited {waited:?}");
            assert_eq!(dtr_of(&channel), Some(dtr));
        }
    }

    /// Issue #26: an RTS change wakes the hub as a DTR change does, so a
    /// radio's PTT follows the program at once.
    #[test]
    fn rts_changes_wake_the_hub() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST17");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = Arc::new(dev.open_control().unwrap());
        host.submit(1, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.sync(2);

        for (seq, rts) in [(3, true), (4, false)] {
            let reader = {
                let channel = Arc::clone(&channel);
                std::thread::spawn(move || {
                    let t = Instant::now();
                    let mut buf = [0u8; 8];
                    (
                        channel.read(&mut buf, Duration::from_secs(5)).unwrap(),
                        t.elapsed(),
                    )
                })
            };
            std::thread::sleep(Duration::from_millis(50));
            host.submit(seq, p::DIR_OUT, 0, 0, set_lines(rts, false), &[]);
            assert_eq!(ret_out(&mut host), (seq, 0));
            let (n, waited) = reader.join().unwrap();
            assert_eq!(n, 0);
            assert!(waited < Duration::from_secs(2), "waited {waited:?}");
            assert_eq!(channel.output_lines(), Some(lines(rts, false)));
        }
    }

    /// Issue #26: every change is kept in order, so a pulse shorter than
    /// the hub's reaction time (a microcontroller reset) is not lost.
    /// Opening and closing the port count as changes; changes from before
    /// the hub attached do not.
    #[test]
    fn line_changes_are_kept_in_order() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST18");
        let mut host = Client::import(server.port(), dev.busid());
        let mut seq = 0;
        let mut set = |host: &mut Client, rts: bool, dtr: bool| {
            seq += 1;
            host.submit(100 + seq, p::DIR_OUT, 0, 0, set_lines(rts, dtr), &[]);
            assert_eq!(ret_out(host), (100 + seq, 0));
        };
        host.submit(1, p::DIR_OUT, 0, 0, SET_CONFIGURATION, &[]);
        assert_eq!(ret_out(&mut host), (1, 0));

        // A program opens the port and pulses DTR before SerialLoom attaches.
        host.submit(2, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(3, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        assert_eq!(serial_state(&mut host), (3, 0));
        set(&mut host, false, true);
        set(&mut host, true, false);
        let channel = dev.open_control().unwrap();
        assert_eq!(line_changes(&channel), vec![]);
        assert_eq!(channel.output_lines(), Some(lines(true, false)));

        // A quick reset pulse on DTR, then RTS off: all of it, in order.
        for (rts, dtr) in [(true, true), (true, false), (false, false), (false, false)] {
            set(&mut host, rts, dtr);
        }
        assert_eq!(
            line_changes(&channel),
            vec![lines(true, true), lines(true, false), lines(false, false)]
        );

        // Closing the port drops the lines it had on.
        set(&mut host, true, true);
        host.unlink(4, 2);
        assert_eq!(ret_out(&mut host), (4, p::ECONNRESET));
        host.unlink(5, 3);
        assert_eq!(ret_out(&mut host).0, 5);
        assert!(!dev.is_port_open());
        assert_eq!(
            line_changes(&channel),
            vec![lines(true, true), lines(false, false)]
        );
        assert_eq!(channel.output_lines(), Some(lines(false, false)));

        // A program changing lines faster than the hub takes them loses
        // the oldest changes only.
        host.submit(6, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.sync(7);
        for i in 0..(LINE_CHANGES_MAX + 10) {
            set(&mut host, i.is_multiple_of(2), false);
        }
        let kept = line_changes(&channel);
        assert_eq!(kept.len(), LINE_CHANGES_MAX);
        assert_eq!(
            kept.last(),
            Some(&lines((LINE_CHANGES_MAX + 9).is_multiple_of(2), false))
        );
    }

    /// Reads from the control side until `len` bytes arrived.
    fn read_all(channel: &DeviceChannel, len: usize) -> Vec<u8> {
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        while got.len() < len {
            let n = channel.read(&mut buf, Duration::from_secs(2)).unwrap();
            assert!(n > 0, "data went missing after {} bytes", got.len());
            got.extend_from_slice(&buf[..n]);
        }
        got
    }

    /// Opens the port the way usbser.sys does (a read and the notification
    /// pipe), and lets SerialLoom's first write complete that read.
    fn open_and_read_once(host: &mut Client, channel: &DeviceChannel) {
        host.submit(1, p::DIR_IN, cdc::EP_DATA_IN, 64, [0; 8], &[]);
        host.submit(2, p::DIR_IN, cdc::EP_NOTIFY, 10, [0; 8], &[]);
        host.sync(3);
        assert_eq!(channel.write(b"hello").unwrap(), 5);
        assert_eq!(host.ret(), (1, 0, b"hello".to_vec()));
    }

    #[test]
    fn large_writes_are_held_back_not_dropped() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST8");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = dev.open_control().unwrap();

        // A write bigger than the buffer, then a small one behind it.
        let big: Vec<u8> = (0..BUFFER_LIMIT * 2 + 1000).map(|i| (i % 251) as u8).collect();
        host.submit(1, p::DIR_OUT, cdc::EP_DATA_OUT, big.len() as u32, [0; 8], &big);
        host.submit(2, p::DIR_OUT, cdc::EP_DATA_OUT, 3, [0; 8], b"end");
        // Neither completes before SerialLoom catches up: the sync reply comes first.
        host.sync(3);

        let mut want = big.clone();
        want.extend_from_slice(b"end");
        assert_eq!(read_all(&channel, want.len()), want);
        assert_eq!(ret_out(&mut host), (1, 0));
        assert_eq!(ret_out(&mut host), (2, 0));
    }

    #[test]
    fn cancelled_held_write_is_taken_back() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST9");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = dev.open_control().unwrap();

        let big = vec![1u8; BUFFER_LIMIT + 1000];
        host.submit(1, p::DIR_OUT, cdc::EP_DATA_OUT, big.len() as u32, [0; 8], &big);
        host.submit(2, p::DIR_OUT, cdc::EP_DATA_OUT, 3, [0; 8], b"xyz");
        // The program gives up on its second write (e.g. a write timeout).
        host.unlink(3, 2);
        assert_eq!(ret_out(&mut host), (3, p::ECONNRESET));

        assert_eq!(read_all(&channel, big.len()), big);
        assert_eq!(ret_out(&mut host), (1, 0));
        let mut buf = [0u8; 8];
        assert_eq!(channel.read(&mut buf, Duration::from_millis(100)).unwrap(), 0);
    }

    #[test]
    fn writes_wait_for_a_program_that_reads() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST10");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = Arc::new(dev.open_control().unwrap());
        open_and_read_once(&mut host, &channel);
        assert_eq!(channel.write(&vec![7u8; BUFFER_LIMIT]).unwrap(), BUFFER_LIMIT);

        // Full: the next write waits until the program reads.
        let writer = {
            let channel = Arc::clone(&channel);
            std::thread::spawn(move || {
                let t = Instant::now();
                (channel.write(b"more").unwrap(), t.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        host.submit(4, p::DIR_IN, cdc::EP_DATA_IN, 4096, [0; 8], &[]);
        assert_eq!(host.ret(), (4, 0, vec![7u8; 4096]));
        let (n, waited) = writer.join().unwrap();
        assert_eq!(n, 4);
        assert!(waited < READ_STALL, "waited {waited:?}");
    }

    #[test]
    fn writes_for_a_program_that_stopped_reading_drop_quickly() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST11");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = dev.open_control().unwrap();
        open_and_read_once(&mut host, &channel);
        assert_eq!(channel.write(&vec![7u8; BUFFER_LIMIT]).unwrap(), BUFFER_LIMIT);

        std::thread::sleep(READ_STALL + Duration::from_millis(50));
        let t = Instant::now();
        assert_eq!(channel.write(b"lost").unwrap(), 0);
        assert_eq!(channel.write(b"lost").unwrap(), 0);
        assert!(t.elapsed() < Duration::from_millis(50));

        // Reading again ends the stall.
        host.submit(4, p::DIR_IN, cdc::EP_DATA_IN, 4096, [0; 8], &[]);
        assert_eq!(host.ret(), (4, 0, vec![7u8; 4096]));
        assert_eq!(channel.write(b"kept").unwrap(), 4);
    }

    #[test]
    fn write_now_never_waits() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST13");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = dev.open_control().unwrap();
        open_and_read_once(&mut host, &channel);
        assert_eq!(
            channel.write_now(&vec![7u8; BUFFER_LIMIT + 10]).unwrap(),
            BUFFER_LIMIT
        );

        // Full while the program still reads: `write` would wait, `write_now` does not.
        let t = Instant::now();
        assert_eq!(channel.write_now(b"x").unwrap(), 0);
        assert!(t.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn closing_the_port_ends_a_waiting_write() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST12");
        let mut host = Client::import(server.port(), dev.busid());
        let channel = Arc::new(dev.open_control().unwrap());
        open_and_read_once(&mut host, &channel);
        assert_eq!(channel.write(&vec![7u8; BUFFER_LIMIT]).unwrap(), BUFFER_LIMIT);

        let writer = {
            let channel = Arc::clone(&channel);
            std::thread::spawn(move || {
                let t = Instant::now();
                (channel.write(b"x").unwrap(), t.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        host.unlink(4, 2); // closing cancels the notification pipe
        assert_eq!(ret_out(&mut host), (4, p::ECONNRESET));
        let (n, waited) = writer.join().unwrap();
        assert!(!dev.is_port_open());
        assert_eq!(n, 1, "no program: accepted and dropped");
        assert!(waited < READ_STALL, "waited {waited:?}");
    }

    #[test]
    fn second_import_is_refused() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST2");
        let _first = Client::import(server.port(), dev.busid());
        std::thread::sleep(Duration::from_millis(100));
        let mut c = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut req = Vec::new();
        p::encode_op_header(&mut req, p::OP_REQ_IMPORT, 0);
        let mut b = [0u8; 32];
        b[..dev.busid().len()].copy_from_slice(dev.busid().as_bytes());
        req.extend_from_slice(&b);
        c.write_all(&req).unwrap();
        let mut rep = [0u8; 8];
        c.read_exact(&mut rep).unwrap();
        assert_eq!(&rep[4..8], &1u32.to_be_bytes());
    }

    #[test]
    fn writes_without_program_are_dropped() {
        let server = UsbipServer::start().unwrap();
        let dev = server.add_device("SLTEST3");
        let channel = dev.open_control().unwrap();
        assert_eq!(channel.write(b"lost").unwrap(), 4);
        assert!(dev.open_control().is_err(), "control side is exclusive");
    }
}
