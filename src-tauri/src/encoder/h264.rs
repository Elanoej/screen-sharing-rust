use openh264::{
    OpenH264API,
    encoder::{
        BitRate, Complexity, Encoder, EncoderConfig as H264Config, FrameRate, FrameType,
        IntraFramePeriod, UsageType,
    },
    formats::YUVSlices,
};

use super::{EncodedChunk, EncoderConfig, PixelLayout, VideoEncoder, YuvFrame};

pub struct OpenH264Encoder {
    inner: Encoder,
    config: EncoderConfig,
    last_size: Option<(u32, u32)>,
}

fn create_openh264(config: &EncoderConfig) -> Result<Encoder, String> {
    let fps = config.fps.max(1);
    let gop = (fps * 2).max(30);

    let h264_config = H264Config::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .complexity(Complexity::Low)
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        .bitrate(BitRate::from_bps(config.bitrate))
        .intra_frame_period(IntraFramePeriod::from_num_frames(gop))
        .num_threads(0);

    Encoder::with_api_config(OpenH264API::from_source(), h264_config).map_err(|e| e.to_string())
}

impl OpenH264Encoder {
    pub fn new(config: &EncoderConfig) -> Result<Self, String> {
        let inner = create_openh264(config)?;
        Ok(Self {
            inner,
            config: *config,
            last_size: None,
        })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn name(&self) -> &str {
        "openh264"
    }

    fn preferred_layout(&self) -> PixelLayout {
        PixelLayout::I420
    }

    fn encode(&mut self, frame: &YuvFrame, _pts_us: i64) -> Result<Option<EncodedChunk>, String> {
        let YuvFrame::I420 {
            y,
            u,
            v,
            y_stride,
            u_stride,
            v_stride,
            width,
            height,
        } = *frame
        else {
            return Err("OpenH264Encoder exige frame I420".to_string());
        };

        if self.last_size != Some((width, height)) {
            if self.last_size.is_some() {
                self.inner = create_openh264(&self.config)?;
            }
            self.last_size = Some((width, height));
        }

        let yuv = YUVSlices::new(
            (y, u, v),
            (width as usize, height as usize),
            (y_stride, u_stride, v_stride),
        );

        let bitstream = self.inner.encode(&yuv).map_err(|e| e.to_string())?;
        let frame_type = bitstream.frame_type();

        if matches!(frame_type, FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }

        let mut data = Vec::new();
        bitstream.write_vec(&mut data);

        Ok(Some(EncodedChunk {
            data,
            is_key: matches!(frame_type, FrameType::IDR | FrameType::I),
        }))
    }

    fn request_keyframe(&mut self) {
        self.inner.force_intra_frame();
    }
}
