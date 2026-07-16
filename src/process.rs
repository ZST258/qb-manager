use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tracing::{info, warn};

use crate::code::resolve_folder_name_with_strip;
use crate::config::Config;
use crate::qb::Torrent;

pub fn process_torrent(cfg: &Config, torrent: &Torrent) -> Result<PathBuf> {
    let content = PathBuf::from(&torrent.content_path);
    if !content.exists() {
        bail!("content path does not exist: {}", content.display());
    }

    let work = prepare_work_root(cfg, &content, &torrent.name)?;
    delete_small_files(cfg, &work.root)?;
    if work.root.is_dir() {
        remove_empty_dirs(&work.root)?;
    }

    // After small-file cleanup, ensure something remains to move.
    let still_has_content = if work.root.is_file() {
        work.root.exists()
    } else {
        work.root.exists() && !walk_files(&work.root)?.is_empty()
    };
    if !still_has_content {
        bail!(
            "nothing left after filtering small files: {}",
            work.root.display()
        );
    }

    let folder_name =
        resolve_folder_name_with_strip(&work.root, &torrent.name, &cfg.rules.code_strip_patterns);
    let dest_folder = unique_dest_dir(&cfg.paths.dest_dir, &folder_name)?;

    if cfg.daemon.dry_run {
        info!(
            from = %work.root.display(),
            to = %dest_folder.display(),
            bare_file = work.was_bare_file,
            "dry_run: would move content"
        );
        return Ok(dest_folder);
    }

    fs::create_dir_all(&cfg.paths.dest_dir)
        .with_context(|| format!("create dest_dir {}", cfg.paths.dest_dir.display()))?;

    // Bare file: create dest/<CODE>/ and place file inside.
    if work.root.is_file() {
        fs::create_dir_all(&dest_folder)
            .with_context(|| format!("create dest folder {}", dest_folder.display()))?;
        let dest_file = unique_file_path(&dest_folder, work.root.file_name().unwrap());
        move_path(&work.root, &dest_file)?;
        info!(
            from = %work.root.display(),
            to = %dest_file.display(),
            "moved bare file into dest folder"
        );
        return Ok(dest_folder);
    }

    move_path(&work.root, &dest_folder)?;
    info!(
        from = %work.root.display(),
        to = %dest_folder.display(),
        "moved content"
    );
    Ok(dest_folder)
}

struct WorkRoot {
    root: PathBuf,
    was_bare_file: bool,
}

fn prepare_work_root(cfg: &Config, content: &Path, _torrent_name: &str) -> Result<WorkRoot> {
    if content.is_file() {
        let parent = content
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        // File already inside a dedicated torrent folder under download_dir:
        // e.g. /opt/.../downloads/SONE-417/video.mp4 -> process SONE-417/
        if parent != cfg.paths.download_dir {
            info!(
                file = %content.display(),
                folder = %parent.display(),
                "content is a file inside torrent folder; using parent as work root"
            );
            return Ok(WorkRoot {
                root: parent,
                was_bare_file: false,
            });
        }

        // Bare file directly under download_dir.
        info!(file = %content.display(), "bare file under download_dir");
        Ok(WorkRoot {
            root: content.to_path_buf(),
            was_bare_file: true,
        })
    } else if content.is_dir() {
        Ok(WorkRoot {
            root: content.to_path_buf(),
            was_bare_file: false,
        })
    } else {
        bail!("unsupported content path: {}", content.display());
    }
}

fn delete_small_files(cfg: &Config, root: &Path) -> Result<()> {
    let min_size = cfg.min_file_size_bytes();
    if !root.exists() {
        return Ok(());
    }

    let mut removed = 0u64;
    for entry in walk_files(root)? {
        let meta = fs::metadata(&entry).with_context(|| format!("stat {}", entry.display()))?;
        if meta.len() < min_size {
            if cfg.daemon.dry_run {
                info!(path = %entry.display(), size = meta.len(), "dry_run: would delete small file");
            } else {
                fs::remove_file(&entry)
                    .with_context(|| format!("delete small file {}", entry.display()))?;
                info!(path = %entry.display(), size = meta.len(), "deleted small file");
            }
            removed += 1;
        }
    }
    if removed > 0 {
        info!(removed, root = %root.display(), "small file cleanup done");
    }
    Ok(())
}

