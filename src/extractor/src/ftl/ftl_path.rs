//! Keeps `.ftl` writes inside the locale directory.
//!
//! `_path=` and the key come from the Python sources, which `ftl extract` may run on without
//! trusting them, e.g. in CI on a pull request. A `_path` with `..`, an absolute path or a
//! symlinked directory would make `ftl extract` write outside the locale directory (CWE-22,
//! CWE-59), and a key with a line break would write any text into the file.

use std::path::{Component, Path, PathBuf};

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
    // A hidden or ignored directory is not refused here: whether the walk for `.ftl` files goes
    // into it depends on the ignore files of each locale, where a rule such as `!.shown/` asks
    // for a hidden one. [`check_write_path`] asks the walk, locale by locale, before writing.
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
///
/// A new file, one that was not read, `was_read` being whether it was, and does not exist, must
/// be one the walk for `.ftl` files would read, or the next run would find it there unread and
/// refuse to write it: not in a hidden directory, by name or by the hidden attribute of
/// Windows, nor ignored by a `.gitignore` or `.ignore` of the locale. The walk itself answers,
/// with [`common::ftl_walk_skip`], so a hidden directory that a rule such as `!.shown/` asks for
/// is written into. A file that exists and was not read is [`check_unread_target`]'s.
pub(crate) fn check_write_path(lang_dir: &Path, path: &Path, was_read: bool) -> Result<(), String> {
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
            // A missing entry, or one under a file (`ENOTDIR` on Unix), has nothing below it to
            // follow: the write itself then fails with the real error, as before.
            Err(_) => break,
        }
    }

    if was_read || lang_dir.join(path).symlink_metadata().is_ok() {
        return Ok(());
    }
    match common::ftl_walk_skip(lang_dir, path) {
        Ok(None) => Ok(()),
        Ok(Some(skip @ common::WalkSkip::Hidden { .. })) => Err(format!(
            "{}: refusing to create a file in a hidden directory, where `ftl` reads no files: \
             {skip}",
            path.display()
        )),
        Ok(Some(skip)) => Err(format!(
            "{}: refusing to create a file `ftl` would not read: {skip}",
            path.display()
        )),
        Err(error) => Err(format!(
            "{}: refusing to create a file without knowing whether `ftl` would read it: \
             {error:#}",
            path.display()
        )),
    }
}

/// Refuses to write a file that exists although `ftl extract` did not read it, `was_read` being
/// whether it did. `path` is relative to `lang_dir`.
///
/// The files `extract` reads are the ones it merges into: a file it skipped because it is
/// hidden, named in a `.gitignore` or `.ignore`, or spelled in another case on a disk that
/// ignores case looks like a new file, and writing it would replace every translation in it
/// with the few keys the code names for it.
pub(crate) fn check_unread_target(
    lang_dir: &Path,
    path: &Path,
    was_read: bool,
) -> Result<(), String> {
    // A file that was read is merged into; only for another one is the disk asked.
    if was_read {
        return Ok(());
    }
    // A directory of that name is not a file to lose; writing over it fails on its own.
    let exists = lang_dir
        .join(path)
        .symlink_metadata()
        .is_ok_and(|metadata| !metadata.is_dir());
    if !exists {
        return Ok(());
    }
    Err(format!(
        "{}: exists but is not one of the .ftl files `ftl` reads (hidden, ignored, or spelled \
         in another case); refusing to overwrite it",
        path.display()
    ))
}

/// Each leading part of `path`, the shortest first and `path` itself last: lowercased, with `/`
/// between the names, and as it is spelled. The lowercased one is the same for every spelling
/// that is one file or directory where case is ignored.
fn leading_parts(path: &Path) -> Vec<(String, PathBuf)> {
    let mut folded = String::new();
    let mut spelled = PathBuf::new();
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .map(|name| {
            if !folded.is_empty() {
                folded.push('/');
            }
            folded.push_str(&name.to_string_lossy().to_lowercase());
            spelled.push(name);
            (folded.clone(), spelled.clone())
        })
        .collect()
}

