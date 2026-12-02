//! A small, dependency-free account statement as a PDF.
//!
//! Why hand-written: a bank's supply chain should be short, and a statement is only lines of text in a table. We write
//! PDF 1.4 by hand: text in the built-in Helvetica fonts (no fonts to embed), A4 pages, one content stream per page.
//! Anything outside plain ASCII is shown as `?`, which keeps the file valid and cannot smuggle PDF syntax.
//!
//! The statement lists the transactions it was given (newest first), with the direction, amount and balance after
//! each one. It is a convenience copy of the ledger, NOT a certified bank statement.

use crate::models::{Account, Transaction, TransactionKind};

const PAGE_W: f32 = 595.0;
const PAGE_H: f32 = 842.0;
const LEFT: f32 = 48.0;
const TOP: f32 = 780.0;
const ROW: f32 = 15.0;
const FIRST_PAGE_ROWS: usize = 40;
const OTHER_PAGE_ROWS: usize = 48;

/// Money in a readable form: `1250.00`, `-5`, `0.500` depending on the currency's minor digits.
pub fn format_minor(minor: i64, digits: u32) -> String {
    let negative = minor < 0;
    let n = minor.unsigned_abs();
    let body = if digits == 0 {
        n.to_string()
    } else {
        let scale = 10u64.pow(digits);
        format!("{}.{:0width$}", n / scale, n % scale, width = digits as usize)
    };
    if negative {
        format!("-{body}")
    } else {
        body
    }
}

/// Does this kind add money to the account (true) or take it out (false)?
fn is_credit(kind: TransactionKind) -> bool {
    use TransactionKind::*;
    matches!(kind, Deposit | TransferIn | RefundReversal | ChargebackReversal | PayoutReversal | Collection)
}

fn label(kind: TransactionKind) -> &'static str {
    use TransactionKind::*;
    match kind {
        Deposit => "Deposit",
        Withdrawal => "Withdrawal",
        TransferIn => "Transfer in",
        TransferOut => "Transfer out",
        Refund => "Refund",
        RefundReversal => "Refund returned",
        Chargeback => "Chargeback",
        ChargebackReversal => "Chargeback reversed",
        Recovery => "Recovery",
        Payout => "Payout",
        PayoutReversal => "Payout returned",
        Collection => "Collection",
        Fee => "Fee",
        FeeIncome => "Fee income",
        FeeReversal => "Fee returned",
        FeeIncomeReversal => "Fee income reversed",
    }
}

/// `2026-12-02 14:05` in UTC, from seconds since 1970 (no time zone database needed).
pub fn utc_text(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3_600, (rem % 3_600) / 60)
}

/// Text that is safe inside a PDF string: ASCII only, with the three special characters escaped.
fn pdf_text(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '(' => "\\(".to_string(),
            ')' => "\\)".to_string(),
            '\\' => "\\\\".to_string(),
            c if (' '..='~').contains(&c) => c.to_string(),
            _ => "?".to_string(),
        })
        .collect()
}

/// One text item on a page: where, which font, how big, what.
fn put(out: &mut String, x: f32, y: f32, bold: bool, size: f32, text: &str) {
    out.push_str(&format!(
        "BT /{} {size} Tf {x:.1} {y:.1} Td ({}) Tj ET\n",
        if bold { "F2" } else { "F1" },
        pdf_text(text)
    ));
}

