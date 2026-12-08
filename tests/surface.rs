//! Procedural region surfaces: validation, deterministic rendering, tiling and atomic undo.
#![allow(clippy::unwrap_used)]

use dioxus_map_editor::{
    document::*,
    export::export_svg,
    geometry::*,
    history::HistoryBudget,
    registry::Registry,
    scene,
    session::{MapSession, Standalone},
    storage::StoredMap,
    surface::*,
};
use std::collections::BTreeSet;

fn region_object(id: &str, role: &str, size: f64) -> MapObject {
    let pts = [
        (20., 20.),
        (20. + size, 30.),
        (20. + size * 0.9, 20. + size * 0.8),
        (30., 20. + size * 0.7),
    ];
    MapObject {
        id: id.into(),
        layer_id: "base".into(),
        geometry: Geometry::Path {
            nodes: pts
                .into_iter()
                .map(|(x, y)| PathNode {
                    position: Point::new(x, y),
                    incoming: None,
                    outgoing: None,
                })
                .collect(),
            closed: true,
            smooth: true,
            transform: Transform::default(),
        },
        paint: Paint {
            role: role.into(),
            ..Paint::default()
        },
        extensions: Extensions::new(),
    }
}

fn atlas_snapshot(objects: Vec<MapObject>) -> MapSnapshot {
    let mut doc = MapDocument::new("surface-test");
    doc.style = ResourceRef {
        key: "builtin:atlas".into(),
        version: 1,
    };
    doc.objects = objects;
    MapSnapshot::standalone(doc)
}

#[test]
fn all_surface_kinds_render_deterministically_and_roundtrip_storage() {
    let registry = Registry::default();
    for (i, kind) in SurfaceKind::ALL.into_iter().enumerate() {
        assert_eq!(SurfaceKind::from_key(kind.key()), Some(kind));
        let mut obj = region_object("r1", "land", 260.0);
        let cfg = RegionSurface::new(kind, 100 + i as u64);
        set_surface(&mut obj, cfg.clone()).unwrap();
        assert_eq!(surface(&obj), Some(cfg));

        let snap = atlas_snapshot(vec![obj.clone()]);
        let a = export_svg(&snap, &registry, &Limits::default())
            .unwrap()
            .svg;
        let b = export_svg(&snap, &registry, &Limits::default())
            .unwrap()
            .svg;
        assert_eq!(a, b, "non-deterministic render for {kind:?}");

        if kind == SurfaceKind::Flat {
            assert!(!a.contains("data-surface="));
            assert!(!a.contains("data:image/png;base64,"));
        } else {
            assert!(a.contains(&format!("data-surface=\"{}\"", kind.key())));
            assert!(a.contains("data:image/png;base64,iVBORw0KGgo"));
            // Different seed produces distinct procedural image.
            let mut other = obj.clone();
            set_surface(&mut other, RegionSurface::new(kind, 9999 + i as u64)).unwrap();
            let c = export_svg(&atlas_snapshot(vec![other]), &registry, &Limits::default())
                .unwrap()
                .svg;
            assert_ne!(a, c, "seed had no visible effect for {kind:?}");
        }

        // Schema-1 persistence roundtrip preserves surface metadata intact.
        let stored = StoredMap::from_snapshot(&snap);
        let raw = stored.encode(&Limits::default()).unwrap();
        let reopened = StoredMap::decode(&raw, &Limits::default())
            .unwrap()
            .into_snapshot();
        assert_eq!(reopened.document, snap.document);
    }
}

#[test]
fn huge_ground_sheet_uses_seamless_pattern_without_coastal_shadow() {
    let registry = Registry::default();
    let ground = region_object("ground", "land", 6000.0);
    let snap = atlas_snapshot(vec![ground]);
    let svg = export_svg(&snap, &registry, &Limits::default())
        .unwrap()
        .svg;
    assert!(svg.contains("data-surface=\"relief\""));
    assert!(svg.contains("patternUnits=\"userSpaceOnUse\""));
    assert!(!svg.contains("data-shore-shadow"));
    assert!(!svg.contains("data-coast"));
}

#[test]
fn preview_svg_skips_rasterization_and_preview_uri_generates_png() {
    let registry = Registry::default();
    let snap = atlas_snapshot(vec![region_object("land1", "land", 240.0)]);
    let fast = scene::object_preview_svg(&snap.document.objects[0], &snap, &registry, "p");
    assert!(!fast.contains("data:image/png;base64,"));
    for kind in SurfaceKind::ALL {
        let uri = preview_data_uri(kind, kind.default_fill(), 42, 48);
        assert!(uri.starts_with("data:image/png;base64,iVBORw0KGgo"));
    }
}

#[test]
fn apply_surface_validates_is_atomic_and_supports_undo() {
    let snap = atlas_snapshot(vec![
        region_object("r1", "land", 200.0),
        MapObject {
            id: "line1".into(),
            layer_id: "base".into(),
            geometry: Geometry::Path {
                nodes: vec![
                    PathNode {
                        position: Point::new(0., 0.),
                        incoming: None,
                        outgoing: None,
                    },
                    PathNode {
                        position: Point::new(50., 50.),
                        incoming: None,
                        outgoing: None,
                    },
                ],
                closed: false,
                smooth: false,
                transform: Transform::default(),
            },
            paint: Paint::default(),
            extensions: Extensions::new(),
        },
    ]);
    let mut session =
        MapSession::open(snap, None, Limits::default(), HistoryBudget::default()).unwrap();

    // Mixed open-path selection rejects atomically.
    let mixed: BTreeSet<ObjectId> = ["r1".into(), "line1".into()].into_iter().collect();
    assert!(apply_surface(
        session.snapshot(),
        &mixed,
        Some(RegionSurface::new(SurfaceKind::Desert, 7))
    )
    .is_err());

    // Invalid relief / scale rejected.
    let mut bad = RegionSurface::new(SurfaceKind::Mountains, 1);
    bad.relief = 9.0;
    let only: BTreeSet<ObjectId> = ["r1".into()].into_iter().collect();
    assert!(apply_surface(session.snapshot(), &only, Some(bad)).is_err());

    // Valid edit commits and undoes cleanly.
    let cmds = apply_surface(
        session.snapshot(),
        &only,
        Some(RegionSurface::new(SurfaceKind::City, 42)),
    )
    .unwrap();
    session.execute(cmds).unwrap();
    assert_eq!(
        surface(&session.snapshot().document.objects[0]).map(|s| s.kind),
        Some(SurfaceKind::City)
    );
    session.undo(&mut Standalone).unwrap();
    assert_eq!(surface(&session.snapshot().document.objects[0]), None);
}
