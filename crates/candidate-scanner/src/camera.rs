use faceid_core::{
    camera::{Capture, product_cameras},
    camss::{self, CamssCapture},
    config::Config,
    dark::{CoverProbe, grid_mean},
    frame::Grey,
    libcamera::{self, LibcameraCapture},
};
use omafaze_original_frame::{Decoder, Format, Frame, Layout};
use omafaze_original_recognition::Face;
use omafaze_original_verify::Camera;
use std::time::{Duration, Instant};

use crate::metering::Exposure;
use crate::{Control, Error, Stop};

pub struct Packet {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub bytes_used: usize,
    pub bytes: Vec<u8>,
}

/// A source is opened once per request and cannot change its lane or format.
pub trait Source {
    fn lane(&self) -> Camera;
    fn format(&self) -> Format;
    fn width(&self) -> usize;
    /// Clockwise rotation in degrees (`0`, `90`, `180`, `270`).
    fn rotate_degrees(&self) -> u16 {
        0
    }
    /// `None` is end of capture, an empty packet is an unusable frame.
    fn next(&mut self, timeout: Duration) -> Result<Option<Packet>, Error>;
    /// Observe a qualified frame after detection. Fixture and RGB sources
    /// need not support exposure controls.
    fn meter_frame(&mut self, _frame: &Frame, _face: Option<Face>) {}
}

pub enum AnyCapture {
    V4l(V4lCapture),
    Camss {
        capture: CamssCapture,
        rotate: u16,
    },
    Libcamera {
        capture: LibcameraCapture,
        rotate: u16,
    },
}

impl AnyCapture {
    pub fn size(&self) -> (u32, u32) {
        let (w, h) = match self {
            Self::V4l(c) => c.size(),
            Self::Camss { capture, .. } => (capture.width, capture.height),
            Self::Libcamera { capture, .. } => (capture.width, capture.height),
        };
        if matches!(self.rotate_degrees(), 90 | 270) {
            (h, w)
        } else {
            (w, h)
        }
    }

    /// Open using the full fallback order: V4L2 IR -> CAMSS IR -> V4L2 webcam
    /// -> libcamera add-on (IR first, then front; back only when requested).
    pub fn open(cfg: &Config) -> Result<Self, Error> {
        if cfg.device == "camss" {
            let cam = camss::discover().ok_or(Error::NoCamera)?;
            let capture = CamssCapture::open(&cam).map_err(Error::Camera)?;
            return Ok(Self::Camss {
                capture,
                rotate: cfg.rotate,
            });
        }
        if cfg.device.starts_with("libcamera") {
            let cams = libcamera::enumerate();
            let desc = libcamera::select(&cams, &cfg.device, cfg.rgb_fallback)
                .ok_or(Error::NoCamera)?;
            let capture = LibcameraCapture::open(desc).map_err(Error::Camera)?;
            return Ok(Self::Libcamera {
                capture,
                rotate: cfg.rotate,
            });
        }
        let v4l = V4lCapture::open(cfg);
        if let Ok(cap) = v4l {
            if cap.lane() == Camera::Ir || cfg.device != "auto" {
                return Ok(Self::V4l(cap));
            }
            if let Some(cam) = camss::discover()
                && let Ok(capture) = CamssCapture::open(&cam)
            {
                return Ok(Self::Camss {
                    capture,
                    rotate: cfg.rotate,
                });
            }
            return Ok(Self::V4l(cap));
        }
        if cfg.device == "auto" {
            if let Some(cam) = camss::discover() {
                let capture = CamssCapture::open(&cam).map_err(Error::Camera)?;
                return Ok(Self::Camss {
                    capture,
                    rotate: cfg.rotate,
                });
            }
            let cams = libcamera::enumerate();
            if let Some(desc) = libcamera::select(&cams, &cfg.device, cfg.rgb_fallback) {
                let capture = LibcameraCapture::open(desc).map_err(Error::Camera)?;
                return Ok(Self::Libcamera {
                    capture,
                    rotate: cfg.rotate,
                });
            }
        }
        v4l.map(Self::V4l)
    }
}

impl Source for AnyCapture {
    fn lane(&self) -> Camera {
        match self {
            Self::V4l(c) => c.lane(),
            Self::Camss { .. } => Camera::Ir,
            Self::Libcamera { capture, .. } => {
                if capture.is_ir {
                    Camera::Ir
                } else {
                    Camera::Rgb
                }
            }
        }
    }

