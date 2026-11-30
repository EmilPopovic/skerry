// SPDX-License-Identifier: Apache-2.0
//! A window that picks files for another application.
//!
//! **[ADR 0048](../../../docs/adr/0048-skerry-answers-the-file-chooser-portal-with-a-window-of-its-own.md).**
//! The desktop's file chooser portal asks a backend to let a person pick a file
//! to open or a name to save under; `skerry --portal` answers it by starting
//! `skerry --choose`, which is this: the ordinary window, over the ordinary
//! listing, with a strip at the foot that says what is being asked, holds the
//! name when something is being saved, and has the two buttons that end it.
//! What was chosen goes to `stdout`, one `file://` URI a line.
//!
//! **Nothing here touches the disk.** Whether a name is taken is a question the
//! listing already answers, so the frame loop asks it and not the filesystem —
//! rule 1 has no exemption for a dialog.

use std::path::{Path, PathBuf};

use crate::field::Field;

/// What the other application asked for.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Choosing {
    /// What the window and the strip say: the caller's own words, or ours.
    pub title: String,
    /// What the button that ends it says, where the caller named it.
    pub accept: Option<String>,
    /// Open or save, and how.
    pub mode: Mode,
}

/// The two questions a file chooser is asked.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Pick what exists.
    Open {
        /// Whether more than one may be picked.
        multiple: bool,
        /// Whether what is picked is folders rather than files.
        folders: bool,
    },
    /// Pick a name to write under, starting from this one.
    Save {
        /// The name the caller suggested, which is what the field starts with.
        name: String,
    },
}

/// A choosing window's own state, beside the ordinary window's.
pub(crate) struct Chooser {
    /// What was asked.
    pub(crate) asked: Choosing,
    /// The name being typed, for a save.
    pub(crate) field: Option<Field>,
    /// The name that is taken and has been offered as a replacement once, so a
    /// second press means it.
    pub(crate) replacing: Option<String>,
    /// What was chosen, once it was: the window closes on the next pass.
    pub(crate) chosen: Option<Vec<PathBuf>>,
    /// What the button that ends it says, settled once.
    pub(crate) accept: String,
}

impl Chooser {
    pub(crate) fn new(asked: Choosing) -> Self {
        let field = match &asked.mode {
            // **The stem selected, not the extension**, which is what every save
            // dialog does: the name is what somebody changes, and `.pdf` is
            // what the caller has already decided.
            Mode::Save { name } => Some(Field::naming(name.clone())),
            Mode::Open { .. } => None,
        };
        let mut chooser =
            Self { asked, field, replacing: None, chosen: None, accept: String::new() };
        chooser.accept = chooser.accept_label();
        chooser
    }

    /// The catalogue key or the caller's words for the button that ends it.
    fn accept_label(&self) -> String {
        if let Some(label) = self.asked.accept.as_ref().filter(|it| !it.is_empty()) {
            // GTK's mnemonic underscore, which a caller passes because that is
            // what its own toolkit wants: `_Open`, `_Save`.
            return label.replacen('_', "", 1);
        }
        let key = match self.asked.mode {
            Mode::Save { .. } => "choose.save",
            Mode::Open { folders: true, .. } => "choose.select",
            Mode::Open { .. } => "choose.open",
        };
        sk_model::i18n::lookup(key).to_owned()
    }
}

/// What a press of the accept button does with an open question.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Answer {
    /// These, and the window closes.
    Chosen(Vec<PathBuf>),
    /// Go into this folder instead, which is what a name that is a folder means.
    Enter(String),
    /// Say this and wait: a name that is taken, or no name at all.
    Say(String),
}

/// One row of the listing, as much of it as choosing needs.
pub(crate) struct Row<'a> {
    pub(crate) name: &'a str,
    pub(crate) directory: bool,
}

