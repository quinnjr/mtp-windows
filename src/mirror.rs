//! Mirror a local music folder into a folder on an MTP device.
//!
//! [`Mirror::prepare`] scans both sides, converts playlists and works out the plan without
//! changing anything; [`Mirror::execute`] carries it out.

use crate::playlist;
use crate::sync::{self, Local, Plan, RemoteEntry};
use crate::wpd::{Device, ObjectInfo};
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Options {
    /// Folder at the root of the storage to sync into; created if missing.
    pub dest: String,
    /// Extra folder searched (recursively) for `.m3u`/`.m3u8` playlists. Playlists inside
    /// the music folder are always included.
    pub playlists: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Options { dest: "Music".into(), playlists: None }
    }
}

/// A playlist as it will be written to the device.
#[derive(Debug, Clone)]
pub struct PlaylistReport {
    pub source: PathBuf,
    /// File name on the device, at the root of the sync folder.
    pub name: String,
    pub tracks: usize,
    /// Entries that were dropped, as written in the source playlist.
    pub missing: Vec<String>,
}

/// Progress reported by [`Mirror::execute`]. Paths are relative to the sync folder.
#[derive(Debug)]
pub enum Event<'a> {
    Deleting { path: &'a str },
    CreatingFolder { path: &'a str },
    /// `index` counts from 0; `done` is bytes sent so far.
    Uploading { index: usize, total: usize, path: &'a str, done: u64, size: u64 },
    Uploaded { index: usize, total: usize, path: &'a str },
    UploadFailed { index: usize, total: usize, path: &'a str, error: &'a anyhow::Error },
}

/// A scanned and planned sync, ready to run.
pub struct Mirror {
    src: PathBuf,
    storage_id: String,
    dest: String,
    dest_id: Option<String>,
    local: Local,
    remote: Vec<RemoteEntry>,
    /// Device-relative name -> converted playlist contents.
    generated: HashMap<String, Vec<u8>>,
    playlists: Vec<PlaylistReport>,
    plan: Plan,
}

impl Mirror {
    /// Scans `src` and the destination folder on `storage_id` and plans the sync.
    /// Nothing on the device is changed.
    pub fn prepare(dev: &Device, storage_id: &str, src: &Path, opts: &Options) -> Result<Self> {
        if !src.is_dir() {
            bail!("{} is not a directory", src.display());
        }
        let dest = dev
            .children(storage_id)?
            .iter()
            .map(|c| dev.info(c))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .find(|o| o.is_folder && o.name.eq_ignore_ascii_case(&opts.dest));

        let (mut local, mut lists) = walk_local(src)?;
        if let Some(dir) = &opts.playlists {
            find_playlists(dir, &mut lists)?;
        }
        let remote = match &dest {
            Some(f) => walk_remote(dev, &f.id)?,
            None => Vec::new(),
        };
        let music_root = std::path::absolute(src)?;
        let (generated, playlists) = add_playlists(&mut local, &lists, &music_root)?;
        let plan = sync::plan(&local, &remote);
        Ok(Mirror {
            src: src.to_path_buf(),
            storage_id: storage_id.to_string(),
            dest: opts.dest.clone(),
            dest_id: dest.map(|f| f.id),
            local,
            remote,
            generated,
            playlists,
            plan,
        })
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn playlists(&self) -> &[PlaylistReport] {
        &self.playlists
    }

    /// Music files found locally (converted playlists not included).
    pub fn local_files(&self) -> usize {
        self.local.files.len() - self.generated.len()
    }

    /// Files currently in the destination folder on the device.
    pub fn remote_files(&self) -> usize {
        self.remote.iter().filter(|e| !e.is_folder).count()
    }

    pub fn upload_bytes(&self) -> u64 {
        self.plan.upload.iter().map(|p| self.local.files[p]).sum()
    }

    /// Runs the plan: deletes, then creates folders, then uploads. A failed upload doesn't
    /// stop the others; if any failed, an error counting them is returned at the end.
    pub fn execute(self, dev: &Device, mut on_event: impl FnMut(Event)) -> Result<()> {
        let root_id = match self.dest_id {
            Some(id) => id,
            None => dev.create_folder(&self.storage_id, &self.dest)?,
        };

        for (id, p) in &self.plan.delete {
            on_event(Event::Deleting { path: p });
            dev.delete(id)?;
        }

        // Lowercased relative folder path -> object id.
        let mut folders: HashMap<String, String> = self
            .remote
            .iter()
            .filter(|e| e.is_folder)
            .map(|e| (e.path.to_lowercase(), e.id.clone()))
            .collect();
        folders.insert(String::new(), root_id);
        let parent_id = |folders: &HashMap<String, String>, p: &str| {
            folders.get(&split_parent(p).0.to_lowercase()).cloned().with_context(|| format!("no parent folder for {p}"))
        };

        for p in &self.plan.mkdir {
            on_event(Event::CreatingFolder { path: p });
            let id = dev.create_folder(&parent_id(&folders, p)?, split_parent(p).1)?;
            folders.insert(p.to_lowercase(), id);
        }

        let total = self.plan.upload.len();
        let mut failed = 0;
        for (index, p) in self.plan.upload.iter().enumerate() {
            let size = self.local.files[p];
            let res = parent_id(&folders, p).and_then(|parent| {
                let src: Box<dyn std::io::Read> = match self.generated.get(p) {
                    Some(bytes) => Box::new(std::io::Cursor::new(bytes.as_slice())),
                    None => {
                        let path = self.src.join(p);
                        Box::new(std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?)
                    }
                };
                dev.upload(&parent, split_parent(p).1, src, size, |done| {
                    on_event(Event::Uploading { index, total, path: p, done, size })
                })
            });
            match res {
                Ok(()) => on_event(Event::Uploaded { index, total, path: p }),
                Err(error) => {
                    failed += 1;
                    on_event(Event::UploadFailed { index, total, path: p, error: &error });
                }
            }
        }
        if failed > 0 {
            bail!("{failed} of {total} uploads failed");
        }
        Ok(())
    }
}

/// Returns the music files and folders, plus the playlist files found among them
/// (playlists are not synced as-is; they're converted).
fn walk_local(root: &Path) -> Result<(Local, Vec<PathBuf>)> {
    fn rec(root: &Path, dir: &Path, out: &mut Local, lists: &mut Vec<PathBuf>) -> Result<()> {
        for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("thumbs.db") {
                continue;
            }
            let path = e.path();
            let rel = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            let ft = e.file_type()?;
            if ft.is_dir() {
                out.dirs.insert(rel);
                rec(root, &path, out, lists)?;
            } else if ft.is_file() && playlist::is_playlist(&name) {
                lists.push(path);
            } else if ft.is_file() {
                out.files.insert(rel, e.metadata()?.len());
            }
        }
        Ok(())
    }
    let mut out = Local::default();
    let mut lists = Vec::new();
    rec(root, root, &mut out, &mut lists)?;
    Ok((out, lists))
}

fn find_playlists(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        let path = e.path();
        if e.file_type()?.is_dir() {
            find_playlists(&path, out)?;
        } else if playlist::is_playlist(&e.file_name().to_string_lossy()) {
            out.push(path);
        }
    }
    Ok(())
}

/// Converts playlists and adds them to `local` as forced files at the sync root.
/// Returns device-relative name -> file contents, and a report per playlist.
fn add_playlists(
    local: &mut Local,
    sources: &[PathBuf],
    music_root: &Path,
) -> Result<(HashMap<String, Vec<u8>>, Vec<PlaylistReport>)> {
    let index: HashMap<String, String> = local.files.keys().map(|p| (p.to_lowercase(), p.clone())).collect();
    let mut taken: HashSet<String> = local
        .files
        .keys()
        .chain(local.dirs.iter())
        .filter(|p| !p.contains('/'))
        .map(|p| p.to_lowercase())
        .collect();
    let mut out = HashMap::new();
    let mut reports = Vec::new();
    for src in sources {
        let bytes = std::fs::read(src).with_context(|| format!("reading {}", src.display()))?;
        let dir = std::path::absolute(src.parent().unwrap_or(music_root))?;
        let c = playlist::convert(&playlist::decode(&bytes), &dir, music_root, &index);
        let name = playlist::device_name(src, &mut taken);
        local.files.insert(name.clone(), c.text.len() as u64);
        local.force.insert(name.clone());
        out.insert(name.clone(), c.text.into_bytes());
        reports.push(PlaylistReport { source: src.clone(), name, tracks: c.tracks, missing: c.missing });
    }
    Ok((out, reports))
}

fn walk_remote(dev: &Device, root_id: &str) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut stack = vec![(root_id.to_string(), String::new())];
    while let Some((id, prefix)) = stack.pop() {
        for child in dev.children(&id)? {
            let ObjectInfo { id, name, is_folder, size } = dev.info(&child)?;
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if is_folder {
                stack.push((id.clone(), path.clone()));
            }
            out.push(RemoteEntry { id, path, is_folder, size });
        }
    }
    Ok(out)
}

fn split_parent(p: &str) -> (&str, &str) {
    p.rsplit_once('/').unwrap_or(("", p))
}
