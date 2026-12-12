use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use salvo::prelude::*;
use salvo::proto::webtransport;
use salvo_http3::ConnectionState;
use salvo_http3::error::{Code, StreamError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::pin;

macro_rules! log_result {
    ($expr:expr) => {
        if let Err(err) = $expr {
            tracing::error!("{err:?}");
        }
    };
}
async fn echo_stream<T, R>(send: T, recv: R) -> anyhow::Result<()>
where
    T: AsyncWrite,
    R: AsyncRead,
{
    pin!(send);
    pin!(recv);

    tracing::info!("Got stream");
    let mut buf = Vec::new();
    recv.read_to_end(&mut buf).await?;

    let message = Bytes::from(buf);
    send_chunked(send, message).await?;

    Ok(())
}
// Used to test that all chunks arrive properly as it is easy to write an impl which only reads and
// writes the first chunk.
async fn send_chunked(mut send: impl AsyncWrite + Unpin, data: Bytes) -> anyhow::Result<()> {
    for chunk in data.chunks(4) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        tracing::info!("Sending {chunk:?}");
        send.write_all(chunk).await?;
    }

    Ok(())
}

#[handler]
async fn connect(req: &mut Request, res: &mut Response) -> Result<(), salvo::Error> {
    if req.method() != salvo::http::Method::CONNECT {
        res.add_header(salvo::http::header::ALLOW, "CONNECT", true)?;
        return Err(StatusError::method_not_allowed().into());
    }
    let session = req.web_transport_mut().await?;
    let session_id = session.session_id();

    // This will open a bidirectional stream and send a message to the client right after
    // connecting!
    let stream = session.open_bi().await?;
    let mut datagram_reader = session.datagram_reader();
    let mut datagram_sender = session.datagram_sender();

    tokio::spawn(async move {
        log_result!(open_bidi_test(stream).await);
    });
    // A pending accept may already own a stream while it waits for its first frame.
    // Other events must not drop that accept or start reading from a different stream.
    let accepting_bi = session.incoming().accept_bi();
    pin!(accepting_bi);
    let mut listen_for_bi = true;
    loop {
        tokio::select! {
            datagram = datagram_reader.read_datagram() => {
                let datagram = match datagram {
                    Ok(datagram) => datagram,
                    Err(e) => {
                        tracing::error!("Failed to read datagram: {e:?}");
                        break;
                    }
                };
                tracing::info!("Received datagram: {datagram:?}");
                let datagram = datagram.into_payload();
                datagram_sender.send_datagram(datagram)?;
            }
            uni_stream = session.incoming().accept_uni() => {
                let Some((id, stream)) = uni_stream? else { break };
                if id != session_id {
                    continue;
                }

                let send = session.open_uni().await?;
                tokio::spawn( async move { log_result!(echo_stream(send, stream).await); });
            }
            stream = &mut accepting_bi, if listen_for_bi => {
                match stream {
                    Ok(Some(webtransport::server::AcceptedBi::BidiStream(id, stream))) if id == session_id => {
                        let (send, recv) = salvo::proto::quic::BidiStream::split(stream);
                        tokio::spawn( async move { log_result!(echo_stream(send, recv).await); });
                    }
                    // GOAWAY drains the HTTP/3 listener. The other session traffic
                    // can continue until the transport itself closes.
                    Ok(None) if session.is_closing() => {
                        listen_for_bi = false;
                        continue;
                    }
                    // An individual stream can finish before sending its type.
                    Err(StreamError::StreamError { code, .. }) if code == Code::H3_REQUEST_INCOMPLETE => {}
                    Ok(Some(webtransport::server::AcceptedBi::BidiStream(_, _)))
                    | Ok(Some(webtransport::server::AcceptedBi::Request(_, _))) => {}
                    Ok(None) => break,
                    Err(error) => return Err(error.into()),
                }
                accepting_bi.set(session.incoming().accept_bi());
            }
        }
    }

    tracing::info!("Finished handling session");

    Ok(())
}

async fn open_bidi_test<S>(mut stream: S) -> anyhow::Result<()>
where
    S: Unpin + AsyncRead + AsyncWrite,
{
    tracing::info!("Opening bidirectional stream");

    stream
        .write_all(b"Hello from a server initiated bidi stream")
        .await
        .context("Failed to respond")?;

    let mut resp = Vec::new();
    stream.shutdown().await?;
    stream.read_to_end(&mut resp).await?;

    tracing::info!("Got response from client: {resp:?}");

    Ok(())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    let router = Router::new()
        .push(Router::with_path("counter").goal(connect))
        .push(
            Router::with_path("{*path}")
                .get(StaticDir::new(["webtransport/static", "./static"]).defaults("client.html")),
        );

    let mut challenge_router = Router::new();
    let listener = TcpListener::new("0.0.0.0:443")
        .acme()
        .cache_path("temp/letsencrypt")
        .add_domain("test.salvo.rs")
        .http01_challenge(&mut challenge_router)
        .quinn("0.0.0.0:443");
    let http = TcpListener::new("0.0.0.0:80").bind().await;
    let http_task = tokio::spawn(Server::new(http).serve(challenge_router));
    let acceptor = listener.bind().await;
    Server::new(acceptor).serve(router).await;
    http_task.abort();
}

#[cfg(test)]
#[path = "../../webtransport/src/interleaving_test.rs"]
mod interleaving_test;
