use agent_core::inference::{ErrorCode, GenerationRequest, GenerationThreads, ModelConfig};

#[test]
fn validates_defaults_and_rejects_invalid_limits() {
    assert!(ModelConfig::default().validate().is_ok());
    assert_eq!(
        ModelConfig {
            threads: 0,
            ..ModelConfig::default()
        }
        .validate()
        .unwrap_err()
        .code,
        ErrorCode::InvalidConfig
    );
    assert!(
        ModelConfig {
            context_length: 32,
            ..ModelConfig::default()
        }
        .validate()
        .is_err()
    );
    let mut request = GenerationRequest::new("Hello");
    assert!(request.validate().is_ok());
    request.temperature = f32::NAN;
    assert!(request.validate().is_err());
}

#[test]
fn rejects_blank_prompts_and_unbounded_generation() {
    assert!(GenerationRequest::new("   ").validate().is_err());
    let mut request = GenerationRequest::new("Hello");
    request.max_tokens = 0;
    assert!(request.validate().is_err());
    request.max_tokens = 32;
    request.top_p = 1.1;
    assert!(request.validate().is_err());
}

#[test]
fn generation_threads_default_to_the_loaded_model_and_stay_bounded() {
    let mut request = GenerationRequest::new("Hello");
    assert_eq!(request.threads, None);
    request.threads = Some(GenerationThreads {
        prompt: 4,
        decode: 2,
    });
    assert!(request.validate().is_ok());
    for (prompt, decode) in [(0, 2), (4, 0), (33, 2), (4, 33)] {
        request.threads = Some(GenerationThreads { prompt, decode });
        assert_eq!(
            request.validate().unwrap_err().code,
            ErrorCode::InvalidConfig
        );
    }
}
