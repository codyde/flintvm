// Part of flint's virtio-fs port from libkrun (commit
// 5b6dc943c3534649b98721cbf9ce241280d817b0), Copyright the libkrun authors
// (Apache-2.0); underlying FUSE code from crosvm, Copyright 2019 The Chromium
// OS Authors (BSD-3-Clause, third_party/licenses/crosvm-LICENSE.txt).
// Modified by the flint authors, 2026-12-14 for flint's synchronous
// virtio-mmio transport and snapshot model. See NOTICE and THIRD_PARTY.md.
//! FUSE handler tests against a temp directory on the host (macOS backend).

use std::ffi::CString;
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use super::buf::{ByteValued, Reader, Writer};
use super::fuse::*;
use super::passthrough::{self, PassthroughFs};
use super::read_only::PassthroughFsRo;
use super::server::Server;
use super::*;
use crate::virtio::guest_ram::GuestRam;
use crate::virtio::queue::{Desc, DescChain};

const BASE: u64 = 0x4000_0000;
const REQ_OFF: u64 = 0x0;
const REP_OFF: u64 = 0x2_0000;

struct Harness {
    backing: Vec<u8>,
    next_unique: u64,
    init_done: bool,
}

impl Harness {
    fn new() -> Self {
        Harness {
            backing: vec![0u8; 0x4_0000],
            next_unique: 1,
            init_done: false,
        }
    }

    fn header(&mut self, opcode: Opcode, nodeid: u64, body_len: usize) -> Vec<u8> {
        let u = self.next_unique;
        self.next_unique += 1;
        let h = InHeader {
            len: (size_of::<InHeader>() + body_len) as u32,
            opcode: opcode as u32,
            unique: u,
            nodeid,
            uid: 0,
            gid: 0,
            pid: 1,
            padding: 0,
        };
        h.as_slice().to_vec()
    }

    fn call_fs<F: filesystem::FileSystem + Sync>(
        &mut self,
        server: &Server<F>,
        req: &[u8],
        reply_cap: usize,
    ) -> Vec<u8> {
        let mem = GuestRam::new(self.backing.as_mut_ptr(), self.backing.len(), BASE);
        let req_addr = BASE + REQ_OFF;
        let rep_addr = BASE + REP_OFF;
        assert!(req.len() <= REP_OFF as usize);
        assert!(reply_cap <= self.backing.len() - REP_OFF as usize);
        mem.write_slice(req_addr, req);
        let chain = DescChain {
            head: 0,
            descriptors: vec![
                Desc {
                    addr: req_addr,
                    len: req.len() as u32,
                    writable: false,
                },
                Desc {
                    addr: rep_addr,
                    len: reply_cap as u32,
                    writable: true,
                },
            ],
        };
        let r = Reader::new(&mem, &chain).unwrap();
        let w = Writer::new(&mem, &chain).unwrap();
        let exit = Arc::new(AtomicI32::new(0));
        let n = server
            .handle_message(r, w, false, &exit)
            .expect("server message handled");
        let mut out = vec![0u8; n];
        mem.read_slice(rep_addr, &mut out);
        out
    }

    fn call(
        &mut self,
        server: &Server<PassthroughFs>,
        opcode: Opcode,
        nodeid: u64,
        body: &[u8],
    ) -> Vec<u8> {
        let mut req = self.header(opcode, nodeid, body.len());
        req.extend_from_slice(body);
        self.call_fs(server, &req, 0x2_0000)
    }
}

fn passthrough(root: &std::path::Path) -> Server<PassthroughFs> {
    passthrough_with(root, PermissionSemantics::LinuxSimplifiedFixedOwner)
}

fn passthrough_with(
    root: &std::path::Path,
    semantics: PermissionSemantics,
) -> Server<PassthroughFs> {
    let cfg = passthrough::Config {
        root_dir: root.to_string_lossy().to_string(),
        semantics,
        fixed_owner: Some((0, 0)),
        xattr: true,
        ..Default::default()
    };
    Server::new(PassthroughFs::new(cfg, Arc::new(inode_alloc::InodeAllocator::new())).unwrap())
}

