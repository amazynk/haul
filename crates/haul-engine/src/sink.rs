use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use fs4::FileExt as _;
use tokio::{
    sync::{mpsc, oneshot},
    task::spawn_blocking,
};

use crate::PartialFile;

/// Writes queued per file; bounds memory and pushes back on the network when the disk is slow.
/// Few, so the bytes are still in cache when they're copied to the page cache.
const WRITE_QUEUE: usize = 8;

/// How long a part file that's in use gets to come free. A run that was just stopped lets go of
/// the file a moment after it returns, when its writer thread has ended.
const RELEASE_WAIT: Duration = Duration::from_secs(1);
const RELEASE_POLL: Duration = Duration::from_millis(10);

/// Called on the writer thread once a write reached the OS, or failed.
pub(crate) type OnWritten = Box<dyn FnOnce(io::Result<()>) + Send>;

/// Where downloaded bytes go.
#[derive(Debug, Clone)]
pub enum Target {
    /// An exact output path. An occupied destination is reported as a conflict.
    File(PathBuf),
    /// A file in this directory, named from the server's metadata.
    Directory(PathBuf),
    /// A preferred output path. Keep both files if another file takes that name.
    Preferred(PathBuf),
    /// Counted and dropped (benchmarks).
    Discard,
}

impl Target {
    pub(crate) fn open(
        &self,
        filename: Option<&str>,
        saved: Option<&PartialFile>,
    ) -> io::Result<Option<OpenedPart>> {
        let part = match self {
            Self::Discard => return Ok(None),
            Self::File(path) => {
                if path.try_exists()? {
                    return Err(occupied(path));
                }
                let mut part = OpenedPart::claim(path, saved)?;
                part.exact = Some(path.clone());
                part
            }
            Self::Preferred(path) => OpenedPart::claim(path, saved)?,
            Self::Directory(dir) => {
                let name = filename.map(OsStr::new).and_then(leaf).unwrap_or(Path::new("download"));
                OpenedPart::claim(&dir.join(name), saved)?
            }
        };
        Ok(Some(part))
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::File(p) | Self::Preferred(p) => Some(p),
            Self::Directory(_) | Self::Discard => None,
        }
    }
}

fn leaf(name: &OsStr) -> Option<&Path> {
    let path = Path::new(name);
    (path.file_name() == Some(path.as_os_str())).then_some(path)
}

fn occupied(path: &Path) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, format!("destination already exists: {}", path.display()))
}

/// Tries `claim` until the file is no longer in use, for up to `RELEASE_WAIT`. Blocks.
fn once_released<T>(mut claim: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let give_up = Instant::now() + RELEASE_WAIT;
    loop {
        match claim() {
            Err(e) if in_use(&e) && Instant::now() < give_up => std::thread::sleep(RELEASE_POLL),
            other => return other,
        }
    }
}

/// The lock is held (Unix), or the one-writer share mode refused the open (Windows).
fn in_use(e: &io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    e.kind() == io::ErrorKind::WouldBlock
        || (cfg!(windows) && e.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // Readers can stream the part and it can be renamed, but there can only be one writer.
        options.share_mode(0x1 | 0x4);
    }
    options
}

fn with_free_name<T>(
    preferred: &Path,
    mut claim: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<(PathBuf, T)> {
    let stem = preferred
        .file_stem()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))?;
    for n in 0..10_000 {
        let path = if n == 0 {
            preferred.to_owned()
        } else {
            let mut name = stem.to_owned();
            name.push(format!(" ({n})"));
            if let Some(ext) = preferred.extension() {
                name.push(".");
                name.push(ext);
            }
            preferred.with_file_name(name)
        };
        match claim(&path) {
            Ok(value) => return Ok((path, value)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free file name"))
}

/// Moves a completed download to the first available name without replacing another file.
pub fn move_to_free_name(from: &Path, preferred: &Path) -> io::Result<PathBuf> {
    with_free_name(preferred, |path| persist(from, path)).map(|(path, ())| path)
}

fn persist(from: &Path, to: &Path) -> io::Result<()> {
    let mut part = tempfile::TempPath::try_from_path(from)?;
    // A failed rename must leave the download available for retry.
    part.disable_cleanup(true);
    part.persist_noclobber(to).map_err(|e| e.error)
}

pub fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".haulpart");
    PathBuf::from(name)
}

