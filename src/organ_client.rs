//! Synchronous CLI adapter for Drive's existing `organ/1` media receiver.
//!
//! No custody key is borrowed implicitly, and no identity is invented: the
//! sender runs only as a provisioned dedicated key named by `DRIVE_KEY`, a
//! typed ML-DSA-44 key file whose handle is the sender's endpoint id. Without
//! one, or with an Ed25519 key, legacy or typed, the output is refused before
//! anything binds. Endpoint ids are key handles that no
//! address lookup names, so Drive is reached at the direct address given
//! with its id (`<id>@<ip:port>`). This adapter is not used by MCP.

mod audio;

use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use framed_stream::{EndStatus, FramedWriter, TEXT_PLAIN, UNIT_BYTES};
use iroh_base::{EndpointAddr, EndpointId};

use crate::out::Part;

const ALPN: &[u8] = b"organ/1";
const IO_DEADLINE: Duration = Duration::from_secs(15);

pub(crate) struct DriveOutput {
    writer: FramedWriter<Stream>,
}

impl DriveOutput {
    pub(crate) fn open(address: &str, key: Option<&Path>, label: &str) -> Result<Self> {
        let (identity, direct) = match address.split_once('@') {
            Some((identity, direct)) => (identity, Some(direct)),
            None => (address, None),
        };
        let identity: EndpointId = identity.parse().context("parse Drive endpoint id")?;
        let Some(direct) = direct else {
            anyhow::bail!(
                "Drive endpoint {address} has no direct address: endpoint ids are key handles \
                 that no address lookup resolves, so give it as <id>@<ip:port>"
            );
        };
        let address = EndpointAddr::from(identity)
            .with_ip_addr(direct.parse().context("parse Drive direct address")?);
        let Some(key) = key else {
            anyhow::bail!(
                "Drive output needs DRIVE_KEY, a provisioned typed ML-DSA-44 sender key: \
                 nothing was bound and no identity was chosen. Provision one with `{} --key \
                 <KEY PATH> <PILE>` and name it in DRIVE_KEY",
                triblespace_net::identity::TYPED_KEY_INIT
            );
        };
        let identity = triblespace_net::identity::load_endpoint_identity(key)?;
        Self::connect(address, identity, label)
    }

