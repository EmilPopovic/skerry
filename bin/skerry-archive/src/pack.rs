// SPDX-License-Identifier: Apache-2.0
//! Making an archive: a zip, or a tar behind gzip, out of entries of one folder.
//!
//! **[ADR 0047](../../../docs/adr/0047-an-archive-is-packed-by-the-same-child-writing-one-file.md).**
//! The host has made the archive empty under a free name, and this process may
//! write that file and nothing else. Every entry is walked without following a
//! link, so what goes in is what is under the names given and never something a
//! link inside them points at.
//!
//! # The two writers
//!
//! **A tar is ustar, with a pax record for what ustar cannot hold** — a path
//! past its 255 bytes, a link target past 100, a file of 8 GiB or more. pax is
//! what GNU tar and bsdtar both read, and what our own reader reads back.
//!
//! **A zip is deflate, with Zip64 where a number overflows.** Each local header
//! is written before its data and its sizes patched in place after, so nothing
//! needs a data descriptor; a file large enough that its sizes might overflow is
//! given the Zip64 field up front, because a local header cannot grow once the
//! data is behind it.

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::Path;

use rustix::fs::{Dir, Mode, OFlags};
use sk_preview::archive::{Progress, Refusal};

/// What a pack failed at: the reason, and the entry that caused it.
pub type Failed = (Refusal, String);

/// How the archive is laid out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    /// A zip of deflated entries.
    Zip,
    /// A ustar archive behind gzip.
    TarGz,
}

/// One thing found under the names given.
enum Found {
    /// A directory, which goes in as its own entry so an empty one survives.
    Directory,
    /// A file, with the size it had when it was found.
    File(u64),
    /// A symbolic link, and what it points at.
    Link(Vec<u8>),
}

/// What an entry is, apart from its bytes.
struct Facts {
    /// The path inside the archive, `/`-separated, with no trailing separator.
    path: Vec<u8>,
    /// The permission bits.
    mode: u32,
    /// Seconds since the epoch.
    mtime: i64,
    uid: u32,
    gid: u32,
    found: Found,
}

/// How much has gone in, and how much was passed over.
#[derive(Default)]
pub struct Packed {
    /// Entries and bytes written.
    pub written: Progress,
    /// Devices, fifos and sockets, which no archive here can carry.
    pub skipped: u64,
}

/// Writes `names` — each an entry of `from` — into `out`.
///
/// `tell` is called after each entry with how far the pack has got, and
/// throttles for itself. `own` is the archive's device and inode, passed over if
/// a walk meets it, so an archive is never packed into itself.
pub fn pack(
    shape: Shape,
    out: File,
    from: &Path,
    names: &[String],
    tell: &mut dyn FnMut(Progress),
) -> Result<Packed, Failed> {
    let own = out.metadata().map(|it| (it.dev(), it.ino())).ok();
    let mut packed = Packed::default();
    let mut writer = match shape {
        Shape::Zip => Writer::Zip(ZipWriter::new(out)),
        Shape::TarGz => Writer::Tar(TarWriter::new(out)),
    };
    for name in names {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err((Refusal::Unreadable, name.clone()));
        }
        walk(&from.join(name), name.as_bytes(), own, &mut |path, facts| {
            if let Some(facts) = facts {
                let bytes = writer.add(path, &facts)?;
                packed.written.entries += 1;
                packed.written.bytes += bytes;
                tell(packed.written);
            } else {
                packed.skipped += 1;
            }
            Ok(())
        })?;
    }
    writer.finish()?;
    Ok(packed)
}

/// What [`walk`] calls for each thing it finds.
type Visit<'a> = dyn FnMut(&Path, Option<Facts>) -> Result<(), Failed> + 'a;