#[derive(Debug, Clone)]
pub(crate) enum Sink {
    File(Arc<PartFile>),
    Discard,
}

impl Sink {
    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::File(part) => Some(&part.dest),
            Self::Discard => None,
        }
    }

    pub(crate) fn binding(&self) -> Option<&PartialFile> {
        match self {
            Self::File(part) => part.binding.as_ref(),
            Self::Discard => None,
        }
    }

    /// Queues one contiguous write of `data` in order, waiting only for queue space; `done` reports
    /// the result.
    pub(crate) async fn write_at(&self, offset: u64, data: Vec<Bytes>, done: OnWritten) -> io::Result<()> {
        let Self::File(part) = self else {
            done(Ok(()));
            return Ok(());
        };
        part.writer.send(Job::Write { offset, data, done }).await.map_err(|_| writer_stopped())
    }

    /// Waits until every queued write has been handed to the OS.
    pub(crate) async fn drain(&self) -> io::Result<()> {
        let Self::File(part) = self else { return Ok(()) };
        let (tx, rx) = oneshot::channel();
        part.writer.send(Job::Barrier(tx)).await.map_err(|_| writer_stopped())?;
        rx.await.map_err(|_| writer_stopped())
    }

    pub(crate) async fn sync(&self) -> io::Result<()> {
        let Self::File(part) = self else { return Ok(()) };
        let file = Arc::clone(&part.file);
        spawn_blocking(move || file.sync_data()).await?
    }

    /// Makes the file durable and moves it to its final name.
    pub(crate) async fn finish(&self) -> io::Result<Option<PathBuf>> {
        self.drain().await?;
        let Self::File(part) = self else { return Ok(None) };
        let part = Arc::clone(part);
        spawn_blocking(move || {
            part.file.sync_all()?;
            if let Some(binding) = &part.binding
                && binding.length_at(&part.dest)?.is_none()
            {
                return Err(io::Error::other(format!("partial file was replaced: {}", part.part.display())));
            }
            if let Some(exact) = &part.exact {
                persist(&part.part, exact).map_err(|e| {
                    if e.kind() == io::ErrorKind::AlreadyExists { occupied(exact) } else { e }
                })?;
                Ok(Some(exact.clone()))
            } else {
                move_to_free_name(&part.part, &part.dest).map(Some)
            }
        })
        .await?
    }
}

/// One writer thread per file: concurrent `pwrite`s to one file contend on its inode lock.
#[derive(Debug)]
pub(crate) struct PartFile {
    file: Arc<File>,
    writer: mpsc::Sender<Job>,
    part: PathBuf,
    dest: PathBuf,
    binding: Option<PartialFile>,
    exact: Option<PathBuf>,
}

enum Job {
    Write { offset: u64, data: Vec<Bytes>, done: OnWritten },
    Barrier(oneshot::Sender<()>),
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Write { offset, data, .. } => {
                write!(f, "Write({offset}, {} bytes)", data.iter().map(Bytes::len).sum::<usize>())
            }
            Self::Barrier(_) => f.write_str("Barrier"),
        }
    }
}

fn writer_stopped() -> io::Error {
    io::Error::other("file writer stopped")
}

/// Check the existing bytes on the very handle that will write the download, before preallocation.
pub(crate) struct OpenedPart {
    dest: PathBuf,
    file: File,
    pub(crate) binding: Option<PartialFile>,
    pub(crate) len: u64,
    exact: Option<PathBuf>,
}

