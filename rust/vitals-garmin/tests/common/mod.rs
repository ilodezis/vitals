#![allow(dead_code)]

use async_trait::async_trait;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use vitals_core::db::{Conn, Db};
use vitals_core::migrate::ensure_schema;
use vitals_core::timeutils::{now_local, to_local_naive};
use vitals_garmin::garmin_service::{GarminApi, GarminError, GarminWeightApi};

pub fn day() -> Date {
    Date::constant(2026, 6, 10)
}

pub fn now() -> DateTime {
    Date::constant(2026, 8, 15).at(9, 30, 0, 0)
}

pub async fn test_db() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("memory db");
    ensure_schema(&db).await.expect("schema");
    let conn = db.acquire().await.expect("conn");
    (db, conn)
}

pub fn utc_ms(day: i8, hour: i8, minute: i8) -> i64 {
    Date::new(2026, 6, day)
        .unwrap()
        .at(hour, minute, 0, 0)
        .to_zoned_datetime(TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_millisecond()
}

pub fn utc_ms_for(d: Date, hour: i8, minute: i8) -> i64 {
    d.at(hour, minute, 0, 0)
        .to_zoned_datetime(TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_millisecond()
}

pub fn night_iso(day: i8, hour: i8, minute: i8) -> String {
    format!("2026-06-{day:02}T{hour:02}:{minute:02}:00.0")
}

pub fn local_from_ms(ms: i64) -> DateTime {
    let dt = Timestamp::from_millisecond(ms).unwrap();
    to_local_naive(Some(dt)).unwrap()
}

pub fn raw_day() -> Value {
    let sleep_start_ms = utc_ms(9, 23, 0);
    let sleep_end_ms = utc_ms(10, 6, 30);
    json!({
        "summary": {
            "totalSteps": 8000,
            "totalKilocalories": 2500,
            "activeKilocalories": 600,
            "bmrKilocalories": 1900,
            "restingHeartRate": 52,
            "minHeartRate": 48,
            "maxHeartRate": 150,
            "averageStressLevel": 30,
            "maxStressLevel": 88,
            "bodyBatteryHighestValue": 85,
            "bodyBatteryLowestValue": 25,
            "moderateIntensityMinutes": 20,
            "vigorousIntensityMinutes": 10,
            "floorsAscended": 12,
            "avgWakingRespirationValue": 14.5
        },
        "sleep": {
            "dailySleepDTO": {
                "sleepTimeSeconds": 27000,
                "deepSleepSeconds": 6000,
                "lightSleepSeconds": 15000,
                "remSleepSeconds": 6000,
                "awakeSleepSeconds": 300,
                "sleepScores": {"overall": {"value": 78}},
                "sleepStartTimestampGMT": sleep_start_ms,
                "sleepEndTimestampGMT": sleep_end_ms,
                "awakeCount": 2,
                "avgSleepStress": 18,
                "avgHeartRate": 54,
                "lowestSpO2Value": 91,
                "lowestRespirationValue": 12.5,
                "highestRespirationValue": 16.0,
                "breathingDisruptionSeverity": "NONE",
                "nextSleepNeed": {"actual": 480}
            },
            "bodyBatteryChange": 55,
            "restlessMomentsCount": 8,
            "sleepHeartRate": [
                {"value": 69, "startGMT": utc_ms(9, 23, 0)},
                {"value": 58, "startGMT": utc_ms(10, 2, 0)},
                {"value": 54, "startGMT": utc_ms(10, 5, 0)}
            ],
            "sleepStress": [
                {"value": 12, "startGMT": utc_ms(9, 23, 0)},
                {"value": 20, "startGMT": utc_ms(10, 2, 0)}
            ],
            "sleepBodyBattery": [
                {"value": 35, "startGMT": utc_ms(9, 23, 0)},
                {"value": 100, "startGMT": utc_ms(10, 6, 0)}
            ],
            "hrvData": [
                {"value": 47.0, "startGMT": utc_ms(9, 23, 30)},
                {"value": 52.0, "startGMT": utc_ms(10, 3, 0)}
            ],
            "wellnessEpochRespirationDataDTOList": [
                {"startTimeGMT": utc_ms(9, 23, 0), "respirationValue": 19.0},
                {"startTimeGMT": utc_ms(10, 1, 0), "respirationValue": -2.0},
                {"startTimeGMT": utc_ms(10, 4, 0), "respirationValue": 13.0}
            ],
            "wellnessEpochSPO2DataDTOList": [
                {"epochTimestamp": night_iso(9, 23, 20), "spo2Reading": 96,
                 "epochDuration": 60, "readingConfidence": 2},
                {"epochTimestamp": night_iso(10, 3, 20), "spo2Reading": 91,
                 "epochDuration": 60, "readingConfidence": 1}
            ],
            "sleepMovement": [
                {"startGMT": night_iso(9, 20, 19), "endGMT": night_iso(9, 20, 20),
                 "activityLevel": 6.14},
                {"startGMT": night_iso(10, 3, 0), "endGMT": night_iso(10, 3, 1),
                 "activityLevel": 0.0}
            ],
            "sleepLevels": [
                {"startGMT": night_iso(9, 23, 0), "endGMT": night_iso(9, 23, 30),
                 "activityLevel": 1.0},
                {"startGMT": night_iso(9, 23, 30), "endGMT": night_iso(10, 1, 0),
                 "activityLevel": 0.0},
                {"startGMT": night_iso(10, 1, 0), "endGMT": night_iso(10, 2, 0),
                 "activityLevel": 2.0},
                {"startGMT": night_iso(10, 2, 0), "endGMT": night_iso(10, 6, 30),
                 "activityLevel": 3.0}
            ],
            "breathingDisruptionData": [
                {"value": 0, "startGMT": utc_ms(9, 23, 0), "endGMT": utc_ms(10, 1, 0)},
                {"value": 1, "startGMT": utc_ms(10, 1, 0), "endGMT": utc_ms(10, 2, 0)}
            ]
        },
        "hrv": {"hrvSummary": {"lastNightAvg": 45, "status": "BALANCED", "weeklyAvg": 47}},
        "training_readiness": [{"score": 72}],
        "max_metrics": [{"generic": {"vo2MaxValue": 48.0}}],
        "training_status": {
            "userId": 147716288,
            "mostRecentVO2Max": {"generic": {"vo2MaxValue": 48.0}},
            "mostRecentTrainingStatus": {
                "latestTrainingStatusData": {
                    "3635381933": {
                        "calendarDate": "2026-06-10",
                        "trainingStatus": 6,
                        "trainingStatusFeedbackPhrase": "PRODUCTIVE_1",
                        "acuteTrainingLoadDTO": {
                            "acuteTrainingLoad": 450.5,
                            "acwrPercent": 105.0,
                            "acwrStatus": "OPTIMAL"
                        }
                    }
                }
            }
        },
        "stress": {
            "calendarDate": "2026-06-10",
            "maxStressLevel": 88,
            "avgStressLevel": 30,
            "stressValueDescriptorsDTOList": [
                {"index": 0, "key": "timestamp"},
                {"index": 1, "key": "stressLevel"}
            ],
            "stressValuesArray": [
                [utc_ms(10, 0, 0), -1],
                [utc_ms(10, 0, 3), -2],
                [utc_ms(10, 0, 6), 43],
                [utc_ms(10, 0, 9), 37]
            ],
            "bodyBatteryValueDescriptorsDTOList": [
                {"bodyBatteryValueDescriptorIndex": 0, "bodyBatteryValueDescriptorKey": "timestamp"},
                {"bodyBatteryValueDescriptorIndex": 1, "bodyBatteryValueDescriptorKey": "bodyBatteryStatus"},
                {"bodyBatteryValueDescriptorIndex": 2, "bodyBatteryValueDescriptorKey": "bodyBatteryLevel"},
                {"bodyBatteryValueDescriptorIndex": 3, "bodyBatteryValueDescriptorKey": "bodyBatteryVersion"}
            ],
            "bodyBatteryValuesArray": [
                [utc_ms(10, 0, 0), "MODELED", 25, 3],
                [utc_ms(10, 0, 3), "MEASURED", 27, 3],
                [utc_ms(10, 0, 6), "MEASURED", 30, 3],
                [utc_ms(10, 0, 9), "MEASURED", 34, 3]
            ]
        },
        "heart_rate": {
            "calendarDate": "2026-06-10",
            "heartRateValueDescriptors": [
                {"index": 0, "key": "timestamp"},
                {"index": 1, "key": "heartrate"}
            ],
            "heartRateValues": [
                [utc_ms(10, 0, 0), null],
                [utc_ms(10, 0, 2), 58],
                [utc_ms(10, 0, 4), 61]
            ]
        },
        "body_battery": [
            {
                "date": "2026-06-10",
                "charged": 60,
                "drained": 40,
                "bodyBatteryValueDescriptorDTOList": [
                    {"bodyBatteryValueDescriptorIndex": 0, "bodyBatteryValueDescriptorKey": "timestamp"},
                    {"bodyBatteryValueDescriptorIndex": 1, "bodyBatteryValueDescriptorKey": "bodyBatteryLevel"}
                ],
                "bodyBatteryValuesArray": [[utc_ms(10, 0, 0), 25], [utc_ms(10, 8, 0), 82]]
            }
        ],
        "body_composition": {"totalAverage": {"weight": 85000.0}}
    })
}

pub fn hr_zones_detail() -> Value {
    json!([
        {"zoneNumber": 1, "secsInZone": 1382.487, "zoneLowBoundary": 101},
        {"zoneNumber": 2, "secsInZone": 1569.401, "zoneLowBoundary": 121},
        {"zoneNumber": 3, "secsInZone": 433, "zoneLowBoundary": 141},
        {"zoneNumber": 4, "secsInZone": 0, "zoneLowBoundary": 162},
        {"zoneNumber": 5, "secsInZone": 0, "zoneLowBoundary": 182}
    ])
}

pub fn splits_detail() -> Value {
    json!({
        "activityId": 12345,
        "lapDTOs": [
            {"lapIndex": 1, "distance": 1000.0, "duration": 300.0,
             "averageHR": 150, "maxHR": 165, "averageSpeed": 3.33},
            {"lapIndex": 2, "distance": 1000.0, "duration": 310.0,
             "averageHR": 155, "maxHR": 168, "averageSpeed": 3.22}
        ]
    })
}

pub fn activity_fixture() -> Value {
    json!({
        "activityId": 12345,
        "activityName": "Утренняя пробежка",
        "activityType": {"typeKey": "running"},
        "startTimeGMT": "2026-06-10 06:00:00",
        "duration": 1800.0,
        "distance": 5000.0,
        "calories": 350,
        "averageHR": 140,
        "maxHR": 165
    })
}

#[derive(Default)]
pub struct FakeGarminState {
    pub fetch_calls: Vec<Date>,
}

pub struct FakeGarmin {
    pub daily: BTreeMap<Date, Value>,
    pub activities: Vec<Value>,
    pub details: BTreeMap<String, Value>,
    pub raise: Option<GarminError>,
    pub fail_on_fetch: Option<usize>,
    pub token_warnings: Vec<String>,
    pub configured: bool,
    pub state: Arc<Mutex<FakeGarminState>>,
}

impl FakeGarmin {
    pub fn new() -> Self {
        let mut daily = BTreeMap::new();
        daily.insert(day(), raw_day());
        Self {
            daily,
            activities: Vec::new(),
            details: BTreeMap::new(),
            raise: None,
            fail_on_fetch: None,
            token_warnings: Vec::new(),
            configured: true,
            state: Arc::new(Mutex::new(FakeGarminState::default())),
        }
    }

    pub fn with_activities(mut self, activities: Vec<Value>) -> Self {
        self.activities = activities;
        self
    }

    pub fn with_details(mut self, id: u64, details: Value) -> Self {
        self.details.insert(id.to_string(), details);
        self
    }

    pub fn fetch_calls(&self) -> Vec<Date> {
        self.state.lock().unwrap().fetch_calls.clone()
    }
}

impl Default for FakeGarmin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl GarminWeightApi for FakeGarmin {
    fn is_configured(&self) -> bool {
        self.configured
    }
    fn token_warnings(&self) -> Vec<String> {
        self.token_warnings.clone()
    }
    async fn fetch_daily_weigh_ins(&self, _on_date: Date) -> Result<Value, GarminError> {
        Ok(json!({}))
    }
    async fn add_weigh_in(
        &self,
        _weight_kg: f64,
        _measured_at: DateTime,
    ) -> Result<Value, GarminError> {
        Ok(Value::Null)
    }
    async fn delete_weigh_in(
        &self,
        _sample_pk: &str,
        _on_date: Date,
    ) -> Result<Value, GarminError> {
        Ok(Value::Null)
    }
}

#[async_trait]
impl GarminApi for FakeGarmin {
    async fn fetch_daily(&self, on_date: Date) -> Result<Value, GarminError> {
        let call_no = {
            let mut state = self.state.lock().unwrap();
            state.fetch_calls.push(on_date);
            state.fetch_calls.len()
        };
        if let Some(fail_on) = self.fail_on_fetch {
            if call_no == fail_on {
                return Err(self
                    .raise
                    .clone()
                    .unwrap_or_else(|| GarminError::Auth("boom".to_string())));
            }
        }
        if self.fail_on_fetch.is_none() {
            if let Some(err) = &self.raise {
                return Err(err.clone());
            }
        }
        Ok(self
            .daily
            .get(&on_date)
            .cloned()
            .unwrap_or_else(|| json!({"summary": {}})))
    }

    async fn fetch_summary(&self, on_date: Date) -> Result<Value, GarminError> {
        if let Some(err) = &self.raise {
            return Err(err.clone());
        }
        Ok(self
            .daily
            .get(&on_date)
            .and_then(|d| d.get("summary"))
            .cloned()
            .unwrap_or_else(|| json!({})))
    }

    async fn fetch_activities(&self, _start: Date, _end: Date) -> Result<Vec<Value>, GarminError> {
        if let Some(err) = &self.raise {
            return Err(err.clone());
        }
        Ok(self.activities.clone())
    }

    async fn fetch_activity_details(&self, activity_id: &Value) -> Result<Value, GarminError> {
        let key = activity_id
            .as_u64()
            .map(|v| v.to_string())
            .or_else(|| activity_id.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        Ok(self.details.get(&key).cloned().unwrap_or_else(|| json!({})))
    }
}

pub type AddMutation = Arc<dyn Fn(&mut Value) + Send + Sync>;

#[derive(Default)]
pub struct FakeWeightState {
    pub rows: BTreeMap<Date, Vec<Value>>,
    pub fail_fetch: Option<GarminError>,
    pub fail_readback: Option<GarminError>,
    pub fail_delete: Option<GarminError>,
    pub response_has_sample_pk: bool,
    pub include_correlation_fields: bool,
    pub fetch_calls: Vec<Date>,
    pub add_calls: Vec<(f64, DateTime)>,
    pub delete_calls: Vec<(String, Date)>,
    pub next_id: i64,
    pub raise_after_add: Option<GarminError>,
    pub mutate_added: Option<AddMutation>,
    pub extra_foreign_on_readback: Option<Value>,
}

impl FakeWeightState {
    pub fn new(rows: Vec<Value>) -> Self {
        let mut by_date = BTreeMap::new();
        by_date.insert(now().date(), rows);
        Self {
            rows: by_date,
            response_has_sample_pk: true,
            next_id: 100,
            ..Self::default()
        }
    }
}

#[derive(Clone)]
pub struct FakeWeightClient {
    pub state: Arc<Mutex<FakeWeightState>>,
    pub configured: bool,
}

impl FakeWeightClient {
    pub fn new(rows: Vec<Value>) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeWeightState::new(rows))),
            configured: true,
        }
    }

    pub fn state(&self) -> Arc<Mutex<FakeWeightState>> {
        self.state.clone()
    }

    pub fn with_no_response_pk(self) -> Self {
        self.state.lock().unwrap().response_has_sample_pk = false;
        self
    }

    pub fn with_correlation(self) -> Self {
        self.state.lock().unwrap().include_correlation_fields = true;
        self
    }

    pub fn add_calls(&self) -> Vec<(f64, DateTime)> {
        self.state.lock().unwrap().add_calls.clone()
    }

    pub fn delete_calls(&self) -> Vec<(String, Date)> {
        self.state.lock().unwrap().delete_calls.clone()
    }

    pub fn fetch_calls(&self) -> Vec<Date> {
        self.state.lock().unwrap().fetch_calls.clone()
    }
}

