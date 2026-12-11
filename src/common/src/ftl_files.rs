use anyhow::{Context, Result, bail};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder, Glob};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::{fmt, fs, io};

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

/// Why the [`FtlWalk::Filtered`] walk would not read a `.ftl` file, as [`ftl_walk_skip`] tells.
/// Every path in it is relative to the directory walked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalkSkip {
    /// The name does not end in `.ftl`.
    NotFtl,
    /// A directory on the way is hidden: its name starts with `.`, or, `by_attribute`, it has
    /// the hidden attribute of Windows.
    Hidden { path: PathBuf, by_attribute: bool },
    /// The file, or a directory on the way, matches the line `rule` of the ignore file
    /// `ignore_file`.
    Ignored {
        path: PathBuf,
        rule: String,
        ignore_file: PathBuf,
    },
    /// The file, or a directory on the way, is a symbolic link, a junction, or anything else
    /// that is neither a file nor a directory, which the walk neither follows nor lists.
    NotFileOrDirectory { path: PathBuf },
}

impl fmt::Display for WalkSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFtl => write!(f, "its name does not end in `.ftl`"),
            Self::Hidden {
                path,
                by_attribute: false,
            } => write!(
                f,
                "`{}` is a hidden directory (its name starts with `.`)",
                path.display()
            ),
            Self::Hidden {
                path,
                by_attribute: true,
            } => write!(
                f,
                "`{}` is a hidden directory (it has the hidden attribute)",
                path.display()
            ),
            Self::Ignored {
                path,
                rule,
                ignore_file,
            } => write!(
                f,
                "`{}` is ignored by the rule `{rule}` in `{}`",
                path.display(),
                ignore_file.display()
            ),
            Self::NotFileOrDirectory { path } => write!(
                f,
                "`{}` is a link, or neither a file nor a directory, which `ftl` does not follow",
                path.display()
            ),
        }
    }
}

/// Why the [`FtlWalk::Filtered`] walk of `dir` would not read the `.ftl` file `relative`, or
/// `None` when it would. `relative` is a path below `dir` made of names, `.` aside, and need not
/// exist yet.
///
/// The answer is the walk's own: each level is judged by the code the walk runs on it, with the
/// ignore files of every directory on the way that exists, `!` exceptions included, and the
/// hidden directories, by name and, on Windows, by attribute. A directory that does not exist
/// yet has no ignore file and no attribute, so only its name and the rules above it count. The
/// rules are matched against the names as `relative` spells them, as the walk would see them in
/// a directory spelled so.
///
/// A file where `relative` needs a directory, or a directory where it names the file, leaves
/// nothing to read or write: that is `None` too, and the write fails on its own.
pub fn ftl_walk_skip(dir: &Path, relative: &Path) -> Result<Option<WalkSkip>> {
    let mut names = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => names.push(name),
            Component::CurDir => {}
            _ => bail!(
                "{} is not a path of names below {}",
                relative.display(),
                dir.display()
            ),
        }
    }
    let Some(file_name) = names.last() else {
        bail!(
            "{} names no file below {}",
            relative.display(),
            dir.display()
        );
    };
    if !is_ftl_name(file_name) {
        return Ok(Some(WalkSkip::NotFtl));
    }
    skip_below(dir, dir, dir.is_dir(), &names, None)
}

