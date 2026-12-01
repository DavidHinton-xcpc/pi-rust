use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::Duration,
};

use serde_json::Value;

pub(super) struct Request {
    pub content_type: String,
    pub body: String,
}

pub(super) fn server(
    respond: impl FnOnce(Request) -> Value + Send + 'static,
) -> (String, JoinHandle<()>) {
    server_with_status("200 OK", respond)
}

pub(super) fn server_with_status(
    status: &'static str,
    respond: impl FnOnce(Request) -> Value + Send + 'static,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "POST /token HTTP/1.1");
        let mut content_type = String::new();
        let mut length = None;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            match name.to_ascii_lowercase().as_str() {
                "content-type" => content_type = value.trim().into(),
                "content-length" => length = Some(value.trim().parse().unwrap()),
                _ => (),
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).unwrap();
        let response = respond(Request {
            content_type,
            body: String::from_utf8(body).unwrap(),
        })
        .to_string();
        write!(socket, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
    });
    (url, worker)
}
