use flate2::{read::MultiGzDecoder, write::GzEncoder};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::Path,
};
use zstd::stream::{read::Decoder, write::Encoder};

#[derive(Clone, Copy)]
pub enum Compression {
    Plain,
    Gzip,
    Zstd,
}

impl Compression {
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Gzip => ".gz",
            Self::Zstd => ".zst",
        }
    }

    pub fn writer<W: Write>(self, out: W) -> io::Result<BufWriter<Stream<W>>> {
        Ok(BufWriter::new(match self {
            Self::Plain => Stream::Plain(out),
            Self::Gzip => Stream::Gzip(GzEncoder::new(out, flate2::Compression::default())),
            Self::Zstd => {
                let mut encoder = Encoder::new(out, 0)?;
                encoder.include_checksum(true)?;
                Stream::Zstd(encoder)
            }
        }))
    }
}

pub enum Stream<W: Write> {
    Plain(W),
    Gzip(GzEncoder<W>),
    Zstd(Encoder<'static, W>),
}

impl<W: Write> Stream<W> {
    fn sink(&mut self) -> &mut dyn Write {
        match self {
            Self::Plain(w) => w,
            Self::Gzip(w) => w,
            Self::Zstd(w) => w,
        }
    }

    // Drain buffered SQL first, then write the frame trailer before syncing.
    pub fn finish(out: BufWriter<Self>) -> io::Result<W> {
        let mut dest = match out.into_inner().map_err(|e| e.into_error())? {
            Self::Plain(w) => w,
            Self::Gzip(w) => w.finish()?,
            Self::Zstd(w) => w.finish()?,
        };
        dest.flush()?;
        Ok(dest)
    }
}

impl<W: Write> Write for Stream<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.sink().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.sink().flush()
    }
}

pub fn input(path: &Path) -> io::Result<Box<dyn Read>> {
    decode(path, File::open(path)?)
}

// Allow callers to hash the stored bytes underneath the same decoder.
pub fn decode<'a>(path: &Path, source: impl Read + 'a) -> io::Result<Box<dyn Read + 'a>> {
    let mut file = BufReader::new(source);
    Ok(match path.extension().and_then(|s| s.to_str()) {
        Some("gz") => Box::new(MultiGzDecoder::new(file)),
        Some("zst") => {
            let mut decoder = Decoder::with_buffer(file)?;
            decoder.window_log_max(27)?;
            Box::new(decoder)
        }
        _ => {
            // A stripped extension must not send a compressed frame as raw SQL.
            if matches!(
                file.fill_buf()?,
                [0x1f, 0x8b, ..]
                    | [0x28, 0xb5, 0x2f, 0xfd, ..]
                    | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..]
            ) {
                return Err(io::Error::other("compressed content in plain SQL file"));
            }
            Box::new(file)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Limited(usize);
    impl Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let n = self.0.min(bytes.len());
            self.0 -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn final_byte_failure_propagates() {
        for mode in [Compression::Plain, Compression::Gzip, Compression::Zstd] {
            let mut out = mode.writer(Vec::new()).unwrap();
            out.write_all(b"SELECT 1;").unwrap();
            let size = Stream::finish(out).unwrap().len();
            let mut out = mode.writer(Limited(size - 1)).unwrap();
            out.write_all(b"SELECT 1;").unwrap();
            assert!(Stream::finish(out).is_err());
        }
    }
}
