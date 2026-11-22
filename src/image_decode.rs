//! Bounded image decoding shared by avatars, message photos and composer previews.
//! Only decoded RGBA pixels cross to GTK; untrusted codecs run on workers.

use image::{AnimationDecoder, ImageDecoder};
use std::{
    io::Cursor,
    sync::{Arc, OnceLock},
};

#[derive(Clone, Debug)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct AnimationFrame {
    pub pixels: Pixels,
    pub delay: std::time::Duration,
}

pub enum MessageImage {
    Still(Pixels),
    Animated(Vec<AnimationFrame>),
}

impl From<Pixels> for MessageImage {
    fn from(pixels: Pixels) -> Self {
        Self::Still(pixels)
    }
}

#[derive(Clone, Copy)]
pub struct Bounds {
    pub dimension: u32,
    pub allocation: u64,
    pub thumbnail: u32,
}

pub const MESSAGE: Bounds = Bounds {
    dimension: 8192,
    allocation: 64 * 1024 * 1024,
    thumbnail: 512,
};
pub const PHOTO: Bounds = Bounds {
    thumbnail: 8192,
    ..MESSAGE
};
pub const PREVIEW: Bounds = Bounds {
    thumbnail: 144,
    ..MESSAGE
};
pub const AVATAR: Bounds = Bounds {
    dimension: 1024,
    allocation: 16 * 1024 * 1024,
    thumbnail: 96,
};

const STICKER: Bounds = Bounds {
    dimension: 32768,
    allocation: 32 * 1024 * 1024,
    thumbnail: 130,
};
const MAX_ANIMATION_FRAMES: usize = 256;
const MAX_ANIMATION_BYTES: usize = 16 * 1024 * 1024;

fn animation(
    frames: image::Frames<'_>,
    scope: &crate::session_scope::Scope,
) -> Result<MessageImage, String> {
    let mut decoded = Vec::new();
    let mut bytes = 0usize;
    for frame in frames {
        if scope.is_cancelled() {
            return Err("session cancelled".into());
        }
        if decoded.len() == MAX_ANIMATION_FRAMES {
            return Err("sticker has too many animation frames".into());
        }
        let frame = frame.map_err(|_| "invalid sticker animation".to_string())?;
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let delay = std::time::Duration::from_secs_f64(
            (f64::from(numerator) / f64::from(denominator) / 1000.0).clamp(0.02, 10.0),
        );
        let buffer = frame.into_buffer();
        validate_dimensions(buffer.width(), buffer.height(), STICKER)?;
        let buffer = if buffer.width() > STICKER.thumbnail || buffer.height() > STICKER.thumbnail {
            image::DynamicImage::ImageRgba8(buffer)
                .thumbnail(STICKER.thumbnail, STICKER.thumbnail)
                .into_rgba8()
        } else {
            buffer
        };
        bytes += buffer.len();
        if bytes > MAX_ANIMATION_BYTES {
            return Err("sticker animation exceeds the memory limit".into());
        }
        decoded.push(AnimationFrame {
            pixels: Pixels {
                width: buffer.width(),
                height: buffer.height(),
                rgba: buffer.into_raw(),
            },
            delay,
        });
    }
    if decoded.is_empty() {
        return Err("empty sticker animation".into());
    }
    Ok(MessageImage::Animated(decoded))
}

