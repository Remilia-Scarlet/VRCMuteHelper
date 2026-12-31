//! Resumable single-file HTTP downloader with magic-header validation, strict HTTP 416
//! verification, and atomic destination replacement.

use std::path::Path;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;

use crate::proxy::build_http_client_for_url;
use crate::transport::wait_cancelled;

use super::ExpectedMagic;

const STREAM_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const PROGRESS_REPORT_STEP_BYTES: u64 = 128 * 1024;
const PROGRESS_REPORT_MIN_INTERVAL: Duration = Duration::from_millis(120);

/// Download a single file with HTTP `Range` resume support, magic-byte validation, and atomic move.
///
/// If the server responds with `416 Range Not Satisfiable`:
/// - Only when `Content-Range: bytes */<total>` matches `existing_len` **and** magic validation
///   passes is the existing `.part` promoted to `dest_path`.
/// - Otherwise the stale or oversized `.part` is removed and the download automatically retries
///   once from byte 0 without a `Range` header.
pub async fn download_file_resumable(
    url: &str,
    dest_path: &Path,
    part_path: &Path,
    expected_magic: ExpectedMagic,
    cancel: &mut watch::Receiver<bool>,
    mut on_progress: impl FnMut(u64, Option<u64>, u64),
) -> Result<u64, String> {
    if *cancel.borrow() {
        return Err("已取消下载".to_string());
    }

    if let Some(parent) = part_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建下载缓存目录失败: {e}"))?;
    }
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建目标目录失败: {e}"))?;
    }

    let client = build_http_client_for_url(url, STREAM_DOWNLOAD_TIMEOUT)
        .map_err(|e| format!("创建下载客户端失败: {e}"))?;

    // Bounded to 2 attempts: attempt 0 may resume via `Range`, and if a stale/oversized `.part`
    // triggers HTTP 416 we remove `.part` and retry once cleanly from byte 0.
    for attempt in 0..2u8 {
        if *cancel.borrow() {
            return Err("已取消下载".to_string());
        }

        let existing_len = tokio::fs::metadata(part_path)
            .await
            .map(|m| if m.is_file() { m.len() } else { 0 })
            .unwrap_or(0);

        let mut req = client.get(url);
        if existing_len > 0 {
            req = req.header("Range", format!("bytes={existing_len}-"));
        }

        let resp = tokio::select! {
            res = req.send() => res.map_err(|e| format!("连接下载源失败: {e}"))?,
            _ = wait_cancelled(cancel) => return Err("已取消下载".to_string()),
        };

        let status = resp.status();
        // Handle HTTP 416 (Range Not Satisfiable): only accept `.part` when the server's
        // `Content-Range: bytes */<total>` confirms exact length parity; never trust a magic-only
        // match on an oversized or mismatched `.part` file.
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 {
            let remote_total = parse_content_range_total(resp.headers().get("content-range"));
            if remote_total == Some(existing_len)
                && verify_file_magic(part_path, expected_magic).await.is_ok()
            {
                atomic_replace(part_path, dest_path).await?;
                return Ok(existing_len);
            }
            let _ = tokio::fs::remove_file(part_path).await;
            if attempt == 0 {
                continue;
            }
            return Err("续传偏移无效，已清理缓存，请重试下载".to_string());
        }

        if !status.is_success() {
            return Err(format!("下载服务器返回 HTTP {}", status.as_u16()));
        }

        let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT && existing_len > 0;
        let total_bytes = if resumed {
            parse_content_range_total(resp.headers().get("content-range"))
                .or_else(|| resp.content_length().map(|rem| existing_len.saturating_add(rem)))
        } else {
            resp.content_length()
        };

        let mut file = if resumed {
            let mut f = tokio::fs::OpenOptions::new()
                .write(true)
                .open(part_path)
                .await
                .map_err(|e| format!("打开续传文件失败: {e}"))?;
            f.seek(std::io::SeekFrom::End(0))
                .await
                .map_err(|e| format!("定位续传文件末尾失败: {e}"))?;
            f
        } else {
            tokio::fs::File::create(part_path)
                .await
                .map_err(|e| format!("创建临时下载文件失败: {e}"))?
        };

        let mut downloaded = if resumed { existing_len } else { 0 };
        let session_start_bytes = downloaded;
        let started_at = Instant::now();
        let mut last_reported_bytes = downloaded;
        let mut last_reported_at = Instant::now();

        on_progress(downloaded, total_bytes, 0);

        let mut stream = resp.bytes_stream();
        loop {
            if *cancel.borrow() {
                let _ = file.flush().await;
                return Err("已取消下载".to_string());
            }
            let next_chunk = tokio::select! {
                biased;
                _ = wait_cancelled(cancel) => {
                    let _ = file.flush().await;
                    return Err("已取消下载".to_string());
                }
                chunk = stream.next() => chunk,
            };

            let Some(chunk_res) = next_chunk else {
                break;
            };
            let chunk = chunk_res.map_err(|e| format!("读取下载数据流失败: {e}"))?;
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("写入本地文件失败（请检查磁盘空间）: {e}"))?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);

            let should_report = downloaded.saturating_sub(last_reported_bytes)
                >= PROGRESS_REPORT_STEP_BYTES
                || last_reported_at.elapsed() >= PROGRESS_REPORT_MIN_INTERVAL
                || total_bytes.is_some_and(|t| downloaded >= t);
            if should_report {
                let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
                let speed_bps =
                    (downloaded.saturating_sub(session_start_bytes) as f64 / elapsed) as u64;
                on_progress(downloaded, total_bytes, speed_bps);
                last_reported_bytes = downloaded;
                last_reported_at = Instant::now();
            }
        }

        file.flush()
            .await
            .map_err(|e| format!("刷新文件缓冲失败: {e}"))?;
        drop(file);

        if downloaded == 0 {
            let _ = tokio::fs::remove_file(part_path).await;
            return Err("下载文件为空".to_string());
        }
        if let Some(expected) = total_bytes {
            if expected > 0 && downloaded != expected {
                return Err(format!(
                    "文件下载不完整（{downloaded}/{expected} 字节），请点击继续续传"
                ));
            }
        }

        if let Err(err) = verify_file_magic(part_path, expected_magic).await {
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(err);
        }

        atomic_replace(part_path, dest_path).await?;
        return Ok(downloaded);
    }

    Err("续传重试失败，请重试下载".to_string())
}

