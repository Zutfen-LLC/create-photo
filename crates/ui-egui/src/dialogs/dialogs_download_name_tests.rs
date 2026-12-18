//! The web build's Save As name form (`download_name_ui`): the name starts from
//! the document, the extension normalizes exactly once, invalid names keep the
//! form open, and cancelling encodes nothing. The parked save is driven through
//! the hosted form exactly as a user's OK and Cancel do.

use craft::ui::dialog::StackDialog as _;
use craft::ui::patterns::form_dialogs::HostedParamDialog;
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};

use crate::{
    PhotocraftApp, Services,
    dialogs::{download_name_ui, downloaded_ui},
};

fn app() -> Box<PhotocraftApp> {
    let mut app = PhotocraftApp::new(
        photocraft_engine::Session::new(),
        Services {
            export: Some(Box::new(|doc, path, _| {
                photocraft_io::export(doc, path, &Default::default()).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string())
            })),
            write: Some(Box::new(|_, _| Ok(()))),
            save_name_dialog: true,
            write_unconfirmed: true,
            ..Default::default()
        },
    );
    app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
    app.run("layer.new.layer", json!({})).unwrap();
    app
}

/// Opens Save As and returns the open name form's id.
fn open_save_as(app: &mut PhotocraftApp) -> craft::ui::dialog::DialogId {
    let ctx = app.ctx().clone();
    let reply = crate::menus::invoke(app, &ctx, "file.saveAs", Value::Null).unwrap();
    assert_eq!(reply["fileDialog"], "save", "Save As answers with a save dialog");
    let id = app.framework.dialogs.get::<HostedParamDialog>().expect("the download-name form is open").id();
    crate::dialogs::testing::show(app);
    id
}

fn set_name(app: &mut PhotocraftApp, id: craft::ui::dialog::DialogId, name: &str) {
    let ctx = app.ctx().clone();
    app.framework.dialogs.set_json_field(&ctx, id, "name", json!(name)).unwrap();
}

fn still_open(app: &PhotocraftApp, id: craft::ui::dialog::DialogId) -> bool {
    app.framework.dialogs.get_by_id::<HostedParamDialog>(id).is_some()
}

#[test]
fn the_form_opens_with_the_documents_suggested_name() {
    let mut app = app();
    let id = open_save_as(&mut app);
    let fields = app.framework.dialogs.get_by_id::<HostedParamDialog>(id).unwrap().json_fields().unwrap();
    assert_eq!(fields["name"], "Untitled-1.psd", "the suggested name initializes the field");
    crate::dialogs::testing::cancel(&mut app, id).unwrap();
}

#[test]
fn a_typed_name_confirms_and_the_extension_normalizes_once() {
    for (typed, want) in [
        ("My image", "My image.psd"),
        ("My image.psd", "My image.psd"),
        ("My image.PSD", "My image.psd"),
        ("My image.png", "My image.psd"),
        ("my.image.psd", "my.image.psd"),
        // A dotted stem that is not a format extension keeps its dots (#43/#45 round 2):
        // `shirt.v2` must not lose its version to the save's extension.
        ("shirt.v2", "shirt.v2.psd"),
        ("shirt.v2.psd", "shirt.v2.psd"),
        ("  spaced  ", "spaced.psd"),
        ("作品", "作品.psd"),
    ] {
        let mut app = app();
        let id = open_save_as(&mut app);
        set_name(&mut app, id, typed);
        crate::dialogs::testing::confirm(&mut app, id).unwrap();
        let st = app.session.active().unwrap();
        assert_eq!(st.doc.name, want, "typed {typed:?}");
        assert_eq!(st.path.as_deref(), Some(want), "typed {typed:?}");
        assert!(!still_open(&app, id), "typed {typed:?}: the form closed");
    }
}

#[test]
fn normalization_and_invalid_names_as_pure_functions() {
    use download_name_ui::{invalid_download_name, normalized_download_name};
    assert_eq!(normalized_download_name("photo", "psd"), "photo.psd");
    assert_eq!(normalized_download_name("photo.psd", "psd"), "photo.psd");
    assert_eq!(normalized_download_name("photo.PSD", "psd"), "photo.psd");
    assert_eq!(normalized_download_name("photo.jpg", "psd"), "photo.psd");
    assert_eq!(normalized_download_name("my.photo.psd", "psd"), "my.photo.psd");
    // Dotted stems a format extension does not own stay in the name (#43/#45 round 2).
    assert_eq!(normalized_download_name("shirt", "psd"), "shirt.psd");
    assert_eq!(normalized_download_name("shirt.v2", "psd"), "shirt.v2.psd");
    assert_eq!(normalized_download_name("shirt.v2.psd", "psd"), "shirt.v2.psd");
    assert_eq!(normalized_download_name("shirt.png.v2", "psd"), "shirt.png.v2.psd");
    // A leading-dot name with no stem stays invalid, whatever its tail.
    assert!(invalid_download_name(".v2").is_some());
    assert_eq!(normalized_download_name(" photo ", "psd"), "photo.psd");
    assert_eq!(normalized_download_name("photo", ""), "photo");
    assert!(invalid_download_name("").is_some());
    assert!(invalid_download_name("   ").is_some());
    assert!(invalid_download_name("a/b.psd").is_some());
    assert!(invalid_download_name("a\\b.psd").is_some());
    assert!(invalid_download_name("a\u{0}b").is_some());
    assert!(invalid_download_name(".").is_some());
    assert!(invalid_download_name("..").is_some());
    assert!(invalid_download_name("...").is_some());
    assert!(invalid_download_name(".psd").is_some(), "a name that is only the extension has no stem");
    assert!(invalid_download_name("photo.psd").is_none());
}