/// The files `ftl` is about to write whose names differ only in case from one another, or
/// whose directories do, when at least one of the spellings is new: `(path, was_read)` for each
/// file, relative to the locale directory. `walked_dirs` are the directories of the locale the
/// walk for `.ftl` files goes into, relative as well; a directory of a file that was read
/// counts as one of them without being listed.
///
/// `menu.ftl` and `Menu.ftl` are one file on Windows and macOS. Both would be written there,
/// one over the other, and whichever came second would leave only its own keys. Two files that
/// both exist are someone's choice on a disk that tells them apart, and are left alone.
///
/// A directory on the way to a file is compared the same way, at every level: `Pages/new.ftl`
/// next to `pages/menu.ftl` would be written into `pages` there, and read back from it under
/// a name no call has. Two spellings that both exist are left alone, and a file spelled as
/// either goes into it.
///
/// Only names are compared, so the answer is the same on every disk.
pub(crate) fn case_collisions<'a>(
    paths: impl Iterator<Item = (&'a Path, bool)>,
    walked_dirs: &[PathBuf],
) -> Vec<String> {
    use std::collections::{BTreeMap, BTreeSet};

    let paths = paths.collect::<Vec<_>>();
    // Nothing collides without a new name, which is every run that creates no file.
    if paths.iter().all(|(_, was_read)| *was_read) {
        return Vec::new();
    }

    // Every spelling of every directory by its lowercased name, with whether it exists.
    let mut dirs: BTreeMap<String, BTreeMap<PathBuf, bool>> = BTreeMap::new();
    let mut add_dir = |folded: String, spelled: PathBuf, exists: bool| {
        *dirs.entry(folded).or_default().entry(spelled).or_default() |= exists;
    };
    for dir in walked_dirs {
        for (folded, spelled) in leading_parts(dir) {
            add_dir(folded, spelled, true);
        }
    }

    let mut by_folded_name: BTreeMap<String, Vec<(&Path, bool)>> = BTreeMap::new();
    // The directories on the way to each new file, the outermost first.
    let mut dirs_of_new_files = Vec::new();
    for &(path, was_read) in &paths {
        let mut parts = leading_parts(path);
        let folded = parts.pop().map(|(folded, _)| folded).unwrap_or_default();
        by_folded_name
            .entry(folded)
            .or_default()
            .push((path, was_read));
        for (folded, spelled) in &parts {
            add_dir(folded.clone(), spelled.clone(), was_read);
        }
        if !was_read {
            dirs_of_new_files.push(parts);
        }
    }

    // A new file names the outermost directory on its way that is itself new and is spelled
    // in another way too. Whatever is below that one is spelled in two ways at least because
    // of it, and is not named.
    let colliding_dirs = dirs_of_new_files
        .iter()
        .filter_map(|parts| {
            parts.iter().find(|(folded, spelled)| {
                let spellings = &dirs[folded];
                spellings.len() > 1 && !spellings[spelled]
            })
        })
        .map(|(folded, _)| folded)
        .collect::<BTreeSet<_>>();
    let dir_collisions = colliding_dirs.into_iter().map(|folded| {
        let names = dirs[folded]
            .keys()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>()
            .join(" and ");
        format!(
            "{names}: differ only in case, which is one directory on Windows and macOS; \
             refusing to write into them"
        )
    });

    let file_collisions = by_folded_name
        .into_values()
        .filter(|group| group.len() > 1 && group.iter().any(|(_, was_read)| !was_read))
        .map(|mut group| {
            group.sort_unstable();
            let names = group
                .iter()
                .map(|(path, _)| path.display().to_string())
                .collect::<Vec<_>>()
                .join(" and ");
            format!(
                "{names}: differ only in case, which is one file on Windows and macOS; \
                 refusing to write them"
            )
        });

    dir_collisions.chain(file_collisions).collect()
}