/// Build the statement. `account` supplies the heading; `transactions` are listed in the order given.
pub fn statement(account: &Account, transactions: &[Transaction], generated_at: u64) -> Vec<u8> {
    // Split the rows over pages.
    let mut pages: Vec<&[Transaction]> = vec![];
    let mut rest = transactions;
    let mut first = true;
    loop {
        let take = if first { FIRST_PAGE_ROWS } else { OTHER_PAGE_ROWS }.min(rest.len());
        pages.push(&rest[..take]);
        rest = &rest[take..];
        first = false;
        if rest.is_empty() {
            break;
        }
    }

    let digits = account.minor_unit_digits;
    let total = pages.len();
    let mut streams: Vec<String> = vec![];
    for (n, rows) in pages.iter().enumerate() {
        let mut s = String::new();
        let mut y = TOP;
        if n == 0 {
            put(&mut s, LEFT, y, true, 18.0, "Account statement");
            y -= 22.0;
            put(&mut s, LEFT, y, false, 10.0, &format!("Account: {} ({})", account.owner, account.id));
            y -= 14.0;
            put(&mut s, LEFT, y, false, 10.0, &format!("Currency: {}   Status: {}", account.currency, account.status));
            y -= 14.0;
            put(
                &mut s,
                LEFT,
                y,
                false,
                10.0,
                &format!("Balance now: {} {}", format_minor(account.balance_minor, digits), account.currency),
            );
            y -= 14.0;
            put(&mut s, LEFT, y, false, 10.0, &format!("Generated: {} UTC", utc_text(generated_at)));
            y -= 26.0;
        }
        // Table heading.
        for (x, text) in [(LEFT, "Date (UTC)"), (150.0, "Type"), (290.0, "Amount"), (400.0, "Balance after")] {
            put(&mut s, x, y, true, 10.0, text);
        }
        y -= ROW;
        for t in rows.iter() {
            let sign = if is_credit(t.kind) { "+" } else { "-" };
            put(&mut s, LEFT, y, false, 10.0, &utc_text(t.created_at));
            put(&mut s, 150.0, y, false, 10.0, label(t.kind));
            put(
                &mut s,
                290.0,
                y,
                false,
                10.0,
                &format!("{sign}{} {}", format_minor(t.amount_minor, digits), t.currency),
            );
            put(
                &mut s,
                400.0,
                y,
                false,
                10.0,
                &format!("{} {}", format_minor(t.balance_after_minor, digits), t.currency),
            );
            y -= ROW;
        }
        if transactions.is_empty() && n == 0 {
            put(&mut s, LEFT, y, false, 10.0, "No transactions yet.");
        }
        put(
            &mut s,
            LEFT,
            40.0,
            false,
            8.0,
            &format!("Page {} of {}. A copy of this service's ledger, not a certified bank statement.", n + 1, total),
        );
        streams.push(s);
    }
    assemble(&streams)
}

