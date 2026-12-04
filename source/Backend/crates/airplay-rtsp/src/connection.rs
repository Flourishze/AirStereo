use crate::{RtspRequest, RtspResponse};
use airplay_core::{AirPlayError, Result};
use airplay_crypto::chacha::HapStreamCipher;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Async RTSP/1.0 TCP transport that transparently upgrades to HAP ChaCha20-Poly1305 framing after pairing.
pub struct RtspConnection {
    stream: TcpStream,
    cipher: Option<HapStreamCipher>,
    read_buf: Vec<u8>,
    encrypted_buf: Vec<u8>,
    read_timed_out: bool,
}

impl RtspConnection {
    pub async fn connect(addr: SocketAddr, timeout: Duration) -> Result<Self> {
        let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| AirPlayError::Timeout(format!("TCP connect to {addr} timed out")))??;
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream,
            cipher: None,
            read_buf: Vec::with_capacity(8192),
            encrypted_buf: Vec::new(),
            read_timed_out: false,
        })
    }

    pub fn enable_encryption(&mut self, cipher: HapStreamCipher) {
        self.cipher = Some(cipher);
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.stream.local_addr()?)
    }

    pub async fn send_request(&mut self, req: &RtspRequest, timeout: Duration) -> Result<RtspResponse> {
        let raw = req.encode();
        let wire = match &mut self.cipher {
            Some(c) => c.encrypt_frame(&raw)?,
            None => raw,
        };
        tokio::time::timeout(timeout, self.stream.write_all(&wire))
            .await
            .map_err(|_| AirPlayError::Timeout(format!("RTSP write {} timed out", req.method)))??;
        // A timed-out GET_PARAMETER may reply during the next request. Never
        // acknowledge SET_PARAMETER (or feedback) with that older response.
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let resp = match tokio::time::timeout_at(deadline, self.read_response()).await {
                Ok(result) => result?,
                Err(_) => {
                    self.read_timed_out = true;
                    return Err(AirPlayError::Timeout(format!("RTSP read {} timed out", req.method)));
                }
            };
            if let Some(expected) = req.headers.get("CSeq") {
                match resp.header("cseq") {
                    Some(actual) if actual != expected => continue,
                    None if self.read_timed_out => continue,
                    _ => {}
                }
            }
            self.read_timed_out = false;
            return Ok(resp);
        }
    }

    async fn read_more(&mut self) -> Result<usize> {
        if let Some(cipher) = &mut self.cipher {
            loop {
                if self.encrypted_buf.len() >= 2 {
                    let hdr = [self.encrypted_buf[0], self.encrypted_buf[1]];
                    let end = u16::from_le_bytes(hdr) as usize + 18;
                    if self.encrypted_buf.len() >= end {
                        let pt = cipher.decrypt_chunk(hdr, &self.encrypted_buf[2..end])?;
                        self.encrypted_buf.drain(..end);
                        self.read_buf.extend_from_slice(&pt);
                        return Ok(pt.len());
                    }
                }
                let n = self.stream.read_buf(&mut self.encrypted_buf).await?;
                if n == 0 { return Err(AirPlayError::Disconnected("RTSP peer closed connection (EOF)".into())); }
            }
        } else {
            let mut tmp = [0u8; 4096];
            let n = self.stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(AirPlayError::Disconnected("RTSP peer closed connection (EOF)".into()));
            }
            self.read_buf.extend_from_slice(&tmp[..n]);
            Ok(n)
        }
    }

    async fn read_response(&mut self) -> Result<RtspResponse> {
        let header_end = loop {
            if let Some(pos) = find_header_end(&self.read_buf) {
                break pos;
            }
            self.read_more().await?;
        };
        let head = self.read_buf[..header_end].to_vec();
        let mut resp = RtspResponse::parse_head(&head)?;
        let content_len = resp.content_length();
        let body_start = header_end + 4;
        let end = body_start.checked_add(content_len).ok_or_else(|| AirPlayError::Rtsp { status: 0, message: "Invalid content length".into() })?;
        while self.read_buf.len() < end {
            self.read_more().await?;
        }
        resp.body.extend_from_slice(&self.read_buf[body_start..end]);
        self.read_buf.drain(..end);
        Ok(resp)
    }

    /// Send raw bytes (encrypted if cipher enabled) — used for Event Channel RTSP 200 OK replies.
    pub async fn write_raw(&mut self, data: &[u8]) -> Result<()> {
        let wire = match &mut self.cipher {
            Some(c) => c.encrypt_frame(data)?,
            None => data.to_vec(),
        };
        self.stream.write_all(&wire).await?;
        Ok(())
    }

    /// Read one incoming RTSP message (request or event) from the receiver on the Event Channel.
    pub async fn read_incoming_message(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(String, Option<String>, Vec<u8>)>> {
        let header_end = loop {
            if let Some(pos) = find_header_end(&self.read_buf) {
                break pos;
            }
            match tokio::time::timeout(timeout, self.read_more()).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => return Ok(None),
            }
        };
        let head = self.read_buf[..header_end].to_vec();
        self.read_buf.drain(..header_end + 4);
        let head_str = String::from_utf8_lossy(&head);
        let mut lines = head_str.split("\r\n");
        let first_line = lines.next().unwrap_or("").to_string();
        let mut cseq = None;
        let mut content_len: usize = 0;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("cseq") {
                    cseq = Some(v.trim().to_string());
                } else if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse::<usize>().unwrap_or(0).min(65_536);
                }
            }
        }
        while self.read_buf.len() < content_len {
            self.read_more().await?;
        }
        let body = if content_len > 0 {
            self.read_buf.drain(..content_len).collect()
        } else {
            Vec::new()
        };
        Ok(Some((first_line, cseq, body)))
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

#[tokio::test]
async fn late_partial_volume_reply_cannot_acknowledge_set_parameter() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut line = [0; 1];
        for seq in 1..=2 {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut line).await.unwrap();
                request.push(line[0]);
            }
            if seq == 1 {
                socket.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: 3\r\n\r\na").await.unwrap();
            } else {
                socket.write_all(b"bcRTSP/1.0 403 Forbidden\r\nCSeq: 2\r\n\r\n").await.unwrap();
            }
        }
    });
    let mut conn = RtspConnection::connect(addr, Duration::from_secs(1)).await.unwrap();
    assert!(matches!(conn.send_request(&RtspRequest::new("GET_PARAMETER", "*").header("CSeq", "1"), Duration::from_millis(100)).await, Err(AirPlayError::Timeout(_))));
    let response = conn.send_request(&RtspRequest::new("SET_PARAMETER", "*").header("CSeq", "2"), Duration::from_secs(2)).await.unwrap();
    assert_eq!(response.status_code, 403);
    server.await.unwrap();
}
