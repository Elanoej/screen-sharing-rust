import { Channel, invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import { codecFromAvcC } from "../utils/codec";

export type Quality = "720p30" | "720p60" | "1080p30" | "1080p60";

type Props = {
  monitorId: number;
  quality: Quality;
};

type StreamTelemetry = {
  fps: number;
  bitrate_kbps: number;
  width: number;
  height: number;
  encoder: string;
  capture: string;
  proc_p50_ms: number;
  drop: number;
};

// Primeiro byte de cada mensagem vinda do Rust (ver src-tauri/src/packager.rs):
// 0 = delta, 1 = keyframe, 2 = config (avcC), 3 = telemetry JSON.
const KIND_DELTA = 0;
const KIND_KEY = 1;
const KIND_CONFIG = 2;
const KIND_STATS = 3;

const KEYFRAME_REQUEST_COOLDOWN_MS = 250;

export const ScreenShareView = ({ monitorId, quality }: Props) => {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const [hasFrame, setHasFrame] = useState(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [stats, setStats] = useState<StreamTelemetry | null>(null);

  useEffect(() => {
    const canvas = canvasRef.current!;
    const ctx = canvas.getContext("2d", {
      alpha: false,
      desynchronized: true,
    })!;
    let canceled = false;

    setHasFrame(false);
    setErrorMessage(null);
    setStats(null);

    let pendingFrame: VideoFrame | null = null;
    let rafId = 0;
    let hasShownFirstFrame = false;

    const renderLoop = () => {
      if (canceled) return;

      const frame = pendingFrame;
      if (frame) {
        pendingFrame = null;
        if (
          canvas.width !== frame.displayWidth ||
          canvas.height !== frame.displayHeight
        ) {
          canvas.width = frame.displayWidth;
          canvas.height = frame.displayHeight;
        }
        ctx.drawImage(frame, 0, 0);
        frame.close();
        if (!hasShownFirstFrame) {
          hasShownFirstFrame = true;
          setHasFrame(true);
        }
      }

      rafId = requestAnimationFrame(renderLoop);
    };
    rafId = requestAnimationFrame(renderLoop);

    const t0 = performance.now();
    const textDecoder = new TextDecoder();

    let gotKey = false;
    let configuring = false;
    let lastKeyframeRequestAt = 0;
    let lastConfig: { codec: string; description: Uint8Array } | null = null;
    let queuedChunks: { isKey: boolean; payload: Uint8Array }[] = [];

    const requestKeyframe = () => {
      if (canceled) return;
      const now = performance.now();
      if (now - lastKeyframeRequestAt < KEYFRAME_REQUEST_COOLDOWN_MS) return;
      lastKeyframeRequestAt = now;
      invoke("request_keyframe").catch((e) =>
        console.warn("[share] request_keyframe falhou:", e),
      );
    };

    const createDecoder = (): VideoDecoder =>
      new VideoDecoder({
        output: (frame) => {
          if (canceled) {
            frame.close();
            return;
          }
          // Mantém apenas o frame mais recente para o próximo vsync (rAF).
          if (pendingFrame) {
            pendingFrame.close();
          }
          pendingFrame = frame;
        },
        error: (e) => {
          console.error("[share] decoder error:", e);
          if (canceled) return;
          gotKey = false;
          queuedChunks = [];
          try {
            if (decoder.state !== "closed") decoder.close();
          } catch {
            // ignora erro ao fechar decoder já corrompido
          }
          decoder = createDecoder();
          if (lastConfig) {
            void configureDecoder(lastConfig.codec, lastConfig.description);
            requestKeyframe();
          }
        },
      });

    let decoder = createDecoder();

    const decodePayload = (isKey: boolean, payload: Uint8Array) => {
      if (decoder.state !== "configured") return;
      if (!gotKey && !isKey) return;

      // Backpressure: fila grande = decoder atrasado, descarta delta e pede IDR imediato.
      if (decoder.decodeQueueSize > 3 && !isKey) {
        gotKey = false;
        requestKeyframe();
        return;
      }

      try {
        decoder.decode(
          new EncodedVideoChunk({
            type: isKey ? "key" : "delta",
            timestamp: Math.round((performance.now() - t0) * 1000),
            data: payload,
          }),
        );
        if (isKey) {
          gotKey = true;
        }
      } catch (e) {
        console.error("[share] decode falhou:", e);
        gotKey = false;
        requestKeyframe();
      }
    };

    const configureDecoder = async (codec: string, description: Uint8Array) => {
      configuring = true;
      // Copia defensiva porque `description` pode ser um subarray do buffer do canal.
      const descCopy = new Uint8Array(description);
      lastConfig = { codec, description: descCopy };

      let hardwareAcceleration: HardwareAcceleration = "no-preference";
      try {
        const hwProbe = await VideoDecoder.isConfigSupported({
          codec,
          description: descCopy,
          optimizeForLatency: true,
          hardwareAcceleration: "prefer-hardware",
        });
        if (hwProbe.supported) {
          hardwareAcceleration = "prefer-hardware";
        }
      } catch {
        // fallback para no-preference
      }

      if (canceled) return;

      try {
        if (decoder.state === "closed") {
          decoder = createDecoder();
        }
        decoder.configure({
          codec,
          description: descCopy,
          optimizeForLatency: true,
          hardwareAcceleration,
        });
        console.log(
          "[share] decoder configurado:",
          codec,
          `(${descCopy.length} bytes avcC, accel=${hardwareAcceleration})`,
        );
      } catch (e) {
        console.error("[share] configure falhou:", codec, e);
        configuring = false;
        queuedChunks = [];
        return;
      }

      configuring = false;
      const pending = queuedChunks;
      queuedChunks = [];
      for (const item of pending) {
        decodePayload(item.isKey, item.payload);
      }
    };

    const channel = new Channel<ArrayBuffer>();
    channel.onmessage = (buf) => {
      if (canceled) return;

      const data = new Uint8Array(buf);
      if (data.length === 0) return;
      const kind = data[0];

      if (kind === KIND_STATS) {
        try {
          const parsed = JSON.parse(
            textDecoder.decode(data.subarray(1)),
          ) as StreamTelemetry;
          setStats(parsed);
        } catch {
          // ignora telemetria malformada
        }
        return;
      }

      // WebKitGTK (GStreamer) e WebView2 aceitam H.264 em AVCC com `avcC` em `description`.
      if (kind === KIND_CONFIG) {
        const description = data.subarray(1);
        const codec = codecFromAvcC(description);
        if (!codec) {
          console.error("[share] avcC inválido:", description);
          return;
        }
        gotKey = false;
        queuedChunks = [];
        void configureDecoder(codec, description);
        return;
      }

      if (kind !== KIND_KEY && kind !== KIND_DELTA) return;

      const isKey = kind === KIND_KEY;
      const payload = data.subarray(1);

      if (configuring) {
        // Guarda os primeiros frames (inclusive o IDR inicial) enquanto `isConfigSupported` resolve.
        if (isKey) {
          queuedChunks = [{ isKey: true, payload: new Uint8Array(payload) }];
        } else if (queuedChunks.length > 0 && queuedChunks.length < 4) {
          queuedChunks.push({ isKey: false, payload: new Uint8Array(payload) });
        }
        return;
      }

      decodePayload(isKey, payload);
    };

    // precisa ficar fora do onmessage: o canal só recebe depois que o Rust começa a enviar
    invoke("start_share", {
      config: { monitor_id: monitorId, quality },
      onChunk: channel,
    }).catch((e) => {
      console.error("[share] start_share falhou:", e);
      if (!canceled) {
        setErrorMessage(String(e));
      }
    });

    return () => {
      canceled = true;
      cancelAnimationFrame(rafId);
      if (pendingFrame) {
        pendingFrame.close();
        pendingFrame = null;
      }
      invoke("stop_share").catch((e) =>
        console.error("[share] stop_share falhou:", e),
      );
      if (decoder.state !== "closed") decoder.close();
    };
  }, [monitorId, quality]);

  return (
    <div className="relative flex min-h-0 flex-1 items-center justify-center">
      <canvas className="max-h-full max-w-full bg-black" ref={canvasRef} />

      {stats && (
        <div className="pointer-events-none absolute top-3 left-3 rounded-lg bg-zinc-900/80 px-2.5 py-1.5 font-mono text-[11px] text-zinc-200 backdrop-blur">
          {stats.width}×{stats.height} · {stats.fps.toFixed(1)} fps ·{" "}
          {(stats.bitrate_kbps / 1000).toFixed(1)} Mbps · {stats.encoder} ·{" "}
          {stats.capture} · {stats.proc_p50_ms.toFixed(1)} ms
        </div>
      )}

      {errorMessage && (
        <div className="absolute inset-0 grid place-items-center bg-black/80 p-6">
          <div className="max-w-md rounded-xl border border-red-500/40 bg-zinc-900 p-4 text-sm text-red-200">
            <p className="m-0 font-semibold text-red-400">
              Falha ao iniciar transmissão
            </p>
            <p className="mt-1.5 mb-0 break-words text-xs text-zinc-300">
              {errorMessage}
            </p>
          </div>
        </div>
      )}

      {!hasFrame && !errorMessage && (
        <p className="absolute inset-0 grid place-items-center text-sm text-zinc-400">
          Conectando…
        </p>
      )}
    </div>
  );
};
