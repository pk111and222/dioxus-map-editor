//! Deterministic procedural terrain relief and cartographic surface fills for closed regions.
//!
//! Surface metadata lives in each object's `map:surface` extension (schema-1 compatible).
//! Rendering generates self-contained, deterministic PNG data URIs clipped by exact vector
//! paths, so live canvases and standalone SVG exports stay pixel-identical with zero external
//! image assets.

use crate::{
    command::Command,
    document::{MapObject, MapSnapshot, ObjectId},
    error::{MapError, MapResult},
    geometry::{PathNode, Point},
    scene,
};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, VecDeque},
    fmt::Write,
};

/// Object extension key storing versioned region surface metadata.
pub const EXTENSION_KEY: &str = "map:surface";
/// Current surface metadata payload version.
pub const SURFACE_VERSION: u32 = 1;

/// Maximum raster dimension (longest edge in pixels) for bounded region relief.
const MAX_RASTER_DIM: usize = 420;
/// Minimum raster dimension for tiny islands so relief stays silky smooth.
const MIN_RASTER_DIM: usize = 160;
/// World-space span above which a region switches to seamless periodic tiling
/// (for unbounded background ground sheets).
const MAX_BOUNDED_EXTENT: f64 = 2400.0;
/// Periodic tile size in world units for unbounded ground sheets.
const TILE_WORLD_SIZE: f64 = 512.0;
/// Periodic tile resolution in pixels.
const TILE_PIXELS: usize = 256;
/// Maximum cached raster data URIs per thread.
const CACHE_CAPACITY: usize = 64;

/// Cartographic surface texture style for a closed region.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceKind {
    /// Clean solid vector fill with no procedural texture.
    Flat,
    /// Shaded cartographic relief with coastal slope, mountain spines and directional lighting.
    #[default]
    Relief,
    /// Dramatic alpine ranges with sharp ridged peaks and snow-dusted crests.
    Mountains,
    /// Soft, rolling highland swells and sunlit ridges.
    Hills,
    /// Gentle meadow topography with painterly grass dappling.
    Grassland,
    /// Overhead dappled woodland canopy clusters with crown shading.
    Forest,
    /// Bathymetric coastal shallows deepening inland with gentle surface ripples.
    Water,
    /// Wind-sculpted asymmetric sand dunes with sunlit crests and shaded slip faces.
    Desert,
    /// Low wetland hummocks, shallow reflective pools and reed-bed strokes.
    Marsh,
    /// Windswept glacial snowfields with crisp frost-blue crevices.
    Tundra,
    /// Organic classic cartographic street quarters, roofs and cast shadows.
    City,
}

impl SurfaceKind {
    /// All built-in surface kinds in recommended picker order.
    pub const ALL: [Self; 11] = [
        Self::Relief,
        Self::Mountains,
        Self::Hills,
        Self::Grassland,
        Self::Forest,
        Self::Water,
        Self::Desert,
        Self::Marsh,
        Self::Tundra,
        Self::City,
        Self::Flat,
    ];

    /// Stable machine key matching serialization.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Relief => "relief",
            Self::Mountains => "mountains",
            Self::Hills => "hills",
            Self::Grassland => "grassland",
            Self::Forest => "forest",
            Self::Water => "water",
            Self::Desert => "desert",
            Self::Marsh => "marsh",
            Self::Tundra => "tundra",
            Self::City => "city",
        }
    }

    /// Default English display name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Flat => "Solid",
            Self::Relief => "Shaded relief",
            Self::Mountains => "Mountains",
            Self::Hills => "Hills",
            Self::Grassland => "Grassland",
            Self::Forest => "Woodland",
            Self::Water => "Water",
            Self::Desert => "Desert",
            Self::Marsh => "Marsh",
            Self::Tundra => "Tundra",
            Self::City => "City",
        }
    }

    /// Parse from a stable key.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "flat" => Some(Self::Flat),
            "relief" => Some(Self::Relief),
            "mountains" => Some(Self::Mountains),
            "hills" => Some(Self::Hills),
            "grassland" => Some(Self::Grassland),
            "forest" => Some(Self::Forest),
            "water" => Some(Self::Water),
            "desert" => Some(Self::Desert),
            "marsh" => Some(Self::Marsh),
            "tundra" => Some(Self::Tundra),
            "city" => Some(Self::City),
            _ => None,
        }
    }

    /// Harmonious default hex fill color for previews and new regions of this kind.
    pub const fn default_fill(self) -> &'static str {
        match self {
            Self::Flat => "#e9e0c6",
            Self::Relief => "#eae1c7",
            Self::Mountains => "#d7cfc0",
            Self::Hills => "#dfd9bc",
            Self::Grassland => "#d6e0be",
            Self::Forest => "#b7c9a3",
            Self::Water => "#a3c0ce",
            Self::Desert => "#e9d4a6",
            Self::Marsh => "#bac7b3",
            Self::Tundra => "#e2ebf0",
            Self::City => "#dfd2bd",
        }
    }
}

/// Versioned procedural surface configuration stored in `object.extensions["map:surface"]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionSurface {
    /// Extension format version (currently `1`).
    pub version: u32,
    /// Procedural surface style.
    pub kind: SurfaceKind,
    /// Deterministic seed controlling ridge layout and texture pattern.
    pub seed: u64,
    /// Shading intensity multiplier (`0.0..=2.0`, default `1.0`).
    #[serde(default = "default_one")]
    pub relief: f64,
    /// Feature scale multiplier (`0.25..=4.0`, default `1.0`).
    #[serde(default = "default_one")]
    pub scale: f64,
}

fn default_one() -> f64 {
    1.0
}

impl Default for RegionSurface {
    fn default() -> Self {
        Self::new(SurfaceKind::Relief, 1)
    }
}

impl RegionSurface {
    /// Construct a validated v1 region surface with default relief and scale.
    pub fn new(kind: SurfaceKind, seed: u64) -> Self {
        Self {
            version: SURFACE_VERSION,
            kind,
            seed,
            relief: 1.0,
            scale: 1.0,
        }
    }

    /// Return a copy with a different deterministic seed.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Validate version and numeric bounds.
    pub fn validate(&self) -> MapResult<()> {
        if self.version != SURFACE_VERSION
            || !self.relief.is_finite()
            || !(0.0..=2.0).contains(&self.relief)
            || !self.scale.is_finite()
            || !(0.25..=4.0).contains(&self.scale)
        {
            return Err(MapError::Invalid("region surface".into()));
        }
        Ok(())
    }
}

/// Read an object's validated region surface metadata, if present.
pub fn surface(object: &MapObject) -> Option<RegionSurface> {
    let parsed: RegionSurface =
        serde_json::from_value(object.extensions.get(EXTENSION_KEY)?.clone()).ok()?;
    parsed.validate().ok()?;
    Some(parsed)
}

/// Set validated surface metadata on an object without disturbing other extensions.
pub fn set_surface(object: &mut MapObject, config: RegionSurface) -> MapResult<()> {
    config.validate()?;
    object
        .extensions
        .insert(EXTENSION_KEY.into(), serde_json::to_value(config)?);
    Ok(())
}

/// Remove explicit surface metadata from an object (reverting to style defaults).
pub fn clear_surface(object: &mut MapObject) {
    object.extensions.remove(EXTENSION_KEY);
}

/// Deterministic fallback surface derived from a semantic paint role and stable object ID.
pub fn default_surface_for_role(role: &str, id: &ObjectId) -> Option<RegionSurface> {
    let kind = match role {
        "land" => SurfaceKind::Relief,
        "water" | "lake" => SurfaceKind::Water,
        "mountain" => SurfaceKind::Mountains,
        "forest" => SurfaceKind::Forest,
        _ => return None,
    };
    Some(RegionSurface::new(kind, seed_from_id(&id.0)))
}

