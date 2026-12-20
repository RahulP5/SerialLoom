// Mirrors crates/serialloom-core/src/model.rs and config.rs.

export type Parity = "none" | "odd" | "even";
export type StopBits = "one" | "two";
export type FlowControl = "none" | "software" | "hardware";

export interface SerialSettings {
  baudRate: number;
  dataBits: number;
  parity: Parity;
  stopBits: StopBits;
  flowControl: FlowControl;
}

export const FILE_FORMATS = ["file", "nmea0183", "nmea2000"] as const;
export const SOURCE_FORMATS = ["file", "gps0183", "gps2000"] as const;
export const REPLAY_FORMATS = [...FILE_FORMATS, "gps0183", "gps2000"] as const;
export type SourceFormat = typeof SOURCE_FORMATS[number];
export const isGps = (format: ReplayFormat) => format === "gps0183" || format === "gps2000";

/** NMEA 0183 sentences the GPS simulator can send, in the order it sends them. */
export const NMEA_SENTENCES = ["RMC", "GGA", "GLL", "GSA", "GSV", "VTG", "ZDA", "HDT"] as const;
export type NmeaSentence = typeof NMEA_SENTENCES[number];
export const GPS_FIXES = ["gps", "dgps", "rtk", "float", "estimated", "none"] as const;
export type GpsFix = typeof GPS_FIXES[number];

/** A GPS simulator's settings; numbers are text, as typed, and checked by SerialLoom. */
export interface GpsSettings {
  latitude: string;
  longitude: string;
  /** True course, degrees. */
  course: string;
  /** Knots. */
  speed: string;
  motion: "fixed" | "moving";
  /** Metres above mean sea level. */
  altitude: string;
  fix: GpsFix;
  satellites: string;
  hdop: string;
  vdop: string;
  pdop: string;
  /** Magnetic variation, degrees, east positive; empty when unknown. */
  variation: string;
  /** Random position error, metres. */
  noise: string;
  talker: "GP" | "GN";
  sentences: NmeaSentence[];
}

export const DEFAULT_GPS: GpsSettings = {
  latitude: "48.8584", longitude: "2.2945", course: "90", speed: "5", motion: "moving",
  altitude: "35", fix: "gps", satellites: "8", hdop: "1.0", vdop: "1.5", pdop: "1.8",
  variation: "", noise: "0", talker: "GP", sentences: ["RMC", "GGA", "VTG"],
};

/** Fills in fields that settings saved before they existed do not have. */
export const withGpsDefaults = (gps?: Partial<GpsSettings>): GpsSettings => ({ ...DEFAULT_GPS, ...gps });
export type ReplayFormat = typeof REPLAY_FORMATS[number];

export interface ReplaySettings {
  path: string;
  format: ReplayFormat;
  gps?: GpsSettings;
  repeat: boolean;
  timestamped: boolean;
  bytesPerSecond: number;
  cycleMs: number;
  linesPerCycle: number;
}

export type LogFormat = "nmea0183" | "raw";
export type LogRotation = "daily" | "hourly" | "never";
/** `both`: every endpoint's data, marked RX (from the master) or TX (from another endpoint). */
export type LogDirection = "received" | "both";

/** Discussion #28: records what a connection sends it into files, as long as it runs. */
export interface LogSettings {
  /** Absolute folder. */
  folder: string;
  /** Start of each file name; the local date and time follow it. */
  prefix: string;
  format: LogFormat;
  direction: LogDirection;
  /** NMEA 0183: each sentence starts with its UTC time and a tab. */
  timestamp: boolean;
  rotation: LogRotation;
  /** A new file starts before one grows past this (1 MB = 1,000,000 bytes); 0: no limit. */
  maxFileMb: number;
}

export const MAX_LOG_FILE_MB = 100_000;

export interface UdpSettings {
  bind: string;
  destination: string;
  receive: boolean;
  framing: "raw" | "nmea0183";
}

/** How the RTS and DTR of a virtual port's program drive those of the serial ports it sends to. */
export interface LinePassing {
  rts: boolean;
  dtr: boolean;
  /** The serial port's RTS follows the program's DTR, not its RTS. */
  rtsFromDtr?: boolean;
  /** The serial port's line is on while the program's is off. */
  invertRts?: boolean;
  invertDtr?: boolean;
}

