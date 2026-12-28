use super::*;
use crate::submission::{decide_for, PolicyDecision};
use std::collections::{BTreeSet, HashMap};
use std::fs;

fn temp_db() -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("oceanmail-senders-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let db = root.join("station.db");
    (root, db)
}

fn grant(kind: SenderKind, address: &str) -> SenderGrant {
    SenderGrant {
        kind,
        address: address.to_string(),
    }
}

/// A Postfix policy request from the sender restrictions.
fn sender_check(login: &str, sender: &str) -> HashMap<String, String> {
    HashMap::from([
        ("request".to_string(), "smtpd_access_policy".to_string()),
        ("protocol_state".to_string(), "RCPT".to_string()),
        (
            "policy_context".to_string(),
            SENDER_POLICY_CONTEXT.to_string(),
        ),
        ("sasl_username".to_string(), login.to_string()),
        ("sender".to_string(), sender.to_string()),
        ("recipient".to_string(), "x@c.test".to_string()),
    ])
}

#[test]
fn addresses_are_normalized_or_refused() {
    assert_eq!(
        normalize_address(" Ship@B.Test ").as_deref(),
        Some("ship@b.test")
    );
    assert_eq!(
        normalize_address("captain+watch@b.test").as_deref(),
        Some("captain+watch@b.test")
    );
    for bad in [
        "",
        "ship",
        "@b.test",
        "ship@",
        "ship@localhost",
        "ship@.b.test",
        "ship@b.test.",
        "a b@b.test",
        "ship@b_test.x",
        "ship@b.test@c.test",
    ] {
        assert_eq!(normalize_address(bad), None, "{bad}");
    }
}

#[test]
fn grants_are_replaced_listed_and_checked() {
    let (root, db) = temp_db();
    // No table yet: nothing is granted, and nothing is created.
    Connection::open(&db).unwrap();
    assert!(!sender_granted(&db, "alice", "ship@b.test").unwrap());

    let stored = set_sender_grants(
        &db,
        "alice",
        &[
            grant(SenderKind::Vessel, "Ship@B.test"),
            grant(SenderKind::Role, "captain@b.test"),
        ],
        "admin",
        10,
    )
    .unwrap();
    assert_eq!(
        stored,
        vec![
            grant(SenderKind::Role, "captain@b.test"),
            grant(SenderKind::Vessel, "ship@b.test"),
        ]
    );
    assert!(sender_granted(&db, "alice", "SHIP@b.test").unwrap());
    assert!(sender_granted(&db, "alice", "captain@b.test").unwrap());
    // Exact addresses only, and only for the account granted.
    assert!(!sender_granted(&db, "alice", "ship+x@b.test").unwrap());
    assert!(!sender_granted(&db, "alice", "galley@b.test").unwrap());
    assert!(!sender_granted(&db, "bob", "ship@b.test").unwrap());
    assert!(!sender_granted(&db, "alice", "not an address").unwrap());

    // Replacing takes away what is not named.
    set_sender_grants(
        &db,
        "alice",
        &[grant(SenderKind::Role, "captain@b.test")],
        "admin",
        11,
    )
    .unwrap();
    assert!(!sender_granted(&db, "alice", "ship@b.test").unwrap());
    set_sender_grants(&db, "alice", &[], "admin", 12).unwrap();
    assert!(load_sender_grants(&db, "alice").unwrap().is_empty());

    // Refused: a bad account, a bad or repeated address, too many grants.
    assert_eq!(
        set_sender_grants(&db, "al ice", &[], "admin", 13),
        Err(SenderGrantError::InvalidAccount)
    );
    assert_eq!(
        set_sender_grants(&db, "alice", &[grant(SenderKind::Role, "x")], "admin", 13),
        Err(SenderGrantError::InvalidAddress)
    );
    assert_eq!(
        set_sender_grants(
            &db,
            "alice",
            &[
                grant(SenderKind::Role, "a@b.test"),
                grant(SenderKind::Vessel, "A@b.test")
            ],
            "admin",
            13
        ),
        Err(SenderGrantError::InvalidAddress)
    );
    let many: Vec<SenderGrant> = (0..=MAX_SENDER_GRANTS)
        .map(|i| grant(SenderKind::Role, &format!("r{i}@b.test")))
        .collect();
    assert_eq!(
        set_sender_grants(&db, "alice", &many, "admin", 13),
        Err(SenderGrantError::TooMany)
    );
    let _ = fs::remove_dir_all(root);
}

/// AC 6: a kind of traffic this Station has no grant kind for is refused,
/// even if a row naming it is in the database.
#[test]
fn a_grant_of_an_unknown_kind_grants_nothing() {
    let (root, db) = temp_db();
    set_sender_grants(&db, "alice", &[], "admin", 10).unwrap();
    Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO account_sender_grants VALUES ('alice', 'sos@b.test', 'emergency', 'x', 1)",
            [],
        )
        .unwrap();
    assert!(!sender_granted(&db, "alice", "sos@b.test").unwrap());
    assert!(load_sender_grants(&db, "alice").unwrap().is_empty());
    assert_eq!(
        decide_for(
            &db,
            &BTreeSet::new(),
            &sender_check("alice", "sos@b.test"),
            20
        ),
        PolicyDecision::Dunno
    );
    // And the API refuses to store it.
    assert!(serde_json::from_value::<SenderGrant>(
        json!({"kind": "emergency", "address": "sos@b.test"})
    )
    .is_err());
    let _ = fs::remove_dir_all(root);
}