/// Zalo serves animated WebP/APNG and older strips of square PNG frames.
/// Split strips before resizing so individual frames keep their proportions.
pub fn decode_sticker(
    bytes: &[u8],
    scope: &crate::session_scope::Scope,
) -> Result<MessageImage, String> {
    if scope.is_cancelled() {
        return Err("session cancelled".into());
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let format = reader.format();
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(STICKER.dimension);
    limits.max_image_height = Some(STICKER.dimension);
    limits.max_alloc = Some(STICKER.allocation);
    reader.limits(limits.clone());
    let decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions();
    validate_dimensions(width, height, STICKER)?;
    drop(decoder);

    match format {
        Some(image::ImageFormat::WebP) => {
            let decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))
                .map_err(|e| e.to_string())?;
            if decoder.has_animation() {
                return animation(decoder.into_frames(), scope);
            }
        }
        Some(image::ImageFormat::Gif) => {
            let mut decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
                .map_err(|e| e.to_string())?;
            decoder.set_limits(limits).map_err(|e| e.to_string())?;
            return animation(decoder.into_frames(), scope);
        }
        Some(image::ImageFormat::Png) => {
            let mut decoder = image::codecs::png::PngDecoder::new(Cursor::new(bytes))
                .map_err(|e| e.to_string())?;
            decoder.set_limits(limits).map_err(|e| e.to_string())?;
            if decoder.is_apng().map_err(|e| e.to_string())? {
                return animation(
                    decoder.apng().map_err(|e| e.to_string())?.into_frames(),
                    scope,
                );
            }
        }
        _ => {}
    }
    let side = width.min(height);
    let count = width.max(height) / side;
    if format == Some(image::ImageFormat::Png) && count > 1 && width.max(height) % side == 0 {
        if count as usize > MAX_ANIMATION_FRAMES {
            return Err("sticker has too many animation frames".into());
        }
        let pixels = decode(
            bytes,
            Bounds {
                thumbnail: STICKER.dimension,
                ..STICKER
            },
        )?;
        let sheet = image::RgbaImage::from_raw(width, height, pixels.rgba)
            .ok_or("invalid sticker sprite sheet")?;
        let frames = (0..count).map(|index| {
            let (x, y) = if width > height {
                (index * side, 0)
            } else {
                (0, index * side)
            };
            Ok(image::Frame::from_parts(
                image::imageops::crop_imm(&sheet, x, y, side, side).to_image(),
                0,
                0,
                image::Delay::from_numer_denom_ms(100, 1),
            ))
        });
        return animation(image::Frames::new(Box::new(frames)), scope);
    }
    Ok(decode(bytes, STICKER)?.into())
}

pub fn validate_dimensions(width: u32, height: u32, bounds: Bounds) -> Result<(), String> {
    if width == 0 || height == 0 || width > bounds.dimension || height > bounds.dimension {
        return Err(format!(
            "image dimensions exceed {} pixels",
            bounds.dimension
        ));
    }
    if u64::from(width) * u64::from(height) * 4 > bounds.allocation {
        return Err("decoded image exceeds the memory limit".into());
    }
    Ok(())
}

