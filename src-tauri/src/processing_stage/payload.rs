//! Compact authenticated staging payloads. The broker still binds the exact
//! ciphertext length. JSON from a previous installation remains readable.
use super::{protocol, BrokerError, ProcessingInput};
use serde::de::DeserializeOwned;
use zeroize::Zeroizing;

type Bytes = Zeroizing<Vec<u8>>;
const MAGIC: &[u8; 4] = b"\0CP1";
const MAX: usize = protocol::MAX_INPUT_BYTES as usize;

// The 224x224 input is already a dense byte array. Keep it out of the JSON
// number parser and compress the pixels together with the small metadata.
const RGB: &[u8; 4] = b"\0RGB";

pub(super) fn encode_input(mut input: ProcessingInput) -> Result<Bytes, String> {
    let Some(clip) = input.clip.as_mut() else {
        return pack(Bytes::new(
            serde_json::to_vec(&input).map_err(|e| e.to_string())?,
        ));
    };
    if clip.rgb.len() > MAX {
        return Err(BrokerError::LimitExceeded.to_string());
    }
    let pixels = Bytes::new(std::mem::take(&mut clip.rgb));
    let mut body = Bytes::new(Vec::with_capacity(8 + pixels.len() + 4096));
    body.extend_from_slice(RGB);
    body.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
    body.extend_from_slice(&pixels);
    serde_json::to_writer(&mut *body, &input).map_err(|e| e.to_string())?;
    pack(body)
}

pub(super) fn decode_input(bytes: &[u8]) -> Result<ProcessingInput, BrokerError> {
    let decoded = unpack(bytes)?;
    let bytes = decoded.as_deref().map_or(bytes, Vec::as_slice);
    let Some(body) = bytes.strip_prefix(RGB) else {
        return serde_json::from_slice(bytes).map_err(|_| BrokerError::Integrity);
    };
    let (len, body) = body.split_at_checked(4).ok_or(BrokerError::Integrity)?;
    let n = u32::from_le_bytes(len.try_into().unwrap()) as usize;
    let (pixels, json) = body.split_at_checked(n).ok_or(BrokerError::Integrity)?;
    let mut input: ProcessingInput =
        serde_json::from_slice(json).map_err(|_| BrokerError::Integrity)?;
    let clip = input.clip.as_mut().ok_or(BrokerError::Integrity)?;
    if !clip.rgb.is_empty()
        || u64::from(clip.width) * u64::from(clip.height) != (n / 3) as u64
        || n % 3 != 0
    {
        return Err(BrokerError::Integrity);
    }
    clip.rgb.extend_from_slice(pixels);
    Ok(input)
}

pub(super) fn pack(json: Bytes) -> Result<Bytes, String> {
    if json.len() > MAX {
        return Err(BrokerError::LimitExceeded.to_string());
    }
    // Avoid a codec call for tiny records and keep incompressible inputs raw.
    if json.len() < 1024 {
        return Ok(json);
    }
    // A frame that cannot fit in the original budget is not worth storing.
    let mut data = Bytes::new(vec![0; json.len() - 1]);
    if let Ok(written) = zstd::bulk::compress_to_buffer(&json, &mut data[8..], 1) {
        data[..4].copy_from_slice(MAGIC);
        data[4..8].copy_from_slice(&(json.len() as u32).to_le_bytes());
        data.truncate(written + 8);
        return Ok(data);
    }
    Ok(json)
}

/// Only called after the broker binding, digest and ciphertext were verified.
pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, BrokerError> {
    let decoded = unpack(bytes)?;
    let json = decoded.as_deref().map_or(bytes, Vec::as_slice);
    serde_json::from_slice(json).map_err(|_| BrokerError::Integrity)
}

fn unpack(bytes: &[u8]) -> Result<Option<Bytes>, BrokerError> {
    if let Some(body) = bytes.strip_prefix(MAGIC) {
        let (len, frame) = body.split_at_checked(4).ok_or(BrokerError::Integrity)?;
        let size = u32::from_le_bytes(len.try_into().unwrap()) as usize;
        if size > MAX || size <= bytes.len() {
            return Err(BrokerError::Integrity);
        }
        let mut decoded = Bytes::new(vec![0; size]);
        if zstd::bulk::decompress_to_buffer(frame, &mut decoded)
            .map_err(|_| BrokerError::Integrity)?
            != size
        {
            return Err(BrokerError::Integrity);
        }
        Ok(Some(decoded))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_pixels_survive_noisy_and_repetitive_frames_and_legacy_inputs() {
        for noisy in [true, false] {
            let mut rgb = vec![128; 224 * 224 * 3];
            if noisy {
                use rand::{RngCore, SeedableRng};
                rand::rngs::StdRng::seed_from_u64(299).fill_bytes(&mut rgb);
            }
            let input = ProcessingInput {
                image_hash: "hash".into(),
                window_title: "editor".into(),
                process_name: "app".into(),
                timestamp_ms: 456,
                ocr_text: "hello".into(),
                source_revision: 5,
                recap: None,
                clip: Some(super::super::ClipInput {
                    width: 224,
                    height: 224,
                    rgb,
                    model_revision: "test".into(),
                }),
            };
            let legacy = serde_json::to_vec(&input).unwrap();
            let compact = encode_input(input).unwrap();
            assert!(compact.len() < 224 * 224 * 3 + 1024);
            for bytes in [legacy.as_slice(), compact.as_slice()] {
                let restored = decode_input(bytes).unwrap();
                assert_eq!(serde_json::to_vec(&restored).unwrap(), legacy);
            }
            assert!(decode_input(&compact[..compact.len() - 1]).is_err());
        }
    }

    #[test]
    fn old_json_and_compact_inputs_round_trip_with_bounded_expansion() {
        let pixels: Vec<u8> = (0..=255).cycle().take(224 * 224 * 3).collect();
        let original = Bytes::new(serde_json::to_vec(&pixels).unwrap());
        assert_eq!(decode::<Vec<u8>>(&original).unwrap(), pixels);
        let mut encoded = pack(original).unwrap();
        assert!(encoded.len() < pixels.len());
        assert_eq!(decode::<Vec<u8>>(&encoded).unwrap(), pixels);
        assert!(decode::<Vec<u8>>(&encoded[..encoded.len() - 1]).is_err());
        encoded[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode::<Vec<u8>>(&encoded).is_err());
        assert!(decode::<Vec<u8>>(MAGIC).is_err());
        assert!(pack(Bytes::new(vec![0; MAX + 1])).is_err());
    }
}
