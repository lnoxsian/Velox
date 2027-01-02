//! Conversion of transmitted payloads into premultiplied pixels, with bounded memory use.

use super::command::PixelFormat;
use super::{GraphicsError, ImageData, MAX_IMAGE_BYTES, checked_pixel_count};
use std::borrow::Cow;
use std::io::Read;

const BAD_PNG: GraphicsError = GraphicsError::new("EBADPNG", "invalid PNG data");
const BAD_ZLIB: GraphicsError = GraphicsError::invalid("invalid zlib data");
const NO_DATA: GraphicsError = GraphicsError::new("ENODATA", "insufficient image data");

/// A complete payload that has not been decoded yet.
pub struct EncodedImage {
    pub format: PixelFormat,
    pub zlib: bool,
    /// Size given by the client, only used by the raw formats.
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl EncodedImage {
    /// Size of the image, if it can be told without decoding.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        if self.format != PixelFormat::Png {
            return Some((self.width, self.height));
        }
        let header = self.data.first_chunk::<24>().filter(|_| !self.zlib)?;
        let (signature, size) = header.split_at(16);
        if signature != b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR" {
            return None;
        }
        let number = |bytes: &[u8]| bytes.iter().fold(0, |n, &b| n << 8 | u32::from(b));
        Some((number(&size[..4]), number(&size[4..])))
    }

    pub fn decode(&self) -> Result<ImageData, GraphicsError> {
        decode_image(self.format, self.zlib, self.width, self.height, &self.data)
    }
}

/// Decodes a complete payload. `width`/`height` are only used by the raw formats.
pub fn decode_image(
    format: PixelFormat,
    zlib: bool,
    width: u32,
    height: u32,
    data: &[u8],
) -> Result<ImageData, GraphicsError> {
    match format {
        PixelFormat::Png => {
            if zlib {
                decode_png(&inflate(data, MAX_IMAGE_BYTES)?)
            } else {
                decode_png(data)
            }
        }
        PixelFormat::Rgb => decode_raw::<3>(zlib, width, height, data, |&[r, g, b]| {
            pack_opaque(r, g, b)
        }),
        PixelFormat::Rgba => decode_raw::<4>(zlib, width, height, data, |&[r, g, b, a]| {
            premultiply(r, g, b, a)
        }),
    }
}

/// Number of payload bytes needed for a raw image, or the overall cap when it is not known.
pub fn payload_limit(format: PixelFormat, zlib: bool, width: u32, height: u32) -> usize {
    let bytes_per_pixel = match format {
        PixelFormat::Rgb => 3,
        PixelFormat::Rgba => 4,
        PixelFormat::Png => return MAX_IMAGE_BYTES,
    };
    match checked_pixel_count(width, height) {
        Ok(count) if !zlib => count * bytes_per_pixel,
        _ => MAX_IMAGE_BYTES,
    }
}

#[inline(always)]
fn pack_opaque(r: u8, g: u8, b: u8) -> u32 {
    u32::from_be_bytes([0xFF, r, g, b])
}

#[inline(always)]
pub(super) fn premultiply(r: u8, g: u8, b: u8, a: u8) -> u32 {
    let scale = |c: u8| ((u32::from(c) * u32::from(a) + 127) / 255) as u8;
    u32::from_be_bytes([a, scale(r), scale(g), scale(b)])
}

fn inflate(data: &[u8], limit: usize) -> Result<Vec<u8>, GraphicsError> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .take(limit as u64)
        .read_to_end(&mut out)
        .map_err(|_| BAD_ZLIB)?;
    Ok(out)
}

