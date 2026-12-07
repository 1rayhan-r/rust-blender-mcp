//! Review helpers for look: brightness statistics of an image (dark or
//! overexposed render triage) and a view laid over a photo (camera match).

use crate::images::{flatten, to_png};
use anyhow::Context;
use image::{DynamicImage, Rgb, RgbImage, imageops::FilterType};

/// Luminance histogram bins.
pub const BINS: usize = 16;
/// A pixel is clipped when a channel reaches this (of 255).
pub const CLIP_LEVEL: u8 = 254;
/// A pixel is near black when its luminance is under this (of 255).
pub const NEAR_BLACK: f64 = 10.0;

/// Brightness of one image as displayed (8-bit encoded values).
#[derive(Debug, Clone, PartialEq)]
pub struct ImageStats {
    pub width: u32,
    pub height: u32,
    /// Pixels measured: the opaque ones.
    pub pixels: u64,
    /// Mean Rec. 709 luminance of the encoded values, 0..1.
    pub mean_luminance: f64,
    /// Share of pixels with a channel at CLIP_LEVEL or more, in %.
    pub clipped_pct: f64,
    /// Share of pixels with a luminance under NEAR_BLACK, in %.
    pub near_black_pct: f64,
    /// Share of pixels per luminance sixteenth, in %.
    pub histogram: [f64; BINS],
}

/// Measures an encoded image (PNG or JPEG). Transparent pixels are left out.
pub fn image_stats(bytes: &[u8]) -> anyhow::Result<ImageStats> {
    let img = image::load_from_memory(bytes).context("decoding the image")?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    let (mut n, mut sum, mut clipped, mut dark) = (0u64, 0.0f64, 0u64, 0u64);
    let mut counts = [0u64; BINS];
    for p in rgba.pixels() {
        let [r, g, b, a] = p.0;
        if a == 0 {
            continue;
        }
        n += 1;
        let y = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
        sum += y;
        if r.max(g).max(b) >= CLIP_LEVEL {
            clipped += 1;
        }
        if y < NEAR_BLACK {
            dark += 1;
        }
        counts[((y / 256.0 * BINS as f64) as usize).min(BINS - 1)] += 1;
    }
    let pct = |c: u64| {
        if n == 0 {
            0.0
        } else {
            c as f64 * 100.0 / n as f64
        }
    };
    let mut histogram = [0.0; BINS];
    for (h, c) in histogram.iter_mut().zip(counts) {
        *h = pct(c);
    }
    Ok(ImageStats {
        width,
        height,
        pixels: n,
        mean_luminance: if n == 0 { 0.0 } else { sum / n as f64 / 255.0 },
        clipped_pct: pct(clipped),
        near_black_pct: pct(dark),
        histogram,
    })
}

/// A short verdict for triage, from the mean luminance and the clipped
/// share. The near-black share alone says nothing: a subject on a black
/// background is mostly near black and well exposed.
pub fn verdict(s: &ImageStats) -> &'static str {
    if s.pixels == 0 {
        "fully transparent"
    } else if s.mean_luminance < 0.08 {
        "very dark"
    } else if s.mean_luminance > 0.85 || (s.clipped_pct >= 5.0 && s.mean_luminance > 0.5) {
        "overexposed"
    } else if s.mean_luminance < 0.2 {
        "dark"
    } else {
        "balanced"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    Blend,
    Edges,
}

/// Colour of the outlines drawn by OverlayKind::Edges.
const EDGE_COLOR: [u8; 3] = [255, 40, 200];
/// Sobel magnitude (on 0..255 luminance) above which a pixel is an edge.
const EDGE_THRESHOLD: f32 = 96.0;

fn luma(img: &RgbImage) -> Vec<f32> {
    img.pixels()
        .map(|p| {
            0.2126 * f32::from(p.0[0]) + 0.7152 * f32::from(p.0[1]) + 0.0722 * f32::from(p.0[2])
        })
        .collect()
}

/// Most pixels an overlay works on: a bigger view (a deep crop zoom) is
/// scaled down first, which bounds the memory of the edge filter.
pub const OVERLAY_MAX_PIXELS: u64 = 6_000_000;

