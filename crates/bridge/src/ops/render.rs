//! Final renders: a still or an animation, with progress and cancellation
//! between frames.

use crate::error::{OpResult, describe, invalid};
use crate::px::{Obj, Px, Saved, bpy};
use crate::transport::Job;
use crate::{ctx, kwargs, lookup, runtime};
use bmcp_proto::{Blob, RenderArgs, Reply};
use pyo3::prelude::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

static SERIAL: AtomicU64 = AtomicU64::new(0);

pub fn run(py: Python<'_>, job: &Job, a: &RenderArgs) -> OpResult {
    match a.action {
        bmcp_proto::RenderAction::Run => {}
        bmcp_proto::RenderAction::Settings => return super::render_cfg::settings(py, a),
        bmcp_proto::RenderAction::Configure => return super::render_cfg::configure(py, a),
        _ => {
            return Err(invalid(
                "render start, status, cancel and image are handled by the MCP server; the bridge runs blocking renders, settings and configure",
            ));
        }
    }
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let frame0 = scene.i("frame_current")?;
    let subframe0 = scene.f("frame_subframe")?;
    let frame_kwargs = kwargs!(py, "subframe" => subframe0);
    let mut saved = Saved::default();
    let ov = ctx::enter(py)?;
    let result = render(py, job, a, &scene, &mut saved);
    saved.restore();
    if scene.i("frame_current").unwrap_or(frame0) != frame0
        || scene.f("frame_subframe").unwrap_or(subframe0) != subframe0
    {
        let _ = scene.call_method("frame_set", (frame0,), Some(&frame_kwargs));
    }
    ov.exit();
    result
}

fn set_png<'py>(render: &Obj<'py>, saved: &mut Saved<'py>) -> PyResult<()> {
    let image = render.g("image_settings")?;
    if image.string("file_format")? == "PNG" {
        return Ok(());
    }
    // The format setter can change these properties. Restore them after
    // restoring the original media type and format.
    for attr in ["color_mode", "color_depth", "views_format"] {
        saved.remember(&image, attr)?;
    }
    if let Ok(colorspace) = image.g("linear_colorspace_settings") {
        saved.remember(&colorspace, "name")?;
    }
    saved.remember(&image, "file_format")?;
    if image.hasattr("media_type")? {
        saved.set(&image, "media_type", "IMAGE")?;
    }
    image.setattr("file_format", "PNG")
}

fn still_output_path(bpy: &Obj<'_>, render: &Obj<'_>, path: &str) -> PyResult<Option<PathBuf>> {
    // Blender may expand templates or generate a different file for each
    // view. Only report an exact path when we can resolve it.
    if render.b("use_multiview")? || path.contains(['{', '}']) || path.ends_with(['/', '\\']) {
        return Ok(None);
    }
    let absolute: String = bpy.path("path.abspath")?.call1((path,))?.extract()?;
    let expected = render.string("file_extension")?;
    let extension = Path::new(&absolute)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()));
    let resolved = match extension.as_deref() {
        Some(ext)
            if ext.eq_ignore_ascii_case(&expected)
                || matches!(
                    (expected.as_str(), ext),
                    (".jpg", ".jpeg") | (".tif", ".tiff")
                ) =>
        {
            PathBuf::from(absolute)
        }
        Some(ext) if bpy.path("path.extensions_image")?.contains(ext)? => {
            Path::new(&absolute).with_extension(expected.trim_start_matches('.'))
        }
        _ => PathBuf::from(format!("{absolute}{expected}")),
    };
    Ok(std::path::absolute(resolved).ok())
}

fn file_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    Some((meta.len(), meta.modified().ok()?))
}

fn preview<'py>(
    bpy: &Obj<'py>,
    scene: &Obj<'py>,
    render: &Obj<'py>,
    path: &str,
) -> Result<Blob, String> {
    let py = bpy.py();
    let mut saved = Saved::default();
    let written = (|| {
        set_png(render, &mut saved)?;
        bpy.path("data.images")?
            .call_method1("get", ("Render Result",))?
            .call_method(
                "save_render",
                (),
                Some(&kwargs!(py, "filepath" => path, "scene" => scene)),
            )
    })();
    saved.restore();
    let bytes = written.map_err(|e| describe(py, &e)).and_then(|_| {
        std::fs::read(path).map_err(|e| format!("could not read the PNG preview ({e})"))
    });
    let _ = std::fs::remove_file(path);
    Ok(Blob {
        name: "render".into(),
        mime: "image/png".into(),
        bytes: bytes?,
    })
}

