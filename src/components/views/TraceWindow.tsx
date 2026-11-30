import { useEffect, useRef, useState, type PointerEvent } from "react";
import { emit } from "@tauri-apps/api/event";
import { save } from "@tauri-apps/plugin-dialog";
import { useT } from "../../i18n";
import { ascii, hex } from "../../lib/format";
import { capture, traceChanged, traceTime, type Direction, type FileFormat, type TraceOptions, type TraceRecord, type TraceStatus } from "../../lib/trace";

const columnKeys = ["trace.utc", "trace.delta", "trace.direction", "trace.bytes", "trace.preview"] as const;

function drag(event: PointerEvent<HTMLElement>, move: (x: number, y: number) => void) {
  if (event.button !== 0) return;
  event.preventDefault();
  const element = event.currentTarget;
  const { clientX, clientY, pointerId } = event;
  element.setPointerCapture(pointerId);
  const onMove = (next: globalThis.PointerEvent) => move(next.clientX - clientX, next.clientY - clientY);
  element.addEventListener("pointermove", onMove);
  element.addEventListener("lostpointercapture", () => {
    element.removeEventListener("pointermove", onMove);
  }, { once: true });
}

export function TraceWindow({ options }: { options: TraceOptions }) {
  const t = useT();
  const [direction, setDirection] = useState<Direction>("both");
  const [seconds, setSeconds] = useState(60);
  const [fileMode, setFileMode] = useState(options.fileMode);
  const [status, setStatus] = useState<TraceStatus>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [paused, setPaused] = useState<TraceRecord[] | null>(null);
  const [clearedThrough, setClearedThrough] = useState(0);
  const [selected, setSelected] = useState<TraceRecord>();
  const [nmea, setNmea] = useState(false);
  const [logTimestamp, setLogTimestamp] = useState(true);
  const [logDirection, setLogDirection] = useState(true);
  const [fileFormat, setFileFormat] = useState<FileFormat>("hex");
  const [hexMode, setHexMode] = useState(false);
  const [split, setSplit] = useState(0.52);
  const [preview, setPreview] = useState(true);
  const body = useRef<HTMLDivElement>(null);
  const table = useRef<HTMLDivElement>(null);
  const liveRecords = status?.records ?? [];
  const records = (paused ?? liveRecords).filter((record) => record.sequence > clearedThrough);
  const clearTrace = () => {
    setClearedThrough((previous) => Math.max(previous, liveRecords.at(-1)?.sequence ?? 0, records.at(-1)?.sequence ?? 0));
    if (paused) setPaused([]);
    setSelected(undefined);
  };
  const displayed = selected ?? records.at(-1);
  const engaged = status?.running || status?.pending;
  const canStart = !engaged && !busy;

  useEffect(() => {
    let active = true;
    let pending = false;
    const poll = async () => {
      if (pending) return;
      pending = true;
      try {
        const next = await capture(options, { type: "status" });
        if (active) setStatus(next);
      } catch (failure) {
        if (active) {
          setError(String(failure));

        }
      } finally {
        pending = false;
      }
    };
    const timer = window.setInterval(() => void poll(), 400);
    void poll();
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, [options]);

  useEffect(() => {
    if (!paused && !selected && table.current) {
      table.current.scrollTop = table.current.scrollHeight;
    }
  }, [records, paused, selected]);

  const update = async (start: boolean) => {
    setBusy(true);
    setError("");
    try {
      if (start) {
        const path = fileMode ? await save({
          defaultPath: `SerialLoom-${new Date().toISOString().replace(/[:.]/g, "-")}.txt`,
          filters: [{ name: "TXT", extensions: ["txt"] }],
        }) : null;
        if (fileMode && !path) return;
        setPaused(null);
        setClearedThrough(0);
        setSelected(undefined);
        const action = { type: "start", direction, seconds, path, format: fileFormat,
          preview: fileMode && preview,
          edge_id: options.edgeId,
          nmea: nmea ? { timestamp: logTimestamp, direction: logDirection } : undefined,
        } as const;
        setStatus(await capture(options, action));
      } else {
        setStatus(await capture(options, { type: "stop" }));
      }
      await emit(traceChanged, { id: options.id, index: options.index });
    } catch (failure) {
      setError(String(failure));
    } finally {
      setBusy(false);
    }
  };

  const reasons = {
    stopped: "trace.stopped", expired: "trace.expired", space: "trace.space",
    size: "trace.size", write: "trace.writeError",
  } as const;
  const delta = { rx: -1, tx: -1 };
  const resizeSplit = (next: number) => setSplit(Math.min(0.78, Math.max(0.23, next)));

  return (
    <main className="flex h-dvh flex-col gap-3 overflow-hidden bg-ink-950 p-3 text-ink-100">
      <h1 className="truncate text-xl font-semibold">{options.source} ↔ {options.target}</h1>
      <div className="flex flex-wrap items-center gap-2 border-b border-ink-700 pb-2 text-sm">
        <select className="input w-auto" aria-label={t("trace.destination")} disabled={!canStart}
          value={fileMode ? "file" : "window"} onChange={(e) => setFileMode(e.target.value === "file")}>
          <option value="window">{t("trace.interactive")}</option>
          <option value="file">{t("trace.file")}</option>
        </select>
        <select className="input w-auto max-w-64" aria-label={t("trace.direction")} disabled={!canStart}
          value={direction} onChange={(e) => setDirection(e.target.value as Direction)}>
          <option value="both">{t("trace.both")}</option>
          <option value={options.forwardRx ? "rx" : "tx"}>{options.source} → {options.target}</option>
          <option value={options.forwardRx ? "tx" : "rx"}>{options.target} → {options.source}</option>
        </select>
        <select className="input w-auto" aria-label={t("trace.duration")} value={seconds}
          disabled={!canStart} onChange={(e) => setSeconds(Number(e.target.value))}>
          {[1, 3, 5, 10].map((minutes) => <option key={minutes} value={minutes * 60}>{minutes} min</option>)}
        </select>
        {fileMode && <select className="input w-auto" aria-label={t("replay.format")} disabled={!canStart}
          value={fileFormat} onChange={(e) => setFileFormat(e.target.value as FileFormat)}>
          <option value="hex">{t("trace.hex")}</option>
          <option value="text">{t("trace.text")}</option>
          <option value="both">{t("trace.text")} + {t("trace.hex")}</option>
        </select>}
        {fileMode && (
          <label className="flex items-center gap-1.5">
            <input type="checkbox" checked={preview} disabled={!canStart}
              onChange={(e) => setPreview(e.target.checked)} />
            {t("trace.interactive")}
          </label>
        )}
        <select className="input w-auto" aria-label={t("trace.content")} disabled={!canStart}
            value={nmea ? "nmea" : "raw"} onChange={(e) => setNmea(e.target.value === "nmea")}>
            <option value="raw">{t("replay.raw")}</option>
            <option value="nmea">NMEA 0183 ($ … CRLF)</option>
        </select>
        {nmea && (
          <>
            <label className="flex items-center gap-1.5">
              <input type="checkbox" checked={logTimestamp} disabled={fileMode && !canStart}
                onChange={(e) => setLogTimestamp(e.target.checked)} />
              {t("trace.utc")}
            </label>
            <label className="flex items-center gap-1.5">
              <input type="checkbox" checked={logDirection} disabled={fileMode && !canStart}
                onChange={(e) => setLogDirection(e.target.checked)} />
              TX/RX
            </label>
          </>
        )}
        {status?.pending && <span role="status" className="text-amber-400">{t("trace.pending")}</span>}
        {status?.running && <span className="font-mono text-rose-400">● REC {traceTime(status.remainingSeconds)}</span>}
        <button className="btn-outline" disabled={busy} onClick={() => void update(!engaged)}>
          {t(engaged ? "common.stop" : "common.start")}
        </button>
        {(!status?.isFile || preview || liveRecords.length > 0) && <button className="btn-outline" onClick={() => {
          setPaused(paused ? null : records);
          if (paused) setSelected(undefined);
        }}>{t(paused ? "monitor.resume" : "monitor.pause")}</button>}
        {(!status?.isFile || preview || liveRecords.length > 0) && (
          <button className="btn-outline" onClick={clearTrace}
            disabled={!records.length && !(paused && liveRecords.some((record) => record.sequence > clearedThrough))}>
            {t("monitor.clear")}
          </button>
        )}
      </div>
      {(error || status?.reason) && <p role="status" className="text-sm text-ink-300">
        {error || (status?.reason ? t(reasons[status.reason]) : "")} {status?.detail}
      </p>}
      <div ref={body} className="grid min-h-0 flex-1" style={{ gridTemplateRows: `minmax(0, ${split}fr) 12px minmax(0, ${1 - split}fr)` }}>
        <div ref={table} className="min-h-0 overflow-auto rounded border border-ink-700">
          <table className="w-full table-auto border-collapse text-left text-sm">
            <thead className="sticky top-0 bg-ink-800">
              <tr>{columnKeys.filter((key) => (!nmea || logTimestamp || (key !== "trace.utc" && key !== "trace.delta"))
                && (!nmea || logDirection || key !== "trace.direction")).map((key) => (
                <th key={key} className={key === "trace.preview" ? "w-full p-2" : "whitespace-nowrap px-2 py-1"}>
                  {t(key)}
                </th>
              ))}</tr>
            </thead>
            <tbody>{records.map((record) => {
              const prior = delta[record.direction];
              const stamp = record.timestamp;
              const ticks = stamp.length === 26
                ? Date.parse(stamp.slice(0, 23) + "Z") * 100 + Number(stamp.slice(23, 25))
                : record.elapsedMs * 100;
              delta[record.direction] = ticks;
              return (
                <tr key={record.sequence} className={`cursor-pointer border-t border-ink-700 font-mono ${displayed?.sequence === record.sequence ? "bg-ink-700" : "hover:bg-ink-800"}`}
                  tabIndex={0} aria-selected={displayed?.sequence === record.sequence}
                  onClick={() => setSelected(record)} onKeyDown={(e) => {
                    if (e.key === "Enter") setSelected(record);
                  }}>
                  {(!nmea || logTimestamp) && <td className="whitespace-nowrap px-2 py-1">{record.timestamp.slice(11, -1)}</td>}
                  {(!nmea || logTimestamp) && <td className="whitespace-nowrap px-2 py-1">{prior < 0 ? "—" : `+${Math.round((ticks - prior) / 100)} ms`}</td>}
                  {(!nmea || logDirection) && <td className="whitespace-nowrap px-2 py-1">{record.direction.toUpperCase()}</td>}
                  <td className="whitespace-nowrap px-2 py-1">{record.bytes.length}</td>
                  <td className="w-full px-2 py-1">
                    <div className="max-w-0 min-w-full truncate">{ascii(record.bytes)}</div>
                  </td>
                </tr>
              );
            })}</tbody>
          </table>
        </div>
        <div role="separator" aria-orientation="horizontal" aria-label={t("trace.resize")} tabIndex={0}
          className="flex cursor-row-resize touch-none items-center justify-center hover:bg-ink-700"
          onPointerDown={(event) => {
            const height = body.current?.clientHeight;
            if (height) drag(event, (_, y) => resizeSplit(split + y / height));
          }}
          onKeyDown={(event) => {
            if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
            event.preventDefault();
            resizeSplit(split + (event.key === "ArrowUp" ? -0.04 : 0.04));
          }}>
          <span className="h-1 w-10 rounded bg-loom-400" />
        </div>
        <section className="flex min-h-0 flex-col rounded border border-ink-700">
          <div className="flex flex-wrap items-center gap-2 border-b border-ink-700 bg-ink-800 p-2 text-sm">
            <h2 className="mr-auto font-semibold">{t("trace.detail")}</h2>
            <button className="btn-outline" aria-pressed={!hexMode} onClick={() => setHexMode(false)}>{t("trace.text")}</button>
            <button className="btn-outline" aria-pressed={hexMode} onClick={() => setHexMode(true)}>{t("trace.hex")}</button>
            <button className="btn-outline" disabled={!displayed} onClick={() => {
              if (displayed) void navigator.clipboard.writeText(hexMode ? hex(displayed.bytes, true) : ascii(displayed.bytes))
                .catch((failure: unknown) => setError(String(failure)));
            }}>{t("trace.copy")}</button>
          </div>
          <pre className="min-h-0 flex-1 overflow-auto whitespace-pre-wrap break-all p-3 font-mono text-sm">
            {displayed ? (hexMode ? hex(displayed.bytes, true) : ascii(displayed.bytes)) : ""}
          </pre>
        </section>
      </div>
      <footer className="text-xs text-ink-300">
        {t(status?.isFile ? "trace.file" : "trace.memory")}
        {!!status?.dropped && ` · ${t("trace.dropped")} ${status.dropped}`}
      </footer>
    </main>
  );
}