/// Resolve the active surface for a closed region object given the current style's `terrain_relief` flag.
///
/// Explicit `map:surface` metadata always takes precedence; `SurfaceKind::Flat` suppresses
/// style-supplied relief.
pub fn effective_surface(object: &MapObject, terrain_relief: bool) -> Option<RegionSurface> {
    if let Some(explicit) = surface(object) {
        return (explicit.kind != SurfaceKind::Flat).then_some(explicit);
    }
    if terrain_relief {
        default_surface_for_role(&object.paint.role, &object.id)
    } else {
        None
    }
}

/// Apply or clear surface metadata on selected closed regions as one undoable transaction.
///
/// Rejects mixed non-closed-path, missing, hidden, or locked selections atomically.
pub fn apply_surface(
    snapshot: &MapSnapshot,
    ids: &BTreeSet<ObjectId>,
    config: Option<RegionSurface>,
) -> MapResult<Vec<Command>> {
    if let Some(ref c) = config {
        c.validate()?;
    }
    let mut commands = Vec::new();
    for (offset, id) in ids.iter().enumerate() {
        let (index, original) = snapshot
            .document
            .objects
            .iter()
            .enumerate()
            .find(|(_, o)| &o.id == id)
            .ok_or_else(|| MapError::Missing(id.to_string()))?;
        if !scene::editable(snapshot, original) {
            return Err(MapError::ReadOnly);
        }
        if !matches!(
            original.geometry,
            crate::document::Geometry::Path { closed: true, .. }
        ) {
            return Err(MapError::Invalid(
                "surface styling requires closed path regions".into(),
            ));
        }
        let mut object = original.clone();
        match &config {
            Some(c) => {
                // Give each object in a multi-selection a deterministic unique offset
                // while preserving exact seed for single-object updates.
                let mut item = c.clone();
                if offset > 0 {
                    item.seed = mix64(item.seed ^ (offset as u64).wrapping_mul(0x9e37_79b9));
                }
                set_surface(&mut object, item)?;
            }
            None => clear_surface(&mut object),
        }
        commands.push(Command::PutObject { object, index });
    }
    Ok(commands)
}

/// Render a deterministic square PNG data URI (`data:image/png;base64,...`) suitable for UI
/// surface style swatches and pickers.
pub fn preview_data_uri(kind: SurfaceKind, fill: &str, seed: u64, size: u32) -> String {
    let dim = size.clamp(16, 192) as usize;
    let rgb = parse_hex_rgb(fill)
        .unwrap_or_else(|| parse_hex_rgb(kind.default_fill()).unwrap_or([234.0, 225.0, 199.0]));
    let key = hash_preview_key(kind, rgb, seed, dim);
    if let Some(cached) = cache_get(key) {
        return cached;
    }
    let uri = if kind == SurfaceKind::Flat {
        let pixel = [clamp_u8(rgb[0]), clamp_u8(rgb[1]), clamp_u8(rgb[2])];
        let mut pixels = Vec::with_capacity(dim * dim * 3);
        for _ in 0..dim * dim {
            pixels.extend_from_slice(&pixel);
        }
        encode_rgb_png_data_uri(dim, dim, &pixels)
    } else {
        let mut pixels = render_preview_pixels(kind, rgb, seed, dim);
        // Flip vertically so HTML <img> (Y-down) matches the SVG world (Y-up + scale(1 -1)) lighting.
        flip_rgb_rows(dim, dim, &mut pixels);
        encode_rgb_png_data_uri(dim, dim, &pixels)
    };
    cache_put(key, uri.clone());
    uri
}

