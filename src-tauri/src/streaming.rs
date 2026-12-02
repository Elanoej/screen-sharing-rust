use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use tauri::ipc::{Channel, InvokeResponseBody};

use crate::{
    bitstream,
    capture::{self, CaptureSession, CapturedFrame, FramePool},
    conversions,
    encoder::{self, EncoderConfig, VideoEncoder},
    packager::{Packager, Packet},
};

/// Presets de qualidade validados (resolução máxima, fps alvo, bitrate CBR).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Default)]
pub enum QualityPreset {
    #[serde(rename = "720p30")]
    P720F30,
    #[serde(rename = "720p60")]
    P720F60,
    #[serde(rename = "1080p30")]
    P1080F30,
    #[default]
    #[serde(rename = "1080p60")]
    P1080F60,
}

impl QualityPreset {
    pub fn params(self) -> (u32, u32, u32, u32) {
        // (max_width, max_height, target_fps, bitrate_bps)
        match self {
            QualityPreset::P720F30 => (1280, 720, 30, 2_500_000),
            QualityPreset::P720F60 => (1280, 720, 60, 5_000_000),
            QualityPreset::P1080F30 => (1920, 1080, 30, 5_600_000),
            QualityPreset::P1080F60 => (1920, 1080, 60, 9_000_000),
        }
    }
}

#[derive(serde::Deserialize)]
pub struct ShareConfig {
    pub monitor_id: u32,
    #[serde(default)]
    pub quality: QualityPreset,
}

#[derive(serde::Serialize)]
struct FrontendTelemetry<'a> {
    fps: f64,
    bitrate_kbps: f64,
    width: u32,
    height: u32,
    encoder: &'a str,
    capture: &'a str,
    proc_p50_ms: f32,
    drop: u32,
}

pub struct Recording {
    capture: CaptureSession,
    stop_flag: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    consumer: JoinHandle<()>,
}

pub fn start_recording(
    config: ShareConfig,
    on_chunk: Channel<InvokeResponseBody>,
) -> Result<Recording, String> {
    let (max_w, max_h, target_fps, bitrate) = config.quality.params();

    let pool = FramePool::new(3);
    let (capture, rx) = capture::start_capture(config.monitor_id, target_fps, pool.clone())?;
    let capture_name = capture.backend_name();

    let encoder = match encoder::build_encoder(&EncoderConfig {
        width: max_w,
        height: max_h,
        fps: target_fps,
        bitrate,
    }) {
        Ok(enc) => enc,
        Err(e) => {
            let _ = capture.stop();
            return Err(e);
        }
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let keyframe_requested = Arc::new(AtomicBool::new(false));

    let loop_stop = stop_flag.clone();
    let loop_kf = keyframe_requested.clone();

    let consumer = thread::Builder::new()
        .name("encode-loop".into())
        .spawn(move || {
            encode_loop(
                rx,
                pool,
                encoder,
                on_chunk,
                loop_stop,
                loop_kf,
                capture_name,
                (max_w, max_h),
                target_fps,
            )
        })
        .map_err(|e| format!("Falha ao iniciar thread encode-loop: {e}"))?;

    Ok(Recording {
        capture,
        stop_flag,
        keyframe_requested,
        consumer,
    })
}

impl Recording {
    pub fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Relaxed);
    }

    pub fn stop(self) -> Result<(), String> {
        self.stop_flag.store(true, Ordering::Relaxed);
        let cap_res = self.capture.stop();
        let join_res = self
            .consumer
            .join()
            .map_err(|_| "thread de encode panicou".to_string());
        cap_res.and(join_res)
    }
}

/// Pacer tolerante a jitter para evitar estourar o target FPS quando o monitor
/// captura acima da taxa escolhida (ex.: monitor 144 Hz transmitindo a 60 ou 30 fps).
///
/// Em monitores de 60 Hz transmitindo a 60 fps, uma margem de ~15% evita que
/// jitter normal de ±2 ms faça o pacer derrubar para 30 fps.
struct FramePacer {
    min_interval: Duration,
    last_emitted: Option<Instant>,
}

