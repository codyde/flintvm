//! Layer flattening with OCI whiteout semantics.
//!
//! Layers are materialised (decompressed) one at a time and scanned into
//! metadata + data offsets. A [`FsTree`] applies the entries in order, honouring
//! `.wh.<name>` (remove a path from lower layers) and `.wh..wh..opq` (make a
//! directory opaque, hiding all lower-layer children). The surviving tree is
//! then written as one tar stream, parents first and hardlinks last so that
//! every link target appears before the link.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::tarwrite::{Kind, TarEntry, TarWriter};

/// Where a regular file's bytes live.
#[derive(Clone, Debug)]
pub enum DataSource {
    /// A slice of a materialised (uncompressed) layer tar.
    TarFile {
        path: PathBuf,
        offset: u64,
        size: u64,
    },
    /// A whole host file (used for the injected agent binary).
    HostFile { path: PathBuf, size: u64 },
    /// Small in-memory content (resolv.conf, hostname).
    Bytes(Vec<u8>),
}

impl DataSource {
    pub fn size(&self) -> u64 {
        match self {
            DataSource::TarFile { size, .. } => *size,
            DataSource::HostFile { size, .. } => *size,
            DataSource::Bytes(bytes) => bytes.len() as u64,
        }
    }

    fn open(&self) -> Result<Box<dyn Read>> {
        Ok(match self {
            DataSource::TarFile { path, offset, size } => {
                let mut file = File::open(path)?;
                if *offset > 0 {
                    file.seek(SeekFrom::Start(*offset))?;
                }
                Box::new(file.take(*size))
            }
            DataSource::HostFile { path, size } => {
                let file = File::open(path)?;
                Box::new(file.take(*size))
            }
            DataSource::Bytes(bytes) => Box::new(std::io::Cursor::new(bytes.clone())),
        })
    }
}

#[derive(Clone, Debug)]
pub enum MetaKind {
    Dir,
    Regular(DataSource),
    Symlink(String),
    Hardlink(String),
    Char(u32, u32),
    Block(u32, u32),
    Fifo,
    /// Remove the named path (relative to `MetaEntry::path`) from lower layers.
    Whiteout(String),
    /// Hide all lower-layer children of `MetaEntry::path`.
    Opaque,
}

#[derive(Clone, Debug)]
pub struct MetaEntry {
    /// Normalised image path without leading or trailing slash. Empty = root.
    pub path: String,
    pub kind: MetaKind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub xattrs: Vec<(String, Vec<u8>)>,
}

impl MetaEntry {
    pub fn dir(path: impl Into<String>) -> Self {
        MetaEntry {
            path: path.into(),
            kind: MetaKind::Dir,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 0,
            xattrs: Vec::new(),
        }
    }