    fn connect(
        address: EndpointAddr,
        identity: iroh::MlDsa44SecretKey,
        label: &str,
    ) -> Result<Self> {
        anyhow::ensure!(
            label.len() + 7 <= 256 && !label.contains(['\r', '\n']),
            "invalid faculty label"
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("faculty-output")
            .build()?;
        let (endpoint, send) = runtime.block_on(async {
            // No address lookup: pkarr names endpoints by raw Ed25519 key,
            // and endpoint ids are key handles.
            let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .identity(identity)
                .bind()
                .await?;
            let send = tokio::time::timeout(IO_DEADLINE, async {
                let connection = endpoint.connect(address, ALPN).await?;
                let mut send = connection.open_uni().await?;
                send.write_all(format!("sense {label}\n").as_bytes())
                    .await?;
                Ok::<_, anyhow::Error>((connection, send))
            })
            .await
            .context("Drive connection timed out")?;
            match send {
                Ok((connection, send)) => Ok((endpoint, (connection, send))),
                Err(error) => {
                    endpoint.close().await;
                    Err(error)
                }
            }
        })?;
        let (connection, send) = send;
        let stream = Stream {
            runtime: Some(runtime),
            endpoint,
            connection,
            send,
        };
        Ok(Self {
            writer: FramedWriter::open(stream, TEXT_PLAIN, UNIT_BYTES)?,
        })
    }

    pub(crate) fn emit(&mut self, part: Part) -> Result<()> {
        write_part(&mut self.writer, part)
    }

    pub(crate) fn finish(self, error: Option<&anyhow::Error>) -> Result<()> {
        let status = match error {
            None => EndStatus::Complete,
            Some(error) => EndStatus::Aborted(format!("{error:#}").chars().take(1024).collect()),
        };
        self.writer.finish(status)?.finish()
    }
}

fn write_part<W: Write>(writer: &mut FramedWriter<W>, part: Part) -> Result<()> {
    match part {
        Part::Text { text } => writer.record_as(TEXT_PLAIN, text.as_bytes(), text.len() as u64),
        Part::Image { bytes, mime_type } => {
            writer.record_as(&mime_type, bytes.as_ref(), bytes.len() as u64)
        }
        Part::Audio { bytes, mime_type } => {
            let (bytes, mime_type) = audio::prepare(bytes, &mime_type)?;
            writer.record_as(&mime_type, bytes.as_ref(), bytes.len() as u64)
        }
        Part::Blob { .. } => anyhow::bail!("binary exports are not sensory input"),
        // Perceived as text, labelled and on its own line, so it is never
        // mistaken for part of the answer it accompanies.
        Part::Note { text } => {
            let line = format!("{}\n", crate::out::labelled_note(&text));
            writer.record_as(TEXT_PLAIN, line.as_bytes(), line.len() as u64)
        }
    }
}

struct Stream {
    runtime: Option<tokio::runtime::Runtime>,
    endpoint: iroh::Endpoint,
    connection: iroh::endpoint::Connection,
    send: iroh::endpoint::SendStream,
}

impl Stream {
    fn finish(mut self) -> Result<()> {
        self.runtime
            .as_ref()
            .expect("live output runtime")
            .block_on(async {
                self.send.finish().context("finish Drive stream")?;
                let stopped = tokio::time::timeout(IO_DEADLINE, self.send.stopped())
                    .await
                    .context("Drive delivery timed out")??;
                anyhow::ensure!(
                    stopped.is_none(),
                    "Drive stopped its input stream: {stopped:?}"
                );
                Ok(())
            })
    }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.runtime
            .as_ref()
            .expect("live output runtime")
            .block_on(async {
                tokio::time::timeout(IO_DEADLINE, self.send.write_all(bytes))
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Drive output timed out"))?
                    .map_err(io::Error::other)?;
                Ok(bytes.len())
            })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            self.connection.close(0u32.into(), b"faculty output ended");
            runtime.block_on(self.endpoint.close());
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use framed_stream::{Frame, FramedReader};

    use super::*;
    use triblespace::core::signing_key_file;

    #[test]
    fn mixed_parts_roundtrip_through_existing_drive_framing() {
        let mut writer = FramedWriter::open(Vec::new(), TEXT_PLAIN, UNIT_BYTES).unwrap();
        write_part(
            &mut writer,
            Part::Text {
                text: "hello\n".into(),
            },
        )
        .unwrap();
        write_part(
            &mut writer,
            Part::Image {
                bytes: vec![1_u8, 2, 3].into(),
                mime_type: "image/png".into(),
            },
        )
        .unwrap();
        write_part(
            &mut writer,
            Part::Audio {
                bytes: vec![4_u8, 5].into(),
                mime_type: "audio/L16;rate=24000;channels=1".into(),
            },
        )
        .unwrap();
        write_part(
            &mut writer,
            Part::Note {
                text: "omits one source".into(),
            },
        )
        .unwrap();
        let bytes = writer.finish(EndStatus::Complete).unwrap();
        let mut reader = FramedReader::open(bytes.as_slice()).unwrap();
        let mut types = Vec::new();
        let mut payloads = Vec::new();
        loop {
            match reader.next_frame().unwrap() {
                Frame::Record(record) => {
                    types.push(record.content_type().to_owned());
                    payloads.push(record.payload);
                }
                Frame::End(status) => {
                    assert_eq!(status, EndStatus::Complete);
                    break;
                }
                Frame::Gap(_) => panic!("unexpected gap"),
            }
        }
        assert_eq!(
            types,
            [
                TEXT_PLAIN,
                "image/png",
                "audio/L16;rate=24000;channels=1",
                TEXT_PLAIN
            ]
        );
        assert_eq!(
            payloads,
            [
                b"hello\n".to_vec(),
                vec![1, 2, 3],
                vec![4, 5],
                b"note: omits one source\n".to_vec()
            ]
        );
    }

