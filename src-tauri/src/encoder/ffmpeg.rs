//! Encoder H.264 acelerado por hardware via FFmpeg (`ffmpeg-next`).
//!
//! Cobertura completa multiplataforma / multi-GPU:
//! - Windows + NVIDIA: `h264_nvenc` (NV12, ultra-low latency CBR)
//! - Windows + AMD:    `h264_amf` (NV12, ultralowlatency/speed CBR)
//! - Windows + Intel/fallback HW: `h264_qsv`, `h264_mf` (`hw_encoding=1`)
//! - Linux + NVIDIA:   `h264_nvenc` (NV12, ultra-low latency CBR)
//! - Linux + AMD/Intel: `h264_vaapi` (dispositivo DRM `/dev/dri/renderD*` +
//!   `AV_HWFRAME_CTX` NV12 -> VAAPI, com descoberta automática do nó que suporta encode)
//! - Linux + AMD Pro:  `h264_amf`
//! - macOS:            `h264_videotoolbox`

#[cfg(target_os = "linux")]
use std::ptr;
use std::slice;

use ffmpeg::{
    Dictionary, Rational, codec, color, encoder,
    ffi::{self, AVColorPrimaries, AVColorTransferCharacteristic},
    format::Pixel,
    frame, picture,
};
use ffmpeg_next::{self as ffmpeg, Packet};

use super::{EncodedChunk, EncoderConfig, PixelLayout, VideoEncoder, YuvFrame};

#[cfg(target_os = "windows")]
const CANDIDATES: &[&str] = &["h264_nvenc", "h264_amf", "h264_qsv", "h264_mf"];

#[cfg(target_os = "linux")]
const CANDIDATES: &[&str] = &["h264_nvenc", "h264_vaapi", "h264_amf"];

#[cfg(target_os = "macos")]
const CANDIDATES: &[&str] = &["h264_videotoolbox"];

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
const CANDIDATES: &[&str] = &["h264_nvenc", "h264_vaapi", "h264_amf"];

const PROBE_SIZE: (u32, u32) = (1280, 720);

/// Wrapper RAII para `AVBufferRef*` (usado nos contextos HW do VA-API).
#[cfg(target_os = "linux")]
struct HwBufferRef(*mut ffi::AVBufferRef);

// SAFETY: `AVBufferRef` usa contagem de referência atômica interna no FFmpeg e
// cada instância de `Opened` pertence exclusivamente à thread de encode.
#[cfg(target_os = "linux")]
unsafe impl Send for HwBufferRef {}

