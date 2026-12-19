//! Mixed-size open batches (#43/#45 round 2 F01): one file big enough for the
//! web build's processing notice queues the WHOLE batch, so a mixed picker or
//! drop batch opens in order with the last file active, a failed open reports
//! without losing the rest, and an all-small batch still opens inline. The
//! deferral gate is injected (`open_batch_with`): the production gate is
//! wasm-only, exactly like `web_processing::tick_with`'s settle parameter.

use serde_json::Value;
use std::{cell::RefCell, rc::Rc};

use crate::{PhotocraftApp, Services};

fn app() -> Box<PhotocraftApp> {
    PhotocraftApp::new(
        photocraft_engine::Session::new(),
        Services {
            import: Some(Box::new(|name, bytes, opts| {
                photocraft_io::import_with_options(name, bytes, opts).map(|r| (r.document, r.warnings)).map_err(|e| e.to_string())
            })),
            export: Some(Box::new(|doc, path, _| {
                photocraft_io::export(doc, path, &Default::default()).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string())
            })),
            write: Some(Box::new(|_, _| Ok(()))),
            ..Default::default()
        },
    )
}

/// A small valid PSD's bytes, as an opened-and-saved probe document produces.
fn psd(width: u32, height: u32, name: &str) -> Vec<u8> {
    let mut probe = PhotocraftApp::new(
        photocraft_engine::Session::new(),
        Services {
            export: Some(Box::new(|doc, path, _| {
                photocraft_io::export(doc, path, &Default::default()).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string())
            })),
            write: Some(Box::new(|_, _| Ok(()))),
            ..Default::default()
        },
    );
    probe.run("file.new", Value::Null).ok();
    probe.run("file.new", serde_json::json!({ "width": width, "height": height, "name": name })).unwrap();
    probe.run("layer.new.layer", Value::Null).unwrap();
    let bytes = Rc::new(RefCell::new(Vec::new()));
    let b = bytes.clone();
    probe.services.write = Some(Box::new(move |_, data| {
        *b.borrow_mut() = data.to_vec();
        Ok(())
    }));
    probe.save_as(Some(format!("{name}.psd"))).unwrap();
    bytes.borrow().clone()
}

/// Runs every queued item, as the frames after a web batch would.
fn drain(app: &mut PhotocraftApp) {
    let ctx = app.ctx().clone();
    while !crate::web_processing::queued(app).is_empty() {
        crate::testing::run_ui(&ctx, Default::default(), |ui| crate::web_processing::run_one(app, ui.ctx()));
    }
}

fn names(app: &PhotocraftApp) -> Vec<String> {
    app.session.documents().iter().map(|st| st.doc.name.clone()).collect()
}

/// A batch whose large file sorts first opens in name order and leaves the
/// last file active — the small file does not overtake the large one.
#[test]
fn a_mixed_batch_opens_in_order_large_file_first() {
    let mut app = app();
    let big = psd(64, 48, "a-large");
    let small = psd(8, 6, "b-small");
    let (big_len, small_len) = (big.len(), small.len());
    let files = vec![("a-large.psd".into(), big), ("b-small.psd".into(), small)];
    let gate = move |n: usize| n == big_len && big_len != small_len;
    app.open_batch_with(files, &gate);
    let queued = crate::web_processing::queued(&app);
    assert_eq!(queued.iter().map(|(_, name, _)| name.as_str()).collect::<Vec<_>>(), ["a-large.psd", "b-small.psd"], "the whole batch queued in name order");
    assert!(app.session.documents().iter().all(|st| st.doc.name != "a-large.psd"), "nothing opened inline while a large file waits");
    drain(&mut app);
    assert_eq!(names(&app), ["a-large.psd", "b-small.psd"], "both opened, in order");
    assert_eq!(app.session.active().unwrap().doc.name, "b-small.psd", "the last file in the batch is active, as an inline batch leaves it");
}

/// The reversed batch: the small file that sorts first does not open inline
/// ahead of the large one that sorts later.
#[test]
fn a_mixed_batch_opens_in_order_small_file_first() {
    let mut app = app();
    let big = psd(64, 48, "z-large");
    let small = psd(8, 6, "a-small");
    let big_len = big.len();
    let files = vec![("a-small.psd".into(), small), ("z-large.psd".into(), big)];
    let gate = move |n: usize| n == big_len;
    app.open_batch_with(files, &gate);
    let queued = crate::web_processing::queued(&app);
    assert_eq!(queued.iter().map(|(_, name, _)| name.as_str()).collect::<Vec<_>>(), ["a-small.psd", "z-large.psd"], "the whole batch queued in name order");
    drain(&mut app);
    assert_eq!(names(&app), ["a-small.psd", "z-large.psd"], "both opened, in order");
    assert_eq!(app.session.active().unwrap().doc.name, "z-large.psd", "the last file in the batch is active");
}

/// A failed open inside a mixed batch reports its failure and the rest of the
/// batch still opens.
#[test]
fn a_failed_open_in_a_mixed_batch_reports_and_opens_the_rest() {
    let mut app = app();
    let small = psd(8, 6, "a-small");
    let corrupt = vec![0u8; 9 * 1024 * 1024];
    let corrupt_len = corrupt.len();
    let files = vec![("a-small.psd".into(), small), ("z-corrupt.psd".into(), corrupt)];
    let gate = move |n: usize| n == corrupt_len;
    app.open_batch_with(files, &gate);
    drain(&mut app);
    assert_eq!(names(&app), ["a-small.psd"], "the valid file opened");
    assert!(app.ui.status.contains("z-corrupt.psd") && app.ui.status_error, "the failure is reported: {}", app.ui.status);
    assert!(crate::web_processing::queued(&app).is_empty(), "the queue drained");
}

/// A batch with no file large enough opens inline, exactly as before: no
/// notice, nothing queued, and the arrival order kept (the last file given is
/// active, as a drop batch leaves it).
#[test]
fn an_all_small_batch_opens_inline() {
    let mut app = app();
    let one = psd(8, 6, "a-small");
    let two = psd(9, 7, "b-small");
    let files = vec![("b-small.psd".into(), two), ("a-small.psd".into(), one)];
    app.open_batch_with(files, &|_| false);
    assert!(crate::web_processing::queued(&app).is_empty(), "nothing queued");
    assert_eq!(names(&app), ["b-small.psd", "a-small.psd"], "both opened inline, arrival order kept");
    assert_eq!(app.session.active().unwrap().doc.name, "a-small.psd");
}
