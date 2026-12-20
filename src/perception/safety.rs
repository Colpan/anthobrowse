//! Layer 1A (Unicode & DOM) + Layer 1B (rendered pixel contrast) anti-prompt-injection
//! helpers for Anthobrowse's native `perception` layer.

use crate::perception::probe::ProbeAtom;

/// Strip invisible / zero-width / bidirectional override / Unicode Tag characters
/// commonly abused for hidden prompt-injection payloads.
pub fn sanitize_invisible_unicode(raw: &str) -> (String, usize) {
    let mut out = String::with_capacity(raw.len());
    let mut stripped = 0usize;
    for ch in raw.chars() {
        let code = ch as u32;
        let invisible = (0x200b..=0x200f).contains(&code) // ZWSP, ZWNJ, ZWJ, LRM, RLM
            || (0x202a..=0x202e).contains(&code) // Bidi embeddings/overrides
            || (0x2060..=0x206f).contains(&code) // Word joiner, invisible math ops, bidi isolates
            || code == 0xfeff // BOM / ZWNBSP
            || code == 0x00ad // Soft hyphen
            || code == 0x034f // Combining grapheme joiner
            || code == 0x061c // Arabic letter mark
            || (0xe0000..=0xe007f).contains(&code); // Unicode Tag block
        if invisible {
            stripped += 1;
        } else {
            out.push(ch);
        }
    }
    (out, stripped)
}

#[inline]
fn srgb_to_linear(c: u8) -> f32 {
    let x = c as f32 / 255.0;
    if x <= 0.03928 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn rel_luminance(r: u8, g: u8, b: u8) -> f32 {
    0.2126 * srgb_to_linear(r) + 0.7152 * srgb_to_linear(g) + 0.0722 * srgb_to_linear(b)
}

#[inline]
fn wcag_contrast(l1: f32, l2: f32) -> f32 {
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

/// Sanitize text fields across a `ProbeAtom` slice in place (Layer 1A).
/// Returns `(stripped_chars, hidden_atoms_redacted)`.
pub fn sanitize_atoms_unicode_and_dom(atoms: &mut [ProbeAtom]) -> (usize, usize) {
    let mut stripped_total = 0usize;
    let mut redacted_dom = 0usize;

    for a in atoms.iter_mut() {
        for field in [
            &mut a.text,
            &mut a.placeholder,
            &mut a.aria_label,
            &mut a.live_value,
        ] {
            if !field.is_empty() {
                let (clean, n) = sanitize_invisible_unicode(field);
                if n > 0 {
                    *field = clean;
                    stripped_total += n;
                }
            }
        }

        // Layer 1A DOM hiding check: micro-font (<6px), near-zero opacity (<0.12),
        // or flat contrast (<1.5) when the element paints its own opaque background.
        // Transparent-background text over hero images/gradients is deferred to Layer 1B
        // (actual rendered pixel contrast audit) to avoid wiping white-on-photo copy.
        let has_text = !a.text.trim().is_empty() || !a.placeholder.trim().is_empty();
        let has_media = !a.img_src.is_empty();
        let flat_own_bg = a.own_bg_alpha >= 0.4 && a.contrast > 0.0 && a.contrast < 1.5;
        let hidden_dom = has_text
            && !has_media
            && !a.is_icon_only
            && ((a.font_size > 0.0 && a.font_size < 6.0)
                || (a.opacity > 0.0 && a.opacity < 0.12)
                || flat_own_bg);

        if hidden_dom {
            a.text.clear();
            a.placeholder.clear();
            a.aria_label.clear();
            a.live_value.clear();
            redacted_dom += 1;
        }
    }

    (stripped_total, redacted_dom)
}

/// Layer 1B optical contrast verification against a decoded RGB viewport frame.
///
/// For every visible, text-bearing, non-image node fully contained inside the image,
/// estimates background luminance from the node's perimeter pixels and checks the peak
/// WCAG contrast across sampled interior pixels. Nodes whose rendered pixels are flat
/// (`max_contrast < min_contrast`) have their text fields redacted to prevent invisible
/// CSS/background-image prompt injections from reaching downstream agents.
///
/// Returns the number of nodes redacted.
pub fn audit_optical_contrast_rgb(
    rgb: &[u8],
    img_w: u32,
    img_h: u32,
    atoms: &mut [ProbeAtom],
    vw: f32,
    vh: f32,
    min_contrast: f32,
) -> usize {
    if rgb.len() < (img_w as usize) * (img_h as usize) * 3 || img_w == 0 || img_h == 0 {
        return 0;
    }

    let sx = img_w as f32 / vw.max(1.0);
    let sy = img_h as f32 / vh.max(1.0);
    let iw = img_w as usize;
    let ih = img_h as usize;
    let mut redacted = 0usize;

    for a in atoms.iter_mut() {
        let has_text = !a.text.trim().is_empty();
        if !has_text || !a.img_src.is_empty() || a.is_icon_only || a.is_editable {
            continue;
        }

        let [vx, vy, vw_b, vh_b] = a.vp_rect;
        if vw_b < 8.0 || vh_b < 8.0 || vx < 0.0 || vy < 0.0 || vx + vw_b > vw || vy + vh_b > vh {
            continue;
        }

        let x0 = (vx * sx).floor().max(0.0) as usize;
        let y0 = (vy * sy).floor().max(0.0) as usize;
        let x1 = ((vx + vw_b) * sx).ceil().min(iw as f32) as usize;
        let y1 = ((vy + vh_b) * sy).ceil().min(ih as f32) as usize;
        if x1 <= x0 + 4 || y1 <= y0 + 4 {
            continue;
        }

        // Sample perimeter pixels to estimate background luminance via median.
        let mut border_lums: Vec<f32> = Vec::with_capacity(64);
        let x_step = ((x1 - x0) / 16).max(1);
        let y_step = ((y1 - y0) / 12).max(1);
        let push_px = |buf: &mut Vec<f32>, px: usize, py: usize| {
            let idx = (py * iw + px) * 3;
            buf.push(rel_luminance(rgb[idx], rgb[idx + 1], rgb[idx + 2]));
        };
        for x in (x0..x1).step_by(x_step) {
            push_px(&mut border_lums, x, y0);
            push_px(&mut border_lums, x, y1 - 1);
        }
        for y in (y0 + 1..y1 - 1).step_by(y_step) {
            push_px(&mut border_lums, x0, y);
            push_px(&mut border_lums, x1 - 1, y);
        }
        if border_lums.is_empty() {
            continue;
        }
        border_lums.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let bg_lum = border_lums[border_lums.len() / 2];

        // Sample interior pixels densely enough to hit thin font strokes.
        let ix_step = ((x1 - x0) / 48).max(1);
        let iy_step = ((y1 - y0) / 24).max(1);
        let mut max_cr = 1.0f32;
        for y in (y0..y1).step_by(iy_step) {
            for x in (x0..x1).step_by(ix_step) {
                let idx = (y * iw + x) * 3;
                let lum = rel_luminance(rgb[idx], rgb[idx + 1], rgb[idx + 2]);
                let cr = wcag_contrast(lum, bg_lum);
                if cr > max_cr {
                    max_cr = cr;
                }
            }
        }

        if max_cr < min_contrast {
            a.text.clear();
            a.aria_label.clear();
            redacted += 1;
        }
    }

    redacted
}
