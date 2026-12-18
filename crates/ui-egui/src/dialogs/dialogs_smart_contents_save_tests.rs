//! An Edit Contents document's save still updates its parent's smart object
//! (#45): the web build's download-name form and its deferred work are for
//! saves that write a file; saving smart-object contents writes into the parent
//! document, so no name is asked for and nothing is downloaded.

use craft::ui::patterns::form_dialogs::HostedParamDialog;
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};

use crate::{PhotocraftApp, Services};

fn smart_child_app() -> (Box<PhotocraftApp>, Rc<RefCell<Vec<String>>>) {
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
            write_unconfirmed: true,
            ..Default::default()
        },
    );
    app.run("file.new", json!({ "width": 32, "height": 24, "name": "parent" })).unwrap();
    app.run("layer.new.layer", json!({})).unwrap();
    app.session
        .edit("setup", |doc, active| {
            doc.layer_mut(active.unwrap()).unwrap().surface_mut().unwrap().fill_rect(photocraft_geom::Rect::new(2, 2, 10, 10), &[1.0, 0.0, 0.0, 1.0]);
            Ok(())
        })
        .unwrap();
    app.run("layer.smartObjects.convertToSmartObject", json!({})).unwrap();
    app.run("layer.smartObjects.editContents", json!({})).unwrap();
    // The contents document is now the active one.
    assert_eq!(app.session.documents().len(), 2, "the contents opened as its own document");
    (app, written)
}

#[test]
fn saving_contents_updates_the_parent_without_a_name_or_download() {
    let (mut app, written) = smart_child_app();
    // The contents' own edit: a stroke of the child's layer.
    app.run("layer.new.layer", json!({})).unwrap();
    let parent = app.session.documents()[0].doc.id;
    let parent_revision = app.session.documents()[0].revision;
    let ctx = app.ctx().clone();
    let r = crate::menus::invoke(&mut app, &ctx, "file.save", json!({})).unwrap();
    // saveContents is what answered, not a download: no name form, no write.
    assert!(app.framework.dialogs.get::<HostedParamDialog>().is_none(), "no download-name form opens for contents");
    assert!(app.save_name.is_none());
    assert!(written.borrow().is_empty(), "nothing was downloaded");
    assert_eq!(r["path"], "smart object", "the save answered as a contents save");
    let st = app.session.documents().iter().find(|st| st.doc.id == parent).unwrap();
    assert!(st.revision > parent_revision, "the parent document was updated");
    // The parent is now dirty through the contents save: closing it still asks.
    assert!(st.is_dirty());
    let r = crate::menus::invoke(&mut app, &ctx, "file.close", json!({ "document": 0 })).unwrap();
    let _ = r;
    assert!(app.discard.is_some(), "the parent's unsaved contents still warn on close");
}
