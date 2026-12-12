//! Read and persist pasted images on the TUI host. A pending paste owns its temporary
//! files until the originating composer accepts them into the session's image registry.

pub(crate) mod image_job;
#[cfg(target_os = "macos")]
mod macos;
pub(crate) mod text;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod wsl_image;

use image::DynamicImage;
use image::ImageDecoder;
use image::ImageEncoder;
use image::ImageFormat;
use image::ImageReader;
use image::Limits;
use image::codecs::png::PngEncoder;
use image::codecs::webp::WebPDecoder;
use std::collections::HashMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Cursor;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use tempfile::Builder;

pub(crate) const MAX_PASTED_IMAGE_BYTES: u64 = 1024 * 1024 * 1024;

/// Hold unsent copies for the TUI session, including drafts restored by path.
#[derive(Debug, Default)]
pub(crate) struct PastedImages(Mutex<HashMap<PathBuf, (tempfile::TempPath, std::ffi::OsString)>>);

impl PastedImages {
    pub(crate) fn copy(
        &self,
        source: impl std::io::Read,
        source_path: &Path,
    ) -> std::io::Result<PathBuf> {
        let suffix = source_path
            .extension()
            .map(|extension| format!(".{}", extension.to_string_lossy()))
            .unwrap_or_default();
        Ok(self.register(Self::stage(source, &suffix, Ok)?, source_path))
    }

    // Hand off the cleanup guard before the possibly long write. A cancelled job drops it immediately.
    fn stage<T>(
        source: impl std::io::Read,
        suffix: &str,
        own: impl FnOnce(tempfile::TempPath) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let (mut tmp, path) = Builder::new()
            .prefix("codex-clipboard-")
            .suffix(suffix)
            .tempfile()?
            .into_parts();
        let owned = own(path)?;
        if std::io::copy(&mut source.take(MAX_PASTED_IMAGE_BYTES + 1), &mut tmp)?
            > MAX_PASTED_IMAGE_BYTES
        {
            return Err(std::io::Error::other("image exceeds the 1 GiB input limit"));
        }
        Ok(owned)
    }

    pub(crate) fn register_clipboard(&self, files: Vec<tempfile::TempPath>) -> Vec<PathBuf> {
        files
            .into_iter()
            .map(|file| self.register(file, Path::new("image.png")))
            .collect()
    }

    fn register(&self, tmp: tempfile::TempPath, source_path: &Path) -> PathBuf {
        let path = tmp.to_path_buf();
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                path.clone(),
                (tmp, source_path.file_name().unwrap_or_default().to_owned()),
            );
        path
    }

    /// Only publish the original basename. The staged path stays private and identifies the bytes.
    pub(crate) fn filename(&self, path: &Path) -> Option<String> {
        let images = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let name = match images.get(path) {
            Some((_, name)) => name.as_os_str(),
            None => path.file_name()?,
        };
        name.to_str().map(str::to_owned)
    }

    pub(crate) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    // The app server and saved turns can still reference a submitted path after exit.
    pub(crate) fn keep(&self, path: &Path) {
        let copy = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(path);
        if let Some((copy, _)) = copy
            && let Err(mut err) = copy.keep()
        {
            err.path.disable_cleanup(/*disable_cleanup*/ true);
            tracing::warn!("Failed to persist submitted image: {}", err.error);
        }
    }
}

#[derive(Debug, Clone)]
pub enum PasteImageError {
    ClipboardUnavailable(String),
    NoImage(String),
    ImageReadFailed(String),
    InvalidImage(String),
    EncodeFailed(String),
    IoError(String),
    TimedOut,
    #[cfg(target_os = "linux")]
    Cancelled,
}

impl PasteImageError {
    pub(crate) fn allows_text_fallback(&self) -> bool {
        matches!(self, Self::NoImage(_) | Self::ImageReadFailed(_))
    }
}

impl std::fmt::Display for PasteImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasteImageError::ClipboardUnavailable(msg) => write!(f, "clipboard unavailable: {msg}"),
            PasteImageError::NoImage(msg) => write!(f, "no image on clipboard: {msg}"),
            PasteImageError::ImageReadFailed(msg) => write!(f, "could not read image: {msg}"),
            PasteImageError::InvalidImage(msg) => write!(f, "invalid image: {msg}"),
            PasteImageError::EncodeFailed(msg) => write!(f, "could not encode image: {msg}"),
            PasteImageError::IoError(msg) => write!(f, "io error: {msg}"),
            PasteImageError::TimedOut => write!(f, "clipboard image read timed out"),
            #[cfg(target_os = "linux")]
            PasteImageError::Cancelled => write!(f, "clipboard image paste cancelled"),
        }
    }
}
impl std::error::Error for PasteImageError {}

impl From<std::io::Error> for PasteImageError {
    fn from(error: std::io::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodedImageFormat {
    Png,
    Jpeg,
    Other,
}

impl EncodedImageFormat {
    pub fn label(self) -> &'static str {
        match self {
            EncodedImageFormat::Png => "PNG",
            EncodedImageFormat::Jpeg => "JPEG",
            EncodedImageFormat::Other => "IMG",
        }
    }
}

pub(crate) const SPINE_FEEDBACK_MAX_SCREENSHOTS: usize = 3;
pub(crate) const SPINE_FEEDBACK_MAX_SCREENSHOT_BYTES: usize = 5 * 1024 * 1024;
pub(crate) const SPINE_FEEDBACK_MAX_TOTAL_SCREENSHOT_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const SPINE_FEEDBACK_MAX_SIDE: u32 = 8192;
pub(crate) const SPINE_FEEDBACK_MAX_PIXELS: u64 = 16_000_000;

const SPINE_FEEDBACK_MAX_SOURCE_BYTES: u64 = 20 * 1024 * 1024;
const SPINE_FEEDBACK_MAX_DECODE_ALLOC_BYTES: u64 = SPINE_FEEDBACK_MAX_PIXELS * 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedFeedbackScreenshot {
    pub(crate) png: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

struct CappedVecWriter {
    bytes: Vec<u8>,
    limit: usize,
    limit_exceeded: bool,
}

impl CappedVecWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            limit_exceeded: false,
        }
    }
}

