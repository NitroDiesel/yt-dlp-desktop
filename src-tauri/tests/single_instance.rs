//! Launches real processes that share one single-instance lock, which on Linux is a name on the
//! D-Bus session bus. Each process is this test binary running `instance` with a mock window
//! system and a made-up app identifier, so an installed app and its data are never involved.
//!
//! It needs a session bus, so it is ignored by default. Run it on a private one:
//! `dbus-run-session -- cargo test --all-features --test single_instance -- --ignored`
#![cfg(target_os = "linux")]

use std::{
    env,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use tauri::test::{mock_builder, mock_context, noop_assets};

const IDENTIFIER_ENV: &str = "SINGLE_INSTANCE_TEST_IDENTIFIER";
const TIMEOUT: Duration = Duration::from_secs(30);
/// Printed by an instance that found no other one and started.
const STARTED: &str = "STARTED";
/// Printed by the running instance's callback, before the arguments and folder it received.
const FORWARDED: &str = "FORWARDED ";

struct Instance {
    child: Child,
    /// The instance runs until this closes.
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Instance {
    /// `marker` is a test filter that matches nothing, so it only shows up in the arguments.
    fn launch(identifier: &str, folder: &Path, marker: &str) -> Self {
        let mut child = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", "instance", "--nocapture", marker])
            .env(IDENTIFIER_ENV, identifier)
            .env("HOME", folder)
            .env("XDG_CONFIG_HOME", folder)
            .env("XDG_DATA_HOME", folder)
            .env("XDG_CACHE_HOME", folder)
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
        }
    }

    /// Waits for a line that starts with `prefix` and returns the rest of it.
    fn expect_line(&self, prefix: &str) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|error| panic!("no {prefix:?} line: {error}"));
            if let Some(rest) = line.strip_prefix(prefix) {
                return rest.to_owned();
            }
        }
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the instance did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn quit(mut self) {
        drop(self.stdin.take());
        let status = self.wait();
        assert!(
            status.success(),
            "the instance did not exit cleanly: {status}"
        );
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Launches an instance while `running` is open: it must hand over its arguments and folder and
/// exit successfully without starting.
fn assert_forwards(running: &Instance, identifier: &str, folder: &Path, marker: &str) {
    let mut second = Instance::launch(identifier, folder, marker);
    let status = second.wait();
    assert!(status.success(), "the second launch failed: {status}");
    let output: Vec<String> = second.lines.iter().collect();
    assert!(
        !output.iter().any(|line| line == STARTED),
        "the second launch started: {output:?}"
    );

    let (args, cwd): (Vec<String>, String) =
        serde_json::from_str(&running.expect_line(FORWARDED)).unwrap();
    assert_eq!(args.last().map(String::as_str), Some(marker), "{args:?}");
    assert_eq!(Path::new(&cwd), folder);
}

#[test]
#[ignore = "needs a D-Bus session bus"]
fn a_second_launch_reaches_the_running_instance_until_it_quits() {
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().canonicalize().unwrap();
    let identifier = format!("test.ytdlpdesktop.p{}", std::process::id());

    let first = Instance::launch(&identifier, &folder, "first-launch");
    first.expect_line(STARTED);
    assert_forwards(&first, &identifier, &folder, "second-launch");
    // The connection keeps answering after the first call.
    assert_forwards(&first, &identifier, &folder, "third-launch");
    first.quit();

    // The next launch starts and owns the lock. Starting alone would not show that, because the
    // plugin also lets the app start when it can't reach the bus.
    let next = Instance::launch(&identifier, &folder, "next-launch");
    next.expect_line(STARTED);
    assert_forwards(&next, &identifier, &folder, "last-launch");
    next.quit();
}

/// One running app. Does nothing unless [`Instance::launch`] started it.
#[test]
#[ignore = "launched by the other test"]
fn instance() {
    let Ok(identifier) = env::var(IDENTIFIER_ENV) else {
        return;
    };
    let mut context = mock_context(noop_assets());
    context.config_mut().identifier = identifier;
    // The test harness leaves its own text on the current line, so each message starts a new one.
    let app = mock_builder()
        .plugin(tauri_plugin_single_instance::init(|_app, args, cwd| {
            println!("\n{FORWARDED}{}", serde_json::json!([args, cwd]));
        }))
        // A second instance hands over and exits in here.
        .build(context)
        .unwrap();
    println!("\n{STARTED}");

    let _ = std::io::stdin().read_line(&mut String::new());
    app.cleanup_before_exit();
}