    pub fn file(path: impl Into<String>, source: DataSource, mode: u32) -> Self {
        MetaEntry {
            path: path.into(),
            kind: MetaKind::Regular(source),
            mode,
            uid: 0,
            gid: 0,
            mtime: 0,
            xattrs: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct Node {
    kind: NodeKind,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u64,
    xattrs: Vec<(String, Vec<u8>)>,
    /// Layer generation that last touched this node. 0 is the implicit base.
    generation: usize,
}

#[derive(Clone, Debug)]
enum NodeKind {
    Dir,
    Regular(DataSource),
    Symlink(String),
    Hardlink(String),
    Char(u32, u32),
    Block(u32, u32),
    Fifo,
}

/// The merged view of all layers applied so far.
#[derive(Clone, Debug)]
pub struct FsTree {
    nodes: BTreeMap<String, Node>,
}

impl Default for FsTree {
    fn default() -> Self {
        Self::new()
    }
}

impl FsTree {
    pub fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            String::new(),
            Node {
                kind: NodeKind::Dir,
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime: 0,
                xattrs: Vec::new(),
                generation: 0,
            },
        );
        Self { nodes }
    }

    pub fn len(&self) -> usize {
        self.nodes.len().saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `path` (no leading slash) exists and is a directory.
    pub fn is_dir(&self, path: &str) -> bool {
        matches!(self.nodes.get(path).map(|n| &n.kind), Some(NodeKind::Dir))
    }

    /// Whether `path` exists at all.
    pub fn is_present(&self, path: &str) -> bool {
        self.nodes.contains_key(path)
    }

    /// Whether `path` is a symlink.
    pub fn is_symlink(&self, path: &str) -> bool {
        matches!(
            self.nodes.get(path).map(|n| &n.kind),
            Some(NodeKind::Symlink(_))
        )
    }

    /// Read a regular file's bytes when the content is in memory or a host
    /// file (used by tests and injected files). Layer tar slices are not read
    /// here; use [`write_tar`](Self::write_tar) for those.
    pub fn file_bytes(&self, path: &str) -> Option<Vec<u8>> {
        match &self.nodes.get(path)?.kind {
            NodeKind::Regular(DataSource::Bytes(bytes)) => Some(bytes.clone()),
            NodeKind::Regular(DataSource::HostFile { path, .. }) => std::fs::read(path).ok(),
            _ => None,
        }
    }

    /// Resolve symlinks in an image path against the merged tree.
    ///
    /// Used when injecting flint files: Ubuntu/Debian use merged-usr, where
    /// `/sbin` is a symlink to `usr/sbin`. Creating `/sbin/flint-agent`
    /// naively would replace that symlink with a directory and break
    /// `ldconfig.real` and friends. Resolving the path puts the agent in
    /// `usr/sbin/flint-agent`, which `/sbin/flint-agent` still reaches.
    pub fn resolve_path(&self, path: &str) -> String {
        let comps: Vec<&str> = path
            .trim_start_matches('/')
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .collect();
        self.resolve_components("", &comps, 0)
    }

    fn resolve_components(&self, current: &str, comps: &[&str], depth: usize) -> String {
        if comps.is_empty() {
            return current.to_string();
        }
        let candidate = if current.is_empty() {
            comps[0].to_string()
        } else {
            format!("{current}/{}", comps[0])
        };
        let symlink = match self.nodes.get(&candidate).map(|n| &n.kind) {
            Some(NodeKind::Symlink(target)) if depth < 16 => Some(target.clone()),
            _ => None,
        };
        if let Some(target) = symlink {
            let joined = join_symlink_target(current, &target);
            let target_comps: Vec<&str> = joined
                .split('/')
                .filter(|c| !c.is_empty() && *c != ".")
                .collect();
            let resolved = self.resolve_components("", &target_comps, depth + 1);
            return self.resolve_components(&resolved, &comps[1..], depth + 1);
        }
        self.resolve_components(&candidate, &comps[1..], depth)
    }

    /// Apply one layer's entries in tar order.
    pub fn apply_layer(&mut self, generation: usize, entries: Vec<MetaEntry>) -> Result<()> {
        for meta in entries {
            let MetaEntry {
                path,
                kind,
                mode,
                uid,
                gid,
                mtime,
                xattrs,
            } = meta;
            match kind {
                MetaKind::Opaque => {
                    let dir = self.resolve_path(&path);
                    self.remove_lower_children(&dir, generation);
                }
                MetaKind::Whiteout(name) => {
                    let parent = self.resolve_path(&path);
                    let target = if parent.is_empty() {
                        name
                    } else {
                        format!("{parent}/{name}")
                    };
                    self.remove_lower_subtree(&target, generation);
                }
                kind => self.insert(generation, path, kind, mode, uid, gid, mtime, xattrs)?,
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(
        &mut self,
        generation: usize,
        path: String,
        kind: MetaKind,
        mode: u32,
        uid: u32,
        gid: u32,
        mtime: u64,
        xattrs: Vec<(String, Vec<u8>)>,
    ) -> Result<()> {
        if path.is_empty() {
            // Root metadata can be layered too (rare); keep it a directory.
            if let Some(root) = self.nodes.get_mut("") {
                root.mode = mode;
                root.uid = uid;
                root.gid = gid;
                root.mtime = mtime;
                root.xattrs = xattrs;
                root.generation = generation;
            }
            return Ok(());
        }

        // Overlayfs resolves symlinks in parent directories: a layer adding
        // `sbin/foo` when `/sbin -> usr/sbin` writes `usr/sbin/foo`. Resolve
        // the parent against the *existing* tree before creating anything.
        let path = match path.rsplit_once('/') {
            Some((parent, base)) => match self.resolve_path(parent) {
                resolved if resolved.is_empty() => base.to_string(),
                resolved => format!("{resolved}/{base}"),
            },
            None => path,
        };

        // Make sure every ancestor exists as a directory.
        let mut prefix = String::new();
        let parts: Vec<&str> = path.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            let needs_dir = match self.nodes.get(&prefix) {
                Some(n) => !matches!(n.kind, NodeKind::Dir),
                None => true,
            };
            if needs_dir {
                self.remove_subtree_all(&prefix);
                self.nodes.insert(
                    prefix.clone(),
                    Node {
                        kind: NodeKind::Dir,
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        mtime: 0,
                        xattrs: Vec::new(),
                        generation,
                    },
                );
            }
        }

        let existing_is_dir = matches!(self.nodes.get(&path).map(|n| &n.kind), Some(NodeKind::Dir));
        let new_is_dir = matches!(kind, MetaKind::Dir);

        if existing_is_dir
            && new_is_dir
            && let Some(existing) = self.nodes.get_mut(&path)
        {
            // Directory merge: upper layer metadata wins, children stay.
            existing.mode = mode;
            existing.uid = uid;
            existing.gid = gid;
            existing.mtime = mtime;
            existing.xattrs = xattrs;
            existing.generation = generation;
            return Ok(());
        }
        // Replacing a file, or a directory (which may have children) with
        // anything else: drop whatever used to live here.
        self.remove_subtree_all(&path);

        let node_kind = match kind {
            MetaKind::Dir => NodeKind::Dir,
            MetaKind::Regular(source) => NodeKind::Regular(source),
            MetaKind::Symlink(target) => NodeKind::Symlink(target),
            MetaKind::Hardlink(target) => NodeKind::Hardlink(target),
            MetaKind::Char(major, minor) => NodeKind::Char(major, minor),
            MetaKind::Block(major, minor) => NodeKind::Block(major, minor),
            MetaKind::Fifo => NodeKind::Fifo,
            MetaKind::Whiteout(_) | MetaKind::Opaque => unreachable!(),
        };
        self.nodes.insert(
            path,
            Node {
                kind: node_kind,
                mode,
                uid,
                gid,
                mtime,
                xattrs,
                generation,
            },
        );
        Ok(())
    }

    fn remove_subtree_all(&mut self, path: &str) {
        self.nodes
            .retain(|k, _| !(k == path || is_descendant(k, path)));
    }

    fn remove_lower_subtree(&mut self, path: &str, generation: usize) {
        self.nodes
            .retain(|k, n| !(n.generation < generation && (k == path || is_descendant(k, path))));
    }

    fn remove_lower_children(&mut self, dir: &str, generation: usize) {
        self.nodes
            .retain(|k, n| !(n.generation < generation && is_descendant(k, dir)));
    }

    /// Resolve a hardlink target to a visible regular file.
    fn resolve_hardlink(&self, link: &str) -> Option<String> {
        let mut target = self.resolve_path(&normalize_link_target(link)?);
        for _ in 0..32 {
            match self.nodes.get(&target).map(|n| &n.kind) {
                Some(NodeKind::Regular(_)) => return Some(target),
                Some(NodeKind::Hardlink(next)) => {
                    target = normalize_link_target(next)?;
                }
                _ => return None,
            }
        }
        None
    }

    pub fn content_bytes(&self) -> u64 {
        self.nodes
            .values()
            .filter_map(|n| match &n.kind {
                NodeKind::Regular(source) => Some(source.size()),
                _ => None,
            })
            .sum()
    }

    /// Write the merged tree as one tar file.
    pub fn write_tar(&self, out: &Path) -> Result<FlattenStats> {
        let file = File::create(out)?;
        let mut writer = TarWriter::new(BufWriter::with_capacity(1024 * 1024, file));
        let mut entries = 0usize;

        // Pass 1: everything except hardlinks, in path order (parents first).
        for (path, node) in &self.nodes {
            if path.is_empty() {
                continue;
            }
            match &node.kind {
                NodeKind::Hardlink(_) => continue,
                kind => {
                    emit_entry(&mut writer, path, node, kind)?;
                    entries += 1;
                }
            }
        }

        // Pass 2: hardlinks, after their targets exist in the archive.
        for (path, node) in &self.nodes {
            if path.is_empty() {
                continue;
            }
            if let NodeKind::Hardlink(link) = &node.kind {
                if let Some(target) = self.resolve_hardlink(link) {
                    writer.append(TarEntry {
                        path,
                        kind: Kind::Hardlink,
                        mode: node.mode,
                        uid: node.uid,
                        gid: node.gid,
                        mtime: node.mtime,
                        link: Some(&target),
                        xattrs: &node.xattrs,
                        device: None,
                        data: None,
                        size: 0,
                    })?;
                    entries += 1;
                } else {
                    // Dangling hardlink (target removed by a later layer):
                    // skipping it matches overlay/fuse behaviour.
                }
            }
        }

        let mut buffered = writer.finish()?;
        buffered.flush()?;
        let file = buffered
            .into_inner()
            .map_err(|e| Error::Io(e.into_error()))?;
        file.sync_all().ok();
        let tar_bytes = file.metadata()?.len();
        Ok(FlattenStats {
            content_bytes: self.content_bytes(),
            entries,
            tar_bytes,
        })
    }
}

fn emit_entry<W: Write>(
    writer: &mut TarWriter<W>,
    path: &str,
    node: &Node,
    kind: &NodeKind,
) -> Result<()> {
    let (tar_kind, link, device) = match kind {
        NodeKind::Dir => (Kind::Directory, None, None),
        NodeKind::Regular(_) => (Kind::Regular, None, None),
        NodeKind::Symlink(target) => (Kind::Symlink, Some(target.as_str()), None),
        NodeKind::Char(major, minor) => (Kind::Char, None, Some((*major, *minor))),
        NodeKind::Block(major, minor) => (Kind::Block, None, Some((*major, *minor))),
        NodeKind::Fifo => (Kind::Fifo, None, None),
        NodeKind::Hardlink(_) => unreachable!(),
    };
    let (data, size) = match kind {
        NodeKind::Regular(source) => (Some(source.open()?), source.size()),
        _ => (None, 0),
    };
    let mut data = data;
    let mut limited = data.as_mut().map(|reader| reader.take(size));
    writer.append(TarEntry {
        path,
        kind: tar_kind,
        mode: node.mode,
        uid: node.uid,
        gid: node.gid,
        mtime: node.mtime,
        link,
        xattrs: &node.xattrs,
        device,
        data: limited.as_mut().map(|r| r as &mut dyn Read),
        size,
    })?;
    if let Some(limited) = limited
        && limited.limit() != 0
    {
        return Err(Error::Other(format!(
            "short read while archiving {path}: missing {} bytes",
            limited.limit()
        )));
    }
    Ok(())
}

fn join_symlink_target(base: &str, target: &str) -> String {
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').filter(|s| !s.is_empty()).collect()
    };
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn is_descendant(key: &str, parent: &str) -> bool {
    if parent.is_empty() {
        return !key.is_empty();
    }
    key.len() > parent.len()
        && key.starts_with(parent)
        && key.as_bytes().get(parent.len()) == Some(&b'/')
}

/// Normalise a path from a tar header: strip `./` and leading slashes, reject
/// `..`, collapse `//`. Returns `None` for the archive root.
pub fn normalize_path(path: &str) -> Result<Option<String>> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                return Err(Error::Other(format!(
                    "refusing unsafe archive path {path:?}"
                )));
            }
            p => parts.push(p),
        }
    }
    if parts.is_empty() {
        return Ok(None);
    }
    Ok(Some(parts.join("/")))
}

