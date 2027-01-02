use std::fs::create_dir_all;
use std::path::Path;

use salvo::oapi::extract::*;
use salvo::prelude::*;

#[handler]
async fn index(res: &mut Response) {
    res.render(Text::Html(INDEX_HTML));
}
fn safe_upload_dest(raw_name: Option<&str>) -> std::path::PathBuf {
    let base = raw_name
        .and_then(|n| Path::new(n).file_name())
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && !n.starts_with('.'))
        .unwrap_or("upload.bin");
    Path::new("temp").join(base)
}

#[endpoint]
async fn upload(file: FormFile, res: &mut Response) {
    let dest = safe_upload_dest(file.name());
    let info = if let Err(e) = std::fs::copy(file.path(), &dest) {
        tracing::error!(error = ?e, "failed to persist uploaded file");
        res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
        "failed to store uploaded file".to_owned()
    } else {
        format!("File uploaded to {}", dest.display())
    };
    res.render(Text::Plain(info));
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    create_dir_all("temp").unwrap();
    let router = Router::new().get(index).post(upload);

    let doc = OpenApi::new("test api", "0.0.1").merge_router(&router);

    let router = router
        .unshift(doc.into_router("/api-doc/openapi.json"))
        .unshift(SwaggerUi::new("/api-doc/openapi.json").into_router("/swagger-ui"));

    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    Server::new(acceptor).serve(router).await;
}

static INDEX_HTML: &str = r#"<!DOCTYPE html>
<html>
    <head>
        <title>Upload file</title>
    </head>
    <body>
        <h1>Upload file</h1>
        <form action="/" method="post" enctype="multipart/form-data">
            <input type="file" name="file" />
            <input type="submit" value="upload" />
        </form>
    </body>
</html>
"#;
