use crate::git::commit::{tag_map, CommitInfo};
use crate::git::repo::{GitError, GitRepo};
use git2::Oid;
use std::collections::HashMap;
use std::path::Path;

/// One commit that changed the file, with the first parent its diff is
/// taken against (None for a root commit).
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryEntry {
    pub commit: CommitInfo,
    pub parent: Option<CommitInfo>,
}

/// Commits reachable from HEAD and `tip` that changed `path`, newest first
/// (topological order, like the Pick list).
///
/// A commit counts when the path's blob differs from every parent — a merge
/// that took the file unchanged from one side is skipped, matching plain
/// `git log -- <path>`. Renames are not followed.
pub fn file_history(repo: &GitRepo, path: &str, tip: Oid) -> Result<Vec<HistoryEntry>, GitError> {
    let repository = repo.repository();
    let mut revwalk = repository.revwalk()?;
    // HEAD may be unborn or detached elsewhere; `tip` keeps the commit the
    // user came from reachable either way.
    let _ = revwalk.push_head();
    revwalk.push(tip)?;
    revwalk.set_sorting(git2::Sort::TOPOLOGICAL)?;

    let mut tags = tag_map(repository);
    let mut blob_at: HashMap<Oid, Option<Oid>> = HashMap::new();
    let mut lookup = |commit: &git2::Commit| -> Option<Oid> {
        *blob_at.entry(commit.id()).or_insert_with(|| {
            commit
                .tree()
                .ok()
                .and_then(|t| t.get_path(Path::new(path)).ok())
                .map(|e| e.id())
        })
    };

    let mut entries = Vec::new();
    for oid in revwalk {
        let commit = repository.find_commit(oid?)?;
        let blob = lookup(&commit);
        let parents: Vec<git2::Commit> = commit.parents().collect();
        let changed = if parents.is_empty() {
            blob.is_some()
        } else {
            parents.iter().all(|p| lookup(p) != blob)
        };
        if !changed {
            continue;
        }
        let mut info = CommitInfo::from_git_commit(&commit);
        if let Some(names) = tags.remove(&commit.id()) {
            info.tags = names;
        }
        entries.push(HistoryEntry {
            commit: info,
            parent: parents.first().map(CommitInfo::from_git_commit),
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::diff::compute_file_diff;
    use crate::git::repo::tests::{add_file_commit, init_test_repo};

    fn messages(entries: &[HistoryEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.commit.message.as_str()).collect()
    }

    #[test]
    fn test_file_history_lists_only_touching_commits() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"one", "Add a");
        add_file_commit(&repo, "b.txt", b"x", "Add b");
        add_file_commit(&repo, "a.txt", b"two", "Edit a");
        let head = repo.head().unwrap().target().unwrap();

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let entries = file_history(&git_repo, "a.txt", head).unwrap();
        assert_eq!(messages(&entries), vec!["Edit a", "Add a"]);
        assert!(entries[0].parent.is_some());
        assert!(entries[1].parent.is_none(), "root commit has no parent");

        let b = file_history(&git_repo, "b.txt", head).unwrap();
        assert_eq!(messages(&b), vec!["Add b"]);
    }

    #[test]
    fn test_file_history_unknown_path_is_empty() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"one", "Add a");
        let head = repo.head().unwrap().target().unwrap();
        let git_repo = GitRepo::open(dir.path()).unwrap();
        assert!(file_history(&git_repo, "nope.txt", head)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_compute_file_diff_limits_to_path_and_handles_root() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"one\n", "Add a");
        add_file_commit(&repo, "b.txt", b"x\n", "Add b");
        add_file_commit(&repo, "a.txt", b"two\n", "Edit a");
        let head = repo.head().unwrap().target().unwrap();

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let entries = file_history(&git_repo, "a.txt", head).unwrap();

        let edit = &entries[0];
        let diff = compute_file_diff(
            &git_repo,
            edit.parent.as_ref().map(|p| p.id),
            edit.commit.id,
            "a.txt",
        )
        .unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].change.as_ref().unwrap().path(), "a.txt");

        let root = &entries[1];
        let diff = compute_file_diff(&git_repo, None, root.commit.id, "a.txt").unwrap();
        assert_eq!(diff.files.len(), 1);
        assert!(!diff.files[0].lines.is_empty());
    }
}
