//! Immutable daily blocks. Readers select blocks and recent rows in one snapshot.
use jiff::civil::Date;
use jiff::ToSpan;
use sha2::{Digest, Sha256};
use vitals_core::{params, Conn, CoreError, CoreResult, DbRow, DbRowHelpers, SqlVal};

fn damaged<T: std::fmt::Display>(e: T) -> CoreError {
    CoreError::Db(format!("environment archive: {e}"))
}

fn unpack(data: &[u8]) -> CoreResult<Vec<DbRow>> {
    let (sum, body) = data
        .split_at_checked(32)
        .ok_or_else(|| damaged("missing checksum"))?;
    let bytes = zstd::bulk::decompress(body, 64 * 1024 * 1024).map_err(damaged)?;
    if Sha256::digest(&bytes).as_slice() != sum {
        return Err(damaged("checksum mismatch"));
    }
    serde_json::from_slice(&bytes).map_err(damaged)
}
fn pack(rows: &[DbRow]) -> CoreResult<Vec<u8>> {
    let bytes = serde_json::to_vec(rows).map_err(damaged)?;
    let mut data = Sha256::digest(&bytes).as_slice().to_vec();
    data.extend(zstd::bulk::compress(&bytes, 3).map_err(damaged)?);
    if unpack(&data)? != rows {
        return Err(damaged("round trip mismatch"));
    }
    Ok(data)
}
pub(crate) fn decode(row: &DbRow) -> CoreResult<Vec<DbRow>> {
    let data = row
        .bytes("payload")
        .ok_or_else(|| damaged("missing payload"))?;
    let rows = unpack(&data)?;
    if row.int("sample_count") != Some(rows.len() as i64) {
        return Err(damaged("count mismatch"));
    }
    Ok(rows)
}
pub(crate) async fn contains(conn: &mut Conn, v: &crate::SampleValues) -> CoreResult<bool> {
    if conn.is_postgres() || v.date >= vitals_core::timeutils::today_local() - 29.days() {
        return Ok(false);
    }
    let old = conn
        .query_one(
            "SELECT payload,sample_count FROM environment_archive WHERE station_id=? AND date=?",
            params![v.station_id.as_str(), v.date],
        )
        .await?;
    match old {
        None => Ok(false),
        Some(row) => Ok(decode(&row)?
            .iter()
            .any(|r| r.str("boot_id").as_ref() == Some(&v.boot_id) && r.int("seq") == Some(v.seq))),
    }
}

pub async fn archive_one(conn: &mut Conn, cutoff: Date) -> CoreResult<bool> {
    if conn.is_postgres() {
        return Ok(false);
    }
    if conn.is_in_transaction() {
        return Err(damaged("requires a dedicated connection"));
    }
    conn.begin().await?;
    match move_day(conn, cutoff).await {
        Ok(changed) => {
            conn.commit().await?;
            Ok(changed)
        }
        Err(e) => {
            conn.rollback().await?;
            Err(e)
        }
    }
}
async fn move_day(conn: &mut Conn, cutoff: Date) -> CoreResult<bool> {
    let Some(day) = conn
        .query_one(
            "SELECT station_id,date FROM environment_samples WHERE date < ? ORDER BY date LIMIT 1",
            params![cutoff],
        )
        .await?
    else {
        return Ok(false);
    };
    let station = day.str("station_id").ok_or_else(|| damaged("station"))?;
    let date = day.date("date").ok_or_else(|| damaged("date"))?;
    let args = params![station.as_str(), date];
    let mut rows = conn
        .query_all(
            "SELECT * FROM environment_samples WHERE station_id=? AND date=? ORDER BY ts,id",
            args.clone(),
        )
        .await?;
    let fresh = rows.len();
    if let Some(old) = conn
        .query_one(
            "SELECT payload,sample_count FROM environment_archive WHERE station_id=? AND date=?",
            args.clone(),
        )
        .await?
    {
        rows.extend(decode(&old)?);
        rows.sort_by(|a, b| a["ts"].as_str().cmp(&b["ts"].as_str()));
    }
    let first = rows[0].str("ts").ok_or_else(|| damaged("first ts"))?;
    let last = rows[rows.len() - 1]
        .str("ts")
        .ok_or_else(|| damaged("last ts"))?;
    let updated = rows
        .iter()
        .filter_map(|r| r.str("updated_at"))
        .max()
        .ok_or_else(|| damaged("updated_at"))?;
    let n = rows.len() as i64;
    let bytes = tokio::task::spawn_blocking(move || pack(&rows))
        .await
        .map_err(damaged)??;
    conn.execute("INSERT OR REPLACE INTO environment_archive(station_id,date,first_ts,last_ts,sample_count,updated_at,payload) VALUES (?,?,?,?,?,?,?)",
        vec![station.into(),date.into(),first.into(),last.into(),n.into(),updated.into(),SqlVal::Bytes(bytes)]).await?;
    if conn
        .execute(
            "DELETE FROM environment_samples WHERE station_id=? AND date=?",
            args,
        )
        .await?
        != fresh as u64
    {
        return Err(damaged("unexpected row count"));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn late_arrivals_and_corruption() {
        let db = vitals_core::Db::connect_memory().await.unwrap();
        vitals_core::migrate::migrate(&db).await.unwrap();
        let mut c = db.acquire().await.unwrap();
        let d = Date::new(2025, 1, 2).unwrap();
        for seq in 1..=3_i64 {
            c.execute("INSERT INTO environment_samples(station_id,boot_id,seq,ts,received_at,co2_ppm,date,domain,extra) VALUES('s','b',?,'2025-01-01 01:00:00','2025-01-01 01:00:01',812,'2025-01-01','environment','{}')",params![seq]).await.unwrap();
            c.commit().await.unwrap();
            if seq == 3 {
                c.execute_simple("UPDATE environment_archive SET payload=x'00'")
                    .await
                    .unwrap();
                c.commit().await.unwrap();
                assert!(archive_one(&mut c, d).await.is_err());
                assert_eq!(
                    c.query_scalar_i64("SELECT COUNT(*) AS v FROM environment_samples", vec![])
                        .await
                        .unwrap(),
                    Some(1)
                );
            } else {
                assert!(archive_one(&mut c, d).await.unwrap());
                let t = vitals_core::timeutils::as_utc(d.at(0, 0, 0, 0));
                let rows = crate::rollup::load_rows(
                    &mut c,
                    "s",
                    t - jiff::SignedDuration::from_hours(24),
                    t,
                )
                .await
                .unwrap();
                assert_eq!(rows.len(), seq as usize);
                assert_eq!(rows[0].co2, Some(812));
            }
        }
    }
}
