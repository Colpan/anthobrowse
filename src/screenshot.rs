//! Pure-Rust screenshot decoding, cropping, area-box downscaling, vertical tile stitching,
//! and PNG/JPEG encoding helpers used by [`crate::session::CrawlSession`].

use crate::session::ImageFormat;
use anyhow::{anyhow, Result};
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

#[inline]
fn blend_white(c: u8, alpha: u8) -> u8 {
    if alpha == 255 {
        c
    } else {
        let a = alpha as u16;
        let inv = 255 - a;
        ((c as u16 * a + 255 * inv) / 255) as u8
    }
}

fn append_pixel_band(
    out_rows: &mut Vec<u8>,
    buf: &[u8],
    info: &png::OutputInfo,
    rect: (u32, u32, u32, u32),
    target_w: u32,
    channels: usize,
) -> Result<()> {
    let (x, y, w, h) = rect;
    let src_w = info.width as usize;
    let cx = x as usize;
    let cw = w as usize;
    let tw = target_w as usize;
    let pad_bytes = tw.saturating_sub(cw) * channels;
    let pad_byte = if channels == 3 { 255u8 } else { 0u8 };

    match (info.color_type, channels) {
        (png::ColorType::Rgba, 4) => {
            let src_stride = src_w * 4;
            let copy_bytes = cw * 4;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 4);
                out_rows.extend_from_slice(&buf[s..s + copy_bytes]);
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::Rgba, 3) => {
            let src_stride = src_w * 4;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 4);
                for px in buf[s..s + cw * 4].as_chunks::<4>().0 {
                    let a = px[3];
                    if a == 255 {
                        out_rows.extend_from_slice(&px[..3]);
                    } else {
                        out_rows.push(blend_white(px[0], a));
                        out_rows.push(blend_white(px[1], a));
                        out_rows.push(blend_white(px[2], a));
                    }
                }
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::Rgb, 3) => {
            let src_stride = src_w * 3;
            let copy_bytes = cw * 3;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 3);
                out_rows.extend_from_slice(&buf[s..s + copy_bytes]);
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::Rgb, 4) => {
            let src_stride = src_w * 3;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 3);
                for px in buf[s..s + cw * 3].as_chunks::<3>().0 {
                    out_rows.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::GrayscaleAlpha, ch) => {
            let src_stride = src_w * 2;
            for row in y..(y + h) {
                let s = (row as usize * src_stride) + (cx * 2);
                for px in buf[s..s + cw * 2].as_chunks::<2>().0 {
                    if ch == 4 {
                        out_rows.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                    } else {
                        let v = blend_white(px[0], px[1]);
                        out_rows.extend_from_slice(&[v, v, v]);
                    }
                }
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (png::ColorType::Grayscale, ch) => {
            for row in y..(y + h) {
                let s = (row as usize * src_w) + cx;
                for &v in &buf[s..s + cw] {
                    if ch == 4 {
                        out_rows.extend_from_slice(&[v, v, v, 255]);
                    } else {
                        out_rows.extend_from_slice(&[v, v, v]);
                    }
                }
                if pad_bytes > 0 {
                    out_rows.extend(std::iter::repeat_n(pad_byte, pad_bytes));
                }
            }
        }
        (other, _) => {
            return Err(anyhow!("Unsupported PNG color type: {other:?}"));
        }
    }
    Ok(())
}

pub(crate) fn encode_image_bytes(
    pixels: &[u8],
    width: u32,
    height: u32,
    format: ImageFormat,
) -> Result<Vec<u8>> {
    let w = width.max(1);
    let h = height.max(1);
    let mut out = Vec::new();
    match format {
        ImageFormat::Png => {
            let mut encoder = png::Encoder::new(&mut out, w, h);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Fast);
            encoder.set_filter(png::Filter::Sub);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(pixels)?;
        }
        ImageFormat::Jpeg(quality) => {
            let w16 = u16::try_from(w)
                .map_err(|_| anyhow!("JPEG width {w} exceeds encoder u16 limit"))?;
            let h16 = u16::try_from(h)
                .map_err(|_| anyhow!("JPEG height {h} exceeds encoder u16 limit"))?;
            let encoder = jpeg_encoder::Encoder::new(&mut out, quality.clamp(1, 100));
            encoder.encode(pixels, w16, h16, jpeg_encoder::ColorType::Rgb)?;
        }
    }
    Ok(out)
}

