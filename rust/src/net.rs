use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::fsx;
use crate::proc::run;

static PROXY: OnceLock<Proxy> = OnceLock::new();

#[derive(Debug, Clone, PartialEq)]
pub struct Proxy {
    pub url: String,
    pub insecure: bool,
}

pub fn use_proxy(proxy: Proxy) {
    let _ = PROXY.set(proxy);
}

fn curl() -> crate::proc::Run {
    let mut command = run("curl").args(["-fsSL", "--retry", "2", "--connect-timeout", "20"]);
    if let Some(proxy) = PROXY.get() {
        command = command.args(["--proxy", &proxy.url]);
        if proxy.insecure {
            command = command.arg("--insecure");
        }
    }
    command
}

pub fn get_text(url: &str) -> Result<String> {
    curl()
        .args(["--", url])
        .capture()
        .with_context(|| format!("Unable to download {url}"))
}

/// Downloads to a temporary name first, so an interrupted or tampered
/// download is never mistaken for the real file.
pub fn download(url: &str, to: &Path, sha256: Option<&str>) -> Result<()> {
    let parent = to.parent().context("a download needs a directory")?;
    fsx::ensure_dir(parent)?;
    let staged = tempfile::NamedTempFile::new_in(parent)?;
    curl()
        .arg("-o")
        .arg(staged.path())
        .args(["--", url])
        .capture()
        .with_context(|| format!("Unable to download {url}"))?;
    if let Some(expected) = sha256 {
        let actual = fsx::file_sha256(staged.path())?;
        if actual != expected {
            bail!("The checksum of {url} is {actual}, not the expected {expected}.");
        }
    }
    staged.persist(to)?;
    Ok(())
}

#[derive(Debug, Default)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        let (_, value) = self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name))?;
        Some(value)
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        let named = move |(key, _): &&(String, String)| key.eq_ignore_ascii_case(name);
        self.headers.iter().filter(named).map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Result<Value> {
        fsx::parse_json(&self.body)
    }

    /// Fails unless the server accepted the request.
    pub fn accepted(self) -> Result<Self> {
        match self.status {
            200..300 => Ok(self),
            status => bail!("Request failed with status code {status}"),
        }
    }

    /// Takes what curl dumps: a block of headers for every hop, of which the last one counts.
    fn from_dump(headers: &str, body: String) -> Self {
        let text = headers.replace("\r\n", "\n");
        let last = text.split("\n\n").filter(|block| block.starts_with("HTTP/")).last();
        let mut lines = last.unwrap_or_default().lines();
        let status = lines.next().and_then(|line| line.split(' ').nth(1)?.parse().ok());
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().into(), value.trim().into()))
            .collect();
        Self { status: status.unwrap_or(0), headers, body }
    }
}

fn quoted(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{}\"", escaped.replace('\n', "\\n").replace('\r', "\\r").replace('\t', "\\t"))
}

/// Sends headers and body through curl's standard input, where no other process can read them.
pub fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Result<Response> {
    let dump = tempfile::NamedTempFile::new()?;
    let mut command = run("curl")
        .args(["-sS", "--connect-timeout", "20", "--config", "-", "--dump-header"])
        .arg(dump.path());
    if let Some(proxy) = PROXY.get() {
        command = command.args(["--proxy", &proxy.url]);
        if proxy.insecure {
            command = command.arg("--insecure");
        }
    }
    let mut config = format!("url = {}\ncompressed\n", quoted(url));
    match method {
        "HEAD" => config.push_str("head\n"),
        "GET" => config.push_str("location\n"),
        method => config.push_str(&format!("request = {method}\n")),
    }
    for (name, value) in headers {
        config.push_str(&format!("header = {}\n", quoted(&format!("{name}: {value}"))));
    }
    if let Some(body) = body {
        config.push_str(&format!("data-raw = {}\n", quoted(&body.to_string())));
    }
    let mut child = command
        .command()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Unable to run curl")?;
    child.stdin.take().context("curl has no input")?.write_all(config.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("Unable to reach {url}: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let body = String::from_utf8_lossy(&output.stdout).into_owned();
    Ok(Response::from_dump(&fsx::read_text(dump.path())?, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read};

    #[test]
    fn requests_carry_headers_and_body() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let received = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            stream
                .write_all(b"HTTP/1.1 409 Conflict\r\nSet-Cookie: a=1\r\nset-cookie: b=2\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
            (head, String::from_utf8(body).unwrap())
        });
        let body = json!({"text": "\"quoted\" \\ and\nmore", "é": 1});
        let url = format!("http://127.0.0.1:{port}/x?y=1");
        let headers = [("Cookie", "k=\"v\""), ("Content-Type", "application/json")];
        let response = request("POST", &url, &headers, Some(&body)).unwrap();
        let (head, sent) = received.join().unwrap();
        assert!(head.starts_with("POST /x?y=1 "), "{head}");
        assert!(head.contains("Cookie: k=\"v\""), "{head}");
        assert_eq!(fsx::parse_json(&sent).unwrap(), body);
        assert_eq!(response.status, 409);
        assert_eq!(response.all("Set-Cookie").collect::<Vec<_>>(), ["a=1", "b=2"]);
        assert!(response.accepted().is_err());
    }

    #[test]
    fn only_the_last_hop_counts() {
        let dump = "HTTP/1.1 302 Found\r\nLocation: /a\r\n\r\nHTTP/2 200 \r\nX-A: 1: 2\r\n\r\n";
        let response = Response::from_dump(dump, String::new());
        assert_eq!((response.status, response.header("x-a")), (200, Some("1: 2")));
        assert_eq!(response.header("location"), None);
    }
}
