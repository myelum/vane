//! Core domain types and pure logic for Vane.
//!
//! Kept free of UI and operating-system dependencies so domain rules stay fast to test.

pub mod actions;
pub mod instant;
pub mod query;
pub mod rank;
pub mod verbatim;

/// Canonical lowercase executable name.
pub const APP_NAME: &str = "vane";

/// Workspace package version embedded at compile time.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Format the CLI version line (`vane <version>`).
#[must_use]
pub fn version_line() -> String {
    format!("{APP_NAME} {APP_VERSION}")
}

#[cfg(test)]
mod tests {
    use super::{APP_NAME, APP_VERSION, version_line};

    #[test]
    fn version_line_includes_name_and_semver() {
        let line = version_line();
        assert_eq!(line, format!("{APP_NAME} {APP_VERSION}"));
        assert!(
            !APP_VERSION.is_empty(),
            "package version must be populated by Cargo"
        );
    }
}
