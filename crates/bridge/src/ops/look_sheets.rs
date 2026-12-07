//! look's review sheets and free views: which view a call asks for,
//! descriptions of the cameras behind each picture, saved viewpoints put
//! onto a temporary camera, section framing and the photo of an overlay.

use crate::error::{OpErr, describe, invalid};
use crate::kwargs;
use crate::ops::look::{V3, cross, dot, norm, sub};
use crate::px::{Obj, Px, Saved, bpy};
use bmcp_proto::{LookArgs, LookPose, LookView, OverlayMode};
use pyo3::prelude::*;
use serde_json::{Value, json};

/// Most pictures one viewpoints or cameras sheet holds.
pub(crate) const MAX_SHEET_VIEWS: usize = 24;
/// Longest side the overlay photo is sent at.
const OVERLAY_SIDE: i64 = 2048;
/// Largest overlay photo Blender is asked to load: file size in bytes, and
/// pixels in all.
const OVERLAY_MAX_BYTES: u64 = 256 << 20;
const OVERLAY_MAX_PIXELS: i64 = 100_000_000;
/// Aspect ratios further apart than this (relative) get a warning.
const ASPECT_TOLERANCE: f64 = 0.01;

/// The view this call runs (errors are plain text so this stays testable
/// without Python). pose and section imply their view; any other
/// view given with them is a contradiction.
pub(crate) fn effective_view(a: &LookArgs) -> Result<LookView, String> {
    let mut view = a.view;
    if a.pose.is_some() && a.section.is_some() {
        return Err("give pose or section, not both".into());
    }
    if a.pose.is_some() && view == LookView::Angles {
        view = LookView::Pose;
    }
    if a.section.is_some() && view == LookView::Angles {
        view = LookView::Section;
    }
    match view {
        LookView::Pose if a.pose.is_none() => {
            return Err(
                "view=pose needs pose: {\"eye\": [x, y, z], \"target\": [x, y, z], \"lens\": 35}"
                    .into(),
            );
        }
        LookView::Section if a.section.is_none() => {
            return Err(
                "view=section needs section: {\"point\": [x, y, z], \"normal\": [x, y, z]}".into(),
            );
        }
        LookView::Pose | LookView::Section => {}
        _ if a.pose.is_some() => return Err("pose works with view=pose only".into()),
        _ if a.section.is_some() => return Err("section works with view=section only".into()),
        _ => {}
    }
    if a.overlay.is_some() && !matches!(view, LookView::Camera | LookView::Pose) {
        return Err("overlay works with view=camera or pose".into());
    }
    if a.overlay.is_none() && (a.overlay_opacity.is_some() || a.overlay_mode.is_some()) {
        return Err(
            "overlay_opacity and overlay_mode need overlay, the image file to lay the view over"
                .into(),
        );
    }
    if let Some(o) = a.overlay_opacity
        && !(o.is_finite() && (0.0..=1.0).contains(&o))
    {
        return Err("overlay_opacity must be between 0 and 1".into());
    }
    if a.stats && view != LookView::Image {
        return Err("stats works with view=image".into());
    }
    if view == LookView::Section && a.clip.is_some() {
        return Err(
            "clip does not combine with view=section: the cutting plane is the near clip".into(),
        );
    }
    Ok(view)
}

/// Farthest coordinate a pose or section point may have, in metres: Blender
/// stores positions as 32-bit floats, and camera maths overflows long before
/// f64 does.
const WORLD_LIMIT: f64 = 1e6;

fn in_world(v: &f64) -> bool {
    v.is_finite() && v.abs() <= WORLD_LIMIT
}

/// The focal length of a valid pose.
pub(crate) fn pose_lens(p: &LookPose) -> Result<f64, String> {
    if !p.eye.iter().chain(&p.target).all(in_world) {
        return Err("pose.eye and pose.target must be [x, y, z] within 1e6 m of the origin".into());
    }
    let d = sub(p.target, p.eye);
    if dot(d, d) < 1e-12 {
        return Err("pose.eye and pose.target must be different points".into());
    }
    let lens = p.lens.unwrap_or(35.0);
    if !(lens.is_finite() && (1.0..=5000.0).contains(&lens)) {
        return Err("pose.lens must be a focal length in mm, 1 to 5000".into());
    }
    Ok(lens)
}

