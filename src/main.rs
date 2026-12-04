use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use clap::{Parser, ValueEnum};
use fs2::FileExt;
use linordmed::is_media;
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Mode {
    Copy,
    Move,
    MoveSymlink,
}

impl Mode {
    fn journal_name(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Move => "move",
            Self::MoveSymlink => "move-symlink",
        }
    }

    fn from_journal(value: &str) -> Result<Self> {
        match value {
            "copy" => Ok(Self::Copy),
            "move" => Ok(Self::Move),
            "move-symlink" => Ok(Self::MoveSymlink),
            _ => Err(format!("invalid journal mode: {value}").into()),
        }
    }
}

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Destination directory. It must not overlap any input.
    #[arg(short, long)]
    output: PathBuf,
    /// Copy (default), verified move, or move and leave a symlink.
    #[arg(long, value_enum, default_value_t = Mode::Copy)]
    mode: Mode,
    /// Print decisions without changing files or creating the destination.
    #[arg(long)]
    dry_run: bool,
    /// Maximum concurrent hashing and metadata workers.
    #[arg(short, long, default_value_t = default_threads(), value_parser = parse_threads)]
    threads: usize,
    /// Emit one JSON object per decision or error.
    #[arg(long)]
    json: bool,
    /// Scanner report (.md); organize only folders whose to_move cell is Y.
    #[arg(long, conflicts_with = "sources", required_unless_present = "sources")]
    from_report: Option<PathBuf>,
    /// One or more source directories.
    sources: Vec<PathBuf>,
}

fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
}

fn parse_threads(value: &str) -> std::result::Result<usize, String> {
    let n: usize = value.parse().map_err(|_| "expected a number")?;
    if (1..=256).contains(&n) {
        Ok(n)
    } else {
        Err("threads must be between 1 and 256".into())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Fingerprint {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl Fingerprint {
    fn read(path: &Path) -> Result<Self> {
        let m = fs::symlink_metadata(path)?;
        if !m.file_type().is_file() {
            return Err(format!("not a regular file: {}", path.display()).into());
        }
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        })
    }
}

#[derive(Clone)]
struct Input {
    path: PathBuf,
    relative: PathBuf,
    source_id: String,
}

struct Prepared {
    input: Input,
    fingerprint: Fingerprint,
    hash: Vec<u8>,
    date: Option<NaiveDate>,
    date_source: &'static str,
    camera: Option<String>,
    warning: Option<String>,
}

#[derive(Serialize)]
struct Event {
    action: String,
    source: String,
    destination: Option<String>,
    date_source: Option<String>,
    detail: Option<String>,
}

fn event(
    json: bool,
    action: &str,
    source: &Path,
    dest: Option<&Path>,
    date_source: Option<&str>,
    detail: Option<String>,
) {
    let e = Event {
        action: action.to_owned(),
        source: source.to_string_lossy().into_owned(),
        destination: dest.map(|p| p.to_string_lossy().into_owned()),
        date_source: date_source.map(str::to_owned),
        detail,
    };
    if json {
        println!(
            "{}",
            serde_json::to_string(&e).expect("event serialization")
        );
    } else {
        println!(
            "{}: {}{}{}{}",
            e.action,
            e.source,
            e.destination
                .as_ref()
                .map(|d| format!(" -> {d}"))
                .unwrap_or_default(),
            e.date_source
                .as_ref()
                .map(|d| format!(" [{d}]"))
                .unwrap_or_default(),
            e.detail
                .as_ref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default()
        );
    }
}

fn path_blob(p: &Path) -> Vec<u8> {
    p.as_os_str().as_bytes().to_vec()
}

fn blob_path(p: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(p))
}

fn hash_file(path: &Path) -> Result<Vec<u8>> {
    let mut reader = BufReader::with_capacity(BUFFER_SIZE, File::open(path)?);
    let mut hash = Sha256::new();
    let mut buf = vec![0; BUFFER_SIZE];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().to_vec())
}

fn same_bytes(a: &Path, b: &Path) -> Result<bool> {
    let mut a = BufReader::with_capacity(BUFFER_SIZE, File::open(a)?);
    let mut b = BufReader::with_capacity(BUFFER_SIZE, File::open(b)?);
    let mut x = vec![0; BUFFER_SIZE];
    let mut y = vec![0; BUFFER_SIZE];
    loop {
        let n = a.read(&mut x)?;
        let mut got = 0;
        while got < n {
            let m = b.read(&mut y[got..n])?;
            if m == 0 {
                return Ok(false);
            }
            got += m;
        }
        if x[..n] != y[..n] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(b.read(&mut y[..1])? == 0);
        }
    }
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    let b = s.as_bytes();
    if b.len() < 10 || !matches!(b[4], b':' | b'-') || b[7] != b[4] {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(
        s.get(0..4)?.parse().ok()?,
        s.get(5..7)?.parse().ok()?,
        s.get(8..10)?.parse().ok()?,
    )?;
    (1970..=2100).contains(&date.year()).then_some(date)
}

