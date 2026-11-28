//! Verification for the one supported Kokoro release archive. Archive paths
//! are inspected, never passed to the platform or extracted by the tar crate.

use std::io::{self, Read, Write};

use agent_core::inference::{Cancellation, ErrorCode, InferenceError, Result};
use bzip2::read::BzDecoder;
use sha2::{Digest, Sha256};

const PREFIX: &str = "kokoro-int8-multi-lang-v1_1";
const INVENTORY: &str = "035431ef9d70acdb9c13d02771cd7420da364247809b7d3877cc69d9ab0db1d8";
const MAX_DECODED_BYTES: u64 = 240 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;

/// Runtime order matches the worker's descriptor arguments.
pub const KOKORO_FILES: &[(&str, u64, &str)] = &[
    (
        "model.int8.onnx",
        114_203_914,
        "05d793700b0b507f760c183c0e39bdd6a97b43d32fdc7bf7b54a5179f1b11222",
    ),
    (
        "voices.bin",
        53_790_720,
        "e64a5a581d8c2a350d848f51c3121657cd83aa07ed6109172177345874a7244c",
    ),
    (
        "tokens.txt",
        1_111,
        "931ab2df2400cd65d580a22402024c2347ced8ae9ea300e545144b1aacc48e14",
    ),
    (
        "lexicon-us-en.txt",
        5_956_885,
        "7daaab53a181be9885b853a8582bf1838186317e5dadacbcef9c426d6fa0da14",
    ),
];

fn invalid() -> InferenceError {
    InferenceError::new(
        ErrorCode::InvalidModel,
        "The Kokoro archive failed verification.",
    )
}

fn check(cancel: &Cancellation) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(InferenceError::new(
            ErrorCode::Cancelled,
            "Speech setup was cancelled.",
        ));
    }
    Ok(())
}

pub fn verify<W: Write>(
    compressed: impl Read,
    cancel: &Cancellation,
    mut output: impl FnMut(usize) -> io::Result<W>,
) -> Result<()> {
    let mut archive = tar::Archive::new(BzDecoder::new(compressed).take(MAX_DECODED_BYTES));
    let entries = archive.entries().map_err(|_| invalid())?.raw(true);
    let mut inventory = Sha256::new();
    let mut present = [false; KOKORO_FILES.len()];
    let mut buffer = [0; 64 * 1024];
    for (index, entry) in entries.enumerate() {
        check(cancel)?;
        if index >= MAX_ENTRIES {
            return Err(invalid());
        }
        let mut entry = entry.map_err(|_| invalid())?;
        let size = entry.size();
        let kind = match entry.header().entry_type() {
            tar::EntryType::Directory if size == 0 => 'd',
            tar::EntryType::Regular => 'f',
            _ => return Err(invalid()),
        };
        let path = entry.path_bytes();
        let path = std::str::from_utf8(&path)
            .map_err(|_| invalid())?
            .trim_end_matches('/');
        if path.len() > 192
            || path.split('/').any(|part| {
                matches!(part, "" | "." | "..")
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.! ".contains(&b))
            })
        {
            return Err(invalid());
        }
        inventory.update(format!("{kind}\t{size}\t{path}\n"));
        let Some(name) = path
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            if path == PREFIX && kind == 'd' {
                continue;
            }
            return Err(invalid());
        };
        let Some((index, &(_, expected_size, expected_hash))) = KOKORO_FILES
            .iter()
            .enumerate()
            .find(|(_, (file, ..))| *file == name)
        else {
            // Included in the exact inventory but kept out of the runtime.
            // In particular, neither eSpeak data nor bundled scripts are used.
            continue;
        };
        if kind != 'f' || size != expected_size || present[index] {
            return Err(invalid());
        }
        let mut writer = output(index).map_err(|_| {
            InferenceError::new(ErrorCode::Storage, "Could not prepare Kokoro model data.")
        })?;
        let mut hash = Sha256::new();
        let mut bytes = 0;
        loop {
            check(cancel)?;
            let count = entry.read(&mut buffer).map_err(|_| invalid())?;
            if count == 0 {
                break;
            }
            bytes += count as u64;
            hash.update(&buffer[..count]);
            writer.write_all(&buffer[..count]).map_err(|_| {
                InferenceError::new(ErrorCode::Storage, "Could not prepare Kokoro model data.")
            })?;
        }
        if bytes != expected_size || format!("{:x}", hash.finalize()) != expected_hash {
            return Err(invalid());
        }
        present[index] = true;
    }
    if !present.into_iter().all(|file| file) || format!("{:x}", inventory.finalize()) != INVENTORY {
        return Err(invalid());
    }
    check(cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_rejects_links_before_opening_an_output() {
        let encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        let mut tar = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_mode(0o600);
        header.set_size(0);
        tar.append_link(&mut header, format!("{PREFIX}/voices.bin"), "../../unsafe")
            .unwrap();
        let compressed = tar.into_inner().unwrap().finish().unwrap();
        assert!(
            verify(
                compressed.as_slice(),
                &Cancellation::default(),
                |_| -> io::Result<io::Sink> {
                    panic!("an unsafe entry must never be materialized")
                }
            )
            .is_err()
        );
    }
}
