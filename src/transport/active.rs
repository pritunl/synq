use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::RwLock;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::transport::Channel;

use crate::errors::{error, trace};
use crate::errors::{Error, ErrorKind};
use crate::config::PeerConfig;
use crate::synq::{
    synq_service_client::SynqServiceClient,
    ActiveEvent, ActivateEvent,
};


#[derive(Clone)]
pub struct ActiveState {
    active_peer: Arc<RwLock<Option<String>>>,
    clock: Arc<AtomicU64>,
    host_active: Arc<AtomicBool>,
    host_public_key: Arc<String>,
    last_scroll: Arc<AtomicU64>,
    last_blur: Arc<AtomicU64>,
}

impl ActiveState {
    pub fn new(host_public_key: String) -> Self {
        Self {
            active_peer: Arc::new(RwLock::new(None)),
            clock: Arc::new(AtomicU64::new(0)),
            host_active: Arc::new(AtomicBool::new(false)),
            host_public_key: Arc::new(host_public_key),
            last_scroll: Arc::new(AtomicU64::new(0)),
            last_blur: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set_last_scroll(&self, time: u64) {
        self.last_scroll.store(time, Ordering::Relaxed);
    }

    pub fn get_last_scroll(&self) -> u64 {
        self.last_scroll.load(Ordering::Relaxed)
    }

    pub fn set_last_blur(&self, time: u64) {
        self.last_blur.store(time, Ordering::Relaxed);
    }

    pub fn get_last_blur(&self) -> u64 {
        self.last_blur.load(Ordering::Relaxed)
    }

    pub fn is_host_active(&self) -> bool {
        self.host_active.load(Ordering::Acquire)
    }

    // True while a peer other than this host is the active scroll target.
    pub fn is_peer_active(&self) -> bool {
        !self.is_host_active() && self.active_peer.read().unwrap().is_some()
    }

    pub fn get_active_peer(&self) -> Option<String> {
        self.active_peer.read().unwrap().clone()
    }

    pub fn get_clock(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    pub fn set_active(&self, peer: String, clock: u64) {
        let is_host = peer == *self.host_public_key;
        *self.active_peer.write().unwrap() = Some(peer);
        self.clock.store(clock, Ordering::SeqCst);
        self.host_active.store(is_host, Ordering::Release);
    }

    pub fn increment_and_set(&self, peer: String) -> u64 {
        let is_host = peer == *self.host_public_key;
        let new_clock = self.clock.fetch_add(1, Ordering::SeqCst) + 1;
        *self.active_peer.write().unwrap() = Some(peer);
        self.host_active.store(is_host, Ordering::Release);
        new_clock
    }

    #[allow(dead_code)]
    pub fn is_active(&self, peer: &str, clock: u64) -> bool {
        let current_clock = self.clock.load(Ordering::SeqCst);
        if clock < current_clock {
            return false;
        }
        self.active_peer.read().unwrap().as_deref() == Some(peer)
    }

    pub fn reset(&self) {
        *self.active_peer.write().unwrap() = None;
        self.clock.store(0, Ordering::SeqCst);
        self.host_active.store(false, Ordering::Release);
    }
}

pub enum ActiveRequestEvent {
    Activate,
    Deactivate,
}

pub struct ActiveTransport;

impl ActiveTransport {
    pub fn start(
        peers: &[PeerConfig],
        host_public_key: String,
        active_state: ActiveState,
        cancel: CancellationToken,
    ) -> mpsc::Sender<ActiveRequestEvent> {
        let destination_peers: Vec<_> = peers.iter()
            .filter(|p| p.scroll_destination)
            .cloned()
            .collect();

        let source_peer = peers.iter()
            .find(|p| p.scroll_source)
            .cloned();

        let (tx, rx) = mpsc::channel::<ActiveRequestEvent>(32);

        tokio::spawn(async move {
            run_active_handler(
                rx,
                source_peer,
                destination_peers,
                host_public_key,
                active_state,
                cancel,
            ).await;
        });

        tx
    }
}

async fn run_active_handler(
    mut rx: mpsc::Receiver<ActiveRequestEvent>,
    source_peer: Option<PeerConfig>,
    _destination_peers: Vec<PeerConfig>,
    host_public_key: String,
    active_state: ActiveState,
    cancel: CancellationToken,
) {
    loop {
        let event = tokio::select! {
            _ = cancel.cancelled() => break,
            result = rx.recv() => {
                match result {
                    Some(e) => e,
                    None => break,
                }
            }
        };

        let Some(ref source) = source_peer else {
            trace!("No scroll source peer configured, cannot send active request");
            continue;
        };

        match event {
            ActiveRequestEvent::Activate => {
                if let Some(active_peer) = active_state.get_active_peer() &&
                    active_peer == host_public_key {

                    trace!(
                        peer = %host_public_key,
                        active_peer = active_peer,
                        "Already active, skipping activate request",
                    );
                    continue;
                }

                trace!(
                    address = &source.address,
                    peer = %host_public_key,
                    "Sending activate request to source",
                );

                match send_activate_request(&source.address, &host_public_key, true).await {
                    Ok(response) => {
                        active_state.set_active(response.peer.clone(), response.clock);
                        trace!(
                            peer = %response.peer,
                            clock = response.clock,
                            "Received activate response",
                        );
                    }
                    Err(e) => {
                        error(&e);
                    }
                }
            }
            ActiveRequestEvent::Deactivate => {
                if let Some(active_peer) = active_state.get_active_peer() &&
                    active_peer != host_public_key {

                    trace!(
                        peer = %host_public_key,
                        active_peer = active_peer,
                        "Not active, skipping deactivate request",
                    );
                    continue;
                }

                trace!(
                    address = &source.address,
                    peer = %host_public_key,
                    "Sending deactivate request to source",
                );

                match send_activate_request(&source.address, &host_public_key, false).await {
                    Ok(response) => {
                        active_state.set_active(response.peer.clone(), response.clock);
                        trace!(
                            peer = %response.peer,
                            clock = response.clock,
                            "Received deactivate response",
                        );
                    }
                    Err(e) => {
                        error(&e);
                    }
                }
            }
        }
    }
}

async fn send_activate_request(
    address: &str,
    host_public_key: &str,
    state: bool,
) -> crate::errors::Result<ActiveEvent> {
    let mut client = connect(address).await?;

    let request = ActivateEvent {
        peer: host_public_key.to_string(),
        state,
    };

    let response = client.activate_request(request)
        .await
        .map_err(|e| Error::wrap(e, ErrorKind::Network)
            .with_msg("transport: Activate request failed")
            .with_ctx("address", address))?;

    Ok(response.into_inner())
}

pub async fn send_active_state(
    address: &str,
    peer: &str,
    clock: u64,
) -> crate::errors::Result<()> {
    let mut client = connect(address).await?;

    let event = ActiveEvent {
        peer: peer.to_string(),
        clock,
    };

    client.active_state(event)
        .await
        .map_err(|e| Error::wrap(e, ErrorKind::Network)
            .with_msg("transport: Active state send failed")
            .with_ctx("address", address))?;

    Ok(())
}

async fn connect(address: &str) -> crate::errors::Result<SynqServiceClient<Channel>> {
    let host_port = match address.find('@') {
        Some(i) => &address[i + 1..],
        None => address,
    };

    let url = format!("http://{}", host_port);

    let channel = Channel::from_shared(url)
        .map_err(|e| Error::wrap(e, ErrorKind::Network)
            .with_msg("transport: Invalid peer address")
            .with_ctx("address", address))?
        .connect()
        .await
        .map_err(|e| Error::wrap(e, ErrorKind::Network)
            .with_msg("transport: Failed to connect to peer")
            .with_ctx("address", address))?;

    Ok(SynqServiceClient::new(channel))
}
