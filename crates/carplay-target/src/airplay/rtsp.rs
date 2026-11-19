//! Minimal RTSP/1.0 message parser + builder for the CarPlay control channel
//! (OPTIONS, SETUP, RECORD, GET/SET_PARAMETER, TEARDOWN, POST /command, /feedback).

use bytes::{BufMut, Bytes, BytesMut};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RtspParseError {
    #[error("need more bytes")]
    Incomplete,
    #[error("malformed request line")]
    BadRequestLine,
    #[error("bad header line {0:?}")]
    BadHeader(String),
    #[error("bad content-length")]
    BadContentLength,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub version: String,
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
}

impl Request {
    pub fn cseq(&self) -> Option<&str> {
        self.header("cseq")
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
    }
    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }

    /// Parse one message from the front of `buf`; returns the request and bytes consumed.
    pub fn parse(buf: &[u8]) -> Result<(Request, usize), RtspParseError> {
        let head_end = find_double_crlf(buf).ok_or(RtspParseError::Incomplete)?;
        let head =
            std::str::from_utf8(&buf[..head_end]).map_err(|_| RtspParseError::BadRequestLine)?;
        let mut lines = head.split("\r\n");
        let req_line = lines.next().ok_or(RtspParseError::BadRequestLine)?;
        let mut parts = req_line.split_whitespace();
        let method = parts
            .next()
            .ok_or(RtspParseError::BadRequestLine)?
            .to_string();
        let uri = parts
            .next()
            .ok_or(RtspParseError::BadRequestLine)?
            .to_string();
        let version = parts
            .next()
            .ok_or(RtspParseError::BadRequestLine)?
            .to_string();

        let mut headers = BTreeMap::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let (k, v) = line
                .split_once(':')
                .ok_or_else(|| RtspParseError::BadHeader(line.to_string()))?;
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }

        let body_len: usize = match headers.get("content-length") {
            Some(v) => v
                .trim()
                .parse()
                .map_err(|_| RtspParseError::BadContentLength)?,
            None => 0,
        };
        let total = head_end + 4 + body_len;
        if buf.len() < total {
            return Err(RtspParseError::Incomplete);
        }
        let body = Bytes::copy_from_slice(&buf[head_end + 4..total]);
        Ok((
            Request {
                method,
                uri,
                version,
                headers,
                body,
            },
            total,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

impl Response {
    pub fn ok(cseq: Option<&str>) -> Response {
        let mut r = Response {
            status: 200,
            reason: "OK".into(),
            headers: Vec::new(),
            body: Bytes::new(),
        };
        if let Some(c) = cseq {
            r.headers.push(("CSeq".into(), c.to_string()));
        }
        r.headers.push(("Server".into(), "AirTunes/366.0".into()));
        r
    }

    pub fn header(mut self, k: &str, v: &str) -> Response {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }

    pub fn body(mut self, content_type: &str, body: impl Into<Bytes>) -> Response {
        self.body = body.into();
        self.headers
            .push(("Content-Type".into(), content_type.to_string()));
        self
    }

    pub fn encode(&self) -> Bytes {
        let mut b = BytesMut::new();
        b.put_slice(format!("RTSP/1.0 {} {}\r\n", self.status, self.reason).as_bytes());
        let mut wrote_len = false;
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("content-length") {
                wrote_len = true;
            }
            b.put_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        if !self.body.is_empty() && !wrote_len {
            b.put_slice(format!("Content-Length: {}\r\n", self.body.len()).as_bytes());
        }
        b.put_slice(b"\r\n");
        b.extend_from_slice(&self.body);
        b.freeze()
    }
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Standard reply to OPTIONS: advertise the CarPlay method set.
pub fn options_public() -> &'static str {
    "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER, POST, GET"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_options_no_body() {
        let raw = b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: AirPlay/366\r\n\r\n";
        let (r, n) = Request::parse(raw).unwrap();
        assert_eq!(n, raw.len());
        assert_eq!(r.method, "OPTIONS");
        assert_eq!(r.uri, "*");
        assert_eq!(r.cseq(), Some("1"));
        assert_eq!(r.header("user-agent"), Some("AirPlay/366"));
    }

    #[test]
    fn parse_setup_with_body_and_leftover() {
        let body = b"\x00\x01\x02\x03";
        let mut raw = format!("SETUP rtsp://x/stream RTSP/1.0\r\nCSeq: 2\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        raw.extend_from_slice(body);
        raw.extend_from_slice(b"NEXT"); // trailing bytes of the next message
        let (r, n) = Request::parse(&raw).unwrap();
        assert_eq!(r.method, "SETUP");
        assert_eq!(r.body.as_ref(), body);
        assert_eq!(&raw[n..], b"NEXT");
        assert_eq!(r.content_type(), Some("application/x-apple-binary-plist"));
    }

    #[test]
    fn incomplete_detected() {
        assert_eq!(
            Request::parse(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n"),
            Err(RtspParseError::Incomplete)
        );
        let partial = b"RECORD x RTSP/1.0\r\nContent-Length: 10\r\n\r\nshort";
        assert_eq!(Request::parse(partial), Err(RtspParseError::Incomplete));
    }

    #[test]
    fn response_roundtrips_through_request_headers() {
        let resp = Response::ok(Some("5"))
            .header("Public", options_public())
            .encode();
        let s = std::str::from_utf8(&resp).unwrap();
        assert!(s.starts_with("RTSP/1.0 200 OK\r\n"));
        assert!(s.contains("CSeq: 5\r\n"));
        assert!(s.contains("Public: ANNOUNCE, SETUP"));
        assert!(s.ends_with("\r\n\r\n"));
    }

    #[test]
    fn response_sets_content_length() {
        let r = Response::ok(Some("1")).body("text/parameters", Bytes::from_static(b"volume: 0.5"));
        let s = String::from_utf8(r.encode().to_vec()).unwrap();
        assert!(s.contains("Content-Length: 11\r\n"));
        assert!(s.ends_with("volume: 0.5"));
    }
}
