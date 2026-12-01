//! The only constructor for public artifact requests. A download gesture
//! authorizes one pinned artifact and its verified distribution chain.

use std::time::{Duration, Instant};

use agent_core::{
    capability::{DOWNLOAD_MODEL, Locality, Retention},
    classification::{Labels, MODEL_ARTIFACT},
    inference::Cancellation,
};
use url::Url;

use super::{
    Destination, Endpoint, Failure, Method, NetworkBoundary, Outbound, RequestBinding, Route,
    Streaming, hex, http::Framing, sha256,
};
use crate::{
    manifest::{Artifact, KOKORO, KOKORO_CDN_PATH},
    policy::{Connectivity, Operation, Permission, Session},
};

const GITHUB: &str = "github.com";
const GITHUB_ASSETS: &str = "release-assets.githubusercontent.com";
const HUB: &str = "huggingface.co";
const CDNS: &[&str] = &["us.aws.cdn.hf.co", "cas-bridge.xethub.hf.co"];
const MAX_REDIRECTS: usize = 3;
pub(super) const TRANSFER_LIMIT: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Binding {
    pub key: &'static str,
    target_sha256: [u8; 32],
}

pub(super) struct Target {
    pub path: String,
    pub offset: Option<u64>,
    pub if_range: Option<String>,
    pub max_body: usize,
}

impl Target {
    pub(super) fn matches(&self, binding: &Binding) -> bool {
        self.sha256() == binding.target_sha256
    }

    fn sha256(&self) -> [u8; 32] {
        sha256(
            format!(
                "{}\n{:?}\n{:?}\n{}",
                self.path, self.offset, self.if_range, self.max_body
            )
            .as_bytes(),
        )
    }
}

pub(crate) struct DownloadConsent {
    artifact: &'static Artifact,
    session: Session,
    expires: Instant,
}

impl DownloadConsent {
    pub fn new(artifact: &'static Artifact, cancel: Cancellation) -> Self {
        Self {
            artifact,
            session: Session::new(cancel),
            expires: Instant::now() + TRANSFER_LIMIT,
        }
    }

    pub fn check(&self) -> Result<(), Failure> {
        if self.session.is_closed() {
            return Err(Failure::Cancelled);
        }
        if Instant::now() >= self.expires {
            return Err(Failure::TimedOut);
        }
        Ok(())
    }
}

impl Drop for DownloadConsent {
    fn drop(&mut self) {
        self.session.close();
    }
}

pub(crate) struct Representation {
    pub fingerprint: String,
    pub etag: String,
}

pub(crate) struct ArtifactResponse {
    pub stream: Streaming,
    pub offset: u64,
    pub representation: Option<Representation>,
}

fn destination(host: &str) -> Destination {
    Destination::new(
        &format!("artifact/{host}"),
        Endpoint::parse(&format!("https://{host}")).expect("fixed HTTPS artifact origin"),
        Locality::ThirdParty,
    )
    .expect("fixed artifact destination")
}

pub(crate) fn destinations() -> impl Iterator<Item = Destination> {
    std::iter::once(HUB)
        .chain(CDNS.iter().copied())
        .chain([GITHUB, GITHUB_ASSETS])
        .map(destination)
}

fn hosts() -> impl Iterator<Item = &'static str> {
    std::iter::once(HUB)
        .chain(CDNS.iter().copied())
        .chain([GITHUB, GITHUB_ASSETS])
}

fn origin_host(url: &Url) -> Result<&'static str, Failure> {
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.as_str().len() > 8192
    {
        return Err(Failure::Address);
    }
    hosts()
        .find(|host| Some(*host) == url.host_str())
        .ok_or(Failure::Address)
}

