//! User-mode data router.
//!
//! A reader per endpoint queues data for one writer thread per destination,
//! so a slow destination never blocks the writes to the others.
//!
//! When a destination's queue is full, a source that can be held back (a
//! virtual port, TCP, a file) waits, so the sending program waits instead of
//! losing data. A source that cannot be held back (a real serial port, UDP)
//! is never held up: the full destination loses that data, counted as dropped.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex};

use crate::capture::{self, Capture, CaptureAction, CaptureStatus, Direction};
use crate::driver::{ControlChannel, PortDriver};
use crate::model::{
    ControlLines, EndpointSpec, EndpointStatus, FlowControl, HubKind, HubSpec, LinePassing, LineStatus,
    MonitorRecord, Parity, SerialSettings, StopBits, route_targets,
};

const READ_TIMEOUT: Duration = Duration::from_millis(25);
const RETRY_DELAY: Duration = Duration::from_millis(1500);
const OUTBOX_MAX_BYTES: usize = 64 * 1024;
const OUTBOX_MAX_CHUNKS: usize = 256;
/// Longest a source that can be held back waits for a full target queue.
const HOLD_LIMIT: Duration = Duration::from_secs(5);
const WRITE_DEADLINE: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const MONITOR_MAX_BYTES: usize = 256 * 1024;
const MONITOR_MAX_RECORDS: usize = 4000;
const MONITOR_PAGE: usize = 500;
/// Control line changes a serial port has not made yet. Its thread makes
/// them within one read timeout; a program toggling faster loses the oldest.
const LINE_CHANGES_MAX: usize = 64;

/// Where an endpoint's incoming data is written.
enum Writer {
    /// A serial port or TCP connection.
    Stream(Box<dyn Write + Send>),
    /// A SerialLoom virtual port.
    Channel(Arc<dyn ControlChannel>),
    Udp(crate::udp::UdpWriter),
    /// Files that record what arrives (discussion #28).
    Log(crate::filelog::FileLog),
}

impl Writer {
    /// `hold`: the data's source can be held back, so the write may wait
    /// for a slow program. Without it, what does not fit right now is not
    /// accepted, and other targets are not held up.
    fn write(&mut self, data: &[u8], hold: bool) -> io::Result<usize> {
        match self {
            Writer::Stream(w) => w.write(data),
            Writer::Udp(_) => unreachable!("UDP writes use datagram framing"),
            Writer::Log(_) => unreachable!("recordings keep each source's sentences apart"),
            Writer::Channel(c) if hold => c.write(data),
            Writer::Channel(c) => c.write_now(data),
        }
    }
}

#[derive(Default)]
struct Counters {
    rx: AtomicU64,
    tx: AtomicU64,
    dropped: AtomicU64,
    connected: AtomicBool,
    peer_open: AtomicBool,
    /// The endpoint's own problem (cannot open, connection lost, ...).
    last_error: Mutex<Option<String>>,
    /// Why data for this endpoint is being dropped. Clears once a write
    /// succeeds again.
    warning: Mutex<Option<String>>,
    line: Mutex<Option<LineStatus>>,
    /// A recording endpoint's current file.
    file: Mutex<Option<String>>,
}

impl Counters {
    fn snapshot(&self) -> EndpointStatus {
        EndpointStatus {
            rx_bytes: self.rx.load(Ordering::Relaxed),
            tx_bytes: self.tx.load(Ordering::Relaxed),
            dropped_bytes: self.dropped.load(Ordering::Relaxed),
            connected: self.connected.load(Ordering::Relaxed),
            peer_open: self.peer_open.load(Ordering::Relaxed),
            last_error: self.last_error.lock().clone(),
            warning: self.warning.lock().clone(),
            line: self.line.lock().clone(),
            file: self.file.lock().clone(),
        }
    }

    /// A write to this endpoint failed, so its data is being dropped.
    fn set_warning(&self, e: &io::Error) {
        let message = if e.kind() == io::ErrorKind::WriteZero {
            "program not reading; data is being dropped".to_string()
        } else {
            format!("write failed: {e}")
        };
        let mut slot = self.warning.lock();
        if slot.as_deref() != Some(message.as_str()) {
            tracing::warn!("{message}");
            *slot = Some(message);
        }
    }

    fn warn_full_outbox(&self) {
        self.warn("output queue full; data is being dropped");
    }

    fn warn(&self, message: &str) {
        let mut warning = self.warning.lock();
        if warning.as_deref() != Some(message) {
            tracing::warn!("{message}");
            *warning = Some(message.into());
        }
    }

    fn clear_warning(&self) {
        if self.warning.lock().take().is_some() {
            tracing::info!("data is being delivered again");
        }
    }

    fn set_error(&self, message: String) {
        let mut slot = self.last_error.lock();
        if slot.as_deref() != Some(message.as_str()) {
            tracing::warn!("{message}");
            *slot = Some(message);
        }
    }

    fn clear_error(&self) {
        *self.last_error.lock() = None;
        *self.warning.lock() = None;
    }
}

#[derive(Default)]
struct Monitor {
    records: VecDeque<MonitorRecord>,
    bytes: usize,
    next_seq: u64,
}

impl Monitor {
    fn push(&mut self, source: usize, data: &[u8]) {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default();
        self.next_seq += 1;
        self.bytes += data.len();
        self.records.push_back(MonitorRecord {
            seq: self.next_seq,
            timestamp_ms,
            source,
            data: data.to_vec(),
        });
        while self.bytes > MONITOR_MAX_BYTES || self.records.len() > MONITOR_MAX_RECORDS {
            match self.records.pop_front() {
                Some(r) => self.bytes -= r.data.len(),
                None => break,
            }
        }
    }

    fn since(&self, after: u64) -> Vec<MonitorRecord> {
        let start = self.records.partition_point(|r| r.seq <= after);
        let start = start.max(self.records.len().saturating_sub(MONITOR_PAGE));
        self.records.range(start..).cloned().collect()
    }
}

type AttachedWriter = Arc<Mutex<Writer>>;

#[derive(Default)]
struct OutboxState {
    writer: Option<AttachedWriter>,
    channel: Option<Arc<dyn ControlChannel>>,
    pending: VecDeque<(Arc<[u8]>, bool, usize)>,
    bytes: usize,
}

impl OutboxState {
    fn replace(&mut self, writer: Option<Writer>, counters: &Counters) {
        counters.dropped.fetch_add(self.bytes as u64, Ordering::Relaxed);
        self.pending.clear();
        self.bytes = 0;
        self.channel = match &writer {
            Some(Writer::Channel(channel)) => Some(Arc::clone(channel)),
            _ => None,
        };
        counters.connected.store(writer.is_some(), Ordering::Relaxed);
        self.writer = writer.map(|writer| Arc::new(Mutex::new(writer)));
    }
}

#[derive(Default)]
struct Outbox {
    state: Mutex<OutboxState>,
    /// Signalled when data is queued.
    ready: Condvar,
    /// Signalled when queued data leaves, the writer changes, or the hub stops.
    space: Condvar,
}

impl OutboxState {
    fn full(&self, len: usize) -> bool {
        // A chunk always fits into an empty queue, however large.
        !self.pending.is_empty()
            && (self.bytes + len > OUTBOX_MAX_BYTES || self.pending.len() >= OUTBOX_MAX_CHUNKS)
    }
}

/// Sets a serial port's RTS and DTR.
trait LineOutput {
    fn set_rts(&mut self, on: bool) -> io::Result<()>;
    fn set_dtr(&mut self, on: bool) -> io::Result<()>;
}

impl LineOutput for Box<dyn serialport::SerialPort> {
    fn set_rts(&mut self, on: bool) -> io::Result<()> {
        Ok(self.write_request_to_send(on)?)
    }

    fn set_dtr(&mut self, on: bool) -> io::Result<()> {
        Ok(self.write_data_terminal_ready(on)?)
    }
}

/// Issue #26: RTS and DTR of programs on virtual ports, passed on to the
/// serial ports those virtual ports send data to (a radio's PTT, a
/// microcontroller's reset). A line follows the programs that drive it:
/// on while any of them has its line on, or the other way round if inverted
/// (issue #29). Lines nobody drives keep what the port opened with.
struct Lines {
    kind: HubKind,
    /// Per endpoint: how it passes lines on (virtual ports only).
    pass: Vec<LinePassing>,
    /// Per endpoint: the program's lines, as last taken from its virtual port.
    program: Vec<ControlLines>,
    /// Per endpoint: a serial port's lines as it opens (DTR off, RTS on
    /// only for RTS/CTS flow control).
    idle: Vec<ControlLines>,
    /// Per endpoint: the lines a serial port should have now.
    wanted: Vec<ControlLines>,
    /// Per endpoint: changes of `wanted` its thread has not set yet, oldest
    /// first, so a pulse shorter than its read timeout is not lost.
    pending: Vec<VecDeque<ControlLines>>,
}

impl Lines {
    fn new(kind: HubKind, pass: Vec<LinePassing>, idle: Vec<ControlLines>) -> Self {
        let count = pass.len();
        let mut lines = Self {
            kind,
            program: vec![ControlLines::OFF; count],
            pass,
            wanted: idle.clone(),
            idle,
            pending: (0..count).map(|_| VecDeque::new()).collect(),
        };
        lines.update();
        lines
    }

    /// Notes what each serial port should have now.
    fn update(&mut self) {
        for target in 0..self.pass.len() {
            let want = self.wanted(target);
            if want != self.wanted[target] {
                self.wanted[target] = want;
                let pending = &mut self.pending[target];
                if pending.len() == LINE_CHANGES_MAX {
                    pending.pop_front();
                }
                pending.push_back(want);
            }
        }
    }

