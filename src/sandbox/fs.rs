//! Async filesystem facade exposed to sandbox commands.

use super::pools::Pools;
use super::{HostContext, Limits, control::ExecutionControl};
use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, ReadBuf};
use tokio::task;

use super::command::BoxAsyncRead;
use crate::vfs::{
    DirEntry, Errno, FileHandle, FileType, Metadata, MountEntry, MountedVfs, OpenMode, VfsError,
    VfsResult,
};

pub(crate) const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Filesystem handle scoped to a sandbox command's current directory.
#[derive(Clone)]
pub struct Fs {
    vfs: Arc<MountedVfs>,
    bin_commands: Arc<BTreeSet<String>>,
    cwd: String,
    limits: Limits,
    handles: Arc<HandleRegistry>,
}

impl Fs {
    /// Builds the sandbox's host facade: configured limits, no execution deadline.
    pub(crate) fn new(
        vfs: Arc<MountedVfs>,
        bin_commands: Arc<BTreeSet<String>>,
        cwd: String,
        limits: Limits,
        pools: Arc<Pools>,
    ) -> Self {
        Self::build(vfs, bin_commands, cwd, limits, pools, None)
    }

    /// Builds a command's filesystem, taking its limits from the execution it
    /// belongs to so the two can never disagree.
    pub(crate) fn scoped(
        vfs: Arc<MountedVfs>,
        bin_commands: Arc<BTreeSet<String>>,
        cwd: String,
        control: Arc<ExecutionControl>,
        pools: Arc<Pools>,
    ) -> Self {
        let limits = control.limits;
        Self::build(vfs, bin_commands, cwd, limits, pools, Some(control))
    }

    fn build(
        vfs: Arc<MountedVfs>,
        bin_commands: Arc<BTreeSet<String>>,
        cwd: String,
        limits: Limits,
        pools: Arc<Pools>,
        control: Option<Arc<ExecutionControl>>,
    ) -> Self {
        let handles = Arc::new(HandleRegistry {
            vfs: Arc::clone(&vfs),
            files: Mutex::new(BTreeSet::new()),
            pools,
            control,
            runtime: Mutex::new(tokio::runtime::Handle::try_current().ok()),
        });
        if let Some(control) = &handles.control {
            control.register(&handles);
        }
        Self {
            vfs,
            bin_commands,
            cwd,
            limits,
            handles,
        }
    }

    pub(crate) fn with_cwd(&self, cwd: String) -> Self {
        Self {
            cwd,
            ..self.clone()
        }
    }

    /// Maximum buffer accepted by one raw read/write operation. Stream chunks
    /// retain a 64 KiB allowance even when the whole-file input limit is lower.
    pub fn max_io_bytes(&self) -> usize {
        self.limits().host_input_bytes.max(STREAM_CHUNK_BYTES)
    }

    /// Shared pools this filesystem and its sandbox draw their resources from.
    pub(crate) fn pools(&self) -> &Arc<Pools> {
        &self.handles.pools
    }

    /// Cooperative cancellation and deadline for trusted work in this execution.
    /// Host filesystem calls outside an exec return a context with no deadline.
    pub fn host_context(&self) -> HostContext {
        self.handles
            .control
            .as_ref()
            .map_or_else(HostContext::unscoped, |control| control.host_context())
    }

    /// Whether this execution has ended or exhausted its wall-clock budget.
    pub fn is_cancelled(&self) -> bool {
        self.handles
            .control
            .as_ref()
            .is_some_and(|c| c.is_cancelled())
    }

    /// Remaining execution budget, or none for the sandbox's host filesystem facade.
    pub fn remaining_wall_time(&self) -> Option<Duration> {
        self.handles.control.as_ref().map(|c| c.remaining())
    }

    /// Yields cooperatively and checks execution cancellation.
    pub async fn checkpoint(&self) -> VfsResult<()> {
        tokio::task::yield_now().await;
        self.check()
    }

    fn limits(&self) -> Limits {
        self.limits
    }
    fn check(&self) -> VfsResult<()> {
        self.handles.control.as_ref().map_or(Ok(()), |c| c.check())
    }
    fn check_path(&self, path: &str) -> VfsResult<()> {
        self.check()?;
        if path.contains('\0')
            || path.split('/').filter(|p| !p.is_empty()).count()
                > self.limits().max_path_depth.min(256)
        {
            return Err(VfsError::new(Errno::EINVAL));
        }
        Ok(())
    }

    /// Returns metadata for a path resolved relative to the current directory.
    pub async fn stat(&self, path: &str) -> VfsResult<Metadata> {
        let path = self.resolve(path);
        self.check_path(&path)?;
        if let Some(metadata) = self.bin_stat(&path) {
            return metadata;
        }
        let Some(resolved) = self.vfs.resolve_path(&path)? else {
            return Ok(Metadata {
                file_type: FileType::Directory,
                len: 0,
            });
        };
        match resolved.backend {
            MountEntry::Sync(vfs) => {
                let inner = resolved.inner;
                if vfs.is_fast_path(&inner) {
                    return vfs.stat(&inner);
                }
                self.run_blocking(false, move || vfs.stat(&inner)).await
            }
            MountEntry::Async(vfs) => vfs.stat(&resolved.inner, &self.host_context()).await,
        }
    }

