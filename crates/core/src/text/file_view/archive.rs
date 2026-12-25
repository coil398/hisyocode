use std::{ops::Range, path::Path};

use super::{read_limited, MAX_BYTES};

const MAX_ENTRIES: usize = 512;
const INVALID: &str = "ZIP を読み取れませんでした";
const UNSAFE_PATH: &str = "ZIP 内のパスを安全に開けませんでした";
const LIMIT: &str = "ZIP の表示上限を超えました";

#[derive(Debug)]
pub struct Archive {
    bytes: Vec<u8>,
    entries: Vec<ArchiveEntry>,
}

#[derive(Debug)]
pub struct ArchiveEntry {
    pub name: String,
    pub size: u64,
    pub method: u16,
    pub directory: bool,
    crc: u32,
    data: Range<usize>,
}

impl Archive {
    pub fn load(path: &Path) -> Result<Self, String> {
        Self::parse(read_limited(path, MAX_BYTES)?).map_err(str::to_owned)
    }

    pub fn parse(bytes: Vec<u8>) -> Result<Self, &'static str> {
        if bytes.len() as u64 > MAX_BYTES {
            return Err(LIMIT);
        }
        let end = bytes.len().checked_sub(22).ok_or(INVALID)?;
        let footer = (end.saturating_sub(65535)..=end)
            .rev()
            .find(|&i| {
                bytes[i..].starts_with(b"PK\x05\x06") && word(&bytes[i..], 20) as usize == end - i
            })
            .ok_or(INVALID)?;
        let tail = &bytes[footer..];
        let count = word(tail, 10) as usize;
        if count > MAX_ENTRIES {
            return Err(LIMIT);
        }
        if word(tail, 4) != 0 || word(tail, 6) != 0 || word(tail, 8) as usize != count {
            return Err(INVALID);
        }
        let start = dword(tail, 16) as usize;
        if start.checked_add(dword(tail, 12) as usize) != Some(footer) {
            return Err(INVALID);
        }
        let mut central = &bytes[start..footer];
        let mut entries = Vec::with_capacity(count);
        let mut total = 0;
        for _ in 0..count {
            let header = central
                .get(..46)
                .filter(|h| h.starts_with(b"PK\x01\x02"))
                .ok_or(INVALID)?;
            let name_len = word(header, 28) as usize;
            let end = 46 + name_len + word(header, 30) as usize + word(header, 32) as usize;
            let name_bytes = central.get(46..46 + name_len).ok_or(INVALID)?;
            let name = std::str::from_utf8(name_bytes).map_err(|_| INVALID)?;
            let directory = name.ends_with('/');
            if name.is_empty()
                || name.starts_with('/')
                || name.contains(['\\', ':'])
                || name.chars().any(char::is_control)
                || name
                    .trim_end_matches('/')
                    .split('/')
                    .any(|part| matches!(part, "" | "." | ".."))
                || (word(header, 4) >> 8 == 3 && dword(header, 38) >> 16 & 0o170000 == 0o120000)
            {
                return Err(UNSAFE_PATH);
            }
            let size = u64::from(dword(header, 24));
            total += size;
            if total > MAX_BYTES {
                return Err(LIMIT);
            }
            let method = word(header, 10);
            let flags = word(header, 8);
            if flags & 1 != 0 || word(header, 34) != 0 {
                return Err(INVALID);
            }
            let offset = dword(header, 42) as usize;
            let local = bytes[..start].get(offset..).ok_or(INVALID)?;
            let local_header = local
                .get(..30)
                .filter(|h| h.starts_with(b"PK\x03\x04"))
                .ok_or(INVALID)?;
            let data_start = offset + 30 + name_len + word(local_header, 28) as usize;
            let data_end = data_start
                .checked_add(dword(header, 20) as usize)
                .ok_or(INVALID)?;
            if word(local_header, 26) as usize != name_len
                || local.get(30..30 + name_len) != Some(name_bytes)
                || word(local_header, 6) != flags
                || word(local_header, 8) != method
                || data_end > start
            {
                return Err(INVALID);
            }
            entries.push(ArchiveEntry {
                name: name.to_owned(),
                size,
                method,
                directory,
                crc: dword(header, 16),
                data: data_start..data_end,
            });
            central = central.get(end..).ok_or(INVALID)?;
        }
        if !central.is_empty() {
            return Err(INVALID);
        }
        Ok(Self { bytes, entries })
    }

    pub fn entries(&self) -> &[ArchiveEntry] {
        &self.entries
    }

    pub fn extract(&self, index: usize) -> Result<Vec<u8>, &'static str> {
        let entry = self
            .entries
            .get(index)
            .filter(|entry| !entry.directory)
            .ok_or(INVALID)?;
        let data = &self.bytes[entry.data.clone()];
        let output = match entry.method {
            0 if data.len() as u64 == entry.size => data.to_vec(),
            0 => return Err(INVALID),
            8 => self.deflate(index)?,
            _ => return Err("ZIP の圧縮方式に対応していません"),
        };
        if output.len() as u64 != entry.size || crc32(&output) != entry.crc {
            return Err(INVALID);
        }
        Ok(output)
    }

    #[cfg(target_os = "linux")]
    fn deflate(&self, index: usize) -> Result<Vec<u8>, &'static str> {
        use std::io::Read;
        let entry = &self.entries[index];
        let mut decoder = flate2::bufread::DeflateDecoder::new(&self.bytes[entry.data.clone()]);
        let mut output = Vec::new();
        (&mut decoder)
            .take(entry.size + 1)
            .read_to_end(&mut output)
            .map_err(|_| INVALID)?;
        if decoder.total_in() != entry.data.len() as u64 {
            return Err(INVALID);
        }
        Ok(output)
    }

    #[cfg(windows)]
    fn deflate(&self, index: usize) -> Result<Vec<u8>, &'static str> {
        use futures_lite::io::AsyncReadExt;
        futures_lite::future::block_on(async {
            let zip = async_zip::base::read::mem::ZipFileReader::new(self.bytes.clone())
                .await
                .map_err(|_| INVALID)?;
            let reader = zip.reader_without_entry(index).await.map_err(|_| INVALID)?;
            let mut output = Vec::new();
            reader
                .take(self.entries[index].size + 1)
                .read_to_end(&mut output)
                .await
                .map_err(|_| INVALID)?;
            Ok(output)
        })
    }

    #[cfg(target_os = "macos")]
    fn deflate(&self, index: usize) -> Result<Vec<u8>, &'static str> {
        use libc::{c_int, c_uint, c_ulong, c_void};

        // zlib's stream ABI on macOS. A negative window size selects raw DEFLATE.
        #[repr(C)]
        struct Stream {
            next_in: *const u8,
            avail_in: c_uint,
            total_in: c_ulong,
            next_out: *mut u8,
            avail_out: c_uint,
            total_out: c_ulong,
            message: *mut libc::c_char,
            state: *mut c_void,
            alloc: Option<unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> *mut c_void>,
            free: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
            opaque: *mut c_void,
            data_type: c_int,
            adler: c_ulong,
            reserved: c_ulong,
        }

        #[link(name = "z")]
        unsafe extern "C" {
            fn zlibVersion() -> *const libc::c_char;
            fn inflateInit2_(
                stream: *mut Stream,
                window: c_int,
                version: *const libc::c_char,
                size: c_int,
            ) -> c_int;
            fn inflate(stream: *mut Stream, flush: c_int) -> c_int;
            fn inflateEnd(stream: *mut Stream) -> c_int;
        }

        let entry = &self.entries[index];
        let data = &self.bytes[entry.data.clone()];
        let mut output = vec![0; entry.size as usize + 1];
        // All-zero values represent null pointers, no callbacks and default allocator settings.
        let mut stream: Stream = unsafe { std::mem::zeroed() };
        stream.next_in = data.as_ptr();
        stream.avail_in = data.len() as c_uint;
        stream.next_out = output.as_mut_ptr();
        stream.avail_out = output.len() as c_uint;
        // The input and output remain allocated until the stream is released.
        unsafe {
            if inflateInit2_(
                &mut stream,
                -15,
                zlibVersion(),
                std::mem::size_of::<Stream>() as c_int,
            ) != 0
            {
                return Err(INVALID);
            }
            let result = inflate(&mut stream, 4); // Z_FINISH
            inflateEnd(&mut stream);
            if result != 1 || stream.avail_in != 0 {
                return Err(INVALID);
            } // Z_STREAM_END
        }
        output.truncate(stream.total_out as usize);
        Ok(output)
    }
}

fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn dword(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str, method: u16, content: &[u8], compressed: &[u8]) -> Vec<u8> {
        let mut local = Vec::from(b"PK\x03\x04");
        let mut central = Vec::from(b"PK\x01\x02");
        central.extend(20u16.to_le_bytes());
        for header in [&mut local, &mut central] {
            header.extend(20u16.to_le_bytes());
            header.extend(0u16.to_le_bytes());
            header.extend(method.to_le_bytes());
            header.extend([0; 4]);
            header.extend(crc32(content).to_le_bytes());
            header.extend((compressed.len() as u32).to_le_bytes());
            header.extend((content.len() as u32).to_le_bytes());
            header.extend((name.len() as u16).to_le_bytes());
            header.extend(0u16.to_le_bytes());
        }
        local.extend(name.bytes());
        local.extend(compressed);
        central.extend([0; 14]);
        central.extend(name.bytes());
        let mut footer = Vec::from(b"PK\x05\x06");
        footer.extend([0; 4]);
        footer.extend(1u16.to_le_bytes());
        footer.extend(1u16.to_le_bytes());
        footer.extend((central.len() as u32).to_le_bytes());
        footer.extend((local.len() as u32).to_le_bytes());
        footer.extend([0; 2]);
        local.extend(central);
        local.extend(footer);
        local
    }

    #[test]
    fn lists_and_extracts_stored_and_deflated_zip_entries() {
        let data = b"hello world";
        let stored = Archive::parse(fixture("notes/a.txt", 0, data, data)).unwrap();
        assert_eq!(stored.entries()[0].name, "notes/a.txt");
        assert_eq!(stored.entries()[0].size, 11);
        assert_eq!(stored.entries()[0].method, 0);
        assert!(!stored.entries()[0].directory);
        assert_eq!(stored.extract(0).unwrap(), data);
        let deflated = b"\xcb\x48\xcd\xc9\xc9\x57\x28\xcf\x2f\xca\x49\x01\x00";
        let archive = Archive::parse(fixture("document.txt", 8, data, deflated)).unwrap();
        assert_eq!(archive.extract(0).unwrap(), data);
        let directory = Archive::parse(fixture("notes/", 0, b"", b"")).unwrap();
        assert!(directory.entries()[0].directory);
        assert!(directory.extract(0).is_err());
    }

    #[test]
    fn rejects_unsafe_zip_names_lengths_and_bad_checksums() {
        for path in [
            "../outside",
            "folder/../outside",
            "/outside",
            "C:/outside",
            "a\\..\\outside",
        ] {
            assert_eq!(
                Archive::parse(fixture(path, 0, b"x", b"x")).unwrap_err(),
                UNSAFE_PATH
            );
        }
        let mut bytes = fixture("large.txt", 0, b"x", b"x");
        let central = 30 + "large.txt".len() + 1;
        bytes[central + 24..central + 28].copy_from_slice(&(MAX_BYTES as u32 + 1).to_le_bytes());
        assert_eq!(Archive::parse(bytes).unwrap_err(), LIMIT);
        let deflated = b"\xcb\x48\xcd\xc9\xc9\x57\x28\xcf\x2f\xca\x49\x01\x00";
        let short = Archive::parse(fixture("short.txt", 8, b"h", deflated)).unwrap();
        assert!(short.extract(0).is_err());
        let wrong_crc = Archive::parse(fixture("wrong.txt", 0, b"x", b"y")).unwrap();
        assert!(wrong_crc.extract(0).is_err());
    }
}
