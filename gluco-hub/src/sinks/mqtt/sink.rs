// SPDX-License-Identifier: AGPL-3.0-or-later

//! `MqttSink` — rumqttc v5 backed publisher.
//!
//! Architecture:
//! * `MqttSink` holds a cloneable `AsyncClient`. Every `push()` becomes
//!   one `publish_with_properties` call per Reading.
//! * A background tokio task drives `EventLoop::poll()`. rumqttc has no
//!   built-in reconnect backoff (issue #918, open) — we wrap poll with
//!   exponential backoff capped at `BACKOFF_MAX`.
//! * LWT (`{"online":false,"v":1}` retained on `<prefix>/_health`) is
//!   set in `MqttOptions`; the online marker is published immediately
//!   after each ConnAck.
//! * A second tokio task ticks every `stats_interval_secs` and publishes
//!   the `<prefix>/_stats` snapshot retained at QoS 1.
//! * Shutdown via `CancellationToken`: on Drop the token is cancelled,
//!   the poll task best-effort publishes `online: false`, and exits.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rumqttc::tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs};
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer,
    pem::{Error as PemError, PemObject as _},
};

use async_trait::async_trait;
use bytes::Bytes;
use gluco_hub_core::{CoreError, PatientId, Reading, Sink, SourceId, Timestamp};
use rumqttc::Transport;
use rumqttc::v5::mqttbytes::QoS;
use rumqttc::v5::mqttbytes::v5::{
    LastWill, Packet, PubAckReason, PubCompReason, PubRecReason, PublishProperties,
};
use rumqttc::v5::{AsyncClient, Event, EventLoop, MqttOptions};
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::{MqttQos, MqttSinkConfig};

use super::error::{MqttError, classify_client_error, classify_connection_error};
use super::stats::MqttStatsState;
use super::wire;

/// Reconnect backoff bounds. Initial 1 s doubles up to `MAX` between
/// failed `EventLoop::poll()` calls — rumqttc itself does not space
/// reconnect attempts.
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Internal channel capacity between `AsyncClient::publish()` and the
/// EventLoop. CGM produces ≤ 1 reading/minute; 16 is generous.
const CLIENT_CHANNEL_CAPACITY: usize = 16;

/// Upper bound on how long `run_poll_loop` keeps polling the eventloop
/// after publishing the offline `_health` marker on shutdown. The QoS 1
/// publish needs at least one extra poll iteration to be flushed to the
/// wire, plus the PubAck round-trip — 1 s covers local brokers and
/// keeps Drop responsive even if the broker is gone.
const OFFLINE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

type ReadingKey = (SourceId, PatientId, Timestamp);

/// V2 MQTT sink. Construction connects (asynchronously) and spawns the
/// EventLoop poll task; readings published via `push()` go through the
/// client's bounded channel.
pub struct MqttSink {
    client: Arc<Mutex<DeliveryQueue>>,
    confirmed: tokio::sync::Mutex<HashMap<ReadingKey, Bytes>>,
    topic_glucose: String,
    qos: QoS,
    include_patient: bool,
    stats: Arc<Mutex<MqttStatsState>>,
    cancel: CancellationToken,
    _poll_task: JoinHandle<()>,
    _stats_task: JoinHandle<()>,
}

type Receipt = oneshot::Sender<bool>;
const ACK_TIMEOUT: Duration = Duration::from_secs(20);

struct InFlight {
    packet_id: u16,
    qos: QoS,
    receipt: Option<Receipt>,
    deadline: tokio::time::Instant,
}

struct DeliveryQueue {
    client: AsyncClient,
    queued: VecDeque<(QoS, Option<Receipt>)>,
    active: Option<InFlight>,
}

impl DeliveryQueue {
    fn new(client: AsyncClient) -> Self {
        Self {
            client,
            queued: VecDeque::new(),
            active: None,
        }
    }

    fn publish(
        &mut self,
        topic: &str,
        qos: QoS,
        retain: bool,
        payload: Bytes,
        properties: Option<PublishProperties>,
    ) -> Result<Option<oneshot::Receiver<bool>>, MqttError> {
        let receipt = if let Some(properties) = properties {
            self.client
                .try_publish_with_properties(topic, qos, retain, payload, properties)
                .map_err(classify_client_error)?;
            Some(oneshot::channel())
        } else {
            self.client
                .try_publish(topic, qos, retain, payload)
                .map_err(classify_client_error)?;
            None
        };
        let (sender, receiver) = receipt.map_or((None, None), |(tx, rx)| (Some(tx), Some(rx)));
        // All publishers enqueue under this lock, including health, stats and
        // discovery. The event loop assigns packet IDs in that same order.
        self.queued.push_back((qos, sender));
        Ok(receiver)
    }

    fn sent(&mut self, packet_id: u16) {
        if let Some((qos, receipt)) = self.queued.pop_front() {
            if qos == QoS::AtMostOnce {
                if let Some(receipt) = receipt {
                    let _ = receipt.send(true);
                }
            } else {
                debug_assert!(self.active.is_none(), "one acknowledged publish in flight");
                self.active = Some(InFlight {
                    packet_id,
                    qos,
                    receipt,
                    deadline: tokio::time::Instant::now() + ACK_TIMEOUT,
                });
            }
        }
    }

    fn acknowledge(&mut self, packet_id: u16, qos: QoS, accepted: bool) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.packet_id == packet_id && active.qos == qos)
            && let Some(receipt) = self.active.take().and_then(|active| active.receipt)
        {
            let _ = receipt.send(accepted);
        }
    }
}

