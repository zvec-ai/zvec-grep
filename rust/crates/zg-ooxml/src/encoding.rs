//! Unified XML character encoding normalization for OOXML parts.
//!
//! Supports UTF-8 (with optional BOM), UTF-16LE/BE (BOM or explicit declaration),
//! and explicitly declared GBK/GB18030 (with non-standard encoding diagnostic).
//! Rejects encoding conflicts, invalid byte sequences, and illegal XML 1.0 control chars.

use encoding_rs::{Encoding, GB18030, UTF_8, UTF_16BE, UTF_16LE};

use crate::error::{OoxmlError, Result};

/// Maximum byte budget for an XML declaration prolog (`<?xml ... ?>`) before rejection (D24).
/// If an XML part begins with `<?xml` and does not close with `?>` within this budget, decoding
/// MUST fail explicitly rather than falling back to UTF-8 as if no declaration existed.
const MAX_XML_DECL_BYTES: usize = 64 * 1024;

/// Result of decoding a raw XML part into a bounded UTF-8 `String`.
#[derive(Debug)]
pub struct DecodedXml {
    /// Normalized UTF-8 XML text (leading BOM removed).
    pub text: String,
    /// Optional non-standard encoding diagnostic (e.g. GBK/GB18030).
    pub diagnostic: Option<String>,
}

/// Decode raw XML bytes into validated UTF-8 subject to `max_utf8_bytes`.
pub fn decode_xml_bytes(raw: &[u8], part: &str, max_utf8_bytes: usize) -> Result<DecodedXml> {
    if raw.is_empty() {
        return Ok(DecodedXml {
            text: String::new(),
            diagnostic: None,
        });
    }

    // 1. Detect BOM or UTF-16 null-byte prolog heuristic per W3C XML 1.0 §4.3.3 / Appendix F.
    let (bom_encoding, payload) = detect_bom(raw);

    // 2. Determine physical encoding candidate before verifying any `<?xml encoding="..."?>` decl.
    let (effective_encoding, diagnostic) = match bom_encoding {
        Some(enc) => {
            // Check declared encoding (if present) for conflict against BOM (strict prolog budget, D24).
            if let Some(decl) = parse_declared_encoding(payload, enc, part)? {
                verify_encoding_compatible(enc, &decl, part)?;
            }
            (enc, None)
        }
        None => {
            // No BOM: check UTF-16 without BOM (`0x00 0x3C` or `0x3C 0x00`).
            if raw.len() >= 4 && raw[0] == 0x00 && raw[1] == b'<' && raw[2] == 0x00 {
                if let Some(decl) = parse_declared_encoding(raw, UTF_16BE, part)? {
                    verify_encoding_compatible(UTF_16BE, &decl, part)?;
                }
                (UTF_16BE, None)
            } else if raw.len() >= 4 && raw[0] == b'<' && raw[1] == 0x00 && raw[3] == 0x00 {
                if let Some(decl) = parse_declared_encoding(raw, UTF_16LE, part)? {
                    verify_encoding_compatible(UTF_16LE, &decl, part)?;
                }
                (UTF_16LE, None)
            } else {
                // ASCII-compatible stream (UTF-8 default, or explicit GBK/GB18030/ISO-8859-1).
                match parse_declared_encoding(raw, UTF_8, part)? {
                    None => (UTF_8, None),
                    Some(decl) => resolve_ascii_compatible_declaration(&decl, part)?,
                }
            }
        }
    };

    // 3. Transcode cleanly into UTF-8 while enforcing `max_utf8_bytes`.
    let text = if effective_encoding == UTF_8 {
        if payload.len() > max_utf8_bytes {
            return Err(OoxmlError::BudgetExceeded {
                kind: "transcoded_utf8_bytes",
                limit: max_utf8_bytes as u64,
                observed: payload.len() as u64,
            });
        }
        std::str::from_utf8(payload)
            .map_err(|err| OoxmlError::EncodingError {
                part: part.to_owned(),
                detail: format!("invalid UTF-8 sequence: {err}"),
            })?
            .to_owned()
    } else {
        decode_with_encoding_rs(payload, effective_encoding, part, max_utf8_bytes)?
    };

    // 4. Reject illegal XML 1.0 control characters (U+0000..=U+0008, U+000B, U+000C, U+000E..=U+001F).
    validate_xml10_chars(&text, part)?;

    Ok(DecodedXml { text, diagnostic })
}