    fn format(&self) -> Format {
        match self {
            Self::V4l(c) => c.format(),
            Self::Camss { .. } => Format::Grey,
            Self::Libcamera { capture, .. } => {
                if capture.is_ir {
                    Format::Grey
                } else {
                    Format::Xr24
                }
            }
        }
    }

    fn width(&self) -> usize {
        self.size().0 as usize
    }

    fn rotate_degrees(&self) -> u16 {
        match self {
            Self::V4l(c) => c.rotate_degrees(),
            Self::Camss { rotate, .. } | Self::Libcamera { rotate, .. } => *rotate,
        }
    }

    fn next(&mut self, timeout: Duration) -> Result<Option<Packet>, Error> {
        match self {
            Self::V4l(c) => c.next(timeout),
            Self::Camss { capture, .. } => {
                let f = capture.next_frame(timeout).map_err(Error::Camera)?;
                Ok(Some(Packet {
                    width: f.width as usize,
                    height: f.height as usize,
                    stride: f.stride as usize,
                    bytes_used: f.bytes.len(),
                    bytes: f.bytes,
                }))
            }
            Self::Libcamera { capture, .. } => {
                let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
                let f = capture.next_frame(ms).map_err(Error::Camera)?;
                let stride = if f.is_grey {
                    f.width as usize
                } else {
                    f.width as usize * 4
                };
                Ok(Some(Packet {
                    width: f.width as usize,
                    height: f.height as usize,
                    stride,
                    bytes_used: f.bytes.len(),
                    bytes: f.bytes,
                }))
            }
        }
    }

    fn meter_frame(&mut self, frame: &Frame, face: Option<Face>) {
        if let Self::V4l(c) = self {
            c.meter_frame(frame, face);
        }
    }
}

pub struct V4lCapture {
    capture: Capture,
    lane: Camera,
    format: Format,
    rotate: u16,
    try_metering: bool,
    metering: Option<Exposure>,
}

impl V4lCapture {
    pub fn size(&self) -> (u32, u32) {
        let (w, h) = self.capture.size();
        if matches!(self.rotate, 90 | 270) {
            (h, w)
        } else {
            (w, h)
        }
    }

    pub fn open(cfg: &Config) -> Result<Self, Error> {
        let (_, camera) = product_cameras(cfg, false);
        let camera = camera.ok_or(Error::NoCamera)?;
        let lane = if camera.info.is_ir {
            Camera::Ir
        } else {
            Camera::Rgb
        };
        if lane == Camera::Rgb && !cfg.rgb_fallback {
            return Err(Error::NoCamera);
        }
        let format = decode_format(lane, camera.fourcc).ok_or(Error::NoCamera)?;
        Ok(Self {
            capture: Capture::open_product_with_emitter(&camera, &cfg.emitter)
                .map_err(Error::Camera)?,
            lane,
            format,
            rotate: cfg.rotate,
            try_metering: lane == Camera::Ir && cfg.roi_metering,
            metering: None,
        })
    }
}

fn decode_format(lane: Camera, fourcc: [u8; 4]) -> Option<Format> {
    match (lane, &fourcc) {
        (Camera::Ir, b"GREY") => Some(Format::Grey),
        (Camera::Ir, b"Y16 ") => Some(Format::Y16),
        (Camera::Ir, b"YUYV") => Some(Format::IrYuyv),
        (Camera::Ir, b"MJPG") => Some(Format::IrMjpeg),
        (Camera::Rgb, b"YUYV") => Some(Format::Yuyv),
        (Camera::Rgb, b"NV12") => Some(Format::Nv12),
        (Camera::Rgb, b"XR24") => Some(Format::Xr24),
        (Camera::Rgb, b"MJPG") => Some(Format::Mjpeg),
        _ => None,
    }
}

impl Source for V4lCapture {
    fn lane(&self) -> Camera {
        self.lane
    }
    fn format(&self) -> Format {
        self.format
    }
    fn width(&self) -> usize {
        self.size().0 as usize
    }
    fn rotate_degrees(&self) -> u16 {
        self.rotate
    }

    fn next(&mut self, timeout: Duration) -> Result<Option<Packet>, Error> {
        let f = self
            .capture
            .next_product_frame(timeout)
            .map_err(Error::Camera)?;
        // v4l starts streaming in the first dequeue. Initialize the ROI now
        // and let the next captured frame pick up the new settings.
        if std::mem::take(&mut self.try_metering) {
            let (width, height) = self.capture.size();
            self.metering = self
                .capture
                .product_roi()
                .and_then(|control| Exposure::new(control, width, height));
        }
        Ok(Some(Packet {
            width: f.width as usize,
            height: f.height as usize,
            stride: f.stride as usize,
            bytes_used: f.bytes.len(),
            bytes: f.bytes,
        }))
    }

