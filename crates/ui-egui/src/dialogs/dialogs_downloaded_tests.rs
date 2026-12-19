//! The downloaded-copy close question (`downloaded_ui`): after an unconfirmed
//! download of the document's current revision, Close asks about the download
//! with wording that says what happened; a later edit restores the plain
//! unsaved-changes question, and the three answers close, download again or
//! keep the document.

use craft::ui::dialog::{HostedUnsavedChangesDialog, StackDialog as _, StandardPrompt};
use craft::ui::patterns::form_dialogs::HostedParamDialog;
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};

use crate::{PhotocraftApp, Services, dialogs::downloaded_ui};

/// An app whose saves download unconfirmed, counting the writes.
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
            write_unconfirmed: true,
            ..Default::default()
        },
    );
    app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
    app.run("layer.new.layer", json!({})).unwrap();
    (app, written)
}

/// Saves the active document as `name` through the name form, as a user's Save As does.
fn save_as(app: &mut PhotocraftApp, name: &str) {
    let ctx = app.ctx().clone();
    let reply = crate::menus::invoke(app, &ctx, "file.saveAs", Value::Null).unwrap();
    assert_eq!(reply["fileDialog"], "save");
    let id = app.framework.dialogs.get::<HostedParamDialog>().expect("the name form is open").id();
    crate::dialogs::testing::show(app);
    app.framework.dialogs.set_json_field(&ctx, id, "name", json!(name)).unwrap();
    crate::dialogs::testing::confirm(app, id).unwrap();
}

/// Asks to close the active document (File › Close) and runs the pass that opens the question.
fn ask_close(app: &mut PhotocraftApp) {
    let ctx = app.ctx().clone();
    let index = app.session.active_index().unwrap();
    crate::menus::invoke(app, &ctx, "file.close", json!({ "document": index })).unwrap();
    crate::dialogs::testing::show(app);
}

/// Sets the open downloaded-copy question's answer to `choice` ("Proceed", "Alternate" or
/// "Cancel") and confirms it, running what the answer does.
fn answer_question(app: &mut PhotocraftApp, choice: &str) {
    let ctx = app.ctx().clone();
    let id = downloaded_ui::question_id(app).expect("the downloaded-copy question is open");
    app.framework.dialogs.set_json_field(&ctx, id, "choice", json!(choice.to_ascii_lowercase())).unwrap();
    app.framework.dialogs.confirm_by_id(&ctx, id);
    // The answer's effects run with the pass that takes the result.
    crate::dialogs::testing::show(app);
}

#[test]
fn closing_after_a_download_asks_about_the_download() {
    let (mut app, _written) = app();
    save_as(&mut app, "mockup");
    ask_close(&mut app);
    let doc = app.session.active().unwrap().doc.id;
    assert_eq!(downloaded_ui::asking(&app), Some(doc), "the downloaded-copy question is open");
    // The plain unsaved-changes dialog is not the one open.
    assert!(app.framework.dialogs.get::<HostedUnsavedChangesDialog>().is_none());
    // Its message names the download and its buttons offer the three answers.
    let prompt = app.framework.dialogs.get::<StandardPrompt>().unwrap();
    let fields = prompt.json_fields().unwrap();
    assert_eq!(fields["choice"], "proceed", "Download again is the default (Enter) answer");
    // Answering Cancel keeps the document open and closes the question.
    answer_question(&mut app, "Cancel");
    assert_eq!(downloaded_ui::asking(&app), None);
    assert_eq!(app.session.documents().len(), 1, "Cancel keeps the document");
}

#[test]
fn the_answers_map_to_save_discard_and_cancel() {
    // Answering the question is the unsaved-changes prompt's answer with other words:
    // Close without downloading again closes, Download again saves first, Cancel keeps it.
    for (choice, closes, writes) in [("Alternate", true, 1), ("Proceed", true, 2), ("Cancel", false, 1)] {
        let (mut app, written) = app();
        save_as(&mut app, "mockup");
        ask_close(&mut app);
        let doc = app.session.active().unwrap().doc.id;
        assert_eq!(downloaded_ui::asking(&app), Some(doc));
        answer_question(&mut app, choice);
        assert_eq!(app.session.documents().iter().any(|st| st.doc.id == doc), !closes, "{choice}: the document is {}", if closes { "closed" } else { "kept" });
        assert_eq!(written.borrow().len(), writes, "{choice}: the write count");
    }
}

