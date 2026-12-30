//! The exact bytes of a media request, on a local server.

use std::io::{Read, Write};
use std::time::Duration;

#[test]
fn media_request_bytes() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = [0u8; 4096];
        let read = stream.read(&mut buffer).unwrap();
        stream
            .write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx",
            )
            .unwrap();
        String::from_utf8_lossy(&buffer[..read]).into_owned()
    });
    let http = ytm_native_audio::http::Http::new(Duration::from_secs(5), 1024);
    let url =
        format!("http://127.0.0.1:{port}/videoplayback?expire=1&ip=203.0.113.7&a=b%2Cc&d=x%3D%3D");
    http.get_range(&url, 0, 1_048_575, "test-agent/1.0", &|| false).unwrap();
    let request = server.join().unwrap().replace(&port.to_string(), "PORT");
    println!("WIRE {request:?}");
    assert_eq!(
        request,
        "GET /videoplayback?expire=1&ip=203.0.113.7&a=b%2Cc&d=x%3D%3D HTTP/1.1\r\n\
         accept-encoding: identity\r\nhost: 127.0.0.1:PORT\r\nrange: bytes=0-1048575\r\n\
         user-agent: test-agent/1.0\r\naccept: */*\r\n\r\n"
    );
}
