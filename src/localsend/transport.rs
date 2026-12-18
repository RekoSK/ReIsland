use std::{net::SocketAddr, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use hyper::{Body, Request, Response, body::HttpBody};
use openssl::{
    asn1::Asn1Time,
    bn::{BigNum, MsbOption},
    hash::MessageDigest,
    pkey::PKey,
    rsa::Rsa,
    x509::{X509, X509NameBuilder},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};
use tokio_native_tls::{TlsAcceptor, TlsConnector, native_tls};

pub const PORT: u16 = 53317;
pub const API: &str = "/api/localsend/v2/";
pub const IDLE: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub alias: String,
    pub fingerprint: String,
    pub version: String,
    #[serde(default = "https")]
    pub protocol: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub device_type: Option<String>,
}

fn https() -> String {
    "https".into()
}
fn default_port() -> u16 {
    PORT
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub info: Device,
    pub addr: SocketAddr,
}

fn certificate(dir: &Path) -> Result<(X509, PKey<openssl::pkey::Private>)> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("localsend.pem");
    match std::fs::read(&path) {
        Ok(pem) => return Ok((X509::from_pem(&pem)?, PKey::private_key_from_pem(&pem)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let key = PKey::from_rsa(Rsa::generate(2048)?)?;
    let mut name = X509NameBuilder::new()?;
    name.append_entry_by_text("CN", "ReIsland")?;
    let name = name.build();
    let mut cert = X509::builder()?;
    let mut serial = BigNum::new()?;
    serial.rand(128, MsbOption::ONE, false)?;
    cert.set_serial_number(serial.to_asn1_integer()?.as_ref())?;
    cert.set_version(2)?;
    cert.set_subject_name(&name)?;
    cert.set_issuer_name(&name)?;
    cert.set_pubkey(&key)?;
    cert.set_not_before(Asn1Time::days_from_now(0)?.as_ref())?;
    cert.set_not_after(Asn1Time::days_from_now(3650)?.as_ref())?;
    cert.sign(&key, MessageDigest::sha256())?;
    let cert = cert.build();
    use std::io::Write;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&cert.to_pem()?)?;
    tmp.write_all(&key.private_key_to_pem_pkcs8()?)?;
    tmp.persist_noclobber(path)?;
    Ok((cert, key))
}

pub struct Transport {
    pub info: Device,
    pub acceptor: TlsAcceptor,
    connector: TlsConnector,
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

impl Transport {
    pub fn new(port: u16, dir: &Path) -> Result<Self> {
        let (cert, key) = certificate(dir)?;
        let identity =
            native_tls::Identity::from_pkcs8(&cert.to_pem()?, &key.private_key_to_pem_pkcs8()?)?;
        let info = Device {
            alias: std::fs::read_to_string("/proc/sys/kernel/hostname")
                .unwrap_or_else(|_| "ReIsland".into())
                .trim()
                .to_string(),
            fingerprint: hex(&cert.digest(MessageDigest::sha256())?),
            version: "2.1".into(),
            protocol: "https".into(),
            port,
            device_type: Some("desktop".into()),
        };
        // LocalSend uses self-signed certificates. Verify the advertised digest after the handshake.
        let connector = native_tls::TlsConnector::builder()
            .identity(identity.clone())
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true)
            .build()?
            .into();
        Ok(Self {
            info,
            acceptor: native_tls::TlsAcceptor::new(identity)?.into(),
            connector,
        })
    }

    pub async fn post(
        &self,
        peer: &Peer,
        route: &str,
        body: Body,
        size: u64,
        binary: bool,
    ) -> Result<Response<Vec<u8>>> {
        let stream = timeout(Duration::from_secs(8), async {
            let tcp = TcpStream::connect(peer.addr).await?;
            let stream: Box<dyn Stream> = if peer.info.protocol == "https" {
                let tls = self
                    .connector
                    .connect(&peer.addr.ip().to_string(), tcp)
                    .await?;
                let cert = tls
                    .get_ref()
                    .peer_certificate()?
                    .context("Missing peer certificate")?;
                let digest = hex(&openssl::sha::sha256(&cert.to_der()?));
                ensure!(
                    digest.eq_ignore_ascii_case(&peer.info.fingerprint),
                    "Device certificate changed"
                );
                Box::new(tls)
            } else {
                ensure!(peer.info.protocol == "http", "Unknown protocol");
                Box::new(tcp)
            };
            anyhow::Ok(stream)
        })
        .await??;
        let (mut client, connection) = hyper::client::conn::handshake(stream).await?;
        let driver = tokio::spawn(connection);
        // Aborting a waiting preparation or a stalled upload must close its socket.
        struct Driver(tokio::task::JoinHandle<Result<(), hyper::Error>>);
        impl Drop for Driver {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let guard = Driver(driver);
        let request = Request::post(format!("{API}{route}"))
            .header("host", peer.addr.to_string())
            .header(
                "content-type",
                if binary {
                    "application/octet-stream"
                } else {
                    "application/json"
                },
            )
            .header("content-length", size)
            .body(body)?;
        let mut response = client.send_request(request).await?;
        let data = limited_body(response.body_mut()).await?;
        drop(guard);
        Ok(response.map(|_| data))
    }
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

pub async fn limited_body(body: &mut Body) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(chunk) = timeout(IDLE, body.data()).await? {
        let chunk = chunk?;
        ensure!(
            data.len() + chunk.len() <= 2 * 1024 * 1024,
            "Metadata too large"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}