impl OpenedPart {
    fn claim(preferred: &Path, saved: Option<&PartialFile>) -> io::Result<Self> {
        if let Some(saved) = saved
            && let Some(name) = leaf(&saved.name)
        {
            match Self::open(preferred.with_file_name(name), &options()) {
                Ok(part) if part.binding.as_ref() == Some(saved) => return Ok(part),
                Ok(_) => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists) => {}
                Err(e) => return Err(e),
            }
        }
        let (_, part) = with_free_name(preferred, |path| {
            if path.try_exists()? {
                return Err(occupied(path));
            }
            Self::open(path.to_owned(), options().create_new(true))
        })?;
        Ok(part)
    }

    fn open(dest: PathBuf, options: &OpenOptions) -> io::Result<Self> {
        let path = part_path(&dest);
        if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
            return Err(occupied(&path));
        }
        let file = once_released(|| options.open(&path))?;
        #[cfg(unix)]
        once_released(|| Ok(file.try_lock()?))?;
        let metadata = file.metadata()?;
        let binding = PartialFile::identify(&dest, &metadata);
        Ok(Self { dest, file, binding, len: metadata.len(), exact: None })
    }

    pub(crate) fn start(self, size: Option<u64>, resume: bool) -> io::Result<Sink> {
        let Self { dest, file, binding, exact, .. } = self;
        let part = part_path(&dest);
        if !resume {
            file.set_len(0)?;
        }
        if let Some(size) = size.filter(|&s| s > 0 && file.metadata().is_ok_and(|m| m.len() < s)) {
            // Preallocation is an optimisation; filesystems without it still work. On tmpfs it
            // zero-fills every page up front (seconds per GiB) and gains nothing.
            if zero_fills(&file) {
                tracing::debug!("tmpfs: not preallocating");
            } else if file.allocate(size).is_err() {
                tracing::debug!("preallocation unsupported, using sparse file");
            }
            if file.metadata()?.len() < size {
                file.set_len(size)?;
            }
        }
        let mut direct = direct::Writer::open(&part, &file);
        let file = Arc::new(file);
        let (writer, mut queue) = mpsc::channel::<Job>(WRITE_QUEUE);
        let target = Arc::clone(&file);
        std::thread::Builder::new().name("haul-writer".into()).spawn(move || {
            while let Some(job) = queue.blocking_recv() {
                match job {
                    Job::Write { offset, data, done } => done(match &mut direct {
                        Some(d) => d.write(&target, &data, offset),
                        None => write_all_at(&target, &data, offset),
                    }),
                    Job::Barrier(reached) => {
                        let _ = reached.send(());
                    }
                }
            }
        })?;
        Ok(Sink::File(Arc::new(PartFile { file, writer, part, dest, binding, exact })))
    }
}

cfg_select! {
    target_os = "linux" => {
        fn zero_fills(file: &File) -> bool {
            const TMPFS_MAGIC: i64 = 0x0102_1994;
            #[allow(clippy::useless_conversion, reason = "f_type's width depends on the target")]
            rustix::fs::fstatfs(file).is_ok_and(|s| i64::from(s.f_type) == TMPFS_MAGIC)
        }
    }
    _ => {
        fn zero_fills(_: &File) -> bool {
            false
        }
    }
}

/// Writes that skip the page cache (`O_DIRECT`), on Linux and file systems that take them.
#[cfg(target_os = "linux")]
mod direct {
    use std::{fs::File, io, os::unix::fs::FileExt as _, path::Path};

    use bytes::Bytes;

    /// File offsets and memory for `O_DIRECT` are aligned to this (a page, which also covers
    /// 512-byte sectors).
    const ALIGN: usize = 4096;
    /// Bytes copied into the aligned buffer and written at once.
    const BUFFER: usize = 1 << 20;
    /// Less than this between the batch's first and last aligned offsets goes through the cache.
    const MIN_DIRECT: u64 = 64 << 10;

    /// A second handle on the part file opened with `O_DIRECT`, and an aligned buffer: the
    /// aligned middle of each batch is copied there and written past the page cache; the
    /// unaligned head and tail (at most a page each) go through the cache as before.
    pub(super) struct Writer {
        file: File,
        buf: Vec<u8>,
        start: usize,
    }

