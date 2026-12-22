//! Everyday steps on a Letter page at 300 ppi, as a print shop's log showed them: placing dropped
//! photos, Magic Eraser, Merge Layers, Copy, Cut and a CMYK page with a Color Balance layer.
//! `cargo run --release -p photocraft-engine --example bench_daily [reps]`
use std::time::{Duration, Instant};

use photocraft_color::{ColorMode, PixelFormat, SampleType};
use photocraft_engine::Session;
use photocraft_geom::Rect;
use photocraft_raster::Surface;
use serde_json::{Value, json};

/// A photo-like picture: smooth gradients with fine grain.
fn photo(w: u32, h: u32) -> photocraft_doc::Document {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": w, "height": h, "background": "transparent"})).unwrap();
    let mut doc = (*s.active().unwrap().doc).clone();
    let r = Rect::new(0, 0, w as i32, h as i32);
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    let mut seed = 1u32;
    for y in 0..h {
        for x in 0..w {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (seed >> 28) as f32;
            let f = |k: f32| (((x as f32 * k / w as f32).sin() * (y as f32 * 7.0 / h as f32).cos() * 0.5 + 0.5) * 230.0 + n) as u8;
            px.extend([f(9.0), f(13.0), f(5.0), 255]);
        }
    }
    doc.layers[0].content = photocraft_doc::LayerContent::Raster(Surface::from_interleaved(PixelFormat::new(ColorMode::Rgb, SampleType::U8, true), r, &px));
    doc
}

fn time(label: &str, reps: usize, mut setup: impl FnMut() -> Session, mut run: impl FnMut(&mut Session)) {
    let mut all: Vec<Duration> = (0..reps)
        .map(|_| {
            let mut s = setup();
            let t = Instant::now();
            run(&mut s);
            t.elapsed()
        })
        .collect();
    all.sort();
    println!("{label:44} median {:7.1} ms  best {:7.1} ms", all[reps / 2].as_secs_f64() * 1e3, all[0].as_secs_f64() * 1e3);
}

fn page() -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 2550, "height": 3300, "resolution": 300, "background": "white"})).unwrap();
    s
}

fn main() {
    let reps: usize = std::env::args().nth(1).and_then(|v| v.parse().ok()).unwrap_or(5);
    let only = std::env::args().nth(2).unwrap_or_default();
    let want = |n: &str| only.is_empty() || n.contains(&only);
    let export = |d: &photocraft_doc::Document, n: &str| photocraft_io::export(d, n, &Default::default()).unwrap().bytes;
    let dir = std::env::temp_dir().join("bench_daily");
    std::fs::create_dir_all(&dir).unwrap();
    // One file again and again, for a profiler.
    if let Some(path) = only.strip_prefix("file=") {
        let p: Value = json!({"path": path, "fast": true, "frame": false});
        time(&format!("drop {path}"), reps, page, |s| drop(s.execute("file.placeEmbedded", p.clone()).unwrap()));
        let hovered = || {
            let s = page();
            photocraft_engine::prefetch::warm(&[path.to_string()], s.prefs());
            // Held over the window for a second before the drop.
            std::thread::sleep(Duration::from_secs(1));
            s
        };
        time(&format!("drop {path} (after a hover)"), reps, hovered, |s| drop(s.execute("file.placeEmbedded", p.clone()).unwrap()));
        return;
    }
    if want("drop") {
        for (w, h) in [(1200, 1600), (3024, 4032)] {
            let doc = photo(w, h);
            for ext in ["jpg", "png", "webp"] {
                let bytes = export(&doc, &format!("p.{ext}"));
                let path = dir.join(format!("p{w}.{ext}"));
                std::fs::write(&path, &bytes).unwrap();
                let t = Instant::now();
                let _ = photocraft_io::import_with_options(&format!("p.{ext}"), &bytes, &Default::default()).unwrap();
                println!("  decode {ext} {w}x{h}: {:.1} ms ({} KB)", t.elapsed().as_secs_f64() * 1e3, bytes.len() / 1024);
                let p: Value = json!({"path": path.to_string_lossy(), "fast": true, "frame": false});
                time(&format!("drop {ext} {w}x{h}"), reps, page, |s| {
                    s.execute("file.placeEmbedded", p.clone()).unwrap();
                });
            }
        }
    }
    // Two pasted pictures on the page.
    let pasted = || {
        let mut s = page();
        for (w, h, dx) in [(1500u32, 2100u32, 100), (1200, 1600, 900)] {
            let d = photo(w, h);
            let src = photocraft_io::export(&d, "p.png", &Default::default()).unwrap().bytes;
            let p = dir.join("paste.png");
            std::fs::write(&p, src).unwrap();
            s.execute("file.placeEmbedded", json!({"path": p.to_string_lossy()})).unwrap();
            s.execute("layer.rasterize.layer", json!({})).unwrap();
            s.execute("layer.translate", json!({"dx": dx, "dy": 50})).unwrap();
        }
        s
    };
    let base = pasted();
    let doc = base.active().unwrap().doc.clone();
    let from_doc = || {
        let mut s = Session::new();
        s.add_document((*doc).clone(), None);
        s
    };
    if want("magicEraser") {
        time("paint.magicEraser (white page)", reps, page, |s| drop(s.execute("paint.magicEraser", json!({"x": 1200, "y": 1600})).unwrap()));
        time("paint.magicEraser (picture)", reps, from_doc, |s| drop(s.execute("paint.magicEraser", json!({"x": 1300, "y": 1600, "tolerance": 60})).unwrap()));
    }
    if want("merge") {
        time(
            "layer.mergeLayers (two pictures)",
            reps,
            || {
                let mut s = from_doc();
                let ids: Vec<u64> = s.active().unwrap().doc.layers.iter().rev().take(2).map(|l| l.id.0).collect();
                s.execute("layer.select", json!({"layer": ids[0]})).unwrap();
                s.execute("layer.select", json!({"layer": ids[1], "mode": "add"})).unwrap();
                s
            },
            |s| drop(s.execute("layer.mergeLayers", json!({})).unwrap()),
        );
        time("layer.mergeVisible", reps, from_doc, |s| drop(s.execute("layer.mergeVisible", json!({})).unwrap()));
    }
    if want("copy") {
        let select = || {
            let mut s = from_doc();
            s.execute("select.rect", json!({"x": 100, "y": 100, "width": 2300, "height": 3000})).unwrap();
            s
        };
        time("edit.copy (2300x3000 selection)", reps, select, |s| drop(s.execute("edit.copy", json!({})).unwrap()));
        time("edit.cut (2300x3000 selection)", reps, select, |s| drop(s.execute("edit.cut", json!({})).unwrap()));
    }
    if want("cmyk") {
        let mut s = page();
        s.execute("image.mode.cmyk", json!({})).unwrap();
        s.execute("layer.new.layer", json!({})).unwrap();
        s.execute("select.rect", json!({"x": 200, "y": 200, "width": 2000, "height": 2500})).unwrap();
        s.execute("edit.fill", json!({"color": "#3377aa"})).unwrap();
        s.execute("filter.noise.addNoise", json!({"amount": 20})).unwrap();
        s.execute("select.deselect", json!({})).unwrap();
        s.execute("layer.newAdjustmentLayer.colorBalance", json!({"midtones": [20, -10, 30]})).unwrap();
        let d = s.active().unwrap().doc.clone();
        for _ in 0..2 {
            let t = Instant::now();
            let b = photocraft_compose::render(&d, d.bounds());
            println!("CMYK page + Color Balance, whole canvas on the CPU: {:.0} ms ({} px)", t.elapsed().as_secs_f64() * 1e3, b.px.len());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
