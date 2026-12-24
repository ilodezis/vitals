//! Nutrition domain service — meal logging with macro tracking.
//!
//! Ported from `vitals/services/nutrition_service.py`. CRUD over `meal_logs`
//! (multiple entries per day) plus daily/period summaries with on-track checks
//! against the configurable protein/calorie goals.
//!
//! Every DB function takes `&mut Conn`; the caller owns the transaction. Business
//! "today" always comes from [`vitals_core::timeutils::today_local`].

use jiff::civil::{Date, Time};
use jiff::ToSpan;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use vitals_core::alerts_service;
use vitals_core::conflict_engine;
use vitals_core::db::{Conn, Db, DbRow, DbRowHelpers, SqlVal};
use vitals_core::enums::{Domain, Source};
use vitals_core::errors::{CoreError, CoreResult};
use vitals_core::timeutils::{db_now, parse_time, today_local};
use vitals_runtime::RedisHandle;

pub use vitals_core::config::CoreConfig;

/// Domain stored on every `meal_logs` row.
pub const DOMAIN: &str = "nutrition";

/// Atwater energy factors (kcal per gram of each macronutrient).
pub const KCAL_PER_G_PROTEIN: f64 = 4.0;
pub const KCAL_PER_G_FAT: f64 = 9.0;
pub const KCAL_PER_G_CARBS: f64 = 4.0;

// ── Models / inputs ──────────────────────────────────────────────────────────

/// One meal row as the service returns it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MealLog {
    pub id: i64,
    pub date: Date,
    pub domain: String,
    pub source: String,
    pub name: String,
    pub eaten_at: Option<Time>,
    pub calories: Option<f64>,
    pub protein_g: Option<f64>,
    pub fat_g: Option<f64>,
    pub carbs_g: Option<f64>,
    pub note: Option<String>,
}

impl MealLog {
    /// HTTP `/api/v1/nutrition` meal shape (`time` is `HH:MM`).
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "date": self.date.to_string(),
            "time": self.eaten_at.map(|t| format!("{:02}:{:02}", t.hour(), t.minute())),
            "name": self.name,
            "calories": self.calories,
            "protein_g": self.protein_g,
            "fat_g": self.fat_g,
            "carbs_g": self.carbs_g,
            "note": self.note,
        })
    }
}

/// Input for [`log_meal`]. Use [`NewMeal::new`] and override the optional fields.
#[derive(Debug, Clone)]
pub struct NewMeal {
    pub on_date: Date,
    pub name: String,
    pub eaten_at: Option<Time>,
    pub calories: Option<f64>,
    pub protein_g: Option<f64>,
    pub fat_g: Option<f64>,
    pub carbs_g: Option<f64>,
    pub note: Option<String>,
    pub source: String,
    /// Pass `true` to save despite a blocking conflict rule.
    pub override_conflict: bool,
}

impl NewMeal {
    pub fn new(on_date: Date, name: impl Into<String>) -> Self {
        Self {
            on_date,
            name: name.into(),
            eaten_at: None,
            calories: None,
            protein_g: None,
            fat_g: None,
            carbs_g: None,
            note: None,
            source: Source::Manual.as_str().to_string(),
            override_conflict: false,
        }
    }

    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    pub fn eaten_at(mut self, eaten_at: Time) -> Self {
        self.eaten_at = Some(eaten_at);
        self
    }

    pub fn macros(
        mut self,
        calories: Option<f64>,
        protein_g: Option<f64>,
        fat_g: Option<f64>,
        carbs_g: Option<f64>,
    ) -> Self {
        self.calories = calories;
        self.protein_g = protein_g;
        self.fat_g = fat_g;
        self.carbs_g = carbs_g;
        self
    }

    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    pub fn override_conflict(mut self, allowed: bool) -> Self {
        self.override_conflict = allowed;
        self
    }
}