/// Render the clipped procedural surface SVG fragment for a committed closed path.
pub(crate) fn render_region_svg(
    id: &ObjectId,
    prefix: &str,
    nodes: &[PathNode],
    path_d: &str,
    fill: &str,
    config: &RegionSurface,
) -> Option<String> {
    if config.kind == SurfaceKind::Flat {
        return None;
    }
    let fill_rgb = parse_hex_rgb(fill)?;
    let poly = scene::flatten_path(nodes, true);
    if poly.len() < 3 {
        return None;
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for p in &poly {
        if !p.is_finite() {
            return None;
        }
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    let world_w = max_x - min_x;
    let world_h = max_y - min_y;
    if !world_w.is_finite() || !world_h.is_finite() || world_w < 1.0 || world_h < 1.0 {
        return None;
    }

    let safe_id = safe_object_token(prefix, &id.0);

    // Unbounded/huge ground sheets (e.g., Mainland base rectangles) use seamless toroidal tiles.
    if world_w > MAX_BOUNDED_EXTENT || world_h > MAX_BOUNDED_EXTENT {
        let tile_world = TILE_WORLD_SIZE * config.scale;
        let cache_key = hash_tile_key(config, fill_rgb);
        let uri = cache_get(cache_key).unwrap_or_else(|| {
            let pixels = render_periodic_tile(config, fill_rgb, TILE_PIXELS);
            let encoded = encode_rgb_png_data_uri(TILE_PIXELS, TILE_PIXELS, &pixels);
            cache_put(cache_key, encoded.clone());
            encoded
        });
        let pat_id = format!("{safe_id}-pat");
        let mut out = String::with_capacity(uri.len() + path_d.len() + 280);
        let _ = write!(
            out,
            "<defs><pattern id=\"{pat_id}\" width=\"{tile_world:.2}\" height=\"{tile_world:.2}\" patternUnits=\"userSpaceOnUse\"><image href=\"{uri}\" width=\"{tile_world:.2}\" height=\"{tile_world:.2}\" preserveAspectRatio=\"none\"/></pattern></defs><path data-surface=\"{}\" d=\"{path_d}\" fill=\"url(#{pat_id})\" stroke=\"none\"/>",
            config.kind.key(),
        );
        return Some(out);
    }

    // Bounded regions: compute tight aspect-preserving raster with 1-pixel exterior padding for EDT.
    let max_span = world_w.max(world_h);
    let target = (max_span * 0.95)
        .round()
        .clamp(MIN_RASTER_DIM as f64, MAX_RASTER_DIM as f64);
    let cell = (max_span / target).max(0.25);
    let inner_w = ((world_w / cell).ceil() as usize).clamp(16, MAX_RASTER_DIM);
    let inner_h = ((world_h / cell).ceil() as usize).clamp(16, MAX_RASTER_DIM);
    let w = inner_w + 2;
    let h = inner_h + 2;
    let img_x = min_x - cell;
    let img_y = min_y - cell;
    let img_w = w as f64 * cell;
    let img_h = h as f64 * cell;

    let grid = RasterGrid {
        origin_x: img_x,
        origin_y: img_y,
        cell,
        w,
        h,
    };
    let cache_key = hash_region_key(&poly, config, fill_rgb, w, h);
    let uri = cache_get(cache_key).unwrap_or_else(|| {
        let pixels = render_bounded_region(&poly, config, fill_rgb, grid);
        let encoded = encode_rgb_png_data_uri(w, h, &pixels);
        cache_put(cache_key, encoded.clone());
        encoded
    });

    let clip_id = format!("{safe_id}-clip");
    let mut out = String::with_capacity(uri.len() + path_d.len() + 260);
    let _ = write!(
        out,
        "<defs><clipPath id=\"{clip_id}\"><path d=\"{path_d}\"/></clipPath></defs><image data-surface=\"{}\" x=\"{img_x:.2}\" y=\"{img_y:.2}\" width=\"{img_w:.2}\" height=\"{img_h:.2}\" preserveAspectRatio=\"none\" clip-path=\"url(#{clip_id})\" href=\"{uri}\"/>",
        config.kind.key(),
    );
    Some(out)
}

// ---------------------------------------------------------------------------
// Deterministic noise & mathematical helpers
// ---------------------------------------------------------------------------

pub(crate) fn seed_from_id(id: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    mix64(h)
}

#[inline]
fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[inline]
fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    if edge1 <= edge0 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn quintic(t: f64) -> f64 {
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

#[inline]
fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

#[inline]
fn lerp_rgb(a: [f64; 3], b: [f64; 3], t: f64) -> [f64; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        lerp(a[0], b[0], t),
        lerp(a[1], b[1], t),
        lerp(a[2], b[2], t),
    ]
}

#[inline]
fn clamp_u8(v: f64) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

/// 2D C² gradient noise with optional integer wrap period (`0` = non-periodic).
#[derive(Clone, Copy)]
struct Field {
    seed: u64,
}

impl Field {
    fn new(seed: u64) -> Self {
        Self { seed: mix64(seed) }
    }

    #[inline]
    fn hash2(&self, ix: i64, iy: i64, salt: u64, period: i64) -> u64 {
        let (x, y) = if period > 0 {
            (ix.rem_euclid(period), iy.rem_euclid(period))
        } else {
            (ix, iy)
        };
        mix64(
            self.seed
                ^ mix64(
                    (x as u64)
                        .wrapping_mul(0x9e37_79b1_85eb_ca87)
                        .wrapping_add((y as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f))
                        .wrapping_add(salt.wrapping_mul(0x1656_67b1_9e37_79f9)),
                ),
        )
    }

    #[inline]
    fn grad_dot(&self, ix: i64, iy: i64, fx: f64, fy: f64, salt: u64, period: i64) -> f64 {
        let h = self.hash2(ix, iy, salt, period);
        // 16 uniform unit-circle directions for smooth, isotropic slopes.
        let idx = (h & 15) as usize;
        const D45: f64 = std::f64::consts::FRAC_1_SQRT_2;
        const COS16: [f64; 16] = [
            1.0,
            0.923_879_532_5,
            D45,
            0.382_683_432_4,
            0.0,
            -0.382_683_432_4,
            -D45,
            -0.923_879_532_5,
            -1.0,
            -0.923_879_532_5,
            -D45,
            -0.382_683_432_4,
            0.0,
            0.382_683_432_4,
            D45,
            0.923_879_532_5,
        ];
        const SIN16: [f64; 16] = [
            0.0,
            0.382_683_432_4,
            D45,
            0.923_879_532_5,
            1.0,
            0.923_879_532_5,
            D45,
            0.382_683_432_4,
            0.0,
            -0.382_683_432_4,
            -D45,
            -0.923_879_532_5,
            -1.0,
            -0.923_879_532_5,
            -D45,
            -0.382_683_432_4,
        ];
        COS16[idx] * fx + SIN16[idx] * fy
    }

    /// Single-octave C² gradient noise in approximately `-1..1`.
    fn grad(&self, x: f64, y: f64, salt: u64, period: i64) -> f64 {
        let x0 = x.floor();
        let y0 = y.floor();
        let fx = x - x0;
        let fy = y - y0;
        let sx = quintic(fx);
        let sy = quintic(fy);
        let ix = x0 as i64;
        let iy = y0 as i64;
        let n00 = self.grad_dot(ix, iy, fx, fy, salt, period);
        let n10 = self.grad_dot(ix + 1, iy, fx - 1.0, fy, salt, period);
        let n01 = self.grad_dot(ix, iy + 1, fx, fy - 1.0, salt, period);
        let n11 = self.grad_dot(ix + 1, iy + 1, fx - 1.0, fy - 1.0, salt, period);
        let top = lerp(n00, n10, sx);
        let bot = lerp(n01, n11, sx);
        lerp(top, bot, sy) * 1.414
    }

    /// Standard multi-octave FBM in approximately `-1..1`.
    fn fbm(&self, x: f64, y: f64, octaves: u64, salt: u64, base_period: i64) -> f64 {
        let (mut sum, mut amp, mut freq, mut norm) = (0.0, 1.0, 1.0, 0.0);
        for o in 0..octaves {
            let p = if base_period > 0 { base_period << o } else { 0 };
            let ox = if base_period > 0 {
                0.0
            } else {
                o as f64 * 13.7
            };
            let oy = if base_period > 0 { 0.0 } else { o as f64 * 7.3 };
            sum += amp * self.grad(x * freq + ox, y * freq - oy, salt + o * 31, p);
            norm += amp;
            amp *= 0.5;
            freq *= 2.0;
        }
        if norm > 0.0 {
            sum / norm
        } else {
            0.0
        }
    }

    /// Musgrave-style ridged multifractal in `0..1`, producing sinuous mountain spines.
    fn ridged(&self, x: f64, y: f64, octaves: u64, salt: u64, base_period: i64) -> f64 {
        let (mut sum, mut amp, mut freq, mut norm, mut weight) = (0.0, 0.5, 1.0, 0.0, 1.0);
        for o in 0..octaves {
            let p = if base_period > 0 { base_period << o } else { 0 };
            let ox = if base_period > 0 {
                0.0
            } else {
                o as f64 * 19.1
            };
            let oy = if base_period > 0 {
                0.0
            } else {
                o as f64 * 11.4
            };
            let mut signal = 1.0
                - self
                    .grad(x * freq + ox, y * freq + oy, salt + o * 47, p)
                    .abs();
            signal = signal.clamp(0.0, 1.0);
            signal *= signal;
            signal *= weight;
            weight = (signal * 1.9).clamp(0.15, 1.0);
            sum += signal * amp;
            norm += amp;
            amp *= 0.5;
            freq *= 2.0;
        }
        if norm > 0.0 {
            (sum / norm).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Worley cellular distance `(f1, cell_hash)` for organic canopy domes and city blocks.
    fn worley(&self, x: f64, y: f64, salt: u64, period: i64) -> (f64, f64, u64) {
        let ix = x.floor() as i64;
        let iy = y.floor() as i64;
        let mut f1 = f64::INFINITY;
        let mut f2 = f64::INFINITY;
        let mut best_hash = 0u64;
        for dy in -1..=1 {
            for dx in -1..=1 {
                let cx = ix + dx;
                let cy = iy + dy;
                let h = self.hash2(cx, cy, salt, period);
                let jx = (h & 0xffff) as f64 / 65535.0;
                let jy = ((h >> 16) & 0xffff) as f64 / 65535.0;
                let px = cx as f64 + 0.14 + jx * 0.72;
                let py = cy as f64 + 0.14 + jy * 0.72;
                let d = (x - px).hypot(y - py);
                if d < f1 {
                    f2 = f1;
                    f1 = d;
                    best_hash = h;
                } else if d < f2 {
                    f2 = d;
                }
            }
        }
        (f1, f2, best_hash)
    }
}

// ---------------------------------------------------------------------------
// Exact scanline rasterization & O(W*H) Euclidean Distance Transform
// ---------------------------------------------------------------------------

fn rasterize_polygon(
    poly: &[Point],
    origin_x: f64,
    origin_y: f64,
    cell: f64,
    w: usize,
    h: usize,
) -> Vec<bool> {
    let mut mask = vec![false; w * h];
    let mut xs = Vec::with_capacity(32);
    let n = poly.len();
    for py in 0..h {
        let wy = origin_y + (py as f64 + 0.5) * cell;
        xs.clear();
        for i in 0..n {
            let a = poly[i];
            let b = poly[(i + 1) % n];
            if (a.y > wy) != (b.y > wy) {
                let x = a.x + (wy - a.y) * (b.x - a.x) / (b.y - a.y);
                xs.push(x);
            }
        }
        if xs.len() < 2 {
            continue;
        }
        xs.sort_by(f64::total_cmp);
        let row = py * w;
        for pair in xs.chunks_exact(2) {
            let start = ((pair[0] - origin_x) / cell - 0.5).ceil().max(0.0) as usize;
            let end = ((pair[1] - origin_x) / cell - 0.5).floor();
            if end < 0.0 {
                continue;
            }
            let end = (end as usize + 1).min(w);
            if start < end {
                for px in start..end {
                    mask[row + px] = true;
                }
            }
        }
    }
    mask
}

/// Felzenszwalb-Huttenlocher exact 1D squared distance transform in O(n).
fn edt_1d(f: &[f64], out: &mut [f64], v: &mut [usize], z: &mut [f64]) {
    let n = f.len();
    if n == 0 {
        return;
    }
    let mut k = 0usize;
    v[0] = 0;
    z[0] = f64::NEG_INFINITY;
    z[1] = f64::INFINITY;
    for q in 1..n {
        let fq = f[q];
        loop {
            let vk = v[k];
            let denom = 2.0 * (q as f64 - vk as f64);
            let s = ((fq + (q * q) as f64) - (f[vk] + (vk * vk) as f64)) / denom;
            if s <= z[k] {
                if k == 0 {
                    v[0] = q;
                    z[1] = f64::INFINITY;
                    break;
                }
                k -= 1;
            } else {
                k += 1;
                v[k] = q;
                z[k] = s;
                z[k + 1] = f64::INFINITY;
                break;
            }
        }
    }
    k = 0;
    for (q, slot) in out.iter_mut().enumerate().take(n) {
        let qf = q as f64;
        while z[k + 1] < qf {
            k += 1;
        }
        let d = qf - v[k] as f64;
        *slot = d * d + f[v[k]];
    }
}

/// Exact Euclidean distance from every interior pixel to the nearest exterior pixel (in world units).
fn interior_distance_field(mask: &[bool], w: usize, h: usize, cell: f64) -> (Vec<f64>, f64) {
    const INF: f64 = 1e12;
    let mut grid = vec![0.0; w * h];
    for (i, &inside) in mask.iter().enumerate() {
        grid[i] = if inside { INF } else { 0.0 };
    }
    let max_dim = w.max(h);
    let mut buf_in = vec![0.0; max_dim];
    let mut buf_out = vec![0.0; max_dim];
    let mut v = vec![0usize; max_dim];
    let mut z = vec![0.0; max_dim + 1];

    // Pass 1: horizontal
    for y in 0..h {
        let row = y * w;
        buf_in[..w].copy_from_slice(&grid[row..row + w]);
        edt_1d(&buf_in[..w], &mut buf_out[..w], &mut v[..w], &mut z[..=w]);
        grid[row..row + w].copy_from_slice(&buf_out[..w]);
    }
    // Pass 2: vertical
    for x in 0..w {
        for y in 0..h {
            buf_in[y] = grid[y * w + x];
        }
        edt_1d(&buf_in[..h], &mut buf_out[..h], &mut v[..h], &mut z[..=h]);
        for y in 0..h {
            grid[y * w + x] = buf_out[y];
        }
    }
    let mut max_dist = 0.0f64;
    for d in &mut grid {
        let world_d = d.max(0.0).sqrt() * cell;
        *d = world_d;
        if world_d > max_dist {
            max_dist = world_d;
        }
    }
    (grid, max_dist)
}

// ---------------------------------------------------------------------------
// Cartographic heightfields & shading pipeline
// ---------------------------------------------------------------------------

struct EvalCtx {
    field: Field,
    kind: SurfaceKind,
    fill: [f64; 3],
    relief: f64,
    scale: f64,
    max_dist: f64,
    periodic: bool,
    period_span: f64,
}

impl EvalCtx {
    /// Sample height and an optional secondary detail value at world coordinates `(wx, wy)`.
    /// Returns `(height, detail)` where `height` drives Sobel directional hillshading.
    fn sample_height(&self, wx: f64, wy: f64, dist: f64) -> (f64, f64) {
        let (ux, uy, p_base) = if self.periodic {
            // Normalize into integer periodic grid units so all octaves wrap seamlessly.
            let p = 4i64;
            (
                wx / self.period_span * p as f64,
                wy / self.period_span * p as f64,
                p,
            )
        } else {
            let freq = 0.0082 / self.scale;
            (wx * freq, wy * freq, 0)
        };

        // Coastal / interior envelope: rises smoothly inland so shorelines stay airy and
        // never form heavy dark bands along the southern edge.
        let coast = if self.periodic {
            1.0
        } else {
            let ramp = (self.max_dist * 0.62).clamp(24.0, 120.0);
            let t = smoothstep(0.0, ramp, dist);
            let rim = smoothstep(0.0, (ramp * 0.18).max(4.0), dist) * 0.14;
            (rim + t.powf(0.85) * 0.86).clamp(0.0, 1.0)
        };

        match self.kind {
            SurfaceKind::Relief => {
                // Organic domain warping bends geological spines into believable arcs.
                let warp_x = self.field.fbm(ux * 0.9, uy * 0.9, 3, 11, p_base) * 0.52;
                let warp_y = self.field.fbm(ux * 0.9, uy * 0.9, 3, 29, p_base) * 0.52;
                let (qx, qy) = (ux + warp_x, uy + warp_y);

                // Regional mountain belt mask: concentrates dramatic ranges while keeping
                // wide calm plains & coastal lowlands (just like classical relief atlases).
                let belt_raw = self.field.fbm(qx * 0.48, qy * 0.48, 3, 53, p_base / 2);
                let belt = smoothstep(-0.08, 0.52, belt_raw);

                let broad = self.field.fbm(qx * 1.0, qy * 1.0, 4, 71, p_base) * 0.5 + 0.5;
                let spine = self.field.ridged(qx * 1.65, qy * 1.65, 5, 101, p_base * 2);
                let crag = self.field.ridged(qx * 3.3, qy * 3.3, 3, 149, p_base * 4);

                let land = 0.08 + broad * 0.28 + spine * (0.20 + 0.72 * belt) + crag * 0.14 * belt;
                let h = coast * land;
                (h, belt * spine)
            }
            SurfaceKind::Mountains => {
                let warp_x = self.field.fbm(ux, uy, 3, 13, p_base) * 0.52;
                let warp_y = self.field.fbm(ux, uy, 3, 37, p_base) * 0.52;
                let (qx, qy) = (ux + warp_x, uy + warp_y);
                let major = self.field.ridged(qx * 1.8, qy * 1.8, 5, 109, p_base * 2);
                let spurs = self.field.ridged(qx * 3.6, qy * 3.6, 4, 173, p_base * 4);
                let valley = self.field.fbm(qx, qy, 3, 61, p_base) * 0.5 + 0.5;
                let h = coast * (0.08 + valley * 0.22 + major.powf(1.1) * 0.92 + spurs * 0.26);
                (h, major)
            }
            SurfaceKind::Hills => {
                let warp_x = self.field.fbm(ux, uy, 2, 17, p_base) * 0.32;
                let warp_y = self.field.fbm(ux, uy, 2, 41, p_base) * 0.32;
                let (qx, qy) = (ux + warp_x, uy + warp_y);
                let swell = self.field.fbm(qx * 2.0, qy * 2.0, 4, 83, p_base * 2) * 0.5 + 0.5;
                let knoll = self.field.fbm(qx * 4.0, qy * 4.0, 3, 127, p_base * 4) * 0.5 + 0.5;
                let h = coast * (0.18 + swell * 0.58 + knoll * 0.20);
                (h, swell)
            }
            SurfaceKind::Grassland => {
                let gentle = self.field.fbm(ux, uy, 3, 89, p_base) * 0.5 + 0.5;
                let meadow = self.field.fbm(ux * 4.0, uy * 4.0, 3, 157, p_base * 4) * 0.5 + 0.5;
                let blades = self.field.grad(ux * 16.0, uy * 8.0, 211, p_base * 16);
                let h = coast * (0.14 + gentle * 0.34 + meadow * 0.08);
                (h, meadow * 0.72 + (blades * 0.5 + 0.5) * 0.28)
            }
            SurfaceKind::Forest => {
                let terrain = self.field.fbm(ux, uy, 3, 97, p_base) * 0.5 + 0.5;
                let (f1, f2, ch) = self.field.worley(ux * 8.0, uy * 8.0, 223, p_base * 8);
                let (s1, _, _) = self.field.worley(ux * 16.0, uy * 16.0, 263, p_base * 16);
                let crown_a = (1.0 - (f1 * 1.45).clamp(0.0, 1.0)).powf(0.75);
                let crown_b = (1.0 - (s1 * 1.55).clamp(0.0, 1.0)).powf(0.8);
                let canopy_gap = smoothstep(0.02, 0.22, f2 - f1);
                let tone = (ch & 255) as f64 / 255.0;
                let canopy = (crown_a * 0.65 + crown_b * 0.35) * (0.45 + 0.55 * canopy_gap);
                let h = coast * (0.14 + terrain * 0.34 + canopy * 0.42);
                (h, canopy * 0.75 + tone * 0.25)
            }
            SurfaceKind::Water => {
                // Depth increases away from the shoreline; anisotropic horizontal wave ripples.
                let depth = if self.periodic {
                    self.field.fbm(ux, uy, 3, 131, p_base) * 0.5 + 0.5
                } else {
                    let shore_ramp = (self.max_dist * 0.55).clamp(14.0, 80.0);
                    smoothstep(0.0, shore_ramp, dist)
                };
                let ripple = self.field.fbm(ux * 4.0, uy * 16.0, 3, 193, p_base * 4);
                let shimmer = self.field.grad(ux * 8.0, uy * 32.0, 241, p_base * 8);
                let h = 0.08 * ripple + 0.03 * shimmer;
                (h, depth)
            }
            SurfaceKind::Desert => {
                // Asymmetric wind-sculpted barchan/transverse dunes (gentle windward, steep leeward).
                let warp = self.field.fbm(ux * 2.0, uy * 2.0, 3, 139, p_base * 2) * 1.35;
                let phase = (ux * 4.0 + uy * 4.0) + warp;
                let frac = phase.rem_euclid(1.0);
                // Asymmetric dune crest at frac = 0.72: broad NW windward slope, steep SE slip face.
                let dune = if frac < 0.72 {
                    smoothstep(0.0, 0.72, frac)
                } else {
                    1.0 - smoothstep(0.72, 1.0, frac)
                };
                let swell = self.field.fbm(ux, uy, 3, 167, p_base) * 0.5 + 0.5;
                let ripple = (phase * 6.0).sin() * 0.035;
                let h = coast * (0.12 + swell * 0.30 + dune * 0.56 + ripple);
                (h, dune)
            }
            SurfaceKind::Marsh => {
                let warp_x = self.field.fbm(ux * 2.0, uy * 2.0, 2, 181, p_base * 2) * 0.3;
                let warp_y = self.field.fbm(ux * 2.0, uy * 2.0, 2, 199, p_base * 2) * 0.3;
                let wetness =
                    self.field
                        .fbm((ux + warp_x) * 4.0, (uy + warp_y) * 4.0, 4, 227, p_base * 4)
                        * 0.5
                        + 0.5;
                let pool = smoothstep(0.46, 0.56, wetness);
                let reeds = self.field.grad(ux * 8.0, uy * 32.0, 271, p_base * 8);
                let h = coast * (0.08 + (1.0 - pool) * 0.20 + reeds * 0.025);
                // Pack pool mask + reed stroke into detail.
                (h, pool * 0.85 + (reeds * 0.5 + 0.5) * 0.15)
            }
            SurfaceKind::Tundra => {
                let warp_x = self.field.fbm(ux, uy, 3, 229, p_base) * 0.35;
                let warp_y = self.field.fbm(ux, uy, 3, 251, p_base) * 0.35;
                let sheet = self.field.fbm(ux + warp_x, uy + warp_y, 4, 277, p_base) * 0.5 + 0.5;
                let drift =
                    self.field
                        .ridged((ux + warp_x) * 4.0, (uy + warp_y) * 2.0, 4, 307, p_base * 4);
                let h = coast * (0.15 + sheet * 0.45 + drift * 0.48);
                (h, drift)
            }
            SurfaceKind::City => {
                // Organic rotated city quarters + dense central roof blocks with street corridors.
                let (_, _, quarter_hash) = self.field.worley(ux * 2.0, uy * 2.0, 313, p_base * 2);
                let angle = if self.periodic {
                    // Preserve periodic tiling by picking 0 or 90 deg quarters on infinite sheets.
                    if quarter_hash & 1 == 0 {
                        0.0
                    } else {
                        std::f64::consts::FRAC_PI_2
                    }
                } else {
                    ((quarter_hash & 31) as f64 / 32.0 - 0.5) * 0.85
                };
                let (sa, ca) = angle.sin_cos();
                let rx = ux * ca - uy * sa;
                let ry = ux * sa + uy * ca;

                let block_scale = 16.0;
                let bx = (rx * block_scale).rem_euclid(1.0);
                let by = (ry * block_scale).rem_euclid(1.0);
                let bix = (rx * block_scale).floor() as i64;
                let biy = (ry * block_scale).floor() as i64;
                let bh = self.field.hash2(bix, biy, 353, p_base * 16);

                // Major avenues every 4 blocks, narrower alleys between blocks.
                let avenue_x = ((rx * block_scale / 4.0).rem_euclid(1.0) - 0.5).abs() > 0.455;
                let avenue_y = ((ry * block_scale / 4.0).rem_euclid(1.0) - 0.5).abs() > 0.455;
                let street =
                    bx < 0.14 || bx > 0.86 || by < 0.14 || by > 0.86 || avenue_x || avenue_y;
                // Courtyard hole in larger blocks for historic European/Asian town feel.
                let courtyard = (bh & 3) == 0 && bx > 0.36 && bx < 0.64 && by > 0.36 && by < 0.64;
                // Taper building density near outer edge of region.
                let density = if self.periodic {
                    0.85
                } else {
                    0.35 + 0.65 * smoothstep(0.0, (self.max_dist * 0.35).max(12.0), dist)
                };
                let present = ((bh >> 8) & 255) as f64 / 255.0 < density;
                let roof = !street && !courtyard && present;
                let roof_tone = ((bh >> 16) & 255) as f64 / 255.0;
                let h = if roof { 0.42 + roof_tone * 0.22 } else { 0.05 };
                (h, if roof { 0.5 + roof_tone * 0.5 } else { 0.0 })
            }
            SurfaceKind::Flat => (0.0, 0.0),
        }
    }

    fn shade_pixel(
        &self,
        h: f64,
        detail: f64,
        dhdx: f64,
        dhdy: f64,
        dist: f64,
        grain: f64,
    ) -> [u8; 3] {
        // Northwest sunlight in Y-up raster space: -X is West (left), +Y is North (top), +Z is Up.
        const LX: f64 = -0.62;
        const LY: f64 = 0.56;
        const LZ: f64 = 0.55;

        // World-space elevation gain per surface kind (calibrated for silky continuous midtones).
        let strength = match self.kind {
            SurfaceKind::Relief => 1.78,
            SurfaceKind::Mountains => 2.15,
            SurfaceKind::Hills => 1.30,
            SurfaceKind::Grassland => 0.72,
            SurfaceKind::Forest => 1.15,
            SurfaceKind::Water => 0.55,
            SurfaceKind::Desert => 1.40,
            SurfaceKind::Marsh => 0.72,
            SurfaceKind::Tundra => 1.25,
            SurfaceKind::City => 1.15,
            SurfaceKind::Flat => 0.0,
        } * self.relief;

        let nx = -dhdx * strength;
        let ny = -dhdy * strength;
        let inv_len = 1.0 / (nx * nx + ny * ny + 1.0).sqrt();
        let ndotl = ((nx * LX + ny * LY + LZ) * inv_len).clamp(-1.0, 1.0);
        // Smooth S-shaped light response so slopes preserve rich velvety midtones without clipping.
        let raw_light = (ndotl - LZ) * 1.35;
        let light = raw_light / (1.0 + raw_light.abs() * 0.45);

        // Luminous warm sunlit tint and balanced cartographic shadow tint derived from base fill.
        let warm_sun = lerp_rgb(self.fill, [255.0, 252.0, 243.0], 0.70);
        let base_shadow = [
            self.fill[0] * 0.50 + 16.0,
            self.fill[1] * 0.49 + 17.0,
            self.fill[2] * 0.52 + 20.0,
        ];

        let mut rgb = self.fill;

        match self.kind {
            SurfaceKind::Relief => {
                // Soft lowland-to-highland warm parchment lift.
                let ridge_warm = lerp_rgb(rgb, [252.0, 248.0, 236.0], 0.28);
                rgb = lerp_rgb(rgb, ridge_warm, smoothstep(0.35, 0.90, h));
                let ao = lerp(0.95, 1.03, smoothstep(0.05, 0.72, h));
                rgb = [rgb[0] * ao, rgb[1] * ao, rgb[2] * ao];
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, warm_sun, (light * 0.78).min(0.76));
                } else {
                    rgb = lerp_rgb(rgb, base_shadow, (-light * 0.82).min(0.76));
                }
                // Delicate stone-umber depth on the steepest shaded mountain flanks.
                let peak_stone = smoothstep(0.38, 0.86, detail) * (-light).clamp(0.0, 0.7);
                rgb = lerp_rgb(rgb, [98.0, 93.0, 82.0], peak_stone * 0.36);
            }
            SurfaceKind::Mountains => {
                // Sculptural granite slopes + luminous snow-dusted high ridges.
                let granite = lerp_rgb(rgb, [146.0, 140.0, 132.0], 0.42);
                let snow = [251.0, 252.0, 250.0];
                rgb = lerp_rgb(rgb, granite, smoothstep(0.24, 0.74, detail) * 0.55);
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, warm_sun, (light * 0.84).min(0.84));
                } else {
                    let deep_rock = lerp_rgb(base_shadow, [76.0, 78.0, 84.0], 0.42);
                    rgb = lerp_rgb(rgb, deep_rock, (-light * 0.88).min(0.82));
                }
                let snow_mask = smoothstep(0.56, 0.92, h) * smoothstep(-0.1, 0.4, light);
                rgb = lerp_rgb(rgb, snow, snow_mask * 0.72);
            }
            SurfaceKind::Hills => {
                let crest = lerp_rgb(rgb, [247.0, 241.0, 220.0], 0.42);
                let hollow = lerp_rgb(rgb, [118.0, 114.0, 92.0], 0.32);
                rgb = lerp_rgb(hollow, crest, smoothstep(0.20, 0.82, detail));
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, warm_sun, (light * 0.64).min(0.72));
                } else {
                    rgb = lerp_rgb(rgb, base_shadow, (-light * 0.70).min(0.74));
                }
            }
            SurfaceKind::Grassland => {
                let sunlit_meadow = lerp_rgb(rgb, [236.0, 242.0, 206.0], 0.38);
                let cool_meadow = lerp_rgb(rgb, [132.0, 156.0, 114.0], 0.28);
                rgb = lerp_rgb(cool_meadow, sunlit_meadow, detail.clamp(0.0, 1.0));
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, warm_sun, (light * 0.44).min(0.55));
                } else {
                    rgb = lerp_rgb(rgb, base_shadow, (-light * 0.48).min(0.55));
                }
            }
            SurfaceKind::Forest => {
                let crown_lit = lerp_rgb(rgb, [188.0, 206.0, 156.0], 0.42);
                let deep_canopy = lerp_rgb(rgb, [58.0, 86.0, 64.0], 0.58);
                rgb = lerp_rgb(deep_canopy, crown_lit, smoothstep(0.18, 0.84, detail));
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, warm_sun, (light * 0.48).min(0.56));
                } else {
                    let pine_shadow = lerp_rgb(base_shadow, [42.0, 64.0, 50.0], 0.55);
                    rgb = lerp_rgb(rgb, pine_shadow, (-light * 0.72).min(0.75));
                }
            }
            SurfaceKind::Water => {
                // Bathymetry: luminous shallow coastal aqua transitioning smoothly to deep marine slate.
                let shallow = lerp_rgb(rgb, [226.0, 240.0, 242.0], 0.48);
                let deep = lerp_rgb(rgb, [94.0, 128.0, 146.0], 0.42);
                rgb = lerp_rgb(shallow, deep, smoothstep(0.04, 0.92, detail));
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, [238.0, 247.0, 249.0], (light * 0.28).min(0.32));
                } else {
                    rgb = lerp_rgb(rgb, [76.0, 108.0, 126.0], (-light * 0.28).min(0.32));
                }
                // Delicate bright shore sheen right inside the waterline.
                if !self.periodic {
                    let foam = 1.0 - smoothstep(0.0, 7.0, dist);
                    rgb = lerp_rgb(rgb, [236.0, 246.0, 248.0], foam * 0.34);
                }
            }
            SurfaceKind::Desert => {
                let dune_crest = lerp_rgb(rgb, [252.0, 241.0, 212.0], 0.52);
                let slip_face = lerp_rgb(rgb, [164.0, 124.0, 84.0], 0.48);
                rgb = lerp_rgb(slip_face, dune_crest, smoothstep(0.15, 0.88, detail));
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, [255.0, 249.0, 232.0], (light * 0.65).min(0.74));
                } else {
                    let sienna_shadow = lerp_rgb(base_shadow, [122.0, 88.0, 58.0], 0.45);
                    rgb = lerp_rgb(rgb, sienna_shadow, (-light * 0.76).min(0.78));
                }
            }
            SurfaceKind::Marsh => {
                let pool = smoothstep(0.38, 0.72, detail);
                let fen_water = lerp_rgb(rgb, [142.0, 174.0, 182.0], 0.58);
                let hummock = lerp_rgb(rgb, [148.0, 164.0, 128.0], 0.35);
                rgb = lerp_rgb(hummock, fen_water, pool);
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, warm_sun, (light * 0.35).min(0.42));
                } else {
                    rgb = lerp_rgb(rgb, base_shadow, (-light * 0.46).min(0.52));
                }
            }
            SurfaceKind::Tundra => {
                let snow = lerp_rgb(rgb, [250.0, 253.0, 255.0], 0.64);
                let ice_shadow = lerp_rgb(rgb, [128.0, 160.0, 186.0], 0.56);
                rgb = lerp_rgb(rgb, snow, smoothstep(0.25, 0.85, detail) * 0.45);
                if light >= 0.0 {
                    rgb = lerp_rgb(rgb, [254.0, 255.0, 255.0], (light * 0.72).min(0.80));
                } else {
                    rgb = lerp_rgb(rgb, ice_shadow, (-light * 0.76).min(0.80));
                }
            }
            SurfaceKind::City => {
                if detail >= 0.5 {
                    let roof_var = (detail - 0.5) * 2.0;
                    let terracotta = lerp_rgb(rgb, [186.0, 134.0, 108.0], 0.45);
                    let slate_roof = lerp_rgb(rgb, [144.0, 138.0, 126.0], 0.38);
                    rgb = lerp_rgb(slate_roof, terracotta, roof_var);
                    if light >= 0.0 {
                        rgb = lerp_rgb(rgb, warm_sun, (light * 0.46).min(0.55));
                    } else {
                        rgb = lerp_rgb(rgb, base_shadow, (-light * 0.65).min(0.70));
                    }
                } else {
                    // Cobblestone / parchment streets & plazas with crisp cast shadows from adjacent roofs.
                    let street = lerp_rgb(rgb, [242.0, 236.0, 222.0], 0.45);
                    rgb = street;
                    if light < -0.05 {
                        rgb = lerp_rgb(rgb, base_shadow, (-light * 0.78).min(0.62));
                    }
                }
            }
            SurfaceKind::Flat => {}
        }

        // Subtle fine cartographic cotton-paper grain (±3 levels) for organic tactile finish.
        let g = grain * 3.2;
        [
            clamp_u8(rgb[0] + g),
            clamp_u8(rgb[1] + g),
            clamp_u8(rgb[2] + g * 0.9),
        ]
    }
}

