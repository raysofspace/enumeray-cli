use super::{check_collection_deadline, check_interrupt};
use crate::worker_session::TransferAuthority;
use crate::{Error, Result};
use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use reqwest::{
    Certificate, Client, Request, Response, StatusCode,
    header::{CONTENT_LENGTH, HeaderMap},
};
use std::convert::Infallible;
use std::io;
use std::pin::{Pin, pin};
use std::sync::{Arc, OnceLock, atomic::AtomicBool};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;
use tokio::time::timeout_at;

const CHUNK_BYTES: usize = 64 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(super) struct Transport {
    client: Client,
    idle: Duration,
}

impl Transport {
    pub(super) fn new(roots: Vec<Certificate>) -> Result<Self> {
        let builder = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .tls_certs_merge(roots);
        #[cfg(target_os = "linux")]
        let builder = builder.tcp_user_timeout(IDLE_TIMEOUT);
        let client = builder
            .build()
            .map_err(|_| Error::local("Could not initialize the HTTPS connection"))?;
        Ok(Self {
            client,
            idle: IDLE_TIMEOUT,
        })
    }

    pub(super) fn send(
        &self,
        request: reqwest::blocking::RequestBuilder,
        bytes: Option<Bytes>,
        deadline: Option<Instant>,
        worker: Option<TransferAuthority>,
        stopped: Option<Arc<AtomicBool>>,
    ) -> Result<BulkResponse> {
        let request = request.build().map_err(|_| Error::network())?;
        // The blocking builder already holds the canonical request body. Use
        // its exact bytes while moving the request to progress-aware I/O.
        let bytes = match bytes {
            Some(bytes) => Some(bytes),
            None => request
                .body()
                .map(|body| {
                    body.as_bytes()
                        .map(Bytes::copy_from_slice)
                        .ok_or_else(|| Error::local("A transfer control request must be buffered"))
                })
                .transpose()?,
        };
        let mut bulk = Request::new(request.method().clone(), request.url().clone());
        *bulk.headers_mut() = request.headers().clone();
        *bulk.version_mut() = request.version();
        let limits = Limits {
            idle: self.idle,
            deadline,
            worker,
            stopped,
        };
        let response = runtime()?.block_on(self.response(bulk, bytes, &limits))?;
        Ok(BulkResponse {
            response,
            buffered: Bytes::new(),
            limits,
        })
    }

    async fn response(
        &self,
        mut request: Request,
        bytes: Option<Bytes>,
        limits: &Limits,
    ) -> Result<Response> {
        let (activity, sent) = watch::channel(Instant::now());
        if let Some(bytes) = bytes {
            request
                .headers_mut()
                .insert(CONTENT_LENGTH, (bytes.len() as u64).into());
            *request.body_mut() = Some(reqwest::Body::wrap(UploadBody { bytes, activity }));
        }
        limits.check()?;
        limits
            .wait(self.client.execute(request), || *sent.borrow())
            .await
    }
}

struct Limits {
    idle: Duration,
    deadline: Option<Instant>,
    worker: Option<TransferAuthority>,
    stopped: Option<Arc<AtomicBool>>,
}

impl Limits {
    fn check(&self) -> Result<()> {
        check_collection_deadline(self.deadline)?;
        if let Some(stopped) = &self.stopped {
            check_interrupt(stopped, "Result recovery stopped")?;
        }
        if let Some(worker) = &self.worker {
            worker.check()?;
        }
        Ok(())
    }

    async fn wait<T>(
        &self,
        operation: impl Future<Output = reqwest::Result<T>>,
        last_progress: impl Fn() -> Instant,
    ) -> Result<T> {
        let mut operation = pin!(operation);
        loop {
            self.check()?;
            let idle = last_progress() + self.idle;
            let mut end = self.deadline.map_or(idle, |limit| idle.min(limit));
            if self.worker.is_some() || self.stopped.is_some() {
                end = end.min(Instant::now() + TransferAuthority::POLL_INTERVAL);
            }
            let result = timeout_at(end.into(), &mut operation).await;
            self.check()?;
            match result {
                Ok(response) => return response.map_err(|_| Error::network()),
                Err(_) if Instant::now() < last_progress() + self.idle => continue,
                Err(_) => return Err(Error::network()),
            }
        }
    }
}

