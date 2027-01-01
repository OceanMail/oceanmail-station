use axum::{extract::Extension, routing::get, Json};
use oceanmail_station::account_grants::{
    build_account_grant_router, parse_imap_verify_addr, AccountGrantState,
};
use oceanmail_station::auth::{build_auth_router, LabAuth};
use oceanmail_station::delivery_approval::api as approval_api;
use oceanmail_station::devices::{
    build_device_router, DeviceApiState, DeviceRegistry, ListenerKind,
};
use oceanmail_station::lan_tls::{
    default_tls_dir, ensure_tls_material, parse_sans, station_dns_name, TlsListener,
    DEFAULT_STATION_DOMAIN,
};
use oceanmail_station::ocp::{OcpConfig, OcpMode};
use oceanmail_station::radio_observer::{
    parse_rigctld_addr, radio_observer_loop, RadioObservation, SharedRadioObservation,
};
use oceanmail_station::sending_grants::{build_sending_grant_router, SendingGrantState};
use oceanmail_station::status_api::{build_status_router, StatusApiState};
use oceanmail_station::status_summary::{
    build_status_summary_router, QueueObserverReport, QueueObserverStatus, StatusSummaryState,
};
use oceanmail_station::{
    build_health_router, build_router, default_state_db_path, default_station_name,
    initialize_station, now_unix, parse_loopback_bind, parse_postqueue_json_lines,
    reconcile_outbound_snapshot, require_station_status_read, AnyError, AppState,
};
use serde::Serialize;
use std::{env, io, path::PathBuf, sync::Arc};
use tokio::{
    net::TcpListener,
    process::Command,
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

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    let bind_value = env::var("OCEANMAIL_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let bind = parse_loopback_bind(&bind_value)?;

    // Provisional scheduler/repair/radio-borrow values (docs/STATION_POLICY_DEFAULTS.md).
    // A bad override stops the daemon here, naming the variable.
    let policy = oceanmail_station::station_policy::StationPolicy::from_env()?;

    let db_path = default_state_db_path();
    let station_name = default_station_name();
    let station = initialize_station(&db_path, &station_name)?;
    // Create the scheduler/repair tables and load them once. A failed load is
    // "state unknown", never empty; nothing dispatches from it yet.
    let scheduling_state = oceanmail_station::scheduling_state::open(&db_path, policy.repair)?;
    // Only runtime-provisioned laboratory credentials; never stored in Station SQLite.
    // parse_loopback_bind above remains mandatory even when auth is configured.
    // Station #188: the file is honoured only when OCEANMAIL_LAB_MODE=1.
    // Packaged builds never set it, so a stray OCEANMAIL_LAB_AUTH_FILE there
    // is ignored with a warning and no lab bearer is accepted.
    let lab_auth_file = lab_auth_file(
        env::var_os("OCEANMAIL_LAB_MODE"),
        env::var_os("OCEANMAIL_LAB_AUTH_FILE"),
    )?;
    let auth = LabAuth::from_runtime_file(station.station_id.clone(), lab_auth_file.as_deref())?;
    // ADR-013 paired devices: public keys in Station SQLite, tokens in memory.
    // Code lifetime and waiting time (station #769), tunable by environment.
    let pairing_limits = oceanmail_station::devices::PairingLimits::from_env()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let registry = DeviceRegistry::new(db_path.clone(), station.station_id.clone())?
        .with_limits(pairing_limits);
    let auth = auth.with_devices(registry.clone());

    let postqueue_path = env::var("OCEANMAIL_POSTQUEUE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/sbin/postqueue"));
    let poll_interval_seconds = positive_seconds_env("OCEANMAIL_QUEUE_POLL_SECONDS", 5)?;
    let postqueue_timeout = Duration::from_secs(positive_seconds_env(
        "OCEANMAIL_POSTQUEUE_TIMEOUT_SECONDS",
        DEFAULT_POSTQUEUE_TIMEOUT_SECONDS,
    )?);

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
        postqueue_timeout,
    ));

    // ADR-015 §5: purge each departed account at the end of its grace.
    // Checked at start (a purge cut short resumes here) and then hourly.
    let purge_check_seconds = positive_seconds_env("OCEANMAIL_PURGE_CHECK_SECONDS", 3600)?;
    tokio::spawn(purge_loop(db_path.clone(), purge_check_seconds));

    let radio: SharedRadioObservation = match env::var("OCEANMAIL_RIGCTLD_ADDR") {
        Ok(value) => {
            // Fail startup on a bad or non-loopback address rather than
            // silently reporting "not configured".
            let address = parse_rigctld_addr(&value)?;
            let seconds = positive_seconds_env("OCEANMAIL_RIGCTLD_POLL_SECONDS", 10)?;
            let radio = Arc::new(RwLock::new(RadioObservation::configured(address, seconds)));
            tokio::spawn(radio_observer_loop(address, radio.clone(), seconds));
            radio
        }
        Err(_) => Arc::new(RwLock::new(RadioObservation::not_configured())),
    };

    // In-daemon OCP responder (lab): off by default. The Station's mail path
    // is oceanmail-ocp.service, not this. A bad OCP setting fails startup
    // rather than silently enabling or disabling it.
    let ocp = OcpConfig::from_env(db_path.parent().unwrap_or(std::path::Path::new(".")))
        .map_err(io::Error::other)?;
    match ocp.mode {
        OcpMode::Off => {
            eprintln!("OCP 0.1 in-daemon responder: off (mail goes through oceanmail-ocp.service)")
        }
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

    // Station #725 and #804: which addresses are accounts here, for the
    // recipient check and the sender grants: the mail domain in
    // station.conf (OCEANMAIL_STATION_CONF, default /etc/oceanmail/station.conf).
    let conf = env::var("OCEANMAIL_STATION_CONF")
        .unwrap_or_else(|_| "/etc/oceanmail/station.conf".to_string());
    let local_domains: std::collections::BTreeSet<String> = std::fs::read_to_string(&conf)
        .ok()
        .map(|text| oceanmail_station::submission::submission_local_domains(&text))
        .unwrap_or_default();
    if local_domains.is_empty() {
        eprintln!(
            "sender grants: off: no mail_domain in {conf}, so an account's own address \
             cannot be told apart; the senders API stores none and none is honoured"
        );
    }

    // ADR-013 §5: Postfix policy service recording the SMTP AUTH account of
    // each submitted message. Unix socket, Postfix uid only; always DUNNO.
    if let Some(value) = env::var_os("OCEANMAIL_SUBMISSION_POLICY_SOCKET") {
        let allowed_uid = oceanmail_station::submission::postfix_uid()?;
        let listener = oceanmail_station::submission::bind_policy_socket(&PathBuf::from(value))?;
        if local_domains.is_empty() {
            eprintln!(
                "submission policy: no mail_domain in {conf}: recipients who have left this \
                 Station are not refused at submission"
            );
        } else {
            eprintln!(
                "submission policy: recipients in {local_domains:?} who have left this Station \
                 are refused at submission"
            );
        }
        tokio::spawn(oceanmail_station::submission::serve_policy(
            listener,
            allowed_uid,
            db_path.clone(),
            local_domains.clone(),
        ));
    }

    // ADR-013 §1: optional TLS listener for crew devices on the vessel
    // network. Fails startup on bad configuration rather than falling back.
    let lan = match env::var("OCEANMAIL_LAN_TLS_BIND") {
        Ok(value) => {
            let address: std::net::SocketAddr = value.parse()?;
            let sans = parse_sans(&env::var("OCEANMAIL_TLS_SANS").unwrap_or_default())?;
            let domain = env::var("OCEANMAIL_STATION_DOMAIN")
                .unwrap_or_else(|_| DEFAULT_STATION_DOMAIN.to_string());
            let station_dns = station_dns_name(&station.station_name, &domain);
            let material = ensure_tls_material(
                &default_tls_dir(&db_path),
                &station.station_id,
                station_dns.as_deref(),
                sans,
            )?;
            if !material.ca_name_constrained {
                eprintln!(
                    "lan_tls: the Station CA predates name constraints (station #53) and can \
                     vouch for any name; a new CA (and re-pairing) is needed to constrain it"
                );
            }
            if let Some(note) = &material.ca_name_note {
                eprintln!("lan_tls: {note}");
            }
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
    // Read-only: the status API reads the OCP spool records, never writes.
    let ocp_state_dir = oceanmail_station::status_api::ocp_state_dir_from_env();
    let sender_local_domains = std::sync::Arc::new(local_domains);
    let authenticated_router = |auth: LabAuth| {
        build_auth_router(auth.clone())
            .merge(build_account_grant_router(AccountGrantState::new(
                auth.clone(),
                db_path.clone(),
                imap_verifier.clone(),
            )))
            .merge(build_status_router(StatusApiState {
                db_path: db_path.clone(),
                ocp_state_dir: ocp_state_dir.clone(),
                auth: auth.clone(),
                radio: radio.clone(),
                queue: observer_status.clone(),
            }))
            .merge(approval_api::build_approval_router(
                approval_api::ApprovalApiState::new(auth.clone(), db_path.clone()),
            ))
            .merge(build_sending_grant_router(SendingGrantState {
                auth: auth.clone(),
                db_path: db_path.clone(),
                local_domains: sender_local_domains.clone(),
                system_account: oceanmail_station::sending_grants::system_account,
            }))
            .merge(build_device_router(DeviceApiState {
                auth,
                registry: registry.clone(),
                db_path: db_path.clone(),
                ca_sha256: ca_sha256.clone(),
            }))
    };
    // The LAN listener gets authenticated routes only (plus health). The
    // loopback diagnostics below are never mounted there.
    let loopback_auth = auth.clone();
    let authenticated = authenticated_router(auth);

    // Stop signal for the LAN listener, and its task, so a failed LAN
    // listener stops the whole process (systemd restarts it) instead of
    // leaving a Station that looks healthy on loopback only.
    let (stop_lan, lan_stop) = watch::channel(false);
    let mut lan_task = None;
    if let Some((address, material)) = lan {
        let listener = TlsListener::bind(address, material.server_config.clone()).await?;
        eprintln!(
            "oceanmail-station TLS LAN listener on https://{} ca_sha256={}",
            axum::serve::Listener::local_addr(&listener)?,
            material.ca_sha256
        );
        // SW-01: the crew-device pairing screen is served here only, so it is
        // reached over TLS and never over plain HTTP. Its page names
        // no Station-management route; the M0 operator UI stays loopback only.
        // Station #192: tag the listener, so a pairing records `lan_tls`
        // from the listener and not from the peer address.
        let lan_app = build_health_router(state.clone())
            .merge(authenticated_router(lan_auth))
            .merge(oceanmail_station::pairing_ui::build_pairing_ui_router())
            // Station #784: the administrator's page. It names management
            // routes, which are admin-only here as everywhere.
            .merge(oceanmail_station::pairing_screens::build_admin_router())
            .layer(Extension(ListenerKind::LanTls));
        let mut stop = lan_stop.clone();
        lan_task = Some(tokio::spawn(async move {
            let service = lan_app
                .into_make_service_with_connect_info::<oceanmail_station::lan_tls::PeerAddr>();
            axum::serve(listener, service)
                .with_graceful_shutdown(async move {
                    let _ = stop.wait_for(|stopped| *stopped).await;
                })
                .await
        }));
    }

    // Station #116: loopback diagnostics need a StationStatusRead credential.
    // Only /api/v1/health is public.
    let diagnostics = axum::Router::new()
        .route("/api/v1/security/storage", get(storage_security))
        .route(
            "/api/v1/queues/outbound/observer",
            get(queue_observer_status),
        )
        // Station #322: status-bar summary (Internet, Radio, Grid, queued).
        .merge(build_status_summary_router(StatusSummaryState {
            radio: radio.clone(),
            ocp_state_dir: ocp_state_dir.clone(),
            queue: observer_status.clone(),
        }))
        .route_layer(axum::middleware::from_fn_with_state(
            loopback_auth.clone(),
            require_station_status_read,
        ));
    let app = build_router(state, loopback_auth)
        .merge(authenticated)
        .merge(diagnostics)
        // Station web UI preview (M0): static page that reads the routes
        // above with the operator's credential. Loopback only, never on the
        // LAN listener; serving the page grants nothing.
        .merge(oceanmail_station::web_ui::build_web_ui_router())
        // Station #784: "Pair device" on the Station's own display.
        .merge(oceanmail_station::pairing_screens::build_display_router())
        .layer(Extension(observer_status))
        .layer(Extension(ListenerKind::Loopback))
        // Host/Origin guard for the loopback listener (station #11). Not
        // authentication; every route but health also checks credentials.
        .layer(axum::middleware::from_fn(oceanmail_station::loopback_guard));

    let listener = TcpListener::bind(bind).await?;
    eprintln!("oceanmail-station {}", policy.summary());
    eprintln!("oceanmail-station {}", scheduling_state.summary());
    eprintln!(
        "oceanmail-station {} listening on http://{} station_id={} state_db={} postqueue={} queue_poll_seconds={} production_storage_ready=false application_storage_encryption=false per_user_key_separation=false",
        env!("CARGO_PKG_VERSION"),
        bind,
        station.station_id,
        db_path.display(),
        postqueue_path.display(),
        poll_interval_seconds,
    );

    let (lan_ended_tx, lan_ended) = tokio::sync::oneshot::channel::<()>();
    let lan_task = lan_task.map(|task| {
        tokio::spawn(async move {
            let result = task.await;
            let _ = lan_ended_tx.send(());
            result
        })
    });
    let lan_unexpected = async move {
        if lan_ended.await.is_err() {
            // No LAN listener: never resolves.
            std::future::pending::<()>().await;
        }
    };
    let lan_stopped_unexpectedly = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = lan_stopped_unexpectedly.clone();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<oceanmail_station::lan_tls::PeerAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::select! {
            _ = shutdown_signal() => {}
            _ = lan_unexpected => {
                eprintln!("TLS LAN listener stopped unexpectedly; shutting down");
                stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    })
    .await?;

    let _ = stop_lan.send(true);
    if let Some(task) = lan_task {
        match task.await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => eprintln!("TLS LAN listener error: {err}"),
            Ok(Err(err)) | Err(err) => eprintln!("TLS LAN listener task failed: {err}"),
        }
    }
    if lan_stopped_unexpectedly.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(io::Error::other("TLS LAN listener stopped unexpectedly").into());
    }
    Ok(())
}