/// Visits `path` and everything under it, in name order, never through a link.
///
/// `visit` is given `None` for something no archive here carries.
fn walk(
    path: &Path,
    inside: &[u8],
    own: Option<(u64, u64)>,
    visit: &mut Visit<'_>,
) -> Result<(), Failed> {
    let unreadable = || (Refusal::Unreadable, String::from_utf8_lossy(inside).into_owned());
    let facts = std::fs::symlink_metadata(path).map_err(|_| unreadable())?;
    if own == Some((facts.dev(), facts.ino())) {
        return Ok(());
    }
    let kind = facts.file_type();
    let found = if kind.is_dir() {
        Found::Directory
    } else if kind.is_file() {
        Found::File(facts.len())
    } else if kind.is_symlink() {
        let target = std::fs::read_link(path).map_err(|_| unreadable())?;
        Found::Link(target.as_os_str().as_bytes().to_vec())
    } else {
        return visit(path, None);
    };
    let directory = matches!(found, Found::Directory);
    visit(
        path,
        Some(Facts {
            path: inside.to_vec(),
            mode: facts.mode() & 0o777,
            mtime: facts.mtime(),
            uid: facts.uid(),
            gid: facts.gid(),
            found,
        }),
    )?;
    if !directory {
        return Ok(());
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let opened = rustix::fs::open(path, flags, Mode::empty()).map_err(|_| unreadable())?;
    let listing = Dir::read_from(&opened).map_err(|_| unreadable())?;
    let mut children: Vec<std::ffi::OsString> = listing
        .filter_map(Result::ok)
        .map(|entry| std::ffi::OsStr::from_bytes(entry.file_name().to_bytes()).to_owned())
        .filter(|name| name != "." && name != "..")
        .collect();
    // **Name order**, so the same folder packs to the same bytes twice — which
    // `getdents` order does not promise.
    children.sort();
    for child in children {
        let mut deeper = inside.to_vec();
        deeper.push(b'/');
        deeper.extend_from_slice(child.as_bytes());
        walk(&path.join(&child), &deeper, own, visit)?;
    }
    Ok(())
}

/// One writer or the other, so the walk does not care which.
enum Writer {
    Zip(ZipWriter),
    Tar(TarWriter),
}

impl Writer {
    /// Writes one entry, and returns how many of its bytes were file data.
    fn add(&mut self, path: &Path, facts: &Facts) -> Result<u64, Failed> {
        let named = |refusal| (refusal, String::from_utf8_lossy(&facts.path).into_owned());
        let source = match facts.found {
            Found::File(_) => Some(File::open(path).map_err(|_| named(Refusal::Unreadable))?),
            Found::Directory | Found::Link(_) => None,
        };
        match self {
            Self::Zip(zip) => zip.add(facts, source).map_err(named),
            Self::Tar(tar) => tar.add(facts, source).map_err(named),
        }
    }

    fn finish(self) -> Result<(), Failed> {
        let ended = |refusal| (refusal, String::new());
        match self {
            Self::Zip(zip) => zip.finish().map_err(ended),
            Self::Tar(tar) => tar.finish().map_err(ended),
        }
    }
}

/// A read error is the source's fault and a write error is the disk's.
fn copy(from: &mut impl Read, to: &mut impl Write, most: u64) -> Result<u64, Refusal> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    while total < most {
        let want = usize::try_from((most - total).min(buffer.len() as u64)).unwrap_or(0);
        let read = from.read(&mut buffer[..want]).map_err(|_| Refusal::Unreadable)?;
        if read == 0 {
            break;
        }
        to.write_all(&buffer[..read]).map_err(|_| Refusal::NoRoom)?;
        total += read as u64;
    }
    Ok(total)
}

// ---- tar ----

/// A ustar stream behind gzip.
struct TarWriter {
    out: flate2::write::GzEncoder<BufWriter<File>>,
}

/// The largest size ustar's eleven octal digits hold.
const USTAR_SIZE: u64 = 0o777_7777_7777;

impl TarWriter {
    fn new(out: File) -> Self {
        let buffered = BufWriter::with_capacity(256 * 1024, out);
        Self { out: flate2::write::GzEncoder::new(buffered, flate2::Compression::default()) }
    }

