//! Keeps `.ftl` writes inside the locale directory.
//!
//! `_path=` and the key come from the Python sources, which `ftl extract` may run on without
//! trusting them, e.g. in CI on a pull request. A `_path` with `..`, an absolute path or a
//! symlinked directory would make `ftl extract` write outside the locale directory (CWE-22,
//! CWE-59), and a key with a line break would write any text into the file.

use std::io;
use std::path::{Component, Path};

/// Why the `_path=` of a call is refused, or `None` when it names a file inside the locale
/// directory. `raw` is the string literal as written; the default file name has not been added
/// yet. Both `/` and `\` separate directories here, whatever the OS, so a call is judged the
/// same on every platform.
pub(crate) fn raw_ftl_path_error(raw: &str) -> Option<&'static str> {
    if raw.starts_with(['/', '\\']) {
        return Some("is an absolute path");
    }
    if raw.contains(':') {
        return Some("contains `:`, as a drive or a stream name does");
    }
    if raw.chars().any(char::is_control) {
        return Some("contains a control character");
    }
    for segment in raw.split(['/', '\\']) {
        if segment == ".." {
            return Some("goes up with `..`");
        }
        // Windows drops a trailing dot or space, so `.. ` could become `..`.
        if segment != "." && (segment.ends_with('.') || segment.ends_with(' ')) {
            return Some("has a directory or file name ending in `.` or a space");
        }
    }
    None
}

/// Whether the resolved path names a `.ftl` file.
pub(crate) fn is_ftl_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "ftl")
}

/// Whether `key` is a Fluent message identifier: `[a-zA-Z][a-zA-Z0-9_-]*`. Any other key would be
/// written into the `.ftl` file as it is.
pub(crate) fn is_fluent_identifier(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Checks a file `ftl extract` is about to write, relative to `lang_dir`: a `.ftl` file made only
/// of plain names, and no symlink or junction on the way to it inside `lang_dir`. `lang_dir`
/// itself may be a link; it comes from the configuration.
///
/// The matcher already refuses such paths; this catches the ones that reach the writer another
/// way, such as an extraction cache written by an older version.
pub(crate) fn check_write_path(lang_dir: &Path, path: &Path) -> Result<(), String> {
    if !path
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err(format!(
            "{}: refusing to write outside the locale directory",
            path.display()
        ));
    }
    if !is_ftl_file(path) {
        return Err(format!(
            "{}: refusing to write a file that is not `.ftl`",
            path.display()
        ));
    }

    let mut current = lang_dir.to_path_buf();
    for component in path.components() {
        current.push(component);
        match current.symlink_metadata() {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "{}: refusing to write through the link {}",
                    path.display(),
                    current.display()
                ));
            }
            Ok(_) => {}
            // Nothing below a missing directory exists yet, so there is no link to follow.
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => return Err(format!("{}: {err}", current.display())),
        }
    }
    Ok(())
}

/// Makes `link` a link to the directory `target`: a symlink on Unix, a junction on Windows,
/// which needs no privileges, unlike a directory symlink.
#[cfg(test)]
pub(crate) fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn test_raw_ftl_path_error() {
        for raw in [
            "menu.ftl",
            "pages/main.ftl",
            "pages\\main.ftl",
            "pages",
            "pages/",
            "./menu.ftl",
            ".hidden/menu.ftl",
            "v1.2/menu.ftl",
        ] {
            assert_eq!(raw_ftl_path_error(raw), None, "{raw}");
        }
        for raw in [
            "/etc/menu.ftl",
            "\\menu.ftl",
            "C:/menu.ftl",
            "C:menu.ftl",
            "menu.ftl:stream",
            "../menu.ftl",
            "pages/../../menu.ftl",
            "..\\menu.ftl",
            "..",
            ".. /menu.ftl",
            "... /menu.ftl",
            "pages./menu.ftl",
            "menu.ftl.",
            "menu.ftl ",
            "pages\n/menu.ftl",
            "menu\0.ftl",
        ] {
            assert!(raw_ftl_path_error(raw).is_some(), "{raw:?}");
        }
    }

    #[test]
    fn test_is_fluent_identifier() {
        for key in ["a", "hello", "menu-title", "user_profile", "A1-b_2"] {
            assert!(is_fluent_identifier(key), "{key}");
        }
        for key in [
            "",
            "1st",
            "-term",
            "_x",
            "a b",
            "a\nb",
            "a.b",
            "a=b",
            "привіт",
            "a#",
        ] {
            assert!(!is_fluent_identifier(key), "{key:?}");
        }
    }

    #[test]
    fn test_check_write_path_refuses_paths_out_of_the_locale() {
        let temp = TempDir::new().unwrap();
        let lang_dir = temp.path().join("en");
        fs::create_dir_all(&lang_dir).unwrap();

        assert!(check_write_path(&lang_dir, Path::new("menu.ftl")).is_ok());
        assert!(check_write_path(&lang_dir, Path::new("new/dir/menu.ftl")).is_ok());
        for path in ["../menu.ftl", "pages/../../menu.ftl", "menu.py", "pages"] {
            assert!(
                check_write_path(&lang_dir, Path::new(path)).is_err(),
                "{path}"
            );
        }
        let absolute = temp.path().join("outside.ftl");
        assert!(check_write_path(&lang_dir, &absolute).is_err());
    }

    #[test]
    fn test_check_write_path_refuses_a_linked_directory() {
        let temp = TempDir::new().unwrap();
        let lang_dir = temp.path().join("en");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&lang_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        link_dir(&outside, &lang_dir.join("link"));

        let error = check_write_path(&lang_dir, Path::new("link/menu.ftl")).unwrap_err();
        assert!(error.contains("through the link"), "{error}");

        // The locale directory itself may be a link.
        let linked_lang = temp.path().join("linked-en");
        link_dir(&lang_dir, &linked_lang);
        assert!(check_write_path(&linked_lang, &PathBuf::from("menu.ftl")).is_ok());
    }
}
