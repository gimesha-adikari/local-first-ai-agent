//! Visual input workflows shared by screen regions, camera snapshots and
//! attached images (Stage 04-E): the shared settings and the deterministic
//! authorization of one camera snapshot. Platform capture stays in the
//! desktop host; the engine never touches a device.

use std::time::{Duration, Instant};

use agent_core::{
    capability::{CAMERA_SNAPSHOT, CapabilityId, Retention},
    classification::{CAMERA_IMAGE, Labels},
    inference::{Cancellation, ErrorCode, InferenceError, Result},
    visual::VisualSettings,
};

use crate::{
    Engine, database,
    policy::{GrantId, Operation, Permission, Policy, Session},
};

/// The longest one snapshot authorization lasts: the desktop's consent
/// dialog, camera start-up and a frame, with margin. It ends sooner when
/// the host releases the camera.
pub const CAMERA_AUTHORIZATION: Duration = Duration::from_secs(240);

/// An observation grant for one specific sensor operation. Dropping it
/// revokes the grant, so it cannot outlive the capture that holds it.
pub struct Observation {
    policy: std::sync::Arc<Policy>,
    // Kept alive: the grant is bound to this session and operation.
    _session: Session,
    operation: Operation,
    grant: GrantId,
}

impl Observation {
    pub(crate) fn until(
        policy: std::sync::Arc<Policy>,
        session: Session,
        capability: CapabilityId,
        purpose: &'static str,
        labels: Labels,
        deadline: Instant,
    ) -> std::result::Result<Self, crate::policy::Denial> {
        let operation = Operation::local(&session, capability, purpose, labels, Retention::Session);
        let grant = policy.grant(Permission::Observe, &operation, deadline)?;
        let observation = Self {
            policy,
            _session: session,
            operation,
            grant,
        };
        observation
            .policy
            .authorize(Permission::Observe, &observation.operation, grant)?;
        Ok(observation)
    }

    pub(crate) fn check(&self) -> bool {
        self.policy
            .authorize(Permission::Observe, &self.operation, self.grant)
            .is_ok()
    }

    /// The policy's identifier of the grant, for the receipt.
    pub fn grant(&self) -> GrantId {
        self.grant
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        let _ = self.policy.revoke(self.grant);
    }
}

pub type CameraObservation = Observation;

impl Engine {
    pub fn visual_settings(&self) -> Result<VisualSettings> {
        database(&self.database)?.visual_settings()
    }

    pub fn save_visual_settings(&self, settings: &VisualSettings) -> Result<()> {
        database(&self.database)?.save_visual_settings(settings)
    }

    /// Authorize observing one camera snapshot after an explicit gesture.
    /// This covers only taking the frame on this device: it grants no
    /// processing by a provider, no retention and no sharing.
    pub fn authorize_camera_snapshot(
        &self,
        cancellation: Cancellation,
    ) -> Result<CameraObservation> {
        self.authorize_observation(
            cancellation,
            CAMERA_SNAPSHOT,
            "camera-snapshot",
            Labels::from_source(CAMERA_IMAGE),
            CAMERA_AUTHORIZATION,
        )
        .map_err(|_| {
            InferenceError::new(
                ErrorCode::PolicyDenied,
                "The intelligence policy denied camera access. Nothing was captured.",
            )
        })
    }

    pub(crate) fn authorize_observation(
        &self,
        cancellation: Cancellation,
        capability: CapabilityId,
        purpose: &'static str,
        labels: Labels,
        lifetime: Duration,
    ) -> std::result::Result<Observation, crate::policy::Denial> {
        Observation::until(
            std::sync::Arc::clone(&self.policy),
            Session::new(cancellation),
            capability,
            purpose,
            labels,
            Instant::now() + lifetime,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_camera_grant_observes_only_and_is_revoked_when_released() {
        let engine = crate::tests::harness().engine;
        let observation = engine
            .authorize_camera_snapshot(Cancellation::default())
            .unwrap();
        let grant = observation.grant();
        drop(observation);
        // Already revoked: revoking again changes nothing.
        assert!(!engine.intelligence_policy().revoke(grant).unwrap());

        // Observation never stands in for processing, retention or sharing.
        let session = Session::new(Cancellation::default());
        let operation = Operation::local(
            &session,
            CAMERA_SNAPSHOT,
            "camera-snapshot",
            Labels::from_source(CAMERA_IMAGE),
            Retention::Session,
        );
        let policy = engine.intelligence_policy();
        let observe = policy
            .grant(
                Permission::Observe,
                &operation,
                Instant::now() + CAMERA_AUTHORIZATION,
            )
            .unwrap();
        for other in [Permission::Process, Permission::Retain] {
            assert!(policy.authorize(other, &operation, observe).is_err());
        }
        assert!(
            policy
                .authorize_local(Permission::Process, &operation)
                .is_err()
        );

        // A cancelled gesture cannot be authorized.
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(engine.authorize_camera_snapshot(cancelled).is_err());
    }
}
