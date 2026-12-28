//! HTTP/1.1 wire helpers for [`super::LocalGateway`].
//!
//! Encapsulates request header/body reading with timeout and shutdown cancellation,
//! OpenAI-compatible JSON/error/CORS responses, cancellable chunked upstream forwarding,
//! `multipart/form-data` extraction, and RIFF/WAVE PCM16 decoding.

use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;

use crate::proxy::build_http_client_for_url;
use crate::transport::wait_cancelled;

const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Parsed HTTP/1.1 request produced by [`read_http_request`].
pub(super) struct RawHttpRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) content_type: String,
    pub(super) body: Vec<u8>,
}

/// Read a single HTTP/1.1 request (headers + fixed-length body) while honoring both `timeout`
/// and gateway shutdown cancellation via `cancel`.
pub(super) async fn read_http_request(
    stream: &mut TcpStream,
    cancel: &mut watch::Receiver<bool>,
    timeout: Duration,
) -> Result<RawHttpRequest, String> {
    if *cancel.borrow() {
        return Err("gateway shutting down".to_string());
    }
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => Err("gateway shutting down".to_string()),
        res = tokio::time::timeout(timeout, read_http_request_inner(stream)) => {
            res.map_err(|_| "request read timed out".to_string())?
        }
    }
}

async fn read_http_request_inner(stream: &mut TcpStream) -> Result<RawHttpRequest, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;

    loop {
        if buf.len() > MAX_REQUEST_HEADER_BYTES {
            return Err("request headers too large".to_string());
        }
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|e| format!("read header: {e}"))?;
        if n == 0 {
            return Err("eof before headers".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
    }

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| "invalid UTF-8 in HTTP headers".to_string())?;
    let mut lines = header_str.split("\r\n");
    let req_line = lines.next().ok_or("empty HTTP request line")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or("missing HTTP method")?.to_string();
    let raw_target = parts.next().ok_or("missing HTTP path")?;
    let path = raw_target
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(raw_target)
        .to_string();

    let mut content_length: usize = 0;
    let mut content_type = String::new();
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            } else if key.eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_string();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    if is_chunked {
        return Err("chunked request body is not supported".to_string());
    }

    if content_length > MAX_REQUEST_BODY_BYTES {
        return Err("request body too large".to_string());
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        body.extend_from_slice(&buf[body_start..]);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(tmp.len());
        let n = stream
            .read(&mut tmp[..to_read])
            .await
            .map_err(|e| format!("read body: {e}"))?;
        if n == 0 {
            return Err("eof while reading request body".to_string());
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    Ok(RawHttpRequest {
        method,
        path,
        content_type,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn http_reason_phrase(status_code: u16) -> &'static str {
    match status_code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// Write a complete `application/json` HTTP/1.1 response with CORS headers and `Connection: close`.
pub(super) async fn write_json_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    payload: &Value,
) -> Result<(), String> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let header = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(&body).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())
}

/// Write an OpenAI-compatible JSON error envelope (`{"error": {"message", "type"}}`).
pub(super) async fn write_error_json(
    stream: &mut TcpStream,
    status_code: u16,
    error_type: &str,
    message: impl AsRef<str>,
) -> Result<(), String> {
    write_json_response(
        stream,
        status_code,
        http_reason_phrase(status_code),
        &json!({
            "error": {
                "message": message.as_ref(),
                "type": error_type,
            }
        }),
    )
    .await
}

/// Write a `204 No Content` CORS preflight response so browser-based local tools can call the
/// loopback gateway.
pub(super) async fn write_cors_preflight(stream: &mut TcpStream) -> Result<(), String> {
    let resp = "HTTP/1.1 204 No Content\r\n\
        Access-Control-Allow-Origin: *\r\n\
        Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
        Access-Control-Allow-Headers: Content-Type, Authorization\r\n\
        Connection: close\r\n\r\n";
    stream
        .write_all(resp.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())
}

/// Forward a `/v1/chat/completions` JSON request body to the upstream `llama-server` and stream
/// the response back to the client using HTTP/1.1 chunked encoding.
///
/// Both the upstream request send and the chunked streaming relay listen on `cancel` with
/// `biased` selection so shutting down the gateway aborts stalled requests immediately.
/// Returns `Ok(true)` when the upstream response was successfully streamed to completion,
/// or `Ok(false)` when an upstream connection error was converted into an HTTP 502 JSON response.
pub(super) async fn forward_chat_upstream_cancellable(
    stream: &mut TcpStream,
    upstream_url: &str,
    api_key: &str,
    body: Vec<u8>,
    timeout: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> Result<bool, String> {
    if *cancel.borrow() {
        return Err("gateway shutting down".to_string());
    }

    let client = build_http_client_for_url(upstream_url, timeout)
        .map_err(|e| format!("build forward client: {e}"))?;

    // Phase 1: wait for upstream response headers while honoring gateway shutdown.
    let send_fut = client
        .post(upstream_url)
        .header("Content-Type", "application/json")
        .bearer_auth(api_key)
        .body(body)
        .send();

    let upstream = tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => return Err("gateway shutting down".to_string()),
        res = send_fut => match res {
            Ok(resp) => resp,
            Err(err) => {
                if *cancel.borrow() {
                    return Err("gateway shutting down".to_string());
                }
                write_error_json(
                    stream,
                    502,
                    "upstream_error",
                    format!("Upstream llama-server error: {err}"),
                )
                .await?;
                return Ok(false);
            }
        }
    };

    // Phase 2: relay response chunks while honoring gateway shutdown on either side.
    if *cancel.borrow() {
        return Err("gateway shutting down".to_string());
    }
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => Err("gateway shutting down".to_string()),
        res = write_chunked_upstream_response(stream, upstream) => res.map(|()| true),
    }
}

