//! Thumbnails for the library: a frame of a video, an audio file's cover, a picture made small.
//! They're made on this machine from the finished file, on a thread of their own, and kept in
//! the cache folder; nothing is fetched. Videos, covers and most pictures need ffmpeg; JPEG and
//! PNG pictures don't. That thread also decodes them, so the window never waits on a file, and
//! only the newest [`SHOWN`] of a view are kept decoded.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::OsString,
    hash::{Hash as _, Hasher as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use haul_ipc::{State, TaskView};
use slint::{Rgb8Pixel, SharedPixelBuffer};

use super::library;

/// Widest a thumbnail gets, in pixels: about a grid card on a Retina screen.
const WIDTH: u32 = 480;
const CACHE_BYTES: u64 = 128 << 20;
const CACHE_FILES: usize = 4096;
/// Items of a view, newest first, that get thumbnails: about 0.4 MB each, decoded. The library
/// draws every card at once, so this bounds what a big one costs.
pub(super) const SHOWN: usize = 160;
/// Where in a video its frame is taken from, in seconds: past a fade-in.
const INTO_VIDEO: &str = "5";
/// ffmpeg gets this long per thumbnail.
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(20);
/// Pictures bigger than this aren't decoded.
const MAX_DECODE: u64 = 512 << 20;

/// What a thumbnail is made from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// A frame of a video.
    Frame,
    /// An audio file's cover picture.
    Cover,
    /// A JPEG or PNG picture, decoded here.
    Picture,
    /// Another kind of picture, through ffmpeg.
    OtherPicture,
}

#[derive(Debug)]
struct Job {
    key: u64,
    input: PathBuf,
    source: Source,
}

#[derive(Debug)]
enum Entry {
    /// The thread is reading or making it.
    Asked,
    Made(slint::Image),
    /// There's no thumbnail to be had: no ffmpeg, no cover, or the file couldn't be read.
    None,
}

/// What the thread hands back: the decoded thumbnail, or `None` when there's none.
type Done = (u64, Option<SharedPixelBuffer<Rgb8Pixel>>);

#[derive(Debug, Default)]
pub(super) struct Thumbs {
    /// `None` turns thumbnails off.
    dir: Option<PathBuf>,
    entries: RefCell<HashMap<u64, Entry>>,
    /// Asked for since the last [`Thumbs::forget_unused`].
    used: RefCell<HashSet<u64>>,
    jobs: RefCell<Option<mpsc::Sender<Job>>>,
    done: Arc<Mutex<Vec<Done>>>,
}

impl Thumbs {
    /// Isolated copies keep thumbnails beside the store. Installed copies use the platform cache.
    pub(super) fn new() -> Self {
        let dir = haul_platform::paths::Paths::isolated_home()
            .or_else(|| {
                directories::ProjectDirs::from("", "", "Haul").map(|dirs| dirs.cache_dir().to_owned())
            })
            .map(|base| base.join("thumbnails"));
        Self { dir, ..Self::default() }
    }

    /// The thumbnail of a finished task, once it's ready; asks the thread for it the first time.
    pub(super) fn get(&self, task: &TaskView) -> Option<slint::Image> {
        if task.state != State::Done || self.dir.is_none() {
            return None;
        }
        let path = task.path.as_deref()?;
        let source = source_of(task)?;
        let key = key(task, path);
        self.used.borrow_mut().insert(key);
        let mut entries = self.entries.borrow_mut();
        match entries.get(&key) {
            Some(Entry::Made(image)) => Some(image.clone()),
            Some(Entry::Asked | Entry::None) => None,
            None => {
                let asked = self.ask(Job { key, input: path.to_owned(), source });
                entries.insert(key, if asked { Entry::Asked } else { Entry::None });
                None
            }
        }
    }

    /// Takes in the thumbnails the thread finished since last time; true if there were any, so
    /// the window is drawn again.
    pub(super) fn take_made(&self) -> bool {
        let done = self.done.lock().map_or_default(|mut d| std::mem::take(&mut *d));
        let mut entries = self.entries.borrow_mut();
        let any = !done.is_empty();
        for (key, pixels) in done {
            entries.insert(key, pixels.map_or(Entry::None, |p| Entry::Made(slint::Image::from_rgb8(p))));
        }
        any
    }

