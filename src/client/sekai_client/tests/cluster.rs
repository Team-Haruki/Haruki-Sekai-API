//! Fault injection across a primary and a standby node: real clients, the
//! primary's `/internal/sekai-api` handler and the standby's region router,
//! against stand-in game servers. Pass criteria are login counts, not only
//! eventual success: the login rate is what an egress IP is refused for.
//!
//! - a primary restart while the standby serves: the standby's half-open
//!   probe hands the traffic back without the primary logging in again;
//! - the ping-pong of the two nodes displacing each other's sessions is
//!   ended by the login budgets;
//! - a relogin storm on one node is cut off by its budget;
//! - a primary gated for a stale identity keeps the standby out (it would
//!   fail alike and displace the primary's sessions);
//! - a primary gated with its IP refused still fails over to the standby,
//!   also when a relay shares the ban (403) and another is unreachable:
//!   only a 426 through another route is identity evidence;
//! - a Provider-backed primary (CN/TW/KR on the master) logs in on first
//!   use, not at startup: after a restart each account the standby's probe
//!   uses costs one first-use login, and the rest none.

use std::sync::atomic::AtomicBool;

use axum::response::IntoResponse;

use super::*;
use crate::client::egress::GateReason;
use crate::config::LoginRateConfig;
use crate::telemetry::{names, testing};
use crate::upstream::{build_internal_http_client, InternalApiRequest, RegionRouter};

/// A game that keeps one valid session per account, as the real one does:
/// a login issues a new token and invalidates the account's previous one,
/// so two nodes logging the same account in displace each other. Logins are
/// counted per node (the `X-Node` header each node's config sends).
#[derive(Clone)]
struct DisplacingGame {
    url: String,
    current: Arc<Mutex<HashMap<String, String>>>,
    logins: Arc<Mutex<HashMap<String, usize>>>,
    issued: Arc<AtomicUsize>,
    /// After every answered call the account is logged in "elsewhere".
    displace_after_call: Arc<AtomicBool>,
}

impl DisplacingGame {
    async fn spawn() -> Self {
        let mut game = Self {
            url: String::new(),
            current: Arc::default(),
            logins: Arc::default(),
            issued: Arc::default(),
            displace_after_call: Arc::default(),
        };
        let answering = game.clone();
        let app = Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                let game = answering.clone();
                async move { game.answer(uri.path(), &headers) }
            },
        );
        game.url = spawn_app(app).await.0;
        game
    }

    fn answer(&self, path: &str, headers: &axum::http::HeaderMap) -> AxumResponse<Body> {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let user = path
            .strip_prefix("/api/user/")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or_default()
            .to_string();
        if path.ends_with("/auth") {
            let node = header("x-node").unwrap_or_default();
            *self.logins.lock().entry(node).or_default() += 1;
            let token = format!("{user}-{}", self.issued.fetch_add(1, Ordering::SeqCst));
            self.current.lock().insert(user, token.clone());
            return scripted(200, json!({ "sessionToken": token }));
        }
        let valid = header("x-session-token").is_some_and(|sent| {
            self.current.lock().get(&user).map(String::as_str) == Some(sent.as_str())
        });
        if !valid {
            return scripted(403, json!({}));
        }
        if self.displace_after_call.load(Ordering::SeqCst) {
            self.current.lock().insert(user.clone(), "elsewhere".into());
        }
        scripted(200, json!({ "result": "ok", "user": user }))
    }

    fn logins_of(&self, node: &str) -> usize {
        self.logins.lock().get(node).copied().unwrap_or(0)
    }
}

fn budget(burst: u32) -> LoginRateConfig {
    // Practically no refill within a test.
    LoginRateConfig {
        burst,
        per_minute: 0.001,
    }
}