fn detect_bom(raw: &[u8]) -> (Option<&'static Encoding>, &[u8]) {
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        (Some(UTF_8), rest)
    } else if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        (Some(UTF_16LE), rest)
    } else if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        (Some(UTF_16BE), rest)
    } else {
        (None, raw)
    }
}

/// Incrementally parse an XML declaration prolog (`<?xml ... ?>`) bounded by `MAX_XML_DECL_BYTES`.
///
/// Unlike a fixed-prefix sniffer that returns `None` when `?>` falls beyond the scan window,
/// this function distinguishes:
/// - No `<?xml` declaration at the start of the part -> `Ok(None)`
/// - Leading whitespace or an unclosed `<?xml` prolog exceeding `MAX_XML_DECL_BYTES` -> explicit
///   `Err(OoxmlError::BudgetExceeded { kind: "xml_declaration_bytes", .. })` (NEVER silently
///   treated as "no encoding declared" -> UTF-8 fallback! — D24)
/// - Malformed / unterminated `<?xml` declaration -> explicit `Err(OoxmlError::EncodingError)`
fn parse_declared_encoding(
    payload: &[u8],
    rough_encoding: &'static Encoding,
    part: &str,
) -> Result<Option<String>> {
    let max_scan = payload.len().min(MAX_XML_DECL_BYTES);
    let prefix_len = if rough_encoding == UTF_16LE || rough_encoding == UTF_16BE {
        max_scan & !1
    } else {
        max_scan
    };
    let prefix_str = if rough_encoding == UTF_8 {
        String::from_utf8_lossy(&payload[..prefix_len]).into_owned()
    } else {
        let (cow, _, _) = rough_encoding.decode(&payload[..prefix_len]);
        cow.into_owned()
    };
    let trimmed = prefix_str.trim_start();
    if trimmed.is_empty() {
        // Pure whitespace over the entire declaration budget while more bytes follow -> cannot
        // prove whether an encoding declaration exists past the budget; reject explicitly (D24).
        if payload.len() > prefix_len {
            return Err(OoxmlError::BudgetExceeded {
                kind: "xml_declaration_bytes",
                limit: MAX_XML_DECL_BYTES as u64,
                observed: payload.len() as u64,
            });
        }
        return Ok(None);
    }
    let Some(rest) = trimmed.strip_prefix("<?xml") else {
        return Ok(None);
    };
    // Next character after `<?xml` must be XML whitespace (not `<?xml-stylesheet` etc.).
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return Ok(None);
    }
    let Some(end) = rest.find("?>") else {
        if payload.len() > prefix_len {
            return Err(OoxmlError::BudgetExceeded {
                kind: "xml_declaration_bytes",
                limit: MAX_XML_DECL_BYTES as u64,
                observed: payload.len() as u64,
            });
        }
        return Err(OoxmlError::EncodingError {
            part: part.to_owned(),
            detail: "unterminated XML declaration prolog".to_owned(),
        });
    };
    let mut cursor = &rest[..end];
    // Tokenize XML declaration pseudo-attributes: `name = "val"` or `name = 'val'`.
    loop {
        cursor = cursor.trim_start();
        if cursor.is_empty() {
            return Ok(None);
        }
        let name_end = cursor
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(cursor.len());
        let name = &cursor[..name_end];
        if name.is_empty() {
            return Err(OoxmlError::EncodingError {
                part: part.to_owned(),
                detail: "malformed XML declaration attribute".to_owned(),
            });
        }
        cursor = cursor[name_end..].trim_start();
        let Some(after_eq) = cursor.strip_prefix('=') else {
            return Err(OoxmlError::EncodingError {
                part: part.to_owned(),
                detail: format!("missing '=' after XML declaration attribute '{name}'"),
            });
        };
        cursor = after_eq.trim_start();
        let Some(quote) = cursor.chars().next().filter(|&c| c == '"' || c == '\'') else {
            return Err(OoxmlError::EncodingError {
                part: part.to_owned(),
                detail: format!("unquoted XML declaration attribute '{name}'"),
            });
        };
        let quoted_body = &cursor[quote.len_utf8()..];
        let Some(close) = quoted_body.find(quote) else {
            return Err(OoxmlError::EncodingError {
                part: part.to_owned(),
                detail: format!("unclosed quote in XML declaration attribute '{name}'"),
            });
        };
        let value = &quoted_body[..close];
        if name == "encoding" {
            return Ok(Some(value.trim().to_owned()));
        }
        cursor = &quoted_body[close + quote.len_utf8()..];
    }
}

