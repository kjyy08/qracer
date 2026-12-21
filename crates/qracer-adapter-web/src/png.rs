//! Minimal PNG checks for screenshots.

use qracer_core::{Error, Result};
use serde_json::json;

#[cfg(test)]
const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// Width and height from the IHDR chunk; fails for anything that is not a
/// PNG with a non-zero size.
pub fn dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    if bytes.is_empty() {
        return Err(
            Error::adapter_failed("the browser returned an empty screenshot")
                .with_details(json!({"reason": "empty_image"})),
        );
    }
    qracer_core::evidence::png_size(bytes).ok_or_else(|| {
        Error::adapter_failed("the screenshot is not a PNG with non-zero dimensions")
            .with_details(json!({"reason": "invalid_png", "bytes": bytes.len()}))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = SIGNATURE.to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }

    #[test]
    fn reads_size_and_rejects_empty_or_zero() {
        assert_eq!(dimensions(&png(3, 2)).unwrap(), (3, 2));
        for bad in [
            vec![],
            b"not a png at all, really".to_vec(),
            png(0, 5),
            png(5, 0),
        ] {
            assert!(dimensions(&bad).is_err());
        }
    }
}
