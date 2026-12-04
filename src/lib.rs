use std::ffi::OsStr;
use std::path::Path;

pub fn is_media(path: &Path) -> bool {
    checked_is_media(path).unwrap_or_else(|_| media_extension(path))
}

pub fn checked_is_media(path: &Path) -> std::io::Result<bool> {
    let recognized = infer::get_from_path(path)?.is_some_and(|kind| {
        ["image/", "video/", "audio/"]
            .iter()
            .any(|prefix| kind.mime_type().starts_with(prefix))
    });
    Ok(recognized || media_extension(path))
}

fn media_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "jpg"
            | "jpeg"
            | "jpe"
            | "png"
            | "gif"
            | "webp"
            | "bmp"
            | "tif"
            | "tiff"
            | "heic"
            | "heif"
            | "avif"
            | "jxl"
            | "svg"
            | "ico"
            | "psd"
            | "xcf"
            | "dng"
            | "cr2"
            | "cr3"
            | "nef"
            | "nrw"
            | "arw"
            | "sr2"
            | "raf"
            | "orf"
            | "rw2"
            | "pef"
            | "raw"
            | "3fr"
            | "iiq"
            | "rwl"
            | "srw"
            | "erf"
            | "kdc"
            | "mp4"
            | "m4v"
            | "mov"
            | "mkv"
            | "avi"
            | "webm"
            | "mpeg"
            | "mpg"
            | "mts"
            | "m2ts"
            | "ts"
            | "3gp"
            | "3g2"
            | "wmv"
            | "flv"
            | "vob"
            | "ogv"
            | "mp3"
            | "m4a"
            | "aac"
            | "flac"
            | "wav"
            | "wave"
            | "ogg"
            | "opus"
            | "wma"
            | "aiff"
            | "aif"
            | "alac"
            | "ape"
            | "dsf"
            | "dff"
            | "amr"
            | "mid"
            | "midi"
    )
}