    fn add(&mut self, facts: &Facts, source: Option<File>) -> Result<u64, Refusal> {
        let (kind, size, link): (u8, u64, &[u8]) = match &facts.found {
            Found::Directory => (b'5', 0, b""),
            Found::File(size) => (b'0', *size, b""),
            Found::Link(target) => (b'2', 0, target),
        };
        let mut path = facts.path.clone();
        if kind == b'5' {
            path.push(b'/');
        }
        let (prefix, name) = split_ustar(&path).unwrap_or((&[], &[]));
        let mut pax = Vec::new();
        if name.is_empty() {
            pax_record(&mut pax, "path", &path);
        }
        if link.len() > 100 {
            pax_record(&mut pax, "linkpath", link);
        }
        if size > USTAR_SIZE {
            pax_record(&mut pax, "size", size.to_string().as_bytes());
        }
        if !pax.is_empty() {
            let mut label = b"PaxHeader/".to_vec();
            label.extend_from_slice(&path[path.len().saturating_sub(80)..]);
            let header =
                header(&label[..label.len().min(100)], &[], b'x', pax.len() as u64, facts, b"");
            self.write(&header)?;
            self.write(&pax)?;
            self.pad(pax.len() as u64)?;
        }
        let short_link = if link.len() > 100 { &link[..0] } else { link };
        let fitted = if name.is_empty() { &path[..path.len().min(100)] } else { name };
        self.write(&header(fitted, prefix, kind, size.min(USTAR_SIZE), facts, short_link))?;
        let Some(mut source) = source else { return Ok(0) };
        let copied = copy(&mut source, &mut self.out, size)?;
        // **A file that shrank while it was read is padded to the size its
        // header already promised**, because a tar cannot take a size back: a
        // short entry would put the next header in the middle of this one.
        if copied < size {
            let zeros = vec![0u8; 64 * 1024];
            let mut owed = size - copied;
            while owed > 0 {
                let now = owed.min(zeros.len() as u64);
                self.write(&zeros[..usize::try_from(now).unwrap_or(0)])?;
                owed -= now;
            }
        }
        self.pad(size)?;
        Ok(copied)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Refusal> {
        self.out.write_all(bytes).map_err(|_| Refusal::NoRoom)
    }

    /// Zeros to the next 512-byte boundary after `size` bytes of data.
    fn pad(&mut self, size: u64) -> Result<(), Refusal> {
        let over = usize::try_from(size % 512).unwrap_or(0);
        if over > 0 {
            self.write(&[0u8; 512][..512 - over])?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), Refusal> {
        self.write(&[0u8; 1024])?;
        let buffered = self.out.finish().map_err(|_| Refusal::NoRoom)?;
        let file = buffered.into_inner().map_err(|_| Refusal::NoRoom)?;
        file.sync_all().map_err(|_| Refusal::NoRoom)
    }
}

/// Splits a path into ustar's 155-byte prefix and 100-byte name, at a
/// separator. `None` where no split fits, which is a pax `path`.
fn split_ustar(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if path.len() <= 100 {
        return Some((&[], path));
    }
    // The name keeps a directory's trailing separator, so the split is at a
    // separator before it.
    let searched = &path[..path.len() - 1];
    searched
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, byte)| **byte == b'/')
        .map(|(at, _)| (&path[..at], &path[at + 1..]))
        .find(|(prefix, name)| prefix.len() <= 155 && name.len() <= 100 && !name.is_empty())
}

/// One pax record: `<length> <key>=<value>\n`, where the length counts itself.
fn pax_record(out: &mut Vec<u8>, key: &str, value: &[u8]) {
    let body = key.len() + value.len() + 3;
    let mut length = body + body.to_string().len();
    if length.to_string().len() != body.to_string().len() {
        length = body + length.to_string().len();
    }
    out.extend_from_slice(length.to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(key.as_bytes());
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(b'\n');
}

/// A ustar header block.
fn header(
    name: &[u8],
    prefix: &[u8],
    kind: u8,
    size: u64,
    facts: &Facts,
    link: &[u8],
) -> [u8; 512] {
    let mut block = [0u8; 512];
    block[..name.len()].copy_from_slice(name);
    octal(&mut block[100..108], u64::from(facts.mode));
    octal(&mut block[108..116], u64::from(facts.uid).min(0o777_7777));
    octal(&mut block[116..124], u64::from(facts.gid).min(0o777_7777));
    octal(&mut block[124..136], size);
    octal(&mut block[136..148], u64::try_from(facts.mtime).unwrap_or(0).min(USTAR_SIZE));
    block[156] = kind;
    block[157..157 + link.len()].copy_from_slice(link);
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    block[345..345 + prefix.len()].copy_from_slice(prefix);
    // The checksum is taken with its own field read as eight spaces.
    block[148..156].copy_from_slice(b"        ");
    let sum: u64 = block.iter().map(|byte| u64::from(*byte)).sum();
    octal(&mut block[148..155], sum);
    block[155] = b' ';
    block
}

/// `value` in octal, zero-padded to fill `field` less its terminating NUL.
fn octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    let text = text.as_bytes();
    field[..digits].copy_from_slice(&text[text.len() - digits..]);
    field[digits] = 0;
}

