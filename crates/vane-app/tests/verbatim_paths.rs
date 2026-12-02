//! Verbatim (`\\?\`) path normalization shared by result-row and preview `Location` text
//! (`cargo test -p vane-app --test verbatim_paths`).

use std::path::PathBuf;
use vane_app::local::display_path;

#[test]
fn display_path_strips_verbatim_disk_and_unc_prefixes() {
    assert_eq!(
        display_path(&PathBuf::from(r"\\?\C:\Users\admin\Documents")),
        r"C:\Users\admin\Documents"
    );
    assert_eq!(
        display_path(&PathBuf::from(r"\\?\UNC\fileserver\share\docs")),
        r"\\fileserver\share\docs"
    );
    assert_eq!(
        display_path(&PathBuf::from(r"D:\plain\folder")),
        r"D:\plain\folder"
    );
}
