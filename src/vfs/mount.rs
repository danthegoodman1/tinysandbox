//! Static top-level mount routing over existing VFS implementations.

use std::collections::{BTreeMap, HashMap, hash_map::Entry};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::path::normalize_path;
use super::{
    AsyncVfs, DirEntry, Errno, FileHandle, FileType, Metadata, OpenMode, SyncVfsAdapter, Vfs,
    VfsContext, VfsError, VfsFuture, VfsResult, VfsStats,
};

const FIRST_HANDLE: u64 = 1;

/// Backend mounted under a top-level name in [`MountedVfs`].
#[derive(Clone)]
pub enum MountEntry {
    /// Synchronous VFS backend (dispatched inline when fast, or on blocking workers).
    Sync(Arc<dyn Vfs>),
    /// Asynchronous VFS backend (awaited directly on the caller's Tokio runtime).
    Async(Arc<dyn AsyncVfs>),
}

impl MountEntry {
    fn is_fast(&self) -> bool {
        match self {
            Self::Sync(vfs) => vfs.is_fast(),
            Self::Async(_) => false,
        }
    }

    fn is_fast_path(&self, path: &str) -> bool {
        match self {
            Self::Sync(vfs) => vfs.is_fast_path(path),
            Self::Async(_) => false,
        }
    }

    fn is_fast_handle(&self, handle: FileHandle) -> bool {
        match self {
            Self::Sync(vfs) => vfs.is_fast_handle(handle),
            Self::Async(_) => false,
        }
    }

    fn as_sync(&self) -> VfsResult<&Arc<dyn Vfs>> {
        match self {
            Self::Sync(vfs) => Ok(vfs),
            Self::Async(_) => Err(VfsError::new(Errno::EINVAL)),
        }
    }
}

struct MountedHandle {
    backend: MountEntry,
    inner: FileHandle,
}

pub(crate) struct ResolvedMount {
    pub(crate) mount: String,
    pub(crate) backend: MountEntry,
    pub(crate) inner: String,
    pub(crate) at_mount: bool,
}

/// A read-only virtual root whose immediate children are static VFS mounts.
///
/// Mount names are single path components. Each backend remains rooted at `/`:
/// a request for `/workspace/src/main.rs` is forwarded to the `workspace`
/// backend as `/src/main.rs`.
pub struct MountedVfs {
    mounts: BTreeMap<String, MountEntry>,
    handles: Mutex<HashMap<FileHandle, MountedHandle>>,
    next_handle: AtomicU64,
    fast: bool,
}

impl MountedVfs {
    /// Builds a static mount table of synchronous VFS backends.
    pub fn new(mounts: BTreeMap<String, Arc<dyn Vfs>>) -> VfsResult<Self> {
        let mixed = mounts
            .into_iter()
            .map(|(name, vfs)| (name, MountEntry::Sync(vfs)))
            .collect();
        Self::new_mixed(mixed)
    }

    /// Builds a static mount table mixing synchronous and asynchronous VFS backends.
    pub fn new_mixed(mounts: BTreeMap<String, MountEntry>) -> VfsResult<Self> {
        for name in mounts.keys() {
            validate_mount_name(name)?;
        }
        let fast = mounts.values().all(MountEntry::is_fast);
        Ok(Self {
            mounts,
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(FIRST_HANDLE),
            fast,
        })
    }

    /// Returns the configured mount names in directory-listing order.
    pub fn mount_names(&self) -> impl Iterator<Item = &str> {
        self.mounts.keys().map(String::as_str)
    }

    pub(crate) fn root_entries(&self) -> Vec<DirEntry> {
        self.mounts
            .keys()
            .map(|name| DirEntry {
                name: name.clone(),
                metadata: directory_metadata(),
            })
            .collect()
    }

    pub(crate) fn resolve_path(&self, path: &str) -> VfsResult<Option<ResolvedMount>> {
        let components = normalize_path(path)?;
        let Some(&name) = components.first() else {
            return Ok(None);
        };
        let Some(backend) = self.mounts.get(name) else {
            return Err(VfsError::new(Errno::ENOENT));
        };
        let at_mount = components.len() == 1;
        let inner = if at_mount {
            "/".to_owned()
        } else {
            format!("/{}", components[1..].join("/"))
        };
        Ok(Some(ResolvedMount {
            mount: name.to_owned(),
            backend: backend.clone(),
            inner,
            at_mount,
        }))
    }

