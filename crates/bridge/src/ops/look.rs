//! Visual feedback: renders the scene from one or more viewpoints so the
//! model can check its own work. Works with or without a window.

use crate::error::{OpResult, invalid};
use crate::px::{Obj, Px, Saved, bpy, num};
use crate::{ctx, kwargs, lookup, runtime};
use bmcp_proto::{Blob, LookArgs, LookView, Reply, Shading};
use pyo3::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) type V3 = [f64; 3];
static SERIAL: AtomicU64 = AtomicU64::new(0);

pub(crate) fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
pub(crate) fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
pub(crate) fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
pub(crate) fn norm(a: V3) -> V3 {
    let l = dot(a, a).sqrt().max(1e-12);
    [a[0] / l, a[1] / l, a[2] / l]
}

/// Direction from the subject towards the camera for a named view.
pub(crate) fn angle_dir(name: &str) -> Option<V3> {
    Some(match name {
        "front" => [0.0, -1.0, 0.0],
        "back" => [0.0, 1.0, 0.0],
        "right" => [1.0, 0.0, 0.0],
        "left" => [-1.0, 0.0, 0.0],
        "top" => [0.0, 0.0, 1.0],
        "bottom" => [0.0, 0.0, -1.0],
        "iso" => norm([1.0, -1.0, 0.75]),
        "iso_back" => norm([-1.0, 1.0, 0.75]),
        _ => return None,
    })
}

pub struct Bounds {
    pub corners: Vec<V3>,
    pub min: V3,
    pub max: V3,
}

impl Bounds {
    pub fn center(&self) -> V3 {
        [
            (self.min[0] + self.max[0]) / 2.0,
            (self.min[1] + self.max[1]) / 2.0,
            (self.min[2] + self.max[2]) / 2.0,
        ]
    }
    pub fn size(&self) -> V3 {
        sub(self.max, self.min)
    }
}

/// World-space bounds of objects with modifiers applied.
pub fn bounds(py: Python<'_>, objects: &[Obj<'_>]) -> PyResult<Option<Bounds>> {
    let depsgraph = bpy(py)?
        .path("context")?
        .call_method0("evaluated_depsgraph_get")?;
    let mut corners = Vec::new();
    for o in objects {
        let ev = o.call_method1("evaluated_get", (&depsgraph,))?;
        let m: Vec<Vec<f64>> = ev.g("matrix_world")?.extract()?;
        let bb: Vec<Vec<f64>> = ev.g("bound_box")?.extract()?;
        for c in bb {
            corners.push([
                m[0][0] * c[0] + m[0][1] * c[1] + m[0][2] * c[2] + m[0][3],
                m[1][0] * c[0] + m[1][1] * c[1] + m[1][2] * c[2] + m[1][3],
                m[2][0] * c[0] + m[2][1] * c[1] + m[2][2] * c[2] + m[2][3],
            ]);
        }
    }
    if corners.is_empty() {
        return Ok(None);
    }
    let mut min = [f64::MAX; 3];
    let mut max = [f64::MIN; 3];
    for c in &corners {
        for i in 0..3 {
            min[i] = min[i].min(c[i]);
            max[i] = max[i].max(c[i]);
        }
    }
    Ok(Some(Bounds { corners, min, max }))
}

pub fn pick_targets<'py>(
    py: Python<'py>,
    names: &[String],
) -> Result<Vec<Obj<'py>>, crate::error::OpErr> {
    if !names.is_empty() {
        return lookup::objects(py, names);
    }
    let mut out = Vec::new();
    for o in bpy(py)?.path("context.scene.objects")?.each()? {
        let kind = o.string("type")?;
        if matches!(
            kind.as_str(),
            "CAMERA" | "LIGHT" | "SPEAKER" | "LIGHT_PROBE"
        ) {
            continue;
        }
        // What the stage tool adds is scenery, not the subject.
        if o.string("name")?.starts_with("Stage_") {
            continue;
        }
        if o.call_method0("visible_get")
            .and_then(|v| v.is_truthy())
            .unwrap_or(true)
        {
            out.push(o);
        }
    }
    Ok(out)
}

struct TempCamera<'py> {
    object: Obj<'py>,
    data: Obj<'py>,
}

