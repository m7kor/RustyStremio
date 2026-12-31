use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use zip::ZipArchive;

pub const FOOTER_MAGIC: &[u8; 8] = b"STMIOINS";
pub const FOOTER_LEN: u64 = 8 + 8 + 32;
const MAX_PAYLOAD_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Payload {
    pub executable: PathBuf,
    pub offset: u64,
    pub length: u64,
    pub sha256: [u8; 32],
}

impl Payload {
    pub fn discover(executable: &Path) -> io::Result<Option<Self>> {
        let mut file = File::open(executable)?;
        let file_len = file.metadata()?.len();
        if file_len < FOOTER_LEN {
            return Ok(None);
        }
        file.seek(SeekFrom::End(-(FOOTER_LEN as i64)))?;
        let mut footer = [0u8; FOOTER_LEN as usize];
        file.read_exact(&mut footer)?;
        if &footer[..8] != FOOTER_MAGIC {
            return Ok(None);
        }
        let length = u64::from_le_bytes(footer[8..16].try_into().expect("footer length"));
        if length == 0 || length > MAX_PAYLOAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "installer payload length is invalid",
            ));
        }
        let payload_end = file_len - FOOTER_LEN;
        if length > payload_end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "installer payload exceeds file size",
            ));
        }
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&footer[16..48]);
        Ok(Some(Self {
            executable: executable.to_path_buf(),
            offset: payload_end - length,
            length,
            sha256,
        }))
    }

    pub fn verify(&self) -> io::Result<()> {
        let mut file = File::open(&self.executable)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = file.take(self.length);
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut read_total = 0u64;
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            read_total += count as u64;
            hasher.update(&buffer[..count]);
        }
        if read_total != self.length {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "installer payload is truncated",
            ));
        }
        let actual: [u8; 32] = hasher.finalize().into();
        if actual != self.sha256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "installer payload checksum mismatch",
            ));
        }
        Ok(())
    }

    pub fn extract_to(
        &self,
        destination: &Path,
        progress: &mut impl FnMut(f32, &str),
    ) -> anyhow::Result<()> {
        std::fs::create_dir_all(destination)?;
        let file = File::open(&self.executable)?;
        let reader = SectionReader::new(file, self.offset, self.length)?;
        let mut archive = ZipArchive::new(reader)?;
        let total_entries = archive.len().max(1) as f32;
        let mut extracted_total = 0u64;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            let name = entry
                .name()
                .map_err(|error| {
                    anyhow::anyhow!("installer payload has an invalid entry name: {error}")
                })?
                .into_owned();
            let Some(relative) = entry.enclosed_name() else {
                return Err(anyhow::anyhow!(
                    "installer payload contains an unsafe path: {name}"
                ));
            };
            let target = destination.join(&relative);
            if entry.is_dir() {
                std::fs::create_dir_all(&target)?;
            } else {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut output = File::create(&target)?;
                let mut copied = 0u64;
                let mut buffer = [0u8; 64 * 1024];
                loop {
                    let count = entry.read(&mut buffer)?;
                    if count == 0 {
                        break;
                    }
                    copied += count as u64;
                    extracted_total = extracted_total.saturating_add(count as u64);
                    if extracted_total > MAX_EXTRACTED_BYTES {
                        return Err(anyhow::anyhow!(
                            "installer payload exceeds the maximum extracted size"
                        ));
                    }
                    output.write_all(&buffer[..count])?;
                }
                output.flush()?;
                let _ = copied;
            }
            let fraction = ((index + 1) as f32 / total_entries).clamp(0.0, 1.0);
            progress(fraction, &format!("Extracting {name}"));
        }
        Ok(())
    }

    pub fn extract_uninstaller(&self, destination: &Path) -> io::Result<()> {
        let mut source = File::open(&self.executable)?;
        let mut target = File::create(destination)?;
        let mut prefix = (&mut source).take(self.offset);
        io::copy(&mut prefix, &mut target)?;
        target.flush()?;
        Ok(())
    }
}

pub struct SectionReader<R> {
    inner: R,
    start: u64,
    len: u64,
    pos: u64,
}

impl<R: Read + Seek> SectionReader<R> {
    pub fn new(mut inner: R, start: u64, len: u64) -> io::Result<Self> {
        inner.seek(SeekFrom::Start(start))?;
        Ok(Self {
            inner,
            start,
            len,
            pos: 0,
        })
    }
}