impl FramePacer {
    fn new(target_fps: u32) -> Self {
        let interval = Duration::from_secs_f64(1.0 / target_fps.max(1) as f64);
        // 85% do intervalo nominal: barra 144 Hz -> 60 fps e 60 Hz -> 30 fps,
        // mas nunca descarta frames de 60 Hz reais com jitter de 14–19 ms.
        let min_interval = interval.mul_f64(0.85);
        Self {
            min_interval,
            last_emitted: None,
        }
    }

    fn should_encode(&mut self, now: Instant) -> bool {
        match self.last_emitted {
            None => {
                self.last_emitted = Some(now);
                true
            }
            Some(prev) if now.duration_since(prev) >= self.min_interval => {
                self.last_emitted = Some(now);
                true
            }
            Some(_) => false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_loop(
    rx: Receiver<CapturedFrame>,
    pool: FramePool,
    mut encoder: Box<dyn VideoEncoder>,
    on_chunk: Channel<InvokeResponseBody>,
    stop_flag: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    capture_name: &'static str,
    max_size: (u32, u32),
    target_fps: u32,
) {
    let encoder_name = encoder.name().to_string();
    let preferred_layout = encoder.preferred_layout();
    println!(
        "Pipeline ativo | captura: {capture_name} | encoder: {encoder_name} ({preferred_layout:?}) | alvo: {}x{}@{}fps",
        max_size.0, max_size.1, target_fps
    );

    let stream_start = Instant::now();
    let mut stats = StreamStats::default();
    let mut converter: Option<((u32, u32), conversions::Converter)> = None;
    let mut packager = Packager::new();
    let mut pacer = FramePacer::new(target_fps);

    while !stop_flag.load(Ordering::Relaxed) {
        // Quanto tempo o consumidor fica PARADO esperando frame. Se isso domina
        // o tempo por frame, quem manda no ritmo é a captura, não este loop.
        let t_wait = Instant::now();
        let frame = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) => frame,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let wait = t_wait.elapsed();

        // Tudo o que o consumidor faz com o frame, do recv até o send terminar.
        let t_proc = Instant::now();

        let (frame, dropped) = take_latest(&rx, frame, &pool);
        stats.add_dropped(dropped);

        if !pacer.should_encode(frame.captured_at) {
            pool.recycle(frame.data);
            stats.add_dropped(1);
            continue;
        }

        if keyframe_requested.swap(false, Ordering::Relaxed) {
            encoder.request_keyframe();
        }

        let src = (frame.width, frame.height);
        let target = conversions::encode_size(src.0, src.1, max_size.0, max_size.1);
        let raw_len = target.0 as usize * target.1 as usize * 4;
        stats.set_size(target);

        if converter.as_ref().map(|(s, _)| *s) != Some(src) {
            converter = Some((src, conversions::Converter::new(target, preferred_layout)));
        }
        let (_, conv) = converter.as_mut().unwrap();

        let captured_at = frame.captured_at;
        let (yuv, timings) = conv.convert(&frame);
        stats.add_conversion(timings.resize, timings.yuv);

        let pts_us = captured_at
            .saturating_duration_since(stream_start)
            .as_micros() as i64;

        let t1 = Instant::now();
        let encoded = encoder.encode(&yuv, pts_us);
        // O buffer de pixels capturado não é mais necessário após `convert` + `encode`.
        pool.recycle(frame.data);

        let chunk = match encoded {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                stats.add_skipped();
                continue;
            }
            Err(e) => {
                eprintln!("falha no encode, encerrando stream: {e}");
                break;
            }
        };
        let enc_time = t1.elapsed();
        stats.add_frame(raw_len, chunk.data.len(), enc_time);

        let t2 = Instant::now();
        let au = bitstream::parse_annexb(&chunk.data);
        stats.add_parse(t2.elapsed());

        let t3 = Instant::now();
        let packets = packager.push(&au, chunk.is_key);
        stats.add_pack(t3.elapsed());
        if packets.is_empty() {
            eprintln!("frame sem NALs Annex-B, descartado");
            continue;
        }

        let t4 = Instant::now();
        let packet_count = packets.len() as u32;
        let sent = send_packets(packets, &on_chunk);
        stats.add_send(t4.elapsed(), packet_count);
        if !sent {
            // frontend sumiu (janela fechada ou componente desmontado)
            break;
        }

        stats.add_frame_timing(wait, t_proc.elapsed());
        if let Some(telemetry_json) = stats.report_if_due(&encoder_name, capture_name) {
            let _ = on_chunk.send(InvokeResponseBody::Raw(
                Packet::Stats(telemetry_json).into_payload(),
            ));
        }
    }
}

/// Entrega os pacotes ao frontend. `false` quando o canal fechou.
fn send_packets(packets: Vec<Packet>, on_chunk: &Channel<InvokeResponseBody>) -> bool {
    packets.into_iter().all(|packet| {
        on_chunk
            .send(InvokeResponseBody::Raw(packet.into_payload()))
            .is_ok()
    })
}

/// Fica só com o frame mais recente e devolve os descartados para o [`FramePool`].
fn take_latest(
    rx: &Receiver<CapturedFrame>,
    mut frame: CapturedFrame,
    pool: &FramePool,
) -> (CapturedFrame, u32) {
    let mut dropped = 0;
    while let Ok(newer) = rx.try_recv() {
        pool.recycle(frame.data);
        frame = newer;
        dropped += 1;
    }
    (frame, dropped)
}

/// Métricas da janela de 1s, impressas em `report_if_due`.
#[derive(Default)]
struct StreamStats {
    window_start: Option<Instant>,
    frames: u32,
    raw_bytes: usize,
    enc_bytes: usize,
    packets: u32,
    resize_time: Duration,
    yuv_time: Duration,
    enc_time: Duration,
    parse_time: Duration,
    pack_time: Duration,
    send_time: Duration,
    skipped: u32,
    dropped: u32,
    size: (u32, u32),
    /// Amostras por frame (ms). Vec basta: ~60 amostras por janela.
    waits: Vec<f32>,
    procs: Vec<f32>,
    sends: Vec<f32>,
}

/// Percentil de uma amostra já ordenada.
fn percentile(sorted: &[f32], p: f64) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx]
}

