//! Native file chooser helpers (F372).
//!
//! Windows uses the common Open File dialog (`GetOpenFileNameW`) with a `.css` filter;
//! Linux falls back to `zenity`/`kdialog` when present. The picker runs only from an
//! explicit user action and returns `None` on cancel or when no native dialog is available.

use std::path::PathBuf;

/// The Windows filter string: CSS files first, all files second.
pub fn css_filter_pairs() -> [(&'static str, &'static str); 2] {
    [("CSS files (*.css)", "*.css"), ("All files (*.*)", "*.*")]
}

/// Opens the native file picker for a custom CSS file. Returns `None` on cancel or when
/// no native dialog can be shown.
pub fn pick_css_file() -> Option<PathBuf> {
    pick_css_file_with_title("Choose a custom CSS file")
}

/// Same as [`pick_css_file`] with a caller-provided title (tests/screenshots).
pub fn pick_css_file_with_title(title: &str) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        windows_pick(title)
    }
    #[cfg(not(target_os = "windows"))]
    {
        unix_pick(title)
    }
}

#[cfg(target_os = "windows")]
fn windows_pick(title: &str) -> Option<PathBuf> {
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };
    use windows::core::{PCWSTR, PWSTR};

    let mut filter: Vec<u16> = Vec::new();
    for (label, pattern) in css_filter_pairs() {
        filter.extend(label.encode_utf16());
        filter.push(0);
        filter.extend(pattern.encode_utf16());
        filter.push(0);
    }
    filter.push(0);
    let title_wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let mut buffer = vec![0u16; 32_768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrTitle: PCWSTR(title_wide.as_ptr()),
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: the buffers are live for the duration of the call and NUL-terminated.
    let chosen = unsafe { GetOpenFileNameW(&mut dialog) };
    if !chosen.as_bool() {
        return None;
    }
    let end = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buffer[..end])))
}

#[cfg(not(target_os = "windows"))]
fn unix_pick(title: &str) -> Option<PathBuf> {
    for (program, args) in [
        (
            "zenity",
            vec![
                "--file-selection".to_string(),
                format!("--title={title}"),
                "--file-filter=CSS files | *.css".to_string(),
            ],
        ),
        (
            "kdialog",
            vec![
                "--getopenfilename".to_string(),
                String::new(),
                "*.css".to_string(),
                "--title".to_string(),
                title.to_string(),
            ],
        ),
    ] {
        let Ok(output) = std::process::Command::new(program)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            return None;
        }
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn css_filter_accepts_css_and_explicitly_offers_all_files() {
        let pairs = css_filter_pairs();
        assert_eq!(pairs[0].1, "*.css");
        assert!(pairs[0].0.contains("CSS"));
        assert_eq!(pairs[1].1, "*.*");
    }
}
