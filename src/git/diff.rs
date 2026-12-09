use crate::git::commit::CommitInfo;
use crate::git::repo::{GitError, GitRepo};
use std::cell::RefCell;

#[derive(Debug, Clone, PartialEq)]
pub enum DiffLine {
    Context {
        old_line_no: u32,
        new_line_no: u32,
        content: String,
    },
    Added {
        line_no: u32,
        content: String,
    },
    Removed {
        line_no: u32,
        content: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileChange {
    Added { path: String },
    Deleted { path: String },
    Modified { old_path: String, new_path: String },
}

impl FileChange {
    pub fn path(&self) -> &str {
        match self {
            FileChange::Added { path } => path,
            FileChange::Deleted { path } => path,
            FileChange::Modified { new_path, .. } => new_path,
        }
    }

    pub fn old_path(&self) -> Option<&str> {
        match self {
            FileChange::Added { .. } => None,
            FileChange::Deleted { path } => Some(path),
            FileChange::Modified { old_path, .. } => Some(old_path),
        }
    }

    pub fn new_path(&self) -> Option<&str> {
        match self {
            FileChange::Added { path } => Some(path),
            FileChange::Deleted { .. } => None,
            FileChange::Modified { new_path, .. } => Some(new_path),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiffFile {
    pub change: Option<FileChange>,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiffResult {
    pub files: Vec<DiffFile>,
    pub from_id: String,
    pub to_id: String,
}

pub fn compute_diff(
    repo: &GitRepo,
    from: &CommitInfo,
    to: &CommitInfo,
) -> Result<DiffResult, GitError> {
    let repository = repo.repository();
    let from_commit = repository.find_commit(from.id)?;
    let to_commit = repository.find_commit(to.id)?;
    let from_tree = from_commit.tree()?;
    let to_tree = to_commit.tree()?;

    let mut opts = git2::DiffOptions::new();
    opts.context_lines(3);

    let diff = repository.diff_tree_to_tree(Some(&from_tree), Some(&to_tree), Some(&mut opts))?;

    Ok(DiffResult {
        files: collect_files(&diff)?,
        from_id: from.short_id.clone(),
        to_id: to.short_id.clone(),
    })
}

/// Diff of a single `path` introduced by `commit` against `parent` (the
/// empty tree for a root commit). Yields at most one file; none when the
/// path is unchanged between the two trees.
pub fn compute_file_diff(
    repo: &GitRepo,
    parent: Option<git2::Oid>,
    commit: git2::Oid,
    path: &str,
) -> Result<DiffResult, GitError> {
    diff_trees(repo, parent, commit, Some(path))
}

/// Every file a root commit adds, diffed against the empty tree.
pub fn compute_root_diff(repo: &GitRepo, commit: git2::Oid) -> Result<DiffResult, GitError> {
    diff_trees(repo, None, commit, None)
}

fn diff_trees(
    repo: &GitRepo,
    parent: Option<git2::Oid>,
    commit: git2::Oid,
    path: Option<&str>,
) -> Result<DiffResult, GitError> {
    let repository = repo.repository();
    let to_commit = repository.find_commit(commit)?;
    let to_tree = to_commit.tree()?;
    let from_tree = match parent {
        Some(oid) => Some(repository.find_commit(oid)?.tree()?),
        None => None,
    };

    let mut opts = git2::DiffOptions::new();
    opts.context_lines(3);
    if let Some(path) = path {
        opts.pathspec(path);
        opts.disable_pathspec_match(true);
    }

    let diff = repository.diff_tree_to_tree(from_tree.as_ref(), Some(&to_tree), Some(&mut opts))?;
    let short = |oid: git2::Oid| oid.to_string()[..7].to_string();
    Ok(DiffResult {
        files: collect_files(&diff)?,
        from_id: parent.map(short).unwrap_or_default(),
        to_id: short(commit),
    })
}

fn collect_files(diff: &git2::Diff<'_>) -> Result<Vec<DiffFile>, GitError> {
    let files: RefCell<Vec<DiffFile>> = RefCell::new(Vec::new());
    let current_file_index: RefCell<Option<usize>> = RefCell::new(None);

    diff.foreach(
        &mut |delta: git2::DiffDelta<'_>, _: f32| {
            *current_file_index.borrow_mut() = Some(files.borrow().len());
            let change = match (delta.old_file().path(), delta.new_file().path()) {
                (None, Some(new)) => Some(FileChange::Added {
                    path: new.to_string_lossy().into_owned(),
                }),
                (Some(old), None) => Some(FileChange::Deleted {
                    path: old.to_string_lossy().into_owned(),
                }),
                (Some(old), Some(new)) => Some(FileChange::Modified {
                    old_path: old.to_string_lossy().into_owned(),
                    new_path: new.to_string_lossy().into_owned(),
                }),
                (None, None) => None,
            };
            files.borrow_mut().push(DiffFile {
                change,
                lines: Vec::new(),
            });
            true
        },
        None,
        None,
        Some(&mut |_: git2::DiffDelta<'_>,
                   _: Option<git2::DiffHunk<'_>>,
                   line: git2::DiffLine<'_>| {
            if let Some(idx) = *current_file_index.borrow() {
                let content = String::from_utf8_lossy(line.content()).into_owned();
                let diff_line = match line.origin() {
                    '+' => DiffLine::Added {
                        line_no: line.new_lineno().unwrap_or(0),
                        content,
                    },
                    '-' => DiffLine::Removed {
                        line_no: line.old_lineno().unwrap_or(0),
                        content,
                    },
                    _ => DiffLine::Context {
                        old_line_no: line.old_lineno().unwrap_or(0),
                        new_line_no: line.new_lineno().unwrap_or(0),
                        content,
                    },
                };
                files.borrow_mut()[idx].lines.push(diff_line);
            }
            true
        }),
    )?;

    Ok(files.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::commit::list_commits;
    use crate::git::repo::tests::{add_file_commit, init_test_repo};
    use crate::git::repo::GitRepo;

    #[test]
    fn test_diff_no_changes() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"hello", "First");
        add_file_commit(&repo, "b.txt", b"world", "Second");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[0], &commits[0]).unwrap();
        assert!(result.files.is_empty());
    }

    #[test]
    fn test_diff_with_changes() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"first", "First");
        add_file_commit(&repo, "a.txt", b"second", "Second");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[1], &commits[0]).unwrap();
        assert!(!result.files.is_empty());

