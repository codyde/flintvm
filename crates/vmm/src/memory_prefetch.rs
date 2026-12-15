// Copyright 2026 the flint authors. Licensed under Apache-2.0.
// Original flint code (not derived from ignition).
//! Prefetch a snapshot's allocated guest-RAM extents before the vCPUs run.
//!
//! Snapshot `memory.bin` files are sparse: only pages with non-zero bytes are
//! written, holes read back as zero. Restoring maps the file `MAP_PRIVATE` (so
//! clones share pages copy-on-write), which means the guest's first touches
//! fault pages in lazily. On a warm page cache those faults are cheap; after
//! the snapshot has been evicted they are one random disk read per fault, and
//! the guest's boot/agent path can touch thousands of pages.
//!
//! We locate the allocated extents with `SEEK_DATA`/`SEEK_HOLE` (no snapshot
//! format change, works on existing v3 snapshots and dense files alike) and
//! issue `MADV_WILLNEED` over them in parallel, overlapped with VM/GIC/device
//! setup. Holes are skipped so we neither read nor instantiate zero pages.
//! This is purely a page-cache/prefetch hint: the `MAP_PRIVATE` mapping and
//! copy-on-write behaviour are unchanged, and on a warm cache the calls are
//! cheap no-ops.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::thread::JoinHandle;

use crate::dirty::PAGE;

/// A contiguous, allocated (non-hole) byte range of the snapshot memory file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub offset: u64,
    pub len: u64,
}

impl Extent {
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.len)
    }
}

/// Maximum bytes handed to one worker's `madvise` call at a time. Chunking
/// large extents lets several threads issue reads in parallel and balances the
/// work across workers (large allocations often have one huge extent).
pub const CHUNK_BYTES: u64 = 1 << 20;

/// Number of host threads used for prefetching. Kept modest: the M1 testbed is
/// shared, and >4 workers did not improve cold prefetch time in profiling.
pub const PREFETCH_THREADS: usize = 4;

/// Find the allocated extents of `file` up to `file_len`.
///
/// Uses `SEEK_DATA`/`SEEK_HOLE`, whose values differ between macOS and Linux
/// but are exposed portably by `libc`. A dense file yields one extent covering
/// `[0, file_len)`; a sparse file yields only its data runs. If the filesystem
/// does not support hole reporting (`EINVAL`/`ENOTSUP`), we fall back to one
/// whole-file extent so callers still make progress. A zero-length file yields
/// an empty list.
pub fn data_extents(file: &File, file_len: u64) -> io::Result<Vec<Extent>> {
    if file_len == 0 {
        return Ok(Vec::new());
    }
    let fd = file.as_raw_fd();
    let mut extents = Vec::new();
    let mut pos: u64 = 0;
    while pos < file_len {
        // SAFETY: `fd` is a valid open file descriptor owned by `file`;
        // lseek has no pointer arguments.
        let data = unsafe { libc::lseek(fd, pos as libc::off_t, libc::SEEK_DATA) };
        if data < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                // ENXIO on SEEK_DATA means there is no more data before EOF.
                Some(libc::ENXIO) => break,
                // Filesystems that cannot report holes: prefetch the whole file.
                Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::EOPNOTSUPP) => {
                    return Ok(vec![Extent {
                        offset: 0,
                        len: file_len,
                    }]);
                }
                _ => return Err(err),
            }
        }
        let data = data as u64;
        if data >= file_len {
            break;
        }
        // SAFETY: same valid fd; SEEK_HOLE looks for the next hole at/after data.
        let hole = unsafe { libc::lseek(fd, data as libc::off_t, libc::SEEK_HOLE) };
        if hole < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                // No hole before EOF: the rest of the file is data.
                Some(libc::ENXIO) => {
                    extents.push(Extent {
                        offset: data,
                        len: file_len - data,
                    });
                    break;
                }
                _ => return Err(err),
            }
        }
        let hole = (hole as u64).min(file_len);
        if hole <= data {
            // Defensive: never spin on a misbehaving filesystem.
            break;
        }
        extents.push(Extent {
            offset: data,
            len: hole - data,
        });
        pos = hole;
    }
    Ok(extents)
}

/// Split extents at `chunk`-byte boundaries so work can be spread across
/// threads. The union of the returned extents is exactly the union of `input`.
pub fn split_extents(input: &[Extent], chunk: u64) -> Vec<Extent> {
    let chunk = chunk.max(1);
    let mut out = Vec::new();
    for e in input {
        if e.len == 0 {
            continue;
        }
        let mut off = e.offset;
        let end = e.end();
        while off < end {
            let piece_end = off.saturating_add(chunk).min(end);
            out.push(Extent {
                offset: off,
                len: piece_end - off,
            });
            off = piece_end;
        }
    }
    out
}

