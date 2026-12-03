//! Poly Haven (CC0 HDRIs, PBR textures, models): search and download.
//! Network access lives here in the server, never inside Blender.

use anyhow::{Context, anyhow, bail};
use bmcp_proto::app_dir;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const API: &str = "https://api.polyhaven.com";
const MAX_FILE: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AssetKind {
    Hdri,
    Texture,
    Model,
}

impl AssetKind {
    fn list_name(self) -> &'static str {
        match self {
            AssetKind::Hdri => "hdris",
            AssetKind::Texture => "textures",
            AssetKind::Model => "models",
        }
    }
    fn from_type(n: i64) -> Option<Self> {
        Some(match n {
            0 => AssetKind::Hdri,
            1 => AssetKind::Texture,
            2 => AssetKind::Model,
            _ => return None,
        })
    }
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .user_agent(concat!("rust-blender-mcp/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(Duration::from_secs(600)))
            .build()
            .into()
    })
}

fn get_json(url: &str) -> anyhow::Result<Value> {
    let text = agent()
        .get(url)
        .call()
        .with_context(|| format!("requesting {url}"))?
        .body_mut()
        .read_to_string()?;
    serde_json::from_str(&text).with_context(|| format!("parsing the reply of {url}"))
}

fn download(url: &str, dest: &Path, expected: Option<u64>) -> anyhow::Result<()> {
    if let (Ok(meta), Some(size)) = (std::fs::metadata(dest), expected)
        && meta.len() == size
    {
        return Ok(());
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut response = agent()
        .get(url)
        .call()
        .with_context(|| format!("downloading {url}"))?;
    let partial = dest.with_extension("part");
    let mut out = std::fs::File::create(&partial)?;
    std::io::copy(
        &mut response.body_mut().with_config().limit(MAX_FILE).reader(),
        &mut out,
    )?;
    drop(out);
    std::fs::rename(&partial, dest)?;
    Ok(())
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| i.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

/// One line per match, most downloaded first.
pub fn search(kind: AssetKind, query: &str, limit: usize) -> anyhow::Result<String> {
    static CACHE: Mutex<Vec<(AssetKind, Value)>> = Mutex::new(Vec::new());
    let cached = CACHE
        .lock()
        .unwrap()
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, v)| v.clone());
    let list = match cached {
        Some(v) => v,
        None => {
            let v = get_json(&format!("{API}/assets?t={}", kind.list_name()))?;
            CACHE.lock().unwrap().push((kind, v.clone()));
            v
        }
    };
    let assets = list
        .as_object()
        .ok_or_else(|| anyhow!("unexpected reply from Poly Haven"))?;
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let mut hits: Vec<(i64, String)> = Vec::new();
    for (id, a) in assets {
        let cats = text_of(
            a.get("categories")
                .or_else(|| a.get("category"))
                .unwrap_or(&Value::Null),
        );
        let tags = text_of(a.get("tags").unwrap_or(&Value::Null));
        let name = a.get("name").and_then(|n| n.as_str()).unwrap_or(id);
        let hay = format!("{id} {name} {cats} {tags}").to_lowercase();
        if tokens.iter().all(|t| hay.contains(t)) {
            let downloads = a
                .get("download_count")
                .and_then(|d| d.as_i64())
                .unwrap_or(0);
            let tags_short: String = tags.chars().take(70).collect();
            hits.push((downloads, format!("{id} | {name} | {cats} | {tags_short}")));
        }
    }
    if hits.is_empty() {
        return Ok(format!(
            "No Poly Haven {} match '{query}'. Try fewer or broader words.",
            kind.list_name()
        ));
    }
    hits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let total = hits.len();
    let mut out: Vec<String> = hits.into_iter().take(limit).map(|(_, line)| line).collect();
    if total > limit {
        out.push(format!("... {} more; refine the query.", total - limit));
    }
    out.push("Import one with action=import and its id (the first column).".into());
    Ok(out.join("\n"))
}

/// Picks the requested resolution, or the closest one the asset offers.
fn pick_resolution<'a>(
    levels: &'a serde_json::Map<String, Value>,
    wanted: &str,
) -> Option<(&'a String, &'a Value)> {
    let size = |k: &str| k.trim_end_matches('k').parse::<i64>().ok();
    let want = size(wanted).unwrap_or(2);
    levels
        .iter()
        .filter(|(k, _)| size(k).is_some())
        .min_by_key(|(k, _)| (size(k).unwrap() - want).abs())
}

pub struct Fetched {
    pub kind: AssetKind,
    pub resolution: String,
    /// role -> local path
    pub files: Vec<(String, PathBuf)>,
}