fn r6(v: f64) -> f64 {
    (v * 1e6).round() / 1e6
}

/// What a picture was taken through: world matrix, lens, shift, sensor,
/// clipping and projection.
pub(crate) fn camera_info(cam: &Obj<'_>) -> PyResult<Value> {
    let m: Vec<Vec<f64>> = cam.g("matrix_world")?.extract()?;
    let m: Vec<Vec<f64>> = m
        .into_iter()
        .map(|row| row.into_iter().map(r6).collect())
        .collect();
    let mut v = json!({"name": cam.string("name")?, "matrix_world": m});
    if cam.string("type")? == "CAMERA" {
        let d = cam.g("data")?;
        let kind = d.string("type")?;
        v["type"] = json!(kind);
        v["lens"] = json!(r6(d.f("lens")?));
        v["shift"] = json!([r6(d.f("shift_x")?), r6(d.f("shift_y")?)]);
        v["sensor_width"] = json!(r6(d.f("sensor_width")?));
        v["sensor_fit"] = json!(d.string("sensor_fit")?);
        v["clip"] = json!([r6(d.f("clip_start")?), r6(d.f("clip_end")?)]);
        if kind == "ORTHO" {
            v["ortho_scale"] = json!(r6(d.f("ortho_scale")?));
        }
    }
    Ok(v)
}

/// Puts a saved viewpoint's pose and lens onto a camera (the look camera).
pub(crate) fn apply_viewpoint(
    py: Python<'_>,
    object: &Obj<'_>,
    data: &Obj<'_>,
    name: &str,
    vp: &Value,
) -> Result<(), OpErr> {
    let rows: Vec<Vec<f64>> = serde_json::from_value(vp["matrix_world"].clone()).map_err(|_| {
        invalid(format!(
            "viewpoint '{name}' has no valid matrix_world; save it again"
        ))
    })?;
    let matrix = py.import("mathutils")?.getattr("Matrix")?.call1((rows,))?;
    object.setattr("matrix_world", matrix)?;
    // A camera's scale shows nowhere: the picture is the same without it.
    object.setattr("scale", vec![1.0, 1.0, 1.0])?;
    for key in ["type", "sensor_fit"] {
        if let Some(v) = vp[key].as_str() {
            data.setattr(key, v)?;
        }
    }
    for key in [
        "lens",
        "ortho_scale",
        "sensor_width",
        "sensor_height",
        "shift_x",
        "shift_y",
        "clip_start",
        "clip_end",
    ] {
        if let Some(v) = vp[key].as_f64() {
            data.setattr(key, v)?;
        }
    }
    let dof = data.g("dof")?;
    if let Some(v) = vp["dof"]["use_dof"].as_bool() {
        dof.setattr("use_dof", v)?;
    }
    for key in ["focus_distance", "aperture_fstop"] {
        if let Some(v) = vp["dof"][key].as_f64() {
            dof.setattr(key, v)?;
        }
    }
    Ok(())
}

/// The saved viewpoint's colour management, for a rendered sheet.
pub(crate) fn viewpoint_colors<'py>(scene: &Obj<'py>, saved: &mut Saved<'py>, vp: &Value) {
    let Ok(view) = scene.g("view_settings") else {
        return;
    };
    for key in ["view_transform", "look"] {
        if let Some(v) = vp["view_settings"][key].as_str() {
            saved.try_set(&view, key, v);
        }
    }
    if let Some(v) = vp["view_settings"]["exposure"].as_f64() {
        saved.try_set(&view, "exposure", v);
    }
}

/// Where an orthographic section camera stands and what it sees.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SectionFrame {
    pub position: V3,
    pub right: V3,
    pub up: V3,
    /// Camera local Z: the plane normal, pointing at the viewer.
    pub back: V3,
    /// Half extents of the subject across the picture.
    pub half_width: f64,
    pub half_height: f64,
    /// Distance from the camera to the plane: the near clip.
    pub near: f64,
    pub far: f64,
    /// How deep the subject reaches behind the plane.
    pub depth: f64,
}

