# LinOrdMed

A Linux command-line media organizer. It uses multiple CPU threads to inspect and hash files, sorts recognized media by date, and keeps byte-identical copies in a `dup` directory. It does not transcode or modify file contents.

## Getting started

The repository includes `bin/linordmed-linux-x86_64`, built for the generic x86-64 CPU baseline. It requires a compatible Linux x86-64 system with glibc 2.39 or newer. To build for your own system instead, install Rust and a C compiler and run:

```sh
cargo build --release --locked
./target/release/linordmed --help
```

Install **ExifTool** and **FFprobe** (`libimage-exiftool-perl` and `ffmpeg` on Debian/Ubuntu) to read embedded photo and media dates. If they are unavailable, the program warns and falls back to the file modification date for recognized media.

Start with a dry run:

```sh
./bin/linordmed-linux-x86_64 --output /mnt/sorted --dry-run /mnt/photos /mnt/videos
./bin/linordmed-linux-x86_64 --output /mnt/sorted --threads 4 /mnt/photos /mnt/videos
./bin/linordmed-linux-x86_64 --output /mnt/sorted --mode move /mnt/photos
./bin/linordmed-linux-x86_64 --output /mnt/sorted --mode move-symlink /mnt/photos
```

Copy is the default; `--mode move` removes source files only after copying and verifying their destinations. `--mode move-symlink` instead atomically replaces each verified source file with a symlink to its individual destination, including for duplicates and unknown files. It also converts previously copied sources to links without creating another copy. Existing symlinks are skipped, not followed. Symlinks use absolute paths: moving the output or changing its mount point will break them, and modifying a file through a link modifies the managed output. **Keep a separate backup before using either move mode.** File contents, modification time and permissions are preserved, but ownership, ACLs, extended attributes and other filesystem metadata are not. Empty source directories are not removed.

`--json` emits JSON lines with each action, destination and date source. Warnings go to stderr. Errors result in a nonzero exit status. Paths in JSON output are display strings and may be lossy for non-UTF-8 names; on disk and in the index, their original bytes are preserved.

## Organization

- Recognized image, camera RAW, video and audio formats are placed in `YYYY/MM/DD/`. Recognition uses file signatures and a list of common extensions; it is not exhaustive.
- The first managed copy of each unique byte sequence is canonical. Additional byte-identical files, including those from other dates and source roots, are stored in the canonical file's `dup/` folder. Names are suffixed when necessary; existing files are never intentionally overwritten.
- Unrecognized files, including sidecars such as subtitles and playlists, and recognized media with no valid date retain their entire relative folder hierarchy under `unknown/<source-id>/`. Unknown duplicates are placed beneath the canonical file's `dup/<source-id>/<original-relative-path>`, retaining their original hierarchy there. Identical unknown and recognized files may share a duplicate group.
- Source IDs are derived from the canonical source root path. Reusing the same source root gives it the same ID. Symlinks and special files are not followed or copied.

The date priority is ExifTool `DateTimeOriginal`, `CreationDate`, `CreateDate`, `MediaCreateDate`, then `TrackCreateDate`; if none is valid, FFprobe's format or stream `creation_time` is tried. Finally, recognized media uses the filesystem modification date in UTC. Dates outside 1970–2100 or invalid dates are ignored. Embedded calendar dates are used as supplied, without applying a timezone conversion; video metadata conventions vary between cameras and containers. Review the dry run if dates are important. A missing or failed metadata tool may lead to a less accurate fallback date.

## Safety and recovery

Input roots must not overlap each other or the output. The destination contains `.linordmed/index.sqlite`, a journal and index of managed files, and an exclusive writer lock. Keep this directory with the output: deleting or changing it loses the history needed for deduplication and recovery. Existing unmanaged destination files are not indexed or deduplicated; they are left untouched and name collisions are resolved with suffixes.

Files are SHA-256 hashed and then compared byte-for-byte before being classified as duplicates. Output is written to a temporary file, verified, flushed, and published without replacing an existing path. An interrupted operation is recovered on the next non-dry run **using its original mode**, even if the new run specifies a different mode; if verification fails, processing stops and reports the error. Symlink-mode recovery verifies the destination and checks that the original file is unchanged or already the expected link; an unexpected or missing source is an error. It may leave a temporary `.linordmed-link-...` symlink beside the source until recovery succeeds. A dry run refuses to proceed when recovery is pending. Do not edit, remove, or rename source or managed destination files while the program runs. Filesystem failures and concurrent external changes cannot be made safe by the journal alone.

Metadata extraction and hashing use a configurable bounded worker pool; placement and SQLite writes are serialized. Input paths are collected in memory. Default concurrency is at most four workers; use fewer on a single HDD if random reads slow it down. CUDA is not used: exact duplicate detection is typically storage-bound, and GPU acceleration should only be added if representative end-to-end benchmarks justify it.

## Development

```sh
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

The metadata CLI integration test uses stub executables; additionally validate with your installed ExifTool/FFprobe and representative camera files before relying on date classification.
