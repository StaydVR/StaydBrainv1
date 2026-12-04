use crate::{Error, Result, fs::sha256};
use regex::bytes::Regex;
use std::sync::LazyLock;

static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        concat!("-----BEGIN ", "(?:RSA |EC |OPENSSH )?PRIVATE KEY-----"),
        r#"(?i)(?:api[_-]?key|secret|token|password)\s*[:=]\s*['"]?[A-Za-z0-9_./+\-=]{12,}"#,
        r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
        r"\bgh[pousr]_[A-Za-z0-9]{30,}\b",
        r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b",
        r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{16,}",
        r"(?i)\b(?:postgres(?:ql)?|mysql|mongodb(?:\+srv)?)://[^\s:@/]+:[^\s@/]+@",
        r"(?i)\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b",
        r"\b\d{3}-\d{2}-\d{4}\b",
        r"(?:\+?1[-. ]?)?\(?\d{3}\)?[-. ]\d{3}[-. ]\d{4}",
        r"[A-Za-z0-9_+/=-]{32,}",
    ]
    .iter()
    .map(|pattern| Regex::new(&format!("(?-u){pattern}")).unwrap())
    .collect()
});

#[derive(Debug)]
pub struct ScanResult {
    pub digest: String,
    pub size: usize,
}

fn entropy(data: &[u8]) -> bool {
    PATTERNS[10].find_iter(data).any(|candidate| {
        let token = candidate.as_bytes();
        if token.iter().all(u8::is_ascii_hexdigit) {
            return false;
        }
        let mut counts = [0i32; 256];
        let mut order = Vec::new();
        for &byte in token {
            if counts[byte as usize] == 0 {
                order.push(byte);
            }
            counts[byte as usize] += 1;
        }
        let entropy = -order
            .iter()
            .map(|&byte| {
                let p = f64::from(counts[byte as usize]) / token.len() as f64;
                p * p.log2()
            })
            .sum::<f64>();
        entropy >= 4.3
    })
}

fn phone(data: &[u8]) -> bool {
    let mut offset = 0;
    while let Some(hit) = PATTERNS[9].find_at(data, offset) {
        if (hit.start() == 0 || !data[hit.start() - 1].is_ascii_digit())
            && data.get(hit.end()).is_none_or(|b| !b.is_ascii_digit())
        {
            return true;
        }
        offset = hit.start() + 1;
    }
    false
}

fn card(data: &[u8]) -> bool {
    let mut offset = 0;
    while offset < data.len() {
        let start = offset;
        offset += 1;
        if !data[start].is_ascii_digit() || (start > 0 && data[start - 1].is_ascii_alphanumeric()) {
            continue;
        }
        let mut digits = Vec::with_capacity(19);
        let mut ends = Vec::with_capacity(19);
        let mut cursor = start;
        while digits.len() < 19 && data.get(cursor).is_some_and(u8::is_ascii_digit) {
            // The oracle sums the byte values returned by bytes iteration.
            digits.push(data[cursor]);
            cursor += 1;
            let bare_end = cursor;
            if matches!(data.get(cursor), Some(b' ' | b'-')) {
                cursor += 1;
            }
            ends.push((cursor, bare_end));
        }
        for n in (13..=digits.len()).rev() {
            let (greedy, bare) = ends[n - 1];
            if let Some(end) = [greedy, bare].into_iter().find(|&end| {
                data.get(end)
                    .is_none_or(|byte| !byte.is_ascii_alphanumeric())
            }) {
                // Python finditer resumes past each match, even when its checksum fails.
                offset = end;
                let sum: u32 = digits[..n]
                    .iter()
                    .enumerate()
                    .map(|(i, &digit)| {
                        let mut d = u32::from(digit);
                        if i % 2 == n % 2 {
                            d *= 2;
                            if d > 9 {
                                d -= 9;
                            }
                        }
                        d
                    })
                    .sum();
                if sum.is_multiple_of(10) {
                    return true;
                }
                break;
            }
        }
    }
    false
}

pub fn scan(data: &[u8], max_bytes: usize) -> Result<ScanResult> {
    let mut reasons = Vec::new();
    for (rejected, reason) in [
        (data.len() > max_bytes, "max_bytes_exceeded"),
        (data.contains(&0), "nul_byte"),
        (
            PATTERNS[..7].iter().any(|regex| regex.is_match(data)),
            "secret_pattern",
        ),
        (entropy(data), "high_entropy_secret"),
        (PATTERNS[7].is_match(data), "pii_email"),
        (PATTERNS[8].is_match(data), "pii_ssn"),
        (phone(data), "pii_phone"),
        (card(data), "pii_credit_card"),
        (std::str::from_utf8(data).is_err(), "invalid_utf8"),
    ] {
        if rejected {
            reasons.push(reason.to_owned());
        }
    }
    if !reasons.is_empty() {
        return Err(Error::rejected(reasons));
    }
    Ok(ScanResult {
        digest: sha256(data),
        size: data.len(),
    })
}
