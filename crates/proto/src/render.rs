//! Render passes, output formats, output naming and file checks, shared by
//! the server (background jobs) and the bridge (the renders themselves).

/// How a pass is turned into an 8/16-bit PNG when `pass_format=png`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassKind {
    /// Camera distance: normalized between the nearest and farthest surface.
    Depth,
    /// Mist: already 0..1 between the world's mist start and end.
    Mist,
    /// Unit vectors remapped from -1..1 to 0..1.
    Normal,
    /// Arbitrary values (position, motion vectors): each channel normalized
    /// to its own range, which is reported.
    Data,
    /// Texture coordinates: U and V written as they are, clamped to 0..1.
    Uv,
    /// Linear colour: written with the sRGB transfer curve.
    Color,
    /// Object or material pass_index: one flat colour per id.
    Index,
    /// Cryptomatte: one flat colour per id of the strongest rank.
    Crypto,
}

/// One pass the render tool can enable. `cycles` and `eevee` hold the view
/// layer property that enables it (a "cycles." prefix means the property is
/// on `view_layer.cycles`) and the layer name it gets in the render result.
#[derive(Debug)]
pub struct PassSpec {
    pub name: &'static str,
    pub cycles: Option<(&'static str, &'static str)>,
    pub eevee: Option<(&'static str, &'static str)>,
    pub kind: PassKind,
}

impl PassSpec {
    /// Enabling property and render-result layer for an engine.
    pub fn for_engine(&self, engine: &str) -> Option<(&'static str, &'static str)> {
        match engine_family(engine)? {
            Engine::Cycles => self.cycles,
            Engine::Eevee => self.eevee,
        }
    }
}

const fn pass(
    name: &'static str,
    cycles: Option<(&'static str, &'static str)>,
    eevee: Option<(&'static str, &'static str)>,
    kind: PassKind,
) -> PassSpec {
    PassSpec {
        name,
        cycles,
        eevee,
        kind,
    }
}

/// A pass both engines render the same way.
const fn both(
    name: &'static str,
    prop: &'static str,
    layer: &'static str,
    kind: PassKind,
) -> PassSpec {
    pass(name, Some((prop, layer)), Some((prop, layer)), kind)
}

/// Every pass `render passes` accepts, in the order they are documented.
/// Verified against Blender 5.2: Cycles has no plain shadow pass (its
/// shadow is the shadow catcher pass); EEVEE has no index, UV or denoising
/// data passes.
pub static PASSES: &[PassSpec] = &[
    both("z", "use_pass_z", "Depth", PassKind::Depth),
    both("mist", "use_pass_mist", "Mist", PassKind::Mist),
    both("normal", "use_pass_normal", "Normal", PassKind::Normal),
    both("position", "use_pass_position", "Position", PassKind::Data),
    both("vector", "use_pass_vector", "Vector", PassKind::Data),
    both(
        "ao",
        "use_pass_ambient_occlusion",
        "Ambient Occlusion",
        PassKind::Color,
    ),
    both(
        "diffuse_color",
        "use_pass_diffuse_color",
        "Diffuse Color",
        PassKind::Color,
    ),
    both(
        "glossy_color",
        "use_pass_glossy_color",
        "Glossy Color",
        PassKind::Color,
    ),
    both("emission", "use_pass_emit", "Emission", PassKind::Color),
    pass(
        "shadow",
        Some(("cycles.use_pass_shadow_catcher", "Shadow Catcher")),
        Some(("use_pass_shadow", "Shadow")),
        PassKind::Color,
    ),
    pass(
        "object_index",
        Some(("use_pass_object_index", "Object Index")),
        None,
        PassKind::Index,
    ),
    pass(
        "material_index",
        Some(("use_pass_material_index", "Material Index")),
        None,
        PassKind::Index,
    ),
    both(
        "cryptomatte_object",
        "use_pass_cryptomatte_object",
        "CryptoObject00",
        PassKind::Crypto,
    ),
    both(
        "cryptomatte_material",
        "use_pass_cryptomatte_material",
        "CryptoMaterial00",
        PassKind::Crypto,
    ),
    both(
        "cryptomatte_asset",
        "use_pass_cryptomatte_asset",
        "CryptoAsset00",
        PassKind::Crypto,
    ),
    pass(
        "denoising_albedo",
        Some(("cycles.denoising_store_passes", "Denoising Albedo")),
        None,
        PassKind::Color,
    ),
    pass(
        "denoising_normal",
        Some(("cycles.denoising_store_passes", "Denoising Normal")),
        None,
        PassKind::Normal,
    ),
    pass("uv", Some(("use_pass_uv", "UV")), None, PassKind::Uv),
];