async fn write_chunked_upstream_response(
    stream: &mut TcpStream,
    upstream: reqwest::Response,
) -> Result<(), String> {
    let status = upstream.status();
    let content_type = upstream
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let header = format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: {content_type}\r\n\
         Transfer-Encoding: chunked\r\n\
         Cache-Control: no-cache\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("OK"),
    );
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;

    let mut byte_stream = upstream.bytes_stream();
    while let Some(chunk_res) = byte_stream.next().await {
        let chunk = chunk_res.map_err(|e| format!("upstream stream: {e}"))?;
        if chunk.is_empty() {
            continue;
        }
        let prefix = format!("{:X}\r\n", chunk.len());
        stream
            .write_all(prefix.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stream.write_all(&chunk).await.map_err(|e| e.to_string())?;
        stream.write_all(b"\r\n").await.map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;
    }

    stream
        .write_all(b"0\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())
}

/// Extract the `boundary` parameter from a `multipart/form-data` `Content-Type` header.
pub(super) fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let b = v.trim().trim_matches('"');
                if !b.is_empty() {
                    return Some(b.to_string());
                }
            }
        }
    }
    None
}

/// Extract the `model` field and raw `file` bytes from a `multipart/form-data` transcription body.
pub(super) fn parse_multipart_transcription(body: &[u8], boundary: &str) -> (String, Option<Vec<u8>>) {
    let delimiter = format!("--{boundary}");
    let delim_bytes = delimiter.as_bytes();
    let mut model = String::new();
    let mut file_bytes: Option<Vec<u8>> = None;

    let mut pos = 0usize;
    while let Some(rel) = find_subslice(&body[pos..], delim_bytes) {
        let start = pos + rel + delim_bytes.len();
        if body[start..].starts_with(b"--") {
            break;
        }
        let part_start = if body[start..].starts_with(b"\r\n") {
            start + 2
        } else if body[start..].starts_with(b"\n") {
            start + 1
        } else {
            start
        };
        let next_rel = match find_subslice(&body[part_start..], delim_bytes) {
            Some(r) => r,
            None => break,
        };
        let mut part_end = part_start + next_rel;
        if part_end >= 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end >= 1 && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }
        let part = &body[part_start..part_end];
        if let Some(hdr_end) = find_header_end(part) {
            let headers = String::from_utf8_lossy(&part[..hdr_end]);
            let payload = &part[hdr_end + 4..];
            if headers.contains("name=\"model\"") {
                model = String::from_utf8_lossy(payload).trim().to_string();
            } else if headers.contains("name=\"file\"") {
                file_bytes = Some(payload.to_vec());
            }
        }
        pos = part_start + next_rel;
    }

    (model, file_bytes)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Parse a standard RIFF/WAVE PCM16 buffer into `(sample_rate, mono_pcm16_le_bytes)`.
