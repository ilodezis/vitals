use serde_json::json;
use vitals_core::body_metrics as bm;

#[test]
fn normalize_known_russian_labels() {
    assert_eq!(
        bm::normalize_metric("Процент жира", None, None),
        ("body_fat_pct".to_string(), "composition", None)
    );
    assert_eq!(
        bm::normalize_metric("Скелетно-мышечная масса", None, None),
        ("skeletal_muscle_mass".to_string(), "composition", None)
    );
    assert_eq!(
        bm::normalize_metric("Фазовый угол", None, None),
        ("phase_angle".to_string(), "score", None)
    );
    assert_eq!(
        bm::normalize_metric("Общая жидкость организма", None, None),
        ("total_body_water".to_string(), "water", None)
    );
}

#[test]
fn normalize_known_english_labels() {
    assert_eq!(
        bm::normalize_metric("Skeletal Muscle Mass", None, None).0,
        "skeletal_muscle_mass"
    );
    assert_eq!(bm::normalize_metric("PBF", None, None).0, "body_fat_pct");
    assert_eq!(
        bm::normalize_metric("Visceral Fat Area", None, None).0,
        "visceral_fat_area"
    );
    assert_eq!(
        bm::normalize_metric("TBW", None, None).0,
        "total_body_water"
    );
}

#[test]
fn normalize_is_case_and_yo_insensitive() {
    assert_eq!(
        bm::normalize_metric("  ФАЗОВЫЙ  УГОЛ ", None, None).0,
        "phase_angle"
    );
    assert_eq!(
        bm::normalize_metric("Отношение ВнеКЖ/ОВО", None, None).0,
        "ecw_tbw_ratio"
    );
}

#[test]
fn unknown_label_is_captured_as_other_slug() {
    let (key, category, segment) = bm::normalize_metric("Какая-то неведомая метрика 2", None, None);
    assert_eq!(category, "other");
    assert_eq!(segment, None);
    assert!(!key.is_empty() && key != "other");
}

#[test]
fn segmental_rows_collapse_with_segment() {
    assert_eq!(
        bm::normalize_metric("Segmental Lean", Some("right_arm"), None),
        ("segmental_lean".to_string(), "segmental", Some("right_arm"))
    );
    assert_eq!(
        bm::normalize_metric("Жир правая нога", Some("правая нога"), None),
        ("segmental_fat".to_string(), "segmental", Some("right_leg"))
    );
}

#[test]
fn segmental_key_says_what_is_measured_one_unit_per_key() {
    let seg = Some("right_arm");
    assert_eq!(
        bm::normalize_metric("Сегментарный анализ мышц", seg, Some("kg")).0,
        "segmental_lean"
    );
    assert_eq!(
        bm::normalize_metric("Сегментарный анализ мышц", seg, Some("%")).0,
        "segmental_lean_pct"
    );
    assert_eq!(
        bm::normalize_metric("Segmental Fat Analysis", seg, Some("kg")).0,
        "segmental_fat"
    );
    assert_eq!(
        bm::normalize_metric("Segmental Fat Analysis", seg, Some("%")).0,
        "segmental_fat_pct"
    );
    assert_eq!(
        bm::normalize_metric("Соотношение ВКЖ/ОКЖ", seg, None).0,
        "segmental_ecw_ratio"
    );
    assert_eq!(
        bm::normalize_metric("ECW/TBW", seg, None).0,
        "segmental_ecw_ratio"
    );
    assert_eq!(
        bm::normalize_metric("Z(Ω) 50 kHz", seg, None).0,
        "segmental_impedance_50khz"
    );
    assert_eq!(
        bm::normalize_metric("Z(Ω) 1M kHz", seg, None).0,
        "segmental_impedance_1000khz"
    );
}

