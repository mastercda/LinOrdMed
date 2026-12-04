use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn write(path: &Path, content: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn scan(root: &Path, report: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_linordmed-scan"))
        .args(["--output", report.to_str().unwrap(), "--threads", "2"])
        .arg(root)
        .output()
        .unwrap()
}

fn row<'a>(report: &'a str, path: &Path) -> Vec<&'a str> {
    report
        .lines()
        .find(|line| line.starts_with(&format!("| {} |", path.display())))
        .unwrap_or_else(|| panic!("missing {} in report:\n{report}", path.display()))
        .split(" | ")
        .collect()
}

#[test]
fn finds_recursive_media_folders_and_sampled_candidates_sorted_by_size() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("input");
    let a = root.join("DCIM");
    let b = root.join("backup");
    let c = root.join("different");
    for folder in [&a, &b, &c] {
        for name in [
            "a.jpg", "b.jpg", "c.jpg", "d.jpg", "e.jpg", "f.jpg", "g.jpg", "h.jpg",
        ] {
            write(&folder.join("nested").join(name), b"same");
        }
    }
    // Same size, unsampled file differs: the report must call this only a potential match.
    write(&b.join("nested/c.jpg"), b"diff");
    // A selected sample differs, so this one must not match.
    write(&c.join("nested/d.jpg"), b"diff");
    write(&root.join("misc/file.txt"), b"text");
    let output = temp.path().join("report.md");
    let result = scan(&root, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report = fs::read_to_string(output).unwrap();
    assert!(report.contains("potential matches"));
    let a_row = row(&report, &a);
    let b_row = row(&report, &b);
    let c_row = row(&report, &c);
    assert_eq!(a_row[1], "yes");
    assert_eq!(a_row[2], "32");
    assert_eq!(a_row[3], "8");
    assert_eq!(a_row[4], "8");
    assert_eq!(a_row[5], b_row[5]);
    assert_ne!(a_row[5], "-");
    assert_eq!(a_row[6], "5");
    assert_eq!(a_row[7], "Y |");
    assert_eq!(c_row[5], "-");
    assert_eq!(row(&report, &root)[1], "no");
    assert_eq!(row(&report, &root)[2], "100");
    assert_eq!(row(&report, &a.join("nested"))[1], "yes");
    let sizes: Vec<u64> = report
        .lines()
        .filter(|l| l.starts_with("| /"))
        .map(|line| line.split(" | ").nth(2).unwrap().parse().unwrap())
        .collect();
    assert!(sizes.windows(2).all(|pair| pair[0] >= pair[1]));
}

#[test]
fn incomplete_subtrees_are_visible_but_never_classified_as_duplicates() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("input");
    for dir in ["one", "two"] {
        write(&root.join(dir).join("photo.jpg"), b"same");
        symlink("photo.jpg", root.join(dir).join("link.jpg")).unwrap();
    }
    let output = temp.path().join("report.md");
    let result = scan(&root, &output);
    assert!(!result.status.success());
    let report = fs::read_to_string(output).unwrap();
    assert_eq!(row(&report, &root)[1], "unknown");
    assert_eq!(row(&report, &root.join("one"))[1], "unknown");
    assert_eq!(row(&report, &root.join("two"))[5], "-");
    assert!(report.contains("symlink or special file skipped"));
}

#[test]
fn refuses_to_overwrite_reports_or_scan_inside_output() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("input");
    write(&root.join("photo.jpg"), b"photo");
    let outside = temp.path().join("existing.md");
    fs::write(&outside, "keep").unwrap();
    assert!(!scan(&root, &outside).status.success());
    assert_eq!(fs::read_to_string(outside).unwrap(), "keep");
    assert!(!scan(&root, &root.join("report.md")).status.success());
    assert!(!root.join("report.md").exists());
}

#[test]
fn differently_named_files_and_empty_folders_do_not_match() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("input");
    write(&root.join("a/one.jpg"), b"same");
    write(&root.join("b/two.jpg"), b"same");
    fs::create_dir_all(root.join("empty1")).unwrap();
    fs::create_dir_all(root.join("empty2")).unwrap();
    let output = temp.path().join("report.md");
    assert!(scan(&root, &output).status.success());
    let report = fs::read_to_string(output).unwrap();
    for dir in ["a", "b", "empty1", "empty2"] {
        assert_eq!(row(&report, &root.join(dir))[5], "-");
    }
    assert_eq!(row(&report, &root.join("empty1"))[1], "no");
}

#[test]
fn matches_between_distinct_roots_and_rejects_overlaps() {
    let temp = TempDir::new().unwrap();
    let one = temp.path().join("one");
    let two = temp.path().join("two");
    write(&one.join("photo.jpg"), b"same");
    write(&two.join("photo.jpg"), b"same");
    let output = temp.path().join("report.md");
    let result = Command::new(env!("CARGO_BIN_EXE_linordmed-scan"))
        .arg("--output")
        .arg(&output)
        .arg(&one)
        .arg(&two)
        .output()
        .unwrap();
    assert!(result.status.success());
    let report = fs::read_to_string(output).unwrap();
    assert_eq!(row(&report, &one)[5], row(&report, &two)[5]);
    assert_ne!(row(&report, &one)[5], "-");
    assert_eq!(row(&report, &one)[6], "1");
    let result = Command::new(env!("CARGO_BIN_EXE_linordmed-scan"))
        .arg("--output")
        .arg(temp.path().join("other.md"))
        .arg(temp.path())
        .arg(&one)
        .output()
        .unwrap();
    assert!(!result.status.success());
}