    /// After drawing: past [`SHOWN`] decoded thumbnails, lets go of those nothing asked for this
    /// time. They're read from the cache again when they're needed.
    pub(super) fn forget_unused(&self) {
        let used = std::mem::take(&mut *self.used.borrow_mut());
        let mut entries = self.entries.borrow_mut();
        if entries.values().filter(|e| matches!(e, Entry::Made(_))).count() > SHOWN {
            entries.retain(|key, e| !matches!(e, Entry::Made(_)) || used.contains(key));
        }
    }

    /// Hands a job to the thumbnail thread, starting it the first time.
    fn ask(&self, job: Job) -> bool {
        let mut jobs = self.jobs.borrow_mut();
        if jobs.is_none() {
            let Some(dir) = self.dir.clone() else { return false };
            let (send, receive) = mpsc::channel::<Job>();
            let done = Arc::clone(&self.done);
            let started = std::thread::Builder::new().name("thumbnails".into()).spawn(move || {
                let ffmpeg = find_ffmpeg();
                let ready = std::fs::create_dir_all(&dir).is_ok();
                for (index, job) in receive.into_iter().enumerate() {
                    if ready && index.is_multiple_of(128) {
                        prune(&dir, CACHE_BYTES, CACHE_FILES);
                    }
                    let pixels = if ready { load(&job, &dir, ffmpeg.as_deref()) } else { None };
                    if let Ok(mut d) = done.lock() {
                        d.push((job.key, pixels));
                    }
                }
            });
            if started.is_err() {
                return false;
            }
            *jobs = Some(send);
        }
        jobs.as_ref().is_some_and(|j| j.send(job).is_ok())
    }
}

/// The thumbnail for `job`, decoded: from the cache, else made first.
fn load(job: &Job, dir: &Path, ffmpeg: Option<&Path>) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let (made, none) = paths(dir, job.key);
    if !made.is_file() {
        if none.is_file() {
            return None;
        }
        make(job, dir, ffmpeg);
    }
    let rgb = image::open(&made).ok()?.into_rgb8();
    Some(SharedPixelBuffer::clone_from_slice(rgb.as_raw(), rgb.width(), rgb.height()))
}

/// The thumbnail's file and the file that says there's none.
fn paths(dir: &Path, key: u64) -> (PathBuf, PathBuf) {
    (dir.join(format!("{key:016x}.jpg")), dir.join(format!("{key:016x}.none")))
}

/// Prunes only files produced by this cache, oldest first. Empty negative results count
/// towards the file limit too. Runs on the thumbnail worker.
fn prune(dir: &Path, max_bytes: u64, max_files: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files = Vec::new();
    let mut bytes = 0_u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        if !ours || !matches!(path.extension().and_then(|s| s.to_str()), Some("jpg" | "none")) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        bytes = bytes.saturating_add(meta.len());
        files.push((meta.modified().unwrap_or(std::time::UNIX_EPOCH), path, meta.len()));
    }
    let mut count = files.len();
    if bytes <= max_bytes && count <= max_files {
        return;
    }
    files.sort_unstable();
    for (_, path, len) in files {
        if bytes <= max_bytes && count <= max_files {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            bytes = bytes.saturating_sub(len);
            count -= 1;
        }
    }
}

/// Names a thumbnail after the file and when it was finished, so a new download under the
/// same name gets its own. (Hashes change with the toolchain; that only remakes them.)
fn key(task: &TaskView, path: &Path) -> u64 {
    let mut hash = std::hash::DefaultHasher::new();
    path.hash(&mut hash);
    task.finished_at.hash(&mut hash);
    task.size.hash(&mut hash);
    hash.finish()
}

fn source_of(task: &TaskView) -> Option<Source> {
    let name = task.display_name().to_ascii_lowercase();
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    match library::kind_of(task) {
        0 => Some(Source::Frame),
        1 => Some(Source::Cover),
        2 if matches!(ext, "jpg" | "jpeg" | "png") => Some(Source::Picture),
        // Drawn by Slint itself, from a file off the internet: not worth it for a thumbnail.
        2 if ext == "svg" => None,
        2 => Some(Source::OtherPicture),
        _ => None,
    }
}

