//! Compress the body of a response.
use std::io::{Result as IoResult, Write};

#[cfg(feature = "brotli")]
use brotli::CompressorWriter as BrotliEncoder;
use bytes::{Bytes, BytesMut};
#[cfg(feature = "gzip")]
use flate2::write::GzEncoder;
#[cfg(feature = "deflate")]
use flate2::write::ZlibEncoder;
#[cfg(feature = "zstd")]
use zstd::stream::write::Encoder as ZstdEncoder;

use super::{CompressionAlgo, CompressionLevel};

pub(super) struct Writer {
    buf: BytesMut,
}

impl Writer {
    #[allow(dead_code)]
    fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(8192),
        }
    }

    #[allow(dead_code)]
    fn take(&mut self) -> Bytes {
        self.buf.split().freeze()
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

#[cfg(feature = "brotli")]
pub(super) fn brotli_lgwin_for_size(size_hint: Option<u64>) -> u32 {
    let Some(size) = size_hint else {
        return 22;
    };
    let needed = size.saturating_add(16);
    for lgwin in 10..22 {
        if (1u64 << lgwin) >= needed {
            return lgwin;
        }
    }
    22
}

impl CompressionLevel {
    #[cfg(feature = "brotli")]
    fn into_brotli(self, size_hint: Option<u64>) -> BrotliEncoder<Writer> {
        let quality = match self {
            Self::Fastest => 0,
            Self::Default => 4,
            Self::Minsize => 11,
            Self::Precise(quality) => quality.min(11),
        };
        let lgwin = brotli_lgwin_for_size(size_hint);
        let buffer_size = size_hint.map_or(32 * 1024, |size| {
            usize::try_from(size)
                .unwrap_or(32 * 1024)
                .clamp(4 * 1024, 32 * 1024)
        });
        BrotliEncoder::new(
            Writer::new(),
            buffer_size,
            quality, // BROTLI_PARAM_QUALITY
            lgwin,   // BROTLI_PARAM_LGWIN
        )
    }

    #[cfg(feature = "deflate")]
    fn into_deflate(self) -> ZlibEncoder<Writer> {
        let compression = match self {
            Self::Fastest => flate2::Compression::fast(),
            Self::Default => flate2::Compression::default(),
            Self::Minsize => flate2::Compression::best(),
            Self::Precise(quality) => flate2::Compression::new(quality.min(10)),
        };
        ZlibEncoder::new(Writer::new(), compression)
    }

    #[cfg(feature = "gzip")]
    fn into_gzip(self) -> GzEncoder<Writer> {
        let compression = match self {
            Self::Fastest => flate2::Compression::fast(),
            Self::Default => flate2::Compression::default(),
            Self::Minsize => flate2::Compression::best(),
            Self::Precise(quality) => flate2::Compression::new(quality.min(10)),
        };
        GzEncoder::new(Writer::new(), compression)
    }

    #[cfg(feature = "zstd")]
    fn into_zstd(self) -> ZstdEncoder<'static, Writer> {
        let quality = match self {
            Self::Fastest => 1,
            Self::Default => 3,
            Self::Minsize => 21,
            Self::Precise(quality) => quality.min(21) as i32,
        };
        ZstdEncoder::new(Writer::new(), quality).expect("`ZstdEncoder::new` returned an error")
    }
}

pub(super) enum Encoder {
    #[cfg(feature = "brotli")]
    Brotli(Box<BrotliEncoder<Writer>>),
    #[cfg(feature = "deflate")]
    Deflate(ZlibEncoder<Writer>),
    #[cfg(feature = "gzip")]
    Gzip(GzEncoder<Writer>),
    #[cfg(feature = "zstd")]
    Zstd(ZstdEncoder<'static, Writer>),
}

impl Encoder {
    #[cfg(test)]
    #[allow(unused_variables)]
    pub(super) fn new(algo: CompressionAlgo, level: CompressionLevel) -> Self {
        Self::with_size_hint(algo, level, None)
    }

