//! Colour temperature and the rules that repair imported materials: plain
//! numbers and names in, decisions out.

/// Lowest and highest colour temperature accepted, in kelvin. The same range
/// as Blender's own light temperature.
pub const KELVIN_RANGE: (f64, f64) = (800.0, 20000.0);

/// Piecewise Gaussian fit of the CIE 1931 2-degree colour matching
/// functions (Wyman, Sloan and Shirley 2013), wavelength in nm.
fn cie_xyz(nm: f64) -> [f64; 3] {
    let g = |x: f64, mu: f64, lo: f64, hi: f64| {
        let s = if x < mu { lo } else { hi };
        (-0.5 * ((x - mu) / s).powi(2)).exp()
    };
    [
        1.056 * g(nm, 599.8, 37.9, 31.0) + 0.362 * g(nm, 442.0, 16.0, 26.7)
            - 0.065 * g(nm, 501.1, 20.4, 26.2),
        0.821 * g(nm, 568.8, 46.9, 40.5) + 0.286 * g(nm, 530.9, 16.3, 31.1),
        1.217 * g(nm, 437.0, 11.8, 36.0) + 0.681 * g(nm, 459.0, 26.0, 13.8),
    ]
}

/// Linear Rec.709 luminance weights.
const LUMA: [f64; 3] = [0.2126, 0.7152, 0.0722];

/// The colour of a black body at `kelvin` as linear Rec.709 RGB scaled to a
/// luminance of 1, so an emission strength keeps its brightness whatever
/// the temperature (the convention of Blender's light temperature). The
/// temperature is clamped to [`KELVIN_RANGE`].
pub fn blackbody(kelvin: f64) -> [f64; 3] {
    let t = kelvin.clamp(KELVIN_RANGE.0, KELVIN_RANGE.1);
    // Planck's law integrated against the colour matching functions.
    const C2: f64 = 1.438_776_9e-2;
    let mut xyz = [0.0f64; 3];
    let mut nm: f64 = 380.0;
    while nm <= 780.0 {
        let l = nm * 1e-9;
        let p = 1.0 / (l.powi(5) * ((C2 / (l * t)).exp() - 1.0));
        let c = cie_xyz(nm);
        for i in 0..3 {
            xyz[i] += p * c[i];
        }
        nm += 2.0;
    }
    let [x, y, z] = xyz;
    let rgb = [
        (3.240_454_2 * x - 1.537_138_5 * y - 0.498_531_4 * z).max(0.0),
        (-0.969_266 * x + 1.876_010_8 * y + 0.041_556 * z).max(0.0),
        (0.055_643_4 * x - 0.204_025_9 * y + 1.057_225_2 * z).max(0.0),
    ];
    let lum = rgb[0] * LUMA[0] + rgb[1] * LUMA[1] + rgb[2] * LUMA[2];
    rgb.map(|c| c / lum)
}

/// What an image map holds, guessed from its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapRole {
    Color,
    Normal,
    /// Height, bump or displacement: grey values for a Bump node.
    Bump,
    Roughness,
    /// Glossiness or smoothness: inverted roughness (gloss-based workflows,
    /// FBX ShininessExponent).
    Gloss,
    Metallic,
    Opacity,
    Specular,
    Occlusion,
    Emission,
}

impl MapRole {
    /// True when the pixels are data and must be read as Non-Color; None
    /// when it depends on the material (specular maps can be either).
    pub fn is_data(self) -> Option<bool> {
        match self {
            MapRole::Color | MapRole::Emission => Some(false),
            MapRole::Specular => None,
            _ => Some(true),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            MapRole::Color => "color",
            MapRole::Normal => "normal",
            MapRole::Bump => "bump",
            MapRole::Roughness => "roughness",
            MapRole::Gloss => "gloss",
            MapRole::Metallic => "metallic",
            MapRole::Opacity => "opacity",
            MapRole::Specular => "specular",
            MapRole::Occlusion => "occlusion",
            MapRole::Emission => "emission",
        }
    }
}