fn normalize_link_target(link: &str) -> Option<String> {
    normalize_path(link).ok().flatten()
}

/// Split a layer entry path into (parent directory, basename).
fn split_entry_path(path: &str) -> (String, String) {
    match path.rsplit_once('/') {
        Some((parent, name)) => (parent.to_string(), name.to_string()),
        None => (String::new(), path.to_string()),
    }
}

#[derive(Clone, Debug, Default)]
pub struct FlattenStats {
    pub content_bytes: u64,
    pub entries: usize,
    pub tar_bytes: u64,
}

/// Materialise a layer blob as an uncompressed tar file (or a plain copy).
pub fn materialize_layer(blob: &Path, dest: &Path) -> Result<()> {
    let mut file = File::open(blob)?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    let reader = BufReader::with_capacity(256 * 1024, file);
    let out = BufWriter::with_capacity(1024 * 1024, File::create(dest)?);
    if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
        let mut decoder = flate2::read::MultiGzDecoder::new(reader);
        copy_all(&mut decoder, out)?;
    } else if n >= 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
        let mut decoder = zstd::stream::read::Decoder::new(reader)
            .map_err(|e| Error::Other(format!("zstd decoder: {e}")))?;
        copy_all(&mut decoder, out)?;
    } else {
        copy_all(&mut reader.take(u64::MAX), out)?;
    }
    Ok(())
}

