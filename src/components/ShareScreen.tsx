import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useState } from "react";

import { ScreenShareView, type Quality } from "./ScreenShareView";

type Monitor = { id: string; label: string };

const QUALITIES: { value: Quality; label: string }[] = [
  { value: "720p30", label: "720p · 30 fps (2,5 Mbps)" },
  { value: "720p60", label: "720p · 60 fps (5,0 Mbps)" },
  { value: "1080p30", label: "1080p · 30 fps (5,6 Mbps)" },
  { value: "1080p60", label: "1080p · 60 fps (9,0 Mbps)" },
];

const getAvailableMonitors = () => invoke<Monitor[]>("available_monitors");

export default function ShareScreen() {
  const [availableMonitors, setAvailableMonitors] = useState<Monitor[]>([]);
  const [monitorError, setMonitorError] = useState<string | null>(null);

  const [monitorId, setMonitorId] = useState("");
  const [quality, setQuality] = useState<Quality>("1080p60");

  // null = não está transmitindo
  const [activeSession, setActiveSession] = useState<{
    monitorId: number;
    quality: Quality;
  } | null>(null);

  const loadMonitors = useCallback(() => {
    setMonitorError(null);
    getAvailableMonitors()
      .then((list) => {
        setAvailableMonitors(list);
        setMonitorId((prev) =>
          list.some((m) => m.id === prev) ? prev : (list[0]?.id ?? ""),
        );
      })
      .catch((err) => {
        console.error(err);
        setMonitorError(String(err));
      });
  }, []);

  useEffect(() => {
    loadMonitors();
  }, [loadMonitors]);

  function handleStart() {
    if (!monitorId) return;
    setActiveSession({ monitorId: Number(monitorId), quality });
  }

  return (
    <main className="flex min-h-screen w-full flex-col gap-3.5 bg-zinc-50 p-5 text-zinc-900">
      <div className="flex items-center justify-between">
        <h1 className="m-0 text-base font-semibold">Compartilhar tela</h1>
        <button
          type="button"
          onClick={loadMonitors}
          className="rounded-md border border-zinc-300 bg-white px-2.5 py-1 text-xs font-medium text-zinc-700 transition-colors hover:bg-zinc-100"
        >
          Atualizar monitores
        </button>
      </div>

      <label htmlFor="monitor" className="text-xs font-semibold text-zinc-500">
        Monitor
      </label>
      <select
        id="monitor"
        value={monitorId}
        onChange={(event) => setMonitorId(event.target.value)}
        className="w-full rounded-lg border border-zinc-300 bg-white px-2.5 py-2 text-sm"
      >
        {availableMonitors.map((monitor) => (
          <option key={monitor.id} value={monitor.id}>
            {monitor.label}
          </option>
        ))}
      </select>

      {monitorError && (
        <p className="rounded-lg bg-red-50 px-3 py-2 text-xs text-red-700">
          Erro ao listar monitores: {monitorError}
        </p>
      )}

      <fieldset className="m-0 border-0 p-0">
        <legend className="text-xs font-semibold text-zinc-500">
          Qualidade
        </legend>
        {QUALITIES.map((option) => (
          <label
            key={option.value}
            className="flex items-center gap-2 py-1 text-sm"
          >
            <input
              type="radio"
              name="quality"
              value={option.value}
              checked={quality === option.value}
              onChange={() => setQuality(option.value)}
              className="accent-blue-600"
            />
            {option.label}
          </label>
        ))}
      </fieldset>

      <button
        type="button"
        onClick={handleStart}
        disabled={!monitorId}
        className="mt-1.5 w-full rounded-lg bg-blue-600 px-3 py-2.5 font-semibold text-white transition-colors hover:bg-blue-700 disabled:cursor-not-allowed disabled:bg-zinc-400"
      >
        ▶ Iniciar
      </button>

      {activeSession !== null && (
        <div className="fixed inset-0 z-50 flex flex-col bg-black">
          <ScreenShareView
            monitorId={activeSession.monitorId}
            quality={activeSession.quality}
          />

          <div className="absolute bottom-4 left-1/2 flex -translate-x-1/2 items-center gap-3 rounded-full bg-zinc-900/80 px-3 py-2 backdrop-blur">
            <span className="text-xs text-zinc-300">
              Compartilhando ({activeSession.quality})…
            </span>
            <button
              type="button"
              onClick={() => setActiveSession(null)}
              className="rounded-full bg-red-600 px-3 py-1.5 text-sm font-semibold text-white transition-colors hover:bg-red-700"
            >
              ■ Parar
            </button>
          </div>
        </div>
      )}
    </main>
  );
}