#[test]
fn invalid_and_empty_names_hold_the_form_open_without_encoding() {
    for typed in ["", "   ", "a/b", "a\\b", ".", "..", "...", ".psd", "a\u{1}b"] {
        let mut app = app();
        let id = open_save_as(&mut app);
        set_name(&mut app, id, typed);
        assert!(crate::dialogs::testing::confirm(&mut app, id).is_err(), "{typed:?}: OK is refused");
        assert!(still_open(&app, id), "{typed:?}: the form stays open");
        assert!(app.session.active().unwrap().path.is_none(), "{typed:?}: nothing was written");
        assert!(app.framework.dialogs.get_by_id::<HostedParamDialog>(id).unwrap().json_fields().is_some());
    }
}

#[test]
fn cancelling_the_form_drops_the_save_without_encoding_or_downloading() {
    let mut app = app();
    let before = (app.session.active().unwrap().doc.name.clone(), app.session.active().unwrap().revision);
    let id = open_save_as(&mut app);
    crate::dialogs::testing::cancel(&mut app, id).unwrap();
    assert!(!still_open(&app, id));
    assert!(app.save_name.is_none(), "the parked save is dropped");
    let st = app.session.active().unwrap();
    assert_eq!((st.doc.name.clone(), st.revision), before, "the document is untouched");
    assert!(st.path.is_none(), "no download name was adopted");
    assert_eq!(app.ui.status, "Save canceled");
}

#[test]
fn an_unconfirmed_download_names_the_document_but_keeps_it_unsaved() {
    let mut app = app();
    let id = open_save_as(&mut app);
    set_name(&mut app, id, "download");
    crate::dialogs::testing::confirm(&mut app, id).unwrap();
    let st = app.session.active().unwrap();
    assert_eq!(st.doc.name, "download.psd");
    assert_eq!(st.path.as_deref(), Some("download.psd"));
    assert!(st.is_dirty(), "#4962: an unconfirmed download leaves the document unsaved");
    assert!(app.has_unsaved_work(), "the leave-page guard stays armed");
    assert!(app.ui.status.starts_with("Download started"), "the status says what happened: {}", app.ui.status);
    let doc = st.doc.id;
    assert_eq!(downloaded_ui::download_of(&app, doc), Some((st.revision, "download.psd".into())), "the download is recorded at the revision it carried");
}

#[test]
fn a_confirmed_write_still_saves_the_document() {
    let mut app = app();
    app.services.write_unconfirmed = false;
    let id = open_save_as(&mut app);
    set_name(&mut app, id, "confirmed");
    crate::dialogs::testing::confirm(&mut app, id).unwrap();
    let st = app.session.active().unwrap();
    assert!(!st.is_dirty(), "a confirmed write saves it");
    assert!(!app.has_unsaved_work());
    assert!(downloaded_ui::download_of(&app, st.doc.id).is_none(), "no download is recorded for a confirmed write");
}

#[test]
fn a_failed_write_keeps_the_previous_identity_and_records_no_download() {
    let mut app = app();
    app.services.write = Some(Box::new(|_, _| Err("disk full".into())));
    let id = open_save_as(&mut app);
    set_name(&mut app, id, "after");
    // OK runs the save, whose write fails: the error lands in the status bar.
    crate::dialogs::testing::confirm(&mut app, id).unwrap();
    let st = app.session.active().unwrap();
    assert!(st.path.is_none(), "a failed write adopts no name");
    assert!(st.is_dirty());
    assert!(downloaded_ui::download_of(&app, st.doc.id).is_none(), "a failed download is not recorded");
    assert!(app.has_unsaved_work(), "the failure never suppresses the warning");
}

#[test]
fn repeated_saves_rename_the_document_and_update_the_recorded_download() {
    let mut app = app();
    for name in ["first", "second"] {
        let id = open_save_as(&mut app);
        set_name(&mut app, id, name);
        crate::dialogs::testing::confirm(&mut app, id).unwrap();
        let st = app.session.active().unwrap();
        assert_eq!(st.doc.name, format!("{name}.psd"));
        assert_eq!(downloaded_ui::download_of(&app, st.doc.id), Some((st.revision, format!("{name}.psd"))));
    }
    let st = app.session.active().unwrap();
    assert_eq!(st.doc.name, "second.psd", "the second Save As renamed it");
}

#[test]
fn a_second_save_as_while_the_form_is_open_is_refused() {
    let mut app = app();
    let _ = open_save_as(&mut app);
    let ctx = app.ctx().clone();
    let second = crate::menus::invoke(&mut app, &ctx, "file.saveAs", Value::Null);
    assert!(second.is_err(), "one name form at a time");
    assert!(app.save_name.is_some());
}

#[test]
fn the_form_is_a_file_dialog_for_the_waiting_machinery() {
    let mut app = app();
    assert!(!app.file_dialog_open());
    let id = open_save_as(&mut app);
    assert!(app.file_dialog_open(), "the name form counts as the save dialog");
    crate::dialogs::testing::cancel(&mut app, id).unwrap();
    assert!(!app.file_dialog_open());
}

#[test]
fn a_parked_completion_runs_after_the_confirmed_save() {
    // `after_file_dialog` parks on the name form's answer as on a file dialog's: the close
    // prompt's Save completion runs once the confirmed save has.
    let mut app = app();
    let id = open_save_as(&mut app);
    set_name(&mut app, id, "completed");
    let ran = Rc::new(RefCell::new(false));
    let seen = ran.clone();
    assert!(app.after_file_dialog(move |app, r| {
        *seen.borrow_mut() = true;
        assert!(r.is_ok());
        assert_eq!(app.session.active().unwrap().doc.name, "completed.psd");
        r
    }));
    crate::dialogs::testing::confirm(&mut app, id).unwrap();
    assert!(*ran.borrow(), "the parked completion ran after the save");
}