pub(super) fn parse_wav_pcm16(wav: &[u8]) -> Result<(u32, Vec<u8>), String> {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err("无效的 WAV 文件头（需要 RIFF/WAVE PCM16 格式）".to_string());
    }

    let mut offset = 12usize;
    let mut sample_rate: Option<u32> = None;
    let mut channels: Option<u16> = None;
    let mut bits_per_sample: Option<u16> = None;
    let mut audio_format: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;

    while offset + 8 <= wav.len() {
        let chunk_id = &wav[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            wav[offset + 4],
            wav[offset + 5],
            wav[offset + 6],
            wav[offset + 7],
        ]) as usize;
        offset += 8;
        let end = offset.saturating_add(chunk_size).min(wav.len());
        let chunk = &wav[offset..end];

        if chunk_id == b"fmt " && chunk.len() >= 16 {
            audio_format = Some(u16::from_le_bytes([chunk[0], chunk[1]]));
            channels = Some(u16::from_le_bytes([chunk[2], chunk[3]]));
            sample_rate = Some(u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]));
            bits_per_sample = Some(u16::from_le_bytes([chunk[14], chunk[15]]));
        } else if chunk_id == b"data" {
            data_slice = Some(chunk);
            break;
        }

        // RIFF chunks are word-aligned (2 bytes).
        offset = end + (chunk_size % 2);
    }

    let sr = sample_rate.ok_or("WAV 缺少 fmt 采样率信息")?;
    let ch = channels.ok_or("WAV 缺少声道数信息")?;
    let bps = bits_per_sample.ok_or("WAV 缺少位深信息")?;
    let fmt = audio_format.unwrap_or(0);
    if fmt != 1 || bps != 16 || sr == 0 || ch == 0 {
        return Err(format!(
            "仅支持 PCM16 WAV（当前格式={fmt}, 位深={bps}, 声道={ch}, 采样率={sr}）"
        ));
    }
    let data = data_slice.ok_or("WAV 缺少 data 音频块")?;

    if ch == 1 {
        return Ok((sr, data.to_vec()));
    }

    // Downmix multi-channel PCM16 to mono by averaging each frame.
    let frame_bytes = usize::from(ch) * 2;
    let mut mono = Vec::with_capacity(data.len() / usize::from(ch));
    for frame in data.chunks_exact(frame_bytes) {
        let mut sum: i32 = 0;
        for c in 0..usize::from(ch) {
            sum += i32::from(i16::from_le_bytes([frame[c * 2], frame[c * 2 + 1]]));
        }
        let avg = (sum / i32::from(ch)).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        mono.extend_from_slice(&avg.to_le_bytes());
    }
    Ok((sr, mono))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use crate::openai_audio_http::{build_multipart_transcription_body, pcm16_to_wav};

    async fn read_request_headers(stream: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if find_header_end(&buf).is_some() {
                break;
            }
        }
        buf
    }

    #[test]
    fn multipart_parser_extracts_model_and_wav_payload() {
        let wav = pcm16_to_wav(&[0x10, 0x20, 0x30, 0x40], 16_000, 1);
        let boundary = "----TestBoundary123";
        let body = build_multipart_transcription_body(
            boundary,
            &wav,
            "sherpa-sensevoice-small-int8",
            Some("zh"),
        );
        let ct = format!("multipart/form-data; boundary={boundary}");
        assert_eq!(extract_multipart_boundary(&ct).as_deref(), Some(boundary));
        let (model, extracted) = parse_multipart_transcription(&body, boundary);
        assert_eq!(model, "sherpa-sensevoice-small-int8");
        assert_eq!(extracted.as_deref(), Some(wav.as_slice()));
    }

    #[test]
    fn parse_wav_pcm16_round_trips_mono_and_downmixes_stereo() {
        let mono_pcm = vec![0x01, 0x02, 0xFF, 0x7F];
        let wav = pcm16_to_wav(&mono_pcm, 16_000, 1);
        let (sr, out) = parse_wav_pcm16(&wav).unwrap();
        assert_eq!(sr, 16_000);
        assert_eq!(out, mono_pcm);

        // Stereo frame: (1000, 3000) -> average 2000
        let mut stereo = Vec::new();
        stereo.extend_from_slice(&1000i16.to_le_bytes());
        stereo.extend_from_slice(&3000i16.to_le_bytes());
        let stereo_wav = pcm16_to_wav(&stereo, 16_000, 2);
        let (sr2, mono_out) = parse_wav_pcm16(&stereo_wav).unwrap();
        assert_eq!(sr2, 16_000);
        assert_eq!(i16::from_le_bytes(mono_out[0..2].try_into().unwrap()), 2000);

        assert!(parse_wav_pcm16(b"not a wav").is_err());

        // Non-PCM16 format (IEEE float = 3) must be rejected.
        let mut float_wav = pcm16_to_wav(&[0u8; 4], 16_000, 1);
        float_wav[20..22].copy_from_slice(&3u16.to_le_bytes());
        assert!(parse_wav_pcm16(&float_wav).is_err());

        // Zero channels must be rejected.
        let mut zero_ch_wav = pcm16_to_wav(&[0u8; 4], 16_000, 1);
        zero_ch_wav[22..24].copy_from_slice(&0u16.to_le_bytes());
        assert!(parse_wav_pcm16(&zero_ch_wav).is_err());

        // Valid RIFF/WAVE + fmt chunk without a `data` chunk must be rejected.
        let mut no_data = Vec::new();
        no_data.extend_from_slice(b"RIFF");
        no_data.extend_from_slice(&36u32.to_le_bytes());
        no_data.extend_from_slice(b"WAVE");
        no_data.extend_from_slice(b"fmt ");
        no_data.extend_from_slice(&16u32.to_le_bytes());
        no_data.extend_from_slice(&1u16.to_le_bytes()); // PCM
        no_data.extend_from_slice(&1u16.to_le_bytes()); // mono
        no_data.extend_from_slice(&16_000u32.to_le_bytes());
        no_data.extend_from_slice(&32_000u32.to_le_bytes());
        no_data.extend_from_slice(&2u16.to_le_bytes());
        no_data.extend_from_slice(&16u16.to_le_bytes());
        no_data.extend_from_slice(&[0u8; 8]); // pad to >= 44 bytes without `data`
        assert!(parse_wav_pcm16(&no_data).unwrap_err().contains("data"));
    }

    #[tokio::test]
    async fn write_error_json_formats_openai_error_envelope() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_fut = async move {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).await.unwrap();
            raw
        };
        let server_fut = async move {
            let (mut server, _) = listener.accept().await.unwrap();
            write_error_json(&mut server, 404, "model_not_found", "missing model")
                .await
                .unwrap();
        };

        let (raw, ()) = tokio::join!(client_fut, server_fut);
        let text = String::from_utf8(raw).unwrap();
        assert!(
            text.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "unexpected status line: {text}"
        );
        let (_, body) = text.split_once("\r\n\r\n").unwrap();
        let json: Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["error"]["type"], "model_not_found");
        assert_eq!(json["error"]["message"], "missing model");
    }

    #[tokio::test]
    async fn read_http_request_honors_timeout_and_cancel() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();

        // 1) Idle client without sending headers hits read timeout.
        let _client1 = TcpStream::connect(addr).await.unwrap();
        let (mut server1, _) = listener.accept().await.unwrap();
        let (_tx1, mut rx1) = watch::channel(false);
        let err = read_http_request(&mut server1, &mut rx1, Duration::from_millis(50))
            .await
            .err()
            .expect("expected read timeout");
        assert!(err.contains("timed out"), "unexpected error: {err}");

        // 2) Shutdown cancel interrupts waiting read promptly before long timeout.
        let _client2 = TcpStream::connect(addr).await.unwrap();
        let (mut server2, _) = listener.accept().await.unwrap();
        let (tx2, mut rx2) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = tx2.send(true);
        });
        let start = std::time::Instant::now();
        let err = read_http_request(&mut server2, &mut rx2, Duration::from_secs(5))
            .await
            .err()
            .expect("expected cancellation");
        assert!(err.contains("shutting down"), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn forward_chat_upstream_aborts_promptly_when_cancelled_before_headers() {
        let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            let Ok((mut sock, _)) = upstream_listener.accept().await else {
                return;
            };
            let _ = read_request_headers(&mut sock).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let client_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let _client = TcpStream::connect(client_addr).await.unwrap();
        let (mut server_side, _) = client_listener.accept().await.unwrap();

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = cancel_tx.send(true);
        });

        let url = format!("http://{upstream_addr}/v1/chat/completions");
        let start = std::time::Instant::now();
        let err = forward_chat_upstream_cancellable(
            &mut server_side,
            &url,
            "test-key",
            b"{}".to_vec(),
            Duration::from_secs(10),
            &mut cancel_rx,
        )
        .await
        .expect_err("expected cancellation before headers");
        assert!(err.contains("shutting down"), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_secs(2));

        upstream_task.abort();
    }

    #[tokio::test]
    async fn forward_chat_upstream_aborts_promptly_when_cancelled_mid_stream() {
        let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            let Ok((mut sock, _)) = upstream_listener.accept().await else {
                return;
            };
            let _ = read_request_headers(&mut sock).await;
            let first = b"HTTP/1.1 200 OK\r\n\
                Content-Type: text/event-stream\r\n\
                Transfer-Encoding: chunked\r\n\r\n\
                d\r\ndata: hello\n\n\r\n";
            let _ = sock.write_all(first).await;
            let _ = sock.flush().await;
            // Keep the upstream socket open so the forwarder blocks waiting for the next chunk.
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let client_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let mut client = TcpStream::connect(client_addr).await.unwrap();
        let (mut server_side, _) = client_listener.accept().await.unwrap();

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let url = format!("http://{upstream_addr}/v1/chat/completions");
        let forward_task = tokio::spawn(async move {
            forward_chat_upstream_cancellable(
                &mut server_side,
                &url,
                "test-key",
                b"{}".to_vec(),
                Duration::from_secs(10),
                &mut cancel_rx,
            )
            .await
        });

        // Wait until the first SSE chunk reaches the downstream client before triggering cancel.
        let mut received = Vec::new();
        let mut tmp = [0u8; 512];
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let n = client.read(&mut tmp).await.unwrap();
                assert!(n > 0, "stream closed before first chunk arrived");
                received.extend_from_slice(&tmp[..n]);
                if String::from_utf8_lossy(&received).contains("data: hello") {
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for first SSE chunk");

        let start = std::time::Instant::now();
        let _ = cancel_tx.send(true);
        let err = tokio::time::timeout(Duration::from_secs(2), forward_task)
            .await
            .expect("forwarder did not exit promptly after mid-stream cancel")
            .unwrap()
            .expect_err("expected cancellation mid-stream");
        assert!(err.contains("shutting down"), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_secs(2));

        upstream_task.abort();
    }

    #[tokio::test]
    async fn forward_chat_upstream_streams_chunked_body_to_completion() {
        let payload = br#"{"ok":"true"}"#;
        let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            let (mut sock, _) = upstream_listener.accept().await.unwrap();
            let _ = read_request_headers(&mut sock).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.write_all(payload).await.unwrap();
            sock.flush().await.unwrap();
        });

        let client_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let mut client = TcpStream::connect(client_addr).await.unwrap();
        let (mut server_side, _) = client_listener.accept().await.unwrap();

        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let url = format!("http://{upstream_addr}/v1/chat/completions");
        let client_fut = async move {
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).await.unwrap();
            raw
        };
        let forward_fut = async move {
            forward_chat_upstream_cancellable(
                &mut server_side,
                &url,
                "test-key",
                b"{}".to_vec(),
                Duration::from_secs(5),
                &mut cancel_rx,
            )
            .await
        };

        let (raw, res) = tokio::join!(client_fut, forward_fut);
        assert!(res.unwrap());
        let text = String::from_utf8(raw).unwrap();
        assert!(text.contains("Transfer-Encoding: chunked"), "got: {text}");
        assert!(text.contains(r#"{"ok":"true"}"#), "got: {text}");
        assert!(text.ends_with("0\r\n\r\n"), "got: {text}");

        upstream_task.await.unwrap();
    }

    #[tokio::test]
    async fn forward_chat_upstream_writes_502_and_returns_false_on_upstream_error() {
        // Accept and immediately close the upstream socket to trigger a fast upstream error.
        let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move {
            let (sock, _) = upstream_listener.accept().await.unwrap();
            drop(sock);
        });

        let client_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let mut client = TcpStream::connect(client_addr).await.unwrap();
        let (mut server_side, _) = client_listener.accept().await.unwrap();

        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let url = format!("http://{upstream_addr}/v1/chat/completions");
        let client_fut = async move {
            let mut raw = Vec::new();
            client.read_to_end(&mut raw).await.unwrap();
            raw
        };
        let forward_fut = async move {
            forward_chat_upstream_cancellable(
                &mut server_side,
                &url,
                "test-key",
                b"{}".to_vec(),
                Duration::from_secs(5),
                &mut cancel_rx,
            )
            .await
        };

        let (raw, res) = tokio::join!(client_fut, forward_fut);
        assert!(!res.unwrap());
        let text = String::from_utf8(raw).unwrap();
        assert!(text.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "got: {text}");
        let (_, body) = text.split_once("\r\n\r\n").unwrap();
        let json: Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["error"]["type"], "upstream_error");

        upstream_task.await.unwrap();
    }
}