#[inline]
pub(crate) fn intermediate_tile_params(target: ImageFormat) -> (&'static str, Option<u8>) {
    match target {
        ImageFormat::Png => ("png", None),
        // Capture high-quality JPEG tiles from Chrome so stitched JPEGs avoid PNG deflate CPU & large WS frames
        ImageFormat::Jpeg(q) => ("jpeg", Some(q.max(92).clamp(1, 100))),
    }
}

fn append_decoded_tile_band(
    out_rows: &mut Vec<u8>,
    tile_bytes: &[u8],
    target_w: u32,
    channels: usize,
    rect_fn: impl FnOnce(u32, u32, u32) -> (u32, u32, u32, u32, u32),
) -> Result<(u32, u32, u32)> {
    if tile_bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let out_cs = if channels == 4 {
            ColorSpace::RGBA
        } else {
            ColorSpace::RGB
        };
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(out_cs);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(tile_bytes), opts);
        let buf = decoder
            .decode()
            .map_err(|e| anyhow!("Failed decoding intermediate JPEG tile: {e:?}"))?;
        let (src_w_u, src_h_u) = decoder
            .dimensions()
            .ok_or_else(|| anyhow!("Decoded JPEG tile missing dimensions"))?;
        let src_w = src_w_u as u32;
        let src_h = src_h_u as u32;
        let (x, y, w, h, next_target_w) = rect_fn(src_w, src_h, target_w);
        let out_info = png::OutputInfo {
            width: src_w,
            height: src_h,
            color_type: if channels == 4 {
                png::ColorType::Rgba
            } else {
                png::ColorType::Rgb
            },
            bit_depth: png::BitDepth::Eight,
            line_size: (src_w as usize) * channels,
        };
        append_pixel_band(
            out_rows,
            &buf,
            &out_info,
            (x, y, w, h),
            next_target_w,
            channels,
        )?;
        Ok((w, h, next_target_w))
    } else {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(tile_bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let mut reader = decoder.read_info()?;
        let buf_len = reader
            .output_buffer_size()
            .ok_or_else(|| anyhow!("PNG tile dimensions overflow output buffer size"))?;
        let mut buf = vec![0u8; buf_len];
        let info = reader.next_frame(&mut buf)?;
        let (x, y, w, h, next_target_w) = rect_fn(info.width, info.height, target_w);
        append_pixel_band(out_rows, &buf, &info, (x, y, w, h), next_target_w, channels)?;
        Ok((w, h, next_target_w))
    }
}