/// Frames the corners of the subject for a cut through `point` seen along
/// -`normal`.
pub(crate) fn section_frame(corners: &[V3], point: V3, normal: V3) -> Result<SectionFrame, String> {
    if !point.iter().all(in_world) || !normal.iter().all(in_world) || dot(normal, normal) < 1e-12 {
        return Err(
            "section needs a point within 1e6 m of the origin and a non-zero normal".into(),
        );
    }
    if corners.is_empty() {
        return Err("nothing to cut: the scene has no visible objects".into());
    }
    let back = norm(normal);
    let hint = if back[2].abs() > 0.99 {
        [0.0, 1.0, 0.0]
    } else {
        [0.0, 0.0, 1.0]
    };
    let right = norm(cross(hint, back));
    let up = cross(back, right);
    let side: Vec<f64> = corners.iter().map(|c| dot(sub(*c, point), back)).collect();
    let behind = side.iter().map(|s| -s).fold(f64::MIN, f64::max);
    let front = side.iter().copied().fold(f64::MIN, f64::max);
    if behind <= 1e-6 {
        return Err(
            "the subject lies entirely on the normal's side of the plane, so the cut leaves nothing to see: flip the normal or move the point"
                .into(),
        );
    }
    let mut min = [f64::MAX; 3];
    let mut max = [f64::MIN; 3];
    for c in corners {
        for i in 0..3 {
            min[i] = min[i].min(c[i]);
            max[i] = max[i].max(c[i]);
        }
    }
    let centre = [
        (min[0] + max[0]) / 2.0,
        (min[1] + max[1]) / 2.0,
        (min[2] + max[2]) / 2.0,
    ];
    let lift = dot(sub(centre, point), back);
    let on_plane = [
        centre[0] - back[0] * lift,
        centre[1] - back[1] * lift,
        centre[2] - back[2] * lift,
    ];
    let (mut hw, mut hh) = (0.0f64, 0.0f64);
    for c in corners {
        let rel = sub(*c, on_plane);
        hw = hw.max(dot(rel, right).abs());
        hh = hh.max(dot(rel, up).abs());
    }
    let pad = hw.max(hh) * 0.01 + 0.01;
    let near = front.max(0.0) + pad;
    Ok(SectionFrame {
        position: [
            on_plane[0] + back[0] * near,
            on_plane[1] + back[1] * near,
            on_plane[2] + back[2] * near,
        ],
        right,
        up,
        back,
        half_width: hw,
        half_height: hh,
        near,
        far: near + behind + pad,
        depth: behind,
    })
}

/// A world matrix from camera axes and a position.
pub(crate) fn axes_matrix<'py>(
    py: Python<'py>,
    right: V3,
    up: V3,
    back: V3,
    pos: V3,
) -> PyResult<Obj<'py>> {
    let rows = vec![
        vec![right[0], up[0], back[0], pos[0]],
        vec![right[1], up[1], back[1], pos[1]],
        vec![right[2], up[2], back[2], pos[2]],
        vec![0.0, 0.0, 0.0, 1.0],
    ];
    py.import("mathutils")?.getattr("Matrix")?.call1((rows,))
}

pub(crate) fn overlay_mode_name(m: OverlayMode) -> &'static str {
    match m {
        OverlayMode::Blend => "blend",
        OverlayMode::Edges => "edges",
    }
}

/// Width and height of a PNG or JPEG from its first bytes, so a giant photo
/// is refused before Blender decodes it. None for other formats.
pub(crate) fn sniff_dimensions(head: &[u8]) -> Option<(i64, i64)> {
    let be32 = |b: &[u8]| i64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    if head.len() >= 24 && head.starts_with(b"\x89PNG\r\n\x1a\n") && &head[12..16] == b"IHDR" {
        return Some((be32(&head[16..20]), be32(&head[20..24])));
    }
    if head.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2;
        while i + 9 < head.len() {
            if head[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = head[i + 1];
            if marker == 0xFF {
                i += 1;
                continue;
            }
            // Start-of-frame markers carry the size; C4, C8 and CC do not.
            if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                let h = i64::from(u16::from_be_bytes([head[i + 5], head[i + 6]]));
                let w = i64::from(u16::from_be_bytes([head[i + 7], head[i + 8]]));
                return Some((w, h));
            }
            let len = usize::from(u16::from_be_bytes([head[i + 2], head[i + 3]]));
            i += 2 + len.max(2);
        }
    }
    None
}

