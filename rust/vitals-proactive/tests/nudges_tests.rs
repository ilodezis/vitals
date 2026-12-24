mod common;

use common::*;
use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde_json::json;

use vitals_core::runtime_settings;
use vitals_fitness::nutrition_service::{self, NewMeal};
use vitals_garmin::garmin_service;
use vitals_notify::delivery;
use vitals_proactive::nudges;
use vitals_settings::prefs;

fn day() -> Date {
    date(2026, 7, 26)
}

fn at(d: Date, hour: i8) -> DateTime {
    d.at(hour, 0, 0, 0)
}

async fn seed_steps(db: &vitals_core::db::Db, steps: i64, on_date: Date) {
    let mut conn = conn_of(db).await;
    garmin_service::ingest_daily(
        &mut conn,
        on_date,
        json!({"summary": {"totalSteps": steps}}),
    )
    .await
    .expect("garmin");
}

#[tokio::test]
async fn nothing_holds_nothing_is_sent() {
    let db = setup().await;
    let d = day();
    seed_steps(&db, nudges::STEPS_TARGET + 500, d).await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 19)), Some(d))
        .await
        .expect("run");
    assert!(sent.is_empty());
    assert!(notifier.sent_list().is_empty());
}

#[tokio::test]
async fn steps_nudge_waits_for_the_evening_and_missing_data_is_silent() {
    let db = setup().await;
    let d = day();
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        assert!(
            nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 19)), Some(d))
                .await
                .expect("run")
                .is_empty()
        );
    }
    seed_steps(&db, 0, d).await;
    {
        let mut conn = conn_of(&db).await;
        assert!(
            nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 19)), Some(d))
                .await
                .expect("run")
                .is_empty()
        );
    }
    seed_steps(&db, 3000, d).await;
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 17)), Some(d))
            .await
            .expect("run");
        assert!(sent.is_empty());
    }
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 19)), Some(d))
            .await
            .expect("run");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].category, delivery::CATEGORY_NUDGE);
    }
    let sent_msgs = notifier.sent_list();
    assert_eq!(sent_msgs.len(), 1);
    assert!(sent_msgs[0].text.contains("3000"), "{}", sent_msgs[0].text);
}

#[tokio::test]
async fn protein_nudge_fires_while_the_day_is_still_open() {
    runtime_settings::set_env("VITALS_NUTRITION_PROTEIN_TARGET_G", "150");
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        let mut meal = NewMeal::new(d, "курица с рисом");
        meal.protein_g = Some(60.0);
        nutrition_service::log_meal(&mut conn, &meal)
            .await
            .expect("meal");
    }
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 17)), Some(d))
            .await
            .expect("run");
        assert_eq!(sent.len(), 1);
    }
    let text = &notifier.sent_list()[0].text;
    assert!(text.contains("60") && text.contains("150"), "{text}");

    {
        let mut conn = conn_of(&db).await;
        conn.execute("DELETE FROM notifications", vec![])
            .await
            .expect("clear");
    }
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 22)), Some(d))
            .await
            .expect("run");
        assert!(sent.is_empty());
    }
}

#[tokio::test]
async fn empty_meal_log_is_not_a_protein_nudge() {
    let db = setup().await;
    let d = day();
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 17)), Some(d))
        .await
        .expect("run");
    assert!(sent.is_empty());
}

#[tokio::test]
async fn garmin_silence_needs_history_and_two_days() {
    let db = setup().await;
    let d = day();
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        assert!(
            nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 17)), Some(d))
                .await
                .expect("run")
                .is_empty()
        );
    }

    // One day behind is an ordinary gap between polls, not a broken watch.
    seed_steps(&db, 5000, d - 1.day()).await;
    {
        let mut conn = conn_of(&db).await;
        assert!(
            nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 17)), Some(d))
                .await
                .expect("run")
                .is_empty()
        );
    }
}

#[tokio::test]
async fn garmin_silence_fires_after_two_days() {
    let db = setup().await;
    let d = day();
    seed_steps(&db, 5000, d - 2.days()).await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 17)), Some(d))
        .await
        .expect("run");
    assert_eq!(sent.len(), 1);
    assert!(notifier.sent_list()[0].text.contains("Garmin"));
}