// Reqwest pulls the next frame as its request writer can accept it. There is
// no eager producer queue, and the request length and bytes are fixed.
struct UploadBody {
    bytes: Bytes,
    activity: watch::Sender<Instant>,
}

impl Body for UploadBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, Infallible>>> {
        if self.bytes.is_empty() {
            return Poll::Ready(None);
        }
        let bytes = self.bytes.len().min(CHUNK_BYTES);
        let frame = Frame::data(self.bytes.split_to(bytes));
        self.activity.send_replace(Instant::now());
        Poll::Ready(Some(Ok(frame)))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.bytes.len() as u64)
    }

    fn is_end_stream(&self) -> bool {
        self.bytes.is_empty()
    }
}

pub(crate) struct BulkResponse {
    response: Response,
    buffered: Bytes,
    limits: Limits,
}

impl BulkResponse {
    pub(crate) fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    pub(crate) fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub(crate) fn read_into(&mut self, target: &mut [u8]) -> Result<usize> {
        if target.is_empty() {
            return Ok(0);
        }
        self.limits.check()?;
        if self.buffered.is_empty() {
            let start = Instant::now();
            let chunk = runtime()?.block_on(self.limits.wait(self.response.chunk(), || start))?;
            self.buffered = chunk.unwrap_or_default();
        }
        let length = target.len().min(self.buffered.len());
        target[..length].copy_from_slice(&self.buffered.split_to(length));
        Ok(length)
    }
}

fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<io::Result<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|_| Error::local("Could not initialize transfer I/O"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Request as ClientRequest;
    use crate::transfer::Retry;
    use reqwest::Method;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::thread;

    fn loopback(idle: Duration) -> Transport {
        Transport {
            client: Client::builder().no_proxy().http1_only().build().unwrap(),
            idle,
        }
    }

    fn observation(url: &str, transport: &Transport) -> ClientRequest {
        request(Method::GET, url, transport)
    }

    fn request(method: Method, url: &str, transport: &Transport) -> ClientRequest {
        ClientRequest {
            builder: reqwest::blocking::Client::new().request(method, url),
            bulk: transport.clone(),
            worker: None,
            authority: None,
            collection_deadline: None,
            stopped: None,
            user: None,
        }
    }

    fn serve<T>(
        fixture: impl FnOnce(BufReader<TcpStream>, String) + Send,
        caller: impl FnOnce(String) -> T,
    ) -> T {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        thread::scope(|scope| {
            scope.spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let limit = Some(Duration::from_secs(5));
                stream.set_read_timeout(limit).unwrap();
                stream.set_write_timeout(limit).unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line);
                }
                fixture(reader, headers);
            });
            caller(endpoint)
        })
    }

    #[test]
    fn paced_part_upload_can_outlast_its_idle_interval() {
        let idle = Duration::from_millis(750);
        let mebibyte = 1024 * 1024;
        let part = Bytes::from(vec![42; 16 * mebibyte]);
        serve(
            |mut body, headers| {
                assert!(
                    headers
                        .to_ascii_lowercase()
                        .contains("content-length: 16777216\r\n")
                );
                let mut block = vec![0; mebibyte];
                for _ in 0..16 {
                    thread::sleep(Duration::from_millis(65));
                    body.read_exact(&mut block).unwrap();
                    assert!(block.iter().all(|&byte| byte == 42));
                }
                body.get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .unwrap();
            },
            |url| {
                let request = reqwest::blocking::Client::new().request(Method::PUT, url);
                let start = Instant::now();
                let mut response = loopback(idle)
                    .send(request, Some(part), None, None, None)
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let mut receipt = [0; 2];
                assert_eq!(response.read_into(&mut receipt).unwrap(), 2);
                assert_eq!(&receipt, b"{}");
                assert!(start.elapsed() > idle);
            },
        );
    }

    #[test]
    fn paced_response_refreshes_idle_and_respects_the_collection_deadline() {
        let idle = Duration::from_millis(500);
        for bounded in [false, true] {
            serve(
                |mut request, _| {
                    let stream = request.get_mut();
                    stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 8\r\nConnection: close\r\n\r\n").unwrap();
                    for byte in b"verified" {
                        if stream.write_all(&[*byte]).is_err() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(80));
                    }
                },
                |url| {
                    let request = reqwest::blocking::Client::new().get(url);
                    let start = Instant::now();
                    let deadline = bounded.then(|| start + Duration::from_millis(350));
                    let mut response = loopback(idle)
                        .send(request, None, deadline, None, None)
                        .unwrap();
                    let mut output = Vec::new();
                    let mut byte = [0];
                    loop {
                        match response.read_into(&mut byte) {
                            Ok(0) => break,
                            Ok(1) => output.push(byte[0]),
                            Ok(_) => unreachable!(),
                            Err(error) if bounded => {
                                assert_eq!(error.code, "collection_deadline");
                                assert_eq!(error.status, 3);
                                assert!(b"verified".starts_with(&output));
                                assert!(!output.is_empty() && output.len() < 8);
                                return;
                            }
                            Err(error) => panic!("paced response failed: {error}"),
                        }
                    }
                    assert!(!bounded, "absolute deadline did not stop the response");
                    assert_eq!(output, b"verified");
                    assert!(start.elapsed() > idle);
                },
            );
        }
    }

    #[test]
    fn stalled_upload_and_response_headers_expire() {
        let idle = Duration::from_millis(200);
        for uploading in [false, true] {
            let (release, stalled) = mpsc::channel();
            serve(
                move |_request, _| {
                    let _ = stalled.recv_timeout(Duration::from_secs(3));
                },
                |url| {
                    let request = reqwest::blocking::Client::new()
                        .request(if uploading { Method::PUT } else { Method::GET }, url);
                    let bytes = uploading.then(|| Bytes::from(vec![7; 16 * 1024 * 1024]));
                    let start = Instant::now();
                    let result = loopback(idle).send(request, bytes, None, None, None);
                    assert!(result.is_err());
                    assert!(start.elapsed() < Duration::from_secs(2));
                    release.send(()).unwrap();
                },
            );
        }
    }

    #[test]
    fn stalled_response_body_expires_after_the_first_chunk() {
        let (release, stalled) = mpsc::channel();
        serve(
            move |mut request, _| {
                request
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\na",
                    )
                    .unwrap();
                let _ = stalled.recv_timeout(Duration::from_secs(3));
            },
            |url| {
                let request = reqwest::blocking::Client::new().get(url);
                let mut response = loopback(Duration::from_millis(200))
                    .send(request, None, None, None, None)
                    .unwrap();
                let mut byte = [0];
                assert_eq!(response.read_into(&mut byte).unwrap(), 1);
                assert_eq!(&byte, b"a");
                let start = Instant::now();
                let result = response.read_into(&mut byte);
                assert!(result.unwrap_err().retryable());
                assert!(start.elapsed() < Duration::from_secs(2));
                release.send(()).unwrap();
            },
        );
    }

    #[test]
    fn collection_observation_retries_a_transient_response() {
        serve(
            |mut request, headers| {
                assert!(headers.starts_with("GET / HTTP/1.1\r\n"));
                let pressure = b"{\"error\":{\"code\":\"unavailable\",\"retryable\":true}}";
                write!(request.get_mut(), "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: {}\r\n\r\n", pressure.len()).unwrap();
                request.get_mut().write_all(pressure).unwrap();
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                assert_eq!(line, "GET / HTTP/1.1\r\n");
                loop {
                    line.clear();
                    assert_ne!(request.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let queued = b"{\"state\":\"queued\"}";
                write!(
                    request.get_mut(),
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    queued.len()
                )
                .unwrap();
                request.get_mut().write_all(queued).unwrap();
            },
            |url| {
                let transport = loopback(Duration::from_secs(2));
                let observed = Retry::default()
                    .run(|| observation(&url, &transport).collection_observation(1024))
                    .unwrap();
                assert_eq!(observed["state"], "queued");
            },
        );
    }

    #[test]
    fn incomplete_error_envelope_preserves_transport_retry_and_retry_after() {
        serve(
            |mut request, _| {
                request.get_mut().write_all(b"HTTP/1.1 409 Conflict\r\nRetry-After: 2\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{").unwrap();
            },
            |url| {
                let transfer = loopback(Duration::from_secs(2));
                let error = observation(&url, &transfer)
                    .collection_observation(1024)
                    .unwrap_err();
                assert_eq!(error.code, "network_error");
                assert!(error.retryable());
                assert_eq!(error.retry_after, Some(Duration::from_secs(2)));
            },
        );
    }

    #[test]
    fn reservation_preserves_canonical_bytes_and_a_truncated_conflict_is_retryable() {
        let body = serde_json::json!({"target": {"kind": "input"}, "size": 7});
        let exact = crate::local::canonical(&body).unwrap();
        serve(
            |mut request, headers| {
                let headers = headers.to_ascii_lowercase();
                assert!(headers.starts_with("post /api/v2/uploads http/1.1\r\n"));
                assert!(headers.contains("content-type: application/json\r\n"));
                assert!(headers.contains("idempotency-key: original-key\r\n"));
                assert!(headers.contains(&format!("content-length: {}\r\n", exact.len())));
                let mut received = vec![0; exact.len()];
                request.read_exact(&mut received).unwrap();
                assert_eq!(received, exact);
                request.get_mut().write_all(b"HTTP/1.1 409 Conflict\r\nRetry-After: 2\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{").unwrap();
            },
            |url| {
                let transfer = loopback(Duration::from_secs(2));
                let error = request(Method::POST, &format!("{url}api/v2/uploads"), &transfer)
                    .key("original-key")
                    .value(&body)
                    .unwrap()
                    .transfer_json(&[201])
                    .unwrap_err();
                assert_eq!(error.code, "network_error");
                assert!(error.retryable());
                assert_eq!(error.retry_after, Some(Duration::from_secs(2)));
            },
        );
    }

    #[test]
    fn recovery_interrupt_stops_a_stalled_retained_blob_read() {
        let stopped = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&stopped);
        let (body_started, reading) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        serve(
            move |mut request, _| {
                request.get_mut().write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nConnection: close\r\n\r\nx",
                ).unwrap();
                body_started.send(()).unwrap();
                let _ = stalled.recv_timeout(Duration::from_secs(4));
            },
            |url| {
                let transport = loopback(Duration::from_secs(3));
                let mut reply = request(Method::GET, &url, &transport)
                    .interruptible(&stopped)
                    .download()
                    .unwrap();
                let mut buffer = [0; 1];
                assert_eq!(reply.read_into(&mut buffer).unwrap(), 1);
                assert_eq!(buffer, [b'x']);
                thread::scope(|scope| {
                    scope.spawn(move || {
                        reading.recv_timeout(Duration::from_secs(2)).unwrap();
                        signal.store(true, Ordering::Release);
                    });
                    let error = reply.read_into(&mut buffer).unwrap_err();
                    release.send(()).unwrap();
                    assert_eq!((error.code.as_str(), error.status), ("interrupted", 130));
                });
            },
        );
    }

    #[test]
    fn worker_interrupt_stops_an_active_delivery_json_response() {
        let interrupted = Arc::new(AtomicBool::new(false));
        let worker = TransferAuthority::fixture(
            "fixture",
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&interrupted),
        );
        let (started, reading) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        serve(
            move |mut request, headers| {
                assert!(headers.contains("x-lease-id: original-lease\r\n"));
                let mut body = [0; 2];
                request.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
                request
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{",
                    )
                    .unwrap();
                started.send(()).unwrap();
                let _ = stalled.recv_timeout(Duration::from_secs(4));
            },
            |url| {
                let transfer = loopback(Duration::from_secs(3));
                thread::scope(|scope| {
                    let stopped = scope.spawn(move || {
                        reading.recv_timeout(Duration::from_secs(2)).unwrap();
                        thread::sleep(Duration::from_millis(25));
                        interrupted.store(true, Ordering::Release);
                        Instant::now()
                    });
                    let result = request(Method::PUT, &url, &transfer)
                        .for_worker(worker)
                        .lease("original-lease")
                        .value(&serde_json::json!({}))
                        .unwrap()
                        .json(&[200]);
                    release.send(()).unwrap();
                    assert!(stopped.join().unwrap().elapsed() < Duration::from_secs(2));
                    let error = result.unwrap_err();
                    assert_eq!(error.code, "interrupted");
                    assert_eq!(error.status, 130);
                });
            },
        );
    }
}