fn resolve_ascii_compatible_declaration(
    decl: &str,
    part: &str,
) -> Result<(&'static Encoding, Option<String>)> {
    let norm = decl.to_ascii_lowercase();
    match norm.as_str() {
        "utf-8" | "utf8" | "us-ascii" | "ascii" => Ok((UTF_8, None)),
        "gbk" | "gb2312" | "gb18030" | "gb_2312-80" | "csgb2312" => Ok((
            GB18030,
            Some(format!(
                "non-standard XML encoding '{decl}' in '{part}' transcoded via GB18030"
            )),
        )),
        "utf-16" | "utf-16le" | "utf-16be" => Err(OoxmlError::EncodingError {
            part: part.to_owned(),
            detail: format!("XML declares '{decl}' but byte stream is ASCII/UTF-8 compatible"),
        }),
        _ => Err(OoxmlError::EncodingError {
            part: part.to_owned(),
            detail: format!("unsupported declared XML encoding '{decl}'"),
        }),
    }
}

fn verify_encoding_compatible(actual: &'static Encoding, decl: &str, part: &str) -> Result<()> {
    let norm = decl.to_ascii_lowercase();
    let compatible = if actual == UTF_8 {
        matches!(norm.as_str(), "utf-8" | "utf8" | "us-ascii" | "ascii")
    } else if actual == UTF_16LE {
        matches!(norm.as_str(), "utf-16" | "utf-16le" | "utf16" | "utf16le")
    } else if actual == UTF_16BE {
        matches!(norm.as_str(), "utf-16" | "utf-16be" | "utf16" | "utf16be")
    } else {
        false
    };
    if compatible {
        Ok(())
    } else {
        Err(OoxmlError::EncodingError {
            part: part.to_owned(),
            detail: format!(
                "declared XML encoding '{decl}' conflicts with detected encoding '{}'",
                actual.name()
            ),
        })
    }
}

fn decode_with_encoding_rs(
    payload: &[u8],
    encoding: &'static Encoding,
    part: &str,
    max_utf8_bytes: usize,
) -> Result<String> {
    if (encoding == UTF_16LE || encoding == UTF_16BE) && !payload.len().is_multiple_of(2) {
        return Err(OoxmlError::EncodingError {
            part: part.to_owned(),
            detail: format!(
                "odd byte length ({}) for {}",
                payload.len(),
                encoding.name()
            ),
        });
    }
    let mut decoder = encoding.new_decoder_without_bom_handling();
    let mut out = String::with_capacity(payload.len().min(max_utf8_bytes));
    let mut chunk = [0u8; 8192];
    let mut offset = 0usize;
    loop {
        let input = &payload[offset..];
        let (res, read, written) =
            decoder.decode_to_utf8_without_replacement(input, &mut chunk, true);
        offset += read;
        if out.len().saturating_add(written) > max_utf8_bytes {
            return Err(OoxmlError::BudgetExceeded {
                kind: "transcoded_utf8_bytes",
                limit: max_utf8_bytes as u64,
                observed: (out.len().saturating_add(written)) as u64,
            });
        }
        let valid =
            std::str::from_utf8(&chunk[..written]).map_err(|err| OoxmlError::EncodingError {
                part: part.to_owned(),
                detail: format!("transcoder emitted non-UTF-8: {err}"),
            })?;
        out.push_str(valid);
        match res {
            encoding_rs::DecoderResult::InputEmpty => break,
            encoding_rs::DecoderResult::OutputFull => {}
            encoding_rs::DecoderResult::Malformed(_, _) => {
                return Err(OoxmlError::EncodingError {
                    part: part.to_owned(),
                    detail: format!("malformed {} byte sequence", encoding.name()),
                });
            }
        }
    }
    Ok(out)
}

fn validate_xml10_chars(text: &str, part: &str) -> Result<()> {
    for ch in text.chars() {
        let code = ch as u32;
        let legal = matches!(
            code,
            0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x1_0000..=0x10_FFFF
        );
        if !legal {
            return Err(OoxmlError::XmlError {
                part: part.to_owned(),
                detail: format!("illegal XML 1.0 character U+{code:04X}"),
            });
        }
    }
    Ok(())
}
