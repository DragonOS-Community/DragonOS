use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{anyhow, ensure, Context, Result};
use reqwest::{blocking::Client, header::RETRY_AFTER, StatusCode, Url};
use tempfile::NamedTempFile;

use super::stdio::StdioUtils;

const MAX_DOWNLOAD_ATTEMPTS: u32 = 3;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_millis(250);

enum DownloadError {
    Retry(anyhow::Error),
    Fatal(anyhow::Error),
}

pub struct FileUtils;

impl FileUtils {
    /// Download an HTTP archive into a staging directory.
    pub fn download_file(url: &str, path: &Path) -> Result<()> {
        let client = Client::builder().timeout(DOWNLOAD_TIMEOUT).build()?;
        Self::download_with_client(&client, url, path)
    }

    fn download_with_client(client: &Client, url: &str, path: &Path) -> Result<()> {
        let url = Url::parse(url).context("invalid archive URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "archive URL must use HTTP or HTTPS"
        );
        let file_name = url
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .filter(|name| !name.is_empty())
            .context("archive URL has no file name")?;
        let destination = path.join(file_name);

        let mut attempt = 1;
        loop {
            match Self::download_attempt(client, &url, &destination) {
                Ok(()) => return Ok(()),
                Err(DownloadError::Fatal(err)) => return Err(err),
                Err(DownloadError::Retry(err)) if attempt == MAX_DOWNLOAD_ATTEMPTS => {
                    return Err(
                        err.context(format!("archive transfer failed after {attempt} attempts"))
                    );
                }
                Err(DownloadError::Retry(err)) => {
                    log::warn!(
                        "Archive transfer attempt {attempt}/{MAX_DOWNLOAD_ATTEMPTS} failed: {err:#}"
                    );
                    thread::sleep(RETRY_DELAY * attempt);
                    attempt += 1;
                }
            }
        }
    }

    fn download_attempt(
        client: &Client,
        url: &Url,
        destination: &Path,
    ) -> Result<(), DownloadError> {
        let mut response = client.get(url.clone()).send().map_err(|err| {
            let retryable = !err.is_builder()
                && !err.is_redirect()
                && (err.is_timeout() || err.is_connect() || err.is_request());
            let err = anyhow::Error::new(err.without_url()).context("requesting archive");
            if retryable {
                DownloadError::Retry(err)
            } else {
                DownloadError::Fatal(err)
            }
        })?;
        let status = response.status();
        if status != StatusCode::OK {
            let err = anyhow!("unexpected HTTP status {status} for archive GET");
            return Err(match status {
                StatusCode::REQUEST_TIMEOUT
                | StatusCode::INTERNAL_SERVER_ERROR
                | StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT
                    if !response.headers().contains_key(RETRY_AFTER) =>
                {
                    DownloadError::Retry(err)
                }
                _ => DownloadError::Fatal(err),
            });
        }

        let directory = destination
            .parent()
            .context("missing archive directory")
            .map_err(DownloadError::Fatal)?;
        let mut file = NamedTempFile::new_in(directory)
            .context("creating temporary archive")
            .map_err(DownloadError::Fatal)?;
        let mut buffer = [0; 32 * 1024];
        loop {
            let size = match response.read(&mut buffer) {
                Ok(0) => break,
                Ok(size) => size,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(DownloadError::Retry(
                        anyhow::Error::new(err).context("reading archive response"),
                    ))
                }
            };
            file.write_all(&buffer[..size])
                .context("writing temporary archive")
                .map_err(DownloadError::Fatal)?;
        }
        file.persist(destination).map_err(|err| {
            DownloadError::Fatal(anyhow::Error::new(err.error).context("publishing archive"))
        })?;
        Ok(())
    }

    /// 递归地复制给定目录下所有文件到另一个文件夹中
    pub fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), String> {
        log::trace!("FileUtils::copy_dir_all: src: {:?}, dst: {:?}", src, dst);
        let mut cmd = Command::new("cp");
        cmd.arg("-r").arg("-f").arg("./").arg(dst);

        cmd.current_dir(src);

        // 创建子进程，执行命令
        let proc: std::process::Child = cmd
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let output = proc.wait_with_output().map_err(|e| e.to_string())?;

        if !output.status.success() {
            return Err(format!(
                "copy_dir_all failed, status: {:?},  stderr: {:?}",
                output.status,
                StdioUtils::tail_n_str(StdioUtils::stderr_to_lines(&output.stderr), 5)
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{BufRead, BufReader},
        net::TcpListener,
        thread::JoinHandle,
        time::Instant,
    };

    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\narchive";
    const DOWN: &[u8] =
        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const TRUNCATED: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\npartial";

    fn serve(responses: &[&'static [u8]]) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let responses = responses.to_vec();
        let server = thread::spawn(move || {
            for response in responses {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "expected another archive GET");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => panic!("accepting archive GET: {err}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = BufReader::new(&mut stream);
                let mut line = String::new();
                assert!(request.read_line(&mut line).unwrap() > 0);
                assert!(line.starts_with("GET /test.tar.xz "));
                while line != "\r\n" {
                    line.clear();
                    assert!(request.read_line(&mut line).unwrap() > 0);
                }
                stream.write_all(response).unwrap();
                stream.shutdown(std::net::Shutdown::Write).unwrap();
            }
        });
        (format!("http://{address}/test.tar.xz"), server)
    }

    fn download(url: &str, path: &Path) -> Result<()> {
        let client = Client::builder()
            .no_proxy()
            .timeout(DOWNLOAD_TIMEOUT)
            .build()?;
        FileUtils::download_with_client(&client, url, path)
    }

    #[test]
    fn successful_get_publishes_complete_archive() {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = serve(&[OK]);
        download(&url, dir.path()).unwrap();
        server.join().unwrap();
        assert_eq!(
            fs::read(dir.path().join("test.tar.xz")).unwrap(),
            b"archive"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn retries_request_disconnect_and_transient_status() {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = serve(&[b"", DOWN, OK]);
        download(&url, dir.path()).unwrap();
        server.join().unwrap();
        assert_eq!(
            fs::read(dir.path().join("test.tar.xz")).unwrap(),
            b"archive"
        );
    }

    #[test]
    fn retries_incomplete_body_without_publishing_partial_data() {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = serve(&[TRUNCATED, OK]);
        download(&url, dir.path()).unwrap();
        server.join().unwrap();
        assert_eq!(
            fs::read(dir.path().join("test.tar.xz")).unwrap(),
            b"archive"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn does_not_publish_error_or_partial_http_responses() {
        for (response, status) in [
            (&b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..], 404),
            (&b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx"[..], 206),
            (&b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..], 429),
            (&b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 15\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..],503),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (url, server) = serve(&[response]);
            let err = download(&url, dir.path()).unwrap_err();
            server.join().unwrap();
            assert!(err.to_string().contains(&status.to_string()), "{err:#}");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn retry_budget_leaves_no_partial_archive() {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = serve(&[TRUNCATED, TRUNCATED, TRUNCATED]);
        let err = download(&url, dir.path()).unwrap_err();
        server.join().unwrap();
        assert!(err.to_string().contains("after 3 attempts"), "{err:#}");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn local_destination_error_is_not_retried() {
        let not_a_directory = NamedTempFile::new().unwrap();
        let (url, server) = serve(&[OK]);
        let err = download(&url, not_a_directory.path()).unwrap_err();
        server.join().unwrap();
        assert_eq!(err.to_string(), "creating temporary archive");
    }
}