impl StreamStats {
    fn add_dropped(&mut self, n: u32) {
        self.dropped += n;
    }

    fn add_skipped(&mut self) {
        self.skipped += 1;
    }

    fn set_size(&mut self, size: (u32, u32)) {
        self.size = size;
    }

    fn add_conversion(&mut self, resize: Duration, yuv: Duration) {
        self.resize_time += resize;
        self.yuv_time += yuv;
    }

    fn add_frame(&mut self, raw_bytes: usize, enc_bytes: usize, enc: Duration) {
        self.frames += 1;
        self.raw_bytes += raw_bytes;
        self.enc_bytes += enc_bytes;
        self.enc_time += enc;
    }

    fn add_parse(&mut self, d: Duration) {
        self.parse_time += d;
    }

    fn add_pack(&mut self, d: Duration) {
        self.pack_time += d;
    }

    fn add_send(&mut self, d: Duration, packets: u32) {
        self.send_time += d;
        self.packets += packets;
        self.sends.push(d.as_secs_f64() as f32 * 1000.0);
    }

    fn add_frame_timing(&mut self, wait: Duration, proc: Duration) {
        self.waits.push(wait.as_secs_f64() as f32 * 1000.0);
        self.procs.push(proc.as_secs_f64() as f32 * 1000.0);
    }