/// [`case_collisions`] for the files about to be written in the locale directory `lang_dir`.
///
/// The directories of the locale are listed by the walk that finds its `.ftl` files, so one
/// without a `.ftl` file in it is compared too, and a hidden or ignored one is not: the files
/// in it are not read either, and [`check_unread_target`] is what protects them. They are
/// listed only when a new file is inside a directory, which few runs have.
pub(crate) fn locale_case_collisions<'a>(
    lang_dir: &Path,
    paths: impl Iterator<Item = (&'a Path, bool)>,
) -> anyhow::Result<Vec<String>> {
    let paths = paths.collect::<Vec<_>>();
    let new_file_in_a_directory = paths.iter().any(|(path, was_read)| {
        !was_read
            && path
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .nth(1)
                .is_some()
    });
    let walked_dirs = if new_file_in_a_directory {
        common::ftl_dirs(lang_dir, common::FtlWalk::Filtered)?
            .into_iter()
            .filter_map(|dir| dir.strip_prefix(lang_dir).map(Path::to_path_buf).ok())
            .collect()
    } else {
        Vec::new()
    };
    Ok(case_collisions(paths.into_iter(), &walked_dirs))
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

/// Gives the directory `dir` the hidden attribute of Windows.
#[cfg(all(test, windows))]
pub(crate) fn hide_dir(dir: &Path) {
    let status = std::process::Command::new("attrib")
        .arg("+h")
        .arg(dir)
        .status()
        .unwrap();
    assert!(status.success());
}

/// Whether file names in `dir` ignore case, so that a file is found under any spelling of its
/// name. That belongs to the volume, and on Linux to the directory, not to the operating
/// system: APFS can tell names apart and ext4 can fold them. So it is looked up in the very
/// directory a test works in.
#[cfg(test)]
pub(crate) fn names_ignore_case(dir: &Path) -> bool {
    let probe = dir.join("case-probe");
    std::fs::write(&probe, "").unwrap();
    let ignores_case = dir.join("CASE-PROBE").exists();
    std::fs::remove_file(&probe).unwrap();
    ignores_case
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
            "v1.2/menu.ftl",
            // A `.ftl` file is read whatever its name starts with.
            ".menu.ftl",
            "pages/.menu.ftl",
            "./.menu.ftl",
            ".menu.ftl/",
            // A hidden directory is judged on the disk of each locale, by `check_write_path`:
            // a rule such as `!.hidden/` makes the walk for `.ftl` files go into it.
            ".hidden/menu.ftl",
            ".hidden",
            ".hidden/",
            "./.hidden/menu.ftl",
            "pages/.hidden/menu.ftl",
            "pages\\.hidden\\menu.ftl",
            "pages/.hidden",
            ".a.b/menu.ftl",
            "..hidden/menu.ftl",
            ".hidden/.menu.ftl",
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

        for was_read in [false, true] {
            assert!(check_write_path(&lang_dir, Path::new("menu.ftl"), was_read).is_ok());
            assert!(check_write_path(&lang_dir, Path::new("new/dir/menu.ftl"), was_read).is_ok());
            for path in ["../menu.ftl", "pages/../../menu.ftl", "menu.py", "pages"] {
                assert!(
                    check_write_path(&lang_dir, Path::new(path), was_read).is_err(),
                    "{path}"
                );
            }
            let absolute = temp.path().join("outside.ftl");
            assert!(check_write_path(&lang_dir, &absolute, was_read).is_err());
        }
    }

    #[test]
    fn test_check_write_path_refuses_a_new_file_in_a_hidden_directory() {
        let temp = TempDir::new().unwrap();
        let lang_dir = temp.path().join("en");
        fs::create_dir_all(&lang_dir).unwrap();

        for path in [
            ".drafts/menu.ftl",
            "pages/.drafts/menu.ftl",
            ".a/b/menu.ftl",
        ] {
            let error = check_write_path(&lang_dir, Path::new(path), false).unwrap_err();
            assert!(error.contains("hidden directory"), "{error}");
            // One that was read is in a directory an ignore file asks for.
            assert!(
                check_write_path(&lang_dir, Path::new(path), true).is_ok(),
                "{path}"
            );
        }
        // A `.ftl` file is read whatever its name starts with.
        for path in [".menu.ftl", "pages/.menu.ftl"] {
            assert!(
                check_write_path(&lang_dir, Path::new(path), false).is_ok(),
                "{path}"
            );
        }
    }

    #[test]
    fn test_check_write_path_asks_the_walk_about_a_new_file() {
        let temp = TempDir::new().unwrap();
        let lang_dir = temp.path().join("en");
        fs::create_dir_all(lang_dir.join("build")).unwrap();
        fs::create_dir_all(lang_dir.join("pages")).unwrap();
        fs::create_dir_all(lang_dir.join(".shown")).unwrap();
        fs::write(lang_dir.join(".gitignore"), "build/\n!.shown/\n!.new/\n").unwrap();
        fs::write(lang_dir.join("pages").join(".ignore"), "wip.ftl\n").unwrap();
        let check = |path: &str, was_read: bool| {
            check_write_path(&lang_dir, &path.split('/').collect::<PathBuf>(), was_read)
                .map_err(|error| error.replace('\\', "/"))
        };

        let error = check("build/menu.ftl", false).unwrap_err();
        assert_eq!(
            error,
            "build/menu.ftl: refusing to create a file `ftl` would not read: `build` is ignored \
             by the rule `build/` in `.gitignore`"
        );
        let error = check("pages/wip.ftl", false).unwrap_err();
        assert!(
            error.ends_with("`pages/wip.ftl` is ignored by the rule `wip.ftl` in `pages/.ignore`"),
            "{error}"
        );
        let error = check(".drafts/menu.ftl", false).unwrap_err();
        assert!(
            error.ends_with("`.drafts` is a hidden directory (its name starts with `.`)"),
            "{error}"
        );

        // A hidden directory a rule asks for, whether or not it exists yet.
        assert_eq!(check(".shown/menu.ftl", false), Ok(()));
        assert_eq!(check(".new/menu.ftl", false), Ok(()));
        // A file that was read is merged into where it is.
        assert_eq!(check("build/menu.ftl", true), Ok(()));
        // One that exists and was not read is `check_unread_target`'s.
        fs::write(lang_dir.join("build").join("old.ftl"), "old = Old\n").unwrap();
        assert_eq!(check("build/old.ftl", false), Ok(()));
        assert!(
            check_unread_target(&lang_dir, &PathBuf::from("build").join("old.ftl"), false).is_err()
        );
    }

    #[test]
    fn test_check_unread_target_refuses_an_existing_file_that_was_not_read() {
        let temp = TempDir::new().unwrap();
        let lang_dir = temp.path().join("en");
        fs::create_dir_all(lang_dir.join(".drafts")).unwrap();
        fs::write(lang_dir.join(".drafts/menu.ftl"), "draft = Draft\n").unwrap();
        fs::write(lang_dir.join("menu.ftl"), "menu = Menu\n").unwrap();

        let error =
            check_unread_target(&lang_dir, Path::new(".drafts/menu.ftl"), false).unwrap_err();
        assert!(error.contains("refusing to overwrite"), "{error}");

        // A file that was read is merged into, and one that does not exist is new.
        assert!(check_unread_target(&lang_dir, Path::new("menu.ftl"), true).is_ok());
        assert!(check_unread_target(&lang_dir, Path::new("new.ftl"), false).is_ok());
        assert!(check_unread_target(&lang_dir, Path::new("new/dir/menu.ftl"), false).is_ok());
    }

    #[test]
    fn test_case_collisions() {
        let collisions = |paths: &[(&str, bool)]| {
            case_collisions(
                paths
                    .iter()
                    .map(|(path, was_read)| (Path::new(*path), *was_read)),
                &[],
            )
        };

        assert!(collisions(&[("menu.ftl", true), ("pages/menu.ftl", false)]).is_empty());
        // Both exist: a disk that tells them apart holds two files.
        assert!(collisions(&[("menu.ftl", true), ("Menu.ftl", true)]).is_empty());

        let errors = collisions(&[
            ("menu.ftl", true),
            ("Menu.ftl", false),
            ("Pages/Main.ftl", false),
            ("pages/main.ftl", false),
            ("other.ftl", false),
        ]);
        // The directories first, then the files.
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(
            errors[0].starts_with("Pages and pages: differ only in case, which is one directory"),
            "{errors:?}"
        );
        assert!(errors[1].starts_with("Menu.ftl and menu.ftl: differ only in case"));
        assert!(
            errors[2].contains("differ only in case, which is one file"),
            "{errors:?}"
        );
        // Not only ASCII.
        assert_eq!(
            collisions(&[("Меню.ftl", false), ("меню.ftl", false)]).len(),
            1
        );
    }

    /// The collisions of `paths` in a locale whose walk went into `walked_dirs`, with `/` in
    /// the names.
    fn dir_collisions(paths: &[(&str, bool)], walked_dirs: &[&str]) -> Vec<String> {
        let walked_dirs = walked_dirs.iter().map(PathBuf::from).collect::<Vec<_>>();
        case_collisions(
            paths
                .iter()
                .map(|(path, was_read)| (Path::new(*path), *was_read)),
            &walked_dirs,
        )
        .into_iter()
        .map(|error| error.replace('\\', "/"))
        .collect()
    }

    const ONE_DIRECTORY: &str = ": differ only in case, which is one directory on Windows and \
                                 macOS; refusing to write into them";

    #[test]
    fn test_case_collisions_of_directories() {
        // A new file in a directory spelled as one that was read, or in a new one.
        for new in ["pages/new.ftl", "pages/deep/new.ftl", "other/new.ftl"] {
            let errors = dir_collisions(&[("pages/menu.ftl", true), (new, false)], &[]);
            assert!(errors.is_empty(), "{new}: {errors:?}");
        }

        // Next to a directory of a file that was read.
        assert_eq!(
            dir_collisions(&[("pages/menu.ftl", true), ("Pages/new.ftl", false)], &[]),
            [format!("Pages and pages{ONE_DIRECTORY}")]
        );
        // Next to a directory the walk went into, which holds no `.ftl` file.
        assert_eq!(
            dir_collisions(&[("Pages/new.ftl", false)], &["pages"]),
            [format!("Pages and pages{ONE_DIRECTORY}")]
        );
        // Two new files, and no directory yet.
        assert_eq!(
            dir_collisions(&[("Pages/a.ftl", false), ("pages/b.ftl", false)], &[]),
            [format!("Pages and pages{ONE_DIRECTORY}")]
        );
        // Not only ASCII.
        assert_eq!(
            dir_collisions(&[("Сторінки/a.ftl", false), ("сторінки/b.ftl", true)], &[]).len(),
            1
        );
    }

    #[test]
    fn test_case_collisions_of_directories_at_every_level() {
        assert_eq!(
            dir_collisions(
                &[("a/pages/menu.ftl", true), ("a/Pages/x.ftl", false)],
                &["a", "a/pages"]
            ),
            [format!("a/Pages and a/pages{ONE_DIRECTORY}")]
        );
        assert_eq!(
            dir_collisions(&[("a/b/Deep/x.ftl", false)], &["a", "a/b", "a/b/deep"]),
            [format!("a/b/Deep and a/b/deep{ONE_DIRECTORY}")]
        );

        // Only the outermost is named: `A/Pages` is not `a/pages` because `A` is not `a`.
        assert_eq!(
            dir_collisions(&[("a/pages/menu.ftl", true), ("A/Pages/x.ftl", false)], &[]),
            [format!("A and a{ONE_DIRECTORY}")]
        );
        // Each new file names the outermost on its own way.
        assert_eq!(
            dir_collisions(
                &[
                    ("a/pages/menu.ftl", true),
                    ("A/x.ftl", false),
                    ("a/Pages/y.ftl", false)
                ],
                &[]
            ),
            [
                format!("A and a{ONE_DIRECTORY}"),
                format!("a/Pages and a/pages{ONE_DIRECTORY}")
            ]
        );
    }

    #[test]
    fn test_case_collisions_leave_directories_that_both_exist_alone() {
        let read = [("pages/menu.ftl", true), ("Pages/main.ftl", true)];
        assert!(dir_collisions(&read, &["Pages", "pages"]).is_empty());

        // A new file spelled as either of them goes into it.
        for new in ["pages/new.ftl", "Pages/new.ftl", "Pages/deep/new.ftl"] {
            let mut paths = read.to_vec();
            paths.push((new, false));
            let errors = dir_collisions(&paths, &["Pages", "pages"]);
            assert!(errors.is_empty(), "{new}: {errors:?}");
        }
        // Both hold no `.ftl` file.
        assert!(dir_collisions(&[("Pages/new.ftl", false)], &["Pages", "pages"]).is_empty());

        // A third spelling would be a new directory.
        let mut paths = read.to_vec();
        paths.push(("PAGES/new.ftl", false));
        assert_eq!(
            dir_collisions(&paths, &["Pages", "pages"]),
            [format!("PAGES and Pages and pages{ONE_DIRECTORY}")]
        );

        // One level down, the directory is new although its name exists under the other one.
        let read = [("a/pages/menu.ftl", true), ("A/Pages/main.ftl", true)];
        let mut paths = read.to_vec();
        paths.push(("a/Pages/new.ftl", false));
        assert_eq!(
            dir_collisions(&paths, &[]),
            [format!("A/Pages and a/Pages and a/pages{ONE_DIRECTORY}")]
        );
    }

    #[test]
    fn test_case_collisions_name_the_directory_and_the_file() {
        // The files are one file too, as before directories were compared.
        let errors = dir_collisions(&[("pages/menu.ftl", true), ("Pages/menu.ftl", false)], &[]);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(errors[0], format!("Pages and pages{ONE_DIRECTORY}"));
        assert!(
            errors[1].starts_with("Pages/menu.ftl and pages/menu.ftl: differ only in case"),
            "{errors:?}"
        );
    }

    #[test]
    fn test_locale_case_collisions_compare_with_the_directories_of_the_walk() {
        let temp = TempDir::new().unwrap();
        let lang_dir = temp.path().join("en");
        // No `.ftl` file in `pages`; `.drafts` is hidden and `build` ignored.
        for dir in ["pages/deep", ".drafts", "build"] {
            fs::create_dir_all(lang_dir.join(dir)).unwrap();
        }
        fs::write(lang_dir.join(".gitignore"), "build/\n").unwrap();
        let collisions = |new: &str| {
            locale_case_collisions(&lang_dir, std::iter::once((Path::new(new), false)))
                .unwrap()
                .into_iter()
                .map(|error| error.replace('\\', "/"))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            collisions("Pages/new.ftl"),
            [format!("Pages and pages{ONE_DIRECTORY}")]
        );
        assert_eq!(
            collisions("pages/Deep/new.ftl"),
            [format!("pages/Deep and pages/deep{ONE_DIRECTORY}")]
        );
        for new in ["pages/new.ftl", "pages/deep/new.ftl", "new.ftl"] {
            assert!(collisions(new).is_empty(), "{new}");
        }
        // The walk does not go into these, as it does not read the files in them.
        for new in [".Drafts/new.ftl", "Build/new.ftl"] {
            assert!(collisions(new).is_empty(), "{new}");
        }
    }

    #[test]
    fn test_check_write_path_refuses_a_linked_directory() {
        let temp = TempDir::new().unwrap();
        let lang_dir = temp.path().join("en");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&lang_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        link_dir(&outside, &lang_dir.join("link"));

        let error = check_write_path(&lang_dir, Path::new("link/menu.ftl"), false).unwrap_err();
        assert!(error.contains("through the link"), "{error}");

        // The locale directory itself may be a link.
        let linked_lang = temp.path().join("linked-en");
        link_dir(&lang_dir, &linked_lang);
        assert!(check_write_path(&linked_lang, &PathBuf::from("menu.ftl"), false).is_ok());
    }
}