/// Warning logged when `OCEANMAIL_LAB_AUTH_FILE` is set outside lab mode.
const LAB_AUTH_IGNORED_WARNING: &str = "warning: OCEANMAIL_LAB_AUTH_FILE is set but OCEANMAIL_LAB_MODE is not 1; ignoring it (laboratory bearer credentials are off outside lab mode)";

/// The laboratory bearer file to load, given `OCEANMAIL_LAB_MODE` and
/// `OCEANMAIL_LAB_AUTH_FILE` (station #188). Lab mode is exactly `1`; unset
/// means a normal (packaged) Station, where a set auth file is ignored with a
/// logged warning. Any other lab-mode value is a startup error rather than a
/// guess.
fn lab_auth_file(
    lab_mode: Option<std::ffi::OsString>,
    auth_file: Option<std::ffi::OsString>,
) -> Result<Option<PathBuf>, AnyError> {
    let lab_mode = match lab_mode {
        None => false,
        Some(value) if value == "1" => true,
        Some(value) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("OCEANMAIL_LAB_MODE must be 1 or unset, got {value:?}"),
            )
            .into())
        }
    };
    match auth_file {
        Some(path) if lab_mode => Ok(Some(PathBuf::from(path))),
        Some(_) => {
            eprintln!("{LAB_AUTH_IGNORED_WARNING}");
            Ok(None)
        }
        None => Ok(None),
    }
}

