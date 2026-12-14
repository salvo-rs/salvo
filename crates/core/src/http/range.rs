use crate::http::ParseError;

const MAX_RANGES: usize = 128;
const MAX_RANGE_SEGMENTS: usize = 256;

/// A normalized, satisfiable byte range from an HTTP `Range` header.
///
/// The range covers `start..start + length`: `start` is zero-based and
/// `length` is the number of bytes in the range. Open-ended and suffix ranges
/// are resolved against the representation size by [`HttpRange::parse`].
#[derive(Clone, Debug, Copy)]
#[non_exhaustive]
pub struct HttpRange {
    /// Zero-based offset of the first byte in the range.
    pub start: u64,
    /// Number of bytes in the range.
    pub length: u64,
}

/// Parse a non-empty sequence of ASCII digits (RFC 9110 §14.1.2 `1*DIGIT`),
/// saturating to [`u64::MAX`] on integer overflow.
fn parse_range_num(s: &str) -> Result<u64, ParseError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ParseError::InvalidRange);
    }
    Ok(s.parse::<u64>().unwrap_or(u64::MAX))
}

impl HttpRange {
    /// Parses and normalizes the value of an HTTP byte `Range` header.
    ///
    /// `header` must use the case-insensitive `bytes` range unit, for example `bytes=0-9`.
    /// `size` is the complete representation length. Explicit end positions beyond
    /// the representation size are clamped, and suffix ranges are converted to
    /// absolute offsets.
    ///
    /// An empty header, or one containing only empty comma-separated members,
    /// produces an empty vector. A malformed non-empty range, a header specifying
    /// more than 128 byte ranges, or a header whose non-empty ranges do not overlap
    /// the representation, returns [`ParseError::InvalidRange`]. If at least one
    /// range is satisfiable, other non-overlapping ranges are ignored.
    ///
    /// # Example
    ///
    /// ```
    /// use salvo_core::http::HttpRange;
    ///
    /// let ranges = HttpRange::parse("bytes=2-5,-2", 10)?;
    /// assert_eq!(ranges[0].start, 2);
    /// assert_eq!(ranges[0].length, 4);
    /// assert_eq!(ranges[1].start, 8);
    /// assert_eq!(ranges[1].length, 2);
    /// # Ok::<(), salvo_core::http::ParseError>(())
    /// ```
    pub fn parse(header: &str, size: u64) -> Result<Vec<Self>, ParseError> {
        if header.is_empty() {
            return Ok(Vec::new());
        }
        let Some((unit, ranges_header)) = header.split_once('=') else {
            return Err(ParseError::InvalidRange);
        };
        if !unit.eq_ignore_ascii_case("bytes") {
            return Err(ParseError::InvalidRange);
        }

        let mut no_overlap = false;
        let mut segment_count = 0usize;
        let mut non_empty_count = 0usize;
        let mut ranges = Vec::new();

        for raw_segment in ranges_header.split(',') {
            segment_count += 1;
            if segment_count > MAX_RANGE_SEGMENTS {
                return Err(ParseError::InvalidRange);
            }
            let ra = raw_segment.trim();
            if ra.is_empty() {
                continue;
            }
            non_empty_count += 1;
            if non_empty_count > MAX_RANGES {
                return Err(ParseError::InvalidRange);
            }

            let mut start_end_iter = ra.split('-');
            let start_str = start_end_iter
                .next()
                .ok_or(ParseError::InvalidRange)?
                .trim();
            let end_str = start_end_iter
                .next()
                .ok_or(ParseError::InvalidRange)?
                .trim();
            if start_end_iter.next().is_some() {
                return Err(ParseError::InvalidRange);
            }

            if start_str.is_empty() {
                // If no start is specified, end specifies the
                // range start relative to the end of the file.
                let length = parse_range_num(end_str)?;

                // A suffix length of zero (e.g. `bytes=-0`) selects no bytes
                // and is unsatisfiable per RFC 9110; treat it like a range
                // that does not overlap the representation.
                if length == 0 || size == 0 {
                    no_overlap = true;
                    continue;
                }

                let length = length.min(size);
                let start = size.checked_sub(length).ok_or(ParseError::InvalidRange)?;

                ranges.push(Self { start, length });
            } else {
                let start = parse_range_num(start_str)?;
                let end = if end_str.is_empty() {
                    None
                } else {
                    let end = parse_range_num(end_str)?;
                    if start > end {
                        return Err(ParseError::InvalidRange);
                    }
                    Some(end)
                };

                if start >= size {
                    no_overlap = true;
                    continue;
                }

                let length = match end {
                    None => {
                        // If no end is specified, range extends to end of the file.
                        size.checked_sub(start).ok_or(ParseError::InvalidRange)?
                    }
                    Some(end) => {
                        let last_byte = size.checked_sub(1).ok_or(ParseError::InvalidRange)?;
                        let end = end.min(last_byte);
                        end.checked_sub(start)
                            .and_then(|diff| diff.checked_add(1))
                            .ok_or(ParseError::InvalidRange)?
                    }
                };

                ranges.push(Self { start, length });
            }
        }

        if no_overlap && ranges.is_empty() {
            return Err(ParseError::InvalidRange);
        }

        Ok(ranges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T(&'static str, u64, Vec<HttpRange>);

    #[test]
    fn byte_range_unit_is_case_insensitive() {
        for header in ["bytes=2-3", "BYTES=2-3", "bYtEs=2-3"] {
            let ranges = HttpRange::parse(header, 10).unwrap();
            assert_eq!(ranges.len(), 1);
            assert_eq!((ranges[0].start, ranges[0].length), (2, 2));
        }
        // Parsing stays strict; response writers decide to ignore unknown units.
        assert!(matches!(
            HttpRange::parse("items=2-3", 10),
            Err(ParseError::InvalidRange)
        ));
    }

    #[test]
    fn parse_rejects_excessive_multi_range_headers() {
        let ok_128 = format!("bytes={}", vec!["0-0"; 128].join(","));
        assert_eq!(HttpRange::parse(&ok_128, 10).unwrap().len(), 128);

        let too_many = format!("bytes={}", vec!["0-0"; 129].join(","));
        assert!(matches!(
            HttpRange::parse(&too_many, 10),
            Err(ParseError::InvalidRange)
        ));

        let comma_flood = format!("bytes={}", ",".repeat(300));
        assert!(matches!(
            HttpRange::parse(&comma_flood, 10),
            Err(ParseError::InvalidRange)
        ));
    }

    #[test]
    fn test_parse() {
        let tests = vec![
            T("", 0, vec![]),
            T("", 1000, vec![]),
            T("foo", 0, vec![]),
            T("bytes=", 0, vec![]),
            T("bytes=7", 10, vec![]),
            T("bytes= 7 ", 10, vec![]),
            T("bytes=1-", 0, vec![]),
            T("bytes=-0", 10, vec![]),
            T("bytes=5-4", 10, vec![]),
            T("bytes=0-2,5-4", 10, vec![]),
            T("bytes=2-5,4-3", 10, vec![]),
            T("bytes=--5,4--3", 10, vec![]),
            T("bytes=A-", 10, vec![]),
            T("bytes=A- ", 10, vec![]),
            T("bytes=A-Z", 10, vec![]),
            T("bytes= -Z", 10, vec![]),
            T("bytes=5-Z", 10, vec![]),
            T("bytes=Ran-dom, garbage", 10, vec![]),
            T("bytes=0x01-0x02", 10, vec![]),
            T("bytes=         ", 10, vec![]),
            T("bytes= , , ,   ", 10, vec![]),
            T(
                "bytes=0-9",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 10,
                }],
            ),
            T(
                "bytes=0-",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 10,
                }],
            ),
            T(
                "bytes=5-",
                10,
                vec![HttpRange {
                    start: 5,
                    length: 5,
                }],
            ),
            T(
                "bytes=0-20",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 10,
                }],
            ),
            T(
                "bytes=15-,0-5",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 6,
                }],
            ),
            T(
                "bytes=1-2,5-",
                10,
                vec![
                    HttpRange {
                        start: 1,
                        length: 2,
                    },
                    HttpRange {
                        start: 5,
                        length: 5,
                    },
                ],
            ),
            T(
                "bytes=-2 , 7-",
                11,
                vec![
                    HttpRange {
                        start: 9,
                        length: 2,
                    },
                    HttpRange {
                        start: 7,
                        length: 4,
                    },
                ],
            ),
            T(
                "bytes=0-0 ,2-2, 7-",
                11,
                vec![
                    HttpRange {
                        start: 0,
                        length: 1,
                    },
                    HttpRange {
                        start: 2,
                        length: 1,
                    },
                    HttpRange {
                        start: 7,
                        length: 4,
                    },
                ],
            ),
            T(
                "bytes=-5",
                10,
                vec![HttpRange {
                    start: 5,
                    length: 5,
                }],
            ),
            T(
                "bytes=-15",
                10,
                vec![HttpRange {
                    start: 0,
                    length: 10,
                }],
            ),
            T(
                "bytes=0-499",
                10000,
                vec![HttpRange {
                    start: 0,
                    length: 500,
                }],
            ),
            T(
                "bytes=500-999",
                10000,
                vec![HttpRange {
                    start: 500,
                    length: 500,
                }],
            ),
            T(
                "bytes=-500",
                10000,
                vec![HttpRange {
                    start: 9500,
                    length: 500,
                }],
            ),
            T(
                "bytes=9500-",
                10000,
                vec![HttpRange {
                    start: 9500,
                    length: 500,
                }],
            ),
            T(
                "bytes=0-0,-1",
                10000,
                vec![
                    HttpRange {
                        start: 0,
                        length: 1,
                    },
                    HttpRange {
                        start: 9999,
                        length: 1,
                    },
                ],
            ),
            T(
                "bytes=500-600,601-999",
                10000,
                vec![
                    HttpRange {
                        start: 500,
                        length: 101,
                    },
                    HttpRange {
                        start: 601,
                        length: 399,
                    },
                ],
            ),
            T(
                "bytes=500-700,601-999",
                10000,
                vec![
                    HttpRange {
                        start: 500,
                        length: 201,
                    },
                    HttpRange {
                        start: 601,
                        length: 399,
                    },
                ],
            ),
            // Match Apache laxity:
            T(
                "bytes=   1 -2   ,  4- 5, 7 - 8 , ,,",
                11,
                vec![
                    HttpRange {
                        start: 1,
                        length: 2,
                    },
                    HttpRange {
                        start: 4,
                        length: 2,
                    },
                    HttpRange {
                        start: 7,
                        length: 2,
                    },
                ],
            ),
        ];

        for t in tests {
            let header = t.0;
            let size = t.1;
            let expected = t.2;

            let res = HttpRange::parse(header, size);

            let got = match res {
                Err(e) => {
                    if expected.is_empty() {
                        continue;
                    } else {
                        panic!("parse({header}, {size}) returned error {e:?}");
                    }
                }
                Ok(v) => v,
            };

            if got.len() != expected.len() {
                panic!(
                    "len(parseRange({}, {})) = {}, want {}",
                    header,
                    size,
                    got.len(),
                    expected.len()
                );
            }

            for i in 0..expected.len() {
                if got[i].start != expected[i].start {
                    panic!(
                        "parseRange({}, {})[{}].start = {}, want {}",
                        header, size, i, got[i].start, expected[i].start
                    )
                }
                if got[i].length != expected[i].length {
                    panic!(
                        "parseRange({}, {})[{}].length = {}, want {}",
                        header, size, i, got[i].length, expected[i].length
                    )
                }
            }
        }
    }

    #[test]
    fn parse_rejects_ranges_with_extra_hyphens() {
        for header in ["bytes=0-1-2", "bytes=0--1", "bytes=--1"] {
            assert!(
                matches!(HttpRange::parse(header, 10), Err(ParseError::InvalidRange)),
                "{header} should be rejected as malformed"
            );
        }
    }

    #[test]
    fn parse_rejects_suffix_range_for_empty_representation() {
        assert!(matches!(
            HttpRange::parse("bytes=-1", 0),
            Err(ParseError::InvalidRange)
        ));
    }

    #[test]
    fn parse_rejects_plus_sign_and_non_digit_bounds() {
        for header in [
            "bytes=+0-+5",
            "bytes=+0-5",
            "bytes=0-+5",
            "bytes=-+5",
            "bytes=+5-",
        ] {
            assert!(
                matches!(HttpRange::parse(header, 10), Err(ParseError::InvalidRange)),
                "{header} should be rejected per RFC 9110 §14.1.2"
            );
        }
    }

    #[test]
    fn parse_clamps_large_u64_and_overflowing_ranges() {
        let ranges = HttpRange::parse("bytes=0-18446744073709551615", 10).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, 10));

        let ranges = HttpRange::parse("bytes=0-99999999999999999999", 10).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, 10));

        let ranges = HttpRange::parse("bytes=-99999999999999999999", 10).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, 10));

        let ranges = HttpRange::parse("bytes=0-18446744073709551615", u64::MAX).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!((ranges[0].start, ranges[0].length), (0, u64::MAX));
    }
}
