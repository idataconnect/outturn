use std::sync::Arc;

use axum::Router;
use axum::http::{Method, header};
use tokio::net::TcpListener;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing_subscriber::EnvFilter;

use outturn_api::agent::{AgentStore, PostgresAgentStore};
use outturn_api::chat::{ChatStore, PostgresChatStore};
use outturn_api::role::{PostgresRoleStore, RoleStore};
use outturn_api::session::{PostgresSessionStore, SessionStore};
use outturn_api::settings::{PostgresSettingsStore, SettingsStore};
use outturn_api::usage::{PostgresUsageStore, UsageStore};
use outturn_api::user::{PostgresUserStore, UserStore};
use outturn_api::worker::Worker;
use outturn_api::workspace::{PostgresWorkspaceStore, WorkspaceStore};
use outturn_api::{self as api, ApiState, seed};
use outturn_core::auth::{TokenMinter, TokenValidator};
use outturn_core::db;
use outturn_core::events::EventBus;
use outturn_core::lifecycle::{self, Health};
use outturn_core::storage::{S3Storage, StorageBackend};

/// Credentialed requests cannot use a wildcard origin, so allowed origins are
/// listed explicitly. OUTTURN_CORS_ORIGINS is a comma-separated list; the
/// default covers the Vite dev server.
fn cors_origins() -> String {
    std::env::var("OUTTURN_CORS_ORIGINS").unwrap_or_else(|_| "http://localhost:3000".into())
}

