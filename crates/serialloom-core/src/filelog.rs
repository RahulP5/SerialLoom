//! Discussion #28: an endpoint that records what a connection sends it into
//! files, for as long as the connection runs: a GPS's NMEA for a logbook,
//! all day, next to the programs that use it live.
//!
//! Files are named after the local date and time they start at. A new file
//! starts at local midnight or each hour (as chosen), before a file grows
//! past its size limit, and each time the connection starts. Files are never
//! deleted; recording pauses while the disk has less than 1 GB free.
//!
//! With `direction: both` it records every endpoint's data, not only what
//! the routing sends it, each line marked RX (from the master: the device)
//! or TX (from another endpoint: a program) with the endpoint's name.

use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Datelike, Local, Timelike};

use crate::capture::{assemble_nmea, available, nmea_timestamp};
use crate::model::{LogDirection, LogFormat, LogRotation, LogSettings};

/// Recording pauses while the folder's disk has less free space than this.
const LOW_SPACE: u64 = 1_000_000_000;
/// How often free space is checked while recording.
const SPACE_CHECK: Duration = Duration::from_secs(10);
const MB: u64 = 1_000_000;
/// Largest size limit a file can have, in MB.
pub const MAX_FILE_MB: u32 = 100_000;
const MAX_PREFIX: usize = 64;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

