//! Non-blocking background render jobs running in isolated Blender workers
//! from a checkpoint copy of the active scene, keeping the editing session free.
//!
//! A worker is a background Blender that loads the bridge module and runs
//! the same render code as action=run (`bmcp_bridge.render_job`). It prints
//! one `BMCP_EVENT {json}` line per cell state change; Blender's own render
//! log (`Sample n/N`) gives the fraction of the cell that is rendering.

use crate::sessions::find_blender;
use anyhow::{Context, bail};
use bmcp_proto::RenderArgs;
use bmcp_proto::render::sample_progress;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::oneshot;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Prefix of the worker's machine-readable lines (see the bridge's render op).
const EVENT_PREFIX: &str = "BMCP_EVENT ";

/// Environment variable with the free space (GB) `start` needs on the
/// output's file system.
pub const MIN_FREE_ENV: &str = "BMCP_MIN_FREE_GB";
pub const DEFAULT_MIN_FREE_GB: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }
}

/// One camera or viewpoint of a job.
#[derive(Debug, Clone, Default)]
pub struct Cell {
    pub camera: String,
    pub viewpoint: Option<String>,
    /// pending, running, succeeded, skipped, failed or cancelled.
    pub state: String,
    /// The planned output, replaced by the written one.
    pub output: Option<String>,
    pub bytes: Option<u64>,
    pub sha256: Option<String>,
    pub elapsed_s: Option<f64>,
    /// Fraction of the render done while running, from `Sample n/N`.
    pub fraction: f64,
    /// Pass PNGs, passes EXR and exposure variants written next to the output.
    pub files: Vec<Value>,
    /// A PNG of the beauty when the output itself is EXR or TIFF.
    pub preview: Option<String>,
    pub error: Option<String>,
}

impl Cell {
    fn finished(&self) -> bool {
        matches!(
            self.state.as_str(),
            "succeeded" | "skipped" | "failed" | "cancelled"
        )
    }

    fn to_json(&self) -> Value {
        json!({
            "camera": self.camera,
            "viewpoint": self.viewpoint,
            "state": self.state,
            "output": self.output,
            "bytes": self.bytes,
            "sha256": self.sha256,
            "elapsed_s": self.elapsed_s,
            "files": self.files,
            "error": self.error,
        })
    }
}