/// The pseudo pass that stands for one pass per light group (Cycles).
pub const LIGHT_GROUPS: &str = "light_groups";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Engine {
    Cycles,
    Eevee,
}

fn engine_family(engine: &str) -> Option<Engine> {
    match engine {
        "CYCLES" => Some(Engine::Cycles),
        "BLENDER_EEVEE" | "BLENDER_EEVEE_NEXT" => Some(Engine::Eevee),
        _ => None,
    }
}

fn canonical(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    match n.as_str() {
        "depth" => "z".into(),
        "emit" => "emission".into(),
        "ambient_occlusion" => "ao".into(),
        "lightgroups" | "light_group" => LIGHT_GROUPS.into(),
        "crypto_object" => "cryptomatte_object".into(),
        "crypto_material" => "cryptomatte_material".into(),
        "crypto_asset" => "cryptomatte_asset".into(),
        _ => n,
    }
}

/// Pass names valid for an engine, light_groups included where supported.
pub fn valid_passes(engine: &str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = PASSES
        .iter()
        .filter(|p| p.for_engine(engine).is_some())
        .map(|p| p.name)
        .collect();
    if engine_family(engine) == Some(Engine::Cycles) {
        out.push(LIGHT_GROUPS);
    }
    out
}

/// The requested passes, resolved for an engine: (passes, light_groups).
/// Unknown names and passes the engine cannot render are rejected with the
/// valid list.
pub fn resolve_passes(
    names: &[String],
    engine: &str,
) -> Result<(Vec<&'static PassSpec>, bool), String> {
    if names.is_empty() {
        return Ok((Vec::new(), false));
    }
    if engine_family(engine).is_none() {
        return Err(format!(
            "render passes are available with CYCLES and BLENDER_EEVEE, not {engine}"
        ));
    }
    let valid = valid_passes(engine).join(", ");
    let mut out: Vec<&'static PassSpec> = Vec::new();
    let mut light_groups = false;
    for raw in names {
        let name = canonical(raw);
        if name == LIGHT_GROUPS {
            if engine_family(engine) != Some(Engine::Cycles) {
                return Err(format!(
                    "pass '{raw}' needs CYCLES (light groups); valid for {engine}: {valid}"
                ));
            }
            light_groups = true;
            continue;
        }
        let Some(spec) = PASSES.iter().find(|p| p.name == name) else {
            return Err(format!("unknown pass '{raw}'; valid for {engine}: {valid}"));
        };
        if spec.for_engine(engine).is_none() {
            return Err(format!(
                "pass '{raw}' is not available in {engine}; valid for {engine}: {valid}"
            ));
        }
        if !out.iter().any(|p| p.name == spec.name) {
            out.push(spec);
        }
    }
    Ok((out, light_groups))
}

/// An output format the render tool can write.
#[derive(Debug, PartialEq, Eq)]
pub struct FileFormat {
    pub name: &'static str,
    /// Blender's image_settings.file_format.
    pub blender: &'static str,
    /// Blender's image_settings.media_type.
    pub media: &'static str,
    pub ext: &'static str,
    /// color_depth values the format takes, in bits per channel.
    pub depths: &'static [u8],
    /// True when the file holds display-referred (tonemapped) pixels.
    pub display: bool,
}

