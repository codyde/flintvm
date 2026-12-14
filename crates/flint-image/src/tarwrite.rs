//! Minimal PAX-capable tar writer.
//!
//! `tar`'s `Builder` can write long names via GNU extensions, but it has no API
//! for extended attributes. OCI layers carry `SCHILY.xattr.*` PAX records
//! (`security.capability`, `user.*`, ...), so we emit the PAX extended header
//! ourselves and then the real entry. Long paths and long link targets also go
//! through PAX records to keep a single, predictable encoding.

use std::io::{Read, Write};

use crate::error::{Error, Result};

/// Entry kinds we can represent in a tar stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Regular,
    Directory,
    Symlink,
    Hardlink,
    Char,
    Block,
    Fifo,
}

impl Kind {
    fn tar_type(self) -> tar::EntryType {
        match self {
            Kind::Regular => tar::EntryType::Regular,
            Kind::Directory => tar::EntryType::Directory,
            Kind::Symlink => tar::EntryType::Symlink,
            Kind::Hardlink => tar::EntryType::Link,
            Kind::Char => tar::EntryType::Char,
            Kind::Block => tar::EntryType::Block,
            Kind::Fifo => tar::EntryType::Fifo,
        }
    }
}

pub struct TarEntry<'a> {
    /// Path inside the image, without a leading slash.
    pub path: &'a str,
    pub kind: Kind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    /// Symlink target or hardlink target (image-absolute path for hardlinks).
    pub link: Option<&'a str>,
    pub xattrs: &'a [(String, Vec<u8>)],
    pub device: Option<(u32, u32)>,
    /// Data for regular files. Must yield exactly `size` bytes.
    pub data: Option<&'a mut dyn Read>,
    pub size: u64,
}

pub struct TarWriter<W: Write> {
    builder: tar::Builder<W>,
    counter: u64,
}

impl<W: Write> TarWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            builder: tar::Builder::new(writer),
            counter: 0,
        }
    }

    pub fn append(&mut self, entry: TarEntry<'_>) -> Result<()> {
        self.counter += 1;
        let counter = self.counter;

        let mut records: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let long_path = entry.path.as_bytes().len() >= 100;
        if long_path {
            records.push((b"path".to_vec(), entry.path.as_bytes().to_vec()));
        }
        let long_link = entry
            .link
            .map(|l| l.as_bytes().len() >= 100)
            .unwrap_or(false);
        if long_link {
            records.push((
                b"linkpath".to_vec(),
                entry.link.unwrap_or_default().as_bytes().to_vec(),
            ));
        }
        for (name, value) in entry.xattrs {
            let mut key = b"SCHILY.xattr.".to_vec();
            key.extend_from_slice(name.as_bytes());
            records.push((key, value.clone()));
        }

        if !records.is_empty() {
            let payload = pax_payload(&records);
            let mut pax_header = tar::Header::new_gnu();
            pax_header.set_entry_type(tar::EntryType::XHeader);
            pax_header.set_path(format!("PaxHeaders.0/{counter}"))?;
            pax_header.set_mode(0o644);
            pax_header.set_uid(0);
            pax_header.set_gid(0);
            pax_header.set_mtime(0);
            pax_header.set_size(payload.len() as u64);
            pax_header.set_cksum();
            self.builder.append(&pax_header, payload.as_slice())?;
        }

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry.kind.tar_type());
        header.set_mode(entry.mode & 0o7777);
        header.set_uid(entry.uid as u64);
        header.set_gid(entry.gid as u64);
        header.set_mtime(entry.mtime);

        let path_placeholder = if long_path {
            format!("PaxPath/{counter}")
        } else if entry.kind == Kind::Directory && !entry.path.ends_with('/') {
            format!("{}/", entry.path)
        } else {
            entry.path.to_string()
        };
        header.set_path(&path_placeholder)?;

        if let Some(link) = entry.link {
            let link_placeholder = if long_link {
                format!("PaxLink/{counter}")
            } else {
                link.to_string()
            };
            header.set_link_name(&link_placeholder)?;
        }

        if let Some((major, minor)) = entry.device {
            header.set_device_major(major)?;
            header.set_device_minor(minor)?;
        }

        if entry.kind == Kind::Regular {
            header.set_size(entry.size);
        } else {
            header.set_size(0);
        }
        header.set_cksum();

        match entry.data {
            Some(data) => self.builder.append(&header, data)?,
            None => self.builder.append(&header, std::io::empty())?,
        }
        Ok(())
    }

    pub fn finish(self) -> Result<W> {
        let inner = self.builder.into_inner().map_err(Error::Io)?;
        Ok(inner)
    }
}

fn decimal_len(n: usize) -> usize {
    n.to_string().len()
}

/// Build the body of a PAX extended header.
///
/// Each record is `<len> <key>=<value>\n`, where `<len>` counts its own digits.
pub fn pax_payload(records: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in records {
        let base = key.len() + value.len() + 3; // ' ' + '=' + '\n'
        let mut total = base + 1;
        loop {
            let next = base + decimal_len(total);
            if next == total {
                break;
            }
            total = next;
        }
        out.extend_from_slice(total.to_string().as_bytes());
        out.push(b' ');
        out.extend_from_slice(key);
        out.push(b'=');
        out.extend_from_slice(value);
        out.push(b'\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_lengths_are_self_consistent() {
        for (key, value) in [
            (b"path".to_vec(), "a".repeat(300).into_bytes()),
            (b"SCHILY.xattr.security.capability".to_vec(), vec![0u8; 20]),
            (b"linkpath".to_vec(), b"target".to_vec()),
        ] {
            let payload = pax_payload(&[(key.clone(), value.clone())]);
            let text = String::from_utf8_lossy(&payload);
            let (first, rest) = text.split_once(' ').unwrap();
            let declared: usize = first.parse().unwrap();
            assert_eq!(declared, payload.len());
            assert!(rest.starts_with(String::from_utf8_lossy(&key).as_ref()));
            assert!(rest.ends_with('\n'));
        }
    }
}