/// Complete replacement input for [`update_meal`] (Python updates every field).
#[derive(Debug, Clone)]
pub struct MealUpdate {
    pub on_date: Date,
    pub name: String,
    pub eaten_at: Option<Time>,
    pub calories: Option<f64>,
    pub protein_g: Option<f64>,
    pub fat_g: Option<f64>,
    pub carbs_g: Option<f64>,
    pub note: Option<String>,
}

impl From<&MealLog> for MealUpdate {
    fn from(row: &MealLog) -> Self {
        Self {
            on_date: row.date,
            name: row.name.clone(),
            eaten_at: row.eaten_at,
            calories: row.calories,
            protein_g: row.protein_g,
            fat_g: row.fat_g,
            carbs_g: row.carbs_g,
            note: row.note.clone(),
        }
    }
}

/// Partial edit for [`update_meal_patch`]. Outer `None` keeps the stored value;
/// `Some(v)` replaces it, and `Some(None)` clears a nullable field.
#[derive(Debug, Clone, Default)]
pub struct MealPatch {
    pub on_date: Option<Date>,
    pub name: Option<String>,
    pub eaten_at: Option<Option<Time>>,
    pub calories: Option<Option<f64>>,
    pub protein_g: Option<Option<f64>>,
    pub fat_g: Option<Option<f64>>,
    pub carbs_g: Option<Option<f64>>,
    pub note: Option<Option<String>>,
}

impl MealPatch {
    /// Mark a clearable field for clearing.
    pub fn clear(&mut self, field: &str) {
        match field {
            "eaten_at" => self.eaten_at = Some(None),
            "calories" => self.calories = Some(None),
            "protein_g" => self.protein_g = Some(None),
            "fat_g" => self.fat_g = Some(None),
            "carbs_g" => self.carbs_g = Some(None),
            "note" => self.note = Some(None),
            _ => {}
        }
    }
}

/// Merge a partial edit onto a stored meal (the single merge rule shared by
/// REST PATCH and MCP `save_meal` edits).
pub fn merge_meal_patch(existing: &MealLog, patch: &MealPatch) -> MealUpdate {
    MealUpdate {
        on_date: patch.on_date.unwrap_or(existing.date),
        name: patch.name.clone().unwrap_or_else(|| existing.name.clone()),
        eaten_at: patch.eaten_at.unwrap_or(existing.eaten_at),
        calories: patch.calories.unwrap_or(existing.calories),
        protein_g: patch.protein_g.unwrap_or(existing.protein_g),
        fat_g: patch.fat_g.unwrap_or(existing.fat_g),
        carbs_g: patch.carbs_g.unwrap_or(existing.carbs_g),
        note: patch.note.clone().unwrap_or_else(|| existing.note.clone()),
    }
}

/// Apply a partial edit to a stored meal. Returns `None` when the id is gone.
pub async fn update_meal_patch(
    conn: &mut Conn,
    meal_id: i64,
    patch: &MealPatch,
) -> CoreResult<Option<MealLog>> {
    update_meal_patch_with_override(conn, meal_id, patch, false).await
}

/// Apply a partial edit to a stored meal with explicit conflict-override control.
pub async fn update_meal_patch_with_override(
    conn: &mut Conn,
    meal_id: i64,
    patch: &MealPatch,
    override_conflict: bool,
) -> CoreResult<Option<MealLog>> {
    let Some(existing) = get_meal(conn, meal_id).await? else {
        return Ok(None);
    };
    let update = merge_meal_patch(&existing, patch);
    update_meal_with_override(conn, meal_id, &update, override_conflict).await
}

/// Macro totals (`calories` is the logged kcal, not an Atwater recomputation).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct MacroTotals {
    pub calories: f64,
    pub protein_g: f64,
    pub fat_g: f64,
    pub carbs_g: f64,
    /// Per-field: at least one non-zero contribution was added. Python's
    /// `sum(m.calories or 0 for m in meals)` yields int 0 when every meal
    /// contribution is missing/zero, otherwise a float.
    #[serde(skip)]
    pub nonzero: [bool; 4],
}