export const NO_LINES: LinePassing = { rts: false, dtr: false };

export type EndpointSpec =
  | { kind: "serial"; port: string; settings: SerialSettings }
  /** `lines`: how the program's control lines reach the serial ports this port sends to (absent: not at all). */
  | { kind: "virtual"; port: string; lines?: LinePassing }
  | { kind: "tcpServer"; bind: string }
  | { kind: "tcpClient"; address: string }
  | { kind: "udp"; settings: UdpSettings }
  | { kind: "replay"; settings: ReplaySettings }
  | { kind: "log"; settings: LogSettings };

export type EndpointRequest = EndpointSpec | { kind: "newVirtual"; name: string; lines?: LinePassing };

export interface HubEndpoint {
  spec: EndpointSpec;
  /** True when the hub created this virtual port. */
  created: boolean;
}

export type HubKind = "split" | "join" | "bridge" | "bus";

export interface HubSpec {
  id: string;
  name: string;
  kind: HubKind;
  master: HubEndpoint;
  members: HubEndpoint[];
  autostart: boolean;
}

export interface EndpointStatus {
  rxBytes: number;
  txBytes: number;
  droppedBytes: number;
  connected: boolean;
  /** Virtual ports: a program has the COM side open. */
  peerOpen: boolean;
  lastError: string | null;
  /** Data for this endpoint is being dropped right now (e.g. its program is not reading). Clears once data flows again. */
  warning?: string | null;
  /** Virtual ports: the line settings the program chose (null while no program has the port open). */
  line?: LineStatus | null;
  /** Recording endpoints: the file being written now. */
  file?: string | null;
}

export interface LineStatus {
  baudRate: number;
  /** Data bits, parity, stop bits, e.g. "8N1". */
  framing: string;
  dtr: boolean;
  rts: boolean;
}

export interface HubStatus {
  id: string;
  running: boolean;
  endpoints: EndpointStatus[];
}

export interface HubView {
  spec: HubSpec;
  status: HubStatus;
}

export interface CreateHubRequest {
  name: string;
  kind: HubKind;
  master: EndpointRequest;
  members: EndpointRequest[];
  autostart: boolean;
  start: boolean;
}

export interface MonitorRecord {
  seq: number;
  timestampMs: number;
  source: number;
  data: number[];
}

export type PortKind = "usb" | "pci" | "bluetooth" | "virtual" | "unknown";

export interface PortInfo {
  name: string;
  kind: PortKind;
  description: string | null;
  manufacturer: string | null;
  vid: number | null;
  pid: number | null;
  serialNumber: string | null;
  inUseBy: string | null;
  present: boolean;
}

export interface DriverInfo {
  id: string;
  name: string;
  available: boolean;
  installable: boolean;
  location: string | null;
  message: string | null;
}

export type VirtualPortState = "ready" | "problem" | "stopped";

export interface VirtualPortInfo {
  id: string;
  name: string;
  state: VirtualPortState;
  problem: string | null;
  problemCode: number | null;
  problemStatus: string | null;
  /** What the driver recorded while starting. */
  driverReport: string | null;
}

export type DriverKind = "usb" | "native" | "demo";

export interface AppSettings {
  driver: DriverKind;
  /** Lets other programs of this Windows user control SerialLoom (serialloom-cli, test scripts). */
  automation: boolean;
  /** Start SerialLoom in the background when the user signs in to Windows. */
  startWithWindows: boolean;
}

/** SerialLoom Helper: the service that makes port changes without a UAC prompt each time. */
export interface HelperInfo {
  supported: boolean;
  installed: boolean;
  running: boolean;
}

export interface AutomationInfo {
  running: boolean;
  pipe: string | null;
  error: string | null;
  /** Full path of serialloom-cli.exe, when installed. */
  cliPath: string | null;
}

export interface AppInfo {
  name: string;
  version: string;
  repository: string;
  platform: string;
}

export const DEFAULT_SERIAL: SerialSettings = {
  baudRate: 115200,
  dataBits: 8,
  parity: "none",
  stopBits: "one",
  flowControl: "none",
};
