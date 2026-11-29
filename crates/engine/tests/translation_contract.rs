use agent_core::translation::{Language, TranslationPurpose};
use engine::translation::declared_languages;

#[test]
fn translation_coverage_is_specific_to_the_registered_model() {
    let lfm = declared_languages(engine::manifest::LFM25.key).unwrap();
    let qwen = declared_languages(engine::manifest::QWEN35.key).unwrap();
    assert!(lfm.iter().any(|language| language.code == "ar"));
    assert!(!lfm.iter().any(|language| language.code == "hi"));
    assert!(qwen.iter().any(|language| language.code == "hi"));
    assert!(declared_languages("arbitrary-chat-model").is_none());
    assert_eq!(Language::find("ar").unwrap().name, "Arabic");
    assert_ne!(
        TranslationPurpose::LiveCaptions,
        TranslationPurpose::Interpreter
    );
}
