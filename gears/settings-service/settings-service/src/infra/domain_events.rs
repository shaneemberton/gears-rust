//! The domain events on the Event Broker: the Change Publisher binding that
//! puts each [`ValueEvent`] on the settings events topic, and the envelope it
//! is built as.
//!
//! Best-effort, and never on the path of the change: [`BrokerChangePublisher`]
//! builds the event, puts it on a bounded queue and returns, so the request,
//! the reconcile pass or the secret resolution that raised it does not wait
//! for the broker. One background task, [`DomainEventDelivery`], takes the
//! queue in order and publishes each event under the gear's publishing
//! identity, each bounded by `publish_timeout_seconds`; a refusal or a timeout
//! is logged at `warn` and the event is lost, and the change stands. An event
//! raised while the queue is full is dropped, logged at `warn`. Until the root
//! tenant is known, or while the hub holds no broker, an event is only logged.
//! The topic and the event types ride the gear's manifest
//! (`crate::gts::broker`). The audit trail stays the authoritative record.
//!
//! The envelope: `subject` is the setting key and `subject_type` the setting
//! declaration type; `subject_tenant` is the tenant of a value or secret event,
//! and the root tenant for a declaration event, since a declaration is
//! platform-wide. No body carries a value (`settings_service_sdk::events`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use event_broker_sdk::{EventBrokerError, EventV1, GtsTypeId};
use serde::Serialize;
use settings_service_sdk::gts::{
    DECLARATION_REACTIVATED_EVENT_TYPE, DECLARATION_REGISTERED_EVENT_TYPE,
    DECLARATION_RETIRED_EVENT_TYPE, DECLARATION_SCHEMA, DECLARATION_UPDATED_EVENT_TYPE,
    SECRET_USED_EVENT_TYPE, VALUE_CHANGE_FAILED_EVENT_TYPE, VALUE_CHANGED_EVENT_TYPE,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::domain::coherence::BroadcastSink;
use crate::domain::ports::{ChangePublisher, ValueEvent};
use crate::infra::broadcast::EVENT_SOURCE;
use crate::infra::event_broker::EventBrokerClient;
use crate::infra::event_schemas::{
    DeclarationChanged, SecretUsed, ValueChangeFailed, ValueChanged,
};
use crate::infra::write_metrics::LoggingPublisher;

/// The event type of `event`, the key it is about, and the tenant it is
/// published under (`None`: the root tenant).
fn routing(event: &ValueEvent) -> (&'static str, &str, Option<Uuid>) {
    match event {
        ValueEvent::Changed { key, tenant_id, .. } => {
            (VALUE_CHANGED_EVENT_TYPE, key, Some(*tenant_id))
        }
        ValueEvent::ChangeFailed { key, tenant_id, .. } => {
            (VALUE_CHANGE_FAILED_EVENT_TYPE, key, Some(*tenant_id))
        }
        ValueEvent::DeclarationRegistered { key, .. } => {
            (DECLARATION_REGISTERED_EVENT_TYPE, key, None)
        }
        ValueEvent::DeclarationUpdated { key, .. } => (DECLARATION_UPDATED_EVENT_TYPE, key, None),
        ValueEvent::DeclarationRetired { key, .. } => (DECLARATION_RETIRED_EVENT_TYPE, key, None),
        ValueEvent::DeclarationReactivated { key, .. } => {
            (DECLARATION_REACTIVATED_EVENT_TYPE, key, None)
        }
        ValueEvent::SecretUsed { key, tenant_id, .. } => {
            (SECRET_USED_EVENT_TYPE, key, Some(*tenant_id))
        }
    }
}

/// The body of `event`, as its event type's schema registers it.
fn body(event: &ValueEvent) -> Result<serde_json::Value, serde_json::Error> {
    fn json(body: impl Serialize) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::to_value(body)
    }
    match event.clone() {
        ValueEvent::Changed {
            key,
            tenant_id,
            actor,
            change_set_id,
        } => json(ValueChanged {
            key,
            tenant: tenant_id.to_string(),
            actor,
            change_set_id,
        }),
        ValueEvent::ChangeFailed {
            key,
            tenant_id,
            actor,
            reason,
            change_set_id,
        } => json(ValueChangeFailed {
            key,
            tenant: tenant_id.to_string(),
            actor,
            reason,
            change_set_id,
        }),
        ValueEvent::DeclarationRegistered { key, actor }
        | ValueEvent::DeclarationUpdated { key, actor }
        | ValueEvent::DeclarationRetired { key, actor }
        | ValueEvent::DeclarationReactivated { key, actor } => {
            json(DeclarationChanged { key, actor })
        }
        ValueEvent::SecretUsed {
            key,
            tenant_id,
            resolving_service,
            request_id,
        } => json(SecretUsed {
            key,
            tenant: tenant_id.to_string(),
            resolving_service,
            request_id,
        }),
    }
}

