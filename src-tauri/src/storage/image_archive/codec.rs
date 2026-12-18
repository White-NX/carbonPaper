//! Lossless storage representations of the *original file bytes*. Legacy input
//! and incompressible images remain directly readable without an archive header.
use jpegxl_rs::{
    decode::{Event, Events},
    decoder_builder, encoder_builder,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"CPIMG\0\x01\0";
const ZSTD: u8 = 1;
const JXL: u8 = 2;
const DELTA: u8 = 3;
const HEADER: usize = 8 + 1 + 4 + 8 + 32;
const MAX_PIXELS: u64 = 16_777_216;
pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_ANCHOR: usize = 1024 * 1024;

pub(super) type Bytes = Zeroizing<Vec<u8>>;

fn record(kind: u8, base: i64, source: &[u8], body: &[u8]) -> Bytes {
    let mut out = Bytes::new(Vec::with_capacity(HEADER + body.len()));
    out.extend_from_slice(MAGIC);
    out.push(kind);
    out.extend_from_slice(&(source.len() as u32).to_le_bytes());
    out.extend_from_slice(&base.to_le_bytes());
    out.extend_from_slice(&Sha256::digest(source));
    out.extend_from_slice(body);
    out
}

pub(super) fn jpeg_dimensions(source: &[u8]) -> Option<(u32, u32)> {
    if !source.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    image::ImageReader::with_format(std::io::Cursor::new(source), image::ImageFormat::Jpeg)
        .into_dimensions()
        .ok()
        .filter(|&(w, h)| u64::from(w) * u64::from(h) <= MAX_PIXELS)
}

/// Detaching survivors only needs the fast independent Zstandard/raw path.
pub(super) fn independent(source: &[u8], try_jxl: bool) -> Result<Bytes, String> {
    if source.is_empty() || source.len() > MAX_BYTES {
        return Ok(Bytes::new(source.to_vec()));
    }
    let zstd = Bytes::new(zstd::bulk::compress(source, 3).map_err(|e| e.to_string())?);
    let mut best = if zstd.len() + HEADER < source.len() {
        record(ZSTD, 0, source, &zstd)
    } else {
        Bytes::new(source.to_vec())
    };
    if try_jxl {
        if let Ok(body) = encoder_builder()
            .build()
            .and_then(|mut enc| enc.encode_jpeg(source))
        {
            let body = Bytes::new(body);
            if body.len() + HEADER < best.len() {
                best = record(JXL, 0, source, &body);
            }
        }
    }
    Ok(best)
}

pub(super) fn aligned(source: &[u8]) -> Result<Bytes, String> {
    if source.is_empty() || source.len() > MAX_ANCHOR {
        return Err("Invalid screenshot dictionary size".into());
    }
    let mut dict = Bytes::new(Vec::with_capacity(source.len() * 8));
    let (words, tail) = source[..source.len() - 1].as_chunks::<8>();
    for shift in 1..8 {
        for (i, word) in words.iter().enumerate() {
            let carry = source[(i + 1) * 8] >> (8 - shift);
            dict.extend_from_slice(
                &((u64::from_be_bytes(*word) << shift) | u64::from(carry)).to_be_bytes(),
            );
        }
        let tail_start = words.len() * 8;
        for (i, &byte) in tail.iter().enumerate() {
            dict.push((byte << shift) | (source[tail_start + i + 1] >> (8 - shift)));
        }
    }
    dict.extend_from_slice(source);
    Ok(dict)
}

pub(super) fn delta(
    source: &[u8],
    base: i64,
    dictionary: &[u8],
    standalone_size: usize,
) -> Result<Option<Bytes>, String> {
    let mut encoder =
        zstd::bulk::Compressor::with_dictionary(3, dictionary).map_err(|e| e.to_string())?;
    let body = Bytes::new(encoder.compress(source).map_err(|e| e.to_string())?);
    Ok(((body.len() + HEADER) * 100 <= standalone_size * 92)
        .then(|| record(DELTA, base, source, &body)))
}

pub(super) fn parent(data: &[u8]) -> Result<Option<i64>, String> {
    if !data.starts_with(b"CPIMG\0") {
        return Ok(None);
    }
    if !data.starts_with(MAGIC) {
        return Err("Unsupported screenshot archive version".into());
    }
    if data.len() <= HEADER {
        return Err("Truncated screenshot archive record".into());
    }
    let id = i64::from_le_bytes(data[13..21].try_into().unwrap());
    match (data[8], id) {
        (DELTA, 1..) => Ok(Some(id)),
        (ZSTD | JXL, 0) => Ok(None),
        _ => Err("Invalid screenshot archive record".into()),
    }
}

pub(super) fn decode(data: Bytes, dictionary: Option<&[u8]>) -> Result<Bytes, String> {
    let parent = parent(&data)?;
    if !data.starts_with(MAGIC) {
        return Ok(data);
    }
    let size = u32::from_le_bytes(data[9..13].try_into().unwrap()) as usize;
    if size == 0 || size > MAX_BYTES || data.len() > MAX_BYTES {
        return Err("Invalid screenshot archive length".into());
    }
    let body = &data[HEADER..];
    let out = Bytes::new(match data[8] {
        ZSTD => zstd::bulk::decompress(body, size).map_err(|e| e.to_string())?,
        JXL => reconstruct_jpeg(body, size)?,
        DELTA if parent.is_some() => zstd::bulk::Decompressor::with_dictionary(
            dictionary.ok_or("Missing screenshot archive base")?,
        )
        .and_then(|mut d| d.decompress(body, size))
        .map_err(|e| e.to_string())?,
        _ => return Err("Unsupported screenshot archive codec".into()),
    });
    if out.len() != size || Sha256::digest(&*out)[..] != data[21..HEADER] {
        return Err("Screenshot archive reconstruction mismatch".into());
    }
    Ok(out)
}

fn reconstruct_jpeg(mut body: &[u8], size: usize) -> Result<Vec<u8>, String> {
    let mut decoder = decoder_builder()
        .init_jpeg_buffer(size)
        .build()
        .map_err(|e| e.to_string())?;
    let mut session = decoder
        .session(Events::BASIC_INFO | Events::JPEG_RECONSTRUCTION | Events::FULL_IMAGE)
        .map_err(|e| e.to_string())?;
    session.close_input();
    loop {
        match session.process(&mut body).map_err(|e| e.to_string())? {
            Event::BasicInfo(info)
                if u64::from(info.xsize) * u64::from(info.ysize) > MAX_PIXELS =>
            {
                return Err("Oversized JPEG XL archive image".into())
            }
            Event::Jpeg(bytes) => return Ok(bytes),
            Event::Success | Event::NeedMoreInput | Event::NeedImageOutBuffer => {
                return Err("Missing JPEG reconstruction data".into())
            }
            _ => (),
        }
    }
}
