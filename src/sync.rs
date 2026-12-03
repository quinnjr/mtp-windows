//! Mirror planning: pure logic, no device access. Paths are '/'-separated and relative
//! to the sync root; matching is case-insensitive (Android storage is case-insensitive).

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub id: String,
    pub path: String,
    pub is_folder: bool,
    pub size: u64,
}

#[derive(Debug, Default)]
pub struct Local {
    /// path -> size
    pub files: BTreeMap<String, u64>,
    pub dirs: BTreeSet<String>,
    /// Files that are always replaced, even when the size matches (generated playlists:
    /// reordering one keeps its size).
    pub force: BTreeSet<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// (object id, path) — folders delete recursively.
    pub delete: Vec<(String, String)>,
    /// Folders to create, parents before children.
    pub mkdir: Vec<String>,
    pub upload: Vec<String>,
}

fn key(p: &str) -> String {
    p.to_lowercase()
}

fn is_under(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

pub fn plan(local: &Local, remote: &[RemoteEntry]) -> Plan {
    let lfiles: BTreeMap<String, u64> = local.files.iter().map(|(p, s)| (key(p), *s)).collect();
    let ldirs: BTreeSet<String> = local.dirs.iter().map(|p| key(p)).collect();
    let force: BTreeSet<String> = local.force.iter().map(|p| key(p)).collect();

    let mut remote = remote.to_vec();
    remote.sort_by_key(|e| key(&e.path));

    let mut plan = Plan::default();
    let mut deleted_dirs: Vec<String> = Vec::new();
    let mut kept_files = BTreeSet::new();
    let mut kept_dirs = BTreeSet::new();

    for e in &remote {
        let k = key(&e.path);
        if deleted_dirs.iter().any(|d| is_under(&k, d)) {
            continue;
        }
        let keep = if e.is_folder {
            ldirs.contains(&k)
        } else {
            lfiles.get(&k) == Some(&e.size) && !force.contains(&k)
        };
        if keep {
            if e.is_folder { kept_dirs.insert(k) } else { kept_files.insert(k) };
        } else {
            if e.is_folder {
                deleted_dirs.push(k);
            }
            plan.delete.push((e.id.clone(), e.path.clone()));
        }
    }

    plan.mkdir = local
        .dirs
        .iter()
        .filter(|d| !kept_dirs.contains(&key(d)))
        .cloned()
        .collect();
    plan.mkdir.sort_by_key(|d| (d.matches('/').count(), key(d)));
    plan.upload = local
        .files
        .keys()
        .filter(|f| !kept_files.contains(&key(f)))
        .cloned()
        .collect();
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(id: &str, path: &str, is_folder: bool, size: u64) -> RemoteEntry {
        RemoteEntry { id: id.into(), path: path.into(), is_folder, size }
    }

    fn local(files: &[(&str, u64)], dirs: &[&str]) -> Local {
        Local {
            files: files.iter().map(|(p, s)| (p.to_string(), *s)).collect(),
            dirs: dirs.iter().map(|d| d.to_string()).collect(),
            force: Default::default(),
        }
    }

    #[test]
    fn empty_device_uploads_everything() {
        let l = local(&[("A/x.mp3", 10), ("A/B/y.flac", 20)], &["A", "A/B"]);
        let p = plan(&l, &[]);
        assert!(p.delete.is_empty());
        assert_eq!(p.mkdir, vec!["A", "A/B"]);
        assert_eq!(p.upload, vec!["A/B/y.flac", "A/x.mp3"]);
    }

    #[test]
    fn in_sync_does_nothing_case_insensitively() {
        let l = local(&[("A/x.mp3", 10)], &["A"]);
        let p = plan(&l, &[r("1", "a", true, 0), r("2", "a/X.mp3", false, 10)]);
        assert_eq!(p, Plan::default());
    }

    #[test]
    fn size_change_replaces_file() {
        let l = local(&[("A/x.mp3", 11)], &["A"]);
        let p = plan(&l, &[r("1", "A", true, 0), r("2", "A/x.mp3", false, 10)]);
        assert_eq!(p.delete, vec![("2".into(), "A/x.mp3".into())]);
        assert!(p.mkdir.is_empty());
        assert_eq!(p.upload, vec!["A/x.mp3"]);
    }

    #[test]
    fn extra_folder_deleted_once_without_children() {
        let l = local(&[], &[]);
        let p = plan(&l, &[r("1", "Old", true, 0), r("2", "Old/z.mp3", false, 5), r("3", "Oldies", true, 0)]);
        assert_eq!(p.delete, vec![("1".into(), "Old".into()), ("3".into(), "Oldies".into())]);
    }

    #[test]
    fn file_folder_type_clash_is_replaced() {
        let l = local(&[("A", 3)], &[]);
        let p = plan(&l, &[r("1", "A", true, 0), r("2", "A/x.mp3", false, 1)]);
        assert_eq!(p.delete, vec![("1".into(), "A".into())]);
        assert_eq!(p.upload, vec!["A"]);
    }

    #[test]
    fn forced_file_replaced_even_when_size_matches() {
        let mut l = local(&[("Mix.m3u8", 10), ("a.mp3", 5)], &[]);
        l.force.insert("Mix.m3u8".into());
        let p = plan(&l, &[r("1", "mix.m3u8", false, 10), r("2", "a.mp3", false, 5)]);
        assert_eq!(p.delete, vec![("1".into(), "mix.m3u8".into())]);
        assert_eq!(p.upload, vec!["Mix.m3u8"]);
    }
}
