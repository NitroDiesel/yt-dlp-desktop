//! Reads child-process pipes without trusting their encoding or lifetime.

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    task::JoinHandle,
    time::{Duration, timeout},
};

use super::process::terminate_process_tree;

/// Bytes kept from one line; the rest is read and dropped.
const MAX_LINE_BYTES: usize = 64 * 1024;
/// How long a pipe may stay open after the process that owned it has exited.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the pipe gets to close once the leftover processes were killed.
const KILL_TIMEOUT: Duration = Duration::from_secs(1);

/// Calls `on_line` for every line until the pipe closes. Invalid UTF-8 is
/// replaced instead of ending the stream, which would close the pipe under a
/// running child.
pub(crate) async fn read_lines(reader: impl AsyncRead + Unpin, mut on_line: impl FnMut(String)) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut pending = false;
    loop {
        let (used, ended) = match reader.fill_buf().await {
            Ok([]) | Err(_) => break,
            Ok(buffer) => {
                let newline = buffer.iter().position(|byte| *byte == b'\n');
                let content = &buffer[..newline.unwrap_or(buffer.len())];
                let kept = content.len().min(MAX_LINE_BYTES - line.len());
                line.extend_from_slice(&content[..kept]);
                (
                    content.len() + usize::from(newline.is_some()),
                    newline.is_some(),
                )
            }
        };
        reader.consume(used);
        pending = !ended;
        if ended {
            on_line(decode(&line));
            line.clear();
        }
    }
    if pending {
        on_line(decode(&line));
    }
}

fn decode(line: &[u8]) -> String {
    String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).into_owned()
}

/// Waits for a pipe reader after its process exited. A surviving descendant can
/// hold the pipe open forever, so the wait is bounded: the rest of the process
/// tree is killed, and a reader that still cannot finish is dropped. Drain both
/// pipes of a process together, or a surviving descendant costs the waits twice.
pub(crate) async fn drain<T>(pid: u32, mut reader: JoinHandle<T>) -> Option<T> {
    if let Ok(result) = timeout(DRAIN_TIMEOUT, &mut reader).await {
        return result.ok();
    }
    terminate_process_tree(pid, false).await;
    if let Ok(result) = timeout(KILL_TIMEOUT, &mut reader).await {
        return result.ok();
    }
    reader.abort();
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lines_of(bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        read_lines(bytes, |line| lines.push(line)).await;
        lines
    }

    #[tokio::test]
    async fn invalid_bytes_do_not_end_the_stream() {
        assert_eq!(
            lines_of(b"one\r\n\xFFtwo\n\nlast").await,
            ["one", "\u{FFFD}two", "", "last"]
        );
    }

    #[tokio::test]
    async fn an_endless_line_is_bounded() {
        let mut bytes = vec![b'x'; MAX_LINE_BYTES * 3];
        bytes.extend_from_slice(b"\nnext\n");
        let lines = lines_of(&bytes).await;
        assert_eq!(lines[0].len(), MAX_LINE_BYTES);
        assert_eq!(lines[1], "next");
    }
}