    #[allow(unused_variables)]
    pub(super) fn with_size_hint(
        algo: CompressionAlgo,
        level: CompressionLevel,
        size_hint: Option<u64>,
    ) -> Self {
        match algo {
            #[cfg(feature = "brotli")]
            CompressionAlgo::Brotli => Self::Brotli(Box::new(level.into_brotli(size_hint))),
            #[cfg(feature = "deflate")]
            CompressionAlgo::Deflate => Self::Deflate(level.into_deflate()),
            #[cfg(feature = "gzip")]
            CompressionAlgo::Gzip => Self::Gzip(level.into_gzip()),
            #[cfg(feature = "zstd")]
            CompressionAlgo::Zstd => Self::Zstd(level.into_zstd()),
        }
    }
    pub(super) fn take(&mut self) -> IoResult<Bytes> {
        match *self {
            #[cfg(feature = "brotli")]
            Self::Brotli(ref mut encoder) => {
                encoder.flush()?;
                Ok(encoder.get_mut().take())
            }
            #[cfg(feature = "deflate")]
            Self::Deflate(ref mut encoder) => {
                encoder.flush()?;
                Ok(encoder.get_mut().take())
            }
            #[cfg(feature = "gzip")]
            Self::Gzip(ref mut encoder) => {
                encoder.flush()?;
                Ok(encoder.get_mut().take())
            }
            #[cfg(feature = "zstd")]
            Self::Zstd(ref mut encoder) => {
                encoder.flush()?;
                Ok(encoder.get_mut().take())
            }
        }
    }

    pub(super) fn finish(self) -> IoResult<Bytes> {
        match self {
            #[cfg(feature = "brotli")]
            Self::Brotli(mut encoder) => match encoder.flush() {
                Ok(()) => Ok(encoder.into_inner().buf.freeze()),
                Err(err) => Err(err),
            },
            #[cfg(feature = "deflate")]
            Self::Deflate(encoder) => match encoder.finish() {
                Ok(writer) => Ok(writer.buf.freeze()),
                Err(err) => Err(err),
            },
            #[cfg(feature = "gzip")]
            Self::Gzip(encoder) => match encoder.finish() {
                Ok(writer) => Ok(writer.buf.freeze()),
                Err(err) => Err(err),
            },
            #[cfg(feature = "zstd")]
            Self::Zstd(encoder) => match encoder.finish() {
                Ok(writer) => Ok(writer.buf.freeze()),
                Err(err) => Err(err),
            },
        }
    }