fn downscale_pixel_buffer(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    channels: usize,
) -> (Vec<u8>, u32, u32) {
    if dst_w == 0 || dst_w >= src_w || src_w == 0 || src_h == 0 {
        return (src.to_vec(), src_w, src_h);
    }
    let dst_h =
        (((src_h as u64) * (dst_w as u64) + (src_w as u64 / 2)) / (src_w as u64)).max(1) as u32;
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;
    let mut x_spans = Vec::with_capacity(dw);
    for dx in 0..dw {
        let fx0 = dx as f32 * scale_x;
        let fx1 = (dx + 1) as f32 * scale_x;
        x_spans.push((
            fx0.floor() as usize,
            (fx1.ceil() as usize).min(sw),
            fx0,
            fx1,
        ));
    }

    let mut horiz = vec![0.0f32; sh * dw * channels];
    for sy in 0..sh {
        let row_src = &src[sy * sw * channels..];
        let row_dst = &mut horiz[sy * dw * channels..];
        for (dx, &(ix0, ix1, fx0, fx1)) in x_spans.iter().enumerate() {
            let mut acc = [0.0f32; 4];
            let mut wsum = 0.0f32;
            for sx in ix0..ix1 {
                let w = ((sx + 1) as f32).min(fx1) - (sx as f32).max(fx0);
                if w <= 0.0 {
                    continue;
                }
                let base = sx * channels;
                for (c, av) in acc.iter_mut().take(channels).enumerate() {
                    *av += row_src[base + c] as f32 * w;
                }
                wsum += w;
            }
            let inv = if wsum > 0.0 { 1.0 / wsum } else { 1.0 };
            let out_base = dx * channels;
            for (c, &av) in acc.iter().take(channels).enumerate() {
                row_dst[out_base + c] = av * inv;
            }
        }
    }

    let mut out = vec![0u8; dw * dh * channels];
    let mut row_acc = vec![0.0f32; dw * channels];
    for dy in 0..dh {
        let fy0 = dy as f32 * scale_y;
        let fy1 = (dy + 1) as f32 * scale_y;
        let iy0 = fy0.floor() as usize;
        let iy1 = (fy1.ceil() as usize).min(sh);
        row_acc.fill(0.0);
        let mut wsum = 0.0f32;
        for sy in iy0..iy1 {
            let w = ((sy + 1) as f32).min(fy1) - (sy as f32).max(fy0);
            if w <= 0.0 {
                continue;
            }
            let hrow = &horiz[sy * dw * channels..(sy + 1) * dw * channels];
            for (av, &hv) in row_acc.iter_mut().zip(hrow.iter()) {
                *av += hv * w;
            }
            wsum += w;
        }
        let inv = if wsum > 0.0 { 1.0 / wsum } else { 1.0 };
        let out_row = &mut out[dy * dw * channels..(dy + 1) * dw * channels];
        for (dst_b, &av) in out_row.iter_mut().zip(row_acc.iter()) {
            *dst_b = (av * inv + 0.5).clamp(0.0, 255.0) as u8;
        }
    }

    (out, dst_w, dst_h)
}

fn encode_resized_image_bytes(
    pixels: &[u8],
    width: u32,
    height: u32,
    format: ImageFormat,
    output_width: Option<u32>,
) -> Result<Vec<u8>> {
    if let Some(ow) = output_width.filter(|&w| w > 0 && w < width) {
        let channels = match format {
            ImageFormat::Png => 4,
            ImageFormat::Jpeg(_) => 3,
        };
        let (scaled, dw, dh) = downscale_pixel_buffer(pixels, width, height, ow, channels);
        encode_image_bytes(&scaled, dw, dh, format)
    } else {
        encode_image_bytes(pixels, width, height, format)
    }
}

pub(crate) fn downscale_image_buffer(
    image_bytes: &[u8],
    output_width: u32,
    format: ImageFormat,
) -> Result<Vec<u8>> {
    let channels = match format {
        ImageFormat::Png => 4,
        ImageFormat::Jpeg(_) => 3,
    };
    let mut out_rows = Vec::new();
    let (src_w, src_h, _) =
        append_decoded_tile_band(&mut out_rows, image_bytes, 0, channels, |w, h, _| {
            (0, 0, w, h, w)
        })?;
    encode_resized_image_bytes(&out_rows, src_w, src_h, format, Some(output_width))
}

pub(crate) fn crop_image_buffer(
    image_bytes: &[u8],
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    format: ImageFormat,
    output_width: Option<u32>,
) -> Result<Vec<u8>> {
    let channels = match format {
        ImageFormat::Png => 4,
        ImageFormat::Jpeg(_) => 3,
    };
    let mut out_rows = Vec::new();
    let (cw, ch, _) = append_decoded_tile_band(
        &mut out_rows,
        image_bytes,
        0,
        channels,
        |src_w, src_h, _| {
            let cx = x.min(src_w.saturating_sub(1));
            let cy = y.min(src_h.saturating_sub(1));
            let cw = w.min(src_w - cx).max(1);
            let ch = h.min(src_h - cy).max(1);
            (cx, cy, cw, ch, cw)
        },
    )?;
    encode_resized_image_bytes(&out_rows, cw, ch, format, output_width)
}