/// What pressing the accept button means for an open.
///
/// `picked` is the selection, or the row under the cursor where nothing is
/// selected; `here` is the folder being shown.
pub(crate) fn open(multiple: bool, folders: bool, here: &Path, picked: &[Row<'_>]) -> Answer {
    let wanted: Vec<PathBuf> = picked
        .iter()
        .filter(|row| row.directory == folders)
        .map(|row| here.join(row.name))
        .take(if multiple { usize::MAX } else { 1 })
        .collect();
    if !wanted.is_empty() {
        return Answer::Chosen(wanted);
    }
    // **Choosing a folder with nothing selected chooses the one being shown**,
    // which is how a person picks the folder they have just walked into.
    if folders {
        return Answer::Chosen(vec![here.to_path_buf()]);
    }
    // A single folder under the cursor is somewhere to go rather than a file.
    if let [only] = picked
        && only.directory
    {
        return Answer::Enter(only.name.to_owned());
    }
    Answer::Say(sk_model::i18n::lookup("choose.nothing").to_owned())
}

/// What pressing the accept button means for a save.
///
/// `taken` says whether a name is in the listing and whether it is a folder;
/// `replacing` is the name already offered as a replacement once.
pub(crate) fn save(
    typed: &str,
    here: &Path,
    replacing: Option<&str>,
    taken: impl Fn(&str) -> Option<bool>,
) -> Answer {
    let name = typed.trim();
    if name.is_empty() {
        return Answer::Say(sk_model::i18n::lookup("choose.no_name").to_owned());
    }
    if name.contains('/') || name == "." || name == ".." {
        return Answer::Say(sk_model::i18n::format("choose.bad_name", &[&name]));
    }
    match taken(name) {
        // A folder of that name is where the file goes, not what it replaces.
        Some(true) => Answer::Enter(name.to_owned()),
        Some(false) if replacing != Some(name) => {
            Answer::Say(sk_model::i18n::format("choose.replace", &[&name]))
        }
        _ => Answer::Chosen(vec![here.join(name)]),
    }
}

/// What `skerry --choose` prints: one `file://` URI a line.
#[must_use]
pub fn uris(chosen: &[PathBuf]) -> String {
    chosen.iter().map(|path| sk_desktop::file_uri(path) + "\n").collect()
}

#[cfg(test)]
mod tests {
    use super::{Answer, Row, open, save};
    use std::path::{Path, PathBuf};

    fn rows<'a>(names: &[(&'a str, bool)]) -> Vec<Row<'a>> {
        names.iter().map(|(name, directory)| Row { name, directory: *directory }).collect()
    }

    #[test]
    fn an_open_takes_files_and_one_unless_asked_for_more() {
        let here = Path::new("/home/x");
        let picked = rows(&[("a.txt", false), ("folder", true), ("b.txt", false)]);
        assert_eq!(open(false, false, here, &picked), Answer::Chosen(vec![here.join("a.txt")]));
        assert_eq!(
            open(true, false, here, &picked),
            Answer::Chosen(vec![here.join("a.txt"), here.join("b.txt")])
        );
    }

    #[test]
    fn a_folder_under_the_cursor_is_somewhere_to_go() {
        let here = Path::new("/home/x");
        assert_eq!(
            open(false, false, here, &rows(&[("folder", true)])),
            Answer::Enter("folder".into())
        );
        assert!(matches!(open(false, false, here, &[]), Answer::Say(_)));
    }

    #[test]
    fn choosing_folders_with_none_selected_chooses_the_one_shown() {
        let here = Path::new("/home/x");
        assert_eq!(open(false, true, here, &[]), Answer::Chosen(vec![PathBuf::from("/home/x")]));
        assert_eq!(
            open(false, true, here, &rows(&[("a.txt", false), ("pics", true)])),
            Answer::Chosen(vec![here.join("pics")])
        );
    }

    #[test]
    fn a_save_over_a_taken_name_asks_once() {
        let here = Path::new("/home/x");
        let taken = |name: &str| (name == "report.pdf").then_some(false);
        assert!(matches!(save("report.pdf", here, None, taken), Answer::Say(_)));
        assert_eq!(
            save("report.pdf", here, Some("report.pdf"), taken),
            Answer::Chosen(vec![here.join("report.pdf")])
        );
        assert_eq!(
            save(" new.pdf ", here, None, taken),
            Answer::Chosen(vec![here.join("new.pdf")])
        );
    }

    #[test]
    fn a_save_under_a_folder_name_goes_into_it() {
        let here = Path::new("/home/x");
        assert_eq!(save("docs", here, None, |_| Some(true)), Answer::Enter("docs".into()));
    }

    #[test]
    fn a_save_with_no_name_or_a_path_says_so() {
        let here = Path::new("/home/x");
        for typed in ["", "  ", "a/b", "..", "."] {
            assert!(matches!(save(typed, here, None, |_| None), Answer::Say(_)), "{typed:?}");
        }
    }
}