impl<'py> TempCamera<'py> {
    fn new(py: Python<'py>, scene: &Obj<'py>) -> PyResult<Self> {
        let d = bpy(py)?.g("data")?;
        let data = d.g("cameras")?.call_method1("new", ("_bmcp_look",))?;
        let object = d.g("objects")?.call_method1("new", ("_bmcp_look", &data))?;
        scene
            .path("collection.objects")?
            .call_method1("link", (&object,))?;
        Ok(Self { object, data })
    }

    /// Orthographic camera looking at the bounds from direction dir.
    fn aim(&self, b: &Bounds, dir: V3) -> PyResult<()> {
        let py = self.object.py();
        let up_hint = if dir[2].abs() > 0.99 {
            [0.0, 1.0, 0.0]
        } else {
            [0.0, 0.0, 1.0]
        };
        let right = norm(cross(up_hint, dir));
        let up = cross(dir, right);
        let center = b.center();
        let (mut w, mut h, mut depth) = (0.0f64, 0.0f64, 0.0f64);
        for c in &b.corners {
            let rel = sub(*c, center);
            w = w.max(dot(rel, right).abs());
            h = h.max(dot(rel, up).abs());
            depth = depth.max(dot(rel, dir).abs());
        }
        let extent = (w.max(h) * 2.0).max(1e-4);
        let dist = depth + extent + 1.0;
        let pos = [
            center[0] + dir[0] * dist,
            center[1] + dir[1] * dist,
            center[2] + dir[2] * dist,
        ];
        // Camera looks down its local -Z, so local Z points back along dir.
        let rows = vec![
            vec![right[0], up[0], dir[0], pos[0]],
            vec![right[1], up[1], dir[1], pos[1]],
            vec![right[2], up[2], dir[2], pos[2]],
            vec![0.0, 0.0, 0.0, 1.0],
        ];
        let matrix = py.import("mathutils")?.getattr("Matrix")?.call1((rows,))?;
        self.object.setattr("matrix_world", matrix)?;
        self.data.setattr("type", "ORTHO")?;
        self.data.setattr("ortho_scale", extent * 1.12)?;
        self.data
            .setattr("clip_start", (dist - depth - extent * 0.5).max(0.001))?;
        self.data.setattr("clip_end", dist + depth + extent)?;
        Ok(())
    }

    fn remove(self) {
        let py = self.object.py();
        let _ = bpy(py).and_then(|b| {
            let d = b.g("data")?;
            d.g("objects")?.call_method1("remove", (&self.object,))?;
            d.g("cameras")?.call_method1("remove", (&self.data,))
        });
    }
}

pub(crate) fn eevee_id(render: &Obj<'_>) -> &'static str {
    // The engine id changed between releases: use whichever this build accepts.
    let ids: Vec<String> = render
        .path("bl_rna.properties")
        .and_then(|p| p.get_item("engine"))
        .and_then(|e| e.g("enum_items"))
        .and_then(|i| i.each())
        .map(|items| {
            items
                .iter()
                .filter_map(|i| i.string("identifier").ok())
                .collect()
        })
        .unwrap_or_default();
    if ids.iter().any(|i| i == "BLENDER_EEVEE_NEXT") && !ids.iter().any(|i| i == "BLENDER_EEVEE") {
        "BLENDER_EEVEE_NEXT"
    } else {
        "BLENDER_EEVEE"
    }
}

pub fn run(py: Python<'_>, a: &LookArgs) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let mut saved = Saved::default();
    let mut camera: Option<TempCamera<'_>> = None;
    let mut wires: Vec<Obj<'_>> = Vec::new();
    let frame0 = scene.i("frame_current")?;
    let ov = ctx::enter(py)?;
    let result = shoot(py, a, &scene, &mut saved, &mut camera, &mut wires);
    saved.restore();
    for o in wires {
        let _ = o.g("modifiers").and_then(|m| {
            let w = m.call_method1("get", (WIRE,))?;
            if w.is_none() {
                Ok(w)
            } else {
                m.call_method1("remove", (w,))
            }
        });
    }
    if let Some(cam) = camera {
        cam.remove();
    }
    if scene.i("frame_current").unwrap_or(frame0) != frame0 {
        let _ = scene.call_method1("frame_set", (frame0,));
    }
    ov.exit();
    result
}

const WIRE: &str = "_bmcp_wire";

/// Shows topology by turning every edge into a thin strut for the duration
/// of the capture (the render engines have no wireframe mode of their own).
fn add_wires<'py>(scene: &Obj<'py>, extent: f64, wires: &mut Vec<Obj<'py>>) -> PyResult<usize> {
    let mut skipped = 0;
    for o in scene.g("objects")?.each()? {
        if o.string("type")? != "MESH" || o.b("hide_render")? {
            continue;
        }
        if o.path("data.polygons")?.len()? > 400_000 {
            skipped += 1;
            continue;
        }
        let scale: Vec<f64> = o.g("scale")?.extract()?;
        let s = scale.iter().map(|v| v.abs()).fold(0.0, f64::max).max(1e-6);
        let m = o.g("modifiers")?.call_method1("new", (WIRE, "WIREFRAME"))?;
        wires.push(o.clone());
        m.setattr("thickness", extent * 0.004 / s)?;
        m.setattr("use_replace", true)?;
        m.setattr("use_boundary", true)?;
        let _ = m.setattr("use_even_offset", false);
    }
    Ok(skipped)
}

