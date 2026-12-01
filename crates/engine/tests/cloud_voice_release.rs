//! What a build without the test configuration accepts as a cloud voice
//! server. An integration test links the engine as release builds do: without
//! `cfg(test)`, which is the only thing that admits a server on this machine.

use engine::live::cloud::{CloudVoiceDestination, CloudVoiceSettingsError};

fn refusal(url: &str) -> CloudVoiceSettingsError {
    match CloudVoiceDestination::parse(url) {
        Ok(destination) => panic!("{url} was accepted as {}", destination.url()),
        Err(error) => error,
    }
}

#[test]
fn a_public_encrypted_server_is_accepted() {
    let destination = CloudVoiceDestination::parse("wss://voice.example.com/v1/realtime").unwrap();
    assert_eq!(destination.url(), "wss://voice.example.com/v1/realtime");
}

#[test]
fn an_unencrypted_address_is_refused_even_on_this_machine() {
    for url in [
        "ws://127.0.0.1:9000",
        "ws://localhost:9000",
        "ws://[::1]:9000",
        "WS://voice.example.com",
    ] {
        assert_eq!(refusal(url), CloudVoiceSettingsError::NotSecure, "{url}");
    }
    for url in ["http://127.0.0.1:9000", "https://voice.example.com"] {
        assert_eq!(refusal(url), CloudVoiceSettingsError::Url, "{url}");
    }
}

#[test]
fn a_server_on_this_machine_or_network_is_refused_even_when_encrypted() {
    for url in [
        "wss://127.0.0.1:9000",
        "wss://localhost:9000",
        "wss://[::1]:9000",
        "wss://agent.localhost",
        "wss://10.0.0.1",
        "wss://192.168.1.2",
    ] {
        assert_eq!(refusal(url), CloudVoiceSettingsError::LocalAddress, "{url}");
    }
}