    /// Reads directory entries for a path resolved relative to the current directory.
    pub async fn readdir(&self, path: &str) -> VfsResult<Vec<DirEntry>> {
        let path = self.resolve(path);
        self.check_path(&path)?;
        if path == "/" {
            let mut entries = self.vfs.root_entries();
            entries.push(DirEntry {
                name: "bin".to_owned(),
                metadata: Metadata {
                    file_type: FileType::Directory,
                    len: 0,
                },
            });
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            return Ok(entries);
        }
        if path == "/bin" {
            return Ok(self
                .bin_commands
                .iter()
                .map(|name| DirEntry {
                    name: name.clone(),
                    metadata: Metadata {
                        file_type: FileType::File,
                        len: 0,
                    },
                })
                .collect());
        }
        if path.starts_with("/bin/") {
            return Err(VfsError::new(Errno::ENOTDIR));
        }
        let Some(resolved) = self.vfs.resolve_path(&path)? else {
            return Ok(self.vfs.root_entries());
        };
        match resolved.backend {
            MountEntry::Sync(vfs) => {
                let inner = resolved.inner;
                if vfs.is_fast_path(&inner) {
                    return vfs.readdir(&inner);
                }
                self.run_blocking(false, move || vfs.readdir(&inner)).await
            }
            MountEntry::Async(vfs) => vfs.readdir(&resolved.inner, &self.host_context()).await,
        }
    }

    /// Creates a directory.
    pub async fn mkdir(&self, path: &str) -> VfsResult<()> {
        let path = self.resolve(path);
        self.check_path(&path)?;
        if is_bin_path(&path) {
            return Err(VfsError::new(Errno::EACCES));
        }
        let resolved = match self.vfs.resolve_path(&path) {
            Ok(Some(resolved)) if resolved.at_mount => return Err(VfsError::new(Errno::EEXIST)),
            Ok(Some(resolved)) => resolved,
            Ok(None) => return Err(VfsError::new(Errno::EACCES)),
            Err(err) if err.errno() == Errno::ENOENT => return Err(VfsError::new(Errno::EACCES)),
            Err(err) => return Err(err),
        };
        match resolved.backend {
            MountEntry::Sync(vfs) => {
                let inner = resolved.inner;
                if vfs.is_fast_path(&inner) {
                    return vfs.mkdir(&inner);
                }
                self.run_blocking(false, move || vfs.mkdir(&inner)).await
            }
            MountEntry::Async(vfs) => vfs.mkdir(&resolved.inner, &self.host_context()).await,
        }
    }

