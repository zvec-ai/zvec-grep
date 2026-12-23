use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use serde_json::json;

pub(super) struct EmbeddingServer {
    pub(super) address: SocketAddr,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    pub(super) requests: Arc<AtomicUsize>,
    #[allow(dead_code)] // Only server lifecycle tests inject provider failures.
    pub(super) fail: Arc<AtomicBool>,
}

impl EmbeddingServer {
    pub(super) fn start() -> std::io::Result<Self> {
        Self::start_with_failure_status(401)
    }

    pub(super) fn start_with_failure_status(failure_status: u16) -> std::io::Result<Self> {
        Self::start_with_handler(move |stream, fail| {
            respond_embedding(stream, fail, failure_status)
        })
    }

    pub(super) fn start_with_handler(
        handler: impl Fn(TcpStream, bool) -> std::io::Result<()> + Send + 'static,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(false));
        let worker = std::thread::spawn({
            let stop = Arc::clone(&stop);
            let requests = Arc::clone(&requests);
            let fail = Arc::clone(&fail);
            move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    requests.fetch_add(1, Ordering::SeqCst);
                    handler(
                        stream.expect("mock embedding connection"),
                        fail.load(Ordering::Acquire),
                    )
                    .expect("mock embedding response");
                }
            }
        });
        Ok(Self {
            address,
            stop,
            worker: Some(worker),
            requests,
            fail,
        })
    }
}

impl Drop for EmbeddingServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !std::thread::panicking() {
                assert!(result.is_ok(), "mock embedding server failed");
            }
        }
    }
}

pub(super) fn read_embedding_request(
    stream: &TcpStream,
) -> std::io::Result<(String, serde_json::Value)> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut headers = String::new();
    let mut content_length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = Some(length.trim().parse::<usize>().expect("content length"));
        }
        headers.push_str(&line);
    }
    let mut body = vec![0; content_length.expect("request body length")];
    reader.read_exact(&mut body)?;
    Ok((headers, serde_json::from_slice(&body)?))
}

fn respond_embedding(
    mut stream: TcpStream,
    fail: bool,
    failure_status: u16,
) -> std::io::Result<()> {
    let (_, request) = read_embedding_request(&stream)?;
    if fail {
        return write!(
            stream,
            "HTTP/1.1 {failure_status} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            if failure_status == 401 {
                "Unauthorized"
            } else {
                "Bad Request"
            }
        );
    }
    let dimension = usize::try_from(request["dimensions"].as_u64().expect("dimension"))
        .expect("usize dimension");
    let mut vector = vec![0.0_f32; dimension];
    vector[0] = 1.0;
    let data = request["input"]
        .as_array()
        .expect("text inputs")
        .iter()
        .enumerate()
        .map(|(index, _)| json!({ "index": index, "embedding": vector }))
        .collect::<Vec<_>>();
    write_embedding_response(&mut stream, &json!({ "data": data }))
}

pub(super) fn write_embedding_response(
    stream: &mut TcpStream,
    response: &serde_json::Value,
) -> std::io::Result<()> {
    let response = serde_json::to_vec(response)?;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.len()
    )?;
    stream.write_all(&response)
}