    pub(crate) fn resolve_handle(&self, handle: FileHandle) -> VfsResult<(MountEntry, FileHandle)> {
        let handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        let mounted = handles.get(&handle).ok_or(VfsError::new(Errno::EBADF))?;
        Ok((mounted.backend.clone(), mounted.inner))
    }

    pub(crate) fn take_handle(&self, handle: FileHandle) -> VfsResult<(MountEntry, FileHandle)> {
        let mounted = self
            .handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&handle)
            .ok_or(VfsError::new(Errno::EBADF))?;
        Ok((mounted.backend, mounted.inner))
    }

    pub(crate) fn insert_handle_entry(&self, backend: MountEntry, inner: FileHandle) -> FileHandle {
        let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let raw = self.next_handle.fetch_add(1, Ordering::Relaxed);
            if raw == 0 {
                continue;
            }
            let outer = FileHandle::new(raw);
            if let Entry::Vacant(entry) = handles.entry(outer) {
                entry.insert(MountedHandle { backend, inner });
                return outer;
            }
        }
    }

    /// Aggregates stats asynchronously across both sync and async mounts.
    pub async fn stats_async(&self, ctx: &VfsContext) -> Option<VfsResult<VfsStats>> {
        let mut total = VfsStats {
            used_bytes: 0,
            file_count: 0,
        };
        let mut reported = false;
        for entry in self.mounts.values() {
            let stats = match entry {
                MountEntry::Sync(vfs) => {
                    if vfs.is_fast() {
                        vfs.stats()
                    } else {
                        let vfs = Arc::clone(vfs);
                        tokio::task::spawn_blocking(move || vfs.stats())
                            .await
                            .unwrap_or_else(|_| Some(Err(VfsError::new(Errno::EIO))))
                    }
                }
                MountEntry::Async(vfs) => match vfs.stats(ctx) {
                    Some(fut) => Some(fut.await),
                    None => None,
                },
            };
            let Some(stats) = stats else {
                continue;
            };
            reported = true;
            let stats = match stats {
                Ok(stats) => stats,
                Err(err) => return Some(Err(err)),
            };
            total.used_bytes = match total.used_bytes.checked_add(stats.used_bytes) {
                Some(value) => value,
                None => return Some(Err(VfsError::new(Errno::ENOSPC))),
            };
            total.file_count = match total.file_count.checked_add(stats.file_count) {
                Some(value) => value,
                None => return Some(Err(VfsError::new(Errno::ENOSPC))),
            };
        }
        reported.then_some(Ok(total))
    }
}

impl Default for MountedVfs {
    fn default() -> Self {
        Self::new(BTreeMap::new()).expect("an empty mount table is valid")
    }
}

impl Vfs for MountedVfs {
    fn stat(&self, path: &str) -> VfsResult<Metadata> {
        match self.resolve_path(path)? {
            Some(path) => path.backend.as_sync()?.stat(&path.inner),
            None => Ok(directory_metadata()),
        }
    }

    fn readdir(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        match self.resolve_path(path)? {
            Some(path) => path.backend.as_sync()?.readdir(&path.inner),
            None => Ok(self.root_entries()),
        }
    }

    fn mkdir(&self, path: &str) -> VfsResult<()> {
        match self.resolve_path(path) {
            Ok(Some(path)) if path.at_mount => Err(VfsError::new(Errno::EEXIST)),
            Ok(Some(path)) => path.backend.as_sync()?.mkdir(&path.inner),
            Ok(None) => Err(VfsError::new(Errno::EACCES)),
            Err(err) if err.errno() == Errno::ENOENT => Err(VfsError::new(Errno::EACCES)),
            Err(err) => Err(err),
        }
    }

    fn rename(&self, from: &str, to: &str) -> VfsResult<()> {
        let from = self
            .resolve_path(from)?
            .ok_or(VfsError::new(Errno::EBUSY))?;
        if from.at_mount {
            return Err(VfsError::new(Errno::EBUSY));
        }
        let to = self
            .resolve_path(to)
            .map_err(|err| {
                if err.errno() == Errno::ENOENT {
                    VfsError::new(Errno::EACCES)
                } else {
                    err
                }
            })?
            .ok_or(VfsError::new(Errno::EBUSY))?;
        if to.at_mount {
            return Err(VfsError::new(Errno::EBUSY));
        }
        if from.mount != to.mount {
            return Err(VfsError::new(Errno::EXDEV));
        }
        from.backend.as_sync()?.rename(&from.inner, &to.inner)
    }

