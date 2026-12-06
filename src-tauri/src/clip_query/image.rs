use super::diagnostics::{query_stage_async, QueryDiagnostics};
use crate::clip_contract::{clip_job_spec, clip_memory_uri};
use crate::ml_protocol::{MlImageInput, MlSemanticModel, MAX_ML_IMAGE_BYTES};
use crate::semantic_runtime::SemanticRuntimeState;
use crate::storage::{BackgroundReadError, DerivedIndexKind, StorageState};
use image::{ImageDecoder, ImageFormat, ImageReader};
use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::AppHandle;
use url::{Host, Url};

pub(crate) const MAX_QUERY_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_QUERY_IMAGE_PIXELS: u64 = 40 * 1024 * 1024;
const MAX_QUERY_IMAGE_URL_CHARS: usize = 4096;
const MAX_URL_REDIRECTS: usize = 5;
const URL_DNS_TIMEOUT: Duration = Duration::from_secs(5);
const URL_FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const URL_FETCH_TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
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

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] == 0
                || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
                || octets[0] >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(IpAddr::V4(mapped));
            }
            let segments = v6.segments();
            if segments[..6] == [0; 6] {
                if let Some(compat) = v6.to_ipv4() {
                    return is_forbidden_ip(IpAddr::V4(compat));
                }
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] & 0xffc0) == 0xfec0
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        }
    }
}

fn is_forbidden_domain(domain: &str) -> bool {
    let lower = domain.trim_end_matches('.').to_ascii_lowercase();
    lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".home.arpa")
}

fn validate_url_target(raw: &str, allow_local: bool) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_QUERY_IMAGE_URL_CHARS {
        return Err("image_query_url_invalid".into());
    }
    let parsed = Url::parse(trimmed).map_err(|_| "image_query_url_invalid")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("image_query_url_invalid".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("image_query_url_invalid".into());
    }
    match parsed.host() {
        Some(Host::Domain(domain)) => {
            if !allow_local && is_forbidden_domain(domain) {
                return Err("image_query_url_blocked".into());
            }
        }
        Some(Host::Ipv4(v4)) => {
            if !allow_local && is_forbidden_ip(IpAddr::V4(v4)) {
                return Err("image_query_url_blocked".into());
            }
        }
        Some(Host::Ipv6(v6)) => {
            if !allow_local && is_forbidden_ip(IpAddr::V6(v6)) {
                return Err("image_query_url_blocked".into());
            }
        }
        None => return Err("image_query_url_invalid".into()),
    }
    if parsed.port_or_known_default().is_none() {
        return Err("image_query_url_invalid".into());
    }
    Ok(parsed)
}

async fn resolve_validated_addrs(url: &Url, allow_local: bool) -> Result<Vec<SocketAddr>, String> {
    let port = url
        .port_or_known_default()
        .ok_or("image_query_url_invalid")?;
    match url.host() {
        Some(Host::Ipv4(v4)) => {
            let ip = IpAddr::V4(v4);
            if !allow_local && is_forbidden_ip(ip) {
                return Err("image_query_url_blocked".into());
            }
            Ok(vec![SocketAddr::new(ip, port)])
        }
        Some(Host::Ipv6(v6)) => {
            let ip = IpAddr::V6(v6);
            if !allow_local && is_forbidden_ip(ip) {
                return Err("image_query_url_blocked".into());
            }
            Ok(vec![SocketAddr::new(ip, port)])
        }
        Some(Host::Domain(domain)) => {
            let addrs: Vec<SocketAddr> =
                tokio::time::timeout(URL_DNS_TIMEOUT, tokio::net::lookup_host((domain, port)))
                    .await
                    .map_err(|_| "image_query_url_fetch_failed")?
                    .map_err(|_| "image_query_url_fetch_failed")?
                    .collect();
            if addrs.is_empty() {
                return Err("image_query_url_fetch_failed".into());
            }
            if !allow_local && addrs.iter().any(|addr| is_forbidden_ip(addr.ip())) {
                return Err("image_query_url_blocked".into());
            }
            Ok(addrs)
        }
        None => Err("image_query_url_invalid".into()),
    }
}

fn check_allowed_content_type(headers: &reqwest::header::HeaderMap) -> Result<(), String> {
    let Some(raw) = headers.get(reqwest::header::CONTENT_TYPE) else {
        return Ok(());
    };
    let Ok(value) = raw.to_str() else {
        return Err("image_query_format".into());
    };
    let mime = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.is_empty()
        || matches!(
            mime.as_str(),
            "image/png"
                | "image/jpeg"
                | "image/jpg"
                | "image/webp"
                | "image/bmp"
                | "image/x-ms-bmp"
                | "image/x-windows-bmp"
                | "application/octet-stream"
                | "binary/octet-stream"
        )
    {
        Ok(())
    } else {
        Err("image_query_format".into())
    }
}

fn check_url_cancelled(cancelled: Option<&AtomicBool>) -> Result<(), String> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        Err("query_cancelled".into())
    } else {
        Ok(())
    }
}

/// Fetch an external `http`/`https` image safely in bounded memory without writing temp files.
pub(crate) async fn fetch_image_bytes_from_url(
    raw_url: &str,
    cancelled: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    if !crate::registry_config::get_bool("network_enabled").unwrap_or(true) {
        return Err("image_query_network_disabled".into());
    }
    fetch_image_bytes_from_url_inner(raw_url, cancelled, MAX_QUERY_IMAGE_BYTES, false).await
}