    fn meter_frame(&mut self, frame: &Frame, face: Option<Face>) {
        if let Some(metering) = self.metering.as_mut()
            && !metering.update(frame, face.map(|face| face.bounds))
        {
            self.metering = None;
        }
    }
}

pub(super) enum Read {
    Frame(Frame),
    Unusable,
    End,
    Deadline,
}

pub(super) const CAPTURE_WAIT: Duration = Duration::from_millis(500);

pub(super) struct Frames<S> {
    pub source: S,
    decoder: Decoder,
    format: Format,
    lane: Camera,
}

impl<S: Source> Frames<S> {
    pub fn new(source: S) -> Result<Self, Error> {
        let lane = source.lane();
        let format = source.format();
        let ir = matches!(
            format,
            Format::Grey | Format::Y16 | Format::IrYuyv | Format::IrMjpeg
        );
        if (lane == Camera::Ir) != ir || source.width() == 0 {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            source,
            decoder: Decoder::default(),
            format,
            lane,
        })
    }

    pub fn read(&mut self, timeout: Duration) -> Result<Read, Error> {
        let Some(p) = self.source.next(timeout.min(CAPTURE_WAIT))? else {
            return Ok(Read::End);
        };
        let layout = Layout {
            width: p.width,
            height: p.height,
            stride: p.stride,
            format: self.format,
        };
        let rotate = self.source.rotate_degrees();
        Ok(match self.decoder.decode(layout, &p.bytes, p.bytes_used) {
            Ok(frame) => Read::Frame(frame.rotate(rotate)),
            Err(_) => Read::Unusable,
        })
    }

    /// A bounded dequeue can time out on the final, shortened poll. The
    /// stream cannot be retried after that error; terminate at the caller's
    /// deadline without discarding earlier observations. Other capture
    /// errors remain fatal.
    pub fn read_until(&mut self, remaining: Duration) -> Result<Read, Error> {
        match self.read(remaining) {
            Err(Error::Camera(faceid_core::Error::Io(e)))
                if remaining <= CAPTURE_WAIT && e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(Read::Deadline)
            }
            result => result,
        }
    }

    /// Retain the donor's exact short-circuit: one lit frame opens the gate,
    /// and a decode failure gives no verdict rather than a shutter decision.
    pub fn preflight(
        &mut self,
        frames: u32,
        poll: &mut impl FnMut() -> Control,
    ) -> Result<Option<Stop>, Error> {
        if frames > 60 {
            return Err(Error::InvalidConfig);
        }
        if frames == 0 {
            return Ok(None);
        }
        let deadline = Instant::now() + Duration::from_millis(2500);
        let mut probe = CoverProbe::with_frames(frames);
        while !probe.settled() {
            if let Some(stop) = poll().stop() {
                return Ok(Some(stop));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let packet = self.read(left)?;
            if let Some(stop) = poll().stop() {
                return Ok(Some(stop));
            }
            let Read::Frame(frame) = packet else {
                return Ok(None);
            };
            let (width, height) = frame.size();
            probe.observe(grid_mean(&Grey {
                width: width as u32,
                height: height as u32,
                data: frame.grey().to_vec(),
            }));
        }
        Ok(probe.covered().then_some(Stop::Covered))
    }

    pub fn lane(&self) -> Camera {
        self.lane
    }
}

#[derive(Default)]
pub(super) struct Qualification {
    level: f64,
}

impl Qualification {
    pub fn usable(&mut self, frame: &Frame, lane: Camera) -> bool {
        if lane == Camera::Rgb {
            let sum: u64 = frame.grey().iter().map(|v| u64::from(*v)).sum();
            return sum >= frame.grey().len() as u64 * 12;
        }
        let mean = area_mean(frame);
        if mean < 3.0 || (self.level > 0.0 && mean < self.level * 0.45) {
            return false;
        }
        self.level = if self.level <= 0.0 {
            mean
        } else {
            self.level * 0.7 + mean * 0.3
        };
        true
    }
}