fn copy_all<R: Read, W: Write>(reader: &mut R, mut out: W) -> Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
    }
    out.flush()?;
    Ok(())
}

/// Scan one materialised layer tar into metadata entries. File data stays in
/// the tar; offsets are recorded so the flatten pass can copy only the entries
/// that survive later whiteouts.
pub fn scan_layer(tar_path: &Path, sparse_dir: &Path, layer: usize) -> Result<Vec<MetaEntry>> {
    let file = File::open(tar_path)?;
    let mut archive = tar::Archive::new(file);
    let mut out = Vec::new();
    let mut sparse_counter = 0usize;

    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path()?.to_string_lossy().into_owned();
        let Some(path) = normalize_path(&raw_path)? else {
            continue;
        };
        let (parent, name) = split_entry_path(&path);

        if name == ".wh..wh..opq" {
            out.push(MetaEntry {
                path: parent,
                kind: MetaKind::Opaque,
                mode: 0,
                uid: 0,
                gid: 0,
                mtime: 0,
                xattrs: Vec::new(),
            });
            continue;
        }
        if let Some(removed) = name.strip_prefix(".wh.") {
            if removed.is_empty() || removed == "." || removed == ".." {
                continue;
            }
            out.push(MetaEntry {
                path: parent,
                kind: MetaKind::Whiteout(removed.to_string()),
                mode: 0,
                uid: 0,
                gid: 0,
                mtime: 0,
                xattrs: Vec::new(),
            });
            continue;
        }

        let header = entry.header();
        let etype = header.entry_type();
        let mode = header.mode().unwrap_or(0o644) & 0o7777;
        let uid = header.uid().unwrap_or(0) as u32;
        let gid = header.gid().unwrap_or(0) as u32;
        let mtime = header.mtime().unwrap_or(0);
        let size = entry.size();

        let kind = if etype.is_dir() {
            MetaKind::Dir
        } else if etype.is_symlink() {
            let target = entry
                .link_name()?
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            MetaKind::Symlink(target)
        } else if etype.is_hard_link() {
            let target = entry
                .link_name()?
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let target = normalize_link_target(&target).unwrap_or_default();
            MetaKind::Hardlink(target)
        } else if etype.is_character_special() {
            MetaKind::Char(
                header.device_major().ok().flatten().unwrap_or(0),
                header.device_minor().ok().flatten().unwrap_or(0),
            )
        } else if etype.is_block_special() {
            MetaKind::Block(
                header.device_major().ok().flatten().unwrap_or(0),
                header.device_minor().ok().flatten().unwrap_or(0),
            )
        } else if etype.is_fifo() {
            MetaKind::Fifo
        } else if etype.is_gnu_sparse() {
            // Expand sparse payloads into a spool file; raw offsets cannot be
            // used because holes are encoded in the header.
            let spool = sparse_dir.join(format!("sparse-{layer}-{sparse_counter}.bin"));
            sparse_counter += 1;
            let mut out_file = BufWriter::new(File::create(&spool)?);
            std::io::copy(&mut entry, &mut out_file)?;
            out_file.flush()?;
            let actual = spool.metadata()?.len();
            MetaKind::Regular(DataSource::HostFile {
                path: spool,
                size: actual,
            })
        } else if etype.is_file() || etype.is_contiguous() {
            MetaKind::Regular(DataSource::TarFile {
                path: tar_path.to_path_buf(),
                offset: entry.raw_file_position(),
                size,
            })
        } else {
            // sockets and unknown types cannot be represented meaningfully.
            continue;
        };

        let xattrs = read_entry_xattrs(&mut entry)?;
        out.push(MetaEntry {
            path,
            kind,
            mode,
            uid,
            gid,
            mtime,
            xattrs,
        });
    }
    Ok(out)
}

