//! Quick Export as PNG keeps its one-action download on the web (#43/#45
//! round 2): the hosted name form is Save As's. With the web host's
//! `save_name_dialog` opt-in set, `file.export.quickExportAsPng` exports under
//! the suggested name at once — no name form, nothing parked — while Save As
//! keeps its form (covered in `dialogs_download_name_tests`). The engine
//! writes real files on desktop, so the export is asserted through the
//! command's reply, not through a writer service.

use serde_json::Value;

use crate::{PhotocraftApp, Services, dialogs::download_name_ui, menus};

fn app() -> Box<PhotocraftApp> {
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), Services { save_name_dialog: true, ..Default::default() });
    app.run("file.new", serde_json::json!({ "width": 64, "height": 48, "name": "Untitled-1" })).unwrap();
    app.run("layer.new.layer", Value::Null).unwrap();
    app
}

/// Quick Export as PNG exports at once under the document's suggested name: no
/// name form opens and the export runs in the same action.
#[test]
fn quick_export_downloads_at_once_under_the_suggested_name() {
    let mut app = app();
    let ctx = app.ctx().clone();
    let r = menus::invoke(&mut app, &ctx, "file.export.quickExportAsPng", Value::Null).unwrap();
    assert!(!download_name_ui::open(&app), "Quick Export asks no name: the export starts at once");
    assert!(app.save_name.is_none(), "nothing is parked for a name");
    assert_eq!(r["path"], "Untitled-1.png", "the suggested name named the export: {r}");
    assert!(r["bytes"].as_u64().unwrap_or(0) > 0, "the PNG was produced: {r}");
    assert!(app.ui.status.starts_with("Exported"), "the export is reported: {}", app.ui.status);
    // The engine writes real files on desktop; the test's export goes to the
    // crate directory, so take it back.
    let _ = std::fs::remove_file("Untitled-1.png");
}

/// Save As still asks through the hosted form: the one-action path is Quick
/// Export's alone.
#[test]
fn save_as_still_opens_the_name_form() {
    let mut app = app();
    let ctx = app.ctx().clone();
    let reply = menus::invoke(&mut app, &ctx, "file.saveAs", Value::Null).unwrap();
    assert_eq!(reply["fileDialog"], "save", "Save As answers with a save dialog");
    assert!(download_name_ui::open(&app), "Save As keeps the hosted name form");
}