fn shade_height_grid(
    ctx: &EvalCtx,
    heights: &[f64],
    details: &[f64],
    dists: &[f64],
    w: usize,
    h: usize,
    step_scale: f64,
) -> Vec<u8> {
    let mut pixels = vec![0u8; w * h * 3];
    let wrap = ctx.periodic;
    let at = |x: isize, y: isize| -> f64 {
        let xi = if wrap {
            x.rem_euclid(w as isize) as usize
        } else {
            x.clamp(0, w as isize - 1) as usize
        };
        let yi = if wrap {
            y.rem_euclid(h as isize) as usize
        } else {
            y.clamp(0, h as isize - 1) as usize
        };
        heights[yi * w + xi]
    };

    for y in 0..h {
        let yi = y as isize;
        for x in 0..w {
            let xi = x as isize;
            // 3x3 Sobel gradient for smooth, artifact-free surface normals.
            let tl = at(xi - 1, yi + 1);
            let tc = at(xi, yi + 1);
            let tr = at(xi + 1, yi + 1);
            let ml = at(xi - 1, yi);
            let mr = at(xi + 1, yi);
            let bl = at(xi - 1, yi - 1);
            let bc = at(xi, yi - 1);
            let br = at(xi + 1, yi - 1);

            let dhdx = ((tr + 2.0 * mr + br) - (tl + 2.0 * ml + bl)) * (0.125 * step_scale);
            let dhdy = ((tl + 2.0 * tc + tr) - (bl + 2.0 * bc + br)) * (0.125 * step_scale);

            let idx = y * w + x;
            let gh = mix64(
                ctx.field.seed
                    ^ (x as u64).wrapping_mul(0x517c_c1b7_2722_0a95)
                    ^ (y as u64).wrapping_mul(0x94d0_49bb_1331_11eb),
            );
            let grain = ((gh & 1023) as f64 / 511.5) - 1.0;
            let rgb = ctx.shade_pixel(heights[idx], details[idx], dhdx, dhdy, dists[idx], grain);
            let p = idx * 3;
            pixels[p] = rgb[0];
            pixels[p + 1] = rgb[1];
            pixels[p + 2] = rgb[2];
        }
    }
    pixels
}