fn init<F: filesystem::FileSystem + Sync>(h: &mut Harness, server: &Server<F>) {
    let body = InitInCompat {
        major: KERNEL_VERSION,
        minor: KERNEL_MINOR_VERSION,
        max_readahead: 0,
        flags: 0,
    };
    let mut req = h.header(Opcode::Init, 0, size_of::<InitInCompat>());
    req.extend_from_slice(body.as_slice());
    let rep = h.call_fs(server, &req, 0x1000);
    let out = OutHeader::from_slice(&rep).unwrap();
    assert_eq!(out.error, 0, "INIT failed");
    assert_eq!(out.len as usize, rep.len());
    let init_out = InitOut::from_slice(&rep[16..]).unwrap();
    assert_eq!(init_out.major, KERNEL_VERSION);
}

fn entry_rep(rep: &[u8]) -> (EntryOut, &[u8]) {
    let hdr = OutHeader::from_slice(rep).unwrap();
    assert_eq!(hdr.error, 0, "unexpected FUSE error {}", hdr.error);
    let entry = EntryOut::from_slice(&rep[16..]).unwrap();
    (entry, &rep[16 + size_of::<EntryOut>()..])
}

fn assert_err(rep: &[u8], errno: i32) {
    let hdr = OutHeader::from_slice(rep).unwrap();
    assert_eq!(hdr.error, -errno, "expected errno {errno}, reply {hdr:?}");
}

fn cstr(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}

