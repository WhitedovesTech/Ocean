//! The OpenCode transport against a fake server: requests, a split and chunked
//! event stream, a silent stream and reconnects.

use std::time::Duration;

use ocean_providers::opencode::http::{OpenCodeHttpClient, SseStreamEvent};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn read_request(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
    }
    Ok(String::from_utf8_lossy(&request).into_owned())
}

async fn send_chunk(stream: &mut TcpStream, data: &str) -> std::io::Result<()> {
    stream
        .write_all(format!("{:x}\r\n{data}\r\n", data.len()).as_bytes())
        .await?;
    stream.flush().await
}

/// One JSON answer, then three event streams: the first closes, the second goes
/// silent, the third delivers the rest.
async fn serve(listener: TcpListener) -> std::io::Result<Vec<String>> {
    let mut requests = Vec::new();
    let (mut stream, _) = listener.accept().await?;
    requests.push(read_request(&mut stream).await?);
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n{\"id\":\"ses_1\"}")
        .await?;
    drop(stream);

    let mut silent = Vec::new();
    for connection in 0..3 {
        let (mut stream, _) = listener.accept().await?;
        requests.push(read_request(&mut stream).await?);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await?;
        match connection {
            0 => {
                // One event split over two chunks, then a clean end.
                send_chunk(&mut stream, ": ping\n\ndata: {\"type\":\"a\",").await?;
                send_chunk(&mut stream, "\"data\":{}}\n\n").await?;
                stream.write_all(b"0\r\n\r\n").await?;
            }
            1 => {
                send_chunk(&mut stream, "data: {\"type\":\"b\"}\n\n").await?;
                silent.push(stream);
            }
            _ => {
                send_chunk(&mut stream, "data: {\"type\":\"c\"}\n\n").await?;
                silent.push(stream);
            }
        }
    }
    Ok(requests)
}

#[tokio::test]
async fn requests_and_reconnects_the_event_stream() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(serve(listener));
    let client = OpenCodeHttpClient::new(&format!("http://{address}"), "secret")?.with_timeouts(
        Duration::from_secs(5),
        Duration::from_secs(5),
        Duration::from_millis(200),
    );

    let created = client
        .request_json("POST", "/api/session", &[], Some(&json!({ "title": "t" })))
        .await?;
    assert_eq!(created, Some(json!({ "id": "ses_1" })));

    let (_stop, stopped) = watch::channel(false);
    let mut types = Vec::new();
    let reconnects = tokio::time::timeout(
        Duration::from_secs(10),
        client.stream_events_with_reconnect(
            stopped,
            Duration::from_millis(1),
            Duration::from_millis(10),
            Some(5),
            |event| {
                if let SseStreamEvent::Event(value) = event {
                    types.push(value["type"].as_str().unwrap_or_default().to_string());
                }
                types.len() < 3
            },
        ),
    )
    .await??;
    assert_eq!(types, ["a", "b", "c"]);
    assert_eq!(reconnects, 2);

    let requests = tokio::time::timeout(Duration::from_secs(5), server).await???;
    assert!(requests[0].starts_with("POST /api/session HTTP/1.1"));
    // "opencode:secret"
    assert!(requests[0].contains("Authorization: Basic b3BlbmNvZGU6c2VjcmV0"));
    assert!(requests[1].starts_with("GET /api/event HTTP/1.1"));
    Ok(())
}
