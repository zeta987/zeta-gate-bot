//! In-memory JPEG inference for the pinned deepghs/anime_real_cls mobilenetv3_v1.4_dist model.

use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::Path;

use image::{ImageFormat, ImageReader, Limits, imageops};
use rten::Model;
use rten_tensor::NdTensor;
use sha2::{Digest, Sha256};

pub(crate) const MODEL_SHA256: &str = "c02d68cc7f56dbcbcd4f41a10df190385c1f963f22c4eefb8d162869800ed3b0";
const MODEL_BYTES: usize = 16_821_153;
const INPUT_SIDE: usize = 384;
const MAX_JPEG_BYTES: usize = 256 * 1024;
const MAX_SIDE: u32 = 640;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Style {
    Anime,
    Real,
}

impl Style {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Anime => "anime",
            Self::Real => "real",
        }
    }

    // The final ONNX node is Softmax over [anime, real]. Never apply a second softmax.
    fn from_probabilities([anime, real]: [f32; 2]) -> Option<Self> {
        if !(0.0..=1.0).contains(&anime) || !(0.0..=1.0).contains(&real) || (anime + real - 1.0).abs() > 1e-5 {
            return None;
        }
        if anime >= 0.90 {
            Some(Self::Anime)
        } else if real >= 0.90 {
            Some(Self::Real)
        } else {
            None
        }
    }
}

pub(crate) struct Classifier(Model);

impl Classifier {
    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        let mut bytes = Vec::with_capacity(MODEL_BYTES + 1);
        File::open(path)?
            .take((MODEL_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        Self::from_bytes(bytes)
    }

    fn from_bytes(bytes: Vec<u8>) -> io::Result<Self> {
        if bytes.len() != MODEL_BYTES || hex::encode(Sha256::digest(&bytes)) != MODEL_SHA256 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected avatar model"));
        }
        Model::load(bytes).map(Self).map_err(io::Error::other)
    }

    pub(crate) fn classify(&self, jpeg: &[u8]) -> Option<Style> {
        let output = self.0.run_one(input_tensor(jpeg)?.into(), None).ok()?;
        Style::from_probabilities(output.into_tensor::<f32>()?.into_data().try_into().ok()?)
    }
}

fn input_tensor(jpeg: &[u8]) -> Option<NdTensor<f32, 4>> {
    if jpeg.len() > MAX_JPEG_BYTES || !jpeg.starts_with(b"\xff\xd8\xff") || !jpeg.ends_with(b"\xff\xd9") {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(jpeg), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(4 * 1024 * 1024);
    reader.limits(limits);
    let rgb = reader.decode().ok()?.into_rgb8();

    // A flat image can score highly despite having no usable style information.
    let first = rgb.pixels().next()?;
    if !rgb.pixels().any(|p| (0..3).any(|c| p[c].abs_diff(first[c]) >= 8)) {
        return None;
    }
    let rgb = imageops::resize(
        &rgb,
        INPUT_SIDE as u32,
        INPUT_SIDE as u32,
        imageops::FilterType::Triangle,
    );
    Some(NdTensor::from_fn([1, 3, INPUT_SIDE, INPUT_SIDE], |[_, c, y, x]| {
        f32::from(rgb[(x as u32, y as u32)][c]) / 127.5 - 1.0
    }))
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};

    use super::*;

    fn jpeg(width: u32, height: u32, left: [u8; 3], right: [u8; 3]) -> Vec<u8> {
        let pixels = RgbImage::from_fn(width, height, |x, _| Rgb(if x < width / 2 { left } else { right }));
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes).encode_image(&pixels).unwrap();
        bytes
    }

    #[test]
    fn rejects_wrong_model_length_and_digest_before_parsing() {
        for size in [1, MODEL_BYTES] {
            let error = Classifier::from_bytes(vec![0; size]).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn normalizes_rgb_planes_and_resizes() {
        let tensor = input_tensor(&jpeg(64, 32, [255, 0, 0], [0, 128, 255])).unwrap();
        assert!(tensor[[0, 0, 0, 0]] > 0.95);
        assert!(tensor[[0, 2, 0, 0]] < -0.95);
        assert!(tensor[[0, 0, 383, 383]] < -0.95);
        assert!(tensor[[0, 1, 383, 383]].abs() < 0.05);
        assert!(tensor[[0, 2, 383, 383]] > 0.95);
    }

    #[test]
    fn rejects_bad_flat_or_oversized_jpegs() {
        assert!(input_tensor(b"not a jpeg").is_none());
        assert!(input_tensor(b"\xff\xd8\xff\xd9").is_none());
        assert!(input_tensor(&jpeg(32, 32, [200, 30, 20], [200, 30, 20])).is_none());
        assert!(input_tensor(&jpeg(32, 32, [125; 3], [128; 3])).is_none());
        assert!(input_tensor(&jpeg(MAX_SIDE + 1, 16, [0; 3], [255; 3])).is_none());
        assert!(input_tensor(&jpeg(16, MAX_SIDE + 1, [0; 3], [255; 3])).is_none());
        let mut bytes = jpeg(32, 32, [0; 3], [255; 3]);
        bytes.truncate(bytes.len() - 2);
        assert!(input_tensor(&bytes).is_none());
        bytes.resize(MAX_JPEG_BYTES, 0);
        bytes.extend_from_slice(b"\xff\xd9");
        assert!(input_tensor(&bytes).is_none());
    }

    #[test]
    fn only_confident_valid_probabilities_have_a_style() {
        assert_eq!(Style::from_probabilities([0.90, 0.10]).unwrap().key(), "anime");
        assert_eq!(Style::from_probabilities([0.01, 0.99]).unwrap().key(), "real");
        for pair in [[0.89, 0.11], [0.5, 0.5], [f32::NAN, 1.0], [0.9, 0.9], [-1.0, 2.0]] {
            assert_eq!(Style::from_probabilities(pair), None);
        }
    }
}