    /// Renames a file or directory.
    pub async fn rename(&self, from: &str, to: &str) -> VfsResult<()> {
        let from = self.resolve(from);
        let to = self.resolve(to);
        if is_bin_path(&from) || is_bin_path(&to) {
            return Err(VfsError::new(Errno::EACCES));
        }
        self.check_path(&from)?;
        self.check_path(&to)?;
        let from = self
            .vfs
            .resolve_path(&from)?
            .ok_or(VfsError::new(Errno::EBUSY))?;
        if from.at_mount {
            return Err(VfsError::new(Errno::EBUSY));
        }
        let to = self
            .vfs
            .resolve_path(&to)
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
                let from_inner = from.inner;
                let to_inner = to.inner;
                if vfs.is_fast_path(&from_inner) && vfs.is_fast_path(&to_inner) {
                    return vfs.rename(&from_inner, &to_inner);
                }
                self.run_blocking(false, move || vfs.rename(&from_inner, &to_inner))
                    .await
            }
            MountEntry::Async(vfs) => {
                vfs.rename(&from.inner, &to.inner, &self.host_context())
                    .await
            }
        }
    }

    /// Removes a file.
    pub async fn unlink(&self, path: &str) -> VfsResult<()> {
        let path = self.resolve(path);
        self.check_path(&path)?;
        if is_bin_path(&path) {
            return Err(VfsError::new(Errno::EACCES));
        }
        let resolved = match self.vfs.resolve_path(&path)? {
            Some(resolved) if resolved.at_mount => return Err(VfsError::new(Errno::EISDIR)),
            Some(resolved) => resolved,
            None => return Err(VfsError::new(Errno::EISDIR)),
        };
        match resolved.backend {
            MountEntry::Sync(vfs) => {
                let inner = resolved.inner;
                if vfs.is_fast_path(&inner) {
                    return vfs.unlink(&inner);
                }
                self.run_blocking(false, move || vfs.unlink(&inner)).await
            }
            MountEntry::Async(vfs) => vfs.unlink(&resolved.inner, &self.host_context()).await,
        }
    }

    /// Removes an empty directory.
    pub async fn rmdir(&self, path: &str) -> VfsResult<()> {
        let path = self.resolve(path);
        self.check_path(&path)?;
        if is_bin_path(&path) {
            return Err(VfsError::new(Errno::EACCES));
        }
        let resolved = match self.vfs.resolve_path(&path)? {
            Some(resolved) if resolved.at_mount => return Err(VfsError::new(Errno::EBUSY)),
            Some(resolved) => resolved,
            None => return Err(VfsError::new(Errno::EBUSY)),
        };
        match resolved.backend {
            MountEntry::Sync(vfs) => {
                let inner = resolved.inner;
                if vfs.is_fast_path(&inner) {
                    return vfs.rmdir(&inner);
                }
                self.run_blocking(false, move || vfs.rmdir(&inner)).await
            }
            MountEntry::Async(vfs) => vfs.rmdir(&resolved.inner, &self.host_context()).await,
        }
    }

    /// Reads a whole file, bounded by `Limits::host_input_bytes`.
    pub async fn read_file(&self, path: &str) -> VfsResult<Vec<u8>> {
        self.read_file_bounded(path, self.limits().host_input_bytes)
            .await
    }

    /// Reads at most `limit` bytes, rejecting larger files with `EFBIG`.
    pub async fn read_file_bounded(&self, path: &str, limit: usize) -> VfsResult<Vec<u8>> {
        let path = self.resolve(path);
        self.check_path(&path)?;
        if path == "/bin" {
            return Err(VfsError::new(Errno::EISDIR));
        }
        if let Some(name) = path.strip_prefix("/bin/") {
            return if self.bin_commands.contains(name) {
                Ok(Vec::new())
            } else {
                Err(VfsError::new(Errno::ENOENT))
            };
        }
        let limit = limit.min(self.limits().host_input_bytes);
        let handle = self.open(&path, OpenMode::read_only()).await?;
        let _owned = OpenHandoff {
            registry: Arc::clone(&self.handles),
            handle: Some(handle),
        };
        let result = async {
            let mut out = Vec::new();
            let mut chunk = vec![0_u8; STREAM_CHUNK_BYTES.min(limit.saturating_add(1))];
            loop {
                self.checkpoint().await?;
                let want =
                    STREAM_CHUNK_BYTES.min(limit.saturating_sub(out.len()).saturating_add(1));
                chunk.resize(want, 0);
                let (buf, n) = self.read_at(handle, out.len() as u64, chunk).await?;
                if n == 0 {
                    return Ok(out);
                }
                if n > limit.saturating_sub(out.len()) {
                    return Err(VfsError::new(Errno::EFBIG));
                }
                out.extend_from_slice(&buf[..n]);
                chunk = buf;
            }
        }
        .await;
        let close = self.close(handle).await;
        match (result, close) {
            (Ok(data), Ok(())) => Ok(data),
            (Err(err), _) | (_, Err(err)) => Err(err),
        }
    }

    pub(crate) async fn stream_reader(&self, path: &str) -> VfsResult<BoxAsyncRead> {
        let handle = self.open(path, OpenMode::read_only()).await?;
        Ok(self.stream_reader_from_handle(handle))
    }

    /// Writes a whole file, appending when `append` is true.
    /// Inputs above `Limits::host_input_bytes` fail before opening the file.
    pub async fn write_file(&self, path: &str, data: &[u8], append: bool) -> VfsResult<()> {
        if data.len() > self.limits().host_input_bytes {
            return Err(VfsError::new(Errno::EFBIG));
        }
        let mode = if append {
            OpenMode::write_only().create().append()
        } else {
            OpenMode::write_only().create().truncate()
        };
        let handle = self.open(path, mode).await?;
        let _owned = OpenHandoff {
            registry: Arc::clone(&self.handles),
            handle: Some(handle),
        };
        let result = async {
            let mut written = 0;
            while written < data.len() {
                self.checkpoint().await?;
                let end = data.len().min(written.saturating_add(STREAM_CHUNK_BYTES));
                let n = self
                    .write_at(handle, written as u64, data[written..end].to_vec())
                    .await?;
                if n == 0 {
                    return Err(VfsError::new(Errno::ENOSPC));
                }
                written += n;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = self.abort(handle).await;
            return result;
        }
        self.close(handle).await
    }

    /// Creates a file if needed or updates its metadata when supported.
    pub async fn touch(&self, path: &str) -> VfsResult<()> {
        let handle = self.open(path, OpenMode::write_only().create()).await?;
        let _owned = OpenHandoff {
            registry: Arc::clone(&self.handles),
            handle: Some(handle),
        };
        self.close(handle).await
    }

    /// Opens a VFS file handle for a path.
    pub async fn open(&self, path: &str, mode: OpenMode) -> VfsResult<FileHandle> {
        let path = self.resolve(path);
        self.check_path(&path)?;
        if is_bin_path(&path) {
            return Err(if path == "/bin" {
                VfsError::new(Errno::EISDIR)
            } else if !mode.write && !self.bin_commands.contains(path.trim_start_matches("/bin/")) {
                VfsError::new(Errno::ENOENT)
            } else {
                VfsError::new(Errno::EACCES)
            });
        }
        let resolved = self
            .vfs
            .resolve_path(&path)?
            .ok_or(VfsError::new(Errno::EISDIR))?;
        if resolved.at_mount {
            return Err(VfsError::new(Errno::EISDIR));
        }
        let registry = Arc::clone(&self.handles);
        registry.record_runtime();
        match resolved.backend {
            MountEntry::Sync(vfs) => {
                let inner = resolved.inner;
                let fast = vfs.is_fast_path(&inner);
                let mounted = Arc::clone(&self.vfs);
                let open_sync = move || {
                    registry.reserve()?;
                    let inner_handle = match vfs.open(&inner, mode) {
                        Ok(handle) => handle,
                        Err(err) => {
                            registry.release();
                            return Err(err);
                        }
                    };
                    let handle = mounted
                        .insert_handle_entry(MountEntry::Sync(Arc::clone(&vfs)), inner_handle);
                    registry
                        .files
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(handle);
                    if registry.control.as_ref().is_some_and(|c| c.is_cancelled()) {
                        registry.remove(handle)?;
                        let _ = mounted.take_handle(handle);
                        let _release = FileAdmission(&registry);
                        let _ = vfs.abort(inner_handle);
                        return Err(VfsError::new(Errno::EIO));
                    }
                    Ok(OpenHandoff {
                        registry,
                        handle: Some(handle),
                    })
                };
                let mut handoff = if fast {
                    open_sync()?
                } else {
                    self.run_blocking(false, open_sync).await?
                };
                Ok(handoff.handle.take().expect("open handle delivered once"))
            }
            MountEntry::Async(vfs) => {
                registry.reserve()?;
                let mut reservation = ReservationGuard {
                    registry: Arc::clone(&registry),
                    active: true,
                };
                let ctx = self.host_context();
                let inner_handle = vfs.open(&resolved.inner, mode, &ctx).await?;
                let handle = self
                    .vfs
                    .insert_handle_entry(MountEntry::Async(Arc::clone(&vfs)), inner_handle);
                registry
                    .files
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(handle);
                reservation.active = false;
                if registry.control.as_ref().is_some_and(|c| c.is_cancelled()) {
                    let _ = registry.remove(handle);
                    let _ = self.vfs.take_handle(handle);
                    let _release = FileAdmission(&registry);
                    let _ = vfs.abort(inner_handle, &HostContext::unscoped()).await;
                    return Err(VfsError::new(Errno::EIO));
                }
                Ok(handle)
            }
        }
    }

    /// Reads from a file handle at `offset`.
    pub async fn read_at(
        &self,
        handle: FileHandle,
        offset: u64,
        mut buf: Vec<u8>,
    ) -> VfsResult<(Vec<u8>, usize)> {
        self.check()?;
        if buf.len() > self.max_io_bytes() {
            return Err(VfsError::new(Errno::EFBIG));
        }
        let (backend, inner) = self.vfs.resolve_handle(handle)?;
        match backend {
            MountEntry::Sync(vfs) => {
                let fast = vfs.is_fast_handle(inner);
                let op = move || {
                    let n = vfs.read_at(inner, offset, &mut buf)?;
                    if n > buf.len() {
                        return Err(VfsError::new(Errno::EIO));
                    }
                    Ok((buf, n))
                };
                if fast {
                    op()
                } else {
                    self.run_blocking(false, op).await
                }
            }
            MountEntry::Async(vfs) => {
                let cap = buf.len();
                let (buf, n) = vfs
                    .read_at(inner, offset, buf, &self.host_context())
                    .await?;
                if n > cap || n > buf.len() {
                    return Err(VfsError::new(Errno::EIO));
                }
                Ok((buf, n))
            }
        }
    }

    /// Fast inline read for fast sync handles; returns `None` if async/blocking
    /// dispatch is required.
    pub(crate) fn try_read_at_fast(
        &self,
        handle: FileHandle,
        offset: u64,
        buf: &mut [u8],
    ) -> Option<VfsResult<usize>> {
        if let Err(err) = self.check() {
            return Some(Err(err));
        }
        if buf.len() > self.max_io_bytes() {
            return Some(Err(VfsError::new(Errno::EFBIG)));
        }
        let (backend, inner) = match self.vfs.resolve_handle(handle) {
            Ok(resolved) => resolved,
            Err(err) => return Some(Err(err)),
        };
        match backend {
            MountEntry::Sync(vfs) if vfs.is_fast_handle(inner) => {
                Some(vfs.read_at(inner, offset, buf).and_then(|n| {
                    if n > buf.len() {
                        Err(VfsError::new(Errno::EIO))
                    } else {
                        Ok(n)
                    }
                }))
            }
            _ => None,
        }
    }

    /// Fast inline write for fast sync handles; writes all bytes of `data`
    /// without cloning or spawning. Returns `None` if async/blocking dispatch
    /// is required.
    pub(crate) fn try_write_all_at_fast(
        &self,
        handle: FileHandle,
        mut offset: u64,
        data: &[u8],
    ) -> Option<VfsResult<usize>> {
        if let Err(err) = self.check() {
            return Some(Err(err));
        }
        if data.len() > self.max_io_bytes() {
            return Some(Err(VfsError::new(Errno::EFBIG)));
        }
        let (backend, inner) = match self.vfs.resolve_handle(handle) {
            Ok(resolved) => resolved,
            Err(err) => return Some(Err(err)),
        };
        match backend {
            MountEntry::Sync(vfs) if vfs.is_fast_handle(inner) => {
                let mut written = 0;
                while written < data.len() {
                    match vfs.write_at(inner, offset, &data[written..]) {
                        Ok(0) => return Some(Err(VfsError::new(Errno::ENOSPC))),
                        Ok(n) if n > data.len() - written => {
                            return Some(Err(VfsError::new(Errno::EIO)));
                        }
                        Ok(n) => {
                            written += n;
                            offset = offset.saturating_add(n as u64);
                        }
                        Err(err) => return Some(Err(err)),
                    }
                }
                Some(Ok(written))
            }
            _ => None,
        }
    }

    /// Writes all bytes of `data` at `offset` without copying `data` a second
    /// time for sync backends.
    pub(crate) async fn write_all_at(
        &self,
        handle: FileHandle,
        mut offset: u64,
        data: Vec<u8>,
    ) -> VfsResult<usize> {
        self.check()?;
        if data.len() > self.max_io_bytes() {
            return Err(VfsError::new(Errno::EFBIG));
        }
        let (backend, inner) = self.vfs.resolve_handle(handle)?;
        let total = data.len();
        match backend {
            MountEntry::Sync(vfs) => {
                let fast = vfs.is_fast_handle(inner);
                let mut op = move || {
                    let mut written = 0;
                    while written < data.len() {
                        let n = vfs.write_at(inner, offset, &data[written..])?;
                        if n == 0 {
                            return Err(VfsError::new(Errno::ENOSPC));
                        }
                        if n > data.len() - written {
                            return Err(VfsError::new(Errno::EIO));
                        }
                        written += n;
                        offset = offset.saturating_add(n as u64);
                    }
                    Ok(written)
                };
                if fast {
                    op()
                } else {
                    self.run_blocking(false, op).await
                }
            }
            MountEntry::Async(vfs) => {
                let n = vfs
                    .write_at(inner, offset, data, &self.host_context())
                    .await?;
                if n == 0 && total > 0 {
                    return Err(VfsError::new(Errno::ENOSPC));
                }
                if n != total {
                    return Err(VfsError::new(Errno::EIO));
                }
                Ok(n)
            }
        }
    }

    /// Fast inline close for fast sync handles; returns `None` if async/blocking
    /// close is required.
    pub(crate) fn try_close_fast(&self, handle: FileHandle) -> Option<VfsResult<()>> {
        let (backend, inner) = match self.vfs.resolve_handle(handle) {
            Ok(resolved) => resolved,
            Err(err) => return Some(Err(err)),
        };
        match backend {
            MountEntry::Sync(vfs) if vfs.is_fast_handle(inner) => {
                if let Err(err) = self.handles.remove(handle) {
                    return Some(Err(err));
                }
                let _ = self.vfs.take_handle(handle);
                let _release = FileAdmission(&self.handles);
                let cancelled = self
                    .handles
                    .control
                    .as_ref()
                    .is_some_and(|c| c.is_cancelled());
                Some(if cancelled {
                    vfs.abort(inner)
                } else {
                    vfs.close(inner)
                })
            }
            _ => None,
        }
    }

    /// Writes to a file handle at `offset`.
    pub async fn write_at(
        &self,
        handle: FileHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> VfsResult<usize> {
        self.check()?;
        if data.len() > self.max_io_bytes() {
            return Err(VfsError::new(Errno::EFBIG));
        }
        let (backend, inner) = self.vfs.resolve_handle(handle)?;
        match backend {
            MountEntry::Sync(vfs) => {
                let fast = vfs.is_fast_handle(inner);
                let op = move || {
                    let n = vfs.write_at(inner, offset, &data)?;
                    if n > data.len() {
                        return Err(VfsError::new(Errno::EIO));
                    }
                    Ok(n)
                };
                if fast {
                    op()
                } else {
                    self.run_blocking(false, op).await
                }
            }
            MountEntry::Async(vfs) => {
                let len = data.len();
                let n = vfs
                    .write_at(inner, offset, data, &self.host_context())
                    .await?;
                if n > len {
                    return Err(VfsError::new(Errno::EIO));
                }
                Ok(n)
            }
        }
    }

    /// Changes a file handle's length.
    pub async fn truncate(&self, handle: FileHandle, len: u64) -> VfsResult<()> {
        self.check()?;
        let (backend, inner) = self.vfs.resolve_handle(handle)?;
        match backend {
            MountEntry::Sync(vfs) => {
                if vfs.is_fast_handle(inner) {
                    return vfs.truncate(inner, len);
                }
                self.run_blocking(false, move || vfs.truncate(inner, len))
                    .await
            }
            MountEntry::Async(vfs) => vfs.truncate(inner, len, &self.host_context()).await,
        }
    }

    /// Closes a file handle.
    pub async fn close(&self, handle: FileHandle) -> VfsResult<()> {
        self.finish(handle, false).await
    }

    /// Releases a handle, discarding staged writes when the backend supports it.
    pub async fn abort(&self, handle: FileHandle) -> VfsResult<()> {
        self.finish(handle, true).await
    }

    async fn finish(&self, handle: FileHandle, abort: bool) -> VfsResult<()> {
        let registry = Arc::clone(&self.handles);
        let (backend, inner) = self.vfs.resolve_handle(handle)?;
        match backend {
            MountEntry::Sync(vfs) => {
                let fast = vfs.is_fast_handle(inner);
                let mounted = Arc::clone(&self.vfs);
                let finish_sync = move || {
                    registry.remove(handle)?;
                    let _ = mounted.take_handle(handle);
                    let _release = FileAdmission(&registry);
                    if abort || registry.control.as_ref().is_some_and(|c| c.is_cancelled()) {
                        vfs.abort(inner)
                    } else {
                        vfs.close(inner)
                    }
                };
                if fast {
                    finish_sync()
                } else {
                    self.run_blocking(true, finish_sync).await
                }
            }
            MountEntry::Async(vfs) => {
                registry.remove(handle)?;
                let _ = self.vfs.take_handle(handle);
                let _release = FileAdmission(&registry);
                if abort || registry.control.as_ref().is_some_and(|c| c.is_cancelled()) {
                    vfs.abort(inner, &HostContext::unscoped()).await
                } else {
                    vfs.close(inner, &self.host_context()).await
                }
            }
        }
    }

    pub(crate) fn stream_reader_from_handle(&self, handle: FileHandle) -> BoxAsyncRead {
        Box::pin(FsStreamReader::new(self.clone(), handle))
    }

    pub(crate) fn execution_control(&self) -> Option<Arc<ExecutionControl>> {
        self.handles.control.clone()
    }

    #[cfg(feature = "js")]
    pub(crate) fn record_peak_wasm_memory(&self, bytes: usize) {
        if let Some(control) = &self.handles.control {
            control.record_peak_wasm_memory(bytes);
        }
    }

    async fn run_blocking<R, F>(&self, cleanup: bool, op: F) -> VfsResult<R>
    where
        R: Send + 'static,
        F: FnOnce() -> VfsResult<R> + Send + 'static,
    {
        if !cleanup {
            self.check()?;
        }
        let permit = self
            .handles
            .pools
            .blocking_vfs_workers()
            .acquire_owned()
            .await
            .map_err(|_| VfsError::new(Errno::EIO))?;
        let control = self.handles.control.clone();
        task::spawn_blocking(move || {
            let _permit = permit;
            if !cleanup && let Some(control) = &control {
                control.check()?;
            }
            op()
        })
        .await
        .unwrap_or_else(|_| Err(VfsError::new(Errno::EIO)))
    }

    fn bin_stat(&self, path: &str) -> Option<VfsResult<Metadata>> {
        if path == "/bin" {
            return Some(Ok(Metadata {
                file_type: FileType::Directory,
                len: 0,
            }));
        }

        let name = path.strip_prefix("/bin/")?;
        Some(if !name.contains('/') && self.bin_commands.contains(name) {
            Ok(Metadata {
                file_type: FileType::File,
                len: 0,
            })
        } else {
            Err(VfsError::new(Errno::ENOENT))
        })
    }

    pub(crate) fn resolve(&self, path: &str) -> String {
        normalize_absolute(if path.starts_with('/') {
            path.to_owned()
        } else if self.cwd == "/" {
            format!("/{path}")
        } else {
            format!("{}/{path}", self.cwd)
        })
    }
}

// The shared handle ceiling also bounds pending fallback cleanup. Cleanup runs
// on the pool's own threads, works without a Tokio runtime, and retains
// admission until the backend actually releases the handle.
pub(crate) struct HandleRegistry {
    vfs: Arc<MountedVfs>,
    files: Mutex<BTreeSet<FileHandle>>,
    pools: Arc<Pools>,
    control: Option<Arc<ExecutionControl>>,
    runtime: Mutex<Option<tokio::runtime::Handle>>,
}
impl HandleRegistry {
    fn record_runtime(&self) {
        let mut slot = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = tokio::runtime::Handle::try_current().ok();
        }
    }
    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        tokio::runtime::Handle::try_current().ok().or_else(|| {
            self.runtime
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        })
    }
    pub(crate) fn abandon_all(&self) {
        let files = std::mem::take(&mut *self.files.lock().unwrap_or_else(|e| e.into_inner()));
        let runtime = self.runtime_handle();
        for handle in files {
            cleanup_handle(
                Arc::clone(&self.vfs),
                handle,
                Arc::clone(&self.pools),
                self.control.clone(),
                runtime.clone(),
            );
        }
    }
    fn reserve(&self) -> VfsResult<()> {
        if !self.pools.acquire_file() {
            return Err(VfsError::new(Errno::ENOSPC));
        }
        if let Some(control) = &self.control
            && let Err(err) = control.acquire_file()
        {
            self.pools.release_file();
            return Err(err);
        }
        Ok(())
    }
    fn release(&self) {
        self.pools.release_file();
        if let Some(control) = &self.control {
            control.release_file();
        }
    }
    fn remove(&self, handle: FileHandle) -> VfsResult<()> {
        if !self
            .files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle)
        {
            return Err(VfsError::new(Errno::EBADF));
        }
        Ok(())
    }
    fn abandon(&self, handle: FileHandle) {
        if self
            .files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle)
        {
            cleanup_handle(
                Arc::clone(&self.vfs),
                handle,
                Arc::clone(&self.pools),
                self.control.clone(),
                self.runtime_handle(),
            );
        }
    }
}
impl Drop for HandleRegistry {
    fn drop(&mut self) {
        let runtime = self.runtime_handle();
        for handle in std::mem::take(self.files.get_mut().unwrap_or_else(|e| e.into_inner())) {
            cleanup_handle(
                Arc::clone(&self.vfs),
                handle,
                Arc::clone(&self.pools),
                self.control.clone(),
                runtime.clone(),
            );
        }
    }
}
struct ReservationGuard {
    registry: Arc<HandleRegistry>,
    active: bool,
}
impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if self.active {
            self.registry.release();
        }
    }
}
// Owns a newly opened result across the blocking-worker/async handoff. If the
// awaiting future disappears, dropping its unobserved result closes the file.
struct OpenHandoff {
    registry: Arc<HandleRegistry>,
    handle: Option<FileHandle>,
}
impl Drop for OpenHandoff {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.registry.abandon(handle);
        }
    }
}
struct FileAdmission<'a>(&'a HandleRegistry);
impl Drop for FileAdmission<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}
fn cleanup_handle(
    vfs: Arc<MountedVfs>,
    handle: FileHandle,
    pools: Arc<Pools>,
    control: Option<Arc<ExecutionControl>>,
    runtime: Option<tokio::runtime::Handle>,
) {
    let release_admission = move |pools: &Arc<Pools>, control: &Option<Arc<ExecutionControl>>| {
        pools.release_file();
        if let Some(control) = control {
            control.release_file();
        }
    };
    let Ok((backend, inner)) = vfs.take_handle(handle) else {
        release_admission(&pools, &control);
        return;
    };
    match backend {
        MountEntry::Sync(sync_vfs) => {
            let fast = sync_vfs.is_fast_handle(inner);
            let spawner = Arc::clone(&pools);
            let release = move || {
                let _ = sync_vfs.abort(inner);
                pools.release_file();
                if let Some(control) = control {
                    control.release_file();
                }
            };
            if fast {
                release();
                return;
            }
            spawner.spawn_cleanup(Box::new(release));
        }
        MountEntry::Async(async_vfs) => {
            if let Some(rt) = runtime {
                rt.spawn(async move {
                    let _ = async_vfs.abort(inner, &HostContext::unscoped()).await;
                    pools.release_file();
                    if let Some(control) = control {
                        control.release_file();
                    }
                });
            } else {
                release_admission(&pools, &control);
            }
        }
    }
}