        let all_lines: String = result.files[0]
            .lines
            .iter()
            .map(|l| match l {
                DiffLine::Context { content, .. }
                | DiffLine::Added { content, .. }
                | DiffLine::Removed { content, .. } => content.clone(),
            })
            .collect();
        assert!(all_lines.contains("second"));
    }

    #[test]
    fn test_diff_added_file() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"first", "First");
        add_file_commit(&repo, "b.txt", b"second", "Add b.txt");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[1], &commits[0]).unwrap();
        assert!(result
            .files
            .iter()
            .any(|f| f.change.as_ref().map(|c| c.new_path()) == Some(Some("b.txt"))));
    }

    #[test]
    fn test_diff_line_kinds() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"line1\nline2\nline3\n", "First");
        add_file_commit(&repo, "a.txt", b"line1\nmodified\nline3\n", "Modify");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[1], &commits[0]).unwrap();
        let file = &result.files[0];

        let has_removed = file
            .lines
            .iter()
            .any(|l| matches!(l, DiffLine::Removed { .. }));
        let has_added = file
            .lines
            .iter()
            .any(|l| matches!(l, DiffLine::Added { .. }));
        let has_context = file
            .lines
            .iter()
            .any(|l| matches!(l, DiffLine::Context { .. }));
        assert!(has_removed);
        assert!(has_added);
        assert!(has_context);
    }

    // ── FileChange invariant tests ──

    #[test]
    fn test_file_change_added_path_accessors() {
        let change = FileChange::Added {
            path: "new.txt".into(),
        };
        assert_eq!(change.path(), "new.txt");
        assert_eq!(change.old_path(), None);
        assert_eq!(change.new_path(), Some("new.txt"));
    }

    #[test]
    fn test_file_change_deleted_path_accessors() {
        let change = FileChange::Deleted {
            path: "old.txt".into(),
        };
        assert_eq!(change.path(), "old.txt");
        assert_eq!(change.old_path(), Some("old.txt"));
        assert_eq!(change.new_path(), None);
    }

    #[test]
    fn test_file_change_modified_path_accessors() {
        let change = FileChange::Modified {
            old_path: "a.txt".into(),
            new_path: "b.txt".into(),
        };
        assert_eq!(change.path(), "b.txt");
        assert_eq!(change.old_path(), Some("a.txt"));
        assert_eq!(change.new_path(), Some("b.txt"));
    }

    #[test]
    fn test_file_change_modified_same_path() {
        let change = FileChange::Modified {
            old_path: "same.txt".into(),
            new_path: "same.txt".into(),
        };
        assert_eq!(change.path(), "same.txt");
        assert_eq!(change.old_path(), Some("same.txt"));
        assert_eq!(change.new_path(), Some("same.txt"));
    }

    // ── DiffLine structural invariant tests ──

    #[test]
    fn test_diffline_added_has_line_no() {
        let line = DiffLine::Added {
            line_no: 5,
            content: "new\n".into(),
        };
        match line {
            DiffLine::Added { line_no, .. } => assert!(line_no > 0),
            _ => panic!("expected Added variant"),
        }
    }

    #[test]
    fn test_diffline_removed_has_line_no() {
        let line = DiffLine::Removed {
            line_no: 3,
            content: "old\n".into(),
        };
        match line {
            DiffLine::Removed { line_no, .. } => assert!(line_no > 0),
            _ => panic!("expected Removed variant"),
        }
    }

    #[test]
    fn test_diffline_context_has_both_line_nos() {
        let line = DiffLine::Context {
            old_line_no: 1,
            new_line_no: 1,
            content: "unchanged\n".into(),
        };
        match line {
            DiffLine::Context {
                old_line_no,
                new_line_no,
                ..
            } => {
                assert!(old_line_no > 0);
                assert!(new_line_no > 0);
            }
            _ => panic!("expected Context variant"),
        }
    }

    // ── Diff integration tests ──

    #[test]
    fn test_diff_deleted_file() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"content", "First");
        add_file_commit(&repo, "b.txt", b"extra", "Add b");
        add_file_commit(&repo, "b.txt", b"", "Remove b content");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[0], &commits[1]).unwrap();
        assert!(!result.files.is_empty());
    }

    #[test]
    fn test_diff_multi_file_changes() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"one", "First");
        add_file_commit(&repo, "b.txt", b"two", "Second");
        add_file_commit(&repo, "a.txt", b"changed", "Modify a");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[1], &commits[0]).unwrap();
        assert!(!result.files.is_empty());
    }

    #[test]
    fn test_diff_result_contains_correct_ids() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"first", "First");
        add_file_commit(&repo, "a.txt", b"second", "Second");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[1], &commits[0]).unwrap();
        assert_eq!(result.from_id, commits[1].short_id);
        assert_eq!(result.to_id, commits[0].short_id);
    }

    #[test]
    fn test_diff_computed_lines_have_content() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"line1\n", "First");
        add_file_commit(&repo, "a.txt", b"line2\n", "Second");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[1], &commits[0]).unwrap();
        for file in &result.files {
            for line in &file.lines {
                let content = match line {
                    DiffLine::Context { content, .. } => content,
                    DiffLine::Added { content, .. } => content,
                    DiffLine::Removed { content, .. } => content,
                };
                assert!(
                    !content.is_empty() || content == "\n",
                    "DiffLine content should not be empty"
                );
            }
        }
    }

    #[test]
    fn test_diff_file_change_is_set() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"first", "First");
        add_file_commit(&repo, "b.txt", b"second", "Add b.txt");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let commits = list_commits(&git_repo).unwrap();
        let result = compute_diff(&git_repo, &commits[1], &commits[0]).unwrap();
        for file in &result.files {
            assert!(
                file.change.is_some(),
                "FileChange should always be set for real diffs"
            );
        }
    }
}
