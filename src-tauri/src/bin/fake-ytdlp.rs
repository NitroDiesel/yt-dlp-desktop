use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, exit},
    thread,
    time::{Duration, Instant},
};

const PREFIX: &str = "__YTDLP_GUI__";

fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    let scenario = args.last().map(String::as_str).unwrap_or_default();
    if scenario.contains("cancel") {
        loop {
            thread::sleep(Duration::from_millis(100));
        }
    }
    if let Some(output) = scenario.strip_prefix("hold-pipes:") {
        // Until the test deletes the output. The limit is longer than the test
        // waits, so a runner that waits for this process still fails the test.
        let started = Instant::now();
        while Path::new(output).exists() && started.elapsed() < Duration::from_secs(14) {
            thread::sleep(Duration::from_millis(20));
        }
        return;
    }
    if scenario.contains("failure") {
        eprintln!("ERROR: HTTP Error 429: Too Many Requests token=private-value");
        exit(1);
    }
    if scenario.contains("invalid-bytes") {
        for bytes in [&b"broken \xFF line\n"[..], b"after\n"] {
            std::io::stdout().write_all(bytes).unwrap();
            std::io::stderr().write_all(bytes).unwrap();
        }
    }
    // A file is written only when the caller chose an output folder.
    let folder = args
        .iter()
        .position(|argument| argument == "-P")
        .map(|index| PathBuf::from(&args[index + 1]));
    let output = match &folder {
        Some(folder) => folder.join("fixture.webm"),
        None => PathBuf::from("fixture.webm"),
    };
    if output.exists() {
        // yt-dlp skips a file that is already there but still reports it.
        println!(
            r#"{PREFIX}{{"v":1,"kind":"download","status":"finished","downloadedBytes":null,"totalBytes":100}}"#
        );
    } else {
        if folder.is_some() {
            std::fs::write(&output, scenario).unwrap();
        }
        println!(
            r#"{PREFIX}{{"v":1,"kind":"download","status":"downloading","downloadedBytes":25,"totalBytes":100,"totalBytesEstimate":null,"speed":50,"eta":2,"filename":"fixture.part","playlistIndex":null,"playlistCount":null}}"#
        );
    }
    eprintln!(
        r#"{PREFIX}{{"v":1,"kind":"postprocess","status":"started","postprocessor":"Merger","filename":"fixture.webm"}}"#
    );
    if scenario.contains("no-output") {
        exit(101);
    }
    println!(
        r#"{PREFIX}{{"v":1,"kind":"after_move","filepath":{},"title":"Fixture media"}}"#,
        serde_json::to_string(&output.to_string_lossy()).unwrap()
    );
    if scenario.contains("lingering") {
        // The child inherits stdout and stderr and outlives this process.
        #[allow(clippy::zombie_processes)]
        Command::new(std::env::current_exe().unwrap())
            .arg(format!("hold-pipes:{}", output.display()))
            .spawn()
            .unwrap();
    }
    if scenario.contains("limit") {
        exit(101);
    }
}
