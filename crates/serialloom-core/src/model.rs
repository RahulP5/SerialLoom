//! Data types shared between the engine, the drivers and the UI.
//! Everything here serializes to camelCase JSON so the TypeScript side can
//! mirror it one-to-one (see `src/lib/types.ts`).

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Serial line settings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Parity {
    #[default]
    None,
    Odd,
    Even,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopBits {
    #[default]
    One,
    Two,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowControl {
    #[default]
    None,
    Software,
    Hardware,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SerialSettings {
    pub baud_rate: u32,
    pub data_bits: u8,
    pub parity: Parity,
    pub stop_bits: StopBits,
    pub flow_control: FlowControl,
}

impl Default for SerialSettings {
    fn default() -> Self {
        Self {
            baud_rate: 115_200,
            data_bits: 8,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow_control: FlowControl::None,
        }
    }
}

impl SerialSettings {
    /// Short form such as `115200 8N1`.
    pub fn summary(&self) -> String {
        let p = match self.parity {
            Parity::None => 'N',
            Parity::Odd => 'O',
            Parity::Even => 'E',
        };
        let s = match self.stop_bits {
            StopBits::One => 1,
            StopBits::Two => 2,
        };
        format!("{} {}{}{}", self.baud_rate, self.data_bits, p, s)
    }
}

// ---------------------------------------------------------------------------
// Endpoints and hubs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReplayFormat {
    File,
    Nmea0183,
    Nmea2000,
    Gps0183,
    Gps2000,
}

impl ReplayFormat {
    pub fn is_gps(self) -> bool {
        matches!(self, Self::Gps0183 | Self::Gps2000)
    }
}

/// A GPS simulator's settings. Numbers are text, as typed in the window;
/// they are checked when the simulator starts or is updated. Every field
/// after `speed` has a default, so connections and backups saved before
/// they existed still load, and behave as before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpsSettings {
    pub latitude: String,
    pub longitude: String,
    /// True course over ground, degrees.
    pub course: String,
    /// Speed over ground, knots.
    pub speed: String,
    #[serde(default)]
    pub motion: GpsMotion,
    /// Altitude above mean sea level, metres.
    #[serde(default = "gps_default_altitude")]
    pub altitude: String,
    #[serde(default)]
    pub fix: GpsFix,
    /// Satellites used in the fix (0 to 12).
    #[serde(default = "gps_default_satellites")]
    pub satellites: String,
    #[serde(default = "gps_default_hdop")]
    pub hdop: String,
    #[serde(default = "gps_default_vdop")]
    pub vdop: String,
    #[serde(default = "gps_default_pdop")]
    pub pdop: String,
    /// Magnetic variation, degrees, east positive; empty when unknown.
    #[serde(default)]
    pub variation: String,
    /// Random position error, metres; 0 for none.
    #[serde(default = "gps_default_noise")]
    pub noise: String,
    #[serde(default)]
    pub talker: NmeaTalker,
    /// NMEA 0183 sentences to send at each update.
    #[serde(default = "gps_default_sentences")]
    pub sentences: Vec<NmeaSentence>,
}

fn gps_default_altitude() -> String {
    "35".into()
}
fn gps_default_satellites() -> String {
    "8".into()
}
fn gps_default_hdop() -> String {
    "1.0".into()
}
fn gps_default_vdop() -> String {
    "1.5".into()
}
fn gps_default_pdop() -> String {
    "1.8".into()
}
fn gps_default_noise() -> String {
    "0".into()
}
fn gps_default_sentences() -> Vec<NmeaSentence> {
    vec![NmeaSentence::Rmc, NmeaSentence::Gga, NmeaSentence::Vtg]
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GpsMotion {
    /// Stays at the position, speed 0.
    Fixed,
    /// Moves along the course at the speed.
    #[default]
    Moving,
}

/// Fix quality, as GGA reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GpsFix {
    /// No fix: position fields are empty, RMC status V.
    None,
    #[default]
    Gps,
    Dgps,
    Rtk,
    Float,
    /// Dead reckoning.
    Estimated,
}

/// The talker ID at the start of each sentence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NmeaTalker {
    /// GPS only.
    #[default]
    #[serde(rename = "GP")]
    Gp,
    /// Several satellite systems.
    #[serde(rename = "GN")]
    Gn,
}