/// Plan worker assignments: split extents into <=1 MiB pieces, then greedily
/// place the largest pieces on the least-loaded worker. Returns at most
/// `threads` non-empty lists (fewer when there are fewer pieces).
pub fn plan_workers(extents: &[Extent], threads: usize, chunk: u64) -> Vec<Vec<Extent>> {
    let threads = threads.max(1);
    let mut pieces = split_extents(extents, chunk);
    if pieces.is_empty() {
        return Vec::new();
    }
    // Largest first gives a better balance than sequential round-robin.
    pieces.sort_by_key(|e| std::cmp::Reverse(e.len));
    let n = threads.min(pieces.len());
    let mut workers: Vec<Vec<Extent>> = vec![Vec::new(); n];
    let mut loads = vec![0u64; n];
    for p in pieces {
        let i = loads
            .iter()
            .enumerate()
            .min_by_key(|(_, load)| **load)
            .map(|(i, _)| i)
            .unwrap_or(0);
        loads[i] += p.len;
        workers[i].push(p);
    }
    workers.retain(|w| !w.is_empty());
    workers
}

/// A background prefetch in flight. Dropping it waits for the workers so no
/// detached thread outlives the restore setup.
///
/// Prefetch runs against a private read-only mapping of the snapshot file that
/// is unmapped once the workers finish. That matters for footprint: populating
/// the guest's own `MAP_PRIVATE` mapping would pin all allocated snapshot pages
/// into the process's resident set, whereas warming the page cache through a
/// temporary mapping and dropping its PTEs leaves the guest mapping lazy — its
/// pages are minor-faulted on demand from the warm cache, exactly like before,
/// and untouched pages never count against `phys_footprint`. Fork CoW sharing
/// is untouched either way (the temporary mapping is read-only).
pub struct PrefetchHandle {
    handles: Vec<JoinHandle<()>>,
    mapping: Option<(usize, usize)>,
}

impl PrefetchHandle {
    fn finish(&mut self) {
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
        if let Some((addr, len)) = self.mapping.take() {
            // SAFETY: `addr`/`len` came from the successful mmap in
            // `prefetch_async` and is unmapped exactly once here.
            unsafe {
                libc::munmap(addr as *mut libc::c_void, len);
            }
        }
    }

    /// Wait for all prefetch workers to finish and drop the temporary mapping.
    /// Safe to call once; `Drop` joins/unmaps anything left.
    pub fn wait(mut self) {
        self.finish();
    }
}

