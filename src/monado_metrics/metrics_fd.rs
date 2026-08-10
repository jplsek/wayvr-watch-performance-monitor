use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::{fd::AsFd, unix::fs::MetadataExt, unix::net::UnixStream},
    path::PathBuf,
};

use crate::monado_metrics::proto;
use anyhow::Context;
use prost::Message;

pub struct MonadoMetricsFd {
    source: MetricsSource,
    decoder: RecordDecoder,
}

const READ_BUFFER_SIZE: usize = 4096;
const MAX_RECORD_SIZE: usize = 1024 * 1024;
const METRICS_FILE_ENV: &str = "XRT_METRICS_FILE";

enum MetricsSource {
    Socket {
        reader: UnixStream,
        #[allow(dead_code)]
        writer: UnixStream,
    },
    File {
        reader: File,
        path: PathBuf,
    },
}

impl MonadoMetricsFd {
    pub fn new(monado: &mut libmonado::Monado) -> anyhow::Result<Self> {
        let (stream_reader, stream_writer) = std::os::unix::net::UnixStream::pair()?;
        stream_writer.set_nonblocking(true)?;
        stream_reader.set_nonblocking(true)?;

        let source = match monado.push_metrics_fd(stream_writer.as_fd(), true) {
            Ok(()) => MetricsSource::Socket {
                reader: stream_reader,
                writer: stream_writer,
            },
            Err(libmonado::MndResult::ErrorInvalidVersion) => {
                let path = std::env::var_os(METRICS_FILE_ENV)
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "this Monado libmonado does not support live metrics; \
                             configure {METRICS_FILE_ENV} for the Monado service"
                        )
                    })?;
                let file = File::open(&path).with_context(|| {
                    format!("could not open Monado metrics file {}", path.display())
                })?;
                log::info!(
                    "Monado live metrics API unavailable; reading {}",
                    path.display()
                );
                MetricsSource::File { reader: file, path }
            }
            Err(error) => return Err(error.into()),
        };

        Ok(Self {
            source,
            decoder: RecordDecoder::default(),
        })
    }

    // called every frame
    pub fn update(&mut self) -> io::Result<Vec<proto::Record>> {
        if self.source.refresh_file()? {
            self.decoder = RecordDecoder::default();
        }

        let mut read_buffer = [0; READ_BUFFER_SIZE];
        let mut records = Vec::new();

        loop {
            match self.source.read(&mut read_buffer) {
                Ok(0) if self.source.eof_is_terminal() => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Monado metrics stream closed",
                    ));
                }
                // A regular metrics file remains open and grows as Monado
                // produces records, so reaching its current end is temporary.
                Ok(0) => break,
                Ok(byte_count) => {
                    self.decoder.push(&read_buffer[..byte_count])?;
                    records.extend(self.decoder.drain_records()?);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }

        Ok(records)
    }
}

impl MetricsSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Socket { reader, .. } => reader.read(buffer),
            Self::File { reader, .. } => reader.read(buffer),
        }
    }

    fn refresh_file(&mut self) -> io::Result<bool> {
        let Self::File { reader, path } = self else {
            return Ok(false);
        };

        let open_metadata = reader.metadata()?;
        let path_metadata = match fs::metadata(path.as_path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };

        if open_metadata.dev() != path_metadata.dev() || open_metadata.ino() != path_metadata.ino()
        {
            *reader = File::open(path.as_path())?;
            log::info!(
                "Monado metrics file was replaced; reopened {}",
                path.display()
            );
            return Ok(true);
        }

        let position = reader.stream_position()?;
        if position > open_metadata.len() {
            reader.seek(SeekFrom::Start(0))?;
            log::info!(
                "Monado metrics file was truncated; rewound {}",
                path.display()
            );
            return Ok(true);
        }

        Ok(false)
    }

    const fn eof_is_terminal(&self) -> bool {
        matches!(self, Self::Socket { .. })
    }
}

#[derive(Default)]
struct RecordDecoder {
    buffer: Vec<u8>,
}