/// Parse total entity length from an HTTP `Content-Range: bytes start-end/total` (or `bytes */total`)
/// header.
pub fn parse_content_range_total(header: Option<&reqwest::header::HeaderValue>) -> Option<u64> {
    let s = header?.to_str().ok()?.trim();
    let (_, total_str) = s.rsplit_once('/')?;
    if total_str == "*" {
        return None;
    }
    total_str.trim().parse::<u64>().ok()
}

pub(super) async fn verify_file_magic(path: &Path, expected: ExpectedMagic) -> Result<(), String> {
    let mut f = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("读取下载文件校验头失败: {e}"))?;
    let mut buf = [0u8; 64];
    let n = tokio::io::AsyncReadExt::read(&mut f, &mut buf)
        .await
        .map_err(|e| format!("读取下载文件头失败: {e}"))?;
    if n < expected.min_header_len() || !expected.matches(&buf[..n]) {
        return Err(format!(
            "下载校验失败：文件不是有效的 {}（可能被代理拦截或返回了错误页）",
            expected.label()
        ));
    }
    Ok(())
}

async fn atomic_replace(src: &Path, dest: &Path) -> Result<(), String> {
    tokio::fs::rename(src, dest)
        .await
        .map_err(|e| format!("移动下载文件到目标路径失败: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vrc-transfer-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn spawn_range_server(body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_bg = Arc::clone(&requests);

        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body.clone();
                let requests_bg = Arc::clone(&requests_bg);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    requests_bg.fetch_add(1, Ordering::SeqCst);

                    let range_start = req.lines().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if !k.eq_ignore_ascii_case("range") {
                            return None;
                        }
                        let rest = v.trim().strip_prefix("bytes=")?;
                        let (start, _) = rest.split_once('-')?;
                        start.parse::<usize>().ok()
                    });

                    let total = body.len();
                    match range_start {
                        Some(start) if start >= total => {
                            let resp = format!(
                                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                        Some(start) => {
                            let slice = &body[start..];
                            let end = total - 1;
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                slice.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(slice).await;
                        }
                        None => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&body).await;
                        }
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });

        (format!("http://{addr}/payload.bin"), requests)
    }

    #[test]
    fn parse_content_range_extracts_total_bytes() {
        let val = reqwest::header::HeaderValue::from_static("bytes 100-199/1024");
        assert_eq!(parse_content_range_total(Some(&val)), Some(1024));

        let unsatisfiable = reqwest::header::HeaderValue::from_static("bytes */2048");
        assert_eq!(parse_content_range_total(Some(&unsatisfiable)), Some(2048));

        let star = reqwest::header::HeaderValue::from_static("bytes 100-199/*");
        assert_eq!(parse_content_range_total(Some(&star)), None);
        assert_eq!(parse_content_range_total(None), None);
    }

    #[tokio::test]
    async fn http_416_promotes_only_when_length_matches_and_recovers_from_oversized_part() {
        let root = make_temp_dir("416");
        let valid_payload = b"GGUF-valid-model-bytes".to_vec();
        let (url, requests) = spawn_range_server(valid_payload.clone()).await;

        // 1) Exact-length valid `.part` promotes directly on 416 without redownloading.
        let dest_exact = root.join("exact.gguf");
        let part_exact = root.join("exact.gguf.part");
        std::fs::write(&part_exact, &valid_payload).unwrap();
        let (_tx, mut cancel) = watch::channel(false);
        let bytes = download_file_resumable(
            &url,
            &dest_exact,
            &part_exact,
            ExpectedMagic::Gguf,
            &mut cancel,
            |_, _, _| {},
        )
        .await
        .unwrap();
        assert_eq!(bytes, valid_payload.len() as u64);
        assert_eq!(std::fs::read(&dest_exact).unwrap(), valid_payload);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // 2) Oversized `.part` with valid magic must NOT be promoted on 416; it must be deleted
        //    and cleanly redownloaded from byte 0.
        let dest_over = root.join("oversized.gguf");
        let part_over = root.join("oversized.gguf.part");
        let mut oversized = valid_payload.clone();
        oversized.extend_from_slice(b"-corrupt-extra-tail");
        std::fs::write(&part_over, &oversized).unwrap();
        let (_tx2, mut cancel2) = watch::channel(false);
        let bytes2 = download_file_resumable(
            &url,
            &dest_over,
            &part_over,
            ExpectedMagic::Gguf,
            &mut cancel2,
            |_, _, _| {},
        )
        .await
        .unwrap();
        assert_eq!(bytes2, valid_payload.len() as u64);
        assert_eq!(std::fs::read(&dest_over).unwrap(), valid_payload);
        assert_eq!(requests.load(Ordering::SeqCst), 3); // 1 exact + 1 (416) + 1 fresh GET

        let _ = std::fs::remove_dir_all(&root);
    }
}
