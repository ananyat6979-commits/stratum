//! Export one consistent redb snapshot in (Lamport timestamp, event ID) order.
//! Each frame is a little-endian u32 length followed by the original bincode
//! record. Consumers must check the exit status before accepting a report.
//! A late read or write failure can leave a valid prefix on stdout.
//!
//!     cargo run --bin dump_events -- --path gateway_event_log.redb
//!
//! Use --stats-only for a text count and timestamp range.

use std::io::Write;

use stratum_replay::event_log::AppendOnlyEventLog;

/// Real bug found while verifying this binary: running it directly in
/// a Windows terminal (not piped, as causal-observer's Go wrapper
/// does via os/exec's StdoutPipe) failed with "Windows stdio in
/// console mode does not support writing non-UTF-8 byte sequences",
/// Windows enforces UTF-8 validity specifically on writes through
/// std::io::Stdout's console-mode handling, and this binary's whole
/// output is raw binary bincode bytes, never valid UTF-8 in general.
///
/// FIRST FIX ATTEMPT DID NOT WORK, RECORDED HONESTLY: an earlier
/// version of this function called the Windows CRT's `_setmode` on
/// file descriptor 1 to switch it to binary mode, on the reasoning
/// that this is the standard, documented fix for this class of
/// Rust-on-Windows issue. Verified directly, by hand, in a real
/// unredirected terminal, both before and after that fix: the exact
/// same error fired both times. Most likely cause: `_setmode` patches
/// the C runtime's file descriptor table, but `std::io::Stdout`'s
/// writes may not consistently route through that same descriptor by
/// the time the UTF-8 check fires, especially when a `cargo run`
/// wrapper process is involved. Rather than guess at a second
/// mode-flag-based fix and risk the same false confidence, this
/// version bypasses `std::io::Stdout` for the actual byte writes
/// entirely and writes directly to the raw OS file handle via
/// `std::os::windows::io::FromRawHandle`, which has no console-mode
/// UTF-8 validation layer, that validation is specific to
/// `Stdout`'s console-aware writer, not a property of the underlying
/// handle. `GetStdHandle(STD_OUTPUT_HANDLE)` retrieves the same
/// handle `std::io::stdout()` would have used; wrapping it directly
/// with `std::fs::File::from_raw_handle` and writing through that
/// skips the layer that was rejecting non-UTF-8 bytes.
#[cfg(windows)]
fn raw_stdout_writer() -> Box<dyn Write> {
    use std::fs::File;
    use std::os::windows::io::FromRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(nStdHandle: i32) -> *mut std::ffi::c_void;
    }
    const STD_OUTPUT_HANDLE: i32 = -11;

    // SAFETY: GetStdHandle(STD_OUTPUT_HANDLE) is a well-defined
    // Windows API call returning the process's standard output
    // handle, documented to be valid for the lifetime of the process
    // unless explicitly closed or redirected, neither of which this
    // short-lived CLI does. Wrapping it in a File via
    // from_raw_handle is safe as long as this process doesn't also
    // hold and use std::io::stdout() concurrently for byte writes
    // (it doesn't, see main(), all data writes go through this
    // writer, only the human-readable progress line uses eprintln!,
    // a separate stream, stderr).
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let file = unsafe { File::from_raw_handle(handle as *mut _) };
    Box::new(file)
}

#[cfg(not(windows))]
fn raw_stdout_writer() -> Box<dyn Write> {
    Box::new(std::io::stdout())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let stats_only = args.iter().any(|a| a == "--stats-only");

    let path = args
        .iter()
        .skip_while(|a| a.as_str() != "--path")
        .nth(1)
        .cloned()
        .unwrap_or_else(|| {
            eprintln!("usage: dump_events --path <event_log.redb> [--stats-only]");
            std::process::exit(2);
        });

    let log = AppendOnlyEventLog::open_existing(&path, "dump_events").unwrap_or_else(|e| {
        eprintln!("failed to open event log at {path}: {e}");
        std::process::exit(1);
    });

    let mut count = 0u64;
    let mut range: Option<(u64, u64)> = None;
    let mut writer = (!stats_only).then(|| std::io::BufWriter::new(raw_stdout_writer()));
    let result = log.visit_events(|event, bytes| {
        if let Some(writer) = &mut writer {
            let len = u32::try_from(bytes.len()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "event exceeds frame size")
            })?;
            writer.write_all(&len.to_le_bytes())?;
            writer.write_all(bytes)?;
        } else {
            let ts = event.lamport_ts;
            let (min, max) = range.get_or_insert((ts, ts));
            *min = (*min).min(ts);
            *max = (*max).max(ts);
        }
        count += 1;
        Ok(())
    });
    if let Err(e) = result {
        eprintln!("failed to export events from {path}: {e}");
        std::process::exit(1);
    }

    if let Some(mut writer) = writer {
        writer.flush().unwrap_or_else(|e| {
            eprintln!("failed flushing stdout: {e}");
            std::process::exit(1);
        });
        eprintln!("dump_events: wrote {count} events from {path}");
    } else {
        println!("{count} events in {path}");
        if let Some((min, max)) = range {
            println!("lamport_ts range: {min} .. {max}");
        }
    }
}
