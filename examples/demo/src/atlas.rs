//! Original, editable reference map. All details are normal persisted objects.
use dioxus_map_editor::{
    document::*,
    error::MapResult,
    geometry::*,
    map,
    surface::{self, RegionSurface, SurfaceKind},
};

fn resource(key: &str) -> ResourceRef {
    ResourceRef {
        key: key.into(),
        version: 1,
    }
}
fn point(x: f64, y: f64) -> Point {
    Point::new(x, 740. - y)
}
fn object(
    doc: &mut MapDocument,
    layer: &str,
    role: &str,
    geometry: Geometry,
    fill: Option<&str>,
    width: Option<f64>,
) -> usize {
    let idx = doc.objects.len();
    doc.objects.push(MapObject {
        id: ObjectId(format!("sample-{idx}")),
        layer_id: layer.into(),
        geometry,
        paint: Paint {
            role: role.into(),
            fill: fill.map(str::to_string),
            width,
            ..Paint::default()
        },
        extensions: Extensions::new(),
    });
    idx
}
fn path(
    doc: &mut MapDocument,
    layer: &str,
    role: &str,
    points: &[(f64, f64)],
    closed: bool,
    fill: Option<&str>,
    width: Option<f64>,
) -> usize {
    object(
        doc,
        layer,
        role,
        Geometry::Path {
            nodes: points
                .iter()
                .map(|&(x, y)| PathNode {
                    position: point(x, y),
                    incoming: None,
                    outgoing: None,
                })
                .collect(),
            closed,
            smooth: true,
            transform: Transform::default(),
        },
        fill,
        width,
    )
}
fn label(doc: &mut MapDocument, text: &str, x: f64, y: f64, size: f64, rotation: f64) {
    object(
        doc,
        "labels",
        "label",
        Geometry::Text {
            text: text.into(),
            transform: Transform {
                translation: point(x, y),
                rotation: rotation.to_radians(),
                scale: 1.,
            },
        },
        None,
        Some(size),
    );
}

fn organic_island(cx: f64, cy: f64, rx: f64, ry: f64, phase: f64, steps: usize) -> Vec<(f64, f64)> {
    (0..steps)
        .map(|i| {
            let a = i as f64 * std::f64::consts::TAU / steps as f64;
            let r = 1.0
                + 0.11 * (a * 2.0 + phase).sin()
                + 0.08 * (a * 3.0 - phase * 1.3).cos()
                + 0.045 * (a * 7.0 + phase * 2.1).sin()
                + 0.022 * (a * 13.0 - phase).cos();
            let bay = if (a - 1.55).abs() < 0.42 {
                0.15 * (1.0 - (a - 1.55).abs() / 0.42)
            } else {
                0.0
            };
            (
                cx + (r - bay * 0.4) * rx * a.cos(),
                cy + (r - bay) * ry * a.sin(),
            )
        })
        .collect()
}

