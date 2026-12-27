//! Full Labs dashboard view collection.

use std::collections::HashMap;

use serde_json::{json, Value};

use vitals_core::db::Conn;
use vitals_core::errors::CoreResult;
use vitals_core::timeutils::{format_date, today_local};

use crate::labs_alerts::refresh_alerts;
use crate::labs_catalog::list_markers;
use crate::labs_logic::{
    base_marker_key, display_decimals, group_lab_results, is_out_of_range, normalize_marker,
    round_decimals,
};
use crate::models::{lab_result_from_row, LabMarker, LabResult};

const CATEGORY_BLOOD: &[&str] = &[
    "гемоглобин",
    "гематокрит",
    "эритроциты",
    "лейкоциты",
    "тромбоциты",
    "тромбокрит",
    "средний объем эритроцитов",
    "среднее содержание гемоглобина в эритроците",
    "средняя концентрация гемоглобина в эритроците",
    "гетерогенность эритроцитов по объему",
    "средний объем тромбоцитов",
    "гетерогенность тромбоцитов по объему",
    "нейтрофилы",
    "нейтрофилы %",
    "лимфоциты",
    "лимфоциты %",
    "моноциты",
    "моноциты %",
    "эозинофилы",
    "эозинофилы %",
    "базофилы",
    "базофилы %",
    "палочкоядерные нейтрофилы",
    "сегментоядерные нейтрофилы",
    "ретикулоциты",
    "цветовой показатель",
    "mcv",
    "mch",
    "mchc",
    "rdw",
    "mpv",
    "pdw",
    "pct",
    "wbc",
    "rbc",
    "hgb",
    "hct",
    "plt",
    "hemoglobin",
    "hematocrit",
    "platelets",
    "leukocytes",
    "erythrocytes",
    "neutrophils",
    "lymphocytes",
    "monocytes",
    "eosinophils",
    "basophils",
];

const CATEGORY_LIPIDS: &[&str] = &[
    "холестерин общий",
    "холестерин-лпвп",
    "холестерин-лпнп",
    "холестерин-лпонп",
    "холестерин не-лпвп",
    "триглицериды",
    "аполипопротеин a1",
    "аполипопротеин b",
    "липопротеин (a)",
    "индекс атерогенности",
    "cholesterol",
    "total cholesterol",
    "hdl",
    "ldl",
    "vldl",
    "triglycerides",
    "apob",
    "apoa1",
];

const CATEGORY_THYROID: &[&str] = &[
    "ттг",
    "т4 свободный",
    "т4 общий",
    "т3 свободный",
    "т3 общий",
    "т4",
    "т3",
    "ат-тпо",
    "ат-тг",
    "тиреоглобулин",
    "кальцитонин",
    "tsh",
    "ft4",
    "ft3",
    "tt4",
    "tt3",
    "anti-tpo",
    "anti-tg",
];

const CATEGORY_HORMONES: &[&str] = &[
    "тестостерон",
    "тестостерон общий",
    "тестостерон свободный",
    "эстрадиол",
    "прогестерон",
    "пролактин",
    "лг",
    "фсг",
    "гспг",
    "дгэа-с",
    "дгэа-сульфат",
    "кортизол",
    "дигидротестостерон",
    "инсулин",
    "с-пептид",
    "ифр-1",
    "соматомедин-с",
    "альдостерон",
    "ренин",
    "testosterone",
    "free testosterone",
    "estradiol",
    "progesterone",
    "prolactin",
    "lh",
    "fsh",
    "shbg",
    "dhea-s",
    "cortisol",
    "dht",
    "insulin",
    "igf-1",
];

const CATEGORY_LIVER_KIDNEY: &[&str] = &[
    "алт",
    "аст",
    "ггт",
    "щелочная фосфатаза",
    "билирубин общий",
    "билирубин прямой",
    "билирубин непрямой",
    "креатинин",
    "мочевина",
    "мочевая кислота",
    "цистатин с",
    "скф",
    "общий белок",
    "альбумин",
    "глобулин",
    "амилаза",
    "липаза",
    "лдг",
    "alt",
    "ast",
    "ggt",
    "alp",
    "bilirubin",
    "creatinine",
    "urea",
    "uric acid",
    "egfr",
    "albumin",
    "total protein",
    "amylase",
    "lipase",
    "ldh",
];

const CATEGORY_MINERALS_VITAMINS: &[&str] = &[
    "ферритин",
    "железо",
    "трансферрин",
    "ожсс",
    "насыщение трансферрина",
    "25-он витамин d",
    "витамин d",
    "витамин b12",
    "витамин b9",
    "витамин b6",
    "витамин a",
    "витамин e",
    "витамин c",
    "фолиевая кислота",
    "магний",
    "цинк",
    "медь",
    "селен",
    "калий",
    "натрий",
    "хлор",
    "кальций",
    "кальций общий",
    "кальций ионизированный",
    "фосфор",
    "йод",
    "ferritin",
    "iron",
    "transferrin",
    "vitamin d",
    "vitamin b12",
    "folate",
    "magnesium",
    "zinc",
    "copper",
    "selenium",
    "potassium",
    "sodium",
    "chloride",
    "calcium",
    "phosphorus",
];

