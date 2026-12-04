use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use tempfile::TempDir;

#[test]
fn cli_prefers_exif_then_uses_ffprobe_and_json_reports_provenance() {
    let temp = TempDir::new().unwrap();
    let input = temp.path().join("input");
    let output = temp.path().join("output");
    let tools = temp.path().join("tools");
    fs::create_dir(&input).unwrap();
    fs::create_dir(&tools).unwrap();
    fs::write(input.join("image.jpg"), b"image").unwrap();
    fs::write(input.join("movie.mp4"), b"movie").unwrap();
    let exif = tools.join("exiftool");
    fs::write(&exif, "#!/bin/sh\ncase \"$*\" in *-ver*) echo 1;; *image.jpg*) echo '[{\"DateTimeOriginal\":\"2018:04:05 12:34:56+02:00\",\"CreateDate\":\"2019:06:07 12:00:00\",\"Model\":\"Alpha\"}]';; *) echo '[{\"Model\":\"Beta\"}]';; esac\n").unwrap();
    fs::set_permissions(&exif, fs::Permissions::from_mode(0o755)).unwrap();
    let probe = tools.join("ffprobe");
    fs::write(&probe, "#!/bin/sh\ncase \"$*\" in *-version*) echo 1;; *) echo '{\"format\":{\"tags\":{\"creation_time\":\"2021-08-09T10:11:12Z\"}}}';; esac\n").unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_linordmed"))
        .env("PATH", &tools)
        .args(["--output", output.to_str().unwrap(), "--json"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::read(output.join("2018/04/05/cam-Alpha/image.jpg")).unwrap(),
        b"image"
    );
    assert_eq!(
        fs::read(output.join("2021/08/09/cam-Beta/movie.mp4")).unwrap(),
        b"movie"
    );
    let events: Vec<serde_json::Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["date_source"], "embedded");
    assert_eq!(events[1]["date_source"], "ffprobe");
}

#[test]
fn cli_move_symlink_preview_and_execution() {
    let temp = TempDir::new().unwrap();
    let input = temp.path().join("input");
    let output = temp.path().join("output");
    let source = input.join("nested/file.txt");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, b"example").unwrap();
    let run = |dry_run: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_linordmed"));
        command.args([
            "--output",
            output.to_str().unwrap(),
            "--mode",
            "move-symlink",
            "--json",
        ]);
        if dry_run {
            command.arg("--dry-run");
        }
        let result = command.arg(&input).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
    };
    assert_eq!(run(true)["action"], "would-link");
    assert!(!output.exists());
    let event = run(false);
    assert_eq!(event["action"], "linked");
    let target = fs::read_link(&source).unwrap();
    assert!(target.is_absolute());
    assert_eq!(
        target.to_str().unwrap(),
        event["destination"].as_str().unwrap()
    );
    assert_eq!(fs::read(&source).unwrap(), b"example");
}

#[test]
fn camera_model_inheritance_moves_dated_media_into_camera_folders() {
    let temp = TempDir::new().unwrap();
    let input = temp.path().join("input");
    let output = temp.path().join("output");
    let tools = temp.path().join("tools");
    fs::create_dir(&tools).unwrap();
    fs::create_dir_all(input.join("DCIM")).unwrap();
    fs::create_dir_all(input.join("other")).unwrap();
    for (name, bytes) in [
        ("00.jpg", "first"),
        ("01.jpg", "image-a"),
        ("02.mov", "video-a"),
        ("03.mov", "video-b"),
        ("04.mov", "video-c"),
        ("05.jpg", "image-b"),
        ("06.mov", "video-d"),
        ("07.mov", "video-e"),
        ("08.mov", "video-f"),
        ("09.jpg", "image-a"),
    ] {
        fs::write(input.join("DCIM").join(name), bytes).unwrap();
    }
    fs::write(input.join("other/01.mov"), "other").unwrap();
    let exif = tools.join("exiftool");
    fs::write(
        &exif,
        r#"#!/bin/sh
        case "$*" in
         *-ver*) echo 1;;
         *01.jpg*) echo '[{"DateTimeOriginal":"2020:01:02 12:00:00","Model":"Canon EOS R"}]';;
         *05.jpg*) echo '[{"DateTimeOriginal":"2020:01:02 12:00:00","Model":"A/B"}]';;
         *07.mov*|*08.mov*) echo '[{"DateTimeOriginal":"2020:01:03 12:00:00"}]';;
         *09.jpg*) echo '[{"DateTimeOriginal":"2020:01:03 12:00:00","Model":"Other"}]';;
         *) echo '[{"DateTimeOriginal":"2020:01:02 12:00:00"}]';;
        esac
        "#,
    )
    .unwrap();
    fs::set_permissions(&exif, fs::Permissions::from_mode(0o755)).unwrap();
    let run = |dry_run: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_linordmed"));
        cmd.env("PATH", &tools).args([
            "--output",
            output.to_str().unwrap(),
            "--mode",
            "move",
            "--threads",
            "1",
            "--json",
        ]);
        if dry_run {
            cmd.arg("--dry-run");
        }
        let result = cmd.arg(&input).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let preview = run(true);
    assert!(!output.exists());
    let actual = run(false);
    let destinations = |events: &[serde_json::Value]| -> Vec<String> {
        events
            .iter()
            .map(|event| event["destination"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(destinations(&preview), destinations(&actual));
    for relative in [
        "2020/01/02/cam-na/00.jpg",
        "2020/01/02/cam-Canon%20EOS%20R/01.jpg",
        "2020/01/02/cam-Canon%20EOS%20R/02.mov",
        "2020/01/02/cam-Canon%20EOS%20R/03.mov",
        "2020/01/02/cam-Canon%20EOS%20R/04.mov",
        "2020/01/02/cam-A%2FB/05.jpg",
        "2020/01/02/cam-A%2FB/06.mov",
        "2020/01/03/cam-na/07.mov",
        "2020/01/03/cam-na/08.mov",
        "2020/01/02/cam-Canon%20EOS%20R/dup/09.jpg",
        "2020/01/02/cam-na/01.mov",
    ] {
        assert!(output.join(relative).is_file(), "missing {relative}");
    }
    for day in ["2020/01/02", "2020/01/03"] {
        assert!(fs::read_dir(output.join(day)).unwrap().all(|e| e
            .unwrap()
            .file_type()
            .unwrap()
            .is_dir()));
    }
    assert!(!input.join("DCIM/01.jpg").exists());
}

#[test]
fn scan_report_drives_move_of_confirmed_folders_only() {
    let temp = TempDir::new().unwrap();
    let input = temp.path().join("input");
    let output = temp.path().join("output");
    let report = temp.path().join("report.md");
    fs::create_dir_all(input.join("DCIM")).unwrap();
    fs::create_dir_all(input.join("mixed")).unwrap();
    fs::write(input.join("DCIM/a.jpg"), b"photo").unwrap();
    fs::write(input.join("mixed/b.jpg"), b"other").unwrap();
    fs::write(input.join("mixed/notes.txt"), b"text").unwrap();
    let scan = Command::new(env!("CARGO_BIN_EXE_linordmed-scan"))
        .args(["--output", report.to_str().unwrap()])
        .arg(&input)
        .output()
        .unwrap();
    assert!(scan.status.success());
    let result = Command::new(env!("CARGO_BIN_EXE_linordmed"))
        .args(["--mode", "move", "--output", output.to_str().unwrap()])
        .arg("--from-report")
        .arg(&report)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!input.join("DCIM/a.jpg").exists());
    assert!(input.join("mixed/b.jpg").exists());
    assert!(input.join("mixed/notes.txt").exists());
}