/// The NMEA 0183 sentences the simulator can send, in the order it sends them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum NmeaSentence {
    Rmc,
    Gga,
    Gll,
    Gsa,
    Gsv,
    Vtg,
    Zda,
    Hdt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaySettings {
    pub path: String,
    pub format: ReplayFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gps: Option<Box<GpsSettings>>,
    pub repeat: bool,
    pub timestamped: bool,
    pub bytes_per_second: u32,
    pub cycle_ms: u32,
    pub lines_per_cycle: u32,
}

/// How a recording endpoint writes what it receives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogFormat {
    /// NMEA 0183 sentences, one per line; other bytes are left out.
    #[default]
    Nmea0183,
    /// Every byte as received.
    Raw,
}

/// When a recording endpoint starts its next file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogRotation {
    /// At local midnight.
    #[default]
    Daily,
    /// At the start of each local hour.
    Hourly,
    /// Only when the file reaches its size limit, or the connection starts.
    Never,
}

/// What a recording endpoint records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogDirection {
    /// What the connection's routing sends it, as to any other endpoint
    /// (in a split: what the master sends).
    #[default]
    Received,
    /// Everything any endpoint of the connection sends, each line marked RX
    /// (from the master, such as the device) or TX (from another endpoint,
    /// such as a program) and with the endpoint it came from.
    Both,
}

/// Discussion #28: records everything a connection sends to it into files,
/// for as long as the connection runs, such as a GPS's NMEA for a logbook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogSettings {
    /// Absolute folder the files go to.
    pub folder: String,
    /// Start of each file name; the local date and time follow it.
    pub prefix: String,
    #[serde(default)]
    pub format: LogFormat,
    #[serde(default)]
    pub direction: LogDirection,
    /// NMEA 0183: each sentence starts with its UTC time and a tab.
    #[serde(default)]
    pub timestamp: bool,
    #[serde(default)]
    pub rotation: LogRotation,
    /// A new file starts before one grows past this many MB (1 MB = 1,000,000
    /// bytes); 0 means no limit.
    #[serde(default)]
    pub max_file_mb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UdpSettings {
    pub bind: String,
    pub destination: String,
    pub receive: bool,
    pub framing: UdpFraming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UdpFraming {
    Raw,
    Nmea0183,
}

/// The RTS and DTR output lines: a program's as it sets them on a virtual
/// port, or a serial port's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ControlLines {
    pub rts: bool,
    pub dtr: bool,
}

impl ControlLines {
    pub const OFF: Self = Self {
        rts: false,
        dtr: false,
    };
}

/// How the lines of the program on a virtual port drive the RTS and DTR of
/// the serial ports that virtual port sends data to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LinePassing {
    /// The serial port's RTS follows the program's RTS.
    pub rts: bool,
    /// The serial port's DTR follows the program's DTR.
    pub dtr: bool,
    /// Issue #29: the serial port's RTS follows the program's DTR, not its
    /// RTS. Windows reports every DTR change at once, but an RTS change only
    /// with the next DTR or settings change, too late to key a radio whose
    /// interface needs RTS. Separate from `rts`, so that versions without it
    /// pass nothing on instead of the program's RTS.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub rts_from_dtr: bool,
    /// The serial port's RTS, if driven, is on while the program's line is
    /// off, also while no program has the virtual port open.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub invert_rts: bool,
    /// The same for the serial port's DTR.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub invert_dtr: bool,
}

impl LinePassing {
    pub const NONE: Self = Self {
        rts: false,
        dtr: false,
        rts_from_dtr: false,
        invert_rts: false,
        invert_dtr: false,
    };

    pub fn is_none(&self) -> bool {
        *self == Self::NONE
    }
}

