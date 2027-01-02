//! Seek over a snapshot of a Codex JSONL file. Never collect its history or
//! join arbitrarily large lines. Only the fields used by the sensors survive.
use serde::Deserialize;
use serde_json::Value;
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const BLOCK: usize = 64 * 1024;

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Record {
    #[serde(rename = "type")]
    pub kind: Value,
    pub timestamp: Value,
    pub payload: Payload,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Payload {
    #[serde(rename = "type")]
    pub kind: Value,
    pub id: Value,
    pub rate_limits: Value,
}

pub(crate) struct Rollout {
    file: File,
    pub meta: Metadata,
}

impl Rollout {
    pub fn open(path: &Path) -> io::Result<Self> {
        // In particular, never wait for a writer on a FIFO passed by a hook.
        if !path.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let file = File::open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        Ok(Self { file, meta })
    }

    // For records crossing block boundaries, deserialize directly from a
    // bounded reader. Serde skips tool output and other unrelated fields.
    fn range(&mut self, start: u64, end: u64) -> io::Result<Option<Record>> {
        self.file.seek(SeekFrom::Start(start))?;
        let reader = BufReader::new((&mut self.file).take(end - start));
        match serde_json::from_reader(reader) {
            Ok(row) => Ok(Some(row)),
            Err(err) if err.is_io() => Err(err.into()),
            Err(_) => Ok(None),
        }
    }

    pub fn session_id(&mut self) -> io::Result<Option<String>> {
        self.file.rewind()?;
        let mut reader = BufReader::new((&mut self.file).take(self.meta.len()));
        let mut start = 0;
        loop {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                return Ok(None);
            }
            let blank = buf.iter().take_while(|b| b.is_ascii_whitespace()).count();
            let found = blank < buf.len();
            reader.consume(blank);
            start += blank as u64;
            if found {
                break;
            }
        }
        let end = start + reader.skip_until(b'\n')? as u64;
        Ok(self
            .range(start, end)?
            .filter(|row| row.kind == "session_meta")
            .and_then(|row| row.payload.id.as_str().map(str::to_owned)))
    }

    /// Visit complete byte ranges, newest first, including an unterminated
    /// last row when it is already valid JSON. 'floor' is a line boundary.
    pub fn visit(&mut self, floor: u64, mut stop: impl FnMut(Record) -> bool) -> io::Result<()> {
        let mut pos = self.meta.len();
        if pos == floor {
            return Ok(());
        }
        let mut block = vec![0; BLOCK];
        let mut end = pos;
        while pos > floor {
            let len = (pos - floor).min(BLOCK as u64) as usize;
            pos -= len as u64;
            self.file.seek(SeekFrom::Start(pos))?;
            self.file.read_exact(&mut block[..len])?;
            let mut right = len;
            while let Some(i) = block[..right].iter().rposition(|&b| b == b'\n') {
                let start = pos + i as u64 + 1;
                let row = if end > pos + len as u64 {
                    self.range(start, end)?
                } else {
                    serde_json::from_slice(&block[i + 1..right]).ok()
                };
                if row.is_some_and(&mut stop) {
                    return Ok(());
                }
                end = start - 1;
                right = i;
            }
        }
        if end > floor {
            if let Some(row) = self.range(floor, end)? {
                stop(row);
            }
        }
        Ok(())
    }

    /// Check the join before treating growth as an append. Only keep a
    /// fingerprint, never transcript bytes, between hook requests.
    pub fn boundary(&mut self, end: u64) -> io::Result<Option<[u8; 32]>> {
        use sha2::{Digest, Sha256};
        let mut buf = [0; 512];
        let len = end.min(buf.len() as u64) as usize;
        self.file.seek(SeekFrom::Start(end - len as u64))?;
        self.file.read_exact(&mut buf[..len])?;
        Ok((buf[..len].last() == Some(&b'\n')).then(|| Sha256::digest(&buf[..len]).into()))
    }
}

pub(crate) fn latest<T>(path: &Path, mut select: impl FnMut(&Record) -> Option<T>) -> Option<T> {
    let mut result = None;
    Rollout::open(path)
        .ok()?
        .visit(0, |row| {
            result = select(&row);
            result.is_some()
        })
        .ok()?;
    result
}
