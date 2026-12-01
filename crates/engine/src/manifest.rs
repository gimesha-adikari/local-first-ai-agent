//! The curated, hash-pinned catalog for local model downloads and imports.
//! A file is "verified" only when its size and full SHA-256 match an entry;
//! any other file stays an unverified user import.

use agent_core::capability::{
    AGENT_DECISION, CapabilityId, EMBED, GENERATE, SCREEN_VISION, SYNTHESIZE, TRANSCRIBE,
};
use serde::Serialize;

pub const MANIFEST_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    /// Stable identity recorded with a verified import.
    pub key: &'static str,
    pub name: &'static str,
    pub file_name: &'static str,
    pub purpose: Purpose,
    pub description: &'static str,
    pub runtime: &'static str,
    pub format: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    /// Where the exact file was published.
    pub source: &'static str,
    pub revision: &'static str,
    pub license_url: &'static str,
    pub license: &'static str,
    pub capabilities: &'static [CapabilityId],
    pub thinking: bool,
    /// Languages the publisher documents, or empty when unspecified.
    pub languages: &'static [&'static str],
    pub language_note: Option<&'static str>,
    pub trained_context: u32,
    /// A second pinned file the model cannot run without. The catalog shows
    /// both as one item.
    pub companion: Option<&'static Artifact>,
}