const ROLE_TOKENS: &[(&str, MapRole)] = &[
    ("normal", MapRole::Normal),
    ("normals", MapRole::Normal),
    ("normalmap", MapRole::Normal),
    ("normalgl", MapRole::Normal),
    ("normaldx", MapRole::Normal),
    ("nrm", MapRole::Normal),
    ("nor", MapRole::Normal),
    ("nrml", MapRole::Normal),
    ("norm", MapRole::Normal),
    ("bump", MapRole::Bump),
    ("bumpmap", MapRole::Bump),
    ("height", MapRole::Bump),
    ("heightmap", MapRole::Bump),
    ("disp", MapRole::Bump),
    ("displace", MapRole::Bump),
    ("displacement", MapRole::Bump),
    ("rough", MapRole::Roughness),
    ("roughness", MapRole::Roughness),
    ("rgh", MapRole::Roughness),
    ("gloss", MapRole::Gloss),
    ("glossiness", MapRole::Gloss),
    ("glossy", MapRole::Gloss),
    ("smoothness", MapRole::Gloss),
    ("shininess", MapRole::Gloss),
    ("metal", MapRole::Metallic),
    ("metallic", MapRole::Metallic),
    ("metalness", MapRole::Metallic),
    ("opacity", MapRole::Opacity),
    ("opac", MapRole::Opacity),
    ("alpha", MapRole::Opacity),
    ("transparency", MapRole::Opacity),
    ("cutout", MapRole::Opacity),
    ("spec", MapRole::Specular),
    ("specular", MapRole::Specular),
    ("refl", MapRole::Specular),
    ("reflection", MapRole::Specular),
    ("ao", MapRole::Occlusion),
    ("occlusion", MapRole::Occlusion),
    ("ambientocclusion", MapRole::Occlusion),
    ("cavity", MapRole::Occlusion),
    ("emission", MapRole::Emission),
    ("emissive", MapRole::Emission),
    ("emit", MapRole::Emission),
    ("selfillum", MapRole::Emission),
    ("diffuse", MapRole::Color),
    ("diff", MapRole::Color),
    ("albedo", MapRole::Color),
    ("basecolor", MapRole::Color),
    ("color", MapRole::Color),
    ("colour", MapRole::Color),
    ("col", MapRole::Color),
];

/// Guesses what a map holds from an image or file name such as
/// "Brick_Normal_4K.png", "oak-gloss.jpg" or "TilesRoughness". Directories
/// and the extension are ignored; the last recognised word wins, since the
/// role is usually a suffix.
pub fn map_role(name: &str) -> Option<MapRole> {
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let stem = match file.rsplit_once('.') {
        Some((s, ext))
            if !s.is_empty()
                && (1..=4).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
                && ext.chars().any(|c| c.is_ascii_alphabetic()) =>
        {
            s
        }
        _ => file,
    };
    // Split on separators and camelCase humps.
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in stem.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        cur.push(ch.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    // "base color" and "ambient occlusion" written as two words.
    for w in words.iter().rev() {
        let w = w.trim_end_matches(|c: char| c.is_ascii_digit());
        if let Some((_, role)) = ROLE_TOKENS.iter().find(|(t, _)| *t == w) {
            return Some(*role);
        }
    }
    None
}

/// Where an image texture's Color output goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    /// A colour input of a shader (base colour, emission colour, tints).
    Color,
    /// Another value or vector input of a shader or a Displacement node.
    Data,
    /// A shader's Normal input, directly.
    Normal,
    /// The Color input of a Normal Map node.
    NormalMap,
    /// The Height input of a Bump node.
    BumpHeight,
    /// The Roughness input of a Principled BSDF, directly.
    Roughness,
    /// The Alpha input of a Principled BSDF, directly.
    Alpha,
    /// Any other node (mix, math, ramp, ...): left alone.
    Other,
}

impl Feed {
    fn is_data(self) -> bool {
        !matches!(self, Feed::Color | Feed::Other)
    }
}

/// One repair the material needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fix {
    /// Read the image as Non-Color: its pixels are data.
    NonColor,
    /// Read the image as sRGB: it is a colour map marked Non-Color.
    Srgb,
    /// Put a Normal Map node between the image and the Normal input(s).
    NormalMapNode,
    /// Put a Bump node between a height map and the Normal input(s).
    BumpNode,
    /// Invert a glossiness map before it drives Roughness.
    InvertGloss,
    /// Wire an unconnected opacity map into Alpha.
    LinkAlpha,
}

impl Fix {
    pub fn name(self) -> &'static str {
        match self {
            Fix::NonColor => "non_color",
            Fix::Srgb => "srgb",
            Fix::NormalMapNode => "normal_map_node",
            Fix::BumpNode => "bump_node",
            Fix::InvertGloss => "invert_gloss",
            Fix::LinkAlpha => "link_alpha",
        }
    }
}

/// An image texture node of a material as the repair rules see it.
#[derive(Debug, Clone, Default)]
pub struct ImageUse {
    /// The role guessed from the image, file or node name.
    pub role: Option<MapRole>,
    /// The image is read as Non-Color now.
    pub non_color: bool,
    /// Float images (EXR, HDR) stay linear: never switched to sRGB.
    pub float: bool,
    /// Where the Color output goes; empty when it is not connected.
    pub feeds: Vec<Feed>,
    /// The material's Principled BSDF has nothing on Normal.
    pub normal_free: bool,
    /// ... nothing on Roughness.
    pub roughness_free: bool,
    /// ... nothing on Alpha.
    pub alpha_free: bool,
}