const CATEGORY_INFLAMMATION: &[&str] = &[
    "с-реактивный белок",
    "срб",
    "вч-срб",
    "соэ",
    "прокальцитонин",
    "фибриноген",
    "д-димер",
    "гомоцистеин",
    "интерлейкин-6",
    "фактор некроза опухоли",
    "crp",
    "hs-crp",
    "esr",
    "procalcitonin",
    "fibrinogen",
    "d-dimer",
    "homocysteine",
];

const CATEGORY_URINE: &[&str] = &[
    "цвет мочи",
    "прозрачность мочи",
    "относительная плотность",
    "удельный вес",
    "ph мочи",
    "белок в моче",
    "глюкоза в моче",
    "кетоны",
    "нитриты",
    "уробилиноген",
    "лейкоцитарная эстераза",
    "бактерии в моче",
    "слизь в моче",
    "соли",
    "оксалаты",
    "ураты",
    "фосфаты",
    "цилиндры",
    "эпителий плоский",
    "эпителий переходный",
    "эпителий почечный",
];

const CATEGORY_INFECTIONS: &[&str] = &[
    "антитела к вич",
    "вич",
    "hbsag",
    "anti-hbs",
    "anti-hbc",
    "anti-hcv",
    "сифилис",
    "рпр",
    "anti-cmv",
    "anti-ebv",
    "anti-hsv",
    "igg",
    "igm",
    "антистрептолизин-о",
    "асло",
    "ревматоидный фактор",
];

const CATEGORY_DICT: &[(&str, &str, &[&str])] = &[
    ("blood", "Кровь", CATEGORY_BLOOD),
    ("lipids", "Липиды", CATEGORY_LIPIDS),
    ("thyroid", "Щитовидная", CATEGORY_THYROID),
    ("hormones", "Гормоны", CATEGORY_HORMONES),
    ("liver_kidney", "Печень и почки", CATEGORY_LIVER_KIDNEY),
    (
        "minerals_vitamins",
        "Минералы и витамины",
        CATEGORY_MINERALS_VITAMINS,
    ),
    ("inflammation", "Воспаление", CATEGORY_INFLAMMATION),
    ("urine", "Моча", CATEGORY_URINE),
    ("infections", "Инфекции", CATEGORY_INFECTIONS),
];

/// Map a normalized marker name (or stored catalog category) to a canonical
/// `(group_key, group_label)` pair. Avoids short substring false positives and
/// remaps `hrt_panel` to `hormones` when the HRT module is disabled.
pub fn classify_marker_category(
    marker_name: &str,
    stored_category: Option<&str>,
    hrt_enabled: bool,
) -> (String, String) {
    if let Some(raw) = stored_category.map(str::trim).filter(|s| !s.is_empty()) {
        let lowered = raw.to_lowercase().replace('ё', "е");
        if !hrt_enabled && matches!(lowered.as_str(), "hrt_panel" | "панель гзт" | "гзт")
        {
            return ("hormones".to_string(), "Гормоны".to_string());
        }
        return (lowered, raw.to_string());
    }

    let base_key = base_marker_key(marker_name);
    for (key, label, names) in CATEGORY_DICT {
        if names.contains(&base_key.as_str()) {
            return ((*key).to_string(), (*label).to_string());
        }
    }

    // Whole-token fallback for names with extra laboratory qualifiers
    // (e.g. "Билирубин общий (сыворотка)"), never matching partial substrings.
    let tokens: Vec<&str> = base_key
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|t| !t.is_empty())
        .collect();
    for (key, label, names) in CATEGORY_DICT {
        if names
            .iter()
            .any(|candidate| !candidate.contains(' ') && tokens.contains(candidate))
        {
            return ((*key).to_string(), (*label).to_string());
        }
    }

    ("other".to_string(), "Прочее".to_string())
}

