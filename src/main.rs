use axum::{extract::Extension, routing::get, Json};
use oceanmail_station::account_grants::{
    build_account_grant_router, parse_imap_verify_addr, AccountGrantState,
};
use oceanmail_station::auth::{build_auth_router, LabAuth};
use oceanmail_station::devices::{build_device_router, DeviceApiState, DeviceRegistry};
use oceanmail_station::lan_tls::{default_tls_dir, ensure_tls_material, parse_sans, TlsListener};
use oceanmail_station::ocp::{OcpConfig, OcpMode};
use oceanmail_station::radio_observer::{
    parse_rigctld_addr, radio_observer_loop, RadioObservation, SharedRadioObservation,
};
use oceanmail_station::status_api::{build_status_router, StatusApiState};
use oceanmail_station::{
    build_health_router, build_router, default_state_db_path, default_station_name,
    initialize_station, now_unix, parse_loopback_bind, parse_positive_seconds,
    parse_postqueue_json_lines, reconcile_outbound_snapshot, run_postqueue, AnyError, AppState,
    POSTQUEUE_TIMEOUT,
};
use serde::Serialize;
use std::{env, future::IntoFuture, io, path::PathBuf, sync::Arc};
use tokio::{
    net::TcpListener,
    signal,
    sync::{watch, RwLock},
    time::{interval, Duration, MissedTickBehavior},
};

#[derive(Debug, Serialize)]
struct StorageSecurityStatus {
    production_storage_ready: bool,
    application_storage_encryption: bool,
    per_user_key_separation: bool,
    host_volume_encryption_verified: bool,
    note: &'static str,
}

#[derive(Clone, Debug, Serialize)]
struct QueueObserverStatus {
    mode: &'static str,
    poll_interval_seconds: u64,
    last_attempt_at_unix: Option<i64>,
    last_success_at_unix: Option<i64>,
    last_observed_entry_count: Option<usize>,
    consecutive_failures: u64,
    last_error: Option<String>,
    /// Set when the status is read: seconds since the last successful
    /// observation (since start when there was none), and whether that is
    /// more than three poll intervals (station #45).
    last_success_age_seconds: Option<i64>,
    stale: bool,
    #[serde(skip)]
    started_at_unix: i64,
}

impl QueueObserverStatus {
    fn new(poll_interval_seconds: u64) -> Self {
        Self {
            mode: "autonomous_postfix_polling",
            poll_interval_seconds,
            last_attempt_at_unix: None,
            last_success_at_unix: None,
            last_observed_entry_count: None,
            consecutive_failures: 0,
            last_error: None,
            last_success_age_seconds: None,
            stale: false,
            started_at_unix: now_unix(),
        }
    }

