//! UPI helpers: payment links, QR codes and signed-message checks.
//!
//! A UPI link looks like:
//!   upi://pay?pa=shop@okbank&pn=DesignWear&am=499.00&cu=INR&tn=Order&tr=<ref>
//! Any UPI app (GPay, PhonePe, Paytm, ...) opens it, or scans it as a QR code.

use hmac::{Hmac, KeyInit, Mac};
use qrcode::{render::svg, QrCode};
use sha2::{Digest, Sha256};

use crate::errors::BankError;
use crate::models::Cents;

type HmacSha256 = Hmac<Sha256>;

/// A UPI address looks like `name@handle`. We only accept safe characters,
/// so nothing odd can be smuggled into the payment link.
pub fn validate_vpa(vpa: &str) -> Result<(), BankError> {
    let (user, handle) = vpa.split_once('@').ok_or(BankError::InvalidVpa)?;
    let user_ok = !user.is_empty() && user.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    let handle_ok = !handle.is_empty() && handle.chars().all(|c| c.is_ascii_alphanumeric());
    if user_ok && handle_ok && vpa.len() <= 100 {
        Ok(())
    } else {
        Err(BankError::InvalidVpa)
    }
}

/// 49950 paise -> "499.50". UPI amounts are rupees with 2 decimals.
pub fn format_amount(paise: Cents) -> String {
    format!("{}.{:02}", paise / 100, paise % 100)
}

/// Escape text for use inside a URL.
fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Build the `upi://pay` link. `reference` ties the payment to our session.
pub fn build_uri(vpa: &str, name: &str, amount_paise: Cents, note: &str, reference: &str) -> String {
    format!(
        "upi://pay?pa={vpa}&pn={}&am={}&cu=INR&tn={}&tr={}",
        percent_encode(name),
        format_amount(amount_paise),
        percent_encode(note),
        percent_encode(reference),
    )
}

/// Render any text (such as a UPI link) as an SVG QR code.
pub fn qr_svg(data: &str) -> Result<String, BankError> {
    let code = QrCode::new(data.as_bytes()).map_err(|_| BankError::QrFailed)?;
    Ok(code.render::<svg::Color>().min_dimensions(256, 256).build())
}

/// Hex HMAC-SHA256 of `body`. The sender and the bank share `secret`.
/// Used by tests and by anyone simulating a provider; the server only verifies.
#[allow(dead_code)]
pub fn sign(secret: &[u8], body: &[u8]) -> String {
    // HMAC accepts keys of any length, so this cannot fail.
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac accepts any key length");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

/// Check a signature in constant time (no timing leak about how much matched).
pub fn verify_signature(secret: &[u8], body: &[u8], signature_hex: &str) -> bool {
    let Ok(expected) = hex::decode(signature_hex.trim()) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

/// Compare two secrets without leaking how many leading bytes matched.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    // Hashing first makes both sides the same length.
    let (ha, hb) = (Sha256::digest(a), Sha256::digest(b));
    ha.iter().zip(hb.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_and_rejects_vpas() {
        assert!(validate_vpa("shop@okbank").is_ok());
        assert!(validate_vpa("first.last-1@ybl").is_ok());
        for bad in ["", "shop", "@bank", "shop@", "a b@bank", "a@b@c", "x&y@bank", "a@ba.nk"] {
            assert_eq!(validate_vpa(bad).unwrap_err(), BankError::InvalidVpa, "{bad}");
        }
    }

    #[test]
    fn formats_rupees() {
        assert_eq!(format_amount(49_900), "499.00");
        assert_eq!(format_amount(5), "0.05");
        assert_eq!(format_amount(123_456), "1234.56");
    }

    #[test]
    fn builds_a_clean_link() {
        let uri = build_uri("shop@okbank", "Design Wear", 49_950, "Order #7", "abc");
        assert_eq!(uri, "upi://pay?pa=shop@okbank&pn=Design%20Wear&am=499.50&cu=INR&tn=Order%20%237&tr=abc");
    }

    #[test]
    fn makes_an_svg_qr() {
        let svg = qr_svg("upi://pay?pa=shop@okbank&am=1.00&cu=INR").unwrap();
        assert!(svg.contains("<svg"));
    }

    #[test]
    fn compares_secrets() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn signatures_verify_only_for_the_right_secret_and_body() {
        let sig = sign(b"secret", b"{\"a\":1}");
        assert!(verify_signature(b"secret", b"{\"a\":1}", &sig));
        assert!(!verify_signature(b"other", b"{\"a\":1}", &sig));
        assert!(!verify_signature(b"secret", b"{\"a\":2}", &sig));
        assert!(!verify_signature(b"secret", b"{\"a\":1}", "not-hex"));
        assert!(!verify_signature(b"secret", b"{\"a\":1}", ""));
    }
}