/// Makes one thumbnail, or notes that there's none.
fn make(job: &Job, dir: &Path, ffmpeg: Option<&Path>) {
    let (out, none) = paths(dir, job.key);
    let part = out.with_extension("part");
    let made = match (job.source, ffmpeg) {
        (Source::Picture, _) => shrink(&job.input, &part),
        (Source::Frame, Some(ffmpeg)) => {
            // Short videos have no frame that far in.
            frame(ffmpeg, &job.input, &part, Some(INTO_VIDEO)) || frame(ffmpeg, &job.input, &part, None)
        }
        (Source::Cover | Source::OtherPicture, Some(ffmpeg)) => frame(ffmpeg, &job.input, &part, None),
        (_, None) => false,
    };
    let saved = made && std::fs::rename(&part, &out).is_ok();
    if !saved {
        let _ = std::fs::remove_file(&part);
        // Tried again next start if ffmpeg may be installed by then, or the file put back.
        if (ffmpeg.is_some() || job.source == Source::Picture) && job.input.is_file() {
            let _ = std::fs::write(&none, b"");
        }
    }
}

/// A JPEG or PNG picture, made at most [`WIDTH`] wide, as a JPEG.
fn shrink(input: &Path, out: &Path) -> bool {
    let shrunk = || -> Result<(), Box<dyn std::error::Error>> {
        let mut reader = image::ImageReader::open(input)?.with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MAX_DECODE);
        reader.limits(limits);
        let picture = reader.decode()?;
        let small = if picture.width().max(picture.height()) > WIDTH {
            picture.thumbnail(WIDTH, WIDTH)
        } else {
            picture
        };
        let file = std::io::BufWriter::new(std::fs::File::create(out)?);
        image::codecs::jpeg::JpegEncoder::new_with_quality(file, 82).encode_image(&small.into_rgb8())?;
        Ok(())
    };
    shrunk().is_ok()
}