/// Refuses an overlay photo too big to load or scale safely.
pub(crate) fn check_overlay_size(path: &str, bytes: u64, w: i64, h: i64) -> Result<(), String> {
    if bytes > OVERLAY_MAX_BYTES {
        return Err(format!(
            "{path} is {} MB: overlay photos are limited to {} MB",
            bytes >> 20,
            OVERLAY_MAX_BYTES >> 20
        ));
    }
    if w > 0 && h > 0 && w.saturating_mul(h) > OVERLAY_MAX_PIXELS {
        return Err(format!(
            "{path} is {w}x{h}: overlay photos are limited to {} megapixels",
            OVERLAY_MAX_PIXELS / 1_000_000
        ));
    }
    Ok(())
}

/// The overlay photo as PNG bytes (at most OVERLAY_SIDE on its longer
/// side) and its original size. Loads it into a temporary datablock that
/// is removed again; shows it as stored, not through the film look.
pub(crate) fn overlay_photo<'py>(
    py: Python<'py>,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
    path: &str,
    png: &std::path::Path,
) -> Result<(Vec<u8>, [i64; 2]), OpErr> {
    let meta = std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .ok_or_else(|| invalid(format!("overlay file not found: {path}")))?;
    let mut head = Vec::new();
    {
        use std::io::Read;
        let file =
            std::fs::File::open(path).map_err(|e| invalid(format!("cannot read {path}: {e}")))?;
        let _ = file.take(1 << 16).read_to_end(&mut head);
    }
    let (sw, sh) = sniff_dimensions(&head).unwrap_or((0, 0));
    check_overlay_size(path, meta.len(), sw, sh).map_err(invalid)?;
    let images = bpy(py)?.path("data.images")?;
    let img = images
        .call_method(
            "load",
            (path,),
            Some(&kwargs!(py, "check_existing" => false)),
        )
        .map_err(|e| invalid(format!("cannot load {path}: {}", describe(py, &e))))?;
    let result = (|| -> Result<(Vec<u8>, [i64; 2]), OpErr> {
        let size: Vec<i64> = img.g("size")?.extract()?;
        let (w, h) = (
            size.first().copied().unwrap_or(0),
            size.get(1).copied().unwrap_or(0),
        );
        if w <= 0 || h <= 0 {
            return Err(invalid(format!("{path} has no pixels Blender can read")));
        }
        check_overlay_size(path, meta.len(), w, h).map_err(invalid)?;
        let longest = w.max(h);
        if longest > OVERLAY_SIDE {
            let k = OVERLAY_SIDE as f64 / longest as f64;
            img.call_method1(
                "scale",
                (
                    ((w as f64 * k).round() as i64).max(1),
                    ((h as f64 * k).round() as i64).max(1),
                ),
            )?;
        }
        let view = scene.g("view_settings")?;
        saved.try_set(&view, "view_transform", "Standard");
        saved.try_set(&view, "look", "None");
        saved.try_set(&view, "exposure", 0.0);
        saved.try_set(&view, "gamma", 1.0);
        let png_s = png.to_string_lossy().replace('\\', "/");
        img.call_method("save_render", (), Some(&kwargs!(py, "filepath" => &png_s)))
            .map_err(|e| {
                invalid(format!(
                    "cannot convert {path} for the overlay: {}",
                    describe(py, &e)
                ))
            })?;
        let bytes = std::fs::read(png)
            .map_err(|e| invalid(format!("Blender did not write the overlay ({e})")))?;
        let _ = std::fs::remove_file(png);
        Ok((bytes, [w, h]))
    })();
    let _ = images.call_method1("remove", (&img,));
    result
}