    fn unlink(&self, path: &str) -> VfsResult<()> {
        match self.resolve_path(path)? {
            Some(path) if path.at_mount => Err(VfsError::new(Errno::EISDIR)),
            Some(path) => path.backend.as_sync()?.unlink(&path.inner),
            None => Err(VfsError::new(Errno::EISDIR)),
        }
    }

    fn rmdir(&self, path: &str) -> VfsResult<()> {
        match self.resolve_path(path)? {
            Some(path) if path.at_mount => Err(VfsError::new(Errno::EBUSY)),
            Some(path) => path.backend.as_sync()?.rmdir(&path.inner),
            None => Err(VfsError::new(Errno::EBUSY)),
        }
    }

    fn open(&self, path: &str, mode: OpenMode) -> VfsResult<FileHandle> {
        let path = self
            .resolve_path(path)?
            .ok_or(VfsError::new(Errno::EISDIR))?;
        if path.at_mount {
            return Err(VfsError::new(Errno::EISDIR));
        }
        let inner_handle = path.backend.as_sync()?.open(&path.inner, mode)?;
        Ok(self.insert_handle_entry(path.backend, inner_handle))
    }

    fn read_at(&self, handle: FileHandle, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        let (backend, inner) = self.resolve_handle(handle)?;
        backend.as_sync()?.read_at(inner, offset, buf)
    }

    fn write_at(&self, handle: FileHandle, offset: u64, data: &[u8]) -> VfsResult<usize> {
        let (backend, inner) = self.resolve_handle(handle)?;
        backend.as_sync()?.write_at(inner, offset, data)
    }

    fn truncate(&self, handle: FileHandle, len: u64) -> VfsResult<()> {
        let (backend, inner) = self.resolve_handle(handle)?;
        backend.as_sync()?.truncate(inner, len)
    }

    fn close(&self, handle: FileHandle) -> VfsResult<()> {
        let (backend, inner) = self.take_handle(handle)?;
        backend.as_sync()?.close(inner)
    }

    fn abort(&self, handle: FileHandle) -> VfsResult<()> {
        let (backend, inner) = self.take_handle(handle)?;
        backend.as_sync()?.abort(inner)
    }

    fn is_fast_path(&self, path: &str) -> bool {
        match self.resolve_path(path) {
            Ok(Some(mounted)) => mounted.backend.is_fast_path(&mounted.inner),
            _ => true,
        }
    }

    fn is_fast_handle(&self, handle: FileHandle) -> bool {
        self.resolve_handle(handle)
            .map_or(true, |(backend, inner)| backend.is_fast_handle(inner))
    }

    fn is_fast(&self) -> bool {
        self.fast
    }

    fn stats(&self) -> Option<VfsResult<VfsStats>> {
        let mut total = VfsStats {
            used_bytes: 0,
            file_count: 0,
        };
        let mut reported = false;
        for entry in self.mounts.values() {
            let MountEntry::Sync(vfs) = entry else {
                continue;
            };
            let Some(stats) = vfs.stats() else {
                continue;
            };
            reported = true;
            let stats = match stats {
                Ok(stats) => stats,
                Err(err) => return Some(Err(err)),
            };
            total.used_bytes = match total.used_bytes.checked_add(stats.used_bytes) {
                Some(value) => value,
                None => return Some(Err(VfsError::new(Errno::ENOSPC))),
            };
            total.file_count = match total.file_count.checked_add(stats.file_count) {
                Some(value) => value,
                None => return Some(Err(VfsError::new(Errno::ENOSPC))),
            };
        }
        reported.then_some(Ok(total))
    }
}