pub struct JobRecord {
    pub id: String,
    pub state: JobState,
    pub output: PathBuf,
    pub engine: Option<String>,
    pub samples: Option<u32>,
    pub resolution: Option<[u32; 2]>,
    pub camera: Option<String>,
    pub started: Instant,
    pub elapsed_s: Option<f64>,
    pub size_bytes: Option<u64>,
    pub exit_code: Option<i32>,
    pub log_tail: Vec<String>,
    pub cells: Vec<Cell>,
    pub output_dir: Option<String>,
    /// The worker's error message, when it reported one.
    pub error: Option<String>,
    /// The worker's final reply data (legend, light groups, ...).
    pub result: Option<Value>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl JobRecord {
    pub fn elapsed(&self) -> f64 {
        self.elapsed_s
            .unwrap_or_else(|| self.started.elapsed().as_secs_f64())
    }

    /// (finished cells, total, overall fraction).
    pub fn progress(&self) -> (usize, usize, f64) {
        let total = self.cells.len();
        let done = self.cells.iter().filter(|c| c.finished()).count();
        let running: f64 = self
            .cells
            .iter()
            .filter(|c| c.state == "running")
            .map(|c| c.fraction)
            .sum();
        let fraction = if total == 0 {
            0.0
        } else {
            ((done as f64 + running) / total as f64).min(1.0)
        };
        (done, total, fraction)
    }

    pub fn to_json(&self) -> Value {
        let (done, total, fraction) = self.progress();
        let running = self
            .cells
            .iter()
            .find(|c| c.state == "running")
            .map(|c| json!({"camera": c.camera, "fraction": round3(c.fraction)}));
        let mut v = json!({
            "job_id": self.id,
            "state": self.state.as_str(),
            "output": self.output.to_string_lossy(),
            "engine": self.engine,
            "samples": self.samples,
            "resolution": self.resolution,
            "camera": self.camera,
            "elapsed_s": (self.elapsed() * 100.0).round() / 100.0,
            "size_bytes": self.size_bytes,
            "exit_code": self.exit_code,
            "log_tail": self.log_tail,
            "cells": self.cells.iter().map(Cell::to_json).collect::<Vec<_>>(),
            "progress": {"done": done, "total": total, "fraction": round3(fraction)},
            "running": running,
            "output_dir": self.output_dir,
            "error": self.error,
        });
        if let Some(result) = &self.result {
            for key in [
                "legend",
                "light_groups",
                "passes",
                "pass_format",
                "exposures",
            ] {
                if let Some(x) = result.get(key) {
                    v[key] = x.clone();
                }
            }
        }
        v
    }

    /// Reads one line of worker output. Returns false when it is plain log.
    fn apply_line(&mut self, line: &str) -> bool {
        // Other output on the same pipe can precede an event on its line.
        if let Some(at) = line.find(EVENT_PREFIX) {
            if let Ok(event) = serde_json::from_str::<Value>(&line[at + EVENT_PREFIX.len()..]) {
                self.apply_event(&event);
            }
            return true;
        }
        if let Some((n, total)) = sample_progress(line)
            && let Some(cell) = self.cells.iter_mut().find(|c| c.state == "running")
        {
            cell.fraction = n as f64 / total as f64;
        }
        false
    }

    fn apply_event(&mut self, e: &Value) {
        match e["event"].as_str() {
            Some("cell") => {
                let index = e["index"].as_u64().map(|i| i as usize);
                let Some(cell) = index.and_then(|i| self.cells.get_mut(i)) else {
                    return;
                };
                if let Some(state) = e["state"].as_str() {
                    cell.state = state.to_string();
                }
                if let Some(o) = e["output"].as_str() {
                    cell.output = Some(o.to_string());
                }
                if let Some(b) = e["bytes"].as_u64() {
                    cell.bytes = Some(b);
                }
                if let Some(s) = e["sha256"].as_str() {
                    cell.sha256 = Some(s.to_string());
                }
                if let Some(t) = e["elapsed_s"].as_f64() {
                    cell.elapsed_s = Some(t);
                }
                if let Some(files) = e["files"].as_array() {
                    cell.files = files.clone();
                }
                if let Some(p) = e["preview"].as_str() {
                    cell.preview = Some(p.to_string());
                }
                if let Some(err) = e["error"].as_str() {
                    cell.error = Some(err.to_string());
                }
                cell.fraction = if cell.finished() { 1.0 } else { 0.0 };
            }
            Some("done") => self.result = Some(e["data"].clone()),
            Some("error") => self.error = e["message"].as_str().map(String::from),
            _ => {}
        }
    }

    /// Final states once the worker has exited.
    fn finish(&mut self, cancelled: bool, success: bool) {
        if !cancelled && !success && self.error.is_none() {
            // The worker died before reporting (crash, missing bridge, bad file).
            self.error = Some(format!(
                "the render worker exited with code {}; see log_tail",
                self.exit_code
                    .map_or_else(|| "unknown".to_string(), |c| c.to_string())
            ));
        }
        for cell in &mut self.cells {
            if !cell.finished() {
                cell.state = if cancelled { "cancelled" } else { "failed" }.into();
                if !cancelled && cell.error.is_none() {
                    cell.error = self.error.clone();
                }
            }
        }
        let all_ok = self
            .cells
            .iter()
            .all(|c| matches!(c.state.as_str(), "succeeded" | "skipped"));
        self.state = if cancelled {
            JobState::Cancelled
        } else if success && all_ok {
            JobState::Succeeded
        } else {
            JobState::Failed
        };
        if self.cells.len() == 1 {
            let cell = &self.cells[0];
            if let Some(o) = &cell.output {
                self.output = PathBuf::from(o);
            }
            // A failed or cancelled cell may leave an older file at the same path.
            self.size_bytes = matches!(cell.state.as_str(), "succeeded" | "skipped")
                .then(|| {
                    cell.bytes
                        .or_else(|| std::fs::metadata(&self.output).ok().map(|m| m.len()))
                })
                .flatten();
        }
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// `start` admission: enough free space where the outputs go.
pub fn admit(free_bytes: Option<u64>, min_gb: f64, path: &str) -> Result<(), String> {
    let Some(free) = free_bytes else {
        return Ok(());
    };
    let free_gb = free as f64 / 1e9;
    if free_gb < min_gb {
        return Err(format!(
            "Refusing to start: {free_gb:.2} GB free on the file system of {path}, below the {min_gb} GB minimum ({MIN_FREE_ENV}). Free some space or write the output elsewhere."
        ));
    }
    Ok(())
}

/// The minimum free space from the environment.
pub fn min_free_gb() -> f64 {
    std::env::var(MIN_FREE_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(DEFAULT_MIN_FREE_GB)
}

/// Deletes the checkpoint of a job that never got as far as a running worker.
struct CheckpointGuard(Option<PathBuf>);

impl Drop for CheckpointGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Default)]
pub struct RenderJobs {
    jobs: Mutex<HashMap<String, JobRecord>>,
}

impl RenderJobs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A fresh job id.
    pub fn next_id() -> String {
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        format!("render-{}-{seq}", std::process::id())
    }

    /// Starts a worker on `checkpoint`. `args` has its output resolved and
    /// `plan` is what the editing Blender planned (cells and outputs).
    pub fn start(
        self: &Arc<Self>,
        id: String,
        blender_explicit: Option<&Path>,
        factory_startup: bool,
        checkpoint: PathBuf,
        a: &RenderArgs,
        plan: &Value,
    ) -> anyhow::Result<Value> {
        let mut checkpoint_guard = CheckpointGuard(Some(checkpoint.clone()));
        let blender = find_blender(blender_explicit)?;
        let module_dir = crate::sessions::runtime_bridge_dir()?;
        let output = PathBuf::from(a.output.as_deref().unwrap_or_default());
        let output_dir = plan["output_dir"].as_str().map(String::from);
        let dir = match &output_dir {
            Some(d) => Some(PathBuf::from(d)),
            None => output
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(Path::to_path_buf),
        };
        if let Some(dir) = dir {
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let preview_dir = std::env::temp_dir().join(format!("bmcp_{id}_previews"));
        std::fs::create_dir_all(&preview_dir)?;
        let mut run = a.clone();
        run.action = bmcp_proto::RenderAction::Run;
        run.preview_size = Some(0);
        let args_lit = serde_json::to_string(&serde_json::to_string(&run)?)?;
        let dir_lit = serde_json::to_string(&module_dir.to_string_lossy())?;
        let preview_lit = serde_json::to_string(&preview_dir.to_string_lossy().replace('\\', "/"))?;
        let module = crate::sessions::BRIDGE_MODULE;
        let script = format!(
            "import sys; sys.path.insert(0, {dir_lit}); import {module}; {module}.render_job({args_lit}, {preview_lit})"
        );

        let mut cmd = tokio::process::Command::new(&blender);
        cmd.arg("--background");
        if factory_startup {
            cmd.arg("--factory-startup");
        }
        // Blender 4.2+ logs render progress (Sample n/N) only when asked.
        cmd.args(["--log", "render"])
            .arg(&checkpoint)
            .args(["--python-exit-code", "1", "--python-expr"])
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning background render worker {}", blender.display()))?;
        // From here the supervisor task deletes the checkpoint when the worker ends.
        checkpoint_guard.0 = None;

        let cells: Vec<Cell> = plan["cells"]
            .as_array()
            .map(|cells| {
                cells
                    .iter()
                    .map(|c| Cell {
                        camera: c["camera"].as_str().unwrap_or("").to_string(),
                        viewpoint: c["viewpoint"].as_str().map(String::from),
                        state: "pending".into(),
                        output: c["output"].as_str().map(String::from),
                        ..Default::default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let rec = JobRecord {
            id: id.clone(),
            state: JobState::Running,
            output: match (&output_dir, cells.as_slice()) {
                (Some(d), _) => PathBuf::from(d),
                (None, [one]) => one.output.as_deref().map(PathBuf::from).unwrap_or(output),
                _ => output,
            },
            engine: plan["engine"]
                .as_str()
                .map(String::from)
                .or(a.engine.clone()),
            samples: a.samples,
            resolution: a.resolution,
            camera: a.camera.clone(),
            started: Instant::now(),
            elapsed_s: None,
            size_bytes: None,
            exit_code: None,
            log_tail: Vec::new(),
            cells,
            output_dir,
            error: None,
            result: None,
            cancel_tx: Some(cancel_tx),
        };
        let initial = rec.to_json();
        self.jobs.lock().unwrap().insert(id.clone(), rec);

        let jobs = Arc::clone(self);
        let job_id = id.clone();
        let preview_dir = preview_dir.clone();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        tokio::spawn(async move {
            let reader = |stream: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>| {
                let jobs = Arc::clone(&jobs);
                let job_id = job_id.clone();
                stream.map(|s| {
                    tokio::spawn(async move {
                        // Byte lines decoded lossily: a log line that is not
                        // UTF-8 must not stop the reading (and the worker).
                        let mut reader = BufReader::new(s);
                        let mut buf = Vec::new();
                        loop {
                            buf.clear();
                            match reader.read_until(b'\n', &mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                            let line = String::from_utf8_lossy(&buf)
                                .trim_end_matches(['\n', '\r'])
                                .to_string();
                            let mut map = jobs.jobs.lock().unwrap();
                            let Some(job) = map.get_mut(&job_id) else {
                                continue;
                            };
                            if !job.apply_line(&line) {
                                if job.log_tail.len() >= 40 {
                                    job.log_tail.remove(0);
                                }
                                job.log_tail.push(line);
                            }
                        }
                    })
                })
            };
            let t_out = reader(stdout.map(|s| Box::new(s) as _));
            let t_err = reader(stderr.map(|s| Box::new(s) as _));

            let mut cancelled = false;
            let status = tokio::select! {
                _ = &mut cancel_rx => {
                    cancelled = true;
                    let _ = child.kill().await;
                    child.wait().await.ok()
                }
                res = child.wait() => res.ok()
            };
            if let Some(h) = t_out {
                let _ = h.await;
            }
            if let Some(h) = t_err {
                let _ = h.await;
            }
            let _ = std::fs::remove_file(&checkpoint);
            // Only the previews of EXR/TIFF outputs stay.
            let _ = std::fs::remove_dir(&preview_dir);

            let mut map = jobs.jobs.lock().unwrap();
            if let Some(job) = map.get_mut(&job_id) {
                job.elapsed_s = Some(job.started.elapsed().as_secs_f64());
                job.cancel_tx = None;
                job.exit_code = status.and_then(|s| s.code());
                // A cancel that raced the worker's exit still counts.
                let cancelled = cancelled || job.state == JobState::Cancelled;
                job.finish(cancelled, status.is_some_and(|s| s.success()));
            }
        });

        Ok(initial)
    }

    pub fn status(&self, job_id: Option<&str>) -> anyhow::Result<(String, Value)> {
        let map = self.jobs.lock().unwrap();
        if let Some(id) = job_id {
            let job = map
                .get(id)
                .with_context(|| format!("unknown render job '{id}'"))?;
            let (done, total, fraction) = job.progress();
            let mut text = format!(
                "Job {} | state={} | {done}/{total} cell(s), {:.0}% | elapsed={:.2}s | output={}{}",
                job.id,
                job.state.as_str(),
                fraction * 100.0,
                job.elapsed(),
                job.output.display(),
                job.size_bytes
                    .map(|b| format!(" ({b} bytes)"))
                    .unwrap_or_default()
            );
            if total > 1 || job.cells.iter().any(|c| !c.files.is_empty()) {
                for c in &job.cells {
                    text.push_str(&format!(
                        "\n  {}: {}{}{}",
                        c.camera,
                        c.state,
                        if c.state == "running" {
                            format!(" {:.0}%", c.fraction * 100.0)
                        } else {
                            String::new()
                        },
                        c.output
                            .as_deref()
                            .map(|o| format!(" -> {o}"))
                            .unwrap_or_default()
                    ));
                }
            }
            if let Some(e) = &job.error {
                text.push_str(&format!("\nError: {e}"));
            }
            return Ok((text, job.to_json()));
        }
        if map.is_empty() {
            return Ok(("No background render jobs.".into(), json!({"jobs": []})));
        }
        let mut list: Vec<&JobRecord> = map.values().collect();
        list.sort_by_key(|j| j.started);
        let lines: Vec<String> = list
            .iter()
            .map(|j| {
                let (done, total, _) = j.progress();
                format!(
                    "{} | {} | {done}/{total} cell(s) | {:.2}s | {}",
                    j.id,
                    j.state.as_str(),
                    j.elapsed(),
                    j.output.display()
                )
            })
            .collect();
        let arr: Vec<Value> = list.iter().map(|j| j.to_json()).collect();
        Ok((lines.join("\n"), json!({"jobs": arr})))
    }

    pub fn cancel(&self, job_id: &str) -> anyhow::Result<(String, Value)> {
        let mut map = self.jobs.lock().unwrap();
        let job = map
            .get_mut(job_id)
            .with_context(|| format!("unknown render job '{job_id}'"))?;
        if let Some(tx) = job.cancel_tx.take() {
            let _ = tx.send(());
            job.state = JobState::Cancelled;
            Ok((format!("Cancelled render job {job_id}."), job.to_json()))
        } else {
            Ok((
                format!("Render job {job_id} is already {}.", job.state.as_str()),
                job.to_json(),
            ))
        }
    }

    /// The file action=image shows: a cell's output (or its PNG preview
    /// when the output is EXR/TIFF), or one of its pass PNGs. Returns the
    /// file, the job's status JSON with the choice, and the SHA-256 of the
    /// output file it stands for.
    pub fn output_for_image(
        &self,
        job_id: &str,
        camera: Option<&str>,
        pass: Option<&str>,
    ) -> anyhow::Result<(PathBuf, Value, Option<String>)> {
        let map = self.jobs.lock().unwrap();
        let job = map
            .get(job_id)
            .with_context(|| format!("unknown render job '{job_id}'"))?;
        let mut data = job.to_json();
        if job.cells.is_empty() {
            if job.state != JobState::Succeeded {
                bail!(
                    "render job '{job_id}' is {}: there is no finished image",
                    job.state.as_str()
                );
            }
            if !job.output.is_file() {
                bail!(
                    "render job '{job_id}' output file not found at {}",
                    job.output.display()
                );
            }
            return Ok((job.output.clone(), data, None));
        }
        let names = || {
            job.cells
                .iter()
                .map(|c| c.camera.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let cell = match camera {
            Some(name) => job
                .cells
                .iter()
                .find(|c| c.camera == name)
                .or_else(|| {
                    job.cells
                        .iter()
                        .find(|c| c.camera.eq_ignore_ascii_case(name))
                })
                .with_context(|| {
                    format!(
                        "render job '{job_id}' has no cell '{name}' (cells: {})",
                        names()
                    )
                })?,
            None if job.cells.len() == 1 => &job.cells[0],
            None => bail!(
                "render job '{job_id}' has {} cells: give camera, one of {}",
                job.cells.len(),
                names()
            ),
        };
        if !matches!(cell.state.as_str(), "succeeded" | "skipped") {
            if job.state == JobState::Running {
                bail!(
                    "render job '{job_id}' is still running (cell {} is {})",
                    cell.camera,
                    cell.state
                );
            }
            bail!(
                "cell {} of render job '{job_id}' {}{}",
                cell.camera,
                cell.state,
                cell.error
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            );
        }
        data["cell"] = json!(cell.camera);
        let (path, sha) = match pass {
            Some(p) => {
                let want = p.trim().to_lowercase();
                let found = cell.files.iter().find(|f| {
                    f["kind"] == "pass"
                        && f["pass"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&want))
                        || f["kind"] == "exposure"
                            && f["path"]
                                .as_str()
                                .is_some_and(|n| n.to_lowercase().contains(&format!("_{want}.")))
                });
                let Some(f) = found else {
                    let available: Vec<&str> = cell
                        .files
                        .iter()
                        .filter(|f| f["kind"] == "pass")
                        .filter_map(|f| f["pass"].as_str())
                        .collect();
                    bail!(
                        "cell {} has no PNG of pass '{p}'{}; passes in a multilayer EXR cannot be previewed, render with pass_format=png to see them",
                        cell.camera,
                        if available.is_empty() {
                            String::new()
                        } else {
                            format!(" (available: {})", available.join(", "))
                        }
                    )
                };
                data["pass"] = json!(p);
                (
                    PathBuf::from(f["path"].as_str().unwrap_or_default()),
                    f["sha256"].as_str().map(String::from),
                )
            }
            None => {
                let out = PathBuf::from(cell.output.as_deref().unwrap_or_default());
                let decodable = out.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg")
                });
                let shown = match (&cell.preview, decodable) {
                    (_, true) => out.clone(),
                    (Some(p), false) => PathBuf::from(p),
                    (None, false) => bail!(
                        "cell {} wrote {}, which has no preview; render to png or jpeg, or open the file directly",
                        cell.camera,
                        out.display()
                    ),
                };
                data["source"] = json!(out.to_string_lossy());
                (shown, cell.sha256.clone())
            }
        };
        if !path.is_file() {
            bail!("render job '{job_id}' file not found at {}", path.display());
        }
        Ok((path, data, sha))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(cells: &[&str]) -> JobRecord {
        JobRecord {
            id: "render-1-1".into(),
            state: JobState::Running,
            output: PathBuf::from("/tmp/out"),
            engine: Some("CYCLES".into()),
            samples: None,
            resolution: None,
            camera: None,
            started: Instant::now(),
            elapsed_s: None,
            size_bytes: None,
            exit_code: None,
            log_tail: Vec::new(),
            cells: cells
                .iter()
                .map(|c| Cell {
                    camera: c.to_string(),
                    state: "pending".into(),
                    ..Default::default()
                })
                .collect(),
            output_dir: Some("/tmp/out".into()),
            error: None,
            result: None,
            cancel_tx: None,
        }
    }

    #[test]
    fn worker_lines_drive_cells_and_progress() {
        let mut j = job(&["CamA", "CamB"]);
        assert!(!j.apply_line("00:00.10  render | Fra: 1 | Mem: 0M | Initializing"));
        assert!(j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"camera":"CamA","state":"running"}"#
        ));
        assert!(!j.apply_line(
            "00:00.62  render           | Fra: 1 | Remaining: 00:00.14 | Mem: 3M | Sample 32/128"
        ));
        assert_eq!(j.cells[0].fraction, 0.25);
        assert_eq!(j.progress(), (0, 2, 0.125));
        let status = j.to_json();
        assert_eq!(
            status["running"],
            json!({"camera": "CamA", "fraction": 0.25})
        );
        assert_eq!(
            status["progress"],
            json!({"done": 0, "total": 2, "fraction": 0.125})
        );

        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"succeeded","output":"/tmp/out/CamA.png","bytes":1234,"sha256":"ab","elapsed_s":1.5,"files":[{"kind":"pass","pass":"z","path":"/tmp/out/CamA_z.png"}]}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":1,"state":"skipped","output":"/tmp/out/CamB.png","bytes":99,"sha256":"cd"}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"cell","index":7,"state":"succeeded"}"#);
        j.apply_line(r#"BMCP_EVENT {"event":"done","text":"ok","data":{"legend":{"object_index":{"1":"Cube"}}}}"#);
        j.apply_line("BMCP_EVENT not json");
        // An event after unflushed output on the same line still counts.
        let mut k = job(&["X"]);
        assert!(k.apply_line(
            r#"partial log BMCP_EVENT {"event":"cell","index":0,"state":"succeeded"}"#
        ));
        assert_eq!(k.cells[0].state, "succeeded");
        assert_eq!(j.progress(), (2, 2, 1.0));
        j.finish(false, true);
        assert_eq!(j.state, JobState::Succeeded);
        let s = j.to_json();
        assert_eq!(s["cells"][0]["sha256"], "ab");
        assert_eq!(s["cells"][0]["elapsed_s"], 1.5);
        assert_eq!(s["cells"][1]["state"], "skipped");
        assert_eq!(s["legend"]["object_index"]["1"], "Cube");
        assert!(s["running"].is_null());
    }

    #[test]
    fn unfinished_cells_fail_or_cancel_with_the_job() {
        let mut j = job(&["A", "B"]);
        j.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"succeeded","output":"/x/A.png"}"#,
        );
        j.apply_line(r#"BMCP_EVENT {"event":"error","message":"RuntimeError: boom"}"#);
        j.finish(false, false);
        assert_eq!(j.state, JobState::Failed);
        assert_eq!(j.cells[1].state, "failed");
        assert_eq!(j.cells[1].error.as_deref(), Some("RuntimeError: boom"));

        let mut c = job(&["A"]);
        c.apply_line(r#"BMCP_EVENT {"event":"cell","index":0,"state":"running"}"#);
        c.finish(true, false);
        assert_eq!(
            (c.state, c.cells[0].state.as_str()),
            (JobState::Cancelled, "cancelled")
        );

        // A worker that exits 0 with a failed cell is a failed job.
        let mut f = job(&["A"]);
        f.apply_line(
            r#"BMCP_EVENT {"event":"cell","index":0,"state":"failed","error":"no camera"}"#,
        );
        f.finish(false, true);
        assert_eq!(f.state, JobState::Failed);

        // A worker that dies without a word still explains itself.
        let mut d = job(&["A"]);
        d.exit_code = Some(255);
        d.finish(false, false);
        assert_eq!(
            d.cells[0].error.as_deref(),
            Some("the render worker exited with code 255; see log_tail")
        );
    }

    #[test]
    fn admission_needs_free_space() {
        assert!(admit(Some(3_000_000_000), 2.0, "/out").is_ok());
        let e = admit(Some(1_500_000_000), 2.0, "/out").unwrap_err();
        assert!(
            e.contains("1.50 GB free") && e.contains("BMCP_MIN_FREE_GB") && e.contains("/out"),
            "{e}"
        );
        assert!(admit(Some(9_000_000_000), 10.0, "/data").is_err());
        assert!(
            admit(None, 10.0, "/unknown").is_ok(),
            "unknown free space does not block"
        );
        assert!(admit(Some(0), 0.0, "/x").is_ok());
    }

    #[test]
    fn checkpoint_guard_removes_the_file_unless_disarmed() {
        let dir = std::env::temp_dir().join(format!("bmcp_guard_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (gone, kept) = (dir.join("gone.blend"), dir.join("kept.blend"));
        std::fs::write(&gone, b"x").unwrap();
        std::fs::write(&kept, b"x").unwrap();
        drop(CheckpointGuard(Some(gone.clone())));
        let mut disarmed = CheckpointGuard(Some(kept.clone()));
        disarmed.0 = None;
        drop(disarmed);
        assert!(!gone.exists() && kept.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
