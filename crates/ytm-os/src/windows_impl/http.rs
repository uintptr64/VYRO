//! The notification artwork fetch over WinHTTP.
//!
//! `WinHttpOpen`/`WinHttpConnect`/`WinHttpOpenRequest`/`WinHttpSendRequest`/
//! `WinHttpReceiveResponse`/`WinHttpReadData` with the URL's host and path supplied by the
//! URL parser in [`crate::notifications`] (the URL has already been checked to be `https`).
//! The same 4 s / 512 KiB limits the Linux path enforces apply here. No proxy is used: a
//! thumbnail does not need one, and honouring the system proxy would mean reading IE
//! settings off the front end's thread.

use ytm_core::CoreError;

/// Fetch one HTTPS artwork URL over WinHTTP (TLS certificate validation stays on).
pub(crate) fn fetch(
    url: &str,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, CoreError> {
    let host_and_path = url
        .strip_prefix("https://")
        .ok_or_else(|| CoreError::InvalidArgument(format!("artwork is not https: {url}")))?;
    let (authority, tail) = match host_and_path.find(['/', '?', '#']) {
        Some(index) => (&host_and_path[..index], &host_and_path[index..]),
        None => (host_and_path, ""),
    };
    if authority.is_empty() || authority.contains(['@', '/', '\\', ' ']) {
        return Err(CoreError::InvalidArgument(format!("artwork host is invalid: {url}")));
    }
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let Some((inside, suffix)) = after.split_once(']') else {
            return Err(CoreError::InvalidArgument(format!("artwork host is invalid: {url}")));
        };
        let port = match suffix.strip_prefix(':') {
            Some(value) => value
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| CoreError::InvalidArgument("artwork port is invalid".into()))?,
            None if suffix.is_empty() => 443,
            None => return Err(CoreError::InvalidArgument("artwork port is invalid".into())),
        };
        (inside.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, value)) => {
                let port =
                    value.parse::<u16>().ok().filter(|port| *port != 0).ok_or_else(|| {
                        CoreError::InvalidArgument("artwork port is invalid".into())
                    })?;
                (host.to_string(), port)
            }
            None => (authority.to_string(), 443),
        }
    };
    let path = if tail.is_empty() {
        "/".to_string()
    } else if tail.starts_with('/') {
        tail.to_string()
    } else {
        format!("/{tail}")
    };
    if host.is_empty() {
        return Err(CoreError::InvalidArgument(format!("artwork host is invalid: {url}")));
    }
    let host_w = crate::windows_impl::raw::wide(&host);
    let path_w = crate::windows_impl::raw::wide(&path);
    let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as i32;

    let session = winhttp_open(crate::windows_impl::raw::wide("ytm-os"))?;
    let result =
        fetch_with_session(&session, host_w.as_ptr(), path_w.as_ptr(), port, timeout_ms, max_bytes);
    winhttp_close(session);
    result
}

// The WinHTTP calls are split into small wrappers so each `unsafe` block is one documented
// API call, matching `raw.rs`.

type Handle = *mut core::ffi::c_void;

fn winhttp_open(agent: Vec<u16>) -> Result<Handle, CoreError> {
    // SAFETY: `agent` is a live NUL-terminated wide string; the other arguments are plain
    // values and `None` pointers the API documents as optional.
    let handle = unsafe {
        windows::Win32::Networking::WinHttp::WinHttpOpen(
            windows::core::PCWSTR(agent.as_ptr()),
            windows::Win32::Networking::WinHttp::WINHTTP_ACCESS_TYPE_NO_PROXY,
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            0,
        )
    };
    if handle.is_null() {
        return Err(CoreError::Unavailable("the Windows HTTP stack (WinHttpOpen)"));
    }
    Ok(handle)
}

