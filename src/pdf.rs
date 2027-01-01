use crate::visibility::{
    BoundingRect, VisibleExtractionStats, VisiblePageExtraction, VisibleTextBlock,
};
use anyhow::{bail, Context, Result};
use flate2::read::{DeflateDecoder, ZlibDecoder};
use serde::{Deserialize, Serialize};
use std::io::Read as _;
use std::time::Duration;

const MAX_PDF_BYTES: usize = 16 * 1024 * 1024;
const MAX_EXTRACTED_CHARS: usize = 512 * 1024;
const MAX_REDIRECTS: usize = 5;

/// Pure-Rust extracted text from a PDF document (zero Chrome or external binary dependencies).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PdfExtraction {
    pub page_count: usize,
    pub bytes_len: usize,
    pub pages: Vec<String>,
    pub full_text: String,
}

impl PdfExtraction {
    /// Converts extracted PDF text into [`VisiblePageExtraction`] blocks so callers can consume
    /// PDFs through the exact same `visible_page` schema as HTML pages.
    pub fn to_visible_page(&self) -> VisiblePageExtraction {
        let mut blocks = Vec::new();
        for (idx, page) in self.pages.iter().enumerate() {
            for line in page.lines() {
                let clean = line.split_whitespace().collect::<Vec<_>>().join(" ");
                if clean.len() < 2 {
                    continue;
                }
                blocks.push(VisibleTextBlock {
                    tag: format!("pdf_p{}", idx + 1),
                    text: clean,
                    href: None,
                    rect: BoundingRect {
                        x: 0.0,
                        y: 0.0,
                        w: 0.0,
                        h: 0.0,
                    },
                    under_overlay: false,
                    frame_url: None,
                });
                if blocks.len() >= 500 {
                    break;
                }
            }
            if blocks.len() >= 500 {
                break;
            }
        }
        let main_blocks_count = blocks.len();
        VisiblePageExtraction {
            main_blocks: blocks,
            overlays: Vec::new(),
            stats: VisibleExtractionStats {
                total_dom_elements: main_blocks_count as u64,
                hidden_elements_skipped: 0,
                occluded_elements_skipped: 0,
                main_blocks_count,
                overlays_count: 0,
            },
        }
    }
}

/// Fetches a PDF over plain HTTP/HTTPS (validating every redirect hop for SSRF) and extracts
/// its text in pure Rust with zero browser CPU.
pub async fn fetch_and_extract_pdf(
    url: &str,
    proxy_url: Option<String>,
    allow_private_network: bool,
    timeout_ms: u64,
) -> Result<(String, PdfExtraction)> {
    let initial = url.to_string();
    let timeout = Duration::from_millis(timeout_ms.clamp(2_000, 60_000));
    tokio::task::spawn_blocking(move || -> Result<(String, PdfExtraction)> {
        let resolve_dns = proxy_url.is_none();
        let mut builder = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .max_redirects(0)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .provider(ureq::tls::TlsProvider::NativeTls)
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            );
        if let Some(ref p) = proxy_url {
            let proxy = ureq::Proxy::new(p).with_context(|| format!("invalid proxy URL: {p}"))?;
            builder = builder.proxy(Some(proxy));
        }
        let agent: ureq::Agent = builder.build().into();

        let mut current = initial;
        for hop in 0..=MAX_REDIRECTS {
            crate::security::validate_navigation_url_sync(
                &current,
                allow_private_network,
                resolve_dns,
            )?;
            let mut resp = agent
                .get(&current)
                .header(
                    "User-Agent",
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
                )
                .header("Accept", "application/pdf,*/*;q=0.8")
                .call()
                .with_context(|| format!("PDF GET failed for {current}"))?;

            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop >= MAX_REDIRECTS {
                    bail!("PDF GET exceeded {MAX_REDIRECTS} redirects from {current}");
                }
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .context("PDF redirect missing Location header")?;
                current = crate::security::resolve_http_redirect_url(&current, loc)?;
                continue;
            }
            if status != 200 {
                bail!("PDF GET returned HTTP {status} for {current}");
            }

            let mut buf = Vec::new();
            resp.body_mut()
                .as_reader()
                .take((MAX_PDF_BYTES + 1) as u64)
                .read_to_end(&mut buf)?;
            if buf.len() > MAX_PDF_BYTES {
                bail!("PDF exceeds 16 MiB limit");
            }
            let extracted = extract_pdf_text_from_bytes(&buf)?;
            return Ok((current, extracted));
        }
        bail!("PDF redirect loop")
    })
    .await
    .context("PDF extraction blocking task panicked")?
}