fn cors() -> CorsLayer {
    let origins = cors_origins();

    let parsed: Vec<_> = origins
        .split(',')
        .filter_map(|o| o.trim().parse().ok())
        .collect();

    // Methods and headers must be listed rather than Any: the wildcard is
    // rejected for credentialed requests.
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(parsed))
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION])
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        // The storage library logs every failed request at warn, as
        // "Retrying" even with its retries off, the whole of the store's
        // XML attached -- for a missing object, or a lifecycle rule MinIO
        // refuses, both of which are answered and said better by this code.
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,s3=error".into()),
        )
        .init();

    let health = Health::new();

    let pool = db::connect_from_env().await.expect("database connection");
    tracing::info!("connected to database");

    // The API owns the schema: it is the only service that migrates.
    db::migrate(&pool).await.expect("migrations");
    // Before anything could ask which models exist: a deployment always holds
    // a catalog, from its first start and with nothing outside reachable.
    outturn_api::catalog::at_startup(&pool).await;
    tracing::info!("migrations applied");

    let workspaces: Arc<dyn WorkspaceStore> = Arc::new(PostgresWorkspaceStore::new(pool.clone()));
    let users: Arc<dyn UserStore> = Arc::new(PostgresUserStore::new(pool.clone()));

    // `api bootstrap`, run once with `kubectl exec -it` on a new deployment:
    // the first operator and their organization's workspace, then exit.
    if std::env::args().nth(1).as_deref() == Some("bootstrap") {
        let roles: Arc<dyn RoleStore> = Arc::new(PostgresRoleStore::new(pool.clone()));
        // Asked here as well as checked in first_operator, so nobody types a
        // password into a deployment that was always going to refuse it.
        let made = match users.is_empty().await {
            Ok(false) => Err(anyhow::anyhow!(seed::ALREADY_SET_UP)),
            Err(e) => Err(e.into()),
            Ok(true) => match seed::ask_operator() {
                Ok(operator) => seed::first_operator(&users, &workspaces, &roles, operator).await,
                Err(e) => Err(e),
            },
        };
        match made {
            Ok(workspace) => {
                println!(
                    "Created. Sign in, then open the {} workspace.",
                    workspace.name
                );
                return;
            }
            Err(e) => {
                eprintln!("{e:#}");
                std::process::exit(1);
            }
        }
    }
    let sessions: Arc<dyn SessionStore> = Arc::new(PostgresSessionStore::new(pool.clone()));
    let agents: Arc<dyn AgentStore> = Arc::new(PostgresAgentStore::new(pool.clone()));
    let chat: Arc<dyn ChatStore> = Arc::new(PostgresChatStore::new(pool.clone()));
    // Roles are resolved on every request and cached per workspace; the listener
    // is what makes an edit on one pod reach the cache on every other.
    let role_store = PostgresRoleStore::new(pool.clone());
    role_store.spawn_invalidation();
    let roles: Arc<dyn RoleStore> = Arc::new(role_store);
    // The same for agent scopes. The store handed to the state is the one the
    // listener clears, which is the whole point: a second store would hold a
    // second cache that nothing ever invalidated.
    let scope_store = outturn_core::scope::PostgresScopeStore::new(pool.clone());
    scope_store.spawn_invalidation();
    let scopes: Arc<dyn outturn_core::scope::ScopeStore> = Arc::new(scope_store);
    let usage: Arc<dyn UsageStore> = Arc::new(PostgresUsageStore::new(pool.clone()));
    let settings: Arc<dyn SettingsStore> = Arc::new(PostgresSettingsStore::new(pool.clone()));

    // The bucket the runtime uses, so uploads land where the agent looks. No
    // in-memory fallback here: an upload that only this pod could see would
    // be a file the agent cannot find, which is worse than an honest 503.
    let storage: Option<Arc<dyn StorageBackend>> = match std::env::var("OUTTURN_S3_ENDPOINT") {
        Ok(endpoint) => {
            let bucket = std::env::var("OUTTURN_S3_BUCKET").unwrap_or_else(|_| "outturn".into());
            match S3Storage::new(
                &endpoint,
                &bucket,
                &std::env::var("OUTTURN_S3_ACCESS_KEY").unwrap_or_default(),
                &std::env::var("OUTTURN_S3_SECRET_KEY").unwrap_or_default(),
                String::new(),
            ) {
                Ok(store) => {
                    tracing::info!(endpoint, bucket, "object storage enabled for uploads");
                    Some(Arc::new(store))
                }
                Err(e) => {
                    tracing::error!(error = %e, "object storage misconfigured; uploads disabled");
                    None
                }
            }
        }
        Err(_) => {
            tracing::warn!("no OUTTURN_S3_ENDPOINT; uploads disabled");
            None
        }
    };

    // Read once at boot so a template naming something this build cannot honor
    // is complained about here, rather than at whatever hour the next workspace
    // happens to be created.
    match roles.templates().await {
        Ok(t) => tracing::info!(count = t.len(), "role templates loaded"),
        Err(e) => tracing::error!(error = %e, "could not read role templates"),
    }

    let skills: Arc<dyn outturn_api::skill::SkillStore> =
        Arc::new(outturn_api::skill::PostgresSkillStore::new(pool.clone()));

    seed::dev_seed(&users, &workspaces, &roles)
        .await
        .expect("dev seed");

    let validator =
        TokenValidator::from_env(outturn_core::auth::AUDIENCE_API).expect("token validator");
    let minter = TokenMinter::from_env().expect("token minter");
    // A second one for the namer, which mints its own gateway tokens the
    // way a turn's are minted.
    let namer_minter = Arc::new(TokenMinter::from_env().expect("token minter"));
    let runtime_key = outturn_core::auth::RuntimeKey::from_env().expect("runtime key");

    // One LISTEN connection fans out to every parked long poll.
    let bus = EventBus::spawn(pool.clone());

    let storage_for_extraction = storage.clone();

    let state = Arc::new(ApiState::new(
        workspaces,
        users,
        sessions,
        agents.clone(),
        skills.clone(),
        chat.clone(),
        roles,
        usage.clone(),
        settings.clone(),
        scopes,
        storage,
        validator,
        minter,
        runtime_key,
        pool.clone(),
        bus,
        health.shutdown_signal(),
    ));

    // Before any turn is prepared, so the first commits the rules a workspace's
    // policies and bands became rather than what they were.
    outturn_api::auto_approval::convert::run(&state).await;

    // Turns are prepared and recorded here, and run by whichever runtime asks
    // for one. Nothing is pushed: a runtime with room comes and takes work, so
    // this tier never has to guess which pod could have taken it.
    let worker = Arc::new(Worker {
        pool: pool.clone(),
        agents: agents.clone(),
        templates: Arc::new(
            outturn_api::agent_template::PostgresAgentTemplateStore::new(pool.clone()),
        ),
        skills: skills.clone(),
        chat: chat.clone(),
        usage,
        settings,
        inhibitors: Arc::new(outturn_core::inhibitor::PostgresInhibitorStore::new(
            pool.clone(),
        )),
        actions: Arc::new(outturn_api::actions::PostgresActionStore::new(pool.clone())),
        // A summary is a model call, so it needs both a way to reach the
        // gateway and a token to present. Either missing means the trim
        // does the work alone, which is what it is for.
        // Its own, like the namer's: the one above is moved into the API
        // state, and a second is cheaper than restructuring what holds it.
        minter: Some(Arc::new(TokenMinter::from_env().expect("token minter"))),
        gateway_url: std::env::var("OUTTURN_GATEWAY_URL").ok(),
        storage: storage_for_extraction.clone(),
    });
    // A turn is claimed here and reported by whichever runtime ran it, and
    // nothing joins those but a lease. When a runtime dies mid-turn the job is
    // returned to the queue by this rather than by the pod that vanished.
    Arc::clone(&worker).spawn_reaper(health.shutdown_signal());

    // Compactions somebody asked for, queued behind the session's turns.
    outturn_api::compact::spawn(pool.clone(), Arc::clone(&worker), health.shutdown_signal());

    // Turns that start because the clock said so. Runs in this tier rather
    // than the runtime, because it creates work rather than doing it -- and it
    // is safe in more than one pod: a due schedule is taken with `for update
    // skip locked`, so two loops ticking together cannot both fire it.
    tokio::spawn(outturn_api::schedule::worker::run(
        pool.clone(),
        health.shutdown_signal(),
    ));

    // Documents become readable in the background, where they are configured
    // to. Absent OUTTURN_TIKA_URL this logs once and does nothing further.
    if let Some(store) = storage_for_extraction.clone() {
        outturn_core::extract::spawn(pool.clone(), store, health.shutdown_signal());
    }
    // Unnamed conversations are given a title after their first turn, by a
    // model reached through the gateway. Absent OUTTURN_GATEWAY_URL this
    // logs once and sessions stay "New Session" until somebody names them.
    //
    // A deployment with no chain for assistant traffic refuses every turn and
    // names nothing. Not fatal -- the first operator to sign in is offered
    // the setup -- but the one place an operator is sure to look is told at
    // once.
    let chained: Option<i64> = sqlx::query_scalar(
        "select 1::bigint from chain_assignments \
         where workspace_id is null and traffic_type = 'assistant'",
    )
    .fetch_optional(&pool)
    .await
    .unwrap_or(None);
    if chained.is_none() {
        tracing::warn!(
            "no chain answers assistant traffic: turns will be refused and sessions will not \
             be named. Platform -> Models -> Set up from a recipe configures one"
        );
    }
    if std::env::var("OUTTURN_DEFAULT_MODEL").is_ok() {
        tracing::warn!(
            "OUTTURN_DEFAULT_MODEL is set and no longer read: the model is the first of the \
             chain each class of traffic walks"
        );
    }

    // Sleeps and timers coming due. Needs only the database, so it runs
    // whatever else is configured.
    outturn_api::wake::spawn(
        pool.clone(),
        std::sync::Arc::new(outturn_api::actions::PostgresActionStore::new(pool.clone())),
        health.shutdown_signal(),
    );
    // The holds of daily token caps, lifted when the day turns or a cap is
    // raised.
    outturn_api::usage::spawn_cap_review(pool.clone(), health.shutdown_signal());
    outturn_api::naming::spawn(
        pool.clone(),
        chat.clone(),
        namer_minter,
        health.shutdown_signal(),
    );
    state.set_worker(worker);

    let app = Router::new()
        .merge(lifecycle::routes(health.clone()))
        .merge(api::routes(state))
        // Inside the CORS layer, so a refusal still carries its headers.
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(outturn_api::origin::AllowedOrigins::parse(&cors_origins())),
            outturn_api::origin::guard,
        ))
        .layer(cors());

    let addr = std::env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let listener = TcpListener::bind(&addr).await.unwrap();
    tracing::info!("listening on {addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(lifecycle::shutdown_signal(health))
        .await
        .unwrap();
    tracing::info!("shutdown complete");
}