impl AsyncVfs for MountedVfs {
    fn stat<'a>(&'a self, path: &'a str, ctx: &'a VfsContext) -> VfsFuture<'a, Metadata> {
        Box::pin(async move {
            match self.resolve_path(path)? {
                Some(path) => match path.backend {
                    MountEntry::Sync(vfs) => SyncVfsAdapter::new(vfs).stat(&path.inner, ctx).await,
                    MountEntry::Async(vfs) => vfs.stat(&path.inner, ctx).await,
                },
                None => Ok(directory_metadata()),
            }
        })
    }

    fn readdir<'a>(&'a self, path: &'a str, ctx: &'a VfsContext) -> VfsFuture<'a, Vec<DirEntry>> {
        Box::pin(async move {
            match self.resolve_path(path)? {
                Some(path) => match path.backend {
                    MountEntry::Sync(vfs) => {
                        SyncVfsAdapter::new(vfs).readdir(&path.inner, ctx).await
                    }
                    MountEntry::Async(vfs) => vfs.readdir(&path.inner, ctx).await,
                },
                None => Ok(self.root_entries()),
            }
        })
    }

    fn mkdir<'a>(&'a self, path: &'a str, ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async move {
            match self.resolve_path(path) {
                Ok(Some(path)) if path.at_mount => Err(VfsError::new(Errno::EEXIST)),
                Ok(Some(path)) => match path.backend {
                    MountEntry::Sync(vfs) => SyncVfsAdapter::new(vfs).mkdir(&path.inner, ctx).await,
                    MountEntry::Async(vfs) => vfs.mkdir(&path.inner, ctx).await,
                },
                Ok(None) => Err(VfsError::new(Errno::EACCES)),
                Err(err) if err.errno() == Errno::ENOENT => Err(VfsError::new(Errno::EACCES)),
                Err(err) => Err(err),
            }
        })
    }

    fn rename<'a>(&'a self, from: &'a str, to: &'a str, ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async move {
            let from = self
                .resolve_path(from)?
                .ok_or(VfsError::new(Errno::EBUSY))?;
            if from.at_mount {
                return Err(VfsError::new(Errno::EBUSY));
            }
            let to = self
                .resolve_path(to)
                .map_err(|err| {
                    if err.errno() == Errno::ENOENT {
                        VfsError::new(Errno::EACCES)
                    } else {
                        err
                    }
                })?
                .ok_or(VfsError::new(Errno::EBUSY))?;
            if to.at_mount {
                return Err(VfsError::new(Errno::EBUSY));
            }
            if from.mount != to.mount {
                return Err(VfsError::new(Errno::EXDEV));
            }
            match from.backend {
                MountEntry::Sync(vfs) => {
                    SyncVfsAdapter::new(vfs)
                        .rename(&from.inner, &to.inner, ctx)
                        .await
                }
                MountEntry::Async(vfs) => vfs.rename(&from.inner, &to.inner, ctx).await,
            }
        })
    }

    fn unlink<'a>(&'a self, path: &'a str, ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async move {
            match self.resolve_path(path)? {
                Some(path) if path.at_mount => Err(VfsError::new(Errno::EISDIR)),
                Some(path) => match path.backend {
                    MountEntry::Sync(vfs) => {
                        SyncVfsAdapter::new(vfs).unlink(&path.inner, ctx).await
                    }
                    MountEntry::Async(vfs) => vfs.unlink(&path.inner, ctx).await,
                },
                None => Err(VfsError::new(Errno::EISDIR)),
            }
        })
    }

    fn rmdir<'a>(&'a self, path: &'a str, ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async move {
            match self.resolve_path(path)? {
                Some(path) if path.at_mount => Err(VfsError::new(Errno::EBUSY)),
                Some(path) => match path.backend {
                    MountEntry::Sync(vfs) => SyncVfsAdapter::new(vfs).rmdir(&path.inner, ctx).await,
                    MountEntry::Async(vfs) => vfs.rmdir(&path.inner, ctx).await,
                },
                None => Err(VfsError::new(Errno::EBUSY)),
            }
        })
    }

    fn open<'a>(
        &'a self,
        path: &'a str,
        mode: OpenMode,
        ctx: &'a VfsContext,
    ) -> VfsFuture<'a, FileHandle> {
        Box::pin(async move {
            let path = self
                .resolve_path(path)?
                .ok_or(VfsError::new(Errno::EISDIR))?;
            if path.at_mount {
                return Err(VfsError::new(Errno::EISDIR));
            }
            let inner_handle = match &path.backend {
                MountEntry::Sync(vfs) => {
                    SyncVfsAdapter::new(Arc::clone(vfs))
                        .open(&path.inner, mode, ctx)
                        .await?
                }
                MountEntry::Async(vfs) => vfs.open(&path.inner, mode, ctx).await?,
            };
            Ok(self.insert_handle_entry(path.backend, inner_handle))
        })
    }

    fn read_at<'a>(
        &'a self,
        handle: FileHandle,
        offset: u64,
        buf: Vec<u8>,
        ctx: &'a VfsContext,
    ) -> VfsFuture<'a, (Vec<u8>, usize)> {
        Box::pin(async move {
            let (backend, inner) = self.resolve_handle(handle)?;
            match backend {
                MountEntry::Sync(vfs) => {
                    SyncVfsAdapter::new(vfs)
                        .read_at(inner, offset, buf, ctx)
                        .await
                }
                MountEntry::Async(vfs) => vfs.read_at(inner, offset, buf, ctx).await,
            }
        })
    }

    fn write_at<'a>(
        &'a self,
        handle: FileHandle,
        offset: u64,
        data: Vec<u8>,
        ctx: &'a VfsContext,
    ) -> VfsFuture<'a, usize> {
        Box::pin(async move {
            let (backend, inner) = self.resolve_handle(handle)?;
            match backend {
                MountEntry::Sync(vfs) => {
                    SyncVfsAdapter::new(vfs)
                        .write_at(inner, offset, data, ctx)
                        .await
                }
                MountEntry::Async(vfs) => vfs.write_at(inner, offset, data, ctx).await,
            }
        })
    }

    fn truncate<'a>(
        &'a self,
        handle: FileHandle,
        len: u64,
        ctx: &'a VfsContext,
    ) -> VfsFuture<'a, ()> {
        Box::pin(async move {
            let (backend, inner) = self.resolve_handle(handle)?;
            match backend {
                MountEntry::Sync(vfs) => SyncVfsAdapter::new(vfs).truncate(inner, len, ctx).await,
                MountEntry::Async(vfs) => vfs.truncate(inner, len, ctx).await,
            }
        })
    }

    fn close<'a>(&'a self, handle: FileHandle, ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async move {
            let (backend, inner) = self.take_handle(handle)?;
            match backend {
                MountEntry::Sync(vfs) => SyncVfsAdapter::new(vfs).close(inner, ctx).await,
                MountEntry::Async(vfs) => vfs.close(inner, ctx).await,
            }
        })
    }

    fn abort<'a>(&'a self, handle: FileHandle, ctx: &'a VfsContext) -> VfsFuture<'a, ()> {
        Box::pin(async move {
            let (backend, inner) = self.take_handle(handle)?;
            match backend {
                MountEntry::Sync(vfs) => SyncVfsAdapter::new(vfs).abort(inner, ctx).await,
                MountEntry::Async(vfs) => vfs.abort(inner, ctx).await,
            }
        })
    }

    fn stats<'a>(&'a self, ctx: &'a VfsContext) -> Option<VfsFuture<'a, VfsStats>> {
        if self.mounts.is_empty() {
            return None;
        }
        Some(Box::pin(async move {
            self.stats_async(ctx)
                .await
                .unwrap_or(Err(VfsError::new(Errno::EINVAL)))
        }))
    }
}