pub fn decode(bytes: &[u8], bounds: Bounds) -> Result<Pixels, String> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(bounds.dimension);
    limits.max_image_height = Some(bounds.dimension);
    limits.max_alloc = Some(bounds.allocation);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|_| "invalid or oversized image".to_string())?;
    let (width, height) = decoder.dimensions();
    validate_dimensions(width, height, bounds)?;
    if decoder.total_bytes() > bounds.allocation {
        return Err("decoded image exceeds the memory limit".into());
    }
    let decoded = image::DynamicImage::from_decoder(decoder)
        .map_err(|_| "invalid or oversized image".to_string())?;
    let decoded = if width > bounds.thumbnail || height > bounds.thumbnail {
        decoded.thumbnail(bounds.thumbnail, bounds.thumbnail)
    } else {
        decoded
    };
    let rgba = decoded.into_rgba8();
    Ok(Pixels {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

pub async fn on_worker(
    bytes: Arc<[u8]>,
    bounds: Bounds,
    scope: crate::session_scope::Scope,
) -> Result<Pixels, String> {
    match on_message_worker(bytes, bounds, scope, false).await? {
        MessageImage::Still(pixels) => Ok(pixels),
        MessageImage::Animated(_) => unreachable!("still decoder"),
    }
}

pub async fn on_message_worker(
    bytes: Arc<[u8]>,
    bounds: Bounds,
    scope: crate::session_scope::Scope,
    sticker: bool,
) -> Result<MessageImage, String> {
    static DECODERS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    let permit = DECODERS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "image decoder stopped".to_string())?;
    // Keep the permit inside the blocking closure, even if its awaiting task is
    // cancelled. Otherwise cancelled decoders could bypass the concurrency cap.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if scope.is_cancelled() {
            return Err("session cancelled".into());
        }
        let pixels = if sticker {
            decode_sticker(&bytes, &scope)?
        } else {
            decode(&bytes, bounds)?.into()
        };
        if scope.is_cancelled() {
            return Err("session cancelled".into());
        }
        Ok(pixels)
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn texture(pixels: Pixels) -> gtk4::gdk::Texture {
    use gtk4::prelude::*;
    let stride = pixels.width as usize * 4;
    gtk4::gdk::MemoryTexture::new(
        pixels.width as i32,
        pixels.height as i32,
        gtk4::gdk::MemoryFormat::R8g8b8a8,
        &gtk4::glib::Bytes::from_owned(pixels.rgba),
        stride,
    )
    .upcast()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn encoded(image: image::RgbaImage, format: image::ImageFormat) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    fn frames(decoded: MessageImage) -> Vec<AnimationFrame> {
        match decoded {
            MessageImage::Animated(frames) => frames,
            MessageImage::Still(_) => panic!("animation decoded as a still"),
        }
    }

    #[test]
    fn sticker_strips_split_before_resizing_in_both_directions() {
        let scope = crate::session_scope::Scope::new();
        for vertical in [false, true] {
            let mut strip =
                image::RgbaImage::new(if vertical { 4 } else { 12 }, if vertical { 12 } else { 4 });
            for (x, y, pixel) in strip.enumerate_pixels_mut() {
                *pixel = image::Rgba([if vertical { y / 4 } else { x / 4 } as u8, 20, 30, 255]);
            }
            let decoded =
                frames(decode_sticker(&encoded(strip, image::ImageFormat::Png), &scope).unwrap());
            assert_eq!(decoded.len(), 3);
            for (index, frame) in decoded.iter().enumerate() {
                assert_eq!((frame.pixels.width, frame.pixels.height), (4, 4));
                assert_eq!(frame.pixels.rgba[0], index as u8);
                assert_eq!(frame.delay, Duration::from_millis(100));
            }
        }
        // A normal 64-frame strip exceeds the photo decoder's dimension cap.
        let decoded = frames(decode_sticker(&png(130 * 64, 130), &scope).unwrap());
        assert_eq!(decoded.len(), 64);
        assert_eq!(
            (decoded[0].pixels.width, decoded[0].pixels.height),
            (130, 130)
        );
        assert!(matches!(
            decode_sticker(&png(130, 130), &scope).unwrap(),
            MessageImage::Still(_)
        ));
    }

    fn riff_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = kind.to_vec();
        chunk.extend_from_slice(&(data.len() as u32).to_le_bytes());
        chunk.extend_from_slice(data);
        if !data.len().is_multiple_of(2) {
            chunk.push(0);
        }
        chunk
    }

    fn animated_webp() -> Vec<u8> {
        // Wrap codec-generated lossless frames in the standard animation chunks.
        let mut body = b"WEBP".to_vec();
        body.extend(riff_chunk(b"VP8X", &[0x12, 0, 0, 0, 1, 0, 0, 1, 0, 0]));
        body.extend(riff_chunk(b"ANIM", &[0; 6]));
        for (color, delay) in [(10, 40u8), (90, 170)] {
            let still = encoded(
                image::RgbaImage::from_pixel(2, 2, image::Rgba([color, 0, 0, 255])),
                image::ImageFormat::WebP,
            );
            let mut frame = vec![0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, delay, 0, 0, 2];
            frame.extend_from_slice(&still[12..]);
            body.extend(riff_chunk(b"ANMF", &frame));
        }
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend(body);
        bytes
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        let mut crc = !0u32;
        for byte in &chunk[4..] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        chunk.extend_from_slice(&(!crc).to_be_bytes());
        chunk
    }

    fn animated_png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        for (index, color, delay) in [(0u32, 10, 40u16), (1, 90, 170)] {
            let still = encoded(
                image::RgbaImage::from_pixel(2, 2, image::Rgba([color, 0, 0, 255])),
                image::ImageFormat::Png,
            );
            if index == 0 {
                bytes.extend(png_chunk(b"IHDR", &still[16..29]));
                bytes.extend(png_chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]));
            }
            let mut control = index.to_be_bytes().to_vec();
            control.extend_from_slice(&[0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
            control.extend_from_slice(&delay.to_be_bytes());
            control.extend_from_slice(&1000u16.to_be_bytes());
            control.extend_from_slice(&[0, 0]);
            bytes.extend(png_chunk(b"fcTL", &control));
            let mut offset = 8;
            let mut compressed = Vec::new();
            while offset + 12 <= still.len() {
                let length =
                    u32::from_be_bytes(still[offset..offset + 4].try_into().unwrap()) as usize;
                if &still[offset + 4..offset + 8] == b"IDAT" {
                    compressed.extend_from_slice(&still[offset + 8..offset + 8 + length]);
                }
                offset += length + 12;
            }
            if index == 0 {
                bytes.extend(png_chunk(b"IDAT", &compressed));
            } else {
                let mut data = (index * 2).to_be_bytes().to_vec();
                data.extend(compressed);
                bytes.extend(png_chunk(b"fdAT", &data));
            }
        }
        bytes.extend(png_chunk(b"IEND", &[]));
        bytes
    }

    #[test]
    fn animated_webp_apng_and_gif_preserve_frames_and_delays() {
        let mut gif = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
            for (color, delay) in [(10, 40), (90, 170)] {
                encoder
                    .encode_frame(image::Frame::from_parts(
                        image::RgbaImage::from_pixel(2, 2, image::Rgba([color, 0, 0, 255])),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(delay, 1),
                    ))
                    .unwrap();
            }
        }
        let scope = crate::session_scope::Scope::new();
        for bytes in [animated_webp(), animated_png(), gif] {
            let decoded = frames(decode_sticker(&bytes, &scope).unwrap());
            assert_eq!(decoded.len(), 2);
            assert_eq!(decoded[0].pixels.rgba[0], 10);
            assert_eq!(decoded[1].pixels.rgba[0], 90);
            assert_eq!(decoded[0].delay, Duration::from_millis(40));
            assert_eq!(decoded[1].delay, Duration::from_millis(170));
        }
    }

    #[test]
    fn sticker_animation_rejects_excessive_frames_memory_and_cancelled_work() {
        let scope = crate::session_scope::Scope::new();
        assert!(decode_sticker(b"not an image", &scope).is_err());
        assert!(decode_sticker(&png(257, 1), &scope).is_err());
        let oversized = (0..250).map(|_| Ok(image::Frame::new(image::RgbaImage::new(130, 130))));
        let error = animation(image::Frames::new(Box::new(oversized)), &scope)
            .err()
            .unwrap();
        assert!(error.contains("memory limit"));
        scope.cancel();
        assert!(decode_sticker(&png(8, 8), &scope).is_err());
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255]));
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn malformed_dimension_and_allocation_limits_are_enforced() {
        assert!(decode(b"not an image", MESSAGE).is_err());
        assert!(decode(&png(8193, 1), MESSAGE).is_err());
        assert!(validate_dimensions(4096, 4097, MESSAGE).is_err());
        assert!(validate_dimensions(0, 1, MESSAGE).is_err());
        assert!(decode(
            &png(32, 32),
            Bounds {
                allocation: 64,
                ..MESSAGE
            }
        )
        .is_err());
    }

    #[tokio::test]
    async fn worker_decodes_resizes_and_rejects_cancelled_work() {
        let bytes: Arc<[u8]> = png(640, 10).into();
        let pixels = on_worker(bytes.clone(), PREVIEW, crate::session_scope::Scope::new())
            .await
            .unwrap();
        assert_eq!(pixels.width, 144);
        assert!(pixels.height <= 144);
        assert_eq!(
            pixels.rgba.len(),
            pixels.width as usize * pixels.height as usize * 4
        );
        let scope = crate::session_scope::Scope::new();
        scope.cancel();
        assert!(on_worker(bytes, MESSAGE, scope).await.is_err());
    }
}
