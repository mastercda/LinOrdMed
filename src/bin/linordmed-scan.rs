use clap::Parser;
use linordmed::checked_is_media;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Parser)]
#[command(version, about = "Find media-only and potentially duplicate folders")]
struct Args {
    /// Create a new Markdown report outside the scanned roots.
    #[arg(short, long)]
    output: PathBuf,
    /// Maximum concurrent sample hashing workers.
    #[arg(short, long, default_value_t = default_threads(), value_parser = parse_threads)]
    threads: usize,
    /// Directories to scan recursively.
    #[arg(required = true)]
    roots: Vec<PathBuf>,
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

#[derive(Clone, Debug, Eq, PartialEq)]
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
struct Entry {
    relative: PathBuf,
    fingerprint: Fingerprint,
    media: bool,
}

struct Folder {
    path: PathBuf,
    files: Vec<Entry>,
    dirs: Vec<PathBuf>,
    complete: bool,
    size: u64,
    media_count: usize,
    group: Option<usize>,
    samples: usize,
}

impl Folder {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            files: Vec::new(),
            dirs: Vec::new(),
            complete: true,
            size: 0,
            media_count: 0,
            group: None,
            samples: 0,
        }
    }

    fn add_child(&mut self, child: &Folder, name: &Path) {
        self.complete &= child.complete;
        self.size += child.size;
        self.media_count += child.media_count;
        self.dirs.push(name.to_path_buf());
        self.dirs
            .extend(child.dirs.iter().map(|dir| name.join(dir)));
        self.files.extend(child.files.iter().map(|file| Entry {
            relative: name.join(&file.relative),
            fingerprint: file.fingerprint.clone(),
            media: file.media,
        }));
    }
}

fn issue(issues: &mut Vec<String>, path: &Path, detail: impl std::fmt::Display) {
    issues.push(format!("{}: {detail}", path.display()));
}

fn scan(roots: &[PathBuf]) -> (Vec<Folder>, Vec<String>) {
    let mut folders: BTreeMap<PathBuf, Folder> = BTreeMap::new();
    let mut issues = Vec::new();
    let mut incomplete = Vec::new();
    for root in roots {
        for item in WalkDir::new(root).follow_links(false).contents_first(true) {
            let entry = match item {
                Ok(entry) => entry,
                Err(e) => {
                    let path = e.path().unwrap_or(root);
                    issue(&mut issues, path, &e);
                    incomplete.push(path.to_path_buf());
                    continue;
                }
            };
            let path = entry.path();
            if entry.file_type().is_dir() {
                folders
                    .entry(path.to_path_buf())
                    .or_insert_with(|| Folder::new(path.to_path_buf()));
            } else {
                let parent = path.parent().expect("scanned entry has parent");
                let folder = folders
                    .entry(parent.to_path_buf())
                    .or_insert_with(|| Folder::new(parent.to_path_buf()));
                add_file(folder, path, entry.file_type(), &mut issues);
            }
        }
    }
    for path in incomplete {
        for dir in path.ancestors() {
            if let Some(folder) = folders.get_mut(dir) {
                folder.complete = false;
            }
        }
    }
    let mut paths: Vec<_> = folders.keys().cloned().collect();
    paths.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for path in &paths {
        let Some(mut child) = folders.remove(path) else {
            continue;
        };
        child.files.sort_by(|a, b| a.relative.cmp(&b.relative));
        child.dirs.sort();
        if let Some(parent) = path.parent().and_then(|p| folders.get_mut(p)) {
            parent.add_child(
                &child,
                Path::new(path.file_name().expect("child has filename")),
            );
        }
        folders.insert(path.clone(), child);
    }
    (folders.into_values().collect(), issues)
}