impl Write for CappedVecWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.limit_exceeded = true;
            return Err(std::io::Error::other(
                "prepared feedback screenshot exceeds byte limit",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn feedback_decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(SPINE_FEEDBACK_MAX_SIDE);
    limits.max_image_height = Some(SPINE_FEEDBACK_MAX_SIDE);
    limits.max_alloc = Some(SPINE_FEEDBACK_MAX_DECODE_ALLOC_BYTES);
    limits
}

fn validate_feedback_dimensions(width: u32, height: u32) -> Result<(), PasteImageError> {
    if width == 0 || height == 0 {
        return Err(PasteImageError::InvalidImage(
            "screenshot dimensions must be non-zero".to_string(),
        ));
    }
    if width > SPINE_FEEDBACK_MAX_SIDE || height > SPINE_FEEDBACK_MAX_SIDE {
        return Err(PasteImageError::InvalidImage(format!(
            "screenshot dimensions must not exceed {SPINE_FEEDBACK_MAX_SIDE} pixels per side"
        )));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > SPINE_FEEDBACK_MAX_PIXELS {
        return Err(PasteImageError::InvalidImage(format!(
            "screenshot must not exceed {SPINE_FEEDBACK_MAX_PIXELS} pixels"
        )));
    }
    Ok(())
}

fn validate_feedback_total_bytes(
    existing_total_bytes: usize,
    prepared_bytes: usize,
) -> Result<(), PasteImageError> {
    let Some(total) = existing_total_bytes.checked_add(prepared_bytes) else {
        return Err(PasteImageError::InvalidImage(
            "total screenshot size exceeds the allowed limit".to_string(),
        ));
    };
    if total > SPINE_FEEDBACK_MAX_TOTAL_SCREENSHOT_BYTES {
        return Err(PasteImageError::InvalidImage(format!(
            "screenshots must not exceed {} MiB in total",
            SPINE_FEEDBACK_MAX_TOTAL_SCREENSHOT_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

fn encode_feedback_rgba(
    rgba: &image::RgbaImage,
    existing_total_bytes: usize,
) -> Result<PreparedFeedbackScreenshot, PasteImageError> {
    let (width, height) = rgba.dimensions();
    validate_feedback_dimensions(width, height)?;
    validate_feedback_total_bytes(existing_total_bytes, 0)?;

    let mut output = CappedVecWriter::new(SPINE_FEEDBACK_MAX_SCREENSHOT_BYTES);
    let encode_result = PngEncoder::new(&mut output).write_image(
        rgba.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgba8,
    );
    if output.limit_exceeded {
        return Err(PasteImageError::InvalidImage(format!(
            "a screenshot must not exceed {} MiB after PNG encoding",
            SPINE_FEEDBACK_MAX_SCREENSHOT_BYTES / (1024 * 1024)
        )));
    }
    encode_result.map_err(|err| PasteImageError::EncodeFailed(err.to_string()))?;
    validate_feedback_total_bytes(existing_total_bytes, output.bytes.len())?;

    Ok(PreparedFeedbackScreenshot {
        png: output.bytes,
        width,
        height,
    })
}

fn prepare_feedback_dynamic_image(
    mut image: DynamicImage,
    orientation: image::metadata::Orientation,
    existing_total_bytes: usize,
) -> Result<PreparedFeedbackScreenshot, PasteImageError> {
    image.apply_orientation(orientation);
    validate_feedback_dimensions(image.width(), image.height())?;
    encode_feedback_rgba(&image.into_rgba8(), existing_total_bytes)
}

fn prepare_feedback_rgba(
    width: u32,
    height: u32,
    bytes: Vec<u8>,
    existing_total_bytes: usize,
) -> Result<PreparedFeedbackScreenshot, PasteImageError> {
    validate_feedback_dimensions(width, height)?;
    let expected_bytes = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            PasteImageError::InvalidImage(
                "clipboard image dimensions overflow the byte length".to_string(),
            )
        })?;
    if bytes.len() != expected_bytes {
        return Err(PasteImageError::InvalidImage(
            "clipboard image RGBA byte length does not match its dimensions".to_string(),
        ));
    }
    let rgba = image::RgbaImage::from_raw(width, height, bytes).ok_or_else(|| {
        PasteImageError::InvalidImage("clipboard image has an invalid RGBA buffer".to_string())
    })?;
    encode_feedback_rgba(&rgba, existing_total_bytes)
}

fn image_reader_for_feedback_path(
    path: &Path,
) -> Result<ImageReader<Cursor<Vec<u8>>>, PasteImageError> {
    let path_metadata =
        std::fs::metadata(path).map_err(|err| PasteImageError::IoError(err.to_string()))?;
    validate_feedback_source_metadata(&path_metadata)?;

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        // Avoid blocking if the path is replaced with a FIFO between the
        // path-level check above and opening the file descriptor.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|err| PasteImageError::IoError(err.to_string()))?;
    // Validate the object that was actually opened, then capture exactly that
    // descriptor length. Decoders see an immutable bounded snapshot even if
    // another process appends to the source after this metadata read.
    let opened_metadata = file
        .metadata()
        .map_err(|err| PasteImageError::IoError(err.to_string()))?;
    validate_feedback_source_metadata(&opened_metadata)?;
    let snapshot = read_feedback_source_snapshot(file, opened_metadata.len())?;
    ImageReader::new(Cursor::new(snapshot))
        .with_guessed_format()
        .map_err(|err| PasteImageError::InvalidImage(err.to_string()))
}

fn read_feedback_source_snapshot(
    mut file: File,
    captured_bytes: u64,
) -> Result<Vec<u8>, PasteImageError> {
    if captured_bytes > SPINE_FEEDBACK_MAX_SOURCE_BYTES {
        return Err(PasteImageError::InvalidImage(format!(
            "screenshot source file must not exceed {} MiB",
            SPINE_FEEDBACK_MAX_SOURCE_BYTES / (1024 * 1024)
        )));
    }
    let captured_bytes = usize::try_from(captured_bytes).map_err(|_| {
        PasteImageError::InvalidImage("screenshot source byte length is unsupported".to_string())
    })?;
    let mut snapshot = vec![0_u8; captured_bytes];
    file.read_exact(&mut snapshot)
        .map_err(|err| PasteImageError::IoError(err.to_string()))?;
    Ok(snapshot)
}

fn validate_feedback_source_metadata(metadata: &std::fs::Metadata) -> Result<(), PasteImageError> {
    if !metadata.is_file() {
        return Err(PasteImageError::InvalidImage(
            "screenshot path must point to a regular file".to_string(),
        ));
    }
    if metadata.len() > SPINE_FEEDBACK_MAX_SOURCE_BYTES {
        return Err(PasteImageError::InvalidImage(format!(
            "screenshot source file must not exceed {} MiB",
            SPINE_FEEDBACK_MAX_SOURCE_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

/// Decode a local screenshot path under the feedback limits and return only
/// newly encoded PNG pixels. The returned value never contains the source path
/// or filename.
pub(crate) fn prepare_feedback_image_path(
    path: &Path,
    existing_total_bytes: usize,
) -> Result<PreparedFeedbackScreenshot, PasteImageError> {
    validate_feedback_total_bytes(existing_total_bytes, 0)?;
    let mut reader = image_reader_for_feedback_path(path)?;
    let format = reader.format().ok_or_else(|| {
        PasteImageError::InvalidImage(
            "only PNG, JPEG, and static WebP screenshots are supported".to_string(),
        )
    })?;

    match format {
        ImageFormat::Png | ImageFormat::Jpeg => {
            // PNG can only accept limits while the decoder is constructed, so
            // install the strict dimensions and allocation budget before
            // parsing format-specific state. Other decoders are limited again
            // below after reserving their output buffer.
            reader.limits(feedback_decode_limits());
            let mut decoder = reader
                .into_decoder()
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            let (width, height) = decoder.dimensions();
            validate_feedback_dimensions(width, height)?;

            let mut remaining_limits = feedback_decode_limits();
            remaining_limits
                .reserve(decoder.total_bytes())
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            decoder
                .set_limits(remaining_limits)
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            let orientation = decoder
                .orientation()
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            let image = DynamicImage::from_decoder(decoder)
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            prepare_feedback_dynamic_image(image, orientation, existing_total_bytes)
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(reader.into_inner())
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            if decoder.has_animation() {
                return Err(PasteImageError::InvalidImage(
                    "animated WebP screenshots are not supported".to_string(),
                ));
            }
            let (width, height) = decoder.dimensions();
            validate_feedback_dimensions(width, height)?;

            let mut remaining_limits = feedback_decode_limits();
            remaining_limits
                .reserve(decoder.total_bytes())
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            decoder
                .set_limits(remaining_limits)
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            let orientation = decoder
                .orientation()
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            let image = DynamicImage::from_decoder(decoder)
                .map_err(|err| PasteImageError::InvalidImage(err.to_string()))?;
            prepare_feedback_dynamic_image(image, orientation, existing_total_bytes)
        }
        _ => Err(PasteImageError::InvalidImage(
            "only PNG, JPEG, and static WebP screenshots are supported".to_string(),
        )),
    }
}

/// Capture a clipboard screenshot and prepare it for the Spine feedback RPC.
///
/// Clipboard file lists and raw RGBA data both pass through the same fixed
/// dimension, pixel, PNG byte, and cumulative byte limits.
#[cfg(not(target_os = "android"))]
pub(crate) fn paste_feedback_image_as_png(
    existing_total_bytes: usize,
) -> Result<PreparedFeedbackScreenshot, PasteImageError> {
    validate_feedback_total_bytes(existing_total_bytes, 0)?;
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|err| PasteImageError::ClipboardUnavailable(err.to_string()))?;

    let mut first_path_error = None;
    if let Ok(files) = clipboard.get().file_list() {
        for path in files {
            match prepare_feedback_image_path(&path, existing_total_bytes) {
                Ok(prepared) => return Ok(prepared),
                Err(err) => {
                    first_path_error.get_or_insert(err);
                }
            }
        }
    }

    let raw = match clipboard.get_image() {
        Ok(raw) => raw,
        Err(err) => {
            return Err(
                first_path_error.unwrap_or_else(|| PasteImageError::NoImage(err.to_string()))
            );
        }
    };
    let width = u32::try_from(raw.width).map_err(|_| {
        PasteImageError::InvalidImage("clipboard image width is too large".to_string())
    })?;
    let height = u32::try_from(raw.height).map_err(|_| {
        PasteImageError::InvalidImage("clipboard image height is too large".to_string())
    })?;
    prepare_feedback_rgba(width, height, raw.bytes.into_owned(), existing_total_bytes)
}

#[cfg(target_os = "android")]
pub(crate) fn paste_feedback_image_as_png(
    _existing_total_bytes: usize,
) -> Result<PreparedFeedbackScreenshot, PasteImageError> {
    Err(PasteImageError::ClipboardUnavailable(
        "clipboard image paste is unsupported on Android".into(),
    ))
}

/// Recognize the first image before checking model support so text pastes still fall back.
#[cfg(not(target_os = "android"))]
pub(crate) fn read_clipboard_images(
    keep_reading: impl Fn() -> bool + Copy,
) -> Result<impl Iterator<Item = image::DynamicImage>, PasteImageError> {
    let _span = tracing::debug_span!("read_clipboard_images").entered();
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|e| PasteImageError::ClipboardUnavailable(e.to_string()))?;
    let files = clipboard.get().file_list().unwrap_or_default();
    let files = files.into_iter().take_while(move |_| keep_reading());
    clipboard_images(files, move || {
        if !keep_reading() {
            return Err(PasteImageError::TimedOut);
        }
        read_clipboard_bitmap(&mut clipboard)
    })
}

/// Stage one PNG at a time. The caller owns each path before the write starts and
/// must discard the whole batch on error.
pub(crate) fn stage_images(
    images: impl IntoIterator<Item = image::DynamicImage>,
    mut own: impl FnMut(tempfile::TempPath) -> std::io::Result<()>,
) -> Result<(), PasteImageError> {
    let mut remaining = MAX_PASTED_IMAGE_BYTES;
    for image in images {
        let span = tracing::debug_span!(
            "encode_image",
            width = image.width(),
            height = image.height(),
            byte_length = tracing::field::Empty
        )
        .entered();
        let mut png = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut png, image::ImageFormat::Png)
            .map_err(|e| PasteImageError::EncodeFailed(e.to_string()))?;
        span.record("byte_length", png.get_ref().len());
        remaining = remaining
            .checked_sub(png.get_ref().len() as u64)
            .ok_or_else(|| std::io::Error::other("pasted images exceed the 1 GiB input limit"))?;
        PastedImages::stage(png.get_ref().as_slice(), ".png", &mut own)?;
    }
    Ok(())
}

/// A clipboard bitmap may be a preview of the copied files. Use it only if none decode.
#[cfg(not(target_os = "android"))]
fn clipboard_images(
    files: impl IntoIterator<Item = PathBuf>,
    bitmap: impl FnOnce() -> Result<image::DynamicImage, PasteImageError>,
) -> Result<impl Iterator<Item = image::DynamicImage>, PasteImageError> {
    let mut images = files.into_iter().filter_map(|path| {
        if !path.is_file() {
            return None;
        }
        let reader = image::ImageReader::open(path).ok()?;
        crate::image_decode::decode_oriented(reader, image::Limits::default()).ok()
    });
    let first = match images.next() {
        Some(image) => image,
        None => bitmap()?,
    };
    Ok(std::iter::once(first).chain(images))
}

#[cfg(not(target_os = "android"))]
fn read_clipboard_bitmap(
    clipboard: &mut arboard::Clipboard,
) -> Result<image::DynamicImage, PasteImageError> {
    #[cfg(target_os = "macos")]
    if let Some(image) = macos::clipboard_image() {
        return Ok(image);
    }

    #[cfg(windows)]
    if let Some(result) = windows::clipboard_image() {
        return result;
    }

    let _span = tracing::debug_span!("get_image").entered();
    let bitmap = clipboard.get_image().map_err(|e| {
        // X11 owners such as xclip can answer a PNG request with a text type,
        // which arboard reports as Unknown. A malformed PNG can also coexist with text.
        if cfg!(target_os = "linux")
            && matches!(
                e,
                arboard::Error::Unknown { .. } | arboard::Error::ConversionFailure
            )
        {
            PasteImageError::ImageReadFailed(e.to_string())
        } else if cfg!(any(windows, target_os = "linux"))
            && !matches!(e, arboard::Error::ContentNotAvailable)
        {
            PasteImageError::ClipboardUnavailable(e.to_string())
        } else {
            PasteImageError::NoImage(e.to_string())
        }
    })?;
    let width = bitmap.width as u32;
    let height = bitmap.height as u32;
    tracing::debug!("clipboard image opened from image: {width}x{height}");
    let rgba = image::RgbaImage::from_raw(width, height, bitmap.bytes.into_owned())
        .ok_or_else(|| PasteImageError::EncodeFailed("invalid RGBA buffer".into()))?;
    Ok(image::DynamicImage::ImageRgba8(rgba))
}

/// Android/Termux does not support arboard; return a clear error.
#[cfg(target_os = "android")]
pub(crate) fn read_clipboard_images(
    _keep_reading: impl Fn() -> bool,
) -> Result<std::iter::Empty<image::DynamicImage>, PasteImageError> {
    Err(PasteImageError::ClipboardUnavailable(
        "clipboard image paste is unsupported on Android".into(),
    ))
}

/// WSL can read the Windows clipboard even when arboard cannot.
#[cfg(target_os = "linux")]
fn try_wsl_clipboard_fallback(
    error: PasteImageError,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, PasteImageError> {
    use PasteImageError::ClipboardUnavailable;
    use PasteImageError::NoImage;

    if !is_probably_wsl()
        || !matches!(
            error,
            ClipboardUnavailable(_) | NoImage(_) | PasteImageError::ImageReadFailed(_)
        )
    {
        return Err(error);
    }

    tracing::debug!("attempting Windows PowerShell clipboard fallback");
    // WinForms can read bitmaps in both Windows PowerShell 5.1 and PowerShell 7.
    // Return bytes so no Windows temp files are needed, even for a rejected paste.
    let script = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$img = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -eq $img) { exit 1 }
$png = New-Object System.IO.MemoryStream
$img.Save($png, [System.Drawing.Imaging.ImageFormat]::Png)
if ($png.Length -gt 1GB) { exit 1 }
$png.WriteTo([Console]::OpenStandardOutput())
"#;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let on_path = ["powershell.exe", "pwsh", "powershell", "pwsh.exe"]
        .into_iter()
        .map(|name| crate::command_output::wsl_command(Path::new(name)));
    // With Windows PATH import disabled, resolve the installed engines in the child
    // so even drive translation and executable lookup share the paste deadline.
    let installed = [
        "Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
        "Program Files/PowerShell/7/pwsh.exe",
    ]
    .into_iter()
    .map(|location| {
        let mut command = crate::command_output::wsl_command(Path::new("/bin/sh"));
        command.args([
            "-c",
            r#"
if [ -x /bin/wslpath ]; then
    drive=$(/bin/wslpath -u 'C:\') || exit 1
else
    /usr/bin/mountpoint -q /mnt/c || exit 1
    drive=/mnt/c
fi
case "$drive" in /*) ;; *) exit 1 ;; esac
exe="${drive%/}/$1"
shift
[ "$exe" -ef "$(command -v "${exe##*/}")" ] && exit 1
exec "$exe" "$@"
"#,
            "codex-wsl-image",
            location,
        ]);
        command
    });
    for mut command in on_path.chain(installed) {
        // Avoid workspace-relative assembly loads and excessively long WSL working directories.
        command
            .current_dir("/")
            .args(["-NoProfile", "-Command", script]);
        let Some(output) = runtime.block_on(wsl_image::read_command(
            command,
            deadline,
            cancel,
            MAX_PASTED_IMAGE_BYTES,
        ))?
        else {
            continue;
        };
        let reader =
            image::ImageReader::with_format(std::io::Cursor::new(&output), image::ImageFormat::Png);
        if reader.into_dimensions().is_ok() {
            return Ok(output);
        }
    }
    Err(error)
}

/// Normalize pasted text for a single-line search query.
pub(crate) fn normalize_pasted_search_query(pasted: &str) -> Option<String> {
    let normalized = pasted.split_whitespace().collect::<Vec<_>>().join(" ");
    (!normalized.is_empty()).then_some(normalized)
}

/// Normalize pasted text that may represent a filesystem path.
///
/// Supports:
/// - `file://` URLs (converted to local paths)
/// - Windows/UNC paths
/// - shell-escaped single paths (via `shlex`)
/// - literal paths when shell quoting is invalid (for example, `O'Brien.png`)
pub fn normalize_pasted_path(pasted: &str) -> Option<PathBuf> {
    let pasted = pasted.trim();
    let unquoted = pasted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| pasted.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(pasted);

    // file:// URL → filesystem path
    if let Ok(url) = url::Url::parse(unquoted)
        && url.scheme() == "file"
    {
        return url.to_file_path().ok();
    }

    // TODO: We'll improve the implementation/unit tests over time, as appropriate.
    // Possibly use typed-path: https://github.com/openai/codex/pull/2567/commits/3cc92b78e0a1f94e857cf4674d3a9db918ed352e
    //
    // Bypass POSIX shlex for Windows paths, where backslashes are separators.
    let path = if is_windows_drive_path(unquoted) || unquoted.starts_with("\\\\") {
        unquoted.to_owned()
    } else {
        let mut parts = shlex::Shlex::new(pasted);
        let part = parts.next();
        // Exhaust the iterator: an unmatched quote may follow multiple complete words.
        let has_more_parts = parts.by_ref().count() > 0;
        // A filename can contain an unmatched quote. Keep the exact pasted spelling on a
        // parse error: a partial shell result could identify a different file.
        if parts.had_error {
            pasted.to_owned()
        } else if has_more_parts {
            return None;
        } else {
            part?
        }
    };

    #[cfg(target_os = "linux")]
    if is_windows_drive_path(&path) && is_probably_wsl() {
        return convert_windows_path_to_wsl(&path);
    }

    Some(PathBuf::from(path))
}

#[cfg(target_os = "linux")]
pub(crate) fn is_probably_wsl() -> bool {
    // Primary: Check /proc/version for "microsoft" or "WSL" (most reliable for standard WSL).
    if let Ok(version) = std::fs::read_to_string("/proc/version") {
        let version_lower = version.to_lowercase();
        if version_lower.contains("microsoft") || version_lower.contains("wsl") {
            return true;
        }
    }

    // Fallback: Check WSL environment variables. This handles edge cases like
    // custom Linux kernels installed in WSL where /proc/version may not contain
    // "microsoft" or "WSL".
    std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some()
}

#[cfg(target_os = "linux")]
fn convert_windows_path_to_wsl(input: &str) -> Option<PathBuf> {
    convert_windows_path(input, Path::new("/bin/wslpath"), || {
        std::fs::read("/proc/self/mountinfo")
    })
}

#[cfg(target_os = "linux")]
fn convert_windows_path(
    input: &str,
    wslpath: &Path,
    read_mountinfo: impl FnOnce() -> std::io::Result<Vec<u8>>,
) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::io::ErrorKind;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    if !is_windows_drive_path(input) {
        return None;
    }

    match std::fs::metadata(wslpath) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return windows_path_on_default_mount(input, &read_mountinfo().ok()?);
        }
        Err(_) => return None,
    }

    // Use the WSL-installed helper without looking in the working directory or PATH.
    let mut command = Command::new(wslpath);
    command
        .args(["-u", input])
        // wslpath reads its working directory even for absolute paths.
        .current_dir("/")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let output = crate::command_output::command_stdout_before_deadline(
        &mut command,
        Instant::now() + Duration::from_secs(/*secs*/ 1),
    )?;
    let path = Path::new(OsStr::from_bytes(output.strip_suffix(b"\n")?));
    path.is_absolute().then(|| path.to_path_buf())
}

#[cfg(target_os = "linux")]
fn windows_path_on_default_mount(input: &str, mountinfo: &[u8]) -> Option<PathBuf> {
    let drive = char::from(input.as_bytes()[0].to_ascii_lowercase());
    let mount_point = format!("/mnt/{drive}");
    // Field five is the mount point in this process's mount namespace.
    // An ordinary directory at the same path is insufficient.
    if !mountinfo
        .split(|byte| *byte == b'\n')
        .any(|line| line.split(|byte| *byte == b' ').nth(4) == Some(mount_point.as_bytes()))
    {
        return None;
    }

    let mut path = PathBuf::from(&mount_point);
    for component in input[2..].split(['\\', '/']) {
        match component {
            "" | "." => {}
            ".." => {
                if path == Path::new(&mount_point) {
                    return None;
                }
                path.pop();
            }
            component => path.push(component),
        }
    }
    Some(path)
}

fn is_windows_drive_path(input: &str) -> bool {
    matches!(input.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

/// Infer an image format for the provided path based on its extension.
pub fn pasted_image_format(path: &Path) -> EncodedImageFormat {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => EncodedImageFormat::Png,
        Some("jpg") | Some("jpeg") => EncodedImageFormat::Jpeg,
        _ => EncodedImageFormat::Other,
    }
}

#[cfg(all(test, not(target_os = "android")))]
#[path = "clipboard_paste_tests.rs"]
mod tests;

#[cfg(test)]
mod spine_feedback_image_tests {
    use super::*;
    use std::fs::OpenOptions;
    use tempfile::NamedTempFile;

    const ANIMATED_WEBP: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x84, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x58, 0x0a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x41, 0x4e, 0x49, 0x4d, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41,
        0x4e, 0x4d, 0x46, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x64, 0x00, 0x00, 0x02, 0x56, 0x50, 0x38, 0x4c, 0x0f, 0x00, 0x00,
        0x00, 0x2f, 0x01, 0x40, 0x00, 0x00, 0x07, 0x10, 0xfd, 0x8f, 0xfe, 0x07, 0x22, 0xa2, 0xff,
        0x01, 0x00, 0x41, 0x4e, 0x4d, 0x46, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x56, 0x50, 0x38, 0x4c,
        0x0f, 0x00, 0x00, 0x00, 0x2f, 0x01, 0x40, 0x00, 0x00, 0x07, 0xd0, 0xff, 0x88, 0xfe, 0x07,
        0x22, 0xa2, 0xff, 0x01, 0x00,
    ];

    fn fixture_image() -> image::RgbaImage {
        image::RgbaImage::from_raw(
            2,
            2,
            vec![
                255, 0, 0, 255, 0, 255, 0, 192, 0, 0, 255, 128, 255, 255, 255, 64,
            ],
        )
        .expect("valid fixture pixels")
    }

    fn encode_fixture(format: ImageFormat) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(fixture_image())
            .write_to(&mut cursor, format)
            .expect("fixture encoding should succeed");
        cursor.into_inner()
    }

    fn write_temp(bytes: &[u8]) -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("create temporary image");
        file.write_all(bytes).expect("write temporary image");
        file.flush().expect("flush temporary image");
        file
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = 0u32.wrapping_sub(crc & 1);
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn rewrite_png_dimensions(mut png: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
        assert_eq!(&png[12..16], b"IHDR");
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        let crc = crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        png
    }

    fn inject_png_text_chunk(png: &[u8], text: &[u8]) -> Vec<u8> {
        let mut offset = 8usize;
        let mut iend_offset = None;
        while offset + 12 <= png.len() {
            let length = u32::from_be_bytes(
                png[offset..offset + 4]
                    .try_into()
                    .expect("PNG chunk length"),
            ) as usize;
            if &png[offset + 4..offset + 8] == b"IEND" {
                iend_offset = Some(offset);
                break;
            }
            offset += 12 + length;
        }
        let iend_offset = iend_offset.expect("fixture has IEND");
        let mut chunk = Vec::with_capacity(12 + text.len());
        chunk.extend_from_slice(&(text.len() as u32).to_be_bytes());
        chunk.extend_from_slice(b"tEXt");
        chunk.extend_from_slice(text);
        let mut crc_input = Vec::with_capacity(4 + text.len());
        crc_input.extend_from_slice(b"tEXt");
        crc_input.extend_from_slice(text);
        chunk.extend_from_slice(&crc32(&crc_input).to_be_bytes());

        let mut result = Vec::with_capacity(png.len() + chunk.len());
        result.extend_from_slice(&png[..iend_offset]);
        result.extend_from_slice(&chunk);
        result.extend_from_slice(&png[iend_offset..]);
        result
    }

    fn png_chunk_names(png: &[u8]) -> Vec<[u8; 4]> {
        let mut result = Vec::new();
        let mut offset = 8usize;
        while offset + 12 <= png.len() {
            let length = u32::from_be_bytes(
                png[offset..offset + 4]
                    .try_into()
                    .expect("PNG chunk length"),
            ) as usize;
            let name: [u8; 4] = png[offset + 4..offset + 8]
                .try_into()
                .expect("PNG chunk name");
            result.push(name);
            offset += 12 + length;
            if name == *b"IEND" {
                break;
            }
        }
        result
    }

    #[test]
    fn spine_feedback_accepts_png_jpeg_and_static_webp_as_fresh_png() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            let file = write_temp(&encode_fixture(format));
            let prepared =
                prepare_feedback_image_path(file.path(), 0).expect("supported screenshot");
            assert_eq!((prepared.width, prepared.height), (2, 2));
            assert!(prepared.png.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert!(prepared.png.len() <= SPINE_FEEDBACK_MAX_SCREENSHOT_BYTES);
            let decoded = image::load_from_memory_with_format(&prepared.png, ImageFormat::Png)
                .expect("prepared PNG decodes");
            assert_eq!((decoded.width(), decoded.height()), (2, 2));
        }
    }

    #[test]
    fn spine_feedback_rejects_gif_animated_webp_and_unknown_bytes() {
        for (bytes, expected) in [
            (
                encode_fixture(ImageFormat::Gif),
                "only PNG, JPEG, and static WebP",
            ),
            (ANIMATED_WEBP.to_vec(), "animated WebP"),
            (b"not an image".to_vec(), "only PNG, JPEG, and static WebP"),
        ] {
            let file = write_temp(&bytes);
            let error = prepare_feedback_image_path(file.path(), 0)
                .expect_err("unsupported screenshot must fail")
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn spine_feedback_rejects_zero_side_and_pixel_limit_before_decode() {
        let valid_png = encode_fixture(ImageFormat::Png);
        for (width, height, expected) in [
            (0, 1, None),
            (SPINE_FEEDBACK_MAX_SIDE + 1, 1, None),
            (SPINE_FEEDBACK_MAX_SIDE, 1954, Some("16000000 pixels")),
        ] {
            let file = write_temp(&rewrite_png_dimensions(valid_png.clone(), width, height));
            let error = prepare_feedback_image_path(file.path(), 0)
                .expect_err("invalid dimensions must fail")
                .to_string();
            if let Some(expected) = expected {
                assert!(error.contains(expected), "{error}");
            }
        }
    }

    #[test]
    fn spine_feedback_enforces_png_and_cumulative_byte_limits() {
        let small =
            prepare_feedback_rgba(2, 2, fixture_image().into_raw(), 0).expect("small screenshot");
        prepare_feedback_rgba(
            2,
            2,
            fixture_image().into_raw(),
            SPINE_FEEDBACK_MAX_TOTAL_SCREENSHOT_BYTES - small.png.len(),
        )
        .expect("exact cumulative boundary is allowed");
        let cumulative_error = prepare_feedback_rgba(
            2,
            2,
            fixture_image().into_raw(),
            SPINE_FEEDBACK_MAX_TOTAL_SCREENSHOT_BYTES - small.png.len() + 1,
        )
        .expect_err("cumulative overflow must fail")
        .to_string();
        assert!(cumulative_error.contains("in total"), "{cumulative_error}");

        let width = 1280u32;
        let height = 1280u32;
        let byte_len = width as usize * height as usize * 4;
        let mut state = 0x1234_5678u32;
        let mut noisy_rgba = Vec::with_capacity(byte_len);
        for _ in 0..byte_len {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            noisy_rgba.push(state as u8);
        }
        let per_image_error = prepare_feedback_rgba(width, height, noisy_rgba, 0)
            .expect_err("oversized encoded PNG must fail")
            .to_string();
        assert!(
            per_image_error.contains("after PNG encoding"),
            "{per_image_error}"
        );
    }

    #[test]
    fn spine_feedback_reencoding_strips_png_text_metadata_and_preserves_pixels() {
        let original_pixels = fixture_image();
        let source_png =
            inject_png_text_chunk(&encode_fixture(ImageFormat::Png), b"secret\0do-not-upload");
        assert!(png_chunk_names(&source_png).contains(b"tEXt"));
        let file = write_temp(&source_png);

        let prepared = prepare_feedback_image_path(file.path(), 0).expect("prepare screenshot");
        assert!(!png_chunk_names(&prepared.png).contains(b"tEXt"));
        let decoded = image::load_from_memory_with_format(&prepared.png, ImageFormat::Png)
            .expect("prepared PNG decodes")
            .into_rgba8();
        assert_eq!(decoded, original_pixels);
    }

    #[test]
    fn spine_feedback_rejects_malformed_raw_rgba() {
        let error = prepare_feedback_rgba(2, 2, vec![0; 15], 0)
            .expect_err("short RGBA buffer must fail")
            .to_string();
        assert!(error.contains("byte length"), "{error}");

        let error = prepare_feedback_rgba(0, 2, Vec::new(), 0)
            .expect_err("zero-width RGBA must fail")
            .to_string();
        assert!(error.contains("non-zero"), "{error}");
    }

    #[test]
    fn spine_feedback_rejects_non_regular_paths() {
        let directory = tempfile::tempdir().expect("create temporary directory");
        let error = prepare_feedback_image_path(directory.path(), 0)
            .expect_err("directories are not screenshot files")
            .to_string();
        assert!(error.contains("regular file"), "{error}");
    }

    #[test]
    fn spine_feedback_rejects_oversized_encoded_sources_before_decode() {
        let file = write_temp(&encode_fixture(ImageFormat::Png));
        file.as_file()
            .set_len(SPINE_FEEDBACK_MAX_SOURCE_BYTES + 1)
            .expect("extend source fixture");

        let error = prepare_feedback_image_path(file.path(), 0)
            .expect_err("oversized encoded source must fail")
            .to_string();

        assert!(error.contains("source file"), "{error}");
        assert!(error.contains("20 MiB"), "{error}");
    }

    #[test]
    fn spine_feedback_source_snapshot_excludes_bytes_appended_after_capture() {
        let source = encode_fixture(ImageFormat::Jpeg);
        let mut file = write_temp(&source);
        let captured_bytes = file.as_file().metadata().expect("source metadata").len();
        file.as_file_mut()
            .write_all(&vec![0x5a; 1024 * 1024])
            .expect("append after captured boundary");
        file.as_file_mut().flush().expect("flush appended bytes");

        let reader = OpenOptions::new()
            .read(true)
            .open(file.path())
            .expect("reopen appended source");
        let snapshot = read_feedback_source_snapshot(reader, captured_bytes)
            .expect("capture bounded source snapshot");

        assert_eq!(snapshot, source);
        assert_eq!(snapshot.len() as u64, captured_bytes);
    }
}

#[cfg(test)]
mod pasted_search_query_tests {
    use super::*;

    #[test]
    fn collapses_whitespace() {
        assert_eq!(
            normalize_pasted_search_query("  alpha\n\tbeta\r\n gamma  "),
            Some(String::from("alpha beta gamma"))
        );
    }
}

#[cfg(test)]
mod pasted_paths_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[cfg(not(windows))]
    #[test]
    fn normalize_file_url() {
        let input = "file:///tmp/example.png";
        let result = normalize_pasted_path(input).expect("should parse file URL");
        assert_eq!(result, PathBuf::from("/tmp/example.png"));
    }

    #[test]
    fn normalize_shell_escaped_single_path() {
        let input = "/home/user/My\\ File.png";
        let result = normalize_pasted_path(input).expect("should unescape shell-escaped path");
        assert_eq!(result, PathBuf::from("/home/user/My File.png"));
    }

    #[test]
    fn normalize_simple_quoted_path_fallback() {
        let input = "\"/home/user/My File.png\"";
        let result = normalize_pasted_path(input).expect("should trim simple quotes");
        assert_eq!(result, PathBuf::from("/home/user/My File.png"));
    }

    #[test]
    fn normalize_single_quoted_unix_path() {
        let input = "'/home/user/My File.png'";
        let result = normalize_pasted_path(input).expect("should trim single quotes via shlex");
        assert_eq!(result, PathBuf::from("/home/user/My File.png"));
    }

    #[test]
    fn normalize_multiple_tokens_returns_none() {
        // Two tokens after shell splitting → not a single path
        let input = "/home/user/a\\ b.png /home/user/c.png";
        let result = normalize_pasted_path(input);
        assert!(result.is_none());
    }

    #[test]
    fn pasted_image_format_png_jpeg_unknown() {
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c.PNG")),
            EncodedImageFormat::Png
        );
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c.jpg")),
            EncodedImageFormat::Jpeg
        );
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c.JPEG")),
            EncodedImageFormat::Jpeg
        );
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c")),
            EncodedImageFormat::Other
        );
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c.webp")),
            EncodedImageFormat::Other
        );
    }

    #[test]
    fn normalize_windows_paths_with_spaces() {
        let unquoted = r"C:\Users\Alice\My File.jpeg";
        let expected = Some(PathBuf::from(unquoted));
        #[cfg(target_os = "linux")]
        let expected = if is_probably_wsl() {
            use std::os::unix::ffi::OsStringExt;

            // A container on a WSL kernel may lack the distro's wslpath symlink.
            let Ok(mut output) = std::process::Command::new("/bin/wslpath")
                .args(["-u", unquoted])
                .current_dir("/")
                .output()
            else {
                return;
            };
            output.status.success().then(|| {
                assert_eq!(output.stdout.pop(), Some(b'\n'));
                PathBuf::from(std::ffi::OsString::from_vec(output.stdout))
            })
        } else {
            expected
        };

        for input in [
            unquoted,
            r"'C:\Users\Alice\My File.jpeg'",
            r#""C:\Users\Alice\My File.jpeg""#,
        ] {
            assert_eq!(normalize_pasted_path(input), expected, "{input}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn windows_path_fallback_requires_missing_wslpath_and_default_mount() {
        let directory = tempfile::tempdir().unwrap();
        let missing_wslpath = directory.path().join("wslpath");
        let mountinfo = b"24 23 0:21 / /mnt/c rw - 9p none rw\n\
                          25 23 0:22 / /mnt/d/Users rw - 9p none rw\n";

        assert_eq!(
            convert_windows_path(r"C:\Users\Alice/My File.jpeg", &missing_wslpath, || {
                Ok(mountinfo.to_vec())
            }),
            Some(PathBuf::from("/mnt/c/Users/Alice/My File.jpeg"))
        );
        assert_eq!(
            convert_windows_path(r"D:\Users\Alice\My File.jpeg", &missing_wslpath, || {
                Ok(mountinfo.to_vec())
            }),
            None
        );
        assert_eq!(
            convert_windows_path(r"C:\..\etc\image.png", &missing_wslpath, || {
                Ok(mountinfo.to_vec())
            }),
            None
        );
    }

    #[test]
    fn normalize_unc_windows_path() {
        let input = r"\\\\server\\share\\folder\\file.jpg";
        let result = normalize_pasted_path(input).expect("should accept UNC windows path");
        assert_eq!(
            result,
            PathBuf::from(r"\\\\server\\share\\folder\\file.jpg")
        );
    }

    #[test]
    fn pasted_image_format_with_windows_style_paths() {
        assert_eq!(
            pasted_image_format(Path::new(r"C:\\a\\b\\c.PNG")),
            EncodedImageFormat::Png
        );
        assert_eq!(
            pasted_image_format(Path::new(r"C:\\a\\b\\c.jpeg")),
            EncodedImageFormat::Jpeg
        );
        assert_eq!(
            pasted_image_format(Path::new(r"C:\\a\\b\\noext")),
            EncodedImageFormat::Other
        );
    }
}
