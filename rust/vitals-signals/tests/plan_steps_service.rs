use jiff::civil::{date, Date};
use jiff::ToSpan;
use vitals_core::db::{Conn, Db};
use vitals_core::migrate::migrate;
use vitals_core::timeutils::{db_now, set_timezone, today_local};
use vitals_signals::plan_steps_service::{self as svc, StepInput};

async fn db() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    (db, conn)
}

fn draw() -> Date {
    date(2026, 3, 10)
}

#[tokio::test]
async fn step_is_created_trimmed_and_edited() {
    let (_db, mut conn) = db().await;
    let mut input = StepInput::new("  Check-up ", draw());
    input.note = Some("  ".to_string());
    input.remind_at = Some("20:00".to_string());
    input.domain = "labs".to_string();
    let step = svc::create_step(&mut conn, &input, "mcp").await.unwrap();
    assert_eq!(step.title, "Check-up");
    assert_eq!(step.note, None);
    assert_eq!(step.source, "mcp");
    assert!(step.is_open());

    let mut edit = StepInput::from_step(&step);
    edit.date = draw() + 1.day();
    let step = svc::update_step(&mut conn, step.id, &edit)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(step.date, date(2026, 3, 11));
    assert_eq!(step.remind_at.as_deref(), Some("20:00"));
    assert!(svc::update_step(&mut conn, 999, &edit)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn bad_fields_are_refused() {
    let (_db, mut conn) = db().await;
    let ok = StepInput::new("Step", draw());
    let cases = [
        StepInput {
            title: " ".into(),
            ..ok.clone()
        },
        StepInput {
            title: "x".repeat(201),
            ..ok.clone()
        },
        StepInput {
            domain: "astrology".into(),
            ..ok.clone()
        },
        StepInput {
            remind_at: Some("24:00".into()),
            ..ok.clone()
        },
        StepInput {
            remind_at: Some("9:00".into()),
            ..ok.clone()
        },
        StepInput {
            remind_at: Some("ночь".into()),
            ..ok.clone()
        },
        StepInput {
            after_step_id: Some(77),
            ..ok.clone()
        },
    ];
    for case in cases {
        assert!(
            svc::create_step(&mut conn, &case, "manual").await.is_err(),
            "{case:?}"
        );
    }
    assert!(svc::list_steps(&mut conn, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_step_cannot_end_up_waiting_for_itself() {
    let (_db, mut conn) = db().await;
    let a = svc::create_step(&mut conn, &StepInput::new("A", draw()), "manual")
        .await
        .unwrap();
    let mut second = StepInput::new("B", draw());
    second.after_step_id = Some(a.id);
    let b = svc::create_step(&mut conn, &second, "manual")
        .await
        .unwrap();
    for after in [a.id, b.id] {
        let mut edit = StepInput::from_step(&a);
        edit.after_step_id = Some(after);
        assert!(svc::update_step(&mut conn, a.id, &edit).await.is_err());
    }
}

#[tokio::test]
async fn a_dependent_step_is_due_only_after_the_first_one_closes() {
    let (_db, mut conn) = db().await;
    // A zone where the calendar day differs from UTC at any hour of the run.
    let utc = db_now();
    set_timezone(if utc.hour() < 12 {
        "Etc/GMT+12"
    } else {
        "Etc/GMT-12"
    });
    let today = today_local();
    assert_ne!(today, utc.date());
    let first = svc::create_step(
        &mut conn,
        &StepInput::new("Check-up", today - 3.days()),
        "manual",
    )
    .await
    .unwrap();
    let mut input = StepInput::new("Second step", today - 3.days());
    input.after_step_id = Some(first.id);
    let second = svc::create_step(&mut conn, &input, "manual").await.unwrap();

    let view = svc::get_view(&mut conn, second.id).await.unwrap().unwrap();
    assert!(!view.is_due(today));
    assert_eq!(view.actionable_from(), None);
    assert_eq!(view.to_json(today)["waiting_for"], "Check-up");
    assert_eq!(view.to_json(today)["days_left"], -3);

    svc::set_status(&mut conn, first.id, "done").await.unwrap();
    let view = svc::get_view(&mut conn, second.id).await.unwrap().unwrap();
    assert!(view.is_due(today));
    // Three days late, but it could not be done before today.
    assert_eq!(view.actionable_from(), Some(today));
    assert!(view.to_json(today)["waiting_for"].is_null());
}

#[tokio::test]
async fn closing_reopening_postponing_and_deleting() {
    let (_db, mut conn) = db().await;
    let today = draw();
    let late = svc::create_step(
        &mut conn,
        &StepInput::new("Late", today - 5.days()),
        "manual",
    )
    .await
    .unwrap();
    let moved = svc::postpone(&mut conn, late.id, 1, today)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        moved.date,
        today + 1.day(),
        "an overdue step moves from today"
    );
    let moved = svc::postpone(&mut conn, late.id, 7, today)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        moved.date,
        today + 8.days(),
        "a future one from its own date"
    );
    assert!(svc::postpone(&mut conn, late.id, 0, today).await.is_err());

    let done = svc::set_status(&mut conn, late.id, "done")
        .await
        .unwrap()
        .unwrap();
    assert!(done.closed_at.is_some());
    assert!(svc::postpone(&mut conn, late.id, 1, today)
        .await
        .unwrap()
        .is_none());
    let open = svc::set_status(&mut conn, late.id, "open")
        .await
        .unwrap()
        .unwrap();
    assert!(open.closed_at.is_none());
    assert!(svc::set_status(&mut conn, late.id, "maybe").await.is_err());

    let mut child = StepInput::new("Child", today);
    child.after_step_id = Some(late.id);
    let child = svc::create_step(&mut conn, &child, "manual").await.unwrap();
    assert!(svc::delete_step(&mut conn, late.id).await.unwrap());
    assert!(!svc::delete_step(&mut conn, late.id).await.unwrap());
    let child = svc::get_step(&mut conn, child.id).await.unwrap().unwrap();
    assert_eq!(child.after_step_id, None);
}

#[tokio::test]
async fn agenda_holds_overdue_and_the_next_two_weeks() {
    let (_db, mut conn) = db().await;
    let today = draw();
    for (title, offset) in [("late", -40i64), ("soon", 14), ("far", 15), ("today", 0)] {
        svc::create_step(
            &mut conn,
            &StepInput::new(title, today + offset.days()),
            "manual",
        )
        .await
        .unwrap();
    }
    let titles: Vec<String> = svc::agenda(&mut conn, today)
        .await
        .unwrap()
        .into_iter()
        .map(|view| view.step.title)
        .collect();
    assert_eq!(titles, ["late", "today", "soon"]);
}