#[derive(Clone, Copy)]
struct RasterGrid {
    origin_x: f64,
    origin_y: f64,
    cell: f64,
    w: usize,
    h: usize,
}

fn render_bounded_region(
    poly: &[Point],
    config: &RegionSurface,
    fill: [f64; 3],
    grid: RasterGrid,
) -> Vec<u8> {
    let RasterGrid {
        origin_x,
        origin_y,
        cell,
        w,
        h,
    } = grid;
    let mask = rasterize_polygon(poly, origin_x, origin_y, cell, w, h);
    let (dists, max_dist) = interior_distance_field(&mask, w, h, cell);
    let ctx = EvalCtx {
        field: Field::new(config.seed),
        kind: config.kind,
        fill,
        relief: config.relief,
        scale: config.scale,
        max_dist: max_dist.max(12.0),
        periodic: false,
        period_span: TILE_WORLD_SIZE,
    };

    let mut heights = vec![0.0; w * h];
    let mut details = vec![0.0; w * h];
    for y in 0..h {
        let wy = origin_y + (y as f64 + 0.5) * cell;
        let row = y * w;
        for x in 0..w {
            let wx = origin_x + (x as f64 + 0.5) * cell;
            let idx = row + x;
            let (hv, dv) = ctx.sample_height(wx, wy, dists[idx]);
            heights[idx] = hv;
            details[idx] = dv;
        }
    }

    // Scale-invariant world-space gradient magnitude so small & large islands shade consistently.
    let step_scale = (26.0 / cell.max(0.5)).clamp(8.0, 32.0);
    let mut pixels = shade_height_grid(&ctx, &heights, &details, &dists, w, h, step_scale);

    // Bleed interior coastal pixel colors 1px outward into exterior pixels so bilinear upscaling
    // along the vector <clipPath> edge never picks up flat exterior color seams.
    let copy = pixels.clone();
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if mask[idx] {
                continue;
            }
            let (mut r, mut g, mut b, mut count) = (0u32, 0u32, 0u32, 0u32);
            for dy in -1isize..=1 {
                let ny = y as isize + dy;
                if ny < 0 || ny >= h as isize {
                    continue;
                }
                for dx in -1isize..=1 {
                    let nx = x as isize + dx;
                    if nx < 0 || nx >= w as isize {
                        continue;
                    }
                    let nidx = ny as usize * w + nx as usize;
                    if mask[nidx] {
                        let np = nidx * 3;
                        r += u32::from(copy[np]);
                        g += u32::from(copy[np + 1]);
                        b += u32::from(copy[np + 2]);
                        count += 1;
                    }
                }
            }
            if let (Some(rr), Some(gg), Some(bb)) = (
                r.checked_div(count),
                g.checked_div(count),
                b.checked_div(count),
            ) {
                let p = idx * 3;
                pixels[p] = rr as u8;
                pixels[p + 1] = gg as u8;
                pixels[p + 2] = bb as u8;
            }
        }
    }

    pixels
}

