//! Cross-domain metric registry for the custom chart builder (pure logic, no
//! I/O). Ported from `vitals/services/analytics/chart_registry.py`.
//!
//! Declares every time-series metric a user can plot, across every domain, as a
//! flat list keyed by a globally unique `key`. Simple entries resolve through a
//! generic `GROUP BY date` aggregate over one column; parametrized entries are
//! resolved through their own domain service (labs, Hevy, body scans).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    None,
    LabsMarker,
    HevyExercise,
    BodyScanMetric,
}

impl ParamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ParamKind::None => "none",
            ParamKind::LabsMarker => "labs_marker",
            ParamKind::HevyExercise => "hevy_exercise",
            ParamKind::BodyScanMetric => "body_scan_metric",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    Avg,
    Sum,
    Max,
    Min,
}

impl Aggregate {
    pub fn as_str(self) -> &'static str {
        match self {
            Aggregate::Avg => "avg",
            Aggregate::Sum => "sum",
            Aggregate::Max => "max",
            Aggregate::Min => "min",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transform {
    None,
    Div3600,
    Div60,
}

impl Transform {
    pub fn apply(self, value: f64) -> f64 {
        match self {
            Transform::None => value,
            Transform::Div3600 => value / 3600.0,
            Transform::Div60 => value / 60.0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MetricField {
    pub key: &'static str,
    pub domain: &'static str,
    pub label_ru: &'static str,
    pub label_en: &'static str,
    pub unit: Option<&'static str>,
    pub param_kind: ParamKind,
    pub module_key: Option<&'static str>,
    /// Simple metrics only: the SQL table and column they read.
    pub table: Option<&'static str>,
    pub column: Option<&'static str>,
    pub aggregate: Aggregate,
    /// Simple metrics only: keep only active (non-superseded) weight rows.
    pub active_weights_only: bool,
    pub transform: Transform,
}

impl MetricField {
    pub fn label(&self, lang: &str) -> &'static str {
        if lang == "ru" {
            self.label_ru
        } else {
            self.label_en
        }
    }
}

const fn simple(
    key: &'static str,
    domain: &'static str,
    label_ru: &'static str,
    label_en: &'static str,
    unit: Option<&'static str>,
    table: &'static str,
    column: &'static str,
) -> MetricField {
    MetricField {
        key,
        domain,
        label_ru,
        label_en,
        unit,
        param_kind: ParamKind::None,
        module_key: None,
        table: Some(table),
        column: Some(column),
        aggregate: Aggregate::Avg,
        active_weights_only: false,
        transform: Transform::None,
    }
}

pub static REGISTRY: &[MetricField] = &[
    // ── weight (core) ────────────────────────────────────────────────────────
    MetricField {
        key: "weight.weight_kg",
        domain: "weight",
        label_ru: "Вес",
        label_en: "Weight",
        unit: Some("кг"),
        param_kind: ParamKind::None,
        module_key: None,
        table: Some("weight_logs"),
        column: Some("weight_kg"),
        aggregate: Aggregate::Avg,
        active_weights_only: true,
        transform: Transform::None,
    },
    simple(
        "weight.neck_cm",
        "weight",
        "Окружность шеи",
        "Neck",
        Some("см"),
        "body_measurements",
        "neck_cm",
    ),
    simple(
        "weight.waist_cm",
        "weight",
        "Окружность талии",
        "Waist",
        Some("см"),
        "body_measurements",
        "waist_cm",
    ),
    simple(
        "weight.hips_cm",
        "weight",
        "Окружность бёдер",
        "Hips",
        Some("см"),
        "body_measurements",
        "hips_cm",
    ),
    simple(
        "weight.body_fat_pct",
        "weight",
        "Процент жира (Navy)",
        "Body fat % (Navy)",
        Some("%"),
        "body_measurements",
        "body_fat_pct",
    ),
    simple(
        "weight.lbm_kg",
        "weight",
        "Безжировая масса (Navy)",
        "LBM (Navy)",
        Some("кг"),
        "body_measurements",
        "lbm_kg",
    ),
    // ── garmin (core) ────────────────────────────────────────────────────────
    MetricField {
        transform: Transform::Div3600,
        ..simple(
            "garmin.sleep_hours",
            "garmin",
            "Сон",
            "Sleep",
            Some("ч"),
            "garmin_daily",
            "sleep_seconds",
        )
    },
    simple(
        "garmin.sleep_score",
        "garmin",
        "Оценка сна",
        "Sleep score",
        None,
        "garmin_daily",
        "sleep_score",
    ),
    simple(
        "garmin.resting_hr",
        "garmin",
        "Пульс покоя",
        "Resting HR",
        Some("уд/мин"),
        "garmin_daily",
        "resting_hr",
    ),
    simple(
        "garmin.avg_hr",
        "garmin",
        "Средний пульс за день",
        "Avg HR",
        Some("уд/мин"),
        "garmin_daily",
        "avg_hr",
    ),
    simple(
        "garmin.hrv_avg",
        "garmin",
        "HRV",
        "HRV",
        Some("мс"),
        "garmin_daily",
        "hrv_avg",
    ),
    simple(
        "garmin.avg_respiration",
        "garmin",
        "Частота дыхания",
        "Respiration",
        Some("вд/мин"),
        "garmin_daily",
        "avg_respiration",
    ),
    simple(
        "garmin.spo2_avg",
        "garmin",
        "SpO2",
        "SpO2",
        Some("%"),
        "garmin_daily",
        "spo2_avg",
    ),
    simple(
        "garmin.avg_stress",
        "garmin",
        "Уровень стресса",
        "Stress level",
        None,
        "garmin_daily",
        "avg_stress",
    ),
    simple(
        "garmin.max_stress",
        "garmin",
        "Макс. стресс",
        "Max stress",
        None,
        "garmin_daily",
        "max_stress",
    ),
    simple(
        "garmin.body_battery_high",
        "garmin",
        "Body Battery (макс)",
        "Body Battery high",
        None,
        "garmin_daily",
        "body_battery_high",
    ),
    simple(
        "garmin.body_battery_low",
        "garmin",
        "Body Battery (мин)",
        "Body Battery low",
        None,
        "garmin_daily",
        "body_battery_low",
    ),
    simple(
        "garmin.steps",
        "garmin",
        "Шаги",
        "Steps",
        None,
        "garmin_daily",
        "steps",
    ),
    simple(
        "garmin.floors_climbed",
        "garmin",
        "Этажи",
        "Floors climbed",
        None,
        "garmin_daily",
        "floors_climbed",
    ),
    simple(
        "garmin.active_calories",
        "garmin",
        "Активные калории",
        "Active calories",
        Some("ккал"),
        "garmin_daily",
        "active_calories",
    ),
    simple(
        "garmin.total_calories",
        "garmin",
        "Калории (всего)",
        "Total calories",
        Some("ккал"),
        "garmin_daily",
        "total_calories",
    ),
    simple(
        "garmin.intensity_minutes_moderate",
        "garmin",
        "Умеренная активность",
        "Moderate intensity",
        Some("мин"),
        "garmin_daily",
        "intensity_minutes_moderate",
    ),
    simple(
        "garmin.intensity_minutes_vigorous",
        "garmin",
        "Интенсивная активность",
        "Vigorous intensity",
        Some("мин"),
        "garmin_daily",
        "intensity_minutes_vigorous",
    ),
    simple(
        "garmin.training_readiness",
        "garmin",
        "Готовность к тренировке",
        "Training readiness",
        None,
        "garmin_daily",
        "training_readiness",
    ),
    simple(
        "garmin.vo2max",
        "garmin",
        "VO2max",
        "VO2max",
        None,
        "garmin_daily",
        "vo2max",
    ),
    MetricField {
        aggregate: Aggregate::Sum,
        ..simple(
            "garmin.activity_distance_m",
            "garmin",
            "Дистанция (тренировки)",
            "Activity distance",
            Some("м"),
            "garmin_activities",
            "distance_m",
        )
    },
    MetricField {
        aggregate: Aggregate::Sum,
        ..simple(
            "garmin.activity_calories",
            "garmin",
            "Калории (тренировки)",
            "Activity calories",
            Some("ккал"),
            "garmin_activities",
            "calories",
        )
    },
    simple(
        "garmin.activity_avg_hr",
        "garmin",
        "Средний пульс (тренировки)",
        "Activity avg HR",
        Some("уд/мин"),
        "garmin_activities",
        "avg_hr",
    ),
    MetricField {
        aggregate: Aggregate::Sum,
        transform: Transform::Div60,
        ..simple(
            "garmin.activity_duration",
            "garmin",
            "Длительность тренировок",
            "Activity duration",
            Some("мин"),
            "garmin_activities",
            "duration_seconds",
        )
    },
    MetricField {
        aggregate: Aggregate::Sum,
        ..simple(
            "garmin.activity_elevation",
            "garmin",
            "Набор высоты (тренировки)",
            "Activity elevation gain",
            Some("м"),
            "garmin_activities",
            "elevation_gain_m",
        )
    },
    MetricField {
        aggregate: Aggregate::Max,
        ..simple(
            "garmin.activity_training_effect",
            "garmin",
            "Тренировочный эффект (аэробный)",
            "Training effect (aerobic)",
            None,
            "garmin_activities",
            "training_effect_aerobic",
        )
    },
    simple(
        "garmin.avg_sleep_hr",
        "garmin",
        "Пульс во сне",
        "Sleep HR",
        Some("уд/мин"),
        "garmin_daily",
        "avg_sleep_hr",
    ),
    simple(
        "garmin.spo2_lowest",
        "garmin",
        "SpO2 (мин. за ночь)",
        "SpO2 (night low)",
        Some("%"),
        "garmin_daily",
        "spo2_lowest",
    ),
    simple(
        "garmin.avg_sleep_stress",
        "garmin",
        "Стресс во сне",
        "Sleep stress",
        None,
        "garmin_daily",
        "avg_sleep_stress",
    ),
    simple(
        "garmin.body_battery_change",
        "garmin",
        "Восстановление за ночь",
        "Body Battery change",
        None,
        "garmin_daily",
        "body_battery_change",
    ),
    MetricField {
        transform: Transform::Div60,
        ..simple(
            "garmin.sleep_need",
            "garmin",
            "Потребность сна",
            "Sleep need",
            Some("ч"),
            "garmin_daily",
            "sleep_need_actual",
        )
    },
    simple(
        "garmin.acute_load",
        "garmin",
        "Острая нагрузка",
        "Acute training load",
        None,
        "garmin_daily",
        "acute_load",
    ),
    simple(
        "garmin.load_ratio",
        "garmin",
        "Баланс нагрузки (ACWR)",
        "Load ratio (ACWR)",
        Some("%"),
        "garmin_daily",
        "load_ratio",
    ),
    // ── glp1 (optional) ──────────────────────────────────────────────────────
    MetricField {
        module_key: Some("glp1"),
        aggregate: Aggregate::Sum,
        ..simple(
            "glp1.dose_mg",
            "glp1",
            "Доза GLP-1",
            "GLP-1 dose",
            Some("мг"),
            "glp1_injections",
            "dose_mg",
        )
    },
    MetricField {
        module_key: Some("glp1"),
        aggregate: Aggregate::Max,
        ..simple(
            "glp1.side_effect_severity",
            "glp1",
            "Тяжесть побочных эффектов",
            "Side-effect severity",
            None,
            "glp1_side_effects",
            "severity",
        )
    },
    // ── nutrition (optional) ─────────────────────────────────────────────────
    MetricField {
        module_key: Some("nutrition"),
        aggregate: Aggregate::Sum,
        ..simple(
            "nutrition.calories",
            "nutrition",
            "Калории",
            "Calories",
            Some("ккал"),
            "meal_logs",
            "calories",
        )
    },
    MetricField {
        module_key: Some("nutrition"),
        aggregate: Aggregate::Sum,
        ..simple(
            "nutrition.protein_g",
            "nutrition",
            "Белок",
            "Protein",
            Some("г"),
            "meal_logs",
            "protein_g",
        )
    },
    MetricField {
        module_key: Some("nutrition"),
        aggregate: Aggregate::Sum,
        ..simple(
            "nutrition.fat_g",
            "nutrition",
            "Жиры",
            "Fat",
            Some("г"),
            "meal_logs",
            "fat_g",
        )
    },
    MetricField {
        module_key: Some("nutrition"),
        aggregate: Aggregate::Sum,
        ..simple(
            "nutrition.carbs_g",
            "nutrition",
            "Углеводы",
            "Carbs",
            Some("г"),
            "meal_logs",
            "carbs_g",
        )
    },
    // ── skincare (optional) ──────────────────────────────────────────────────
    MetricField {
        module_key: Some("skincare"),
        aggregate: Aggregate::Max,
        ..simple(
            "skincare.inflammation",
            "skincare",
            "Воспаление",
            "Inflammation",
            None,
            "skincare_observations",
            "inflammation",
        )
    },
    MetricField {
        module_key: Some("skincare"),
        aggregate: Aggregate::Max,
        ..simple(
            "skincare.pih",
            "skincare",
            "Поствоспалительная гиперпигментация",
            "PIH",
            None,
            "skincare_observations",
            "pih",
        )
    },
    // ── parametrized groups ──────────────────────────────────────────────────
    MetricField {
        key: "labs.marker",
        domain: "labs",
        label_ru: "Лабораторный маркер",
        label_en: "Lab marker",
        unit: None,
        param_kind: ParamKind::LabsMarker,
        module_key: None,
        table: None,
        column: None,
        aggregate: Aggregate::Avg,
        active_weights_only: false,
        transform: Transform::None,
    },
    MetricField {
        key: "hevy.working_weight",
        domain: "hevy",
        label_ru: "Рабочий вес (упражнение)",
        label_en: "Working weight (exercise)",
        unit: Some("кг"),
        param_kind: ParamKind::HevyExercise,
        module_key: Some("hevy"),
        table: None,
        column: None,
        aggregate: Aggregate::Avg,
        active_weights_only: false,
        transform: Transform::None,
    },
    MetricField {
        key: "body_comp.metric",
        domain: "body_comp",
        label_ru: "Метрика BIA",
        label_en: "BIA metric",
        unit: None,
        param_kind: ParamKind::BodyScanMetric,
        module_key: Some("body_comp"),
        table: None,
        column: None,
        aggregate: Aggregate::Avg,
        active_weights_only: false,
        transform: Transform::None,
    },
];

/// Domain group labels for the builder UI (ru, en).
pub static DOMAIN_LABELS: &[(&str, &str, &str)] = &[
    ("weight", "Вес", "Weight"),
    ("garmin", "Организм", "Garmin"),
    ("glp1", "GLP-1", "GLP-1"),
    ("nutrition", "Питание", "Nutrition"),
    ("skincare", "Кожа", "Skincare"),
    ("labs", "Анализы", "Labs"),
    ("hevy", "Тренировки", "Workouts"),
    ("body_comp", "Состав тела", "Body composition"),
];

/// Look up a metric by key. `None` for an unknown key — callers turn that into a
/// user-facing validation error (Python raises `KeyError`).
pub fn get(key: &str) -> Option<&'static MetricField> {
    REGISTRY.iter().find(|m| m.key == key)
}

pub fn metrics_for_domain(domain: &str) -> Vec<&'static MetricField> {
    REGISTRY.iter().filter(|m| m.domain == domain).collect()
}

/// Distinct domains in registry order (first-seen).
pub fn all_domains() -> Vec<&'static str> {
    let mut out = Vec::new();
    for m in REGISTRY {
        if !out.contains(&m.domain) {
            out.push(m.domain);
        }
    }
    out
}

pub fn domain_label(domain: &str, lang: &str) -> String {
    for (key, ru, en) in DOMAIN_LABELS {
        if *key == domain {
            return if lang == "ru" { *ru } else { *en }.to_string();
        }
    }
    domain.to_string()
}