/// `postqueue -j` normally answers in well under a second.
const DEFAULT_POSTQUEUE_TIMEOUT_SECONDS: u64 = 30;

/// A positive whole number of seconds from `name`, or `default` when unset.
/// A set but malformed or zero value is a startup error, not a silent default.
fn positive_seconds_env(name: &str, default: u64) -> Result<u64, AnyError> {
    match env::var(name) {
        Err(env::VarError::NotPresent) => Ok(default),
        Err(err) => {
            Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{name}: {err}")).into())
        }
        Ok(value) => match value.trim().parse::<u64>() {
            Ok(seconds) if seconds > 0 => Ok(seconds),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} must be a positive whole number of seconds, got {value:?}"),
            )
            .into()),
        },
    }
}

async fn purge_loop(db_path: PathBuf, seconds: u64) {
    let mut ticker = interval(Duration::from_secs(seconds));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let db = db_path.clone();
        let now = now_unix();
        let result = tokio::task::spawn_blocking(move || {
            oceanmail_station::account_grants::run_due_purges(&db, now)
        })
        .await;
        match result {
            Ok(Ok(purged)) => {
                for record in purged {
                    eprintln!(
                        "account purge: {} departure_at_unix={} grants_removed={}",
                        record.account_id, record.departure_at_unix, record.grants_removed
                    );
                }
            }
            // Retried at the next check; each stage is committed on its own.
            Ok(Err(err)) => eprintln!("account purge failed, retrying next check: {err}"),
            Err(err) => eprintln!("account purge task failed, retrying next check: {err}"),
        }
    }
}

