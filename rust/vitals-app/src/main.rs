//! Vitals single-binary entrypoint: CLI (`serve`, `migrate`, `healthcheck`),
//! migrations, startup seeding, scheduler and HTTP/MCP server.

mod maintenance;
mod transfer;
use clap::{Parser, Subcommand};
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::Db;
use vitals_core::migrate::migrate;
use vitals_runtime::{AppState, RedisHandle};
use vitals_settings::profile_store;

#[derive(Parser, Debug)]
#[command(
    name = "vitals",
    version,
    about = "Vitals health data lake & dashboard"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run migrations/seeds and start the HTTP + MCP server + scheduler.
    Serve {
        #[arg(long, default_value = "0.0.0.0")]
        host: String,
        #[arg(long, default_value_t = 8000)]
        port: u16,
    },
    /// Apply schema migrations (stamps Alembic head 0041 on a fresh database).
    Migrate,
    BufferStation {
        url: String,
    },
    ReplayStation {
        database: std::path::PathBuf,
        journal: std::path::PathBuf,
    },
    ImportRuntime {
        url: String,
    },
    Archive,
    ImportPostgres {
        output: std::path::PathBuf,
    },
    Snapshot {
        source: std::path::PathBuf,
        output: std::path::PathBuf,
    },
    Verify {
        source: std::path::PathBuf,
    },
    /// GET /health and exit 0 only on a 2xx response (container healthcheck).
    Healthcheck {
        #[arg(long, default_value = "http://127.0.0.1:8000/health")]
        url: String,
    },
}

#[tokio::main]
async fn main() {
    let _ = vitals_core::dotenv::load_dotenv();
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .try_init();

    let cli = Cli::parse();
    if let Err(e) = run(cli).await {
        eprintln!("vitals: {e}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::ImportPostgres { output } => {
            transfer::import(&CoreConfig::load()?.database_url, &output)
                .await
                .map_err(|e| e.to_string())
        }
        Command::Snapshot { source, output } => {
            transfer::backup(&source, &output).map_err(|e| e.to_string())
        }
        Command::Verify { source } => {
            let db = rusqlite::Connection::open_with_flags(
                source,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|e| e.to_string())?;
            transfer::validate(&db).map_err(|e| e.to_string())
        }
        Command::ImportRuntime { url } => {
            let local = vitals_runtime::local::Local::open(&url).await?;
            let n = local
                .import(&CoreConfig::load()?.redis_url)
                .await
                .map_err(|e| e.to_string())?;
            println!("imported {n} runtime keys");
            Ok(())
        }
        Command::BufferStation { url } => maintenance::buffer(&url).await,
        Command::ReplayStation { database, journal } => {
            let count = maintenance::replay(&database, &journal).map_err(|e| e.to_string())?;
            println!("journal replay: {count}");
            Ok(())
        }
        Command::Archive => {
            let db = Db::connect(&CoreConfig::load()?.database_url)
                .await
                .map_err(|e| e.to_string())?;
            println!("archived {} blocks", maintenance::archive(&db).await?);
            Ok(())
        }
        Command::Migrate => {
            let core = CoreConfig::load()?;
            let db = Db::connect(&core.database_url)
                .await
                .map_err(|e| e.to_string())?;
            migrate(&db).await.map_err(|e| e.to_string())?;
            println!("migrations applied (alembic head 0041)");
            Ok(())
        }
        Command::Healthcheck { url } => {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .map_err(|e| e.to_string())?;
            match client.get(&url).send().await {
                Ok(resp) if resp.status().is_success() => Ok(()),
                Ok(resp) => Err(format!("healthcheck returned {}", resp.status())),
                Err(e) => Err(format!("healthcheck failed: {e}")),
            }
        }
        Command::Serve { host, port } => serve(host, port).await,
    }
}

async fn serve(host: String, port: u16) -> Result<(), String> {
    let core = CoreConfig::load()?;
    let web = WebConfig::load()?;
    if std::env::var("VITALS_EMBEDDED_BACKUP").as_deref() == Ok("1")
        && (!matches!(
            core.database_url.as_str(),
            "sqlite:///data/db/vitals.db?mode=rw" | "sqlite:///data/db/vitals.db?mode=rwc"
        ) || !matches!(
            core.redis_url.as_str(),
            "sqlite:///data/db/runtime.db?mode=rw" | "sqlite:///data/db/runtime.db?mode=rwc"
        ))
    {
        return Err("Compose requires the SQLite database and runtime paths in .env.example. Migrate existing data before starting.".into());
    }
    let db = Db::connect(&core.database_url)
        .await
        .map_err(|e| format!("connect db: {e}"))?;
    migrate(&db).await.map_err(|e| format!("migrate: {e}"))?;

    // Fail closed if the store for leases, login limits or Garmin sessions is unavailable.
    let redis = RedisHandle::connect(&core.redis_url)
        .await
        .map_err(|e| format!("connect runtime store: {e}"))?;

    // Startup seeding: profile overlay first (timezone etc), then resolvers,
    // conflict catalog, HRT catalog and the hormone lab panel.
    {
        let mut conn = db.acquire().await.map_err(|e| e.to_string())?;
        if let Err(e) = profile_store::load(&mut conn).await {
            tracing::warn!("profile overlay load failed: {e}");
        }
        vitals_core::conflict_registrations::register_all_resolvers();
        vitals_garmin::weight_bridge::install_garmin_weight_hooks();
        vitals_therapy::register_domain_resolvers();
        if let Err(e) = vitals_core::conflict_catalog::sync_catalog(&mut conn).await {
            tracing::warn!("conflict catalog sync failed: {e}");
        }
        if let Err(e) = vitals_therapy::hrt_catalog::sync_catalog(&mut conn).await {
            tracing::warn!("hrt catalog sync failed: {e}");
        }
        if let Err(e) = vitals_therapy::hrt_reminders::seed_hormone_panel(&mut conn).await {
            tracing::warn!("hormone panel seed failed: {e}");
        }
        conn.commit().await.map_err(|e| e.to_string())?;
    }

    maintenance::schedule(db.clone());
    let state = AppState::new(db.clone(), redis.clone(), core.clone(), web);

    // Scheduler starts in-process; failures to start are logged but do not
    // prevent the HTTP server from serving (health will report stale).
    match vitals_scheduler::start(state.clone()).await {
        Ok(scheduler) => {
            state.set_scheduler(scheduler).await;
        }
        Err(e) => tracing::error!("scheduler failed to start: {e}"),
    }

    // Background photo-derivative backfill (release DB connection before CPU work).
    {
        let db = db.clone();
        tokio::spawn(async move {
            let static_dir = std::env::var("VITALS_WEB_STATIC_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| std::path::PathBuf::from("web/static"));
            let keys = match db.acquire().await {
                Ok(mut conn) => match vitals_media::photo_keys(&mut conn).await {
                    Ok(keys) => keys,
                    Err(e) => {
                        tracing::warn!("photo backfill key query failed: {e}");
                        return;
                    }
                },
                Err(e) => {
                    tracing::warn!("photo backfill db acquire failed: {e}");
                    return;
                }
            };
            vitals_media::backfill_keys(keys, &static_dir).await;
        });
    }

    vitals_web::run_server(state, &host, port).await
}
