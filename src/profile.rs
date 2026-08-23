//! Where the browser keeps what it remembers between runs.
//!
//! Bookmarks, `localStorage`, the window's last size and the cookie jar all
//! belong in one place, so that "delete my browsing data" has one directory to
//! answer for, and so a second copy of the app does not scatter files under a
//! different name.

use std::path::PathBuf;

/// The directory this app's data lives in, if the environment says where.
///
/// `APPDATA` on Windows; the XDG variable or the home directory elsewhere.
/// `None` means there is nowhere to write — a stripped environment, or a test
/// harness — and every caller treats that as "keep it in memory only" rather
/// than as a failure.
pub fn profile_dir() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("XDG_DATA_HOME"))
        .or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(base).join("Mistilteinn"))
}

/// One file inside the profile directory.
pub fn profile_path(file_name: &str) -> Option<PathBuf> {
    Some(profile_dir()?.join(file_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_file_sits_inside_the_profile_directory() {
        // Whether there is a directory at all depends on the environment, but
        // if there is one, everything that persists goes into it together.
        if let Some(path) = profile_path("cookies.json") {
            assert_eq!(path.parent(), profile_dir().as_deref());
            assert_eq!(path.file_name().unwrap(), "cookies.json");
        }
    }
}
