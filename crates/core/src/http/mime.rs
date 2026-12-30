//! Reexport of the `mime` crate and some mime related utilities.

pub use mime::*;

use crate::http::Request;

#[doc(hidden)]
#[inline]
pub fn guess_accept_mime(req: &Request, default_type: Option<Mime>) -> Mime {
    accepted_ranges(req)
        .into_iter()
        .enumerate()
        .filter(|(_, (range, quality))| {
            *quality > 0 && range.type_() != STAR && range.subtype() != STAR
        })
        .max_by_key(|(order, (_, quality))| (*quality, std::cmp::Reverse(*order)))
        .map(|(_, (mime, _))| without_quality(&mime))
        .unwrap_or_else(|| default_type.unwrap_or(mime::TEXT_HTML))
}

/// Selects an offered representation using Accept field lines, quality weights
/// and media-range specificity. Returns None if no offered format matches or if
/// the header is absent. Equal preferences follow the order of the offered formats.
pub fn negotiate_accept_mime(req: &Request, supported: &[Mime]) -> Option<Mime> {
    let ranges = accepted_ranges(req);
    supported
        .iter()
        .enumerate()
        .filter_map(|(order, candidate)| {
            let best = ranges
                .iter()
                .enumerate()
                .filter_map(|(index, (range, quality))| {
                    let subtype_wildcard = range.subtype() == STAR && range.suffix().is_none();
                    let media_specificity = match range.essence_str() {
                        "*/*" => 0,
                        essence if essence == candidate.essence_str() => 2,
                        _ if subtype_wildcard && range.type_() == candidate.type_() => 1,
                        _ => return None,
                    };
                    let mut parameter_count = 0;
                    for (name, value) in range.params().filter(|(name, _)| *name != "q") {
                        if candidate.get_param(name) != Some(value) {
                            return None;
                        }
                        parameter_count += 1;
                    }
                    let specificity = (media_specificity, parameter_count);
                    Some((specificity, std::cmp::Reverse(index), *quality))
                })
                .max_by_key(|(specificity, order, _)| (*specificity, *order));
            best.filter(|(_, _, quality)| *quality > 0)
                .map(|(_, _, quality)| (quality, std::cmp::Reverse(order), candidate))
        })
        .max_by_key(|(quality, order, _)| (*quality, *order))
        .map(|(_, _, mime)| mime.clone())
}

fn without_quality(mime: &Mime) -> Mime {
    let mut value = mime.essence_str().to_owned();
    for (name, parameter) in mime.params().take_while(|(name, _)| *name != "q") {
        value.push_str(&format!("; {name}={parameter}"));
    }
    value
        .parse()
        .unwrap_or_else(|_| mime.essence_str().parse().expect("MIME essence is valid"))
}

const MAX_ACCEPT_RANGES: usize = 64;

fn accepted_ranges(req: &Request) -> Vec<(Mime, u16)> {
    let mut ranges = Vec::new();
    for field in req.headers().get_all(crate::http::header::ACCEPT) {
        let Ok(field) = field.to_str() else { continue };
        let mut quoted = false;
        let mut escaped = false;
        let mut start = 0;
        for (index, byte) in field.bytes().chain(std::iter::once(b',')).enumerate() {
            if escaped {
                escaped = false;
                continue;
            }
            match byte {
                b'\\' if quoted => escaped = true,
                b'"' => quoted = !quoted,
                b',' if !quoted => {
                    if let Ok(mime) = field[start..index].trim().parse::<Mime>() {
                        let quality = mime
                            .get_param("q")
                            .map(|q| quality(q.as_str()))
                            .unwrap_or(1000);
                        ranges.push((mime, quality));
                        if ranges.len() >= MAX_ACCEPT_RANGES {
                            return ranges;
                        }
                    }
                    start = index + 1;
                }
                _ => {}
            }
        }
    }
    ranges
}

fn quality(value: &str) -> u16 {
    let value = value.trim_matches('"');
    let (integer, decimals) = value.split_once('.').unwrap_or((value, ""));
    if decimals.len() > 3 || !decimals.bytes().all(|digit| digit.is_ascii_digit()) {
        return 0;
    }
    match integer {
        "1" if decimals.bytes().all(|digit| digit == b'0') => 1000,
        "0" => decimals.parse::<u16>().unwrap_or(0) * 10u16.pow((3 - decimals.len()) as u32),
        _ => 0,
    }
}