type ReadAtFuture = Pin<Box<dyn Future<Output = VfsResult<(Vec<u8>, usize)>> + Send>>;
type CloseFuture = Pin<Box<dyn Future<Output = VfsResult<()>> + Send>>;

enum ReaderState {
    Idle,
    Reading(ReadAtFuture),
    Closing(CloseFuture),
    Closed,
}

struct FsStreamReader {
    fs: Fs,
    handle: Option<FileHandle>,
    offset: u64,
    pending: Vec<u8>,
    pending_start: usize,
    state: ReaderState,
}

impl FsStreamReader {
    fn new(fs: Fs, handle: FileHandle) -> Self {
        Self {
            fs,
            handle: Some(handle),
            offset: 0,
            pending: Vec::new(),
            pending_start: 0,
            state: ReaderState::Idle,
        }
    }

    fn abandon_handle(&mut self) {
        self.state = ReaderState::Closed;
        let Some(handle) = self.handle.take() else {
            return;
        };
        self.fs.handles.abandon(handle);
    }

    fn copy_pending(&mut self, buf: &mut ReadBuf<'_>) -> bool {
        if self.pending_start == self.pending.len() || buf.remaining() == 0 {
            return false;
        }
        let n = (self.pending.len() - self.pending_start).min(buf.remaining());
        buf.put_slice(&self.pending[self.pending_start..self.pending_start + n]);
        self.pending_start += n;
        true
    }
}

