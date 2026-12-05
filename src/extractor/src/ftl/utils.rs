pub use common::{FastHashMap, FastHashSet};
use std::path::PathBuf;

#[derive(Debug)]
pub struct ExtractionStatistics {
    pub py_files_count: usize,
    pub ftl_files_count: FastHashMap<String, usize>,
    pub ftl_in_code_keys_count: usize,
    pub ftl_stored_keys_count: FastHashMap<String, usize>,
    pub ftl_keys_updated: FastHashMap<String, usize>,
    pub ftl_keys_added: FastHashMap<String, usize>,
    pub ftl_keys_commented: FastHashMap<String, usize>,
    /// `.ftl` files whose content changed, or with `dry_run` would change, sorted by path.
    pub ftl_files_changed: Vec<PathBuf>,
    /// With [`ExtractConfig::diff`](crate::ftl::ftl_extractor::ExtractConfig::diff), the old
    /// and new content of each file in `ftl_files_changed`, sorted by path.
    pub ftl_diffs: Vec<FtlFileDiff>,
}

/// The content an `.ftl` file had and the content `extract` wrote, or would write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtlFileDiff {
    pub path: PathBuf,
    /// `None` for a new file.
    pub old: Option<String>,
    /// `None` for a deleted file.
    pub new: Option<String>,
}

impl FtlFileDiff {
    /// A unified diff, as `git diff` prints it, with `display_path` in the `a/` and `b/`
    /// headers; a new or deleted file is diffed against `/dev/null`.
    pub fn unified_diff(&self, display_path: &str) -> String {
        let old_header = match self.old {
            Some(_) => format!("a/{display_path}"),
            None => "/dev/null".to_string(),
        };
        let new_header = match self.new {
            Some(_) => format!("b/{display_path}"),
            None => "/dev/null".to_string(),
        };
        similar::TextDiff::from_lines(
            self.old.as_deref().unwrap_or(""),
            self.new.as_deref().unwrap_or(""),
        )
        .unified_diff()
        .context_radius(3)
        .header(&old_header, &new_header)
        .to_string()
    }
}

impl ExtractionStatistics {
    pub(crate) fn new() -> Self {
        Self {
            py_files_count: 0,
            ftl_files_count: FastHashMap::default(),
            ftl_in_code_keys_count: 0,
            ftl_stored_keys_count: FastHashMap::default(),
            ftl_keys_updated: FastHashMap::default(),
            ftl_keys_added: FastHashMap::default(),
            ftl_keys_commented: FastHashMap::default(),
            ftl_files_changed: Vec::new(),
            ftl_diffs: Vec::new(),
        }
    }

    pub(crate) fn init_lang(&mut self, lang: &str) {
        let l = lang.to_string();
        self.ftl_files_count.insert(l.clone(), 0);
        self.ftl_stored_keys_count.insert(l.clone(), 0);
        self.ftl_keys_updated.insert(l.clone(), 0);
        self.ftl_keys_added.insert(l.clone(), 0);
        self.ftl_keys_commented.insert(l, 0);
    }

    pub fn merge(&mut self, other: ExtractionStatistics) {
        // Merge HashMaps
        for (k, v) in other.ftl_files_count {
            *self.ftl_files_count.entry(k).or_default() += v;
        }
        for (k, v) in other.ftl_stored_keys_count {
            *self.ftl_stored_keys_count.entry(k).or_default() += v;
        }
        for (k, v) in other.ftl_keys_updated {
            *self.ftl_keys_updated.entry(k).or_default() += v;
        }
        for (k, v) in other.ftl_keys_added {
            *self.ftl_keys_added.entry(k).or_default() += v;
        }
        for (k, v) in other.ftl_keys_commented {
            *self.ftl_keys_commented.entry(k).or_default() += v;
        }
        self.ftl_files_changed.extend(other.ftl_files_changed);
        self.ftl_files_changed.sort_unstable();
        self.ftl_diffs.extend(other.ftl_diffs);
        self.ftl_diffs.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    }
}
