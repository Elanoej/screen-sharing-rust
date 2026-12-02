mod ffmpeg;
mod h264;

/// Layout YUV preferido pelo encoder.
///
/// Todos os encoders de hardware (NVENC, AMF, VA-API, Media Foundation,
/// VideoToolbox) consomem `Nv12` nativamente — converter direto para NV12
/// evita uma cópia extra e o interleave de croma dentro do driver/FFmpeg.
/// O fallback por CPU (`openh264`) consome `I420` (YUV420P planar).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelLayout {
    Nv12,
    I420,
}

/// Frame YUV já redimensionado, pronto para ser enviado ao encoder.
pub enum YuvFrame<'a> {
    Nv12 {
        y: &'a [u8],
        uv: &'a [u8],
        y_stride: usize,
        uv_stride: usize,
        width: u32,
        height: u32,
    },
    I420 {
        y: &'a [u8],
        u: &'a [u8],
        v: &'a [u8],
        y_stride: usize,
        u_stride: usize,
        v_stride: usize,
        width: u32,
        height: u32,
    },
}

impl YuvFrame<'_> {
    pub fn dimensions(&self) -> (u32, u32) {
        match *self {
            YuvFrame::Nv12 { width, height, .. } | YuvFrame::I420 { width, height, .. } => {
                (width, height)
            }
        }
    }
}

/// Um frame codificado, pronto para o packager / consumidor.
pub struct EncodedChunk {
    pub data: Vec<u8>, // H.264 Annex-B
    pub is_key: bool,  // o packager/frontend usa isso no primeiro byte
}

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

pub trait VideoEncoder: Send {
    fn name(&self) -> &str;
    fn preferred_layout(&self) -> PixelLayout;
    fn encode(&mut self, frame: &YuvFrame, pts_us: i64) -> Result<Option<EncodedChunk>, String>;
    fn request_keyframe(&mut self);
}

pub fn build_encoder(config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, String> {
    match ffmpeg::FfmpegH264::new(config) {
        Ok(enc) => return Ok(Box::new(enc)),
        Err(e) => eprintln!("encode por GPU indisponível ({e}); usando CPU (openh264)"),
    }

    Ok(Box::new(h264::OpenH264Encoder::new(config)?))
}

/// Lista os encoders H.264 compilados no FFmpeg local + fallback CPU.
pub fn list_available_encoders() -> Vec<String> {
    let mut names = ffmpeg::available_ffmpeg_encoders();
    names.push("openh264".to_string());
    names
}