#[cfg(target_os = "linux")]
impl Drop for HwBufferRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                ffi::av_buffer_unref(&mut self.0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct VaapiState {
    _device_ctx: HwBufferRef,
    frames_ctx: HwBufferRef,
    hw_frame: frame::Video,
}

struct Opened {
    enc: encoder::video::Encoder,
    sw_frame: frame::Video,
    size: (u32, u32),
    last_pts: i64,
    /// Cabeçalho SPS/PPS em Annex-B extraído de `extradata`, se o encoder emitir fora de banda.
    extradata_annexb: Option<Vec<u8>>,
    #[cfg(target_os = "linux")]
    vaapi: Option<VaapiState>,
}

pub struct FfmpegH264 {
    name: &'static str,
    fps: u32,
    bitrate: u32,
    force_key: bool,
    #[cfg(target_os = "linux")]
    vaapi_device: Option<String>,
    opened: Opened,
}

/// Retorna os encoders candidatos presentes nesta build do FFmpeg.
pub fn available_ffmpeg_encoders() -> Vec<String> {
    if ffmpeg::init().is_err() {
        return Vec::new();
    }
    CANDIDATES
        .iter()
        .copied()
        .filter(|name| encoder::find_by_name(name).is_some())
        .map(str::to_string)
        .collect()
}

fn build_options(name: &str, relaxed: bool) -> Dictionary<'static> {
    let mut opts = Dictionary::new();
    match name {
        "h264_nvenc" if !relaxed => {
            opts.set("preset", "p1");
            opts.set("tune", "ull");
            opts.set("rc", "cbr");
            opts.set("zerolatency", "1");
            opts.set("delay", "0");
            opts.set("rc-lookahead", "0");
            opts.set("forced-idr", "1");
            opts.set("multipass", "disabled");
            opts.set("profile", "main");
            opts.set("aud", "0");
            opts.set("a53cc", "0");
            opts.set("extra_sei", "0");
        }
        "h264_nvenc" => {
            opts.set("preset", "llhp");
            opts.set("rc", "cbr");
            opts.set("zerolatency", "1");
            opts.set("forced-idr", "1");
            opts.set("profile", "main");
        }
        "h264_amf" if !relaxed => {
            opts.set("usage", "ultralowlatency");
            opts.set("quality", "speed");
            opts.set("rc", "cbr");
            opts.set("profile", "main");
            opts.set("forced_idr", "1");
            opts.set("header_spacing", "0");
            opts.set("filler_data", "0");
            opts.set("frame_skipping", "0");
            opts.set("vbaq", "0");
            opts.set("preencode", "0");
            opts.set("aud", "0");
        }
        "h264_amf" => {
            opts.set("usage", "lowlatency");
            opts.set("quality", "speed");
            opts.set("rc", "cbr");
            opts.set("forced_idr", "1");
            opts.set("header_spacing", "0");
            opts.set("aud", "0");
        }
        "h264_vaapi" if !relaxed => {
            opts.set("rc_mode", "CBR");
            opts.set("async_depth", "1");
            opts.set("idr_interval", "0");
            opts.set("profile", "main");
            opts.set("aud", "0");
            opts.set("sei", "0");
        }
        "h264_vaapi" => {
            opts.set("rc_mode", "auto");
            opts.set("async_depth", "1");
            opts.set("idr_interval", "0");
            opts.set("profile", "constrained_baseline");
            opts.set("aud", "0");
        }
        "h264_qsv" => {
            opts.set("preset", "veryfast");
            opts.set("async_depth", "1");
            opts.set("profile", "main");
        }
        "h264_mf" => {
            opts.set("hw_encoding", "1");
            opts.set("rate_control", "cbr");
            opts.set("scenario", "display_remoting");
        }
        "h264_videotoolbox" => {
            opts.set("realtime", "1");
            opts.set("allow_sw", "0");
            opts.set("profile", "main");
        }
        _ => {}
    }
    opts
}

fn configure_common(
    v: &mut encoder::video::Video,
    (w, h): (u32, u32),
    fps: u32,
    bitrate: u32,
    pixel: Pixel,
) {
    let fps = fps.max(1);
    let gop = (fps * 2).max(30);

    v.set_width(w);
    v.set_height(h);
    v.set_format(pixel);
    // PTS real em microssegundos (1/1_000_000) com framerate declarado separado
    // para que o VBV/CBR calcule o orçamento real de cada frame.
    v.set_time_base(Rational(1, 1_000_000));
    v.set_frame_rate(Some(Rational(fps as i32, 1)));
    v.set_bit_rate(bitrate as usize);
    v.set_max_b_frames(0);
    v.set_gop(gop);
    v.set_colorspace(color::Space::BT709);
    v.set_color_range(color::Range::MPEG);

    unsafe {
        let ctx = v.as_mut_ptr();
        (*ctx).rc_max_rate = bitrate as i64;
        (*ctx).rc_buffer_size = bitrate.max(500_000) as i32;
        (*ctx).color_primaries = AVColorPrimaries::AVCOL_PRI_BT709;
        (*ctx).color_trc = AVColorTransferCharacteristic::AVCOL_TRC_BT709;
    }
}

fn extract_annexb_extradata(enc: &encoder::video::Encoder) -> Option<Vec<u8>> {
    unsafe {
        let ctx = enc.as_ptr();
        let size = (*ctx).extradata_size;
        let ptr = (*ctx).extradata;
        if ptr.is_null() || size <= 4 {
            return None;
        }
        let raw = slice::from_raw_parts(ptr, size as usize);
        if raw.starts_with(&[0, 0, 0, 1]) || raw.starts_with(&[0, 0, 1]) {
            Some(raw.to_vec())
        } else {
            None
        }
    }
}

fn create_sw_nv12_frame(w: u32, h: u32) -> frame::Video {
    let mut f = frame::Video::new(Pixel::NV12, w, h);
    f.set_color_space(color::Space::BT709);
    f.set_color_range(color::Range::MPEG);
    f.set_color_primaries(color::Primaries::BT709);
    f.set_color_transfer_characteristic(color::TransferCharacteristic::BT709);
    f
}