    #[test]
    fn explicit_exports_are_rejected_without_becoming_sense_records() {
        let mut writer = FramedWriter::open(Vec::new(), TEXT_PLAIN, UNIT_BYTES).unwrap();
        let error = write_part(
            &mut writer,
            Part::Blob {
                bytes: vec![0_u8, 255].into(),
                mime_type: "image/png".into(),
                uri: "files:original".into(),
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("not sensory input"));
        assert_eq!(writer.index(), 0);
        assert_eq!(writer.offset(), 0);
        let bytes = writer.finish(EndStatus::Complete).unwrap();
        let mut reader = FramedReader::open(bytes.as_slice()).unwrap();
        assert_eq!(
            reader.next_frame().unwrap(),
            Frame::End(EndStatus::Complete)
        );
    }

    #[test]
    fn native_sender_delivers_the_complete_stream_over_real_iroh() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let endpoint = runtime.block_on(async {
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .alpns(vec![ALPN.to_vec()])
                .bind_addr("127.0.0.1:0")
                .unwrap()
                .bind()
                .await
                .unwrap()
        });
        let address = EndpointAddr::from(endpoint.id()).with_ip_addr(
            endpoint
                .bound_sockets()
                .into_iter()
                .find(|address| address.is_ipv4())
                .unwrap(),
        );
        let receiver = endpoint.clone();
        let received = runtime.spawn(async move {
            tokio::time::timeout(IO_DEADLINE, async {
                let connection = receiver.accept().await.unwrap().await.unwrap();
                let mut stream = connection.accept_uni().await.unwrap();
                stream.read_to_end(64 * 1024).await.unwrap()
            })
            .await
            .unwrap()
        });
        let directory = tempfile::tempdir().unwrap();
        let key = directory.path().join("sender.key");
        signing_key_file::init_typed(&key, triblespace::core::signing::SCHEME_ML_DSA_44).unwrap();
        let identity = triblespace_net::identity::load_endpoint_identity(&key).unwrap();
        let mut output = DriveOutput::connect(address, identity, "atlas").unwrap();
        output
            .emit(Part::Text {
                text: "first\n".into(),
            })
            .unwrap();
        output
            .emit(Part::Image {
                bytes: vec![0_u8, 1, 2].into(),
                mime_type: "image/png".into(),
            })
            .unwrap();
        output.finish(None).unwrap();
        let bytes = runtime.block_on(received).unwrap();
        let body = bytes
            .strip_prefix(b"sense atlas\n")
            .expect("native organ hello");
        let mut reader = FramedReader::open(body).unwrap();
        let Frame::Record(text) = reader.next_frame().unwrap() else {
            panic!("missing text")
        };
        assert_eq!(text.payload, b"first\n");
        let Frame::Record(image) = reader.next_frame().unwrap() else {
            panic!("missing image")
        };
        assert_eq!(image.content_type(), "image/png");
        assert_eq!(image.payload, [0, 1, 2]);
        assert_eq!(
            reader.next_frame().unwrap(),
            Frame::End(EndStatus::Complete)
        );
        runtime.block_on(endpoint.close());
    }

    /// An id no lookup can resolve, with a port nothing listens on: tests that
    /// must fail before any connection never reach it.
    const UNREACHED: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    /// A receiver on the loopback interface, and the id@address a sender
    /// reaches it at, answering the endpoint id of the one sender it accepts.
    fn receiver(
        runtime: &tokio::runtime::Runtime,
    ) -> (iroh::Endpoint, String, tokio::task::JoinHandle<EndpointId>) {
        let endpoint = runtime.block_on(async {
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .alpns(vec![ALPN.to_vec()])
                .bind_addr("127.0.0.1:0")
                .unwrap()
                .bind()
                .await
                .unwrap()
        });
        let direct = endpoint
            .bound_sockets()
            .into_iter()
            .find(|address| address.is_ipv4())
            .unwrap();
        let address = format!("{}@{direct}", endpoint.id());
        let receiver = endpoint.clone();
        let sender = runtime.spawn(async move {
            tokio::time::timeout(IO_DEADLINE, async {
                let connection = receiver.accept().await.unwrap().await.unwrap();
                let sender = connection.remote_id();
                let mut stream = connection.accept_uni().await.unwrap();
                stream.read_to_end(64 * 1024).await.unwrap();
                sender
            })
            .await
            .unwrap()
        });
        (endpoint, address, sender)
    }