fn redirect(url: &Url, head: &super::http::Head, artifact: &Artifact) -> Result<Url, Failure> {
    if !matches!(head.status, 301 | 302 | 303 | 307 | 308) {
        return Err(Failure::Protocol);
    }
    let next = Url::parse(head.location.as_deref().ok_or(Failure::Protocol)?)
        .map_err(|_| Failure::Address)?;
    let host = origin_host(&next)?;
    if *artifact == KOKORO {
        return if url.host_str() == Some(GITHUB)
            && host == GITHUB_ASSETS
            && next.path() == KOKORO_CDN_PATH
            && next.query().is_some()
        {
            Ok(next)
        } else {
            Err(Failure::Address)
        };
    }
    let path = next.path();
    let mut segments = path.split('/');
    let storage_path = segments.next() == Some("")
        && segments.next() == Some("xet-bridge-us")
        && segments
            .next()
            .is_some_and(|id| id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        && segments
            .next()
            .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        && segments.next().is_none();
    if !CDNS.contains(&host) || !storage_path || next.query().is_none() {
        return Err(Failure::Address);
    }
    if url.host_str() == Some(HUB) {
        if head.linked_etag.as_deref() != Some(&format!("\"{}\"", artifact.sha256))
            || head.linked_size.as_deref() != Some(&artifact.bytes.to_string())
        {
            return Err(Failure::Protocol);
        }
    } else if next.path() != url.path() {
        return Err(Failure::Address);
    }
    Ok(next)
}

fn fingerprint(url: &Url) -> String {
    hex(&sha256(
        format!("{}{}", url.origin().ascii_serialization(), url.path()).as_bytes(),
    ))
}

fn strong_etag(host: &str, value: &str) -> bool {
    // Retain only the public structured validator from the artifact CDN.
    let Some(id) = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    else {
        return false;
    };
    if host == GITHUB_ASSETS {
        return id.strip_prefix("0x").is_some_and(|hex| {
            (14..=16).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())
        });
    }
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn response_offset(
    head: &super::http::Head,
    bytes: u64,
    resume: Option<(u64, &Representation)>,
    representation: Option<&Representation>,
) -> Result<u64, Failure> {
    match (head.status, resume) {
        (200, _) if head.framing == Framing::Length(bytes) && head.content_range.is_none() => Ok(0),
        (206, Some((offset, expected))) if offset > 0 && offset < bytes => {
            let range = format!("bytes {offset}-{}/{bytes}", bytes - 1);
            if head.framing == Framing::Length(bytes - offset)
                && head.content_range.as_deref() == Some(&range)
                && representation.is_some_and(|actual| {
                    actual.fingerprint == expected.fingerprint && actual.etag == expected.etag
                })
            {
                Ok(offset)
            } else {
                Err(Failure::Protocol)
            }
        }
        (200 | 206 | 416, _) => Err(Failure::Protocol),
        _ => Err(Failure::Io),
    }
}

impl NetworkBoundary {
    pub(crate) async fn open_artifact(
        &self,
        consent: &DownloadConsent,
        resume: Option<(u64, &Representation)>,
        mut record_host: impl FnMut(&'static str) -> Result<(), Failure>,
    ) -> Result<ArtifactResponse, Failure> {
        let artifact = consent.artifact;
        let (url, origin) = if *artifact == KOKORO {
            (
                format!("https://{}/{}", artifact.source, artifact.file_name),
                GITHUB,
            )
        } else {
            (
                format!(
                    "https://{}/resolve/{}/{}?download=true",
                    artifact.source, artifact.revision, artifact.file_name,
                ),
                HUB,
            )
        };
        let mut url = Url::parse(&url).map_err(|_| Failure::Address)?;
        if origin_host(&url)? != origin {
            return Err(Failure::Address);
        }
        for hop in 0..=MAX_REDIRECTS {
            consent.check()?;
            let host = origin_host(&url)?;
            #[cfg(not(test))]
            let destination = destination(host);
            #[cfg(test)]
            let destination = self
                .policy
                .registered_destination(&format!("artifact/{host}"))
                .ok_or(Failure::Address)?;
            let path = url[url::Position::BeforePath..].to_owned();
            let offset = resume.map(|(offset, _)| offset);
            let identity = fingerprint(&url);
            let if_range = resume
                .filter(|(_, representation)| {
                    representation.fingerprint == identity
                        && strong_etag(host, &representation.etag)
                })
                .map(|(_, representation)| representation.etag.clone());
            let target = Target {
                path,
                offset,
                if_range,
                max_body: usize::try_from(artifact.bytes).map_err(|_| Failure::TooLarge)?,
            };
            let binding = RequestBinding {
                method: Method::Get,
                route: Route::new("/"),
                body_sha256: sha256(&[]),
                body_len: 0,
                artifact: Some(Binding {
                    key: artifact.key,
                    target_sha256: target.sha256(),
                }),
                page: None,
                socket: None,
            };
            let outbound = Outbound {
                operation: Operation::new(
                    &consent.session,
                    DOWNLOAD_MODEL,
                    "model-download",
                    Labels::from_source(MODEL_ARTIFACT),
                    Locality::ThirdParty,
                    Connectivity::ThroughBoundary,
                    Some(destination),
                    Some(binding),
                    Retention::ProviderDeclared,
                )
                .into(),
                body: Vec::new(),
                content_type: None,
                provider_retention: Retention::ProviderDeclared,
                artifact_target: Some(target),
                page_target: None,
                #[cfg(test)]
                query: None,
            };
            let process = self
                .policy
                .grant(Permission::Process, outbound.operation(), consent.expires)
                .map_err(Failure::from_denial)?;
            let share = self
                .policy
                .grant(Permission::Share, outbound.operation(), consent.expires)
                .map_err(Failure::from_denial)?;
            record_host(host)?;
            let mut stream = self
                .send(outbound, process, share)
                .await
                .map_err(|failed| failed.failure)?;
            let head = stream.artifact_head.take().ok_or(Failure::Protocol)?;
            if (300..400).contains(&head.status) {
                if hop == MAX_REDIRECTS {
                    return Err(Failure::Address);
                }
                url = redirect(&url, &head, artifact)?;
                stream.finish_checked().await.1?;
                continue;
            }
            let representation = head
                .etag
                .as_deref()
                .filter(|value| strong_etag(host, value))
                .map(|etag| Representation {
                    fingerprint: identity,
                    etag: etag.to_owned(),
                });
            let offset = response_offset(&head, artifact.bytes, resume, representation.as_ref())?;
            return Ok(ArtifactResponse {
                stream,
                offset,
                representation,
            });
        }
        Err(Failure::Address)
    }
}

#[cfg(test)]
pub(crate) fn route_fixture(policy: &crate::policy::Policy, port: u16) {
    for host in hosts() {
        let mut dest = destination(host);
        dest.endpoint = Endpoint::parse(&format!("https://{host}:{port}")).unwrap();
        dest.scope = super::NetworkScope::Loopback;
        policy.register_destination(dest).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kokoro_redirect_and_range_validator_are_specific_to_the_pinned_distribution() {
        let origin =
            Url::parse(&format!("https://{}/{}", KOKORO.source, KOKORO.file_name)).unwrap();
        let response = |host: &str, path: &str| super::super::http::Head {
            status: 302,
            content_type: None,
            location: Some(format!("https://{host}{path}?signature=fixture")),
            framing: Framing::Length(0),
            content_range: None,
            etag: None,
            linked_etag: None,
            linked_size: None,
        };
        assert!(redirect(&origin, &response(GITHUB_ASSETS, KOKORO_CDN_PATH), &KOKORO).is_ok());
        assert!(redirect(&origin, &response(GITHUB_ASSETS, "/unrelated"), &KOKORO).is_err());
        assert!(redirect(&origin, &response(HUB, KOKORO_CDN_PATH), &KOKORO).is_err());
        assert!(
            redirect(
                &origin,
                &response(GITHUB_ASSETS, KOKORO_CDN_PATH),
                &crate::manifest::WHISPER_BASE
            )
            .is_err()
        );
        assert!(strong_etag(GITHUB_ASSETS, "\"0x8DF3340EB75A71D\""));
        assert!(!strong_etag(HUB, "\"0x8DF3340EB75A71D\""));
        assert!(!strong_etag(GITHUB_ASSETS, "\"0xunsafe header\""));
    }
}
