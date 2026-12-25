//! A picture the model sees. It is part of the prompt for one turn only:
//! history keeps `[image]` in its place.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

/// What stands for an image wherever only text goes.
pub const IMAGE_MARKER: &str = "[image]";

/// The largest image newt takes: 5 MB once in base64, the smallest limit
/// among the providers.
pub const MAX_IMAGE_BYTES: usize = 3_750_000;

/// The images one turn may show the model, in bytes of base64. Providers
/// refuse a request much larger than this.
pub const MAX_TURN_IMAGE_BYTES: usize = 20_000_000;

/// Why a turn leaves out an image that no longer fits.
pub const TURN_FULL: &str = "this turn already holds as many as fit";

/// What the model reads in place of an image it does not get.
#[must_use]
pub fn left_out(why: &str) -> String {
    format!("[an image left out: {why}]")
}

/// A PNG, JPEG, GIF or WebP, ready to send to any provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    media_type: MediaType,
    base64: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum MediaType {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "image/webp")]
    Webp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    #[error("it is larger than 3.75 MB")]
    TooLarge,
    #[error("it is not a PNG, JPEG, GIF or WebP image")]
    UnknownFormat,
    #[error("it is not valid base64")]
    InvalidBase64,
}

impl MediaType {
    /// The format by the file's first bytes, as storage often serves an
    /// image under a type that says nothing.
    fn of(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [0x89, b'P', b'N', b'G', ..] => Some(Self::Png),
            [0xff, 0xd8, 0xff, ..] => Some(Self::Jpeg),
            [b'G', b'I', b'F', b'8', ..] => Some(Self::Gif),
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'W',
                b'E',
                b'B',
                b'P',
                ..,
            ] => Some(Self::Webp),
            _ => None,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}

impl Image {
    pub fn new(bytes: &[u8]) -> Result<Self, ImageError> {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(ImageError::TooLarge);
        }
        Ok(Self {
            media_type: MediaType::of(bytes).ok_or(ImageError::UnknownFormat)?,
            base64: STANDARD.encode(bytes),
        })
    }

    pub fn from_base64(base64: &str) -> Result<Self, ImageError> {
        if base64.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err(ImageError::TooLarge);
        }
        let bytes = STANDARD
            .decode(base64)
            .map_err(|_| ImageError::InvalidBase64)?;
        Self::new(&bytes)
    }

    pub fn media_type(&self) -> &'static str {
        self.media_type.as_str()
    }

    pub fn base64(&self) -> &str {
        &self.base64
    }

    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type(), self.base64)
    }
}

/// Without the bytes, which no log wants.
impl std::fmt::Debug for Image {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Image({}, {} base64 bytes)",
            self.media_type(),
            self.base64.len()
        )
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::*;

    #[test]
    fn the_format_is_read_from_the_bytes() {
        for (bytes, media_type) in [
            (&b"\x89PNG\r\n\x1a\n"[..], "image/png"),
            (b"\xff\xd8\xff\xe0", "image/jpeg"),
            (b"GIF89a", "image/gif"),
            (b"RIFF\x10\0\0\0WEBPVP8 ", "image/webp"),
        ] {
            let image = Image::new(bytes).unwrap();
            assert_eq!(image.media_type(), media_type);
            assert_eq!(Image::from_base64(image.base64()), Ok(image));
        }
        for bytes in [&b""[..], b"<svg></svg>", b"RIFF\x10\0\0\0WAVE"] {
            assert_eq!(Image::new(bytes), Err(ImageError::UnknownFormat));
        }
    }

    #[test]
    fn an_image_no_provider_takes_is_refused() {
        let mut bytes = vec![0; MAX_IMAGE_BYTES + 1];
        bytes[..4].copy_from_slice(b"\x89PNG");
        assert_eq!(Image::new(&bytes), Err(ImageError::TooLarge));
        assert_eq!(
            Image::from_base64(&STANDARD.encode(&bytes)),
            Err(ImageError::TooLarge)
        );
        assert!(Image::new(&bytes[..MAX_IMAGE_BYTES]).is_ok());
        assert_eq!(
            Image::from_base64("not base64!"),
            Err(ImageError::InvalidBase64)
        );
        assert_eq!(
            ImageError::TooLarge.to_string(),
            "it is larger than 3.75 MB"
        );
    }

    #[test]
    fn a_data_url_carries_the_type_and_debug_leaves_the_bytes_out() {
        let image = Image::new(b"GIF89a").unwrap();
        assert_eq!(image.data_url(), "data:image/gif;base64,R0lGODlh");
        assert_eq!(format!("{image:?}"), "Image(image/gif, 8 base64 bytes)");
    }
}
