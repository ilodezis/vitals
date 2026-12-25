//! Plan steps in Telegram: a message on the day a step is due, with buttons to
//! close it or move it.

use jiff::civil::{Date, DateTime, Time};
use vitals_core::db::{Conn, Db};
use vitals_core::errors::CoreResult;
use vitals_core::timeutils::now_local;
use vitals_notify::channels::{build_notifier, Buttons, Notifier};
use vitals_notify::compose::PROTOCOL_KEYS;
use vitals_notify::delivery::{self, SendRequest, CATEGORY_STEP};
use vitals_settings::prefs;
use vitals_signals::plan_steps_service::{self, PlanStep, StepView, STATUS_DONE};

use crate::llm::load_config;

pub const CB_PREFIX: &str = "st:";
const ACTION_DONE: &str = "done";
const HEADER: &str = "📌 По плану";
/// Doses and compounds stay out of Telegram, as they do in the brief, so a step
/// about the protocol is announced without its words.
const HIDDEN_TITLE: &str = "Есть шаг на сегодня. Что именно — в Vitals на экране «Сегодня».";
const TITLE_CLOSED: &str = "Этот шаг уже закрыт";
const TITLE_GONE: &str = "Этого шага больше нет";

/// Remind on the day itself, the next day, on the third day and then weekly:
/// a forgotten step should come back without becoming noise.
pub fn reminds_after(days: i64) -> bool {
    matches!(days, 0 | 1 | 3) || (days > 0 && days % 7 == 0)
}

fn wording(step: &PlanStep) -> String {
    if PROTOCOL_KEYS.contains(&step.domain.as_str()) {
        return HIDDEN_TITLE.to_string();
    }
    match step.note.as_deref() {
        Some(note) => format!("{}\n{note}", step.title),
        None => step.title.clone(),
    }
}

pub fn render(step: &PlanStep) -> (String, Buttons) {
    let data = |action: &str| format!("{CB_PREFIX}{}:{action}", step.id);
    (
        format!("{HEADER}\n{}", wording(step)),
        vec![
            ("Сделал".to_string(), data(ACTION_DONE)),
            ("Завтра".to_string(), data("1")),
            ("Через неделю".to_string(), data("7")),
        ],
    )
}

pub fn dedupe_key(step_id: i64, on_date: Date) -> String {
    format!("step:{step_id}:{}", on_date.strftime("%Y-%m-%d"))
}

fn is_time_to_remind(view: &StepView, now: DateTime, default_at: Time) -> bool {
    let today = now.date();
    let Some(from) = view.actionable_from().filter(|_| view.is_due(today)) else {
        return false;
    };
    let at = view
        .step
        .remind_at
        .as_deref()
        .and_then(prefs::as_time)
        .unwrap_or(default_at);
    now.time() >= at && reminds_after(i64::from((today - from).get_days()))
}

/// Send every reminder whose time has come. A step without its own time is
/// announced when the morning brief goes out.
pub async fn send_due(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    now: DateTime,
) -> CoreResult<usize> {
    if notifier.is_none() {
        return Ok(0);
    }
    let settings = prefs::get_prefs(conn).await?;
    let default_at = settings
        .get("brief_time")
        .and_then(serde_json::Value::as_str)
        .and_then(prefs::as_time)
        .or_else(|| prefs::as_time(prefs::DEFAULT_BRIEF_TIME))
        .unwrap_or(Time::MIN);
    let mut sent = 0;
    for view in plan_steps_service::agenda(conn, now.date()).await? {
        if !is_time_to_remind(&view, now, default_at) {
            continue;
        }
        let (text, buttons) = render(&view.step);
        let row = delivery::send(
            conn,
            notifier,
            SendRequest::new(text, CATEGORY_STEP)
                .dedupe_key(dedupe_key(view.step.id, now.date()))
                .buttons(buttons)
                .now(now),
        )
        .await?;
        sent += usize::from(row.is_some());
    }
    Ok(sent)
}

/// Apply a tap: `(toast, new message text)`, or `None` for a payload that is
/// not ours.
pub async fn apply_tap(
    conn: &mut Conn,
    data: &str,
    today: Date,
) -> CoreResult<Option<(String, String)>> {
    let parsed = data
        .strip_prefix(CB_PREFIX)
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(id, action)| Some((id.parse::<i64>().ok()?, action)));
    let Some((step_id, action)) = parsed else {
        tracing::warn!(%data, "unparseable plan step payload");
        return Ok(None);
    };
    let days = match action {
        ACTION_DONE => None,
        "1" => Some(1),
        "7" => Some(7),
        _ => {
            tracing::warn!(%data, "plan step payload with an unknown action");
            return Ok(None);
        }
    };
    let Some(step) = plan_steps_service::get_step(conn, step_id).await? else {
        return Ok(Some((
            TITLE_GONE.to_string(),
            format!("{HEADER}\n{TITLE_GONE}"),
        )));
    };
    let words = wording(&step);
    if !step.is_open() {
        return Ok(Some((
            TITLE_CLOSED.to_string(),
            format!("{HEADER}\n{words}\n✅ Закрыто"),
        )));
    }
    let Some(days) = days else {
        plan_steps_service::set_status(conn, step_id, STATUS_DONE).await?;
        return Ok(Some((
            "Готово".to_string(),
            format!("{HEADER}\n{words}\n✅ Готово"),
        )));
    };
    let date = plan_steps_service::postpone(conn, step_id, days, today)
        .await?
        .map_or(step.date, |moved| moved.date)
        .strftime("%d.%m")
        .to_string();
    Ok(Some((
        format!("Перенёс на {date}"),
        format!("{HEADER}\n{words}\n→ {date}"),
    )))
}

pub async fn remind_job(db: &Db) -> CoreResult<()> {
    let cfg = load_config();
    let Some(notifier) = build_notifier(Some(&cfg)) else {
        return Ok(());
    };
    let mut conn = db.acquire().await?;
    send_due(&mut conn, Some(notifier.as_ref()), now_local()).await?;
    conn.commit().await
}