    fn at(&self, now: i64) -> Self {
        let mut s = self.clone();
        let since = s.last_success_at_unix.unwrap_or(s.started_at_unix);
        s.last_success_age_seconds = s.last_success_at_unix.map(|t| now - t);
        s.stale = now - since > 3 * s.poll_interval_seconds as i64;
        s
    }
}

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    let bind_value = env::var("OCEANMAIL_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let bind = parse_loopback_bind(&bind_value)?;

    let db_path = default_state_db_path();
    let station_name = default_station_name();
    let station = initialize_station(&db_path, &station_name)?;
    // Only runtime-provisioned laboratory credentials; never stored in Station SQLite.
    // parse_loopback_bind above remains mandatory even when auth is configured.
    let auth = LabAuth::from_runtime_file(
        station.station_id.clone(),
        env::var_os("OCEANMAIL_LAB_AUTH_FILE")
            .map(PathBuf::from)
            .as_deref(),
    )?;
    // ADR-013 paired devices: public keys in Station SQLite, tokens in memory.
    let registry = DeviceRegistry::new(db_path.clone(), station.station_id.clone())?;
    let auth = auth.with_devices(registry.clone());

    let postqueue_path = env::var("OCEANMAIL_POSTQUEUE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/sbin/postqueue"));
    let poll_interval_seconds = queue_poll_interval_seconds()?;

    let state = AppState {
        station: station.clone(),
        postqueue_path: postqueue_path.clone(),
        state_db_path: db_path.clone(),
    };
    let observer_status = Arc::new(RwLock::new(QueueObserverStatus::new(poll_interval_seconds)));

    tokio::spawn(queue_observer_loop(
        state.clone(),
        observer_status.clone(),
        poll_interval_seconds,
    ));

    let radio: SharedRadioObservation = match env::var("OCEANMAIL_RIGCTLD_ADDR") {
        Ok(value) => {
            // Fail startup on a bad or non-loopback address rather than
            // silently reporting "not configured".
            let address = parse_rigctld_addr(&value)?;
            let seconds = radio_poll_interval_seconds()?;
            let radio = Arc::new(RwLock::new(RadioObservation::configured(address, seconds)));
            tokio::spawn(radio_observer_loop(address, radio.clone(), seconds));
            radio
        }
        Err(_) => Arc::new(RwLock::new(RadioObservation::not_configured())),
    };

    // ADR-014 OCP: off by default; UUCP stays the mail path. A bad OCP
    // setting fails startup rather than silently enabling or disabling it.
    let ocp = OcpConfig::from_env(db_path.parent().unwrap_or(std::path::Path::new(".")))
        .map_err(io::Error::other)?;
    match ocp.mode {
        OcpMode::Off => eprintln!("OCP 0.1: off (UUCP remains the transport)"),
        OcpMode::Responder => {
            eprintln!(
                "OCP 0.1: responder on Mercury TNC port {} as {} store={} sealing={} (lab only; received items are held, not delivered)",
                ocp.tnc_port,
                ocp.mycall,
                ocp.store_dir.display(),
                u8::from(ocp.sealing)
            );
            tokio::spawn(oceanmail_station::ocp::run_responder(ocp.clone()));
        }
    }

    // ADR-013 §5: Postfix policy service recording the SMTP AUTH account of
    // each submitted message. Unix socket, Postfix uid only; always DUNNO.
    if let Some(value) = env::var_os("OCEANMAIL_SUBMISSION_POLICY_SOCKET") {
        let allowed_uid = oceanmail_station::submission::postfix_uid()?;
        let listener = oceanmail_station::submission::bind_policy_socket(&PathBuf::from(value))?;
        tokio::spawn(oceanmail_station::submission::serve_policy(
            listener,
            allowed_uid,
            db_path.clone(),
        ));
    }

    // ADR-013 §1: optional TLS listener for crew devices on the vessel
    // network. Fails startup on bad configuration rather than falling back.
    let lan = match env::var("OCEANMAIL_LAN_TLS_BIND") {
        Ok(value) => {
            let address: std::net::SocketAddr = value.parse()?;
            let sans = parse_sans(&env::var("OCEANMAIL_TLS_SANS").unwrap_or_default())?;
            let material =
                ensure_tls_material(&default_tls_dir(&db_path), &station.station_id, sans)?;
            Some((address, material))
        }
        Err(_) => None,
    };
    let ca_sha256 = lan.as_ref().map(|(_, m)| m.ca_sha256.clone());

    // ADR-013: the vessel-network listener accepts paired-device tokens only.
    // Phase 4J runtime bearer credentials stay on loopback (Option C rejected).
    let lan_auth = auth.devices_only();
    // ADR-013 §4: account grants checked against the Station's own IMAP.
    let imap_verifier = match env::var("OCEANMAIL_IMAP_VERIFY_ADDR") {
        Ok(value) => Some(parse_imap_verify_addr(&value)?),
        Err(_) => None,
    };
    let authenticated_router = |auth: LabAuth| {
        build_auth_router(auth.clone())
            .merge(build_account_grant_router(AccountGrantState::new(
                auth.clone(),
                db_path.clone(),
                imap_verifier.clone(),
            )))
            .merge(build_status_router(StatusApiState {
                db_path: db_path.clone(),
                auth: auth.clone(),
                radio: radio.clone(),
            }))
            .merge(build_device_router(DeviceApiState {
                auth,
                registry: registry.clone(),
                db_path: db_path.clone(),
                ca_sha256: ca_sha256.clone(),
            }))
    };
    // Authenticated routes only (plus health). Legacy unauthenticated lab
    // diagnostics are never mounted on the LAN listener.
    let authenticated = authenticated_router(auth);

    // Shutdown (SIGTERM or Ctrl-C) reaches every listener (station #45).
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut lan_task = None;
    if let Some((address, material)) = lan {
        let listener = TlsListener::bind(address, material.server_config.clone()).await?;
        eprintln!(
            "oceanmail-station TLS LAN listener on https://{} ca_sha256={}",
            axum::serve::Listener::local_addr(&listener)?,
            material.ca_sha256
        );
        let lan_app = build_health_router(state.clone()).merge(authenticated_router(lan_auth));
        let mut stop = shutdown_rx.clone();
        lan_task = Some(tokio::spawn(async move {
            let service = lan_app
                .into_make_service_with_connect_info::<oceanmail_station::lan_tls::PeerAddr>();
            axum::serve(listener, service)
                .with_graceful_shutdown(async move {
                    let _ = stop.wait_for(|v| *v).await;
                })
                .await
        }));
    }

    let app = build_router(state)
        .merge(authenticated)
        .route("/api/v1/security/storage", get(storage_security))
        .route(
            "/api/v1/queues/outbound/observer",
            get(queue_observer_status),
        )
        .layer(Extension(observer_status));

    let listener = TcpListener::bind(bind).await?;
    eprintln!(
        "oceanmail-station {} listening on http://{} station_id={} state_db={} postqueue={} queue_poll_seconds={} production_storage_ready=false application_storage_encryption=false per_user_key_separation=false",
        env!("CARGO_PKG_VERSION"),
        bind,
        station.station_id,
        db_path.display(),
        postqueue_path.display(),
        poll_interval_seconds,
    );

    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });
    let mut stop = shutdown_rx.clone();
    let main_serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<oceanmail_station::lan_tls::PeerAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = stop.wait_for(|v| *v).await;
    });
    // The LAN listener is required when configured: if it ends on its own
    // (not by shutdown), the process exits non-zero so systemd restarts it,
    // rather than running on without it.
    match lan_task {
        None => main_serve.await?,
        Some(mut lan) => {
            let main_serve = main_serve.into_future();
            tokio::pin!(main_serve);
            tokio::select! {
                r = &mut main_serve => {
                    r?;
                    let _ = (&mut lan).await;
                }
                r = &mut lan => {
                    if !*shutdown_rx.borrow() {
                        let why = match r {
                            Ok(Ok(())) => "returned".to_string(),
                            Ok(Err(e)) => e.to_string(),
                            Err(e) => e.to_string(),
                        };
                        return Err(io::Error::other(format!("TLS LAN listener stopped: {why}")).into());
                    }
                    // Intentional shutdown: let the loopback listener drain too.
                    main_serve.await?;
                }
            }
        }
    }

    Ok(())
}

