//! The archive download: interrupted, resumed, restarted, wrong, and its progress.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ytm_update::{
    CheckOutcome, GitHubConfig, Progress, UpdateClient, UpdateConfig, UpdateError, manifest,
};

/// A stored (uncompressed) zip holding one `vyro.exe`.
fn archive(data: &[u8]) -> Vec<u8> {
    let name = b"vyro.exe";
    let crc = crc32fast::hash(data).to_le_bytes();
    let size = (data.len() as u32).to_le_bytes();
    let mut out = b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0".to_vec();
    out.extend(
        [&crc[..], &size, &size, &(name.len() as u16).to_le_bytes(), &[0, 0], name, data].concat(),
    );
    let directory = out.len() as u32;
    out.extend(b"PK\x01\x02\x14\0\x14\0\0\0\0\0\0\0\0\0");
    out.extend(
        [&crc[..], &size, &size, &(name.len() as u16).to_le_bytes(), &[0; 12], &[0; 4], name]
            .concat(),
    );
    let length = out.len() as u32 - directory;
    out.extend(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
    out.extend([&length.to_le_bytes()[..], &directory.to_le_bytes(), &[0, 0]].concat());
    out
}

#[derive(Default, Clone, Copy)]
struct Behaviour {
    /// Close the connection after this many body bytes.
    cut_after: Option<usize>,
    ignore_range: bool,
    /// Pause half way, so progress can be watched.
    slow: bool,
    corrupt: bool,
}

struct Server {
    base: String,
    behaviour: Arc<Mutex<Behaviour>>,
    ranges: Arc<Mutex<Vec<Option<String>>>>,
}

fn serve(bytes: Vec<u8>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let behaviour = Arc::new(Mutex::new(Behaviour::default()));
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let (how, seen) = (behaviour.clone(), ranges.clone());
    let release = serde_json::to_vec(&serde_json::json!([{
        "tag_name": "v0.9.0", "draft": false, "prerelease": false,
        "assets": [{
            "name": "VYRO-0.9.0-windows-x64-portable.zip", "url": "/zip",
            "size": bytes.len(),
            "digest": format!("sha256:{}", manifest::sha256_hex(&bytes)),
        }]
    }]))
    .unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut request, mut range) = (String::new(), None);
            reader.read_line(&mut request).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim_end().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("range")
                {
                    range = Some(value.trim().to_owned());
                }
            }
            let mut stream = stream;
            let zip = request.contains(" /zip ");
            let how = *how.lock().unwrap();
            let mut body = if zip { bytes.clone() } else { release.clone() };
            let mut status = "200 OK";
            if zip {
                seen.lock().unwrap().push(range.clone());
                if how.corrupt {
                    body[40] ^= 1;
                }
                if let Some(from) = range.filter(|_| !how.ignore_range).and_then(|r| {
                    r.strip_prefix("bytes=")?.strip_suffix('-')?.parse::<usize>().ok()
                }) {
                    body = body.split_off(from);
                    status = "206 Partial Content";
                }
            }
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let send = how.cut_after.filter(|_| zip).unwrap_or(body.len()).min(body.len());
            if how.slow && zip {
                let _ = stream.write_all(&body[..send / 2]);
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(500));
                let _ = stream.write_all(&body[send / 2..send]);
            } else {
                let _ = stream.write_all(&body[..send]);
            }
        }
    });
    Server { base, behaviour, ranges }
}

fn client(server: &Server, name: &str) -> (UpdateClient, std::path::PathBuf) {
    let staging = std::env::temp_dir().join(format!("download {name} {}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let config = UpdateConfig::default()
        .with_github(GitHubConfig::vyro().with_api_base(&server.base).unwrap())
        .with_packaged(true)
        .with_platform("win32", "x64")
        .with_current_version("0.8.2")
        .with_staging_root(staging.clone());
    (UpdateClient::new(config), staging)
}

fn download(client: &UpdateClient) -> Result<(), UpdateError> {
    let CheckOutcome::Available(found) = client.check()? else { panic!("an update is offered") };
    client.download_and_stage(&found).map(|_| ())
}

#[test]
fn an_interrupted_download_continues_where_it_stopped() {
    for ignore_range in [false, true] {
        let bytes = archive(&vec![7u8; 200_000]);
        let server = serve(bytes);
        let (client, staging) = client(&server, &format!("resume {ignore_range}"));
        server.behaviour.lock().unwrap().cut_after = Some(50_000);
        assert!(download(&client).is_err());
        let part = staging.join("download-0.9.0.part");
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 50_000);
        assert!(!staging.join("pending.json").exists());

        *server.behaviour.lock().unwrap() = Behaviour { ignore_range, ..Behaviour::default() };
        download(&client).unwrap();
        assert_eq!(server.ranges.lock().unwrap().last().unwrap().as_deref(), Some("bytes=50000-"));
        assert!(!part.exists());
        assert!(client.quit_and_install_target().is_some());
        let _ = std::fs::remove_dir_all(staging);
    }
}

#[test]
fn a_wrong_checksum_is_thrown_away_and_the_next_try_starts_over() {
    let server = serve(archive(b"new program"));
    let (client, staging) = client(&server, "checksum");
    server.behaviour.lock().unwrap().corrupt = true;
    assert!(matches!(download(&client), Err(UpdateError::HashMismatch { .. })));
    assert!(!staging.join("download-0.9.0.part").exists());
    assert!(!staging.join("pending.json").exists());
    server.behaviour.lock().unwrap().corrupt = false;
    download(&client).unwrap();
    assert_eq!(server.ranges.lock().unwrap().last().unwrap(), &None);
    let _ = std::fs::remove_dir_all(staging);
}

#[test]
fn progress_counts_up_to_the_size_and_then_clears() {
    let bytes = archive(&vec![3u8; 400_000]);
    let total = bytes.len() as u64;
    let server = serve(bytes);
    server.behaviour.lock().unwrap().slow = true;
    let (client, staging) = client(&server, "progress");
    let watched = client.clone();
    let worker = std::thread::spawn(move || download(&watched).unwrap());
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !worker.is_finished() && Instant::now() < deadline {
        if let Some(Progress::Downloading { done, total: size }) = client.progress() {
            assert_eq!(size, total);
            seen.push(done);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    worker.join().unwrap();
    assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]), "never goes back");
    assert!(seen.iter().any(|done| *done > 0 && *done < total), "a part-way value was seen");
    assert!(seen.iter().all(|done| *done <= total));
    assert_eq!(client.progress(), None);
    let _ = std::fs::remove_dir_all(staging);
}
