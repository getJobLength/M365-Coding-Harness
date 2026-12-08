//! Minimal SignalR JSON-protocol framing (records end with 0x1E).

use serde_json::Value;

pub const RS: char = '\u{1e}';

pub fn handshake() -> String {
    format!("{{\"protocol\":\"json\",\"version\":1}}{RS}")
}

pub fn frame(v: &Value) -> String {
    format!("{v}{RS}")
}

/// Remove and return every complete record in `buf`.
pub fn take_frames(buf: &mut String) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(idx) = buf.find(RS) {
        let rec: String = buf[..idx].to_string();
        buf.drain(..idx + RS.len_utf8());
        if !rec.trim().is_empty() {
            out.push(rec);
        }
    }
    out
}

/// SignalR message types used by ChatHub.
pub mod kind {
    pub const INVOCATION: u64 = 1;
    pub const STREAM_ITEM: u64 = 2;
    pub const COMPLETION: u64 = 3;
    pub const PING: u64 = 6;
    pub const CLOSE: u64 = 7;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_records_and_keeps_partial() {
        let mut buf = format!("{{}}{RS}{{\"type\":6}}{RS}{{\"type\":");
        let frames = take_frames(&mut buf);
        assert_eq!(frames, vec!["{}".to_string(), "{\"type\":6}".to_string()]);
        assert_eq!(buf, "{\"type\":");
    }
}
