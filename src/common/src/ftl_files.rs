use anyhow::{Context, Result};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Which `.ftl` files a directory walk should yield.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FtlWalk {
    /// Skip hidden entries and honor `.ignore` and `.gitignore` files found inside `dir`,
    /// whether or not `dir` is inside a git repository. Nothing outside `dir` is read. When a
    /// directory has both files, `.gitignore` rules win. This is what `extract` writes and
    /// what `check` validates.
    Filtered,
    /// Every `.ftl` file below `dir`, including hidden and ignored ones.
    All,
}

/// Lists every `.ftl` file below `dir`, sorted by path. A missing `dir` yields no files;
/// any other I/O error while walking is returned.
pub fn ftl_files(dir: &Path, walk: FtlWalk) -> Result<Vec<PathBuf>> {
    Ok(ftl_file_entries(dir, walk)?
        .into_iter()
        .map(|(path, _)| path)
        .collect())
}

/// [`ftl_files`] with the metadata of each file, as the directory listing gives it: on
/// Windows that costs no further call per file.
pub fn ftl_file_entries(dir: &Path, walk: FtlWalk) -> Result<Vec<(PathBuf, fs::Metadata)>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    walk_dir(dir, walk, None, &mut files, None)?;
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(files)
}

/// Lists every directory below `dir` the walk of [`ftl_files`] goes into, sorted by path,
/// whether or not it holds a `.ftl` file. `dir` itself is not listed, and a missing `dir`
/// yields nothing.
pub fn ftl_dirs(dir: &Path, walk: FtlWalk) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    walk_dir(dir, walk, None, &mut files, Some(&mut dirs))?;
    dirs.sort();
    Ok(dirs)
}

/// The ignore files of a directory and of every directory above it within the walk, the
/// nearest first.
struct IgnoreChain<'a> {
    /// `.gitignore`, which takes precedence over `.ignore` at any level.
    gitignore: Option<Gitignore>,
    ignore: Option<Gitignore>,
    parent: Option<&'a IgnoreChain<'a>>,
}

impl IgnoreChain<'_> {
    /// The decision of the `ignore` crate's walker, which the `.ftl` walk used to be: the
    /// nearest `.gitignore` rule, else the nearest `.ignore` rule.
    fn matched(&self, path: &Path, is_dir: bool) -> Match<()> {
        let gitignore = self.matched_by(path, is_dir, |link| link.gitignore.as_ref());
        if gitignore.is_none() {
            self.matched_by(path, is_dir, |link| link.ignore.as_ref())
        } else {
            gitignore
        }
    }

    fn matched_by(
        &self,
        path: &Path,
        is_dir: bool,
        file: impl Fn(&Self) -> Option<&Gitignore>,
    ) -> Match<()> {
        let mut chain = Some(self);
        while let Some(link) = chain {
            if let Some(rules) = file(link) {
                let matched = rules.matched(path, is_dir);
                if !matched.is_none() {
                    return matched.map(|_| ());
                }
            }
            chain = link.parent;
        }
        Match::None
    }
}

fn name_is(name: &OsStr, expected: &str) -> bool {
    // Windows file names are case-insensitive, so `.GITIGNORE` is opened as `.gitignore` too.
    if cfg!(windows) {
        name.as_encoded_bytes()
            .eq_ignore_ascii_case(expected.as_bytes())
    } else {
        name == expected
    }
}

