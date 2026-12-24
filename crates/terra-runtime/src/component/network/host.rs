//! Broker authority for the combined network/device frontend.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

pub struct NetworkHost {
    broker: Option<terra_network::Client>,
    pub(super) listener_grants: Vec<terra_network::config::PublishedListener>,
    pub(super) denial_diagnostics: DenialDiagnostics,
}

const MAX_DENIAL_DIAGNOSTICS: u8 = 64;

/// What the egress policy refused.
#[derive(Clone, Copy)]
pub(crate) enum Denial {
    Access,
    NameLookup,
}

/// Clones share one limit.
#[derive(Clone, Default)]
pub(crate) struct DenialDiagnostics {
    emitted: Arc<AtomicU8>,
}

impl DenialDiagnostics {
    pub(crate) fn report(&self, target: &str, denial: Denial) {
        if let Some(message) = self.format_next(target, denial) {
            log::warn!("terra: {message}");
        }
    }

    fn format_next(&self, target: &str, denial: Denial) -> Option<String> {
        self.emitted
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |emitted| {
                (emitted < MAX_DENIAL_DIAGNOSTICS).then_some(emitted + 1)
            })
            .ok()?;
        let target = target
            .escape_debug()
            .take(terra_protocol::network::MAX_NETWORK_NAME_BYTES)
            .collect::<String>();
        let reason = match denial {
            Denial::Access => "access",
            Denial::NameLookup => "name lookup",
        };
        Some(format!("egress: blocked {target} - policy denied {reason}"))
    }
}

#[derive(Clone)]
pub struct NetworkBackend {
    pub client: terra_network::Client,
    pub listeners: Vec<terra_network::config::PublishedListener>,
}

impl NetworkHost {
    #[must_use]
    pub fn new(backend: Option<NetworkBackend>) -> Self {
        let (broker, listener_grants) = match backend {
            Some(backend) => (Some(backend.client), backend.listeners),
            None => (None, Vec::new()),
        };
        Self {
            broker,
            listener_grants,
            denial_diagnostics: DenialDiagnostics::default(),
        }
    }

    pub(super) fn clone_broker_client(
        &self,
    ) -> Result<terra_network::Client, terra_network::Error> {
        self.broker.clone().ok_or(terra_network::Error::Closed)
    }

    pub(crate) fn disconnect(&self) {
        if let Some(broker) = &self.broker {
            broker.disconnect();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{Denial, DenialDiagnostics, MAX_DENIAL_DIAGNOSTICS, Ordering};

    pub(crate) fn emitted_denials(diagnostics: &DenialDiagnostics) -> u8 {
        diagnostics.emitted.load(Ordering::Relaxed)
    }

    #[test]
    fn denial_diagnostics_escape_targets_and_stop_after_sixty_four_events() {
        let diagnostics = DenialDiagnostics::default();
        assert_eq!(
            diagnostics
                .format_next("169.254.169.254:80", Denial::Access)
                .as_deref(),
            Some("egress: blocked 169.254.169.254:80 - policy denied access")
        );
        let target = "\ninjected".repeat(1000);
        let message = diagnostics
            .format_next(&target, Denial::NameLookup)
            .unwrap();
        assert!(!message.contains('\n'));
        assert!(message.contains("\\ninjected"));
        assert!(message.len() < 512);
        for _ in 2..MAX_DENIAL_DIAGNOSTICS {
            assert!(
                diagnostics
                    .format_next("203.0.113.1:443", Denial::Access)
                    .is_some()
            );
        }
        for _ in 0..128 {
            assert_eq!(
                diagnostics.format_next("169.254.169.254:80", Denial::Access),
                None
            );
        }
        assert_eq!(
            diagnostics.emitted.load(Ordering::Relaxed),
            MAX_DENIAL_DIAGNOSTICS
        );
    }
}
