use super::diagnostics::{query_stage_async, QueryDiagnostics};
use crate::clip_contract::{clip_job_spec, clip_memory_uri};
use crate::ml_protocol::{MlImageInput, MlSemanticModel, MAX_ML_IMAGE_BYTES};
use crate::semantic_runtime::SemanticRuntimeState;
use crate::storage::{BackgroundReadError, DerivedIndexKind, StorageState};
use image::{ImageDecoder, ImageFormat, ImageReader};
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;
use tauri::AppHandle;

pub(crate) const MAX_QUERY_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_QUERY_IMAGE_PIXELS: u64 = 40 * 1024 * 1024;
const QUERY_IMAGE_EMBED_TIMEOUT: Duration = Duration::from_secs(30);
static IMAGE_PREPARATION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Clone, Copy)]
pub(crate) enum ClipImageSource<'a> {
    Screenshot(i64),
    Bytes(&'a [u8]),
}

pub(super) async fn image_query_vector(
    app: &AppHandle,
    storage: &Arc<StorageState>,
    semantic: &Arc<SemanticRuntimeState>,
    source: ClipImageSource<'_>,
    diagnostics: &Arc<QueryDiagnostics>,
) -> Result<(Vec<f32>, Option<String>), String> {
    let (bytes, excluded_hash) = match source {
        ClipImageSource::Screenshot(id) => {
            let storage = storage.clone();
            let (hash, cached) = query_stage_async(diagnostics, "source_lookup", async {
                tokio::task::spawn_blocking(move || {
                    let _foreground_db = storage.foreground_db_read()?;
                    let hash = storage
                        .live_screenshot_image_hash(id)?
                        .ok_or("image_query_source_missing")?;
                    let cached = storage
                        .get_query_visible_embedding(DerivedIndexKind::ClipImage, &hash)?
                        .filter(|entry| entry.job == clip_job_spec(&hash));
                    Ok::<_, String>((hash, cached))
                })
                .await
                .map_err(|error| format!("image_query_lookup_failed: {error}"))?
            })
            .await?;
            if let Some(cached) = cached {
                return Ok((cached.vector, Some(hash)));
            }
            (None, Some(hash))
        }
        ClipImageSource::Bytes(bytes) => (Some(bytes), None),
    };

    let rgb = query_stage_async(diagnostics, "image_preparation", async {
        let permit = IMAGE_PREPARATION
            .acquire()
            .await
            .map_err(|error| error.to_string())?;
        diagnostics.check_cancellation()?;
        let storage = storage.clone();
        let hash = excluded_hash.clone();
        let bytes = bytes.map(<[u8]>::to_vec);
        let diagnostics = diagnostics.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            diagnostics.check_cancellation()?;
            let target = crate::clip_index::read_clip_target_size()
                .filter(|&(width, height)| {
                    width > 0
                        && height > 0
                        && u64::from(width) * u64::from(height) <= (MAX_ML_IMAGE_BYTES / 3) as u64
                })
                .ok_or("image_query_model_missing")?;
            let bytes = match bytes {
                Some(bytes) => bytes,
                None => {
                    let _foreground_db = storage.foreground_db_read()?;
                    let hash = hash.as_deref().ok_or("image_query_source_missing")?;
                    storage
                        .read_image_bytes_silent(&clip_memory_uri(hash))
                        .map_err(|error| match error {
                            BackgroundReadError::AuthRequired => "AUTH_REQUIRED",
                            _ => "image_query_source_missing",
                        })?
                        .0
                }
            };
            diagnostics.check_cancellation()?;
            let image = decode_query_image(&bytes)?;
            diagnostics.check_cancellation()?;
            Ok(crate::clip_preprocess::pillow_bicubic_resize_rgb(
                &image, target.0, target.1,
            ))
        })
        .await
        .map_err(|error| format!("image_query_preparation_failed: {error}"))?
    })
    .await?;

    let (width, height) = rgb.dimensions();
    let body = rgb.into_raw();
    let image = MlImageInput {
        width,
        height,
        stride: width as usize * 3,
        offset: 0,
        body_len: body.len(),
    };
    let embedding = query_stage_async(diagnostics, "embedding", async {
        semantic
            .embed_image(
                app.clone(),
                MlSemanticModel::ChineseClip,
                vec![image],
                body,
                QUERY_IMAGE_EMBED_TIMEOUT,
                false,
            )
            .await
            .map_err(|error| format!("embed_failed: {error}"))
    })
    .await?;
    diagnostics.embedding(embedding.timings);
    let vector = embedding
        .vectors
        .into_iter()
        .next()
        .ok_or("embed_failed: semantic worker returned no embedding")?;
    Ok((vector, excluded_hash))
}

fn decode_query_image(bytes: &[u8]) -> Result<image::RgbImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "image_query_invalid")?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Bmp)
    ) {
        return Err("image_query_format".into());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(image_decode_error)?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_QUERY_IMAGE_PIXELS {
        return Err("image_query_size".into());
    }
    let orientation = decoder.orientation().map_err(image_decode_error)?;
    let mut decoded = image::DynamicImage::from_decoder(decoder).map_err(image_decode_error)?;
    decoded.apply_orientation(orientation);
    Ok(decoded.into_rgb8())
}

fn image_decode_error(error: image::ImageError) -> String {
    match error {
        image::ImageError::Limits(_) => "image_query_size",
        _ => "image_query_invalid",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(rgb: &image::RgbImage) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        rgb.write_to(&mut output, ImageFormat::Png).unwrap();
        output.into_inner()
    }

    #[test]
    fn decodes_png_pixels_and_rejects_invalid_or_oversized_input() {
        let rgb = image::RgbImage::from_pixel(3, 2, image::Rgb([13, 59, 123]));
        assert_eq!(decode_query_image(&png(&rgb)).unwrap(), rgb);
        assert_eq!(
            decode_query_image(b"not an image").unwrap_err(),
            "image_query_format"
        );
        assert_eq!(
            decode_query_image(b"\x89PNG\r\n\x1a\n").unwrap_err(),
            "image_query_invalid"
        );
        let oversized = image::RgbImage::new(16_385, 1);
        assert_eq!(
            decode_query_image(&png(&oversized)).unwrap_err(),
            "image_query_size"
        );
    }
}
