pub mod fuzzy;
pub mod i18n;
pub mod theme;
pub mod vt;

/// Canonical public GitHub repository slug used by TUI footer and release checks.
pub const REPO_SLUG: &str = "corral-dev/corral-tui";

/// Canonical public GitHub repository URL derived from [`REPO_SLUG`].
pub fn repo_url() -> String {
    format!("https://github.com/{REPO_SLUG}")
}
