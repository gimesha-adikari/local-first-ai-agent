//! The model and its projector on llama.cpp's multimodal library. CPU only,
//! greedy, thinking disabled, and a new context for every job so nothing
//! about one frame is carried into the next.

use std::{ffi::CString, num::NonZeroU32, path::Path, rc::Rc};

use agent_core::vision::wire::Failure;
use agent_vision_worker::serve::{Counts, Job, Loader, Model};
use llama_cpp_2::{
    context::params::LlamaContextParams,
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::{LlamaModel, params::LlamaModelParams},
    mtmd::{
        MtmdBitmap, MtmdContext, MtmdContextParams, MtmdInputChunkType, MtmdInputText,
        mtmd_default_marker,
    },
    sampling::LlamaSampler,
};
use minijinja::{Environment, context};
use zeroize::Zeroizing;

/// Room for the largest image this build sends and the longest answer.
const CONTEXT: u32 = 4096;
const BATCH: u32 = 512;

#[derive(Default)]
pub struct LlamaLoader {
    backend: Option<Rc<LlamaBackend>>,
}

pub struct LlamaVision {
    // The projector is released before the model it was built on.
    projector: MtmdContext,
    model: LlamaModel,
    backend: Rc<LlamaBackend>,
    template: String,
    bos: String,
    eos: String,
    threads: i32,
}

impl Loader for LlamaLoader {
    type Model = LlamaVision;

    fn load(&mut self, model: &str, projector: &str, threads: u32) -> Result<LlamaVision, Failure> {
        let backend = match &self.backend {
            Some(backend) => Rc::clone(backend),
            None => {
                let mut backend = LlamaBackend::init().map_err(|_| Failure::Load)?;
                backend.void_logs();
                let backend = Rc::new(backend);
                self.backend = Some(Rc::clone(&backend));
                backend
            }
        };
        let threads = i32::try_from(threads).map_err(|_| Failure::Load)?;
        let model =
            LlamaModel::load_from_file(&backend, Path::new(model), &LlamaModelParams::default())
                .map_err(|_| Failure::Load)?;
        let projector = MtmdContext::init_from_file(
            projector,
            &model,
            &MtmdContextParams {
                use_gpu: false,
                print_timings: false,
                n_threads: threads,
                media_marker: CString::new(mtmd_default_marker()).map_err(|_| Failure::Load)?,
                image_min_tokens: -1,
                image_max_tokens: -1,
            },
        )
        .map_err(|_| Failure::Load)?;
        if !projector.support_vision() {
            return Err(Failure::Load);
        }
        let template = model
            .chat_template(None)
            .ok()
            .and_then(|template| template.to_string().ok())
            .ok_or(Failure::Load)?
            // These tags only mark spans for training.
            .replace("{%- generation -%}", "")
            .replace("{%- endgeneration -%}", "");
        let vocab = model.vocab();
        let piece =
            |token| String::from_utf8_lossy(&vocab.token_to_piece(token, true, None)).into_owned();
        let (bos, eos) = (piece(vocab.bos()), piece(vocab.eos()));
        Ok(LlamaVision {
            projector,
            model,
            backend,
            template,
            bos,
            eos,
            threads,
        })
    }
}