fn render_periodic_tile(config: &RegionSurface, fill: [f64; 3], dim: usize) -> Vec<u8> {
    let ctx = EvalCtx {
        field: Field::new(config.seed),
        kind: config.kind,
        fill,
        relief: config.relief,
        scale: config.scale,
        max_dist: 120.0,
        periodic: true,
        period_span: TILE_WORLD_SIZE,
    };
    let mut heights = vec![0.0; dim * dim];
    let mut details = vec![0.0; dim * dim];
    let dists = vec![80.0; dim * dim];
    for y in 0..dim {
        let wy = (y as f64 / dim as f64) * TILE_WORLD_SIZE;
        let row = y * dim;
        for x in 0..dim {
            let wx = (x as f64 / dim as f64) * TILE_WORLD_SIZE;
            let (hv, dv) = ctx.sample_height(wx, wy, 80.0);
            heights[row + x] = hv;
            details[row + x] = dv;
        }
    }
    shade_height_grid(&ctx, &heights, &details, &dists, dim, dim, 14.0)
}

fn render_preview_pixels(kind: SurfaceKind, fill: [f64; 3], seed: u64, dim: usize) -> Vec<u8> {
    let config = RegionSurface::new(kind, seed);
    let span = 240.0;
    let ctx = EvalCtx {
        field: Field::new(config.seed),
        kind,
        fill,
        relief: 1.15,
        scale: 0.72,
        max_dist: span * 0.42,
        periodic: false,
        period_span: span,
    };
    let mut heights = vec![0.0; dim * dim];
    let mut details = vec![0.0; dim * dim];
    let mut dists = vec![0.0; dim * dim];
    let half = dim as f64 * 0.5;
    for y in 0..dim {
        let wy = (y as f64 + 0.5) / dim as f64 * span;
        let row = y * dim;
        for x in 0..dim {
            let wx = (x as f64 + 0.5) / dim as f64 * span;
            let edge_d = if kind == SurfaceKind::Water {
                let d_edge = (x as f64 + 0.5)
                    .min(dim as f64 - 0.5 - x as f64)
                    .min(y as f64 + 0.5)
                    .min(dim as f64 - 0.5 - y as f64);
                d_edge / dim as f64 * span
            } else {
                // Soft rounded inland falloff so preview thumbnails showcase natural relief.
                let r = ((x as f64 - half).hypot(y as f64 - half) / half).clamp(0.0, 1.2);
                ((1.15 - r).max(0.18)) * span * 0.42
            };
            let (hv, dv) = ctx.sample_height(wx, wy, edge_d);
            heights[row + x] = hv;
            details[row + x] = dv;
            dists[row + x] = edge_d;
        }
    }
    let step_scale = (14.0 * (dim as f64 / 64.0)).clamp(8.0, 22.0);
    shade_height_grid(&ctx, &heights, &details, &dists, dim, dim, step_scale)
}

