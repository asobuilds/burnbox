#[path = "support/mod.rs"]
mod support;

use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn scrub_overwrites_file_contents_before_removal() {
    const NAME: &str = "zero_canary.txt";
    const SECRET: &str = "burnbox-zeroize-marker-6f8d2c";

    let dir = support::temp_dir("zeroize");
    let source = dir.join(NAME);
    std::fs::write(&source, SECRET).expect("write copy-in source");

    let mut child = support::core_command()
        .args(["--mode", "offline", "--ram-mb", "16", "--copy-in"])
        .arg(&source)
        .args(["--target", "/bin/sleep", "--", "2"])
        .spawn()
        .expect("spawn burnbox-core");

    let mut stderr_handle = child.stderr.take().expect("stderr pipe");
    let stdout = child.stdout.take().expect("stdout pipe");
    let mut lines = BufReader::new(stdout).lines();
    let started: Value = serde_json::from_str(
        &lines
            .next()
            .expect("started status line")
            .expect("read started line"),
    )
    .expect("started JSON");
    assert_eq!(started["status"], "started");
    let workspace = support::workspace_from_started(&started);
    let staged = Path::new(&workspace).join(NAME);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut held = None;
    while Instant::now() < deadline {
        if let Ok(file) = File::open(&staged) {
            held = Some(file);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let mut held = held.expect("staged file never became visible");
    let expected_len = held.metadata().expect("staged file metadata").len();

    let mut before = String::new();
    held.read_to_string(&mut before).expect("read staged file");
    assert_eq!(before, SECRET, "staged file did not contain the canary");
    held.seek(SeekFrom::Start(0)).expect("rewind staged file");

    let status = child.wait().expect("wait for burnbox-core");
    assert_eq!(status.code(), Some(0), "clean target exit expected");

    let wiped: Value = serde_json::from_str(
        &lines
            .next()
            .expect("wiped status line")
            .expect("read wiped line"),
    )
    .expect("wiped JSON");
    assert_eq!(wiped["status"], "wiped");
    assert!(
        !Path::new(&workspace).exists(),
        "workspace was not removed: {workspace}"
    );

    let mut after = Vec::new();
    held.read_to_end(&mut after).expect("read scrubbed file");
    assert_eq!(after.len() as u64, expected_len, "scrub changed file length");
    assert!(
        after.iter().all(|byte| *byte == 0),
        "scrubbed file still contains non-zero data: {after:?}"
    );

    let mut stderr_bytes = Vec::new();
    stderr_handle
        .read_to_end(&mut stderr_bytes)
        .expect("read stderr");
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    assert!(
        !stderr.contains("workspace zeroize failed"),
        "zeroize reported failure: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