impl Drop for FsStreamReader {
    fn drop(&mut self) {
        self.abandon_handle();
    }
}

impl AsyncRead for FsStreamReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.copy_pending(buf) {
            return Poll::Ready(Ok(()));
        }
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        loop {
            match &mut this.state {
                ReaderState::Closed => return Poll::Ready(Ok(())),
                ReaderState::Closing(future) => match future.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(result) => {
                        this.handle = None;
                        this.state = ReaderState::Closed;
                        return Poll::Ready(result.map_err(io::Error::other));
                    }
                },
                ReaderState::Idle => {
                    let Some(handle) = this.handle else {
                        this.state = ReaderState::Closed;
                        return Poll::Ready(Ok(()));
                    };
                    let want = buf.remaining().min(STREAM_CHUNK_BYTES);
                    let dst = &mut buf.initialize_unfilled()[..want];
                    if let Some(result) = this.fs.try_read_at_fast(handle, this.offset, dst) {
                        match result {
                            Ok(0) => {
                                if let Some(close_res) = this.fs.try_close_fast(handle) {
                                    this.handle = None;
                                    this.state = ReaderState::Closed;
                                    return Poll::Ready(close_res.map_err(io::Error::other));
                                }
                                let fs = this.fs.clone();
                                this.state = ReaderState::Closing(Box::pin(async move {
                                    fs.close(handle).await
                                }));
                                continue;
                            }
                            Ok(n) => {
                                buf.advance(n);
                                this.offset = this.offset.saturating_add(n as u64);
                                return Poll::Ready(Ok(()));
                            }
                            Err(err) => {
                                this.abandon_handle();
                                return Poll::Ready(Err(io::Error::other(err)));
                            }
                        }
                    }
                    let fs = this.fs.clone();
                    let offset = this.offset;
                    let mut read_buf = std::mem::take(&mut this.pending);
                    read_buf.resize(STREAM_CHUNK_BYTES, 0);
                    this.pending_start = 0;
                    this.state = ReaderState::Reading(Box::pin(async move {
                        fs.read_at(handle, offset, read_buf).await
                    }));
                }
                ReaderState::Reading(future) => {
                    let result = match future.as_mut().poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(result) => result,
                    };
                    this.state = ReaderState::Idle;

                    let (mut bytes, n) = match result {
                        Ok(result) => result,
                        Err(err) => {
                            this.abandon_handle();
                            return Poll::Ready(Err(io::Error::other(err)));
                        }
                    };
                    if n == 0 {
                        if let Some(handle) = this.handle {
                            let fs = this.fs.clone();
                            this.state =
                                ReaderState::Closing(Box::pin(
                                    async move { fs.close(handle).await },
                                ));
                            continue;
                        }
                        this.state = ReaderState::Closed;
                        return Poll::Ready(Ok(()));
                    }
                    bytes.truncate(n);
                    this.offset = this.offset.saturating_add(n as u64);
                    this.pending = bytes;
                    this.pending_start = 0;
                    if this.copy_pending(buf) {
                        return Poll::Ready(Ok(()));
                    }
                }
            }
        }
    }
}

pub(crate) fn errno_message(errno: Errno) -> &'static str {
    match errno {
        Errno::EBADF => "Bad file descriptor",
        Errno::EBUSY => "Device or resource busy",
        Errno::EXDEV => "Invalid cross-device link",
        Errno::EACCES => "Permission denied",
        Errno::EEXIST => "File exists",
        Errno::EFBIG => "File too large",
        Errno::EIO => "Input/output error",
        Errno::EINVAL => "Invalid argument",
        Errno::EISDIR => "Is a directory",
        Errno::ENOENT => "No such file or directory",
        Errno::ENOSPC => "No space left on device",
        Errno::ENOTDIR => "Not a directory",
        Errno::ENOTEMPTY => "Directory not empty",
    }
}

pub(crate) fn join_path(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn is_bin_path(path: &str) -> bool {
    path == "/bin" || path.starts_with("/bin/")
}

pub(crate) fn normalize_absolute(path: String) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", parts.join("/"))
    }
}