/// Extracts readable text from a PDF byte slice by decompressing `/FlateDecode` content streams
/// and interpreting PDF text-showing operators (`BT..ET`, `Tj`, `TJ`, `'`, `"`).
pub fn extract_pdf_text_from_bytes(bytes: &[u8]) -> Result<PdfExtraction> {
    if !bytes.windows(5).take(1024).any(|w| w == b"%PDF-") {
        bail!("Input does not have a valid %PDF- header");
    }

    let mut pages: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    let mut pos = 0usize;

    while let Some(stream_rel) = find_subslice(&bytes[pos..], b"stream") {
        let stream_kw = pos + stream_rel;
        // Look back up to 512 bytes for the stream dictionary to detect /FlateDecode and skip
        // non-content binary streams (images, fonts, XRef).
        let dict_start = stream_kw.saturating_sub(512);
        let dict_slice = &bytes[dict_start..stream_kw];
        let is_image = find_subslice(dict_slice, b"/Subtype /Image").is_some()
            || find_subslice(dict_slice, b"/Subtype/Image").is_some();
        let is_flate = find_subslice(dict_slice, b"/FlateDecode").is_some();

        let mut data_start = stream_kw + b"stream".len();
        if bytes.get(data_start) == Some(&b'\r') && bytes.get(data_start + 1) == Some(&b'\n') {
            data_start += 2;
        } else if bytes.get(data_start) == Some(&b'\n') {
            data_start += 1;
        } else {
            // False positive (e.g. "endstream" or identifier containing "stream")
            pos = stream_kw + b"stream".len();
            continue;
        }

        let Some(end_rel) = find_subslice(&bytes[data_start..], b"endstream") else {
            break;
        };
        let mut data_end = data_start + end_rel;
        while data_end > data_start && matches!(bytes[data_end - 1], b'\r' | b'\n') && !is_flate {
            data_end -= 1;
        }
        pos = data_start + end_rel + b"endstream".len();

        if is_image || total_chars >= MAX_EXTRACTED_CHARS {
            continue;
        }

        let raw_stream = &bytes[data_start..data_end];
        let decompressed: Vec<u8> = if is_flate {
            let trimmed = trim_stream_newlines(raw_stream);
            match try_zlib_decompress(trimmed) {
                Some(d) => d,
                None => continue,
            }
        } else {
            raw_stream.to_vec()
        };

        let text = extract_text_from_content_stream(&decompressed);
        if !text.is_empty() {
            let remaining = MAX_EXTRACTED_CHARS.saturating_sub(total_chars);
            let clipped: String = text.chars().take(remaining).collect();
            total_chars += clipped.len();
            pages.push(clipped);
        }
    }

    let full_text = pages.join("\n\n");
    Ok(PdfExtraction {
        page_count: pages.len(),
        bytes_len: bytes.len(),
        pages,
        full_text,
    })
}

fn trim_stream_newlines(s: &[u8]) -> &[u8] {
    let mut end = s.len();
    while end > 0 && matches!(s[end - 1], b'\r' | b'\n') {
        end -= 1;
    }
    &s[..end]
}