impl Artifact {
    /// Every file of this catalog item, the model first.
    pub fn parts(&'static self) -> impl Iterator<Item = &'static Artifact> {
        std::iter::once(self).chain(self.companion)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Everyday,
    Advanced,
    Knowledge,
    Speech,
    Vision,
}

/// LFM2.5-1.2B-Instruct Q4_K_M. Formerly bundled with the Debian package.
pub const LFM25: Artifact = Artifact {
    key: "lfm2.5-1.2b-instruct-q4_k_m",
    name: "LFM2.5 1.2B Instruct (Q4_K_M)",
    file_name: "LFM2.5-1.2B-Instruct-Q4_K_M.gguf",
    purpose: Purpose::Everyday,
    description: "A small, fast assistant for everyday Chat on your computer.",
    runtime: "llama.cpp (CPU)",
    format: "gguf",
    bytes: 730_895_168,
    sha256: "b1b3de114215d9507409a662a501a631095a479a419584e8a2ded6304b19b4f5",
    source: "huggingface.co/LiquidAI/LFM2.5-1.2B-Instruct-GGUF",
    revision: "8ed288026e23958ad9dfa92d53ed773a8eee7125",
    license_url: "https://huggingface.co/LiquidAI/LFM2.5-1.2B-Instruct-GGUF/blob/8ed288026e23958ad9dfa92d53ed773a8eee7125/LICENSE",
    license: "LFM Open License v1.0",
    capabilities: &[GENERATE],
    thinking: false,
    languages: &["en", "ar", "zh", "fr", "de", "ja", "ko", "es"],
    language_note: None,
    trained_context: 128_000,
    companion: None,
};

/// Exact Unsloth quantization previously exercised by the local runtime.
pub const QWEN35: Artifact = Artifact {
    key: "qwen3.5-4b-ud-q4_k_xl",
    name: "Qwen3.5 4B (UD-Q4_K_XL)",
    file_name: "Qwen3.5-4B-UD-Q4_K_XL.gguf",
    purpose: Purpose::Advanced,
    description: "Text Chat, Thinking and supported Agent tasks. Needs more memory and CPU time.",
    runtime: "llama.cpp (CPU)",
    format: "gguf",
    bytes: 2_912_109_728,
    sha256: "b252c5610a42ca82d20fe2a12813e9d069eed89292907e26c783eeb0bc961bc7",
    source: "huggingface.co/unsloth/Qwen3.5-4B-GGUF",
    revision: "6727efff692673b7a2ebb4c6ba830ce4f5fb1309",
    license_url: "https://huggingface.co/Qwen/Qwen3.5-4B/blob/851bf6e806efd8d0a36b00ddf55e13ccb7b8cd0a/LICENSE",
    license: "Apache-2.0",
    capabilities: &[GENERATE, AGENT_DECISION],
    thinking: true,
    languages: &[],
    language_note: Some("The publisher reports support for 201 languages and dialects."),
    trained_context: 262_144,
    companion: None,
};

/// BGE small English v1.5, F16 GGUF conversion. The pinned embedding model.
pub const BGE_SMALL_EN: Artifact = Artifact {
    key: "bge-small-en-v1.5-f16",
    name: "BGE small English v1.5 (F16)",
    file_name: "bge-small-en-v1.5-f16.gguf",
    purpose: Purpose::Knowledge,
    description: "Find related passages in English documents with semantic or hybrid search.",
    runtime: "llama.cpp (CPU)",
    format: "gguf",
    bytes: 67_308_128,
    sha256: agent_core::semantic::BGE_SHA256,
    source: "huggingface.co/CompendiumLabs/bge-small-en-v1.5-gguf",
    revision: "d32f8c040ea3b516330eeb75b72bcc2d3a780ab7",
    license_url: "https://huggingface.co/BAAI/bge-small-en-v1.5/blob/5c38ec7c405ec4b44b94cc5a9bb96e735b38267a/README.md",
    license: "MIT",
    capabilities: &[EMBED],
    thinking: false,
    languages: &["en"],
    language_note: None,
    trained_context: agent_core::semantic::CONTEXT_TOKENS as u32,
    companion: None,
};

/// Unquantized multilingual Whisper Base, published by whisper.cpp.
pub const WHISPER_BASE: Artifact = Artifact {
    key: "whisper-base-multilingual",
    name: "Whisper Base Multilingual",
    file_name: "ggml-base.bin",
    purpose: Purpose::Speech,
    description: "Transcribe microphone recordings locally for Chat voice input.",
    runtime: "whisper.cpp (CPU)",
    format: "whisper-ggml",
    bytes: 147_951_465,
    sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
    source: "huggingface.co/ggerganov/whisper.cpp",
    revision: "5359861c739e955e79d9a303bcbc70fb988958b1",
    license_url: "https://github.com/openai/whisper/blob/v20250625/LICENSE",
    license: "MIT",
    capabilities: &[TRANSCRIBE],
    thinking: false,
    languages: &[],
    language_note: Some(
        "Multilingual with automatic detection. Accuracy varies by language and recording.",
    ),
    trained_context: 0,
    companion: None,
};

/// sherpa-onnx's Kokoro v1.1-zh INT8 conversion. The numeric release asset
/// identity is paired with the exact CDN path and archive hash.
pub const KOKORO: Artifact = Artifact {
    key: "kokoro-v1.1-zh-int8",
    name: "Kokoro 82M (INT8)",
    file_name: "kokoro-int8-multi-lang-v1_1.tar.bz2",
    purpose: Purpose::Speech,
    description: "Speak Chat responses locally in US English.",
    runtime: "sherpa-onnx 2.0.3 (CPU)",
    format: "kokoro-onnx",
    bytes: 147_052_523,
    sha256: "259c9c8bc906d6078e4e0570421885dabb68b539c2f970fcbb890a58eeaf3e9c",
    source: "github.com/k2-fsa/sherpa-onnx/releases/download/tts-models",
    revision: "GitHub release asset 677614055",
    license_url: "https://huggingface.co/hexgrad/Kokoro-82M-v1.1-zh/blob/01e7505bd6a7a2ac4975463114c3a7650a9f7218/README.md",
    license: "Apache-2.0 weights and voices",
    capabilities: &[SYNTHESIZE],
    thinking: false,
    languages: &["en"],
    language_note: Some("US English with a built-in pronunciation lexicon."),
    trained_context: 0,
    companion: None,
};

/// The image projector LFM2.5-VL needs to read pictures. Listed with its
/// model and never on its own.
pub const LFM25_VL_PROJECTOR: Artifact = Artifact {
    key: "lfm2.5-vl-1.6b-mmproj-q8_0",
    name: "LFM2.5-VL 1.6B image projector (Q8_0)",
    file_name: "mmproj-LFM2.5-VL-1.6b-Q8_0.gguf",
    purpose: Purpose::Vision,
    description: "Lets LFM2.5-VL read images.",
    runtime: "llama.cpp (CPU)",
    format: "gguf",
    bytes: 583_109_888,
    sha256: "2ce89e610c56f3198ece2b86cf61743a08b9307279c89125eb2412ebb908689d",
    source: "huggingface.co/LiquidAI/LFM2.5-VL-1.6B-GGUF",
    revision: "36fc16bc95133424921bcc3da009e83b2f23ffb5",
    license_url: "https://huggingface.co/LiquidAI/LFM2.5-VL-1.6B-GGUF/blob/36fc16bc95133424921bcc3da009e83b2f23ffb5/LICENSE",
    license: "LFM Open License v1.0",
    capabilities: &[SCREEN_VISION],
    thinking: false,
    languages: &[],
    language_note: None,
    trained_context: 0,
    companion: None,
};

/// LFM2.5-VL-1.6B Q4_K_M, the optional model for questions about the screen.
pub const LFM25_VL: Artifact = Artifact {
    key: "lfm2.5-vl-1.6b-q4_k_m",
    name: "LFM2.5-VL 1.6B (Q4_K_M)",
    file_name: "LFM2.5-VL-1.6B-Q4_K_M.gguf",
    purpose: Purpose::Vision,
    description: "A local model for questions about your screen while screen watching is on. Exact on-screen text is reliable; highlights, counts and layout on dense screens are best-effort.",
    runtime: "llama.cpp (CPU)",
    format: "gguf",
    bytes: 730_896_256,
    sha256: "aefc3c97c9eb30d9c0dd6af4c38250f5f5106b57c8cf92de7914c7d0a9c94da2",
    source: "huggingface.co/LiquidAI/LFM2.5-VL-1.6B-GGUF",
    revision: "36fc16bc95133424921bcc3da009e83b2f23ffb5",
    license_url: "https://huggingface.co/LiquidAI/LFM2.5-VL-1.6B-GGUF/blob/36fc16bc95133424921bcc3da009e83b2f23ffb5/LICENSE",
    license: "LFM Open License v1.0",
    capabilities: &[SCREEN_VISION],
    thinking: false,
    languages: &[],
    language_note: Some("Screen questions were checked in English only."),
    trained_context: 0,
    companion: Some(&LFM25_VL_PROJECTOR),
};

pub const KOKORO_CDN_PATH: &str =
    "/github-production-release-asset/531380835/d6e52e32-33ab-4ca6-9467-b6226e276afa";

pub const CURATED: &[Artifact] = &[LFM25, QWEN35, BGE_SMALL_EN, WHISPER_BASE, KOKORO, LFM25_VL];

/// Entries a file of this size could match. Only these need a full digest.
pub fn candidates(bytes: u64) -> impl Iterator<Item = &'static Artifact> {
    CURATED
        .iter()
        .filter(move |artifact| artifact.bytes == bytes)
}

/// The curated entry for an exact size and lowercase SHA-256.
pub fn identify(bytes: u64, sha256: &str) -> Option<&'static Artifact> {
    candidates(bytes).find(|artifact| artifact.sha256 == sha256)
}