    #[allow(unused_variables)]
    pub(super) fn write(&mut self, data: &[u8]) -> IoResult<()> {
        match *self {
            #[cfg(feature = "brotli")]
            Self::Brotli(ref mut encoder) => encoder.write_all(data),
            #[cfg(feature = "deflate")]
            Self::Deflate(ref mut encoder) => encoder.write_all(data),
            #[cfg(feature = "gzip")]
            Self::Gzip(ref mut encoder) => encoder.write_all(data),
            #[cfg(feature = "zstd")]
            Self::Zstd(ref mut encoder) => encoder.write_all(data),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[cfg(feature = "gzip")]
    #[test]
    fn test_gzip_encoder() {
        use flate2::read::GzDecoder;
        let mut encoder = Encoder::new(CompressionAlgo::Gzip, CompressionLevel::Default);
        encoder.write(b"hello").unwrap();
        let compressed = encoder.finish().unwrap();

        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut decompressed = String::new();
        decoder.read_to_string(&mut decompressed).unwrap();
        assert_eq!(decompressed, "hello");
    }

    #[cfg(feature = "brotli")]
    #[test]
    fn test_brotli_encoder() {
        use brotli::Decompressor;
        let mut encoder = Encoder::new(CompressionAlgo::Brotli, CompressionLevel::Default);
        encoder.write(b"hello").unwrap();
        let compressed = encoder.finish().unwrap();

        let mut decompressed = [0; 5];
        Decompressor::new(&compressed[..], 4096)
            .read_exact(&mut decompressed)
            .unwrap();
        assert_eq!(decompressed, *b"hello");
    }

    #[cfg(feature = "brotli")]
    #[test]
    fn test_brotli_encoder_finishes_multiblock_stream() {
        use brotli::Decompressor;
        // Larger-than-buffer input written in several chunks, so `finish` must
        // emit a complete (finalized) brotli stream. `read_to_end` fully decodes
        // it and fails if the terminating block is missing.
        let input: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut encoder = Encoder::new(CompressionAlgo::Brotli, CompressionLevel::Default);
        for chunk in input.chunks(7000) {
            encoder.write(chunk).unwrap();
        }
        let compressed = encoder.finish().unwrap();

        let mut decompressed = Vec::new();
        Decompressor::new(&compressed[..], 4096)
            .read_to_end(&mut decompressed)
            .expect("brotli stream should be a complete, decodable stream");
        assert_eq!(decompressed, input);
    }

    #[cfg(feature = "deflate")]
    #[test]
    fn test_deflate_encoder() {
        use flate2::read::ZlibDecoder;
        let mut encoder = Encoder::new(CompressionAlgo::Deflate, CompressionLevel::Default);
        encoder.write(b"hello").unwrap();
        let compressed = encoder.finish().unwrap();

        let mut decoder = ZlibDecoder::new(&compressed[..]);
        let mut decompressed = String::new();
        decoder.read_to_string(&mut decompressed).unwrap();
        assert_eq!(decompressed, "hello");
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn test_zstd_encoder() {
        use zstd::stream::read::Decoder as ZstdDecoder;
        let mut encoder = Encoder::new(CompressionAlgo::Zstd, CompressionLevel::Default);
        encoder.write(b"hello").unwrap();
        let compressed = encoder.finish().unwrap();

        let mut decoder = ZstdDecoder::new(&compressed[..]).unwrap();
        let mut decompressed = String::new();
        decoder.read_to_string(&mut decompressed).unwrap();
        assert_eq!(decompressed, "hello");
    }

    #[cfg(feature = "brotli")]
    #[test]
    fn default_level_compresses_better_than_fastest_uncompressed_mode() {
        let sample: Vec<u8> = "salvo web framework compression benchmark payload "
            .bytes()
            .cycle()
            .take(16 * 1024)
            .collect();
        let mut fastest = Encoder::new(CompressionAlgo::Brotli, CompressionLevel::Fastest);
        fastest.write(&sample).unwrap();
        let fastest_out = fastest.finish().unwrap();

        let mut default = Encoder::new(CompressionAlgo::Brotli, CompressionLevel::Default);
        default.write(&sample).unwrap();
        let default_out = default.finish().unwrap();

        assert!(default_out.len() < fastest_out.len());
    }

    #[cfg(feature = "brotli")]
    #[test]
    fn brotli_lgwin_clamps_to_known_payload_size() {
        use brotli::Decompressor;

        assert_eq!(brotli_lgwin_for_size(None), 22);
        assert_eq!(brotli_lgwin_for_size(Some(0)), 10);
        assert_eq!(brotli_lgwin_for_size(Some(512)), 10);
        assert_eq!(brotli_lgwin_for_size(Some(1008)), 10);
        assert_eq!(brotli_lgwin_for_size(Some(1009)), 11);
        assert_eq!(brotli_lgwin_for_size(Some(16 * 1024)), 15);
        assert_eq!(brotli_lgwin_for_size(Some(10 * 1024 * 1024)), 22);

        let payload = br#"{"status":"ok","items":[1,2,3,4,5],"message":"hello salvo"}"#;
        let mut encoder = Encoder::with_size_hint(
            CompressionAlgo::Brotli,
            CompressionLevel::Default,
            Some(payload.len() as u64),
        );
        encoder.write(payload).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut decoded = Vec::new();
        Decompressor::new(&compressed[..], 4096)
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, payload);
    }
}