fn flip_rgb_rows(w: usize, h: usize, pixels: &mut [u8]) {
    let stride = w * 3;
    for y in 0..h / 2 {
        let top = y * stride;
        let bot = (h - 1 - y) * stride;
        for i in 0..stride {
            pixels.swap(top + i, bot + i);
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal, zero-unsafe RGB PNG + Base64 encoder
// ---------------------------------------------------------------------------

fn encode_rgb_png_data_uri(w: usize, h: usize, rgb: &[u8]) -> String {
    let stride = w * 3;
    let mut filtered = Vec::with_capacity((stride + 1) * h);
    for y in 0..h {
        // Filter type 1 (Sub): compresses smooth terrain gradients ~2.5x tighter than raw rows.
        filtered.push(1u8);
        let row = &rgb[y * stride..(y + 1) * stride];
        for i in 0..stride {
            let v = if i < 3 {
                row[i]
            } else {
                row[i].wrapping_sub(row[i - 3])
            };
            filtered.push(v);
        }
    }
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&filtered, 6);

    let mut png = Vec::with_capacity(compressed.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&(w as u32).to_be_bytes());
    ihdr[4..8].copy_from_slice(&(h as u32).to_be_bytes());
    ihdr[8] = 8; // 8-bit depth
    ihdr[9] = 2; // Truecolor RGB
    write_png_chunk(&mut png, *b"IHDR", &ihdr);
    write_png_chunk(&mut png, *b"IDAT", &compressed);
    write_png_chunk(&mut png, *b"IEND", &[]);

    let mut uri = String::with_capacity("data:image/png;base64,".len() + png.len().div_ceil(3) * 4);
    uri.push_str("data:image/png;base64,");
    append_base64(&mut uri, &png);
    uri
}

fn write_png_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let mut crc = crc32_update(0xffff_ffff, &kind);
    crc = crc32_update(crc, data);
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    crc
}

fn append_base64(out: &mut String, bytes: &[u8]) {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n =
            (u32::from(bytes[i]) << 16) | (u32::from(bytes[i + 1]) << 8) | u32::from(bytes[i + 2]);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = u32::from(bytes[i]) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = (u32::from(bytes[i]) << 16) | (u32::from(bytes[i + 1]) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
}

// ---------------------------------------------------------------------------
// Color parsing, safe IDs & thread-local bounded cache
// ---------------------------------------------------------------------------

fn parse_hex_rgb(hex: &str) -> Option<[f64; 3]> {
    let bytes = hex.as_bytes();
    if bytes.first() != Some(&b'#') || ![7, 9].contains(&bytes.len()) {
        return None;
    }
    let r = u8::from_str_radix(hex.get(1..3)?, 16).ok()?;
    let g = u8::from_str_radix(hex.get(3..5)?, 16).ok()?;
    let b = u8::from_str_radix(hex.get(5..7)?, 16).ok()?;
    Some([f64::from(r), f64::from(g), f64::from(b)])
}

fn safe_object_token(prefix: &str, id: &str) -> String {
    let mut out = format!("dme-{}-s-", scene::safe_prefix(prefix));
    for b in id.bytes() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hash_f64(h: &mut u64, v: f64) {
    *h = mix64(*h ^ v.to_bits());
}

fn hash_region_key(
    poly: &[Point],
    config: &RegionSurface,
    fill: [f64; 3],
    w: usize,
    h: usize,
) -> u64 {
    let mut acc = mix64(0x7375_7266_6163_6531 ^ config.seed ^ (config.kind as u64));
    hash_f64(&mut acc, config.relief);
    hash_f64(&mut acc, config.scale);
    for c in fill {
        hash_f64(&mut acc, c);
    }
    acc = mix64(acc ^ ((w as u64) << 16) ^ (h as u64) ^ (poly.len() as u64));
    for p in poly {
        hash_f64(&mut acc, p.x);
        hash_f64(&mut acc, p.y);
    }
    acc
}

fn hash_tile_key(config: &RegionSurface, fill: [f64; 3]) -> u64 {
    let mut acc = mix64(0x7469_6c65_3030_3031 ^ config.seed ^ (config.kind as u64));
    hash_f64(&mut acc, config.relief);
    hash_f64(&mut acc, config.scale);
    for c in fill {
        hash_f64(&mut acc, c);
    }
    acc
}

fn hash_preview_key(kind: SurfaceKind, fill: [f64; 3], seed: u64, dim: usize) -> u64 {
    let mut acc = mix64(0x7072_6576_6965_7731 ^ seed ^ (kind as u64) ^ ((dim as u64) << 24));
    for c in fill {
        hash_f64(&mut acc, c);
    }
    acc
}

struct SurfaceCache {
    entries: HashMap<u64, String>,
    order: VecDeque<u64>,
}

impl SurfaceCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

thread_local! {
    static CACHE: RefCell<SurfaceCache> = RefCell::new(SurfaceCache::new());
}

fn cache_get(key: u64) -> Option<String> {
    CACHE.with(|c| c.borrow().entries.get(&key).cloned())
}

fn cache_put(key: u64, value: String) {
    CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.entries.contains_key(&key) {
            return;
        }
        while cache.order.len() >= CACHE_CAPACITY {
            if let Some(oldest) = cache.order.pop_front() {
                cache.entries.remove(&oldest);
            }
        }
        cache.entries.insert(key, value);
        cache.order.push_back(key);
    });
}