#[test]
fn a_limb_only_label_is_not_guessed_into_lean() {
    assert_eq!(
        bm::normalize_metric("Right Arm", Some("right_arm"), Some("kg")).0,
        "segmental_unlabeled"
    );
    assert_eq!(
        bm::normalize_metric("Правая Рука", Some("right_arm"), Some("%")).0,
        "segmental_unlabeled_pct"
    );
}

#[test]
fn canonical_segment_aliases() {
    assert_eq!(bm::canonical_segment(Some("Левая рука")), Some("left_arm"));
    assert_eq!(bm::canonical_segment(Some("trunk")), Some("trunk"));
    assert_eq!(bm::canonical_segment(Some("туловище")), Some("trunk"));
    assert_eq!(bm::canonical_segment(Some("nonsense")), None);
    assert_eq!(bm::canonical_segment(None), None);
}

#[test]
fn headline_keys_stable_and_known() {
    assert!(bm::HEADLINE_KEYS.contains(&"body_fat_pct"));
    assert!(bm::HEADLINE_KEYS.contains(&"skeletal_muscle_mass"));
    for k in bm::HEADLINE_KEYS {
        let spec = bm::metric_def(k).unwrap();
        assert!(spec.headline);
    }
}

#[test]
fn display_name_localised() {
    assert_eq!(bm::display_name("phase_angle", "ru"), Some("Фазовый угол"));
    assert_eq!(bm::display_name("phase_angle", "en"), Some("Phase Angle"));
    assert_eq!(bm::display_name("totally_unknown_key", "ru"), None);
}

#[test]
fn display_unit_localised_and_passthrough() {
    assert_eq!(bm::display_unit(Some("weight"), "ru", None), "кг");
    assert_eq!(bm::display_unit(Some("weight"), "en", None), "kg");
    assert_eq!(bm::display_unit(Some("weight"), "ru", Some("kg")), "кг");
    assert_eq!(bm::display_unit(Some("bmi"), "en", None), "kg/m²");
    assert_eq!(bm::display_unit(None, "en", Some("шт")), "шт");
    assert_eq!(bm::display_unit(Some("visceral_fat_level"), "en", None), "");
}

#[test]
fn body_fat_and_lbm_and_weight_extractors() {
    let metrics = vec![
        json!({"metric_key": "body_fat_pct", "value": 18.5}),
        json!({"metric_key": "weight", "value": 80.0}),
        json!({"metric_key": "lean_body_mass", "value": 65.2}),
    ];
    assert_eq!(bm::body_fat_pct_from_scan(&metrics), Some(18.5));
    assert_eq!(bm::lbm_from_scan(&metrics, None), Some(65.2));
    assert_eq!(bm::weight_from_scan(&metrics), Some(80.0));
}

#[test]
fn lbm_derived_from_weight_and_fat_when_no_explicit() {
    let metrics = vec![
        json!({"metric_key": "body_fat_pct", "value": 20.0}),
        json!({"metric_key": "weight", "value": 100.0}),
    ];
    assert_eq!(bm::lbm_from_scan(&metrics, None), Some(80.0));
    assert_eq!(bm::lbm_from_scan(&metrics, Some(50.0)), Some(40.0));
}

#[test]
fn extractors_return_none_when_absent() {
    assert_eq!(bm::body_fat_pct_from_scan(&[]), None);
    assert_eq!(
        bm::lbm_from_scan(&[json!({"metric_key": "phase_angle", "value": 6})], None),
        None
    );
    assert_eq!(bm::weight_from_scan(&[]), None);
}

#[test]
fn extractors_accept_dicts_with_segment() {
    let metrics = vec![
        json!({"metric_key": "body_fat_pct", "value": 15.0}),
        json!({"metric_key": "weight", "value": 90.0}),
    ];
    assert_eq!(bm::body_fat_pct_from_scan(&metrics), Some(15.0));
    assert_eq!(bm::lbm_from_scan(&metrics, None), Some(76.5));
}

