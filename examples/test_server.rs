//! Local HTTP test server for manual checks of mode 2.
//!
//! Run: `cargo run --example test_server` (port 8080 by default) or pass a port:
//! `cargo run --example test_server -- 9090`.
//! The server listens on 127.0.0.1 only and answers every request with 200 OK.

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let port = match std::env::args().nth(1) {
        Some(text) => text.parse::<u16>()?,
        None => 8080,
    };
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(address).await?;
    println!("stressdeck test server: http://{address}/ (Ctrl+C — остановить)");

    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(serve(stream));
    }
}

async fn serve(mut stream: TcpStream) {
    let mut buffer = [0_u8; 4096];
    let mut received = 0_usize;
    while received < buffer.len() {
        match stream.read(&mut buffer[received..]).await {
            Ok(0) => break,
            Ok(count) => {
                received += count;
                if buffer[..received]
                    .windows(4)
                    .any(|window| window == b"\r\n\r\n")
                {
                    break;
                }
            }
            Err(_) => return,
        }
    }

    let body = b"ok\n";
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}