pub static FORMATS: &[FileFormat] = &[
    FileFormat {
        name: "png",
        blender: "PNG",
        media: "IMAGE",
        ext: ".png",
        depths: &[8, 16],
        display: true,
    },
    FileFormat {
        name: "jpeg",
        blender: "JPEG",
        media: "IMAGE",
        ext: ".jpg",
        depths: &[8],
        display: true,
    },
    FileFormat {
        name: "exr",
        blender: "OPEN_EXR",
        media: "IMAGE",
        ext: ".exr",
        depths: &[16, 32],
        display: false,
    },
    FileFormat {
        name: "exr_multilayer",
        blender: "OPEN_EXR_MULTILAYER",
        media: "MULTI_LAYER_IMAGE",
        ext: ".exr",
        depths: &[16, 32],
        display: false,
    },
    FileFormat {
        name: "tiff",
        blender: "TIFF",
        media: "IMAGE",
        ext: ".tif",
        depths: &[8, 16],
        display: true,
    },
    FileFormat {
        name: "mp4",
        blender: "FFMPEG",
        media: "VIDEO",
        ext: ".mp4",
        depths: &[8],
        display: true,
    },
];

pub fn format_names() -> String {
    FORMATS
        .iter()
        .map(|f| f.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A file_format argument, with the usual aliases.
pub fn file_format(name: &str) -> Result<&'static FileFormat, String> {
    let n = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    let n = match n.as_str() {
        "jpg" => "jpeg",
        "tif" => "tiff",
        "openexr" | "open_exr" => "exr",
        "multilayer" | "exr_multi" | "open_exr_multilayer" | "multilayer_exr" => "exr_multilayer",
        "ffmpeg" | "h264" | "video" => "mp4",
        other => other,
    };
    FORMATS
        .iter()
        .find(|f| f.name == n)
        .ok_or_else(|| format!("unknown file_format '{name}' ({})", format_names()))
}

/// The format for Blender's own image_settings.file_format, if it is one of ours.
pub fn format_from_blender(blender: &str) -> Option<&'static FileFormat> {
    FORMATS.iter().find(|f| f.blender == blender)
}

/// Checks color_depth against what a format can store.
pub fn check_depth(format: &FileFormat, depth: u8) -> Result<(), String> {
    if format.depths.contains(&depth) {
        return Ok(());
    }
    let list = format
        .depths
        .iter()
        .map(|d| d.to_string())
        .collect::<Vec<_>>()
        .join(" or ");
    Err(format!(
        "color_depth {depth} is not available for {}: use {list}",
        format.name
    ))
}

/// A file-name-safe version of a camera or viewpoint name: letters, digits,
/// '-', '_' and '.' are kept, anything else becomes '_'.
pub fn sanitize(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_start_matches('.').to_string();
    if s.is_empty() { "cell".into() } else { s }
}

/// One file stem per cell, unique even when names sanitize alike (case
/// insensitive, for Windows and macOS file systems).
pub fn cell_stems(names: &[String]) -> Vec<String> {
    let mut used: Vec<String> = Vec::new();
    names
        .iter()
        .map(|n| {
            let base = sanitize(n);
            let mut stem = base.clone();
            let mut k = 2;
            while used.iter().any(|u| u.eq_ignore_ascii_case(&stem)) {
                stem = format!("{base}_{k}");
                k += 1;
            }
            used.push(stem.clone());
            stem
        })
        .collect()
}