#[test]
fn new_anthropometric_labels_bind_to_registry() {
    assert_eq!(bm::normalize_metric("Рост", None, None).0, "height");
    assert_eq!(
        bm::normalize_metric("Окружность талии", None, None).0,
        "waist_circumference"
    );
    assert_eq!(
        bm::normalize_metric("Окр. бедер", None, None).0,
        "hip_circumference"
    );
    assert_eq!(
        bm::normalize_metric("Доля скелетно-мышечной массы", None, None).0,
        "skeletal_muscle_mass_pct"
    );
    assert_eq!(
        bm::normalize_metric("Минеральная масса тела", None, None).0,
        "minerals"
    );
    assert_eq!(
        bm::normalize_metric("Соотношение талии/бедра", None, None).0,
        "waist_hip_ratio"
    );
    assert_eq!(
        bm::normalize_metric("Клеточная жидкость", None, None).0,
        "intracellular_water"
    );
    for key in [
        "height",
        "waist_circumference",
        "hip_circumference",
        "skeletal_muscle_mass_pct",
    ] {
        assert!(bm::metric_def(key).is_some());
    }
}

#[test]
fn trailing_unit_annotation_is_stripped_before_matching() {
    assert_eq!(
        bm::normalize_metric("Тощая масса (кг)", None, None).0,
        "fat_free_mass"
    );
    assert_eq!(
        bm::normalize_metric("Процент жира (%)", None, None).0,
        "body_fat_pct"
    );
    let (_, category, _) = bm::normalize_metric("Совершенно неизвестная штука (шт)", None, None);
    assert_eq!(category, "other");
}

#[test]
fn multiple_trailing_unit_annotations_are_all_stripped() {
    assert_eq!(
        bm::normalize_metric("Индекс массы тела (BMI) (кг/м²)", None, None).0,
        "bmi"
    );
}

#[test]
fn medass_device_specific_aliases_documented_by_pr2() {
    assert_eq!(
        bm::normalize_metric("Классификация по проценту жировой массы", None, None).0,
        "body_fat_pct"
    );
    assert_eq!(
        bm::normalize_metric("Жировая масса (кг), нормированная по росту", None, None).0,
        "body_fat_mass"
    );
}

#[test]
fn new_inbody_russian_aliases() {
    assert_eq!(
        bm::normalize_metric("Масса скелетной мускулатуры", None, None).0,
        "skeletal_muscle_mass"
    );
    assert_eq!(
        bm::normalize_metric("Процентное содержание жира", None, None).0,
        "body_fat_pct"
    );
    assert_eq!(
        bm::normalize_metric("Содержание жира в теле", None, None).0,
        "body_fat_mass"
    );
    assert_eq!(bm::normalize_metric("Протеин", None, None).0, "protein");
    assert_eq!(
        bm::normalize_metric("Полный фазовый угол тела", None, None).0,
        "phase_angle"
    );
    assert_eq!(
        bm::normalize_metric("Оценка InBody", None, None).0,
        "inbody_score"
    );
    assert_eq!(
        bm::normalize_metric("Общее количество воды в организме", None, None).0,
        "total_body_water"
    );
    assert_eq!(
        bm::normalize_metric("Внутриклеточная вода", None, None).0,
        "intracellular_water"
    );
    assert_eq!(
        bm::normalize_metric("Внеклеточная вода", None, None).0,
        "extracellular_water"
    );
    assert_eq!(
        bm::normalize_metric("Уровень базального метаболизма", None, None).0,
        "bmr"
    );
    assert_eq!(
        bm::normalize_metric("Индекс соотношения талия-бедра", None, None).0,
        "waist_hip_ratio"
    );
    assert_eq!(
        bm::normalize_metric("Активная масса клеток", None, None).0,
        "active_cell_mass"
    );
    assert_eq!(
        bm::normalize_metric("Соотношение ВКЖ/ОКЖ", None, None).0,
        "ecw_tbw_ratio"
    );
    assert_eq!(
        bm::normalize_metric("Идеальный вес", None, None).0,
        "target_weight"
    );
}