/// Something a hub can read bytes from and write bytes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum EndpointSpec {
    /// A real serial device: built-in, USB or Bluetooth.
    Serial {
        port: String,
        #[serde(default)]
        settings: SerialSettings,
    },
    /// A SerialLoom virtual port. The hub talks to its control side, while
    /// other programs open `port` (e.g. COM20) as a normal serial port.
    Virtual {
        port: String,
        /// The program's control lines that reach the serial ports this
        /// endpoint sends to, for example RTS keying a radio's PTT. Off by
        /// default: many programs raise RTS and DTR as they open a port.
        #[serde(default, skip_serializing_if = "LinePassing::is_none")]
        lines: LinePassing,
    },
    /// Listen for one TCP client (the newest client replaces older ones).
    TcpServer {
        bind: String,
    },
    /// Connect to a remote TCP server and reconnect when the link drops.
    TcpClient {
        address: String,
    },
    Udp {
        settings: UdpSettings,
    },
    Replay {
        settings: ReplaySettings,
    },
    /// Records what it receives into files; sends nothing.
    Log {
        settings: LogSettings,
    },
}

impl EndpointSpec {
    pub fn label(&self) -> String {
        match self {
            EndpointSpec::Serial { port, .. } | EndpointSpec::Virtual { port, .. } => port.clone(),
            EndpointSpec::TcpServer { bind } => format!("tcp://{bind} (listen)"),
            EndpointSpec::TcpClient { address } => format!("tcp://{address}"),
            EndpointSpec::Udp { settings } => {
                let address = if settings.receive {
                    &settings.bind
                } else {
                    &settings.destination
                };
                format!("udp://{address}")
            }
            EndpointSpec::Replay { settings } => match settings.format {
                ReplayFormat::Gps0183 => "NMEA 0183 simulator".into(),
                ReplayFormat::Gps2000 => "NMEA 2000 simulator".into(),
                _ => settings.path.clone(),
            },
            EndpointSpec::Log { settings } => {
                let folder = settings.folder.trim_end_matches(['\\', '/']);
                format!("{folder}{}{}_…", std::path::MAIN_SEPARATOR, settings.prefix)
            }
        }
    }