    impl Writer {
        /// `None` where the file system won't take `O_DIRECT` (or it gains nothing, as on tmpfs).
        pub(super) fn open(path: &Path, cached: &File) -> Option<Self> {
            use rustix::fs::{Mode, OFlags};
            // tmpfs gains nothing; a rotating disk (or one Haul can't tell) does better with the
            // cache sorting writes from many connections than with each written as it comes.
            if super::zero_fills(cached) || !solid_state(cached) {
                return None;
            }
            let flags = OFlags::WRONLY | OFlags::DIRECT | OFlags::CLOEXEC;
            let fd = rustix::fs::open(path, flags, Mode::empty())
                .inspect_err(
                    |e| tracing::debug!(error = %e, "O_DIRECT unsupported here; writing through the cache"),
                )
                .ok()?;
            let buf = vec![0; BUFFER + ALIGN];
            let start = buf.as_ptr().align_offset(ALIGN);
            (start < ALIGN).then(|| Self { file: File::from(fd), buf, start })
        }

        /// Writes `data` at `offset`: its aligned middle directly, the rest through `cached`.
        pub(super) fn write(&mut self, cached: &File, data: &[Bytes], offset: u64) -> io::Result<()> {
            let len = data.iter().map(|b| b.len() as u64).sum::<u64>();
            let end = offset + len;
            let align = ALIGN as u64;
            let (first, last) = (offset.next_multiple_of(align), end / align * align);
            if last <= first || last - first < MIN_DIRECT {
                return super::write_all_at(cached, data, offset);
            }
            // The page-straddling head and tail, through the cache.
            write_range(cached, data, offset, offset, first)?;
            write_range(cached, data, offset, last, end)?;
            let mut at = first;
            while at < last {
                let n = usize::try_from((last - at).min(BUFFER as u64)).unwrap_or(BUFFER);
                let block = &mut self.buf[self.start..self.start + n];
                gather(data, at - offset, block);
                if let Err(e) = write_all(&self.file, block, at) {
                    // A file system that only says no when written to: the cache from now on.
                    tracing::debug!(error = %e, "O_DIRECT write refused; writing through the cache");
                    return write_range(cached, data, offset, at, end);
                }
                at += n as u64;
            }
            Ok(())
        }
    }

    #[cfg(test)]
    pub(super) fn gather_for_test(data: &[Bytes], skip: u64, out: &mut [u8]) {
        gather(data, skip, out);
    }

    /// Whether `file` is on a block device that says it doesn't rotate (an SSD, `NVMe`, or LVM and
    /// RAID over them). Network and FUSE file systems have no block device here: false.
    fn solid_state(file: &File) -> bool {
        let Ok(stat) = rustix::fs::fstat(file) else { return false };
        let dev =
            format!("/sys/dev/block/{}:{}", rustix::fs::major(stat.st_dev), rustix::fs::minor(stat.st_dev));
        // A partition's queue is its disk's.
        let rotational = ["queue/rotational", "../queue/rotational"]
            .iter()
            .find_map(|q| std::fs::read_to_string(Path::new(&dev).join(q)).ok());
        rotational.is_some_and(|r| r.trim() == "0")
    }

    /// Copies the bytes from `skip` on in `data` into `out`, filling it.
    fn gather(data: &[Bytes], mut skip: u64, out: &mut [u8]) {
        let mut filled = 0;
        for chunk in data {
            if filled == out.len() {
                break;
            }
            let len = chunk.len() as u64;
            if skip >= len {
                skip -= len;
                continue;
            }
            let from = usize::try_from(skip).unwrap_or(usize::MAX);
            skip = 0;
            let take = (chunk.len() - from).min(out.len() - filled);
            out[filled..filled + take].copy_from_slice(&chunk[from..from + take]);
            filled += take;
        }
    }

    /// Writes the file range `from..to` of a batch that starts at `offset`, through `file`.
    fn write_range(file: &File, data: &[Bytes], offset: u64, from: u64, to: u64) -> io::Result<()> {
        if to <= from {
            return Ok(());
        }
        let (mut skip, mut want) = (from - offset, to - from);
        let mut parts = Vec::new();
        for chunk in data {
            let len = chunk.len() as u64;
            if skip >= len {
                skip -= len;
                continue;
            }
            let (a, n) = (skip, (len - skip).min(want));
            let (a, b) = (usize::try_from(a).unwrap_or(0), usize::try_from(a + n).unwrap_or(0));
            parts.push(chunk.slice(a..b));
            skip = 0;
            want -= n;
            if want == 0 {
                break;
            }
        }
        super::write_all_at(file, &parts, from)
    }