    /// Imprime as métricas se a janela de 1s completou, retorna o JSON de
    /// telemetria para o HUD do frontend e zera os contadores.
    fn report_if_due(&mut self, encoder_name: &str, capture_name: &str) -> Option<Vec<u8>> {
        let start = *self.window_start.get_or_insert_with(Instant::now);
        let elapsed = start.elapsed();
        if elapsed < Duration::from_secs(1) {
            return None;
        }

        let secs = elapsed.as_secs_f64().max(1e-6);
        let n = (self.frames as f64).max(1.0);
        let fps = self.frames as f64 / secs;
        let bitrate_kbps = self.enc_bytes as f64 * 8.0 / secs / 1000.0;
        let compression = if self.enc_bytes > 0 {
            self.raw_bytes as f64 / self.enc_bytes as f64
        } else {
            0.0
        };
        let busy = (self.resize_time + self.yuv_time + self.enc_time).as_secs_f64() / secs * 100.0;

        println!(
            "fps: {:.1} | bitrate: {:.0} kbps | resize: {:.1} ms | yuv: {:.1} ms | encode: {:.1} ms | compressão: {:.0}:1 | ocupação: {:.0}% | skip: {} | drop: {}",
            fps,
            bitrate_kbps,
            self.resize_time.as_secs_f64() * 1000.0 / n,
            self.yuv_time.as_secs_f64() * 1000.0 / n,
            self.enc_time.as_secs_f64() * 1000.0 / n,
            compression,
            busy,
            self.skipped,
            self.dropped,
        );

        // Diagnóstico: separa espera de processamento.
        self.waits.sort_by(|a, b| a.total_cmp(b));
        self.procs.sort_by(|a, b| a.total_cmp(b));
        self.sends.sort_by(|a, b| a.total_cmp(b));

        let wait_p50 = percentile(&self.waits, 0.50);
        let wait_p95 = percentile(&self.waits, 0.95);
        let wait_max = self.waits.last().copied().unwrap_or(0.0);
        let proc_p50 = percentile(&self.procs, 0.50);
        let proc_p95 = percentile(&self.procs, 0.95);
        let proc_max = self.procs.last().copied().unwrap_or(0.0);
        let send_p50 = percentile(&self.sends, 0.50);
        let send_p95 = percentile(&self.sends, 0.95);

        let capacity = if proc_p50 > 0.0 {
            1000.0 / proc_p50
        } else {
            0.0
        };
        let verdict = if wait_p50 > proc_p50 {
            "captura"
        } else {
            "consumo"
        };

        let mut buckets = [0u32; 5];
        for &w in &self.waits {
            let i = match w {
                w if w < 5.0 => 0,
                w if w < 15.0 => 1,
                w if w < 25.0 => 2,
                w if w < 40.0 => 3,
                _ => 4,
            };
            buckets[i] += 1;
        }

        println!(
            "  {}x{} | espera p50 {:.1} p95 {:.1} max {:.1} | proc p50 {:.1} p95 {:.1} max {:.1} | send p50 {:.2} p95 {:.2} | parse {:.2} pack {:.2} | pkt/frame {:.2} | capacidade ~{:.0} fps | gargalo: {} | espera<5 {} 5-15 {} 15-25 {} 25-40 {} >40 {}",
            self.size.0,
            self.size.1,
            wait_p50,
            wait_p95,
            wait_max,
            proc_p50,
            proc_p95,
            proc_max,
            send_p50,
            send_p95,
            self.parse_time.as_secs_f64() * 1000.0 / n,
            self.pack_time.as_secs_f64() * 1000.0 / n,
            self.packets as f64 / n,
            capacity,
            verdict,
            buckets[0],
            buckets[1],
            buckets[2],
            buckets[3],
            buckets[4],
        );

        let telemetry = serde_json::to_vec(&FrontendTelemetry {
            fps,
            bitrate_kbps,
            width: self.size.0,
            height: self.size.1,
            encoder: encoder_name,
            capture: capture_name,
            proc_p50_ms: proc_p50,
            drop: self.dropped,
        })
        .ok();

        *self = StreamStats::default();
        self.window_start = Some(Instant::now());
        telemetry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_de_qualidade_deserializam_e_batem_com_orcamento() {
        let cfg: ShareConfig =
            serde_json::from_str(r#"{"monitor_id": 1, "quality": "1080p60"}"#).unwrap();
        assert_eq!(cfg.quality, QualityPreset::P1080F60);
        assert_eq!(cfg.quality.params(), (1920, 1080, 60, 9_000_000));

        let default_cfg: ShareConfig = serde_json::from_str(r#"{"monitor_id": 1}"#).unwrap();
        assert_eq!(default_cfg.quality, QualityPreset::P1080F60);
    }

    #[test]
    fn frame_pacer_tolera_jitter_em_60fps_mas_limita_144hz() {
        let mut pacer = FramePacer::new(60);
        let t0 = Instant::now();
        assert!(pacer.should_encode(t0));
        // 6.9 ms depois (144 Hz): descartado
        assert!(!pacer.should_encode(t0 + Duration::from_micros(6_900)));
        // 14.5 ms depois (60 Hz com jitter): aceito
        assert!(pacer.should_encode(t0 + Duration::from_micros(14_500)));
    }

    #[test]
    fn pipeline_1080p60_gera_avcc_recupera_keyframe_e_decodifica() {
        let (max_w, max_h, fps, bitrate) = QualityPreset::P1080F60.params();
        let mut enc = encoder::build_encoder(&EncoderConfig {
            width: max_w,
            height: max_h,
            fps,
            bitrate,
        })
        .expect("build_encoder deve abrir hardware ou fallback openh264");

        let layout = enc.preferred_layout();
        let mut conv_active = conversions::Converter::new((max_w, max_h), layout);
        let mut conv_nv12 = conversions::Converter::new((max_w, max_h), encoder::PixelLayout::Nv12);
        let mut packager = Packager::new();

        let mut raw = vec![0u8; (max_w * max_h * 4) as usize];
        let mut saw_config = false;
        let mut saw_initial_key = false;
        let mut saw_delta = false;
        let mut saw_forced_key = false;
        let mut annexb_stream = Vec::new();
        let mut total_nv12_us = 0u128;

        for idx in 0..10u32 {
            // Desenha uma barra móvel em BGRA 1080p para exercitar P-frames reais.
            let offset = (idx as usize * 64) % (max_w as usize);
            for y in 0..120usize {
                let row = y * max_w as usize * 4;
                for x in offset..(offset + 120).min(max_w as usize) {
                    let p = row + x * 4;
                    raw[p] = (idx * 25) as u8; // B
                    raw[p + 1] = 180; // G
                    raw[p + 2] = 240u8.saturating_sub((idx * 20) as u8); // R
                    raw[p + 3] = 255;
                }
            }

            let frame = CapturedFrame {
                width: max_w,
                height: max_h,
                format: capture::PixelFormat::Bgra,
                data: std::mem::take(&mut raw),
                captured_at: Instant::now(),
            };

            let (_, nv12_t) = conv_nv12.convert(&frame);
            total_nv12_us += nv12_t.yuv.as_micros();

            if idx == 6 {
                enc.request_keyframe();
            }

            let (yuv, _) = conv_active.convert(&frame);
            let pts_us = idx as i64 * 16_667;
            let chunk = enc
                .encode(&yuv, pts_us)
                .expect("encode 1080p não deve falhar");
            raw = frame.data;

            if let Some(chunk) = chunk {
                annexb_stream.extend_from_slice(&chunk.data);
                let au = bitstream::parse_annexb(&chunk.data);
                let packets = packager.push(&au, chunk.is_key);
                assert!(!packets.is_empty());

                for pkt in packets {
                    let bytes = pkt.into_payload();
                    match bytes[0] {
                        2 => {
                            // avcC: version=1, profile, compat, level
                            assert!(bytes.len() >= 12);
                            assert_eq!(bytes[1], 1);
                            saw_config = true;
                        }
                        1 => {
                            if idx >= 6 {
                                saw_forced_key = true;
                            } else {
                                saw_initial_key = true;
                            }
                        }
                        0 => saw_delta = true,
                        _ => {}
                    }
                }
            }
        }

        let avg_nv12_ms = total_nv12_us as f64 / 10.0 / 1000.0;
        println!(
            "1080p60 pipeline OK | encoder={} | avg BGRA->NV12={:.2} ms | bitstream={} bytes",
            enc.name(),
            avg_nv12_ms,
            annexb_stream.len()
        );

        assert!(saw_config, "primeiro keyframe deve emitir avcC");
        assert!(saw_initial_key, "deve emitir keyframe inicial");
        assert!(saw_delta, "deve emitir frames delta");
        assert!(
            saw_forced_key,
            "request_keyframe() deve forçar IDR imediato no meio do stream"
        );
        // Conversão 1080p BGRA->NV12 deve caber com folga no orçamento de 16,67 ms.
        assert!(
            avg_nv12_ms < 12.0,
            "conversão 1080p BGRA->NV12 muito lenta: {avg_nv12_ms:.2} ms"
        );

        // Valida decodificação real com `ffmpeg` se instalado no ambiente.
        if let Ok(status) = std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            if status.success() {
                let tmp = std::env::temp_dir().join("screen_sharing_rust_test_1080p.h264");
                std::fs::write(&tmp, &annexb_stream).unwrap();
                let out = std::process::Command::new("ffmpeg")
                    .args([
                        "-v",
                        "error",
                        "-f",
                        "h264",
                        "-i",
                        tmp.to_str().unwrap(),
                        "-f",
                        "null",
                        "-",
                    ])
                    .output()
                    .expect("falha ao executar ffmpeg para validar decode");
                let _ = std::fs::remove_file(&tmp);
                assert!(
                    out.status.success() && out.stderr.is_empty(),
                    "ffmpeg reportou erro ao decodificar bitstream 1080p: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn captura_x11_1080p60_quando_display_ativo() {
        if std::env::var_os("DISPLAY").is_none() || capture::is_wayland_session() {
            return;
        }

        let pool = FramePool::new(3);
        let (session, rx) =
            capture::start_capture(0, 60, pool.clone()).expect("captura X11 deve iniciar");
        let backend = session.backend_name();

        let start = Instant::now();
        let mut count = 0u32;
        let mut last_dims = (0u32, 0u32);
        let mut conv_nv12: Option<conversions::Converter> = None;
        let mut nv12_total = Duration::ZERO;

        while start.elapsed() < Duration::from_secs(1) {
            if let Ok(frame) = rx.recv_timeout(Duration::from_millis(100)) {
                last_dims = (frame.width, frame.height);
                assert_eq!(frame.data.len(), (frame.width * frame.height * 4) as usize);
                let conv = conv_nv12.get_or_insert_with(|| {
                    conversions::Converter::new(
                        conversions::encode_size(frame.width, frame.height, 1920, 1080),
                        encoder::PixelLayout::Nv12,
                    )
                });
                let (_, timings) = conv.convert(&frame);
                nv12_total += timings.resize + timings.yuv;
                pool.recycle(frame.data);
                count += 1;
            }
        }

        session
            .stop()
            .expect("stop da captura X11 deve encerrar limpo");
        let elapsed = start.elapsed().as_secs_f64();
        let fps = count as f64 / elapsed;
        let avg_conv_ms = nv12_total.as_secs_f64() * 1000.0 / count.max(1) as f64;
        println!(
            "Captura X11 live OK | backend={backend} | {}x{} | {count} frames em {:.2}s = {:.1} fps | conv NV12={:.2} ms",
            last_dims.0, last_dims.1, elapsed, fps, avg_conv_ms
        );

        assert_eq!(last_dims, (1920, 1080));
        assert!(
            fps >= 50.0,
            "captura X11 1080p deve sustentar ~60 fps, medido {fps:.1} fps"
        );
    }
}