fn add_file(folder: &mut Folder, path: &Path, kind: fs::FileType, issues: &mut Vec<String>) {
    if !kind.is_file() {
        folder.complete = false;
        issue(issues, path, "symlink or special file skipped");
        return;
    }
    let result = (|| -> Result<Entry> {
        let before = Fingerprint::read(path)?;
        let _file = File::open(path)?;
        let media = checked_is_media(path)?;
        if Fingerprint::read(path)? != before {
            return Err("file changed while scanning".into());
        }
        Ok(Entry {
            relative: PathBuf::from(path.file_name().ok_or("file has no name")?),
            fingerprint: before,
            media,
        })
    })();
    match result {
        Ok(file) => {
            folder.size += file.fingerprint.size;
            folder.media_count += usize::from(file.media);
            folder.files.push(file);
        }
        Err(e) => {
            folder.complete = false;
            issue(issues, path, e);
        }
    }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct Structure {
    size: u64,
    files: Vec<(PathBuf, u64)>,
    dirs: Vec<PathBuf>,
}

fn structure(folder: &Folder) -> Structure {
    Structure {
        size: folder.size,
        files: folder
            .files
            .iter()
            .map(|f| (f.relative.clone(), f.fingerprint.size))
            .collect(),
        dirs: folder.dirs.clone(),
    }
}

const SAMPLES: usize = 5;

fn samples(folder: &Folder) -> Vec<&Entry> {
    let n = folder.files.len();
    let last = n - 1;
    let mut positions: Vec<usize> = (0..SAMPLES).map(|i| i * last / (SAMPLES - 1)).collect();
    positions.dedup();
    positions.into_iter().map(|i| &folder.files[i]).collect()
}

fn sample_hashes(folder: &Folder) -> Result<Vec<Vec<u8>>> {
    samples(folder)
        .iter()
        .map(|entry| {
            let path = folder.path.join(&entry.relative);
            if Fingerprint::read(&path)? != entry.fingerprint {
                return Err(format!("file changed: {}", path.display()).into());
            }
            let mut reader = BufReader::new(File::open(&path)?);
            let mut hash = Sha256::new();
            let mut buf = vec![0; 1024 * 1024];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
            }
            if Fingerprint::read(&path)? != entry.fingerprint {
                return Err(format!("file changed: {}", path.display()).into());
            }
            Ok(hash.finalize().to_vec())
        })
        .collect()
}

fn equal_samples(a: &Folder, b: &Folder) -> Result<bool> {
    for (x, y) in samples(a).iter().zip(samples(b)) {
        let a_path = a.path.join(&x.relative);
        let b_path = b.path.join(&y.relative);
        if Fingerprint::read(&a_path)? != x.fingerprint
            || Fingerprint::read(&b_path)? != y.fingerprint
        {
            return Err("sample changed before comparison".into());
        }
        let mut a_reader = BufReader::new(File::open(&a_path)?);
        let mut b_reader = BufReader::new(File::open(&b_path)?);
        let mut a_buf = vec![0; 1024 * 1024];
        let mut b_buf = vec![0; 1024 * 1024];
        let equal = loop {
            let a_n = a_reader.read(&mut a_buf)?;
            let mut b_n = 0;
            while b_n < a_n {
                let n = b_reader.read(&mut b_buf[b_n..a_n])?;
                if n == 0 {
                    break;
                }
                b_n += n;
            }
            if a_n != b_n || a_buf[..a_n] != b_buf[..b_n] {
                break false;
            }
            if a_n == 0 {
                break b_reader.read(&mut b_buf[..1])? == 0;
            }
        };
        if Fingerprint::read(&a_path)? != x.fingerprint
            || Fingerprint::read(&b_path)? != y.fingerprint
        {
            return Err("sample changed during comparison".into());
        }
        if !equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn find_duplicates(folders: &mut [Folder], threads: usize, issues: &mut Vec<String>) -> Result<()> {
    let mut structures: BTreeMap<Structure, Vec<usize>> = BTreeMap::new();
    for (i, folder) in folders.iter().enumerate() {
        if folder.complete && !folder.files.is_empty() {
            structures.entry(structure(folder)).or_default().push(i);
        }
    }
    let candidates: Vec<usize> = structures
        .into_values()
        .filter(|v| v.len() > 1)
        .flatten()
        .collect();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()?;
    let results: Vec<_> = pool.install(|| {
        candidates
            .par_iter()
            .map(|&i| (i, sample_hashes(&folders[i])))
            .collect()
    });
    let mut groups: BTreeMap<(Structure, Vec<Vec<u8>>), Vec<usize>> = BTreeMap::new();
    for (i, result) in results {
        match result {
            Ok(hashes) => groups
                .entry((structure(&folders[i]), hashes))
                .or_default()
                .push(i),
            Err(e) => {
                folders[i].complete = false;
                issue(issues, &folders[i].path, e);
            }
        }
    }
    let mut next = 1;
    for candidates in groups.into_values().filter(|v| v.len() > 1) {
        let mut partitions: Vec<Vec<usize>> = Vec::new();
        let mut group_error = false;
        for &i in &candidates {
            let mut found = false;
            for partition in &mut partitions {
                match equal_samples(&folders[partition[0]], &folders[i]) {
                    Ok(true) => {
                        partition.push(i);
                        found = true;
                        break;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        issue(issues, &folders[i].path, e);
                        group_error = true;
                        found = true;
                        break;
                    }
                }
            }
            if group_error {
                break;
            }
            if !found {
                partitions.push(vec![i]);
            }
        }
        if group_error {
            for i in candidates {
                folders[i].complete = false;
            }
            continue;
        }
        for partition in partitions.into_iter().filter(|v| v.len() > 1) {
            for i in partition {
                folders[i].group = Some(next);
                folders[i].samples = samples(&folders[i]).len();
            }
            next += 1;
        }
    }
    let incomplete: HashSet<PathBuf> = folders
        .iter()
        .filter(|f| !f.complete)
        .flat_map(|f| f.path.ancestors().map(Path::to_path_buf))
        .collect();
    for folder in folders.iter_mut() {
        if incomplete.contains(&folder.path) {
            folder.complete = false;
            folder.group = None;
        }
    }
    let mut group_counts = HashMap::new();
    for group in folders.iter().filter_map(|f| f.group) {
        *group_counts.entry(group).or_insert(0usize) += 1;
    }
    for folder in folders.iter_mut() {
        if folder.group.is_some_and(|group| group_counts[&group] < 2) {
            folder.group = None;
        }
    }
    Ok(())
}

fn escape(s: &str) -> String {
    linordmed::escape_cell(s)
}

fn report(folders: &[Folder], issues: &[String]) -> String {
    let mut out = String::from("# Folder scan report\n\n`is_media` means the folder contains at least one regular file and every recursively contained regular file is recognized media. Unknown indicates an incomplete scan. Sizes and file counts are recursive; parent and child rows overlap. Symlinks and special files are not followed.\n\nDuplicate groups are **potential matches**, not proof: the relative directory structure, filenames and sizes match, and up to 5 evenly spaced corresponding files (by relative path) were compared byte-for-byte. Unsampled files may differ. Empty folders are not duplicate candidates. Do not delete files based on this report alone.\n\n`to_move` defaults to Y for complete folders that contain files and are media-only, otherwise N. Edit it to Y/N, then pass this report to `linordmed --from-report`; child rows of a Y folder are ignored.\n\n| Folder | is_media | Size (bytes) | Files | Media files | Potential duplicate group | Samples compared | to_move |\n| --- | --- | ---: | ---: | ---: | --- | ---: | --- |\n");
    for f in folders {
        let media = if !f.complete {
            "unknown"
        } else if !f.files.is_empty() && f.media_count == f.files.len() {
            "yes"
        } else {
            "no"
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |\n",
            escape(&f.path.to_string_lossy()),
            media,
            f.size,
            f.files.len(),
            f.media_count,
            f.group.map_or_else(|| "-".into(), |g| format!("D{g}")),
            if f.group.is_some() {
                f.samples.to_string()
            } else {
                "-".into()
            },
            if media == "yes" { "Y" } else { "N" }
        ));
    }
    if !issues.is_empty() {
        out.push_str("\n## Scan issues\n\n");
        for message in issues {
            out.push_str(&format!("- {}\n", escape(message)));
        }
    }
    out
}

fn run(args: Args) -> Result<bool> {
    let mut roots = Vec::new();
    for root in &args.roots {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(format!("not a directory: {}", root.display()).into());
        }
        if roots
            .iter()
            .any(|r: &PathBuf| root.starts_with(r) || r.starts_with(&root))
        {
            return Err("scan roots must not overlap".into());
        }
        roots.push(root);
    }
    let parent = args
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let output =
        fs::canonicalize(parent)?.join(args.output.file_name().ok_or("invalid report path")?);
    if roots.iter().any(|root| output.starts_with(root)) {
        return Err("report must be outside the scanned roots".into());
    }
    let mut report_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)?;
    let (mut folders, mut issues) = scan(&roots);
    find_duplicates(&mut folders, args.threads, &mut issues)?;
    folders.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    report_file.write_all(report(&folders, &issues).as_bytes())?;
    report_file.sync_all()?;
    println!("Wrote {} folders to {}", folders.len(), output.display());
    if !issues.is_empty() {
        eprintln!("{} scan issues; see report", issues.len());
    }
    Ok(issues.is_empty())
}