pub(crate) fn validate(settings: &LogSettings) -> io::Result<()> {
    if !Path::new(settings.folder.trim()).is_absolute() {
        return Err(invalid("choose an absolute folder to record to"));
    }
    let prefix = settings.prefix.trim();
    if prefix.is_empty() || prefix.chars().count() > MAX_PREFIX {
        return Err(invalid(format!(
            "the file name must be 1–{MAX_PREFIX} characters"
        )));
    }
    if prefix
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return Err(invalid(r#"the file name cannot contain < > : " / \ | ? *"#));
    }
    if settings.max_file_mb > MAX_FILE_MB {
        return Err(invalid(format!("the file size limit must be 0–{MAX_FILE_MB} MB")));
    }
    Ok(())
}

/// The file being written now.
struct Current {
    file: File,
    path: PathBuf,
    /// The rotation period it belongs to.
    period: u64,
    bytes: u64,
}

/// Raw bytes, both directions: what a source sent since its last line end.
struct Pending {
    /// When its first byte came.
    since: SystemTime,
    /// When its last byte came.
    last: Instant,
    bytes: Vec<u8>,
}

/// Raw bytes, both directions: a source's bytes become a line at a line
/// feed, after this long without more, or at `LINE_MAX` bytes. Binary
/// protocols such as Modbus RTU separate frames by such a pause.
pub(crate) const LINE_IDLE: Duration = Duration::from_millis(100);
const LINE_MAX: usize = 4096;

pub(crate) struct FileLog {
    settings: LogSettings,
    folder: PathBuf,
    current: Option<Current>,
    /// Per source endpoint: the NMEA sentence it has sent part of.
    sentences: Vec<Vec<u8>>,
    /// Per source endpoint: raw bytes not written yet (both directions).
    pending: Vec<Option<Pending>>,
    /// Per endpoint: its name in marked lines, such as COM3.
    labels: Vec<String>,
    space_checked: Option<Instant>,
    low_space: bool,
}

impl FileLog {
    /// `labels`: the connection's endpoints, by name. Opens no file until data comes.
    pub(crate) fn new(settings: &LogSettings, labels: Vec<String>) -> io::Result<Self> {
        validate(settings)?;
        let folder = PathBuf::from(settings.folder.trim());
        if !std::fs::metadata(&folder)?.is_dir() {
            return Err(invalid(format!("{} is not a folder", folder.display())));
        }
        Ok(Self {
            settings: LogSettings {
                prefix: settings.prefix.trim().into(),
                ..settings.clone()
            },
            folder,
            current: None,
            sentences: vec![Vec::new(); labels.len()],
            pending: labels.iter().map(|_| None).collect(),
            labels,
            space_checked: None,
            low_space: false,
        })
    }

    /// The file being written now.
    pub(crate) fn file_name(&self) -> Option<String> {
        self.current.as_ref().map(|c| c.path.display().to_string())
    }

    /// Records `data` that endpoint `source` sent.
    pub(crate) fn write(&mut self, source: usize, data: &[u8]) -> io::Result<()> {
        let text = self.format(source, data, SystemTime::now(), Instant::now());
        self.append(&text)
    }

    /// Raw bytes, both directions: writes out the lines sources have left
    /// unfinished for `idle`.
    pub(crate) fn flush_idle(&mut self, idle: Duration) -> io::Result<()> {
        let now = Instant::now();
        let mut text = Vec::new();
        for source in 0..self.pending.len() {
            if self.pending[source]
                .as_ref()
                .is_some_and(|p| now.saturating_duration_since(p.last) >= idle)
                && let Some(pending) = self.pending[source].take()
            {
                self.marked_line(&mut text, source, pending.since, &pending.bytes);
            }
        }
        self.append(&text)
    }

    fn append(&mut self, text: &[u8]) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.check_space()?;
        let now = Local::now();
        let period = period(self.settings.rotation, &now);
        let limit = u64::from(self.settings.max_file_mb) * MB;
        let len = text.len() as u64;
        let full = |c: &Current| limit > 0 && c.bytes > 0 && c.bytes + len > limit;
        if self
            .current
            .as_ref()
            .is_none_or(|c| c.period != period || full(c))
        {
            self.current = None;
            self.current = Some(self.open(&now, period)?);
        }
        let current = self.current.as_mut().expect("opened above");
        if let Err(error) = current.file.write_all(text) {
            // Start a new file next time, for example once a removed drive is back.
            self.current = None;
            return Err(error);
        }
        current.bytes += len;
        Ok(())
    }

    /// Both directions: RX for the master's data, TX for any other
    /// endpoint's, then the endpoint's name.
    fn mark(&self, source: usize) -> Option<String> {
        (self.settings.direction == LogDirection::Both).then(|| {
            let direction = if source == 0 { "RX" } else { "TX" };
            let label = self.labels.get(source).map_or("?", String::as_str);
            format!("{direction}\t{label}\t")
        })
    }

    /// Raw bytes, both directions: time, direction, source, then the bytes
    /// with control and binary bytes escaped, so they stay on one line.
    fn marked_line(&self, text: &mut Vec<u8>, source: usize, time: SystemTime, bytes: &[u8]) {
        let mut line = format!(
            "{}\t{}",
            nmea_timestamp(time),
            self.mark(source).unwrap_or_default()
        );
        for &byte in bytes {
            match byte {
                b'\r' => line.push_str(r"\r"),
                b'\n' => line.push_str(r"\n"),
                b'\t' => line.push_str(r"\t"),
                b'\\' => line.push_str(r"\\"),
                32..=126 => line.push(char::from(byte)),
                _ => line.push_str(&format!(r"\x{byte:02X}")),
            }
        }
        line.push_str("\r\n");
        text.extend_from_slice(line.as_bytes());
    }

    /// What to write for `data`: as received, or its complete NMEA
    /// sentences; marked with direction and source when recording both ways.
    fn format<'a>(&mut self, source: usize, data: &'a [u8], time: SystemTime, now: Instant) -> Cow<'a, [u8]> {
        let mark = self.mark(source);
        if self.settings.format == LogFormat::Raw {
            if mark.is_none() {
                return Cow::Borrowed(data);
            }
            let Some(slot) = self.pending.get_mut(source) else {
                return Cow::Borrowed(&[]);
            };
            let mut lines = Vec::new();
            let pending = slot.get_or_insert_with(|| Pending {
                since: time,
                last: now,
                bytes: Vec::new(),
            });
            pending.last = now;
            for &byte in data {
                if pending.bytes.is_empty() {
                    pending.since = time;
                }
                pending.bytes.push(byte);
                if byte == b'\n' || pending.bytes.len() >= LINE_MAX {
                    lines.push((pending.since, std::mem::take(&mut pending.bytes)));
                }
            }
            if pending.bytes.is_empty() {
                *slot = None;
            }
            let mut text = Vec::new();
            for (since, bytes) in lines {
                self.marked_line(&mut text, source, since, &bytes);
            }
            return Cow::Owned(text);
        }
        let Some(sentence) = self.sentences.get_mut(source) else {
            return Cow::Borrowed(&[]);
        };
        let mut text = Vec::new();
        let stamp = self.settings.timestamp.then(|| nmea_timestamp(time));
        assemble_nmea(sentence, data, |bytes| {
            if let Some(stamp) = &stamp {
                text.extend_from_slice(stamp.as_bytes());
                text.push(b'\t');
            }
            if let Some(mark) = &mark {
                text.extend_from_slice(mark.as_bytes());
            }
            let end = bytes
                .iter()
                .rposition(|b| !matches!(b, b'\r' | b'\n'))
                .map_or(0, |i| i + 1);
            text.extend_from_slice(&bytes[..end]);
            text.extend_from_slice(b"\r\n");
        });
        Cow::Owned(text)
    }

    fn check_space(&mut self) -> io::Result<()> {
        if self.space_checked.is_none_or(|at| at.elapsed() >= SPACE_CHECK) {
            self.space_checked = Some(Instant::now());
            self.low_space = available(&self.folder)? < LOW_SPACE;
        }
        if self.low_space {
            self.current = None;
            return Err(io::Error::other(
                "less than 1 GB free on the disk: recording paused until there is space",
            ));
        }
        Ok(())
    }

    fn open(&self, now: &DateTime<Local>, period: u64) -> io::Result<Current> {
        let extension = match self.settings.format {
            LogFormat::Nmea0183 => "nmea",
            LogFormat::Raw => "log",
        };
        let stem = format!("{}_{}", self.settings.prefix, now.format("%Y-%m-%d_%H-%M-%S"));
        let mut last = None;
        for attempt in 1..=100 {
            let name = if attempt == 1 {
                format!("{stem}.{extension}")
            } else {
                format!("{stem}_{attempt}.{extension}")
            };
            let path = self.folder.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(Current {
                        file,
                        path,
                        period,
                        bytes: 0,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = Some(error),
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other("no free file name")))
    }
}

