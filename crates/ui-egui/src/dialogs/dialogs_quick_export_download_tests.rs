//! Quick Export as PNG keeps its one-action download on the web (#43/#45
//! round 2): the hosted name form is Save As's. With the web host's
//! `save_name_dialog` opt-in set, `file.export.quickExportAsPng` downloads
//! under the suggested name at once — no name form, nothing parked — while
//! Save As keeps its form (covered in `dialogs_download_name_tests`).

use serde_json::Value;
use std::cell::RefCell;
use std::rc::Rc;

use crate::{PhotocraftApp, Services, dialogs::download_name_ui, menus};

fn app() -> (Box<PhotocraftApp>, Rc<RefCell<Vec<String>>>) {
    let written = Rc::new(RefCell::new(Vec::new()));
    let w = written.clone();
    let mut app = PhotocraftApp::new(
        photocraft_engine::Session::new(),
        Services {
            export: Some(Box::new(|doc, path, _| {
                photocraft_io::export(doc, path, &Default::default()).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string())
            })),
            write: Some(Box::new(move |path, _| {
                w.borrow_mut().push(path.to_owned());
                Ok(())
            })),
            save_name_dialog: true,
            ..Default::default()
        },
    );
    app.run("file.new", serde_json::json!({ "width": 64, "height": 48, "name": "Untitled-1" })).unwrap();
    app.run("layer.new.layer", Value::Null).unwrap();
    (app, written)
}

/// Quick Export as PNG downloads at once under the document's suggested name:
/// no name form opens and the export runs in the same action.
#[test]
fn quick_export_downloads_at_once_under_the_suggested_name() {
    let (mut app, written) = app();
    let ctx = app.ctx().clone();
    menus::invoke(&mut app, &ctx, "file.export.quickExportAsPng", Value::Null).unwrap();
    assert!(!download_name_ui::open(&app), "Quick Export asks no name: the download starts at once");
    assert!(app.save_name.is_none(), "nothing is parked for a name");
    let wrote = written.borrow();
    assert_eq!(wrote.as_slice(), ["Untitled-1.png"], "the suggested name named the download: {wrote:?}");
    assert!(app.ui.status.starts_with("Exported"), "the export is reported: {}", app.ui.status);
}

/// Save As still asks through the hosted form: the one-action path is Quick
/// Export's alone.
#[test]
fn save_as_still_opens_the_name_form() {
    let (mut app, _written) = app();
    let ctx = app.ctx().clone();
    let reply = menus::invoke(&mut app, &ctx, "file.saveAs", Value::Null).unwrap();
    assert_eq!(reply["fileDialog"], "save", "Save As answers with a save dialog");
    assert!(download_name_ui::open(&app), "Save As keeps the hosted name form");
}
