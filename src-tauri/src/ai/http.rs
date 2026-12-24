//! Cliente HTTP/1.1 mínimo, solo para servidores locales (`127.0.0.1`).
//!
//! Los modelos siempre están en esta máquina, así que no hace falta TLS ni
//! un cliente completo: así no se añade ninguna dependencia (ni `tokio`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde_json::Value;

use super::provider::AiError;

const JSON: &str = "application/json; charset=utf-8";

/// `http://127.0.0.1:11434/v1` → (`127.0.0.1:11434`, `/v1`).
pub fn split_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("http://")?;
    let (host, path) = rest.find('/').map_or((rest, ""), |i| (&rest[..i], &rest[i..]));
    let host = if host.contains(':') { host.to_string() } else { format!("{host}:80") };
    Some((host, path.trim_end_matches('/').to_string()))
}

fn connect(addr: &str, timeout: Duration) -> Result<TcpStream, AiError> {
    let sa: SocketAddr = addr
        .to_socket_addrs()
        .map_err(|e| AiError(format!("address {addr}: {e}")))?
        .next()
        .ok_or_else(|| AiError(format!("address {addr}")))?;
    if !sa.ip().is_loopback() {
        return Err(AiError(format!("{addr} is not local")));
    }
    let s = TcpStream::connect_timeout(&sa, Duration::from_secs(2)).map_err(|e| AiError(format!("connect {addr}: {e}")))?;
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
    let _ = s.set_nodelay(true);
    Ok(s)
}

fn request(addr: &str, method: &str, path: &str, content_type: &str, body: &[u8], timeout: Duration) -> Result<(u16, Vec<u8>), AiError> {
    let mut s = connect(addr, timeout)?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {content_type}\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).and_then(|()| s.write_all(body)).map_err(|e| AiError(format!("send: {e}")))?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(|e| AiError(format!("read: {e}")))?;
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Result<(u16, Vec<u8>), AiError> {
    let end = memchr::memmem::find(raw, b"\r\n\r\n").ok_or_else(|| AiError("bad response".into()))?;
    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
    let status = head.split_whitespace().nth(1).and_then(|c| c.parse::<u16>().ok()).ok_or_else(|| AiError("bad status".into()))?;
    let body = &raw[end + 4..];
    let body = if head.contains("transfer-encoding: chunked") { dechunk(body) } else { body.to_vec() };
    Ok((status, body))
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    while let Some(eol) = memchr::memmem::find(b, b"\r\n") {
        let size = std::str::from_utf8(&b[..eol]).ok().and_then(|s| usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok());
        let Some(size) = size.filter(|&n| n > 0) else { break };
        let start = eol + 2;
        let Some(chunk) = b.get(start..start + size) else { break };
        out.extend_from_slice(chunk);
        b = b.get(start + size + 2..).unwrap_or(&[]);
    }
    out
}

pub fn get_ok(addr: &str, path: &str) -> bool {
    request(addr, "GET", path, JSON, &[], Duration::from_secs(2)).is_ok_and(|(st, _)| st == 200)
}

pub fn post_json(addr: &str, path: &str, body: &Value, timeout: Duration) -> Result<Value, AiError> {
    let bytes = serde_json::to_vec(body).map_err(|e| AiError(e.to_string()))?;
    json_reply(request(addr, "POST", path, JSON, &bytes, timeout)?)
}

/// Un formulario con un archivo (`file`), como lo pide `whisper-server`.
pub fn post_multipart(addr: &str, path: &str, fields: &[(&str, &str)], file_name: &str, file: &[u8], timeout: Duration) -> Result<Value, AiError> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let boundary = format!("----musicrg{nanos:x}");
    let body = multipart_body(&boundary, fields, file_name, file);
    json_reply(request(addr, "POST", path, &format!("multipart/form-data; boundary={boundary}"), &body, timeout)?)
}

fn multipart_body(boundary: &str, fields: &[(&str, &str)], file_name: &str, file: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(file.len() + 512);
    for (k, v) in fields {
        b.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    b.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes(),
    );
    b.extend_from_slice(file);
    b.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    b
}

fn json_reply((status, body): (u16, Vec<u8>)) -> Result<Value, AiError> {
    let v: Value = serde_json::from_slice(&body).map_err(|e| AiError(format!("json ({status}): {e}")))?;
    if status != 200 {
        let msg = v["error"]["message"].as_str().or_else(|| v["error"].as_str()).unwrap_or("error");
        return Err(AiError(format!("HTTP {status}: {msg}")));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_urls() {
        assert_eq!(split_url("http://127.0.0.1:11434/v1/"), Some(("127.0.0.1:11434".into(), "/v1".into())));
        assert_eq!(split_url("http://localhost"), Some(("localhost:80".into(), String::new())));
        assert_eq!(split_url("https://x"), None);
    }

    #[test]
    fn parses_plain_and_chunked() {
        let r = parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").ok();
        assert_eq!(r, Some((200, b"{}".to_vec())));
        let r = parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":1}\r\n0\r\n\r\n").ok();
        assert_eq!(r, Some((200, b"{\"a\":1}".to_vec())));
    }

    #[test]
    fn multipart_has_fields_and_file() {
        let b = multipart_body("XyZ", &[("language", "es")], "a.wav", b"RIFF");
        let s = String::from_utf8_lossy(&b);
        assert!(s.contains("--XyZ\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nes\r\n"));
        assert!(s.contains("name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\r\n"));
        assert!(s.ends_with("--XyZ--\r\n"));
    }

    #[test]
    fn refuses_remote_hosts() {
        assert!(post_json("8.8.8.8:80", "/", &Value::Null, Duration::from_secs(1)).is_err_and(|e| e.0.contains("not local")));
    }
}