#[test]
fn fuse_ops_roundtrip_on_temp_dir() {
    let dir = tempfile::tempdir().unwrap();
    let server = passthrough(dir.path());
    let mut h = Harness::new();
    init(&mut h, &server);

    // create file via CREATE on root (nodeid 1)
    let create = CreateIn {
        flags: (libc::O_RDWR | libc::O_CREAT) as u32,
        mode: 0o644,
        umask: 0,
        open_flags: 0,
    };
    let mut body = create.as_slice().to_vec();
    body.extend_from_slice(&cstr("hello.txt"));
    let rep = h.call(&server, Opcode::Create, ROOT_ID, &body);
    let (entry, rest) = entry_rep(&rep);
    let open = OpenOut::from_slice(rest).unwrap();
    let nodeid = entry.nodeid;
    let fh = open.fh;
    assert!(nodeid > ROOT_ID && fh != 0);
    assert_eq!(entry.attr.uid, 0);
    assert_eq!(entry.attr.gid, 0);

    // write "hello"
    let win = WriteIn {
        fh,
        offset: 0,
        size: 5,
        ..Default::default()
    };
    let mut body = win.as_slice().to_vec();
    body.extend_from_slice(b"hello");
    let rep = h.call(&server, Opcode::Write, nodeid, &body);
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    let wout = WriteOut::from_slice(&rep[16..]).unwrap();
    assert_eq!(wout.size, 5);
    assert_eq!(
        std::fs::read(dir.path().join("hello.txt")).unwrap(),
        b"hello"
    );

    // read back
    let rin = ReadIn {
        fh,
        offset: 0,
        size: 5,
        ..Default::default()
    };
    let rep = h.call(&server, Opcode::Read, nodeid, rin.as_slice());
    let oh = OutHeader::from_slice(&rep).unwrap();
    assert_eq!(oh.error, 0);
    assert_eq!(&rep[16..], b"hello");

    // host-side write is visible to guest read
    std::fs::write(dir.path().join("hello.txt"), b"HELLO-host").unwrap();
    let rin = ReadIn {
        fh,
        offset: 0,
        size: 10,
        ..Default::default()
    };
    let rep = h.call(&server, Opcode::Read, nodeid, rin.as_slice());
    assert_eq!(&rep[16..], b"HELLO-host");

    // getattr: size updated + owner mapped to root + fixed-owner semantics
    let mut body = GetattrIn {
        ..Default::default()
    }
    .as_slice()
    .to_vec();
    let _ = &mut body;
    let rep = h.call(&server, Opcode::Getattr, nodeid, body.as_slice());
    let aout = AttrOut::from_slice(&rep[16..]).unwrap();
    assert_eq!(aout.attr.size, 10);
    assert_eq!(aout.attr.uid, 0);
    assert_eq!(aout.attr.gid, 0);

    // setattr chmod 0600
    let sin = SetattrIn {
        valid: SetattrValid::MODE.bits(),
        mode: (libc::S_IFREG as u32) | 0o600,
        ..Default::default()
    };
    let rep = h.call(&server, Opcode::Setattr, nodeid, sin.as_slice());
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    let host_mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(dir.path().join("hello.txt"))
            .unwrap()
            .permissions(),
    );
    assert_eq!(host_mode & 0o777, 0o600);

    // symlink
    let mut body = cstr("link");
    body.extend_from_slice(&cstr("hello.txt"));
    let rep = h.call(&server, Opcode::Symlink, ROOT_ID, &body);
    let (lentry, _) = entry_rep(&rep);
    let target = std::fs::read_link(dir.path().join("link")).unwrap();
    assert_eq!(target.to_string_lossy(), "hello.txt");
    let rep = h.call(&server, Opcode::Readlink, lentry.nodeid, &[]);
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    assert_eq!(&rep[16..], b"hello.txt");

    // mkdir + lookup
    let mkin = MkdirIn {
        mode: 0o755,
        umask: 0,
    };
    let mut body = mkin.as_slice().to_vec();
    body.extend_from_slice(&cstr("sub"));
    let rep = h.call(&server, Opcode::Mkdir, ROOT_ID, &body);
    let (dentry, _) = entry_rep(&rep);
    assert!(dir.path().join("sub").is_dir());
    let mut body = GetattrIn {
        ..Default::default()
    }
    .as_slice()
    .to_vec();
    let _ = &mut body;
    let rep = h.call(&server, Opcode::Lookup, ROOT_ID, &cstr("sub"));
    let (l, _) = entry_rep(&rep);
    assert_eq!(l.nodeid, dentry.nodeid);
    assert_eq!(l.attr.mode & (libc::S_IFMT as u32), libc::S_IFDIR as u32);

    // rename hello.txt -> renamed.txt
    let rn = RenameIn { newdir: ROOT_ID };
    let mut body = rn.as_slice().to_vec();
    body.extend_from_slice(&cstr("hello.txt"));
    body.extend_from_slice(&cstr("renamed.txt"));
    let rep = h.call(&server, Opcode::Rename, ROOT_ID, &body);
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    assert!(!dir.path().join("hello.txt").exists());
    assert_eq!(
        std::fs::read(dir.path().join("renamed.txt")).unwrap(),
        b"HELLO-host"
    );

    // directory listing (OPENDIR root, READDIR)
    let open_in = OpenIn {
        flags: 0,
        open_flags: 0,
    };
    let rep = h.call(&server, Opcode::Opendir, ROOT_ID, open_in.as_slice());
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    let dfh = OpenOut::from_slice(&rep[16..]).unwrap().fh;
    let rin = ReadIn {
        fh: dfh,
        offset: 0,
        size: 4096,
        ..Default::default()
    };
    let rep = h.call(&server, Opcode::Readdir, ROOT_ID, rin.as_slice());
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    let names = parse_dirent_names(&rep[16..]);
    assert!(
        names.contains(&"renamed.txt".to_string()),
        "names: {names:?}"
    );
    assert!(names.contains(&"link".to_string()), "names: {names:?}");
    assert!(names.contains(&"sub".to_string()), "names: {names:?}");

    // statfs
    let rep = h.call(&server, Opcode::Statfs, ROOT_ID, &[]);
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);

    // xattr set/get/list/remove on the directory
    let mut body = Vec::new();
    body.extend_from_slice(&SetxattrIn { size: 3, flags: 0 }.as_slice());
    body.extend_from_slice(&cstr("user.flint"));
    body.extend_from_slice(b"abc");
    let rep = h.call(&server, Opcode::Setxattr, dentry.nodeid, &body);
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    let mut body = Vec::new();
    body.extend_from_slice(
        &GetxattrIn {
            size: 0,
            padding: 0,
        }
        .as_slice(),
    );
    body.extend_from_slice(&cstr("user.flint"));
    let rep = h.call(&server, Opcode::Getxattr, dentry.nodeid, &body);
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    let gx = GetxattrOut::from_slice(&rep[16..]).unwrap();
    assert_eq!(gx.size, 3);
    let mut body = Vec::new();
    body.extend_from_slice(
        &GetxattrIn {
            size: 3,
            padding: 0,
        }
        .as_slice(),
    );
    body.extend_from_slice(&cstr("user.flint"));
    let rep = h.call(&server, Opcode::Getxattr, dentry.nodeid, &body);
    assert_eq!(&rep[16..], b"abc");

    // unlink renamed.txt
    let rep = h.call(&server, Opcode::Unlink, ROOT_ID, &cstr("renamed.txt"));
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    assert!(!dir.path().join("renamed.txt").exists());

    // release handles
    let rel = ReleaseIn {
        fh,
        ..Default::default()
    };
    let rep = h.call(&server, Opcode::Release, nodeid, rel.as_slice());
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
}