fn metadata_date(
    path: &Path,
    exiftool: bool,
    ffprobe: bool,
) -> (
    Option<NaiveDate>,
    &'static str,
    Option<String>,
    Option<String>,
) {
    let mut warning = None;
    let mut camera = None;
    if exiftool {
        match Command::new("exiftool")
            .args([
                "-j",
                "-DateTimeOriginal",
                "-CreateDate",
                "-CreationDate",
                "-MediaCreateDate",
                "-TrackCreateDate",
                "-Model",
                "-CameraModelName",
            ])
            .arg(path)
            .output()
        {
            Ok(output) if output.status.success() => {
                match serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                    Ok(value) => {
                        camera = ["Model", "CameraModelName"].iter().find_map(|key| {
                            value.get(0)?.get(*key)?.as_str().and_then(camera_model)
                        });
                        for key in [
                            "DateTimeOriginal",
                            "CreationDate",
                            "CreateDate",
                            "MediaCreateDate",
                            "TrackCreateDate",
                        ] {
                            if let Some(date) = value
                                .get(0)
                                .and_then(|v| v.get(key))
                                .and_then(|v| v.as_str())
                                .and_then(parse_date)
                            {
                                return (Some(date), "embedded", None, camera);
                            }
                        }
                    }
                    Err(e) => warning = Some(format!("invalid ExifTool output: {e}")),
                }
            }
            Ok(output) => {
                warning = Some(format!(
                    "ExifTool failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ))
            }
            Err(e) => warning = Some(format!("could not run ExifTool: {e}")),
        }
    }
    if ffprobe {
        match Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format_tags=creation_time:stream_tags=creation_time",
                "-of",
                "json",
                "-i",
            ])
            .arg(path)
            .output()
        {
            Ok(output) if output.status.success() => {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                    let format_date = value
                        .pointer("/format/tags/creation_time")
                        .and_then(|v| v.as_str())
                        .and_then(parse_date);
                    let stream_date =
                        value
                            .get("streams")
                            .and_then(|v| v.as_array())
                            .and_then(|streams| {
                                streams.iter().find_map(|s| {
                                    s.pointer("/tags/creation_time")
                                        .and_then(|v| v.as_str())
                                        .and_then(parse_date)
                                })
                            });
                    if let Some(date) = format_date.or(stream_date) {
                        return (Some(date), "ffprobe", warning, camera);
                    }
                } else {
                    warning = Some("invalid FFprobe output".into());
                }
            }
            Ok(_) => {} // FFprobe cannot parse many image formats.
            Err(e) => warning = Some(format!("could not run FFprobe: {e}")),
        }
    }
    (None, "unknown", warning, camera)
}

fn camera_model(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty()
        || ["unknown", "n/a", "none"]
            .iter()
            .any(|s| value.eq_ignore_ascii_case(s))
    {
        return None;
    }
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    if encoded.eq_ignore_ascii_case("na") {
        encoded = value.bytes().map(|b| format!("%{b:02X}")).collect();
    }
    if encoded.len() > 180 {
        let hash = hex::encode(Sha256::digest(value.as_bytes()));
        // Avoid splitting an encoded byte.
        let mut end = 140;
        while encoded.as_bytes()[end - 1] == b'%'
            || (end >= 2 && encoded.as_bytes()[end - 2] == b'%')
        {
            end -= 1;
        }
        encoded.truncate(end);
        encoded.push('-');
        encoded.push_str(&hash);
    }
    Some(format!("cam-{encoded}"))
}

fn prepare(input: Input, exiftool: bool, ffprobe: bool) -> Result<Prepared> {
    let before = Fingerprint::read(&input.path)?;
    let is_media = is_media(&input.path);
    let (mut date, mut source, warning, camera) = if is_media {
        metadata_date(&input.path, exiftool, ffprobe)
    } else {
        (None, "unknown", None, None)
    };
    if is_media && date.is_none() {
        date = Utc
            .timestamp_opt(before.mtime, before.mtime_nsec as u32)
            .single()
            .map(|v| v.date_naive())
            .filter(|d| (1970..=2100).contains(&d.year()));
        if date.is_some() {
            source = "mtime-utc";
        }
    }
    let hash = hash_file(&input.path)?;
    if Fingerprint::read(&input.path)? != before {
        return Err("file changed while reading".into());
    }
    Ok(Prepared {
        input,
        fingerprint: before,
        hash,
        date,
        date_source: source,
        camera,
        warning,
    })
}

fn setup_db(db: &Connection) -> Result<()> {
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS operations (
            id INTEGER PRIMARY KEY,
            source BLOB NOT NULL,
            destination BLOB NOT NULL UNIQUE,
            size INTEGER NOT NULL,
            hash BLOB NOT NULL,
            state TEXT NOT NULL,
            mode TEXT NOT NULL,
            canonical INTEGER NOT NULL,
            date_source TEXT NOT NULL,
            fingerprint BLOB NOT NULL
        );
        CREATE INDEX IF NOT EXISTS operations_hash ON operations(size, hash);
        CREATE INDEX IF NOT EXISTS operations_source ON operations(source);",
    )?;
    Ok(())
}

fn checked_destination(output: &Path, relative: &Path, create: bool) -> Result<PathBuf> {
    use std::path::Component;
    let mut path = output.to_path_buf();
    let parent = relative.parent().ok_or("destination has no parent")?;
    for component in parent.components() {
        let Component::Normal(name) = component else {
            return Err("invalid destination path".into());
        };
        path.push(name);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "destination component is not a directory: {}",
                    path.display()
                )
                .into())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                fs::create_dir(&path)?;
                sync_dir(path.parent().ok_or("directory has no parent")?)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    path.push(relative.file_name().ok_or("destination has no filename")?);
    Ok(path)
}

fn numbered_path(base: &Path, n: usize) -> PathBuf {
    if n == 0 {
        return base.to_path_buf();
    }
    let mut name = base
        .file_stem()
        .unwrap_or_else(|| OsStr::new("file"))
        .to_os_string();
    name.push(format!("~{n}"));
    if let Some(ext) = base.extension() {
        name.push(".");
        name.push(ext);
    }
    base.with_file_name(name)
}