/// Joins a directory and a file name with a forward slash (Blender accepts
/// it on every platform), without doubling separators.
pub fn join(dir: &str, name: &str) -> String {
    let dir = dir.trim_end_matches(['/', '\\']);
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// The output path of one cell: `<dir>/<stem><ext>`.
pub fn cell_output(dir: &str, stem: &str, ext: &str) -> String {
    join(dir, &format!("{stem}{ext}"))
}

/// The PNG of one pass next to a beauty output whose path without
/// extension is `stem`: `<stem>_<pass>.png`.
pub fn pass_file(stem: &str, pass: &str) -> String {
    format!("{stem}_{}.png", sanitize(pass))
}

/// The multilayer EXR holding the passes when the beauty is in another format.
pub fn passes_exr(stem: &str) -> String {
    format!("{stem}_passes.exr")
}

/// `_ev+1`, `_ev-0.5`, `_ev+0`: the suffix of an exposure variant.
pub fn exposure_suffix(ev: f64) -> String {
    let mut n = format!("{:.3}", ev.abs());
    while n.ends_with('0') {
        n.pop();
    }
    if n.ends_with('.') {
        n.pop();
    }
    let sign = if ev < 0.0 && n != "0" { '-' } else { '+' };
    format!("_ev{sign}{n}")
}

/// Strips a known image or movie extension from an output path.
pub fn strip_ext(path: &str) -> &str {
    let name_start = path.rfind(['/', '\\']).map_or(0, |i| i + 1);
    if let Some(dot) = path[name_start..].rfind('.') {
        let ext = path[name_start + dot..].to_ascii_lowercase();
        if matches!(
            ext.as_str(),
            ".png" | ".jpg" | ".jpeg" | ".exr" | ".tif" | ".tiff" | ".mp4" | ".bmp" | ".webp"
        ) {
            return &path[..name_start + dot];
        }
    }
    path
}

/// Checks an existing output before `skip_existing` trusts it: a plausible
/// size, the format's magic bytes, an end marker where the format has one
/// (PNG, JPEG: a truncated write fails), and the pixel size where the header
/// states it cheaply (PNG, EXR). `head` is the start of the file (64 KiB is
/// plenty), `tail` its last bytes.
pub fn verify_output(
    format: &FileFormat,
    head: &[u8],
    tail: &[u8],
    size: u64,
    expect: Option<[u32; 2]>,
) -> Result<(), String> {
    if size < 64 {
        return Err(format!("only {size} bytes"));
    }
    let dims = match format.name {
        "png" => {
            if !head.starts_with(b"\x89PNG\r\n\x1a\n") || head.get(12..16) != Some(b"IHDR") {
                return Err("not a PNG".into());
            }
            if !tail.ends_with(b"IEND\xaeB`\x82") {
                return Err("the PNG is truncated (no IEND)".into());
            }
            Some([be32(&head[16..20]), be32(&head[20..24])])
        }
        "jpeg" => {
            if !head.starts_with(&[0xFF, 0xD8, 0xFF]) {
                return Err("not a JPEG".into());
            }
            if !tail.ends_with(&[0xFF, 0xD9]) {
                return Err("the JPEG is truncated (no end marker)".into());
            }
            None
        }
        "exr" | "exr_multilayer" => {
            if !head.starts_with(&[0x76, 0x2f, 0x31, 0x01]) {
                return Err("not an OpenEXR file".into());
            }
            exr_data_window(head).map(|[x0, y0, x1, y1]| {
                let span = |a: i32, b: i32| {
                    (i64::from(b) - i64::from(a) + 1).clamp(0, u32::MAX.into()) as u32
                };
                [span(x0, x1), span(y0, y1)]
            })
        }
        "tiff" => {
            if !(head.starts_with(b"II*\0") || head.starts_with(b"MM\0*")) {
                return Err("not a TIFF".into());
            }
            None
        }
        "mp4" => {
            if head.get(4..8) != Some(b"ftyp") {
                return Err("not an MP4".into());
            }
            None
        }
        _ => None,
    };
    if let (Some(want), Some(got)) = (expect, dims)
        && want != got
    {
        return Err(format!(
            "it is {}x{}, the render is {}x{}",
            got[0], got[1], want[0], want[1]
        ));
    }
    Ok(())
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// The dataWindow of the first header of an OpenEXR file, when `head` holds it.
fn exr_data_window(head: &[u8]) -> Option<[i32; 4]> {
    let mut i = 8;
    loop {
        if *head.get(i)? == 0 {
            return None;
        }
        let name_end = i + head.get(i..)?.iter().position(|&b| b == 0)?;
        let name = &head[i..name_end];
        let type_start = name_end + 1;
        let type_end = type_start + head.get(type_start..)?.iter().position(|&b| b == 0)?;
        let size_at = type_end + 1;
        let size = i32::from_le_bytes(head.get(size_at..size_at + 4)?.try_into().ok()?);
        let value = head.get(size_at + 4..size_at + 4 + usize::try_from(size).ok()?)?;
        if name == b"dataWindow" && value.len() == 16 {
            let v = |k: usize| i32::from_le_bytes(value[k..k + 4].try_into().unwrap());
            return Some([v(0), v(4), v(8), v(12)]);
        }
        i = size_at + 4 + value.len();
    }
}

/// Fraction done of a render log line: Cycles' `Sample 12/128` and EEVEE's
/// `Rendering 3 / 16 samples`.
pub fn sample_progress(line: &str) -> Option<(u64, u64)> {
    let parse = |s: &str| -> Option<(u64, u64)> {
        let (a, b) = s.split_once('/')?;
        let n: u64 = a.trim().parse().ok()?;
        let total: u64 = b
            .trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()?;
        (total > 0 && n <= total).then_some((n, total))
    };
    if let Some(at) = line.rfind("Sample ") {
        let rest = &line[at + 7..];
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '/' || c == ' '))
            .unwrap_or(rest.len());
        if let Some(p) = parse(&rest[..end]) {
            return Some(p);
        }
    }
    if let Some(at) = line.find("Rendering ")
        && line.contains("samples")
    {
        return parse(&line[at + 10..]);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn passes_map_to_engine_properties_and_layers() {
        let (cycles, lg) = resolve_passes(
            &names(&[
                "z",
                "Normal",
                "object-index",
                "cryptomatte_object",
                "shadow",
                "depth",
            ]),
            "CYCLES",
        )
        .unwrap();
        assert!(!lg);
        let got: Vec<_> = cycles
            .iter()
            .map(|p| (p.name, p.for_engine("CYCLES").unwrap()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("z", ("use_pass_z", "Depth")),
                ("normal", ("use_pass_normal", "Normal")),
                ("object_index", ("use_pass_object_index", "Object Index")),
                (
                    "cryptomatte_object",
                    ("use_pass_cryptomatte_object", "CryptoObject00")
                ),
                (
                    "shadow",
                    ("cycles.use_pass_shadow_catcher", "Shadow Catcher")
                ),
            ],
            "depth is an alias of z and is not listed twice"
        );
        let (eevee, _) = resolve_passes(&names(&["shadow", "emission"]), "BLENDER_EEVEE").unwrap();
        assert_eq!(
            eevee[0].for_engine("BLENDER_EEVEE"),
            Some(("use_pass_shadow", "Shadow"))
        );
        assert_eq!(
            eevee[1].for_engine("BLENDER_EEVEE"),
            Some(("use_pass_emit", "Emission"))
        );
        let (_, lg) = resolve_passes(&names(&["light_groups"]), "CYCLES").unwrap();
        assert!(lg);
        let kinds: Vec<_> = PASSES.iter().map(|p| (p.name, p.kind)).collect();
        assert!(kinds.contains(&("denoising_normal", PassKind::Normal)));
        assert!(kinds.contains(&("material_index", PassKind::Index)));
        assert_eq!(PASSES.len(), 18);
    }

    #[test]
    fn unknown_and_unsupported_passes_name_the_valid_ones() {
        let e = resolve_passes(&names(&["zdepth"]), "CYCLES").unwrap_err();
        assert!(e.contains("unknown pass 'zdepth'"), "{e}");
        assert!(
            e.contains("z, mist, normal") && e.contains("light_groups"),
            "{e}"
        );
        let e = resolve_passes(&names(&["object_index"]), "BLENDER_EEVEE").unwrap_err();
        assert!(e.contains("not available in BLENDER_EEVEE"), "{e}");
        assert!(
            !e.contains("object_index,") && e.contains("cryptomatte_object"),
            "{e}"
        );
        let e = resolve_passes(&names(&["light_groups"]), "BLENDER_EEVEE").unwrap_err();
        assert!(e.contains("needs CYCLES"), "{e}");
        let e = resolve_passes(&names(&["z"]), "BLENDER_WORKBENCH").unwrap_err();
        assert!(e.contains("CYCLES and BLENDER_EEVEE"), "{e}");
        assert!(
            resolve_passes(&[], "BLENDER_WORKBENCH")
                .unwrap()
                .0
                .is_empty()
        );
        assert!(!valid_passes("BLENDER_EEVEE").contains(&"uv"));
    }

    #[test]
    fn formats_aliases_and_depths() {
        assert_eq!(file_format("JPG").unwrap().blender, "JPEG");
        assert_eq!(
            file_format("multilayer").unwrap().media,
            "MULTI_LAYER_IMAGE"
        );
        assert_eq!(file_format("mp4").unwrap().ext, ".mp4");
        let e = file_format("gif").unwrap_err();
        assert!(
            e.contains("png, jpeg, exr, exr_multilayer, tiff, mp4"),
            "{e}"
        );
        assert!(check_depth(file_format("png").unwrap(), 16).is_ok());
        let e = check_depth(file_format("jpeg").unwrap(), 16).unwrap_err();
        assert!(e.contains("use 8"), "{e}");
        let e = check_depth(file_format("exr").unwrap(), 8).unwrap_err();
        assert!(e.contains("16 or 32"), "{e}");
        assert_eq!(format_from_blender("TIFF").unwrap().name, "tiff");
        assert!(format_from_blender("BMP").is_none());
    }

    #[test]
    fn cell_outputs_are_named_after_cameras() {
        let stems = cell_stems(&names(&[
            "Cam Front",
            "Cam/Front",
            "cam_front",
            "Hall",
            ".hidden",
            "é 1",
        ]));
        assert_eq!(
            stems,
            [
                "Cam_Front",
                "Cam_Front_2",
                "cam_front_3",
                "Hall",
                "hidden",
                "é_1"
            ]
        );
        assert_eq!(cell_output("/out/", "Hall", ".png"), "/out/Hall.png");
        assert_eq!(cell_output("C:\\out", "Hall", ".exr"), "C:\\out/Hall.exr");
        assert_eq!(
            pass_file("/out/Hall", "object_index"),
            "/out/Hall_object_index.png"
        );
        assert_eq!(pass_file("/o/H", "lg key/fill"), "/o/H_lg_key_fill.png");
        assert_eq!(passes_exr("/out/Hall"), "/out/Hall_passes.exr");
        assert_eq!(exposure_suffix(1.0), "_ev+1");
        assert_eq!(exposure_suffix(-1.0), "_ev-1");
        assert_eq!(exposure_suffix(-0.5), "_ev-0.5");
        assert_eq!(exposure_suffix(0.0), "_ev+0");
        assert_eq!(exposure_suffix(-0.0001), "_ev+0");
        assert_eq!(strip_ext("/a.b/render.PNG"), "/a.b/render");
        assert_eq!(strip_ext("/a.b/render"), "/a.b/render");
        assert_eq!(strip_ext("/a/render.v2"), "/a/render.v2");
        assert_eq!(sanitize("  "), "cell");
    }

    fn png_bytes(w: u32, h: u32, complete: bool) -> (Vec<u8>, Vec<u8>) {
        let mut head = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        head.extend(w.to_be_bytes());
        head.extend(h.to_be_bytes());
        head.resize(80, 0);
        let tail = if complete {
            b"\0\0\0\0IEND\xaeB`\x82".to_vec()
        } else {
            vec![1, 2, 3]
        };
        (head, tail)
    }

    #[test]
    fn skip_existing_checks_magic_end_marker_and_size() {
        let png = file_format("png").unwrap();
        let (head, tail) = png_bytes(32, 32, true);
        assert!(verify_output(png, &head, &tail, 500, Some([32, 32])).is_ok());
        assert!(verify_output(png, &head, &tail, 500, None).is_ok());
        let e = verify_output(png, &head, &tail, 500, Some([64, 32])).unwrap_err();
        assert!(e.contains("32x32") && e.contains("64x32"), "{e}");
        let (head_t, tail_t) = png_bytes(32, 32, false);
        assert!(
            verify_output(png, &head_t, &tail_t, 500, None)
                .unwrap_err()
                .contains("truncated")
        );
        assert!(
            verify_output(png, &head, &tail, 10, None)
                .unwrap_err()
                .contains("10 bytes")
        );
        let jpeg = file_format("jpeg").unwrap();
        assert!(
            verify_output(jpeg, &head, &tail, 500, None)
                .unwrap_err()
                .contains("not a JPEG")
        );
        assert!(verify_output(jpeg, &[0xFF, 0xD8, 0xFF, 0xE0], &[0xFF, 0xD9], 500, None).is_ok());

        // An EXR header with a dataWindow attribute.
        let mut exr = vec![0x76, 0x2f, 0x31, 0x01, 2, 0, 0, 0];
        exr.extend(b"channels\0chlist\0");
        exr.extend(1i32.to_le_bytes());
        exr.push(0);
        exr.extend(b"dataWindow\0box2i\0");
        exr.extend(16i32.to_le_bytes());
        for v in [0i32, 0, 31, 15] {
            exr.extend(v.to_le_bytes());
        }
        exr.push(0);
        exr.resize(100, 0);
        let multilayer = file_format("exr_multilayer").unwrap();
        assert!(verify_output(multilayer, &exr, &[], 4000, Some([32, 16])).is_ok());
        assert!(verify_output(multilayer, &exr, &[], 4000, Some([16, 16])).is_err());
        assert!(
            verify_output(multilayer, &head, &[], 4000, None)
                .unwrap_err()
                .contains("OpenEXR")
        );
        // A corrupt window is a mismatch, not an overflow.
        let mut wild = exr.clone();
        let at = wild.windows(10).position(|w| w == b"dataWindow").unwrap() + 17 + 4;
        wild[at..at + 4].copy_from_slice(&i32::MIN.to_le_bytes());
        wild[at + 8..at + 12].copy_from_slice(&i32::MAX.to_le_bytes());
        assert!(verify_output(multilayer, &wild, &[], 4000, Some([32, 16])).is_err());
        let tiff = file_format("tiff").unwrap();
        assert!(verify_output(tiff, b"II*\0rest", &[], 400, None).is_ok());
        let mp4 = file_format("mp4").unwrap();
        assert!(verify_output(mp4, b"\0\0\0\x18ftypmp42", &[], 400, None).is_ok());
    }

    #[test]
    fn progress_lines_give_the_sample_fraction() {
        assert_eq!(
            sample_progress(
                "00:00.620  render           | Fra: 1 | Remaining: 00:00.14 | Mem: 3M | Sample 128/300"
            ),
            Some((128, 300))
        );
        assert_eq!(
            sample_progress(
                "Fra:1 Mem:12.00M (Peak 14.00M) | Time:00:01.10 | Mem:0.00M, Peak:0.00M | Scene, ViewLayer | Sample 7/64"
            ),
            Some((7, 64))
        );
        assert_eq!(
            sample_progress("Fra:1 | Rendering 3 / 16 samples"),
            Some((3, 16))
        );
        assert_eq!(
            sample_progress("Fra: 1 | Mem: 3M | Sample 300/300"),
            Some((300, 300))
        );
        assert_eq!(
            sample_progress("Fra: 1 | Mem: 0M | Synchronizing object | Cube"),
            None
        );
        assert_eq!(sample_progress("Sample 5/0"), None);
        assert_eq!(sample_progress("Sample 9/4"), None);
        assert_eq!(sample_progress("Fra: 1 | Finished"), None);
    }
}
