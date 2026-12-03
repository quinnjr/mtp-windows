mod sync;
mod wpd;

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use sync::{Local, RemoteEntry};
use wpd::{Device, ObjectInfo};

const USAGE: &str = "\
usage:
  mtp-spike list
  mtp-spike sync <music-dir> [--device NAME] [--storage NAME] [--dest FOLDER] [--dry-run]

sync mirrors <music-dir> into FOLDER (default: Music) on the device: copies new or
size-changed files and DELETES device files under FOLDER that aren't in <music-dir>.";

struct SyncArgs {
    src: PathBuf,
    device: Option<String>,
    storage: Option<String>,
    dest: String,
    dry_run: bool,
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _com = wpd::Com::init()?;
    match args.first().map(String::as_str) {
        Some("list") => list(),
        Some("sync") => sync(parse_sync(&args[1..])?),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

fn parse_sync(args: &[String]) -> Result<SyncArgs> {
    let mut it = args.iter();
    let mut out = SyncArgs { src: PathBuf::new(), device: None, storage: None, dest: "Music".into(), dry_run: false };
    let mut src = None;
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--device" => out.device = Some(val()?),
            "--storage" => out.storage = Some(val()?),
            "--dest" => out.dest = val()?,
            "--dry-run" | "-n" => out.dry_run = true,
            s if s.starts_with('-') => bail!("unknown flag {s}\n\n{USAGE}"),
            s => src = Some(PathBuf::from(s)),
        }
    }
    out.src = src.with_context(|| format!("missing <music-dir>\n\n{USAGE}"))?;
    Ok(out)
}

fn list() -> Result<()> {
    let devices = wpd::list_devices()?;
    if devices.is_empty() {
        println!("No portable devices found. Is the phone unlocked and in File transfer mode?");
    }
    for d in devices {
        println!("{}\n  {}", d.name, d.id);
        match Device::open(&d.id).and_then(|dev| dev.storages()) {
            Ok(st) => st.iter().for_each(|s| println!("  storage: {}", s.name)),
            Err(e) => println!("  (could not open: {e:#})"),
        }
    }
    Ok(())
}

fn pick<'a, T>(items: &'a [T], want: Option<&str>, name: impl Fn(&T) -> &str, what: &str) -> Result<&'a T> {
    let matches: Vec<&T> = match want {
        Some(w) => items.iter().filter(|i| name(i).to_lowercase().contains(&w.to_lowercase())).collect(),
        None => items.iter().collect(),
    };
    match matches.as_slice() {
        [one] => Ok(one),
        [] => bail!("no {what} found{}", want.map(|w| format!(" matching '{w}'")).unwrap_or_default()),
        many if want.is_none() && what == "storage" => Ok(many[0]),
        many => bail!(
            "several {what}s match, pick one with --{what}: {}",
            many.iter().map(|i| name(i)).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn walk_local(root: &Path) -> Result<Local> {
    fn rec(root: &Path, dir: &Path, out: &mut Local) -> Result<()> {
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
                rec(root, &path, out)?;
            } else if ft.is_file() {
                out.files.insert(rel, e.metadata()?.len());
            }
        }
        Ok(())
    }
    let mut out = Local::default();
    rec(root, root, &mut out)?;
    Ok(out)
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

fn sync(a: SyncArgs) -> Result<()> {
    if !a.src.is_dir() {
        bail!("{} is not a directory", a.src.display());
    }
    let devices = wpd::list_devices()?;
    let d = pick(&devices, a.device.as_deref(), |d| &d.name, "device")?;
    println!("Device:  {}", d.name);
    let dev = Device::open(&d.id)?;
    let storages = dev.storages()?;
    let st = pick(&storages, a.storage.as_deref(), |s| &s.name, "storage")?;
    println!("Storage: {}", st.name);

    let dest = dev
        .children(&st.id)?
        .iter()
        .map(|c| dev.info(c))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .find(|o| o.is_folder && o.name.eq_ignore_ascii_case(&a.dest));

    print!("Scanning... ");
    let local = walk_local(&a.src)?;
    let remote = match &dest {
        Some(f) => walk_remote(&dev, &f.id)?,
        None => Vec::new(),
    };
    println!("{} local files, {} device files", local.files.len(), remote.iter().filter(|e| !e.is_folder).count());

    let plan = sync::plan(&local, &remote);
    let upload_bytes: u64 = plan.upload.iter().map(|p| local.files[p]).sum();
    println!(
        "Plan: delete {}, create {} folders, upload {} files ({:.1} MB)",
        plan.delete.len(),
        plan.mkdir.len(),
        plan.upload.len(),
        upload_bytes as f64 / 1e6
    );

    if a.dry_run {
        for (_, p) in &plan.delete {
            println!("  - {}/{p}", a.dest);
        }
        for p in &plan.mkdir {
            println!("  + {}/{p}/", a.dest);
        }
        for p in &plan.upload {
            println!("  + {}/{p}", a.dest);
        }
        println!("Dry run: nothing changed.");
        return Ok(());
    }

    let root_id = match dest {
        Some(f) => f.id,
        None => dev.create_folder(&st.id, &a.dest)?,
    };

    for (id, p) in &plan.delete {
        println!("  - {p}");
        dev.delete(id)?;
    }

    // Lowercased relative folder path -> object id.
    let mut folders: std::collections::HashMap<String, String> = remote
        .iter()
        .filter(|e| e.is_folder)
        .map(|e| (e.path.to_lowercase(), e.id.clone()))
        .collect();
    folders.insert(String::new(), root_id);
    let parent_id = |folders: &std::collections::HashMap<String, String>, p: &str| {
        folders.get(&split_parent(p).0.to_lowercase()).cloned().with_context(|| format!("no parent folder for {p}"))
    };

    for p in &plan.mkdir {
        let id = dev.create_folder(&parent_id(&folders, p)?, split_parent(p).1)?;
        folders.insert(p.to_lowercase(), id);
    }

    let total = plan.upload.len();
    let mut failed = 0;
    for (i, p) in plan.upload.iter().enumerate() {
        let size = local.files[p];
        let src = a.src.join(p);
        let res = parent_id(&folders, p).and_then(|parent| {
            dev.upload(&parent, split_parent(p).1, &src, |done| {
                eprint!("\r  [{}/{total}] {p} {:>3}%", i + 1, (done * 100).checked_div(size).unwrap_or(100));
            })
        });
        match res {
            Ok(()) => eprintln!("\r  [{}/{total}] {p} done ", i + 1),
            Err(e) => {
                failed += 1;
                eprintln!("\r  [{}/{total}] {p} FAILED: {e:#}", i + 1);
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {total} uploads failed");
    }
    println!("Sync complete.");
    Ok(())
}
