//! The close question for a document whose only unsaved work was handed to the
//! browser as a download (#45): the platform cannot confirm a download landed
//! in the user's Downloads folder, so the document stays dirty and the plain
//! unsaved-changes wording would ask about "changes" the user just asked to
//! save. This question says what actually happened and what to do: download
//! again, close without downloading again, or cancel and check first.
//!
//! It replaces only the question's wording and buttons — the answers run the
//! same machinery the unsaved-changes prompt's do (`discard_ui::apply`):
//! Download again is Save (the save writes the document's own file, which on
//! the web is another download), Close without downloading again is Don't
//! Save, Cancel is Cancel.
//!
//! The question shows only while the document is unchanged since the download
//! ([`Downloaded::revision`]): any later edit — a stroke, a layer, a transform —
//! restores the plain unsaved-changes wording, and so does a save the platform
//! confirmed. Failed and cancelled downloads record nothing, so they never
//! replace the warning either.

use craft::ui::dialog::{PromptAnswer, PromptChoice, StandardPrompt};
use photocraft_doc::DocId;

use crate::PhotocraftApp;

/// A download handed to the browser for `doc`: the revision whose bytes it
/// carried, and the name it was given.
#[derive(Clone, Debug)]
pub(crate) struct Downloaded {
    /// The document revision the downloaded bytes encoded.
    pub(crate) revision: u64,
    /// The file the download was named after.
    pub(crate) path: String,
}

/// The question's tag: the document it asks about.
struct DownloadClose(DocId);

/// Records that `doc`'s revision `revision` was handed to the browser as a
/// download named `path` (a copy doesn't: it leaves the document's own file and
/// unsaved state alone, so it must not reword the close question).
pub(crate) fn recorded(app: &mut PhotocraftApp, doc: DocId, revision: u64, path: &str, copy: bool) {
    if copy {
        return;
    }
    app.downloads.insert(doc, Downloaded { revision, path: path.to_owned() });
}

/// Whether the close question for `doc` is the downloaded-copy one: the
/// document is dirty, a download carried exactly its current revision, and
/// nothing is pending that the download could not have carried (a transform
/// box or a text edit still open — the download's bytes predate them).
pub(crate) fn qualifies(app: &PhotocraftApp, doc: DocId) -> bool {
    let Some(st) = app.session.documents().iter().find(|st| st.doc.id == doc) else { return false };
    if !st.is_dirty() {
        return false;
    }
    let Some(downloaded) = app.downloads.get(&doc) else { return false };
    if downloaded.revision != st.revision {
        return false;
    }
    if crate::transform_tool::unsaved_transform(app).is_some_and(|d| d == doc) {
        return false;
    }
    // An open text-edit session's committed text postdates the download's bytes.
    if let Some(edit) = app.ui.text_edit.as_ref() {
        let active = app.session.active().map(|st| st.doc.id) == Some(doc);
        if active && edit.document.is_none() || edit.document == Some(doc.0) {
            return false;
        }
    }
    true
}

/// The question for `doc` (named `name`): what happened, what to check, and
/// the three answers. `quit` titles it for the window's close path. Whether it
/// opened (another plain prompt can be holding the slot).
pub(crate) fn ask(app: &mut PhotocraftApp, doc: DocId, name: &str, quit: bool) -> bool {
    let message = crate::i18n::fmt(
        tl!(
            "A download of \u{201c}{name}\u{201d} was requested. The browser can\u{2019}t confirm it finished \u{2014} check your Downloads folder for the file before closing."
        ),
        &[("name", name)],
    );
    let prompt = StandardPrompt::custom(message)
        .title(if quit { tl!("Quit") } else { tl!("Close") }.to_owned())
        .button(PromptChoice::Proceed, tl!("Download again").to_owned())
        .button(PromptChoice::Alternate, tl!("Close without downloading again").to_owned())
        .button(PromptChoice::Cancel, tl!("Cancel").to_owned())
        .tag(DownloadClose(doc));
    app.framework.dialogs.open_unless_open(prompt).is_ok()
}

/// Takes the open question's state for the pending close prompt: `true` when
/// this pass should ask no other question (the question is open and still
/// valid, or was just answered). A question whose document moved on, was
/// edited or saved is closed here and the pass falls through to the plain one.
pub(crate) fn holds(app: &mut PhotocraftApp, ctx: &egui::Context, front: Option<DocId>) -> bool {
    let Some(tag) = crate::dialogs::alerts::prompt_tag::<DownloadClose>(app).map(|t| t.0) else { return false };
    if front != Some(tag) || !qualifies(app, tag) {
        app.framework.dialogs.cancel::<StandardPrompt>(ctx);
        let _ = app.framework.dialogs.take::<StandardPrompt>();
        return false;
    }
    true
}

/// The answer row ([`crate::dialogs::PROMPTS`]): acts on the downloaded-copy
/// question's answer as the unsaved-changes prompt's equivalent answer.
pub(crate) fn answer(app: &mut PhotocraftApp, ctx: &egui::Context, given: &mut PromptAnswer) -> bool {
    let Some(DownloadClose(doc)) = given.take_tag::<DownloadClose>() else { return false };
    let mapped = match given.choice {
        PromptChoice::Proceed => crate::discard_ui::DownloadAnswer::DownloadAgain,
        PromptChoice::Alternate => crate::discard_ui::DownloadAnswer::Close,
        _ => crate::discard_ui::DownloadAnswer::Cancel,
    };
    if let Err(e) = crate::discard_ui::apply_download_answer(app, ctx, doc, mapped) {
        app.ui.status = e.to_string();
        app.ui.status_error = true;
    }
    true
}

/// Whether a download was recorded for `doc` (tests).
#[cfg(test)]
pub(crate) fn download_of(app: &PhotocraftApp, doc: DocId) -> Option<(u64, String)> {
    app.downloads.get(&doc).map(|d| (d.revision, d.path.clone()))
}

/// The question's buttons, for tests.
#[cfg(test)]
pub(crate) const CHOICES: [&str; 3] = ["Download again", "Close without downloading again", "Cancel"];

/// The message the question shows, for tests.
#[cfg(test)]
pub(crate) fn message_for(name: &str) -> String {
    crate::i18n::fmt(
        tl!(
            "A download of \u{201c}{name}\u{201d} was requested. The browser can\u{2019}t confirm it finished \u{2014} check your Downloads folder for the file before closing."
        ),
        &[("name", name)],
    )
}

/// The document the open downloaded-copy question asks about, for tests.
#[cfg(test)]
pub(crate) fn asking(app: &PhotocraftApp) -> Option<DocId> {
    crate::dialogs::alerts::prompt_tag::<DownloadClose>(app).map(|t| t.0)
}

/// The open downloaded-copy question's dialog id, for tests.
#[cfg(test)]
pub(crate) fn question_id(app: &PhotocraftApp) -> Option<craft::ui::dialog::DialogId> {
    crate::dialogs::alerts::prompt_tagged::<DownloadClose>(app)
}