fn open_standard(
    name: &str,
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
    relaxed: bool,
) -> Result<Opened, String> {
    let codec = encoder::find_by_name(name)
        .ok_or_else(|| format!("{name}: não existe nesta build do FFmpeg"))?;

    let mut v = codec::context::Context::new()
        .encoder()
        .video()
        .map_err(|e| e.to_string())?;
    configure_common(&mut v, size, fps, bitrate, Pixel::NV12);

    let opts = build_options(name, relaxed);
    let enc = v
        .open_as_with(codec, opts)
        .map_err(|e| format!("{name}: {e}"))?;

    let extradata_annexb = extract_annexb_extradata(&enc);

    Ok(Opened {
        enc,
        sw_frame: create_sw_nv12_frame(size.0, size.1),
        size,
        last_pts: -1,
        extradata_annexb,
        #[cfg(target_os = "linux")]
        vaapi: None,
    })
}

#[cfg(target_os = "linux")]
fn discover_dri_render_nodes() -> Vec<Option<String>> {
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if name.starts_with("renderD") {
                Some(format!("/dev/dri/{name}"))
            } else {
                None
            }
        })
        .collect();
    nodes.sort();

    let mut out: Vec<Option<String>> = nodes.into_iter().map(Some).collect();
    out.push(None); // fallback para default do libva / LIBVA_DRIVER_NAME
    out
}

#[cfg(target_os = "linux")]
fn open_vaapi_on_device(
    device: Option<&str>,
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
    relaxed: bool,
) -> Result<Opened, String> {
    use std::ffi::CString;

    let codec = encoder::find_by_name("h264_vaapi")
        .ok_or_else(|| "h264_vaapi: não existe nesta build do FFmpeg".to_string())?;

    let device_cstr = match device {
        Some(path) => Some(CString::new(path).map_err(|e| e.to_string())?),
        None => None,
    };
    let dev_label = device.unwrap_or("default");

    let mut dev_ref: *mut ffi::AVBufferRef = ptr::null_mut();
    let ret = unsafe {
        ffi::av_hwdevice_ctx_create(
            &mut dev_ref,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            device_cstr.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
            ptr::null_mut(),
            0,
        )
    };
    if ret < 0 || dev_ref.is_null() {
        return Err(format!(
            "h264_vaapi ({dev_label}): av_hwdevice_ctx_create={ret}"
        ));
    }
    let device_ctx = HwBufferRef(dev_ref);

    let frames_raw = unsafe { ffi::av_hwframe_ctx_alloc(device_ctx.0) };
    if frames_raw.is_null() {
        return Err(format!(
            "h264_vaapi ({dev_label}): av_hwframe_ctx_alloc falhou"
        ));
    }
    let frames_ctx = HwBufferRef(frames_raw);

    unsafe {
        let fctx = (*frames_ctx.0).data as *mut ffi::AVHWFramesContext;
        (*fctx).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
        (*fctx).sw_format = ffi::AVPixelFormat::AV_PIX_FMT_NV12;
        (*fctx).width = size.0 as i32;
        (*fctx).height = size.1 as i32;
        (*fctx).initial_pool_size = 20;

        let init_ret = ffi::av_hwframe_ctx_init(frames_ctx.0);
        if init_ret < 0 {
            return Err(format!(
                "h264_vaapi ({dev_label}): av_hwframe_ctx_init={init_ret}"
            ));
        }
    }

    let mut v = codec::context::Context::new()
        .encoder()
        .video()
        .map_err(|e| e.to_string())?;
    configure_common(&mut v, size, fps, bitrate, Pixel::VAAPI);

    unsafe {
        let ctx = v.as_mut_ptr();
        (*ctx).hw_frames_ctx = ffi::av_buffer_ref(frames_ctx.0);
        if (*ctx).hw_frames_ctx.is_null() {
            return Err(format!("h264_vaapi ({dev_label}): av_buffer_ref falhou"));
        }
    }

    let opts = build_options("h264_vaapi", relaxed);
    let enc = v
        .open_as_with(codec, opts)
        .map_err(|e| format!("h264_vaapi ({dev_label}): {e}"))?;

    let extradata_annexb = extract_annexb_extradata(&enc);

    Ok(Opened {
        enc,
        sw_frame: create_sw_nv12_frame(size.0, size.1),
        size,
        last_pts: -1,
        extradata_annexb,
        vaapi: Some(VaapiState {
            _device_ctx: device_ctx,
            frames_ctx,
            hw_frame: frame::Video::empty(),
        }),
    })
}