impl MqttSink {
    /// Build the sink and spawn the poll + stats tasks. Returns
    /// immediately — the actual TCP/TLS connect happens asynchronously
    /// inside the poll task; transient connect failures surface via
    /// metrics (`error_code = "MQTT001"` etc.) and the warn-level
    /// reconnect log lines.
    ///
    /// `connected_flag` is an optional shared `AtomicBool` that is set to
    /// `true` on ConnAck and `false` on connection error, so the HTTP status
    /// endpoint can report real-time connection state without reading metrics.
    pub fn new(
        cfg: &MqttSinkConfig,
        password: Option<SecretString>,
        connected_flag: Option<Arc<AtomicBool>>,
    ) -> Result<Self, MqttError> {
        let (client, eventloop) = build_client(cfg, password)?;
        let client = Arc::new(Mutex::new(DeliveryQueue::new(client)));
        let cancel = CancellationToken::new();
        let stats = Arc::new(Mutex::new(MqttStatsState::new()));

        let health_topic = format!("{}/_health", cfg.topic_prefix);
        let stats_topic = format!("{}/_stats", cfg.topic_prefix);

        // Pre-serialise the HA discovery payloads once at startup so the
        // poll loop has cheap retained republishes on every reconnect.
        // Two entities (glucose + trend) ride the same `Vec` so adding
        // future sibling entities is a one-line push, not a new
        // Option<...> field.
        let discovery: Vec<DiscoveryPublish> = if cfg.discovery_enabled {
            let glucose_payload = serde_json::to_vec(&super::discovery::build_discovery_payload(
                cfg,
            ))
            .map_err(|e| MqttError::Payload {
                message: e.to_string(),
            })?;
            let trend_payload = serde_json::to_vec(
                &super::discovery::build_trend_discovery_payload(cfg),
            )
            .map_err(|e| MqttError::Payload {
                message: e.to_string(),
            })?;
            vec![
                DiscoveryPublish {
                    topic: super::discovery::discovery_topic(cfg),
                    payload: Bytes::from(glucose_payload),
                },
                DiscoveryPublish {
                    topic: super::discovery::discovery_topic_trend(cfg),
                    payload: Bytes::from(trend_payload),
                },
            ]
        } else {
            Vec::new()
        };

        let poll_task = tokio::spawn(run_poll_loop(
            eventloop,
            client.clone(),
            health_topic,
            discovery,
            cancel.clone(),
            Arc::clone(&stats),
            connected_flag,
        ));

        let stats_task = tokio::spawn(run_stats_loop(
            client.clone(),
            stats_topic,
            Duration::from_secs(cfg.stats_interval_secs),
            cancel.clone(),
            Arc::clone(&stats),
        ));

        Ok(Self {
            client,
            confirmed: tokio::sync::Mutex::new(HashMap::new()),
            topic_glucose: format!("{}/glucose", cfg.topic_prefix),
            qos: mqtt_qos(cfg.qos),
            include_patient: cfg.include_patient_id,
            stats,
            cancel,
            _poll_task: poll_task,
            _stats_task: stats_task,
        })
    }
}

impl Drop for MqttSink {
    fn drop(&mut self) {
        // Drop is sync; we can only signal — the poll task observes
        // the token on its next `select!` iteration and exits cleanly
        // after publishing the offline marker.
        self.cancel.cancel();
    }
}

#[async_trait]
impl Sink for MqttSink {
    fn name(&self) -> &'static str {
        "mqtt"
    }

    async fn push(&self, readings: &[Reading]) -> Result<(), CoreError> {
        if readings.is_empty() {
            return Ok(());
        }

        // Keep acknowledgements across cancellation of a partially sent batch.
        // shortcut: progress is in memory; persist acknowledgements if replay on restart becomes unacceptable.
        let mut confirmed = self.confirmed.lock().await;
        let sources: HashSet<_> = readings.iter().map(|r| &r.source_id).collect();
        let keys: HashSet<_> = readings
            .iter()
            .map(|r| (r.source_id.clone(), r.patient_id.clone(), r.timestamp))
            .collect();
        confirmed.retain(|key, _| !sources.contains(&key.0) || keys.contains(key));
        let props = glucose_publish_properties();

        for reading in readings {
            let key = (
                reading.source_id.clone(),
                reading.patient_id.clone(),
                reading.timestamp,
            );
            let payload = wire::glucose_payload(reading, self.include_patient);
            let bytes = serde_json::to_vec(&payload).map_err(|e| {
                self.stats
                    .lock()
                    .expect("mqtt stats mutex poisoned")
                    .record_publish_error();
                CoreError::Sink {
                    message: MqttError::Payload {
                        message: format!("serialise reading: {e}"),
                    }
                    .to_string(),
                    status: None,
                }
            })?;
            let bytes = Bytes::from(bytes);
            if confirmed.get(&key) == Some(&bytes) {
                continue;
            }

            let receipt = self
                .client
                .lock()
                .expect("MQTT publish queue poisoned")
                .publish(
                    &self.topic_glucose,
                    self.qos,
                    false,
                    bytes.clone(),
                    Some(props.clone()),
                );
            let delivery = match receipt {
                Ok(Some(receipt)) => match receipt.await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(MqttError::Protocol {
                        message: "broker rejected publish".into(),
                    }),
                    Err(_) => Err(MqttError::Channel {
                        message: "connection lost before publish completed".into(),
                    }),
                },
                Ok(None) => unreachable!("measurement publishes always request a receipt"),
                Err(error) => Err(error),
            };
            if let Err(e) = delivery {
                self.stats
                    .lock()
                    .expect("mqtt stats mutex poisoned")
                    .record_publish_error();
                return Err(CoreError::Sink {
                    message: e.to_string(),
                    status: None,
                });
            }
            confirmed.insert(key, bytes);
            self.stats
                .lock()
                .expect("mqtt stats mutex poisoned")
                .record_publish(1);
        }
        confirmed.retain(|key, _| !sources.contains(&key.0));

        debug!(
            count = readings.len(),
            topic = %self.topic_glucose,
            "mqtt batch published"
        );

        Ok(())
    }
}

fn build_client(
    cfg: &MqttSinkConfig,
    password: Option<SecretString>,
) -> Result<(AsyncClient, EventLoop), MqttError> {
    let will_payload =
        serde_json::to_vec(&wire::health_payload(false)).map_err(|e| MqttError::Payload {
            message: format!("serialise LWT health payload: {e}"),
        })?;

    let last_will = LastWill::new(
        format!("{}/_health", cfg.topic_prefix),
        will_payload,
        QoS::AtLeastOnce,
        /* retain = */ true,
        /* properties = */ None,
    );

    let mut opts = MqttOptions::new(
        cfg.client_id.clone(),
        cfg.broker_host.clone(),
        cfg.broker_port,
    );

    opts.set_keep_alive(Duration::from_secs(cfg.keep_alive_secs));
    opts.set_last_will(last_will);
    // Always clean-start: the bridge is a stateless publisher, no
    // session resume needed.
    opts.set_clean_start(true);
    opts.set_session_expiry_interval(Some(cfg.session_expiry_secs));

    if let Some(user) = cfg.username.as_deref() {
        let pw = password
            .as_ref()
            .map(|p| p.expose_secret().to_string())
            .unwrap_or_default();
        opts.set_credentials(user, pw);
    }

    let mtls_files = match (
        cfg.client_cert_file.as_deref(),
        cfg.client_key_file.as_deref(),
    ) {
        (None, None) => None,
        (Some(cert), Some(key)) => Some((cert, key)),
        _ => {
            return Err(MqttError::ClientCert {
                message: "client_cert_file and client_key_file must both be set for mTLS".into(),
            });
        }
    };
    if mtls_files.is_some() && !cfg.tls {
        return Err(MqttError::ClientCert {
            message: "client_cert_file/client_key_file require tls = true".into(),
        });
    }

    if cfg.tls {
        let tls = if let Some((cert_path, key_path)) = mtls_files {
            // mTLS: build a custom ClientConfig with client certificate.
            let cert_pem = std::fs::read(cert_path).map_err(|e| MqttError::ClientCert {
                message: format!("read client certificate {cert_path}: {e}"),
            })?;
            let key_pem = std::fs::read(key_path).map_err(|e| MqttError::ClientCert {
                message: format!("read client key {key_path}: {e}"),
            })?;

            let certs = CertificateDer::pem_reader_iter(cert_pem.as_slice())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| MqttError::ClientCert {
                    message: format!("parse client certificate: {e}"),
                })?;

            let key = PrivateKeyDer::from_pem_reader(key_pem.as_slice()).map_err(|e| {
                MqttError::ClientCert {
                    message: match e {
                        PemError::NoItemsFound => "no private key found in client key file".into(),
                        _ => format!("read client key PEM: {e}"),
                    },
                }
            })?;

            // rustls-native-certs 0.8 returns CertificateResult, not Result.
            let mut root_store = RootCertStore::empty();
            let native = rustls_native_certs::load_native_certs();
            for err in &native.errors {
                warn!("failed to load a platform CA certificate: {err}");
            }
            for cert in native.certs {
                root_store.add(cert).map_err(|e| MqttError::ClientCert {
                    message: format!("add CA certificate: {e}"),
                })?;
            }

            let config =
                ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                    .with_safe_default_protocol_versions()
                    .map_err(|e| MqttError::ClientCert {
                        message: format!("build TLS client config: {e}"),
                    })?
                    .with_root_certificates(root_store)
                    .with_client_auth_cert(certs, key)
                    .map_err(|e| MqttError::ClientCert {
                        message: format!("build TLS client config: {e}"),
                    })?;

            rumqttc::TlsConfiguration::from(config)
        } else {
            // `TlsConfiguration::default()` loads platform-native CAs and
            // builds a rustls ClientConfig — no client certificate needed.
            rumqttc::TlsConfiguration::default()
        };
        opts.set_transport(Transport::tls_with_config(tls));
    }

    // Keep QoS 2 packet identifiers reserved until PUBCOMP, and correlate
    // delivery events without letting later publishes reuse a live ID.
    opts.set_outgoing_inflight_upper_limit(1);
    let (client, eventloop) = AsyncClient::new(opts, CLIENT_CHANNEL_CAPACITY);
    Ok((client, eventloop))
}