pub fn macro_json(value: f64, nonzero: bool) -> Value {
    if !nonzero && value == 0.0 {
        json!(0)
    } else {
        json!(value)
    }
}

impl MacroTotals {
    pub fn to_json(&self) -> Value {
        json!({
            "calories": macro_json(self.calories, self.nonzero[0]),
            "protein_g": macro_json(self.protein_g, self.nonzero[1]),
            "fat_g": macro_json(self.fat_g, self.nonzero[2]),
            "carbs_g": macro_json(self.carbs_g, self.nonzero[3]),
        })
    }
}

/// Nutrition goals from configuration (profile overrides are already applied
/// when the caller passes `CoreConfig::load()`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NutritionGoals {
    pub protein_target_g: f64,
    pub calories_min: i64,
    pub calories_max: i64,
}

impl NutritionGoals {
    pub fn to_json(&self) -> Value {
        json!({
            "protein_target_g": self.protein_target_g,
            "calories_min": self.calories_min,
            "calories_max": self.calories_max,
        })
    }
}

// ── Goals helper ─────────────────────────────────────────────────────────────

pub fn get_goals(cfg: &CoreConfig) -> NutritionGoals {
    NutritionGoals {
        protein_target_g: cfg.nutrition_protein_target_g,
        calories_min: cfg.nutrition_calories_min,
        calories_max: cfg.nutrition_calories_max,
    }
}

pub fn get_goals_json(cfg: &CoreConfig) -> Value {
    get_goals(cfg).to_json()
}

// ── CRUD ─────────────────────────────────────────────────────────────────────

fn validate_macro(name: &str, value: Option<f64>) -> CoreResult<()> {
    if let Some(v) = value {
        if !v.is_finite() || v < 0.0 {
            return Err(CoreError::Validation(format!(
                "{name} must be a non-negative finite number"
            )));
        }
    }
    Ok(())
}

fn validate_macros(
    calories: Option<f64>,
    protein_g: Option<f64>,
    fat_g: Option<f64>,
    carbs_g: Option<f64>,
) -> CoreResult<()> {
    validate_macro("calories", calories)?;
    validate_macro("protein_g", protein_g)?;
    validate_macro("fat_g", fat_g)?;
    validate_macro("carbs_g", carbs_g)?;
    Ok(())
}

fn time_placeholder(conn: &Conn) -> &'static str {
    // SQLite stores TIME as text; PostgreSQL needs an explicit cast from the
    // text parameter the dynamic DB layer binds.
    if conn.is_postgres() {
        "CAST(? AS TIME)"
    } else {
        "?"
    }
}

fn sql_time(value: Time) -> SqlVal {
    SqlVal::Text(value.to_string())
}

pub async fn get_meal(conn: &mut Conn, meal_id: i64) -> CoreResult<Option<MealLog>> {
    let row = conn
        .query_one(
            "SELECT * FROM meal_logs WHERE id = ?",
            vitals_core::params![meal_id],
        )
        .await?;
    row.as_ref().map(meal_from_row).transpose()
}

fn parse_eaten_at(text: String) -> Option<Time> {
    parse_time(&text).or_else(|| text.parse::<Time>().ok())
}

fn meal_from_row(row: &DbRow) -> CoreResult<MealLog> {
    let id = row
        .int("id")
        .ok_or_else(|| CoreError::Db("meal_logs row missing id".to_string()))?;
    let date = row
        .date("date")
        .ok_or_else(|| CoreError::Db(format!("meal_logs row {id} missing date")))?;
    Ok(MealLog {
        id,
        date,
        domain: row.str("domain").unwrap_or_else(|| DOMAIN.to_string()),
        source: row
            .str("source")
            .unwrap_or_else(|| Source::Manual.as_str().to_string()),
        name: row.str("name").unwrap_or_default(),
        eaten_at: row.opt_str("eaten_at").and_then(parse_eaten_at),
        calories: row.opt_float("calories"),
        protein_g: row.opt_float("protein_g"),
        fat_g: row.opt_float("fat_g"),
        carbs_g: row.opt_float("carbs_g"),
        note: row.opt_str("note"),
    })
}

