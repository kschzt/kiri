//! A long stream as pieces that several threads pack and unpack. Each piece is an object of
//! its own in a store, and packed already, so that no store has to.
use anyhow::{ensure, Result};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufRead, Cursor, Read, Write},
    mem,
    panic::resume_unwind,
    path::{Path, PathBuf},
    thread::{self, Scope, ScopedJoinHandle},
    vec::IntoIter,
};
use tempfile::NamedTempFile;

/// Of the contents.
const SIZE: usize = 32 << 20;
const THREADS: usize = 4;

/// Work on a few things at once, with the results in order.
struct Ahead<'s, 'e, T> {
    scope: &'s Scope<'s, 'e>,
    running: VecDeque<ScopedJoinHandle<'s, T>>,
}
impl<'s, 'e, T: Send + 's> Ahead<'s, 'e, T> {
    fn new(scope: &'s Scope<'s, 'e>) -> Self {
        let running = VecDeque::new();
        Self { scope, running }
    }
    /// If enough is running, take `next` first.
    fn full(&self) -> bool {
        self.running.len() >= THREADS
    }
    fn start(&mut self, work: impl FnOnce() -> T + Send + 's) {
        self.running.push_back(self.scope.spawn(work));
    }
    fn next(&mut self) -> Option<T> {
        let first = self.running.pop_front()?;
        Some(first.join().unwrap_or_else(|e| resume_unwind(e)))
    }
}

/// Pack what `fill` writes into files in `dir`.
pub fn pack(
    dir: &Path,
    fill: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<Vec<NamedTempFile>> {
    thread::scope(|scope| {
        let mut to = Packing {
            dir,
            ahead: Ahead::new(scope),
            data: Vec::with_capacity(SIZE),
            made: Vec::new(),
        };
        fill(&mut to)?;
        to.cut()?;
        while let Some(piece) = to.ahead.next() {
            to.made.push(piece?);
        }
        Ok(to.made)
    })
}
struct Packing<'s, 'e> {
    dir: &'e Path,
    ahead: Ahead<'s, 'e, io::Result<NamedTempFile>>,
    data: Vec<u8>,
    made: Vec<NamedTempFile>,
}
impl Packing<'_, '_> {
    fn cut(&mut self) -> io::Result<()> {
        if self.ahead.full() {
            self.made.extend(self.ahead.next().transpose()?);
        }
        let (dir, data) = (self.dir, mem::take(&mut self.data));
        self.ahead.start(move || {
            let mut piece = NamedTempFile::new_in(dir)?;
            zstd::stream::copy_encode(&*data, &mut piece, 1)?;
            Ok(piece)
        });
        Ok(())
    }
}
impl Write for Packing<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.data.len() == SIZE {
            self.cut()?;
            self.data.reserve_exact(SIZE);
        }
        let n = buf.len().min(SIZE - self.data.len());
        self.data.extend_from_slice(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Give `read` what was packed into these files.
pub fn unpack(
    files: Vec<PathBuf>,
    read: impl FnOnce(&mut dyn BufRead) -> Result<()>,
) -> Result<()> {
    thread::scope(|scope| {
        let from = &mut Unpacking {
            left: files.into_iter(),
            ahead: Ahead::new(scope),
            data: Cursor::default(),
        };
        read(from)?;
        ensure!(from.fill_buf()?.is_empty(), "damaged entry");
        Ok(())
    })
}
struct Unpacking<'s, 'e> {
    left: IntoIter<PathBuf>,
    ahead: Ahead<'s, 'e, io::Result<Vec<u8>>>,
    data: Cursor<Vec<u8>>,
}
impl BufRead for Unpacking<'_, '_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.data.position() == self.data.get_ref().len() as u64 {
            while !self.ahead.full() {
                let Some(file) = self.left.next() else { break };
                self.ahead.start(move || {
                    let mut data = Vec::with_capacity(SIZE);
                    zstd::Decoder::new(File::open(file)?)?.read_to_end(&mut data)?;
                    Ok(data)
                });
            }
            match self.ahead.next() {
                Some(data) => self.data = Cursor::new(data?),
                None => break,
            }
        }
        self.data.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        self.data.consume(n);
    }
}
impl Read for Unpacking<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(buf)?;
        self.consume(n);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pieces_come_back_in_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for len in [0, 1, SIZE, 5 * SIZE + 7] {
            let data: Vec<u8> = (0..len).map(|i| (i >> 8) as u8 ^ (i >> 20) as u8).collect();
            let files = pack(dir.path(), |w| Ok(w.write_all(&data)?))?;
            assert_eq!(files.len(), len.div_ceil(SIZE).max(1));
            let paths = files.iter().map(|f| f.path().to_owned()).collect();
            let mut back = Vec::new();
            unpack(paths, |r| Ok(r.read_to_end(&mut back).map(drop)?))?;
            assert!(back == data, "{len}");
        }
        Ok(())
    }
}