async fn collect_inner(conn: &mut Conn, hrt_enabled: bool) -> CoreResult<(Value, Vec<LabMarker>)> {
    let today = today_local();
    let all_rows = conn
        .query_all("SELECT * FROM lab_results ORDER BY date, id", vec![])
        .await?;
    let all_results: Vec<LabResult> = all_rows
        .iter()
        .map(lab_result_from_row)
        .collect::<CoreResult<Vec<_>>>()?;

    let catalog_list = list_markers(conn).await?;
    let markers_catalog: HashMap<String, LabMarker> = catalog_list
        .iter()
        .map(|m| (m.name.clone(), m.clone()))
        .collect();
    let norm_catalog: HashMap<String, &LabMarker> = catalog_list
        .iter()
        .map(|m| (normalize_marker(&m.name), m))
        .collect();

    let mut grouping = group_lab_results(&all_results, &markers_catalog);
    let latest_results: Vec<LabResult> = grouping.items.iter().map(|i| i.result.clone()).collect();
    refresh_alerts(
        conn,
        None,
        Some(latest_results),
        Some(markers_catalog.clone()),
    )
    .await?;

    grouping.items.sort_by(|a, b| {
        let ka = (
            is_out_of_range(a.flag.as_deref()),
            a.result.date,
            a.result.id,
        );
        let kb = (
            is_out_of_range(b.flag.as_deref()),
            b.result.date,
            b.result.id,
        );
        kb.cmp(&ka)
    });

    let max_date = grouping.max_date;
    let latest_date = max_date
        .map(format_date)
        .unwrap_or_else(|| format_date(today));
    let newest_rows: Vec<&LabResult> = match max_date {
        Some(d) => {
            let mut rows: Vec<&LabResult> = all_results.iter().filter(|r| r.date == d).collect();
            rows.sort_by_key(|r| std::cmp::Reverse(r.id));
            rows
        }
        None => Vec::new(),
    };
    let latest_lab = if newest_rows.is_empty() {
        "—".to_string()
    } else {
        newest_rows
            .iter()
            .find_map(|r| r.lab_name.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or("Инвитро")
            .to_string()
    };
    let latest_source = if newest_rows.is_empty() {
        "PDF".to_string()
    } else {
        newest_rows
            .iter()
            .find_map(|r| (!r.source.is_empty()).then_some(r.source.as_str()))
            .unwrap_or("PDF")
            .to_string()
    };

    let mut markers_out = Vec::with_capacity(grouping.items.len());
    for item in &grouping.items {
        let r = &item.result;
        let m_cat = markers_catalog
            .get(&r.marker)
            .or_else(|| norm_catalog.get(&normalize_marker(&r.marker)).copied());

        let (cat_key, cat_name) = classify_marker_category(
            &r.marker,
            m_cat.and_then(|m| m.category.as_deref()),
            hrt_enabled,
        );

        let lo = r.ref_low.or_else(|| m_cat.and_then(|m| m.ref_low));
        let hi = r.ref_high.or_else(|| m_cat.and_then(|m| m.ref_high));
        let chart_lo = lo.unwrap_or(0.0);
        let chart_hi = hi.unwrap_or_else(|| {
            let candidate = r.value.max(chart_lo);
            if candidate > 0.0 {
                candidate * 1.3
            } else {
                1.0
            }
        });
        let span = if chart_hi > chart_lo {
            chart_hi - chart_lo
        } else {
            chart_hi.max(1.0)
        };
        let min_val = (chart_lo - span * 0.3).max(0.0);
        let max_val = chart_hi + span * 0.3;
        let decimals = display_decimals(r.value, lo, hi);

        let mut hist_list: Vec<Value> = item
            .history
            .iter()
            .map(|h| json!({"dateIso": format_date(h.date), "value": h.value}))
            .collect();
        if hist_list.is_empty() {
            hist_list.push(json!({"dateIso": format_date(r.date), "value": r.value}));
        }

        markers_out.push(json!({
            "id": r.id.to_string(),
            "name": r.marker,
            "groupKey": cat_key,
            "group": cat_name,
            "unit": r.unit.clone().unwrap_or_default(),
            "value": r.value,
            "lo": lo,
            "hi": hi,
            "min": round_decimals(min_val, 2),
            "max": round_decimals(max_val, 2),
            "decimals": decimals,
            "dateIso": format_date(r.date),
            "freshness": item.freshness.as_str(),
            "flag": item.flag,
            "history": hist_list,
        }));
    }

    let data = json!({
        "collectedIso": latest_date,
        "lab": latest_lab,
        "source": latest_source,
        "outOfRangeCount": grouping.out_of_range_count,
        "markers": markers_out,
    });
    Ok((data, catalog_list))
}

/// Collect everything needed by the Labs dashboard in one round-trip.
pub async fn collect(conn: &mut Conn) -> CoreResult<Value> {
    let (data, _) = collect_inner(conn, true).await?;
    Ok(data)
}

/// Dashboard payload plus the marker catalog entries the screen needs
/// (matches the `/api/v1/labs` view response).
pub async fn collect_with_catalog(conn: &mut Conn) -> CoreResult<Value> {
    collect_with_catalog_opts(conn, true).await
}

/// Same as [`collect_with_catalog`], remapping `hrt_panel` to `hormones` when
/// the HRT module is disabled.
pub async fn collect_with_catalog_opts(conn: &mut Conn, hrt_enabled: bool) -> CoreResult<Value> {
    let (mut data, catalog_list) = collect_inner(conn, hrt_enabled).await?;
    let catalog: Vec<Value> = catalog_list
        .into_iter()
        .map(|m| {
            json!({
                "name": m.name,
                "tier": m.tier,
                "retestIntervalDays": m.retest_interval_days,
                "deferUntil": m.defer_until.map(format_date),
            })
        })
        .collect();
    if let Some(obj) = data.as_object_mut() {
        obj.insert("catalog".to_string(), Value::Array(catalog));
    }
    Ok(data)
}