#[test]
fn a_name_with_a_path_in_it_gets_an_error_reply() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("share")).unwrap();
    std::fs::write(dir.path().join("secret"), b"host").unwrap();
    let server = passthrough(&dir.path().join("share"));
    let mut h = Harness::new();
    init(&mut h, &server);
    for name in ["../secret", "..", ".", "", "a/b"] {
        for op in [Opcode::Lookup, Opcode::Unlink, Opcode::Rmdir] {
            let rep = h.call(&server, op, ROOT_ID, &cstr(name));
            assert_err(&rep, libc::EINVAL);
        }
    }
    assert!(dir.path().join("secret").exists());
}

fn parse_dirent_names(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + size_of::<Dirent>() <= data.len() {
        let d = Dirent::from_slice(&data[off..]).unwrap();
        let name_start = off + size_of::<Dirent>();
        let name_end = name_start + d.namelen as usize;
        if name_end > data.len() {
            break;
        }
        out.push(String::from_utf8_lossy(&data[name_start..name_end]).to_string());
        let padded = (size_of::<Dirent>() + d.namelen as usize + 7) & !7;
        off += padded;
    }
    out
}

#[test]
fn read_only_share_rejects_writes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("exist.txt"), b"data").unwrap();
    let cfg = passthrough::Config {
        root_dir: dir.path().to_string_lossy().to_string(),
        semantics: PermissionSemantics::LinuxSimplifiedFixedOwner,
        fixed_owner: Some((0, 0)),
        xattr: true,
        ..Default::default()
    };
    let server = Server::new(
        PassthroughFsRo::new(cfg, Arc::new(inode_alloc::InodeAllocator::new())).unwrap(),
    );
    let mut h = Harness::new();
    init(&mut h, &server);

    // lookup existing works
    let mut req = h.header(Opcode::Lookup, ROOT_ID, cstr("exist.txt").len());
    req.extend_from_slice(&cstr("exist.txt"));
    let rep = h.call_fs(&server, &req, 0x1000);
    let (entry, _) = entry_rep(&rep);

    // create fails EROFS
    let create = CreateIn {
        flags: (libc::O_RDWR | libc::O_CREAT) as u32,
        mode: 0o644,
        umask: 0,
        open_flags: 0,
    };
    let mut body = create.as_slice().to_vec();
    body.extend_from_slice(&cstr("new.txt"));
    let mut req = h.header(Opcode::Create, ROOT_ID, body.len());
    req.extend_from_slice(&body);
    let rep = h.call_fs(&server, &req, 0x1000);
    assert_err(&rep, libc::EROFS);

    // open write fails EROFS
    let open_in = OpenIn {
        flags: libc::O_WRONLY as u32,
        open_flags: 0,
    };
    let mut req = h.header(Opcode::Open, entry.nodeid, open_in.as_slice().len());
    req.extend_from_slice(open_in.as_slice());
    let rep = h.call_fs(&server, &req, 0x1000);
    assert_err(&rep, libc::EROFS);

    // unlink fails EROFS and file survives
    let mut req = h.header(Opcode::Unlink, ROOT_ID, cstr("exist.txt").len());
    req.extend_from_slice(&cstr("exist.txt"));
    let rep = h.call_fs(&server, &req, 0x1000);
    assert_err(&rep, libc::EROFS);
    assert!(dir.path().join("exist.txt").exists());
}

