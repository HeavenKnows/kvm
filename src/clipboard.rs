//! On-demand clipboard snapshots. Never touch OS clipboard on input hooks or
//! the network/mouse receiver thread. All decoding is size bounded.
use arboard::{Clipboard, ImageData};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, io::{Read, Write}, path::{Path, PathBuf}};

pub const MAX_BYTES: usize = 32 * 1024 * 1024;
pub const CHUNK_SIZE: usize = 16 * 1024;
const MAX_FILES: usize = 16;
const MAX_IMAGE_PIXELS: usize = (MAX_BYTES - 64) / 4;

#[derive(Serialize, Deserialize, Debug, PartialEq)]
enum Content {
    Text(String),
    Image { width: usize, height: usize, #[serde(serialize_with = "binary")] rgba: Vec<u8> },
    Files(Vec<FileData>),
}
#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct FileData { name: String, #[serde(serialize_with = "binary")] bytes: Vec<u8> }

// MessagePack integer arrays use two bytes for values >= 128. A binary
// field preserves the size budget and rmp-serde Vec<u8> reads both formats.
pub fn binary<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(bytes)
}

// Only called from a clipboard worker. AppKit needs the main queue even
// when the settings window is hidden and egui is not drawing frames.
pub fn on_platform_thread<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    #[cfg(target_os = "macos")]
    {
        let mut result = None;
        dispatch2::DispatchQueue::main().exec_sync(|| result = Some(work()));
        result.unwrap()
    }
    #[cfg(not(target_os = "macos"))]
    { work() }
}

#[cfg(target_os = "macos")]
pub fn change_count() -> Option<u64> {
    let board = objc2_app_kit::NSPasteboard::generalPasteboard();
    board.changeCount().try_into().ok()
}