fn render<'py>(
    py: Python<'py>,
    job: &Job,
    a: &RenderArgs,
    scene: &Obj<'py>,
    saved: &mut Saved<'py>,
) -> OpResult {
    let bpy = bpy(py)?;
    let render = scene.g("render")?;
    if let Some(engine) = &a.engine {
        saved
            .set(&render, "engine", engine.to_uppercase())
            .map_err(|_| {
                invalid(format!(
                    "unknown render engine '{engine}' (CYCLES, BLENDER_EEVEE, BLENDER_WORKBENCH)"
                ))
            })?;
    }
    let engine = render.string("engine")?;
    if let Some(samples) = a.samples {
        if engine == "CYCLES" {
            saved.set(&scene.g("cycles")?, "samples", samples)?;
        } else if let Ok(eevee) = scene.g("eevee") {
            saved.try_set(&eevee, "taa_render_samples", samples);
        }
    }
    if let Some([w, h]) = a.resolution {
        saved.set(&render, "resolution_x", w.max(4))?;
        saved.set(&render, "resolution_y", h.max(4))?;
        saved.set(&render, "resolution_percentage", 100)?;
    }
    if let Some(cam) = &a.camera {
        let cam = lookup::object(py, cam)?;
        if cam.string("type")? != "CAMERA" {
            return Err(invalid(format!(
                "'{}' is not a camera",
                cam.string("name")?
            )));
        }
        saved.set(scene, "camera", cam)?;
    }
    let camera = scene.g("camera")?;
    if camera.is_none() {
        return Err(invalid("the scene has no camera to render from"));
    }
    if let Some(f) = a.frame {
        scene.call_method1("frame_set", (f,))?;
    }

    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let temp = |tag: &str| {
        std::env::temp_dir()
            .join(format!("bmcp_{tag}_{}_{serial}.png", std::process::id()))
            .to_string_lossy()
            .replace('\\', "/")
    };
    if a.output.is_none() {
        set_png(&render, saved)?;
    }
    saved.set(&render, "use_file_extension", true)?;
    let op = bpy.path("ops.render.render")?;
    let started = Instant::now();
    let (w, h) = (
        render.i("resolution_x")? * render.i("resolution_percentage")? / 100,
        render.i("resolution_y")? * render.i("resolution_percentage")? / 100,
    );

    let region = if render.b("use_border")? {
        Some(json!({
            "min": [render.f("border_min_x")?, render.f("border_min_y")?],
            "max": [render.f("border_max_x")?, render.f("border_max_y")?],
            "origin": "bottom_left",
            "units": "normalized",
            "crop_to_region": render.b("use_crop_to_border")?,
        }))
    } else {
        None
    };
    let mut data = json!({
        "engine": engine,
        "camera": camera.string("name")?,
        "canvas_size": [w, h],
        "region": region,
        "file_format": render.path("image_settings.file_format")?.extract::<String>()?,
    });
    let mut text;
    let mut last_frame = None;
    if let Some([start, end, step]) = a.frames {
        let step = step.max(1);
        if end < start {
            return Err(invalid("frames: end is before start"));
        }
        let count = (i64::from(end) - i64::from(start)) / i64::from(step) + 1;
        let prefix = a
            .output
            .clone()
            .unwrap_or_else(|| temp("anim").trim_end_matches(".png").to_string() + "_");
        saved.set(&render, "filepath", &prefix)?;
        let mut done = 0;
        for f in (start..=end).step_by(step as usize) {
            if runtime::cancelled() {
                break;
            }
            scene.call_method1("frame_set", (f,))?;
            render.setattr("filepath", format!("{prefix}{f:04}"))?;
            if !op
                .call((), Some(&kwargs!(py, "write_still" => true)))?
                .contains("FINISHED")?
            {
                break;
            }
            done += 1;
            last_frame = Some(f);
            job.conn.progress(
                job.id,
                done as f32 / count as f32,
                format!("frame {f} ({done}/{count})"),
            );
        }
        text = format!(
            "Rendered {done} of {count} frames with a {w}x{h} canvas using {engine} in {:.1} s to {prefix}####.",
            started.elapsed().as_secs_f64()
        );
        if done < count {
            text.push_str(" Rendering stopped before all frames finished.");
        }
        data["frames_requested"] = json!(count);
        data["frames_rendered"] = json!(done);
        data["output_prefix"] = json!(prefix);
    } else {
        let path = a.output.clone().unwrap_or_else(|| temp("render"));
        saved.set(&render, "filepath", &path)?;
        let expected = still_output_path(&bpy, &render, &path)?;
        let before = expected.as_deref().and_then(file_stamp);
        let frame = scene.g("frame_current")?.extract::<i32>()?;
        if !op
            .call((), Some(&kwargs!(py, "write_still" => true)))?
            .contains("FINISHED")?
        {
            return Err(invalid("Blender did not finish rendering the frame"));
        }
        last_frame = Some(frame);
        text = format!(
            "Rendered frame {frame} with a {w}x{h} canvas using {engine} in {:.1} s.",
            started.elapsed().as_secs_f64()
        );
        data["requested_output"] = json!(path);
        data["output"] = match expected
            .as_deref()
            .and_then(|path| file_stamp(path).map(|stamp| (path, stamp)))
        {
            Some((path, after)) if Some(after) != before => {
                let written = path.display().to_string();
                text.push_str(&format!(" Saved to {written}."));
                json!({"path": written, "size_bytes": after.0})
            }
            _ => {
                text.push_str(&format!(" Could not confirm a new output file for {path}."));
                serde_json::Value::Null
            }
        };
    }

    data["last_frame"] = json!(last_frame);
    data["elapsed_s"] = json!(started.elapsed().as_secs_f64());
    let mut blobs = Vec::new();
    if a.preview_size != Some(0) && last_frame.is_some() && !runtime::cancelled() {
        match preview(&bpy, scene, &render, &temp("preview")) {
            Ok(blob) => blobs.push(blob),
            Err(error) => text.push_str(&format!(" Preview unavailable: {error}.")),
        }
    }
    Ok(Reply {
        text,
        data: Some(data),
        blobs,
    })
}