fn read_entry_xattrs(entry: &mut tar::Entry<'_, File>) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    if let Some(extensions) = entry.pax_extensions()? {
        for ext in extensions {
            let ext = ext?;
            let key = ext.key_bytes();
            let name = if let Some(name) = key.strip_prefix(b"SCHILY.xattr.") {
                name
            } else if let Some(name) = key.strip_prefix(b"LIBARCHIVE.xattr.") {
                name
            } else {
                continue;
            };
            out.push((
                String::from_utf8_lossy(name).into_owned(),
                ext.value_bytes().to_vec(),
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> MetaEntry {
        MetaEntry {
            path: path.to_string(),
            kind: MetaKind::Regular(DataSource::Bytes(vec![1, 2, 3])),
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: 1,
            xattrs: Vec::new(),
        }
    }

    fn dir(path: &str) -> MetaEntry {
        MetaEntry {
            path: path.to_string(),
            kind: MetaKind::Dir,
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 1,
            xattrs: Vec::new(),
        }
    }

    fn whiteout(parent: &str, name: &str) -> MetaEntry {
        MetaEntry {
            path: parent.to_string(),
            kind: MetaKind::Whiteout(name.to_string()),
            mode: 0,
            uid: 0,
            gid: 0,
            mtime: 0,
            xattrs: Vec::new(),
        }
    }

    fn opaque(path: &str) -> MetaEntry {
        MetaEntry {
            path: path.to_string(),
            kind: MetaKind::Opaque,
            mode: 0,
            uid: 0,
            gid: 0,
            mtime: 0,
            xattrs: Vec::new(),
        }
    }

    fn tree(layers: Vec<Vec<MetaEntry>>) -> FsTree {
        let mut t = FsTree::new();
        for (i, layer) in layers.into_iter().enumerate() {
            t.apply_layer(i + 1, layer).unwrap();
        }
        t
    }

    fn paths(t: &FsTree) -> Vec<String> {
        t.nodes.keys().filter(|k| !k.is_empty()).cloned().collect()
    }

    #[test]
    fn later_layer_wins() {
        let t = tree(vec![
            vec![file("etc/passwd"), file("etc/hosts")],
            vec![file("etc/passwd")],
        ]);
        assert_eq!(t.nodes["etc/passwd"].generation, 2);
        assert_eq!(t.nodes["etc/hosts"].generation, 1);
    }

    #[test]
    fn whiteout_removes_lower_file() {
        let t = tree(vec![
            vec![file("bin/busybox"), file("bin/sh")],
            vec![whiteout("bin", "sh")],
        ]);
        assert!(!t.nodes.contains_key("bin/sh"));
        assert!(t.nodes.contains_key("bin/busybox"));
    }

    #[test]
    fn whiteout_removes_entire_subtree() {
        let t = tree(vec![
            vec![dir("opt"), file("opt/a"), file("opt/sub/b")],
            vec![whiteout("", "opt")],
        ]);
        assert!(paths(&t).is_empty(), "got {:?}", paths(&t));
    }

    #[test]
    fn opaque_hides_lower_children_but_keeps_dir() {
        let t = tree(vec![
            vec![dir("etc"), file("etc/old.conf"), file("etc/keep.conf")],
            vec![opaque("etc"), file("etc/new.conf")],
        ]);
        assert!(t.nodes.contains_key("etc"));
        assert!(!t.nodes.contains_key("etc/old.conf"));
        assert!(!t.nodes.contains_key("etc/keep.conf"));
        assert!(t.nodes.contains_key("etc/new.conf"));
    }

    #[test]
    fn opaque_does_not_hide_same_layer_entries_before_it() {
        let t = tree(vec![
            vec![file("etc/old")],
            vec![file("etc/before"), opaque("etc")],
        ]);
        // `before` belongs to the same layer as the opaque marker, so it stays.
        assert!(t.nodes.contains_key("etc/before"));
        assert!(!t.nodes.contains_key("etc/old"));
    }

    #[test]
    fn whiteout_only_affects_lower_layers() {
        let t = tree(vec![vec![file("x")], vec![whiteout("", "x"), file("x")]]);
        assert!(t.nodes.contains_key("x"));
        assert_eq!(t.nodes["x"].generation, 2);
    }

    #[test]
    fn file_replaces_directory_subtree() {
        let t = tree(vec![
            vec![dir("a"), file("a/b"), file("a/c/d")],
            vec![file("a")],
        ]);
        assert!(t.nodes.contains_key("a"));
        assert!(!t.nodes.contains_key("a/b"));
        assert!(!t.nodes.contains_key("a/c"));
    }

    #[test]
    fn directory_replaces_file() {
        let t = tree(vec![vec![file("a")], vec![dir("a"), file("a/b")]]);
        assert!(matches!(t.nodes["a"].kind, NodeKind::Dir));
        assert!(t.nodes.contains_key("a/b"));
    }

    #[test]
    fn implicit_parents_are_created() {
        let t = tree(vec![vec![file("usr/lib/deep/file")]]);
        for p in ["usr", "usr/lib", "usr/lib/deep", "usr/lib/deep/file"] {
            assert!(t.nodes.contains_key(p), "missing {p}");
        }
    }

    #[test]
    fn hardlink_targets_are_resolved_through_chains() {
        let mut t = tree(vec![
            vec![file("bin/busybox")],
            vec![
                MetaEntry {
                    path: "bin/sh".into(),
                    kind: MetaKind::Hardlink("bin/busybox".into()),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                },
                MetaEntry {
                    path: "bin/ash".into(),
                    kind: MetaKind::Hardlink("bin/sh".into()),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                },
            ],
        ]);
        assert_eq!(t.resolve_hardlink("bin/sh").as_deref(), Some("bin/busybox"));
        assert_eq!(
            t.resolve_hardlink("bin/ash").as_deref(),
            Some("bin/busybox")
        );
        t.apply_layer(3, vec![whiteout("bin", "busybox")]).unwrap();
        assert!(t.resolve_hardlink("bin/sh").is_none());
    }

    #[test]
    fn directory_metadata_from_upper_layer_wins() {
        let mut upper = dir("data");
        upper.mode = 0o700;
        upper.uid = 1000;
        let t = tree(vec![vec![dir("data"), file("data/x")], vec![upper]]);
        assert_eq!(t.nodes["data"].mode, 0o700);
        assert_eq!(t.nodes["data"].uid, 1000);
        assert!(t.nodes.contains_key("data/x"));
    }

    #[test]
    fn normalize_rejects_traversal() {
        assert!(normalize_path("../etc/shadow").is_err());
        assert!(normalize_path("a/../../b").is_err());
        assert_eq!(normalize_path("./a//b/").unwrap().as_deref(), Some("a/b"));
        assert!(normalize_path("./").unwrap().is_none());
    }

    fn write_layer(path: &Path, entries: &[(&str, bool, &[u8])]) {
        use std::fs::File;
        let mut writer = TarWriter::new(File::create(path).unwrap());
        for (name, is_dir, data) in entries {
            let mut reader: &[u8] = data;
            writer
                .append(TarEntry {
                    path: name,
                    kind: if *is_dir {
                        Kind::Directory
                    } else {
                        Kind::Regular
                    },
                    mode: if *is_dir { 0o755 } else { 0o644 },
                    uid: 0,
                    gid: 0,
                    mtime: 1_700_000_000,
                    link: None,
                    xattrs: &[],
                    device: None,
                    data: if *is_dir { None } else { Some(&mut reader) },
                    size: data.len() as u64,
                })
                .unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn whiteouts_roundtrip_through_scan_and_tar() {
        let tmp = tempfile::tempdir().unwrap();
        let layer1 = tmp.path().join("layer1.tar");
        let layer2 = tmp.path().join("layer2.tar");
        write_layer(
            &layer1,
            &[
                ("a.txt", false, b"aaa"),
                ("dir", true, b""),
                ("dir/b.txt", false, b"bbb"),
            ],
        );
        write_layer(
            &layer2,
            &[
                (".wh.a.txt", false, b""),
                ("dir/.wh..wh..opq", false, b""),
                ("dir/c.txt", false, b"ccc"),
            ],
        );

        let mut tree = FsTree::new();
        let first = scan_layer(&layer1, tmp.path(), 0).unwrap();
        tree.apply_layer(1, first).unwrap();
        let second = scan_layer(&layer2, tmp.path(), 1).unwrap();
        tree.apply_layer(2, second).unwrap();

        let out = tmp.path().join("flat.tar");
        tree.write_tar(&out).unwrap();
        let file = std::fs::File::open(&out).unwrap();
        let mut archive = tar::Archive::new(file);
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.contains(".wh.")), "{names:?}");
        assert!(!names.iter().any(|n| n == "a.txt"), "{names:?}");
        assert!(!names.iter().any(|n| n == "dir/b.txt"), "{names:?}");
        assert!(names.iter().any(|n| n == "dir/c.txt"), "{names:?}");
        assert!(names.iter().any(|n| n == "dir/" || n == "dir"), "{names:?}");
        assert_eq!(tree.content_bytes(), 3);
    }

    #[test]
    fn long_paths_and_xattrs_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let long_dir = "a".repeat(60) + "/" + &"b".repeat(60);
        let long_path = format!("{long_dir}/payload.txt");
        let layer = tmp.path().join("long.tar");
        let xattrs = vec![("user.test".to_string(), b"value".to_vec())];
        let data = b"payload";
        let mut reader: &[u8] = data;
        {
            let mut writer = TarWriter::new(std::fs::File::create(&layer).unwrap());
            writer
                .append(TarEntry {
                    path: &long_path,
                    kind: Kind::Regular,
                    mode: 0o644,
                    uid: 12,
                    gid: 34,
                    mtime: 1_700_000_000,
                    link: None,
                    xattrs: &xattrs,
                    device: None,
                    data: Some(&mut reader),
                    size: data.len() as u64,
                })
                .unwrap();
            writer.finish().unwrap();
        }

        let entries = scan_layer(&layer, tmp.path(), 0).unwrap();
        let entry = entries.iter().find(|e| e.path == long_path).unwrap();
        assert_eq!(entry.xattrs, xattrs);
        assert_eq!(entry.uid, 12);
        assert_eq!(entry.gid, 34);

        let mut tree = FsTree::new();
        tree.apply_layer(1, entries).unwrap();
        let out = tmp.path().join("flat.tar");
        tree.write_tar(&out).unwrap();

        let mut archive = tar::Archive::new(std::fs::File::open(&out).unwrap());
        let mut found = false;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy() == long_path {
                found = true;
                let mut seen = Vec::new();
                for ext in entry.pax_extensions().unwrap().unwrap() {
                    let ext = ext.unwrap();
                    seen.push((
                        String::from_utf8_lossy(ext.key_bytes()).into_owned(),
                        ext.value_bytes().to_vec(),
                    ));
                }
                assert!(
                    seen.iter()
                        .any(|(k, v)| k == "SCHILY.xattr.user.test" && v == b"value")
                );
            }
        }
        assert!(found, "long path missing from flattened tar");
    }

    #[test]
    fn layer_writes_follow_symlinked_directories() {
        let t = tree(vec![
            vec![
                dir("usr"),
                dir("usr/sbin"),
                MetaEntry {
                    path: "sbin".into(),
                    kind: MetaKind::Symlink("usr/sbin".into()),
                    mode: 0o777,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                },
            ],
            vec![file("sbin/foo")],
        ]);
        assert!(t.nodes.contains_key("usr/sbin/foo"));
        assert!(!t.nodes.contains_key("sbin/foo"));
        assert!(t.is_symlink("sbin"));
    }

    #[test]
    fn whiteouts_follow_symlinked_directories() {
        let t = tree(vec![
            vec![
                dir("usr"),
                dir("usr/sbin"),
                file("usr/sbin/foo"),
                MetaEntry {
                    path: "sbin".into(),
                    kind: MetaKind::Symlink("/usr/sbin".into()),
                    mode: 0o777,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                },
            ],
            vec![whiteout("sbin", "foo")],
        ]);
        assert!(!t.nodes.contains_key("usr/sbin/foo"));
    }

    #[test]
    fn resolves_merged_usr_symlinks() {
        let mut t = FsTree::new();
        t.apply_layer(
            1,
            vec![
                dir("usr"),
                dir("usr/sbin"),
                dir("usr/lib"),
                MetaEntry {
                    path: "sbin".into(),
                    kind: MetaKind::Symlink("usr/sbin".into()),
                    mode: 0o777,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                },
                MetaEntry {
                    path: "lib".into(),
                    kind: MetaKind::Symlink("/usr/lib".into()),
                    mode: 0o777,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                },
            ],
        )
        .unwrap();
        assert_eq!(t.resolve_path("sbin"), "usr/sbin");
        assert_eq!(t.resolve_path("/sbin/flint-agent"), "usr/sbin/flint-agent");
        assert_eq!(t.resolve_path("lib/os-release"), "usr/lib/os-release");
        assert_eq!(t.resolve_path("etc/hostname"), "etc/hostname");
        // A self-referential symlink must not hang.
        let mut looped = FsTree::new();
        looped
            .apply_layer(
                1,
                vec![MetaEntry {
                    path: "loop".into(),
                    kind: MetaKind::Symlink("loop".into()),
                    mode: 0o777,
                    uid: 0,
                    gid: 0,
                    mtime: 0,
                    xattrs: Vec::new(),
                }],
            )
            .unwrap();
        let _ = looped.resolve_path("loop");
    }

    #[test]
    fn content_bytes_counts_regular_files_only() {
        let t = tree(vec![vec![file("a"), file("b")]]);
        assert_eq!(t.content_bytes(), 6);
    }
}
