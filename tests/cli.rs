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
    fs::write(&exif, "#!/bin/sh\ncase \"$*\" in *-ver*) echo 1;; *image.jpg*) echo '[{\"DateTimeOriginal\":\"2018:04:05 12:34:56+02:00\",\"CreateDate\":\"2019:06:07 12:00:00\"}]';; *) echo '[{}]';; esac\n").unwrap();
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
        fs::read(output.join("2018/04/05/image.jpg")).unwrap(),
        b"image"
    );
    assert_eq!(
        fs::read(output.join("2021/08/09/movie.mp4")).unwrap(),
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