/// [`ftl_walk_skip`] for `names` below `current`, a directory of `root` with the rules
/// `parent` above it, that exists when `exists`.
fn skip_below(
    root: &Path,
    current: &Path,
    exists: bool,
    names: &[&OsStr],
    parent: Option<&IgnoreChain<'_>>,
) -> Result<Option<WalkSkip>> {
    let context = || format!("Failed to walk {}", current.display());
    let listed = if exists {
        fs::read_dir(current)
            .with_context(context)?
            .collect::<io::Result<Vec<_>>>()
            .with_context(context)?
    } else {
        Vec::new()
    };
    let chain = IgnoreChain::new(current, &listed, parent);

    let (name, rest) = names.split_first().expect("a path has a name");
    let path = current.join(name);
    let is_dir = !rest.is_empty();
    let metadata = if exists {
        match fs::symlink_metadata(&path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to read {}", path.display()));
            }
        }
    } else {
        None
    };
    let relative = || path.strip_prefix(root).unwrap_or(&path).to_path_buf();
    match metadata
        .as_ref()
        .map(|metadata| walked_kind(metadata.file_type()))
    {
        Some(None) => return Ok(Some(WalkSkip::NotFileOrDirectory { path: relative() })),
        Some(Some(kind_is_dir)) if kind_is_dir != is_dir => return Ok(None),
        _ => {}
    }
    let skip = chain.skip(&path, name, is_dir, || {
        metadata
            .clone()
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    });
    match skip {
        Some(Skip::Ignored(glob)) => {
            let ignore_file = glob.from().map_or_else(PathBuf::new, |file| {
                file.strip_prefix(root).unwrap_or(file).to_path_buf()
            });
            Ok(Some(WalkSkip::Ignored {
                path: relative(),
                rule: glob.original().to_string(),
                ignore_file,
            }))
        }
        Some(Skip::Hidden(by_attribute)) => Ok(Some(WalkSkip::Hidden {
            path: relative(),
            by_attribute,
        })),
        None if rest.is_empty() => Ok(None),
        None => skip_below(root, &path, metadata.is_some(), rest, Some(&chain)),
    }
}

/// What the walk makes of an entry of this type: `Some(true)` for a directory it may go into,
/// `Some(false)` for a file it may read, `None` for a link or anything else, which it skips.
fn walked_kind(file_type: fs::FileType) -> Option<bool> {
    if file_type.is_dir() {
        Some(true)
    } else if file_type.is_file() {
        Some(false)
    } else {
        None
    }
}

fn is_ftl_name(name: &OsStr) -> bool {
    name.as_encoded_bytes().ends_with(b".ftl")
}

/// Why the [`FtlWalk::Filtered`] walk leaves an entry out.
enum Skip<'g> {
    /// An ignore file has a rule for it.
    Ignored(&'g Glob),
    /// A hidden directory no rule asks for; `true` when hidden by the attribute of Windows.
    Hidden(bool),
}

/// The ignore files of a directory and of every directory above it within the walk, the
/// nearest first.
struct IgnoreChain<'a> {
    /// `.gitignore`, which takes precedence over `.ignore` at any level.
    gitignore: Option<Gitignore>,
    ignore: Option<Gitignore>,
    parent: Option<&'a IgnoreChain<'a>>,
}

impl<'a> IgnoreChain<'a> {
    /// The rules of the directory `dir`, whose entries are `listed`, below `parent`.
    fn new(dir: &Path, listed: &[fs::DirEntry], parent: Option<&'a IgnoreChain<'a>>) -> Self {
        let (mut gitignore_path, mut ignore_path) = (None, None);
        for entry in listed {
            if entry.file_type().is_ok_and(|ft| !ft.is_dir()) {
                let name = entry.file_name();
                if name_is(&name, ".gitignore") {
                    gitignore_path = Some(entry.path());
                } else if name_is(&name, ".ignore") {
                    ignore_path = Some(entry.path());
                }
            }
        }
        IgnoreChain {
            gitignore: gitignore_path.map(|path| load_ignore_file(dir, &path)),
            ignore: ignore_path.map(|path| load_ignore_file(dir, &path)),
            parent,
        }
    }