// ---- zip ----

/// A zip, written front to back with each local header patched behind it.
struct ZipWriter {
    out: BufWriter<File>,
    /// Bytes written so far, which is where the next local header goes.
    at: u64,
    /// The central directory, built as the entries go in.
    central: Vec<u8>,
    count: u64,
}

/// A size past which a file's local header carries Zip64 from the start.
///
/// **Below four gigabytes by a margin deflate cannot cross**: a local header is
/// written before its data, and a stored block costs five bytes per 64 KiB, so a
/// file this size can come out of deflate at most 20 MB larger. 3.75 GiB leaves
/// 256 MiB.
const ZIP64_FROM: u64 = 0xF000_0000;

const FULL: u32 = 0xFFFF_FFFF;

impl ZipWriter {
    fn new(out: File) -> Self {
        Self {
            out: BufWriter::with_capacity(256 * 1024, out),
            at: 0,
            central: Vec::new(),
            count: 0,
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Refusal> {
        self.out.write_all(bytes).map_err(|_| Refusal::NoRoom)?;
        self.at += bytes.len() as u64;
        Ok(())
    }

    fn add(&mut self, facts: &Facts, source: Option<File>) -> Result<u64, Refusal> {
        let entry = Entry::of(facts, self.at);
        self.write(&entry.local())?;
        let mut crc = crc32fast::Hasher::new();
        let (raw, packed) = match (&facts.found, source) {
            (Found::Link(target), _) => {
                crc.update(target);
                self.write(target)?;
                (target.len() as u64, target.len() as u64)
            }
            (Found::File(size), Some(mut source)) => self.deflate(&mut source, *size, &mut crc)?,
            _ => (0, 0),
        };
        let crc = crc.finalize();
        if !entry.wide && (raw >= u64::from(FULL) || packed >= u64::from(FULL)) {
            // A file that grew past four gigabytes after it was looked at, into
            // a local header that has no room to say so.
            return Err(Refusal::Unsupported);
        }
        self.out.flush().map_err(|_| Refusal::NoRoom)?;
        entry.patch(self.out.get_ref(), crc, raw, packed)?;
        entry.central(&mut self.central, crc, raw, packed);
        self.count += 1;
        Ok(if matches!(facts.found, Found::File(_)) { raw } else { 0 })
    }

    /// Deflates `size` bytes of `source` onto the end. The bytes read and the
    /// bytes written.
    fn deflate(
        &mut self,
        source: &mut File,
        size: u64,
        crc: &mut crc32fast::Hasher,
    ) -> Result<(u64, u64), Refusal> {
        let mut counting = Counting { inner: &mut self.out, count: 0 };
        let mut deflating =
            flate2::write::DeflateEncoder::new(&mut counting, flate2::Compression::default());
        let mut hashing = Hashing { inner: &mut deflating, crc };
        let raw = copy(source, &mut hashing, size)?;
        deflating.finish().map_err(|_| Refusal::NoRoom)?;
        let written = counting.count;
        self.at += written;
        Ok((raw, written))
    }

    fn finish(mut self) -> Result<(), Refusal> {
        let directory_at = self.at;
        let central = std::mem::take(&mut self.central);
        self.write(&central)?;
        let size = central.len() as u64;
        let wide =
            self.count >= 0xFFFF || directory_at >= u64::from(FULL) || size >= u64::from(FULL);
        if wide {
            let end_at = self.at;
            let mut end = Vec::with_capacity(76);
            end.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
            end.extend_from_slice(&44u64.to_le_bytes());
            end.extend_from_slice(&((3u16 << 8) | 63).to_le_bytes());
            end.extend_from_slice(&45u16.to_le_bytes());
            end.extend_from_slice(&0u32.to_le_bytes());
            end.extend_from_slice(&0u32.to_le_bytes());
            end.extend_from_slice(&self.count.to_le_bytes());
            end.extend_from_slice(&self.count.to_le_bytes());
            end.extend_from_slice(&size.to_le_bytes());
            end.extend_from_slice(&directory_at.to_le_bytes());
            end.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
            end.extend_from_slice(&0u32.to_le_bytes());
            end.extend_from_slice(&end_at.to_le_bytes());
            end.extend_from_slice(&1u32.to_le_bytes());
            self.write(&end)?;
        }
        let count16 = u16::try_from(self.count).unwrap_or(0xFFFF);
        let mut end = Vec::with_capacity(22);
        end.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        end.extend_from_slice(&count16.to_le_bytes());
        end.extend_from_slice(&count16.to_le_bytes());
        end.extend_from_slice(&u32::try_from(size).unwrap_or(FULL).to_le_bytes());
        end.extend_from_slice(&u32::try_from(directory_at).unwrap_or(FULL).to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        self.write(&end)?;
        let file = self.out.into_inner().map_err(|_| Refusal::NoRoom)?;
        file.sync_all().map_err(|_| Refusal::NoRoom)
    }
}

/// One zip entry's header fields, which the local header and the central
/// record share.
struct Entry {
    name: Vec<u8>,
    flags: u16,
    method: u16,
    time: u16,
    date: u16,
    /// The unix mode and type, for the high half of the external attributes.
    unix: u32,
    /// Whether the local header carries Zip64 from the start.
    wide: bool,
    directory: bool,
    mtime: i64,
    /// Where its local header is.
    start: u64,
}

impl Entry {
    fn of(facts: &Facts, start: u64) -> Self {
        let mut name = facts.path.clone();
        let (unix, deflate, wide) = match &facts.found {
            Found::Directory => {
                name.push(b'/');
                (0o040_000 | facts.mode, false, false)
            }
            Found::File(size) => (0o100_000 | facts.mode, true, *size >= ZIP64_FROM),
            Found::Link(_) => (0o120_000 | 0o777, false, false),
        };
        // **Bit 11 says the name is UTF-8.** A name that is not is written as
        // its bytes with the bit clear, which is what every zip did before the
        // bit existed and what a reader then takes as its own code page.
        let flags = if std::str::from_utf8(&name).is_ok() { 1 << 11 } else { 0 };
        let (time, date) = dos_time(facts.mtime);
        Self {
            name,
            flags,
            method: if deflate { 8 } else { 0 },
            time,
            date,
            unix,
            wide,
            directory: matches!(facts.found, Found::Directory),
            mtime: facts.mtime,
            start,
        }
    }

    /// The local header, with the CRC and the sizes left as zeros to patch.
    fn local(&self) -> Vec<u8> {
        let mut local = Vec::with_capacity(30 + self.name.len() + 29);
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&(if self.wide { 45u16 } else { 20 }).to_le_bytes());
        local.extend_from_slice(&self.flags.to_le_bytes());
        local.extend_from_slice(&self.method.to_le_bytes());
        local.extend_from_slice(&self.time.to_le_bytes());
        local.extend_from_slice(&self.date.to_le_bytes());
        local.extend_from_slice(&[0u8; 12]);
        local.extend_from_slice(&(self.name.len() as u16).to_le_bytes());
        let extra_length: u16 = 9 + if self.wide { 20 } else { 0 };
        local.extend_from_slice(&extra_length.to_le_bytes());
        local.extend_from_slice(&self.name);
        local.extend_from_slice(&stamp(self.mtime));
        if self.wide {
            local.extend_from_slice(&0x0001u16.to_le_bytes());
            local.extend_from_slice(&16u16.to_le_bytes());
            local.extend_from_slice(&[0u8; 16]);
        }
        local
    }

    /// Writes the CRC and the sizes into the local header behind the data.
    fn patch(&self, file: &File, crc: u32, raw: u64, packed: u64) -> Result<(), Refusal> {
        let mut sizes = Vec::with_capacity(12);
        sizes.extend_from_slice(&crc.to_le_bytes());
        if self.wide {
            sizes.extend_from_slice(&FULL.to_le_bytes());
            sizes.extend_from_slice(&FULL.to_le_bytes());
        } else {
            sizes.extend_from_slice(&(packed as u32).to_le_bytes());
            sizes.extend_from_slice(&(raw as u32).to_le_bytes());
        }
        file.write_all_at(&sizes, self.start + 14).map_err(|_| Refusal::NoRoom)?;
        if self.wide {
            let mut field = Vec::with_capacity(16);
            field.extend_from_slice(&raw.to_le_bytes());
            field.extend_from_slice(&packed.to_le_bytes());
            let at = self.start + 30 + self.name.len() as u64 + 9 + 4;
            file.write_all_at(&field, at).map_err(|_| Refusal::NoRoom)?;
        }
        Ok(())
    }

    /// Appends the central record, with Zip64 holding whichever numbers
    /// overflowed.
    fn central(&self, central: &mut Vec<u8>, crc: u32, raw: u64, packed: u64) {
        let mut wide_field = Vec::new();
        let mut narrow = |value: u64| {
            if value >= u64::from(FULL) {
                wide_field.extend_from_slice(&value.to_le_bytes());
                FULL
            } else {
                value as u32
            }
        };
        let raw32 = narrow(raw);
        let packed32 = narrow(packed);
        let start32 = narrow(self.start);
        let mut extra = stamp(self.mtime).to_vec();
        if !wide_field.is_empty() {
            extra.extend_from_slice(&0x0001u16.to_le_bytes());
            extra.extend_from_slice(&(wide_field.len() as u16).to_le_bytes());
            extra.extend_from_slice(&wide_field);
        }
        let needed = if wide_field.is_empty() && !self.wide { 20u16 } else { 45 };
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        // Made by Unix (3), version 6.3, so the high half of the external
        // attributes is read as a mode.
        central.extend_from_slice(&((3u16 << 8) | 63).to_le_bytes());
        central.extend_from_slice(&needed.to_le_bytes());
        central.extend_from_slice(&self.flags.to_le_bytes());
        central.extend_from_slice(&self.method.to_le_bytes());
        central.extend_from_slice(&self.time.to_le_bytes());
        central.extend_from_slice(&self.date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&packed32.to_le_bytes());
        central.extend_from_slice(&raw32.to_le_bytes());
        central.extend_from_slice(&(self.name.len() as u16).to_le_bytes());
        central.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        let dos = if self.directory { 0x10 } else { 0 };
        central.extend_from_slice(&((self.unix << 16) | dos).to_le_bytes());
        central.extend_from_slice(&start32.to_le_bytes());
        central.extend_from_slice(&self.name);
        central.extend_from_slice(&extra);
    }
}

/// The extended-timestamp field, `UT`: the modification time to the second,
/// which the DOS fields cannot hold and every unzip on Linux prefers.
fn stamp(mtime: i64) -> [u8; 9] {
    let mut field = [0u8; 9];
    field[..2].copy_from_slice(&0x5455u16.to_le_bytes());
    field[2..4].copy_from_slice(&5u16.to_le_bytes());
    field[4] = 1;
    field[5..].copy_from_slice(&(u32::try_from(mtime).unwrap_or(0)).to_le_bytes());
    field
}

/// MS-DOS time and date, in UTC: the sandbox has no time zone to read, and the
/// `UT` field beside them is what a reader on Linux uses.
fn dos_time(mtime: i64) -> (u16, u16) {
    let days = mtime.div_euclid(86_400);
    let seconds = mtime.rem_euclid(86_400);
    // Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    if !(1980..=2107).contains(&year) {
        return (0, (1 << 5) | 1);
    }
    let time = ((seconds / 3600) << 11) | ((seconds % 3600 / 60) << 5) | ((seconds % 60) / 2);
    let date = ((year - 1980) << 9) | (month << 5) | day;
    (u16::try_from(time).unwrap_or(0), u16::try_from(date).unwrap_or(0))
}

/// Counts and passes on what deflate writes.
struct Counting<'a, W: Write> {
    inner: &'a mut W,
    count: u64,
}