/// `w` x `h` scaled down, keeping its shape, to at most `max_pixels`.
pub fn work_size(w: u32, h: u32, max_pixels: u64) -> (u32, u32) {
    let pixels = u64::from(w) * u64::from(h);
    if pixels <= max_pixels {
        return (w, h);
    }
    let k = (max_pixels as f64 / pixels as f64).sqrt();
    (
        ((f64::from(w) * k).floor() as u32).max(1),
        ((f64::from(h) * k).floor() as u32).max(1),
    )
}

/// Outline pixels of an image: a Sobel filter on its luminance.
pub fn edge_mask(img: &RgbImage) -> Vec<bool> {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let y = luma(img);
    let mut out = vec![false; w * h];
    if w < 3 || h < 3 {
        return out;
    }
    for r in 1..h - 1 {
        for c in 1..w - 1 {
            let at = |dr: usize, dc: usize| y[(r + dr - 1) * w + (c + dc - 1)];
            let gx = at(0, 2) + 2.0 * at(1, 2) + at(2, 2) - at(0, 0) - 2.0 * at(1, 0) - at(2, 0);
            let gy = at(2, 0) + 2.0 * at(2, 1) + at(2, 2) - at(0, 0) - 2.0 * at(0, 1) - at(0, 2);
            out[r * w + c] = (gx * gx + gy * gy).sqrt() > EDGE_THRESHOLD;
        }
    }
    out
}

/// Lays `view` over `photo`: the photo (cropped to `crop`, the normalized
/// [min_x, min_y, max_x, max_y] the view shows, then stretched to the view's
/// size) with the view mixed in at `opacity` (Blend) or the view's outlines
/// drawn over it (Edges). Returns PNG bytes at the view's size.
pub fn overlay(
    view: &[u8],
    photo: &[u8],
    crop: Option<[f64; 4]>,
    kind: OverlayKind,
    opacity: f64,
) -> anyhow::Result<Vec<u8>> {
    overlay_within(view, photo, crop, kind, opacity, OVERLAY_MAX_PIXELS)
}

/// Like overlay, on a picture of at most `max_pixels`.
fn overlay_within(
    view: &[u8],
    photo: &[u8],
    crop: Option<[f64; 4]>,
    kind: OverlayKind,
    opacity: f64,
    max_pixels: u64,
) -> anyhow::Result<Vec<u8>> {
    let mut view = flatten(image::load_from_memory(view).context("decoding the view")?);
    let (vw, vh) = work_size(view.width(), view.height(), max_pixels);
    if (vw, vh) != view.dimensions() {
        view = image::imageops::resize(&view, vw, vh, FilterType::Triangle);
    }
    let mut photo = DynamicImage::ImageRgb8(flatten(
        image::load_from_memory(photo).context("decoding the overlay photo")?,
    ));
    if let Some([x0, y0, x1, y1]) = crop {
        let (pw, ph) = (f64::from(photo.width()), f64::from(photo.height()));
        let x = (x0 * pw).floor().clamp(0.0, pw - 1.0) as u32;
        let y = (y0 * ph).floor().clamp(0.0, ph - 1.0) as u32;
        let w = (((x1 - x0) * pw).round() as u32).clamp(1, photo.width() - x);
        let h = (((y1 - y0) * ph).round() as u32).clamp(1, photo.height() - y);
        photo = photo.crop_imm(x, y, w, h);
    }
    let (w, h) = view.dimensions();
    let photo = photo.resize_exact(w, h, FilterType::Triangle).to_rgb8();
    let a = opacity.clamp(0.0, 1.0);
    let mix =
        |under: u8, over: u8| (f64::from(under) * (1.0 - a) + f64::from(over) * a).round() as u8;
    let out = match kind {
        OverlayKind::Blend => RgbImage::from_fn(w, h, |x, y| {
            let (p, v) = (photo.get_pixel(x, y).0, view.get_pixel(x, y).0);
            Rgb([mix(p[0], v[0]), mix(p[1], v[1]), mix(p[2], v[2])])
        }),
        OverlayKind::Edges => {
            let edges = edge_mask(&view);
            RgbImage::from_fn(w, h, |x, y| {
                let p = photo.get_pixel(x, y).0;
                if edges[(y * w + x) as usize] {
                    Rgb([
                        mix(p[0], EDGE_COLOR[0]),
                        mix(p[1], EDGE_COLOR[1]),
                        mix(p[2], EDGE_COLOR[2]),
                    ])
                } else {
                    Rgb(p)
                }
            })
        }
    };
    to_png(&out)
}

