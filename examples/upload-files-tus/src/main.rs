use std::time::Duration;

use nanoid::nanoid;
use salvo::oapi::extract::*;
use salvo::prelude::*;
use salvo::tus::options::MaxSize;
use salvo::tus::{DiskStore, Tus};
use tracing::info;

#[endpoint(
    tags("main"),
    summary = "hello",
    description = "description  of the  main endpoint"
)]
async fn hello(name: QueryParam<String, false>, res: &mut Response) {
    println!("{:?}", name);
    res.render(format!(
        "Hello, {}!",
        name.clone().unwrap_or("Unknown".into())
    ))
}

#[endpoint(
    tags("Hello"),
    summary = "Just Print hello world",
    description = "description of the handle/endpoint to print hello world"
)]
async fn hello_world() -> Result<&'static str, salvo::Error> {
    Ok("Hello world")
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    // Bound active uploads on disk (1,000 uploads, 1-hour expiration) and sweep
    // expired partial uploads periodically in the background. Behind a reverse
    // proxy without a fixed `canonical_origin`, configure
    // `.respect_forwarded_headers_with_hops(1)`.
    let tus = Tus::new()
        .path("/files")
        .relative_location(true)
        .store(DiskStore::with_limits(
            "./tus-upload-files",
            1_000,
            Duration::from_secs(3600),
        ))
        .max_size(MaxSize::Fixed(2 * 1024 * 1024 * 1024)) // 2 GiB
        .on_incoming_request(|_req, id| async move {
            info!("On Incoming Request: {}", id);
        })
        .upload_id_naming_function(|_req, _metadata| async {
            // Use nanoid
            let id = nanoid!();
            Ok(id)
        })
        .on_incoming_request_sync(|_req, id| {
            info!("Current File ID: {}", id);
        });
    let _cleanup_task = tus.spawn_cleanup_task(Duration::from_secs(300));

    let router = Router::new()
        .get(hello_world)
        .push(Router::with_path("hello").get(hello))
        .push(tus.into_router());

    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;

    Server::new(acceptor).serve(router).await;
}