fn fetch_with_session(
    session: &Handle,
    host: *const u16,
    path: *const u16,
    port: u16,
    timeout_ms: i32,
    max_bytes: usize,
) -> Result<Vec<u8>, CoreError> {
    // SAFETY: `session` is a live WinHTTP session handle from `winhttp_open`.
    let connect = unsafe {
        windows::Win32::Networking::WinHttp::WinHttpConnect(
            *session,
            windows::core::PCWSTR(host),
            port,
            0,
        )
    };
    if connect.is_null() {
        return Err(CoreError::Unavailable("the artwork host (WinHttpConnect)"));
    }
    // SAFETY: `connect` is a live handle; the timeout is a plain value.
    let request = unsafe {
        let verb = crate::windows_impl::raw::wide("GET");
        windows::Win32::Networking::WinHttp::WinHttpOpenRequest(
            connect,
            windows::core::PCWSTR(verb.as_ptr()),
            windows::core::PCWSTR(path),
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            std::ptr::null(),
            windows::Win32::Networking::WinHttp::WINHTTP_FLAG_SECURE,
        )
    };
    if request.is_null() {
        winhttp_close(connect);
        return Err(CoreError::Unavailable("the artwork request (WinHttpOpenRequest)"));
    }
    // SAFETY: `request` is a live handle; `None` body and headers are documented as allowed
    // for a GET. Timeouts bound every phase, and redirects are refused so a validated
    // public thumbnail URL cannot bounce to a private address or downgrade to plain HTTP.
    let sent = unsafe {
        use windows::Win32::Networking::WinHttp::{
            WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
            WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
        };
        let _ = WinHttpSetTimeouts(request, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
        let never = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
        let _ = WinHttpSetOption(
            Some(request as *const core::ffi::c_void),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&never[..]),
        );
        WinHttpSendRequest(request, None, None, 0, 0, 0).is_ok()
    };
    if !sent {
        winhttp_close(request);
        winhttp_close(connect);
        return Err(CoreError::Integration("artwork request failed (WinHttpSendRequest)".into()));
    }
    // SAFETY: `request` is a live handle after a successful send.
    let received = unsafe {
        windows::Win32::Networking::WinHttp::WinHttpReceiveResponse(request, std::ptr::null_mut())
            .is_ok()
    };
    if !received {
        winhttp_close(request);
        winhttp_close(connect);
        return Err(CoreError::Integration(
            "artwork response failed (WinHttpReceiveResponse)".into(),
        ));
    }
    // Only a 2xx response is an image; an error page must not be decoded as artwork.
    let mut status = 0u32;
    let mut status_size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `request` is live and the out-parameters point to local variables of the
    // correct sizes; the header name is unused for the numeric status query.
    let status_ok = unsafe {
        windows::Win32::Networking::WinHttp::WinHttpQueryHeaders(
            request,
            windows::Win32::Networking::WinHttp::WINHTTP_QUERY_STATUS_CODE
                | windows::Win32::Networking::WinHttp::WINHTTP_QUERY_FLAG_NUMBER,
            windows::core::PCWSTR::null(),
            Some((&mut status as *mut u32).cast::<core::ffi::c_void>()),
            &mut status_size,
            std::ptr::null_mut(),
        )
        .is_ok()
    };
    if !status_ok || status != 200 {
        winhttp_close(request);
        winhttp_close(connect);
        return Err(CoreError::Integration(format!(
            "artwork response status {}",
            if status_ok { status.to_string() } else { "unknown".into() }
        )));
    }
    let mut bytes = Vec::new();
    loop {
        let mut buffer = [0u8; 8192];
        let mut read = 0u32;
        // SAFETY: `request` is a live handle and `buffer` is a live 8 KiB stack buffer.
        let ok = unsafe {
            windows::Win32::Networking::WinHttp::WinHttpReadData(
                request,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut read,
            )
            .is_ok()
        };
        if !ok {
            winhttp_close(request);
            winhttp_close(connect);
            return Err(CoreError::Integration("artwork read failed (WinHttpReadData)".into()));
        }
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read as usize]);
        if bytes.len() > max_bytes {
            break;
        }
    }
    winhttp_close(request);
    winhttp_close(connect);
    Ok(bytes)
}

fn winhttp_close(handle: Handle) {
    // SAFETY: closes a WinHTTP handle created by `WinHttpOpen`/`WinHttpConnect`/`WinHttpOpenRequest`.
    unsafe {
        let _ = windows::Win32::Networking::WinHttp::WinHttpCloseHandle(handle);
    }
}