fn walk_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let read = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) => {
                if dir.is_file() {
                    out.push(dir);
                    continue;
                }
                return Err(e).with_context(|| format!("read_dir {}", dir.display()));
            }
        };
        for ent in read {
            let ent = ent.with_context(|| format!("dir entry under {}", dir.display()))?;
            let path = ent.path();
            let ft = ent
                .file_type()
                .with_context(|| format!("file_type {}", path.display()))?;
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                out.push(path);
            }
        }
    }
    // if root itself is a file
    if root.is_file() {
        out.push(root.to_path_buf());
    }
    Ok(out)
}

fn remove_empty_dirs(root: &Path) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    fn rec(dir: &Path) -> Result<bool> {
        let mut empty = true;
        for ent in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
            let ent = ent?;
            let path = ent.path();
            if path.is_dir() {
                if rec(&path)? {
                    fs::remove_dir(&path).ok();
                } else {
                    empty = false;
                }
            } else {
                empty = false;
            }
        }
        Ok(empty)
    }
    let _ = rec(root)?;
    Ok(())
}

fn unique_dest_dir(dest_root: &Path, name: &str) -> Result<PathBuf> {
    let base = dest_root.join(name);
    if !base.exists() {
        return Ok(base);
    }
    // merge into existing folder
    Ok(base)
}

fn unique_file_path(dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(file_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = Path::new(file_name)
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    for i in 1..10_000 {
        let p = dir.join(format!("{stem}_{i}{ext}"));
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}_dup{ext}"))
}

fn move_path(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create parent {}", parent.display()))?;
    }

    if src.is_dir() && dest.exists() && dest.is_dir() {
        // merge directory contents
        merge_dir(src, dest)?;
        // remove emptied source tree
        let _ = fs::remove_dir_all(src);
        return Ok(());
    }

    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(e) => {
            warn!(
                error = %e,
                from = %src.display(),
                to = %dest.display(),
                "rename failed, falling back to copy"
            );
            let name = dest
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("content");
            let staging = dest.with_file_name(format!(".qb-manager.part.{name}"));
            if staging.exists() {
                if staging.is_dir() {
                    fs::remove_dir_all(&staging)?;
                } else {
                    fs::remove_file(&staging)?;
                }
            }
            if let Err(copy_error) = copy_path(src, &staging) {
                let _ = if staging.is_dir() {
                    fs::remove_dir_all(&staging)
                } else {
                    fs::remove_file(&staging)
                };
                return Err(copy_error);
            }
            fs::rename(&staging, dest)
                .with_context(|| format!("commit staging {}", staging.display()))?;
            if src.is_dir() {
                fs::remove_dir_all(src)
                    .with_context(|| format!("remove source dir after copy {}", src.display()))?;
            } else {
                fs::remove_file(src)
                    .with_context(|| format!("remove source file after copy {}", src.display()))?;
            }
            Ok(())
        }
    }
}

fn merge_dir(src: &Path, dest: &Path) -> Result<()> {
    for ent in fs::read_dir(src).with_context(|| format!("read_dir {}", src.display()))? {
        let ent = ent?;
        let from = ent.path();
        let file_name = ent.file_name();
        let to = if from.is_dir() {
            dest.join(&file_name)
        } else {
            unique_file_path(dest, &file_name)
        };
        if from.is_dir() {
            fs::create_dir_all(&to)?;
            merge_dir(&from, &to)?;
            let _ = fs::remove_dir(&from);
        } else {
            move_path(&from, &to)?;
        }
    }
    Ok(())
}

fn copy_path(src: &Path, dest: &Path) -> Result<()> {
    if src.is_file() {
        copy_file(src, dest)?;
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    for ent in fs::read_dir(src).with_context(|| format!("read_dir {}", src.display()))? {
        let ent = ent?;
        let from = ent.path();
        let to = dest.join(ent.file_name());
        if from.is_dir() {
            copy_path(&from, &to)?;
        } else {
            copy_file(&from, &to)?;
        }
    }
    Ok(())
}

fn copy_file(src: &Path, dest: &Path) -> Result<()> {
    let mut in_f = fs::File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut out_f = fs::File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let mut buf = [0u8; 1024 * 1024];
    loop {
        let n = in_f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out_f.write_all(&buf[..n])?;
    }
    out_f.flush()?;
    let src_len = fs::metadata(src)?.len();
    let dest_len = fs::metadata(dest)?.len();
    if src_len != dest_len {
        bail!(
            "copy size mismatch {} ({} bytes) -> {} ({} bytes)",
            src.display(),
            src_len,
            dest.display(),
            dest_len
        );
    }
    Ok(())
}