impl RecordDecoder {
    fn push(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() > MAX_RECORD_SIZE + 10 {
            let within_limit = decode_varint(&self.buffer)?
                .is_some_and(|(record_size, _)| record_size <= MAX_RECORD_SIZE);
            if !within_limit {
                return Err(invalid_data("Monado metrics record is too large"));
            }
        }
        Ok(())
    }

    fn drain_records(&mut self) -> io::Result<Vec<proto::Record>> {
        let mut records = Vec::new();

        while let Some((record_size, prefix_size)) = decode_varint(&self.buffer)? {
            if record_size > MAX_RECORD_SIZE {
                return Err(invalid_data("Monado metrics record is too large"));
            }
            let framed_size = prefix_size
                .checked_add(record_size)
                .ok_or_else(|| invalid_data("Monado metrics record length overflow"))?;
            if self.buffer.len() < framed_size {
                break;
            }

            let record = proto::Record::decode(&self.buffer[prefix_size..framed_size])
                .map_err(|error| invalid_data(format!("Monado metrics decode error: {error}")))?;
            self.buffer.drain(..framed_size);
            records.push(record);
        }

        Ok(records)
    }
}

fn decode_varint(bytes: &[u8]) -> io::Result<Option<(usize, usize)>> {
    let mut value = 0u64;

    for (index, byte) in bytes.iter().copied().take(10).enumerate() {
        if index == 9 && byte > 1 {
            return Err(invalid_data("invalid Monado metrics length prefix"));
        }
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            let value = usize::try_from(value)
                .map_err(|_| invalid_data("Monado metrics record length overflow"))?;
            return Ok(Some((value, index + 1)));
        }
    }

    if bytes.len() >= 10 {
        Err(invalid_data("invalid Monado metrics length prefix"))
    } else {
        Ok(None)
    }
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monado_metrics::proto::record;
    use std::{
        io::Write,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

    fn encode(record: &proto::Record) -> Vec<u8> {
        let mut bytes = Vec::new();
        record.encode_length_delimited(&mut bytes).unwrap();
        bytes
    }

    fn temp_file_path() -> PathBuf {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "wayvr-monitor-metrics-{}-{sequence}.pb",
            std::process::id()
        ))
    }

    #[test]
    fn decodes_split_and_coalesced_records() {
        let first = proto::Record {
            record: Some(record::Record::SessionFrame(proto::SessionFrame {
                session_id: 11,
                frame_id: 22,
                ..Default::default()
            })),
        };
        let second = proto::Record {
            record: Some(record::Record::Used(proto::Used {
                session_id: 11,
                session_frame_id: 22,
                ..Default::default()
            })),
        };
        let first_bytes = encode(&first);
        let second_bytes = encode(&second);
        let split = first_bytes.len() / 2;
        let mut decoder = RecordDecoder::default();

        decoder.push(&first_bytes[..split]).unwrap();
        assert!(decoder.drain_records().unwrap().is_empty());

        decoder.push(&first_bytes[split..]).unwrap();
        decoder.push(&second_bytes).unwrap();
        let records = decoder.drain_records().unwrap();

        assert_eq!(records, vec![first, second]);
        assert!(decoder.buffer.is_empty());
    }

    #[test]
    fn follows_truncated_and_replaced_metrics_file() {
        let path = temp_file_path();
        let record = |session_id| proto::Record {
            record: Some(record::Record::SessionFrame(proto::SessionFrame {
                session_id,
                ..Default::default()
            })),
        };

        let mut initial_records = encode(&record(1));
        initial_records.extend(encode(&record(10)));
        fs::write(&path, initial_records).unwrap();
        let mut metrics = MonadoMetricsFd {
            source: MetricsSource::File {
                reader: File::open(&path).unwrap(),
                path: path.clone(),
            },
            decoder: RecordDecoder::default(),
        };
        assert_eq!(metrics.update().unwrap(), vec![record(1), record(10)]);

        let mut replacement = File::options()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        replacement.write_all(&encode(&record(2))).unwrap();
        replacement.sync_all().unwrap();
        assert_eq!(metrics.update().unwrap(), vec![record(2)]);

        fs::remove_file(&path).unwrap();
        fs::write(&path, encode(&record(3))).unwrap();
        assert_eq!(metrics.update().unwrap(), vec![record(3)]);
        fs::remove_file(path).unwrap();
    }
}
