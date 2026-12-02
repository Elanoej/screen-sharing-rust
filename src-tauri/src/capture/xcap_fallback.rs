//! Fallback genérico baseado em `xcap::Monitor::video_recorder`.
//! Usado no macOS ou no Windows quando DXGI Desktop Duplication não está
//! disponível (ex.: sessão RDP).

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use crate::monitors;

use super::{CaptureSession, CapturedFrame, FramePool, PixelFormat};

pub fn start(
    monitor_id: u32,
    pool: FramePool,
) -> Result<(CaptureSession, Receiver<CapturedFrame>), String> {
    let monitor = monitors::get_monitor_by_id(monitor_id)?;
    let (recorder, xcap_rx) = monitor.video_recorder().map_err(|e| e.to_string())?;
    recorder.start().map_err(|e| e.to_string())?;

    let (tx, rx) = sync_channel::<CapturedFrame>(2);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let flag = stop_flag.clone();

    let bridge = thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            let frame = match xcap_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };

            let captured = CapturedFrame {
                width: frame.width,
                height: frame.height,
                format: PixelFormat::Rgba,
                data: frame.raw,
                captured_at: Instant::now(),
            };

            match tx.try_send(captured) {
                Ok(()) => {}
                Err(TrySendError::Full(dropped)) => pool.recycle(dropped.data),
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
    });

    let session = CaptureSession::new("xcap", move || {
        stop_flag.store(true, Ordering::Relaxed);
        let stop_res = recorder.stop().map_err(|e| e.to_string());
        let _ = bridge.join();
        stop_res
    });

    Ok((session, rx))
}
