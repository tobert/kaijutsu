//! Terminal QR pairing helper (`kaijutsu-server pair-qr`).
//!
//! Encodes a `kaijutsu://pair?...` URI carrying host, port, default character,
//! optional display name, and the server's `SHA256:...` SSH host-key
//! fingerprint so mobile clients can prefill connection details and pin the
//! host key on first scan.

use qrcodegen::{QrCode, QrCodeEcc};

/// Parameters encoded into a `kaijutsu://pair` URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairUriParams<'a> {
    pub host: &'a str,
    pub port: u16,
    pub user: &'a str,
    pub fingerprint: Option<&'a str>,
    pub name: Option<&'a str>,
}

/// Percent-encode a query parameter value (RFC 3986 unreserved bytes pass
/// through verbatim; everything else is `%XX` uppercase hex).
fn pct_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Build the `kaijutsu://pair?...` URI consumed by the Android app.
pub fn build_pair_uri(params: &PairUriParams<'_>) -> Result<String, String> {
    let host = params.host.trim();
    if host.is_empty() {
        return Err("host must not be empty".into());
    }
    let user = params.user.trim();
    if user.is_empty() {
        return Err("user must not be empty".into());
    }
    let mut uri = format!(
        "kaijutsu://pair?host={}&port={}&user={}",
        pct_encode(host),
        params.port,
        pct_encode(user),
    );
    if let Some(fp) = params.fingerprint.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&fp=");
        uri.push_str(&pct_encode(fp));
    }
    if let Some(name) = params.name.map(str::trim).filter(|s| !s.is_empty()) {
        uri.push_str("&name=");
        uri.push_str(&pct_encode(name));
    }
    Ok(uri)
}

/// Render `payload` as a compact Unicode half-block QR code for terminals.
///
/// When `invert` is `false` (default, suitable for dark-background terminals),
/// light quiet-zone/background modules use foreground ink (`█`) and dark QR
/// modules use spaces so phone cameras see dark modules on a bright box.
/// Pass `invert = true` on light-background terminals.
pub fn render_terminal_qr(payload: &str, invert: bool) -> Result<String, String> {
    let qr = QrCode::encode_text(payload, QrCodeEcc::Medium)
        .map_err(|e| format!("failed to encode QR code: {e}"))?;
    let border: i32 = 2;
    let size = qr.size();
    let total = size + border * 2;

    let is_filled = |x: i32, y: i32| -> bool {
        let dark = x >= 0 && y >= 0 && x < size && y < size && qr.get_module(x, y);
        if invert { dark } else { !dark }
    };

    let mut out = String::new();
    let mut row = -border;
    while row < size + border {
        for col in -border..(size + border) {
            let top = is_filled(col, row);
            let bottom = if row + 1 < size + border {
                is_filled(col, row + 1)
            } else {
                // Keep bottom padding matching the quiet zone when row count is odd.
                !invert
            };
            let ch = match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(ch);
        }
        out.push('\n');
        row += 2;
    }
    debug_assert!(total > 0);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_percent_encoded_pair_uri_with_pinned_fingerprint() {
        let uri = build_pair_uri(&PairUriParams {
            host: "100.64.0.10",
            port: 2222,
            user: "console",
            fingerprint: Some("SHA256:abc+/=123"),
            name: Some("Home Box"),
        })
        .unwrap();
        assert_eq!(
            uri,
            "kaijutsu://pair?host=100.64.0.10&port=2222&user=console&fp=SHA256%3Aabc%2B%2F%3D123&name=Home%20Box"
        );
    }

    #[test]
    fn rejects_empty_host_or_user() {
        assert!(build_pair_uri(&PairUriParams {
            host: " ",
            port: 2222,
            user: "console",
            fingerprint: None,
            name: None,
        })
        .is_err());
        assert!(build_pair_uri(&PairUriParams {
            host: "host.example.ts.net",
            port: 2222,
            user: "",
            fingerprint: None,
            name: None,
        })
        .is_err());
    }

    #[test]
    fn renders_compact_half_block_terminal_qr() {
        let uri = build_pair_uri(&PairUriParams {
            host: "host.example.ts.net",
            port: 2222,
            user: "console",
            fingerprint: Some("SHA256:testfingerprint"),
            name: None,
        })
        .unwrap();
        let dark_term = render_terminal_qr(&uri, false).unwrap();
        let light_term = render_terminal_qr(&uri, true).unwrap();
        let lines: Vec<&str> = dark_term.lines().collect();
        assert!(lines.len() >= 15 && lines.len() <= 30, "unexpected row count: {}", lines.len());
        assert!(lines[0].chars().all(|c| c == '█'), "dark-terminal quiet zone should be filled");
        assert!(light_term.lines().next().unwrap().chars().all(|c| c == ' '));
    }
}
