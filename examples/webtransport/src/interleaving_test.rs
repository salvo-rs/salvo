use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use salvo::conn::quinn::QuinnAcceptor;
use salvo::conn::rustls::{Keycert, RustlsConfig, default_crypto_provider};
use salvo::prelude::*;
use salvo::proto::quinn::{self, rustls};
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);
const CERT: &[u8] = include_bytes!("../../../crates/core/certs/cert.pem");
const CHAIN: &[u8] = include_bytes!("../../../crates/core/certs/chain.pem");
const KEY: &[u8] = include_bytes!("../../../crates/core/certs/key.pem");

#[tokio::test]
async fn datagrams_can_arrive_before_the_first_bidi_frame_is_complete() -> Result<()> {
    let server_config =
        RustlsConfig::new(Keycert::new().cert(CERT).key(KEY)).build_quinn_config()?;
    let server_endpoint = quinn::Endpoint::server(server_config, "127.0.0.1:0".parse()?)?;
    let address = server_endpoint.local_addr()?;
    let server = Server::new(QuinnAcceptor::new(
        server_endpoint,
        address,
        Default::default(),
    ));
    let handle = server.handle();
    let task = tokio::spawn(server.try_serve(Router::new().goal(super::connect)));

    let result = timeout(WAIT, async {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(CHAIN) {
            roots.add(cert?)?;
        }
        let mut tls = rustls::ClientConfig::builder_with_provider(default_crypto_provider())
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let mut client = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        client.set_default_client_config(quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
        )));
        let connection = client.connect(address, "testserver.com")?.await?;
        let mut control = connection.open_uni().await?;
        // HTTP/3 control stream and SETTINGS enabling CONNECT, datagrams and WebTransport.
        control
            .write_all(&[
                0, 4, 14, 8, 1, 0x33, 1, 0xab, 0x60, 0x37, 0x42, 1, 0xab, 0x60, 0x37, 0x43, 1,
            ])
            .await?;
        let (mut request, mut response) = connection.open_bi().await?;
        assert_eq!(request.id().index(), 0);
        request.write_all(&connect_headers()).await?;
        assert_eq!(response.read_u8().await?, 1); // response HEADERS

        let (mut stream, mut echoed) = connection.open_bi().await?;
        // Split the normal two-byte WebTransport stream type across writes.
        stream.write_all(&[0x40]).await?;
        for payload in [b"\0one", b"\0two"] {
            connection.send_datagram(Bytes::from_static(payload))?;
            assert_eq!(connection.read_datagram().await?.as_ref(), payload);
        }
        stream.write_all(&[0x41, 0, b'p', b'i', b'n', b'g']).await?;
        stream.finish()?;
        assert_eq!(echoed.read_to_end(16).await?, b"ping");
        connection.close(0u32.into(), b"done");
        Ok::<_, anyhow::Error>(())
    })
    .await;
    handle.stop_forceful();
    let stopped = timeout(WAIT, task)
        .await
        .context("server shutdown timed out")?;
    stopped.context("server task failed")??;
    result.context("timed out waiting for the datagrams and stream echo")??;
    Ok(())
}

// QPACK literal fields on the first request stream (WebTransport session zero).
fn connect_headers() -> Vec<u8> {
    let mut block = vec![0, 0]; // Required Insert Count and Delta Base.
    for (name, value) in [
        (":method", "CONNECT"),
        (":scheme", "https"),
        (":authority", "testserver.com"),
        (":path", "/"),
        (":protocol", "webtransport"),
    ] {
        let n = name.len() as u8;
        block.push(0x20 | n.min(7));
        if n >= 7 {
            block.push(n - 7);
        }
        block.extend_from_slice(name.as_bytes());
        block.push(value.len() as u8);
        block.extend_from_slice(value.as_bytes());
    }
    let mut frame = vec![1]; // HEADERS
    frame.extend_from_slice(&((block.len() as u16) | 0x4000).to_be_bytes());
    frame.extend(block);
    frame
}