fn main() {
    match run(Args::parse()) {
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
    use tempfile::TempDir;

    #[test]
    fn changed_samples_are_reported_and_do_not_create_matches() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("input");
        for dir in ["one", "two"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("photo.jpg"), b"same").unwrap();
        }
        let (mut folders, mut issues) = scan(std::slice::from_ref(&root));
        fs::remove_file(root.join("one/photo.jpg")).unwrap();
        find_duplicates(&mut folders, 2, &mut issues).unwrap();
        assert!(!issues.is_empty());
        assert!(folders.iter().all(|f| f.group.is_none()));
        assert!(!folders.iter().find(|f| f.path == root).unwrap().complete);
    }

    #[test]
    fn sample_count_is_between_one_and_five() {
        let mut folder = Folder::new(PathBuf::from("root"));
        let fingerprint = Fingerprint {
            dev: 1,
            ino: 1,
            size: 0,
            mtime: 0,
            mtime_nsec: 0,
            ctime: 0,
            ctime_nsec: 0,
        };
        for count in 1..=5 {
            folder.files.push(Entry {
                relative: PathBuf::from(count.to_string()),
                fingerprint: fingerprint.clone(),
                media: true,
            });
            assert_eq!(samples(&folder).len(), count.min(5));
        }
    }
}
