//! gpsd transport: the TCP JSON session and the TPV/SKY report parser.
//!
//! Consumes the `TPV` and `SKY` report classes with `serde_json`.
//! [`GpsdSession`] is the transport seam: tests script reports directly, and
//! [`TcpSession`] is the on-target socket.
//!
//! gpsd's `?WATCH={"enable":true,"json":true}` is written on connect, so no
//! polling setup is needed beyond reading lines.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::Value;

use super::clock::parse_rfc3339;
use super::GpsError;

/// A `TPV` report. Fields absent from the JSON are `None`/zero, as gpsd omits
/// them per fix mode.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tpv {
    /// 0 = no fix update, 1 = no fix, 2 = 2D, 3 = 3D.
    pub mode: u8,
    pub time: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub alt: f64,
    pub track: f64,
    pub speed: f64,
    pub eph: f64,
    pub eps: f64,
    pub ept: f64,
}

impl Tpv {
    /// The report time as Unix ms, parsed from the ISO8601 field.
    pub fn time_ms(&self) -> Option<i64> {
        self.time.as_deref().and_then(parse_rfc3339)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Satellite {
    pub used: bool,
    pub ss: f64,
}

/// A `SKY` report: dilution of precision plus the satellite list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sky {
    pub hdop: f64,
    pub vdop: f64,
    pub pdop: f64,
    pub satellites: Vec<Satellite>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Report {
    Tpv(Tpv),
    Sky(Sky),
}

/// The gpsd seam.
pub trait GpsdSession {
    fn connect(&mut self) -> Result<(), GpsError>;
    fn close(&mut self);
    /// Return every complete report the socket has right now. `Err` means the
    /// connection is gone and the service must reconnect.
    fn poll(&mut self) -> Result<Vec<Report>, GpsError>;
}

/// Parse one gpsd JSON line. Other classes, and anything malformed, yield
/// `None` — a noisy device must not take the service down.
pub fn parse_line(line: &str) -> Option<Report> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    match value.get("class")?.as_str()? {
        "TPV" => {
            let num = |k: &str| value.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            Some(Report::Tpv(Tpv {
                mode: value.get("mode").and_then(Value::as_u64).unwrap_or(0) as u8,
                time: value
                    .get("time")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                lat: num("lat"),
                lon: num("lon"),
                alt: num("alt"),
                track: num("track"),
                speed: num("speed"),
                eph: num("eph"),
                eps: num("eps"),
                ept: num("ept"),
            }))
        }
        "SKY" => {
            let num = |k: &str| value.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            let satellites = value
                .get("satellites")
                .and_then(Value::as_array)
                .map(|sats| {
                    sats.iter()
                        .map(|s| Satellite {
                            used: s.get("used").and_then(Value::as_bool).unwrap_or(false),
                            ss: s.get("ss").and_then(Value::as_f64).unwrap_or(0.0),
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(Report::Sky(Sky {
                hdop: num("hdop"),
                vdop: num("vdop"),
                pdop: num("pdop"),
                satellites,
            }))
        }
        _ => None,
    }
}

/// A gpsd connection over TCP (`localhost:2947` by default). Reads are
/// non-blocking in effect: a short read timeout drains whatever is buffered and
/// returns, so the service tick never waits on the socket.
pub struct TcpSession {
    addr: String,
    stream: Option<TcpStream>,
    pending: Vec<u8>,
}

/// Longest line accepted from gpsd before the connection is treated as broken.
const MAX_LINE: usize = 64 * 1024;
const READ_TIMEOUT_MS: u64 = 50;

impl TcpSession {
    pub fn new(addr: impl Into<String>) -> TcpSession {
        TcpSession {
            addr: addr.into(),
            stream: None,
            pending: Vec::new(),
        }
    }
}

impl GpsdSession for TcpSession {
    fn connect(&mut self) -> Result<(), GpsError> {
        self.close();
        let mut stream = TcpStream::connect(&self.addr)
            .map_err(|e| GpsError::Gpsd(format!("connect {}: {e}", self.addr)))?;
        stream
            .set_read_timeout(Some(Duration::from_millis(READ_TIMEOUT_MS)))
            .map_err(|e| GpsError::Gpsd(format!("gpsd read timeout: {e}")))?;
        stream
            .write_all(b"?WATCH={\"enable\":true,\"json\":true}\n")
            .map_err(|e| GpsError::Gpsd(format!("gpsd watch: {e}")))?;
        self.stream = Some(stream);
        Ok(())
    }

    fn close(&mut self) {
        self.stream = None;
        self.pending.clear();
    }

    fn poll(&mut self) -> Result<Vec<Report>, GpsError> {
        let TcpSession {
            stream,
            pending,
            addr,
        } = self;
        if pending.len() > MAX_LINE {
            return Err(GpsError::Protocol("gpsd line too long".into()));
        }
        let Some(stream) = stream.as_mut() else {
            return Ok(Vec::new());
        };
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return Err(GpsError::Gpsd(format!("gpsd {addr} closed the connection"))),
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(GpsError::Gpsd(format!("gpsd read: {e}"))),
        }
        let mut out = Vec::new();
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = pending.drain(..=pos).collect();
            if let Some(report) = parse_line(&String::from_utf8_lossy(&line)) {
                out.push(report);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gps/gpsd.rs"]
mod tests;