/// One frame (a video's, a cover, a picture) through ffmpeg, `at` seconds in, as a JPEG at most
/// [`WIDTH`] wide.
fn frame(ffmpeg: &Path, input: &Path, out: &Path, at: Option<&str>) -> bool {
    let mut command = Command::new(ffmpeg);
    command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"]);
    if let Some(at) = at {
        command.args(["-ss", at]);
    }
    // `file:` so a name is never read as another of ffmpeg's protocols, and only files: a
    // download can be a playlist under a video's name, and its links mustn't be fetched.
    let mut file = OsString::from("file:");
    file.push(input);
    command
        .args(["-protocol_whitelist", "file"])
        .arg("-i")
        .arg(file)
        .args(["-map", "0:v:0", "-frames:v", "1", "-an", "-sn", "-dn"])
        .args([
            "-vf",
            &format!("scale='min({WIDTH},iw)':'min({WIDTH},ih)':force_original_aspect_ratio=decrease"),
            "-q:v",
            "4",
        ])
        .args(["-f", "image2", "-c:v", "mjpeg", "-update", "1"])
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else { return false };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success() && out.metadata().is_ok_and(|m| m.len() > 0),
            Ok(None) if started.elapsed() < FFMPEG_TIMEOUT => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// ffmpeg on PATH, or where package managers put it: an app started from the Finder or a
/// desktop menu doesn't get the shell's PATH.
fn find_ffmpeg() -> Option<PathBuf> {
    let name = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").map_or_default(|p| std::env::split_paths(&p).collect::<Vec<_>>());
    let usual = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from);
    path.into_iter().chain(usual).map(|dir| dir.join(&name)).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use haul_types::TaskId;

    use super::*;

    fn done(name: &str) -> TaskView {
        TaskView {
            id: TaskId(1),
            name: Some(name.into()),
            state: State::Done,
            path: Some(PathBuf::from("/nowhere").join(name)),
            finished_at: Some(100),
            ..TaskView::default()
        }
    }

    #[test]
    fn only_videos_audio_and_pictures_get_one() {
        assert_eq!(source_of(&done("talk.mp4")), Some(Source::Frame));
        assert_eq!(source_of(&done("song.flac")), Some(Source::Cover));
        assert_eq!(source_of(&done("photo.JPG")), Some(Source::Picture));
        assert_eq!(source_of(&done("photo.webp")), Some(Source::OtherPicture));
        assert_eq!(source_of(&done("logo.svg")), None);
        assert_eq!(source_of(&done("notes.pdf")), None);
        assert_eq!(source_of(&done("disk.iso")), None);
    }

    #[test]
    fn a_new_download_under_the_same_name_gets_its_own() {
        let first = done("talk.mp4");
        let again = TaskView { finished_at: Some(200), ..first.clone() };
        let path = Path::new("/nowhere/talk.mp4");
        assert_eq!(key(&first, path), key(&first.clone(), path));
        assert_ne!(key(&first, path), key(&again, path));
    }

    #[test]
    fn pictures_are_made_small_without_ffmpeg() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("big.png");
        image::RgbImage::from_pixel(1600, 900, image::Rgb([40, 90, 200])).save(&input).unwrap();
        let job = Job { key: 7, input, source: Source::Picture };
        let small = load(&job, dir.path(), None).unwrap();
        assert_eq!((small.width(), small.height()), (WIDTH, 270));
        let (out, none) = paths(dir.path(), 7);
        assert!(out.is_file() && !none.exists());
        // Read back from the cache the next time, even with the picture gone.
        std::fs::remove_file(&job.input).unwrap();
        assert!(load(&job, dir.path(), None).is_some());
    }

    #[test]
    fn past_the_cap_only_what_was_drawn_stays_decoded() {
        let thumbs = Thumbs { dir: Some(PathBuf::from("/nowhere")), ..Thumbs::default() };
        let pixel = || Some(SharedPixelBuffer::<Rgb8Pixel>::new(1, 1));
        let made = |n: usize| (0..n as u64).map(|k| (k, pixel())).collect::<Vec<_>>();
        let decoded = || thumbs.entries.borrow().values().filter(|e| matches!(e, Entry::Made(_))).count();
        // Up to the cap, nothing is let go.
        *thumbs.done.lock().unwrap() = made(SHOWN);
        assert!(thumbs.take_made());
        thumbs.forget_unused();
        assert_eq!(decoded(), SHOWN);
        // Past it, only those asked for since the last drawing stay.
        *thumbs.done.lock().unwrap() = made(SHOWN + 5);
        thumbs.take_made();
        thumbs.used.borrow_mut().extend([1, 2, 3]);
        thumbs.forget_unused();
        assert_eq!(decoded(), 3);
        assert!(!thumbs.take_made());
    }

    #[test]
    fn prunes_only_its_old_cache_entries_by_size_and_count() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("holiday.jpg");
        std::fs::write(&other, b"original").unwrap();
        let (old, _) = paths(dir.path(), 1);
        let (recent, _) = paths(dir.path(), 2);
        let (_, missing) = paths(dir.path(), 3);
        for (i, path) in [&old, &recent, &missing].into_iter().enumerate() {
            std::fs::write(path, if i == 2 { &b""[..] } else { &b"jpeg"[..] }).unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(60 + i as u64))
                .unwrap();
        }
        prune(dir.path(), 4, 2);
        assert!(!old.exists());
        assert!(recent.is_file() && missing.is_file());
        prune(dir.path(), 4, 1);
        assert!(!recent.exists());
        assert!(missing.is_file());
        assert_eq!(std::fs::read(other).unwrap(), b"original");
    }

    #[test]
    fn what_cant_be_read_is_noted_and_not_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("broken.jpg");
        std::fs::write(&input, b"not a picture").unwrap();
        make(&Job { key: 8, input, source: Source::Picture }, dir.path(), None);
        assert!(paths(dir.path(), 8).1.is_file());
        // A video without ffmpeg isn't noted: it's made once ffmpeg is there.
        let video = dir.path().join("talk.mp4");
        std::fs::write(&video, b"").unwrap();
        make(&Job { key: 9, input: video, source: Source::Frame }, dir.path(), None);
        assert!(!paths(dir.path(), 9).1.exists());
        // Nor is a file that's gone: it may be put back.
        let gone = dir.path().join("gone.png");
        make(&Job { key: 10, input: gone, source: Source::Picture }, dir.path(), None);
        assert!(!paths(dir.path(), 10).1.exists());
    }
}