impl Drop for PrefetchHandle {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Return true if every sampled page of every extent is already resident in
/// the page cache, according to `mincore` on `mapping_addr`. Samples only the
/// first, middle and last page of each extent (a handful of syscalls, ~0.1 ms):
/// enough to distinguish a warm snapshot from an evicted one without the
/// ~1–2 ms cost of mincore over every allocated page. On any mincore error we
/// return false so the caller prefetches conservatively.
fn sampled_pages_resident(mapping_addr: usize, file_len: usize, extents: &[Extent]) -> bool {
    let mut vec: u8 = 0;
    for e in extents {
        let start = (e.offset as usize) & !(PAGE - 1);
        let end = (e.end() as usize).saturating_add(PAGE - 1).min(file_len) & !(PAGE - 1);
        if end <= start {
            continue;
        }
        let last = end - PAGE;
        let mid = start + (((end - start) / PAGE) / 2) * PAGE;
        let mut checked = [usize::MAX; 3];
        for pos in [start, mid, last] {
            if checked.contains(&pos) {
                continue;
            }
            checked[checked.iter().position(|&p| p == usize::MAX).unwrap_or(2)] = pos;
            vec = 0;
            // SAFETY: `mapping_addr + pos` is page-aligned and within the live
            // mapping; `vec` is one byte for the single page queried.
            #[cfg(target_os = "macos")]
            let rc = unsafe {
                libc::mincore(
                    (mapping_addr + pos) as *const libc::c_void,
                    PAGE,
                    &mut vec as *mut u8 as *mut libc::c_char,
                )
            };
            #[cfg(not(target_os = "macos"))]
            let rc = unsafe {
                libc::mincore(
                    (mapping_addr + pos) as *mut libc::c_void,
                    PAGE,
                    &mut vec as *mut u8 as *mut libc::c_uchar,
                )
            };
            if rc != 0 || vec & 1 == 0 {
                return false;
            }
        }
    }
    true
}

/// Start prefetching the allocated `extents` of `path` into the page cache with
/// `MADV_WILLNEED` over a temporary read-only mapping, on up to `threads`
/// background threads. Returns immediately; `PrefetchHandle::wait` joins the
/// workers and unmaps the temporary mapping.
///
/// Any open/mmap failure yields an empty handle: prefetch is an optimization,
/// never required for correctness, and `madvise` failures are likewise ignored.
/// If a cheap `mincore` sample shows the extents are already cached (the warm
/// path), no worker threads are spawned at all.
pub fn prefetch_async(
    path: &Path,
    file_len: usize,
    extents: Vec<Extent>,
    threads: usize,
) -> PrefetchHandle {
    let empty = PrefetchHandle {
        handles: Vec::new(),
        mapping: None,
    };
    if extents.is_empty() || file_len == 0 {
        return empty;
    }
    let workers = plan_workers(&extents, threads, CHUNK_BYTES);
    if workers.is_empty() {
        return empty;
    }
    let Ok(file) = File::open(path) else {
        return empty;
    };
    // SAFETY: mmap of `file_len` bytes from the just-opened read-only file,
    // PROT_READ + MAP_PRIVATE (we never write through it).
    let addr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            file_len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    if addr == libc::MAP_FAILED {
        return empty;
    }
    drop(file); // the mapping keeps the underlying vnode alive
    let host_addr = addr as usize;
    if sampled_pages_resident(host_addr, file_len, &extents) {
        // Warm page cache: nothing to read. Drop the temporary mapping now so
        // the warm path spawns no threads and pins no extra PTEs.
        // SAFETY: same mapping created above, unmapped exactly once.
        unsafe {
            libc::munmap(addr, file_len);
        }
        return empty;
    }
    let mut handles = Vec::with_capacity(workers.len());
    for work in workers {
        handles.push(std::thread::spawn(move || {
            for e in work {
                // `madvise` requires a page-aligned address and length. Extents
                // from write_sparse_memory are already 16 KiB aligned, but
                // round defensively for filesystems with smaller allocation
                // granularity and clamp to the mapping.
                let start = (e.offset as usize) & !(PAGE - 1);
                let end = (e.end() as usize).saturating_add(PAGE - 1).min(file_len) & !(PAGE - 1);
                if end <= start || start >= file_len {
                    continue;
                }
                let addr = (host_addr + start) as *mut libc::c_void;
                // SAFETY: `host_addr` points at the live temporary mapping of
                // `file_len` bytes; the range below is clamped to it and
                // page-aligned. MADV_WILLNEED only hints the kernel to read
                // pages and does not change memory contents or permissions.
                unsafe {
                    libc::madvise(addr, end - start, libc::MADV_WILLNEED);
                }
            }
        }));
    }
    PrefetchHandle {
        handles,
        mapping: Some((host_addr, file_len)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn dense_file_is_one_extent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("dense.bin");
        let mut f = File::create(&p).unwrap();
        f.write_all(&vec![0x5Au8; 128 * 1024]).unwrap();
        drop(f);
        let f = File::open(&p).unwrap();
        let ex = data_extents(&f, 128 * 1024).unwrap();
        assert_eq!(
            ex,
            vec![Extent {
                offset: 0,
                len: 128 * 1024
            }]
        );
    }

    #[test]
    fn empty_file_has_no_extents() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("empty.bin");
        File::create(&p).unwrap();
        let f = File::open(&p).unwrap();
        assert!(data_extents(&f, 0).unwrap().is_empty());
    }

    #[test]
    fn sparse_file_extents_skip_holes_and_cover_equal_data() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sparse.bin");
        // 64 MiB so APFS actually preserves holes, with data at 0, page 100,
        // and the final page.
        let page = PAGE as u64;
        let len = 64 * 1024 * 1024u64;
        let f = File::create(&p).unwrap();
        f.set_len(len).unwrap();
        let mut data = vec![0u8; (2 * PAGE) as usize];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i as u8).wrapping_add(1);
        }
        use std::os::unix::fs::FileExt;
        f.write_all_at(&data[..PAGE], 0).unwrap();
        f.write_all_at(&data[..PAGE], 100 * page).unwrap();
        f.write_all_at(&data[..PAGE], len - page).unwrap();
        drop(f);
        let f = File::open(&p).unwrap();
        let ex = data_extents(&f, len).unwrap();
        assert!(!ex.is_empty());
        // No extent overlaps a hole; the total data is a subset of the written
        // pages and contains every written page (allocation may round up to a
        // filesystem block, so check containment rather than exact equality).
        let written = [0u64, 100 * page, len - page];
        let mut total = 0;
        let mut ranges = Vec::new();
        for e in &ex {
            assert!(e.len > 0);
            assert!(e.end() <= len);
            total += e.len;
            ranges.push((e.offset, e.end()));
        }
        assert!(total >= 3 * page, "extents should cover written pages");
        assert!(total < len / 2, "holes must be skipped, got {total}");
        for w in written {
            assert!(
                ranges.iter().any(|&(s, e)| w >= s && w + page <= e),
                "written page at {w} missing from extents {ranges:?}"
            );
        }
        // Adjacent/overlapping extents would mean duplicate reads; none should
        // occur in sorted SEEK_DATA/SEEK_HOLE output.
        for pair in ranges.windows(2) {
            assert!(pair[0].1 <= pair[1].0);
        }
    }

    #[test]
    fn split_extents_preserves_union_and_bounds() {
        let ex = vec![
            Extent {
                offset: 100,
                len: 250,
            },
            Extent {
                offset: 1000,
                len: 0,
            },
            Extent {
                offset: 2000,
                len: 100,
            },
        ];
        let pieces = split_extents(&ex, 100);
        assert_eq!(
            pieces,
            vec![
                Extent {
                    offset: 100,
                    len: 100
                },
                Extent {
                    offset: 200,
                    len: 100
                },
                Extent {
                    offset: 300,
                    len: 50
                },
                Extent {
                    offset: 2000,
                    len: 100
                },
            ]
        );
    }

    #[test]
    fn plan_workers_balances_and_keeps_all_bytes() {
        let ex = vec![Extent {
            offset: 0,
            len: 10 * 1024 * 1024,
        }];
        let workers = plan_workers(&ex, 4, CHUNK_BYTES);
        assert_eq!(workers.len(), 4);
        let mut total = 0;
        let mut pieces = 0;
        for w in &workers {
            assert!(!w.is_empty());
            for e in w {
                total += e.len;
                pieces += 1;
                assert!(e.len <= CHUNK_BYTES);
            }
        }
        assert_eq!(total, 10 * 1024 * 1024);
        assert_eq!(pieces, 10);
        let loads: Vec<u64> = workers
            .iter()
            .map(|w| w.iter().map(|e| e.len).sum())
            .collect();
        let max = *loads.iter().max().unwrap();
        let min = *loads.iter().min().unwrap();
        assert!(max - min <= CHUNK_BYTES, "unbalanced: {loads:?}");
    }

    #[test]
    fn plan_workers_empty_and_single_piece() {
        assert!(plan_workers(&[], 4, CHUNK_BYTES).is_empty());
        let ex = vec![Extent {
            offset: 64,
            len: 64,
        }];
        let workers = plan_workers(&ex, 4, CHUNK_BYTES);
        assert_eq!(workers, vec![vec![ex[0]]]);
    }

    #[test]
    fn prefetch_async_is_noop_for_holes_only_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("empty.bin");
        File::create(&p).unwrap();
        // No extents => no worker threads, wait succeeds immediately.
        prefetch_async(&p, 0, Vec::new(), 4).wait();
        // Missing file also degrades to a no-op rather than failing restore.
        prefetch_async(
            &dir.path().join("missing.bin"),
            4096,
            vec![Extent {
                offset: 0,
                len: 4096,
            }],
            4,
        )
        .wait();
    }

    #[test]
    fn prefetch_async_warms_sparse_data_and_skips_holes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sparse.bin");
        let len = 64 * 1024 * 1024u64;
        let page = PAGE as u64;
        let f = File::create(&p).unwrap();
        f.set_len(len).unwrap();
        use std::os::unix::fs::FileExt;
        let mut buf = vec![0u8; PAGE];
        buf[0] = 1;
        f.write_all_at(&buf, 0).unwrap();
        f.write_all_at(&buf, len - page).unwrap();
        drop(f);
        let f = File::open(&p).unwrap();
        let ex = data_extents(&f, len).unwrap();
        drop(f);
        let before = std::fs::read(&p).unwrap(); // sanity: sparse content
        assert_eq!(before.len(), len as usize);
        prefetch_async(&p, len as usize, ex.clone(), 4).wait();
        // Prefetch is a cache hint only: contents are byte-identical.
        let after = std::fs::read(&p).unwrap();
        assert_eq!(before, after);
        // Second call runs on a warm page cache: the mincore sample should
        // see the allocated pages resident and skip spawning any workers.
        let warm = prefetch_async(&p, len as usize, ex, 4);
        assert!(
            warm.handles.is_empty(),
            "warm path should skip prefetch workers"
        );
        assert!(warm.mapping.is_none(), "warm path should unmap immediately");
        warm.wait();
    }
}
