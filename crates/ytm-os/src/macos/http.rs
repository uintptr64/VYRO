//! The notification artwork fetch on macOS.
//!
//! `/usr/bin/curl` with the flags that enforce the same limits as the Linux path: https
//! only, no redirects (`--location --max-redirs 0`), 4 s global timeout, 512 KiB ceiling,
//! no shell (the URL is one `argv` element).
//! `NSURLSession` would need an asynchronous delegate and a run loop this crate deliberately
//! does not own; a single short-lived `curl` child is the honest alternative for a 20 KiB
//! thumbnail fetched once per track change. `docs/DECISIONS.md` D-025 records the choice.

use std::process::{Command, Stdio};

use ytm_core::CoreError;

pub(crate) fn fetch(
    url: &str,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, CoreError> {
    if !url.starts_with("https://") {
        return Err(CoreError::InvalidArgument(format!("artwork is not https: {url}")));
    }
    let mut child = Command::new("/usr/bin/curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-redirs",
            "0",
            "--proto",
            "=https",
            "--max-time",
            &format!("{}", timeout.as_secs_f64().max(1.0)),
            "--max-filesize",
            &max_bytes.to_string(),
            "--",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| CoreError::Integration(format!("curl: {error}")))?;
    let mut bytes = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        use std::io::Read as _;
        stdout
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| CoreError::Integration(format!("curl output: {error}")))?;
    }
    let status =
        child.wait().map_err(|error| CoreError::Integration(format!("curl wait: {error}")))?;
    if !status.success() {
        return Err(CoreError::Integration(format!("curl exited with {}", status)));
    }
    if bytes.len() > max_bytes {
        return Err(CoreError::Integration(format!("artwork larger than {max_bytes} bytes")));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_refused_before_any_process_starts() {
        let error = fetch("http://example.test/a.jpg", std::time::Duration::from_secs(4), 1024)
            .unwrap_err();
        assert!(matches!(error, CoreError::InvalidArgument(_)));
        let error =
            fetch("file:///etc/passwd", std::time::Duration::from_secs(4), 1024).unwrap_err();
        assert!(matches!(error, CoreError::InvalidArgument(_)));
    }
}