/// AC 5 and 7: sending as the vessel needs the admin's grant to the
/// person's account, checked at submission whatever device sends.
#[test]
fn the_policy_service_permits_only_a_granted_sender_in_the_sender_check() {
    let (root, db) = temp_db();
    let local = BTreeSet::from(["b.test".to_string()]);
    let decide = |request: &HashMap<String, String>| decide_for(&db, &local, request, 1_000);

    // Ungranted: DUNNO, so Postfix's reject_sender_login_mismatch refuses
    // the vessel address. The login's own address is DUNNO too, and passes
    // that check.
    assert_eq!(
        decide(&sender_check("alice", "ship@b.test")),
        PolicyDecision::Dunno
    );
    assert_eq!(
        decide(&sender_check("alice", "alice@b.test")),
        PolicyDecision::Dunno
    );

    set_sender_grants(
        &db,
        "alice",
        &[grant(SenderKind::Vessel, "ship@b.test")],
        "admin",
        900,
    )
    .unwrap();
    let granted = decide(&sender_check("alice", "ship@b.test"));
    assert_eq!(granted, PolicyDecision::PermitGrantedSender);
    assert_eq!(granted.action(), "action=OK");
    // Another login, or another address: still DUNNO.
    assert_eq!(
        decide(&sender_check("bob", "ship@b.test")),
        PolicyDecision::Dunno
    );
    assert_eq!(
        decide(&sender_check("alice", "captain@b.test")),
        PolicyDecision::Dunno
    );
    // Outside the sender restrictions an OK is never given: the same
    // request from the recipient restrictions is not permitted.
    let mut recipient_check = sender_check("alice", "ship@b.test");
    recipient_check.remove("policy_context");
    assert_eq!(decide(&recipient_check), PolicyDecision::Dunno);
    // No login: nothing is granted.
    assert_eq!(
        decide(&sender_check("", "ship@b.test")),
        PolicyDecision::Dunno
    );

    // An account that has left this Station sends nothing, grant or not.
    crate::account_grants::set_departure(&db, "alice", 950, Some(7), "admin", 900).unwrap();
    assert_eq!(
        decide(&sender_check("alice", "ship@b.test")),
        PolicyDecision::RejectDeparted
    );
    let _ = fs::remove_dir_all(root);
}

fn admin_state(db: &Path) -> (SendingGrantState, PathBuf) {
    let dir = std::env::temp_dir().join(format!("oceanmail-senders-auth-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("auth.json");
    let credential = |token: char, user: &str, permissions: &[&str]| {
        json!({
            "token": token.to_string().repeat(64), "user_id": user, "role": "admin",
            "permissions": permissions, "device_id": format!("dev-{user}"),
            "device_trusted": true, "account_grants": [],
            "expires_at_unix": 9_999_999_999i64
        })
    };
    let config = json!({"laboratory_only": true, "credentials": [
        credential('a', "admin", &["station_admin"]),
        credential('b', "crew", &["station_status_read"]),
    ]});
    fs::write(&file, config.to_string()).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let auth = LabAuth::from_runtime_file("station-a".into(), Some(&file)).unwrap();
    (
        SendingGrantState {
            auth,
            db_path: db.to_path_buf(),
        },
        dir,
    )
}

fn bearer(token: char) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {}", token.to_string().repeat(64))
            .parse()
            .unwrap(),
    );
    headers
}

async fn body(response: Response) -> (StatusCode, serde_json::Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn only_an_admin_sets_sender_grants() {
    let (root, db) = temp_db();
    let (state, dir) = admin_state(&db);
    let put = |token: char, value: serde_json::Value| {
        let state = state.clone();
        async move {
            body(
                replace(
                    State(state),
                    ApiPath("alice".to_string()),
                    bearer(token),
                    Ok(Json(serde_json::from_value(value).unwrap())),
                )
                .await,
            )
            .await
        }
    };
    let senders = json!({"senders": [{"kind": "vessel", "address": "ship@b.test"}]});
    // A device without station_admin cannot grant itself the vessel.
    assert_eq!(put('b', senders.clone()).await.0, StatusCode::FORBIDDEN);
    assert!(load_sender_grants(&db, "alice").unwrap().is_empty());
    assert_eq!(
        body(list(State(state.clone()), ApiPath("alice".into()), bearer('b')).await)
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    let (status, value) = put('a', senders).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["senders"][0]["address"], "ship@b.test");
    let (status, value) =
        body(list(State(state.clone()), ApiPath("alice".into()), bearer('a')).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        value["senders"],
        json!([{"kind": "vessel", "address": "ship@b.test"}])
    );
    // A bad address is refused and changes nothing.
    let (status, _) = put('a', json!({"senders": [{"kind": "role", "address": "x"}]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(load_sender_grants(&db, "alice").unwrap().len(), 1);
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(root);
}
