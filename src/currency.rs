//! World currencies and exchange-rate math. No floating point anywhere.
//!
//! Money is stored in "minor units": cents for USD, paise for INR, yen for JPY
//! (JPY has no minor unit), fils for KWD (3 digits). `digits` says how many
//! minor-unit digits a currency has, per ISO 4217.
//!
//! Exchange rates are stored as "how many units of this currency equal 1 USD",
//! as a whole number of millionths (83.12 INR/USD -> 83_120_000).

use crate::errors::BankError;
use crate::models::Cents;

/// Currencies with 0 minor-unit digits.
const ZERO_DIGITS: &[&str] =
    &["JPY", "KRW", "VND", "CLP", "ISK", "UGX", "PYG", "RWF", "XAF", "XOF", "XPF", "KMF", "DJF", "GNF", "BIF", "VUV"];

/// Currencies with 3 minor-unit digits.
const THREE_DIGITS: &[&str] = &["KWD", "BHD", "OMR", "JOD", "TND", "IQD", "LYD"];

/// Currencies with 2 minor-unit digits. Add more codes here to support them.
const TWO_DIGITS: &[&str] = &[
    "USD", "EUR", "GBP", "INR", "CNY", "AED", "SAR", "AUD", "CAD", "CHF", "SGD", "HKD", "NZD", "SEK", "NOK", "DKK",
    "PLN", "CZK", "HUF", "RON", "BGN", "TRY", "RUB", "UAH", "ILS", "EGP", "ZAR", "NGN", "KES", "GHS", "MAD", "DZD",
    "ETB", "TZS", "BRL", "MXN", "ARS", "COP", "PEN", "UYU", "BOB", "VES", "PKR", "BDT", "LKR", "NPR", "MMK", "THB",
    "IDR", "MYR", "PHP", "TWD", "KHR", "LAK", "QAR", "BND", "MVR", "AFN", "AMD", "AZN", "GEL", "KZT", "UZS", "BYN",
    "MDL", "RSD", "BAM", "MKD", "ALL", "CRC", "DOP", "GTQ", "HNL", "JMD", "TTD", "BSD", "BBD", "BZD", "NIO", "PAB",
    "SRD", "GYD", "XCD", "AOA", "MZN", "ZMW", "BWP", "NAD", "MUR", "SCR", "MWK", "SDG", "SOS", "GMD", "LRD", "CDF",
    "MGA", "BTN", "MNT", "KGS", "TJS", "IRR", "SYP", "YER",
];

/// How many minor-unit digits a currency has, or None if we don't support it.
fn digits_for(code: &str) -> Option<u32> {
    if ZERO_DIGITS.contains(&code) {
        Some(0)
    } else if THREE_DIGITS.contains(&code) {
        Some(3)
    } else if TWO_DIGITS.contains(&code) {
        Some(2)
    } else {
        None
    }
}

/// Clean up user input ("inr " -> "INR") and check we support it.
/// Returns the code and its minor-unit digits.
pub fn validate(code: &str) -> Result<(String, u32), BankError> {
    let code = code.trim().to_uppercase();
    match digits_for(&code) {
        Some(digits) => Ok((code, digits)),
        None => Err(BankError::UnsupportedCurrency),
    }
}

/// "83.12" -> 83_120_000. Up to 6 decimal places, must be greater than zero.
pub fn parse_rate(text: &str) -> Result<u64, BankError> {
    let text = text.trim();
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let all_digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    if whole.is_empty() || !all_digits(whole) || !all_digits(fraction) || fraction.len() > 6 {
        return Err(BankError::InvalidRate);
    }
    let whole: u64 = whole.parse().map_err(|_| BankError::InvalidRate)?;
    let fraction: u64 = format!("{fraction:0<6}").parse().map_err(|_| BankError::InvalidRate)?;
    let micro = whole.checked_mul(1_000_000).and_then(|w| w.checked_add(fraction)).ok_or(BankError::InvalidRate)?;
    if micro == 0 {
        return Err(BankError::InvalidRate);
    }
    Ok(micro)
}

/// 83_120_000 -> "83.120000".
pub fn format_rate(micro: u64) -> String {
    format!("{}.{:06}", micro / 1_000_000, micro % 1_000_000)
}

/// Convert an amount between two currencies using their per-USD rates.
/// Rounds half up to the nearest minor unit of the target currency.
pub fn convert(
    amount: Cents,
    from_digits: u32,
    to_digits: u32,
    from_rate: u64,
    to_rate: u64,
) -> Result<Cents, BankError> {
    // Wide integers so the multiplication cannot overflow.
    let numerator = amount as i128 * to_rate as i128 * 10i128.pow(to_digits);
    let denominator = from_rate as i128 * 10i128.pow(from_digits);
    let rounded = (numerator + denominator / 2) / denominator;
    Cents::try_from(rounded).map_err(|_| BankError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_normalizes_codes() {
        assert_eq!(validate(" inr ").unwrap(), ("INR".to_string(), 2));
        assert_eq!(validate("JPY").unwrap().1, 0);
        assert_eq!(validate("KWD").unwrap().1, 3);
        assert_eq!(validate("XYZ").unwrap_err(), BankError::UnsupportedCurrency);
    }

    #[test]
    fn parses_rates() {
        assert_eq!(parse_rate("83.12").unwrap(), 83_120_000);
        assert_eq!(parse_rate("1").unwrap(), 1_000_000);
        assert_eq!(parse_rate("0.000001").unwrap(), 1);
        assert!(parse_rate("0").is_err());
        assert!(parse_rate("-3").is_err());
        assert!(parse_rate("1.2345678").is_err());
        assert!(parse_rate("abc").is_err());
        assert!(parse_rate("").is_err());
    }

    #[test]
    fn converts_usd_to_inr() {
        // 100.00 USD at 83 INR/USD = 8300.00 INR (in paise: 830_000)
        assert_eq!(convert(10_000, 2, 2, 1_000_000, 83_000_000).unwrap(), 830_000);
    }

    #[test]
    fn converts_between_different_digit_counts() {
        // 1.00 USD at 150 JPY/USD = 150 JPY (yen has no minor unit)
        assert_eq!(convert(100, 2, 0, 1_000_000, 150_000_000).unwrap(), 150);
        // 1.00 USD at 0.31 KWD/USD = 0.310 KWD = 310 fils
        assert_eq!(convert(100, 2, 3, 1_000_000, 310_000).unwrap(), 310);
    }
}