async fn queue_observer_loop(
    state: AppState,
    status: Arc<RwLock<QueueObserverStatus>>,
    poll_interval_seconds: u64,
    postqueue_timeout: Duration,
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

        match observe_postfix_once(&state, postqueue_timeout).await {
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

/// One `postqueue -j` snapshot. A child that runs past `deadline` is killed
/// (and reaped by tokio) and the attempt is a failed observation: nothing is
/// reconciled from a partial snapshot.
async fn observe_postfix_once(
    state: &AppState,
    deadline: Duration,
) -> Result<(i64, usize), AnyError> {
    let child = Command::new(&state.postqueue_path)
        .arg("-j")
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(deadline, child).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "{} -j timed out after {} s",
                state.postqueue_path.display(),
                deadline.as_secs()
            ),
        )
    })??;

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
) -> Json<QueueObserverReport> {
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

/// Ctrl-C, or SIGTERM from systemd.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(err) => {
                eprintln!("cannot listen for SIGTERM: {err}");
                let _ = signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod lab_mode_tests {
    use super::lab_auth_file;
    use std::{ffi::OsString, path::PathBuf};

    fn os(value: &str) -> Option<OsString> {
        Some(OsString::from(value))
    }

    #[test]
    fn auth_file_is_used_only_in_lab_mode() {
        assert_eq!(
            lab_auth_file(os("1"), os("/run/lab.json")).unwrap(),
            Some(PathBuf::from("/run/lab.json"))
        );
        assert_eq!(lab_auth_file(None, os("/run/lab.json")).unwrap(), None);
        assert_eq!(lab_auth_file(os("1"), None).unwrap(), None);
        assert_eq!(lab_auth_file(None, None).unwrap(), None);
    }

    #[test]
    fn other_lab_mode_values_fail_startup() {
        for value in ["0", "true", "yes", " 1", ""] {
            assert!(
                lab_auth_file(os(value), os("/run/lab.json")).is_err(),
                "{value:?}"
            );
        }
    }
}