    fn write_all(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match file.write_at(buf, offset) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Elsewhere every write goes through the cache.
#[cfg(not(target_os = "linux"))]
mod direct {
    use std::{fs::File, io, path::Path};

    use bytes::Bytes;

    pub(super) enum Writer {}

    impl Writer {
        pub(super) fn open(_: &Path, _: &File) -> Option<Self> {
            None
        }

        pub(super) fn write(&mut self, _: &File, _: &[Bytes], _: u64) -> io::Result<()> {
            match *self {}
        }
    }
}

cfg_select! {
    unix => {
        /// One `pwritev` for the whole batch where possible: the chunks are never copied together.
        fn write_all_at(file: &File, data: &[Bytes], mut offset: u64) -> io::Result<()> {
            use std::{io::IoSlice, os::unix::fs::FileExt};
            let mut slices: Vec<IoSlice<'_>> = data.iter().map(|b| IoSlice::new(b)).collect();
            let mut bufs = &mut slices[..];
            IoSlice::advance_slices(&mut bufs, 0);
            while !bufs.is_empty() {
                match file.write_vectored_at(bufs, offset) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => {
                        offset += n as u64;
                        IoSlice::advance_slices(&mut bufs, n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }
    windows => {
        fn write_all_at(file: &File, data: &[Bytes], mut offset: u64) -> io::Result<()> {
            use std::os::windows::fs::FileExt;
            for chunk in data {
                let mut buf = &chunk[..];
                while !buf.is_empty() {
                    match file.seek_write(buf, offset)? {
                        0 => return Err(io::ErrorKind::WriteZero.into()),
                        n => {
                            buf = &buf[n..];
                            offset += n as u64;
                        }
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok() -> OnWritten {
        Box::new(|r| r.unwrap())
    }

    fn sink(dest: &Path, size: u64) -> Sink {
        Target::File(dest.to_owned()).open(None, None).unwrap().unwrap().start(Some(size), false).unwrap()
    }

    #[tokio::test]
    async fn writes_out_of_order_then_renames() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        let sink = sink(&dest, 10);
        sink.write_at(5, vec![Bytes::from_static(b"wor"), Bytes::new(), Bytes::from_static(b"ld")], ok())
            .await
            .unwrap();
        sink.write_at(0, vec![Bytes::from_static(b"hello")], ok()).await.unwrap();
        assert!(part_path(&dest).exists());
        sink.finish().await.unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"helloworld");
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn directory_target_avoids_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let target = Target::Directory(dir.path().to_owned());
        let path = |name| target.open(name, None).unwrap().unwrap().dest;
        assert_eq!(path(Some("a.tar.gz")), dir.path().join("a.tar.gz"));
        // The first one's part file reserves the name for a concurrent download.
        assert_eq!(path(Some("a.tar.gz")), dir.path().join("a.tar (1).gz"));
        fs::write(dir.path().join("a.tar (2).gz"), b"").unwrap();
        assert_eq!(path(Some("a.tar.gz")), dir.path().join("a.tar (3).gz"));
        assert_eq!(path(None), dir.path().join("download"));
    }

    #[tokio::test]
    async fn exact_output_reports_a_late_collision_and_keeps_the_part() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        let sink = sink(&dest, 4);
        sink.write_at(0, vec![Bytes::from_static(b"haul")], ok()).await.unwrap();
        fs::write(&dest, b"user file").unwrap();
        assert_eq!(sink.finish().await.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dest).unwrap(), b"user file");
        assert_eq!(fs::read(part_path(&dest)).unwrap(), b"haul");
    }

    #[tokio::test]
    async fn a_replaced_partial_is_never_published() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        let sink = sink(&dest, 4);
        fs::rename(part_path(&dest), dir.path().join("moved")).unwrap();
        fs::write(part_path(&dest), b"user file").unwrap();
        assert!(sink.finish().await.is_err());
        assert!(!dest.exists());
        assert_eq!(fs::read(part_path(&dest)).unwrap(), b"user file");
    }

    #[tokio::test]
    async fn resume_keeps_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        let target = Target::File(dest.clone());
        let binding = target.open(None, None).unwrap().unwrap().binding;
        fs::write(part_path(&dest), b"ab\0\0").unwrap();
        let sink = target.open(None, binding.as_ref()).unwrap().unwrap().start(Some(4), true).unwrap();
        sink.write_at(2, vec![Bytes::from_static(b"cd")], ok()).await.unwrap();
        sink.finish().await.unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"abcd");
    }

    #[test]
    fn a_part_still_being_let_go_of_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        let target = Target::File(dest);
        let held = target.open(None, None).unwrap().unwrap();
        let binding = held.binding.clone();
        // In use for as long as `held` lives.
        let busy = target.open(None, binding.as_ref()).err().map(|e| in_use(&e));
        assert_eq!(busy, Some(true));

        let release = std::thread::spawn(move || {
            std::thread::sleep(RELEASE_WAIT / 4);
            drop(held);
        });
        target.open(None, binding.as_ref()).unwrap().unwrap();
        release.join().unwrap();
    }

    #[tokio::test]
    async fn writes_many_small_chunks_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        // More chunks than one `pwritev` takes (IOV_MAX is 1024 on Linux).
        let byte = |i: usize| u8::try_from(i % 251).unwrap();
        let chunks: Vec<Bytes> = (0..3000).map(|i| Bytes::from(vec![byte(i); 7])).collect();
        let sink = sink(&dest, 3 + 21_000);
        sink.write_at(3, chunks, ok()).await.unwrap();
        sink.write_at(0, vec![Bytes::from_static(b"abc")], ok()).await.unwrap();
        sink.finish().await.unwrap();
        let data = fs::read(&dest).unwrap();
        assert_eq!(&data[..3], b"abc");
        assert!(data[3..].chunks(7).enumerate().all(|(i, c)| c == [byte(i); 7]));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn tmpfs_is_not_preallocated() {
        use std::os::unix::fs::MetadataExt;
        let Ok(dir) = tempfile::tempdir_in("/dev/shm") else { return };
        if !zero_fills(&File::open(dir.path()).unwrap()) {
            return;
        }
        let dest = dir.path().join("out.bin");
        let sink = sink(&dest, 256 << 20);
        let meta = fs::metadata(part_path(&dest)).unwrap();
        assert_eq!(meta.len(), 256 << 20);
        assert_eq!(meta.blocks(), 0, "sparse, not zero-filled");
        sink.write_at(0, vec![Bytes::from_static(b"x")], ok()).await.unwrap();
        sink.finish().await.unwrap();
    }

    /// Large batches at unaligned offsets, in odd-sized chunks, land byte for byte whether their
    /// middles skip the page cache (`O_DIRECT`, where the file system takes it) or not.
    #[tokio::test]
    async fn large_unaligned_batches_land_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("out.bin");
        let size: usize = 5 << 20;
        let byte = |i: usize| u8::try_from((i * 31 + i / 4099) % 251).unwrap();
        let sink = sink(&dest, size as u64);
        // Three batches meeting at unaligned offsets, written out of order; one is small.
        for (from, to) in [(3_000_001, size), (1_234, 3_000_001), (0, 1_234)] {
            let chunks: Vec<Bytes> = (from..to)
                .step_by(65_537)
                .map(|a| Bytes::from((a..(a + 65_537).min(to)).map(byte).collect::<Vec<_>>()))
                .collect();
            sink.write_at(from as u64, chunks, ok()).await.unwrap();
        }
        sink.finish().await.unwrap();
        let data = fs::read(&dest).unwrap();
        assert_eq!(data.len(), size);
        assert!(data.iter().enumerate().all(|(i, &b)| b == byte(i)), "every byte where it belongs");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gathers_across_chunks() {
        let data = [Bytes::from_static(b"abc"), Bytes::new(), Bytes::from_static(b"defgh")];
        let mut out = [0; 4];
        direct::gather_for_test(&data, 2, &mut out);
        assert_eq!(&out, b"cdef");
    }
}