#[test]
fn fuse_state_survives_export_import() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("keep.txt"), b"persisted").unwrap();
    let server = passthrough(dir.path());
    let mut h = Harness::new();
    init(&mut h, &server);
    let rep = h.call(&server, Opcode::Lookup, ROOT_ID, &cstr("keep.txt"));
    let (entry, _) = entry_rep(&rep);
    let open_in = OpenIn {
        flags: libc::O_RDWR as u32,
        open_flags: 0,
    };
    let rep = h.call(&server, Opcode::Open, entry.nodeid, open_in.as_slice());
    let fh = OpenOut::from_slice(&rep[16..]).unwrap().fh;

    let state = server.fs().export_state();
    let server2 = passthrough(dir.path());
    init(&mut h, &server2);
    server2.fs().import_state(&state, false).unwrap();

    // old nodeid + old handle still work on the restored server
    let rin = ReadIn {
        fh,
        offset: 0,
        size: 9,
        ..Default::default()
    };
    let rep = h.call(&server2, Opcode::Read, entry.nodeid, rin.as_slice());
    assert_eq!(OutHeader::from_slice(&rep).unwrap().error, 0);
    assert_eq!(&rep[16..], b"persisted");
    // getattr by old nodeid
    let body = GetattrIn {
        ..Default::default()
    };
    let rep = h.call(&server2, Opcode::Getattr, entry.nodeid, body.as_slice());
    let aout = AttrOut::from_slice(&rep[16..]).unwrap();
    assert_eq!(aout.attr.size, 9);
}

/// A share with an open file, and the state of its server.
fn share_with_open_file(flags: i32) -> (tempfile::TempDir, serde_json::Value, u64, u64) {
    let dir = tempfile::tempdir().unwrap();
    let share = dir.path().join("share");
    std::fs::create_dir_all(share.join("sub")).unwrap();
    std::fs::write(share.join("sub/file"), b"persisted").unwrap();
    std::fs::write(dir.path().join("secret"), b"host secret").unwrap();
    let server = passthrough(&share);
    let mut h = Harness::new();
    init(&mut h, &server);
    let rep = h.call(&server, Opcode::Lookup, ROOT_ID, &cstr("sub"));
    let sub = entry_rep(&rep).0.nodeid;
    let rep = h.call(&server, Opcode::Lookup, sub, &cstr("file"));
    let file = entry_rep(&rep).0.nodeid;
    let open_in = OpenIn {
        flags: flags as u32,
        open_flags: 0,
    };
    let rep = h.call(&server, Opcode::Open, file, open_in.as_slice());
    let fh = OpenOut::from_slice(&rep[16..]).unwrap().fh;
    let state = server.fs().export_state();
    (dir, state, file, fh)
}