fn shoot<'py>(
    py: Python<'py>,
    a: &LookArgs,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
    camera: &mut Option<TempCamera<'py>>,
    wires: &mut Vec<Obj<'py>>,
) -> OpResult {
    let bpy = bpy(py)?;
    let background: bool = bpy.path("app.background")?.extract()?;
    let size = a.size.unwrap_or(512).clamp(128, 1536) as i64;
    let render = scene.g("render")?;
    let image = render.g("image_settings")?;
    let shading = scene.path("display.shading")?;

    saved.try_set(&image, "media_type", "IMAGE");
    // Stored images keep their alpha, so they go out as PNG. Views of the
    // scene are opaque: JPEG is what the client receives anyway, and Blender
    // writes it faster.
    let as_png = a.view == LookView::Image;
    saved.set(&image, "file_format", if as_png { "PNG" } else { "JPEG" })?;
    saved.try_set(&image, "color_mode", "RGB");
    if as_png {
        saved.try_set(&image, "compression", 15);
    } else {
        saved.try_set(&image, "quality", 92);
    }
    saved.set(&render, "resolution_percentage", 100)?;
    saved.set(&render, "use_file_extension", true)?;
    saved.try_set(&render, "film_transparent", false);
    let viewport = a.view == LookView::Viewport;
    // With a window, the solid previews are drawn by the viewport's own
    // drawing code instead of a full render: the same picture, without
    // starting the render pipeline for every view.
    let offscreen = !viewport && !background && a.shading != Shading::Rendered;
    let mut note = String::new();
    if !viewport {
        match a.shading {
            Shading::Rendered => saved.set(&render, "engine", eevee_id(&render))?,
            other => {
                saved.set(&render, "engine", "BLENDER_WORKBENCH")?;
                saved.try_set(&shading, "light", "STUDIO");
                saved.try_set(
                    &shading,
                    "color_type",
                    if other == Shading::Material {
                        "TEXTURE"
                    } else {
                        "MATERIAL"
                    },
                );
                saved.try_set(&shading, "show_xray", other == Shading::Xray);
                saved.try_set(&shading, "show_cavity", true);
                saved.try_set(&shading, "show_object_outline", true);
            }
        }
    } else if background {
        return Err(invalid(
            "view=viewport needs an interactive Blender; this instance is headless. Use angles or camera.",
        ));
    }

    let stem = std::env::temp_dir().join(format!(
        "bmcp_look_{}_{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let stem_s = stem.to_string_lossy().replace('\\', "/");
    saved.set(&render, "filepath", &stem_s)?;

    if a.view == LookView::Image {
        let png = std::path::PathBuf::from(format!("{stem_s}.png"));
        return show_images(py, a, scene, saved, &png);
    }
    let shot = std::path::PathBuf::from(format!("{stem_s}.jpg"));

    let mut blobs = Vec::new();
    let mut capture = |label: &str| -> Result<(), crate::error::OpErr> {
        if viewport || offscreen {
            bpy.path("ops.render.opengl")?.call(
                (),
                Some(&kwargs!(py, "write_still" => true, "view_context" => viewport)),
            )?;
        } else {
            bpy.path("ops.render.render")?
                .call((), Some(&kwargs!(py, "write_still" => true)))?;
        }
        crate::prof::mark("draw+write");
        let bytes = std::fs::read(&shot)
            .map_err(|e| invalid(format!("Blender did not write the image ({e})")))?;
        crate::prof::mark("read");
        let _ = std::fs::remove_file(&shot);
        blobs.push(Blob {
            name: label.to_string(),
            mime: "image/jpeg".into(),
            bytes,
        });
        Ok(())
    };

    let set_square = |saved: &mut Saved<'py>| -> PyResult<()> {
        saved.set(&render, "resolution_x", size)?;
        saved.set(&render, "resolution_y", size)
    };
    let set_scene_aspect = |saved: &mut Saved<'py>| -> PyResult<()> {
        let (w, h) = (render.f("resolution_x")?, render.f("resolution_y")?);
        let k = size as f64 / w.max(h).max(1.0);
        saved.set(&render, "resolution_x", ((w * k).round() as i64).max(16))?;
        saved.set(&render, "resolution_y", ((h * k).round() as i64).max(16))
    };

    let mut summary;
    match a.view {
        LookView::Image => unreachable!("handled above"),
        LookView::Viewport => {
            set_scene_aspect(saved)?;
            capture("viewport")?;
            summary = "The user's 3D viewport.".to_string();
        }
        LookView::Camera => {
            if scene.g("camera")?.is_none() {
                return Err(invalid(
                    "the scene has no camera; add one or use view=angles",
                ));
            }
            set_scene_aspect(saved)?;
            capture("camera")?;
            summary = format!("Scene camera at frame {}.", scene.i("frame_current")?);
        }
        LookView::Angles | LookView::Frames => {
            let targets = pick_targets(py, &a.targets)?;
            if a.isolate && !a.targets.is_empty() {
                let keep: Vec<String> = targets
                    .iter()
                    .filter_map(|t| t.string("name").ok())
                    .collect();
                for o in scene.g("objects")?.each()? {
                    if !keep.contains(&o.string("name")?)
                        && !matches!(o.string("type")?.as_str(), "LIGHT" | "CAMERA")
                    {
                        saved.set(&o, "hide_render", true)?;
                        // The offscreen drawing follows the viewport's flag.
                        if offscreen {
                            saved.set(&o, "hide_viewport", true)?;
                        }
                    }
                }
            }
            let Some(b) = bounds(py, &targets)? else {
                return Err(invalid(
                    "nothing to look at: the scene has no visible objects",
                ));
            };
            let s = b.size();
            let c = b.center();
            if a.shading == Shading::Wireframe {
                let skipped = add_wires(scene, s[0].max(s[1]).max(s[2]), wires)?;
                if skipped > 0 {
                    note = format!(" {skipped} very dense mesh(es) are shown solid.");
                }
            }
            let subject = format!(
                "{} object(s), bounds {} x {} x {}, centre ({}, {}, {})",
                targets.len(),
                num(s[0]),
                num(s[1]),
                num(s[2]),
                num(c[0]),
                num(c[1]),
                num(c[2])
            );
            if a.view == LookView::Angles {
                let names: Vec<String> = if a.angles.is_empty() {
                    ["iso", "front", "right", "top"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect()
                } else {
                    a.angles.clone()
                };
                let cam = TempCamera::new(py, scene)?;
                saved.set(scene, "camera", &cam.object)?;
                set_square(saved)?;
                let cam = camera.insert(cam);
                for name in &names {
                    let Some(dir) = angle_dir(&name.to_lowercase()) else {
                        return Err(invalid(format!(
                            "unknown angle '{name}' (front, back, left, right, top, bottom, iso, iso_back)"
                        )));
                    };
                    cam.aim(&b, dir)?;
                    capture(name)?;
                    if runtime::cancelled() {
                        break;
                    }
                }
                summary = format!("Orthographic views ({}) of {subject}.", names.join(", "));
            } else {
                let frames: Vec<i64> = if a.frames.is_empty() {
                    let (s0, e0) = (scene.i("frame_start")?, scene.i("frame_end")?);
                    (0..6).map(|i| s0 + (e0 - s0) * i / 5).collect()
                } else {
                    a.frames.iter().map(|f| *f as i64).collect()
                };
                let own_camera = !scene.g("camera")?.is_none();
                if own_camera {
                    set_scene_aspect(saved)?;
                } else {
                    let cam = TempCamera::new(py, scene)?;
                    saved.set(scene, "camera", &cam.object)?;
                    set_square(saved)?;
                    *camera = Some(cam);
                }
                for f in &frames {
                    scene.call_method1("frame_set", (*f,))?;
                    if let Some(cam) = camera.as_ref() {
                        // Re-frame every time: the subject may move.
                        if let Some(b) = bounds(py, &targets)? {
                            cam.aim(&b, angle_dir("iso").unwrap())?;
                        }
                    }
                    capture(&format!("f{f}"))?;
                    if runtime::cancelled() {
                        break;
                    }
                }
                summary = format!(
                    "Frames {} through {}.",
                    frames
                        .iter()
                        .map(|f| f.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    if own_camera {
                        "the scene camera".to_string()
                    } else {
                        format!("an automatic iso camera on {subject}")
                    }
                );
            }
        }
    }
    summary.push_str(&note);
    Ok(Reply {
        text: summary,
        data: None,
        blobs,
    })
}

/// Image datablocks or files, written out as PNG tiles.
fn show_images<'py>(
    py: Python<'py>,
    a: &LookArgs,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
    png: &std::path::Path,
) -> OpResult {
    if a.targets.is_empty() {
        return Err(invalid(
            "view=image needs targets: image names or image file paths",
        ));
    }
    let images = bpy(py)?.path("data.images")?;
    // Show stored colours as they are, not through the scene's film look.
    if !a
        .targets
        .iter()
        .any(|t| t == "Render Result" || t == "Viewer Node")
    {
        let view = scene.g("view_settings")?;
        saved.try_set(&view, "view_transform", "Standard");
        saved.try_set(&view, "look", "None");
        saved.try_set(&view, "exposure", 0.0);
        saved.try_set(&view, "gamma", 1.0);
    }
    let png_s = png.to_string_lossy().replace('\\', "/");
    let mut blobs = Vec::new();
    let mut lines = Vec::new();
    for t in &a.targets {
        let mut img = images.call_method1("get", (t.as_str(),))?;
        let mut loaded = false;
        if img.is_none() {
            if !std::path::Path::new(t).is_file() {
                return Err(lookup::by_name(&images, "image", t).err().unwrap());
            }
            let n = images.len()?;
            img = images
                .call_method(
                    "load",
                    (t.as_str(),),
                    Some(&kwargs!(py, "check_existing" => true)),
                )
                .map_err(|e| {
                    invalid(format!(
                        "cannot load {t}: {}",
                        crate::error::describe(py, &e)
                    ))
                })?;
            loaded = images.len()? > n;
        }
        let name = img.string("name")?;
        let written = img
            .call_method("save_render", (), Some(&kwargs!(py, "filepath" => &png_s)))
            .map_err(|e| {
                invalid(format!(
                    "image '{name}' has no pixels to show ({})",
                    crate::error::describe(py, &e)
                ))
            })
            .and_then(|_| {
                std::fs::read(png)
                    .map_err(|e| invalid(format!("Blender did not write '{name}' ({e})")))
            });
        let size: Vec<i64> = img.g("size")?.extract().unwrap_or_default();
        let info = format!(
            "{name}: {}x{}, {} channels, {}{}",
            size.first().copied().unwrap_or(0),
            size.get(1).copied().unwrap_or(0),
            img.i("channels").unwrap_or(0),
            img.path("colorspace_settings.name")
                .and_then(|c| c.extract::<String>())
                .unwrap_or_default(),
            if img.b("is_float").unwrap_or(false) {
                ", float"
            } else {
                ""
            }
        );
        if loaded {
            let _ = images.call_method1("remove", (&img,));
        }
        let _ = std::fs::remove_file(png);
        blobs.push(Blob {
            name: name.chars().take(28).collect(),
            mime: "image/png".into(),
            bytes: written?,
        });
        lines.push(info);
    }
    Ok(Reply {
        text: lines.join("\n"),
        data: None,
        blobs,
    })
}