impl<W: Write> Write for Counting<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.count += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Takes the CRC of what it passes on to deflate, which is the file's own bytes.
struct Hashing<'a, W: Write> {
    inner: &'a mut W,
    crc: &'a mut crc32fast::Hasher,
}

impl<W: Write> Write for Hashing<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.crc.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{Shape, dos_time, pack, pax_record};
    use crate::detect::{self, Opened};
    use sk_preview::archive::Kind;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    /// What a reader found: kind, and the bytes or the link target.
    type Read = BTreeMap<String, (Kind, Vec<u8>)>;

    /// A folder with everything a pack has to get right in it: a nested file, an
    /// empty folder, a link, a name past ustar's 100 bytes and one past its 255,
    /// and a file large enough to be deflated across several blocks.
    fn tree(name: &str) -> (PathBuf, Vec<String>, Read) {
        let at = std::env::temp_dir().join(format!("skerry-pack-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&at);
        let top = at.join("from");
        let deep = format!("{}/{}", "d".repeat(90), "e".repeat(90));
        std::fs::create_dir_all(top.join("folder/empty")).unwrap();
        std::fs::create_dir_all(top.join("folder").join(&deep)).unwrap();
        std::fs::write(top.join("folder/note.txt"), b"hello").unwrap();
        let long = format!("folder/{deep}/{}.txt", "f".repeat(120));
        std::fs::write(top.join(&long), b"deep down").unwrap();
        std::os::unix::fs::symlink("note.txt", top.join("folder/link")).unwrap();
        let big: Vec<u8> =
            (0..300_000u32).map(|it| (it.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        std::fs::write(top.join("big.bin"), &big).unwrap();

        let mut wanted = Read::new();
        wanted.insert("folder".into(), (Kind::Directory, Vec::new()));
        wanted.insert("folder/empty".into(), (Kind::Directory, Vec::new()));
        wanted.insert(format!("folder/{}", "d".repeat(90)), (Kind::Directory, Vec::new()));
        wanted.insert(format!("folder/{deep}"), (Kind::Directory, Vec::new()));
        wanted.insert("folder/note.txt".into(), (Kind::File, b"hello".to_vec()));
        wanted.insert(long, (Kind::File, b"deep down".to_vec()));
        wanted.insert("folder/link".into(), (Kind::Link, b"note.txt".to_vec()));
        wanted.insert("big.bin".into(), (Kind::File, big));
        (at, vec!["folder".to_owned(), "big.bin".to_owned()], wanted)
    }

    fn packed(shape: Shape, at: &Path, names: &[String]) -> PathBuf {
        let archive = at.join(if shape == Shape::Zip { "out.zip" } else { "out.tar.gz" });
        let file = std::fs::File::create(&archive).unwrap();
        let done = pack(shape, file, &at.join("from"), names, &mut |_| {}).unwrap();
        assert_eq!(done.skipped, 0);
        assert_eq!(done.written.entries, 8);
        archive
    }

    #[test]
    fn a_zip_reads_back_as_what_was_packed() {
        let (at, names, wanted) = tree("zip");
        let archive = packed(Shape::Zip, &at, &names);
        let Ok(Opened::Zip(file)) = detect::open(&archive) else { panic!("not read as a zip") };
        let mut zip = crate::zip::Zip::read(file).unwrap();
        let mut found = Read::new();
        for which in 0..zip.entries.len() {
            let (path, kind) =
                (zip.entries[which].entry.path.clone(), zip.entries[which].entry.kind);
            let mut bytes = Vec::new();
            if kind != Kind::Directory {
                zip.extract(which, &mut bytes).unwrap();
            }
            found.insert(path.trim_end_matches('/').to_owned(), (kind, bytes));
        }
        assert_eq!(found, wanted);
        let note = zip.entries.iter().find(|it| it.entry.path == "folder/note.txt").unwrap();
        let source = std::fs::metadata(at.join("from/folder/note.txt")).unwrap();
        assert_eq!(note.mode & 0o777, std::os::unix::fs::MetadataExt::mode(&source) & 0o777);
        std::fs::remove_dir_all(&at).unwrap();
    }

    #[test]
    fn a_tar_gz_reads_back_as_what_was_packed() {
        let (at, names, wanted) = tree("tar");
        let archive = packed(Shape::TarGz, &at, &names);
        let Ok(Opened::Tar { bytes, format }) = detect::open(&archive) else {
            panic!("not read as a tar")
        };
        assert_eq!(format.name(), "tar.gz");
        let mut tar = crate::tar::Tar::over(bytes);
        let mut found = Read::new();
        while let Some(item) = tar.next().unwrap() {
            let mut bytes = Vec::new();
            tar.data(&mut |chunk| {
                bytes.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
            if item.kind == Kind::Link {
                bytes = item.link.clone().into_bytes();
            }
            found.insert(item.path.trim_end_matches('/').to_owned(), (item.kind, bytes));
        }
        assert_eq!(found, wanted);
        std::fs::remove_dir_all(&at).unwrap();
    }

    /// **The same folder packs to the same bytes twice**, which is what walking
    /// in name order rather than `getdents` order buys.
    #[test]
    fn packing_twice_gives_the_same_bytes() {
        let (at, names, _) = tree("twice");
        let first = std::fs::read(packed(Shape::Zip, &at, &names)).unwrap();
        let second = std::fs::read(packed(Shape::Zip, &at, &names)).unwrap();
        assert_eq!(first, second);
        std::fs::remove_dir_all(&at).unwrap();
    }

    /// A name that would climb out of the folder is refused, not followed.
    #[test]
    fn a_name_with_a_separator_is_refused() {
        let (at, _, _) = tree("climb");
        let file = std::fs::File::create(at.join("out.zip")).unwrap();
        for name in ["../from", "folder/note.txt", "..", ""] {
            let refused = pack(
                Shape::Zip,
                file.try_clone().unwrap(),
                &at.join("from"),
                &[name.to_owned()],
                &mut |_| {},
            );
            assert!(refused.is_err(), "{name:?} was packed");
        }
        std::fs::remove_dir_all(&at).unwrap();
    }

    /// The archive is never packed into itself, however the walk meets it.
    #[test]
    fn the_archive_is_not_packed_into_itself() {
        let (at, _, _) = tree("itself");
        let archive = at.join("from/folder/inside.zip");
        let file = std::fs::File::create(&archive).unwrap();
        let done =
            pack(Shape::Zip, file, &at.join("from"), &["folder".to_owned()], &mut |_| {}).unwrap();
        assert_eq!(done.written.entries, 7, "the archive went into itself");
        std::fs::remove_dir_all(&at).unwrap();
    }

    #[test]
    fn a_pax_record_counts_its_own_length() {
        for value in [&b"x"[..], &[b'p'; 90][..], &[b'p'; 91][..], &[b'p'; 990][..]] {
            let mut record = Vec::new();
            pax_record(&mut record, "path", value);
            let text = String::from_utf8(record.clone()).unwrap();
            let (length, _) = text.split_once(' ').unwrap();
            assert_eq!(length.parse::<usize>().unwrap(), record.len(), "{text:?}");
        }
    }

    #[test]
    fn dos_time_is_the_civil_date() {
        // 2024-02-29 13:45:58 UTC.
        let (time, date) = dos_time(1_709_214_358);
        assert_eq!((date >> 9) + 1980, 2024);
        assert_eq!((date >> 5) & 0xF, 2);
        assert_eq!(date & 0x1F, 29);
        assert_eq!((time >> 11, (time >> 5) & 0x3F, (time & 0x1F) * 2), (13, 45, 58));
    }
}
