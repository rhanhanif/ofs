//! Enforcement: the one place a path is asked whether the caller may touch it.
//!
//! `specs/sandbox.md` §4 names the enforcement points and this slice has exactly one — a
//! program opening something under `/disk/`. The decision is [`super::sandbox::allows`]; what
//! this adds is the two facts that decision needs: which application is asking, and what its
//! `caps` file says.
//!
//! A program that is not a package gets no answer from here, and "no answer" is not "yes": the
//! disk filesystem under `/disk/` is the store, and a caller without an app view has no
//! capability to open anything in it. That is the same rule §3 states from the other side —
//! an application starts with access to nothing.

use crate::storage::sandbox;

/// Why a path was refused, with the number the errno line needs.
#[derive(Copy, Clone)]
pub enum Refusal {
    /// The caller is a program and not an installed application: there is no `caps` file to
    /// consult, so there is no capability that could have granted this.
    NoApplication,
    /// The application exists and its `caps` file does not allow the class and path.
    NotGranted,
}

impl Refusal {
    pub fn errno(self) -> i64 {
        match self {
            Refusal::NoApplication => -13, // EACCES
            Refusal::NotGranted => -13,
        }
    }
}

/// The class an open with `flags` needs, as the manifest's names spell it.
pub fn class_for_open(writing: bool) -> &'static str {
    if writing {
        "fs.write"
    } else {
        "fs.read"
    }
}

/// Whether the running application may `class` the resolved `path`.
///
/// `caps` is the text of the application's `caps` file, or `None` when the caller is not an
/// installed application. The caller passes it in because reading it here would need the
/// filesystem that is being guarded — a check that asks the thing it guards is not a check.
pub fn check(caps: Option<&str>, class: &str, path: &str) -> Result<(), Refusal> {
    match caps {
        Some(text) if sandbox::allows(text, class, path) => Ok(()),
        Some(_) => Err(Refusal::NotGranted),
        None => Err(Refusal::NoApplication),
    }
}
