//! Minimal read-only zip reader over a memory map: central directory only, entries
//! decompressed on demand (stored or deflate).

use anyhow::{bail, Context, Result};
use memmap2::Mmap;
use std::fs::File;
use std::path::{Path, PathBuf};

pub struct ZipArchive {
    pub path: PathBuf,
    map: Mmap,
    entries: Vec<Entry>,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: Box<str>,
    method: u16,
    compressed_size: u64,
    pub size: u64,
    local_header: u64,
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

impl ZipArchive {
    pub fn open(path: &Path) -> Result<Self> {
        let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
        // SAFETY: read-only map; jars in the Gradle cache are immutable.
        let map = unsafe { Mmap::map(&f)? };
        let entries = read_central_directory(&map).with_context(|| format!("read zip {}", path.display()))?;
        Ok(ZipArchive { path: path.to_path_buf(), map, entries })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn read(&self, idx: usize) -> Result<Vec<u8>> {
        let e = &self.entries[idx];
        let b = &self.map[..];
        let lh = e.local_header as usize;
        if lh + 30 > b.len() || u32le(b, lh) != 0x04034b50 {
            bail!("bad local header for {}", e.name);
        }
        let name_len = u16le(b, lh + 26) as usize;
        let extra_len = u16le(b, lh + 28) as usize;
        let start = lh + 30 + name_len + extra_len;
        let end = start + e.compressed_size as usize;
        if end > b.len() {
            bail!("truncated entry {}", e.name);
        }
        let data = &b[start..end];
        match e.method {
            0 => Ok(data.to_vec()),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(data, (e.size as usize).max(1) * 2 + 1024)
                .map_err(|err| anyhow::anyhow!("inflate {}: {err:?}", e.name)),
            m => bail!("unsupported compression {m} for {}", e.name),
        }
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| &*e.name == name)
    }
}

fn read_central_directory(b: &[u8]) -> Result<Vec<Entry>> {
    if b.len() < 22 {
        bail!("too small");
    }
    // Find End Of Central Directory record.
    let min = b.len().saturating_sub(22 + 65535);
    let mut eocd = None;
    let mut i = b.len() - 22;
    loop {
        if u32le(b, i) == 0x06054b50 {
            eocd = Some(i);
            break;
        }
        if i == min {
            break;
        }
        i -= 1;
    }
    let eocd = eocd.context("no end of central directory")?;
    let mut count = u16le(b, eocd + 10) as u64;
    let mut cd_offset = u32le(b, eocd + 16) as u64;
    if (count == 0xFFFF || cd_offset == 0xFFFF_FFFF) && eocd >= 20 && u32le(b, eocd - 20) == 0x07064b50 {
        let z64 = u64le(b, eocd - 20 + 8) as usize;
        if z64 + 56 <= b.len() && u32le(b, z64) == 0x06064b50 {
            count = u64le(b, z64 + 32);
            cd_offset = u64le(b, z64 + 48);
        }
    }
    let mut entries = Vec::with_capacity(count as usize);
    let mut p = cd_offset as usize;
    for _ in 0..count {
        if p + 46 > b.len() || u32le(b, p) != 0x02014b50 {
            bail!("bad central directory entry");
        }
        let method = u16le(b, p + 10);
        let mut csize = u32le(b, p + 20) as u64;
        let mut size = u32le(b, p + 24) as u64;
        let name_len = u16le(b, p + 28) as usize;
        let extra_len = u16le(b, p + 30) as usize;
        let comment_len = u16le(b, p + 32) as usize;
        let mut local = u32le(b, p + 42) as u64;
        let name = String::from_utf8_lossy(&b[p + 46..p + 46 + name_len]).into_owned();
        // zip64 extra field
        let mut x = p + 46 + name_len;
        let xend = x + extra_len;
        while x + 4 <= xend {
            let id = u16le(b, x);
            let len = u16le(b, x + 2) as usize;
            if id == 0x0001 {
                let mut q = x + 4;
                if size == 0xFFFF_FFFF {
                    size = u64le(b, q);
                    q += 8;
                }
                if csize == 0xFFFF_FFFF {
                    csize = u64le(b, q);
                    q += 8;
                }
                if local == 0xFFFF_FFFF {
                    local = u64le(b, q);
                }
            }
            x += 4 + len;
        }
        entries.push(Entry { name: name.into(), method, compressed_size: csize, size, local_header: local });
        p += 46 + name_len + extra_len + comment_len;
    }
    Ok(entries)
}
