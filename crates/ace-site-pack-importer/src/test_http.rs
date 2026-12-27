//! Minimal localhost HTTP/1.1 test server built on `hyper`, replacing `axum`
//! and `axum-test` in unit tests without pulling any extra crates.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub type TestBody = BoxBody<Bytes, std::io::Error>;
type HandlerFuture = Pin<Box<dyn Future<Output = Response<TestBody>> + Send>>;
type HandlerFn = dyn Fn(String) -> HandlerFuture + Send + Sync;

pub struct TestHttpServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl TestHttpServer {
    pub async fn start<F, Fut>(handler: F) -> Self
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<TestBody>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test HTTP listener");
        let addr = listener.local_addr().expect("test HTTP local_addr");
        let handler: Arc<HandlerFn> = Arc::new(move |path| Box::pin(handler(path)));

        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req: hyper::Request<Incoming>| {
                        let handler = Arc::clone(&handler);
                        let path = req.uri().path().to_string();
                        async move { Ok::<_, Infallible>(handler(path).await) }
                    });
                    let _ = http1::Builder::new().serve_connection(io, service).await;
                });
            }
        });

        Self { addr, task }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn full_body(bytes: impl Into<Bytes>) -> TestBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

pub fn ok_response(body: impl Into<Bytes>) -> Response<TestBody> {
    Response::builder()
        .status(StatusCode::OK)
        .body(full_body(body))
        .expect("build ok response")
}

pub fn status_response(status: StatusCode, body: impl Into<Bytes>) -> Response<TestBody> {
    Response::builder()
        .status(status)
        .body(full_body(body))
        .expect("build status response")
}

pub fn stream_body(chunks: Vec<Bytes>) -> TestBody {
    let stream = futures::stream::iter(
        chunks
            .into_iter()
            .map(|chunk| Ok::<_, std::io::Error>(Frame::data(chunk))),
    );
    BodyExt::boxed(StreamBody::new(stream))
}
