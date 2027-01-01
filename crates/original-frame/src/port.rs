//! Offline translation of original omaFace's decoded camera and color inputs.

#[doc(hidden)]
pub mod cnn;
mod jpeg;
#[doc(hidden)]
pub mod onnx;
mod warp;

pub use warp::{Border, warp_bgr, warp_bgr_to_rgb_f32};

const MAX_PIXELS: usize = 4096 * 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Grey,
    Y16,
    /// Explicitly selected IR YUYV. Only the luma byte is used.
    IrYuyv,
    /// Explicitly selected IR MJPEG (e.g. packed 10-bit YUYV sensors).
    IrMjpeg,
    Yuyv,
    Nv12,
    Xr24,
    Mjpeg,
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub width: usize,
    pub height: usize,
    /// Bytes per row of the first plane, or zero for the format's minimum.
    pub stride: usize,
    pub format: Format,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    InvalidDimensions,
    InvalidStride,
    ShortBuffer,
    InvalidJpeg,
    NotAligned,
    InvalidTransform,
}

pub struct Frame {
    width: usize,
    height: usize,
    /// Packed, top-down B, G, R, as in the original camera model.
    bgr: Vec<u8>,
    /// Packed 8-bit luma for the shared shutter probe, preview and metering.
    grey: Vec<u8>,
}

pub struct Tensor {
    pub shape: [usize; 4],
    pub values: Vec<f32>,
}

impl Frame {
    pub fn from_bgr(width: usize, height: usize, bgr: Vec<u8>) -> Result<Self, FrameError> {
        if bgr.len() != pixel_count(width, height)? * 3 {
            return Err(FrameError::ShortBuffer);
        }
        let grey = bgr
            .as_chunks::<3>()
            .0
            .iter()
            .map(|pixel| luma(pixel[0], pixel[1], pixel[2]))
            .collect();
        Ok(Self {
            width,
            height,
            bgr,
            grey,
        })
    }

    pub fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    pub fn bgr(&self) -> &[u8] {
        &self.bgr
    }

    pub fn grey(&self) -> &[u8] {
        &self.grey
    }

    /// Rotate the frame clockwise by `0`, `90`, `180`, or `270` degrees.
    /// Other angles leave the frame untouched.
    pub fn rotate(self, degrees: u16) -> Self {
        let (w, h) = (self.width, self.height);
        match degrees {
            90 => {
                let mut bgr = vec![0u8; self.bgr.len()];
                let mut grey = vec![0u8; self.grey.len()];
                let (nw, nh) = (h, w);
                for y in 0..h {
                    let nx = h - 1 - y;
                    for x in 0..w {
                        let ny = x;
                        let src = y * w + x;
                        let dst = ny * nw + nx;
                        grey[dst] = self.grey[src];
                        bgr[dst * 3..dst * 3 + 3].copy_from_slice(&self.bgr[src * 3..src * 3 + 3]);
                    }
                }
                Self {
                    width: nw,
                    height: nh,
                    bgr,
                    grey,
                }
            }
            180 => {
                let mut bgr = vec![0u8; self.bgr.len()];
                let mut grey = vec![0u8; self.grey.len()];
                let n = w * h;
                for i in 0..n {
                    let dst = n - 1 - i;
                    grey[dst] = self.grey[i];
                    bgr[dst * 3..dst * 3 + 3].copy_from_slice(&self.bgr[i * 3..i * 3 + 3]);
                }
                Self {
                    width: w,
                    height: h,
                    bgr,
                    grey,
                }
            }
            270 => {
                let mut bgr = vec![0u8; self.bgr.len()];
                let mut grey = vec![0u8; self.grey.len()];
                let (nw, nh) = (h, w);
                for y in 0..h {
                    let nx = y;
                    for x in 0..w {
                        let ny = w - 1 - x;
                        let src = y * w + x;
                        let dst = ny * nw + nx;
                        grey[dst] = self.grey[src];
                        bgr[dst * 3..dst * 3 + 3].copy_from_slice(&self.bgr[src * 3..src * 3 + 3]);
                    }
                }
                Self {
                    width: nw,
                    height: nh,
                    bgr,
                    grey,
                }
            }
            _ => self,
        }
    }

    pub fn yunet_input(&self) -> Result<Tensor, FrameError> {
        let mut values = Vec::new();
        let shape = self.write_yunet_nchw(&mut values)?;
        Ok(Tensor { shape, values })
    }