    /// The lines serial port `target` should have now.
    fn wanted(&self, target: usize) -> ControlLines {
        let count = self.pass.len();
        let sources: Vec<usize> = (0..count)
            .filter(|&s| s != target && route_targets(self.kind, count, s).contains(&target))
            .collect();
        // `drive`: the program's line that drives this one (none: the port
        // does not pass it on), and whether it is inverted.
        let follow = |drive: fn(&LinePassing, &ControlLines) -> (Option<bool>, bool), idle: bool| {
            let mut driven = None;
            let mut invert = false;
            for &s in &sources {
                if let (Some(on), inverted) = drive(&self.pass[s], &self.program[s]) {
                    driven = Some(driven.unwrap_or(false) || on);
                    invert |= inverted;
                }
            }
            // Inverted last: with two programs, either can key an active-low
            // line. Inverting each first would need both to key it.
            driven.map_or(idle, |on| on != invert)
        };
        let idle = self.idle[target];
        ControlLines {
            rts: follow(
                |pass, program| {
                    let on = if pass.rts_from_dtr {
                        Some(program.dtr)
                    } else {
                        pass.rts.then_some(program.rts)
                    };
                    (on, pass.invert_rts)
                },
                idle.rts,
            ),
            dtr: follow(
                |pass, program| (pass.dtr.then_some(program.dtr), pass.invert_dtr),
                idle.dtr,
            ),
        }
    }
}

/// Brings a serial port's lines from `set` to `want`; returns them as set
/// now. A line that could not be set is tried again next time.
///
/// Windows' USB serial driver (usbser.sys, used by CDC-ACM devices) sends
/// an RTS change to the device only together with a DTR request, so RTS is
/// always followed by DTR, as esptool does.
fn set_lines(
    output: &mut dyn LineOutput,
    mut set: ControlLines,
    want: ControlLines,
    counters: &Counters,
) -> ControlLines {
    let rts_changed = want.rts != set.rts;
    if rts_changed {
        match output.set_rts(want.rts) {
            Ok(()) => set.rts = want.rts,
            Err(e) => counters.warn(&format!("cannot set RTS: {e}")),
        }
    }
    if rts_changed || want.dtr != set.dtr {
        match output.set_dtr(want.dtr) {
            Ok(()) => set.dtr = want.dtr,
            Err(e) => counters.warn(&format!("cannot set DTR: {e}")),
        }
    }
    set
}

struct Shared {
    kind: HubKind,
    /// Two virtual ports bridged together: each program's DTR reaches the
    /// other as DSR and DCD, as through a null-modem cable. Elsewhere DSR
    /// and DCD are on while SerialLoom is attached.
    null_modem: bool,
    stop: AtomicBool,
    /// Per endpoint: its sender can be held back while a target is slow.
    /// Not a real serial port: its device keeps sending (SerialLoom opens
    /// it with RTS on, so even RTS/CTS flow control does not pause it).
    /// Not UDP either: datagrams nobody reads in time are lost.
    holdable: Vec<bool>,
    sources_only: Vec<bool>,
    /// Per endpoint: a recording that gets every endpoint's data, whatever
    /// the routing (discussion #28, both directions).
    taps: Vec<bool>,
    /// Per endpoint: its name, as recordings mark lines with it.
    labels: Vec<String>,
    outboxes: Vec<Outbox>,
    counters: Vec<Counters>,
    monitor: Mutex<Monitor>,
    captures: Vec<Mutex<Option<Capture>>>,
    /// Per endpoint: a GPS simulator's settings, which can change while it runs.
    simulators: Vec<Option<Arc<Mutex<crate::gps::LiveSettings>>>>,
    /// Each serial port's own thread sets its lines between reads: another
    /// thread setting them on the same synchronous handle waits behind
    /// those reads, for up to seconds.
    lines: Mutex<Lines>,
}

impl Shared {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Sleeps in small steps so `stop` takes effect quickly.
    fn sleep(&self, total: Duration) {
        let until = Instant::now() + total;
        while !self.stopped() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn route(&self, src: usize, data: &[u8]) {
        let n = data.len() as u64;
        self.counters[src].rx.fetch_add(n, Ordering::Relaxed);
        self.monitor.lock().push(src, data);
        self.record(src, Direction::Rx, data);

        let hold = self.holdable[src];
        let mut payload = None;
        let mut targets = route_targets(self.kind, self.outboxes.len(), src);
        for (tap, _) in self.taps.iter().enumerate().filter(|(_, tap)| **tap) {
            if tap != src && !targets.contains(&tap) {
                targets.push(tap);
            }
        }
        for target in targets {
            if self.sources_only[target] {
                continue;
            }
            let counters = &self.counters[target];
            let outbox = &self.outboxes[target];
            let mut state = outbox.state.lock();
            if hold {
                // The source can be held back: wait for the target to catch up,
                // so the sending program waits instead of losing data. The
                // target's writer always moves on (a stalled program is given
                // up on after READ_STALL), so this ends; HOLD_LIMIT is a backstop.
                let deadline = Instant::now() + HOLD_LIMIT;
                while state.writer.is_some()
                    && !self.stopped()
                    && state.full(data.len())
                    && !outbox.space.wait_until(&mut state, deadline).timed_out()
                {}
            }
            if state.writer.is_none() || self.stopped() {
                counters.dropped.fetch_add(n, Ordering::Relaxed);
            } else if state.full(data.len()) {
                counters.dropped.fetch_add(n, Ordering::Relaxed);
                counters.warn_full_outbox();
            } else {
                let payload = payload.get_or_insert_with(|| Arc::<[u8]>::from(data));
                state.pending.push_back((Arc::clone(payload), hold, src));
                state.bytes += data.len();
                outbox.ready.notify_one();
            }
        }
    }

    fn record(&self, idx: usize, direction: Direction, data: &[u8]) {
        if let Some(capture) = self.captures[idx].lock().as_ref() {
            capture.record(direction, data);
        }
    }

    fn write_next(&self, idx: usize, wait: bool) -> bool {
        let outbox = &self.outboxes[idx];
        let counters = &self.counters[idx];
        let (writer, data, hold, source) = {
            let mut state = outbox.state.lock();
            while wait && !self.stopped() && state.pending.is_empty() {
                outbox.ready.wait(&mut state);
            }
            if self.stopped() {
                return false;
            }
            let Some((data, hold, source)) = state.pending.pop_front() else {
                return false;
            };
            state.bytes -= data.len();
            outbox.space.notify_all();
            (
                Arc::clone(state.writer.as_ref().expect("queued data requires a writer")),
                data,
                hold,
                source,
            )
        };

        let (written, dropped, error) = match &mut *writer.lock() {
            Writer::Udp(writer) => writer.send(source, &data, |bytes| self.record(idx, Direction::Tx, bytes)),
            Writer::Log(log) => {
                let result = log.write(source, &data);
                *counters.file.lock() = log.file_name();
                match result {
                    Ok(()) => {
                        self.record(idx, Direction::Tx, &data);
                        (data.len(), 0, None)
                    }
                    Err(error) => (0, data.len(), Some(error)),
                }
            }
            writer => {
                let (written, error) = write_with_deadline(writer, &data, hold, |bytes| {
                    self.record(idx, Direction::Tx, bytes)
                });
                (written, data.len() - written, error)
            }
        };
        counters.tx.fetch_add(written as u64, Ordering::Relaxed);
        counters.dropped.fetch_add(dropped as u64, Ordering::Relaxed);
        let state = outbox.state.lock();
        // An in-flight write belongs to the old connection if the reader replaced it.
        if state
            .writer
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &writer))
        {
            if let Some(error) = error {
                counters.set_warning(&error);
            } else if state.pending.is_empty() {
                counters.clear_warning();
            }
        }
        true
    }

    fn attach(&self, idx: usize, writer: Writer) {
        let mut state = self.outboxes[idx].state.lock();
        state.replace(Some(writer), &self.counters[idx]);
        self.outboxes[idx].space.notify_all();
        self.counters[idx].clear_error();
    }

    fn detach(&self, idx: usize) {
        self.outboxes[idx].state.lock().replace(None, &self.counters[idx]);
        self.outboxes[idx].space.notify_all();
    }

    /// The virtual port attached at `idx`, if any.
    fn channel(&self, idx: usize) -> Option<Arc<dyn ControlChannel>> {
        self.outboxes[idx].state.lock().channel.clone()
    }

    /// Null-modem pair: the other end of `idx`.
    fn peer(&self, idx: usize) -> Option<Arc<dyn ControlChannel>> {
        self.channel(1 - idx)
    }

    /// Null-modem pair: the program at `idx` sees the other end's DTR as it
    /// is now (off while nothing is attached there). Changes are passed on
    /// as they happen; this also runs now and then, so a change that
    /// crossed an attach cannot leave a stale line behind.
    fn follow_peer(&self, idx: usize, channel: &dyn ControlChannel) {
        let dtr = self
            .peer(idx)
            .and_then(|p| output_dtr(p.as_ref()))
            .unwrap_or(false);
        channel.set_peer_dtr(dtr);
    }

    /// Null-modem pair: `channel` (at `idx`) was just attached. Both ends
    /// take over each other's DTR. Returns the DTR passed on.
    fn wire_attached(&self, idx: usize, channel: &dyn ControlChannel) -> Option<bool> {
        self.follow_peer(idx, channel);
        let own = output_dtr(channel);
        if let (Some(dtr), Some(peer)) = (own, self.peer(idx)) {
            peer.set_peer_dtr(dtr);
        }
        own
    }

    /// Null-modem pair: passes a change of the program's DTR at `idx` to
    /// the other end. Returns the DTR passed on.
    fn pass_dtr(&self, idx: usize, channel: &dyn ControlChannel, last: Option<bool>) -> Option<bool> {
        let now = output_dtr(channel);
        if let Some(dtr) = now
            && now != last
            && let Some(peer) = self.peer(idx)
        {
            peer.set_peer_dtr(dtr);
        }
        now
    }

    /// The program at `idx` changed its lines.
    fn program_lines(&self, idx: usize, lines: ControlLines) {
        let mut table = self.lines.lock();
        if table.program[idx] != lines {
            table.program[idx] = lines;
            table.update();
        }
    }

    /// How the virtual port at `idx` passes lines on, while running.
    fn pass_lines(&self, idx: usize, pass: LinePassing) {
        let mut table = self.lines.lock();
        table.pass[idx] = pass;
        table.update();
    }

    /// Takes every change of the program's lines at `idx` since `last`, in
    /// order. Returns the lines now.
    fn take_lines(&self, idx: usize, channel: &dyn ControlChannel, mut last: ControlLines) -> ControlLines {
        loop {
            let next = channel
                .next_line_change()
                .or_else(|| channel.output_lines().filter(|now| *now != last));
            let Some(lines) = next else {
                return last;
            };
            if lines != last {
                last = lines;
                self.program_lines(idx, lines);
            }
        }
    }

    /// Serial port `idx` just opened: changes from before are history, not
    /// pulses to replay. Returns the lines it should have now.
    fn open_lines(&self, idx: usize) -> ControlLines {
        let mut table = self.lines.lock();
        table.pending[idx].clear();
        table.wanted[idx]
    }

    /// For the thread of serial port `idx`: makes every change the programs
    /// made since the last call, in order. `set`: its lines as set so far.
    fn follow_lines(&self, idx: usize, output: &mut dyn LineOutput, mut set: ControlLines) -> ControlLines {
        let (changes, now) = {
            let mut table = self.lines.lock();
            if table.pending[idx].is_empty() && table.wanted[idx] == set {
                return set;
            }
            (std::mem::take(&mut table.pending[idx]), table.wanted[idx])
        };
        for want in changes.into_iter().chain(std::iter::once(now)) {
            if want != set {
                set = set_lines(output, set, want, &self.counters[idx]);
            }
        }
        set
    }
}