pub(crate) fn stitch_image_tiles(
    tiles: &[(Vec<u8>, u32)],
    format: ImageFormat,
    output_width: Option<u32>,
) -> Result<Vec<u8>> {
    let mut width = 0u32;
    let mut total_height = 0u32;
    let channels = match format {
        ImageFormat::Png => 4,
        ImageFormat::Jpeg(_) => 3,
    };
    let mut out_rows = Vec::new();

    for (tile_bytes, crop_top) in tiles {
        let (_tile_w, keep_rows, next_w) = append_decoded_tile_band(
            &mut out_rows,
            tile_bytes,
            width,
            channels,
            |src_w, src_h, cur_w| {
                let tw = if cur_w == 0 { src_w } else { cur_w };
                let tile_w = src_w.min(tw);
                let start_row = (*crop_top).min(src_h);
                let keep_rows = src_h.saturating_sub(start_row);
                (0, start_row, tile_w, keep_rows, tw)
            },
        )?;
        width = next_w;
        total_height = total_height.saturating_add(keep_rows);
    }

    encode_resized_image_bytes(&out_rows, width, total_height, format, output_width)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_crop_and_stitch_support_jpeg_and_png() {
        let mut rgba = Vec::with_capacity(8 * 6 * 4);
        for y in 0..6u8 {
            for x in 0..8u8 {
                rgba.extend_from_slice(&[x * 30, y * 40, 128, 255]);
            }
        }
        let tile_png = encode_image_bytes(&rgba, 8, 6, ImageFormat::Png).unwrap();
        assert_eq!(&tile_png[0..8], b"\x89PNG\r\n\x1a\n");

        let cropped_jpeg =
            crop_image_buffer(&tile_png, 2, 1, 4, 3, ImageFormat::Jpeg(85), None).unwrap();
        assert_eq!(&cropped_jpeg[0..3], &[0xFF, 0xD8, 0xFF]);

        let stitched_jpeg = stitch_image_tiles(
            &[(tile_png.clone(), 0), (tile_png.clone(), 2)],
            ImageFormat::Jpeg(82),
            None,
        )
        .unwrap();
        assert_eq!(&stitched_jpeg[0..3], &[0xFF, 0xD8, 0xFF]);

        // Also test stitching & cropping from JPEG intermediate tiles (no PNG step)
        let mut rgb = Vec::with_capacity(8 * 6 * 3);
        for y in 0..6u8 {
            for x in 0..8u8 {
                rgb.extend_from_slice(&[x * 30, y * 40, 128]);
            }
        }
        let tile_jpg = encode_image_bytes(&rgb, 8, 6, ImageFormat::Jpeg(92)).unwrap();
        let cropped_from_jpg =
            crop_image_buffer(&tile_jpg, 2, 1, 4, 3, ImageFormat::Jpeg(82), None).unwrap();
        assert_eq!(&cropped_from_jpg[0..3], &[0xFF, 0xD8, 0xFF]);

        let stitched_from_jpg = stitch_image_tiles(
            &[(tile_jpg.clone(), 0), (tile_jpg, 2)],
            ImageFormat::Jpeg(82),
            Some(4),
        )
        .unwrap();
        assert_eq!(&stitched_from_jpg[0..3], &[0xFF, 0xD8, 0xFF]);

        let scaled_png = downscale_image_buffer(&tile_png, 4, ImageFormat::Png).unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(&scaled_png));
        let reader = dec.read_info().unwrap();
        assert_eq!((reader.info().width, reader.info().height), (4, 3));

        // Non-smaller output_width keeps native width (does not upscale)
        let unscaled_png = downscale_image_buffer(&tile_png, 16, ImageFormat::Png).unwrap();
        let dec2 = png::Decoder::new(std::io::Cursor::new(&unscaled_png));
        let reader2 = dec2.read_info().unwrap();
        assert_eq!((reader2.info().width, reader2.info().height), (8, 6));
    }
}
