//! Decoding and shrinking pictures.

use image::{DynamicImage, ImageDecoder, ImageReader};
use std::io::Cursor;
use std::path::Path;

const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "heic", "heif", "webp", "gif", "bmp", "tiff", "tif"];

pub fn is_photo(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, extension)| EXTENSIONS.contains(&extension.to_lowercase().as_str()))
}

/// A small PNG for a contact or notification.
pub fn icon(bytes: &[u8]) -> Option<Vec<u8>> {
    png(&decode(bytes)?.thumbnail(128, 128))
}

fn png(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

pub fn jpeg(image: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(&image.to_rgb8()).ok()?;
    Some(out)
}

/// Decodes with the right side up, refusing absurd dimensions.
fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    let mut decoder = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > 200_000_000 {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    Some(image)
}

/// A picture no larger than `side`, as JPEG. Small ones come from the
/// camera's own embedded thumbnail, which saves reading the whole photo.
pub fn shrink(path: &Path, side: u32, quality: u8) -> Option<Vec<u8>> {
    if side <= 320 {
        if let Some(image) = embedded(path) {
            return jpeg(&image, quality);
        }
    }
    let bytes = std::fs::read(path).ok()?;
    if let Some(image) = decode(&bytes) {
        return jpeg(&image.thumbnail(side, side), quality);
    }
    // HEIC and other formats the system's image library knows.
    let loaded = gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, side as i32, side as i32, true).ok()?;
    loaded.save_to_bufferv("jpeg", &[("quality", &quality.to_string())]).ok()
}

fn embedded(path: &Path) -> Option<DynamicImage> {
    let file = std::fs::File::open(path).ok()?;
    let exif = exif::Reader::new().read_from_container(&mut std::io::BufReader::new(file)).ok()?;
    let number = |tag, ifd| exif.get_field(tag, ifd).and_then(|f| f.value.get_uint(0));
    let start = number(exif::Tag::JPEGInterchangeFormat, exif::In::THUMBNAIL)? as usize;
    let length = number(exif::Tag::JPEGInterchangeFormatLength, exif::In::THUMBNAIL)? as usize;
    let mut image = image::load_from_memory(exif.buf().get(start..start.checked_add(length)?)?).ok()?;
    let orientation = number(exif::Tag::Orientation, exif::In::PRIMARY).and_then(|o| image::metadata::Orientation::from_exif(o as u8));
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    Some(image)
}

/// Whether this is a flat, single-colour status-bar icon.
pub fn is_glyph(bytes: &[u8]) -> bool {
    let Ok(image) = image::load_from_memory(bytes) else { return false };
    let image = image.thumbnail(32, 32).to_rgba8();
    let solid: Vec<_> = image.pixels().filter(|p| p.0[3] > 127).collect();
    let Some(first) = solid.first() else { return true };
    let see_through = image.pixels().filter(|p| p.0[3] < 32).count() * 10 > image.pixels().len();
    see_through && solid.iter().all(|p| (0..3).all(|c| p.0[c].abs_diff(first.0[c]) < 24))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bar_icons_are_told_from_pictures() {
        let glyph = image::RgbaImage::from_fn(48, 48, |x, _| image::Rgba([255, 255, 255, if x < 20 { 255 } else { 0 }]));
        let photo = image::RgbaImage::from_fn(48, 48, |x, y| image::Rgba([(x * 5) as u8, (y * 5) as u8, 90, 255]));
        assert!(is_glyph(&png(&glyph.into()).unwrap()));
        assert!(!is_glyph(&png(&photo.into()).unwrap()));
    }
}