/// The rules of an ignore file. As with the `ignore` crate's walker, a line that does not parse
/// or a file that cannot be read is skipped without a word, and the rest applies.
fn load_ignore_file(dir: &Path, path: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(dir);
    let _ = builder.add(path);
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// A name starting with `.`, or on Windows also the hidden attribute, which the directory
/// listing already carries.
fn is_hidden(entry: &fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        if entry
            .metadata()
            .is_ok_and(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
        {
            return true;
        }
    }
    entry.file_name().as_encoded_bytes().starts_with(b".")
}

/// Walks `dir` with the standard library: the `ignore` crate's walker opened `.ignore` and
/// `.gitignore` in every directory, which on Windows costs a failed open each and took most
/// of the time of listing a locale.
fn walk_dir(
    dir: &Path,
    walk: FtlWalk,
    parent: Option<&IgnoreChain<'_>>,
    files: &mut Vec<(PathBuf, fs::Metadata)>,
    mut dirs: Option<&mut Vec<PathBuf>>,
) -> Result<()> {
    let context = || format!("Failed to walk {}", dir.display());
    let mut listed = Vec::new();
    let (mut gitignore_path, mut ignore_path) = (None, None);
    for entry in fs::read_dir(dir).with_context(context)? {
        let entry = entry.with_context(context)?;
        if walk == FtlWalk::Filtered && entry.file_type().is_ok_and(|ft| !ft.is_dir()) {
            let name = entry.file_name();
            if name_is(&name, ".gitignore") {
                gitignore_path = Some(entry.path());
            } else if name_is(&name, ".ignore") {
                ignore_path = Some(entry.path());
            }
        }
        listed.push(entry);
    }

    let chain = IgnoreChain {
        gitignore: gitignore_path.map(|path| load_ignore_file(dir, &path)),
        ignore: ignore_path.map(|path| load_ignore_file(dir, &path)),
        parent,
    };

    for entry in listed {
        // Symbolic links are neither followed nor listed.
        let file_type = entry.file_type().with_context(context)?;
        let is_dir = file_type.is_dir();
        if !is_dir && !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let is_ftl = !is_dir && entry.file_name().as_encoded_bytes().ends_with(b".ftl");
        if !is_dir && !is_ftl {
            continue;
        }
        if walk == FtlWalk::Filtered {
            let matched = chain.matched(&path, is_dir);
            if matched.is_ignore() {
                continue;
            }
            // A `.ftl` file is asked for by the file type, so only an unasked-for directory is
            // left out for being hidden.
            if is_dir && !matched.is_whitelist() && is_hidden(&entry) {
                continue;
            }
        }
        if is_dir {
            if let Some(dirs) = dirs.as_deref_mut() {
                dirs.push(path.clone());
            }
            walk_dir(&path, walk, Some(&chain), files, dirs.as_deref_mut())?;
        } else {
            files.push((path, entry.metadata().with_context(context)?));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{FtlWalk, ftl_dirs, ftl_files};
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    fn names(files: &[PathBuf], root: &Path) -> Vec<String> {
        files
            .iter()
            .map(|file| {
                file.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect()
    }

    fn fixture() -> TempDir {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("pages")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::write(root.join("b.ftl"), "b = B\n").unwrap();
        fs::write(root.join("a.ftl"), "a = A\n").unwrap();
        fs::write(root.join("pages").join("main.ftl"), "m = M\n").unwrap();
        fs::write(root.join("ignored.ftl"), "i = I\n").unwrap();
        fs::write(root.join("gitignored.ftl"), "g = G\n").unwrap();
        fs::write(root.join(".hidden").join("h.ftl"), "h = H\n").unwrap();
        fs::write(root.join("notes.txt"), "not ftl").unwrap();
        // Both ignore files are honored without a git repository around the fixture.
        fs::write(root.join(".ignore"), "ignored.ftl\n").unwrap();
        fs::write(root.join(".gitignore"), "gitignored.ftl\n").unwrap();
        temp
    }

    #[test]
    fn test_filtered_walk_skips_hidden_and_ignored_files_and_sorts() {
        let temp = fixture();

        let files = ftl_files(temp.path(), FtlWalk::Filtered).unwrap();

        assert_eq!(
            names(&files, temp.path()),
            vec!["a.ftl", "b.ftl", "pages/main.ftl"]
        );
    }

    #[test]
    fn test_all_walk_includes_hidden_and_ignored_files() {
        let temp = fixture();

        let files = ftl_files(temp.path(), FtlWalk::All).unwrap();

        assert_eq!(
            names(&files, temp.path()),
            vec![
                ".hidden/h.ftl",
                "a.ftl",
                "b.ftl",
                "gitignored.ftl",
                "ignored.ftl",
                "pages/main.ftl"
            ]
        );
    }

    #[test]
    fn test_filtered_walk_ignores_rules_from_parent_directories() {
        let temp = TempDir::new().unwrap();
        let locale = temp.path().join("locales").join("en");
        fs::create_dir_all(&locale).unwrap();
        fs::write(temp.path().join(".gitignore"), "*.ftl\n").unwrap();
        fs::write(temp.path().join(".ignore"), "*.ftl\n").unwrap();
        fs::write(temp.path().join("locales").join(".gitignore"), "*.ftl\n").unwrap();
        fs::write(locale.join("main.ftl"), "m = M\n").unwrap();

        let files = ftl_files(&locale, FtlWalk::Filtered).unwrap();

        assert_eq!(names(&files, &locale), vec!["main.ftl"]);
    }

    /// The walk the standard-library one replaced.
    fn ignore_crate_walk(dir: &Path, walk: FtlWalk) -> Vec<PathBuf> {
        let mut types = ignore::types::TypesBuilder::new();
        types.add("ftl", "*.ftl").unwrap();
        types.select("ftl");
        let mut builder = ignore::WalkBuilder::new(dir);
        builder.types(types.build().unwrap());
        match walk {
            FtlWalk::Filtered => builder
                .parents(false)
                .git_ignore(false)
                .git_exclude(false)
                .git_global(false)
                .add_custom_ignore_filename(".gitignore"),
            FtlWalk::All => builder.standard_filters(false),
        };
        let mut files: Vec<PathBuf> = builder
            .build()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_some_and(|ft| ft.is_file()))
            .map(ignore::DirEntry::into_path)
            .collect();
        files.sort();
        files
    }

    #[test]
    fn test_walk_matches_the_ignore_crate_walker() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let files = [
            "a.ftl",
            ".dotted.ftl",
            "notes.txt",
            "pages/main.ftl",
            "pages/draft.ftl",
            "pages/keep.ftl",
            "pages/deep/x.ftl",
            "pages/deep/y.ftl",
            ".hidden/h.ftl",
            ".shown/s.ftl",
            "build/b.ftl",
            "both/one.ftl",
            "both/two.ftl",
        ];
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "k = V\n").unwrap();
        }
        let write = |path: &str, content: &str| fs::write(root.join(path), content).unwrap();
        write(".gitignore", "build/\n*.tmp\n!.shown/\n");
        write("pages/.ignore", "draft.ftl\nkeep.ftl\n");
        write("pages/.gitignore", "!keep.ftl\n");
        write("pages/deep/.ignore", "x.ftl\n");
        // In one directory, `.gitignore` wins over `.ignore`.
        write("both/.ignore", "one.ftl\n!two.ftl\n");
        write("both/.gitignore", "!one.ftl\ntwo.ftl\n");
        // A line that does not parse is skipped and the rest of the file applies.
        fs::create_dir_all(root.join("broken")).unwrap();
        write("broken/gone.ftl", "k = V\n");
        write("broken/kept.ftl", "k = V\n");
        write("broken/.gitignore", "[z-a]\ngone.ftl\n");
        // A directory named like an ignore file is not one.
        fs::create_dir_all(root.join("odd").join(".ignore")).unwrap();
        write("odd/o.ftl", "k = V\n");

        for walk in [FtlWalk::Filtered, FtlWalk::All] {
            assert_eq!(
                ftl_files(root, walk).unwrap(),
                ignore_crate_walk(root, walk),
                "{walk:?}"
            );
        }
    }

    #[test]
    fn test_missing_directory_yields_no_files() {
        let temp = TempDir::new().unwrap();

        let files = ftl_files(&temp.path().join("missing"), FtlWalk::Filtered).unwrap();

        assert!(files.is_empty());
        assert!(
            ftl_dirs(&temp.path().join("missing"), FtlWalk::Filtered)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_dirs_are_the_ones_the_walk_goes_into() {
        let temp = fixture();
        let root = temp.path();
        // Without a `.ftl` file in them, and one that `.gitignore` leaves out.
        fs::create_dir_all(root.join("empty").join("deeper")).unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("build").join("b.ftl"), "b = B\n").unwrap();
        fs::write(root.join(".gitignore"), "gitignored.ftl\nbuild/\n").unwrap();

        let dirs = ftl_dirs(root, FtlWalk::Filtered).unwrap();
        assert_eq!(names(&dirs, root), vec!["empty", "empty/deeper", "pages"]);

        let dirs = ftl_dirs(root, FtlWalk::All).unwrap();
        assert_eq!(
            names(&dirs, root),
            vec![".hidden", "build", "empty", "empty/deeper", "pages"]
        );
    }
}