#[test]
fn editing_after_the_download_restores_the_plain_wording() {
    let (mut app, _written) = app();
    save_as(&mut app, "mockup");
    ask_close(&mut app);
    assert!(downloaded_ui::asking(&app).is_some());
    // The question is open; a further edit invalidates it before it is answered.
    app.run("layer.new.layer", json!({})).unwrap();
    crate::dialogs::testing::show(&mut app);
    assert!(downloaded_ui::asking(&app).is_none(), "the downloaded-copy question is closed as stale");
    assert!(app.framework.dialogs.get::<HostedUnsavedChangesDialog>().is_some(), "the plain unsaved-changes question takes over");
    // Cancelling it keeps the edited document open.
    let ctx = app.ctx().clone();
    app.framework.dialogs.cancel::<HostedUnsavedChangesDialog>(&ctx);
    let _ = app.framework.dialogs.take::<HostedUnsavedChangesDialog>();
    assert_eq!(app.session.documents().len(), 1, "the edited document stays open");
    assert!(app.session.documents()[0].is_dirty(), "its unsaved edits are still protected");
}

#[test]
fn a_revision_mismatch_never_shows_the_download_wording() {
    let (mut app, _written) = app();
    save_as(&mut app, "mockup");
    app.run("layer.new.layer", json!({})).unwrap();
    ask_close(&mut app);
    assert!(downloaded_ui::asking(&app).is_none(), "an edited document asks the plain question");
    assert!(app.framework.dialogs.get::<HostedUnsavedChangesDialog>().is_some());
}

#[test]
fn a_failed_save_does_not_leave_the_close_silent() {
    let (mut app, _written) = app();
    save_as(&mut app, "mockup");
    app.services.write = Some(Box::new(|_, _| Err("disk full".into())));
    let ctx = app.ctx().clone();
    let _ = crate::menus::invoke(&mut app, &ctx, "file.save", json!({}));
    app.services.write = Some(Box::new(|_, _| Ok(())));
    ask_close(&mut app);
    // One question or the other is up, and the document is still open and dirty.
    assert!(downloaded_ui::asking(&app).is_some() || app.framework.dialogs.get::<HostedUnsavedChangesDialog>().is_some(), "the close still asks");
    assert!(app.discard.is_some(), "the close is held");
    assert_eq!(app.session.documents().len(), 1);
    assert!(app.session.documents()[0].is_dirty());
}

#[test]
fn a_confirmed_save_closes_without_any_question() {
    let (mut app, _written) = app();
    app.services.write_unconfirmed = false;
    save_as(&mut app, "confirmed");
    assert!(!app.session.active().unwrap().is_dirty());
    ask_close(&mut app);
    assert!(app.discard.is_none(), "a clean document needs no question");
    assert_eq!(app.session.documents().len(), 0, "it closed");
}

#[test]
fn a_copy_download_does_not_reword_the_close_question() {
    let (mut app, _written) = app();
    save_as(&mut app, "mockup");
    // A Save a Copy leaves the document's own file and unsaved state alone.
    let before = {
        let st = app.session.active().unwrap();
        (st.doc.name.clone(), st.path.clone(), st.revision, st.saved_revision)
    };
    let doc = app.session.active().unwrap().doc.id;
    let bytes = app.write_document("copy.psd".into(), &Default::default(), true).unwrap();
    assert!(matches!(&bytes, Some((path, _)) if path == "copy.psd"));
    let after = {
        let st = app.session.active().unwrap();
        (st.doc.name.clone(), st.path.clone(), st.revision, st.saved_revision)
    };
    assert_eq!(before, after, "a copy changes nothing about the document");
    assert_eq!(downloaded_ui::download_of(&app, doc), Some((before.2, "mockup.psd".into())), "the copy did not record a download");
    ask_close(&mut app);
    assert!(downloaded_ui::asking(&app).is_some(), "the recorded download of the unchanged revision still explains the close");
    answer_question(&mut app, "Cancel");
    assert_eq!(app.session.documents().len(), 1);
}