/// Lay the content streams out as a valid PDF file with a correct cross-reference table.
fn assemble(streams: &[String]) -> Vec<u8> {
    // Object numbers: 1 catalog, 2 pages, 3 font F1, 4 font F2, then for each page (page object, content object).
    let mut objects: Vec<String> = vec![];
    let page_ids: Vec<usize> = (0..streams.len()).map(|i| 5 + i * 2).collect();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_string());
    let kids = page_ids.iter().map(|id| format!("{id} 0 R")).collect::<Vec<_>>().join(" ");
    objects.push(format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", streams.len()));
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_string());
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>".to_string());
    for (i, stream) in streams.iter().enumerate() {
        let content_id = 6 + i * 2;
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {PAGE_W} {PAGE_H}] /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents {content_id} 0 R >>"
        ));
        objects.push(format!("<< /Length {} >>\nstream\n{}endstream", stream.len(), stream));
    }

    let mut out: Vec<u8> = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![];
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref_at = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n", objects.len() + 1).as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn account(owner: &str) -> Account {
        Account {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            owner: owner.to_string(),
            currency: "INR".to_string(),
            minor_unit_digits: 2,
            balance_minor: 123_456,
            status: "active".to_string(),
            frozen_reason: None,
            per_txn_limit_minor: None,
            daily_limit_minor: None,
        }
    }

    fn tx(kind: TransactionKind, amount: i64, after: i64, at: u64) -> Transaction {
        Transaction {
            id: Uuid::nil(),
            account_id: Uuid::nil(),
            kind,
            currency: "INR".to_string(),
            amount_minor: amount,
            balance_after_minor: after,
            created_at: at,
        }
    }

    #[test]
    fn money_is_shown_with_the_right_number_of_digits() {
        assert_eq!(format_minor(125_000, 2), "1250.00");
        assert_eq!(format_minor(5, 2), "0.05");
        assert_eq!(format_minor(-5, 2), "-0.05");
        assert_eq!(format_minor(750, 0), "750");
        assert_eq!(format_minor(1_500, 3), "1.500");
        assert_eq!(format_minor(0, 2), "0.00");
    }

    #[test]
    fn dates_are_correct_including_leap_days_and_the_epoch() {
        assert_eq!(utc_text(0), "1970-01-01 00:00");
        assert_eq!(utc_text(951_782_400), "2000-02-29 00:00");
        assert_eq!(utc_text(1_796_200_000), "2026-12-02 08:26");
        assert_eq!(utc_text(4_102_444_799), "2099-12-31 23:59");
    }

    #[test]
    fn text_is_made_safe_for_pdf() {
        assert_eq!(pdf_text("Asha (Rao) \\ 100"), "Asha \\(Rao\\) \\\\ 100");
        assert_eq!(pdf_text("Zoë ₹100\n"), "Zo? ?100?");
    }

    #[test]
    fn a_statement_is_a_well_formed_pdf_with_correct_offsets() {
        let txs = vec![
            tx(TransactionKind::Deposit, 100_000, 123_456, 1_796_200_000),
            tx(TransactionKind::Fee, 500, 23_456, 1_796_100_000),
        ];
        let bytes = statement(&account("Asha Rao"), &txs, 1_796_200_000);
        let text = String::from_utf8_lossy(&bytes).to_string();
        assert!(text.starts_with("%PDF-1.4\n") && text.ends_with("%%EOF\n"));
        // Every cross-reference offset must point at "N 0 obj".
        let xref = text.rfind("startxref\n").unwrap();
        let xref_at: usize = text[xref + 10..].lines().next().unwrap().parse().unwrap();
        assert!(text[xref_at..].starts_with("xref\n"));
        let table: Vec<&str> = text[xref_at..].lines().skip(3).take_while(|l| l.ends_with(" n ")).collect();
        assert_eq!(table.len(), 6, "catalog, pages, two fonts, one page, one content");
        for (i, line) in table.iter().enumerate() {
            let offset: usize = line[..10].parse().unwrap();
            assert!(text[offset..].starts_with(&format!("{} 0 obj", i + 1)), "object {} at {offset}", i + 1);
        }
        assert!(text.contains("Account statement") && text.contains("Asha Rao"));
        assert!(text.contains("+1000.00 INR") && text.contains("-5.00 INR"), "credits and debits are signed");
        assert!(text.contains("2026-12-02"));
    }

    #[test]
    fn long_statements_use_several_pages_and_empty_ones_say_so() {
        let many: Vec<Transaction> =
            (0..120).map(|i| tx(TransactionKind::TransferOut, 100, 1_000 - i, 1_796_200_000 - i as u64)).collect();
        let text = String::from_utf8_lossy(&statement(&account("A"), &many, 0)).to_string();
        assert!(text.contains("/Count 3"), "40 + 48 + 32 rows over three pages");
        assert!(text.contains("Page 3 of 3"));
        let empty = String::from_utf8_lossy(&statement(&account("A"), &[], 0)).to_string();
        assert!(empty.contains("/Count 1") && empty.contains("No transactions yet."));
    }

    #[test]
    fn names_cannot_break_out_of_the_pdf_text() {
        let evil = account("Evil) Tj /F1 99 Tf (HACKED");
        let text = String::from_utf8_lossy(&statement(&evil, &[], 0)).to_string();
        assert!(text.contains("Evil\\) Tj /F1 99 Tf \\(HACKED"), "parentheses are escaped, so it stays plain text");
    }
}