    /// Why the [`FtlWalk::Filtered`] walk leaves out `path`, the entry `name` of this chain's
    /// directory, or `None` when it takes it. `metadata` is asked only of a directory no rule
    /// names, for the hidden attribute.
    ///
    /// A `.ftl` file is asked for by the file type, so only an unasked-for directory is left
    /// out for being hidden.
    fn skip(
        &self,
        path: &Path,
        name: &OsStr,
        is_dir: bool,
        metadata: impl FnOnce() -> io::Result<fs::Metadata>,
    ) -> Option<Skip<'_>> {
        match self.matched(path, is_dir) {
            Match::Ignore(glob) => Some(Skip::Ignored(glob)),
            Match::Whitelist(_) => None,
            Match::None if is_dir => hidden(name, metadata).map(Skip::Hidden),
            Match::None => None,
        }
    }

    /// The decision of the `ignore` crate's walker, which the `.ftl` walk used to be: the
    /// nearest `.gitignore` rule, else the nearest `.ignore` rule.
    fn matched(&self, path: &Path, is_dir: bool) -> Match<&Glob> {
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
    ) -> Match<&Glob> {
        let mut chain = Some(self);
        while let Some(link) = chain {
            if let Some(rules) = file(link) {
                let matched = rules.matched(path, is_dir);
                if !matched.is_none() {
                    return matched;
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

/// Whether the entry `name` is hidden: `Some(false)` for a name starting with `.`, `Some(true)`
/// on Windows for the hidden attribute in `metadata`, which the directory listing already
/// carries. `metadata` is asked only when the name does not tell.
fn hidden(name: &OsStr, metadata: impl FnOnce() -> io::Result<fs::Metadata>) -> Option<bool> {
    if name.as_encoded_bytes().starts_with(b".") {
        return Some(false);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        if metadata().is_ok_and(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
        {
            return Some(true);
        }
    }
    #[cfg(not(windows))]
    let _ = metadata;
    None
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
    for entry in fs::read_dir(dir).with_context(context)? {
        listed.push(entry.with_context(context)?);
    }
    // [`FtlWalk::All`] reads no ignore file.
    let filtered = walk == FtlWalk::Filtered;
    let chain = IgnoreChain::new(dir, if filtered { &listed } else { &[] }, parent);

    for entry in listed {
        // Symbolic links are neither followed nor listed.
        let file_type = entry.file_type().with_context(context)?;
        let Some(is_dir) = walked_kind(file_type) else {
            continue;
        };
        let name = entry.file_name();
        if !is_dir && !is_ftl_name(&name) {
            continue;
        }
        let path = entry.path();
        if filtered
            && chain
                .skip(&path, &name, is_dir, || entry.metadata())
                .is_some()
        {
            continue;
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
    use super::{FtlWalk, WalkSkip, ftl_dirs, ftl_files, ftl_walk_skip};
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    /// `/`-separated `path` with the separators of this platform.
    fn native(path: &str) -> PathBuf {
        path.split('/').collect()
    }

    fn skip(dir: &Path, relative: &str) -> Option<WalkSkip> {
        ftl_walk_skip(dir, &native(relative)).unwrap()
    }

    fn hidden(path: &str) -> Option<WalkSkip> {
        Some(WalkSkip::Hidden {
            path: native(path),
            by_attribute: false,
        })
    }

    fn ignored(path: &str, rule: &str, ignore_file: &str) -> Option<WalkSkip> {
        Some(WalkSkip::Ignored {
            path: native(path),
            rule: rule.to_string(),
            ignore_file: native(ignore_file),
        })
    }

    #[test]
    fn test_walk_skip_names_the_reason() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        for dir in [".drafts", ".shown", "build", "pages/deep", "kept"] {
            fs::create_dir_all(root.join(native(dir))).unwrap();
        }
        let write =
            |path: &str, content: &str| fs::write(root.join(native(path)), content).unwrap();
        write(".gitignore", "build/\n!.shown/\n");
        write("pages/.ignore", "draft.ftl\n!kept.ftl\n");
        write("pages/deep/.gitignore", "!draft.ftl\n");

        // Read: in a directory that exists or not, and in a hidden one a rule asks for.
        for path in [
            "menu.ftl",
            ".menu.ftl",
            "pages/menu.ftl",
            "pages/kept.ftl",
            "pages/deep/draft.ftl",
            "new/dir/menu.ftl",
            ".shown/menu.ftl",
            ".shown/new/menu.ftl",
            "./menu.ftl",
        ] {
            assert_eq!(skip(root, path), None, "{path}");
        }

        assert_eq!(skip(root, ".drafts/menu.ftl"), hidden(".drafts"));
        // One that does not exist yet is judged by its name.
        assert_eq!(skip(root, ".new/menu.ftl"), hidden(".new"));
        assert_eq!(skip(root, "pages/.new/a/menu.ftl"), hidden("pages/.new"));
        // Only the outermost reason is given.
        assert_eq!(skip(root, ".drafts/.deeper/menu.ftl"), hidden(".drafts"));
        // Under `!.shown/`, a hidden directory below is hidden again.
        assert_eq!(skip(root, ".shown/.x/menu.ftl"), hidden(".shown/.x"));

        assert_eq!(
            skip(root, "build/menu.ftl"),
            ignored("build", "build/", ".gitignore")
        );
        assert_eq!(
            skip(root, "build/new/menu.ftl"),
            ignored("build", "build/", ".gitignore")
        );
        assert_eq!(
            skip(root, "pages/draft.ftl"),
            ignored("pages/draft.ftl", "draft.ftl", "pages/.ignore")
        );
        // The rule of a directory above applies in a directory that does not exist yet.
        assert_eq!(
            skip(root, "pages/new/draft.ftl"),
            ignored("pages/new/draft.ftl", "draft.ftl", "pages/.ignore")
        );

        assert_eq!(skip(root, "menu.txt"), Some(WalkSkip::NotFtl));
        assert!(ftl_walk_skip(root, Path::new("../menu.ftl")).is_err());
        assert!(ftl_walk_skip(root, Path::new("")).is_err());

        // A locale directory that does not exist yet.
        let missing = root.join("missing");
        assert_eq!(skip(&missing, "menu.ftl"), None);
        assert_eq!(skip(&missing, ".drafts/menu.ftl"), hidden(".drafts"));
    }

    #[test]
    fn test_walk_skip_display() {
        assert_eq!(
            hidden(".drafts").unwrap().to_string(),
            "`.drafts` is a hidden directory (its name starts with `.`)"
        );
        let by_attribute = WalkSkip::Hidden {
            path: PathBuf::from("drafts"),
            by_attribute: true,
        };
        assert_eq!(
            by_attribute.to_string(),
            "`drafts` is a hidden directory (it has the hidden attribute)"
        );
        assert_eq!(
            ignored("build", "build/", ".gitignore")
                .unwrap()
                .to_string(),
            "`build` is ignored by the rule `build/` in `.gitignore`"
        );
    }

    #[test]
    fn test_walk_skip_does_not_follow_a_link() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("en");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(root.join("link"))
                .arg(&outside)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }

        assert_eq!(
            skip(&root, "link/menu.ftl"),
            Some(WalkSkip::NotFileOrDirectory {
                path: PathBuf::from("link")
            })
        );
        fs::write(outside.join("menu.ftl"), "m = M\n").unwrap();
        assert!(ftl_files(&root, FtlWalk::Filtered).unwrap().is_empty());
    }

    /// The hidden attribute of Windows hides a directory whose name has no `.`, from the walk
    /// and from [`ftl_walk_skip`] alike.
    #[cfg(windows)]
    #[test]
    fn test_walk_skip_sees_the_hidden_attribute() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("drafts")).unwrap();
        fs::create_dir_all(root.join("shown")).unwrap();
        for dir in ["drafts", "shown"] {
            let status = std::process::Command::new("attrib")
                .arg("+h")
                .arg(root.join(dir))
                .status()
                .unwrap();
            assert!(status.success());
        }
        fs::write(root.join(".gitignore"), "!shown/\n").unwrap();

        assert_eq!(
            skip(root, "drafts/menu.ftl"),
            Some(WalkSkip::Hidden {
                path: PathBuf::from("drafts"),
                by_attribute: true,
            })
        );
        assert_eq!(skip(root, "shown/menu.ftl"), None);

        fs::write(root.join("drafts").join("menu.ftl"), "m = M\n").unwrap();
        fs::write(root.join("shown").join("menu.ftl"), "m = M\n").unwrap();
        assert_eq!(
            names(&ftl_files(root, FtlWalk::Filtered).unwrap(), root),
            vec!["shown/menu.ftl"]
        );
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }

        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len())]
        }

        /// A path of up to three directories and a `.ftl` file.
        fn path(&mut self) -> String {
            let mut path = String::new();
            for _ in 0..self.below(4) {
                path.push_str(self.pick(DIR_NAMES));
                path.push('/');
            }
            path.push_str(self.pick(FILE_NAMES));
            path
        }
    }

    const DIR_NAMES: &[&str] = &["a", "b", "build", ".h", ".g", "x.y"];
    const FILE_NAMES: &[&str] = &["m.ftl", "k.ftl", ".d.ftl"];
    const RULES: &[&str] = &[
        "build/", "/b", "a/", "!a/", ".h", "!.h/", "!.g", ".g/", "k.ftl", "!k.ftl", "*.ftl",
        "!*.ftl", "**/m.ftl", "b/m.ftl", "x.y", "!build/", ".*",
    ];

    /// Whether the walk of `root` reads `relative`, a file that exists.
    fn walk_reads(root: &Path, relative: &str) -> bool {
        ftl_files(root, FtlWalk::Filtered)
            .unwrap()
            .contains(&root.join(native(relative)))
    }

    /// [`ftl_walk_skip`] says a file is read exactly when the walk reads it, in random locales
    /// with random ignore files: for a file that exists, and for one that does not until it is
    /// written, in directories that may not exist either.
    #[test]
    fn test_walk_skip_agrees_with_the_walk_in_random_locales() {
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        let (mut read, mut skipped) = (0, 0);
        for _ in 0..150 {
            let temp = TempDir::new().unwrap();
            let root = temp.path();
            let existing = (0..1 + random.below(8))
                .map(|_| random.path())
                .collect::<Vec<_>>();
            for path in &existing {
                let path = root.join(native(path));
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "k = V\n").unwrap();
            }
            // Ignore files in the root and in directories that exist.
            let mut dirs = vec![String::new()];
            for path in &existing {
                let mut dir = String::new();
                for name in path
                    .split('/')
                    .rev()
                    .skip(1)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                {
                    dir.push_str(name);
                    dir.push('/');
                    dirs.push(dir.clone());
                }
            }
            for _ in 0..random.below(4) {
                let dir = dirs[random.below(dirs.len())].clone();
                let file = if random.below(2) == 0 {
                    ".gitignore"
                } else {
                    ".ignore"
                };
                let rules = (0..1 + random.below(3))
                    .map(|_| random.pick(RULES))
                    .collect::<Vec<_>>()
                    .join("\n");
                fs::write(root.join(native(&format!("{dir}{file}"))), rules).unwrap();
            }

            for path in &existing {
                let expected = walk_reads(root, path);
                assert_eq!(skip(root, path).is_none(), expected, "{path}: {existing:?}");
            }
            for _ in 0..6 {
                let path = random.path();
                if existing.contains(&path) {
                    continue;
                }
                let predicted = skip(root, &path);
                // Write it, with the directories it needs, ask the walk, and undo it all.
                let target = root.join(native(&path));
                let mut created = Vec::new();
                let mut dir = target.parent().unwrap().to_path_buf();
                while !dir.exists() {
                    created.push(dir.clone());
                    dir = dir.parent().unwrap().to_path_buf();
                }
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                fs::write(&target, "k = V\n").unwrap();
                let walked = walk_reads(root, &path);
                fs::remove_file(&target).unwrap();
                for dir in created {
                    fs::remove_dir(dir).unwrap();
                }

                assert_eq!(
                    predicted.is_none(),
                    walked,
                    "{path}: {predicted:?}, {existing:?}"
                );
                if walked {
                    read += 1;
                } else {
                    skipped += 1;
                }
            }
        }
        // Both answers come up often enough to compare.
        assert!(
            read > 100 && skipped > 100,
            "{read} read, {skipped} skipped"
        );
    }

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