async fn fetch_image_bytes_from_url_inner(
    raw_url: &str,
    cancelled: Option<&AtomicBool>,
    max_bytes: usize,
    allow_local: bool,
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + URL_FETCH_TOTAL_TIMEOUT;
    let mut current = validate_url_target(raw_url, allow_local)?;

    let work = async {
        let mut response = None;
        for hop in 0..=MAX_URL_REDIRECTS {
            check_url_cancelled(cancelled)?;
            let addrs = resolve_validated_addrs(&current, allow_local).await?;
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or("image_query_url_fetch_failed")?;
            let mut builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .connect_timeout(URL_FETCH_CONNECT_TIMEOUT.min(remaining))
                .timeout(remaining)
                .user_agent(concat!("CarbonPaper/", env!("CARGO_PKG_VERSION")));
            if let Some(Host::Domain(domain)) = current.host_str().and_then(|_| current.host()) {
                builder = builder.resolve_to_addrs(domain, &addrs);
            }
            let client = builder
                .build()
                .map_err(|_| "image_query_url_fetch_failed")?;
            let reply = client
                .get(current.as_str())
                .send()
                .await
                .map_err(|_| "image_query_url_fetch_failed")?;
            check_url_cancelled(cancelled)?;
            if reply.status().is_redirection() {
                if hop == MAX_URL_REDIRECTS {
                    return Err("image_query_url_fetch_failed".into());
                }
                let location = reply
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or("image_query_url_fetch_failed")?;
                let next = current
                    .join(location)
                    .map_err(|_| "image_query_url_invalid")?;
                current = validate_url_target(next.as_str(), allow_local)?;
                continue;
            }
            if !reply.status().is_success() {
                return Err("image_query_url_fetch_failed".into());
            }
            response = Some(reply);
            break;
        }

        let mut reply = response.ok_or("image_query_url_fetch_failed")?;
        check_allowed_content_type(reply.headers())?;
        if reply
            .content_length()
            .is_some_and(|length| length > max_bytes as u64)
        {
            return Err("image_query_size".into());
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = reply
            .chunk()
            .await
            .map_err(|_| "image_query_url_fetch_failed")?
        {
            check_url_cancelled(cancelled)?;
            if Instant::now() >= deadline {
                return Err("image_query_url_fetch_failed".into());
            }
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err("image_query_size".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Err("image_query_invalid".into());
        }

        check_url_cancelled(cancelled)?;
        let validated = tokio::task::spawn_blocking(move || {
            decode_query_image(&bytes)?;
            Ok::<_, String>(bytes)
        })
        .await
        .map_err(|_| "image_query_invalid")??;
        Ok(validated)
    };

    if let Some(flag) = cancelled {
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                _ = tick.tick() => {
                    if flag.load(Ordering::Acquire) {
                        return Err("query_cancelled".into());
                    }
                    if Instant::now() >= deadline {
                        return Err("image_query_url_fetch_failed".into());
                    }
                }
                result = &mut work => return result,
            }
        }
    } else {
        work.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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

    #[test]
    fn blocks_ssrf_ips_and_invalid_image_urls() {
        for addr in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            assert!(
                is_forbidden_ip(addr.parse().unwrap()),
                "expected {addr} to be blocked"
            );
        }
        assert!(!is_forbidden_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_forbidden_ip("2606:4700:4700::1111".parse().unwrap()));

        assert_eq!(
            validate_url_target("file:///C:/secret.png", false).unwrap_err(),
            "image_query_url_invalid"
        );
        assert_eq!(
            validate_url_target("https://user:pass@example.com/a.png", false).unwrap_err(),
            "image_query_url_invalid"
        );
        assert_eq!(
            validate_url_target("http://localhost/a.png", false).unwrap_err(),
            "image_query_url_blocked"
        );
        assert_eq!(
            validate_url_target("http://169.254.169.254/latest", false).unwrap_err(),
            "image_query_url_blocked"
        );
        assert_eq!(
            validate_url_target("http://[::ffff:127.0.0.1]/a.png", false).unwrap_err(),
            "image_query_url_blocked"
        );
        assert!(validate_url_target("https://example.com/a.png", false).is_ok());
    }

    async fn serve_once(responses: Vec<Vec<u8>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(&response).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn fetches_valid_image_and_enforces_format_size_and_cancellation() {
        let bytes = png(&image::RgbImage::from_pixel(4, 4, image::Rgb([7, 8, 9])));
        let mut ok_reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        )
        .into_bytes();
        ok_reply.extend_from_slice(&bytes);

        let redirect_reply =
            b"HTTP/1.1 302 Found\r\nLocation: /target.png\r\nConnection: close\r\n\r\n".to_vec();
        let base = serve_once(vec![redirect_reply, ok_reply.clone()]).await;
        let fetched =
            fetch_image_bytes_from_url_inner(&format!("{base}/start"), None, 1024 * 1024, true)
                .await
                .unwrap();
        assert_eq!(fetched, bytes);

        let oversized_base = serve_once(vec![ok_reply]).await;
        assert_eq!(
            fetch_image_bytes_from_url_inner(
                &format!("{oversized_base}/big"),
                None,
                bytes.len() - 1,
                true
            )
            .await
            .unwrap_err(),
            "image_query_size"
        );

        let html_reply =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 9\r\nConnection: close\r\n\r\n<html></html>".to_vec();
        let html_base = serve_once(vec![html_reply]).await;
        assert_eq!(
            fetch_image_bytes_from_url_inner(&format!("{html_base}/page"), None, 1024 * 1024, true)
                .await
                .unwrap_err(),
            "image_query_format"
        );

        let cancel = AtomicBool::new(true);
        assert_eq!(
            fetch_image_bytes_from_url_inner("http://127.0.0.1:9/x.png", Some(&cancel), 1024, true)
                .await
                .unwrap_err(),
            "query_cancelled"
        );
    }
}
