//! Body-composition metric registry & normalization (pure logic, no DB/I/O),
//! ported from `vitals/services/analytics/body_metrics.py`.

use crate::analytics::round_to;
use crate::i18n;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

pub const CAT_COMPOSITION: &str = "composition";
pub const CAT_WATER: &str = "water";
pub const CAT_SEGMENTAL: &str = "segmental";
pub const CAT_SCORE: &str = "score";
pub const CAT_DERIVED: &str = "derived";
pub const CAT_OTHER: &str = "other";

pub const SEGMENTS: &[&str] = &["right_arm", "left_arm", "trunk", "right_leg", "left_leg"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricDef {
    pub key: &'static str,
    pub ru: &'static str,
    pub en: &'static str,
    pub unit: Option<&'static str>,
    pub category: &'static str,
    pub headline: bool,
}

pub static METRIC_REGISTRY: &[MetricDef] = &[
    MetricDef {
        key: "weight",
        ru: "Вес",
        en: "Weight",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "skeletal_muscle_mass",
        ru: "Скелетно-мышечная масса",
        en: "Skeletal Muscle Mass",
        unit: Some("кг"),
        category: "composition",
        headline: true,
    },
    MetricDef {
        key: "body_fat_mass",
        ru: "Жировая масса",
        en: "Body Fat Mass",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "body_fat_pct",
        ru: "Процент жира",
        en: "Percent Body Fat",
        unit: Some("%"),
        category: "composition",
        headline: true,
    },
    MetricDef {
        key: "lean_body_mass",
        ru: "Безжировая масса",
        en: "Lean Body Mass",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "fat_free_mass",
        ru: "Тощая масса",
        en: "Fat Free Mass",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "soft_lean_mass",
        ru: "Сухая мышечная масса",
        en: "Soft Lean Mass",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "protein",
        ru: "Белок",
        en: "Protein",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "minerals",
        ru: "Минералы",
        en: "Minerals",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "bone_mineral_content",
        ru: "Костная масса",
        en: "Bone Mineral Content",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "active_cell_mass",
        ru: "Активная клеточная масса",
        en: "Active Cell Mass",
        unit: Some("кг"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "active_cell_mass_pct",
        ru: "Доля активной клеточной массы",
        en: "Active Cell Mass %",
        unit: Some("%"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "visceral_fat_area",
        ru: "Площадь висцерального жира",
        en: "Visceral Fat Area",
        unit: Some("см²"),
        category: "composition",
        headline: true,
    },
    MetricDef {
        key: "visceral_fat_level",
        ru: "Уровень висцерального жира",
        en: "Visceral Fat Level",
        unit: None,
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "skeletal_muscle_mass_pct",
        ru: "Доля скелетно-мышечной массы",
        en: "Skeletal Muscle Mass %",
        unit: Some("%"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "height",
        ru: "Рост",
        en: "Height",
        unit: Some("см"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "waist_circumference",
        ru: "Окружность талии",
        en: "Waist Circumference",
        unit: Some("см"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "hip_circumference",
        ru: "Окружность бёдер",
        en: "Hip Circumference",
        unit: Some("см"),
        category: "composition",
        headline: false,
    },
    MetricDef {
        key: "total_body_water",
        ru: "Общая жидкость организма",
        en: "Total Body Water",
        unit: Some("л"),
        category: "water",
        headline: false,
    },
    MetricDef {
        key: "intracellular_water",
        ru: "Внутриклеточная жидкость",
        en: "Intracellular Water",
        unit: Some("л"),
        category: "water",
        headline: false,
    },
    MetricDef {
        key: "extracellular_water",
        ru: "Внеклеточная жидкость",
        en: "Extracellular Water",
        unit: Some("л"),
        category: "water",
        headline: false,
    },
    MetricDef {
        key: "ecw_tbw_ratio",
        ru: "Отношение ВнеКЖ/ОВО",
        en: "ECW/TBW Ratio",
        unit: None,
        category: "water",
        headline: true,
    },
    MetricDef {
        key: "phase_angle",
        ru: "Фазовый угол",
        en: "Phase Angle",
        unit: Some("°"),
        category: "score",
        headline: true,
    },
    MetricDef {
        key: "inbody_score",
        ru: "Балл InBody",
        en: "InBody Score",
        unit: None,
        category: "score",
        headline: true,
    },
    MetricDef {
        key: "bmi",
        ru: "Индекс массы тела",
        en: "BMI",
        unit: Some("кг/м²"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "bmr",
        ru: "Основной обмен",
        en: "Basal Metabolic Rate",
        unit: Some("ккал"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "bmr_per_m2",
        ru: "Удельный основной обмен",
        en: "BMR per m²",
        unit: Some("ккал/м²"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "skeletal_muscle_index",
        ru: "Индекс скелетной мускулатуры",
        en: "Skeletal Muscle Index",
        unit: Some("кг/м²"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "waist_hip_ratio",
        ru: "Отношение талия/бёдра",
        en: "Waist-Hip Ratio",
        unit: None,
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "obesity_degree",
        ru: "Степень ожирения",
        en: "Obesity Degree",
        unit: Some("%"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "target_weight",
        ru: "Целевой вес",
        en: "Target Weight",
        unit: Some("кг"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "weight_control",
        ru: "Контроль веса",
        en: "Weight Control",
        unit: Some("кг"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "fat_control",
        ru: "Контроль жира",
        en: "Fat Control",
        unit: Some("кг"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "muscle_control",
        ru: "Контроль мышц",
        en: "Muscle Control",
        unit: Some("кг"),
        category: "derived",
        headline: false,
    },
    MetricDef {
        key: "segmental_lean",
        ru: "Мышцы по сегментам",
        en: "Segmental Lean",
        unit: Some("кг"),
        category: "segmental",
        headline: false,
    },
    MetricDef {
        key: "segmental_lean_pct",
        ru: "Мышцы по сегментам, % нормы",
        en: "Segmental Lean, % of norm",
        unit: Some("%"),
        category: "segmental",
        headline: false,
    },
    MetricDef {
        key: "segmental_fat",
        ru: "Жир по сегментам",
        en: "Segmental Fat",
        unit: Some("кг"),
        category: "segmental",
        headline: false,
    },
    MetricDef {
        key: "segmental_fat_pct",
        ru: "Жир по сегментам, % нормы",
        en: "Segmental Fat, % of norm",
        unit: Some("%"),
        category: "segmental",
        headline: false,
    },
    MetricDef {
        key: "segmental_ecw_ratio",
        ru: "ВКЖ/ОКЖ по сегментам",
        en: "Segmental ECW/TBW",
        unit: None,
        category: "segmental",
        headline: false,
    },
];

pub static HEADLINE_KEYS: &[&str] = &[
    "skeletal_muscle_mass",
    "body_fat_pct",
    "visceral_fat_area",
    "ecw_tbw_ratio",
    "phase_angle",
    "inbody_score",
];

pub fn metric_def(key: &str) -> Option<&'static MetricDef> {
    METRIC_REGISTRY.iter().find(|m| m.key == key)
}

pub static LABEL_ALIASES: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut m = HashMap::new();

    m.insert("вес", "weight");
    m.insert("масса тела", "weight");
    m.insert("weight", "weight");
    m.insert("скелетно-мышечная масса", "skeletal_muscle_mass");
    m.insert("скелетная мышечная масса", "skeletal_muscle_mass");
    m.insert("масса скелетной мускулатуры", "skeletal_muscle_mass");
    m.insert("смм", "skeletal_muscle_mass");
    m.insert("skeletal muscle mass", "skeletal_muscle_mass");
    m.insert("smm", "skeletal_muscle_mass");
    m.insert("жировая масса", "body_fat_mass");
    m.insert("масса жира", "body_fat_mass");
    m.insert("body fat mass", "body_fat_mass");
    m.insert("bfm", "body_fat_mass");
    m.insert("содержание жира в теле", "body_fat_mass");
    m.insert("процент жира", "body_fat_pct");
    m.insert("процент жировой массы", "body_fat_pct");
    m.insert("содержание жира", "body_fat_pct");
    m.insert("percent body fat", "body_fat_pct");
    m.insert("pbf", "body_fat_pct");
    m.insert("body fat percentage", "body_fat_pct");
    m.insert("% жира", "body_fat_pct");
    m.insert("процентное содержание жира", "body_fat_pct");
    m.insert("классификация по проценту жировой массы", "body_fat_pct");
    m.insert(
        "жировая масса (кг), нормированная по росту",
        "body_fat_mass",
    );
    m.insert("безжировая масса", "lean_body_mass");
    m.insert("lean body mass", "lean_body_mass");
    m.insert("lbm", "lean_body_mass");
    m.insert("тощая масса", "fat_free_mass");
    m.insert("fat free mass", "fat_free_mass");
    m.insert("ffm", "fat_free_mass");
    m.insert("сухая мышечная масса", "soft_lean_mass");
    m.insert("soft lean mass", "soft_lean_mass");
    m.insert("slm", "soft_lean_mass");
    m.insert("белок", "protein");
    m.insert("protein", "protein");
    m.insert("протеин", "protein");
    m.insert("минералы", "minerals");
    m.insert("минеральные вещества", "minerals");
    m.insert("minerals", "minerals");
    m.insert("mineral", "minerals");
    m.insert("костная масса", "bone_mineral_content");
    m.insert("минералы костей", "bone_mineral_content");
    m.insert("bone mineral content", "bone_mineral_content");
    m.insert("bmc", "bone_mineral_content");
    m.insert("активная клеточная масса", "active_cell_mass");
    m.insert("active cell mass", "active_cell_mass");
    m.insert("акм", "active_cell_mass");
    m.insert("активная масса клеток", "active_cell_mass");
    m.insert("доля активной клеточной массы", "active_cell_mass_pct");
    m.insert("% акм", "active_cell_mass_pct");
    m.insert("доля скелетно-мышечной массы", "skeletal_muscle_mass_pct");
    m.insert("рост", "height");
    m.insert("height", "height");
    m.insert("окр. талии", "waist_circumference");
    m.insert("окружность талии", "waist_circumference");
    m.insert("waist circumference", "waist_circumference");
    m.insert("окр. бедер", "hip_circumference");
    m.insert("окружность бедер", "hip_circumference");
    m.insert("hip circumference", "hip_circumference");
    m.insert("минеральная масса тела", "minerals");
    m.insert("соотношение талии/бедра", "waist_hip_ratio");
    m.insert("площадь висцерального жира", "visceral_fat_area");
    m.insert("висцеральный жир", "visceral_fat_area");
    m.insert("visceral fat area", "visceral_fat_area");
    m.insert("vfa", "visceral_fat_area");
    m.insert("уровень висцерального жира", "visceral_fat_level");
    m.insert("visceral fat level", "visceral_fat_level");
    m.insert("vfl", "visceral_fat_level");
    m.insert("общая жидкость организма", "total_body_water");
    m.insert("общая вода организма", "total_body_water");
    m.insert("общая жидкость", "total_body_water");
    m.insert("total body water", "total_body_water");
    m.insert("tbw", "total_body_water");
    m.insert("общее количество воды в организме", "total_body_water");
    m.insert("внутриклеточная жидкость", "intracellular_water");
    m.insert("клеточная жидкость", "intracellular_water");
    m.insert("intracellular water", "intracellular_water");
    m.insert("icw", "intracellular_water");
    m.insert("внутриклеточная вода", "intracellular_water");
    m.insert("внеклеточная жидкость", "extracellular_water");
    m.insert("extracellular water", "extracellular_water");
    m.insert("ecw", "extracellular_water");
    m.insert("внеклеточная вода", "extracellular_water");
    m.insert("отношение внекж/ово", "ecw_tbw_ratio");
    m.insert("ecw/tbw", "ecw_tbw_ratio");
    m.insert("внекж/ово", "ecw_tbw_ratio");
    m.insert("соотношение вкж/окж", "ecw_tbw_ratio");
    m.insert("фазовый угол", "phase_angle");
    m.insert("phase angle", "phase_angle");
    m.insert("полный фазовый угол тела", "phase_angle");
    m.insert("балл inbody", "inbody_score");
    m.insert("балл", "inbody_score");
    m.insert("inbody score", "inbody_score");
    m.insert("score", "inbody_score");
    m.insert("оценка inbody", "inbody_score");
    m.insert("индекс массы тела", "bmi");
    m.insert("имт", "bmi");
    m.insert("bmi", "bmi");
    m.insert("body mass index", "bmi");
    m.insert("основной обмен", "bmr");
    m.insert("базовый обмен", "bmr");
    m.insert("basal metabolic rate", "bmr");
    m.insert("bmr", "bmr");
    m.insert("уровень базального метаболизма", "bmr");
    m.insert("удельный основной обмен", "bmr_per_m2");
    m.insert("индекс скелетной мускулатуры", "skeletal_muscle_index");
    m.insert("skeletal muscle index", "skeletal_muscle_index");
    m.insert("smi", "skeletal_muscle_index");
    m.insert("отношение талия/бедра", "waist_hip_ratio");
    m.insert("waist-hip ratio", "waist_hip_ratio");
    m.insert("whr", "waist_hip_ratio");
    m.insert("от/об", "waist_hip_ratio");
    m.insert("индекс соотношения талия-бедра", "waist_hip_ratio");
    m.insert("степень ожирения", "obesity_degree");
    m.insert("obesity degree", "obesity_degree");
    m.insert("целевой вес", "target_weight");
    m.insert("target weight", "target_weight");
    m.insert("идеальный вес", "target_weight");
    m.insert("контроль веса", "weight_control");
    m.insert("weight control", "weight_control");
    m.insert("контроль жира", "fat_control");
    m.insert("fat control", "fat_control");
    m.insert("контроль мышц", "muscle_control");
    m.insert("muscle control", "muscle_control");
    m
});

pub static SEGMENT_ALIASES: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut m = HashMap::new();
    m.insert("right arm", "right_arm");
    m.insert("правая рука", "right_arm");
    m.insert("ra", "right_arm");
    m.insert("пр. рука", "right_arm");
    m.insert("left arm", "left_arm");
    m.insert("левая рука", "left_arm");
    m.insert("la", "left_arm");
    m.insert("лев. рука", "left_arm");
    m.insert("trunk", "trunk");
    m.insert("туловище", "trunk");
    m.insert("корпус", "trunk");
    m.insert("tr", "trunk");
    m.insert("right leg", "right_leg");
    m.insert("правая нога", "right_leg");
    m.insert("rl", "right_leg");
    m.insert("пр. нога", "right_leg");
    m.insert("left leg", "left_leg");
    m.insert("левая нога", "left_leg");
    m.insert("ll", "left_leg");
    m.insert("лев. нога", "left_leg");
    m
});

/// Lower-case, yo->e, collapse whitespace, strip trailing colon/units noise.
pub fn norm_label(text: &str) -> String {
    let lowered = text.trim().to_lowercase().replace('ё', "е");
    let collapsed = lowered.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_matches(|c| c == ' ' || c == ':' || c == '*')
        .to_string()
}

fn is_slug_char(c: char) -> bool {
    c.is_ascii_digit() || c.is_ascii_lowercase() || ('а'..='я').contains(&c)
}

/// Stable key for an unrecognised label.
pub fn slugify(label: &str) -> String {
    let s = norm_label(label);
    let mut out = String::new();
    let mut pending_sep = false;
    for c in s.chars() {
        if is_slug_char(c) {
            if pending_sep && !out.is_empty() {
                out.push('_');
            }
            pending_sep = false;
            out.push(c);
        } else {
            pending_sep = true;
        }
    }
    let out = out.trim_matches('_').to_string();
    let out = if out.is_empty() {
        "metric".to_string()
    } else {
        out
    };
    out.chars().take(64).collect()
}

fn strip_trailing_paren(s: &str) -> Option<String> {
    let trimmed = s.trim_end();
    if !trimmed.ends_with(')') {
        return None;
    }
    let open = trimmed.rfind('(')?;
    let inner = &trimmed[open + 1..trimmed.len() - 1];
    if inner.contains('(') || inner.contains(')') {
        return None;
    }
    Some(trimmed[..open].trim_end().to_string())
}

fn frequency_khz(norm_label: &str) -> Option<String> {
    let chars: Vec<char> = norm_label.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i + 1 < chars.len()
            && (chars[i] == '.' || chars[i] == ',')
            && chars[i + 1].is_ascii_digit()
        {
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
        }
        let token: String = chars[start..i].iter().collect();
        let mut number: f64 = match token.replace(',', ".").parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let mut has_m = false;
        if i < chars.len() && (chars[i] == 'm' || chars[i] == 'м') {
            has_m = true;
            i += 1;
        }
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let mut has_k = false;
        if i < chars.len() && (chars[i] == 'k' || chars[i] == 'к') {
            has_k = true;
            i += 1;
        }
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let rest: String = chars[i..].iter().collect();
        if rest.starts_with("hz") || rest.starts_with("гц") {
            if has_m {
                number *= 1000.0;
            } else if !has_k {
                number /= 1000.0;
            }
            return Some(crate::progression::format_g(number));
        }
    }
    None
}

fn looks_like_impedance(norm_label: &str) -> bool {
    if norm_label.contains('ω')
        || norm_label.contains("импеданс")
        || norm_label.contains("impedance")
        || norm_label.contains("сопротивлен")
    {
        return true;
    }
    let chars: Vec<char> = norm_label.chars().collect();
    for i in 0..chars.len() {
        if chars[i] == 'z' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == '(' {
                return true;
            }
        }
    }
    false
}

fn segmental_key(norm_label: &str, unit: Option<&str>) -> String {
    if ["вкж", "ecw", "внеклет", "extracellular"]
        .iter()
        .any(|h| norm_label.contains(h))
    {
        return "segmental_ecw_ratio".to_string();
    }
    if looks_like_impedance(norm_label) {
        return match frequency_khz(norm_label) {
            Some(freq) => format!("segmental_impedance_{freq}khz"),
            None => "segmental_impedance".to_string(),
        };
    }
    let pct = unit.map(|u| u.trim()) == Some("%");
    let base = if ["жир", "fat"].iter().any(|h| norm_label.contains(h)) {
        "segmental_fat"
    } else if ["мыш", "lean", "muscle", "безжир", "тощ"]
        .iter()
        .any(|h| norm_label.contains(h))
    {
        "segmental_lean"
    } else {
        "segmental_unlabeled"
    };
    if pct {
        format!("{base}_pct")
    } else {
        base.to_string()
    }
}

/// Map a printed/loose limb label onto one of `SEGMENTS` (or None).
pub fn canonical_segment(value: Option<&str>) -> Option<&'static str> {
    let value = value?;
    if value.is_empty() {
        return None;
    }
    let raw = value.trim().to_lowercase().replace('ё', "е");
    if let Some(seg) = SEGMENTS.iter().find(|s| **s == raw) {
        return Some(seg);
    }
    let norm = norm_label(&raw);
    SEGMENT_ALIASES.get(norm.as_str()).copied()
}

/// Resolve a printed label (+ optional segment and unit) to
/// `(metric_key, category, segment)`.
pub fn normalize_metric(
    label: &str,
    segment: Option<&str>,
    unit: Option<&str>,
) -> (String, &'static str, Option<&'static str>) {
    let seg = canonical_segment(segment);
    let norm = norm_label(label);
    if let Some(seg) = seg {
        return (segmental_key(&norm, unit), CAT_SEGMENTAL, Some(seg));
    }
    let mut key = LABEL_ALIASES.get(norm.as_str()).copied();
    if key.is_none() {
        let mut stripped = norm.clone();
        while key.is_none() {
            let Some(next_stripped) = strip_trailing_paren(&stripped) else {
                break;
            };
            if next_stripped == stripped {
                break;
            }
            stripped = next_stripped;
            key = LABEL_ALIASES.get(stripped.as_str()).copied();
        }
    }
    if let Some(key) = key {
        let category = metric_def(key).map(|m| m.category).unwrap_or(CAT_OTHER);
        return (key.to_string(), category, None);
    }
    (slugify(label), CAT_OTHER, None)
}

/// Localised display name for a canonical key, or None for 'other' keys.
pub fn display_name(metric_key: &str, lang: &str) -> Option<&'static str> {
    let spec = metric_def(metric_key)?;
    Some(if lang == "ru" { spec.ru } else { spec.en })
}

pub static UNIT_KEYS: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut m = HashMap::new();
    m.insert("кг", "app.unit.kg");
    m.insert("kg", "app.unit.kg");
    m.insert("см", "app.unit.cm");
    m.insert("cm", "app.unit.cm");
    m.insert("см²", "app.unit.cm2");
    m.insert("cm²", "app.unit.cm2");
    m.insert("см2", "app.unit.cm2");
    m.insert("cm2", "app.unit.cm2");
    m.insert("л", "app.unit.l");
    m.insert("l", "app.unit.l");
    m.insert("кг/м²", "app.unit.kg_m2");
    m.insert("kg/m²", "app.unit.kg_m2");
    m.insert("ккал", "app.unit.kcal");
    m.insert("kcal", "app.unit.kcal");
    m.insert("ккал/м²", "app.unit.kcal_m2");
    m.insert("kcal/m²", "app.unit.kcal_m2");
    m
});

/// The unit of a metric in the screen's language.
pub fn display_unit(metric_key: Option<&str>, lang: &str, raw: Option<&str>) -> String {
    let spec = metric_key.and_then(metric_def);
    let unit = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(spec.and_then(|s| s.unit))
        .unwrap_or("");
    if unit.is_empty() {
        return String::new();
    }
    let lowered = unit.to_lowercase();
    match UNIT_KEYS.get(lowered.as_str()) {
        Some(key) => i18n::t_lang(lang, key, &[]),
        None => unit.to_string(),
    }
}

fn value_of(metrics: &[Value], key: &str, segment: Option<&str>) -> Option<f64> {
    for m in metrics {
        let Some(obj) = m.as_object() else {
            continue;
        };
        let mk = obj.get("metric_key").and_then(|v| v.as_str());
        if mk != Some(key) {
            continue;
        }
        if let Some(seg) = segment {
            let sg = obj.get("segment").and_then(|v| v.as_str());
            if sg != Some(seg) {
                continue;
            }
        }
        let val = obj.get("value");
        let val = match val {
            None | Some(Value::Null) => return None,
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
            Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        };
        return val;
    }
    None
}

/// The scan's measured body-fat %, if present.
pub fn body_fat_pct_from_scan(metrics: &[Value]) -> Option<f64> {
    value_of(metrics, "body_fat_pct", None)
}

/// Lean body mass from the scan: prefer an explicit lean/fat-free metric,
/// else derive from weight and body-fat %.
pub fn lbm_from_scan(metrics: &[Value], weight_kg: Option<f64>) -> Option<f64> {
    let explicit = value_of(metrics, "lean_body_mass", None)
        .or_else(|| value_of(metrics, "fat_free_mass", None));
    if let Some(explicit) = explicit {
        return Some(round_to(explicit, 2));
    }
    let w = weight_kg.or_else(|| value_of(metrics, "weight", None));
    let bf = value_of(metrics, "body_fat_pct", None);
    match (w, bf) {
        (Some(w), Some(bf)) => Some(round_to(w * (1.0 - bf / 100.0), 2)),
        _ => None,
    }
}

/// The scan's own weight reading (bridged into the weight domain).
pub fn weight_from_scan(metrics: &[Value]) -> Option<f64> {
    value_of(metrics, "weight", None)
}