fn try_zlib_decompress(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if ZlibDecoder::new(data)
        .take(4 * 1024 * 1024)
        .read_to_end(&mut out)
        .is_ok()
        && !out.is_empty()
    {
        return Some(out);
    }
    out.clear();
    if DeflateDecoder::new(data)
        .take(4 * 1024 * 1024)
        .read_to_end(&mut out)
        .is_ok()
        && !out.is_empty()
    {
        return Some(out);
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_text_from_content_stream(stream: &[u8]) -> String {
    let mut out = String::new();
    let mut in_text = false;
    let mut i = 0usize;
    let len = stream.len();

    while i < len {
        // Enter BT (Begin Text)
        if !in_text
            && i + 2 <= len
            && &stream[i..i + 2] == b"BT"
            && is_pdf_delim_before(stream, i)
            && is_pdf_delim_after(stream, i + 2)
        {
            in_text = true;
            i += 2;
            continue;
        }
        // Exit ET (End Text)
        if in_text
            && i + 2 <= len
            && &stream[i..i + 2] == b"ET"
            && is_pdf_delim_before(stream, i)
            && is_pdf_delim_after(stream, i + 2)
        {
            in_text = false;
            if !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            i += 2;
            continue;
        }
        if !in_text {
            i += 1;
            continue;
        }

        // Line breaks on Td / TD / T*
        if i + 2 <= len
            && (&stream[i..i + 2] == b"Td"
                || &stream[i..i + 2] == b"TD"
                || &stream[i..i + 2] == b"T*")
            && is_pdf_delim_before(stream, i)
            && is_pdf_delim_after(stream, i + 2)
        {
            if !out.ends_with('\n') && !out.is_empty() {
                out.push('\n');
            }
            i += 2;
            continue;
        }

        match stream[i] {
            b'(' => {
                let (decoded, next_i) = parse_pdf_literal_string(stream, i);
                if !decoded.is_empty() {
                    out.push_str(&decoded);
                }
                i = next_i;
            }
            b'<' if stream.get(i + 1) != Some(&b'<') => {
                let (decoded, next_i) = parse_pdf_hex_string(stream, i);
                if !decoded.is_empty() {
                    out.push_str(&decoded);
                }
                i = next_i;
            }
            b'[' => {
                // TJ array: strings interspersed with kerning adjustments
                let (decoded, next_i) = parse_pdf_tj_array(stream, i);
                if !decoded.is_empty() {
                    out.push_str(&decoded);
                }
                i = next_i;
            }
            _ => i += 1,
        }
    }

    // Normalize lines and drop binary/garbage lines.
    out.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty() && is_mostly_printable(l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_pdf_delim_before(buf: &[u8], i: usize) -> bool {
    i == 0 || buf[i - 1].is_ascii_whitespace() || matches!(buf[i - 1], b')' | b']' | b'>' | b'/')
}

fn is_pdf_delim_after(buf: &[u8], i: usize) -> bool {
    i >= buf.len() || buf[i].is_ascii_whitespace() || matches!(buf[i], b'(' | b'[' | b'<' | b'/')
}

fn parse_pdf_literal_string(buf: &[u8], start: usize) -> (String, usize) {
    let mut i = start + 1;
    let mut depth = 1usize;
    let mut raw: Vec<u8> = Vec::new();

    while i < buf.len() && depth > 0 {
        let b = buf[i];
        if b == b'\\' && i + 1 < buf.len() {
            i += 1;
            match buf[i] {
                b'n' => raw.push(b'\n'),
                b'r' => raw.push(b'\r'),
                b't' => raw.push(b'\t'),
                b'b' => raw.push(0x08),
                b'f' => raw.push(0x0c),
                b'(' | b')' | b'\\' => raw.push(buf[i]),
                b'\r' => {
                    if buf.get(i + 1) == Some(&b'\n') {
                        i += 1;
                    }
                }
                b'\n' => {}
                c @ b'0'..=b'7' => {
                    let mut val = (c - b'0') as u32;
                    for _ in 0..2 {
                        if let Some(&next @ b'0'..=b'7') = buf.get(i + 1) {
                            val = (val << 3) | ((next - b'0') as u32);
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    raw.push((val & 0xFF) as u8);
                }
                other => raw.push(other),
            }
            i += 1;
        } else if b == b'(' {
            depth += 1;
            raw.push(b);
            i += 1;
        } else if b == b')' {
            depth -= 1;
            if depth > 0 {
                raw.push(b);
            }
            i += 1;
        } else {
            raw.push(b);
            i += 1;
        }
    }

    (decode_pdf_bytes(&raw), i)
}

fn parse_pdf_hex_string(buf: &[u8], start: usize) -> (String, usize) {
    let mut i = start + 1;
    let mut hex_digits: Vec<u8> = Vec::new();
    while i < buf.len() && buf[i] != b'>' {
        if buf[i].is_ascii_hexdigit() {
            hex_digits.push(buf[i]);
        }
        i += 1;
    }
    if i < buf.len() && buf[i] == b'>' {
        i += 1;
    }
    if hex_digits.len() % 2 == 1 {
        hex_digits.push(b'0');
    }
    let mut raw = Vec::with_capacity(hex_digits.len() / 2);
    for pair in hex_digits.as_chunks::<2>().0 {
        if let Ok(s) = std::str::from_utf8(pair) {
            if let Ok(v) = u8::from_str_radix(s, 16) {
                raw.push(v);
            }
        }
    }
    (decode_pdf_bytes(&raw), i)
}

fn parse_pdf_tj_array(buf: &[u8], start: usize) -> (String, usize) {
    let mut i = start + 1;
    let mut out = String::new();
    let mut num_buf = String::new();

    while i < buf.len() && buf[i] != b']' {
        match buf[i] {
            b'(' => {
                if let Ok(kern) = num_buf.trim().parse::<f64>() {
                    if kern <= -180.0 && !out.ends_with(' ') && !out.is_empty() {
                        out.push(' ');
                    }
                }
                num_buf.clear();
                let (s, next_i) = parse_pdf_literal_string(buf, i);
                out.push_str(&s);
                i = next_i;
            }
            b'<' if buf.get(i + 1) != Some(&b'<') => {
                if let Ok(kern) = num_buf.trim().parse::<f64>() {
                    if kern <= -180.0 && !out.ends_with(' ') && !out.is_empty() {
                        out.push(' ');
                    }
                }
                num_buf.clear();
                let (s, next_i) = parse_pdf_hex_string(buf, i);
                out.push_str(&s);
                i = next_i;
            }
            c if c.is_ascii_digit() || c == b'-' || c == b'.' => {
                num_buf.push(c as char);
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    if i < buf.len() && buf[i] == b']' {
        i += 1;
    }
    (out, i)
}

fn decode_pdf_bytes(raw: &[u8]) -> String {
    // UTF-16BE with BOM
    if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let u16s: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    // UTF-8 or Latin-1 / WinAnsi fallback
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    raw.iter().map(|&b| b as char).collect()
}

fn is_mostly_printable(s: &str) -> bool {
    let total = s.chars().count();
    if total == 0 {
        return false;
    }
    let printable = s
        .chars()
        .filter(|c| !c.is_control() && *c != '\u{FFFD}')
        .count();
    printable * 10 >= total * 8
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write as _;

    #[test]
    fn extracts_text_from_flate_compressed_pdf_bytes() {
        let content = b"BT /F1 12 Tf 72 720 Td (Move-In Special: $500 Off First Month) Tj 0 -20 Td [(Admin) -220 (Fee:) -220 ($150)] TJ ET";
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(content).unwrap();
        let compressed = enc.finish().unwrap();

        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n1 0 obj\n<< /Length ");
        pdf.extend_from_slice(compressed.len().to_string().as_bytes());
        pdf.extend_from_slice(b" /Filter /FlateDecode >>\nstream\n");
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

        let ext = extract_pdf_text_from_bytes(&pdf).expect("pdf extraction");
        assert_eq!(ext.page_count, 1);
        assert!(
            ext.full_text
                .contains("Move-In Special: $500 Off First Month"),
            "unexpected pdf text: {}",
            ext.full_text
        );
        assert!(
            ext.full_text.contains("Admin Fee: $150"),
            "expected TJ kerning space in pdf text: {}",
            ext.full_text
        );
        let vp = ext.to_visible_page();
        assert_eq!(vp.main_blocks.len(), 2);
    }
}
