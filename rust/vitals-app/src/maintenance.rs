use jiff::ToSpan;
use std::{path::Path, time::Duration};
use vitals_core::{db::Db, migrate::migrate, timeutils::today_local};
use vitals_environment::{archive::archive_one, ingest};

pub async fn archive(db: &Db) -> Result<usize, String> {
    let cutoff = today_local() - 30.days();
    let mut n = 0;
    loop {
        let mut conn = db.acquire().await.map_err(|e| e.to_string())?;
        if !archive_one(&mut conn, cutoff)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(n);
        }
        n += 1;
        drop(conn);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub fn schedule(db: Db) {
    if db.is_postgres() || std::env::var("VITALS_EMBEDDED_BACKUP").as_deref() != Ok("1") {
        return;
    }
    tokio::spawn(async move {
        loop {
            match tokio::process::Command::new("bash")
                .arg("/app/sqlite-backup.sh")
                .status()
                .await
            {
                Ok(status) if status.success() => {
                    if std::env::var("VITALS_ARCHIVE_SAMPLES").as_deref() == Ok("1") {
                        if let Err(e) = archive(&db).await {
                            tracing::error!("archive failed: {e}")
                        }
                    }
                }
                result => tracing::error!("automatic snapshot failed: {result:?}"),
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
}

/// Collect overlapping measurements while the main service is stopped.
pub async fn buffer(url: &str) -> Result<(), String> {
    let client = ingest::client_from_config()
        .map_err(|e| e.code)?
        .ok_or("station not configured")?;
    let db = Db::connect(url).await.map_err(|e| e.to_string())?;
    if db.is_postgres() {
        return Err("expected a local SQLite journal".into());
    }
    migrate(&db).await.map_err(|e| e.to_string())?;
    loop {
        let mut conn = db.acquire().await.map_err(|e| e.to_string())?;
        let outcome = ingest::poll_once(&mut conn, &client, None, None, None)
            .await
            .map_err(|e| e.to_string())?;
        conn.commit().await.map_err(|e| e.to_string())?;
        if outcome != ingest::PollOutcome::Duplicate {
            println!("journal: {outcome:?}")
        }
        drop(conn);
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub fn replay(path: &Path, journal: &Path) -> rusqlite::Result<usize> {
    use rusqlite::{Connection, OpenFlags};
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(10))?;
    db.execute(
        "ATTACH DATABASE ? AS journal",
        [journal.to_string_lossy().as_ref()],
    )?;
    let fields="station_id,boot_id,seq,ts,received_at,time_basis,co2_ppm,temperature_c,humidity_pct,lux_avg,lux_max,quality,extra,date,domain,source,created_at,updated_at";
    db.execute(&format!("INSERT INTO main.environment_samples ({fields}) SELECT {fields} FROM journal.environment_samples WHERE 1 ORDER BY ts ON CONFLICT(station_id,boot_id,seq) DO NOTHING"),[])
}