fn round(v: f64, digits: i32) -> f64 {
    let k = 10f64.powi(digits);
    (v * k).round() / k
}

/// look's server side of overlay and stats: composites the overlay photo
/// (the tile named "overlay") under the view it belongs to, and measures
/// each image for stats, filling in the entries the bridge listed. Returns
/// a line for the text.
pub fn look_review(
    tiles: &mut Vec<(String, Vec<u8>)>,
    map: &mut serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<Option<String>> {
    use serde_json::{Value, json};
    let mut lines = Vec::new();
    if let Some(Value::Object(o)) = map.get("overlay") {
        let under = o["view"].as_str().unwrap_or_default().to_string();
        let kind = if o["mode"] == "edges" {
            OverlayKind::Edges
        } else {
            OverlayKind::Blend
        };
        let opacity = o["opacity"].as_f64().unwrap_or(0.5);
        let crop = map.get("crop").and_then(|c| {
            let v: Vec<f64> = c.as_array()?.iter().filter_map(Value::as_f64).collect();
            <[f64; 4]>::try_from(v).ok()
        });
        let photo = tiles
            .iter()
            .position(|(name, _)| name == "overlay")
            .context("the overlay photo is missing from the reply")?;
        let (_, photo) = tiles.remove(photo);
        let view = tiles
            .iter_mut()
            .find(|(name, _)| *name == under)
            .context("the view under the overlay is missing from the reply")?;
        view.1 = overlay(&view.1, &photo, crop, kind, opacity)?;
        lines.push(format!(
            "Overlay: {} at {:.0}% over the photo.",
            if kind == OverlayKind::Edges {
                "the view's edges (magenta)"
            } else {
                "the view"
            },
            opacity * 100.0
        ));
    }
    if let Some(Value::Array(entries)) = map.get_mut("stats") {
        anyhow::ensure!(
            entries.len() == tiles.len(),
            "stats for {} image(s) but {} picture(s)",
            entries.len(),
            tiles.len()
        );
        for (entry, (name, bytes)) in entries.iter_mut().zip(tiles.iter()) {
            let s = image_stats(bytes)?;
            let label = entry["image"].as_str().unwrap_or(name).to_string();
            lines.push(format!(
                "{label}: mean luminance {:.3}, {:.2}% clipped, {:.2}% near black ({}).",
                s.mean_luminance,
                s.clipped_pct,
                s.near_black_pct,
                verdict(&s)
            ));
            if let Value::Object(e) = entry {
                e.insert("measured_size".into(), json!([s.width, s.height]));
                e.insert("pixels".into(), json!(s.pixels));
                e.insert("mean_luminance".into(), json!(round(s.mean_luminance, 5)));
                e.insert("clipped_pct".into(), json!(round(s.clipped_pct, 3)));
                e.insert("near_black_pct".into(), json!(round(s.near_black_pct, 3)));
                e.insert(
                    "histogram_pct".into(),
                    json!(s.histogram.iter().map(|h| round(*h, 3)).collect::<Vec<_>>()),
                );
                e.insert("verdict".into(), json!(verdict(&s)));
            }
        }
    }
    Ok((!lines.is_empty()).then(|| lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use serde_json::json;

    fn png(img: DynamicImage) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn a_black_image_is_all_near_black() {
        let black = png(DynamicImage::ImageRgb8(RgbImage::new(32, 16)));
        let s = image_stats(&black).unwrap();
        assert_eq!((s.width, s.height, s.pixels), (32, 16, 512));
        assert_eq!(s.mean_luminance, 0.0);
        assert_eq!(s.near_black_pct, 100.0);
        assert_eq!(s.clipped_pct, 0.0);
        assert_eq!(s.histogram[0], 100.0);
        assert_eq!(s.histogram.iter().sum::<f64>(), 100.0);
        assert_eq!(verdict(&s), "very dark");
    }

    #[test]
    fn stats_split_clipped_dark_and_mid_pixels() {
        // A quarter white, a quarter black, half mid grey.
        let img = RgbImage::from_fn(4, 4, |x, _| match x {
            0 => Rgb([255, 255, 255]),
            1 => Rgb([0, 0, 0]),
            _ => Rgb([128, 128, 128]),
        });
        let s = image_stats(&png(DynamicImage::ImageRgb8(img))).unwrap();
        assert_eq!(s.clipped_pct, 25.0);
        assert_eq!(s.near_black_pct, 25.0);
        assert!((s.mean_luminance - (255.0 + 2.0 * 128.0) / 4.0 / 255.0).abs() < 1e-9);
        assert_eq!(s.histogram[15], 25.0);
        assert_eq!(s.histogram[0], 25.0);
        assert_eq!(s.histogram[8], 50.0);
        // One saturated channel is enough to clip.
        let red = RgbImage::from_pixel(2, 2, Rgb([255, 0, 0]));
        let s = image_stats(&png(DynamicImage::ImageRgb8(red))).unwrap();
        assert_eq!(s.clipped_pct, 100.0);
        assert!((s.mean_luminance - 0.2126).abs() < 1e-9);
    }

    #[test]
    fn transparent_pixels_are_not_measured() {
        let mut img = RgbaImage::from_pixel(2, 2, Rgba([0, 0, 0, 0]));
        img.put_pixel(0, 0, Rgba([255, 255, 255, 255]));
        let s = image_stats(&png(DynamicImage::ImageRgba8(img))).unwrap();
        assert_eq!(s.pixels, 1);
        assert!((s.mean_luminance - 1.0).abs() < 1e-9);
        assert_eq!(verdict(&s), "overexposed");
        let empty = RgbaImage::from_pixel(2, 2, Rgba([0, 0, 0, 0]));
        let s = image_stats(&png(DynamicImage::ImageRgba8(empty))).unwrap();
        assert_eq!((s.pixels, s.mean_luminance), (0, 0.0));
    }

    #[test]
    fn blend_overlay_mixes_the_view_over_the_stretched_photo() {
        let view = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            40,
            20,
            Rgb([200, 200, 200]),
        )));
        // A photo of another size and colour: stretched to the view.
        let photo = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            30,
            30,
            Rgb([0, 100, 0]),
        )));
        let out = overlay(&view, &photo, None, OverlayKind::Blend, 0.25).unwrap();
        let img = image::load_from_memory(&out).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (40, 20));
        assert_eq!(img.get_pixel(10, 10).0, [50, 125, 50]);
        let full = overlay(&view, &photo, None, OverlayKind::Blend, 1.0).unwrap();
        let img = image::load_from_memory(&full).unwrap().to_rgb8();
        assert_eq!(img.get_pixel(0, 0).0, [200, 200, 200]);
    }

    #[test]
    fn edge_overlay_outlines_the_view_and_crops_the_photo() {
        // A white square on black: edges around it only.
        let view = RgbImage::from_fn(32, 32, |x, y| {
            if (8..24).contains(&x) && (8..24).contains(&y) {
                Rgb([255, 255, 255])
            } else {
                Rgb([0, 0, 0])
            }
        });
        let mask = edge_mask(&view);
        assert!(mask[16 * 32 + 8], "left side of the square");
        assert!(!mask[16 * 32 + 16], "inside");
        assert!(!mask[2 * 32 + 2], "outside");
        // Left half of the photo red, right half blue; the view shows the
        // right half only (crop), so the photo underneath is all blue.
        let photo = RgbImage::from_fn(64, 32, |x, _| {
            if x < 32 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        let out = overlay(
            &png(DynamicImage::ImageRgb8(view)),
            &png(DynamicImage::ImageRgb8(photo)),
            Some([0.5, 0.0, 1.0, 1.0]),
            OverlayKind::Edges,
            1.0,
        )
        .unwrap();
        let img = image::load_from_memory(&out).unwrap().to_rgb8();
        assert_eq!(img.get_pixel(16, 16).0, [0, 0, 255], "photo shows inside");
        assert_eq!(img.get_pixel(8, 16).0, EDGE_COLOR, "edge drawn");
        assert_eq!(img.get_pixel(1, 1).0, [0, 0, 255]);
    }

    #[test]
    fn a_huge_view_is_scaled_down_before_the_edge_filter() {
        assert_eq!(work_size(1920, 1080, OVERLAY_MAX_PIXELS), (1920, 1080));
        assert_eq!(work_size(100, 50, 5000), (100, 50));
        let (w, h) = work_size(8192, 4608, OVERLAY_MAX_PIXELS);
        assert!(u64::from(w) * u64::from(h) <= OVERLAY_MAX_PIXELS);
        assert!((f64::from(w) / f64::from(h) - 8192.0 / 4608.0).abs() < 0.01);
        assert_eq!(
            work_size(u32::MAX, u32::MAX, 10).0.max(1),
            work_size(u32::MAX, u32::MAX, 10).0
        );
        // The overlay itself comes out at the working size.
        let view = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            400,
            300,
            Rgb([90, 90, 90]),
        )));
        let photo = png(DynamicImage::ImageRgb8(RgbImage::from_pixel(
            40,
            30,
            Rgb([10, 20, 30]),
        )));
        for kind in [OverlayKind::Blend, OverlayKind::Edges] {
            let out = overlay_within(&view, &photo, None, kind, 0.5, 12_000).unwrap();
            let (w, h) = image::load_from_memory(&out)
                .unwrap()
                .to_rgb8()
                .dimensions();
            assert!(w * h <= 12_000 && (w, h) != (400, 300), "{w}x{h}");
            assert!((f64::from(w) / f64::from(h) - 4.0 / 3.0).abs() < 0.05);
        }
    }

    #[test]
    fn a_subject_on_black_is_not_called_dark() {
        // 55% black background, a mid-bright subject: mostly near black, fine exposure.
        let img = RgbImage::from_fn(20, 20, |x, _| {
            if x < 11 {
                Rgb([0, 0, 0])
            } else {
                Rgb([180, 180, 180])
            }
        });
        let s = image_stats(&png(DynamicImage::ImageRgb8(img))).unwrap();
        assert!(s.near_black_pct > 50.0);
        assert_eq!(verdict(&s), "balanced");
        // A dim subject on black is dark, not very dark.
        let dim = RgbImage::from_fn(20, 20, |x, _| {
            if x < 11 {
                Rgb([0, 0, 0])
            } else {
                Rgb([90, 90, 90])
            }
        });
        let s = image_stats(&png(DynamicImage::ImageRgb8(dim))).unwrap();
        assert_eq!(verdict(&s), "dark");
        // Specular highlights on a dark subject are not an overexposed image,
        let spec = RgbImage::from_fn(20, 20, |x, y| {
            if x < 11 {
                Rgb([0, 0, 0])
            } else if y < 3 {
                Rgb([255, 255, 255])
            } else {
                Rgb([140, 140, 140])
            }
        });
        let s = image_stats(&png(DynamicImage::ImageRgb8(spec))).unwrap();
        assert!(s.clipped_pct >= 5.0);
        assert_eq!(verdict(&s), "balanced");
        // but a bright image with a clipped share is.
        let bright = RgbImage::from_fn(20, 20, |x, _| {
            if x < 4 {
                Rgb([255, 255, 255])
            } else {
                Rgb([170, 170, 170])
            }
        });
        let s = image_stats(&png(DynamicImage::ImageRgb8(bright))).unwrap();
        assert_eq!(verdict(&s), "overexposed");
    }

    #[test]
    fn look_review_measures_only_the_opaque_pixels_of_real_rgba_tiles() {
        // What the bridge sends for stats=true: an RGBA PNG whose left half is
        // opaque white and whose right half is fully transparent.
        let rgba = RgbaImage::from_fn(8, 4, |x, _| {
            if x < 4 {
                Rgba([255, 255, 255, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        });
        let mut tiles = vec![("tex".to_string(), png(DynamicImage::ImageRgba8(rgba)))];
        let mut map = serde_json::Map::new();
        map.insert("stats".into(), json!([{"image": "tex", "size": [8, 4]}]));
        let line = look_review(&mut tiles, &mut map).unwrap().unwrap();
        let e = &map["stats"][0];
        assert_eq!(e["pixels"], 16);
        assert_eq!(e["mean_luminance"], 1.0);
        assert_eq!(e["near_black_pct"], 0.0);
        assert_eq!(e["clipped_pct"], 100.0);
        assert_eq!(e["verdict"], "overexposed");
        assert!(line.contains("overexposed"), "{line}");
    }
}
