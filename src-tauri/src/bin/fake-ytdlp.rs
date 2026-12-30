use std::{
    io::Write,
    path::PathBuf,
    process::{Command, exit},
    thread,
    time::{Duration, Instant},
};

const PREFIX: &str = "__YTDLP_GUI__";

fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    if let Some(call) = args
        .iter()
        .find(|argument| ["--version", "--update"].contains(&argument.as_str()))
    {
        return answer_engine_check(call);
    }
    // Stands in for an FFmpeg that is still busy when the user cancels.
    if args.iter().any(|argument| argument == "framecrc") {
        return thread::sleep(Duration::from_secs(15));
    }
    let scenario = args.last().map(String::as_str).unwrap_or_default();
    if scenario.contains("cancel") {
        println!("waiting for cancellation");
        thread::sleep(Duration::from_secs(15));
        return;
    }
    if scenario == "hold-pipes" {
        // The test drops its temporary folder once the runner returns. Keep
        // both pipes open past its deadline even if the runner never returns.
        let output = PathBuf::from(&args[1]);
        let started = Instant::now();
        while output.exists() && started.elapsed() < Duration::from_secs(14) {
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
            .arg(output)
            .arg("hold-pipes")
            .spawn()
            .unwrap();
    }
    if scenario.contains("limit") {
        exit(101);
    }
}

/// Logs when the call starts and ends, in the folder above the engine's own, so
/// a test can see which copy ran, in what order, and whether two overlapped.
fn answer_engine_check(call: &str) {
    let engine = std::env::current_exe().unwrap();
    let folder = engine.parent().unwrap();
    let name = folder.file_name().unwrap().to_string_lossy();
    let log = |event: &str| {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(folder.with_file_name("calls.txt"))
            .unwrap();
        file.write_all(format!("{name} {call} {event}\n").as_bytes())
            .unwrap();
    };
    log("start");
    thread::sleep(Duration::from_millis(200));
    println!("2026.01.01");
    log("end");
}
