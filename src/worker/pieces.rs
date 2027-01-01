//! A long stream as pieces that several threads pack and unpack. Each piece is an object of
//! its own in a store, and packed already, so that no store has to.
use super::{
    digest::{stamp, Stamp},
    held::Contents,
};
use crate::{remote::Copying, Blob};
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeSet, VecDeque},
    fs::{self, File, Metadata},
    io::{self, BufRead, BufReader, Cursor, Read, Write},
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
/// Below this, packing a file saves no time.
pub const LARGE: u64 = 4 << 20;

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

/// What a worker packed a file into that it made.
pub struct Pieces {
    /// The worker has left them in the service.
    pub there: Vec<Blob>,
    /// The same here. They have no names, so nothing of them outlives this process.
    here: Vec<File>,
    /// The file that was made of them here, as it was then.
    whole: Stamp,
}
impl Pieces {
    pub fn new(there: Vec<Blob>, here: &[PathBuf], whole: &Path) -> Result<Self> {
        Ok(Self {
            there,
            here: here.iter().map(File::open).collect::<io::Result<_>>()?,
            whole: stamp(&fs::metadata(whole)?),
        })
    }
    /// Whether nothing has changed the file since.
    pub fn are(&self, file: &Metadata) -> bool {
        self.whole == stamp(file)
    }
    /// How many are open here.
    pub fn count(&self) -> u64 {
        self.here.len() as u64
    }
    /// The space that they take here.
    pub fn size(&self) -> u64 {
        self.there.iter().map(|b| b.size).sum()
    }
    /// One after the other they are the file, packed.
    pub fn join(&self, to: &mut File) -> io::Result<()> {
        for piece in &self.here {
            let from = Contents(piece, 0);
            io::copy(&mut BufReader::with_capacity(1 << 20, from), to)?;
        }
        Ok(())
    }
}
/// The nth piece of the file `name`.
fn piece(name: &str, n: usize) -> String {
    format!("{name}.{n}.zst")
}
/// The pieces of the file `name` that are among `there`, in order. None if it is there itself:
/// then something kept `split` from finishing.
pub fn of(name: &str, there: &BTreeSet<&str>) -> Vec<String> {
    let all = (0..).map(|n| piece(name, n));
    let all = all.take_while(|p| !there.contains(name) && there.contains(&**p));
    all.collect()
}
/// Put pieces into `to` in place of a file that is large. They can be executed if it can.
pub fn split(file: &Path, to: &Path) -> Result<()> {
    let (mut from, name) = (File::open(file)?, file.file_name().context("no name")?);
    let (m, name) = (from.metadata()?, name.to_str().context("non-UTF-8 name")?);
    if m.len() < LARGE {
        return Ok(());
    }
    for (n, p) in pack(to, |to| Ok(io::copy(&mut from, to).map(drop)?))?
        .into_iter()
        .enumerate()
    {
        p.as_file().set_permissions(m.permissions())?;
        p.persist(to.join(piece(name, n)))?;
    }
    Ok(fs::remove_file(file)?)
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
/// Make the file `to` from its pieces. An error if it is another one than `whole`.
pub fn join(files: Vec<PathBuf>, to: &Path, whole: &Blob) -> Result<()> {
    unpack(files, |from| {
        let made = Blob::read(Copying(from.take(whole.size), File::create(to)?))?;
        ensure!(made == *whole, "these are not its pieces");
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
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn several_can_read_the_same_pieces() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let here = [0, 1].map(|n| dir.path().join(n.to_string()));
        for (n, p) in here.iter().enumerate() {
            fs::write(p, vec![n as u8; 5 << 20])?;
        }
        let pieces = Pieces::new(vec![], &here, &here[0])?;
        let expected = here.map(|p| fs::read(p).unwrap()).concat();
        let read = || {
            let (pieces, to) = (&pieces, dir.path());
            let mut to = NamedTempFile::new_in(to).unwrap();
            pieces.join(to.as_file_mut()).unwrap();
            fs::read(to.path()).unwrap() == expected
        };
        thread::scope(|s| {
            let all: Vec<_> = (0..8).map(|_| s.spawn(read)).collect();
            assert!(all.into_iter().all(|t| t.join().unwrap()));
        });
        Ok(())
    }
    #[test]
    fn a_large_file_is_split_and_a_small_one_stays() -> Result<()> {
        let (dir, to) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let data: Vec<u8> = (0..SIZE + 9).map(|i| (i >> 9) as u8).collect();
        for (name, data) in [("large", &data[..]), ("small", b"x")] {
            fs::write(dir.path().join(name), data)?;
            let mode = PermissionsExt::from_mode(0o755);
            fs::set_permissions(dir.path().join(name), mode)?;
            split(&dir.path().join(name), to.path())?;
        }
        assert!(dir.path().join("small").exists() && !dir.path().join("large").exists());
        let there = ["large.0.zst", "large.1.zst", "small"].into();
        assert_eq!(of("small", &there), [""; 0]);
        assert_eq!(of("large", &["large", "large.0.zst"].into()), [""; 0]);
        let pieces = of("large", &there).into_iter().map(|n| to.path().join(n));
        let pieces: Vec<_> = pieces.collect();
        assert_eq!(fs::read_dir(to.path())?.count(), pieces.len());
        assert!(fs::metadata(&pieces[1])?.permissions().mode() & 0o111 != 0);
        let mut back = Vec::new();
        unpack(pieces, |r| Ok(r.read_to_end(&mut back).map(drop)?))?;
        assert!(back == data);
        Ok(())
    }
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