cfg_feature! {
    #![feature = "fs"]

    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn detect_text_mime(buffer: &[u8]) -> Option<Mime> {
        let info = content_inspector::inspect(buffer);
        if info.is_text() {
            if let Some(charset) = detect_text_charset(buffer) {
                if charset.eq_ignore_ascii_case("utf-8") {
                    Some(mime::TEXT_PLAIN_UTF_8)
                } else {
                    format!("text/plain; charset={charset}")
                        .parse::<Mime>()
                        .ok()
                }
            } else {
                Some(mime::TEXT_PLAIN_UTF_8)
            }
        } else {
            None
        }
    }

    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn detect_text_charset(buffer: &[u8]) -> Option<String> {
        let mut detector = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
        detector.feed(buffer, buffer.len() < 1024);

        let encoding = detector.guess(None, chardetng::Utf8Detection::Allow);
        if encoding.name().eq_ignore_ascii_case("utf-8") {
            Some("utf-8".into())
        } else {
            Some(encoding.name().into())
        }
    }

    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn is_charset_required_mime(mime: &Mime) -> bool {
        matches!(mime.subtype(), mime::JAVASCRIPT | mime::XML | mime::JSON)
            || matches!(mime.type_(), mime::TEXT)
    }

    #[doc(hidden)]
    #[inline]
    pub fn fill_mime_charset_if_need(mime: &mut Mime, buffer: &[u8]) {
        if !is_charset_required_mime(mime) || mime.get_param("charset").is_some() {
            return;
        }
        if let Some(charset) = detect_text_charset(buffer)
            && let Ok(new_mime) = format!("{mime}; charset={charset}").parse::<Mime>()
        {
            *mime = new_mime;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::header::*;

    #[test]
    fn negotiation_matches_complete_media_types() {
        let xml: Mime = "application/problem+xml".parse().unwrap();
        let json: Mime = "application/problem+json".parse().unwrap();
        let offered = [xml.clone(), json.clone()];
        for (accept, expected) in [
            ("application/problem+json", Some(&json)),
            ("application/problem", None),
            ("application/*", Some(&xml)),
            ("*/*", Some(&xml)),
        ] {
            let mut req = Request::default();
            req.headers_mut()
                .insert(ACCEPT, HeaderValue::from_static(accept));
            assert_eq!(
                negotiate_accept_mime(&req, &offered).as_ref(),
                expected,
                "{accept}"
            );
        }
    }

    #[test]
    fn test_guess_accept_mime() {
        let mut req = Request::default();
        req.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("application/javascript"));
        let mime = guess_accept_mime(&req, None);
        assert_eq!(mime, "application/javascript".parse::<Mime>().unwrap());
    }

    #[test]
    fn negotiate_accept_mime_honors_q_zero_specificity_exclusions() {
        let offered = [mime::TEXT_HTML, mime::TEXT_PLAIN, mime::APPLICATION_JSON];

        // RFC 9110 §12.5.1: explicit `text/html;q=0` is more specific than `*/*;q=0.8`,
        // so `text/html` must be excluded and fallback `text/plain` selected.
        let mut req = Request::default();
        req.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("text/html;q=0, */*;q=0.8"));
        assert_eq!(
            negotiate_accept_mime(&req, &offered),
            Some(mime::TEXT_PLAIN)
        );

        // Subtype wildcard exclusion `text/*;q=0` excludes both `text/html` and `text/plain`,
        // selecting `application/json` under `*/*;q=0.8`.
        let mut req = Request::default();
        req.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("text/*;q=0, */*;q=0.8"));
        assert_eq!(
            negotiate_accept_mime(&req, &offered),
            Some(mime::APPLICATION_JSON)
        );

        // Explicit exclusion without wildcard match returns `None`.
        let mut req = Request::default();
        req.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("text/html;q=0"));
        assert_eq!(negotiate_accept_mime(&req, &[mime::TEXT_HTML]), None);
    }

    #[test]
    fn accepted_ranges_caps_at_max_accept_ranges() {
        let mut many_ranges: Vec<String> = (0..MAX_ACCEPT_RANGES)
            .map(|idx| format!("application/x-filler-{idx};q=0.1"))
            .collect();
        // Append trailing high-priority ranges past the cap; they must be ignored.
        for idx in 0..128 {
            many_ranges.push(format!("text/plain;q=1.0, application/x-extra-{idx};q=0.9"));
        }
        let header_val = HeaderValue::from_str(&many_ranges.join(", ")).unwrap();

        let mut req = Request::default();
        req.headers_mut().insert(ACCEPT, header_val);
        req.headers_mut()
            .append(ACCEPT, HeaderValue::from_static("application/json;q=1.0"));

        let parsed = accepted_ranges(&req);
        assert_eq!(parsed.len(), MAX_ACCEPT_RANGES);
        assert_eq!(
            negotiate_accept_mime(&req, &[mime::TEXT_PLAIN, mime::APPLICATION_JSON]),
            None
        );

        // A valid match placed within the first `MAX_ACCEPT_RANGES` entries still succeeds,
        // including `q=0` exclusions paired with `*/*`.
        let mut within_cap: Vec<String> = (0..(MAX_ACCEPT_RANGES - 2))
            .map(|idx| format!("application/x-filler-{idx};q=0.1"))
            .collect();
        within_cap.push("text/html;q=0".to_owned());
        within_cap.push("*/*;q=0.5".to_owned());
        within_cap.push("text/html;q=1.0".to_owned());
        let mut req = Request::default();
        req.headers_mut().insert(
            ACCEPT,
            HeaderValue::from_str(&within_cap.join(", ")).unwrap(),
        );
        assert_eq!(accepted_ranges(&req).len(), MAX_ACCEPT_RANGES);
        assert_eq!(
            negotiate_accept_mime(&req, &[mime::TEXT_HTML, mime::TEXT_PLAIN]),
            Some(mime::TEXT_PLAIN)
        );
    }
}