fn output_dtr(channel: &dyn ControlChannel) -> Option<bool> {
    channel.output_lines().map(|l| l.dtr)
}

fn is_transient(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn write_with_deadline(
    w: &mut Writer,
    mut data: &[u8],
    hold: bool,
    mut sent: impl FnMut(&[u8]),
) -> (usize, Option<io::Error>) {
    let len = data.len();
    let deadline = Instant::now() + WRITE_DEADLINE;
    let error = loop {
        if data.is_empty() {
            break None;
        }
        match w.write(data, hold) {
            Ok(0) => {
                break Some(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "endpoint accepted no data",
                ));
            }
            Ok(n) => {
                sent(&data[..n]);
                data = &data[n..];
            }
            Err(e) if is_transient(&e) && Instant::now() < deadline => {}
            Err(e) => break Some(e),
        }
    };
    (len - data.len(), error)
}

/// A started hub. Dropping it stops all threads and closes every port.
pub struct HubRuntime {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl HubRuntime {
    pub fn start(spec: &HubSpec, driver: Arc<dyn PortDriver>) -> Self {
        Self::start_with_captures(spec, driver, Default::default())
    }

    pub(crate) fn start_with_captures(
        spec: &HubSpec,
        driver: Arc<dyn PortDriver>,
        mut armed: std::collections::HashMap<usize, Capture>,
    ) -> Self {
        let endpoints: Vec<EndpointSpec> = spec.endpoints().map(|e| e.spec.clone()).collect();
        let count = endpoints.len();
        let shared = Arc::new(Shared {
            kind: spec.kind,
            null_modem: spec.kind == HubKind::Bridge
                && count == 2
                && endpoints
                    .iter()
                    .all(|e| matches!(e, EndpointSpec::Virtual { .. })),
            stop: AtomicBool::new(false),
            sources_only: endpoints
                .iter()
                .map(|ep| match ep {
                    EndpointSpec::Replay { .. } => true,
                    EndpointSpec::Udp { settings } => settings.destination.trim().is_empty(),
                    _ => false,
                })
                .collect(),
            taps: endpoints
                .iter()
                .map(|e| {
                    matches!(e, EndpointSpec::Log { settings }
                        if settings.direction == crate::model::LogDirection::Both)
                })
                .collect(),
            labels: endpoints.iter().map(EndpointSpec::label).collect(),
            holdable: endpoints
                .iter()
                .map(|e| !matches!(e, EndpointSpec::Serial { .. } | EndpointSpec::Udp { .. }))
                .collect(),
            outboxes: (0..count).map(|_| Outbox::default()).collect(),
            counters: (0..count).map(|_| Counters::default()).collect(),
            monitor: Mutex::new(Monitor::default()),
            captures: (0..count).map(|index| Mutex::new(armed.remove(&index))).collect(),
            simulators: endpoints
                .iter()
                .map(|e| match e {
                    EndpointSpec::Replay { settings } if settings.format.is_gps() => {
                        settings.gps.as_deref().cloned().map(|gps| {
                            Arc::new(Mutex::new(crate::gps::LiveSettings {
                                gps,
                                cycle_ms: settings.cycle_ms,
                                version: 0,
                            }))
                        })
                    }
                    _ => None,
                })
                .collect(),
            lines: Mutex::new(Lines::new(
                spec.kind,
                endpoints
                    .iter()
                    .map(|e| match e {
                        EndpointSpec::Virtual { lines, .. } => *lines,
                        _ => LinePassing::NONE,
                    })
                    .collect(),
                endpoints.iter().map(idle_lines).collect(),
            )),
        });

        // Recordings are ready before any endpoint starts sending, so they
        // miss nothing; one whose folder is missing tries again in its thread.
        for (idx, ep) in endpoints.iter().enumerate() {
            if let EndpointSpec::Log { settings } = ep
                && let Ok(log) = crate::filelog::FileLog::new(settings, shared.labels.clone())
            {
                shared.attach(idx, Writer::Log(log));
            }
        }

        let mut threads = Vec::with_capacity(2 * count);
        for (idx, ep) in endpoints.into_iter().enumerate() {
            let writer = Arc::clone(&shared);
            match std::thread::Builder::new()
                .name(format!("hub-{}-{idx}-writer", spec.name))
                .spawn(move || while writer.write_next(idx, true) {})
            {
                Ok(thread) => threads.push(thread),
                Err(error) => {
                    shared.counters[idx].set_error(format!("cannot spawn writer: {error}"));
                    continue;
                }
            }
            let reader = Arc::clone(&shared);
            let driver = Arc::clone(&driver);
            match std::thread::Builder::new()
                .name(format!("hub-{}-{idx}-reader", spec.name))
                .spawn(move || run_endpoint(idx, ep, &driver, reader))
            {
                Ok(thread) => threads.push(thread),
                Err(error) => shared.counters[idx].set_error(format!("cannot spawn reader: {error}")),
            }
        }

        Self { shared, threads }
    }

    pub fn status(&self) -> Vec<EndpointStatus> {
        self.shared.counters.iter().map(Counters::snapshot).collect()
    }

    /// Changes how the virtual port at `index` passes control lines on;
    /// takes effect at once.
    pub(crate) fn set_control_lines(&self, index: usize, lines: LinePassing) {
        if index < self.shared.counters.len() {
            self.shared.pass_lines(index, lines);
        }
    }

    /// Gives a running GPS simulator new settings (already checked).
    pub(crate) fn update_simulator(
        &self,
        index: usize,
        gps: crate::model::GpsSettings,
        cycle_ms: u32,
    ) -> bool {
        let Some(Some(live)) = self.shared.simulators.get(index) else {
            return false;
        };
        let mut live = live.lock();
        live.gps = gps;
        live.cycle_ms = cycle_ms;
        live.version += 1;
        true
    }

    pub fn capture(&self, index: usize, action: CaptureAction) -> crate::Result<CaptureStatus> {
        let slot = self
            .shared
            .captures
            .get(index)
            .ok_or_else(|| crate::Error::Invalid("invalid capture endpoint".into()))?;
        let include_records = !matches!(action, CaptureAction::Summary);
        match action {
            CaptureAction::Start(request) => {
                {
                    let current = slot.lock();
                    if current.as_ref().is_some_and(Capture::running) {
                        return Err(crate::Error::Invalid(
                            "a capture is already running on this endpoint".into(),
                        ));
                    }
                }
                // File creation and free space checks take place outside the routing lock.
                let capture = Capture::start(request)?;
                *slot.lock() = Some(capture);
            }
            CaptureAction::Stop => {
                if let Some(capture) = slot.lock().as_ref() {
                    capture.stop();
                }
            }
            CaptureAction::CloseWindow => {
                if let Some(capture) = slot.lock().as_ref().filter(|capture| !capture.is_file()) {
                    capture.stop();
                }
            }
            CaptureAction::Status | CaptureAction::Summary => {}
        }
        Ok(capture::status(slot.lock().as_ref(), include_records))
    }