/// The model's own chat template around one picture and the prompt, with
/// thinking disabled.
fn render(
    template: &str,
    bos: &str,
    eos: &str,
    marker: &str,
    prompt: &str,
) -> Result<Zeroizing<String>, Failure> {
    // The marker stands for the one picture and may come from nowhere else.
    if prompt.contains(marker) {
        return Err(Failure::Request);
    }
    let mut env = Environment::new();
    env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
    env.set_fuel(Some(100_000));
    env.set_keep_trailing_newline(true);
    env.add_function(
        "raise_exception",
        |message: String| -> Result<(), minijinja::Error> {
            Err(minijinja::Error::new(
                minijinja::ErrorKind::InvalidOperation,
                message,
            ))
        },
    );
    let content = Zeroizing::new(format!("{marker}{prompt}"));
    let rendered = env
        .render_str(
            template,
            context! {
                messages => vec![context! { role => "user", content => content.as_str() }],
                add_generation_prompt => true,
                enable_thinking => false,
                bos_token => bos,
                eos_token => eos,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| Failure::Inference)?;
    (rendered.matches(marker).count() == 1)
        .then_some(rendered)
        .ok_or(Failure::Inference)
}

/// Take the text that is ready to send: everything except a character that
/// is still unfinished at the end, unless this is the last piece.
fn ready(pending: &mut Zeroizing<Vec<u8>>, last: bool) -> Option<Zeroizing<String>> {
    let mut end = 0;
    while let Err(error) = std::str::from_utf8(&pending[end..]) {
        end += error.valid_up_to();
        match error.error_len() {
            Some(invalid) => end += invalid,
            None => break,
        }
    }
    if last || std::str::from_utf8(&pending[end..]).is_ok() {
        end = pending.len();
    }
    if end == 0 {
        return None;
    }
    let text = Zeroizing::new(String::from_utf8_lossy(&pending[..end]).into_owned());
    pending.drain(..end);
    Some(text)
}

impl Model for LlamaVision {
    fn answer(
        &mut self,
        job: &Job<'_>,
        cancelled: &dyn Fn() -> bool,
        emit: &mut dyn FnMut(&str) -> Result<(), Failure>,
    ) -> Result<Counts, Failure> {
        let stop = || {
            if cancelled() {
                Err(Failure::Cancelled)
            } else {
                Ok(())
            }
        };
        let prompt = render(
            &self.template,
            &self.bos,
            &self.eos,
            mtmd_default_marker(),
            job.prompt,
        )?;
        let picture = MtmdBitmap::from_image_data(job.width, job.height, job.rgb)
            .map_err(|_| Failure::Request)?;
        let chunks = self
            .projector
            .tokenize(
                MtmdInputText {
                    text: prompt.to_string(),
                    add_special: false,
                    parse_special: true,
                },
                &[&picture],
            )
            .map_err(|_| Failure::Inference)?;
        let (mut prompt_tokens, mut image_tokens) = (0, 0);
        for index in 0..chunks.len() {
            let chunk = chunks.get(index).ok_or(Failure::Inference)?;
            let tokens = chunk.n_tokens() as u32;
            prompt_tokens += tokens;
            if matches!(chunk.chunk_type(), MtmdInputChunkType::Image) {
                image_tokens += tokens;
            }
        }
        if prompt_tokens.saturating_add(job.max_tokens) >= CONTEXT {
            return Err(Failure::ContextLimit);
        }
        let mut context = self
            .model
            .new_context(
                &self.backend,
                LlamaContextParams::default()
                    .with_n_ctx(NonZeroU32::new(CONTEXT))
                    .with_n_batch(BATCH)
                    .with_n_threads(self.threads)
                    .with_n_threads_batch(self.threads),
            )
            .map_err(|_| Failure::Inference)?;
        stop()?;
        // Encoding the picture cannot be interrupted here: the host ends the
        // process if it cannot wait.
        let mut position = chunks
            .eval_chunks(&mut self.projector, &mut context, 0, 0, BATCH as i32, true)
            .map_err(|_| Failure::Inference)?;
        let vocab = self.model.vocab();
        let mut sampler = LlamaSampler::greedy();
        let mut batch = LlamaBatch::new(1, 1);
        let mut pending = Zeroizing::new(Vec::new());
        let mut output_tokens = 0;
        let mut ended = false;
        // The prompt's logits are at its last position, later ones at zero.
        let mut index = -1;
        while output_tokens < job.max_tokens {
            stop()?;
            let token = sampler.sample(&context, index);
            if vocab.is_eog(token) {
                ended = true;
                break;
            }
            output_tokens += 1;
            pending.extend_from_slice(&vocab.token_to_piece(token, true, None));
            if let Some(text) = ready(&mut pending, false) {
                emit(&text)?;
            }
            if output_tokens == job.max_tokens {
                break;
            }
            batch.clear();
            batch
                .add(token, position, &[0], true)
                .map_err(|_| Failure::Inference)?;
            position += 1;
            context.decode(&mut batch).map_err(|_| Failure::Inference)?;
            index = 0;
        }
        if let Some(text) = ready(&mut pending, true) {
            emit(&text)?;
        }
        Ok(Counts {
            image_tokens,
            prompt_tokens,
            output_tokens,
            truncated: !ended,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEMPLATE: &str = "{{ bos_token }}{% for m in messages %}<{{ m.role }}>{{ m.content }}\
        {% endfor %}{% if enable_thinking %}<think>{% endif %}\
        {% if add_generation_prompt %}<assistant>{% endif %}";

    #[test]
    fn the_prompt_holds_one_picture_and_never_asks_for_thinking() {
        let rendered = render(TEMPLATE, "<s>", "</s>", "<pic>", "what is it?").unwrap();
        assert_eq!(rendered.as_str(), "<s><user><pic>what is it?<assistant>");
        assert_eq!(
            render(TEMPLATE, "<s>", "</s>", "<pic>", "a <pic> b").err(),
            Some(Failure::Request)
        );
        // A template that drops or repeats the content is unusable.
        for template in [
            "{{ bos_token }}",
            "{{ messages[0].content }}{{ messages[0].content }}",
        ] {
            assert_eq!(
                render(template, "<s>", "</s>", "<pic>", "what").err(),
                Some(Failure::Inference),
                "{template}"
            );
        }
    }

    #[test]
    fn only_whole_characters_are_sent_until_the_end() {
        let mut pending = Zeroizing::new(Vec::new());
        let euro = "€".as_bytes();
        pending.extend_from_slice(b"a");
        pending.extend_from_slice(&euro[..2]);
        assert_eq!(ready(&mut pending, false).unwrap().as_str(), "a");
        assert!(ready(&mut pending, false).is_none());
        pending.extend_from_slice(&euro[2..]);
        assert_eq!(ready(&mut pending, false).unwrap().as_str(), "€");
        // Invalid bytes are replaced; an unfinished end is flushed at last.
        pending.extend_from_slice(&[0xff, b'b', euro[0]]);
        assert_eq!(ready(&mut pending, false).unwrap().as_str(), "\u{fffd}b");
        assert_eq!(ready(&mut pending, true).unwrap().as_str(), "\u{fffd}");
        assert!(ready(&mut pending, true).is_none());
    }
}