fn open_with_fallback(
    name: &str,
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
    #[cfg(target_os = "linux")] preferred_vaapi_device: Option<&str>,
) -> Result<(Opened, Option<String>), String> {
    #[cfg(target_os = "linux")]
    if name == "h264_vaapi" {
        let candidates: Vec<Option<String>> = match preferred_vaapi_device {
            Some(dev) => vec![Some(dev.to_string())],
            None => discover_dri_render_nodes(),
        };
        let mut last_err = String::from("h264_vaapi: nenhum nó DRI disponível");
        for dev in candidates {
            for relaxed in [false, true] {
                match open_vaapi_on_device(dev.as_deref(), size, fps, bitrate, relaxed) {
                    Ok(opened) => return Ok((opened, dev)),
                    Err(e) => last_err = e,
                }
            }
        }
        return Err(last_err);
    }

    match open_standard(name, size, fps, bitrate, false) {
        Ok(opened) => Ok((opened, None)),
        Err(strict_err) => open_standard(name, size, fps, bitrate, true)
            .map(|opened| (opened, None))
            .map_err(|_| strict_err),
    }
}

impl FfmpegH264 {
    pub fn new(config: &EncoderConfig) -> Result<Self, String> {
        ffmpeg::init().map_err(|e| e.to_string())?;

        let size = if config.width > 0 && config.height > 0 {
            (config.width, config.height)
        } else {
            PROBE_SIZE
        };

        let mut last_err = String::from("nenhum encoder de GPU candidato");
        for &name in CANDIDATES {
            #[cfg(target_os = "linux")]
            let res = open_with_fallback(name, size, config.fps, config.bitrate, None);
            #[cfg(not(target_os = "linux"))]
            let res = open_with_fallback(name, size, config.fps, config.bitrate);

            match res {
                Ok((opened, _vaapi_dev)) => {
                    return Ok(Self {
                        name,
                        fps: config.fps,
                        bitrate: config.bitrate,
                        force_key: true,
                        #[cfg(target_os = "linux")]
                        vaapi_device: _vaapi_dev,
                        opened,
                    });
                }
                Err(e) => {
                    eprintln!("{e}");
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }
}

fn copy_plane(
    dst: &mut frame::Video,
    plane: usize,
    src: &[u8],
    src_stride: usize,
    row_bytes: usize,
    rows: usize,
) {
    let dst_stride = dst.stride(plane);
    let data = dst.data_mut(plane);
    if dst_stride == src_stride && src_stride == row_bytes {
        data[..row_bytes * rows].copy_from_slice(&src[..row_bytes * rows]);
    } else {
        for y in 0..rows {
            data[y * dst_stride..y * dst_stride + row_bytes]
                .copy_from_slice(&src[y * src_stride..y * src_stride + row_bytes]);
        }
    }
}

/// Verifica rapidamente se um buffer Annex-B já contém um NAL SPS (tipo 7).
fn contains_sps_nal(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            let nal_idx = if data[i + 2] == 1 {
                Some(i + 3)
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                Some(i + 4)
            } else {
                None
            };
            if let Some(idx) = nal_idx {
                if idx < data.len() && (data[idx] & 0x1f) == 7 {
                    return true;
                }
                i = idx + 1;
                continue;
            }
        }
        i += 1;
    }
    false
}

impl VideoEncoder for FfmpegH264 {
    fn name(&self) -> &str {
        self.name
    }

    fn preferred_layout(&self) -> PixelLayout {
        PixelLayout::Nv12
    }