    /// Traffic records with `seq > after` (at most the newest 500).
    pub fn monitor_since(&self, after: u64) -> Vec<MonitorRecord> {
        self.shared.monitor.lock().since(after)
    }
}

impl Drop for HubRuntime {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for outbox in &self.shared.outboxes {
            let _state = outbox.state.lock();
            outbox.ready.notify_one();
            outbox.space.notify_all();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn run_endpoint(idx: usize, spec: EndpointSpec, driver: &Arc<dyn PortDriver>, shared: Arc<Shared>) {
    match &spec {
        EndpointSpec::Serial { port, settings } => serial_loop(idx, port, settings, &shared),
        EndpointSpec::TcpServer { bind } => tcp_server_loop(idx, bind, &shared),
        EndpointSpec::TcpClient { address } => tcp_client_loop(idx, address, &shared),
        EndpointSpec::Udp { settings } => udp_loop(idx, settings, &shared),
        EndpointSpec::Replay { settings } => {
            let counters = &shared.counters[idx];
            let emit = |data: &[u8]| {
                counters.connected.store(true, Ordering::Relaxed);
                shared.route(idx, data);
            };
            let result = match shared.simulators[idx].clone() {
                Some(live) => crate::replay::run_gps(settings.format, &live, || shared.stopped(), emit),
                None => crate::replay::run(settings, || shared.stopped(), emit),
            };
            if let Err(error) = result {
                counters.set_error(format!("replay failed: {error}"));
            }
        }
        EndpointSpec::Virtual { port, .. } => virtual_loop(idx, port, driver.as_ref(), &shared),
        EndpointSpec::Log { settings } => log_loop(idx, settings, &shared),
    }
    shared.detach(idx);
}

/// A recording endpoint: its writer does the work; this waits for its
/// folder (a drive may be missing), writes out lines left unfinished, and
/// waits for the hub to stop.
fn log_loop(idx: usize, settings: &crate::model::LogSettings, shared: &Shared) {
    let counters = &shared.counters[idx];
    let attached = || shared.outboxes[idx].state.lock().writer.clone();
    while !shared.stopped() && attached().is_none() {
        match crate::filelog::FileLog::new(settings, shared.labels.clone()) {
            Ok(log) => {
                shared.attach(idx, Writer::Log(log));
                break;
            }
            Err(error) => {
                counters.set_error(format!("cannot record to {}: {error}", settings.folder.trim()));
                shared.sleep(RETRY_DELAY);
            }
        }
    }
    // Only raw bytes recorded both ways wait for a line end.
    let lines = settings.format == crate::model::LogFormat::Raw
        && settings.direction == crate::model::LogDirection::Both;
    while !shared.stopped() {
        shared.sleep(Duration::from_millis(if lines { 50 } else { 500 }));
        if let Some(writer) = attached().filter(|_| lines)
            && let Writer::Log(log) = &mut *writer.lock()
        {
            if let Err(error) = log.flush_idle(crate::filelog::LINE_IDLE) {
                counters.set_warning(&error);
            }
            *counters.file.lock() = log.file_name();
        }
    }
    *counters.file.lock() = None;
}

// ---------------------------------------------------------------------------
// Serial
// ---------------------------------------------------------------------------

/// A port's lines as SerialLoom opens it: DTR off, RTS on only for RTS/CTS
/// flow control. Other endpoints have none.
fn idle_lines(endpoint: &EndpointSpec) -> ControlLines {
    match endpoint {
        EndpointSpec::Serial { settings, .. } => ControlLines {
            rts: settings.flow_control == FlowControl::Hardware,
            dtr: false,
        },
        _ => ControlLines::OFF,
    }
}

/// A serial port's reads and writes go through one synchronous handle, and
/// Windows makes one call on it at a time. A reader that reads again at
/// once can keep a waiting write out for seconds, so each write asks for a
/// turn and the reader steps aside after its current read.
#[derive(Default)]
struct Turns {
    state: Mutex<TurnState>,
    finished: Condvar,
}

#[derive(Default)]
struct TurnState {
    /// Writes waiting for their call or making it.
    writing: usize,
    /// Writes finished so far.
    finished: u64,
}

impl Turns {
    /// For the writer: makes `call` in a turn.
    fn write<T>(&self, call: impl FnOnce() -> T) -> T {
        struct Turn<'a>(&'a Turns);
        impl Drop for Turn<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state.lock();
                state.writing -= 1;
                state.finished += 1;
                self.0.finished.notify_all();
            }
        }
        self.state.lock().writing += 1;
        let _turn = Turn(self);
        call()
    }

    /// For the reader, before each read: lets a waiting write go first. It
    /// waits for one write, not for every write after it, so a busy writer
    /// cannot keep the reads out either.
    fn let_write_go(&self) {
        let mut state = self.state.lock();
        let seen = state.finished;
        while state.writing > 0 && state.finished == seen {
            self.finished.wait(&mut state);
        }
    }
}

/// The writing side of a serial port: each write takes its turn.
struct SerialWriter {
    port: Box<dyn serialport::SerialPort>,
    turns: Arc<Turns>,
}

impl Write for SerialWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.turns.write(|| self.port.write(data))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.turns.write(|| self.port.flush())
    }
}

fn open_serial(port: &str, s: &SerialSettings) -> serialport::Result<Box<dyn serialport::SerialPort>> {
    use serialport::{DataBits, FlowControl as F, Parity as P, StopBits as S};
    serialport::new(port, s.baud_rate)
        .data_bits(match s.data_bits {
            5 => DataBits::Five,
            6 => DataBits::Six,
            7 => DataBits::Seven,
            _ => DataBits::Eight,
        })
        .parity(match s.parity {
            Parity::None => P::None,
            Parity::Odd => P::Odd,
            Parity::Even => P::Even,
        })
        .stop_bits(match s.stop_bits {
            StopBits::One => S::One,
            StopBits::Two => S::Two,
        })
        .flow_control(match s.flow_control {
            FlowControl::None => F::None,
            FlowControl::Software => F::Software,
            FlowControl::Hardware => F::Hardware,
        })
        .timeout(READ_TIMEOUT)
        .open()
}

fn serial_loop(idx: usize, port: &str, settings: &SerialSettings, sh: &Shared) {
    let counters = &sh.counters[idx];
    let mut buf = vec![0u8; 4096];

    while !sh.stopped() {
        let mut reader = match open_serial(port, settings) {
            Ok(p) => p,
            Err(e) => {
                counters.set_error(format!("cannot open {port}: {e}"));
                sh.sleep(RETRY_DELAY);
                continue;
            }
        };
        let turns = Arc::new(Turns::default());
        match reader.try_clone() {
            Ok(port) => sh.attach(
                idx,
                Writer::Stream(Box::new(SerialWriter {
                    port,
                    turns: Arc::clone(&turns),
                })),
            ),
            Err(e) => {
                counters.set_error(format!("cannot share {port}: {e}"));
                sh.sleep(RETRY_DELAY);
                continue;
            }
        }
        tracing::info!("opened {port}");
        let idle = idle_lines(&EndpointSpec::Serial {
            port: port.into(),
            settings: settings.clone(),
        });
        // A program may have had lines on before the port (re)opened.
        let mut lines = set_lines(&mut reader, idle, sh.open_lines(idx), counters);

        while !sh.stopped() {
            turns.let_write_go();
            lines = sh.follow_lines(idx, &mut reader, lines);
            match reader.read(&mut buf) {
                Ok(0) => std::thread::sleep(Duration::from_millis(1)),
                Ok(n) => sh.route(idx, &buf[..n]),
                Err(e) if is_transient(&e) => {}
                Err(e) => {
                    counters.set_error(format!("{port}: {e}"));
                    break;
                }
            }
        }
        // Lines the programs drove go back to how the port opened, so a
        // radio does not stay keyed.
        set_lines(&mut reader, lines, idle, counters);
        sh.detach(idx);
        drop(reader);
        if !sh.stopped() {
            sh.sleep(RETRY_DELAY);
        }
    }
}

// ---------------------------------------------------------------------------
// SerialLoom virtual ports
// ---------------------------------------------------------------------------

const STATE_POLL: Duration = Duration::from_millis(500);

fn virtual_loop(idx: usize, port: &str, driver: &dyn PortDriver, sh: &Shared) {
    let counters = &sh.counters[idx];
    let mut buf = vec![0u8; 4096];
    while !sh.stopped() {
        let opened = if sh.null_modem {
            driver.open_paired(port)
        } else {
            driver.open_control(port)
        };
        let channel: Arc<dyn ControlChannel> = match opened {
            Ok(c) => Arc::from(c),
            Err(e) => {
                counters.set_error(format!("cannot attach to {port}: {e}"));
                sh.sleep(RETRY_DELAY);
                continue;
            }
        };
        sh.attach(idx, Writer::Channel(Arc::clone(&channel)));
        tracing::info!("attached to virtual port {port}");
        let mut dtr = if sh.null_modem {
            sh.wire_attached(idx, channel.as_ref())
        } else {
            None
        };
        let mut lines = sh.take_lines(idx, channel.as_ref(), ControlLines::OFF);

        let mut polled = Instant::now() - STATE_POLL;
        while !sh.stopped() {
            if sh.null_modem {
                dtr = sh.pass_dtr(idx, channel.as_ref(), dtr);
            }
            lines = sh.take_lines(idx, channel.as_ref(), lines);
            if polled.elapsed() >= STATE_POLL {
                polled = Instant::now();
                if sh.null_modem {
                    sh.follow_peer(idx, channel.as_ref());
                }
                let state = channel.state().filter(|s| s.com_open != 0);
                counters.peer_open.store(state.is_some(), Ordering::Relaxed);
                *counters.line.lock() = state.map(|s| {
                    LineStatus::from_raw(
                        s.baud_rate,
                        s.data_bits,
                        s.parity,
                        s.stop_bits,
                        s.dtr_rts & 1 != 0,
                        s.dtr_rts & 2 != 0,
                    )
                });
            }
            match channel.read(&mut buf, READ_TIMEOUT * 2) {
                Ok(0) => {}
                Ok(n) => sh.route(idx, &buf[..n]),
                Err(e) if is_transient(&e) => {}
                Err(e) => {
                    counters.set_error(format!("{port}: {e}"));
                    break;
                }
            }
        }
        sh.detach(idx);
        // Nothing drives these lines any more, like an unplugged cable.
        sh.program_lines(idx, ControlLines::OFF);
        if sh.null_modem
            && let Some(peer) = sh.peer(idx)
        {
            // Nothing drives this end any more, like an unplugged cable.
            peer.set_peer_dtr(false);
        }
        counters.peer_open.store(false, Ordering::Relaxed);
        *counters.line.lock() = None;
        if !sh.stopped() {
            sh.sleep(RETRY_DELAY);
        }
    }
}