#[tokio::test]
async fn garmin_silence_is_announced_once_per_episode() {
    let db = setup().await;
    let d = day();
    seed_steps(&db, 5000, d - 2.days()).await;
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 17)), Some(d))
            .await
            .expect("run");
        assert_eq!(sent.len(), 1);
    }

    // A day later the cooldown is spent, but it is the same silence.
    let next_day = d + 1.day();
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(
            &mut conn,
            Some(notifier.as_ref()),
            Some(at(next_day, 17)),
            Some(next_day),
        )
        .await
        .expect("run");
        assert!(sent.is_empty());
    }
    assert_eq!(notifier.sent_list().len(), 1);

    // The watch syncs, then goes quiet again: a new episode.
    seed_steps(&db, 5000, next_day).await;
    let later = next_day + 2.days();
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(
            &mut conn,
            Some(notifier.as_ref()),
            Some(at(later, 17)),
            Some(later),
        )
        .await
        .expect("run");
        assert_eq!(sent.len(), 1);
    }
}

#[tokio::test]
async fn cooldown_holds_the_second_run_and_releases_the_next_day() {
    let db = setup().await;
    let d = day();
    seed_steps(&db, 3000, d).await;
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 19)), Some(d))
            .await
            .expect("run");
        assert_eq!(sent.len(), 1);
    }
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 20)), Some(d))
            .await
            .expect("run");
        assert!(sent.is_empty());
    }
    assert_eq!(notifier.sent_list().len(), 1);

    let later = d + 1.day();
    seed_steps(&db, 3000, later).await;
    {
        let mut conn = conn_of(&db).await;
        let sent = nudges::run(
            &mut conn,
            Some(notifier.as_ref()),
            Some(at(later, 20)),
            Some(later),
        )
        .await
        .expect("run");
        assert_eq!(sent.len(), 1);
    }
}

#[tokio::test]
async fn budget_reserves_room_and_cuts_the_second_nudge() {
    runtime_settings::set_env("VITALS_NUTRITION_PROTEIN_TARGET_G", "150");
    let db = setup().await;
    let d = day();
    seed_steps(&db, 3000, d).await;
    {
        let mut conn = conn_of(&db).await;
        let mut meal = NewMeal::new(d, "завтрак");
        meal.protein_g = Some(40.0);
        nutrition_service::log_meal(&mut conn, &meal)
            .await
            .expect("meal");
    }
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        let brief = delivery::send(
            &mut conn,
            Some(notifier.as_ref()),
            delivery::SendRequest::new("бриф", delivery::CATEGORY_BRIEF).now(at(d, 11)),
        )
        .await
        .expect("brief");
        assert!(brief.is_some());
    }
    let sent = {
        let mut conn = conn_of(&db).await;
        nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 19)), Some(d))
            .await
            .expect("run")
    };
    assert_eq!(sent.len(), 1);
    assert_eq!(notifier.sent_list().len(), 2);
}

#[tokio::test]
async fn category_toggle_off_silences_its_nudge() {
    let db = setup().await;
    let d = day();
    seed_steps(&db, 3000, d).await;
    {
        let mut conn = conn_of(&db).await;
        prefs::set_prefs(
            &mut conn,
            json!({"nudges": {"activity": false, "nutrition": true, "data": true}}),
        )
        .await
        .expect("prefs");
    }
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    let sent = nudges::run(&mut conn, Some(notifier.as_ref()), Some(at(d, 19)), Some(d))
        .await
        .expect("run");
    assert!(sent.is_empty());
}

#[tokio::test]
async fn no_notifier_is_silence_not_an_error() {
    let db = setup().await;
    let d = day();
    seed_steps(&db, 3000, d).await;
    let mut conn = conn_of(&db).await;
    let sent = nudges::run(&mut conn, None, Some(at(d, 19)), Some(d))
        .await
        .expect("run");
    assert!(sent.is_empty());
}