/// The repairs one image texture node needs, in the order to apply them.
/// The rules, made for FBX and OBJ imports from other DCC applications:
/// - data maps (normal, bump, roughness, gloss, metallic, opacity,
///   occlusion; or unnamed maps that only feed data inputs) become
///   Non-Color, unless they also feed a colour input;
/// - colour maps (named diffuse, albedo, base colour, emission) read as
///   Non-Color become sRGB, unless they are float images or feed data;
/// - a normal map wired straight into Normal or into a Bump node's Height,
///   or left unconnected while Normal is free, gets a Normal Map node;
/// - a bump or height map wired into Normal or a Normal Map node gets a
///   Bump node;
/// - a gloss map wired straight into Roughness, or unconnected while
///   Roughness is free, is inverted;
/// - an unconnected opacity map goes into a free Alpha.
pub fn repair_plan(u: &ImageUse) -> Vec<Fix> {
    let mut fixes = Vec::new();
    let any_color = u.feeds.contains(&Feed::Color);
    let any_data = u.feeds.iter().any(|f| f.is_data());
    let data = match u.role.and_then(MapRole::is_data) {
        Some(d) => Some(d),
        None if !u.feeds.is_empty() && u.feeds.iter().all(|f| f.is_data()) => Some(true),
        None => None,
    };
    if data == Some(true) && !any_color && !u.non_color {
        fixes.push(Fix::NonColor);
    }
    if matches!(u.role, Some(MapRole::Color | MapRole::Emission))
        && u.non_color
        && !u.float
        && any_color
        && !any_data
    {
        fixes.push(Fix::Srgb);
    }
    let has = |f: Feed| u.feeds.contains(&f);
    let unlinked = u.feeds.is_empty();
    match u.role {
        Some(MapRole::Normal)
            if has(Feed::Normal) || has(Feed::BumpHeight) || (unlinked && u.normal_free) =>
        {
            fixes.push(Fix::NormalMapNode)
        }
        Some(MapRole::Bump) if has(Feed::Normal) || has(Feed::NormalMap) => {
            fixes.push(Fix::BumpNode)
        }
        Some(MapRole::Gloss) if has(Feed::Roughness) || (unlinked && u.roughness_free) => {
            fixes.push(Fix::InvertGloss)
        }
        Some(MapRole::Opacity) if unlinked && u.alpha_free => fixes.push(Fix::LinkAlpha),
        _ => {}
    }
    fixes
}