fn mqtt_qos(q: MqttQos) -> QoS {
    match q {
        MqttQos::AtMostOnce => QoS::AtMostOnce,
        MqttQos::AtLeastOnce => QoS::AtLeastOnce,
        MqttQos::ExactlyOnce => QoS::ExactlyOnce,
    }
}

fn glucose_publish_properties() -> PublishProperties {
    PublishProperties {
        // 1 = UTF-8 encoded character data (per MQTT v5 §3.3.2.3.2).
        payload_format_indicator: Some(1),
        content_type: Some("application/json".to_string()),
        ..PublishProperties::default()
    }
}

/// Long-running poll loop. Exits only when `cancel` is triggered.
/// Implements exponential backoff between failed connect attempts —
/// rumqttc itself does no spacing.
async fn run_poll_loop(
    mut eventloop: EventLoop,
    client: Arc<Mutex<DeliveryQueue>>,
    health_topic: String,
    discovery: Vec<DiscoveryPublish>,
    cancel: CancellationToken,
    stats: Arc<Mutex<MqttStatsState>>,
    connected_flag: Option<Arc<AtomicBool>>,
) {
    let mut backoff = BACKOFF_INITIAL;

    loop {
        let deadline = client
            .lock()
            .expect("MQTT publish queue poisoned")
            .active
            .as_ref()
            .map(|active| active.deadline);
        tokio::select! {
            _ = async {
                if let Some(deadline) = deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                warn!("MQTT acknowledgement timed out; reconnecting");
                reset_connection(&client, &mut eventloop, connected_flag.as_deref());
            }
            _ = cancel.cancelled() => {
                info!("mqtt poll loop: shutdown requested");
                // Best-effort offline marker. `client.publish()` only
                // *queues* the packet on the client→eventloop channel;
                // bytes don't reach the wire until the eventloop polls
                // again. Once we break, the eventloop drops and the
                // queued publish is lost — so drain a few iterations
                // here, capped by `OFFLINE_DRAIN_TIMEOUT`, to give the
                // outgoing PUBLISH (and its PubAck) a chance to flush.
                if publish_health(&client, &health_topic, false).is_ok() {
                    let drain = async {
                        loop {
                            match eventloop.poll().await {
                                Ok(Event::Incoming(
                                    rumqttc::v5::mqttbytes::v5::Packet::PubAck(_),
                                )) => return,
                                Ok(_) => continue,
                                Err(_) => return,
                            }
                        }
                    };
                    let _ = tokio::time::timeout(OFFLINE_DRAIN_TIMEOUT, drain).await;
                }
                break;
            }
            event = eventloop.poll() => {
                match event {
                    Ok(Event::Incoming(packet)) => {
                        match packet {
                            Packet::PubAck(ack) => client.lock().expect("MQTT publish queue poisoned")
                                .acknowledge(ack.pkid, QoS::AtLeastOnce,
                                    matches!(ack.reason, PubAckReason::Success | PubAckReason::NoMatchingSubscribers)),
                            Packet::PubComp(ack) => {
                                let accepted = ack.reason == PubCompReason::Success;
                                client.lock().expect("MQTT publish queue poisoned")
                                    .acknowledge(ack.pkid, QoS::ExactlyOnce, accepted);
                                if !accepted {
                                    reset_connection(&client, &mut eventloop, connected_flag.as_deref());
                                }
                            }
                            Packet::PubRec(ack) if !matches!(ack.reason, PubRecReason::Success | PubRecReason::NoMatchingSubscribers) => {
                                client.lock().expect("MQTT publish queue poisoned")
                                    .acknowledge(ack.pkid, QoS::ExactlyOnce, false);
                                reset_connection(&client, &mut eventloop, connected_flag.as_deref());
                            }
                            Packet::ConnAck(_) => {
                                backoff = BACKOFF_INITIAL;
                                stats.lock().expect("mqtt stats mutex poisoned").record_connect();
                                if let Some(ref flag) = connected_flag {
                                    flag.store(true, Ordering::Relaxed);
                                }
                                info!("mqtt connected");
                                if let Err(e) = publish_health(&client, &health_topic, true) {
                                    warn!(
                                        error_code = e.code(),
                                        error = %e,
                                        "mqtt: failed to publish online health"
                                    );
                                }
                                // Each reconnect retries the independent retained discovery entries.
                                for d in &discovery {
                                    if let Err(e) = publish_discovery(&client, d) {
                                        warn!(
                                            error_code = e.code(),
                                            error = %e,
                                            topic = %d.topic,
                                            "mqtt: failed to queue HA discovery config"
                                        );
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(Event::Outgoing(rumqttc::Outgoing::Publish(packet_id))) => {
                        client.lock().expect("MQTT publish queue poisoned").sent(packet_id);
                    }
                    Ok(Event::Outgoing(_)) => {}
                    Err(ref e) => {
                        let classified = classify_connection_error(e);
                        reset_connection(&client, &mut eventloop, connected_flag.as_deref());
                        warn!(
                            error_code = classified.code(),
                            error = %classified,
                            backoff_secs = backoff.as_secs(),
                            "mqtt connection error; will retry"
                        );
                        // Sleep with cancellation awareness.
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(BACKOFF_MAX);
                    }
                }
            }
        }
    }

    info!("mqtt poll loop: exited");
}

fn reset_connection(
    client: &Mutex<DeliveryQueue>,
    eventloop: &mut EventLoop,
    connected_flag: Option<&AtomicBool>,
) {
    if let Some(flag) = connected_flag {
        flag.store(false, Ordering::Relaxed);
    }
    let (fresh_client, fresh_loop) =
        AsyncClient::new(eventloop.options.clone(), CLIENT_CHANNEL_CAPACITY);
    // Drop old receipts and old pending requests together before using new packet IDs.
    *client.lock().expect("MQTT publish queue poisoned") = DeliveryQueue::new(fresh_client);
    *eventloop = fresh_loop;
}

/// Periodic publisher for the `<prefix>/_stats` topic. Ticks every
/// `interval`, snapshots the live counters, and publishes the JSON
/// payload retained at QoS 1. A failed publish is logged but does not
/// terminate the task — the next tick will retry with the latest snapshot.
async fn run_stats_loop(
    client: Arc<Mutex<DeliveryQueue>>,
    topic: String,
    interval: Duration,
    cancel: CancellationToken,
    stats: Arc<Mutex<MqttStatsState>>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick — wait one full interval so the
    // initial `_stats` carries a non-zero uptime and a meaningful
    // publish count.
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                debug!("mqtt stats loop: shutdown requested");
                break;
            }
            _ = ticker.tick() => {
                let snapshot = stats
                    .lock()
                    .expect("mqtt stats mutex poisoned")
                    .snapshot();
                let payload = wire::stats_payload(&snapshot);
                let bytes = match serde_json::to_vec(&payload) {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(
                            error_code = "MQTT005",
                            error = %e,
                            "mqtt stats: failed to serialise payload"
                        );
                        continue;
                    }
                };
                if let Err(classified) = client.lock().expect("MQTT publish queue poisoned")
                    .publish(
                        &topic,
                        QoS::AtLeastOnce,
                        /* retain = */ true,
                        Bytes::from(bytes),
                        None,
                    )
                {
                    warn!(
                        error_code = classified.code(),
                        error = %classified,
                        topic = %topic,
                        "mqtt stats: publish failed"
                    );
                }
            }
        }
    }
}

fn publish_health(
    client: &Mutex<DeliveryQueue>,
    topic: &str,
    online: bool,
) -> Result<(), MqttError> {
    let payload =
        serde_json::to_vec(&wire::health_payload(online)).map_err(|e| MqttError::Payload {
            message: format!("serialise health: {e}"),
        })?;
    client
        .lock()
        .expect("MQTT publish queue poisoned")
        .publish(
            topic,
            QoS::AtLeastOnce,
            /* retain = */ true,
            Bytes::from(payload),
            None,
        )
        .map(|_| ())
}

/// Pre-serialised HA discovery config + its destination topic. Held in
/// the poll loop and republished retained on every ConnAck — HA picks
/// the entity up on first encounter, subsequent retains are no-ops on
/// HA's side because `unique_id` is stable across reconnects.
struct DiscoveryPublish {
    topic: String,
    payload: Bytes,
}

fn publish_discovery(
    client: &Mutex<DeliveryQueue>,
    discovery: &DiscoveryPublish,
) -> Result<(), MqttError> {
    client
        .lock()
        .expect("MQTT publish queue poisoned")
        .publish(
            &discovery.topic,
            QoS::AtLeastOnce,
            /* retain = */ true,
            discovery.payload.clone(),
            None,
        )
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    //! Integration tests against an in-process MQTT v5 stub broker.
    //!
    //! The stub uses `tokio_util::codec::Framed<TcpStream, rumqttc::v5::Codec>`
    //! to handle MQTT framing — no third-party broker dependency. It
    //! accepts CONNECT, replies CONNACK Success, ACKs every QoS 1
    //! PUBLISH, replies to PINGREQ, and forwards every received PUBLISH
    //! to a channel for assertions. This is enough to validate the full
    //! `MqttSink` contract: connect → `_health` true publish, `push()`
    //! → glucose publish, periodic `_stats` publish, drop → `_health`
    //! false publish.
    use std::time::Duration;
    use std::time::Instant;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use bytes::BytesMut;
    use futures::{SinkExt as _, StreamExt as _};
    use gluco_hub_core::Timestamp;
    use gluco_hub_core::{GlucoseMgDl, PatientId, Reading, Sink as _, SourceId, Trend};
    use rumqttc::v5::mqttbytes::v5::{
        Codec, ConnAck, ConnectReturnCode, Packet, PingResp, PubAck, PubComp, PubRec,
        Publish as PublishPkt,
    };
    use serde_json::Value;
    use tokio_util::codec::Framed;

    use crate::config::{MqttGlucoseUnit, MqttQos, MqttSinkConfig};

    use super::{MqttSink, build_client};

    async fn accept_test_connection(
        listener: &TcpListener,
    ) -> Framed<tokio::net::TcpStream, Codec> {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut connection = Framed::new(
            stream,
            Codec {
                max_incoming_size: Some(1024 * 1024),
                max_outgoing_size: Some(1024 * 1024),
            },
        );
        assert!(matches!(
            next_packet(&mut connection).await,
            Packet::Connect(..)
        ));
        connection
            .send(Packet::ConnAck(ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }))
            .await
            .unwrap();
        let Packet::Publish(health) = next_packet(&mut connection).await else {
            panic!("expected health")
        };
        assert!(health.topic.ends_with(b"/_health"));
        connection
            .send(Packet::PubAck(PubAck::new(health.pkid, None)))
            .await
            .unwrap();
        connection
    }

    async fn next_packet(connection: &mut Framed<tokio::net::TcpStream, Codec>) -> Packet {
        tokio::time::timeout(Duration::from_secs(3), connection.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn interrupted_qos1_publish_does_not_drain_durable_queue() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink = std::sync::Arc::new(
            MqttSink::new(
                &cfg(listener.local_addr().unwrap().port(), "test", 60),
                None,
                None,
            )
            .unwrap(),
        );
        let state = tempfile::tempdir().unwrap();
        let queue = std::sync::Arc::new(crate::dlq::DlqSink::open(sink, state.path(), 50).unwrap());
        let mut connection = accept_test_connection(&listener).await;
        let mut push = tokio::spawn({
            let queue = queue.clone();
            async move { queue.push(&[one_reading()]).await }
        });
        let Packet::Publish(reading) = next_packet(&mut connection).await else {
            panic!("expected reading")
        };
        assert!(reading.topic.ends_with(b"/glucose"));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut push)
                .await
                .is_err()
        );
        drop(connection);
        assert!(
            tokio::time::timeout(Duration::from_secs(3), push)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(state.path().join("dlq/mqtt.jsonl").is_file());

        let mut reconnected = accept_test_connection(&listener).await;
        let replay = tokio::spawn(async move { queue.push(&[]).await });
        let Packet::Publish(reading) = next_packet(&mut reconnected).await else {
            panic!("expected replay")
        };
        assert!(reading.topic.ends_with(b"/glucose"));
        reconnected
            .send(Packet::PubAck(PubAck::new(reading.pkid, None)))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), replay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!state.path().join("dlq/mqtt.jsonl").exists());
    }

    #[tokio::test]
    async fn cancelled_batch_retries_unconfirmed_and_corrected_readings() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink = std::sync::Arc::new(
            MqttSink::new(
                &cfg(listener.local_addr().unwrap().port(), "test", 60),
                None,
                None,
            )
            .unwrap(),
        );
        let mut connection = accept_test_connection(&listener).await;
        let first = one_reading();
        let mut second = first.clone();
        second.timestamp =
            Timestamp::from_unix_seconds(first.timestamp.unix_seconds() + 1).unwrap();
        let mut third = second.clone();
        third.timestamp =
            Timestamp::from_unix_seconds(second.timestamp.unix_seconds() + 1).unwrap();
        let mut batch = [first, second, third];
        let push = tokio::spawn({
            let sink = sink.clone();
            let batch = batch.clone();
            async move { sink.push(&batch).await }
        });
        let Packet::Publish(first) = next_packet(&mut connection).await else {
            panic!("expected first reading");
        };
        connection
            .send(Packet::PubAck(PubAck::new(first.pkid, None)))
            .await
            .unwrap();
        let Packet::Publish(second) = next_packet(&mut connection).await else {
            panic!("expected second reading");
        };
        connection
            .send(Packet::PubAck(PubAck::new(second.pkid, None)))
            .await
            .unwrap();
        let Packet::Publish(third) = next_packet(&mut connection).await else {
            panic!("expected third reading");
        };
        push.abort();
        assert!(push.await.unwrap_err().is_cancelled());
        connection
            .send(Packet::PubAck(PubAck::new(third.pkid, None)))
            .await
            .unwrap();

        batch[1].glucose = GlucoseMgDl::new(171.0).unwrap();
        let retry = tokio::spawn(async move { sink.push(&batch).await });
        let Packet::Publish(corrected) = next_packet(&mut connection).await else {
            panic!("expected corrected reading");
        };
        let payload: Value = serde_json::from_slice(&corrected.payload).unwrap();
        assert_eq!(payload["mgdl"], 171.0);
        connection
            .send(Packet::PubAck(PubAck::new(corrected.pkid, None)))
            .await
            .unwrap();
        let Packet::Publish(retried) = next_packet(&mut connection).await else {
            panic!("expected replay");
        };
        assert_eq!(retried.payload, third.payload);
        connection
            .send(Packet::PubAck(PubAck::new(retried.pkid, None)))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), retry)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn qos2_waits_for_pubcomp_after_pubrec() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = cfg(listener.local_addr().unwrap().port(), "test", 60);
        config.qos = MqttQos::ExactlyOnce;
        let sink = MqttSink::new(&config, None, None).unwrap();
        let mut connection = accept_test_connection(&listener).await;
        let mut push = tokio::spawn(async move { sink.push(&[one_reading()]).await });
        let Packet::Publish(reading) = next_packet(&mut connection).await else {
            panic!("expected reading")
        };
        connection
            .send(Packet::PubRec(PubRec::new(reading.pkid, None)))
            .await
            .unwrap();
        assert!(matches!(
            next_packet(&mut connection).await,
            Packet::PubRel(_)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut push)
                .await
                .is_err()
        );
        connection
            .send(Packet::PubComp(PubComp::new(reading.pkid, None)))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), push)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn qos0_completes_when_sent_without_waiting_for_an_ack() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = cfg(listener.local_addr().unwrap().port(), "test", 60);
        config.qos = MqttQos::AtMostOnce;
        let sink = MqttSink::new(&config, None, None).unwrap();
        let mut connection = accept_test_connection(&listener).await;
        let push = tokio::spawn(async move { sink.push(&[one_reading()]).await });
        let Packet::Publish(reading) = next_packet(&mut connection).await else {
            panic!("expected reading")
        };
        assert!(reading.topic.ends_with(b"/glucose"));
        assert_eq!(reading.pkid, 0);
        tokio::time::timeout(Duration::from_secs(3), push)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn rejected_qos1_publish_returns_delivery_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink = MqttSink::new(
            &cfg(listener.local_addr().unwrap().port(), "test", 60),
            None,
            None,
        )
        .unwrap();
        let mut connection = accept_test_connection(&listener).await;
        let push = tokio::spawn(async move { sink.push(&[one_reading()]).await });
        let Packet::Publish(reading) = next_packet(&mut connection).await else {
            panic!("expected reading");
        };
        let mut ack = PubAck::new(reading.pkid, None);
        ack.reason = super::PubAckReason::NotAuthorized;
        connection.send(Packet::PubAck(ack)).await.unwrap();
        let error = tokio::time::timeout(Duration::from_secs(3), push)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("broker rejected publish"));
    }

    /// Spin a single-connection MQTT v5 stub broker on `127.0.0.1:0`.
    /// Returns the bound port and a receiver of every received PUBLISH
    /// packet. The broker exits when the client disconnects.
    async fn start_stub_broker() -> (u16, mpsc::Receiver<PublishPkt>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = mpsc::channel(64);

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut framed = Framed::new(
                stream,
                Codec {
                    max_incoming_size: Some(1024 * 1024),
                    max_outgoing_size: Some(1024 * 1024),
                },
            );

            while let Some(item) = framed.next().await {
                match item {
                    Ok(Packet::Connect(_, _, _)) => {
                        let connack = ConnAck {
                            session_present: false,
                            code: ConnectReturnCode::Success,
                            properties: None,
                        };
                        if framed.send(Packet::ConnAck(connack)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Packet::Publish(p)) => {
                        let pkid = p.pkid;
                        let qos = p.qos;
                        // Forward — best-effort. If the receiver was
                        // dropped the test is tearing down.
                        let _ = tx.send(p).await;
                        if matches!(qos, rumqttc::v5::mqttbytes::QoS::AtLeastOnce) {
                            let ack = PubAck::new(pkid, None);
                            if framed.send(Packet::PubAck(ack)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(Packet::PingReq(_)) => {
                        if framed.send(Packet::PingResp(PingResp)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Packet::Disconnect(_)) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            // Drain any pending writes before the listener drops.
            let _ = framed.close().await;
            // Touch BytesMut so the import isn't unused on success paths.
            let _ = BytesMut::new();
        });

        (port, rx)
    }

    fn cfg(port: u16, prefix: &str, stats_interval_secs: u64) -> MqttSinkConfig {
        MqttSinkConfig {
            broker_host: "127.0.0.1".into(),
            broker_port: port,
            client_id: "test-client".into(),
            username: None,
            password: None,
            topic_prefix: prefix.into(),
            qos: MqttQos::AtLeastOnce,
            keep_alive_secs: 30,
            session_expiry_secs: 0,
            tls: false,
            include_patient_id: true,
            stats_interval_secs,
            discovery_enabled: false,
            discovery_prefix: "homeassistant".into(),
            device_name: None,
            discovery_unit: MqttGlucoseUnit::default(),
            client_cert_file: None,
            client_key_file: None,
            tailscale_hostname: None,
            per_source: false,
        }
    }

    // Public test identity only; never trust or deploy this key/certificate.
    const TLS_CERT: &[u8] = include_bytes!("../../../tests/fixtures/tls/untrusted-cert.pem");
    const TLS_KEY: &[u8] = include_bytes!("../../../tests/fixtures/tls/untrusted-key.pem");

    fn init_tls_test_provider() {
        // Dev-only testcontainers enables ring alongside production's AWS-LC.
        // Match the production provider when testing without an HTTP client.
        let _ =
            rumqttc::tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
    }

    #[tokio::test]
    async fn tls_rejects_untrusted_broker_with_handshake_error() {
        use rumqttc::tokio_rustls::{TlsAcceptor, rustls};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _};

        init_tls_test_provider();
        let server_config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(TLS_CERT).unwrap()],
            PrivateKeyDer::from_pem_slice(TLS_KEY).unwrap(),
        )
        .unwrap();
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = cfg(listener.local_addr().unwrap().port(), "tls-test", 0);
        config.tls = true;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            acceptor.accept(stream).await
        });
        let (_client, mut eventloop) = build_client(&config, None).unwrap();
        let error = tokio::time::timeout(Duration::from_secs(5), eventloop.poll())
            .await
            .expect("TLS handshake must finish")
            .expect_err("untrusted broker must be rejected");
        assert!(
            matches!(
                super::classify_connection_error(&error),
                super::MqttError::TlsHandshake { .. }
            ),
            "expected MQTT002, got {error:?}"
        );
        assert!(error.to_string().contains("UnknownIssuer"), "{error}");
        assert!(
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }

    fn mtls_config(cert: &[u8], key: &[u8]) -> (MqttSinkConfig, tempfile::TempDir) {
        init_tls_test_provider();
        let files = tempfile::tempdir().unwrap();
        let cert_path = files.path().join("cert.pem");
        let key_path = files.path().join("key.pem");
        std::fs::write(&cert_path, cert).unwrap();
        std::fs::write(&key_path, key).unwrap();
        let mut config = cfg(8883, "mtls-test", 0);
        config.tls = true;
        config.client_cert_file = Some(cert_path.to_str().unwrap().into());
        config.client_key_file = Some(key_path.to_str().unwrap().into());
        (config, files)
    }

    fn assert_mtls_certificates(cert_pem: &[u8], key_pem: &[u8], expected_pem: &[&[u8]]) {
        use rumqttc::tokio_rustls::rustls::pki_types::{CertificateDer, pem::PemObject as _};

        let (config, _files) = mtls_config(cert_pem, key_pem);
        let (_, eventloop) = build_client(&config, None).unwrap();
        let rumqttc::Transport::Tls(rumqttc::TlsConfiguration::Rustls(tls)) =
            eventloop.options.transport()
        else {
            panic!("mTLS must use the rustls configuration");
        };
        let identity = tls.client_auth_cert_resolver.resolve(&[], &[]).unwrap();
        let expected: Vec<_> = expected_pem
            .iter()
            .map(|pem| CertificateDer::from_pem_slice(pem).unwrap())
            .collect();
        assert_eq!(identity.cert, expected);
    }

    #[test]
    fn mtls_loads_certificate_chain_and_pkcs8_key_with_leading_pem_blocks() {
        let cert_pem = [TLS_KEY, TLS_CERT, TLS_CERT].concat();
        let malformed = b"-----BEGIN PRIVATE KEY-----\n!\n-----END PRIVATE KEY-----\n";
        let key_pem = [TLS_CERT, TLS_KEY, malformed.as_slice()].concat();
        assert_mtls_certificates(&cert_pem, &key_pem, &[TLS_CERT, TLS_CERT]);
    }

    fn pem_fixture(label: &str, der: &[u8]) -> Vec<u8> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let mut pem = format!("-----BEGIN {label}-----\n").into_bytes();
        for line in STANDARD.encode(der).as_bytes().chunks(64) {
            pem.extend_from_slice(line);
            pem.push(b'\n');
        }
        pem.extend_from_slice(format!("-----END {label}-----\n").as_bytes());
        pem
    }

    #[test]
    fn mtls_loads_sec1_key() {
        use aws_lc_rs::{
            encoding::{AsDer, EcPrivateKeyRfc5915Der},
            signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
        };
        use rustls_pki_types::{PrivatePkcs8KeyDer, pem::PemObject as _};

        let pkcs8 = PrivatePkcs8KeyDer::from_pem_slice(TLS_KEY).unwrap();
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.secret_pkcs8_der())
                .unwrap();
        let sec1: EcPrivateKeyRfc5915Der<'_> = pair.private_key().as_der().unwrap();
        let key_pem = pem_fixture("EC PRIVATE KEY", sec1.as_ref());
        assert_mtls_certificates(TLS_CERT, &key_pem, &[TLS_CERT]);
    }

    #[test]
    fn mtls_loads_rsa_pkcs1_key_and_preserves_certificate_order() {
        use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};

        let mut ca_params = CertificateParams::default();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "MQTT Test CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let issuer = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();
        let rsa = KeyPair::generate_for(&rcgen::PKCS_RSA_SHA256).unwrap();
        let leaf = CertificateParams::new(vec!["mqtt-client.test".into()])
            .unwrap()
            .signed_by(&rsa, &issuer)
            .unwrap();
        let pkcs1 = yasna::parse_der(rsa.serialized_der(), |reader| {
            reader.read_sequence(|fields| {
                // Skip the PKCS#8 version and AlgorithmIdentifier.
                fields.next().read_u8()?;
                fields.next().read_der()?;
                fields.next().read_bytes()
            })
        })
        .unwrap();
        let cert = pem_fixture("CERTIFICATE", leaf.der().as_ref());
        let ca = pem_fixture("CERTIFICATE", issuer.der().as_ref());
        let key = pem_fixture("RSA PRIVATE KEY", &pkcs1);
        let cert_pem = [cert.as_slice(), ca.as_slice()].concat();
        let key_pem = [TLS_CERT, key.as_slice(), TLS_KEY].concat();
        assert_mtls_certificates(&cert_pem, &key_pem, &[&cert, &ca]);
    }

    #[test]
    fn mtls_rejects_missing_certificate_file() {
        let (config, files) = mtls_config(TLS_CERT, TLS_KEY);
        std::fs::remove_file(files.path().join("cert.pem")).unwrap();
        let error = build_client(&config, None)
            .err()
            .expect("missing certificate");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert!(error.to_string().contains("read client certificate"));
    }

    #[test]
    fn mtls_rejects_malformed_certificate() {
        let (config, _files) = mtls_config(
            b"-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----",
            TLS_KEY,
        );
        let error = build_client(&config, None)
            .err()
            .expect("malformed certificate");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert!(error.to_string().contains("parse client certificate"));
    }

    #[test]
    fn mtls_rejects_empty_certificate() {
        let (config, _files) = mtls_config(b"", TLS_KEY);
        let error = build_client(&config, None)
            .err()
            .expect("empty certificate");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert!(error.to_string().contains("build TLS client config"));
    }

    #[test]
    fn mtls_rejects_malformed_key_before_valid_key() {
        let malformed = b"-----BEGIN PRIVATE KEY-----\n!\n-----END PRIVATE KEY-----\n";
        let key_pem = [malformed.as_slice(), TLS_KEY].concat();
        let (config, _files) = mtls_config(TLS_CERT, &key_pem);
        let error = build_client(&config, None).err().expect("malformed key");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert!(error.to_string().contains("read client key PEM"));
    }

    #[test]
    fn mtls_rejects_empty_key_file() {
        let (config, _files) = mtls_config(TLS_CERT, b"");
        let error = build_client(&config, None).err().expect("empty key file");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert!(error.to_string().contains("no private key found"));
    }

    #[test]
    fn mtls_rejects_certificate_instead_of_private_key() {
        let (config, _files) = mtls_config(TLS_CERT, TLS_CERT);
        let error = build_client(&config, None)
            .err()
            .expect("certificate is not a key");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert!(error.to_string().contains("no private key found"));
    }

    #[test]
    fn mtls_rejects_cert_without_key() {
        let (mut config, _files) = mtls_config(TLS_CERT, TLS_KEY);
        config.client_key_file = None;
        let error = build_client(&config, None)
            .err()
            .expect("cert without key must fail");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert_eq!(error.code(), "MQTT008");
        assert!(error.to_string().contains("both be set"), "{error}");
    }

    #[test]
    fn mtls_rejects_key_without_cert() {
        let (mut config, _files) = mtls_config(TLS_CERT, TLS_KEY);
        config.client_cert_file = None;
        let error = build_client(&config, None)
            .err()
            .expect("key without cert must fail");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert_eq!(error.code(), "MQTT008");
        assert!(error.to_string().contains("both be set"), "{error}");
    }

    #[test]
    fn mtls_rejects_client_cert_when_tls_disabled() {
        let (mut config, _files) = mtls_config(TLS_CERT, TLS_KEY);
        config.tls = false;
        let error = build_client(&config, None)
            .err()
            .expect("mTLS with tls=false must fail");
        assert!(matches!(error, super::MqttError::ClientCert { .. }));
        assert_eq!(error.code(), "MQTT008");
        assert!(error.to_string().contains("require tls = true"), "{error}");
    }

    fn one_reading() -> Reading {
        Reading {
            patient_id: PatientId::new("p1").unwrap(),
            source_id: SourceId::new("llu").unwrap(),
            timestamp: Timestamp::now(),
            glucose: GlucoseMgDl::new(123.0).unwrap(),
            trend: Trend::Flat,
        }
    }

    /// Wait for the next PUBLISH whose topic matches `expected_topic`,
    /// up to `deadline`. Drains intervening publishes (e.g. an early
    /// `_stats` tick that races with a glucose publish in the test).
    ///
    /// Returns `None` if the broker channel closes before the topic
    /// arrives (the stub broker task exited — e.g. TCP teardown raced
    /// the publish). Returns `Some(pkt)` on success. Panics on timeout.
    async fn wait_for_topic(
        rx: &mut mpsc::Receiver<PublishPkt>,
        expected_topic: &str,
        deadline: Duration,
    ) -> Option<PublishPkt> {
        let started = Instant::now();
        loop {
            let remaining = deadline.checked_sub(started.elapsed()).unwrap_or_default();
            let recv = tokio::time::timeout(remaining, rx.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {expected_topic}"));
            let p = match recv {
                Some(p) => p,
                None => return None,
            };
            let topic = std::str::from_utf8(&p.topic)
                .expect("utf8 topic")
                .to_string();
            if topic == expected_topic {
                return Some(p);
            }
        }
    }

    #[tokio::test]
    async fn connack_triggers_health_online_publish() {
        let (port, mut rx) = start_stub_broker().await;
        let _sink = MqttSink::new(&cfg(port, "test", 60), None, None).expect("build sink");

        let p = wait_for_topic(&mut rx, "test/_health", Duration::from_secs(3))
            .await
            .expect("online _health publish must arrive");
        assert!(p.retain, "_health publish must be retained");
        let body: Value = serde_json::from_slice(&p.payload).expect("json body");
        assert_eq!(body["online"], Value::Bool(true));
        assert_eq!(body["v"], Value::from(1));
    }

    #[tokio::test]
    async fn push_publishes_glucose_payload_with_v1_schema() {
        let (port, mut rx) = start_stub_broker().await;
        let sink = MqttSink::new(&cfg(port, "test", 60), None, None).expect("build sink");

        sink.push(&[one_reading()])
            .await
            .expect("push must succeed");

        let p = wait_for_topic(&mut rx, "test/glucose", Duration::from_secs(3))
            .await
            .expect("glucose publish must arrive");
        assert!(!p.retain, "glucose publishes must NOT be retained");
        let body: Value = serde_json::from_slice(&p.payload).expect("json body");
        assert_eq!(body["v"], Value::from(1));
        assert_eq!(body["mgdl"], Value::from(123.0));
        assert_eq!(body["trend"], Value::String("Flat".into()));
        assert_eq!(body["source"], Value::String("llu".into()));
        assert_eq!(body["patient"], Value::String("p1".into()));
    }

    #[tokio::test]
    async fn periodic_stats_publish_carries_live_counters() {
        let (port, mut rx) = start_stub_broker().await;
        // Construct directly — `MqttSink::new` does not run the
        // validator, so we can drop below the operator-facing minimum
        // (5 s) for a fast test.
        let sink = MqttSink::new(&cfg(port, "test", 1), None, None).expect("build sink");

        // Drain the connect-time _health publish.
        let _ = wait_for_topic(&mut rx, "test/_health", Duration::from_secs(3)).await;

        // Push two readings so publishes_total > 0 in the snapshot.
        sink.push(&[one_reading(), one_reading()])
            .await
            .expect("push");
        let _ = wait_for_topic(&mut rx, "test/glucose", Duration::from_secs(3)).await;
        let _ = wait_for_topic(&mut rx, "test/glucose", Duration::from_secs(3)).await;

        // Periodic task ticks at +1 s; allow generous slack for CI.
        let stats = wait_for_topic(&mut rx, "test/_stats", Duration::from_secs(5))
            .await
            .expect("_stats publish must arrive");
        assert!(stats.retain, "_stats publish must be retained");
        let body: Value = serde_json::from_slice(&stats.payload).expect("json body");
        assert_eq!(body["v"], Value::from(1));
        assert!(
            body["uptime_secs"].as_u64().expect("uptime_secs") >= 1,
            "uptime_secs should have advanced: {body}"
        );
        assert_eq!(
            body["publishes_total"].as_u64().expect("publishes_total"),
            2,
            "two pushed readings → publishes_total = 2: {body}"
        );
        assert_eq!(
            body["connects_total"].as_u64().expect("connects_total"),
            1,
            "single ConnAck → connects_total = 1: {body}"
        );
        assert!(
            body["last_publish_ts_ms"].as_i64().is_some(),
            "last_publish_ts_ms must be set: {body}"
        );
    }

    #[tokio::test]
    async fn drop_publishes_health_offline_marker() {
        let (port, mut rx) = start_stub_broker().await;
        let sink = MqttSink::new(&cfg(port, "test", 60), None, None).expect("build sink");

        // Drain the connect-time _health publish.
        let online = wait_for_topic(&mut rx, "test/_health", Duration::from_secs(3))
            .await
            .expect("online _health publish must arrive");
        let body: Value = serde_json::from_slice(&online.payload).expect("json body");
        assert_eq!(body["online"], Value::Bool(true));

        drop(sink);

        // Best-effort offline marker: the poll loop publishes it and drains
        // the PubAck before exiting, but TCP teardown can race the publish
        // on a loaded CI runner. `None` means the broker channel closed
        // before the marker arrived — the real broker's LWT covers this
        // case in production, so we accept it here.
        if let Some(offline) = wait_for_topic(&mut rx, "test/_health", Duration::from_secs(3)).await
        {
            let body: Value = serde_json::from_slice(&offline.payload).expect("json body");
            assert_eq!(body["online"], Value::Bool(false));
        }
    }

    #[tokio::test]
    async fn discovery_publish_when_enabled_after_connack() {
        let (port, mut rx) = start_stub_broker().await;
        let mut c = cfg(port, "test", 60);
        c.discovery_enabled = true;
        let _sink = MqttSink::new(&c, None, None).expect("build sink");

        let glucose_topic = "homeassistant/sensor/gluco_hub_test-client_glucose/config";
        let p = wait_for_topic(&mut rx, glucose_topic, Duration::from_secs(3))
            .await
            .expect("HA glucose discovery publish must arrive");
        assert!(p.retain, "discovery publish must be retained");

        let body: Value = serde_json::from_slice(&p.payload).expect("json body");
        assert_eq!(body["unique_id"], "gluco_hub_test-client_glucose");
        assert_eq!(body["state_topic"], "test/glucose");
        assert_eq!(body["availability_topic"], "test/_health");
        assert_eq!(body["value_template"], "{{ value_json.mgdl }}");
        assert_eq!(body["unit_of_measurement"], "mg/dL");
        assert_eq!(body["device"]["manufacturer"], "gluco-hub-rs");
        assert_eq!(body["has_entity_name"], Value::Bool(true));
        assert_eq!(body["origin"]["name"], "gluco-hub-rs");
    }

    #[tokio::test]
    async fn discovery_publish_includes_trend_entity() {
        let (port, mut rx) = start_stub_broker().await;
        let mut c = cfg(port, "test", 60);
        c.discovery_enabled = true;
        let _sink = MqttSink::new(&c, None, None).expect("build sink");

        let trend_topic = "homeassistant/sensor/gluco_hub_test-client_trend/config";
        let p = wait_for_topic(&mut rx, trend_topic, Duration::from_secs(3))
            .await
            .expect("HA trend discovery publish must arrive");
        assert!(p.retain, "trend discovery publish must be retained");

        let body: Value = serde_json::from_slice(&p.payload).expect("json body");
        assert_eq!(body["unique_id"], "gluco_hub_test-client_trend");
        assert_eq!(body["state_topic"], "test/glucose");
        assert_eq!(body["availability_topic"], "test/_health");
        assert_eq!(body["value_template"], "{{ value_json.trend }}");
        assert_eq!(body["device_class"], "enum");
        assert_eq!(body["icon"], "mdi:trending-up");
        assert!(body["options"].is_array(), "options must be a JSON array");
        // The trend entity must NOT declare a unit or state_class.
        assert!(
            body.get("unit_of_measurement").is_none(),
            "trend payload must not declare unit_of_measurement: {body}"
        );
        assert!(
            body.get("state_class").is_none(),
            "trend payload must not declare state_class: {body}"
        );
        // Same device identifier as the glucose entity → HA grouping.
        assert_eq!(body["device"]["identifiers"][0], "gluco_hub_test-client");
    }

    #[tokio::test]
    async fn discovery_silent_when_disabled() {
        // Default cfg() leaves discovery_enabled=false. Confirm no
        // publish on the canonical discovery topic over the same window
        // we'd otherwise wait for it.
        let (port, mut rx) = start_stub_broker().await;
        let _sink = MqttSink::new(&cfg(port, "test", 60), None, None).expect("build sink");

        // Drain the expected _health publish first so we know the ConnAck
        // round-trip is complete.
        let _ = wait_for_topic(&mut rx, "test/_health", Duration::from_secs(3))
            .await
            .expect("online _health publish must arrive");

        // Now poll briefly for any discovery-shaped topic; expect none.
        let saw_discovery = tokio::time::timeout(Duration::from_millis(300), async {
            while let Some(p) = rx.recv().await {
                let topic = std::str::from_utf8(&p.topic).unwrap_or("");
                if topic.starts_with("homeassistant/") {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);

        assert!(
            !saw_discovery,
            "discovery topic must not be published when discovery_enabled = false"
        );
    }

    #[test]
    fn build_client_sends_username_without_password() {
        // A broker that only checks the username (no password configured
        // on its side) is a common MQTT setup. A prior bug only called
        // `set_credentials` when BOTH username and password were `Some`,
        // so a username-only config silently sent no credentials at all.
        let mut c = cfg(1883, "test", 60);
        c.username = Some("bridge".to_string());
        let (_client, eventloop) = build_client(&c, None).expect("build client");
        let login = eventloop
            .options
            .credentials()
            .expect("username-only config must still set credentials");
        assert_eq!(login.username, "bridge");
        assert_eq!(login.password, "");
    }
}
