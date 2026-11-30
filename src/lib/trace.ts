import { invoke } from "@tauri-apps/api/core";
import type { TraceLink } from "../components/graph";

export type FileFormat = "text" | "hex" | "both";
export type Direction = "rx" | "tx" | "both";
export type TraceOptions = TraceLink & { fileMode: boolean; edgeId?: string };

/** Columns kept with each sentence of an NMEA 0183 capture. */
export interface NmeaExport {
  timestamp: boolean;
  direction: boolean;
}

export interface TraceRecord {
  sequence: number;
  timestamp: string;
  elapsedMs: number;
  direction: Exclude<Direction, "both">;
  bytes: number[];
}

export interface TraceStatus {
  running: boolean;
  pending: boolean;
  isFile: boolean;
  /** What the capture was started with; direction is null when there is none. */
  direction: Direction | null;
  seconds: number;
  format: FileFormat;
  nmea: NmeaExport | null;
  /** A file capture that also fills the trace window. */
  preview: boolean;
  /** Topology edge the capture was started from. */
  edgeId?: string | null;
  remainingSeconds: number;
  dropped: number;
  /** Bytes an NMEA 0183 capture left out because they were not part of a sentence. */
  discarded: number;
  reason?: "stopped" | "expired" | "space" | "size" | "write";
  detail?: string;
  records: TraceRecord[];
}

type TraceAction = { type: "status" | "summary" | "stop" } |
  { type: "start"; direction: Direction; seconds: number; path: string | null; format: FileFormat;
    preview: boolean; edge_id?: string; nmea?: NmeaExport };

export const traceChanged = "serialloom://trace-changed";
/** Sent to an open trace window when it is opened again, maybe from another edge. */
export const traceOptions = "serialloom://trace-options";

export function capture(link: Pick<TraceLink, "id" | "index">, action: TraceAction) {
  return invoke<TraceStatus>("capture_link", { id: link.id, index: link.index, action });
}

export function openTrace(link: TraceLink, fileMode: boolean, edgeId: string) {
  return invoke("open_trace_window", { ...link, fileMode, edgeId });
}

export function traceTime(seconds: number) {
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