// ---------------------------------------------------------------------------
// TCP
// ---------------------------------------------------------------------------

fn attach_stream(idx: usize, stream: &TcpStream, sh: &Shared) -> io::Result<()> {
    // Sockets accepted from a non-blocking listener inherit that mode on Windows.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_DEADLINE))?;
    stream.set_nodelay(true)?;
    sh.attach(idx, Writer::Stream(Box::new(stream.try_clone()?)));
    Ok(())
}

/// Reads one chunk. Returns false when the connection is gone.
fn pump(idx: usize, stream: &mut TcpStream, buf: &mut [u8], sh: &Shared) -> bool {
    match stream.read(buf) {
        Ok(0) => false,
        Ok(n) => {
            sh.route(idx, &buf[..n]);
            true
        }
        Err(e) if is_transient(&e) => true,
        Err(e) => {
            sh.counters[idx].set_error(format!("connection lost: {e}"));
            false
        }
    }
}

fn tcp_server_loop(idx: usize, bind: &str, sh: &Shared) {
    let counters = &sh.counters[idx];
    let listener = loop {
        if sh.stopped() {
            return;
        }
        match TcpListener::bind(bind) {
            Ok(l) => break l,
            Err(e) => {
                counters.set_error(format!("cannot listen on {bind}: {e}"));
                sh.sleep(RETRY_DELAY);
            }
        }
    };
    if let Err(e) = listener.set_nonblocking(true) {
        counters.set_error(format!("listener error: {e}"));
        return;
    }
    counters.clear_error();
    tracing::info!("listening on {bind}");

    let mut current: Option<TcpStream> = None;
    let mut buf = vec![0u8; 4096];
    while !sh.stopped() {
        match listener.accept() {
            Ok((stream, peer)) => {
                tracing::info!("client {peer} connected to {bind}");
                match attach_stream(idx, &stream, sh) {
                    Ok(()) => current = Some(stream),
                    Err(e) => counters.set_error(format!("cannot accept {peer}: {e}")),
                }
            }
            Err(e) if is_transient(&e) => {}
            Err(e) => counters.set_error(format!("accept failed: {e}")),
        }

        match current.as_mut() {
            None => std::thread::sleep(Duration::from_millis(50)),
            Some(stream) => {
                if !pump(idx, stream, &mut buf, sh) {
                    sh.detach(idx);
                    current = None;
                }
            }
        }
    }
}

fn tcp_client_loop(idx: usize, address: &str, sh: &Shared) {
    let counters = &sh.counters[idx];
    let mut buf = vec![0u8; 4096];
    while !sh.stopped() {
        let Some(addr) = address.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
            counters.set_error(format!("cannot resolve {address}"));
            sh.sleep(RETRY_DELAY);
            continue;
        };
        let mut stream = match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => s,
            Err(e) => {
                counters.set_error(format!("cannot connect to {address}: {e}"));
                sh.sleep(RETRY_DELAY);
                continue;
            }
        };
        if let Err(e) = attach_stream(idx, &stream, sh) {
            counters.set_error(format!("socket setup failed: {e}"));
            sh.sleep(RETRY_DELAY);
            continue;
        }
        tracing::info!("connected to {address}");
        while !sh.stopped() && pump(idx, &mut stream, &mut buf, sh) {}
        sh.detach(idx);
        if !sh.stopped() {
            sh.sleep(RETRY_DELAY);
        }
    }
}

