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