pub(crate) fn sample() -> MapResult<MapSnapshot> {
    let mut doc = MapDocument::new("atlas-studio");
    doc.style = resource("builtin:atlas");
    doc.frame = WorldRect {
        min: Point::default(),
        width: 960.,
        height: 740.,
    };
    doc.layers = vec![
        Layer::new("land", "陆地与水域"),
        Layer::new("relief", "山林地貌"),
        Layer::new("routes", "河流与道路"),
        Layer::new("places", "地点"),
        Layer::new("labels", "地图文字"),
    ];

    // Northern mainland: dramatic parchment shaded relief with alpine peaks.
    let north = organic_island(376., 210., 290., 126., 0.8, 96);
    let north_idx = path(
        &mut doc,
        "land",
        "land",
        &north,
        true,
        Some("#ebe1c7"),
        None,
    );
    let mut north_surf = RegionSurface::new(SurfaceKind::Relief, 42);
    north_surf.relief = 1.25;
    surface::set_surface(&mut doc.objects[north_idx], north_surf)?;

    // Southern province: soft sage relief with rolling highlands and inland woodlands.
    let south = organic_island(455., 538., 286., 124., 2.4, 96);
    let south_idx = path(
        &mut doc,
        "land",
        "land",
        &south,
        true,
        Some("#dde5c8"),
        None,
    );
    let mut south_surf = RegionSurface::new(SurfaceKind::Relief, 137);
    south_surf.relief = 1.1;
    surface::set_surface(&mut doc.objects[south_idx], south_surf)?;

    // Eastern islets.
    let islet_a = organic_island(756., 318., 54., 48., 1.7, 40);
    let a_idx = path(
        &mut doc,
        "land",
        "land",
        &islet_a,
        true,
        Some("#e8ddc2"),
        None,
    );
    surface::set_surface(
        &mut doc.objects[a_idx],
        RegionSurface::new(SurfaceKind::Hills, 91),
    )?;

    let islet_b = organic_island(738., 416., 24., 13., 3.1, 24);
    let b_idx = path(
        &mut doc,
        "land",
        "land",
        &islet_b,
        true,
        Some("#e4dac0"),
        None,
    );
    surface::set_surface(
        &mut doc.objects[b_idx],
        RegionSurface::new(SurfaceKind::Relief, 19),
    )?;

    // Small misty inland lake in the southern basin.
    let lake = organic_island(536., 548., 38., 22., 0.5, 32);
    let lake_idx = path(
        &mut doc,
        "land",
        "lake",
        &lake,
        true,
        Some("#9ec0cf"),
        Some(0.8),
    );
    surface::set_surface(
        &mut doc.objects[lake_idx],
        RegionSurface::new(SurfaceKind::Water, 55),
    )?;

    // Delicate clustered pine woodlands nestled along valleys and slopes.
    let mut seed = 2026_u64;
    let mut rand = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 11) as f64 / ((1_u64 << 53) as f64)
    };
    let mut trees = Vec::new();
    for (cx, cy, rx, ry, count) in [
        (338., 498., 56., 24., 38),
        (415., 590., 36., 20., 22),
        (560., 235., 42., 22., 20),
    ] {
        for _ in 0..count {
            let a = rand() * std::f64::consts::TAU;
            let rad = rand().sqrt();
            let x = cx + a.cos() * rx * rad;
            let y = cy + a.sin() * ry * rad;
            let size = 0.24 + rand() * 0.16;
            trees.push((x, y, size));
        }
    }
    trees.sort_by(|a, b| a.1.total_cmp(&b.1));
    for (x, y, scale) in trees {
        object(
            &mut doc,
            "relief",
            "vegetation",
            Geometry::Stamp {
                stamp: resource("builtin:pine"),
                transform: Transform {
                    translation: point(x, y),
                    scale,
                    rotation: 0.,
                },
            },
            None,
            None,
        );
    }

    // Graceful rivers flowing down from peaks to the strait.
    path(
        &mut doc,
        "routes",
        "river",
        &[(282., 212.), (296., 244.), (310., 278.), (325., 312.)],
        false,
        None,
        Some(2.2),
    );
    path(
        &mut doc,
        "routes",
        "river",
        &[(262., 238.), (286., 254.), (306., 272.)],
        false,
        None,
        Some(1.4),
    );
    path(
        &mut doc,
        "routes",
        "river",
        &[(504., 184.), (522., 214.), (538., 252.), (552., 284.)],
        false,
        None,
        Some(2.0),
    );
    path(
        &mut doc,
        "routes",
        "river",
        &[(428., 446.), (434., 486.), (442., 530.), (446., 566.)],
        false,
        None,
        Some(2.2),
    );

    // Coastal sea lane / route.
    path(
        &mut doc,
        "routes",
        "trail",
        &[(324., 318.), (402., 328.), (484., 314.), (554., 286.)],
        false,
        None,
        Some(1.8),
    );

    for (name, x, y) in [
        ("青渡口", 324., 316.),
        ("临江驿", 554., 284.),
        ("白帝城", 446., 542.),
        ("栖心屿", 738., 324.),
    ] {
        let idx = object(
            &mut doc,
            "places",
            "node",
            Geometry::Stamp {
                stamp: resource("builtin:citadel"),
                transform: Transform {
                    translation: point(x, y),
                    scale: 0.72,
                    rotation: 0.,
                },
            },
            None,
            None,
        );
        map::set_node_label(&mut doc.objects[idx], name.into(), Point::new(18., -4.))?;
    }

    label(&mut doc, "苍 梧 群 峰", 256., 152., 15., 0.);
    label(&mut doc, "沧 澜 海 峡", 476., 386., 13., 0.);
    label(&mut doc, "东 溟 海", 748., 568., 13., 0.);
    label(&mut doc, "沧澜流域 · 总图", 46., 66., 22., 0.);
    label(&mut doc, "CANGLAN RIVER BASIN", 46., 89., 10., 0.);

    // Minimalist compass rose & scale bar in corners.
    label(&mut doc, "N", 89., 582., 11., 0.);
    path(
        &mut doc,
        "labels",
        "ink",
        &[
            (93., 598.),
            (88., 624.),
            (93., 644.),
            (98., 624.),
            (93., 598.),
        ],
        false,
        None,
        Some(0.8),
    );
    path(
        &mut doc,
        "labels",
        "ink",
        &[(71., 624.), (115., 624.)],
        false,
        None,
        Some(0.8),
    );
    path(
        &mut doc,
        "labels",
        "ink",
        &[(748., 686.), (848., 686.)],
        false,
        None,
        Some(1.4),
    );
    label(&mut doc, "50 里", 858., 690., 11., 0.);

    let snapshot = MapSnapshot::standalone(doc);
    snapshot.validate(&Limits::default())?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reference_map_is_valid_and_survives_storage() {
        let map = sample().unwrap();
        let registry = dioxus_map_editor::registry::Registry::default();
        let svg =
            dioxus_map_editor::export::export_svg(&map, &registry, &Limits::default()).unwrap();
        assert!(svg.warnings.is_empty());
        assert!(svg.svg.contains("data-coast"));
        assert!(svg.svg.contains("data-surface=\"relief\""));
        let stored = dioxus_map_editor::storage::StoredMap::from_snapshot(&map);
        let json = stored.encode(&Limits::default()).unwrap();
        let reopened =
            dioxus_map_editor::storage::StoredMap::decode(&json, &Limits::default()).unwrap();
        assert_eq!(reopened.into_snapshot().document, map.document);
    }
}
