//! Base64 JPEG/PNG frame decoding into RGBA8 pixel buffers for Slint preview rendering.

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn decode_base64_image(encoded: &str) -> Result<DecodedFrame> {
    let bytes = BASE64_STANDARD
        .decode(encoded.trim())
        .context("フレーム画像の Base64 デコードに失敗しました")?;
    decode_image_bytes(&bytes)
}

pub fn decode_image_bytes(bytes: &[u8]) -> Result<DecodedFrame> {
    let dynamic = image::load_from_memory(bytes).context("フレーム画像のデコードに失敗しました")?;
    let rgba_img = dynamic.to_rgba8();
    let (width, height) = rgba_img.dimensions();
    Ok(DecodedFrame {
        width,
        height,
        rgba: rgba_img.into_raw(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;

    #[test]
    fn decodes_base64_jpeg_into_rgba8_dimensions() {
        let mut img = RgbImage::new(16, 12);
        for pixel in img.pixels_mut() {
            *pixel = Rgb([200, 100, 50]);
        }
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        let b64 = BASE64_STANDARD.encode(&buf);

        let decoded = decode_base64_image(&b64).unwrap();
        assert_eq!(decoded.width, 16);
        assert_eq!(decoded.height, 12);
        assert_eq!(decoded.rgba.len(), 16 * 12 * 4);
        assert_eq!(decoded.rgba[3], 255);
    }

    #[test]
    fn rejects_invalid_base64_and_corrupt_image_bytes() {
        assert!(decode_base64_image("not-valid-base64!!!").is_err());
        assert!(decode_image_bytes(b"not an image").is_err());
    }
}