/// Log a meal. Enforces nutrition conflict rules before the insert.
pub async fn log_meal(conn: &mut Conn, meal: &NewMeal) -> CoreResult<MealLog> {
    validate_macros(meal.calories, meal.protein_g, meal.fat_g, meal.carbs_g)?;
    let entity_ref = format!("meal:{}", meal.on_date);
    conflict_engine::enforce(
        conn,
        Domain::Nutrition.as_str(),
        Some(json!({"name": meal.name.as_str(), "calories": meal.calories})),
        meal.override_conflict,
        &entity_ref,
        false,
    )
    .await?;

    let sql = format!(
        "INSERT INTO meal_logs \
         (name, eaten_at, calories, protein_g, fat_g, carbs_g, note, date, domain, source, \
          created_at, updated_at) \
         VALUES (?, {}, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        time_placeholder(conn)
    );
    let now = db_now();
    let id = conn
        .insert(
            &sql,
            vec![
                meal.name.clone().into(),
                meal.eaten_at.map(sql_time).unwrap_or(SqlVal::NullText),
                SqlVal::float_opt(meal.calories),
                SqlVal::float_opt(meal.protein_g),
                SqlVal::float_opt(meal.fat_g),
                SqlVal::float_opt(meal.carbs_g),
                SqlVal::text_opt(meal.note.clone()),
                meal.on_date.into(),
                DOMAIN.into(),
                meal.source.clone().into(),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await?;

    get_meal(conn, id)
        .await?
        .ok_or_else(|| CoreError::Internal(format!("meal_logs row {id} missing after insert")))
}

/// Update an existing meal in place. Returns `None` when the id does not exist.
pub async fn update_meal(
    conn: &mut Conn,
    meal_id: i64,
    meal: &MealUpdate,
) -> CoreResult<Option<MealLog>> {
    update_meal_with_override(conn, meal_id, meal, false).await
}

/// Update an existing meal with explicit conflict-override control.
pub async fn update_meal_with_override(
    conn: &mut Conn,
    meal_id: i64,
    meal: &MealUpdate,
    override_conflict: bool,
) -> CoreResult<Option<MealLog>> {
    validate_macros(meal.calories, meal.protein_g, meal.fat_g, meal.carbs_g)?;
    let entity_ref = format!("meal:{}", meal.on_date);
    conflict_engine::enforce(
        conn,
        Domain::Nutrition.as_str(),
        Some(json!({"name": meal.name.as_str(), "calories": meal.calories})),
        override_conflict,
        &entity_ref,
        false,
    )
    .await?;
    let sql = format!(
        "UPDATE meal_logs SET date = ?, name = ?, eaten_at = {}, calories = ?, protein_g = ?, \
         fat_g = ?, carbs_g = ?, note = ?, updated_at = ? WHERE id = ?",
        time_placeholder(conn)
    );
    let affected = conn
        .execute(
            &sql,
            vec![
                meal.on_date.into(),
                meal.name.clone().into(),
                meal.eaten_at.map(sql_time).unwrap_or(SqlVal::NullText),
                SqlVal::float_opt(meal.calories),
                SqlVal::float_opt(meal.protein_g),
                SqlVal::float_opt(meal.fat_g),
                SqlVal::float_opt(meal.carbs_g),
                SqlVal::text_opt(meal.note.clone()),
                SqlVal::DateTime(db_now()),
                meal_id.into(),
            ],
        )
        .await?;
    if affected == 0 {
        return Ok(None);
    }
    get_meal(conn, meal_id).await
}

pub async fn delete_meal(conn: &mut Conn, meal_id: i64) -> CoreResult<bool> {
    let affected = conn
        .execute(
            "DELETE FROM meal_logs WHERE id = ?",
            vitals_core::params![meal_id],
        )
        .await?;
    Ok(affected > 0)
}

// ── Queries ──────────────────────────────────────────────────────────────────

const EATEN_AT_ORDER: &str = "CASE WHEN eaten_at IS NULL THEN 1 ELSE 0 END, eaten_at ASC, id ASC";

pub async fn list_meals_for_date(conn: &mut Conn, on_date: Date) -> CoreResult<Vec<MealLog>> {
    let rows = conn
        .query_all(
            &format!("SELECT * FROM meal_logs WHERE date = ? ORDER BY {EATEN_AT_ORDER}"),
            vitals_core::params![on_date],
        )
        .await?;
    rows.iter().map(meal_from_row).collect()
}

/// Today's meals (business date from the configured local timezone).
pub async fn today_meals(conn: &mut Conn) -> CoreResult<Vec<MealLog>> {
    list_meals_for_date(conn, today_local()).await
}

pub async fn list_meals(
    conn: &mut Conn,
    start: Option<Date>,
    end: Option<Date>,
) -> CoreResult<Vec<MealLog>> {
    let mut sql = String::from("SELECT * FROM meal_logs WHERE 1 = 1");
    let mut params: Vec<SqlVal> = Vec::new();
    if let Some(start) = start {
        sql.push_str(" AND date >= ?");
        params.push(start.into());
    }
    if let Some(end) = end {
        sql.push_str(" AND date <= ?");
        params.push(end.into());
    }
    sql.push_str(&format!(" ORDER BY date DESC, {EATEN_AT_ORDER}"));
    let rows = conn.query_all(&sql, params).await?;
    rows.iter().map(meal_from_row).collect()
}

// ── Summaries ────────────────────────────────────────────────────────────────

fn add_compensated(sum: &mut f64, comp: &mut f64, value: f64) {
    // Neumaier compensated summation, matching Python 3.12+ builtin sum() for
    // floats closely enough to avoid 610.8999999999999-style drift.
    let next = *sum + value;
    if sum.abs() >= value.abs() {
        *comp += (*sum - next) + value;
    } else {
        *comp += (value - next) + *sum;
    }
    *sum = next;
}

pub fn sum_macros(meals: &[MealLog]) -> MacroTotals {
    sum_macros_iter(meals.iter())
}

fn sum_macros_iter<'a>(meals: impl IntoIterator<Item = &'a MealLog>) -> MacroTotals {
    let mut sums = [0.0f64; 4];
    let mut comps = [0.0f64; 4];
    let mut nonzero = [false; 4];
    for meal in meals {
        let values = [meal.calories, meal.protein_g, meal.fat_g, meal.carbs_g];
        for (index, raw) in values.into_iter().enumerate() {
            let value = raw.unwrap_or(0.0);
            if value == 0.0 && !value.is_nan() {
                continue;
            }
            nonzero[index] = true;
            add_compensated(&mut sums[index], &mut comps[index], value);
        }
    }
    MacroTotals {
        calories: if nonzero[0] { sums[0] + comps[0] } else { 0.0 },
        protein_g: if nonzero[1] { sums[1] + comps[1] } else { 0.0 },
        fat_g: if nonzero[2] { sums[2] + comps[2] } else { 0.0 },
        carbs_g: if nonzero[3] { sums[3] + comps[3] } else { 0.0 },
        nonzero,
    }
}

fn round1(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    (value * 10.0).round_ties_even() / 10.0
}

fn totals_value(totals: &MacroTotals) -> Value {
    totals.to_json()
}

/// Share (%) of macro-derived energy from protein/fat/carbs (Atwater factors).
/// Accepts the `totals` object shape, tolerating missing/`None` keys.
pub fn macro_energy_shares(totals: &Value) -> Value {
    let get = |key: &str| -> f64 {
        totals
            .get(key)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
    };
    let protein = get("protein_g") * KCAL_PER_G_PROTEIN;
    let fat = get("fat_g") * KCAL_PER_G_FAT;
    let carbs = get("carbs_g") * KCAL_PER_G_CARBS;
    let total = protein + fat + carbs;
    if total <= 0.0 {
        return json!({"protein": 0.0, "fat": 0.0, "carbs": 0.0});
    }
    json!({
        "protein": round1(protein / total * 100.0),
        "fat": round1(fat / total * 100.0),
        "carbs": round1(carbs / total * 100.0),
    })
}

fn on_track(totals: &MacroTotals, goals: &NutritionGoals) -> Value {
    json!({
        "calories": goals.calories_min as f64 <= totals.calories
            && totals.calories <= goals.calories_max as f64,
        "protein": totals.protein_g >= goals.protein_target_g,
    })
}

pub async fn daily_summary(conn: &mut Conn, on_date: Date, cfg: &CoreConfig) -> CoreResult<Value> {
    let meals = list_meals_for_date(conn, on_date).await?;
    let totals = sum_macros(&meals);
    let goals = get_goals(cfg);
    Ok(json!({
        "date": on_date.to_string(),
        "totals": totals_value(&totals),
        "meal_count": meals.len() as i64,
        "goals": goals.to_json(),
        "on_track": on_track(&totals, &goals),
    }))
}

pub async fn nutrition_summary(
    conn: &mut Conn,
    start: Date,
    end: Date,
    cfg: &CoreConfig,
) -> CoreResult<Value> {
    let meals = list_meals(conn, Some(start), Some(end)).await?;
    let totals = sum_macros(&meals);
    let goals = get_goals(cfg);

    let mut per_day: HashMap<Date, Vec<&MealLog>> = HashMap::new();
    for meal in &meals {
        per_day.entry(meal.date).or_default().push(meal);
    }

    let mut daily: Vec<Value> = Vec::new();
    let mut days_with_logs = 0i64;
    let mut day = start;
    while day <= end {
        let day_meals = per_day.get(&day).map(Vec::as_slice).unwrap_or(&[]);
        let day_totals = sum_macros_iter(day_meals.iter().copied());
        if !day_meals.is_empty() {
            days_with_logs += 1;
        }
        let mut item = Map::new();
        item.insert("date".to_string(), Value::String(day.to_string()));
        item.insert(
            "meal_count".to_string(),
            Value::from(day_meals.len() as i64),
        );
        item.insert(
            "calories".to_string(),
            macro_json(day_totals.calories, day_totals.nonzero[0]),
        );
        item.insert(
            "protein_g".to_string(),
            macro_json(day_totals.protein_g, day_totals.nonzero[1]),
        );
        item.insert(
            "fat_g".to_string(),
            macro_json(day_totals.fat_g, day_totals.nonzero[2]),
        );
        item.insert(
            "carbs_g".to_string(),
            macro_json(day_totals.carbs_g, day_totals.nonzero[3]),
        );
        daily.push(Value::Object(item));
        day += 1.day();
    }

    Ok(json!({
        "period": {
            "start": start.to_string(),
            "end": end.to_string(),
        },
        "totals": totals_value(&totals),
        "meal_count": meals.len() as i64,
        "days_with_logs": days_with_logs,
        "per_day": daily,
        "goals": goals.to_json(),
        "on_track": if days_with_logs == 1 {
            on_track(&totals, &goals)
        } else {
            Value::Null
        },
    }))
}

// ── Conflict-engine resolver ─────────────────────────────────────────────────

/// Today's macro totals as a single conflict-engine match item.
///
/// Always returns one item (zeros on an empty day), matching Python's
/// `resolve_today`; rules like `calories: {$gt: 4000}` compare against the
/// running daily total rather than a single meal.
pub async fn resolve_today(conn: &mut Conn) -> CoreResult<Vec<Value>> {
    let meals = list_meals_for_date(conn, today_local()).await?;
    Ok(vec![sum_macros(&meals).to_json()])
}

// ── Scheduler job ────────────────────────────────────────────────────────────

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Once-daily check (23:00 local) for nutrition rules that need a complete
/// day's totals. Evaluates the totals of `on_date` itself (not wall-clock
/// "today") as the proposed nutrition state, so a misfire after midnight still
/// closes the day the tick was scheduled for. Also clears alerts for day-end
/// rules that no longer match.
pub async fn enforce_day_end_rules(
    conn: &mut Conn,
    on_date: Option<Date>,
) -> CoreResult<Vec<conflict_engine::Violation>> {
    let today = on_date.unwrap_or_else(today_local);
    let entity_ref = format!("meal:{today}");
    let meals = list_meals_for_date(conn, today).await?;
    let totals = sum_macros(&meals).to_json();
    let violations =
        conflict_engine::evaluate(conn, Domain::Nutrition.as_str(), Some(totals), true).await?;

    let mut fired: HashMap<i64, &conflict_engine::Violation> = HashMap::new();
    for violation in &violations {
        if json_truthy(violation.params.get("day_end_only")) {
            if let Some(id) = violation.rule_id {
                fired.insert(id, violation);
            }
        }
    }
    let rule_rows = conn
        .query_all(
            "SELECT id, params FROM conflict_rules WHERE active = ? AND (domain_a = ? OR domain_b = ?)",
            vitals_core::params![true, Domain::Nutrition.as_str(), Domain::Nutrition.as_str()],
        )
        .await?;
    for row in rule_rows {
        let params = row.opt_json("params").unwrap_or(Value::Null);
        if !json_truthy(params.get("day_end_only")) {
            continue;
        }
        let Some(rule_id) = row.int("id") else {
            continue;
        };
        let key = format!("conflict:{rule_id}");
        let Some(violation) = fired.get(&rule_id) else {
            alerts_service::resolve_superseded(conn, &key, None, None).await?;
            continue;
        };
        alerts_service::resolve_superseded(conn, &key, Some(&entity_ref), None).await?;
        alerts_service::raise_alert(
            conn,
            Domain::Nutrition.as_str(),
            &violation.severity,
            &violation.message,
            &key,
            &entity_ref,
            false,
        )
        .await?;
    }
    Ok(violations)
}

pub async fn day_end_job(
    db: &Db,
    redis: Option<&RedisHandle>,
) -> CoreResult<Vec<conflict_engine::Violation>> {
    day_end_job_on(db, redis, None).await
}

/// Day-end job for an explicit logical date (from the scheduler's fire time),
/// used when a misfired tick runs after midnight.
pub async fn day_end_job_on(
    db: &Db,
    _redis: Option<&RedisHandle>,
    on_date: Option<Date>,
) -> CoreResult<Vec<conflict_engine::Violation>> {
    let mut conn = db.acquire().await?;
    conn.begin().await?;
    let violations = match enforce_day_end_rules(&mut conn, on_date).await {
        Ok(violations) => violations,
        Err(error) => {
            let _ = conn.rollback().await;
            return Err(error);
        }
    };
    conn.commit().await?;
    Ok(violations)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macro_energy_shares_uses_atwater_factors() {
        let shares = macro_energy_shares(&json!({
            "protein_g": 100,
            "fat_g": 100,
            "carbs_g": 100,
        }));
        assert!((shares["protein"].as_f64().unwrap_or(0.0) - 23.5).abs() < 0.1);
        assert!((shares["fat"].as_f64().unwrap_or(0.0) - 52.9).abs() < 0.1);
        assert!((shares["carbs"].as_f64().unwrap_or(0.0) - 23.5).abs() < 0.1);
        let sum: f64 = ["protein", "fat", "carbs"]
            .iter()
            .map(|k| shares[*k].as_f64().unwrap_or(0.0))
            .sum();
        assert_eq!(sum.round() as i64, 100);
    }

    #[test]
    fn macro_energy_shares_empty_day_is_all_zero() {
        assert_eq!(
            macro_energy_shares(&json!({"protein_g": 0, "fat_g": 0, "carbs_g": 0})),
            json!({"protein": 0.0, "fat": 0.0, "carbs": 0.0})
        );
    }

    #[test]
    fn macro_energy_shares_handles_missing_and_none_keys() {
        assert_eq!(
            macro_energy_shares(&json!({"protein_g": null, "carbs_g": 50})),
            json!({"protein": 0.0, "fat": 0.0, "carbs": 100.0})
        );
    }

    #[test]
    fn sum_macros_empty_is_integer_zero_and_compensates_drift() {
        let empty = sum_macros(&[]);
        assert_eq!(
            empty.to_json(),
            json!({"calories": 0, "protein_g": 0, "fat_g": 0, "carbs_g": 0})
        );
        assert!(
            empty.to_json()["calories"].is_i64(),
            "empty sum must serialize as JSON integer"
        );
        assert_eq!(
            macro_json(610.8999999999999, true),
            json!(610.8999999999999)
        );
        let mut sum = 0.0;
        let mut comp = 0.0;
        for value in [1e16, 1.0, -1e16] {
            add_compensated(&mut sum, &mut comp, value);
        }
        assert_eq!(sum + comp, 1.0);
    }

    #[test]
    fn goals_read_config_values() {
        let mut cfg = CoreConfig::defaults();
        cfg.nutrition_protein_target_g = 180.0;
        cfg.nutrition_calories_min = 1500;
        cfg.nutrition_calories_max = 2000;
        let goals = get_goals(&cfg);
        assert_eq!(goals.protein_target_g, 180.0);
        assert_eq!(goals.calories_min, 1500);
        assert_eq!(goals.calories_max, 2000);
    }

    #[test]
    fn meal_patch_merge_keeps_omitted_fields_and_clears_explicit_nulls() {
        let existing = MealLog {
            id: 1,
            date: jiff::civil::date(2026, 7, 11),
            domain: DOMAIN.to_string(),
            source: "manual".to_string(),
            name: "Eggs".to_string(),
            eaten_at: Some(jiff::civil::time(8, 30, 0, 0)),
            calories: Some(420.0),
            protein_g: Some(32.0),
            fat_g: Some(20.0),
            carbs_g: Some(5.0),
            note: Some("boiled".to_string()),
        };
        let patch = MealPatch {
            calories: Some(Some(500.0)),
            protein_g: Some(None),
            ..Default::default()
        };
        let update = merge_meal_patch(&existing, &patch);
        assert_eq!(update.on_date, existing.date);
        assert_eq!(update.name, "Eggs");
        assert_eq!(update.eaten_at, existing.eaten_at);
        assert_eq!(update.calories, Some(500.0));
        assert_eq!(update.protein_g, None);
        assert_eq!(update.fat_g, Some(20.0));
        assert_eq!(update.note.as_deref(), Some("boiled"));

        let mut clear_patch = MealPatch {
            note: Some(Some("new".to_string())),
            ..Default::default()
        };
        clear_patch.clear("note");
        let update = merge_meal_patch(&existing, &clear_patch);
        assert_eq!(update.note, None);
    }

    #[test]
    fn validate_macros_rejects_negative_and_non_finite_values() {
        assert!(validate_macros(Some(100.0), Some(20.0), Some(5.0), Some(10.0)).is_ok());
        assert!(validate_macros(Some(-1.0), None, None, None).is_err());
        assert!(validate_macros(None, Some(-0.1), None, None).is_err());
        assert!(validate_macros(None, None, Some(f64::NAN), None).is_err());
        assert!(validate_macros(None, None, None, Some(f64::INFINITY)).is_err());
    }
}
