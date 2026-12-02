//! Windows verbatim (`\\?\`) path-prefix normalization for display and shell hand-off.
//!
//! `std::fs::canonicalize` returns verbatim paths on Windows (`\\?\C:\dir`,
//! `\\?\UNC\server\share\dir`). Those are correct for filesystem access but leak into UI text,
//! `CF_UNICODETEXT`, and `CF_HDROP`, where Explorer and `GetFileDropList()` reject them. The
//! helpers here strip only the two prefix shapes with a plain equivalent and leave every other
//! path (including `\\?\Volume{..}\` and `\\?\GLOBALROOT\`) untouched. Pure string logic, so it is
//! testable on every host.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

const VERBATIM_PREFIX: &[u8; 4] = br"\\?\";

/// Leading UTF-16 units [`strip_verbatim_wide`] must see to classify any prefix (`\\?\UNC\x`).
pub const VERBATIM_HEAD_UNITS: usize = 9;
const UNC_MARKER: &[u8; 4] = b"UNC\\";

/// Shape of a strippable verbatim prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verbatim {
    /// `\\?\C:\...`: drop the first four units.
    Disk,
    /// `\\?\UNC\server\share\...`: drop eight units and restore a leading `\\`.
    Unc,
}

/// Classify a path given as ASCII-comparable code units (`u8` bytes or `u16` UTF-16 units).
fn classify<T: Copy + Into<u32>>(units: &[T]) -> Option<Verbatim> {
    let matches_at = |offset: usize, expected: &[u8]| {
        expected.iter().enumerate().all(|(i, &want)| {
            units
                .get(offset + i)
                .is_some_and(|&unit| unit.into() == u32::from(want))
        })
    };
    if !matches_at(0, VERBATIM_PREFIX) {
        return None;
    }
    let ascii_at = |offset: usize| units.get(offset).and_then(|&u| char::from_u32(u.into()));

    let is_unc = UNC_MARKER.iter().enumerate().all(|(i, &want)| {
        ascii_at(4 + i).is_some_and(|c| c.eq_ignore_ascii_case(&char::from(want)))
    });
    if is_unc && units.len() > 8 {
        return Some(Verbatim::Unc);
    }
    let drive = ascii_at(4).is_some_and(|c| c.is_ascii_alphabetic());
    let colon = ascii_at(5) == Some(':');
    let boundary = units.len() == 6 || ascii_at(6) == Some('\\');
    (drive && colon && boundary).then_some(Verbatim::Disk)
}

/// Strip a leading verbatim prefix from `path` text, or return it unchanged.
///
/// `\\?\C:\a` becomes `C:\a`; `\\?\UNC\srv\share\a` becomes `\\srv\share\a`.
#[must_use]
pub fn strip_verbatim(path: &str) -> Cow<'_, str> {
    match classify(path.as_bytes()) {
        Some(Verbatim::Disk) => Cow::Borrowed(&path[4..]),
        Some(Verbatim::Unc) => Cow::Owned(format!(r"\\{}", &path[8..])),
        None => Cow::Borrowed(path),
    }
}

/// UTF-16 variant of [`strip_verbatim`] that preserves unpaired surrogates in Windows paths.
#[must_use]
pub fn strip_verbatim_wide(units: &[u16]) -> Cow<'_, [u16]> {
    match classify(units) {
        Some(Verbatim::Disk) => Cow::Borrowed(&units[4..]),
        Some(Verbatim::Unc) => {
            let mut out = Vec::with_capacity(units.len() - 6);
            out.extend([u16::from(b'\\'); 2]);
            out.extend_from_slice(&units[8..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(units),
    }
}

/// Plain Win32 text for `path`, suitable for UI labels and `CF_UNICODETEXT`.
#[must_use]
pub fn display_text(path: &Path) -> String {
    strip_verbatim(&path.to_string_lossy()).into_owned()
}

/// Plain Win32 path for shell and clipboard hand-off, borrowing when nothing needs stripping.
///
/// Non-UTF-8 paths pass through unchanged; use [`strip_verbatim_wide`] to keep those lossless.
#[must_use]
pub fn shell_path(path: &Path) -> Cow<'_, Path> {
    path.to_str()
        .map_or(Cow::Borrowed(path), |text| match strip_verbatim(text) {
            Cow::Borrowed(stripped) if stripped.len() == text.len() => Cow::Borrowed(path),
            stripped => Cow::Owned(PathBuf::from(stripped.into_owned())),
        })
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::path::Path;

    use super::{display_text, shell_path, strip_verbatim, strip_verbatim_wide};

    #[test]
    fn strips_disk_and_unc_prefixes_only() {
        assert_eq!(strip_verbatim(r"\\?\C:\Users\a"), r"C:\Users\a");
        assert_eq!(strip_verbatim(r"\\?\c:\"), r"c:\");
        assert_eq!(strip_verbatim(r"\\?\C:"), "C:");
        assert_eq!(strip_verbatim(r"\\?\UNC\srv\share\x"), r"\\srv\share\x");
        assert_eq!(strip_verbatim(r"\\?\unc\srv\share"), r"\\srv\share");
    }

    #[test]
    fn leaves_plain_and_non_strippable_paths_untouched() {
        for keep in [
            r"C:\Users\a",
            r"\\srv\share\a",
            r"\\?\Volume{0123}\a",
            r"\\?\GLOBALROOT\Device\x",
            r"\\?\UNC",
            r"\\?\UNC\",
            r"\\?\C:file",
            r"\\?\1:\a",
            r"\\?\",
            "",
            "/home/admin/a",
        ] {
            assert!(
                matches!(strip_verbatim(keep), Cow::Borrowed(text) if text == keep),
                "{keep:?} must pass through"
            );
        }
    }

    #[test]
    fn wide_variant_matches_text_variant_and_keeps_surrogates() {
        let disk: Vec<u16> = r"\\?\C:\Café".encode_utf16().collect();
        let plain: Vec<u16> = r"C:\Café".encode_utf16().collect();
        assert_eq!(strip_verbatim_wide(&disk).as_ref(), plain.as_slice());

        let unc: Vec<u16> = r"\\?\UNC\srv\sh".encode_utf16().collect();
        let plain_unc: Vec<u16> = r"\\srv\sh".encode_utf16().collect();
        assert_eq!(strip_verbatim_wide(&unc).as_ref(), plain_unc.as_slice());

        let mut lone: Vec<u16> = r"\\?\C:\x".encode_utf16().collect();
        lone.push(0xD800);
        let stripped = strip_verbatim_wide(&lone);
        assert_eq!(stripped.last(), Some(&0xD800));
        assert_eq!(stripped.len(), lone.len() - 4);
    }

    #[test]
    fn text_and_shell_helpers_normalize_paths() {
        assert_eq!(display_text(Path::new(r"\\?\C:\a\b")), r"C:\a\b");
        assert_eq!(shell_path(Path::new(r"\\?\C:\a\b")), Path::new(r"C:\a\b"));
        assert!(matches!(shell_path(Path::new(r"C:\a\b")), Cow::Borrowed(_)));
    }
}