/// Validates a single-component mount name used immediately beneath `/`.
pub fn validate_mount_name(name: &str) -> VfsResult<()> {
    if name.is_empty()
        || matches!(name, "." | ".." | "bin")
        || name.contains('/')
        || name.contains('\0')
    {
        return Err(VfsError::new(Errno::EINVAL));
    }
    Ok(())
}

const fn directory_metadata() -> Metadata {
    Metadata {
        file_type: FileType::Directory,
        len: 0,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::{MountedVfs, validate_mount_name};
    use crate::vfs::{Errno, InMemoryVfs, OpenMode, Vfs, VfsQuota};

    fn mounted(entries: &[(&str, Arc<InMemoryVfs>)]) -> MountedVfs {
        let mounts = entries
            .iter()
            .map(|(name, vfs)| ((*name).to_owned(), Arc::clone(vfs) as Arc<dyn Vfs>))
            .collect::<BTreeMap<_, _>>();
        MountedVfs::new(mounts).expect("valid mount table")
    }

    #[test]
    fn root_and_mount_paths_are_synthesized_and_routed() {
        let workspace = Arc::new(InMemoryVfs::default());
        workspace.mkdir("/src").expect("seed backend directory");
        let input = Arc::new(InMemoryVfs::default());
        let vfs = mounted(&[
            ("workspace", Arc::clone(&workspace)),
            ("input", Arc::clone(&input)),
        ]);

        assert!(vfs.stat("/").expect("stat virtual root").is_dir());
        assert!(vfs.stat("/workspace").expect("stat mount root").is_dir());
        assert!(
            vfs.stat("/workspace/src")
                .expect("stat mounted path")
                .is_dir()
        );
        let names = vfs
            .readdir("/")
            .expect("list virtual root")
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>();
        assert_eq!(names, ["input", "workspace"]);
        assert_eq!(
            vfs.readdir("/workspace").expect("list mount root")[0].name,
            "src"
        );
        assert_eq!(
            vfs.stat("/missing").expect_err("unknown mount").errno(),
            Errno::ENOENT
        );
    }

    #[test]
    fn handles_are_unique_and_route_to_the_opening_mount() {
        let left = Arc::new(InMemoryVfs::default());
        let right = Arc::new(InMemoryVfs::default());
        let vfs = mounted(&[("left", left), ("right", right)]);

        let left_handle = vfs
            .open("/left/file", OpenMode::read_write().create_new())
            .expect("open left file");
        let right_handle = vfs
            .open("/right/file", OpenMode::read_write().create_new())
            .expect("open right file");
        assert_ne!(left_handle, right_handle);
        vfs.write_at(left_handle, 0, b"left").expect("write left");
        vfs.write_at(right_handle, 0, b"right")
            .expect("write right");

        let mut buf = [0; 5];
        assert_eq!(vfs.read_at(left_handle, 0, &mut buf).expect("read left"), 4);
        assert_eq!(&buf[..4], b"left");
        assert_eq!(
            vfs.read_at(right_handle, 0, &mut buf).expect("read right"),
            5
        );
        assert_eq!(&buf, b"right");
        vfs.close(left_handle).expect("close left");
        vfs.close(right_handle).expect("close right");
    }

    #[test]
    fn mount_points_are_immutable_and_cross_mount_rename_is_exdev() {
        let shared = Arc::new(InMemoryVfs::default());
        let vfs = mounted(&[("one", Arc::clone(&shared)), ("two", Arc::clone(&shared))]);
        let handle = vfs
            .open("/one/file", OpenMode::write_only().create_new())
            .expect("create mounted file");
        vfs.close(handle).expect("close file");

        assert_eq!(
            vfs.mkdir("/one").expect_err("mount exists").errno(),
            Errno::EEXIST
        );
        assert_eq!(
            vfs.rmdir("/one").expect_err("mount is busy").errno(),
            Errno::EBUSY
        );
        assert_eq!(
            vfs.rename("/one/file", "/two/file")
                .expect_err("cross-mount rename")
                .errno(),
            Errno::EXDEV
        );
        assert_eq!(
            vfs.mkdir("relative")
                .expect_err("relative path is invalid")
                .errno(),
            Errno::EINVAL
        );
        assert_eq!(
            vfs.rename("/one/file", "relative")
                .expect_err("relative destination is invalid")
                .errno(),
            Errno::EINVAL
        );
    }

    #[test]
    fn aggregate_stats_include_reporting_mounts() {
        let left = Arc::new(InMemoryVfs::new(VfsQuota::unlimited()));
        let right = Arc::new(InMemoryVfs::new(VfsQuota::unlimited()));
        left.mkdir("/dir").expect("seed left");
        right.mkdir("/dir").expect("seed right");
        let vfs = mounted(&[("left", left), ("right", right)]);
        let stats = vfs
            .stats()
            .expect("stats supported")
            .expect("stats succeed");
        assert_eq!(stats.file_count, 2);
        assert_eq!(stats.used_bytes, 0);
    }

    #[test]
    fn mount_names_are_single_non_reserved_components() {
        for invalid in ["", ".", "..", "bin", "a/b", "nul\0name"] {
            assert_eq!(
                validate_mount_name(invalid)
                    .expect_err("invalid mount name")
                    .errno(),
                Errno::EINVAL
            );
        }
        validate_mount_name("workspace").expect("ordinary name");
    }
}