fn decode_raw<const N: usize>(
    zlib: bool,
    width: u32,
    height: u32,
    data: &[u8],
    convert: impl Fn(&[u8; N]) -> u32,
) -> Result<ImageData, GraphicsError> {
    let needed = checked_pixel_count(width, height)? * N;
    let data = if zlib {
        Cow::Owned(inflate(data, needed)?)
    } else {
        Cow::Borrowed(data)
    };
    let pixels = data.get(..needed).ok_or(NO_DATA)?;
    let (pixels, _) = pixels.as_chunks::<N>();
    Ok(ImageData::new(width, height, pixels.iter().map(convert).collect()))
}

fn decode_png(data: &[u8]) -> Result<ImageData, GraphicsError> {
    let limits = png::Limits {
        bytes: MAX_IMAGE_BYTES,
    };
    let mut decoder = png::Decoder::new_with_limits(data, limits);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|_| BAD_PNG)?;
    let (width, height, interlaced) = {
        let info = reader.info();
        (info.width, info.height, info.interlaced)
    };
    let count = checked_pixel_count(width, height)?;
    let (color, depth) = reader.output_color_type();
    if depth != png::BitDepth::Eight {
        return Err(BAD_PNG);
    }

    let mut pixels = Vec::with_capacity(count);
    if interlaced {
        let mut frame = vec![0; reader.output_buffer_size()];
        reader.next_frame(&mut frame).map_err(|_| BAD_PNG)?;
        append_png_pixels(color, &frame, &mut pixels)?;
    } else {
        // Row by row, so the decoded image is never held twice.
        while let Some(row) = reader.next_row().map_err(|_| BAD_PNG)? {
            append_png_pixels(color, row.data(), &mut pixels)?;
        }
    }
    if pixels.len() != count {
        return Err(BAD_PNG);
    }
    Ok(ImageData::new(width, height, pixels))
}

