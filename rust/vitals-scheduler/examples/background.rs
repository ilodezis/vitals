//! Test-only driver for scripts/parity_background.py. HTTP goes to a loopback recorder.
#[path = "../../vitals-proactive/tests/common/mod.rs"]
mod common;

use common::FakeLlm;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Value};
use std::str::FromStr;
use std::sync::Arc;
use vitals_core::db::Db;
use vitals_notify::channels::{Notifier, TelegramNotifier};
use vitals_proactive::{brief, day_plan, inbound, nudges, skincare};
use vitals_scheduler::{cron_expression, register_all_jobs, registry_snapshot, TriggerKind};

fn schedule(settings: &Value) -> Value {
    register_all_jobs(Some(settings));
    let mut result = json!({});
    for job in registry_snapshot() {
        let mut fires = vec![];
        if matches!(job.trigger, TriggerKind::Cron) {
            let cron = croner::Cron::from_str(&cron_expression(&job.trigger_kwargs)).unwrap();
            let mut at = "2026-01-04T23:59:59Z"
                .parse::<Timestamp>()
                .unwrap()
                .to_zoned_datetime(TimeZone::UTC);
            for _ in 0..8 {
                at = cron.find_next_occurrence(&at, false).unwrap();
                fires.push(at.timestamp().as_second());
            }
        }
        result[&job.id] = json!([
            job.trigger.as_str(),
            job.trigger_kwargs,
            job.lock_ttl,
            job.heartbeat,
            fires
        ]);
    }
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input: Value = serde_json::from_reader(std::io::stdin())?;
    let db = Db::connect(input["url"].as_str().unwrap()).await?;
    vitals_core::conflict_registrations::register_all_resolvers();
    vitals_garmin::weight_bridge::install_garmin_weight_hooks();
    let port = u16::try_from(input["port"].as_u64().unwrap())?;
    let redis = vitals_runtime::RedisHandle::memory();
    let llm = FakeLlm::new("Synthetic reply");
    let mut trace = Vec::new();
    for (index, step) in input["steps"].as_array().unwrap().iter().enumerate() {
        let bot = Arc::new(TelegramNotifier::with_base_url(
            "test",
            "42",
            format!("http://127.0.0.1:{port}/{index}"),
        ));
        let now: DateTime = step["now"].as_str().unwrap().parse()?;
        let now_utc = vitals_core::timeutils::as_utc(now);
        let today = now.date();
        let mut result = Value::Null;
        llm.set_json_result(json!({"signals": step["signals"]}));
        llm.failing_models.lock().unwrap().clear();
        if step["fallback"] == true {
            llm.fail_model("fake/brief");
        }
        match step["op"].as_str().unwrap() {
            "schedule" => result = schedule(&step["settings"]),
            "clip" => {
                bot.send(step["text"].as_str().unwrap(), None, Some("100"))
                    .await?;
            }
            "brief" => {
                brief::brief_job_with(
                    &db,
                    None,
                    brief::BriefJobDeps {
                        notifier: Some(bot.clone()),
                        llm: llm.clone(),
                        today,
                        now,
                        sync_mode: brief::BriefSyncMode::Skip,
                    },
                )
                .await?
            }
            "evening" => {
                day_plan::evening_job_with(
                    &db,
                    None,
                    day_plan::EveningDeps {
                        notifier: Some(bot.clone()),
                        today,
                        now,
                        pulse: None,
                    },
                )
                .await?
            }
            "hrt" => vitals_therapy::hrt_reminders::reminders_job_db(&db).await?,
            "plateau" => vitals_therapy::glp1_service::plateau_job_db(&db).await?,
            "nutrition" => {
                vitals_fitness::nutrition_service::day_end_job(&db, None).await?;
            }
            op => {
                let mut conn = db.acquire().await?;
                match op {
                    "station" => {
                        use vitals_environment::{ingest, live};
                        let client = ingest::StationClient::new(
                            &format!("http://127.0.0.1:{port}"),
                            "test",
                            "test",
                        )?;
                        let outcome = ingest::poll_once(
                            &mut conn,
                            &client,
                            Some(&redis),
                            Some(now_utc),
                            Some("replay"),
                        )
                        .await?;
                        result = json!([
                            outcome.as_str(),
                            live::cached_reading(Some(&redis), "replay").await
                        ]);
                    }
                    "air" => {
                        vitals_environment::alerts::evaluate(
                            &mut conn,
                            Some(bot.as_ref()),
                            Some(now_utc),
                            Some(&redis),
                            Some("replay"),
                        )
                        .await?;
                    }
                    "rollup" => {
                        result = json!(
                            vitals_environment::rollup::rollup_range(
                                &mut conn,
                                "replay",
                                now_utc,
                                now_utc + SignedDuration::from_hours(2)
                            )
                            .await?
                        );
                    }
                    "garmin" => {
                        vitals_garmin::garmin_service::ingest_daily(
                            &mut conn,
                            today,
                            step["raw"].clone(),
                        )
                        .await?;
                        result = json!(
                            vitals_garmin::garmin_service::ingest_activities(
                                &mut conn,
                                step["activities"].as_array().unwrap()
                            )
                            .await?
                        );
                    }
                    "hevy" => {
                        use vitals_fitness::hevy_service;
                        let full = hevy_service::stored_since(&mut conn).await?.is_none();
                        result = hevy_service::apply_events(
                            &mut conn,
                            step["events"].as_array().unwrap(),
                            false,
                            full,
                            now_utc,
                        )
                        .await?;
                    }
                    "prefs" => {
                        vitals_settings::prefs::set_prefs(&mut conn, &step["settings"]).await?;
                    }
                    "inbound" => {
                        inbound::handle_update_with(
                            &mut conn,
                            &step["update"],
                            Some(bot.as_ref()),
                            None,
                            llm.as_ref(),
                        )
                        .await?
                    }
                    "nudges" => {
                        nudges::run(&mut conn, Some(bot.as_ref()), Some(now), Some(today)).await?;
                    }
                    "morning" | "night" => {
                        let slot = if op == "night" { "evening" } else { "morning" };
                        skincare::send_slot(&mut conn, Some(bot.as_ref()), slot, Some(now)).await?;
                    }
                    _ => panic!("unknown operation {op}"),
                }
                conn.commit().await?;
            }
        }
        let calls: Vec<_> = llm
            .calls_list()
            .iter()
            .map(|c| json!([c.extract, c.model, c.max_tokens]))
            .collect();
        trace.push(json!({"result": result, "calls": calls}));
    }
    println!("{}", json!(trace));
    Ok(())
}