    fn encode(&mut self, f: &YuvFrame, pts_us: i64) -> Result<Option<EncodedChunk>, String> {
        let size = f.dimensions();
        if self.opened.size != size {
            // Primeiro frame real ou mudança de resolução: reabre com o tamanho certo.
            #[cfg(target_os = "linux")]
            let (reopened, _) = open_with_fallback(
                self.name,
                size,
                self.fps,
                self.bitrate,
                self.vaapi_device.as_deref(),
            )?;
            #[cfg(not(target_os = "linux"))]
            let (reopened, _) = open_with_fallback(self.name, size, self.fps, self.bitrate)?;

            self.opened = reopened;
            self.force_key = true;
        }

        let o = &mut self.opened;

        // Garante que o buffer do `sw_frame` não está referenciado pelo encoder assíncrono.
        let writable = unsafe { ffi::av_frame_make_writable(o.sw_frame.as_mut_ptr()) };
        if writable < 0 {
            return Err(format!("av_frame_make_writable falhou: {writable}"));
        }

        match *f {
            YuvFrame::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
                width,
                height,
            } => {
                let (w, h) = (width as usize, height as usize);
                let ch = h.div_ceil(2);
                let uv_row = w.div_ceil(2) * 2;
                copy_plane(&mut o.sw_frame, 0, y, y_stride, w, h);
                copy_plane(&mut o.sw_frame, 1, uv, uv_stride, uv_row, ch);
            }
            YuvFrame::I420 {
                y,
                u,
                v,
                y_stride,
                u_stride,
                v_stride,
                width,
                height,
            } => {
                let (w, h) = (width as usize, height as usize);
                let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                copy_plane(&mut o.sw_frame, 0, y, y_stride, w, h);
                let uv_dst_stride = o.sw_frame.stride(1);
                let uv_dst = o.sw_frame.data_mut(1);
                for row in 0..ch {
                    let u_row = &u[row * u_stride..row * u_stride + cw];
                    let v_row = &v[row * v_stride..row * v_stride + cw];
                    let dst_row = &mut uv_dst[row * uv_dst_stride..row * uv_dst_stride + cw * 2];
                    for col in 0..cw {
                        dst_row[col * 2] = u_row[col];
                        dst_row[col * 2 + 1] = v_row[col];
                    }
                }
            }
        }

        let pts = pts_us.max(o.last_pts + 1);
        o.last_pts = pts;
        let kind = if self.force_key {
            picture::Type::I
        } else {
            picture::Type::None
        };
        self.force_key = false;

        #[cfg(target_os = "linux")]
        if let Some(ref mut vaapi) = o.vaapi {
            unsafe {
                let hw_ptr = vaapi.hw_frame.as_mut_ptr();
                ffi::av_frame_unref(hw_ptr);
                let ret = ffi::av_hwframe_get_buffer(vaapi.frames_ctx.0, hw_ptr, 0);
                if ret < 0 {
                    return Err(format!("av_hwframe_get_buffer falhou: {ret}"));
                }
                let ret = ffi::av_hwframe_transfer_data(hw_ptr, o.sw_frame.as_ptr(), 0);
                if ret < 0 {
                    return Err(format!("av_hwframe_transfer_data falhou: {ret}"));
                }
            }
            vaapi.hw_frame.set_pts(Some(pts));
            vaapi.hw_frame.set_kind(kind);
            vaapi.hw_frame.set_color_space(color::Space::BT709);
            vaapi.hw_frame.set_color_range(color::Range::MPEG);
            o.enc
                .send_frame(&vaapi.hw_frame)
                .map_err(|e| format!("{}: send_frame: {e}", self.name))?;
        } else {
            o.sw_frame.set_pts(Some(pts));
            o.sw_frame.set_kind(kind);
            o.enc
                .send_frame(&o.sw_frame)
                .map_err(|e| format!("{}: send_frame: {e}", self.name))?;
        }

        #[cfg(not(target_os = "linux"))]
        {
            o.sw_frame.set_pts(Some(pts));
            o.sw_frame.set_kind(kind);
            o.enc
                .send_frame(&o.sw_frame)
                .map_err(|e| format!("{}: send_frame: {e}", self.name))?;
        }

        let mut data = Vec::new();
        let mut is_key = false;
        let mut pkt = Packet::empty();
        while o.enc.receive_packet(&mut pkt).is_ok() {
            if let Some(bytes) = pkt.data() {
                data.extend_from_slice(bytes);
            }
            is_key |= pkt.is_key();
        }

        if data.is_empty() {
            return Ok(None);
        }

        // Se o encoder colocou SPS/PPS apenas em `extradata`, garante que keyframes
        // sempre carreguem os cabeçalhos para o Packager emitir `avcC`.
        if is_key {
            if let Some(ref extra) = o.extradata_annexb {
                if !contains_sps_nal(&data) {
                    let mut combined = Vec::with_capacity(extra.len() + data.len());
                    combined.extend_from_slice(extra);
                    combined.extend_from_slice(&data);
                    data = combined;
                }
            }
        }

        Ok(Some(EncodedChunk { data, is_key }))
    }

    fn request_keyframe(&mut self) {
        self.force_key = true;
    }
}