fn choose_path(output: &Path, base: &Path, reserved: &mut HashSet<PathBuf>) -> Result<PathBuf> {
    for n in 0.. {
        let relative = numbered_path(base, n);
        let full = checked_destination(output, &relative, false)?;
        match fs::symlink_metadata(&full) {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if reserved.insert(relative.clone()) {
            return Ok(relative);
        }
    }
    unreachable!()
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn create_output(path: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut parent = path;
    while !parent.exists() {
        missing.push(parent.to_path_buf());
        parent = parent.parent().ok_or("output has no existing ancestor")?;
    }
    for dir in missing.iter().rev() {
        fs::create_dir(dir)?;
        sync_dir(dir.parent().ok_or("output has no parent")?)?;
    }
    Ok(())
}

fn replace_with_symlink(
    source: &Path,
    dest: &Path,
    id: i64,
    fingerprint: &Fingerprint,
) -> Result<()> {
    let parent = source.parent().ok_or("source has no parent")?;
    let mut hash = Sha256::new();
    hash.update(dest.as_os_str().as_bytes());
    hash.update(id.to_le_bytes());
    let temp = parent.join(format!(".linordmed-link-{}", hex::encode(hash.finalize())));
    match symlink(dest, &temp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(&temp)?.file_type().is_symlink()
                || fs::read_link(&temp)? != dest
            {
                return Err(
                    format!("temporary link path already exists: {}", temp.display()).into(),
                );
            }
        }
        Err(e) => return Err(e.into()),
    }
    if Fingerprint::read(source)? != *fingerprint {
        return Err("source changed before symlink replacement".into());
    }
    fs::rename(&temp, source)?;
    sync_dir(parent)?;
    Ok(())
}

struct Publication<'a> {
    id: i64,
    source: &'a Path,
    relative: &'a Path,
    expected_hash: &'a [u8],
    expected_fingerprint: &'a Fingerprint,
    mode: Mode,
    state: &'a str,
}