fn udp_loop(idx: usize, settings: &crate::model::UdpSettings, sh: &Shared) {
    let counters = &sh.counters[idx];
    let (bind, destination) = match crate::udp::addresses(settings) {
        Ok(addresses) => addresses,
        Err(error) => {
            counters.set_error(error.to_string());
            return;
        }
    };

    let mut buffer = vec![0; 65_536];
    while !sh.stopped() {
        let setup = (|| {
            let socket = UdpSocket::bind(bind)?;
            socket.set_read_timeout(Some(READ_TIMEOUT))?;
            if let Some(destination) = destination {
                if destination.is_ipv4() {
                    socket.set_broadcast(true)?;
                }
                socket.set_write_timeout(Some(READ_TIMEOUT))?;
                let writer = crate::udp::UdpWriter::new(socket.try_clone()?, destination, settings.framing);
                sh.attach(idx, Writer::Udp(writer));
            } else {
                counters.clear_error();
                counters.connected.store(true, Ordering::Relaxed);
            }
            Ok::<_, io::Error>(socket)
        })();

        match setup {
            Ok(socket) => {
                while !sh.stopped() {
                    match socket.recv_from(&mut buffer) {
                        Ok((count, _)) if settings.receive && count > 0 => sh.route(idx, &buffer[..count]),
                        Ok(_) => {}
                        Err(error) if is_transient(&error) => {}
                        Err(error) => {
                            // Winsock reports ICMP Port Unreachable on the next receive.
                            if cfg!(windows) && error.raw_os_error() == Some(10054) {
                                continue;
                            }
                            counters.set_error(format!("UDP receive failed on {bind}: {error}"));
                            break;
                        }
                    }
                }
                sh.detach(idx);
            }
            Err(error) => counters.set_error(format!("cannot open UDP socket on {bind}: {error}")),
        }
        if !sh.stopped() {
            sh.sleep(RETRY_DELAY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HubEndpoint, HubKind};

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn ep(spec: EndpointSpec) -> HubEndpoint {
        HubEndpoint { spec, created: false }
    }

    fn connect(port: u16) -> TcpStream {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => {
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    return s;
                }
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("cannot connect: {e}"),
            }
        }
    }

    fn wait_connected(hub: &HubRuntime, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while hub.status().iter().filter(|s| s.connected).count() < n {
            assert!(Instant::now() < deadline, "endpoints did not connect");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn bridge_forwards_bytes_between_tcp_and_udp() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let port = free_port();
        let local = UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = local.local_addr().unwrap();
        drop(local);

        let spec = HubSpec {
            id: "udp-test".into(),
            name: "UDP test".into(),
            kind: HubKind::Bridge,
            master: ep(EndpointSpec::TcpServer {
                bind: format!("127.0.0.1:{port}"),
            }),
            members: vec![ep(EndpointSpec::Udp {
                settings: crate::model::UdpSettings {
                    bind: address.to_string(),
                    destination: peer.local_addr().unwrap().to_string(),
                    receive: true,
                    framing: crate::model::UdpFraming::Raw,
                },
            })],
            autostart: false,
        };
        let hub = HubRuntime::start(&spec, Arc::new(crate::driver::demo::DemoDriver::new()));
        let mut tcp = connect(port);
        wait_connected(&hub, 2);
        let mut buffer = [0; 3];
        tcp.write_all(b"\0\xFFx").unwrap();
        let mut received = Vec::new();
        while received.len() < buffer.len() {
            let (count, source) = peer.recv_from(&mut buffer).unwrap();
            assert_eq!(source, address);
            received.extend_from_slice(&buffer[..count]);
        }
        assert_eq!(received, b"\0\xFFx");
        peer.send_to(b"ack", address).unwrap();
        tcp.read_exact(&mut buffer).unwrap();
        assert_eq!(&buffer, b"ack");
    }

    /// A split hub built from TCP servers: master data reaches every member,
    /// member data reaches only the master.
    #[test]
    fn split_routes_over_tcp() {
        let ports = [free_port(), free_port(), free_port()];
        let mk = |p: u16| {
            ep(EndpointSpec::TcpServer {
                bind: format!("127.0.0.1:{p}"),
            })
        };
        let spec = HubSpec {
            id: "t".into(),
            name: "test".into(),
            kind: HubKind::Split,
            master: mk(ports[0]),
            members: vec![mk(ports[1]), mk(ports[2])],
            autostart: false,
        };
        let hub = HubRuntime::start(&spec, Arc::new(crate::driver::demo::DemoDriver::new()));
        let mut master = connect(ports[0]);
        let mut m1 = connect(ports[1]);
        let mut m2 = connect(ports[2]);
        wait_connected(&hub, 3);

        master.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        m1.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        m2.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");

        m1.write_all(b"ack").unwrap();
        let mut ack = [0u8; 3];
        master.read_exact(&mut ack).unwrap();
        assert_eq!(&ack, b"ack");

        // m2 must not hear m1.
        m2.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        assert!(m2.read(&mut buf).is_err());

        let status = hub.status();
        assert_eq!(status[0].rx_bytes, 5);
        assert_eq!(status[0].tx_bytes, 3);
        assert_eq!(status[1].tx_bytes, 5);
        assert!(!hub.monitor_since(0).is_empty());
    }

    /// Records how a virtual port was written to.
    #[derive(Default)]
    struct Recorder {
        waiting: AtomicU64,
        now: AtomicU64,
        /// Accepts nothing, like a port whose program stopped reading.
        full: AtomicBool,
    }

    impl ControlChannel for Recorder {
        fn read(&self, _buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
            Ok(0)
        }

        fn write(&self, data: &[u8]) -> io::Result<usize> {
            self.waiting.fetch_add(1, Ordering::Relaxed);
            Ok(data.len())
        }

        fn write_now(&self, data: &[u8]) -> io::Result<usize> {
            self.now.fetch_add(1, Ordering::Relaxed);
            Ok(if self.full.load(Ordering::Relaxed) {
                0
            } else {
                data.len()
            })
        }

        fn state(&self) -> Option<crate::driver::ControlState> {
            None
        }
    }

    fn calls(r: &Recorder) -> (u64, u64) {
        (r.now.load(Ordering::Relaxed), r.waiting.load(Ordering::Relaxed))
    }

    /// A hub without endpoint threads; `holdable[i]` false means endpoint
    /// `i` is a real serial port.
    fn shared(kind: HubKind, holdable: Vec<bool>) -> Shared {
        let n = holdable.len();
        Shared {
            kind,
            null_modem: false,
            stop: AtomicBool::new(false),
            holdable,
            sources_only: vec![false; n],
            taps: vec![false; n],
            labels: (0..n).map(|i| format!("COM{}", i + 1)).collect(),
            outboxes: (0..n).map(|_| Outbox::default()).collect(),
            counters: (0..n).map(|_| Counters::default()).collect(),
            monitor: Mutex::new(Monitor::default()),
            captures: (0..n).map(|_| Mutex::new(None)).collect(),
            simulators: (0..n).map(|_| None).collect(),
            lines: Mutex::new(Lines::new(
                kind,
                vec![LinePassing::NONE; n],
                vec![ControlLines::OFF; n],
            )),
        }
    }

    /// Data from a real serial port must not wait for a virtual port: the
    /// device cannot be held back, and other members would be held up.
    #[test]
    fn serial_data_does_not_wait_for_virtual_ports() {
        let ports: Vec<Arc<Recorder>> = (0..3).map(|_| Arc::new(Recorder::default())).collect();
        let sh = shared(HubKind::Split, vec![false, true, true]);
        for (i, p) in ports.iter().enumerate() {
            sh.attach(i, Writer::Channel(Arc::clone(p) as Arc<dyn ControlChannel>));
        }

        // Member 1 is full: it loses the data, member 2 still gets it.
        ports[1].full.store(true, Ordering::Relaxed);
        sh.route(0, b"device");
        assert!(sh.write_next(1, false));
        assert!(sh.write_next(2, false));
        assert_eq!(calls(&ports[1]), (1, 0));
        assert_eq!(calls(&ports[2]), (1, 0));
        let status: Vec<EndpointStatus> = sh.counters.iter().map(Counters::snapshot).collect();
        assert_eq!((status[1].tx_bytes, status[1].dropped_bytes), (0, 6));
        assert_eq!((status[2].tx_bytes, status[2].dropped_bytes), (6, 0));

        // A program's data can be held back, so it may wait as before.
        sh.route(2, b"program");
        assert!(sh.write_next(0, false));
        assert_eq!(calls(&ports[0]), (0, 1));
    }

    #[test]
    fn overflow_message_clears_once_data_flows_again() {
        let port = Arc::new(Recorder::default());
        let sh = shared(HubKind::Bridge, vec![false, true]);
        sh.attach(1, Writer::Channel(Arc::clone(&port) as Arc<dyn ControlChannel>));
        let status = |sh: &Shared| sh.counters[1].snapshot();

        // Dropping is a warning, not an error.
        port.full.store(true, Ordering::Relaxed);
        sh.route(0, b"lost");
        assert!(sh.write_next(1, false));
        assert_eq!(
            status(&sh).warning.as_deref(),
            Some("program not reading; data is being dropped")
        );
        assert_eq!(status(&sh).last_error, None);

        // Data flows again: the warning goes, the dropped count stays.
        port.full.store(false, Ordering::Relaxed);
        sh.route(0, b"kept");
        assert!(sh.write_next(1, false));
        assert_eq!(status(&sh).warning, None);
        assert_eq!((status(&sh).tx_bytes, status(&sh).dropped_bytes), (4, 4));

        // The endpoint's own problem is not cleared by data flowing.
        sh.counters[1].set_error("connection lost: reset".into());
        sh.route(0, b"more");
        assert!(sh.write_next(1, false));
        assert_eq!(status(&sh).last_error.as_deref(), Some("connection lost: reset"));
    }

    #[test]
    fn slow_split_output_does_not_delay_healthy_output_or_replay_on_reconnect() {
        use std::sync::mpsc;

        struct BlockedWriter {
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }

        impl Write for BlockedWriter {
            fn write(&mut self, _data: &[u8]) -> io::Result<usize> {
                self.entered.send(()).unwrap();
                self.release
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(io::Error::other)?;
                Ok(2)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // The master is a real serial port: it cannot be held back, so a slow
        // member loses its own data and the others are not held up.
        let sh = shared(HubKind::Split, vec![false, true, true]);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        sh.attach(
            1,
            Writer::Stream(Box::new(BlockedWriter {
                entered: entered_tx,
                release: release_rx,
            })),
        );
        let healthy = Arc::new(Recorder::default());
        sh.attach(2, Writer::Channel(healthy.clone()));
        sh.route(0, b"aa");

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| sh.write_next(1, false));
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(sh.write_next(2, false));

            let sample = [0_u8; 4096];
            for _ in 0..=OUTBOX_MAX_BYTES / sample.len() {
                sh.route(0, &sample);
                assert!(sh.write_next(2, false));
            }
            assert_eq!(sh.counters[2].snapshot().dropped_bytes, 0);
            assert_eq!(sh.counters[1].snapshot().dropped_bytes, sample.len() as u64);

            sh.detach(1);
            let reconnected = Arc::new(Recorder::default());
            sh.attach(1, Writer::Channel(reconnected.clone()));
            sh.route(0, b"new");
            release_tx.send(()).unwrap();
            assert!(writer.join().unwrap());
            assert_eq!(
                sh.counters[1].snapshot().dropped_bytes,
                (OUTBOX_MAX_BYTES + sample.len()) as u64
            );
            assert!(sh.write_next(1, false));
            assert!(!sh.write_next(1, false));
            assert_eq!(calls(&reconnected), (1, 0));
            assert_eq!(sh.counters[1].snapshot().tx_bytes, 5);
        });
    }

    /// A source that can be held back (here a virtual port) waits for a full
    /// destination queue instead of losing data, so its program's write waits.
    #[test]
    fn held_back_source_waits_for_a_full_queue() {
        let target = Arc::new(Recorder::default());
        let sh = shared(HubKind::Bridge, vec![true, true]);
        sh.attach(1, Writer::Channel(target.clone()));
        let chunk = [7_u8; 4096];
        for _ in 0..OUTBOX_MAX_BYTES / chunk.len() {
            sh.route(0, &chunk);
        }

        let routed = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                sh.route(0, b"more");
                routed.store(true, Ordering::Relaxed);
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(
                !routed.load(Ordering::Relaxed),
                "a full queue must hold the source back"
            );
            assert!(sh.write_next(1, false));
        });
        assert!(routed.load(Ordering::Relaxed));
        assert_eq!(sh.counters[1].snapshot().dropped_bytes, 0);
    }

    /// A virtual port whose program's lines the test sets. Records what the
    /// hub tells it about the other end.
    #[derive(Default)]
    struct Wire {
        dtr: AtomicBool,
        rts: AtomicBool,
        /// Line changes not taken yet, as the USB port keeps them.
        changes: Mutex<VecDeque<ControlLines>>,
        /// `None` unless opened as one end of a pair.
        peer_dtr: Mutex<Option<bool>>,
        attached: AtomicBool,
        /// Reads fail, as when the port goes away.
        broken: AtomicBool,
    }

    struct WireChannel(Arc<Wire>);

    impl ControlChannel for WireChannel {
        fn read(&self, _buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            if self.0.broken.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "gone"));
            }
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            Ok(0)
        }

        fn write(&self, data: &[u8]) -> io::Result<usize> {
            Ok(data.len())
        }

        fn state(&self) -> Option<crate::driver::ControlState> {
            None
        }

        fn output_lines(&self) -> Option<ControlLines> {
            Some(ControlLines {
                rts: self.0.rts.load(Ordering::Relaxed),
                dtr: self.0.dtr.load(Ordering::Relaxed),
            })
        }

        fn next_line_change(&self) -> Option<ControlLines> {
            self.0.changes.lock().pop_front()
        }

        fn set_peer_dtr(&self, dtr: bool) {
            let mut slot = self.0.peer_dtr.lock();
            if slot.is_some() {
                *slot = Some(dtr);
            }
        }
    }

    impl Drop for WireChannel {
        fn drop(&mut self) {
            *self.0.peer_dtr.lock() = None;
            self.0.attached.store(false, Ordering::Relaxed);
        }
    }

    /// Serves `Wire`s by port name.
    struct WireDriver(Vec<(String, Arc<Wire>)>);

    impl WireDriver {
        fn open(&self, port: &str, paired: bool) -> crate::error::Result<Box<dyn ControlChannel>> {
            let (_, wire) = self.0.iter().find(|(n, _)| n == port).expect("known port");
            *wire.peer_dtr.lock() = paired.then_some(false);
            wire.attached.store(true, Ordering::Relaxed);
            Ok(Box::new(WireChannel(Arc::clone(wire))))
        }
    }

    impl PortDriver for WireDriver {
        fn info(&self) -> crate::model::DriverInfo {
            crate::model::DriverInfo {
                id: "wire".into(),
                name: "test".into(),
                available: true,
                installable: false,
                location: None,
                message: None,
            }
        }

        fn list_ports(&self) -> crate::error::Result<Vec<crate::model::VirtualPortInfo>> {
            Ok(Vec::new())
        }

        fn create_ports(
            &self,
            _names: &[String],
        ) -> crate::error::Result<Vec<crate::model::VirtualPortInfo>> {
            Ok(Vec::new())
        }

        fn remove_ports(&self, _names: &[String]) -> crate::error::Result<()> {
            Ok(())
        }

        fn open_control(&self, port: &str) -> crate::error::Result<Box<dyn ControlChannel>> {
            self.open(port, false)
        }

        fn open_paired(&self, port: &str) -> crate::error::Result<Box<dyn ControlChannel>> {
            self.open(port, true)
        }
    }

    fn virt(port: &str) -> HubEndpoint {
        ep(EndpointSpec::Virtual {
            port: port.into(),
            lines: LinePassing::NONE,
        })
    }

    fn start_wired(
        kind: HubKind,
        master: HubEndpoint,
        members: Vec<HubEndpoint>,
        wires: &[Arc<Wire>],
    ) -> HubRuntime {
        let names = ["COM1", "COM2", "COM3"];
        let driver = WireDriver(
            wires
                .iter()
                .zip(names)
                .map(|(w, n)| (n.to_string(), Arc::clone(w)))
                .collect(),
        );
        let spec = HubSpec {
            id: "w".into(),
            name: "wired".into(),
            kind,
            master,
            members,
            autostart: false,
        };
        HubRuntime::start(&spec, Arc::new(driver))
    }

    /// Waits until `f` holds.
    fn eventually(what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn peer_dtr(w: &Wire) -> Option<bool> {
        *w.peer_dtr.lock()
    }

    /// Issue #17: a virtual pair is a null-modem cable. Each program's DTR
    /// reaches the other end as DSR/DCD.
    #[test]
    fn virtual_pair_wires_dtr() {
        let wires: Vec<Arc<Wire>> = (0..2).map(|_| Arc::new(Wire::default())).collect();
        let (a, b) = (&wires[0], &wires[1]);
        // A program already has COM1 open with DTR on when the pair starts.
        a.dtr.store(true, Ordering::Relaxed);
        let hub = start_wired(HubKind::Bridge, virt("COM1"), vec![virt("COM2")], &wires);
        eventually("both attached", || {
            a.attached.load(Ordering::Relaxed) && b.attached.load(Ordering::Relaxed)
        });
        eventually("COM2 sees COM1's DTR", || peer_dtr(b) == Some(true));
        eventually("COM1 sees COM2's DTR off", || peer_dtr(a) == Some(false));

        b.dtr.store(true, Ordering::Relaxed);
        eventually("COM1 sees COM2 raise DTR", || peer_dtr(a) == Some(true));
        a.dtr.store(false, Ordering::Relaxed);
        eventually("COM2 sees COM1 drop DTR", || peer_dtr(b) == Some(false));
        a.dtr.store(true, Ordering::Relaxed);
        eventually("COM2 sees COM1 raise DTR", || peer_dtr(b) == Some(true));

        // Stopping the pair releases both ports from the wiring.
        drop(hub);
        assert_eq!((peer_dtr(a), peer_dtr(b)), (None, None));
    }

    /// When SerialLoom loses one end, the other sees DTR drop, like an
    /// unplugged cable; once it is back, the wiring is restored.
    #[test]
    fn losing_one_end_drops_its_dtr() {
        let wires: Vec<Arc<Wire>> = (0..2).map(|_| Arc::new(Wire::default())).collect();
        let (a, b) = (&wires[0], &wires[1]);
        a.dtr.store(true, Ordering::Relaxed);
        b.dtr.store(true, Ordering::Relaxed);
        let _hub = start_wired(HubKind::Bridge, virt("COM1"), vec![virt("COM2")], &wires);
        eventually("wired", || peer_dtr(a) == Some(true) && peer_dtr(b) == Some(true));

        a.broken.store(true, Ordering::Relaxed);
        eventually("COM2 sees DTR drop", || peer_dtr(b) == Some(false));
        a.broken.store(false, Ordering::Relaxed);
        eventually("COM1 is back", || peer_dtr(a) == Some(true));
        eventually("COM2 sees DTR again", || peer_dtr(b) == Some(true));
    }

    /// Only two virtual ports bridged together are wired. Elsewhere the
    /// lines keep following SerialLoom's side, as before.
    #[test]
    fn other_hubs_are_not_wired() {
        let tcp = ep(EndpointSpec::TcpServer {
            bind: format!("127.0.0.1:{}", free_port()),
        });
        let cases = [
            (HubKind::Bridge, virt("COM1"), vec![tcp], 1),
            (HubKind::Split, virt("COM1"), vec![virt("COM2"), virt("COM3")], 3),
            (HubKind::Bus, virt("COM1"), vec![virt("COM2")], 2),
        ];
        for (kind, master, members, ports) in cases {
            let wires: Vec<Arc<Wire>> = (0..ports).map(|_| Arc::new(Wire::default())).collect();
            for w in &wires {
                w.dtr.store(true, Ordering::Relaxed);
            }
            let _hub = start_wired(kind, master, members, &wires);
            eventually("attached", || {
                wires.iter().all(|w| w.attached.load(Ordering::Relaxed))
            });
            std::thread::sleep(Duration::from_millis(100));
            for w in &wires {
                assert_eq!(peer_dtr(w), None, "{kind:?}: not opened as a pair");
            }
        }
    }

    /// Records the lines a hub sets on a serial port.
    #[derive(Clone, Default)]
    struct FakeSerial(Arc<Mutex<Vec<(&'static str, bool)>>>);

    impl LineOutput for FakeSerial {
        fn set_rts(&mut self, on: bool) -> io::Result<()> {
            self.0.lock().push(("rts", on));
            Ok(())
        }

        fn set_dtr(&mut self, on: bool) -> io::Result<()> {
            self.0.lock().push(("dtr", on));
            Ok(())
        }
    }

    impl FakeSerial {
        fn take(&self) -> Vec<(&'static str, bool)> {
            std::mem::take(&mut *self.0.lock())
        }
    }

    fn lines(rts: bool, dtr: bool) -> ControlLines {
        ControlLines { rts, dtr }
    }

    fn pass(rts: bool, dtr: bool) -> LinePassing {
        LinePassing {
            rts,
            dtr,
            ..LinePassing::NONE
        }
    }

    /// Plays the thread of serial port `idx` between two reads.
    struct SerialSide {
        idx: usize,
        port: FakeSerial,
        set: ControlLines,
    }

    impl SerialSide {
        fn open(sh: &Shared, idx: usize, idle: ControlLines) -> Self {
            sh.lines.lock().idle[idx] = idle;
            let port = FakeSerial::default();
            let set = set_lines(&mut port.clone(), idle, sh.open_lines(idx), &sh.counters[idx]);
            Self { idx, port, set }
        }

        /// What the port was told since the last call.
        fn sets(&mut self, sh: &Shared) -> Vec<(&'static str, bool)> {
            self.set = sh.follow_lines(self.idx, &mut self.port.clone(), self.set);
            self.port.take()
        }
    }

    /// Issue #26: a split shares a radio (the serial master) between two
    /// programs. Only the lines a virtual port passes on reach the radio;
    /// a line two programs pass on is on while either has it on. RTS is
    /// always followed by DTR, for usbser.sys.
    #[test]
    fn programs_drive_the_serial_port_lines() {
        let sh = shared(HubKind::Split, vec![false, true, true]);
        sh.pass_lines(1, pass(true, true));
        sh.pass_lines(2, pass(false, true));
        let mut radio = SerialSide::open(&sh, 0, ControlLines::OFF);
        assert_eq!(radio.port.take(), vec![], "nothing on yet");

        // Program 2 opens its port with both lines on (as most do): only
        // DTR is passed on from it.
        sh.program_lines(2, lines(true, true));
        assert_eq!(radio.sets(&sh), vec![("dtr", true)]);

        // Program 1 keys PTT with RTS, and lets go.
        sh.program_lines(1, lines(true, false));
        assert_eq!(radio.sets(&sh), vec![("rts", true), ("dtr", true)]);
        sh.program_lines(1, lines(false, false));
        assert_eq!(radio.sets(&sh), vec![("rts", false), ("dtr", true)]);

        // DTR stays on while either program has it on.
        sh.program_lines(1, lines(false, true));
        sh.program_lines(2, lines(true, false));
        assert_eq!(radio.sets(&sh), vec![]);
        sh.program_lines(1, lines(false, false));
        assert_eq!(radio.sets(&sh), vec![("dtr", false)]);

        // A reset pulse that is over before the port's thread looks: both
        // edges still reach the device, in order.
        sh.program_lines(2, lines(false, true));
        sh.program_lines(2, lines(false, false));
        assert_eq!(radio.sets(&sh), vec![("dtr", true), ("dtr", false)]);

        // Turned off while running: the line goes back to how the port opened.
        sh.program_lines(1, lines(true, false));
        assert_eq!(radio.sets(&sh), vec![("rts", true), ("dtr", false)]);
        sh.pass_lines(1, pass(false, true));
        assert_eq!(radio.sets(&sh), vec![("rts", false), ("dtr", false)]);

        // The port reopens while a program holds DTR on: it gets DTR at
        // once, without replaying what happened while it was closed.
        sh.program_lines(2, lines(false, true));
        sh.program_lines(2, lines(false, false));
        sh.program_lines(2, lines(false, true));
        let mut reopened = SerialSide::open(&sh, 0, ControlLines::OFF);
        assert_eq!(reopened.port.take(), vec![("dtr", true)]);
        assert_eq!(reopened.sets(&sh), vec![]);
    }

    /// Issue #29: a radio interface that keys on RTS, with a program that
    /// keys with DTR (WSJT-X). The program's own RTS, on from the moment it
    /// opens the port, never reaches the radio, and DTR stays off.
    #[test]
    fn a_programs_dtr_drives_rts() {
        let sh = shared(HubKind::Bridge, vec![false, true]);
        let ptt = LinePassing {
            rts_from_dtr: true,
            ..LinePassing::NONE
        };
        sh.pass_lines(1, ptt);
        let mut radio = SerialSide::open(&sh, 0, ControlLines::OFF);
        sh.program_lines(1, lines(true, false));
        assert_eq!(radio.port.take(), vec![]);
        assert_eq!(radio.sets(&sh), vec![], "RTS alone does not key");
        sh.program_lines(1, lines(true, true));
        assert_eq!(radio.sets(&sh), vec![("rts", true), ("dtr", false)]);
        sh.program_lines(1, lines(true, false));
        assert_eq!(radio.sets(&sh), vec![("rts", false), ("dtr", false)]);

        // It replaces the program's RTS even with `rts` on, and DTR can
        // still be passed on as well.
        sh.pass_lines(
            1,
            LinePassing {
                rts: true,
                dtr: true,
                ..ptt
            },
        );
        assert_eq!(radio.sets(&sh), vec![]);
        sh.program_lines(1, lines(true, true));
        assert_eq!(radio.sets(&sh), vec![("rts", true), ("dtr", true)]);

        // The program closes the port, or SerialLoom loses it, while keyed.
        sh.program_lines(1, ControlLines::OFF);
        assert_eq!(radio.sets(&sh), vec![("rts", false), ("dtr", false)]);
    }

    /// Issue #29: an inverted line is on while the program's is off, also
    /// before a program opens the port. Inverting a line nobody drives does
    /// nothing.
    #[test]
    fn inverted_lines() {
        let sh = shared(HubKind::Split, vec![false, true, true]);
        let inverted = LinePassing {
            rts_from_dtr: true,
            invert_rts: true,
            invert_dtr: true,
            ..LinePassing::NONE
        };
        sh.pass_lines(1, inverted);
        let mut radio = SerialSide::open(&sh, 0, ControlLines::OFF);
        assert_eq!(radio.port.take(), vec![("rts", true), ("dtr", false)]);
        sh.program_lines(1, lines(true, true));
        assert_eq!(radio.sets(&sh), vec![("rts", false), ("dtr", false)]);
        sh.program_lines(1, ControlLines::OFF);
        assert_eq!(radio.sets(&sh), vec![("rts", true), ("dtr", false)]);

        // Two programs share the line: either one keys it, whether or not
        // both ask for the inversion.
        for second in [
            inverted,
            LinePassing {
                invert_rts: false,
                ..inverted
            },
        ] {
            sh.pass_lines(2, second);
            assert_eq!(radio.sets(&sh), vec![]);
            for program in [1, 2] {
                sh.program_lines(program, lines(false, true));
                assert_eq!(radio.sets(&sh), vec![("rts", false), ("dtr", false)]);
                sh.program_lines(program, ControlLines::OFF);
                assert_eq!(radio.sets(&sh), vec![("rts", true), ("dtr", false)]);
            }
        }

        // Inverted DTR, then everything turned off while running.
        sh.pass_lines(2, LinePassing::NONE);
        sh.pass_lines(
            1,
            LinePassing {
                dtr: true,
                invert_dtr: true,
                ..LinePassing::NONE
            },
        );
        assert_eq!(radio.sets(&sh), vec![("rts", false), ("dtr", true)]);
        sh.pass_lines(1, LinePassing::NONE);
        assert_eq!(radio.sets(&sh), vec![("dtr", false)]);
    }

    /// Lines nobody passes on keep what the port opened with, such as RTS
    /// on for RTS/CTS flow control. Lines follow the data: in a join the
    /// master's program reaches every serial member, a member's only the
    /// master; in a bus everyone's reaches everyone.
    #[test]
    fn lines_follow_the_data_routes() {
        let sh = shared(HubKind::Join, vec![true, false, false, true]);
        sh.pass_lines(0, pass(true, false));
        sh.pass_lines(3, pass(true, true));
        let mut a = SerialSide::open(&sh, 1, lines(true, false));
        let mut b = SerialSide::open(&sh, 2, ControlLines::OFF);
        assert_eq!(
            a.port.take(),
            vec![("rts", false), ("dtr", false)],
            "driven by the master's program, which has RTS off"
        );
        assert_eq!(b.port.take(), vec![]);
        sh.program_lines(0, lines(true, true));
        assert_eq!(a.sets(&sh), vec![("rts", true), ("dtr", false)]);
        assert_eq!(b.sets(&sh), vec![("rts", true), ("dtr", false)]);
        sh.program_lines(3, lines(false, true));
        assert_eq!((a.sets(&sh), b.sets(&sh)), (vec![], vec![]));

        let sh = shared(HubKind::Bus, vec![true, false, true]);
        sh.pass_lines(2, pass(false, true));
        let mut serial = SerialSide::open(&sh, 1, ControlLines::OFF);
        sh.program_lines(2, lines(true, true));
        assert_eq!(serial.sets(&sh), vec![("dtr", true)]);
    }

    /// The virtual port's thread takes every change in order, so a reset
    /// pulse shorter than its reaction time still reaches the device, and
    /// what it drove goes off when SerialLoom loses the port.
    #[test]
    fn virtual_port_changes_reach_the_serial_port_in_order() {
        let wire = Arc::new(Wire::default());
        let driver = WireDriver(vec![("COM2".into(), Arc::clone(&wire))]);
        let sh = shared(HubKind::Split, vec![false, true]);
        sh.pass_lines(1, pass(true, true));
        let mut device = SerialSide::open(&sh, 0, ControlLines::OFF);
        let mut seen = Vec::new();
        let mut expect = |device: &mut SerialSide, want: &[(&str, bool)]| {
            eventually("device lines", || {
                seen.extend(device.sets(&sh));
                seen.len() >= want.len()
            });
            assert_eq!(std::mem::take(&mut seen), want);
        };

        std::thread::scope(|scope| {
            let thread = scope.spawn(|| virtual_loop(1, "COM2", &driver, &sh));
            eventually("attached", || wire.attached.load(Ordering::Relaxed));

            wire.rts.store(true, Ordering::Relaxed);
            expect(&mut device, &[("rts", true), ("dtr", false)]);

            // A DTR pulse that is over before the hub looks.
            wire.changes
                .lock()
                .extend([lines(true, true), lines(true, false)]);
            expect(&mut device, &[("dtr", true), ("dtr", false)]);

            sh.stop.store(true, Ordering::Relaxed);
            thread.join().unwrap();
            expect(&mut device, &[("rts", false), ("dtr", false)]);
        });
    }

    #[test]
    fn monitor_is_bounded() {
        let mut m = Monitor::default();
        for _ in 0..(MONITOR_MAX_RECORDS + 10) {
            m.push(0, b"x");
        }
        assert_eq!(m.records.len(), MONITOR_MAX_RECORDS);
        assert_eq!(m.since(0).len(), MONITOR_PAGE);
        let last = m.next_seq;
        assert!(m.since(last).is_empty());
    }

    /// A write that holds its turn until `release` gets a message.
    fn held_write(turns: &Arc<Turns>) -> std::sync::mpsc::Sender<()> {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let turns = Arc::clone(turns);
        std::thread::spawn(move || turns.write(|| held.recv().ok()));
        release
    }

    fn writing(turns: &Turns) -> usize {
        turns.state.lock().writing
    }

    /// A reader that steps aside for writes, in a thread; the receiver
    /// gets a message once it reads again.
    fn reader(turns: &Arc<Turns>) -> std::sync::mpsc::Receiver<()> {
        let (done, reads) = std::sync::mpsc::channel();
        let turns = Arc::clone(turns);
        std::thread::spawn(move || {
            turns.let_write_go();
            let _ = done.send(());
        });
        reads
    }

    /// A serial port's writes waited seconds while its reader read again
    /// and again on the same handle: a waiting write goes first now.
    #[test]
    fn a_waiting_write_goes_before_the_next_read() {
        let turns = Arc::new(Turns::default());
        reader(&turns)
            .recv_timeout(Duration::from_secs(3))
            .expect("nothing to wait for");

        let release = held_write(&turns);
        eventually("the write to wait", || writing(&turns) == 1);
        let reads = reader(&turns);
        assert!(
            reads.recv_timeout(Duration::from_millis(100)).is_err(),
            "read before the write"
        );
        release.send(()).unwrap();
        reads
            .recv_timeout(Duration::from_secs(3))
            .expect("reads go on after the write");
        eventually("the turn to end", || writing(&turns) == 0);
    }

    /// The reader steps aside for one write at a time, so a writer that
    /// never stops cannot keep it out.
    #[test]
    fn the_reader_waits_for_one_write_only() {
        let turns = Arc::new(Turns::default());
        let first = held_write(&turns);
        eventually("the first write to wait", || writing(&turns) == 1);
        let reads = reader(&turns);
        assert!(
            reads.recv_timeout(Duration::from_millis(100)).is_err(),
            "read before the write"
        );
        let second = held_write(&turns);
        eventually("the second write to wait", || writing(&turns) == 2);
        first.send(()).unwrap();
        reads
            .recv_timeout(Duration::from_secs(3))
            .expect("reads go on while the second write waits");
        assert_eq!(writing(&turns), 1);
        second.send(()).unwrap();
        eventually("the turns to end", || writing(&turns) == 0);
    }
}
