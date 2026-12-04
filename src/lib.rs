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

/// Escapes text for a Markdown table cell; reversed by `unescape_cell`.
pub fn escape_cell(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('`', "\\`")
}

fn unescape_cell(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            '&' => {
                let rest: String = chars.clone().take(4).collect();
                for (entity, ch, len) in [("amp;", '&', 4), ("lt;", '<', 3), ("gt;", '>', 3)] {
                    if rest.starts_with(entity) {
                        out.push(ch);
                        chars.nth(len - 1);
                        break;
                    }
                }
                if !rest.starts_with("amp;") && !rest.starts_with("lt;") && !rest.starts_with("gt;")
                {
                    out.push('&');
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn split_row(line: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut escaped = false;
    for c in line.trim().trim_start_matches('|').chars() {
        if escaped {
            cell.push('\\');
            cell.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '|' {
            cells.push(unescape_cell(cell.trim()));
            cell.clear();
        } else {
            cell.push(c);
        }
    }
    if !cell.trim().is_empty() {
        cells.push(unescape_cell(cell.trim()));
    }
    cells
}

/// Returns the folders whose `to_move` cell is Y, from a scanner report.
pub fn report_folders_to_move(report: &str) -> Result<Vec<std::path::PathBuf>, String> {
    let mut columns: Option<(usize, usize)> = None;
    let mut folders = Vec::new();
    for line in report.lines() {
        if line.starts_with("## ") {
            break;
        }
        if !line.starts_with('|') {
            continue;
        }
        let cells = split_row(line);
        match columns {
            None => {
                let find = |name: &str| cells.iter().position(|c| c == name);
                if let (Some(f), Some(m)) = (find("Folder"), find("to_move")) {
                    columns = Some((f, m));
                }
            }
            Some((f, m)) => {
                if cells.get(f).is_none_or(|c| c == "---") || cells.get(m).is_none() {
                    continue;
                }
                if cells[m].eq_ignore_ascii_case("y") {
                    let path = std::path::PathBuf::from(&cells[f]);
                    if !path.is_absolute() {
                        return Err(format!("report folder is not absolute: {}", cells[f]));
                    }
                    folders.push(path);
                }
            }
        }
    }
    if columns.is_none() {
        return Err("report has no Folder/to_move table".into());
    }
    folders.sort();
    // Keep only outermost folders: child rows overlap their parents.
    let mut kept: Vec<std::path::PathBuf> = Vec::new();
    for f in folders {
        if !kept.iter().any(|k| f.starts_with(k)) {
            kept.push(f);
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_round_trip_selects_outermost_yes_rows() {
        let weird = "/data/a|b <x> &lt; `c`\\d";
        let report = format!(
            "| Folder | to_move |\n| --- | --- |\n| {} | Y |\n| /data | N |\n| /data/x | y |\n| /data/x/sub | Y |\n\n## Scan issues\n| /zzz | Y |\n",
            escape_cell(weird)
        );
        let got = report_folders_to_move(&report).unwrap();
        assert_eq!(
            got,
            vec![
                std::path::PathBuf::from(weird),
                std::path::PathBuf::from("/data/x")
            ]
        );
        assert!(report_folders_to_move("nothing").is_err());
    }
}
