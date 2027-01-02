use std::fs::{File, OpenOptions, create_dir_all};
use std::io;
use std::path::{Path, PathBuf};

use salvo::oapi::extract::*;
use salvo::prelude::*;
use uuid::Uuid;

#[handler]
async fn index(res: &mut Response) {
    res.render(Text::Html(INDEX_HTML));
}

fn persist_upload_uniquely(src: &Path) -> io::Result<PathBuf> {
    for _ in 0..8 {
        let dest = Path::new("temp").join(format!("{}.bin", Uuid::new_v4()));
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(mut out) => {
                let mut input = File::open(src)?;
                if let Err(err) = io::copy(&mut input, &mut out) {
                    drop(out);
                    let _ = std::fs::remove_file(&dest);
                    return Err(err);
                }
                return Ok(dest);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique upload filename",
    ))
}

#[endpoint]
async fn upload(file: FormFile, res: &mut Response) {
    let info = match persist_upload_uniquely(file.path()) {
        Ok(dest) => format!("File uploaded to {}", dest.display()),
        Err(e) => {
            tracing::error!(error = ?e, "failed to persist uploaded file");
            res.status_code(StatusCode::INTERNAL_SERVER_ERROR);
            "failed to store uploaded file".to_owned()
        }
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
