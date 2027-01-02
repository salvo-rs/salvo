use salvo::macros::Extractible;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

#[handler]
async fn show(req: &mut Request, res: &mut Response) {
    let content = format!(
        r#"<!DOCTYPE html>
    <html>
        <head>
            <title>Parse data</title>
        </head>
        <body>
            <h1>Hello, fill your profile</h1>
            <div id="result"></div>
            <form id="form" method="post">
                <label>First Name:</label><input type="text" name="first_name" />
                <label>Last Name:</label><input type="text" name="last_name" />
                <legend>What is Your Favorite Pet?</legend>
                <input type="checkbox" name="lovers" value="Cats">Cats<br>
                <input type="checkbox" name="lovers" value="Dogs">Dogs<br>
                <input type="checkbox" name="lovers" value="Birds">Birds<br>
                <input type="submit" value="Submit" />
            </form>
            <script>
            let form = document.getElementById("form");
            form.addEventListener("submit", async (e) => {{
                e.preventDefault();
                let response = await fetch('/{}?username=jobs', {{
                    method: 'POST',
                    headers: {{
                        'Content-Type': 'application/json',
                    }},
                    body: JSON.stringify({{
                        first_name: form.querySelector("input[name='first_name']").value,
                        last_name: form.querySelector("input[name='last_name']").value,
                        lovers: Array.from(form.querySelectorAll("input[name='lovers']:checked")).map(el => el.value),
                    }}),
                }});
                let text = await response.text();
                document.getElementById("result").innerHTML = text;
            }});
            </script>
        </body>
    </html>
    "#,
        req.params().get("id").unwrap()
    );
    res.render(Text::Html(content));
}
#[handler]
async fn edit<'a>(good_man: GoodMan<'a>, res: &mut Response) {
    res.render(Json(good_man));
}

#[derive(Serialize, Deserialize, Extractible, Debug)]
#[salvo(extract(default_source(from = "body")))]
struct GoodMan<'a> {
    #[salvo(extract(source(from = "param")))]
    #[serde(default)]
    id: i64,
    #[salvo(extract(source(from = "query")))]
    #[serde(default)]
    username: &'a str,
    first_name: String,
    last_name: String,
    lovers: Vec<String>,
    #[salvo(extract(flatten))]
    nested: Nested<'a>,
    // Prevent parent `default_source(from = "body")` from allowing untrusted JSON
    // body fields to mass-assign internal or header-sourced context fields.
    #[salvo(extract(flatten(no_inherit)))]
    audit: AuditContext,
}

#[derive(Serialize, Deserialize, Extractible, Debug)]
#[salvo(extract(no_inherit))]
struct AuditContext {
    #[salvo(extract(source(from = "header"), rename = "user-agent"))]
    #[serde(default)]
    user_agent: Option<String>,
    #[serde(default = "default_role")]
    role: String,
}

fn default_role() -> String {
    "member".to_owned()
}

#[derive(Serialize, Deserialize, Extractible, Debug)]
#[salvo(extract(default_source(from = "body")))]
struct Nested<'a> {
    #[salvo(extract(source(from = "param")))]
    #[serde(default)]
    id: i64,
    #[salvo(extract(source(from = "query")))]
    #[serde(default)]
    username: &'a str,
    first_name: String,
    last_name: String,
    #[salvo(rename = "lovers")]
    #[serde(default)]
    pets: Vec<String>,
}

fn route() -> Router {
    Router::with_path("{id}").get(show).post(edit)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt().init();

    println!("Example url: http://0.0.0.0:8698/95");
    let acceptor = TcpListener::new("0.0.0.0:8698").bind().await;
    Server::new(acceptor).serve(route()).await;
}

#[cfg(test)]
mod tests {
    use salvo::prelude::*;
    use salvo::test::{ResponseExt, TestClient};
    use serde_json::Value;

    #[tokio::test]
    async fn flattened_no_inherit_blocks_body_mass_assignment() {
        let service = Service::new(super::route());
        let mut res = TestClient::post("http://localhost/95?username=jobs")
            .add_header("user-agent", "salvo-test/2.0", true)
            .json(&serde_json::json!({
                "first_name": "Steve",
                "last_name": "Jobs",
                "lovers": ["Cats"],
                "role": "admin"
            }))
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::OK));
        let payload: Value = serde_json::from_str(&res.take_string().await.unwrap()).unwrap();
        assert_eq!(payload["id"], 95);
        assert_eq!(payload["username"], "jobs");
        assert_eq!(payload["audit"]["user_agent"], "salvo-test/2.0");
        assert_eq!(
            payload["audit"]["role"], "member",
            "JSON body `role` must not mass-assign isolated `no_inherit` field"
        );
    }
}