impl<R: Read> Read for SectionReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let remaining = (self.len - self.pos) as usize;
        let limit = buf.len().min(remaining);
        let count = self.inner.read(&mut buf[..limit])?;
        self.pos += count as u64;
        Ok(count)
    }
}

impl<R: Read + Seek> Seek for SectionReader<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let new_pos = match position {
            SeekFrom::Start(value) => value as i128,
            SeekFrom::End(value) => self.len as i128 + value as i128,
            SeekFrom::Current(value) => self.pos as i128 + value as i128,
        };
        if new_pos < 0 || new_pos > self.len as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek outside installer payload",
            ));
        }
        let new_pos = new_pos as u64;
        self.inner.seek(SeekFrom::Start(self.start + new_pos))?;
        self.pos = new_pos;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn temp_path(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "rusty-stremio-installer-test-{}-{nonce}-{label}",
            std::process::id()
        ))
    }

    fn write_packed_installer(base: &[u8], zip_bytes: &[u8]) -> (PathBuf, [u8; 32]) {
        let path = temp_path("installer.exe");
        let digest: [u8; 32] = Sha256::digest(zip_bytes).into();
        let mut file = File::create(&path).expect("create installer");
        file.write_all(base).expect("base");
        file.write_all(zip_bytes).expect("payload");
        file.write_all(FOOTER_MAGIC).expect("magic");
        file.write_all(&(zip_bytes.len() as u64).to_le_bytes())
            .expect("len");
        file.write_all(&digest).expect("hash");
        file.flush().expect("flush");
        (path, digest)
    }

    #[test]
    fn packed_payload_is_discovered_verified_and_extracted() {
        let zip_path = temp_path("payload.zip");
        {
            let file = File::create(&zip_path).expect("zip file");
            let mut writer = ZipWriter::new(file);
            writer
                .start_file("hello.txt", SimpleFileOptions::default())
                .expect("zip entry");
            writer.write_all(b"hello stremio").expect("zip write");
            writer.finish().expect("zip finish");
        }
        let zip_bytes = std::fs::read(&zip_path).expect("zip bytes");
        let (installer_path, digest) = write_packed_installer(b"BASE_EXE", &zip_bytes);
        let payload = Payload::discover(&installer_path)
            .expect("discover")
            .expect("payload present");
        assert_eq!(payload.offset, 8);
        assert_eq!(payload.length, zip_bytes.len() as u64);
        assert_eq!(payload.sha256, digest);
        payload.verify().expect("verify");

        let target = temp_path("extract-dir");
        let mut last_progress = 0.0;
        payload
            .extract_to(&target, &mut |fraction, _| last_progress = fraction)
            .expect("extract");
        assert_eq!(last_progress, 1.0);
        assert_eq!(
            std::fs::read_to_string(target.join("hello.txt")).expect("extracted"),
            "hello stremio"
        );

        let uninstaller = temp_path("uninstall.exe");
        payload
            .extract_uninstaller(&uninstaller)
            .expect("uninstaller");
        assert_eq!(std::fs::read(&uninstaller).expect("read base"), b"BASE_EXE");

        let _ = std::fs::remove_file(installer_path);
        let _ = std::fs::remove_file(zip_path);
        let _ = std::fs::remove_file(uninstaller);
        let _ = std::fs::remove_dir_all(target);
    }

    #[test]
    fn tampered_payload_fails_verification() {
        let (installer_path, _) = write_packed_installer(b"BASE", b"not-a-zip");
        let payload = Payload::discover(&installer_path)
            .expect("discover")
            .expect("payload present");
        let mut bytes = std::fs::read(&installer_path).expect("read");
        bytes[5] ^= 0xff;
        std::fs::write(&installer_path, bytes).expect("tamper");
        assert!(payload.verify().is_err());
        let _ = std::fs::remove_file(installer_path);
    }

    #[test]
    fn plain_executable_has_no_payload_footer() {
        let path = temp_path("plain.exe");
        std::fs::write(&path, b"just a normal executable").expect("write");
        assert!(Payload::discover(&path).expect("discover").is_none());
        let _ = std::fs::remove_file(path);
    }
}