#[async_trait]
impl GarminWeightApi for FakeWeightClient {
    fn is_configured(&self) -> bool {
        self.configured
    }

    async fn fetch_daily_weigh_ins(&self, on_date: Date) -> Result<Value, GarminError> {
        let mut state = self.state.lock().unwrap();
        state.fetch_calls.push(on_date);
        if let Some(err) = &state.fail_fetch {
            return Err(err.clone());
        }
        if state.fail_readback.is_some() && !state.add_calls.is_empty() {
            return Err(state.fail_readback.clone().unwrap());
        }
        if !state.add_calls.is_empty() {
            if let Some(extra) = state.extra_foreign_on_readback.take() {
                state.rows.entry(on_date).or_default().push(extra);
            }
        }
        let rows = state.rows.get(&on_date).cloned().unwrap_or_default();
        Ok(json!({"dateWeightList": rows}))
    }

    async fn add_weigh_in(
        &self,
        weight_kg: f64,
        measured_at: DateTime,
    ) -> Result<Value, GarminError> {
        let mut state = self.state.lock().unwrap();
        state.add_calls.push((weight_kg, measured_at));
        let sample_pk = state.next_id.to_string();
        state.next_id += 1;
        let mut remote = json!({"samplePk": sample_pk, "weight": weight_kg * 1000.0});
        if state.include_correlation_fields {
            remote["sourceType"] = json!("MANUAL");
            remote["timestampGMT"] = json!(
                vitals_garmin::garmin_weight_service::dispatch_timestamp_ms(measured_at)
            );
        }
        if let Some(mutate) = state.mutate_added.clone() {
            mutate(&mut remote);
        }
        state
            .rows
            .entry(measured_at.date())
            .or_default()
            .push(remote);
        if let Some(err) = &state.raise_after_add {
            return Err(err.clone());
        }
        if state.response_has_sample_pk {
            Ok(json!({"samplePk": sample_pk}))
        } else {
            Ok(Value::Null)
        }
    }

    async fn delete_weigh_in(&self, sample_pk: &str, on_date: Date) -> Result<Value, GarminError> {
        let mut state = self.state.lock().unwrap();
        state.delete_calls.push((sample_pk.to_string(), on_date));
        if let Some(err) = &state.fail_delete {
            return Err(err.clone());
        }
        if let Some(rows) = state.rows.get_mut(&on_date) {
            rows.retain(|row| {
                row.get("samplePk")
                    .and_then(|v| v.as_str())
                    .map(|pk| pk != sample_pk)
                    .unwrap_or(true)
            });
        }
        Ok(Value::Null)
    }
}

pub fn activity_with_details() -> Value {
    let mut act = activity_fixture();
    act["elevationGain"] = json!(42.0);
    act["avgPower"] = json!(210);
    act["aerobicTrainingEffect"] = json!(3.4);
    act["anaerobicTrainingEffect"] = json!(1.1);
    act
}

pub fn today_local() -> Date {
    now_local().date()
}

pub fn assert_ts_has_marker(dt: DateTime) {
    let micro = dt.subsec_nanosecond() / 1_000;
    assert!(micro > 0, "dispatch timestamp must carry a non-zero marker");
    assert_eq!(micro % 1000, 0, "marker must be millisecond-aligned");
}