    /// COM port name this endpoint occupies, real or virtual.
    pub fn port_name(&self) -> Option<&str> {
        match self {
            EndpointSpec::Serial { port, .. } | EndpointSpec::Virtual { port, .. } => Some(port),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubEndpoint {
    pub spec: EndpointSpec,
    /// True when this hub created the virtual port and may remove it with itself.
    #[serde(default)]
    pub created: bool,
}

/// How a hub routes data. Endpoint index 0 is the "master".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HubKind {
    /// One source port shared by several virtual ports.
    /// master -> every member, any member -> master.
    Split,
    /// Several ports merged into one virtual port (master).
    /// Same routing as `Split`; only the direction of intent differs.
    Join,
    /// Exactly two endpoints wired together. Two virtual ports bridged
    /// together form a classic null-modem pair.
    Bridge,
    /// Every endpoint hears every other endpoint.
    Bus,
}

impl HubKind {
    pub fn is_broadcast(self) -> bool {
        matches!(self, HubKind::Bus)
    }
}

/// Indices that receive data read from endpoint `src`.
pub fn route_targets(kind: HubKind, count: usize, src: usize) -> Vec<usize> {
    if kind.is_broadcast() {
        (0..count).filter(|&i| i != src).collect()
    } else if src == 0 {
        (1..count).collect()
    } else {
        vec![0]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubSpec {
    pub id: String,
    pub name: String,
    pub kind: HubKind,
    pub master: HubEndpoint,
    pub members: Vec<HubEndpoint>,
    #[serde(default)]
    pub autostart: bool,
}

impl HubSpec {
    /// Master first, then members, matching the indices used in stats.
    pub fn endpoints(&self) -> impl Iterator<Item = &HubEndpoint> {
        std::iter::once(&self.master).chain(self.members.iter())
    }

    pub fn endpoint_count(&self) -> usize {
        1 + self.members.len()
    }

    /// Virtual ports this hub created.
    pub fn created_ports(&self) -> Vec<String> {
        self.endpoints()
            .filter(|e| e.created)
            .filter_map(|e| e.spec.port_name().map(str::to_string))
            .collect()
    }
}

/// What the UI asks for. `NewVirtual` makes the engine create a virtual port first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum EndpointRequest {
    Serial {
        port: String,
        #[serde(default)]
        settings: SerialSettings,
    },
    /// An existing SerialLoom virtual port.
    Virtual {
        port: String,
        #[serde(default)]
        lines: LinePassing,
    },
    TcpServer {
        bind: String,
    },
    TcpClient {
        address: String,
    },
    Udp {
        settings: UdpSettings,
    },
    Replay {
        settings: ReplaySettings,
    },
    Log {
        settings: LogSettings,
    },
    NewVirtual {
        /// `COM20`, or `COM#` to pick the next free number.
        name: String,
        #[serde(default)]
        lines: LinePassing,
    },
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateHubRequest {
    pub name: String,
    pub kind: HubKind,
    pub master: EndpointRequest,
    pub members: Vec<EndpointRequest>,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default = "yes")]
    pub start: bool,
}

// ---------------------------------------------------------------------------
// Runtime status
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointStatus {
    /// Bytes read from this endpoint.
    pub rx_bytes: u64,
    /// Bytes written to this endpoint.
    pub tx_bytes: u64,
    /// Bytes that could not be delivered to this endpoint.
    pub dropped_bytes: u64,
    pub connected: bool,
    /// For virtual ports: whether a program has the COM side open.
    #[serde(default)]
    pub peer_open: bool,
    pub last_error: Option<String>,
    /// Why data for this endpoint is being dropped right now, for example
    /// because the program on a virtual port is not reading. Clears once
    /// data flows again; `dropped_bytes` keeps the count.
    #[serde(default)]
    pub warning: Option<String>,
    /// For virtual ports: the line settings the program on the COM side chose.
    #[serde(default)]
    pub line: Option<LineStatus>,
    /// For recording endpoints: the file being written now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// Line settings a program set on a virtual port (with `SetCommState` or
/// its terminal's settings dialog).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineStatus {
    pub baud_rate: u32,
    /// Short form such as `8N1`.
    pub framing: String,
    pub dtr: bool,
    pub rts: bool,
}

impl LineStatus {
    /// Builds the status from the raw values a driver reports: parity
    /// 0-4 (none, odd, even, mark, space), stop bits 0-2 (1, 1.5, 2).
    pub fn from_raw(baud_rate: u32, data_bits: u8, parity: u8, stop_bits: u8, dtr: bool, rts: bool) -> Self {
        let p = match parity {
            1 => 'O',
            2 => 'E',
            3 => 'M',
            4 => 'S',
            _ => 'N',
        };
        let s = match stop_bits {
            1 => "1.5",
            2 => "2",
            _ => "1",
        };
        Self {
            baud_rate,
            framing: format!("{data_bits}{p}{s}"),
            dtr,
            rts,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStatus {
    pub id: String,
    pub running: bool,
    pub endpoints: Vec<EndpointStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubView {
    pub spec: HubSpec,
    pub status: HubStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorRecord {
    pub seq: u64,
    pub timestamp_ms: u64,
    /// Endpoint index the bytes were read from.
    pub source: usize,
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Ports and drivers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PortKind {
    Usb,
    Pci,
    Bluetooth,
    Virtual,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortInfo {
    pub name: String,
    pub kind: PortKind,
    pub description: Option<String>,
    pub manufacturer: Option<String>,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub serial_number: Option<String>,
    /// Hub that opens this port (a real port, or the control side of a virtual one).
    pub in_use_by: Option<String>,
    /// False when the driver knows the port but the OS does not list it yet.
    pub present: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VirtualPortState {
    /// Driver loaded; programs can open the port.
    Ready,
    /// Windows reports a problem (see `problem`).
    Problem,
    /// Device exists but has not started.
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualPortInfo {
    /// Device instance ID, e.g. `ROOT\PORTS\0003`.
    pub id: String,
    /// COM name, e.g. `COM20`.
    pub name: String,
    pub state: VirtualPortState,
    pub problem: Option<String>,
    /// Windows device problem code (e.g. 10 = failed to start).
    #[serde(default)]
    pub problem_code: Option<u32>,
    /// NTSTATUS behind the problem, e.g. `0xC0000034`.
    #[serde(default)]
    pub problem_status: Option<String>,
    /// What the driver recorded while starting (`SerialLoomStartup`).
    #[serde(default)]
    pub driver_report: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverInfo {
    pub id: String,
    pub name: String,
    /// Ports can be created and carry data.
    pub available: bool,
    /// The driver package exists next to the app and can be installed.
    pub installable: bool,
    pub location: Option<String>,
    pub message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_status_framing() {
        assert_eq!(LineStatus::from_raw(9600, 8, 0, 0, true, false).framing, "8N1");
        assert_eq!(
            LineStatus::from_raw(115_200, 7, 2, 2, false, false).framing,
            "7E2"
        );
        assert_eq!(LineStatus::from_raw(300, 5, 1, 1, false, true).framing, "5O1.5");
    }

    #[test]
    fn star_routing() {
        assert_eq!(route_targets(HubKind::Split, 4, 0), vec![1, 2, 3]);
        assert_eq!(route_targets(HubKind::Split, 4, 2), vec![0]);
        assert_eq!(route_targets(HubKind::Bridge, 2, 1), vec![0]);
    }

    #[test]
    fn bus_routing() {
        assert_eq!(route_targets(HubKind::Bus, 3, 1), vec![0, 2]);
    }

    #[test]
    fn settings_summary() {
        assert_eq!(SerialSettings::default().summary(), "115200 8N1");
    }

    #[test]
    fn endpoint_json_shape() {
        let req: EndpointRequest = serde_json::from_str(r#"{"kind":"newVirtual","name":"COM#"}"#).unwrap();
        assert!(matches!(req, EndpointRequest::NewVirtual { .. }));
        let spec = EndpointSpec::Virtual {
            port: "COM20".into(),
            lines: LinePassing::NONE,
        };
        assert_eq!(
            serde_json::to_string(&spec).unwrap(),
            r#"{"kind":"virtual","port":"COM20"}"#
        );
    }

    /// Issue #26: control lines are saved only when passed on, so saved
    /// topologies and older versions keep reading each other's files.
    #[test]
    fn control_lines_json_shape() {
        let spec: EndpointSpec = serde_json::from_str(r#"{"kind":"virtual","port":"COM20"}"#).unwrap();
        assert_eq!(
            spec,
            EndpointSpec::Virtual {
                port: "COM20".into(),
                lines: LinePassing::NONE
            }
        );
        let spec = EndpointSpec::Virtual {
            port: "COM20".into(),
            lines: LinePassing {
                rts: true,
                ..LinePassing::NONE
            },
        };
        let json = serde_json::to_string(&spec).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"virtual","port":"COM20","lines":{"rts":true,"dtr":false}}"#
        );
        assert_eq!(serde_json::from_str::<EndpointSpec>(&json).unwrap(), spec);

        let req: EndpointRequest =
            serde_json::from_str(r#"{"kind":"newVirtual","name":"COM#","lines":{"dtr":true}}"#).unwrap();
        assert_eq!(
            req,
            EndpointRequest::NewVirtual {
                name: "COM#".into(),
                lines: LinePassing {
                    dtr: true,
                    ..LinePassing::NONE
                }
            }
        );

        // Issue #29. `rts` stays false: 0.5.1 ignores the new fields, and
        // must not pass the program's RTS on instead.
        let spec = EndpointSpec::Virtual {
            port: "COM20".into(),
            lines: LinePassing {
                rts_from_dtr: true,
                invert_rts: true,
                ..LinePassing::NONE
            },
        };
        let json = serde_json::to_string(&spec).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"virtual","port":"COM20","lines":{"rts":false,"dtr":false,"rtsFromDtr":true,"invertRts":true}}"#
        );
        assert_eq!(serde_json::from_str::<EndpointSpec>(&json).unwrap(), spec);
    }
}
