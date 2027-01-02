pub(crate) fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

pub(crate) fn json_string(value: &str) -> String {
    script_safe_json(serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned()))
}

/// Escapes characters that could break out of a `<script>` context when serialized
/// JSON is embedded directly into an inline script (`<`, `>`, `&`, U+2028, U+2029).
///
/// Use this for already-serialized JSON values (e.g. a whole config object); for a
/// plain string that still needs quoting use [`json_string`] instead.
pub(crate) fn script_safe_json(json: String) -> String {
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub(crate) fn style_text(value: &str) -> String {
    value.replace("</", "<\\/")
}

pub(crate) fn keywords_meta(value: &str) -> String {
    let keywords = value
        .split(',')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(",");
    meta_tag("keywords", &keywords)
}

pub(crate) fn description_meta(value: &str) -> String {
    meta_tag("description", value)
}

#[cfg(any(test, feature = "scalar", feature = "rapidoc", feature = "redoc"))]
pub(crate) fn sri_attrs(integrity: Option<&str>) -> String {
    match integrity.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => format!(
            r#" integrity="{}" crossorigin="anonymous""#,
            escape_html(value)
        ),
        None => String::new(),
    }
}

/// Renders `template` in a single forward pass so substituted placeholder values
/// are never re-scanned for subsequent `{{...}}` placeholders.
#[cfg(any(test, feature = "scalar", feature = "rapidoc", feature = "redoc"))]
pub(crate) fn render_template(mut template: &str, replacements: &[(&str, &str)]) -> String {
    let mut rendered = String::with_capacity(template.len() + 128);
    while !template.is_empty() {
        let next_match = replacements
            .iter()
            .filter(|(placeholder, _)| !placeholder.is_empty())
            .filter_map(|&(placeholder, value)| {
                template
                    .find(placeholder)
                    .map(|idx| (idx, placeholder, value))
            })
            .min_by_key(|&(idx, ..)| idx);

        if let Some((idx, placeholder, value)) = next_match {
            rendered.push_str(&template[..idx]);
            rendered.push_str(value);
            template = &template[idx + placeholder.len()..];
        } else {
            rendered.push_str(template);
            break;
        }
    }
    rendered
}

/// Neutralizes executable/inline pseudo-schemes (`javascript:`, `vbscript:`, `data:`)
/// in OpenAPI UI script and specification URLs, even when obfuscated with ASCII
/// whitespace or control characters.
#[cfg(any(
    test,
    feature = "swagger-ui",
    feature = "scalar",
    feature = "rapidoc",
    feature = "redoc"
))]
pub(crate) fn sanitize_ui_url(url: &str) -> &str {
    let trimmed = url.trim_matches(|ch: char| ch.is_ascii_whitespace() || ch.is_ascii_control());
    if let Some(colon_idx) = trimmed.find(':') {
        let prefix = &trimmed[..colon_idx];
        if !prefix.contains(['/', '?', '#']) {
            let mut normalized_scheme = String::with_capacity(prefix.len());
            for ch in prefix.chars() {
                if !ch.is_ascii_whitespace() && !ch.is_ascii_control() {
                    normalized_scheme.push(ch.to_ascii_lowercase());
                }
            }
            if matches!(
                normalized_scheme.as_str(),
                "javascript" | "vbscript" | "data"
            ) {
                return "about:blank";
            }
        }
    }
    trimmed
}

fn meta_tag(name: &str, value: &str) -> String {
    format!(
        "<meta name=\"{}\" content=\"{}\">",
        escape_html(name),
        escape_html(value)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_html() {
        assert_eq!(
            escape_html(r#"<script a="b">'&</script>"#),
            "&lt;script a=&quot;b&quot;&gt;&#x27;&amp;&lt;/script&gt;"
        );
    }

    #[test]
    fn test_json_string() {
        assert_eq!(json_string(r#"""#), r#""\"""#);
        assert_eq!(
            json_string("</script>&\u{2028}\u{2029}"),
            r#""\u003c/script\u003e\u0026\u2028\u2029""#
        );
    }

    #[test]
    fn test_style_text_breaks_end_tags() {
        assert_eq!(
            style_text("body{color:red}</style><script>alert(1)</script>"),
            "body{color:red}<\\/style><script>alert(1)<\\/script>"
        );
    }

    #[test]
    fn test_keywords_meta_escapes_content() {
        assert_eq!(
            keywords_meta("a,<b>"),
            r#"<meta name="keywords" content="a,&lt;b&gt;">"#
        );
    }

    #[test]
    fn test_sri_attrs_formats_and_escapes_hash() {
        assert_eq!(sri_attrs(None), "");
        assert_eq!(sri_attrs(Some("   ")), "");
        assert_eq!(
            sri_attrs(Some(r#"sha384-abc" onload="alert(1)"#)),
            r#" integrity="sha384-abc&quot; onload=&quot;alert(1)" crossorigin="anonymous""#
        );
    }

    #[test]
    fn test_render_template_single_pass_does_not_expand_substituted_placeholders() {
        let tmpl = "<title>{{title}}</title><script src=\"{{lib_url}}\"{{sri_attrs}}></script>";
        let rendered = render_template(
            tmpl,
            &[
                ("{{lib_url}}", "https://cdn.example/app.js?x={{sri_attrs}}"),
                ("{{sri_attrs}}", " integrity=\"sha384-ok\""),
                ("{{title}}", "{{lib_url}}"),
            ],
        );
        assert_eq!(
            rendered,
            "<title>{{lib_url}}</title><script src=\"https://cdn.example/app.js?x={{sri_attrs}}\" integrity=\"sha384-ok\"></script>"
        );
    }

    #[test]
    fn test_sanitize_ui_url_rejects_executable_pseudo_schemes() {
        for dangerous in [
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "  \tjava\nscript:alert(1) ",
            "\x01vbscript:msgbox(1)",
            "data:text/html,<script>alert(1)</script>",
        ] {
            assert_eq!(sanitize_ui_url(dangerous), "about:blank", "{dangerous:?}");
        }

        assert_eq!(
            sanitize_ui_url("/api-docs/openapi.json"),
            "/api-docs/openapi.json"
        );
        assert_eq!(
            sanitize_ui_url("  https://example.com/openapi.json  "),
            "https://example.com/openapi.json"
        );
        assert_eq!(
            sanitize_ui_url("/docs/v1:openapi.json"),
            "/docs/v1:openapi.json"
        );
    }
}
