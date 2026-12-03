//! Final renders: a still or an animation, with progress and cancellation
//! between frames.

use crate::error::{OpResult, invalid};
use crate::px::{Obj, Px, Saved, bpy};
use crate::transport::Job;
use crate::{ctx, kwargs, lookup, runtime};
use bmcp_proto::{Blob, RenderArgs, Reply};
use pyo3::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static SERIAL: AtomicU64 = AtomicU64::new(0);

pub fn run(py: Python<'_>, job: &Job, a: &RenderArgs) -> OpResult {
    let bpy = bpy(py)?;
    let scene = bpy.path("context.scene")?;
    let frame0 = scene.i("frame_current")?;
    let mut saved = Saved::default();
    let ov = ctx::enter(py)?;
    let result = render(py, job, a, &scene, &mut saved);
    saved.restore();
    if scene.i("frame_current").unwrap_or(frame0) != frame0 {
        let _ = scene.call_method1("frame_set", (frame0,));
    }
    ov.exit();
    result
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
    if scene.g("camera")?.is_none() {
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
    let own_output = a.output.is_none();
    if own_output {
        let image = render.g("image_settings")?;
        saved.try_set(&image, "media_type", "IMAGE");
        saved.set(&image, "file_format", "PNG")?;
    }
    saved.set(&render, "use_file_extension", true)?;
    let op = bpy.path("ops.render.render")?;
    let started = Instant::now();
    let (w, h) = (
        render.i("resolution_x")? * render.i("resolution_percentage")? / 100,
        render.i("resolution_y")? * render.i("resolution_percentage")? / 100,
    );

    let mut text;
    if let Some([start, end, step]) = a.frames {
        let step = step.max(1);
        let frames: Vec<i32> = (start..=end).step_by(step as usize).collect();
        if frames.is_empty() {
            return Err(invalid("frames: end is before start"));
        }
        let prefix = a
            .output
            .clone()
            .unwrap_or_else(|| temp("anim").trim_end_matches(".png").to_string() + "_");
        let mut done = 0;
        for (i, f) in frames.iter().enumerate() {
            if runtime::cancelled() {
                break;
            }
            scene.call_method1("frame_set", (*f,))?;
            saved.set(&render, "filepath", format!("{prefix}{f:04}"))?;
            op.call((), Some(&kwargs!(py, "write_still" => true)))?;
            done += 1;
            job.conn.progress(
                job.id,
                (i + 1) as f32 / frames.len() as f32,
                format!("frame {f} ({}/{})", i + 1, frames.len()),
            );
        }
        text = format!(
            "Rendered {done} of {} frames at {w}x{h} with {engine} in {:.1} s to {prefix}####.",
            frames.len(),
            started.elapsed().as_secs_f64()
        );
        if done < frames.len() {
            text.push_str(" Cancelled before finishing.");
        }
    } else {
        let path = a.output.clone().unwrap_or_else(|| temp("render"));
        saved.set(&render, "filepath", &path)?;
        op.call((), Some(&kwargs!(py, "write_still" => true)))?;
        // Blender appends the extension when the path has none: report the file that exists.
        let written = [
            path.clone(),
            format!("{path}.png"),
            format!("{path}.jpg"),
            format!("{path}.exr"),
        ]
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())
        .unwrap_or(path);
        text = format!(
            "Rendered frame {} at {w}x{h} with {engine} in {:.1} s. Saved to {written}.",
            scene.i("frame_current")?,
            started.elapsed().as_secs_f64()
        );
    }

    let mut blobs = Vec::new();
    if a.preview_size != Some(0) {
        // Save a PNG copy of the result whatever the scene's output format is.
        let preview = temp("preview");
        let saved_ok = bpy
            .path("data.images")?
            .call_method1("get", ("Render Result",))
            .and_then(|img| {
                img.call_method(
                    "save_render",
                    (),
                    Some(&kwargs!(py, "filepath" => &preview)),
                )
            })
            .is_ok();
        if saved_ok {
            if let Ok(bytes) = std::fs::read(&preview) {
                blobs.push(Blob {
                    name: "render".into(),
                    mime: "image/png".into(),
                    bytes,
                });
            }
            let _ = std::fs::remove_file(&preview);
        }
    }
    Ok(Reply {
        text,
        data: None,
        blobs,
    })
}