fn restore_share(
    dir: &tempfile::TempDir,
    state: &serde_json::Value,
    read_only: bool,
) -> std::result::Result<(Harness, Server<PassthroughFs>), String> {
    let server = passthrough(&dir.path().join("share"));
    let mut h = Harness::new();
    init(&mut h, &server);
    server.fs().import_state(state, read_only)?;
    Ok((h, server))
}

fn getattr_reply(h: &mut Harness, server: &Server<PassthroughFs>, nodeid: u64) -> Vec<u8> {
    h.call(
        server,
        Opcode::Getattr,
        nodeid,
        GetattrIn::default().as_slice(),
    )
}

#[test]
fn restore_refuses_an_open_file_that_left_the_share() {
    let (dir, state, _, _) = share_with_open_file(libc::O_RDWR);
    let file = dir.path().join("share/sub/file");

    // Moved within the share: still fine.
    let moved = dir.path().join("share/moved");
    std::fs::rename(&file, &moved).unwrap();
    assert!(restore_share(&dir, &state, false).is_ok());

    std::fs::rename(&moved, dir.path().join("out")).unwrap();
    let err = restore_share(&dir, &state, false).err().expect("refused");
    assert!(err.contains("not in"), "{err}");
}

#[test]
fn restore_refuses_a_state_that_names_a_file_outside_the_share() {
    use std::os::unix::fs::MetadataExt;
    let (dir, mut state, file, _) = share_with_open_file(libc::O_RDONLY);
    let secret = std::fs::metadata(dir.path().join("secret")).unwrap().ino();
    for i in state["inodes"].as_array_mut().unwrap() {
        if i["inode"] == file {
            i["ino"] = secret.into();
        }
    }
    assert!(restore_share(&dir, &state, false).is_err());

    // Not open: the restore works, but the guest gets nothing out of the inode.
    state["handles"] = serde_json::json!([]);
    let (mut h, server) = restore_share(&dir, &state, false).unwrap();
    assert_err(
        &getattr_reply(&mut h, &server, file),
        linux_errno::LINUX_ESTALE,
    );
    let open = OpenIn {
        flags: 0,
        open_flags: 0,
    };
    let rep = h.call(&server, Opcode::Open, file, open.as_slice());
    assert_err(&rep, linux_errno::LINUX_ESTALE);

    // The root is the configured directory, whatever the state says.
    let outside = std::fs::metadata(dir.path()).unwrap().ino();
    for i in state["inodes"].as_array_mut().unwrap() {
        if i["inode"] == ROOT_ID {
            i["ino"] = outside.into();
        }
    }
    let (mut h, server) = restore_share(&dir, &state, false).unwrap();
    let rep = h.call(&server, Opcode::Lookup, ROOT_ID, &cstr("secret"));
    assert_err(&rep, libc::ENOENT);
    let rep = h.call(&server, Opcode::Lookup, ROOT_ID, &cstr("sub"));
    entry_rep(&rep);
}

#[test]
fn restore_keeps_a_read_only_share_read_only() {
    let (dir, state, _, _) = share_with_open_file(libc::O_RDWR);
    let err = restore_share(&dir, &state, true).err().expect("refused");
    assert!(err.contains("read-only"), "{err}");
    let (dir, state, _, _) = share_with_open_file(libc::O_RDONLY);
    assert!(restore_share(&dir, &state, true).is_ok());
}