    #[doc(hidden)]
    pub fn write_yunet_nchw(&self, values: &mut Vec<f32>) -> Result<[usize; 4], FrameError> {
        let pad_w = self.width.next_multiple_of(32);
        let pad_h = self.height.next_multiple_of(32);
        let plane = pixel_count(pad_w, pad_h)?;
        let len = plane.checked_mul(3).ok_or(FrameError::InvalidDimensions)?;
        if values.len() != len {
            values.resize(len, 0.0);
        }
        Self::fill_planar(
            &self.bgr,
            self.width,
            self.height,
            pad_w,
            [0, 1, 2],
            plane,
            values,
        )?;
        Ok([1, 3, pad_h, pad_w])
    }

    /// Packs an existing 112×112 aligned crop. Alignment itself is a later unit.
    pub fn sface_input(&self) -> Result<Tensor, FrameError> {
        if (self.width, self.height) != (112, 112) {
            return Err(FrameError::NotAligned);
        }
        self.planar(112, 112, [2, 1, 0])
    }

    #[doc(hidden)]
    pub fn write_rgb_f32_nhwc(&self, out: &mut [f32]) -> Result<(), FrameError> {
        let count = self.width * self.height * 3;
        if out.len() != count {
            return Err(FrameError::InvalidDimensions);
        }
        for (dst, px) in out
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(self.bgr.as_chunks::<3>().0)
        {
            dst[0] = f32::from(px[2]);
            dst[1] = f32::from(px[1]);
            dst[2] = f32::from(px[0]);
        }
        Ok(())
    }

    fn planar(&self, width: usize, height: usize, order: [usize; 3]) -> Result<Tensor, FrameError> {
        let plane = pixel_count(width, height)?;
        let mut values = vec![0.0; plane * 3];
        Self::fill_planar(
            &self.bgr,
            self.width,
            self.height,
            width,
            order,
            plane,
            &mut values,
        )?;
        Ok(Tensor {
            shape: [1, 3, height, width],
            values,
        })
    }

    fn fill_planar(
        bgr: &[u8],
        src_w: usize,
        src_h: usize,
        stride_w: usize,
        order: [usize; 3],
        plane: usize,
        values: &mut [f32],
    ) -> Result<(), FrameError> {
        let expected_bgr = src_h
            .checked_mul(src_w)
            .and_then(|n| n.checked_mul(3))
            .ok_or(FrameError::InvalidDimensions)?;
        if bgr.len() != expected_bgr {
            return Err(FrameError::InvalidDimensions);
        }
        let (p0, rest) = values.split_at_mut(plane);
        let (p1, p2) = rest.split_at_mut(plane);
        let [c0, c1, c2] = order;
        #[cfg(target_arch = "x86_64")]
        let use_avx2 =
            is_x86_feature_detected!("avx2") && (order == [0, 1, 2] || order == [2, 1, 0]);
        for (y, row) in bgr.chunks_exact(src_w * 3).enumerate() {
            let off = y * stride_w;
            let o0 = &mut p0[off..off + src_w];
            let o1 = &mut p1[off..off + src_w];
            let o2 = &mut p2[off..off + src_w];
            #[cfg(target_arch = "x86_64")]
            if use_avx2 {
                // SAFETY: runtime check confirms AVX2 and row/o* lengths match src_w.
                unsafe {
                    fill_planar_row_avx2(row, src_w, order[0] == 2, o0, o1, o2);
                }
                if stride_w > src_w {
                    p0[off + src_w..off + stride_w].fill(0.0);
                    p1[off + src_w..off + stride_w].fill(0.0);
                    p2[off + src_w..off + stride_w].fill(0.0);
                }
                continue;
            }
            for (x, pixel) in row.as_chunks::<3>().0.iter().enumerate() {
                o0[x] = f32::from(pixel[c0]);
                o1[x] = f32::from(pixel[c1]);
                o2[x] = f32::from(pixel[c2]);
            }
            if stride_w > src_w {
                p0[off + src_w..off + stride_w].fill(0.0);
                p1[off + src_w..off + stride_w].fill(0.0);
                p2[off + src_w..off + stride_w].fill(0.0);
            }
        }
        let tail = src_h * stride_w;
        if tail < plane {
            p0[tail..plane].fill(0.0);
            p1[tail..plane].fill(0.0);
            p2[tail..plane].fill(0.0);
        }
        Ok(())
    }
}

