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

/// No system account in tests: accounts come from the database alone,
/// unless a test names its own.
fn no_system_account(_: &str) -> bool {
    false
}

fn b_test() -> &'static BTreeSet<String> {
    static DOMAINS: std::sync::OnceLock<BTreeSet<String>> = std::sync::OnceLock::new();
    DOMAINS.get_or_init(|| BTreeSet::from(["b.test".to_string()]))
}

/// The Station's accounts with `b.test` as its mail domain.
fn here() -> LocalAccounts<'static> {
    LocalAccounts {
        domains: b_test(),
        system: no_system_account,
    }
}

/// bob is an account here: the database names him (a paired device's
/// account grant).
fn bob_has_a_device(db: &Path) {
    let connection = Connection::open(db).unwrap();
    crate::account_grants::initialize_account_grant_schema(&connection).unwrap();
    connection
        .execute(
            "INSERT INTO device_account_grants VALUES ('dev-bob', 'Bob', '[]', 5)",
            [],
        )
        .unwrap();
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
    assert!(!sender_granted(&db, here(), "alice", "ship@b.test").unwrap());

    let stored = set_sender_grants(
        &db,
        here(),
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
    assert!(sender_granted(&db, here(), "alice", "SHIP@b.test").unwrap());
    assert!(sender_granted(&db, here(), "alice", "captain@b.test").unwrap());
    // Exact addresses only, and only for the account granted.
    assert!(!sender_granted(&db, here(), "alice", "ship+x@b.test").unwrap());
    assert!(!sender_granted(&db, here(), "alice", "galley@b.test").unwrap());
    assert!(!sender_granted(&db, here(), "bob", "ship@b.test").unwrap());
    assert!(!sender_granted(&db, here(), "alice", "not an address").unwrap());

    // Replacing takes away what is not named.
    set_sender_grants(
        &db,
        here(),
        "alice",
        &[grant(SenderKind::Role, "captain@b.test")],
        "admin",
        11,
    )
    .unwrap();
    assert!(!sender_granted(&db, here(), "alice", "ship@b.test").unwrap());
    set_sender_grants(&db, here(), "alice", &[], "admin", 12).unwrap();
    assert!(load_sender_grants(&db, "alice").unwrap().is_empty());

    // Refused: a bad account, a bad or repeated address, too many grants.
    assert_eq!(
        set_sender_grants(&db, here(), "al ice", &[], "admin", 13),
        Err(SenderGrantError::InvalidAccount)
    );
    assert_eq!(
        set_sender_grants(
            &db,
            here(),
            "alice",
            &[grant(SenderKind::Role, "x")],
            "admin",
            13
        ),
        Err(SenderGrantError::InvalidAddress)
    );
    assert_eq!(
        set_sender_grants(
            &db,
            here(),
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
        set_sender_grants(&db, here(), "alice", &many, "admin", 13),
        Err(SenderGrantError::TooMany)
    );
    let _ = fs::remove_dir_all(root);
}

/// AC 6: a kind of traffic this Station has no grant kind for is refused,
/// even if a row naming it is in the database.
#[test]
fn a_grant_of_an_unknown_kind_grants_nothing() {
    let (root, db) = temp_db();
    set_sender_grants(&db, here(), "alice", &[], "admin", 10).unwrap();
    Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO account_sender_grants VALUES ('alice', 'sos@b.test', 'emergency', 'x', 1)",
            [],
        )
        .unwrap();
    assert!(!sender_granted(&db, here(), "alice", "sos@b.test").unwrap());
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
        here(),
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
            local_domains: Arc::new(b_test().clone()),
            system_account: |login| login == "carol",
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
                    ApiPath("alice".into()),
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

/// Station #804: a grant never names a Station account's own address, so
/// it cannot let one account send as another past
/// `reject_sender_login_mismatch`.
#[test]
fn an_account_address_is_never_a_sender_grant() {
    let (root, db) = temp_db();
    bob_has_a_device(&db);
    let refused = |address: &str| {
        set_sender_grants(
            &db,
            here(),
            "alice",
            &[grant(SenderKind::Role, address)],
            "admin",
            10,
        )
    };
    for address in [
        "bob@b.test",
        "BOB+sea@b.test",
        "alice@b.test",
        "alice+x@b.test",
    ] {
        assert_eq!(
            refused(address),
            Err(SenderGrantError::AccountAddress),
            "{address}"
        );
    }
    // A system account (Dovecot's passdb through PAM) is an account too.
    let carol = LocalAccounts {
        domains: b_test(),
        system: |login| login == "carol",
    };
    assert_eq!(
        set_sender_grants(
            &db,
            carol,
            "alice",
            &[grant(SenderKind::Role, "carol@b.test")],
            "admin",
            10
        ),
        Err(SenderGrantError::AccountAddress)
    );
    // A refused list changes nothing, even with good grants in it.
    assert_eq!(
        set_sender_grants(
            &db,
            here(),
            "alice",
            &[
                grant(SenderKind::Vessel, "ship@b.test"),
                grant(SenderKind::Role, "bob@b.test")
            ],
            "admin",
            11
        ),
        Err(SenderGrantError::AccountAddress)
    );
    assert!(load_sender_grants(&db, "alice").unwrap().is_empty());
    // A real role address, and bob's login in another Station's domain,
    // are still granted.
    set_sender_grants(
        &db,
        here(),
        "alice",
        &[
            grant(SenderKind::Role, "captain@b.test"),
            grant(SenderKind::Role, "bob@c.test"),
        ],
        "admin",
        12,
    )
    .unwrap();
    assert!(sender_granted(&db, here(), "alice", "captain@b.test").unwrap());
    assert!(sender_granted(&db, here(), "alice", "bob@c.test").unwrap());
    let _ = fs::remove_dir_all(root);
}

/// Station #804 criterion 2: a row for an account's own address, stored
/// by hand or before the API refused it, grants nothing at submission.
#[test]
fn a_stored_account_address_grants_nothing_at_submission() {
    let (root, db) = temp_db();
    let local = b_test().clone();
    let decide = |request: &HashMap<String, String>| decide_for(&db, &local, request, 1_000);
    set_sender_grants(
        &db,
        here(),
        "alice",
        &[grant(SenderKind::Role, "captain@b.test")],
        "admin",
        10,
    )
    .unwrap();
    bob_has_a_device(&db);
    let connection = Connection::open(&db).unwrap();
    for address in ["bob@b.test", "alice@b.test"] {
        connection
            .execute(
                "INSERT INTO account_sender_grants VALUES ('alice', ?1, 'role', 'x', 1)",
                params![address],
            )
            .unwrap();
    }
    // bob's address: DUNNO, so reject_sender_login_mismatch refuses it.
    assert!(!sender_granted(&db, here(), "alice", "bob@b.test").unwrap());
    assert_eq!(
        decide(&sender_check("alice", "bob@b.test")),
        PolicyDecision::Dunno
    );
    // alice's own: DUNNO too, and Postfix's own check lets it through.
    assert!(!sender_granted(&db, here(), "alice", "alice@b.test").unwrap());
    // The role address is still granted.
    assert_eq!(
        decide(&sender_check("alice", "captain@b.test")),
        PolicyDecision::PermitGrantedSender
    );
    // A system account found by the lookup alone counts the same way.
    connection
        .execute(
            "INSERT INTO account_sender_grants VALUES ('alice', 'carol@b.test', 'role', 'x', 1)",
            [],
        )
        .unwrap();
    assert!(sender_granted(&db, here(), "alice", "carol@b.test").unwrap());
    let carol = LocalAccounts {
        domains: b_test(),
        system: |login| login == "carol",
    };
    assert!(!sender_granted(&db, carol, "alice", "carol@b.test").unwrap());
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn the_api_refuses_another_accounts_address() {
    let (root, db) = temp_db();
    let (state, dir) = admin_state(&db);
    bob_has_a_device(&db);
    let put = |address: &str| {
        let state = state.clone();
        let value = json!({"senders": [
            {"kind": "vessel", "address": "ship@b.test"},
            {"kind": "role", "address": address}
        ]});
        async move {
            body(
                replace(
                    State(state),
                    ApiPath("alice".into()),
                    bearer('a'),
                    Ok(Json(serde_json::from_value(value).unwrap())),
                )
                .await,
            )
            .await
        }
    };
    for address in ["bob@b.test", "alice@b.test", "carol+x@b.test"] {
        let (status, value) = put(address).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{address}");
        assert_eq!(value, json!({"error": "invalid_senders"}));
        assert!(load_sender_grants(&db, "alice").unwrap().is_empty());
    }
    let (status, value) = put("captain@b.test").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["senders"].as_array().unwrap().len(), 2);
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn the_system_lookup_finds_real_accounts_only() {
    assert!(system_account("root"));
    assert!(!system_account("no-such-oceanmail-login-804"));
    assert!(!system_account("nul\0inside"));
}

/// #848 review (Gaeta): each table the Station database names accounts
/// in counts alone, for the store and at submission.
#[test]
fn every_account_table_names_an_account() {
    // A literal list, so dropping a table from ACCOUNT_TABLES fails here.
    let tables = [
        "account_sender_grants",
        "device_account_grants",
        "account_departures",
        "observed_submission_accounts",
    ];
    assert_eq!(ACCOUNT_TABLES, tables);
    for table in tables {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        initialize_sending_grant_schema(&connection).unwrap();
        crate::account_grants::initialize_account_grant_schema(&connection).unwrap();
        crate::submission::initialize_submission_schema(&connection).unwrap();
        let row = match table {
            "account_sender_grants" => {
                "INSERT INTO account_sender_grants VALUES ('Dave', 'ship@b.test', 'vessel', 'x', 1)"
            }
            "device_account_grants" => {
                "INSERT INTO device_account_grants VALUES ('dev-dave', 'Dave', '[]', 1)"
            }
            "account_departures" => {
                "INSERT INTO account_departures VALUES ('Dave', 100, 7, NULL, 'admin', 1)"
            }
            "observed_submission_accounts" => {
                "INSERT INTO observed_submission_accounts(queue_id, account_id, sasl_method, observed_at_unix) VALUES ('4ABC', 'Dave', 'PLAIN', 1)"
            }
            other => panic!("no case for {other}"),
        };
        connection.execute(row, []).unwrap();
        assert_eq!(
            set_sender_grants(
                &db,
                here(),
                "alice",
                &[grant(SenderKind::Role, "dave@b.test")],
                "admin",
                10
            ),
            Err(SenderGrantError::AccountAddress),
            "{table}"
        );
        connection
            .execute(
                "INSERT INTO account_sender_grants VALUES ('alice', 'dave@b.test', 'role', 'x', 1)",
                [],
            )
            .unwrap();
        assert!(
            !sender_granted(&db, here(), "alice", "dave@b.test").unwrap(),
            "{table}"
        );
        let _ = fs::remove_dir_all(root);
    }
}

/// #848 review (Cally): system accounts are case-sensitive, so a login is
/// looked up as written as well as lowercased.
#[test]
fn a_system_account_is_found_in_the_case_written() {
    let (root, db) = temp_db();
    let upper = LocalAccounts {
        domains: b_test(),
        system: |login| login == "Alice",
    };
    assert_eq!(
        set_sender_grants(
            &db,
            upper,
            "bob",
            &[grant(SenderKind::Role, "Alice+x@b.test")],
            "admin",
            10
        ),
        Err(SenderGrantError::AccountAddress)
    );
    // Stored lowercased (by hand, or before): sent as `Alice@`, refused.
    set_sender_grants(&db, here(), "bob", &[], "admin", 10).unwrap();
    Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO account_sender_grants VALUES ('bob', 'alice@b.test', 'role', 'x', 1)",
            [],
        )
        .unwrap();
    assert!(!sender_granted(&db, upper, "bob", "Alice@b.test").unwrap());
    let _ = fs::remove_dir_all(root);
}

/// #848 review (Cally): without a mail domain an account's address cannot
/// be told apart, so the senders API stores no grant and none is honoured.
#[tokio::test]
async fn no_mail_domain_turns_sender_grants_off() {
    let (root, db) = temp_db();
    let none = BTreeSet::new();
    let off = LocalAccounts {
        domains: &none,
        system: no_system_account,
    };
    assert_eq!(
        set_sender_grants(
            &db,
            off,
            "alice",
            &[grant(SenderKind::Vessel, "ship@b.test")],
            "admin",
            10
        ),
        Err(SenderGrantError::NoMailDomain)
    );
    // Taking grants away still works.
    set_sender_grants(&db, off, "alice", &[], "admin", 10).unwrap();
    Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO account_sender_grants VALUES ('alice', 'bob@b.test', 'role', 'x', 1)",
            [],
        )
        .unwrap();
    assert!(sender_granted(&db, here(), "alice", "bob@b.test").unwrap());
    assert!(!sender_granted(&db, off, "alice", "bob@b.test").unwrap());
    assert_eq!(
        decide_for(&db, &none, &sender_check("alice", "bob@b.test"), 20),
        PolicyDecision::Dunno
    );

    let (mut state, dir) = admin_state(&db);
    state.local_domains = Arc::new(BTreeSet::new());
    let value = json!({"senders": [{"kind": "vessel", "address": "ship@b.test"}]});
    let (status, value) = body(
        replace(
            State(state),
            ApiPath("alice".into()),
            bearer('a'),
            Ok(Json(serde_json::from_value(value).unwrap())),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(value, json!({"error": "no_mail_domain"}));
    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(root);
}

/// #894 review (Codex, Adama): a sender grant stored for `Alice` before
/// account ids were lowercased still grants to `alice`, on the read-only
/// check before any migration, and is respelled at the next write. Where a
/// lowercase row exists already, it wins.
#[test]
fn a_grant_stored_in_another_case_still_grants_to_lowercase() {
    let (root, db) = temp_db();
    let connection = Connection::open(&db).unwrap();
    initialize_sending_grant_schema(&connection).unwrap();
    for (account, address, kind) in [
        ("Alice", "ship@b.test", "vessel"),
        ("Alice", "captain@b.test", "role"),
        ("alice", "captain@b.test", "vessel"),
    ] {
        connection
            .execute(
                "INSERT INTO account_sender_grants VALUES (?1, ?2, ?3, 'admin', 1)",
                params![account, address, kind],
            )
            .unwrap();
    }
    assert!(sender_granted(&db, here(), "alice", "ship@b.test").unwrap());
    assert!(sender_granted(&db, here(), "alice", "captain@b.test").unwrap());

    // A write respells the rows: the listing finds both, and the
    // lowercase row's kind is the one kept.
    let listed = load_sender_grants(&db, "alice").unwrap();
    assert_eq!(
        listed,
        vec![
            grant(SenderKind::Vessel, "captain@b.test"),
            grant(SenderKind::Vessel, "ship@b.test"),
        ]
    );
    let spelled: Vec<String> = connection
        .prepare("SELECT DISTINCT account_id FROM account_sender_grants")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(spelled, ["alice"]);
    assert!(sender_granted(&db, here(), "alice", "ship@b.test").unwrap());
    let _ = fs::remove_dir_all(root);
}