#[test]
fn restore_finds_a_file_that_also_has_a_name_outside_the_share() {
    // As in a package store that hard links into the project.
    let (dir, _, _, _) = share_with_open_file(libc::O_RDONLY);
    let store = dir.path().join("store");
    std::fs::write(&store, b"package").unwrap();
    std::fs::hard_link(&store, dir.path().join("share/sub/linked")).unwrap();
    let server = passthrough(&dir.path().join("share"));
    let mut h = Harness::new();
    init(&mut h, &server);
    let sub = entry_rep(&h.call(&server, Opcode::Lookup, ROOT_ID, &cstr("sub")))
        .0
        .nodeid;
    let linked = entry_rep(&h.call(&server, Opcode::Lookup, sub, &cstr("linked")))
        .0
        .nodeid;
    let open = OpenIn {
        flags: 0,
        open_flags: 0,
    };
    h.call(&server, Opcode::Open, linked, open.as_slice());
    let state = server.fs().export_state();
    // Make the outside name the one the host used last.
    std::fs::read(&store).unwrap();
    assert!(restore_share(&dir, &state, false).is_ok());
    std::fs::remove_file(dir.path().join("share/sub/linked")).unwrap();
    std::fs::hard_link(&store, dir.path().join("store2")).unwrap();
    assert!(restore_share(&dir, &state, false).is_err());
}

#[test]
fn device_identity_config_and_snapshot_validation() {
    let dir = tempfile::tempdir().unwrap();
    let dev = VirtioFs::new(
        "work",
        &dir.path().to_string_lossy(),
        false,
        (0, 0),
        CachePolicy::Auto,
    )
    .unwrap();
    use crate::virtio::mmio::VirtioDevice;
    assert_eq!(dev.device_id(), 26);
    assert_eq!(dev.queue_count(), 2);
    let mut cfg = [0u8; 40];
    dev.config_read(0, &mut cfg);
    assert_eq!(&cfg[..4], b"work");
    assert_eq!(u32::from_le_bytes(cfg[36..40].try_into().unwrap()), 1);

    let saved = dev.save();
    let mut same = VirtioFs::new(
        "work",
        &dir.path().to_string_lossy(),
        false,
        (0, 0),
        CachePolicy::Auto,
    )
    .unwrap();
    same.restore(&saved).unwrap();

    let mut wrong_tag = VirtioFs::new(
        "other",
        &dir.path().to_string_lossy(),
        false,
        (0, 0),
        CachePolicy::Auto,
    )
    .unwrap();
    assert!(wrong_tag.restore(&saved).is_err());

    let mut wrong_ro = VirtioFs::new(
        "work",
        &dir.path().to_string_lossy(),
        true,
        (0, 0),
        CachePolicy::Auto,
    )
    .unwrap();
    assert!(wrong_ro.restore(&saved).is_err());
}

#[test]
fn config_read_spans_tag_tail() {
    let dir = tempfile::tempdir().unwrap();
    let tag = "a".repeat(36);
    let dev = VirtioFs::new(
        &tag,
        &dir.path().to_string_lossy(),
        false,
        (0, 0),
        CachePolicy::Auto,
    )
    .unwrap();
    use crate::virtio::mmio::VirtioDevice;
    let mut cfg = [0u8; 40];
    dev.config_read(0, &mut cfg);
    assert_eq!(&cfg[..36], tag.as_bytes());
    // short reads at offset
    let mut mid = [0u8; 4];
    dev.config_read(34, &mut mid);
    assert_eq!(&mid[..2], b"aa");
    assert_eq!(&mid[2..], &[1, 0]); // low half of num_request_queues at 36..40
}

#[test]
fn bad_tag_or_nonexistent_dir_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        VirtioFs::new(
            "",
            &dir.path().to_string_lossy(),
            false,
            (0, 0),
            CachePolicy::Auto
        )
        .is_err()
    );
    assert!(
        VirtioFs::new(
            &"x".repeat(37),
            &dir.path().to_string_lossy(),
            false,
            (0, 0),
            CachePolicy::Auto
        )
        .is_err()
    );
    assert!(
        VirtioFs::new(
            "ok",
            "/definitely/not/here/flint",
            false,
            (0, 0),
            CachePolicy::Auto
        )
        .is_err()
    );
    let _ = CString::new("x");
}