fn publish(db: &Connection, output: &Path, operation: Publication<'_>) -> Result<()> {
    let Publication {
        id,
        source,
        relative,
        expected_hash,
        expected_fingerprint,
        mode,
        state,
    } = operation;
    let dest = checked_destination(output, relative, true)?;
    let staging = output.join(".linordmed");
    let temp = staging.join(format!("{id}.part"));
    if state == "planned" {
        let before = Fingerprint::read(source)?;
        if &before != expected_fingerprint
            || hash_file(source)? != expected_hash
            || Fingerprint::read(source)? != before
        {
            return Err("source changed since planning".into());
        }
        if fs::symlink_metadata(&dest).is_ok() {
            if !fs::symlink_metadata(&dest)?.file_type().is_file() || !same_bytes(source, &dest)? {
                return Err(format!(
                    "planned destination unexpectedly exists: {}",
                    dest.display()
                )
                .into());
            }
        } else {
            match fs::remove_file(&temp) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let mut input = File::open(source)?;
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            io::copy(&mut input, &mut out)?;
            let metadata = input.metadata()?;
            out.set_times(fs::FileTimes::new().set_modified(metadata.modified()?))?;
            out.set_permissions(metadata.permissions())?;
            out.flush()?;
            out.sync_all()?;
            if Fingerprint::read(source)? != before || !same_bytes(source, &temp)? {
                return Err("source changed or destination verification failed".into());
            }
            fs::hard_link(&temp, &dest)?;
            sync_dir(dest.parent().ok_or("destination has no parent")?)?;
            fs::remove_file(&temp)?;
            sync_dir(&staging)?;
        }
        match fs::remove_file(&temp) {
            Ok(()) => sync_dir(&staging)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        db.execute("UPDATE operations SET state='published' WHERE id=?1", [id])?;
    }
    if !fs::symlink_metadata(&dest)?.file_type().is_file() || hash_file(&dest)? != expected_hash {
        return Err("published destination failed verification".into());
    }
    if mode != Mode::Copy {
        match fs::symlink_metadata(source) {
            Ok(metadata) if mode == Mode::MoveSymlink && metadata.file_type().is_symlink() => {
                if fs::read_link(source)? != dest {
                    return Err("source is a symlink to an unexpected destination".into());
                }
                sync_dir(source.parent().ok_or("source has no parent")?)?;
            }
            Ok(_) => {
                let before = Fingerprint::read(source)?;
                if &before != expected_fingerprint
                    || hash_file(source)? != expected_hash
                    || !same_bytes(source, &dest)?
                    || Fingerprint::read(source)? != before
                {
                    return Err(
                        "source changed or destination verification failed before removal".into(),
                    );
                }
                if mode == Mode::MoveSymlink {
                    replace_with_symlink(source, &dest, id, expected_fingerprint)?;
                } else {
                    fs::remove_file(source)?;
                    sync_dir(source.parent().ok_or("source has no parent")?)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && mode == Mode::Move => {}
            Err(e) => return Err(e.into()),
        }
    }
    db.execute("UPDATE operations SET state='done' WHERE id=?1", [id])?;
    Ok(())
}

fn available(name: &str, arg: &str) -> bool {
    Command::new(name)
        .arg(arg)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn source_id(root: &Path) -> String {
    hex::encode(&Sha256::digest(root.as_os_str().as_bytes())[..8])
}

fn absolute_output(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return Ok(fs::canonicalize(path)?);
    }
    let mut missing = Vec::new();
    let mut parent = path;
    while !parent.exists() {
        missing.push(
            parent
                .file_name()
                .ok_or("invalid output path")?
                .to_os_string(),
        );
        parent = parent
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
    }
    let mut resolved = fs::canonicalize(parent)?;
    for component in missing.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn run(args: Args) -> Result<bool> {
    if args.mode != Mode::Copy {
        eprintln!("warning: move preserves file bytes, modification time and permissions, but not ownership, ACLs or extended attributes");
    }
    let output = absolute_output(&args.output)?;
    let mut sources = args.sources.clone();
    if let Some(report) = &args.from_report {
        let text = fs::read_to_string(report)?;
        sources = linordmed::report_folders_to_move(&text)?;
        if sources.is_empty() {
            return Err("report has no folders with to_move=Y".into());
        }
    }
    let mut roots = Vec::new();
    for path in &sources {
        let root = fs::canonicalize(path)?;
        if !root.is_dir() {
            return Err(format!("source is not a directory: {}", root.display()).into());
        }
        if root.starts_with(&output) || output.starts_with(&root) {
            return Err("source and output directories must not overlap".into());
        }
        if roots
            .iter()
            .any(|other: &PathBuf| root.starts_with(other) || other.starts_with(&root))
        {
            return Err("source directories must not overlap".into());
        }
        roots.push(root);
    }
    let _lock = if !args.dry_run {
        create_output(&output)?;
        let internal = output.join(".linordmed");
        match fs::symlink_metadata(&internal) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => return Err("internal path is not a directory".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&internal)?;
                sync_dir(&output)?;
            }
            Err(e) => return Err(e.into()),
        }
        for name in ["lock", "index.sqlite"] {
            match fs::symlink_metadata(internal.join(name)) {
                Ok(m) if m.file_type().is_file() => {}
                Ok(_) => return Err(format!("internal {name} is not a regular file").into()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(internal.join("lock"))?;
        lock.try_lock_exclusive()?;
        Some(lock)
    } else {
        None
    };
    let db_path = output.join(".linordmed/index.sqlite");
    let db = if args.dry_run && db_path.exists() {
        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?
    } else if args.dry_run {
        let db = Connection::open_in_memory()?;
        setup_db(&db)?;
        db
    } else {
        let db = Connection::open(db_path)?;
        setup_db(&db)?;
        sync_dir(&output.join(".linordmed"))?;
        db
    };
    let mut failed = false;
    if args.dry_run {
        let pending: i64 = db.query_row(
            "SELECT COUNT(*) FROM operations WHERE state != 'done'",
            [],
            |r| r.get(0),
        )?;
        if pending != 0 {
            return Err("unfinished operations require recovery before a dry run".into());
        }
    }
    if !args.dry_run {
        let mut statement = db.prepare("SELECT id,source,destination,hash,mode,state,fingerprint FROM operations WHERE state != 'done' ORDER BY id")?;
        let rows = statement.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                blob_path(r.get(1)?),
                blob_path(r.get(2)?),
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Vec<u8>>(6)?,
            ))
        })?;
        for row in rows {
            let (id, source, dest, hash, mode, state, fingerprint) = row?;
            let fingerprint: Fingerprint = serde_json::from_slice(&fingerprint)?;
            let mode = Mode::from_journal(&mode)?;
            match publish(
                &db,
                &output,
                Publication {
                    id,
                    source: &source,
                    relative: &dest,
                    expected_hash: &hash,
                    expected_fingerprint: &fingerprint,
                    mode,
                    state: &state,
                },
            ) {
                Ok(()) => event(
                    args.json,
                    "recovered",
                    &source,
                    Some(&output.join(dest)),
                    None,
                    None,
                ),
                Err(e) => {
                    event(
                        args.json,
                        "error",
                        &source,
                        Some(&output.join(dest)),
                        None,
                        Some(format!("recovery: {e}")),
                    );
                    failed = true;
                }
            }
        }
        if failed {
            return Ok(false);
        }
    }
    let exiftool = available("exiftool", "-ver");
    let ffprobe = available("ffprobe", "-version");
    if !exiftool {
        eprintln!("warning: ExifTool unavailable; embedded photo dates may be missed");
    }
    if !ffprobe {
        eprintln!("warning: FFprobe unavailable; embedded video/audio dates may be missed");
    }
    let mut inputs = Vec::new();
    for root in &roots {
        for entry in WalkDir::new(root).follow_links(false) {
            match entry {
                Ok(entry) if entry.file_type().is_symlink() => {
                    event(args.json, "skipped-symlink", entry.path(), None, None, None)
                }
                Ok(entry) if entry.file_type().is_file() => {
                    inputs.push(Input {
                        path: entry.path().to_path_buf(),
                        relative: entry.path().strip_prefix(root)?.to_path_buf(),
                        source_id: source_id(root),
                    });
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("scan error: {e}");
                    failed = true;
                }
            }
        }
    }
    inputs.sort_by(|a, b| a.path.cmp(&b.path));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(args.threads)
        .build()?;
    let mut reserved = HashSet::new();
    {
        let mut statement = db.prepare("SELECT destination FROM operations")?;
        for row in statement.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
            reserved.insert(blob_path(row?));
        }
    }
    let mut virtual_canonicals: Vec<(u64, Vec<u8>, PathBuf, PathBuf)> = Vec::new();
    let mut last_camera: HashMap<PathBuf, (NaiveDate, String)> = HashMap::new();
    'batches: for chunk in inputs.chunks(args.threads * 4) {
        let prepared: Vec<_> = pool.install(|| {
            chunk
                .par_iter()
                .map(|input| {
                    (
                        input.path.clone(),
                        prepare(input.clone(), exiftool, ffprobe),
                    )
                })
                .collect()
        });
        for (path, result) in prepared {
            let mut p = match result {
                Ok(p) => p,
                Err(e) => {
                    event(args.json, "error", &path, None, None, Some(e.to_string()));
                    failed = true;
                    continue;
                }
            };
            if Fingerprint::read(&path).is_ok_and(|current| current != p.fingerprint) {
                match prepare(p.input.clone(), exiftool, ffprobe) {
                    Ok(updated) => p = updated,
                    Err(e) => {
                        event(args.json, "error", &path, None, None, Some(e.to_string()));
                        failed = true;
                        continue;
                    }
                }
            }
            if let Some(warning) = &p.warning {
                eprintln!("warning: {}: {warning}", path.display());
            }
            let camera = if let Some(date) = p.date {
                let parent = path.parent().ok_or("source has no parent")?.to_path_buf();
                if let Some(ref camera) = p.camera {
                    last_camera.insert(parent, (date, camera.clone()));
                    camera.clone()
                } else {
                    match last_camera.get(&parent) {
                        Some((previous_date, camera)) if *previous_date == date => camera.clone(),
                        _ => {
                            last_camera.remove(&parent);
                            "cam-na".to_owned()
                        }
                    }
                }
            } else {
                "cam-na".to_owned()
            };
            let operation = (|| -> Result<()> {
                let mut previous = db.prepare("SELECT id,destination,mode FROM operations WHERE source=?1 AND size=?2 AND hash=?3 AND state='done' ORDER BY id DESC")?;
                let rows = previous.query_map(
                    params![path_blob(&path), p.fingerprint.size as i64, &p.hash],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            blob_path(r.get(1)?),
                            r.get::<_, String>(2)?,
                        ))
                    },
                )?;
                for row in rows {
                    let (id, relative, old_mode) = row?;
                    let dest = checked_destination(&output, &relative, false)?;
                    if old_mode == "copy"
                        && fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_file())
                        && same_bytes(&path, &dest)?
                    {
                        if Fingerprint::read(&path)? != p.fingerprint {
                            return Err("file changed after hashing".into());
                        }
                        if args.mode != Mode::Copy && !args.dry_run {
                            db.execute(
                                "UPDATE operations SET mode=?2,state='published',fingerprint=?3 WHERE id=?1",
                                params![id, args.mode.journal_name(), serde_json::to_vec(&p.fingerprint)?],
                            )?;
                            publish(
                                &db,
                                &output,
                                Publication {
                                    id,
                                    source: &path,
                                    relative: &relative,
                                    expected_hash: &p.hash,
                                    expected_fingerprint: &p.fingerprint,
                                    mode: args.mode,
                                    state: "published",
                                },
                            )?;
                        }
                        event(
                            args.json,
                            match (args.mode, args.dry_run) {
                                (Mode::MoveSymlink, true) => "would-link-existing",
                                (Mode::MoveSymlink, false) => "link-existing",
                                (Mode::Move, true) => "would-move-existing",
                                (Mode::Move, false) => "move-existing",
                                (Mode::Copy, _) => "already-copied",
                            },
                            &path,
                            Some(&dest),
                            Some(p.date_source),
                            None,
                        );
                        return Ok(());
                    }
                }
                let mut canonical = None;
                let mut statement = db.prepare("SELECT destination FROM operations WHERE size=?1 AND hash=?2 AND state='done' AND canonical=1 ORDER BY id")?;
                let rows = statement
                    .query_map(params![p.fingerprint.size as i64, &p.hash], |r| {
                        r.get::<_, Vec<u8>>(0)
                    })?;
                for row in rows {
                    let relative = blob_path(row?);
                    let dest = checked_destination(&output, &relative, false)?;
                    if !fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_file()) {
                        return Err(format!(
                            "managed file missing or not regular: {}",
                            dest.display()
                        )
                        .into());
                    }
                    if same_bytes(&path, &dest)? {
                        canonical = Some(relative);
                        break;
                    }
                    if hash_file(&dest)? != p.hash {
                        return Err(format!("managed file was modified: {}", dest.display()).into());
                    }
                }
                if canonical.is_none() {
                    for (size, hash, original, relative) in &virtual_canonicals {
                        if *size == p.fingerprint.size
                            && *hash == p.hash
                            && same_bytes(&path, original)?
                        {
                            canonical = Some(relative.clone());
                            break;
                        }
                    }
                }
                if Fingerprint::read(&path)? != p.fingerprint {
                    return Err("file changed after hashing".into());
                }
                let name = p
                    .input
                    .relative
                    .file_name()
                    .ok_or("input has no filename")?;
                let base = if let Some(ref existing) = canonical {
                    let dir = existing
                        .parent()
                        .ok_or("canonical has no parent")?
                        .join("dup");
                    if p.date.is_none() {
                        dir.join(&p.input.source_id).join(&p.input.relative)
                    } else {
                        dir.join(name)
                    }
                } else if let Some(date) = p.date {
                    PathBuf::from(format!(
                        "{:04}/{:02}/{:02}",
                        date.year(),
                        date.month(),
                        date.day()
                    ))
                    .join(&camera)
                    .join(name)
                } else {
                    PathBuf::from("unknown")
                        .join(&p.input.source_id)
                        .join(&p.input.relative)
                };
                let relative = choose_path(&output, &base, &mut reserved)?;
                if args.dry_run {
                    if canonical.is_none() {
                        virtual_canonicals.push((
                            p.fingerprint.size,
                            p.hash.clone(),
                            path.clone(),
                            relative.clone(),
                        ));
                    }
                    event(
                        args.json,
                        match (canonical.is_some(), args.mode) {
                            (true, Mode::MoveSymlink) => "would-duplicate-link",
                            (false, Mode::MoveSymlink) => "would-link",
                            (true, _) => "would-duplicate",
                            (false, _) => "would-organize",
                        },
                        &path,
                        Some(&output.join(relative)),
                        Some(p.date_source),
                        None,
                    );
                    return Ok(());
                }
                db.execute("INSERT INTO operations(source,destination,size,hash,state,mode,canonical,date_source,fingerprint) VALUES(?1,?2,?3,?4,'planned',?5,?6,?7,?8)",
                params![path_blob(&path), path_blob(&relative), p.fingerprint.size as i64, &p.hash, args.mode.journal_name(), canonical.is_none(), p.date_source, serde_json::to_vec(&p.fingerprint)?])?;
                let id = db.last_insert_rowid();
                publish(
                    &db,
                    &output,
                    Publication {
                        id,
                        source: &path,
                        relative: &relative,
                        expected_hash: &p.hash,
                        expected_fingerprint: &p.fingerprint,
                        mode: args.mode,
                        state: "planned",
                    },
                )?;
                event(
                    args.json,
                    match (canonical.is_some(), args.mode) {
                        (true, Mode::MoveSymlink) => "duplicate-linked",
                        (false, Mode::MoveSymlink) => "linked",
                        (true, _) => "duplicate",
                        (false, _) => "organized",
                    },
                    &path,
                    Some(&output.join(relative)),
                    Some(p.date_source),
                    None,
                );
                Ok(())
            })();
            if let Err(e) = operation {
                event(args.json, "error", &path, None, None, Some(e.to_string()));
                failed = true;
                break 'batches;
            }
        }
    }
    Ok(!failed)
}