impl Drop for FileLog {
    /// The connection stopped: what sources left unfinished still counts.
    fn drop(&mut self) {
        let _ = self.flush_idle(Duration::ZERO);
    }
}

/// Files of one period share a file; a new period starts a new file.
fn period(rotation: LogRotation, now: &DateTime<Local>) -> u64 {
    let day =
        u64::from(now.year().unsigned_abs()) * 10_000 + u64::from(now.month()) * 100 + u64::from(now.day());
    match rotation {
        LogRotation::Daily => day,
        LogRotation::Hourly => day * 100 + u64::from(now.hour()),
        LogRotation::Never => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("serialloom-filelog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn settings(dir: &Path, format: LogFormat) -> LogSettings {
        LogSettings {
            folder: dir.display().to_string(),
            prefix: "gps".into(),
            format,
            direction: LogDirection::Received,
            timestamp: false,
            rotation: LogRotation::Daily,
            max_file_mb: 0,
        }
    }

    fn labels(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("COM{}", i + 1)).collect()
    }

    fn files(dir: &Path) -> Vec<(String, String)> {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let path = e.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read_to_string(&path).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn validates_folder_name_and_size() {
        let dir = folder("validate");
        let good = settings(&dir, LogFormat::Nmea0183);
        assert!(validate(&good).is_ok());
        for bad in [
            LogSettings {
                folder: "relative".into(),
                ..good.clone()
            },
            LogSettings {
                prefix: " ".into(),
                ..good.clone()
            },
            LogSettings {
                prefix: "a/b".into(),
                ..good.clone()
            },
            LogSettings {
                prefix: "a:b".into(),
                ..good.clone()
            },
            LogSettings {
                prefix: "x".repeat(65),
                ..good.clone()
            },
            LogSettings {
                max_file_mb: MAX_FILE_MB + 1,
                ..good.clone()
            },
        ] {
            assert!(validate(&bad).is_err(), "{bad:?}");
        }
        let missing = LogSettings {
            folder: dir.join("missing").display().to_string(),
            ..good
        };
        assert!(FileLog::new(&missing, labels(2)).is_err());
    }

    /// Sentences split across reads are joined, each source on its own, and
    /// bytes outside sentences are left out. No file until data comes.
    #[test]
    fn records_nmea_sentences_per_source() {
        let dir = folder("nmea");
        let mut log = FileLog::new(&settings(&dir, LogFormat::Nmea0183), labels(3)).unwrap();
        assert!(log.file_name().is_none());
        log.write(0, b"noise$GPGGA,1").unwrap();
        assert!(log.file_name().is_none(), "no sentence complete yet");
        log.write(1, b"$GPRMC,A*00\r").unwrap();
        log.write(0, b"23*45\r\n$GPV").unwrap();
        log.write(1, b"\n").unwrap();
        log.write(0, b"TG*1\n").unwrap();
        let name = log.file_name().unwrap();
        drop(log);
        let files = files(&dir);
        assert_eq!(files.len(), 1);
        assert!(name.ends_with(&files[0].0));
        assert!(
            files[0].0.starts_with("gps_") && files[0].0.ends_with(".nmea"),
            "{}",
            files[0].0
        );
        assert_eq!(files[0].1, "$GPGGA,123*45\r\n$GPRMC,A*00\r\n$GPVTG*1\r\n");
    }

    #[test]
    fn timestamps_each_sentence_in_utc() {
        let dir = folder("stamp");
        let mut log = FileLog::new(
            &LogSettings {
                timestamp: true,
                ..settings(&dir, LogFormat::Nmea0183)
            },
            labels(1),
        )
        .unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_millis(1_765_876_212_345);
        assert_eq!(
            &*log.format(0, b"$GPGGA*00\r\n", time, Instant::now()),
            b"2025-12-16T09:10:12.34500Z\t$GPGGA*00\r\n"
        );
    }

    /// Both directions: each line says whether the master (RX) or another
    /// endpoint (TX) sent it, and which; raw reads become escaped lines.
    #[test]
    fn marks_direction_and_source_when_recording_both_ways() {
        let dir = folder("both");
        let time = SystemTime::UNIX_EPOCH + Duration::from_millis(1_765_876_212_345);
        let both = |format, timestamp| LogSettings {
            direction: LogDirection::Both,
            timestamp,
            ..settings(&dir, format)
        };
        let mut nmea = FileLog::new(&both(LogFormat::Nmea0183, false), labels(3)).unwrap();
        assert_eq!(
            &*nmea.format(0, b"$GPGGA*00\r\n", time, Instant::now()),
            b"RX\tCOM1\t$GPGGA*00\r\n"
        );
        assert_eq!(
            &*nmea.format(2, b"$PUBX*01\r\n", time, Instant::now()),
            b"TX\tCOM3\t$PUBX*01\r\n"
        );
        let mut stamped = FileLog::new(&both(LogFormat::Nmea0183, true), labels(2)).unwrap();
        assert_eq!(
            &*stamped.format(1, b"$X*00\n", time, Instant::now()),
            b"2025-12-16T09:10:12.34500Z\tTX\tCOM2\t$X*00\r\n"
        );
        // Raw: a source's bytes become one line at a line feed, whatever the reads.
        let mut raw = FileLog::new(&both(LogFormat::Raw, false), labels(2)).unwrap();
        let now = Instant::now();
        assert!(raw.format(0, b"T=2", time, now).is_empty());
        assert_eq!(
            &*raw.format(0, b"1.5\r\n\x00", time, now),
            format!("2025-12-16T09:10:12.34500Z\tRX\tCOM1\t{}\r\n", r"T=21.5\r\n").as_bytes()
        );
        assert_eq!(
            &*raw.format(1, b"READ\n", time, now),
            b"2025-12-16T09:10:12.34500Z\tTX\tCOM2\tREAD\\n\r\n"
        );
        // Bytes without a line end, such as a binary frame, are written once
        // their source has been quiet, or when the connection stops.
        raw.write(1, b"\t\\\xFF").unwrap();
        raw.flush_idle(Duration::from_secs(60)).unwrap();
        assert!(raw.file_name().is_none());
        drop(raw);
        let lines: Vec<String> = files(&dir)[0].1.lines().map(str::to_owned).collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].ends_with(r"	RX	COM1	\x00"), "{lines:?}");
        assert!(lines[1].ends_with(r"	TX	COM2	\t\\\xFF"), "{lines:?}");
    }

    #[test]
    fn raw_keeps_every_byte_and_starts_a_file_at_the_size_limit() {
        let dir = folder("raw");
        let mut log = FileLog::new(
            &LogSettings {
                max_file_mb: 1,
                ..settings(&dir, LogFormat::Raw)
            },
            labels(1),
        )
        .unwrap();
        let chunk = vec![0xA5_u8; 400_000];
        for _ in 0..3 {
            log.write(0, &chunk).unwrap();
        }
        drop(log);
        let sizes: Vec<u64> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .collect();
        // Same second: the second file gets a "_2" suffix instead of failing.
        assert_eq!(sizes.iter().sum::<u64>(), 1_200_000);
        assert_eq!(sizes.len(), 2, "{sizes:?}");
        assert!(sizes.iter().all(|&s| s <= MB));
    }

    /// Through a running split: the source's sentences reach the file, the
    /// status names it, and a missing folder is reported, not fatal.
    #[test]
    fn records_through_a_split_hub() {
        use crate::driver::demo::DemoDriver;
        use crate::hub::HubRuntime;
        use crate::model::{EndpointSpec, HubEndpoint, HubKind, HubSpec, ReplayFormat, ReplaySettings};
        use std::sync::Arc;

        let dir = folder("hub");
        let source = dir.join("source.txt");
        std::fs::write(&source, "$GPGGA,1*00\r\n$GPRMC,2*00\r\n").unwrap();
        let out = dir.join("out");
        std::fs::create_dir(&out).unwrap();
        let endpoint = |spec| HubEndpoint { spec, created: false };
        let hub = HubRuntime::start(
            &HubSpec {
                id: "log-test".into(),
                name: "Log".into(),
                kind: HubKind::Split,
                master: endpoint(EndpointSpec::Replay {
                    settings: ReplaySettings {
                        path: source.display().to_string(),
                        format: ReplayFormat::Nmea0183,
                        gps: None,
                        repeat: false,
                        timestamped: false,
                        bytes_per_second: 9600,
                        cycle_ms: 10,
                        lines_per_cycle: 1,
                    },
                }),
                members: vec![
                    endpoint(EndpointSpec::Log {
                        settings: settings(&out, LogFormat::Nmea0183),
                    }),
                    endpoint(EndpointSpec::Log {
                        settings: settings(&dir.join("missing"), LogFormat::Nmea0183),
                    }),
                ],
                autostart: false,
            },
            Arc::new(DemoDriver::new()),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while hub.status()[1].tx_bytes < 26 {
            assert!(Instant::now() < deadline, "{:?}", hub.status());
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = hub.status();
        assert!(status[1].file.as_deref().is_some_and(|f| f.ends_with(".nmea")));
        assert!(
            status[2]
                .last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("cannot record to"))
        );
        drop(hub);
        assert_eq!(files(&out)[0].1, "$GPGGA,1*00\r\n$GPRMC,2*00\r\n");
    }

    /// Both directions through a running split: the master's data (RX) and
    /// what a member sends towards the master (TX), which the routing never
    /// sends to other members, both reach the recording.
    #[test]
    fn records_both_directions_through_a_split_hub() {
        use crate::driver::demo::DemoDriver;
        use crate::hub::HubRuntime;
        use crate::model::{EndpointSpec, HubEndpoint, HubKind, HubSpec, ReplayFormat, ReplaySettings};
        use std::io::Write as _;
        use std::net::{TcpListener, TcpStream};
        use std::sync::Arc;

        let dir = folder("hub-both");
        let source = dir.join("source.txt");
        std::fs::write(&source, "T=21.5\n").unwrap();
        let out = dir.join("out");
        std::fs::create_dir(&out).unwrap();
        let bind = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let endpoint = |spec| HubEndpoint { spec, created: false };
        let hub = HubRuntime::start(
            &HubSpec {
                id: "log-both".into(),
                name: "Log both".into(),
                kind: HubKind::Split,
                master: endpoint(EndpointSpec::Replay {
                    settings: ReplaySettings {
                        path: source.display().to_string(),
                        format: ReplayFormat::File,
                        gps: None,
                        repeat: true,
                        timestamped: false,
                        bytes_per_second: 50,
                        cycle_ms: 10,
                        lines_per_cycle: 1,
                    },
                }),
                members: vec![
                    endpoint(EndpointSpec::TcpServer {
                        bind: bind.to_string(),
                    }),
                    endpoint(EndpointSpec::Log {
                        settings: LogSettings {
                            direction: LogDirection::Both,
                            ..settings(&out, LogFormat::Raw)
                        },
                    }),
                ],
                autostart: false,
            },
            Arc::new(DemoDriver::new()),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut client = loop {
            if let Ok(client) = TcpStream::connect(bind) {
                break client;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        while !hub.status()[1].connected {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        client.write_all(b"READ\n").unwrap();
        let rx = format!("\tRX\t{}\t", source.display());
        let tx = format!("\tTX\ttcp://{bind} (listen)\tREAD\\n");
        loop {
            let text = files(&out).into_iter().map(|(_, text)| text).collect::<String>();
            // A read can end mid-line; the replay repeats, so a whole one comes.
            if text.lines().any(|l| l.contains(&rx) && l.contains(r"T=21.5\n"))
                && text.lines().any(|l| l.ends_with(&tx))
            {
                break;
            }
            assert!(Instant::now() < deadline, "{text}");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(hub);
    }

    /// The automation API and topology backups use this shape; only folder
    /// and prefix are required.
    #[test]
    fn json_shape() {
        use crate::model::{EndpointRequest, EndpointSpec};
        let request: EndpointRequest =
            serde_json::from_str(r#"{"kind":"log","settings":{"folder":"C:\\Logs","prefix":"gps"}}"#)
                .unwrap();
        let EndpointRequest::Log { settings } = request else {
            panic!("{request:?}")
        };
        assert_eq!(
            (
                settings.format,
                settings.timestamp,
                settings.rotation,
                settings.max_file_mb
            ),
            (LogFormat::Nmea0183, false, LogRotation::Daily, 0)
        );
        assert_eq!(
            serde_json::to_string(&EndpointSpec::Log { settings }).unwrap(),
            r#"{"kind":"log","settings":{"folder":"C:\\Logs","prefix":"gps","format":"nmea0183","direction":"received","timestamp":false,"rotation":"daily","maxFileMb":0}}"#
        );
    }

    #[test]
    fn rotation_periods() {
        let at = |h, m| Local.with_ymd_and_hms(2026, 12, 16, h, m, 0).unwrap();
        assert_eq!(
            period(LogRotation::Daily, &at(0, 0)),
            period(LogRotation::Daily, &at(23, 59))
        );
        assert_ne!(
            period(LogRotation::Hourly, &at(9, 59)),
            period(LogRotation::Hourly, &at(10, 0))
        );
        assert_eq!(
            period(LogRotation::Never, &at(9, 0)),
            period(LogRotation::Never, &at(23, 0))
        );
        let next_day = Local.with_ymd_and_hms(2026, 12, 17, 0, 0, 0).unwrap();
        assert_ne!(
            period(LogRotation::Daily, &at(23, 59)),
            period(LogRotation::Daily, &next_day)
        );
    }
}