fn append_png_pixels(
    color: png::ColorType,
    data: &[u8],
    out: &mut Vec<u32>,
) -> Result<(), GraphicsError> {
    match color {
        png::ColorType::Rgba => {
            out.extend(data.as_chunks().0.iter().map(|&[r, g, b, a]| premultiply(r, g, b, a)));
        }
        png::ColorType::Rgb => {
            out.extend(data.as_chunks().0.iter().map(|&[r, g, b]| pack_opaque(r, g, b)));
        }
        png::ColorType::GrayscaleAlpha => {
            out.extend(data.as_chunks().0.iter().map(|&[v, a]| premultiply(v, v, v, a)));
        }
        png::ColorType::Grayscale => out.extend(data.iter().map(|&v| pack_opaque(v, v, v))),
        // EXPAND converts palettes to RGB(A).
        png::ColorType::Indexed => return Err(BAD_PNG),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn png_bytes(color: png::ColorType, depth: png::BitDepth, w: u32, h: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, w, h);
        encoder.set_color(color);
        encoder.set_depth(depth);
        if color == png::ColorType::Indexed {
            encoder.set_palette(vec![255, 0, 0, 0, 0, 255]);
            encoder.set_trns(vec![255, 0]);
        }
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(data).unwrap();
        writer.finish().unwrap();
        out
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn png(data: &[u8]) -> Result<ImageData, GraphicsError> {
        decode_image(PixelFormat::Png, false, 0, 0, data)
    }

    #[test]
    fn decodes_raw_formats() {
        let rgb = decode_image(PixelFormat::Rgb, false, 2, 1, &[1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(&rgb.pixels[..], &[0xFF010203, 0xFF040506]);
        assert!(rgb.opaque);
        let rgba = decode_image(PixelFormat::Rgba, false, 1, 1, &[255, 100, 0, 128]).unwrap();
        assert_eq!(&rgba.pixels[..], &[0x80803200]);
        assert!(!rgba.opaque);
        let packed = zlib(&[1, 2, 3, 4, 5, 6]);
        let rgb = decode_image(PixelFormat::Rgb, true, 2, 1, &packed).unwrap();
        assert_eq!(&rgb.pixels[..], &[0xFF010203, 0xFF040506]);
    }

    #[test]
    fn decodes_png_color_types() {
        use png::{BitDepth::*, ColorType::*};
        let cases: [(_, _, &[u8], [u32; 2]); 6] = [
            (Rgb, Eight, &[9, 8, 7, 6, 5, 4], [0xFF090807, 0xFF060504]),
            (Rgba, Eight, &[9, 8, 7, 255, 6, 5, 4, 0], [0xFF090807, 0]),
            (Grayscale, Eight, &[9, 200], [0xFF090909, 0xFFC8C8C8]),
            (GrayscaleAlpha, Eight, &[9, 255, 200, 0], [0xFF090909, 0]),
            (Grayscale, Sixteen, &[9, 0, 200, 0], [0xFF090909, 0xFFC8C8C8]),
            (Indexed, Eight, &[0, 1], [0xFFFF0000, 0]),
        ];
        for (color, depth, data, expected) in cases {
            let image = png(&png_bytes(color, depth, 2, 1, data)).unwrap();
            assert_eq!(&image.pixels[..], &expected, "{color:?} {depth:?}");
        }
    }

    #[test]
    fn dimensions_come_from_the_header() {
        let data = png_bytes(png::ColorType::Grayscale, png::BitDepth::Eight, 300, 2, &[0; 600]);
        let image = |format, zlib, data| EncodedImage { format, zlib, width: 7, height: 8, data };
        assert_eq!(image(PixelFormat::Png, false, data.clone()).dimensions(), Some((300, 2)));
        assert_eq!(image(PixelFormat::Png, true, data.clone()).dimensions(), None);
        assert_eq!(image(PixelFormat::Png, false, data[..20].to_vec()).dimensions(), None);
        assert_eq!(image(PixelFormat::Png, false, vec![0; 100]).dimensions(), None);
        assert_eq!(image(PixelFormat::Rgb, false, Vec::new()).dimensions(), Some((7, 8)));
    }

    #[test]
    fn truncated_and_corrupt_png_never_panics() {
        let data: Vec<u8> = (0..16 * 16 * 3).map(|i| (i * 7) as u8).collect();
        let good = png_bytes(png::ColorType::Rgb, png::BitDepth::Eight, 16, 16, &data);
        assert!(png(&good).is_ok());
        for len in 0..good.len() - 16 {
            assert!(png(&good[..len]).is_err(), "truncated at {len}");
        }
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0x55;
            let _ = png(&bad);
        }
    }

    #[test]
    fn rejects_oversized_and_short_images() {
        let code = |r: Result<ImageData, GraphicsError>| r.unwrap_err().code;
        let raw = |w, h, d: &[u8]| decode_image(PixelFormat::Rgba, false, w, h, d);
        assert_eq!(code(raw(0, 5, &[])), "EINVAL");
        assert_eq!(code(raw(u32::MAX, u32::MAX, &[])), "EFBIG");
        assert_eq!(code(raw(10_000, 10_000, &[])), "EFBIG");
        assert_eq!(code(raw(2, 2, &[0; 15])), "ENODATA");

        // Header claims a huge image: rejected from IHDR alone.
        let mut huge = png_bytes(png::ColorType::Grayscale, png::BitDepth::Eight, 1, 1, &[0]);
        huge[16..24].copy_from_slice(&[0, 0, 0xFF, 0xFF, 0, 0, 0xFF, 0xFF]);
        let crc = flate2::Crc::new();
        let mut crc = crc;
        crc.update(&huge[12..29]);
        huge[29..33].copy_from_slice(&crc.sum().to_be_bytes());
        assert_eq!(code(png(&huge)), "EFBIG");

        // A small bomb only inflates as far as the declared size.
        let bomb = zlib(&vec![0; 8 * 1024 * 1024]);
        let image = decode_image(PixelFormat::Rgba, true, 2, 2, &bomb).unwrap();
        assert_eq!(image.pixels.len(), 4);
        assert_eq!(inflate(&bomb, 100).unwrap().len(), 100);
    }
}