/// A primary (file accounts `users` in `root`) on `game_url`, initialised:
/// its startup logins are done. Calling it again on the same `root` is a
/// restart of the same node.
async fn primary(
    root: &Path,
    game_url: &str,
    users: &[&str],
    login_rate: LoginRateConfig,
) -> Arc<SekaiClient> {
    let mut config = config(game_url, root);
    config
        .headers
        .insert("X-Node".to_string(), "primary".to_string());
    config.login_rate = login_rate;
    write_accounts(root, users);
    let client = SekaiClient::new(
        ServerRegion::En,
        config,
        None,
        None,
        SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    client.init().await.unwrap();
    Arc::new(client)
}

/// A standby holding the pushed `users` (logged out) on `game_url`.
async fn standby(
    game_url: &str,
    users: &[&str],
    login_rate: LoginRateConfig,
) -> (Arc<SekaiClient>, std::path::PathBuf) {
    let root = temp_dir("cluster_standby");
    let mut config = config(game_url, &root);
    config
        .headers
        .insert("X-Node".to_string(), "standby".to_string());
    config.account_sync.receive = true;
    config.login_rate = login_rate;
    let client = SekaiClient::new(
        ServerRegion::En,
        config,
        None,
        None,
        SekaiClient::build_http_client(None).unwrap(),
        None,
    )
    .await
    .unwrap();
    client.init().await.unwrap();
    let pushed: Vec<JsonValue> = users
        .iter()
        .map(|user| json!({"userId": user, "deviceId": "d", "credential": "c"}))
        .collect();
    client.import_accounts(&pushed, false).await.unwrap();
    (Arc::new(client), root)
}

/// The primary node's `/internal/sekai-api` (the real handler) on the
/// client in its slot; an empty slot answers 502, as a node that is down
/// behind a proxy (a target fault, like a refused connection).
struct PrimaryNode {
    url: String,
    slot: Arc<RwLock<Option<Arc<SekaiClient>>>>,
}

impl PrimaryNode {
    async fn spawn(client: Arc<SekaiClient>) -> Self {
        let slot = Arc::new(RwLock::new(Some(client)));
        let serving = slot.clone();
        let app = Router::new().route(
            sekai_internal::paths::SEKAI_API,
            axum::routing::post(move |axum::Json(req): axum::Json<InternalApiRequest>| {
                let client = serving.read().clone();
                async move {
                    let Some(client) = client else {
                        return StatusCode::BAD_GATEWAY.into_response();
                    };
                    let mut state = crate::test_support::app_state("backend: {}");
                    state.clients.insert(ServerRegion::En, client);
                    crate::api::internal::post_sekai_api(
                        axum::extract::State(Arc::new(state)),
                        axum::Json(req),
                    )
                    .await
                }
            }),
        );
        Self {
            url: spawn_app(app).await.0,
            slot,
        }
    }

    fn down(&self) {
        *self.slot.write() = None;
    }

    fn up(&self, client: Arc<SekaiClient>) {
        *self.slot.write() = Some(client);
    }
}

/// What `client`'s node answers a peer relaying a profile call: the error
/// envelope's kind and its `x-haruki-gate` header.
async fn relayed_error(client: &Arc<SekaiClient>) -> (String, Option<String>) {
    let mut state = crate::test_support::app_state("backend: {}");
    state.clients.insert(ServerRegion::En, client.clone());
    let response = crate::api::internal::post_sekai_api(
        axum::extract::State(Arc::new(state)),
        axum::Json(InternalApiRequest {
            server: "en".to_string(),
            method: "GET".to_string(),
            path: PROFILE.to_string(),
            params: None,
            body: None,
        }),
    )
    .await;
    let gate = response
        .headers()
        .get(sekai_internal::GATE_HEADER)
        .map(|value| value.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let envelope: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(envelope["ok"], false, "{envelope}");
    (envelope["kind"].as_str().unwrap().to_string(), gate)
}

/// The standby's own router: the master first (priority 0), its local
/// client as the fallback (10), as in production.
fn standby_router(standby: &Arc<SekaiClient>, master_url: &str) -> RegionRouter {
    RegionRouter::new(
        ServerRegion::En,
        Some((standby.clone(), 10)),
        &[crate::config::UpstreamConfig {
            url: master_url.to_string(),
            token: "t".to_string(),
            priority: 0,
            name: "master".to_string(),
        }],
        build_internal_http_client().unwrap(),
    )
    .unwrap()
}

// The primary restarts (about 10 s in production) while the standby's
// router keeps calling: the master target fails, its breaker opens and the
// standby serves, logging the accounts in (which displaces the primary's
// sessions). The restarted primary logs every account in at startup, which
// it must anyway (sessions live in memory). Once the breaker's cooldown is
// over the standby's half-open probe reaches the primary, which serves it
// from those startup sessions: no relogin anywhere, and the standby's
// sessions stay unused from then on.
#[tokio::test]
async fn a_restarted_primary_takes_the_standby_traffic_back_without_logging_in_again() {
    let game = DisplacingGame::spawn().await;
    let root = temp_dir("cluster_primary");
    let users = ["10", "11"];
    let first = primary(&root, &game.url, &users, LoginRateConfig::default()).await;
    let node = PrimaryNode::spawn(first).await;
    let (standby, standby_root) = standby(&game.url, &users, LoginRateConfig::default()).await;
    let router = standby_router(&standby, &node.url);
    for _ in 0..2 {
        router.get_game_api(PROFILE, None).await.unwrap();
    }
    assert_eq!(
        (game.logins_of("primary"), game.logins_of("standby")),
        (2, 0)
    );

    // Down: the standby serves, logging each account in on first use.
    node.down();
    for _ in 0..4 {
        let (value, _) = router.get_game_api(PROFILE, None).await.unwrap();
        assert_eq!(value["result"], "ok");
    }
    assert_eq!(router.status()[0].breaker, "open");
    assert_eq!(game.logins_of("standby"), 2);

    // Restarted: the startup logins, then the half-open probe.
    let restarted = primary(&root, &game.url, &users, LoginRateConfig::default()).await;
    assert_eq!(game.logins_of("primary"), 4);
    node.up(restarted);
    router.expire_breakers_for_test();
    for _ in 0..6 {
        let (value, _) = router.get_game_api(PROFILE, None).await.unwrap();
        assert_eq!(value["result"], "ok");
    }
    let master = &router.status()[0];
    assert_eq!((master.breaker, master.consecutive_failures), ("closed", 0));
    assert_eq!(
        (game.logins_of("primary"), game.logins_of("standby")),
        (4, 2),
        "the primary served from its startup sessions; the standby stayed out"
    );
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(standby_root).unwrap();
}

// The standby cannot reach a primary that keeps running (a partition, not a
// restart): the standby's first-use login displaces one of the primary's
// sessions. When the primary is reachable again it logs in only that
// account, once, on its next use: no mass relogin.
#[tokio::test]
async fn a_primary_back_from_a_partition_logs_in_only_the_displaced_account() {
    let game = DisplacingGame::spawn().await;
    let root = temp_dir("cluster_primary");
    let users = ["10", "11", "12"];
    let client = primary(&root, &game.url, &users, LoginRateConfig::default()).await;
    let node = PrimaryNode::spawn(client.clone()).await;
    let (standby, standby_root) = standby(&game.url, &users, LoginRateConfig::default()).await;
    let router = standby_router(&standby, &node.url);
    assert_eq!(game.logins_of("primary"), 3);

    node.down();
    router.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(game.logins_of("standby"), 1);

    node.up(client);
    for _ in 0..6 {
        router.get_game_api(PROFILE, None).await.unwrap();
    }
    assert_eq!(
        (game.logins_of("primary"), game.logins_of("standby")),
        (4, 1),
        "one relogin: the displaced account's"
    );
    assert_eq!(router.status()[0].consecutive_failures, 0);
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(standby_root).unwrap();
}

// While the standby's breaker on the restarted primary is still open, both
// nodes serve the same account: the standby for its callers, the primary for
// its own (Cloud and the trackers call it directly). Each call finds its
// session displaced by the other node's last relogin, so every call logs in
// again: the ping-pong. The budgets end it: once the standby's is spent its
// relogin fails fast, the router hands the call to the primary (last resort
// behind an open breaker), whose session is valid, and the breaker closes.
// From then on only the primary serves and nobody logs in.
#[tokio::test]
async fn the_login_budgets_end_a_displacement_ping_pong() {
    let capture = testing::capture();
    let game = DisplacingGame::spawn().await;
    let root = temp_dir("cluster_primary");
    let users = ["10"];
    let first = primary(&root, &game.url, &users, budget(2)).await;
    let node = PrimaryNode::spawn(first).await;
    let (standby, standby_root) = standby(&game.url, &users, budget(3)).await;
    let router = standby_router(&standby, &node.url);

    node.down();
    for _ in 0..3 {
        router.get_game_api(PROFILE, None).await.unwrap();
    }
    assert_eq!(router.status()[0].breaker, "open");
    assert_eq!(game.logins_of("standby"), 1, "first use: one of 3 spent");

    let restarted = primary(&root, &game.url, &users, budget(2)).await;
    node.up(restarted.clone());
    assert_eq!(game.logins_of("primary"), 2, "two startups");
    for round in 0..12 {
        let (via_standby, _) = router.get_game_api(PROFILE, None).await.unwrap();
        let (direct, _) = restarted.get_game_api(PROFILE, None).await.unwrap();
        assert_eq!(
            (&via_standby["result"], &direct["result"]),
            (&json!("ok"), &json!("ok")),
            "round {round}"
        );
    }
    // The standby's 2 remaining relogins and the primary's 2, then quiet.
    assert_eq!(
        (game.logins_of("primary"), game.logins_of("standby")),
        (4, 3)
    );
    let master = &router.status()[0];
    assert_eq!((master.breaker, master.consecutive_failures), ("closed", 0));
    assert_eq!(
        capture.counter(
            names::LOGIN_THROTTLED,
            &[("region", "en"), ("kind", "relogin")]
        ),
        1,
        "the one relogin the standby's budget refused"
    );
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(standby_root).unwrap();
}

// The 2026-11-12 shape on one node: every call needs a new login (here:
// another node takes the session after each call), and each relogin works,
// so neither the gate nor futility ever trips. Without a budget that is one
// login per request. With it the burst goes out, then relogins fail fast
// and nothing more reaches the game; an account load is never refused.
#[tokio::test]
async fn a_relogin_storm_is_cut_off_by_the_login_budget() {
    let capture = testing::capture();
    let game = DisplacingGame::spawn().await;
    let root = temp_dir("cluster_storm");
    // An account load is not rationed: three logins with a budget of one.
    let loaded = primary(&root, &game.url, &["10", "11", "12"], budget(1)).await;
    assert_eq!(game.logins_of("primary"), 3);
    drop(loaded);
    std::fs::remove_dir_all(&root).unwrap();

    let root = temp_dir("cluster_storm");
    let client = primary(&root, &game.url, &["10"], budget(3)).await;
    assert_eq!(game.logins_of("primary"), 4);
    game.displace_after_call.store(true, Ordering::SeqCst);
    let mut served = 0;
    for _ in 0..10 {
        match client.get_game_api(PROFILE, None).await {
            Ok(_) => served += 1,
            Err(error) => assert!(matches!(error, AppError::SessionError), "{error}"),
        }
    }
    // The first call on the startup session, then 3 relogins, then none.
    assert_eq!(served, 4);
    assert_eq!(game.logins_of("primary"), 4 + 3);
    assert!(!client.egress.is_gated(), "the gate never saw a failure");
    let en = ("region", "en");
    assert_eq!(
        capture.counter(names::LOGIN_THROTTLED, &[en, ("kind", "relogin")]),
        6
    );
    // Relayed for a peer, the failure carries no gate verdict: the gate is
    // open, so a standby fails over as it always did.
    let client = Arc::new(client);
    assert_eq!(
        relayed_error(&client).await,
        ("session_error".to_string(), None)
    );

    // The version check is not rationed: with the bucket spent by serving
    // relogins the producer's every-minute check still logs in (its own
    // schedule bounds it), and it takes no token.
    let throttled = capture.counter(names::LOGIN_THROTTLED, &[en, ("kind", "relogin")]);
    for _ in 0..2 {
        client
            .probe_login(&client.get_session().unwrap())
            .await
            .unwrap();
    }
    assert_eq!(
        capture.counter(names::VERSION_PROBE_LOGINS, &[en, ("result", "ok")]),
        2
    );
    assert_eq!(game.logins_of("primary"), 9, "both checks logged in");
    assert_eq!(
        capture.counter(names::LOGIN_THROTTLED, &[en, ("kind", "relogin")]),
        throttled,
        "nothing more was throttled"
    );
    assert!(
        client.login_budget.available(1).unwrap() < 1.0,
        "the bucket is still spent: the checks took no token"
    );
    std::fs::remove_dir_all(root).unwrap();
}

// The first-deploy switch `login_rate: {per_minute: 0}` turns the budget
// off: it never throttles, not after a burst either (a set `burst` does not
// make it "burst, then never refill"). The same storm as above sends every
// relogin.
#[tokio::test]
async fn per_minute_zero_turns_the_login_budget_off() {
    let capture = testing::capture();
    let game = DisplacingGame::spawn().await;
    for yaml in [
        "login_rate: {per_minute: 0}",
        "login_rate: {burst: 1, per_minute: 0}",
    ] {
        let off: crate::config::ServerConfig = serde_yaml::from_str(yaml).unwrap();
        let root = temp_dir("cluster_budget_off");
        let client = primary(&root, &game.url, &["10"], off.login_rate).await;
        assert!(!client.login_budget.is_enabled(), "{yaml}");
        let before = game.logins_of("primary");
        game.displace_after_call.store(true, Ordering::SeqCst);
        for _ in 0..20 {
            client.get_game_api(PROFILE, None).await.unwrap();
        }
        game.displace_after_call.store(false, Ordering::SeqCst);
        // The first call used the startup login; each one after it relogged.
        assert_eq!(game.logins_of("primary"), before + 19, "{yaml}");
        std::fs::remove_dir_all(root).unwrap();
    }
    assert_eq!(
        capture.counter(names::LOGIN_THROTTLED, &[("region", "en")]),
        0
    );
}

// The primary's egress failover found the game refusing the accounts
// through its other route as well (a stale app identity looks the same
// from every IP) and closed its gate. It tells the standby `identity`, and
// the standby does not log in: it would be refused alike, and its logins
// would displace the primary's sessions. Once the identity is fixed the
// primary serves again; the standby never logged in.
#[tokio::test]
async fn a_primary_gated_for_a_stale_identity_keeps_the_standby_out() {
    let capture = testing::capture();
    let route_a = spawn_route(426, 200).await;
    let route_b = spawn_route(426, 200).await;
    let (primary, root) =
        make_egress_client(&[("primary", &route_a.url), ("standby", &route_b.url)]).await;
    write_accounts(&root, &["10", "11"]);
    primary.init().await.unwrap();
    assert_eq!(primary.gate_reason(), Some(GateReason::Identity));
    assert_eq!(primary.egress_status().gate_reason, Some("identity"));
    let primary = Arc::new(primary);
    assert_eq!(
        relayed_error(&primary).await,
        ("session_error".to_string(), Some("identity".to_string()))
    );
    // The verdict speaks only for the login-class refusal the gate answers
    // with: any other relayed error (a game-route timeout on a still-valid
    // session, a local error) carries no header and fails over as before.
    assert_eq!(
        primary.gate_reason_for(&AppError::UpgradeRequired),
        Some(GateReason::Identity)
    );
    for unrelated in [
        AppError::NetworkError("timeout".into()),
        AppError::Internal("boom".into()),
        AppError::NoAccountError,
        AppError::CryptoError("bad".into()),
    ] {
        assert_eq!(primary.gate_reason_for(&unrelated), None, "{unrelated}");
    }
    let node = PrimaryNode::spawn(primary.clone()).await;
    let standby_game = spawn_route(200, 200).await;
    let (standby, standby_root) =
        standby(&standby_game.url, &["10", "11"], LoginRateConfig::default()).await;
    let router = standby_router(&standby, &node.url);
    let logins = (route_a.logins(), route_b.logins());

    for _ in 0..4 {
        assert!(router.get_game_api(PROFILE, None).await.is_err());
    }
    assert_eq!(standby_game.logins(), 0, "the standby stayed out");
    assert_eq!(
        (route_a.logins(), route_b.logins()),
        logins,
        "and the gated primary sent nothing"
    );
    assert_eq!(router.status()[0].consecutive_failures, 0);
    assert_eq!(
        capture.counter(
            names::ROUTER_REQUESTS,
            &[
                ("region", "en"),
                ("target", "master"),
                ("outcome", "identity_gate")
            ]
        ),
        4
    );

    // A new identity reopens the gate: the primary serves again.
    route_a.set_login_status(200);
    std::fs::write(
        root.join("version.json"),
        r#"{"appVersion":"6.1.0","appHash":"hash","dataVersion":"data","assetVersion":"asset"}"#,
    )
    .unwrap();
    primary.refresh_version().await.unwrap();
    assert_eq!(primary.gate_reason(), None);
    router.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(standby_game.logins(), 0);
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(standby_root).unwrap();
}

// The primary's own IP is refused (no other route to compare with): its
// gate closes with `route`, and the standby covers exactly as before the
// verdict existed. This is the standby's job for regions without egress
// relays.
#[tokio::test]
async fn a_primary_gated_with_its_ip_refused_still_fails_over_to_the_standby() {
    let primary_game = spawn_route(403, 200).await;
    let (primary, root) = make_client(ServerRegion::En, &primary_game.url).await;
    write_accounts(&root, &["10", "11"]);
    primary.reload_accounts().await.unwrap();
    assert_eq!(primary.gate_reason(), Some(GateReason::Route));
    let primary = Arc::new(primary);
    assert_eq!(
        relayed_error(&primary).await,
        ("session_error".to_string(), Some("route".to_string()))
    );
    let node = PrimaryNode::spawn(primary).await;
    let standby_game = spawn_route(200, 200).await;
    let (standby, standby_root) =
        standby(&standby_game.url, &["10", "11"], LoginRateConfig::default()).await;
    let router = standby_router(&standby, &node.url);

    let (value, _) = router.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(value["result"], "ok");
    assert_eq!(standby_game.logins(), 1, "the standby logged in to serve");
    assert_eq!(primary_game.logins(), 2, "the gated primary sent nothing");
    assert_eq!(router.status()[0].consecutive_failures, 1);
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(standby_root).unwrap();
}

// The differential probe found no other route that reached the game (the
// relay is down): that is no evidence about the identity, so the gate
// tells peers `route` and a standby node still covers.
#[tokio::test]
async fn a_standby_route_that_never_reached_the_game_is_no_evidence() {
    let blocked = spawn_route(403, 200).await;
    let dead_relay = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let (client, root) =
        make_egress_client(&[("primary", &blocked.url), ("relay", &dead_relay)]).await;
    write_accounts(&root, &["10", "11"]);
    client.reload_accounts().await.unwrap();
    assert!(client.egress.is_gated());
    assert_eq!(client.egress.active_name(), "primary");
    assert_eq!(client.gate_reason(), Some(GateReason::Route));
    std::fs::remove_dir_all(root).unwrap();
}

// The 2026-11-03/11-12 shape across several IPs: the master's direct IP and
// one relay are refused with 403 (a login storm got them banned) while the
// other relay is briefly unreachable. A 403 is how the game refuses an IP,
// so a relay refused alike is no evidence against the identity: the gate
// says `route`, and the standby node (another IP, not banned) covers.
#[tokio::test]
async fn an_ip_ban_shared_by_a_relay_still_fails_over_to_the_standby() {
    let banned = spawn_route(403, 200).await;
    let banned_relay = spawn_route(403, 200).await;
    let dead_relay = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let (primary, root) = make_egress_client(&[
        ("primary", &banned.url),
        ("relay-a", &dead_relay),
        ("relay-b", &banned_relay.url),
    ])
    .await;
    write_accounts(&root, &["10", "11"]);
    primary.reload_accounts().await.unwrap();
    assert!(primary.egress.is_gated());
    assert_eq!(primary.egress.active_name(), "primary");
    assert!(banned_relay.logins() >= 1, "the 403 relay was probed");
    assert_eq!(primary.gate_reason(), Some(GateReason::Route));
    let primary = Arc::new(primary);
    assert_eq!(
        relayed_error(&primary).await,
        ("session_error".to_string(), Some("route".to_string()))
    );
    let node = PrimaryNode::spawn(primary).await;
    let standby_game = spawn_route(200, 200).await;
    let (standby, standby_root) =
        standby(&standby_game.url, &["10", "11"], LoginRateConfig::default()).await;
    let router = standby_router(&standby, &node.url);

    let (value, _) = router.get_game_api(PROFILE, None).await.unwrap();
    assert_eq!(value["result"], "ok");
    assert_eq!(standby_game.logins(), 1, "the standby logged in to serve");
    assert_eq!(router.status()[0].consecutive_failures, 1);
    std::fs::remove_dir_all(root).unwrap();
    std::fs::remove_dir_all(standby_root).unwrap();
}

// Every relay reached the game and refused the login with 403: still no
// identity evidence (relays can share a ban the standby node's IP does not).
// Only a 426 through another route is.
#[tokio::test]
async fn only_a_426_through_another_route_is_an_identity_verdict() {
    for (relay_status, expected) in [(403, GateReason::Route), (426, GateReason::Identity)] {
        let active = spawn_route(403, 200).await;
        let relay = spawn_route(relay_status, 200).await;
        let (client, root) =
            make_egress_client(&[("primary", &active.url), ("relay", &relay.url)]).await;
        write_accounts(&root, &["10", "11"]);
        client.reload_accounts().await.unwrap();
        assert!(client.egress.is_gated(), "{relay_status}");
        assert!(relay.logins() >= 1, "{relay_status}: the relay was probed");
        assert_eq!(client.gate_reason(), Some(expected), "{relay_status}");
        std::fs::remove_dir_all(root).unwrap();
    }
}

// The regions the production master serves from the external account
// provider (CN, TW, KR) do not log in at startup: a restart costs no login
// round. Each account logs in on its first use instead (`FirstUse::
// UnderApiLock`), once, rationed by the login budget like any login before
// first use, and that login displaces the standby's session for the
// account if the standby served it meanwhile. Accounts nobody uses cost
// nothing.
#[tokio::test]
async fn a_restarted_provider_primary_logs_in_each_account_on_first_use_only() {
    let provider = ProviderStub::default();
    let region = ServerRegion::Cn;
    for (key, user, device) in [("cn-a", 3, 303), ("cn-b", 4, 404), ("cn-c", 5, 505)] {
        provider.accounts.lock().insert(
            key.into(),
            (
                StatusCode::OK,
                provider_response(region, key, user, device, 10),
            ),
        );
    }
    let (provider_url, provider_task) = spawn_app(
        Router::new()
            .route("/v1/account", axum::routing::get(provider_stub))
            .with_state(provider.clone()),
    )
    .await;
    let game = spawn_version_check_game(json!({}), "data").await;
    let keys = ["cn-a", "cn-b", "cn-c"];
    for restart in 0..2 {
        let logins_before = game.logins();
        let (client, root) = make_provider_client(region, &game.url, &provider_url, &keys).await;
        client.init().await.unwrap();
        assert_eq!(
            game.logins(),
            logins_before,
            "restart {restart}: nothing logs in at startup"
        );
        let full = client.login_budget.available(keys.len()).unwrap();
        // Two calls: two of the three accounts in use.
        for _ in 0..2 {
            let (value, _) = client.get_game_api(PROFILE, None).await.unwrap();
            assert_eq!(value["result"], "ok");
        }
        assert_eq!(
            game.logins() - logins_before,
            2,
            "restart {restart}: one first-use login per account in use"
        );
        let spent = full - client.login_budget.available(keys.len()).unwrap();
        assert!(
            (spent - 2.0).abs() < 0.5,
            "restart {restart}: each first-use login took one token ({spent})"
        );
        // From then on every account in use serves from its session: the
        // third account's first use is the only login left.
        for _ in 0..6 {
            client.get_game_api(PROFILE, None).await.unwrap();
        }
        assert_eq!(
            game.logins() - logins_before,
            3,
            "restart {restart}: each account logged in exactly once"
        );
        assert!(!client.egress.is_gated());
        std::fs::remove_dir_all(root).unwrap();
    }
    provider_task.abort();
    game.task.abort();
}