fn main() {
    let args = Args::parse();
    match run(args) {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use std::time::{Duration, UNIX_EPOCH};
    use tempfile::TempDir;

    #[test]
    fn camera_folder_names_are_safe_and_distinguish_unknown() {
        assert_eq!(
            camera_model("  Canon EOS / R  ").unwrap(),
            "cam-Canon%20EOS%20%2F%20R"
        );
        assert_eq!(camera_model("../x").unwrap(), "cam-%2E%2E%2Fx");
        assert_eq!(camera_model("na").unwrap(), "cam-%6E%61");
        assert!(camera_model(" N/A ").is_none());
        assert!(camera_model(" ").is_none());
        let long = camera_model(&"é".repeat(200)).unwrap();
        assert!(long.len() <= 255);
        assert!(!long.contains('/'));
    }

    #[test]
    fn existing_day_level_canonical_is_not_migrated() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("one.jpg"), b"same");
        assert!(run(args(&source, &output, Mode::Copy, false)).unwrap());
        let day = output.join("2020/01/02");
        fs::rename(day.join("cam-na/one.jpg"), day.join("one.jpg")).unwrap();
        let db = Connection::open(output.join(".linordmed/index.sqlite")).unwrap();
        db.execute(
            "UPDATE operations SET destination=?1",
            [path_blob(Path::new("2020/01/02/one.jpg"))],
        )
        .unwrap();
        drop(db);
        write_file(&source.join("two.jpg"), b"same");
        assert!(run(args(&source, &output, Mode::Copy, false)).unwrap());
        assert_eq!(fs::read(day.join("one.jpg")).unwrap(), b"same");
        assert_eq!(fs::read(day.join("dup/two.jpg")).unwrap(), b"same");
        assert!(!day.join("cam-na/one.jpg").exists());
    }

    fn write_file(path: &Path, data: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
        File::open(path)
            .unwrap()
            .set_times(
                FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_577_923_200)),
            )
            .unwrap();
    }

    fn args(source: &Path, output: &Path, mode: Mode, dry_run: bool) -> Args {
        Args {
            output: output.to_path_buf(),
            mode,
            dry_run,
            threads: 2,
            json: false,
            from_report: None,
            sources: vec![source.to_path_buf()],
        }
    }

    #[test]
    fn date_validation() {
        assert_eq!(
            parse_date("2020:02:29 23:59:59+02:00").unwrap().to_string(),
            "2020-02-29"
        );
        assert!(parse_date("2021:02:29 12:00:00").is_none());
        assert!(parse_date("0000:01:01").is_none());
        assert!(parse_date("bad").is_none());
    }

    #[test]
    fn copy_deduplicates_without_overwriting_and_is_idempotent() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("a/photo.jpg"), b"same");
        write_file(&source.join("b/photo.jpg"), b"same");
        write_file(&source.join("c/photo.jpg"), b"else");
        assert!(run(args(&source, &output, Mode::Copy, true)).unwrap());
        assert!(!output.exists());
        assert!(run(args(&source, &output, Mode::Copy, false)).unwrap());
        let day = output.join("2020/01/02/cam-na");
        assert_eq!(fs::read(day.join("photo.jpg")).unwrap(), b"same");
        assert_eq!(fs::read(day.join("dup/photo.jpg")).unwrap(), b"same");
        assert_eq!(fs::read(day.join("photo~1.jpg")).unwrap(), b"else");
        assert!(run(args(&source, &output, Mode::Copy, false)).unwrap());
        assert!(!day.join("dup/photo~1.jpg").exists());
        assert!(source.join("a/photo.jpg").exists());
    }

    #[test]
    fn unknown_paths_and_duplicate_paths_retain_all_levels() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("a/b/c/first.sidecar"), b"same");
        write_file(&source.join("d/e/f/second.sidecar"), b"same");
        assert!(run(args(&source, &output, Mode::Copy, false)).unwrap());
        let id = source_id(&fs::canonicalize(&source).unwrap());
        let parent = output.join("unknown").join(&id).join("a/b/c");
        assert_eq!(fs::read(parent.join("first.sidecar")).unwrap(), b"same");
        assert_eq!(
            fs::read(parent.join("dup").join(id).join("d/e/f/second.sidecar")).unwrap(),
            b"same"
        );
    }

    #[test]
    fn move_verifies_and_removes_sources_and_converts_previous_copy() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("one.jpg"), b"same");
        assert!(run(args(&source, &output, Mode::Copy, false)).unwrap());
        write_file(&source.join("two.jpg"), b"same");
        assert!(run(args(&source, &output, Mode::Move, false)).unwrap());
        assert!(!source.join("one.jpg").exists());
        assert!(!source.join("two.jpg").exists());
        assert_eq!(
            fs::read(output.join("2020/01/02/cam-na/one.jpg")).unwrap(),
            b"same"
        );
        assert_eq!(
            fs::read(output.join("2020/01/02/cam-na/dup/two.jpg")).unwrap(),
            b"same"
        );
    }

    #[test]
    fn recovers_published_move_and_refuses_changed_destination() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("source.jpg");
        let output = t.path().join("output");
        fs::create_dir_all(output.join(".linordmed")).unwrap();
        write_file(&source, b"source");
        let db = Connection::open_in_memory().unwrap();
        setup_db(&db).unwrap();
        let hash = hash_file(&source).unwrap();
        let fingerprint = Fingerprint::read(&source).unwrap();
        db.execute("INSERT INTO operations(source,destination,size,hash,state,mode,canonical,date_source,fingerprint) VALUES(?1,?2,6,?3,'planned','move',1,'mtime-utc',?4)",
                    params![path_blob(&source), path_blob(Path::new("2020/01/02/cam-na/source.jpg")), &hash, serde_json::to_vec(&fingerprint).unwrap()]).unwrap();
        let dest = output.join("2020/01/02/cam-na/source.jpg");
        write_file(&dest, b"wrong!");
        assert!(publish(
            &db,
            &output,
            Publication {
                id: 1,
                source: &source,
                relative: Path::new("2020/01/02/cam-na/source.jpg"),
                expected_hash: &hash,
                expected_fingerprint: &fingerprint,
                mode: Mode::Move,
                state: "planned"
            },
        )
        .is_err());
        assert_eq!(fs::read(&source).unwrap(), b"source");
        fs::remove_file(&dest).unwrap();
        publish(
            &db,
            &output,
            Publication {
                id: 1,
                source: &source,
                relative: Path::new("2020/01/02/cam-na/source.jpg"),
                expected_hash: &hash,
                expected_fingerprint: &fingerprint,
                mode: Mode::Move,
                state: "planned",
            },
        )
        .unwrap();
        assert!(!source.exists());
        db.execute("UPDATE operations SET state='published' WHERE id=1", [])
            .unwrap();
        write_file(&source, b"source");
        assert!(publish(
            &db,
            &output,
            Publication {
                id: 1,
                source: &source,
                relative: Path::new("2020/01/02/cam-na/source.jpg"),
                expected_hash: &hash,
                expected_fingerprint: &fingerprint,
                mode: Mode::Move,
                state: "published",
            },
        )
        .is_err());
        assert_eq!(fs::read(&source).unwrap(), b"source");
        fs::remove_file(&source).unwrap();
        publish(
            &db,
            &output,
            Publication {
                id: 1,
                source: &source,
                relative: Path::new("2020/01/02/cam-na/source.jpg"),
                expected_hash: &hash,
                expected_fingerprint: &fingerprint,
                mode: Mode::Move,
                state: "published",
            },
        )
        .unwrap();
        assert_eq!(fs::read(dest).unwrap(), b"source");
    }

    #[test]
    fn rejects_overlapping_roots_and_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("real.jpg"), b"content");
        symlink(source.join("real.jpg"), source.join("link.jpg")).unwrap();
        assert!(run(args(&source, &source.join("output"), Mode::Copy, false)).is_err());
        assert!(run(args(&source, &output, Mode::Move, false)).unwrap());
        assert!(fs::symlink_metadata(source.join("link.jpg"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn move_handles_hard_linked_sources() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("one.jpg"), b"same");
        fs::hard_link(source.join("one.jpg"), source.join("two.jpg")).unwrap();
        assert!(run(args(&source, &output, Mode::Move, false)).unwrap());
        assert!(!source.join("one.jpg").exists());
        assert!(!source.join("two.jpg").exists());
        assert_eq!(
            fs::read(output.join("2020/01/02/cam-na/one.jpg")).unwrap(),
            b"same"
        );
        assert_eq!(
            fs::read(output.join("2020/01/02/cam-na/dup/two.jpg")).unwrap(),
            b"same"
        );
    }

    #[test]
    fn symlink_mode_handles_duplicates_unknowns_and_reruns() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("one.jpg"), b"same");
        fs::hard_link(source.join("one.jpg"), source.join("two.jpg")).unwrap();
        write_file(&source.join("a/b/c/sidecar.txt"), b"other");
        assert!(run(args(&source, &output, Mode::MoveSymlink, true)).unwrap());
        assert!(!output.exists());
        assert!(!fs::symlink_metadata(source.join("one.jpg"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(run(args(&source, &output, Mode::MoveSymlink, false)).unwrap());
        let id = source_id(&fs::canonicalize(&source).unwrap());
        for (original, target, bytes) in [
            (
                "one.jpg",
                output.join("2020/01/02/cam-na/one.jpg"),
                b"same".as_slice(),
            ),
            (
                "two.jpg",
                output.join("2020/01/02/cam-na/dup/two.jpg"),
                b"same".as_slice(),
            ),
            (
                "a/b/c/sidecar.txt",
                output.join("unknown").join(id).join("a/b/c/sidecar.txt"),
                b"other".as_slice(),
            ),
        ] {
            let link = source.join(original);
            assert!(fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read_link(&link).unwrap(), target);
            assert_eq!(fs::read(&link).unwrap(), bytes);
        }
        assert!(run(args(&source, &output, Mode::MoveSymlink, false)).unwrap());
        assert!(!output.join("2020/01/02/cam-na/dup/two~1.jpg").exists());
    }

    #[test]
    fn symlink_mode_converts_a_previous_copy_without_another_output() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("one.jpg"), b"same");
        assert!(run(args(&source, &output, Mode::Copy, false)).unwrap());
        assert!(run(args(&source, &output, Mode::MoveSymlink, true)).unwrap());
        assert!(fs::symlink_metadata(source.join("one.jpg"))
            .unwrap()
            .file_type()
            .is_file());
        assert!(run(args(&source, &output, Mode::MoveSymlink, false)).unwrap());
        assert_eq!(
            fs::read_link(source.join("one.jpg")).unwrap(),
            output.join("2020/01/02/cam-na/one.jpg")
        );
        assert!(!output.join("2020/01/02/cam-na/dup").exists());
    }

    #[test]
    fn symlink_recovery_resumes_staging_and_rejects_replaced_sources() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("source.jpg");
        let output = t.path().join("output");
        fs::create_dir_all(output.join(".linordmed")).unwrap();
        write_file(&source, b"content");
        let fingerprint = Fingerprint::read(&source).unwrap();
        let hash = hash_file(&source).unwrap();
        let db = Connection::open_in_memory().unwrap();
        setup_db(&db).unwrap();
        let relative = Path::new("2020/01/02/cam-na/source.jpg");
        let dest = output.join(relative);
        db.execute("INSERT INTO operations(source,destination,size,hash,state,mode,canonical,date_source,fingerprint) VALUES(?1,?2,7,?3,'planned','move-symlink',1,'mtime-utc',?4)",
            params![path_blob(&source), path_blob(relative), &hash, serde_json::to_vec(&fingerprint).unwrap()]).unwrap();
        let publication = |state| Publication {
            id: 1,
            source: &source,
            relative,
            expected_hash: &hash,
            expected_fingerprint: &fingerprint,
            mode: Mode::MoveSymlink,
            state,
        };
        publish(&db, &output, publication("planned")).unwrap();
        assert_eq!(fs::read_link(&source).unwrap(), dest);
        db.execute("UPDATE operations SET state='published' WHERE id=1", [])
            .unwrap();
        publish(&db, &output, publication("published")).unwrap();
        fs::remove_file(&source).unwrap();
        symlink(t.path().join("unexpected"), &source).unwrap();
        assert!(publish(&db, &output, publication("published")).is_err());
        assert_eq!(fs::read_link(&source).unwrap(), t.path().join("unexpected"));
        fs::remove_file(&source).unwrap();
        assert!(publish(&db, &output, publication("published")).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"content");
    }

    #[test]
    fn symlink_staging_collision_preserves_source_and_existing_path() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("source");
        let dest = t.path().join("dest");
        write_file(&source, b"content");
        write_file(&dest, b"content");
        let fingerprint = Fingerprint::read(&source).unwrap();
        let mut hash = Sha256::new();
        hash.update(dest.as_os_str().as_bytes());
        hash.update(1_i64.to_le_bytes());
        let temp = t
            .path()
            .join(format!(".linordmed-link-{}", hex::encode(hash.finalize())));
        fs::write(&temp, b"unrelated").unwrap();
        assert!(replace_with_symlink(&source, &dest, 1, &fingerprint).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"content");
        assert_eq!(fs::read(&temp).unwrap(), b"unrelated");
        fs::remove_file(&temp).unwrap();
        symlink(&dest, &temp).unwrap();
        replace_with_symlink(&source, &dest, 1, &fingerprint).unwrap();
        assert_eq!(fs::read_link(&source).unwrap(), dest);
        assert!(fs::symlink_metadata(temp).is_err());
    }

    #[test]
    fn symlink_recovery_uses_original_journal_mode() {
        let t = TempDir::new().unwrap();
        let source = t.path().join("input");
        let output = t.path().join("output");
        write_file(&source.join("one.jpg"), b"same");
        assert!(run(args(&source, &output, Mode::MoveSymlink, false)).unwrap());
        let db = Connection::open(output.join(".linordmed/index.sqlite")).unwrap();
        db.execute("UPDATE operations SET state='published'", [])
            .unwrap();
        drop(db);
        assert!(run(args(&source, &output, Mode::Copy, false)).unwrap());
        assert_eq!(
            fs::read_link(source.join("one.jpg")).unwrap(),
            output.join("2020/01/02/cam-na/one.jpg")
        );
        let db = Connection::open(output.join(".linordmed/index.sqlite")).unwrap();
        let state: String = db
            .query_row("SELECT state FROM operations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(state, "done");
    }
}