pub fn by_key(key: &str) -> Option<&'static Artifact> {
    CURATED.iter().find(|artifact| artifact.key == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_entries_are_complete_and_unique() {
        let every: Vec<_> = CURATED.iter().flat_map(Artifact::parts).collect();
        for (index, artifact) in every.iter().copied().enumerate() {
            assert_eq!(artifact.sha256.len(), 64);
            assert!(
                artifact
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
            if *artifact != KOKORO {
                assert_eq!(artifact.revision.len(), 40);
            }
            assert!(
                artifact.bytes > 0
                    && !artifact.license.is_empty()
                    && !artifact.capabilities.is_empty()
            );
            assert!(match artifact.format {
                "gguf" => artifact.file_name.ends_with(".gguf"),
                "kokoro-onnx" => *artifact == KOKORO && artifact.file_name.ends_with(".tar.bz2"),
                "whisper-ggml" => artifact.file_name.ends_with(".bin"),
                _ => false,
            });
            assert!(
                every[index + 1..]
                    .iter()
                    .all(|other| other.key != artifact.key
                        && other.sha256 != artifact.sha256
                        && other.file_name != artifact.file_name)
            );
        }
    }

    #[test]
    fn identification_requires_size_and_digest() {
        assert_eq!(identify(LFM25.bytes, LFM25.sha256), Some(&LFM25));
        assert_eq!(identify(LFM25.bytes - 1, LFM25.sha256), None);
        assert_eq!(identify(LFM25.bytes, BGE_SMALL_EN.sha256), None);
        assert_eq!(candidates(12).count(), 0);
        assert_eq!(by_key("bge-small-en-v1.5-f16"), Some(&BGE_SMALL_EN));
    }

    #[test]
    fn screen_vision_is_one_catalog_item_with_two_pinned_files() {
        let model = by_key("lfm2.5-vl-1.6b-q4_k_m").unwrap();
        let parts: Vec<_> = model.parts().collect();
        assert_eq!(
            parts
                .iter()
                .map(|part| (part.file_name, part.bytes, part.sha256))
                .collect::<Vec<_>>(),
            [
                (
                    "LFM2.5-VL-1.6B-Q4_K_M.gguf",
                    730_896_256,
                    "aefc3c97c9eb30d9c0dd6af4c38250f5f5106b57c8cf92de7914c7d0a9c94da2"
                ),
                (
                    "mmproj-LFM2.5-VL-1.6b-Q8_0.gguf",
                    583_109_888,
                    "2ce89e610c56f3198ece2b86cf61743a08b9307279c89125eb2412ebb908689d"
                ),
            ]
        );
        for part in &parts {
            assert_eq!(part.source, "huggingface.co/LiquidAI/LFM2.5-VL-1.6B-GGUF");
            assert_eq!(part.revision, "36fc16bc95133424921bcc3da009e83b2f23ffb5");
            assert_eq!(part.license, "LFM Open License v1.0");
            assert!(part.license_url.contains(part.revision));
            assert_eq!(part.purpose, Purpose::Vision);
            assert_eq!(part.capabilities, [SCREEN_VISION]);
        }
        assert_eq!(by_key(parts[1].key), None, "the projector is not an item");
        assert!(
            CURATED
                .iter()
                .filter(|a| a.purpose == Purpose::Vision)
                .count()
                == 1
        );
    }
}