/// Reuse for one capture session. A Y16 scale only widens during the session.
#[derive(Default)]
pub struct Decoder {
    y16_bits: u8,
}

impl Decoder {
    pub fn decode(
        &mut self,
        layout: Layout,
        buffer: &[u8],
        bytes_used: usize,
    ) -> Result<Frame, FrameError> {
        let Layout {
            width,
            height,
            stride,
            format,
        } = layout;
        let count = pixel_count(width, height)?;
        let data = buffer.get(..bytes_used).ok_or(FrameError::ShortBuffer)?;
        if matches!(format, Format::Mjpeg | Format::IrMjpeg) {
            let (width, height, bgr) = jpeg::decode(data)?;
            let frame = Frame::from_bgr(width, height, bgr)?;
            if format == Format::IrMjpeg {
                let count = pixel_count(frame.width, frame.height)?;
                let mut monochrome = vec![0; count * 3];
                for (dst, &value) in monochrome.as_chunks_mut::<3>().0.iter_mut().zip(&frame.grey) {
                    *dst = [value; 3];
                }
                return Ok(Frame {
                    width: frame.width,
                    height: frame.height,
                    bgr: monochrome,
                    grey: frame.grey,
                });
            }
            return Ok(frame);
        }

        let even_width = width.is_multiple_of(2);
        if (format == Format::Yuyv && !even_width)
            || (format == Format::Nv12 && (!even_width || !height.is_multiple_of(2)))
        {
            return Err(FrameError::InvalidDimensions);
        }
        let row = if format == Format::Xr24 {
            width * 4
        } else if matches!(format, Format::Y16 | Format::Yuyv | Format::IrYuyv) {
            width * 2
        } else {
            width
        };
        let stride = if stride == 0 { row } else { stride };
        if stride < row || (format == Format::Y16 && !stride.is_multiple_of(2)) {
            return Err(FrameError::InvalidStride);
        }
        let rows = if format == Format::Nv12 {
            height + height / 2
        } else {
            height
        };
        let required = stride
            .checked_mul(rows - 1)
            .and_then(|prefix| prefix.checked_add(row))
            .ok_or(FrameError::ShortBuffer)?;
        if data.len() < required {
            return Err(FrameError::ShortBuffer);
        }
        let mut frame = Frame {
            width,
            height,
            bgr: vec![0; count * 3],
            grey: vec![0; count],
        };
        let raw_rows = (0..height).map(|y| &data[y * stride..y * stride + row]);
        match format {
            Format::Grey => {
                for (y, row) in raw_rows.enumerate() {
                    let g_dst = &mut frame.grey[y * width..(y + 1) * width];
                    g_dst.copy_from_slice(row);
                    let b_dst = &mut frame.bgr[y * width * 3..(y + 1) * width * 3];
                    for (dst, &value) in b_dst.as_chunks_mut::<3>().0.iter_mut().zip(row) {
                        *dst = [value; 3];
                    }
                }
            }
            Format::Y16 => {
                let max = raw_rows.clone().flat_map(y16).max().unwrap_or(0);
                let bits = match max {
                    0..=1023 => 10,
                    1024..=4095 => 12,
                    _ => 16,
                };
                self.y16_bits = self.y16_bits.max(bits);
                let scale = (255.0 / f64::from((1_u32 << self.y16_bits) - 1)) as f32;
                for (y, row) in raw_rows.enumerate() {
                    let g_dst = &mut frame.grey[y * width..(y + 1) * width];
                    let b_dst = &mut frame.bgr[y * width * 3..(y + 1) * width * 3];
                    for (x, value) in y16(row).enumerate() {
                        let px = (f32::from(value) * scale).round_ties_even() as u8;
                        g_dst[x] = px;
                        b_dst[x * 3..x * 3 + 3].copy_from_slice(&[px; 3]);
                    }
                }
            }
            Format::IrYuyv => {
                for (y, row) in raw_rows.enumerate() {
                    let g_dst = &mut frame.grey[y * width..(y + 1) * width];
                    let b_dst = &mut frame.bgr[y * width * 3..(y + 1) * width * 3];
                    for (x, &value) in row.iter().step_by(2).enumerate() {
                        g_dst[x] = value;
                        b_dst[x * 3..x * 3 + 3].copy_from_slice(&[value; 3]);
                    }
                }
            }
            Format::Yuyv => {
                decode_yuyv_rows(data, width, height, stride, &mut frame.bgr, &mut frame.grey);
            }
            Format::Nv12 => {
                let uv_start = stride * height;
                for (y, row) in raw_rows.enumerate() {
                    let uv = uv_start + y / 2 * stride;
                    let g_dst = &mut frame.grey[y * width..(y + 1) * width];
                    let b_dst = &mut frame.bgr[y * width * 3..(y + 1) * width * 3];
                    for (i, pair) in row.as_chunks::<2>().0.iter().enumerate() {
                        let c = chroma(data[uv + i * 2], data[uv + i * 2 + 1]);
                        let (b0, g0, r0, l0) = color_bgr_luma(pair[0], c);
                        let (b1, g1, r1, l1) = color_bgr_luma(pair[1], c);
                        g_dst[i * 2] = l0;
                        g_dst[i * 2 + 1] = l1;
                        b_dst[i * 6..i * 6 + 6].copy_from_slice(&[b0, g0, r0, b1, g1, r1]);
                    }
                }
            }
            Format::Xr24 => {
                for (y, row) in raw_rows.enumerate() {
                    let g_dst = &mut frame.grey[y * width..(y + 1) * width];
                    let b_dst = &mut frame.bgr[y * width * 3..(y + 1) * width * 3];
                    for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                        let [b, g, r, _] = *pixel;
                        g_dst[x] = luma(b, g, r);
                        b_dst[x * 3..x * 3 + 3].copy_from_slice(&[b, g, r]);
                    }
                }
            }
            Format::Mjpeg | Format::IrMjpeg => return Err(FrameError::InvalidJpeg),
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xr24_decodes_bgr_and_luma_with_stride() {
        // 2x2 BGRX with 4 bytes of row padding (stride = 12).
        let buf: Vec<u8> = vec![
            10, 20, 30, 255, 40, 50, 60, 0, 99, 99, 99, 99, // row 0 + pad
            70, 80, 90, 255, 100, 110, 120, 0, 88, 88, 88, 88, // row 1 + pad
        ];
        let mut decoder = Decoder::default();
        let frame = decoder
            .decode(
                Layout {
                    width: 2,
                    height: 2,
                    stride: 12,
                    format: Format::Xr24,
                },
                &buf,
                buf.len(),
            )
            .unwrap();
        assert_eq!(frame.size(), (2, 2));
        assert_eq!(
            frame.bgr(),
            &[10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120]
        );
        assert_eq!(
            frame.grey(),
            &[
                luma(10, 20, 30),
                luma(40, 50, 60),
                luma(70, 80, 90),
                luma(100, 110, 120)
            ]
        );
        assert_eq!(
            decoder
                .decode(
                    Layout {
                        width: 2,
                        height: 2,
                        stride: 12,
                        format: Format::Xr24,
                    },
                    &buf,
                    buf.len() - 5,
                )
                .err(),
            Some(FrameError::ShortBuffer)
        );
    }

    #[test]
    fn rotate_handles_quarter_and_half_turns() {
        // 3x2 pixels with distinct B values 0..6.
        let bgr = vec![
            0, 0, 0, 1, 0, 0, 2, 0, 0, // row 0
            3, 0, 0, 4, 0, 0, 5, 0, 0, // row 1
        ];
        let base = Frame::from_bgr(3, 2, bgr.clone()).unwrap();
        let r90 = base.clone_for_test().rotate(90);
        assert_eq!(r90.size(), (2, 3));
        // Clockwise 90°: (0,1)=3 (0,0)=0; (1,1)=4 (1,0)=1; (2,1)=5 (2,0)=2.
        let b90: Vec<u8> = r90.bgr().chunks_exact(3).map(|p| p[0]).collect();
        assert_eq!(b90, [3, 0, 4, 1, 5, 2]);
        let r180 = base.clone_for_test().rotate(180);
        assert_eq!(r180.size(), (3, 2));
        let b180: Vec<u8> = r180.bgr().chunks_exact(3).map(|p| p[0]).collect();
        assert_eq!(b180, [5, 4, 3, 2, 1, 0]);
        let r270 = base.clone_for_test().rotate(270);
        assert_eq!(r270.size(), (2, 3));
        let b270: Vec<u8> = r270.bgr().chunks_exact(3).map(|p| p[0]).collect();
        assert_eq!(b270, [2, 5, 1, 4, 0, 3]);
        assert_eq!(r90.rotate(270).bgr(), bgr.as_slice());
        assert_eq!(base.rotate(0).bgr(), bgr.as_slice());
    }

    #[test]
    fn ir_mjpeg_decodes_as_monochrome_while_rgb_mjpeg_keeps_color() {
        #[rustfmt::skip]
        const JPEG_2X2: &[u8] = &[
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
            0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x02,
            0x01, 0x01, 0x01, 0x02, 0x02, 0x02, 0x02, 0x02, 0x04, 0x03, 0x02, 0x02, 0x02, 0x02, 0x05, 0x04,
            0x04, 0x03, 0x04, 0x06, 0x05, 0x06, 0x06, 0x06, 0x05, 0x06, 0x06, 0x06, 0x07, 0x09, 0x08, 0x06,
            0x07, 0x09, 0x07, 0x06, 0x06, 0x08, 0x0b, 0x08, 0x09, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x06, 0x08,
            0x0b, 0x0c, 0x0b, 0x0a, 0x0c, 0x09, 0x0a, 0x0a, 0x0a, 0xff, 0xdb, 0x00, 0x43, 0x01, 0x02, 0x02,
            0x02, 0x02, 0x02, 0x02, 0x05, 0x03, 0x03, 0x05, 0x0a, 0x07, 0x06, 0x07, 0x0a, 0x0a, 0x0a, 0x0a,
            0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
            0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
            0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0xff, 0xc0, 0x00,
            0x11, 0x08, 0x00, 0x02, 0x00, 0x02, 0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01,
            0xff, 0xc4, 0x00, 0x1f, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a,
            0x0b, 0xff, 0xc4, 0x00, 0xb5, 0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05,
            0x04, 0x04, 0x00, 0x00, 0x01, 0x7d, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31,
            0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42,
            0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18,
            0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43,
            0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63,
            0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83,
            0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a,
            0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8,
            0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6,
            0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2,
            0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xff, 0xc4, 0x00, 0x1f, 0x01, 0x00, 0x03, 0x01,
            0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02,
            0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0xff, 0xc4, 0x00, 0xb5, 0x11, 0x00, 0x02,
            0x01, 0x02, 0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77, 0x00, 0x01,
            0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22,
            0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62,
            0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28,
            0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a,
            0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a,
            0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
            0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
            0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
            0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3,
            0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
            0xff, 0xda, 0x00, 0x0c, 0x03, 0x01, 0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00, 0xcf, 0xa2,
            0x8a, 0x2b, 0xf9, 0x5c, 0xfe, 0xd8, 0x3f, 0xff, 0xd9,
        ];
        let mut decoder = Decoder::default();
        let rgb_frame = decoder
            .decode(
                Layout {
                    width: 2,
                    height: 2,
                    stride: 0,
                    format: Format::Mjpeg,
                },
                JPEG_2X2,
                JPEG_2X2.len(),
            )
            .unwrap();
        assert_eq!(rgb_frame.size(), (2, 2));
        assert!(
            rgb_frame
                .bgr()
                .chunks_exact(3)
                .any(|px| px[0] != px[1] || px[1] != px[2])
        );

        let ir_frame = decoder
            .decode(
                Layout {
                    width: 2,
                    height: 2,
                    stride: 0,
                    format: Format::IrMjpeg,
                },
                JPEG_2X2,
                JPEG_2X2.len(),
            )
            .unwrap();
        assert_eq!(ir_frame.size(), (2, 2));
        assert_eq!(ir_frame.grey(), rgb_frame.grey());
        for (px, &g) in ir_frame.bgr().chunks_exact(3).zip(ir_frame.grey()) {
            assert_eq!(px, [g, g, g]);
        }
    }

    impl Frame {
        fn clone_for_test(&self) -> Self {
            Self {
                width: self.width,
                height: self.height,
                bgr: self.bgr.clone(),
                grey: self.grey.clone(),
            }
        }
    }
}

#[inline(always)]
fn color_bgr_luma(y: u8, chroma: [i32; 3]) -> (u8, u8, u8, u8) {
    let y = i32::from(y.saturating_sub(16)) * 1_220_542;
    let [b, g, r] = chroma.map(|uv| ((y + uv) >> 20).clamp(0, 255) as u8);
    (b, g, r, luma(b, g, r))
}

fn decode_yuyv_rows(
    data: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    bgr: &mut [u8],
    grey: &mut [u8],
) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        unsafe { decode_yuyv_avx2(data, width, height, stride, bgr, grey) };
        return;
    }

    let row_bytes = width * 2;
    for y in 0..height {
        let row = &data[y * stride..y * stride + row_bytes];
        let g_dst = &mut grey[y * width..(y + 1) * width];
        let b_dst = &mut bgr[y * width * 3..(y + 1) * width * 3];
        for (i, pair) in row.as_chunks::<4>().0.iter().enumerate() {
            let c = chroma(pair[1], pair[3]);
            let (b0, g0, r0, l0) = color_bgr_luma(pair[0], c);
            let (b1, g1, r1, l1) = color_bgr_luma(pair[2], c);
            g_dst[i * 2] = l0;
            g_dst[i * 2 + 1] = l1;
            b_dst[i * 6..i * 6 + 6].copy_from_slice(&[b0, g0, r0, b1, g1, r1]);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn decode_yuyv_avx2(
    data: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    bgr: &mut [u8],
    grey: &mut [u8],
) {
    use std::arch::x86_64::*;
    unsafe {
        let k16 = _mm256_set1_epi32(16);
        let k128 = _mm256_set1_epi32(128);
        let ky = _mm256_set1_epi32(1_220_542);
        let khalf = _mm256_set1_epi32(1 << 19);
        let ku_b = _mm256_set1_epi32(2_116_026);
        let ku_g = _mm256_set1_epi32(-409_993);
        let kv_g = _mm256_set1_epi32(-852_492);
        let kv_r = _mm256_set1_epi32(1_673_527);
        let k255 = _mm256_set1_epi32(255);
        let k0 = _mm256_setzero_si256();
        let kluma_b = _mm256_set1_epi32(3_735);
        let kluma_g = _mm256_set1_epi32(19_235);
        let kluma_r = _mm256_set1_epi32(9_798);
        let kluma_h = _mm256_set1_epi32(1 << 14);
        let shuf_y_lo = _mm_setr_epi8(0, -1, -1, -1, 2, -1, -1, -1, 4, -1, -1, -1, 6, -1, -1, -1);
        let shuf_y_hi = _mm_setr_epi8(
            8, -1, -1, -1, 10, -1, -1, -1, 12, -1, -1, -1, 14, -1, -1, -1,
        );
        let shuf_u_lo = _mm_setr_epi8(1, -1, -1, -1, 1, -1, -1, -1, 5, -1, -1, -1, 5, -1, -1, -1);
        let shuf_u_hi = _mm_setr_epi8(9, -1, -1, -1, 9, -1, -1, -1, 13, -1, -1, -1, 13, -1, -1, -1);
        let shuf_v_lo = _mm_setr_epi8(3, -1, -1, -1, 3, -1, -1, -1, 7, -1, -1, -1, 7, -1, -1, -1);
        let shuf_v_hi = _mm_setr_epi8(
            11, -1, -1, -1, 11, -1, -1, -1, 15, -1, -1, -1, 15, -1, -1, -1,
        );

        let k_pack = _mm_setr_epi8(0, 1, 2, 3, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1);
        let sh_b_lo = _mm_setr_epi8(0, -1, -1, 1, -1, -1, 2, -1, -1, 3, -1, -1, 4, -1, -1, 5);
        let sh_g_lo = _mm_setr_epi8(-1, 0, -1, -1, 1, -1, -1, 2, -1, -1, 3, -1, -1, 4, -1, -1);
        let sh_r_lo = _mm_setr_epi8(-1, -1, 0, -1, -1, 1, -1, -1, 2, -1, -1, 3, -1, -1, 4, -1);
        let sh_b_hi = _mm_setr_epi8(-1, -1, 6, -1, -1, 7, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1);
        let sh_g_hi = _mm_setr_epi8(5, -1, -1, 6, -1, -1, 7, -1, -1, -1, -1, -1, -1, -1, -1, -1);
        let sh_r_hi = _mm_setr_epi8(-1, 5, -1, -1, 6, -1, -1, 7, -1, -1, -1, -1, -1, -1, -1, -1);
        let _ = k_pack;

        for row in 0..height {
            let src = data.as_ptr().add(row * stride);
            let dst_b = bgr.as_mut_ptr().add(row * width * 3);
            let dst_g = grey.as_mut_ptr().add(row * width);
            let mut x = 0usize;
            while x + 8 <= width {
                let raw = _mm_loadu_si128(src.add(x * 2).cast::<__m128i>());
                let yv = _mm256_set_m128i(
                    _mm_shuffle_epi8(raw, shuf_y_hi),
                    _mm_shuffle_epi8(raw, shuf_y_lo),
                );
                let uv = _mm256_sub_epi32(
                    _mm256_set_m128i(
                        _mm_shuffle_epi8(raw, shuf_u_hi),
                        _mm_shuffle_epi8(raw, shuf_u_lo),
                    ),
                    k128,
                );
                let vv = _mm256_sub_epi32(
                    _mm256_set_m128i(
                        _mm_shuffle_epi8(raw, shuf_v_hi),
                        _mm_shuffle_epi8(raw, shuf_v_lo),
                    ),
                    k128,
                );

                let yy = _mm256_mullo_epi32(_mm256_max_epi32(_mm256_sub_epi32(yv, k16), k0), ky);
                let cb = _mm256_add_epi32(khalf, _mm256_mullo_epi32(ku_b, uv));
                let cg = _mm256_add_epi32(
                    khalf,
                    _mm256_add_epi32(_mm256_mullo_epi32(ku_g, uv), _mm256_mullo_epi32(kv_g, vv)),
                );
                let cr = _mm256_add_epi32(khalf, _mm256_mullo_epi32(kv_r, vv));

                let b = _mm256_min_epi32(
                    _mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(yy, cb), 20), k0),
                    k255,
                );
                let g = _mm256_min_epi32(
                    _mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(yy, cg), 20), k0),
                    k255,
                );
                let r = _mm256_min_epi32(
                    _mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(yy, cr), 20), k0),
                    k255,
                );

                let lum = _mm256_srli_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(
                            _mm256_mullo_epi32(b, kluma_b),
                            _mm256_mullo_epi32(g, kluma_g),
                        ),
                        _mm256_add_epi32(_mm256_mullo_epi32(r, kluma_r), kluma_h),
                    ),
                    15,
                );
                let lum_lo = _mm256_castsi256_si128(lum);
                let lum_hi = _mm256_extracti128_si256(lum, 1);
                let lum_16 = _mm_packus_epi32(lum_lo, lum_hi);
                let lum_8 = _mm_packus_epi16(lum_16, lum_16);
                std::ptr::write_unaligned(
                    dst_g.add(x).cast::<u64>(),
                    _mm_cvtsi128_si64(lum_8) as u64,
                );

                let pack8 = |v: __m256i| {
                    let p16 =
                        _mm_packus_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256(v, 1));
                    _mm_packus_epi16(p16, p16)
                };
                let b8 = pack8(b);
                let g8 = pack8(g);
                let r8 = pack8(r);
                let out_lo = _mm_or_si128(
                    _mm_shuffle_epi8(b8, sh_b_lo),
                    _mm_or_si128(_mm_shuffle_epi8(g8, sh_g_lo), _mm_shuffle_epi8(r8, sh_r_lo)),
                );
                let out_hi = _mm_or_si128(
                    _mm_shuffle_epi8(b8, sh_b_hi),
                    _mm_or_si128(_mm_shuffle_epi8(g8, sh_g_hi), _mm_shuffle_epi8(r8, sh_r_hi)),
                );
                let out_b = dst_b.add(x * 3);
                _mm_storeu_si128(out_b.cast::<__m128i>(), out_lo);
                std::ptr::write_unaligned(
                    out_b.add(16).cast::<u64>(),
                    _mm_cvtsi128_si64(out_hi) as u64,
                );
                x += 8;
            }
            while x + 2 <= width {
                let p = std::slice::from_raw_parts(src.add(x * 2), 4);
                let c = chroma(p[1], p[3]);
                let (b0, g0, r0, l0) = color_bgr_luma(p[0], c);
                let (b1, g1, r1, l1) = color_bgr_luma(p[2], c);
                *dst_g.add(x) = l0;
                *dst_g.add(x + 1) = l1;
                let out_b = dst_b.add(x * 3);
                *out_b = b0;
                *out_b.add(1) = g0;
                *out_b.add(2) = r0;
                *out_b.add(3) = b1;
                *out_b.add(4) = g1;
                *out_b.add(5) = r1;
                x += 2;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn fill_planar_row_avx2(
    row: &[u8],
    src_w: usize,
    rgb_order: bool,
    o0: &mut [f32],
    o1: &mut [f32],
    o2: &mut [f32],
) {
    use std::arch::x86_64::*;
    unsafe {
        let sb_lo = _mm_setr_epi8(0, -1, -1, -1, 3, -1, -1, -1, 6, -1, -1, -1, 9, -1, -1, -1);
        let sb_hi = _mm_setr_epi8(4, -1, -1, -1, 7, -1, -1, -1, 10, -1, -1, -1, 13, -1, -1, -1);
        let sg_lo = _mm_setr_epi8(1, -1, -1, -1, 4, -1, -1, -1, 7, -1, -1, -1, 10, -1, -1, -1);
        let sg_hi = _mm_setr_epi8(5, -1, -1, -1, 8, -1, -1, -1, 11, -1, -1, -1, 14, -1, -1, -1);
        let sr_lo = _mm_setr_epi8(2, -1, -1, -1, 5, -1, -1, -1, 8, -1, -1, -1, 11, -1, -1, -1);
        let sr_hi = _mm_setr_epi8(6, -1, -1, -1, 9, -1, -1, -1, 12, -1, -1, -1, 15, -1, -1, -1);

        let src = row.as_ptr();
        let (pb, pg, pr) = if rgb_order {
            (o2.as_mut_ptr(), o1.as_mut_ptr(), o0.as_mut_ptr())
        } else {
            (o0.as_mut_ptr(), o1.as_mut_ptr(), o2.as_mut_ptr())
        };
        let mut x = 0usize;
        while x + 8 <= src_w {
            let m0 = _mm_loadu_si128(src.add(x * 3).cast::<__m128i>());
            let m1 = _mm_loadu_si128(src.add(x * 3 + 8).cast::<__m128i>());
            let fb = _mm256_cvtepi32_ps(_mm256_set_m128i(
                _mm_shuffle_epi8(m1, sb_hi),
                _mm_shuffle_epi8(m0, sb_lo),
            ));
            let fg = _mm256_cvtepi32_ps(_mm256_set_m128i(
                _mm_shuffle_epi8(m1, sg_hi),
                _mm_shuffle_epi8(m0, sg_lo),
            ));
            let fr = _mm256_cvtepi32_ps(_mm256_set_m128i(
                _mm_shuffle_epi8(m1, sr_hi),
                _mm_shuffle_epi8(m0, sr_lo),
            ));
            _mm256_storeu_ps(pb.add(x), fb);
            _mm256_storeu_ps(pg.add(x), fg);
            _mm256_storeu_ps(pr.add(x), fr);
            x += 8;
        }
        while x < src_w {
            let p = x * 3;
            *pb.add(x) = f32::from(*src.add(p));
            *pg.add(x) = f32::from(*src.add(p + 1));
            *pr.add(x) = f32::from(*src.add(p + 2));
            x += 1;
        }
    }
}

fn pixel_count(width: usize, height: usize) -> Result<usize, FrameError> {
    width
        .checked_mul(height)
        .filter(|&n| n > 0 && n <= MAX_PIXELS)
        .ok_or(FrameError::InvalidDimensions)
}

fn y16(row: &[u8]) -> impl Iterator<Item = u16> + '_ {
    row.as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
}

// Integer BT.601 conversion used by OpenCV for YUYV and NV12. Keep this
// exact rather than substituting raw limited-range Y for detector grayscale.
fn chroma(u: u8, v: u8) -> [i32; 3] {
    let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
    let half = 1 << 19;
    [
        half + 2_116_026 * u,
        half - 409_993 * u - 852_492 * v,
        half + 1_673_527 * v,
    ]
}

fn luma(b: u8, g: u8, r: u8) -> u8 {
    ((3_735 * u32::from(b) + 19_235 * u32::from(g) + 9_798 * u32::from(r) + (1 << 14)) >> 15) as u8
}