/// Tile numbers of a UDIM set and the file path of each, from a path with
/// a `<UDIM>` (1001, 1002, ...) or `<UVTILE>` (u1_v1, u2_v1, ...) token.
/// None when the path has neither token.
pub fn udim_tile_path(path: &str, tile: u32) -> Option<String> {
    if path.contains("<UDIM>") {
        return Some(path.replace("<UDIM>", &tile.to_string()));
    }
    if path.contains("<UVTILE>") {
        let i = tile.saturating_sub(1001);
        return Some(path.replace("<UVTILE>", &format!("u{}_v{}", i % 10 + 1, i / 10 + 1)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luma(c: [f64; 3]) -> f64 {
        c[0] * LUMA[0] + c[1] * LUMA[1] + c[2] * LUMA[2]
    }

    #[test]
    fn blackbody_6500k_is_near_neutral_and_3000k_is_warm() {
        let d65 = blackbody(6500.0);
        assert!((luma(d65) - 1.0).abs() < 1e-9);
        for c in d65 {
            assert!((c - 1.0).abs() < 0.06, "{d65:?}");
        }
        let warm = blackbody(3000.0);
        assert!((luma(warm) - 1.0).abs() < 1e-9);
        assert!(warm[0] > warm[1] && warm[1] > warm[2], "{warm:?}");
        // Blender 5.2.1 Light.temperature_color at 3000 K: (1.771, 0.844, 0.272).
        for (got, want) in warm.iter().zip([1.771, 0.844, 0.272]) {
            assert!((got - want).abs() < 0.03, "{warm:?}");
        }
        let cold = blackbody(10000.0);
        assert!(cold[2] > cold[1] && cold[1] > cold[0], "{cold:?}");
        // Out-of-range temperatures are clamped.
        assert_eq!(blackbody(100.0), blackbody(800.0));
        assert_eq!(blackbody(1e6), blackbody(20000.0));
    }

    #[test]
    fn map_roles_from_names() {
        let cases = [
            ("Brick_normal.png", Some(MapRole::Normal)),
            ("brick_Normal_4K.png", Some(MapRole::Normal)),
            ("C:\\maps\\Oak_NRM.jpg", Some(MapRole::Normal)),
            ("TilesRoughness", Some(MapRole::Roughness)),
            ("oak-gloss.jpg", Some(MapRole::Gloss)),
            ("Oak_Glossiness.tif", Some(MapRole::Gloss)),
            ("leaf_opacity.png", Some(MapRole::Opacity)),
            ("Wall_Bump.jpg", Some(MapRole::Bump)),
            ("rock_height.exr", Some(MapRole::Bump)),
            ("Steel_Metalness.png", Some(MapRole::Metallic)),
            ("Wood_BaseColor.png", Some(MapRole::Color)),
            ("wood_diffuse_2.jpg", Some(MapRole::Color)),
            ("tile_AO.png", Some(MapRole::Occlusion)),
            ("lamp_emissive.png", Some(MapRole::Emission)),
            ("smooth_concrete_diffuse.png", Some(MapRole::Color)),
            ("Image Texture.001", None),
            ("photo.png", None),
        ];
        for (name, role) in cases {
            assert_eq!(map_role(name), role, "{name}");
        }
    }

    fn plan(role: Option<MapRole>, non_color: bool, feeds: &[Feed]) -> Vec<Fix> {
        repair_plan(&ImageUse {
            role,
            non_color,
            feeds: feeds.to_vec(),
            normal_free: true,
            roughness_free: true,
            alpha_free: true,
            ..Default::default()
        })
    }

    /// (role, Non-Color now, feeds) -> fixes
    type Rule<'a> = (Option<MapRole>, bool, &'a [Feed], &'a [Fix]);

    #[test]
    fn repair_rule_table() {
        use Fix::*;
        use MapRole as R;
        let table: &[Rule<'_>] = &[
            // A normal map read as sRGB and wired straight into Normal.
            (
                Some(R::Normal),
                false,
                &[Feed::Normal],
                &[NonColor, NormalMapNode],
            ),
            // Already correct.
            (Some(R::Normal), true, &[Feed::NormalMap], &[]),
            // A normal map behind a Bump node.
            (Some(R::Normal), true, &[Feed::BumpHeight], &[NormalMapNode]),
            // An unconnected normal map.
            (Some(R::Normal), true, &[], &[NormalMapNode]),
            // A height map in a Normal Map node (OBJ map_Bump, FBX Bump).
            (
                Some(R::Bump),
                false,
                &[Feed::NormalMap],
                &[NonColor, BumpNode],
            ),
            (Some(R::Bump), true, &[Feed::BumpHeight], &[]),
            // FBX ShininessExponent lands on Roughness unchanged.
            (
                Some(R::Gloss),
                false,
                &[Feed::Roughness],
                &[NonColor, InvertGloss],
            ),
            (Some(R::Gloss), true, &[Feed::Other], &[]),
            (Some(R::Roughness), false, &[Feed::Roughness], &[NonColor]),
            (Some(R::Opacity), false, &[], &[NonColor, LinkAlpha]),
            (Some(R::Opacity), true, &[Feed::Alpha], &[]),
            // Colour maps.
            (Some(R::Color), true, &[Feed::Color], &[Srgb]),
            (Some(R::Color), false, &[Feed::Color], &[]),
            (Some(R::Color), true, &[], &[]),
            // Named data but used as colour: a conflict, left alone.
            (Some(R::Normal), false, &[Feed::Color], &[]),
            // Unnamed maps go by what they feed.
            (None, false, &[Feed::Roughness, Feed::Data], &[NonColor]),
            (None, false, &[Feed::Color], &[]),
            (None, false, &[Feed::Other], &[]),
            (None, true, &[Feed::Color], &[]),
            // Specular maps are colour or data depending on the socket.
            (Some(R::Specular), false, &[Feed::Data], &[NonColor]),
            (Some(R::Specular), false, &[Feed::Color], &[]),
        ];
        for (role, nc, feeds, want) in table {
            assert_eq!(&plan(*role, *nc, feeds), want, "{role:?} {nc} {feeds:?}");
        }
        // Occupied sockets are not taken over by unconnected maps.
        let busy = ImageUse {
            role: Some(R::Opacity),
            non_color: true,
            ..Default::default()
        };
        assert!(repair_plan(&busy).is_empty());
        // Float colour maps stay linear.
        let exr = ImageUse {
            role: Some(R::Color),
            non_color: true,
            float: true,
            feeds: vec![Feed::Color],
            ..Default::default()
        };
        assert!(repair_plan(&exr).is_empty());
    }

    #[test]
    fn udim_paths() {
        assert_eq!(
            udim_tile_path("/t/wall.<UDIM>.png", 1012).as_deref(),
            Some("/t/wall.1012.png")
        );
        assert_eq!(
            udim_tile_path("/t/wall_<UVTILE>.png", 1012).as_deref(),
            Some("/t/wall_u2_v2.png")
        );
        assert_eq!(udim_tile_path("/t/wall.png", 1001), None);
    }
}