fn poll_seconds(name: &str, default: u64) -> Result<u64, AnyError> {
    let value = env::var(name).ok();
    parse_positive_seconds(name, value.as_deref(), default)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e).into())
}

fn queue_poll_interval_seconds() -> Result<u64, AnyError> {
    poll_seconds("OCEANMAIL_QUEUE_POLL_SECONDS", 5)
}

fn radio_poll_interval_seconds() -> Result<u64, AnyError> {
    poll_seconds("OCEANMAIL_RIGCTLD_POLL_SECONDS", 10)
}

async fn queue_observer_loop(
    state: AppState,
    status: Arc<RwLock<QueueObserverStatus>>,
    poll_interval_seconds: u64,
) {
    let mut ticker = interval(Duration::from_secs(poll_interval_seconds));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        ticker.tick().await;
        let attempted_at = now_unix();
        {
            let mut current = status.write().await;
            current.last_attempt_at_unix = Some(attempted_at);
        }

        match observe_postfix_once(&state).await {
            Ok((observed_at, entry_count)) => {
                let mut current = status.write().await;
                current.last_success_at_unix = Some(observed_at);
                current.last_observed_entry_count = Some(entry_count);
                current.consecutive_failures = 0;
                current.last_error = None;
            }
            Err(err) => {
                let message = err.to_string();
                eprintln!("queue observer poll failed: {message}");
                let mut current = status.write().await;
                current.consecutive_failures = current.consecutive_failures.saturating_add(1);
                current.last_error = Some(message);
            }
        }
    }
}

async fn observe_postfix_once(state: &AppState) -> Result<(i64, usize), AnyError> {
    // Bounded: a hung postqueue is killed and counts as a failed
    // observation; nothing is reconciled from it (station #45).
    let output = run_postqueue(&state.postqueue_path, POSTQUEUE_TIMEOUT).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(io::Error::other(format!(
            "{} -j exited with {}{}",
            state.postqueue_path.display(),
            output.status,
            if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            }
        ))
        .into());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let entries = parse_postqueue_json_lines(&stdout, &state.station.station_id)
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))?;
    let observed_at = now_unix();
    reconcile_outbound_snapshot(&state.state_db_path, &entries, observed_at)?;

    Ok((observed_at, entries.len()))
}

async fn queue_observer_status(
    Extension(status): Extension<Arc<RwLock<QueueObserverStatus>>>,
) -> Json<QueueObserverStatus> {
    Json(status.read().await.at(now_unix()))
}

async fn storage_security() -> Json<StorageSecurityStatus> {
    Json(StorageSecurityStatus {
        production_storage_ready: false,
        application_storage_encryption: false,
        per_user_key_separation: false,
        host_volume_encryption_verified: false,
        note: "Phase 4 uses laboratory plaintext SQLite state. Production Station storage requires encryption at rest and per-user key separation for private data.",
    })
}

/// Ctrl-C, or SIGTERM from systemd (station #45).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("cannot watch SIGTERM: {e}");
                let _ = signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = signal::ctrl_c().await;
    }
}
