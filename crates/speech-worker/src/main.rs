//! One local Whisper invocation in its own address space. GGML is linked
//! here only, independently of the desktop's llama.cpp build.

#[cfg(target_os = "linux")]
fn main() {
    use std::io::{self, Read};

    use agent_core::audio::{MAX_SPEECH_SAMPLES, MAX_TRANSCRIPT_BYTES, SPEECH_RATE, SpeechText};
    use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};
    use zeroize::Zeroizing;

    fn run() -> Result<(), Box<dyn std::error::Error>> {
        let language = std::env::args().nth(1).ok_or("missing language")?;
        let language = if language == "auto" {
            None
        } else if language.len() <= 3
            && language.bytes().all(|b| b.is_ascii_lowercase())
            && whisper_rs::get_lang_id(&language).is_some()
        {
            Some(language.as_str())
        } else {
            return Err("invalid language".into());
        };
        whisper_rs::install_logging_hooks();
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_SPEECH_SAMPLES * 2 + 1));
        io::stdin()
            .take((MAX_SPEECH_SAMPLES * 2 + 1) as u64)
            .read_to_end(&mut bytes)?;
        if !(SPEECH_RATE / 2..=MAX_SPEECH_SAMPLES * 2).contains(&bytes.len())
            || !bytes.len().is_multiple_of(2)
        {
            return Err("invalid audio length".into());
        }
        let pcm = Zeroizing::new(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|sample| f32::from(i16::from_le_bytes(*sample)) / 32768.0)
                .collect::<Vec<_>>(),
        );
        drop(bytes);

        let mut context = WhisperContextParameters::default();
        context.use_gpu(false);
        // The parent opens and validates the file before passing fd 3.
        let model = WhisperContext::new_with_params("/proc/self/fd/3", context)?;
        let mut state = model.create_state()?;
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(
            std::thread::available_parallelism().map_or(1, |n| n.get().min(3)) as i32,
        );
        params.set_language(language);
        params.set_no_context(true);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        state.full(params, &pcm)?;
        drop(pcm);

        let mut text = String::new();
        for segment in state.as_iter() {
            let value = segment.to_str()?.trim();
            let annotation = (value.starts_with('[') && value.ends_with(']'))
                || (value.starts_with('(') && value.ends_with(')'))
                || (value.starts_with('*') && value.ends_with('*'));
            if value.is_empty() || annotation || segment.no_speech_probability() > 0.6 {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            if text.len() + value.len() > MAX_TRANSCRIPT_BYTES {
                return Err("transcript exceeds limit".into());
            }
            text.push_str(value);
        }
        let language = language
            .or_else(|| whisper_rs::get_lang_str(state.full_lang_id_from_state()))
            .unwrap_or("und")
            .to_owned();
        serde_json::to_writer(io::stdout().lock(), &SpeechText { text, language })?;
        Ok(())
    }

    if run().is_err() {
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    std::process::exit(1);
}