/// The broker event of `event`. The builder fixes the event's id (a fresh
/// UUID v7) and `occurred_at` (now).
///
/// # Errors
/// The broker SDK's, when a member is out of its bounds — a key longer than a
/// `subject` may be.
pub fn build_domain_event(event: &ValueEvent, root: Uuid) -> Result<EventV1, EventBrokerError> {
    let (type_id, key, tenant) = routing(event);
    let event_type = GtsTypeId::new(type_id);
    match body(event) {
        Ok(data) => EventV1::builder_for(event_type, data),
        Err(_) => EventV1::builder_without_data(event_type),
    }
    .subject_tenant(tenant.unwrap_or(root))
    .source(EVENT_SOURCE)
    .subject(key)
    .subject_type_of(GtsTypeId::new(DECLARATION_SCHEMA))
    .build()
}

/// How many built events may wait for the broker. A burst past it — the
/// broker slower than the changes for this long — loses its newest events, the
/// queue never growing: an event is a few hundred bytes, so the bound is one of
/// staleness, not of memory. Not configurable.
pub const QUEUE_CAPACITY: usize = 1024;

/// How long the delivery task keeps publishing what is queued once the gear
/// stops, so the events of the last changes are not lost to every restart.
/// With one publish in flight at the stop it stays inside the gear's bound for
/// its background tasks at the longest `publish_timeout_seconds`.
pub const STOP_DRAIN: Duration = Duration::from_secs(2);

/// The Change Publisher bound to the Event Broker: the queueing half. See the
/// module documentation.
pub struct BrokerChangePublisher {
    client: Arc<EventBrokerClient>,
    queue: mpsc::Sender<EventV1>,
}

impl BrokerChangePublisher {
    /// A publisher over the gear's broker client, and the delivery task that
    /// empties its queue. Resolves nothing; nothing is published until the
    /// task runs.
    #[must_use]
    pub fn new(client: Arc<EventBrokerClient>) -> (Self, DomainEventDelivery) {
        Self::with_capacity(client, QUEUE_CAPACITY)
    }

    /// [`Self::new`] with a queue of `capacity` events.
    #[must_use]
    pub fn with_capacity(
        client: Arc<EventBrokerClient>,
        capacity: usize,
    ) -> (Self, DomainEventDelivery) {
        let (queue, queued) = mpsc::channel(capacity);
        let publisher = Self {
            client: Arc::clone(&client),
            queue,
        };
        (publisher, DomainEventDelivery { client, queued })
    }
}

#[async_trait]
impl ChangePublisher for BrokerChangePublisher {
    /// Log the event, build it and queue it. Never waits: the envelope is built
    /// here, so its `occurred_at` is the time of the change, not of the
    /// delivery, and a full queue drops the event.
    async fn publish(&self, event: ValueEvent) {
        LoggingPublisher::log(&event);
        let (type_id, key, _) = routing(&event);
        let Some(root) = self.client.root_tenant() else {
            debug!(event = type_id, %key, "domain event not published: root tenant not known");
            return;
        };
        let built = match build_domain_event(&event, root) {
            Ok(built) => built,
            Err(error) => {
                warn!(event = type_id, %key, %error, "domain event not built");
                return;
            }
        };
        match self.queue.try_send(built) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                warn!(event = type_id, %key, "domain event dropped: the publish queue is full");
            }
            Err(TrySendError::Closed(_)) => {
                debug!(event = type_id, %key, "domain event not published: delivery stopped");
            }
        }
    }
}

/// The delivering half of the Change Publisher: the one task that publishes
/// the queued events, in the order they were raised. See the module
/// documentation.
pub struct DomainEventDelivery {
    client: Arc<EventBrokerClient>,
    queued: mpsc::Receiver<EventV1>,
}

impl DomainEventDelivery {
    /// Publish the queue until `cancel` fires, then what is still queued for
    /// at most [`STOP_DRAIN`]; the rest is dropped, counted in one `warn`.
    ///
    /// Each publish is bounded by `publish_timeout_seconds` on its own and
    /// neither feeds nor obeys the request path's failure memory: a broker
    /// that fails the domain events does not mute the cache broadcasts.
    pub async fn run(mut self, cancel: CancellationToken) {
        info!("domain event delivery started");
        while let Some(event) = self.next(&cancel).await {
            self.deliver(event).await;
        }
        self.drain().await;
        info!("domain event delivery stopped");
    }

    /// The next queued event; `None` once `cancel` fired, or every publisher
    /// is gone and nothing more can be queued.
    async fn next(&mut self, cancel: &CancellationToken) -> Option<EventV1> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            next = self.queued.recv() => next,
        }
    }

    /// The stop: publish what is queued, for at most [`STOP_DRAIN`].
    async fn drain(&mut self) {
        let until = Instant::now() + STOP_DRAIN;
        while let Ok(event) = self.queued.try_recv() {
            if tokio::time::timeout_at(until, self.deliver(event))
                .await
                .is_err()
            {
                // The event cut here counts with the ones still queued.
                let left = self.queued.len() + 1;
                warn!(left, "domain events left unpublished at the stop");
                return;
            }
        }
    }

    async fn deliver(&self, event: EventV1) {
        let event_type = event.event_type().clone();
        let key = event.subject().to_owned();
        let Some(session) = self.client.background_session() else {
            debug!(event = %event_type, %key, "domain event not published: no broker");
            return;
        };
        if let Err(error) = session.publish(event).await {
            warn!(event = %event_type, %key, %error, "domain event not published");
        }
    }
}