/// Mean of an area-downsampled 64×40 plane, quantized to 8-bit per cell as
/// in the reference. Integer pixel overlap avoids floating-point drift at
/// area boundaries. For sub-grid fixtures, use the donor grid sampler.
fn area_mean(frame: &Frame) -> f64 {
    const W: usize = 64;
    const H: usize = 40;
    let (w, h) = frame.size();
    if w < W || h < H {
        return f64::from(grid_mean(&Grey {
            width: w as u32,
            height: h as u32,
            data: frame.grey().to_vec(),
        }));
    }
    let mut sum = 0.0;
    for y in 0..H {
        let (top, bottom) = (y * h, (y + 1) * h);
        for x in 0..W {
            let (left, right) = (x * w, (x + 1) * w);
            let mut weighted = 0_u64;
            for sy in top / H..bottom.div_ceil(H) {
                let rows = bottom.min((sy + 1) * H) - top.max(sy * H);
                for sx in left / W..right.div_ceil(W) {
                    let cols = right.min((sx + 1) * W) - left.max(sx * W);
                    weighted += u64::from(frame.grey()[sy * w + sx]) * (rows * cols) as u64;
                }
            }
            sum += (weighted as f64 / (w * h) as f64).round_ties_even();
        }
    }
    sum / (W * H) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_mapping_requires_the_selected_lane() {
        assert_eq!(decode_format(Camera::Ir, *b"YUYV"), Some(Format::IrYuyv));
        assert_eq!(decode_format(Camera::Ir, *b"MJPG"), Some(Format::IrMjpeg));
        assert_eq!(decode_format(Camera::Rgb, *b"YUYV"), Some(Format::Yuyv));
        assert_eq!(decode_format(Camera::Rgb, *b"XR24"), Some(Format::Xr24));
        assert_eq!(decode_format(Camera::Ir, *b"XR24"), None);
        assert_eq!(decode_format(Camera::Ir, *b"NV12"), None);
        assert_eq!(decode_format(Camera::Rgb, *b"GREY"), None);
    }

    #[test]
    fn frames_rejects_mjpeg_on_ir_and_accepts_ir_mjpeg() {
        struct Dummy(Camera, Format);
        impl Source for Dummy {
            fn lane(&self) -> Camera {
                self.0
            }
            fn format(&self) -> Format {
                self.1
            }
            fn width(&self) -> usize {
                640
            }
            fn next(&mut self, _: Duration) -> Result<Option<Packet>, Error> {
                Ok(None)
            }
        }
        assert!(matches!(
            Frames::new(Dummy(Camera::Ir, Format::Mjpeg)),
            Err(Error::InvalidConfig)
        ));
        assert!(Frames::new(Dummy(Camera::Ir, Format::IrMjpeg)).is_ok());
        assert!(matches!(
            Frames::new(Dummy(Camera::Rgb, Format::IrMjpeg)),
            Err(Error::InvalidConfig)
        ));
        assert!(Frames::new(Dummy(Camera::Rgb, Format::Mjpeg)).is_ok());
    }

    #[test]
    fn original_illumination_floor_and_rolling_level() {
        let flat = |v| Frame::from_bgr(128, 80, vec![v; 128 * 80 * 3]).unwrap();
        let mut q = Qualification::default();
        assert!(!q.usable(&flat(2), Camera::Ir));
        assert!(q.usable(&flat(100), Camera::Ir));
        assert!(!q.usable(&flat(44), Camera::Ir));
        assert!(q.usable(&flat(45), Camera::Ir));
        assert!(!q.usable(&flat(11), Camera::Rgb));
        assert!(q.usable(&flat(12), Camera::Rgb));
    }

    #[test]
    fn only_final_poll_timeout_finishes_capture() {
        struct Failed(std::io::ErrorKind);
        impl Source for Failed {
            fn lane(&self) -> Camera {
                Camera::Ir
            }
            fn format(&self) -> Format {
                Format::Grey
            }
            fn width(&self) -> usize {
                360
            }
            fn next(&mut self, _: Duration) -> Result<Option<Packet>, Error> {
                Err(Error::Camera(faceid_core::Error::Io(self.0.into())))
            }
        }
        use std::io::ErrorKind::{Other, TimedOut};
        let mut interrupted = Frames::new(Failed(TimedOut)).unwrap();
        assert!(matches!(
            interrupted.read_until(Duration::from_millis(25)),
            Ok(Read::Deadline)
        ));
        assert!(interrupted.read_until(Duration::from_secs(1)).is_err());
        assert!(interrupted.read(CAPTURE_WAIT).is_err());
        let mut broken = Frames::new(Failed(Other)).unwrap();
        assert!(broken.read_until(Duration::from_millis(25)).is_err());
    }
}