    /// A dedicated sender key is a typed ML-DSA-44 key, and the sender is
    /// that key on the wire: the receiver sees the key's handle as its id.
    #[test]
    fn a_typed_drive_key_is_the_sender_on_the_wire() {
        use triblespace::core::signing::SCHEME_ML_DSA_44;
        let directory = tempfile::tempdir().unwrap();
        let key = directory.path().join("sender.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44).unwrap();
        let expected = triblespace_net::identity::load_endpoint_identity(&key)
            .unwrap()
            .endpoint_id();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (endpoint, address, sender) = receiver(&runtime);
        let output = DriveOutput::open(&address, Some(&key), "atlas").unwrap();
        output.finish(None).unwrap();
        assert_eq!(runtime.block_on(sender).unwrap(), expected);
        runtime.block_on(endpoint.close());
    }

    /// An untyped legacy key, or a typed Ed25519 one, is no /38 sender
    /// identity: it is refused with the transport's own diagnostic before
    /// anything binds, and the key file is left as it was.
    #[test]
    fn an_ed25519_drive_key_is_refused_before_anything_binds() {
        use triblespace::core::signing::SCHEME_ED25519;
        let directory = tempfile::tempdir().unwrap();
        let legacy = directory.path().join("legacy.key");
        signing_key_file::init(&legacy).unwrap();
        let typed = directory.path().join("typed-ed25519.key");
        signing_key_file::init_typed(&typed, SCHEME_ED25519).unwrap();
        for (key, what) in [
            (&legacy, "an untyped legacy Ed25519 key"),
            (&typed, "a typed Ed25519 key"),
        ] {
            let before = std::fs::read(key).unwrap();
            let started = std::time::Instant::now();
            let error = DriveOutput::open(&format!("{UNREACHED}@127.0.0.1:9"), Some(key), "atlas")
                .err()
                .expect("an Ed25519 sender key is refused");
            let text = format!("{error:#}");
            assert!(text.contains(what), "{text}");
            assert!(text.contains("nothing was bound"), "{text}");
            assert!(
                text.contains(triblespace_net::identity::TYPED_KEY_INIT),
                "{text}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "refused before any connection attempt"
            );
            assert_eq!(std::fs::read(key).unwrap(), before);
        }
    }

    /// A /38 sender runs only as a provisioned typed ML-DSA-44 key: without
    /// `DRIVE_KEY` nothing binds, no random identity is chosen, and the
    /// refusal names the variable and the command that provisions the key.
    #[test]
    fn a_drive_output_without_a_key_is_refused_before_anything_binds() {
        let started = std::time::Instant::now();
        let error = DriveOutput::open(&format!("{UNREACHED}@127.0.0.1:9"), None, "atlas")
            .err()
            .expect("a keyless sender is refused");
        let text = format!("{error:#}");
        assert!(text.contains("DRIVE_KEY"), "{text}");
        assert!(text.contains("nothing was bound"), "{text}");
        assert!(
            text.contains(triblespace_net::identity::TYPED_KEY_INIT),
            "{text}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "refused before any connection attempt: {text}"
        );
    }

    /// Endpoint ids are key handles that no address lookup resolves, so a
    /// bare id is refused at once rather than dialled into a timeout.
    #[test]
    fn a_drive_endpoint_without_a_direct_address_is_refused_at_once() {
        let started = std::time::Instant::now();
        let error = DriveOutput::open(UNREACHED, None, "atlas")
            .err()
            .expect("a bare id is refused");
        let text = format!("{error:#}");
        assert!(text.contains("<id>@<ip:port>"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(5), "{text}");
    }
}
