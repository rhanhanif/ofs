//! Capabilities: what an application is allowed to touch (`specs/sandbox.md` §2).
//!
//! A capability is `cap.<class>[.<subclass>][:<glob>]`. The glob is the format's and not the
//! shell's: `*` matches inside one path component and `**` matches any number of components.
//! Matching is on components and not on characters, so `/apps/x/**` cannot match
//! `/apps/xy/secret` — a text prefix match would, and that is the bug this module exists to
//! not have.

/// Whether `caps` (an application's `caps` file) allows `class` on `path`.
///
/// `path` must already be resolved — no `..`, no symlink left to follow — because a capability
/// is a statement about the object and not about how it was spelled.
pub fn allows(caps: &str, class: &str, path: &str) -> bool {
    for line in caps.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (name, pattern) = match line.find(':') {
            Some(at) => (&line[..at], &line[at + 1..]),
            None => (line, ""),
        };
        let Some(name) = name.strip_prefix("cap.") else {
            continue;
        };
        if name != class {
            continue;
        }
        if pattern.is_empty() || glob(pattern, path) {
            return true;
        }
    }
    false
}

/// The format's glob over path components.
fn glob(pattern: &str, path: &str) -> bool {
    let at: ::alloc::vec::Vec<&str> = pattern.split('/').filter(|part| !part.is_empty()).collect();
    let name: ::alloc::vec::Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    components(&at, &name)
}

fn components(pattern: &[&str], name: &[&str]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((&"**", rest)) => {
            // `**` matches nothing or any run: every split that follows it is a candidate.
            for skip in 0..=name.len() {
                if components(rest, &name[skip..]) {
                    return true;
                }
            }
            false
        }
        Some((part, rest)) => match name.split_first() {
            Some((next, tail)) => {
                component(part.as_bytes(), next.as_bytes()) && components(rest, tail)
            }
            None => false,
        },
    }
}

fn component(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            component(&pattern[1..], name)
                || (!name.is_empty() && component(pattern, &name[1..]))
        }
        (Some(a), Some(b)) if a == b => component(&pattern[1..], &name[1..]),
        _ => false,
    }
}
