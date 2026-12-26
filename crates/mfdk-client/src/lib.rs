//! One client per function and user. Drive the stream continuously on Tokio.
//!
//! ```no_run
//! # async fn follow() -> Result<(), mfdk_client::Error> {
//! let mut client = mfdk_client::Client::new("https://example.org/api/v1", || {
//!     std::env::var("ACCESS_TOKEN").ok()
//! })?;
//! let descriptor = client.get("describe").await?;
//! loop {
//!     let event = client.next_event().await?;
//!     println!("{}", event["type"]);
//! }
//! # }
//! ```
mod outbox;
mod stream;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, Uri, body::Bytes, header};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpStream, time::timeout};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};
use tokio_tungstenite::{client_async, tungstenite::client::IntoClientRequest};

/// Request error, permanent stream rejection or repeated authentication failure.
pub type Error = Box<dyn std::error::Error + Send + Sync>;
trait Transport: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Transport for T {}
type Socket = Box<dyn Transport>;

#[derive(Clone)]
struct Endpoint {
    base: String,
    uri: Uri,
    bearer: Arc<dyn Fn() -> Option<String> + Send + Sync>,
}

impl Endpoint {
    async fn dial(&self) -> Result<Socket, Error> {
        let tls = self.uri.scheme_str() == Some("https");
        let host = self.uri.host().unwrap().trim_matches(['[', ']']);
        let tcp = TcpStream::connect((
            host,
            self.uri.port_u16().unwrap_or(if tls { 443 } else { 80 }),
        ))
        .await?;
        if !tls {
            return Ok(Box::new(tcp));
        }
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[expect(
            deprecated,
            reason = "ring builds with a C compiler alone, as for the API"
        )]
        let config = ClientConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let name = ServerName::try_from(host.to_owned())?;
        Ok(Box::new(
            TlsConnector::from(Arc::new(config))
                .connect(name, tcp)
                .await?,
        ))
    }

    fn authorize<T>(&self, request: &mut Request<T>) -> Result<(), Error> {
        if let Some(token) = (self.bearer)() {
            let mut value = header::HeaderValue::try_from(format!("Bearer {token}"))?;
            value.set_sensitive(true);
            request.headers_mut().insert(header::AUTHORIZATION, value);
        }
        Ok(())
    }

    async fn open(&self) -> Result<stream::Connection, Error> {
        let url = format!("{}/ws", self.base.replacen("http", "ws", 1));
        let mut req = url.into_client_request()?;
        self.authorize(&mut req)?;
        let (ws, _) = client_async(req, self.dial().await?).await?;
        Ok(stream::Connection::new(ws))
    }
}

/// A stream cursor belongs to this consumer alone.
pub struct Client {
    endpoint: Endpoint,
    connection: Option<stream::Connection>,
    cursor: Option<String>,
    outbox: outbox::Outbox,
    attempts: u32,
    refused: bool,
    generation: u64,
    departure: Option<u64>,
}

impl Client {
    /// Supply the API base and a current bearer for the same principal on
    /// every request or reconnect. Return None for anonymous access.
    pub fn new(
        base: &str,
        bearer: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        let base = base.trim_end_matches('/').to_owned();
        let uri: Uri = base.parse()?;
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || uri.host().is_none()
            || uri.query().is_some()
            || uri.authority().unwrap().as_str().contains('@')
        {
            return Err("expected an HTTP API base URL".into());
        }
        Ok(Self::at(Endpoint {
            base,
            uri,
            bearer: Arc::new(bearer),
        }))
    }

    fn at(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            connection: None,
            cursor: None,
            outbox: Default::default(),
            attempts: 0,
            refused: false,
            generation: 0,
            departure: None,
        }
    }

    /// Read a relative API route. A 401 requests a fresh credential once.
    pub async fn get(&self, route: &str) -> Result<Value, Error> {
        let ep = &self.endpoint;
        timeout(Duration::from_secs(10), async {
            for attempt in 0..=1 {
                let (mut http, driver) =
                    hyper::client::conn::http1::handshake(TokioIo::new(ep.dial().await?)).await?;
                tokio::spawn(driver);
                let mut req =
                    Request::get(format!("{}/{route}", ep.uri.path().trim_end_matches('/')))
                        .header(header::HOST, ep.uri.authority().unwrap().as_str())
                        .body(Empty::<Bytes>::new())?;
                ep.authorize(&mut req)?;
                let response = http.send_request(req).await?;
                if response.status() == 401 && attempt == 0 {
                    continue;
                }
                let status = response.status();
                let body = response.into_body().collect().await?.to_bytes();
                if !status.is_success() {
                    // The body is a problem, whose code and detail say why.
                    let body = String::from_utf8_lossy(&body);
                    return Err(format!("{status}: {body}").into());
                }
                return Ok(serde_json::from_slice(&body)?);
            }
            unreachable!()
        })
        .await?
    }

    /// Force renewal on the next poll, preserving unsent commands.
    pub fn renew(&mut self) {
        self.outbox.disconnected();
        self.connection = None;
    }

    /// Opaque position of the last view delivered to this consumer.
    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }
}
