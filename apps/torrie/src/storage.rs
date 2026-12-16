//! File operations shared by transfer moves, creation and bundle replacement.
use anyhow::{Context, ensure};
use librqbit::Session;
use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub struct TemporaryFile(pub PathBuf);
impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn sibling(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    path.with_file_name(format!(
        ".torrie-{}-{}-{:x}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        // SAFETY: no arguments or preconditions.
        unsafe { libc::arc4random() }
    ))
}

fn rename(from: &Path, to: &Path, flags: u32) -> io::Result<()> {
    let a = CString::new(from.as_os_str().as_bytes())?;
    let b = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both C strings are alive and NUL terminated throughout the call.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn swap(a: &Path, b: &Path) -> io::Result<()> {
    rename(a, b, libc::RENAME_SWAP)
}
pub fn exclusive(a: &Path, b: &Path) -> io::Result<()> {
    rename(a, b, libc::RENAME_EXCL)
}

pub fn move_file(from: &Path, to: &Path) -> anyhow::Result<()> {
    ensure!(
        fs::symlink_metadata(from)?.is_file(),
        "Expected a regular file at {}",
        from.display()
    );
    fs::create_dir_all(to.parent().context("Missing parent")?)?;
    match exclusive(from, to) {
        Ok(()) => return Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => (),
        Err(e) => return Err(e.into()),
    }
    // Publish a complete copy on the destination volume before unlinking the source.
    let temp = sibling(to);
    let mut out = fs::File::create_new(&temp)?;
    let result = (|| -> io::Result<()> {
        let mut input = fs::File::open(from)?;
        let meta = input.metadata()?;
        if io::copy(&mut input, &mut out)? != meta.len() {
            return Err(io::Error::other("File changed during move"));
        }
        out.set_permissions(meta.permissions())?;
        out.sync_all()?;
        exclusive(&temp, to)?;
        fs::remove_file(from)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.map_err(Into::into)
}

#[derive(Default)]
struct Paths {
    names: HashMap<String, usize>,
    nodes: HashMap<(u64, u64), usize>,
    conflicts: HashSet<usize>,
}

impl Paths {
    fn insert(&mut self, p: &Path, id: usize) -> anyhow::Result<bool> {
        let mut root = p;
        while !root.try_exists()? {
            root = root.parent().context("Missing volume")?;
        }
        let mut path = root.canonicalize()?;
        if root != p {
            path.push(p.strip_prefix(root)?);
        }
        let mut unique = true;
        if let Some(other) = self.names.insert(path.to_string_lossy().to_lowercase(), id) {
            self.conflicts.extend([id, other]);
            unique = false;
        }
        if root == p {
            let m = fs::metadata(p)?;
            if let Some(other) = self.nodes.insert((m.dev(), m.ino()), id) {
                self.conflicts.extend([id, other]);
                unique = false;
            }
        }
        Ok(unique)
    }
}

fn index(session: &Session, skip: Option<usize>) -> anyhow::Result<Paths> {
    let mut paths = Paths::default();
    let others = session.with_torrents(|it| {
        it.filter(|(id, _)| Some(*id) != skip)
            .map(|(_, h)| h.clone())
            .collect::<Vec<_>>()
    });
    for h in others {
        let names = h.with_metadata(|m| {
            m.file_infos
                .iter()
                .filter(|f| !f.attrs.padding)
                .map(|f| h.output_folder().join(&f.relative_filename))
                .collect::<Vec<_>>()
        })?;
        for p in names {
            paths.insert(&p, h.id())?;
        }
    }
    Ok(paths)
}

pub fn conflicts(session: &Session) -> anyhow::Result<HashSet<usize>> {
    Ok(index(session, None)?.conflicts)
}

/// Caller holds the engine mutation lock through the session change.
pub fn check(
    session: &Session,
    skip: Option<usize>,
    folder: &Path,
    files: &[PathBuf],
) -> anyhow::Result<()> {
    ensure!(
        folder.is_absolute() && folder.to_str().is_some(),
        "Unsupported download path"
    );
    let mut paths = index(session, skip)?;
    for file in files {
        ensure!(
            file.components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "Invalid transfer path"
        );
        let p = folder.join(file);
        ensure!(
            paths.insert(&p, usize::MAX)?,
            "Another transfer already uses {}",
            p.display()
        );
    }
    Ok(())
}

pub fn check_output(source: &Path, output: &Path) -> anyhow::Result<()> {
    let source = source.canonicalize()?;
    let parent = output
        .parent()
        .context("Missing destination folder")?
        .canonicalize()?;
    ensure!(
        !parent.starts_with(&source),
        "Save the torrent outside the source folder"
    );
    if output.try_exists()? {
        let a = source.metadata()?;
        let b = output.metadata()?;
        ensure!(
            (a.dev(), a.ino()) != (b.dev(), b.ino()),
            "Cannot replace the source file"
        );
    }
    Ok(())
}

type Stamp = (PathBuf, u64, u64, i64, i64);
pub fn snapshot(root: &Path) -> io::Result<Vec<Stamp>> {
    let mut todo = vec![root.to_owned()];
    let mut state = vec![];
    while let Some(path) = todo.pop() {
        let meta = path.symlink_metadata()?;
        if meta.is_dir() {
            for e in fs::read_dir(&path)? {
                todo.push(e?.path())
            }
        } else if !meta.is_file() {
            return Err(io::Error::other("Expected regular files"));
        }
        state.push((
            path,
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
        ));
    }
    state.sort_unstable();
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ownership_checks_existing_and_future_aliases() {
        let root = sibling(&std::env::temp_dir().join("test"));
        fs::create_dir(&root).unwrap();
        let mut paths = Paths::default();
        let a = root.join("a");
        assert!(paths.insert(&a, 0).unwrap());
        fs::write(&a, b"a").unwrap();
        assert!(!paths.insert(&a, 0).unwrap());
        let b = root.join("b");
        fs::hard_link(&a, &b).unwrap();
        assert!(!paths.insert(&b, 0).unwrap());
        assert!(!paths.insert(&root.join("A"), 0).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn exclusive_moves_preserve_siblings_and_existing_targets() {
        let root = sibling(&std::env::temp_dir().join("test"));
        fs::create_dir(&root).unwrap();
        let a = root.join("a");
        let b = root.join("b");
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        assert!(move_file(&a, &b).is_err());
        assert_eq!(fs::read(&b).unwrap(), b"B");
        assert!(check_output(&a, &a).is_err());
        assert!(check_output(&root, &b).is_err());
        swap(&a, &b).unwrap();
        assert_eq!(fs::read(&a).unwrap(), b"B");
        fs::remove_dir_all(root).unwrap();
    }
}