#[cfg(target_os = "windows")]
pub fn change_count() -> Option<u64> {
    #[link(name = "user32")]
    extern "system" { fn GetClipboardSequenceNumber() -> u32; }
    let count = unsafe { GetClipboardSequenceNumber() };
    (count != 0).then_some(count as u64)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn change_count() -> Option<u64> { None }

fn encode(content: &Content) -> Result<Vec<u8>, String> {
    let encoded = rmp_serde::to_vec(content).map_err(|e| e.to_string())?;
    if encoded.len() > MAX_BYTES { return Err("Clipboard exceeds 32 MiB limit".into()); }
    Ok(encoded)
}
fn file_snapshot(paths: Vec<PathBuf>) -> Result<Content, String> {
    if paths.is_empty() { return Err("Empty clipboard file list".into()); }
    if paths.len() > MAX_FILES { return Err("At most 16 files can be pasted at once".into()); }
    let mut files = Vec::new();
    let mut total = 0usize;
    for path in paths {
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        // Do not follow symlinks or recursively walk folders.
        if !metadata.file_type().is_file() { return Err("Only regular files (not folders or symlinks) are supported".into()); }
        let n = usize::try_from(metadata.len()).map_err(|e| e.to_string())?;
        total = total.checked_add(n).ok_or("Clipboard file size overflow")?;
        if total > MAX_BYTES - 8192 { return Err("Files exceed 32 MiB clipboard limit".into()); }
        let name = path.file_name().and_then(|n| n.to_str())
            .filter(|n| !n.is_empty()).ok_or("Invalid file name")?.to_owned();
        // Enforce the limit even if the file grows after the metadata check.
        let mut bytes = Vec::with_capacity(n);
        std::fs::File::open(&path).and_then(|f| f.take(n as u64 + 1).read_to_end(&mut bytes))
            .map_err(|e| e.to_string())?;
        if bytes.len() != n { return Err("Clipboard file changed while being read".into()); }
        files.push(FileData { name, bytes });
    }
    Ok(Content::Files(files))
}
// Only native reads and writes run on the AppKit queue. File I/O and
// MessagePack processing stay on the connection worker.
pub enum Native {
    Text(String),
    Image(ImageData<'static>),
    Files(Vec<PathBuf>),
}

pub fn read() -> Result<Native, String> {
    let mut c = Clipboard::new().map_err(|e| e.to_string())?;
    // Files first: Finder/Explorer can offer a text fallback containing paths.
    if let Ok(paths) = c.get().file_list() {
        if !paths.is_empty() { return Ok(Native::Files(paths)); }
    }
    if let Ok(image) = c.get_image() {
        let pixels = image.width.checked_mul(image.height).ok_or("Image dimensions overflow")?;
        if pixels == 0 || pixels > MAX_IMAGE_PIXELS || image.bytes.len() != pixels * 4 {
            return Err("Image too large or malformed".into());
        }
        return Ok(Native::Image(image));
    }
    if let Ok(text) = c.get_text() {
        return Ok(Native::Text(text));
    }
    Err("Clipboard has no supported text, image, or file data".into())
}

impl Native {
    pub fn encode(self) -> Result<Vec<u8>, String> {
        encode(&match self {
            Self::Text(text) => Content::Text(text),
            Self::Image(image) => Content::Image {
                width: image.width, height: image.height, rgba: image.bytes.into_owned(),
            },
            Self::Files(paths) => file_snapshot(paths)?,
        })
    }

    pub fn install(self) -> Result<(), String> {
        let mut c = Clipboard::new().map_err(|e| e.to_string())?;
        match self {
            Self::Text(text) => c.set_text(text),
            Self::Image(image) => c.set_image(image),
            Self::Files(paths) => c.set().file_list(&paths),
        }.map_err(|e| e.to_string())
    }
}

pub fn prepare(encoded: &[u8]) -> Result<Native, String> {
    if encoded.is_empty() || encoded.len() > MAX_BYTES { return Err("Invalid clipboard size".into()); }
    let data: Content = rmp_serde::from_slice(encoded).map_err(|e| e.to_string())?;
    match data {
        Content::Text(text) => Ok(Native::Text(text)),
        Content::Image { width, height, rgba } => {
            let pixels = width.checked_mul(height).ok_or("Image dimensions overflow")?;
            if pixels == 0 || pixels > MAX_IMAGE_PIXELS || pixels.checked_mul(4) != Some(rgba.len()) {
                return Err("Invalid image dimensions or RGBA length".into());
            }
            Ok(Native::Image(ImageData { width, height, bytes: Cow::Owned(rgba) }))
        }
        Content::Files(files) => stage_files(files, &std::env::temp_dir().join("kvm-clipboard")),
    }
}

fn stage_files(files: Vec<FileData>, root: &Path) -> Result<Native, String> {
    if files.is_empty() || files.len() > MAX_FILES { return Err("Invalid file list".into()); }
    // Validate the entire batch before leaving any files on disk.
    let mut total = 0usize;
    for file in &files {
        let name = &file.name;
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', ':', '\0']) {
            return Err("Unsafe clipboard file name".into());
        }
        total = total.checked_add(file.bytes.len()).ok_or("File length overflow")?;
        if total > MAX_BYTES { return Err("Clipboard files exceed 32 MiB".into()); }
    }

    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let directory = root.join(format!("{}-{:016x}", std::process::id(), rand::random::<u64>()));
    std::fs::create_dir(&directory).map_err(|e| e.to_string())?;
    let write_batch = || -> std::io::Result<Vec<PathBuf>> {
        let mut paths = Vec::with_capacity(files.len());
        for (i, file) in files.into_iter().enumerate() {
            let mut path = directory.join(&file.name);
            let mut suffix = i;
            loop {
                match std::fs::File::create_new(&path) {
                    Ok(mut out) => {
                        out.write_all(&file.bytes)?;
                        paths.push(path);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        path = directory.join(format!("{suffix}-{}", file.name));
                        suffix += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(paths)
    };
    write_batch().map(Native::Files).map_err(|error| {
        let _ = std::fs::remove_dir_all(&directory);
        error.to_string()
    })
}

/// Reassemble a single ordered transfer. Bind authorization at Begin, not
/// End, so a screen switch cannot turn a stale transfer into a new paste.
#[derive(Default)]
pub struct Incoming(Option<(u64, usize, Vec<u8>)>);

impl Incoming {
    pub fn begin(&mut self, epoch: Option<u64>, len: u32) {
        let len = len as usize;
        self.0 = epoch.filter(|_| (1..=MAX_BYTES).contains(&len))
            .map(|epoch| (epoch, len, Vec::with_capacity(len)));
    }

    pub fn chunk(&mut self, chunk: &[u8]) {
        if let Some((_, expected, data)) = &mut self.0 {
            if chunk.is_empty() || chunk.len() > CHUNK_SIZE || chunk.len() > *expected - data.len() {
                self.0 = None;
            } else {
                data.extend_from_slice(chunk);
            }
        }
    }

    pub fn finish(&mut self) -> Option<(u64, Vec<u8>)> {
        let (epoch, expected, data) = self.0.take()?;
        (data.len() == expected).then_some((epoch, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn image_round_trip_and_invalid_dimensions() {
        let bytes = vec![0, 1, 254, 255, 255, 0, 0, 128];
        let encoded = Native::Image(ImageData {
            width: 1, height: 2, bytes: Cow::Borrowed(&[0, 1, 254, 255, 255, 0, 0, 128]),
        }).encode().unwrap();
        let Native::Image(image) = prepare(&encoded).unwrap() else { panic!() };
        assert_eq!((image.width, image.height), (1, 2));
        assert_eq!(image.bytes.as_ref(), bytes);
        for (width, height) in [(0, 2), (2, 2), (usize::MAX, 2), (1, MAX_IMAGE_PIXELS + 1)] {
            let data = Content::Image { width, height, rgba: bytes.clone() };
            assert!(prepare(&encode(&data).unwrap()).is_err());
        }
    }

    #[test]
    fn file_snapshots_reject_empty_lists_and_non_files() {
        assert!(file_snapshot(vec![]).is_err());
        assert!(file_snapshot(vec![std::env::temp_dir()]).is_err());
        assert!(file_snapshot(vec![PathBuf::new(); MAX_FILES + 1]).is_err());
    }

    #[test]
    fn invalid_transfer_cannot_be_completed_by_later_chunks() {
        let mut incoming = Incoming::default();
        for bad in [vec![], vec![1; CHUNK_SIZE + 1]] {
            incoming.begin(Some(1), 2);
            incoming.chunk(&bad);
            incoming.chunk(&[1, 2]);
            assert!(incoming.finish().is_none());
        }
        incoming.begin(Some(1), 2);
        incoming.chunk(&[1]);
        incoming.begin(Some(2), 1);
        incoming.chunk(&[2]);
        assert_eq!(incoming.finish(), Some((2, vec![2])));
    }

    #[test]
    fn encoded_text_and_file_bounds() {
        let text = encode(&Content::Text("跨平台 clipboard".into())).unwrap();
        assert_eq!(rmp_serde::from_slice::<Content>(&text).unwrap(),
            Content::Text("跨平台 clipboard".into()));
        assert!(encode(&Content::Text("x".repeat(MAX_BYTES + 1))).is_err());
    }
    #[test]
    fn chunk_reassembly_requires_complete_bounded_transfer() {
        let mut incoming = Incoming::default();
        incoming.begin(Some(7), 5);
        incoming.chunk(&[1,2]);
        incoming.chunk(&[3,4,5]);
        assert_eq!(incoming.finish(), Some((7, vec![1,2,3,4,5])));
        assert_eq!(incoming.finish(), None);
        for (epoch, size) in [(Some(1), 2), (Some(1), 4), (None, 3), (Some(1), 0),
                              (Some(1), MAX_BYTES as u32 + 1)] {
            incoming.begin(epoch, size);
            incoming.chunk(&[0,0,0]);
            assert!(incoming.finish().is_none());
        }
    }

    #[test]
    fn failed_file_batch_leaves_no_partial_files() {
        let root = std::env::temp_dir().join(format!("kvm-batch-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        for name in ["", ".", "..", "../bad", "a/b", "c:\\x", "bad\0name", &"x".repeat(1000)] {
            let files = ["ok", name].map(|name| FileData { name: name.into(), bytes: vec![1] });
            assert!(stage_files(files.into(), &root).is_err());
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        }
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn duplicate_file_names_never_overwrite_previous_files() {
        let data = Content::Files(["a", "2-a", "a"].into_iter().enumerate()
            .map(|(i, name)| FileData { name: name.into(), bytes: vec![i as u8, 255] })
            .collect());
        let Native::Files(paths) = prepare(&encode(&data).unwrap()).unwrap() else { panic!() };
        assert_eq!(paths.len(), 3);
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(std::fs::read(path).unwrap(), vec![i as u8, 255]);
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(paths[0].parent().unwrap()).unwrap();
    }

    #[test]
    fn high_bytes_fit_and_legacy_arrays_still_decode() {
        let data = Content::Image { width: 1024, height: 1, rgba: vec![255; 4096] };
        let encoded = encode(&data).unwrap();
        assert!(encoded.len() < 4096 + 64);
        assert_eq!(rmp_serde::from_slice::<Content>(&encoded).unwrap(), data);
        #[derive(Serialize)]
        enum Legacy { Files(Vec<(String, Vec<u8>)>) }
        let old = rmp_serde::to_vec(&Legacy::Files(vec![("a".into(), vec![255])])).unwrap();
        assert_eq!(rmp_serde::from_slice::<Content>(&old).unwrap(),
            Content::Files(vec![FileData { name: "a".into(), bytes: vec![255] }]));
    }
}