/// Downloads everything needed for one asset into the cache.
pub fn fetch(id: &str, wanted: Option<&str>) -> anyhow::Result<Fetched> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("'{id}' is not a valid Poly Haven id");
    }
    let info = get_json(&format!("{API}/info/{id}"))
        .with_context(|| format!("no Poly Haven asset with id '{id}'; search first"))?;
    let kind = info
        .get("type")
        .and_then(|t| t.as_i64())
        .and_then(AssetKind::from_type)
        .ok_or_else(|| anyhow!("no Poly Haven asset with id '{id}'; search first"))?;
    let files = get_json(&format!("{API}/files/{id}"))?;
    let root = app_dir().join("assets").join("polyhaven").join(id);
    let url_size = |v: &Value| -> Option<(String, Option<u64>)> {
        Some((
            v.get("url")?.as_str()?.to_string(),
            v.get("size").and_then(|s| s.as_u64()),
        ))
    };
    let file_name = |url: &str| url.rsplit('/').next().unwrap_or("file").to_string();
    let mut jobs: Vec<(String, String, PathBuf, Option<u64>)> = Vec::new();

    let resolution = match kind {
        AssetKind::Hdri => {
            let levels = files
                .get("hdri")
                .and_then(|h| h.as_object())
                .ok_or_else(|| anyhow!("asset has no HDRI files"))?;
            let (res, entry) = pick_resolution(levels, wanted.unwrap_or("2k"))
                .ok_or_else(|| anyhow!("asset has no usable resolution"))?;
            let (url, size) = entry
                .get("hdr")
                .or_else(|| entry.get("exr"))
                .and_then(url_size)
                .ok_or_else(|| anyhow!("asset has no HDR file"))?;
            jobs.push((
                "hdri".into(),
                url.clone(),
                root.join(res).join(file_name(&url)),
                size,
            ));
            res.clone()
        }
        AssetKind::Texture => {
            let mut res_used = String::new();
            for (key, role) in [
                ("Diffuse", "diffuse"),
                ("Rough", "rough"),
                ("nor_gl", "normal"),
                ("Displacement", "displacement"),
            ] {
                let Some(levels) = files.get(key).and_then(|m| m.as_object()) else {
                    continue;
                };
                let Some((res, entry)) = pick_resolution(levels, wanted.unwrap_or("2k")) else {
                    continue;
                };
                let Some((url, size)) = entry
                    .get("jpg")
                    .or_else(|| entry.get("png"))
                    .and_then(url_size)
                else {
                    continue;
                };
                jobs.push((
                    role.into(),
                    url.clone(),
                    root.join(res).join(file_name(&url)),
                    size,
                ));
                res_used = res.clone();
            }
            if !jobs.iter().any(|j| j.0 == "diffuse") {
                bail!("asset has no diffuse map");
            }
            res_used
        }
        AssetKind::Model => {
            let levels = files
                .get("gltf")
                .and_then(|g| g.as_object())
                .ok_or_else(|| anyhow!("asset has no glTF files"))?;
            let (res, entry) = pick_resolution(levels, wanted.unwrap_or("1k"))
                .ok_or_else(|| anyhow!("asset has no usable resolution"))?;
            let main = entry
                .get("gltf")
                .ok_or_else(|| anyhow!("asset has no glTF file"))?;
            let (url, size) = url_size(main).ok_or_else(|| anyhow!("asset has no glTF url"))?;
            let dir = root.join(res);
            jobs.push(("model".into(), url.clone(), dir.join(file_name(&url)), size));
            for (rel, f) in main
                .get("include")
                .and_then(|i| i.as_object())
                .into_iter()
                .flatten()
            {
                // Relative paths come from the API: keep them inside the cache directory.
                if rel
                    .split(['/', '\\'])
                    .any(|part| part == ".." || part.is_empty())
                    || Path::new(rel).is_absolute()
                {
                    continue;
                }
                if let Some((url, size)) = url_size(f) {
                    jobs.push((format!("include:{rel}"), url, dir.join(rel), size));
                }
            }
            res.clone()
        }
    };
    // A handful of files: fetch them side by side.
    let results: Vec<anyhow::Result<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|(_, url, dest, size)| scope.spawn(move || download(url, dest, *size)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(anyhow!("download thread panicked")))
            })
            .collect()
    });
    for r in results {
        r?;
    }
    Ok(Fetched {
        kind,
        resolution,
        files: jobs
            .into_iter()
            .map(|(role, _, path, _)| (role, path))
            .collect(),
    })
}