/// Overlay facts for the structured result, and a warning when the photo
/// and the frame do not have the same shape.
pub(crate) fn overlay_report(
    a: &LookArgs,
    photo: [i64; 2],
    frame: [i64; 2],
) -> (Value, Option<String>) {
    let mode = a.overlay_mode.unwrap_or_default();
    let opacity = a.overlay_opacity.unwrap_or(match mode {
        OverlayMode::Blend => 0.5,
        OverlayMode::Edges => 0.9,
    });
    let photo_aspect = photo[0] as f64 / photo[1].max(1) as f64;
    let frame_aspect = frame[0] as f64 / frame[1].max(1) as f64;
    let off = (photo_aspect / frame_aspect - 1.0).abs();
    let mismatch = off > ASPECT_TOLERANCE;
    let warning = mismatch.then(|| {
        format!(
            "WARNING: the photo is {}x{} (aspect {:.4}) but the frame is {}x{} (aspect {:.4}), {:.1}% apart; the photo was stretched to the frame. Set the scene resolution to the photo's aspect before matching the camera.",
            photo[0],
            photo[1],
            photo_aspect,
            frame[0],
            frame[1],
            frame_aspect,
            off * 100.0
        )
    });
    let r4 = |v: f64| (v * 1e4).round() / 1e4;
    (
        json!({
            "path": a.overlay,
            "mode": overlay_mode_name(mode),
            "opacity": opacity,
            "photo_size": photo,
            "frame_size": frame,
            "photo_aspect": r4(photo_aspect),
            "frame_aspect": r4(frame_aspect),
            "aspect_mismatch": mismatch,
        }),
        warning,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube(min: V3, max: V3) -> Vec<V3> {
        let mut out = Vec::new();
        for x in [min[0], max[0]] {
            for y in [min[1], max[1]] {
                for z in [min[2], max[2]] {
                    out.push([x, y, z]);
                }
            }
        }
        out
    }

    #[test]
    fn a_plan_cut_looks_down_from_the_plane() {
        // A 10 x 6 x 3 m room cut at 1.2 m: a floor plan.
        let room = cube([0.0, 0.0, 0.0], [10.0, 6.0, 3.0]);
        let f = section_frame(&room, [5.0, 3.0, 1.2], [0.0, 0.0, 2.0]).unwrap();
        assert_eq!(f.back, [0.0, 0.0, 1.0]);
        assert!((f.half_width - 5.0).abs() < 1e-9 && (f.half_height - 3.0).abs() < 1e-9);
        // The near clip lands exactly on the plane.
        assert!((f.position[2] - f.near - 1.2).abs() < 1e-9);
        assert!((f.depth - 1.2).abs() < 1e-9);
        assert!(f.far > f.near + f.depth);
        assert!((f.position[0] - 5.0).abs() < 1e-9 && (f.position[1] - 3.0).abs() < 1e-9);
        // Looking straight down, +Y is up in the picture.
        assert_eq!(f.up, [0.0, 1.0, 0.0]);
    }

    #[test]
    fn a_front_section_keeps_z_up() {
        let room = cube([0.0, 0.0, 0.0], [10.0, 6.0, 3.0]);
        let f = section_frame(&room, [5.0, 2.0, 0.0], [0.0, -1.0, 0.0]).unwrap();
        assert!((f.up[2] - 1.0).abs() < 1e-9);
        assert!((f.right[0] - 1.0).abs() < 1e-9, "x runs to the right");
        assert!((f.depth - 4.0).abs() < 1e-9);
        assert!((f.position[1] - (2.0 - f.near)).abs() < 1e-9);
    }

    #[test]
    fn a_plane_with_nothing_behind_it_is_refused() {
        let room = cube([0.0, 0.0, 0.0], [10.0, 6.0, 3.0]);
        let e = section_frame(&room, [0.0, 0.0, -1.0], [0.0, 0.0, 1.0]).unwrap_err();
        assert!(e.contains("flip the normal"));
        assert!(section_frame(&room, [0.0; 3], [0.0; 3]).is_err());
        assert!(section_frame(&[], [0.0; 3], [0.0, 0.0, 1.0]).is_err());
    }

    #[test]
    fn overlay_aspect_mismatch_is_warned() {
        let a = LookArgs {
            overlay: Some("photo.jpg".into()),
            ..Default::default()
        };
        let (data, warning) = overlay_report(&a, [6000, 4000], [1500, 1000]);
        assert!(warning.is_none());
        assert_eq!(data["mode"], "blend");
        assert_eq!(data["opacity"], 0.5);
        assert_eq!(data["aspect_mismatch"], false);
        let (data, warning) = overlay_report(&a, [6000, 4000], [1920, 1080]);
        assert!(warning.unwrap().contains("stretched"));
        assert_eq!(data["aspect_mismatch"], true);
    }

    #[test]
    fn pose_and_section_imply_their_view() {
        let pose = LookArgs {
            pose: Some(LookPose {
                eye: [0.0, -5.0, 1.6],
                target: [0.0, 0.0, 1.0],
                lens: None,
            }),
            ..Default::default()
        };
        assert_eq!(effective_view(&pose).ok(), Some(LookView::Pose));
        assert_eq!(pose_lens(pose.pose.as_ref().unwrap()).ok(), Some(35.0));
        let wrong = LookArgs {
            view: LookView::Frames,
            ..pose.clone()
        };
        assert!(effective_view(&wrong).is_err());
        let bare = LookArgs {
            view: LookView::Section,
            ..Default::default()
        };
        assert!(effective_view(&bare).is_err());
        let stats = LookArgs {
            view: LookView::Camera,
            stats: true,
            ..Default::default()
        };
        assert!(effective_view(&stats).is_err());
        let opacity = LookArgs {
            view: LookView::Camera,
            overlay_opacity: Some(0.3),
            ..Default::default()
        };
        assert!(effective_view(&opacity).is_err());
        let same = LookPose {
            eye: [1.0; 3],
            target: [1.0; 3],
            lens: None,
        };
        assert!(pose_lens(&same).is_err());
        let far = LookPose {
            eye: [0.0, 0.0, 1e308],
            target: [0.0; 3],
            lens: None,
        };
        assert!(pose_lens(&far).is_err());
        let corners = [[-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]];
        assert!(section_frame(&corners, [0.0, 0.0, 1e308], [0.0, 0.0, 1.0]).is_err());
        assert!(section_frame(&corners, [0.0; 3], [0.0, 0.0, 1e308]).is_err());
        assert!(section_frame(&corners, [0.0; 3], [0.0; 3]).is_err());
    }

    #[test]
    fn giant_overlay_photos_are_refused() {
        assert!(check_overlay_size("p.jpg", 5 << 20, 6000, 4000).is_ok());
        assert!(check_overlay_size("p.jpg", 5 << 20, 0, 0).is_ok());
        assert!(
            check_overlay_size("p.jpg", 300 << 20, 100, 100)
                .unwrap_err()
                .contains("MB")
        );
        let e = check_overlay_size("p.jpg", 1 << 20, 20_000, 20_000).unwrap_err();
        assert!(e.contains("megapixels"), "{e}");
        assert!(check_overlay_size("p.jpg", 1, i64::MAX, i64::MAX).is_err());
    }

    #[test]
    fn photo_sizes_are_read_from_the_header() {
        // PNG: signature, IHDR length and tag, then width and height.
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&6000u32.to_be_bytes());
        png.extend_from_slice(&4000u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]);
        assert_eq!(sniff_dimensions(&png), Some((6000, 4000)));
        // JPEG: an APP0 segment, then a baseline frame header (height, width).
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpeg.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 8]);
        jpeg.extend_from_slice(&3000u16.to_be_bytes());
        jpeg.extend_from_slice(&5000u16.to_be_bytes());
        jpeg.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        assert_eq!(sniff_dimensions(&jpeg), Some((5000, 3000)));
        assert_eq!(sniff_dimensions(b"plain text"), None);
        assert_eq!(sniff_dimensions(&jpeg[..8]), None);
        assert_eq!(sniff_dimensions(&[]), None);
    }
}
