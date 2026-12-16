//! Bounded diagnostic capture owned by the routing engine.
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

const RESERVE: u64 = 20_000_000_000;
const FILE_LIMIT: u64 = 128_000_000;
const QUEUE: usize = 64;
const WINDOW_LINES: usize = 200;
const WINDOW_BYTES: usize = 131_072;
const MAX_SENTENCE: usize = 1024;

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    Rx,
    Tx,
    Both,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FileFormat {
    #[default]
    Hex,
    Text,
    Both,
}

#[derive(Deserialize)]
pub struct CaptureRequest {
    pub direction: Direction,
    pub seconds: u64,
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub format: FileFormat,
    #[serde(default)]
    pub nmea: Option<NmeaExport>,
    #[serde(default)]
    pub preview: bool,
    /// Topology edge the capture was started from; two edges can share an endpoint.
    #[serde(default)]
    pub edge_id: Option<String>,
}

/// The columns kept with each sentence of an NMEA 0183 capture.
#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct NmeaExport {
    pub timestamp: bool,
    pub direction: bool,
}

impl CaptureRequest {
    pub(crate) fn validate(&self) -> io::Result<()> {
        if !(1..=600).contains(&self.seconds) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "capture duration must be 1–600 seconds",
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum CaptureAction {
    Start(CaptureRequest),
    Stop,
    CloseWindow,
    Status,
    Summary,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureStatus {
    running: bool,
    pending: bool,
    is_file: bool,
    direction: Option<Direction>,
    seconds: u64,
    format: FileFormat,
    nmea: Option<NmeaExport>,
    preview: bool,
    edge_id: Option<String>,
    remaining_seconds: u64,
    dropped: u64,
    discarded: u64,
    reason: Option<&'static str>,
    detail: Option<String>,
    records: Vec<CaptureRecord>,
}

struct Record {
    time: SystemTime,
    elapsed_ms: u64,
    direction: Direction,
    bytes: Vec<u8>,
    /// Records of this direction were dropped just before this one.
    gap: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CaptureRecord {
    sequence: u64,
    timestamp: String,
    elapsed_ms: u64,
    direction: Direction,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Output {
    records: VecDeque<CaptureRecord>,
    bytes: usize,
    sequence: u64,
    /// Bytes an NMEA 0183 capture left out because they were not part of a sentence.
    discarded: u64,
    end: Option<(&'static str, Option<String>)>,
}

pub(crate) struct Capture {
    direction: Direction,
    seconds: u64,
    format: FileFormat,
    start: Instant,
    deadline: Instant,
    stop: Arc<AtomicBool>,
    dropped: AtomicU64,
    rx_gap: AtomicBool,
    tx_gap: AtomicBool,
    is_file: bool,
    nmea: Option<NmeaExport>,
    preview: bool,
    edge_id: Option<String>,
    output: Arc<Mutex<Output>>,
    queue: SyncSender<Record>,
}

pub(crate) fn status(capture: Option<&Capture>, include_records: bool) -> CaptureStatus {
    capture.map_or_else(
        || CaptureStatus {
            running: false,
            pending: false,
            is_file: false,
            direction: None,
            seconds: 0,
            format: FileFormat::default(),
            nmea: None,
            preview: false,
            edge_id: None,
            remaining_seconds: 0,
            dropped: 0,
            discarded: 0,
            reason: None,
            detail: None,
            records: vec![],
        },
        |capture| capture.status(include_records),
    )
}

pub(crate) fn pending_status(request: Option<&Result<CaptureRequest, String>>) -> CaptureStatus {
    let mut state = status(None, false);
    match request {
        Some(Ok(request)) => {
            state.pending = true;
            state.is_file = request.path.is_some();
            state.direction = Some(request.direction);
            state.seconds = request.seconds;
            state.format = request.format;
            state.nmea = request.nmea;
            state.preview = request.preview;
            state.edge_id = request.edge_id.clone();
            state.remaining_seconds = request.seconds;
        }
        Some(Err(error)) => {
            state.reason = Some("write");
            state.detail = Some(error.clone());
        }
        None => {}
    }
    state
}

impl Capture {
    pub(crate) fn start(request: CaptureRequest) -> io::Result<Self> {
        request.validate()?;
        let CaptureRequest {
            direction,
            seconds,
            path,
            format,
            nmea,
            preview,
            edge_id,
        } = request;
        let mut file = path.map(open_capture).transpose()?;
        let is_file = file.is_some();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(seconds);
        let (queue, receiver) = mpsc::sync_channel::<Record>(QUEUE);
        let output = Arc::new(Mutex::new(Output::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_output = Arc::clone(&output);
        let worker_stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("serialloom-capture".into())
            .spawn(move || {
                let mut file_bytes = 0;
                let mut sentences = NmeaSentences::default();
                let end = loop {
                    if worker_stop.load(Relaxed) {
                        break ("stopped", None);
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break ("expired", None);
                    }
                    let record = match receiver.recv_timeout(remaining.min(Duration::from_millis(100))) {
                        Ok(record) => record,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break ("stopped", None),
                    };
                    if Instant::now() >= deadline {
                        break ("expired", None);
                    }
                    if worker_stop.load(Relaxed) {
                        break ("stopped", None);
                    }
                    let records = if nmea.is_some() {
                        let (records, discarded) = sentences.split(record);
                        if discarded > 0 {
                            worker_output.lock().discarded += discarded;
                        }
                        records
                    } else {
                        vec![record]
                    };
                    if records.is_empty() {
                        continue;
                    }
                    if let Some((file, directory)) = &mut file {
                        let line: String = records
                            .iter()
                            .map(|record| match &nmea {
                                Some(options) => format_nmea(record, format, options),
                                None => format_record(record, format),
                            })
                            .collect();
                        let size = line.len() as u64;
                        if file_bytes + size > FILE_LIMIT {
                            break ("size", None);
                        }
                        match available(directory) {
                            Ok(free) if free >= RESERVE + size => {}
                            Ok(_) => break ("space", None),
                            Err(error) => break ("space", Some(error.to_string())),
                        }
                        if worker_stop.load(Relaxed) {
                            break ("stopped", None);
                        }
                        if Instant::now() >= deadline {
                            break ("expired", None);
                        }
                        if let Err(error) = file.write_all(line.as_bytes()) {
                            break ("write", Some(error.to_string()));
                        }
                        file_bytes += size;
                    }
                    if !is_file || preview {
                        let mut output = worker_output.lock();
                        for record in records {
                            while output.records.len() >= WINDOW_LINES
                                || output.bytes + record.bytes.len() > WINDOW_BYTES
                            {
                                let Some(oldest) = output.records.pop_front() else {
                                    break;
                                };
                                output.bytes -= oldest.bytes.len();
                            }
                            output.bytes += record.bytes.len();
                            output.sequence += 1;
                            let sequence = output.sequence;
                            output.records.push_back(CaptureRecord {
                                sequence,
                                timestamp: if nmea.is_some() {
                                    nmea_timestamp(record.time)
                                } else {
                                    timestamp(record.time)
                                },
                                elapsed_ms: record.elapsed_ms,
                                direction: record.direction,
                                bytes: record.bytes,
                            });
                        }
                    }
                };
                drop(file);
                worker_stop.store(true, Relaxed);
                worker_output.lock().end = Some(end);
            })?;
        Ok(Self {
            direction,
            seconds,
            format,
            start,
            deadline,
            stop,
            dropped: AtomicU64::new(0),
            rx_gap: AtomicBool::new(false),
            tx_gap: AtomicBool::new(false),
            is_file,
            nmea,
            preview,
            edge_id,
            output,
            queue,
        })
    }

    pub(crate) fn record(&self, direction: Direction, bytes: &[u8]) {
        if (self.direction != Direction::Both && self.direction != direction)
            || self.stop.load(Relaxed)
            || Instant::now() >= self.deadline
        {
            return;
        }
        let gap = if direction == Direction::Rx {
            &self.rx_gap
        } else {
            &self.tx_gap
        };
        let record = Record {
            time: SystemTime::now(),
            elapsed_ms: self.start.elapsed().as_millis() as u64,
            direction,
            bytes: bytes.to_vec(),
            gap: gap.swap(false, Relaxed),
        };
        if let Err(TrySendError::Full(_)) = self.queue.try_send(record) {
            self.dropped.fetch_add(1, Relaxed);
            gap.store(true, Relaxed);
        }
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, Relaxed);
    }

    pub(crate) fn running(&self) -> bool {
        self.output.lock().end.is_none()
    }

    pub(crate) fn is_file(&self) -> bool {
        self.is_file
    }

    fn status(&self, include_records: bool) -> CaptureStatus {
        let output = self.output.lock();
        let (reason, detail) = output
            .end
            .clone()
            .map_or((None, None), |(reason, detail)| (Some(reason), detail));
        CaptureStatus {
            running: reason.is_none(),
            pending: false,
            is_file: self.is_file,
            direction: Some(self.direction),
            seconds: self.seconds,
            format: self.format,
            nmea: self.nmea,
            preview: self.preview,
            edge_id: self.edge_id.clone(),
            remaining_seconds: if reason.is_none() {
                self.deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .div_ceil(1000) as u64
            } else {
                0
            },
            dropped: self.dropped.load(Relaxed),
            discarded: output.discarded,
            reason,
            detail,
            records: if include_records {
                output.records.iter().cloned().collect()
            } else {
                vec![]
            },
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn timestamp(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// UTC time of the read that completed a sentence, to 10 µs.
pub(crate) fn nmea_timestamp(time: SystemTime) -> String {
    let mut stamp = DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Micros, true);
    stamp.remove(stamp.len() - 2);
    stamp
}

/// Reassembles NMEA 0183 sentences, from `$` or `!` through the line feed,
/// separately for each direction.
#[derive(Default)]
struct NmeaSentences {
    rx: Vec<u8>,
    tx: Vec<u8>,
}

impl NmeaSentences {
    /// The sentences this record completes, and the number of bytes left out.
    fn split(&mut self, record: Record) -> (Vec<Record>, u64) {
        let sentence = if record.direction == Direction::Rx {
            &mut self.rx
        } else {
            &mut self.tx
        };
        let mut output = Vec::new();
        let mut discarded = 0;
        if record.gap {
            // The rest of this sentence was dropped: joining what follows to it
            // would show a sentence that was never on the line.
            discarded += sentence.len();
            sentence.clear();
        }
        discarded += assemble_nmea(sentence, &record.bytes, |bytes| {
            output.push(Record {
                time: record.time,
                elapsed_ms: record.elapsed_ms,
                direction: record.direction,
                bytes,
                gap: false,
            });
        });
        (output, discarded as u64)
    }
}

/// Adds `bytes` to one source's partial NMEA 0183 `sentence`, from `$` or
/// `!` through the line feed. Calls `done` with each sentence completed.
/// Returns the number of bytes left out because they were not part of one.
pub(crate) fn assemble_nmea(sentence: &mut Vec<u8>, bytes: &[u8], mut done: impl FnMut(Vec<u8>)) -> usize {
    let mut discarded = 0;
    for &byte in bytes {
        match byte {
            b'$' | b'!' => {
                discarded += sentence.len();
                sentence.clear();
                sentence.push(byte);
            }
            b'\n' if !sentence.is_empty() => {
                sentence.push(byte);
                done(std::mem::take(sentence));
            }
            b'\r' | 32..=126
                if !sentence.is_empty() && sentence.len() < MAX_SENTENCE && !sentence.ends_with(b"\r") =>
            {
                sentence.push(byte);
            }
            _ => {
                discarded += sentence.len() + 1;
                sentence.clear();
            }
        }
    }
    discarded
}

fn format_nmea(record: &Record, format: FileFormat, options: &NmeaExport) -> String {
    use std::fmt::Write as _;

    let mut output = String::new();
    if options.timestamp {
        let _ = write!(output, "{}\t", nmea_timestamp(record.time));
    }
    if options.direction {
        output.push_str(if record.direction == Direction::Rx {
            "RX\t"
        } else {
            "TX\t"
        });
    }
    if matches!(format, FileFormat::Text | FileFormat::Both) {
        // A sentence holds printable ASCII and its line ending only.
        output.push_str(String::from_utf8_lossy(&record.bytes).trim_end_matches(['\r', '\n']));
    }
    if matches!(format, FileFormat::Both) {
        output.push('\t');
    }
    if matches!(format, FileFormat::Hex | FileFormat::Both) {
        for (index, byte) in record.bytes.iter().enumerate() {
            if index != 0 {
                output.push(' ');
            }
            let _ = write!(output, "0x{byte:02X}");
        }
    }
    output.push_str("\r\n");
    output
}

fn format_record(record: &Record, format: FileFormat) -> String {
    use std::fmt::Write as _;
    let direction = if record.direction == Direction::Rx {
        "RX"
    } else {
        "TX"
    };
    let time = timestamp(record.time);
    let prefix = format!("{time}\t{direction}\t{}", record.bytes.len());
    let mut line = prefix.clone();
    if matches!(format, FileFormat::Text | FileFormat::Both) {
        line.push('\t');
        // Escape control and binary bytes to preserve one physical line per record.
        for &byte in &record.bytes {
            match byte {
                b'\r' => line.push_str(r"\r"),
                b'\n' => line.push_str(r"\n"),
                b'\t' => line.push_str(r"\t"),
                b'\\' => line.push_str(r"\\"),
                32..=126 => line.push(char::from(byte)),
                _ => {
                    let _ = write!(line, r"\x{byte:02X}");
                }
            }
        }
    }
    if matches!(format, FileFormat::Hex | FileFormat::Both) {
        if matches!(format, FileFormat::Both) {
            line.push('\n');
            line.push_str(&prefix);
        }
        for byte in &record.bytes {
            line.push(' ');
            let _ = write!(line, "0x{byte:02X}");
        }
    }
    line.push('\n');
    line
}

fn open_capture(path: PathBuf) -> io::Result<(File, PathBuf)> {
    let name = path.file_name().filter(|_| path.is_absolute()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "choose an absolute capture file path",
        )
    })?;
    let directory = path
        .parent()
        .expect("absolute file path has a parent")
        .canonicalize()?;
    if available(&directory)? < RESERVE {
        return Err(io::Error::other("Capture requires 20 GB of free disk space"));
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join(name))?;
    Ok((file, directory))
}

#[cfg(windows)]
pub(crate) fn available(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0;
    // SAFETY: the path is NUL-terminated and `free` points to a writable u64;
    // the other outputs are optional and passed as null.
    if unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}

#[cfg(unix)]
pub(crate) fn available(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is a valid C string and `stat` has room for the result.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs succeeded, so it initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    Ok((stat.f_bavail as u128 * stat.f_frsize as u128).min(u64::MAX as u128) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_capture_filters_directions_and_expires_while_idle() {
        assert!(
            Capture::start(CaptureRequest {
                direction: Direction::Both,
                seconds: 601,
                path: None,
                format: FileFormat::Hex,
                nmea: None,
                preview: false,
                edge_id: None,
            })
            .is_err()
        );
        let capture = Capture::start(CaptureRequest {
            direction: Direction::Tx,
            seconds: 1,
            path: None,
            format: FileFormat::Hex,
            nmea: None,
            preview: false,
            edge_id: None,
        })
        .unwrap();
        capture.record(Direction::Rx, b"ignored");
        capture.record(Direction::Tx, &[0x24, 0xFF]);
        let deadline = Instant::now() + Duration::from_secs(3);
        while capture.running() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(25));
        }
        let status = capture.status(true);
        assert_eq!(status.reason, Some("expired"));
        assert_eq!(status.records.len(), 1);
        assert_eq!(status.records[0].bytes, [0x24, 0xFF]);
        assert!(capture.status(false).records.is_empty());
    }

    #[test]
    fn file_record_is_utc_milliseconds_direction_and_exact_raw_bytes() {
        let record = Record {
            time: SystemTime::UNIX_EPOCH + Duration::from_millis(127),
            elapsed_ms: 0,
            direction: Direction::Rx,
            bytes: vec![0, 0xFF, b'\n'],
            gap: false,
        };
        assert_eq!(
            format_record(&record, FileFormat::Hex),
            "1970-01-01T00:00:00.127Z\tRX\t3 0x00 0xFF 0x0A\n"
        );
        assert_eq!(
            format_record(&record, FileFormat::Text),
            "1970-01-01T00:00:00.127Z\tRX\t3\t\\x00\\xFF\\n\n"
        );
        assert_eq!(
            format_record(&record, FileFormat::Both),
            "1970-01-01T00:00:00.127Z\tRX\t3\t\\x00\\xFF\\n\n1970-01-01T00:00:00.127Z\tRX\t3 0x00 0xFF 0x0A\n"
        );
    }

    const ALL: NmeaExport = NmeaExport {
        timestamp: true,
        direction: true,
    };
    const DATA: NmeaExport = NmeaExport {
        timestamp: false,
        direction: false,
    };

    fn received(micros: u64, bytes: &[u8]) -> Record {
        Record {
            time: SystemTime::UNIX_EPOCH + Duration::from_micros(micros),
            elapsed_ms: micros / 1000,
            direction: Direction::Rx,
            bytes: bytes.to_vec(),
            gap: false,
        }
    }

    fn sent(micros: u64, bytes: &[u8]) -> Record {
        Record {
            direction: Direction::Tx,
            ..received(micros, bytes)
        }
    }

    /// The exported lines, and the number of bytes left out.
    fn export(
        sentences: &mut NmeaSentences,
        record: Record,
        format: FileFormat,
        options: NmeaExport,
    ) -> (String, u64) {
        let (records, discarded) = sentences.split(record);
        let lines = records.iter().map(|r| format_nmea(r, format, &options)).collect();
        (lines, discarded)
    }

    #[test]
    fn nmea_export_reassembles_each_direction_and_uses_completion_time() {
        let mut sentences = NmeaSentences::default();
        let mut text = |record| export(&mut sentences, record, FileFormat::Text, ALL);
        assert_eq!(text(received(1000, b"noise$GNRMC,1\r")), (String::new(), 5));
        assert_eq!(
            text(sent(2000, b"$GNHDT,2\r\n")).0,
            "1970-01-01T00:00:00.00200Z\tTX\t$GNHDT,2\r\n"
        );
        // Sentences completed by one read share its time, which is not rounded to the millisecond.
        assert_eq!(
            text(received(3456, b"\n$GNHDT,3\r\n")).0,
            "1970-01-01T00:00:00.00345Z\tRX\t$GNRMC,1\r\n1970-01-01T00:00:00.00345Z\tRX\t$GNHDT,3\r\n"
        );
        // A clock set back shows as it is.
        assert_eq!(
            text(received(1000, b"$C\r\n")).0,
            "1970-01-01T00:00:00.00100Z\tRX\t$C\r\n"
        );
    }

    #[test]
    fn nmea_export_accepts_ais_and_bare_line_feeds() {
        let mut sentences = NmeaSentences::default();
        assert_eq!(
            export(
                &mut sentences,
                received(0, b"!AIVDM,1*24\r\n$A\n"),
                FileFormat::Text,
                DATA
            ),
            ("!AIVDM,1*24\r\n$A\r\n".into(), 0)
        );
        // Hexadecimal keeps the line ending that was on the line.
        assert_eq!(
            export(&mut sentences, received(0, b"$A\n$B\r\n"), FileFormat::Both, DATA).0,
            "$A\t0x24 0x41 0x0A\r\n$B\t0x24 0x42 0x0D 0x0A\r\n"
        );
    }

    #[test]
    fn nmea_export_counts_bytes_outside_sentences() {
        let mut sentences = NmeaSentences::default();
        let mut text = |record| export(&mut sentences, record, FileFormat::Text, DATA);
        assert_eq!(text(received(0, b"$A,\xFF1\r\n")), (String::new(), 7));
        assert_eq!(text(received(0, b"$A\rB\r\n")), (String::new(), 6));
        assert_eq!(text(received(0, b"$A,$B\r\n")), ("$B\r\n".into(), 3));
        let long = [b"$".as_slice(), &[b'A'; MAX_SENTENCE], b"\r\n"].concat();
        assert_eq!(text(received(0, &long)), (String::new(), long.len() as u64));
    }

    #[test]
    fn nmea_sentence_is_not_joined_across_dropped_records() {
        let mut sentences = NmeaSentences::default();
        let mut text = |record| export(&mut sentences, record, FileFormat::Text, DATA);
        text(received(0, b"$GPGGA,48"));
        text(sent(0, b"$GPHDT,"));
        let resumed = Record {
            gap: true,
            ..received(0, b"0.5*11\r\n$OK\r\n")
        };
        assert_eq!(text(resumed), ("$OK\r\n".into(), 17));
        // The other direction lost nothing.
        assert_eq!(text(sent(0, b"1\r\n")).0, "$GPHDT,1\r\n");
    }

    #[test]
    fn full_queue_marks_the_gap_for_the_next_record() {
        let capture = Capture::start(CaptureRequest {
            direction: Direction::Both,
            seconds: 30,
            path: None,
            format: FileFormat::Hex,
            nmea: Some(ALL),
            preview: false,
            edge_id: None,
        })
        .unwrap();
        // The worker cannot get past the first sentence while the output is locked.
        let output = capture.output.lock();
        capture.record(Direction::Rx, b"$FIRST\r\n");
        while capture.dropped.load(Relaxed) == 0 {
            capture.record(Direction::Rx, b"$LOST,");
        }
        drop(output);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline);
            let dropped = capture.dropped.load(Relaxed);
            capture.record(Direction::Rx, b"1\r\n$LAST\r\n");
            if capture.dropped.load(Relaxed) == dropped {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        while capture.output.lock().records.len() < 2 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = capture.status(true);
        let sentences: Vec<_> = status.records.iter().map(|r| r.bytes.as_slice()).collect();
        assert_eq!(sentences, [b"$FIRST\r\n".as_slice(), b"$LAST\r\n"]);
        assert!(status.discarded > 0);
    }
}
