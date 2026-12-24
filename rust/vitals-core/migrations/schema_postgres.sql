CREATE TABLE annotations (
	id SERIAL NOT NULL, 
	end_date DATE, 
	kind VARCHAR(24) DEFAULT 'note' NOT NULL, 
	title VARCHAR(128) NOT NULL, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_annotations_date_range ON annotations (date, end_date);

CREATE INDEX ix_annotations_domain_date ON annotations (domain, date);

CREATE INDEX ix_annotations_domain ON annotations (domain);

CREATE INDEX ix_annotations_date ON annotations (date);

CREATE TABLE app_settings (
	key VARCHAR(64) NOT NULL, 
	value JSONB NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (key)
);

CREATE TABLE body_measurements (
	id SERIAL NOT NULL, 
	neck_cm FLOAT, 
	waist_cm FLOAT, 
	hips_cm FLOAT, 
	body_fat_pct FLOAT, 
	lbm_kg FLOAT, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_body_measurement_per_date UNIQUE (date)
);

CREATE INDEX ix_body_measurements_domain_date ON body_measurements (domain, date);

CREATE INDEX ix_body_measurements_date ON body_measurements (date);

CREATE INDEX ix_body_measurements_domain ON body_measurements (domain);

CREATE TABLE conflict_rules (
	id SERIAL NOT NULL, 
	code VARCHAR(96), 
	rule_type VARCHAR(32) NOT NULL, 
	domain_a VARCHAR(32) NOT NULL, 
	condition_a JSONB NOT NULL, 
	domain_b VARCHAR(32) NOT NULL, 
	condition_b JSONB NOT NULL, 
	severity VARCHAR(16) NOT NULL, 
	message TEXT NOT NULL, 
	params JSONB, 
	category VARCHAR(32), 
	source TEXT, 
	evidence VARCHAR(1), 
	active BOOLEAN DEFAULT true NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_conflict_rules_active ON conflict_rules (active);

CREATE UNIQUE INDEX ix_conflict_rules_code ON conflict_rules (code);

CREATE TABLE day_context (
	id SERIAL NOT NULL, 
	answers JSONB DEFAULT '{}' NOT NULL, 
	planned JSONB, 
	date DATE NOT NULL, 
	domain VARCHAR(32) DEFAULT 'signals' NOT NULL,
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_day_context_per_date UNIQUE (date)
);

CREATE INDEX ix_day_context_domain_date ON day_context (domain, date);

CREATE INDEX ix_day_context_domain ON day_context (domain);

CREATE INDEX ix_day_context_date ON day_context (date);

CREATE TABLE environment_hourly (
	id SERIAL NOT NULL, 
	station_id VARCHAR(16) NOT NULL, 
	hour_start TIMESTAMP WITH TIME ZONE NOT NULL, 
	sample_count INTEGER NOT NULL, 
	coverage_pct FLOAT NOT NULL, 
	co2_mean FLOAT, 
	co2_min SMALLINT, 
	co2_max SMALLINT, 
	co2_p90 FLOAT, 
	temp_mean FLOAT, 
	temp_min FLOAT, 
	temp_max FLOAT, 
	rh_mean FLOAT, 
	rh_min FLOAT, 
	rh_max FLOAT, 
	lux_mean FLOAT, 
	lux_max FLOAT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_environment_hourly_station_hour UNIQUE (station_id, hour_start)
);

CREATE INDEX ix_environment_hourly_date ON environment_hourly (date);

CREATE INDEX ix_environment_hourly_domain_date ON environment_hourly (domain, date);

CREATE INDEX ix_environment_hourly_domain ON environment_hourly (domain);

CREATE TABLE environment_samples (
	id SERIAL NOT NULL, 
	station_id VARCHAR(16) NOT NULL, 
	boot_id VARCHAR(16) NOT NULL, 
	seq INTEGER NOT NULL, 
	ts TIMESTAMP WITH TIME ZONE NOT NULL, 
	received_at TIMESTAMP WITH TIME ZONE NOT NULL, 
	time_basis VARCHAR(16) DEFAULT 'device' NOT NULL, 
	co2_ppm SMALLINT, 
	temperature_c FLOAT, 
	humidity_pct FLOAT, 
	lux_avg FLOAT, 
	lux_max FLOAT, 
	quality SMALLINT DEFAULT 0 NOT NULL, 
	extra JSONB, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_environment_samples_snapshot UNIQUE (station_id, boot_id, seq)
);

CREATE INDEX ix_environment_samples_date ON environment_samples (date);

CREATE INDEX ix_environment_samples_domain ON environment_samples (domain);

CREATE INDEX ix_environment_samples_domain_date ON environment_samples (domain, date);

CREATE INDEX ix_environment_samples_station_ts ON environment_samples (station_id, ts);

CREATE TABLE genetic_variants (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'genetics' NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	gene VARCHAR(64) NOT NULL, 
	rsid VARCHAR(32), 
	genotype VARCHAR(16), 
	marker VARCHAR(64), 
	impact VARCHAR(128), 
	impact_domain VARCHAR(32), 
	interpretation TEXT, 
	action_notes TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE UNIQUE INDEX uq_genetic_variant_rsid ON genetic_variants (rsid) WHERE rsid IS NOT NULL;

CREATE INDEX ix_genetic_variants_marker ON genetic_variants (marker);

CREATE TABLE glp1_dose_phases (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'glp1' NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	start_date DATE NOT NULL, 
	end_date DATE, 
	drug VARCHAR(32) NOT NULL, 
	dose_mg FLOAT NOT NULL, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT ck_glp1_dose_phases_dose_positive CHECK (dose_mg > 0)
);

CREATE INDEX ix_glp1_dose_phases_range ON glp1_dose_phases (domain, start_date, end_date);

CREATE TABLE glp1_injections (
	id SERIAL NOT NULL, 
	drug VARCHAR(32) NOT NULL, 
	dose_mg FLOAT NOT NULL, 
	site VARCHAR(32), 
	site_x FLOAT, 
	site_y FLOAT, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT ck_glp1_injections_dose_positive CHECK (dose_mg > 0)
);

CREATE INDEX ix_glp1_injections_domain_date ON glp1_injections (domain, date);

CREATE INDEX ix_glp1_injections_domain ON glp1_injections (domain);

CREATE INDEX ix_glp1_injections_date ON glp1_injections (date);

CREATE TABLE glp1_side_effects (
	id SERIAL NOT NULL, 
	effect_type VARCHAR(64) NOT NULL, 
	severity INTEGER NOT NULL, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT ck_glp1_side_effects_severity_range CHECK (severity >= 1 AND severity <= 5)
);

CREATE INDEX ix_glp1_side_effects_domain_date ON glp1_side_effects (domain, date);

CREATE INDEX ix_glp1_side_effects_date ON glp1_side_effects (date);

CREATE INDEX ix_glp1_side_effects_domain ON glp1_side_effects (domain);

CREATE TABLE hrt_compounds (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'hrt' NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	key VARCHAR(64) NOT NULL, 
	name VARCHAR(128) NOT NULL, 
	name_ru VARCHAR(128), 
	compound_class VARCHAR(32) NOT NULL, 
	ester VARCHAR(32), 
	route VARCHAR(32) NOT NULL, 
	dose_unit VARCHAR(8) DEFAULT 'mg' NOT NULL, 
	conc_mg_ml FLOAT, 
	tablet_mg FLOAT, 
	half_life_hours FLOAT, 
	active_fraction FLOAT DEFAULT 1.0 NOT NULL, 
	aromatizes VARCHAR(16), 
	aliases JSONB, 
	active BOOLEAN DEFAULT true NOT NULL, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_hrt_compounds_active ON hrt_compounds (active);

CREATE INDEX ix_hrt_compounds_class ON hrt_compounds (compound_class);

CREATE UNIQUE INDEX ix_hrt_compounds_key ON hrt_compounds (key);

CREATE TABLE hrt_cycle_templates (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'hrt' NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	name VARCHAR(128) NOT NULL, 
	kind VARCHAR(32) NOT NULL, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_hrt_cycle_templates_name ON hrt_cycle_templates (name);

CREATE TABLE hrt_cycles (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'hrt' NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	name VARCHAR(128), 
	kind VARCHAR(32) NOT NULL, 
	start_date DATE NOT NULL, 
	end_date DATE, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_hrt_cycles_range ON hrt_cycles (domain, start_date, end_date);

CREATE TABLE hrt_side_effects (
	id SERIAL NOT NULL, 
	effect_type VARCHAR(64) NOT NULL, 
	severity INTEGER NOT NULL, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT ck_hrt_side_effects_severity_range CHECK (severity >= 1 AND severity <= 5)
);

CREATE INDEX ix_hrt_side_effects_domain ON hrt_side_effects (domain);

CREATE INDEX ix_hrt_side_effects_date ON hrt_side_effects (date);

CREATE INDEX ix_hrt_side_effects_domain_date ON hrt_side_effects (domain, date);

CREATE TABLE lab_markers (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'labs' NOT NULL, 
	name VARCHAR(128) NOT NULL, 
	category VARCHAR(64), 
	unit VARCHAR(32), 
	ref_low FLOAT, 
	ref_high FLOAT, 
	tier INTEGER DEFAULT '2' NOT NULL, 
	retest_interval_days INTEGER, 
	defer_until DATE, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE UNIQUE INDEX ix_lab_markers_name ON lab_markers (name);

CREATE TABLE meal_logs (
	id SERIAL NOT NULL, 
	name VARCHAR(160) NOT NULL, 
	eaten_at TIME WITHOUT TIME ZONE, 
	calories FLOAT, 
	protein_g FLOAT, 
	fat_g FLOAT, 
	carbs_g FLOAT, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT ck_meal_logs_calories_nonneg CHECK (calories IS NULL OR calories >= 0)
);

CREATE INDEX ix_meal_logs_domain_date ON meal_logs (domain, date);

CREATE INDEX ix_meal_logs_date ON meal_logs (date);

CREATE INDEX ix_meal_logs_domain ON meal_logs (domain);

CREATE TABLE milestones (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'weight' NOT NULL, 
	name VARCHAR(128) NOT NULL, 
	target_value FLOAT, 
	target_unit VARCHAR(32), 
	deadline DATE, 
	status VARCHAR(16) DEFAULT 'active' NOT NULL, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_milestones_status ON milestones (status);

CREATE TABLE noise_markers (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'weight' NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	start_date DATE NOT NULL, 
	end_date DATE, 
	reason TEXT NOT NULL, 
	direction VARCHAR(16), 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_noise_markers_domain_range ON noise_markers (domain, start_date, end_date);

CREATE TABLE notifications (
	id SERIAL NOT NULL, 
	sent_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	category VARCHAR(32) NOT NULL, 
	dedupe_key VARCHAR(128), 
	channel VARCHAR(16) NOT NULL, 
	external_id VARCHAR(64), 
	payload JSONB, 
	PRIMARY KEY (id)
);

CREATE UNIQUE INDEX uq_notification_dedupe_key ON notifications (dedupe_key) WHERE dedupe_key IS NOT NULL;

CREATE INDEX ix_notifications_category_sent ON notifications (category, sent_at);

CREATE INDEX ix_notifications_external_id ON notifications (external_id);

CREATE TABLE passkeys (
	id SERIAL NOT NULL, 
	credential_id BYTEA NOT NULL, 
	public_key BYTEA NOT NULL, 
	sign_count INTEGER DEFAULT '0' NOT NULL, 
	transports JSONB NOT NULL, 
	aaguid VARCHAR(36) NOT NULL, 
	backed_up BOOLEAN DEFAULT 'false' NOT NULL, 
	name VARCHAR(64) NOT NULL, 
	last_used_at TIMESTAMP WITHOUT TIME ZONE, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE UNIQUE INDEX ix_passkeys_credential_id ON passkeys (credential_id);

CREATE TABLE progress_photos (
	id SERIAL NOT NULL, 
	file_key VARCHAR(512) NOT NULL, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_progress_photos_date ON progress_photos (date);

CREATE INDEX ix_progress_photos_domain_date ON progress_photos (domain, date);

CREATE INDEX ix_progress_photos_domain ON progress_photos (domain);

CREATE TABLE raw_payloads (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) NOT NULL, 
	external_id VARCHAR(128), 
	fetched_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	payload JSONB NOT NULL, 
	processed_at TIMESTAMP WITHOUT TIME ZONE, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_raw_payloads_domain ON raw_payloads (domain);

CREATE INDEX ix_raw_payloads_domain_source_external ON raw_payloads (domain, source, external_id);

CREATE UNIQUE INDEX uq_raw_payloads_domain_source_external ON raw_payloads (domain, source, external_id) WHERE external_id IS NOT NULL;

CREATE INDEX ix_raw_payloads_payload_gin ON raw_payloads USING gin (payload);

CREATE TABLE shared_reports (
	id SERIAL NOT NULL, 
	token VARCHAR(64) NOT NULL, 
	password_hash VARCHAR(60) NOT NULL, 
	title VARCHAR(120) NOT NULL, 
	preset VARCHAR(32), 
	domains JSONB NOT NULL, 
	period_start DATE NOT NULL, 
	period_end DATE NOT NULL, 
	labs_flagged_only BOOLEAN DEFAULT 'false' NOT NULL, 
	note TEXT, 
	snapshot JSONB, 
	expires_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	revoked_at TIMESTAMP WITHOUT TIME ZONE, 
	opened_count INTEGER DEFAULT '0' NOT NULL, 
	last_opened_at TIMESTAMP WITHOUT TIME ZONE, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE UNIQUE INDEX ix_shared_reports_token ON shared_reports (token);

CREATE TABLE skincare_logs (
	id SERIAL NOT NULL, 
	retinoid BOOLEAN DEFAULT false NOT NULL, 
	azelaic BOOLEAN DEFAULT false NOT NULL, 
	peel BOOLEAN DEFAULT false NOT NULL, 
	niacinamide_spf BOOLEAN DEFAULT false NOT NULL, 
	moisturizer BOOLEAN DEFAULT false NOT NULL, 
	vitamin_c BOOLEAN DEFAULT false NOT NULL, 
	benzoyl_peroxide BOOLEAN DEFAULT false NOT NULL, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_skincare_logs_domain_date ON skincare_logs (domain, date);

CREATE INDEX ix_skincare_logs_date ON skincare_logs (date);

CREATE INDEX ix_skincare_logs_domain ON skincare_logs (domain);

CREATE TABLE skincare_notes (
	id SERIAL NOT NULL, 
	slot VARCHAR(16) NOT NULL, 
	text TEXT NOT NULL, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_skincare_notes_day_slot UNIQUE (date, slot)
);

CREATE INDEX ix_skincare_notes_domain_date ON skincare_notes (domain, date);

CREATE INDEX ix_skincare_notes_date ON skincare_notes (date);

CREATE INDEX ix_skincare_notes_domain ON skincare_notes (domain);

CREATE TABLE skincare_observations (
	id SERIAL NOT NULL, 
	inflammation INTEGER, 
	pih INTEGER, 
	zone VARCHAR(64), 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_skincare_observations_domain ON skincare_observations (domain);

CREATE INDEX ix_skincare_observations_domain_date ON skincare_observations (domain, date);

CREATE INDEX ix_skincare_observations_date ON skincare_observations (date);

CREATE TABLE skincare_photos (
	id SERIAL NOT NULL, 
	file_key VARCHAR(512) NOT NULL, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_skincare_photos_date ON skincare_photos (date);

CREATE INDEX ix_skincare_photos_domain ON skincare_photos (domain);

CREATE INDEX ix_skincare_photos_domain_date ON skincare_photos (domain, date);

CREATE TABLE skincare_products (
	id SERIAL NOT NULL, 
	name VARCHAR(128) NOT NULL, 
	type VARCHAR(64) NOT NULL, 
	active_ingredient VARCHAR(128), 
	description TEXT, 
	usage_instructions TEXT, 
	usage_morning TEXT, 
	usage_evening TEXT, 
	step INTEGER, 
	default_time VARCHAR(32) DEFAULT 'evening' NOT NULL, 
	schedule_days JSONB DEFAULT '[]' NOT NULL, 
	active BOOLEAN DEFAULT true NOT NULL, 
	active_flag VARCHAR(32), 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE TABLE supplements (
	id SERIAL NOT NULL, 
	domain VARCHAR(32) DEFAULT 'supplements' NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	name VARCHAR(128) NOT NULL, 
	key VARCHAR(64) NOT NULL, 
	dose VARCHAR(64), 
	timing VARCHAR(64), 
	evidence VARCHAR(1), 
	active BOOLEAN DEFAULT true NOT NULL, 
	contraindications TEXT, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_supplements_active ON supplements (active);

CREATE INDEX ix_supplements_key ON supplements (key);

CREATE TABLE system_alerts (
	id SERIAL NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	severity VARCHAR(16) NOT NULL, 
	message TEXT NOT NULL, 
	alert_key VARCHAR(128) NOT NULL, 
	entity_ref VARCHAR(128) DEFAULT '' NOT NULL, 
	override_at TIMESTAMP WITHOUT TIME ZONE, 
	resolved_at TIMESTAMP WITHOUT TIME ZONE, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_system_alerts_domain_resolved ON system_alerts (domain, resolved_at);

CREATE UNIQUE INDEX uq_active_alert_per_key_entity ON system_alerts (alert_key, entity_ref) WHERE resolved_at IS NULL;

CREATE TABLE weekly_digests (
	id SERIAL NOT NULL, 
	kind VARCHAR(16) DEFAULT 'weekly' NOT NULL, 
	content TEXT NOT NULL, 
	context_json JSONB, 
	model VARCHAR(128), 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id)
);

CREATE INDEX ix_weekly_digests_date ON weekly_digests (date);

CREATE INDEX ix_weekly_digests_domain ON weekly_digests (domain);

CREATE INDEX ix_weekly_digests_domain_date ON weekly_digests (domain, date);

CREATE INDEX ix_weekly_digests_kind_date ON weekly_digests (kind, date);

CREATE TABLE body_scans (
	id SERIAL NOT NULL, 
	device VARCHAR(64), 
	file_key VARCHAR(512), 
	raw_payload_id INTEGER, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);

CREATE INDEX ix_body_scans_domain_date ON body_scans (domain, date);

CREATE INDEX ix_body_scans_date ON body_scans (date);

CREATE INDEX ix_body_scans_domain ON body_scans (domain);

CREATE INDEX ix_body_scans_raw_payload_id ON body_scans (raw_payload_id);

CREATE TABLE garmin_activities (
	id SERIAL NOT NULL, 
	external_id VARCHAR(64) NOT NULL, 
	raw_payload_id INTEGER, 
	activity_type VARCHAR(64), 
	name VARCHAR(256), 
	start_time TIMESTAMP WITHOUT TIME ZONE, 
	duration_seconds INTEGER, 
	distance_m FLOAT, 
	calories INTEGER, 
	avg_hr INTEGER, 
	max_hr INTEGER, 
	elevation_gain_m FLOAT, 
	avg_power INTEGER, 
	training_effect_aerobic FLOAT, 
	training_effect_anaerobic FLOAT, 
	hr_zone_seconds JSONB, 
	splits JSONB, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_garmin_activities_external_id UNIQUE (external_id), 
	FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);

CREATE INDEX ix_garmin_activities_raw_payload_id ON garmin_activities (raw_payload_id);

CREATE INDEX ix_garmin_activities_domain_date ON garmin_activities (domain, date);

CREATE INDEX ix_garmin_activities_domain ON garmin_activities (domain);

CREATE INDEX ix_garmin_activities_date ON garmin_activities (date);

CREATE TABLE garmin_daily (
	id SERIAL NOT NULL, 
	raw_payload_id INTEGER, 
	sleep_seconds INTEGER, 
	sleep_score INTEGER, 
	deep_sleep_seconds INTEGER, 
	light_sleep_seconds INTEGER, 
	rem_sleep_seconds INTEGER, 
	awake_seconds INTEGER, 
	sleep_start TIMESTAMP WITHOUT TIME ZONE, 
	sleep_end TIMESTAMP WITHOUT TIME ZONE, 
	awake_count INTEGER, 
	restless_moments INTEGER, 
	avg_sleep_stress INTEGER, 
	avg_sleep_hr INTEGER, 
	spo2_lowest INTEGER, 
	respiration_lowest FLOAT, 
	respiration_highest FLOAT, 
	body_battery_change INTEGER, 
	breathing_disruption VARCHAR(16), 
	sleep_need_actual INTEGER, 
	sleep_stages JSONB, 
	breathing_events JSONB, 
	resting_hr INTEGER, 
	avg_hr INTEGER, 
	max_hr INTEGER, 
	min_hr INTEGER, 
	hrv_avg FLOAT, 
	hrv_status VARCHAR(32), 
	avg_respiration FLOAT, 
	spo2_avg FLOAT, 
	avg_stress INTEGER, 
	max_stress INTEGER, 
	body_battery_high INTEGER, 
	body_battery_low INTEGER, 
	steps INTEGER, 
	floors_climbed INTEGER, 
	active_calories INTEGER, 
	bmr_calories INTEGER, 
	total_calories INTEGER, 
	intensity_minutes_moderate INTEGER, 
	intensity_minutes_vigorous INTEGER, 
	training_readiness INTEGER, 
	vo2max FLOAT, 
	training_status VARCHAR(32), 
	acute_load FLOAT, 
	load_ratio FLOAT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_garmin_daily_date UNIQUE (date), 
	FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);

CREATE INDEX ix_garmin_daily_domain_date ON garmin_daily (domain, date);

CREATE INDEX ix_garmin_daily_raw_payload_id ON garmin_daily (raw_payload_id);

CREATE INDEX ix_garmin_daily_domain ON garmin_daily (domain);

CREATE INDEX ix_garmin_daily_date ON garmin_daily (date);

CREATE TABLE garmin_intraday (
	id SERIAL NOT NULL, 
	raw_payload_id INTEGER, 
	series_type VARCHAR(24) NOT NULL, 
	ts TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	value FLOAT NOT NULL, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);

CREATE INDEX ix_garmin_intraday_series_date ON garmin_intraday (series_type, date);

CREATE INDEX ix_garmin_intraday_date_ts ON garmin_intraday (date, ts);

CREATE INDEX ix_garmin_intraday_raw_payload_id ON garmin_intraday (raw_payload_id);

CREATE INDEX ix_garmin_intraday_domain ON garmin_intraday (domain);

CREATE INDEX ix_garmin_intraday_domain_date ON garmin_intraday (domain, date);

CREATE INDEX ix_garmin_intraday_date ON garmin_intraday (date);

CREATE TABLE hevy_workouts (
	id SERIAL NOT NULL, 
	external_id VARCHAR(64) NOT NULL, 
	raw_payload_id INTEGER, 
	title VARCHAR(256), 
	description TEXT, 
	start_time TIMESTAMP WITHOUT TIME ZONE, 
	end_time TIMESTAMP WITHOUT TIME ZONE, 
	duration_seconds INTEGER, 
	hevy_updated_at TIMESTAMP WITHOUT TIME ZONE, 
	program VARCHAR(32), 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_hevy_workouts_external_id UNIQUE (external_id), 
	FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);

CREATE INDEX ix_hevy_workouts_domain ON hevy_workouts (domain);

CREATE INDEX ix_hevy_workouts_raw_payload_id ON hevy_workouts (raw_payload_id);

CREATE INDEX ix_hevy_workouts_date ON hevy_workouts (date);

CREATE INDEX ix_hevy_workouts_domain_date ON hevy_workouts (domain, date);

CREATE TABLE hrt_compound_components (
	id SERIAL NOT NULL, 
	compound_id INTEGER NOT NULL, 
	ester VARCHAR(32) NOT NULL, 
	mg FLOAT NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(compound_id) REFERENCES hrt_compounds (id) ON DELETE CASCADE
);

CREATE INDEX ix_hrt_compound_components_compound ON hrt_compound_components (compound_id);

CREATE TABLE hrt_cycle_items (
	id SERIAL NOT NULL, 
	cycle_id INTEGER NOT NULL, 
	compound_id INTEGER, 
	compound_key VARCHAR(64) NOT NULL, 
	unit VARCHAR(8) DEFAULT 'mg' NOT NULL, 
	start_offset_days INTEGER DEFAULT 0 NOT NULL, 
	schedule JSONB NOT NULL, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(cycle_id) REFERENCES hrt_cycles (id) ON DELETE CASCADE, 
	FOREIGN KEY(compound_id) REFERENCES hrt_compounds (id) ON DELETE SET NULL
);

CREATE INDEX ix_hrt_cycle_items_compound_id ON hrt_cycle_items (compound_id);

CREATE INDEX ix_hrt_cycle_items_cycle ON hrt_cycle_items (cycle_id);

CREATE TABLE hrt_cycle_template_items (
	id SERIAL NOT NULL, 
	template_id INTEGER NOT NULL, 
	compound_key VARCHAR(64) NOT NULL, 
	unit VARCHAR(8) DEFAULT 'mg' NOT NULL, 
	start_offset_days INTEGER DEFAULT 0 NOT NULL, 
	schedule JSONB NOT NULL, 
	note TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(template_id) REFERENCES hrt_cycle_templates (id) ON DELETE CASCADE
);

CREATE INDEX ix_hrt_cycle_template_items_template ON hrt_cycle_template_items (template_id);

CREATE TABLE hrt_doses (
	id SERIAL NOT NULL, 
	compound_id INTEGER, 
	compound_key VARCHAR(64) NOT NULL, 
	dose FLOAT NOT NULL, 
	unit VARCHAR(8) DEFAULT 'mg' NOT NULL, 
	volume_ml FLOAT, 
	concentration_mg_ml FLOAT, 
	brand VARCHAR(64), 
	lab VARCHAR(64), 
	batch VARCHAR(64), 
	site VARCHAR(32), 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT ck_hrt_doses_dose_positive CHECK (dose > 0), 
	FOREIGN KEY(compound_id) REFERENCES hrt_compounds (id) ON DELETE SET NULL
);

CREATE INDEX ix_hrt_doses_compound_key ON hrt_doses (compound_key);

CREATE INDEX ix_hrt_doses_date ON hrt_doses (date);

CREATE INDEX ix_hrt_doses_compound_id ON hrt_doses (compound_id);

CREATE INDEX ix_hrt_doses_domain ON hrt_doses (domain);

CREATE INDEX ix_hrt_doses_domain_date ON hrt_doses (domain, date);

CREATE TABLE lab_results (
	id SERIAL NOT NULL, 
	marker VARCHAR(128) NOT NULL, 
	value FLOAT NOT NULL, 
	unit VARCHAR(32), 
	ref_low FLOAT, 
	ref_high FLOAT, 
	flag VARCHAR(16), 
	lab_name VARCHAR(128), 
	raw_payload_id INTEGER, 
	note TEXT, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);

CREATE INDEX ix_lab_results_raw_payload_id ON lab_results (raw_payload_id);

CREATE INDEX ix_lab_results_domain ON lab_results (domain);

CREATE INDEX ix_lab_results_marker_date ON lab_results (marker, date);

CREATE INDEX ix_lab_results_date ON lab_results (date);

CREATE INDEX ix_lab_results_domain_date ON lab_results (domain, date);

CREATE TABLE signals (
	id SERIAL NOT NULL, 
	kind VARCHAR(16) NOT NULL, 
	key VARCHAR(64) NOT NULL, 
	value_num FLOAT, 
	unit VARCHAR(16), 
	note TEXT, 
	at_time TIME WITHOUT TIME ZONE, 
	raw_id INTEGER, 
	batch_id VARCHAR(32) NOT NULL, 
	misparse BOOLEAN DEFAULT false NOT NULL, 
	date DATE NOT NULL, 
	domain VARCHAR(32) DEFAULT 'signals' NOT NULL,
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(raw_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);

CREATE INDEX ix_signals_raw_id ON signals (raw_id);

CREATE INDEX ix_signals_batch ON signals (batch_id);

CREATE INDEX ix_signals_key_date ON signals (key, date);

CREATE INDEX ix_signals_domain_date ON signals (domain, date);

CREATE INDEX ix_signals_domain ON signals (domain);

CREATE INDEX ix_signals_date ON signals (date);

CREATE TABLE skincare_checks (
	id SERIAL NOT NULL, 
	product_id INTEGER, 
	product_name VARCHAR(128) NOT NULL, 
	slot VARCHAR(16) NOT NULL, 
	active_flag VARCHAR(32), 
	done_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_skincare_checks_day_product_slot UNIQUE (date, product_id, slot), 
	FOREIGN KEY(product_id) REFERENCES skincare_products (id) ON DELETE SET NULL
);

CREATE INDEX ix_skincare_checks_date ON skincare_checks (date);

CREATE INDEX ix_skincare_checks_product_id ON skincare_checks (product_id);

CREATE INDEX ix_skincare_checks_domain_date ON skincare_checks (domain, date);

CREATE INDEX ix_skincare_checks_domain ON skincare_checks (domain);

CREATE TABLE supplement_periods (
	id SERIAL NOT NULL, 
	supplement_id INTEGER NOT NULL, 
	end_date DATE, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(supplement_id) REFERENCES supplements (id) ON DELETE CASCADE
);

CREATE INDEX ix_supplement_periods_domain_date ON supplement_periods (domain, date);

CREATE INDEX ix_supplement_periods_date ON supplement_periods (date);

CREATE INDEX ix_supplement_periods_domain ON supplement_periods (domain);

CREATE INDEX ix_supplement_periods_supplement ON supplement_periods (supplement_id);

CREATE TABLE weight_logs (
	id SERIAL NOT NULL, 
	weight_kg FLOAT NOT NULL, 
	raw_payload_id INTEGER, 
	note TEXT, 
	superseded BOOLEAN DEFAULT false NOT NULL, 
	date DATE NOT NULL, 
	domain VARCHAR(32) NOT NULL, 
	source VARCHAR(32) DEFAULT 'manual' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT ck_weight_logs_weight_positive CHECK (weight_kg > 0), 
	FOREIGN KEY(raw_payload_id) REFERENCES raw_payloads (id) ON DELETE SET NULL
);

CREATE INDEX ix_weight_logs_raw_payload_id ON weight_logs (raw_payload_id);

CREATE UNIQUE INDEX uq_active_weight_per_date ON weight_logs (date) WHERE superseded = false;

CREATE INDEX ix_weight_logs_date ON weight_logs (date);

CREATE INDEX ix_weight_logs_domain_date ON weight_logs (domain, date);

CREATE INDEX ix_weight_logs_domain ON weight_logs (domain);

CREATE TABLE body_scan_metrics (
	id SERIAL NOT NULL, 
	scan_id INTEGER NOT NULL, 
	metric_key VARCHAR(64) NOT NULL, 
	label VARCHAR(256) NOT NULL, 
	value FLOAT NOT NULL, 
	unit VARCHAR(32), 
	ref_low FLOAT, 
	ref_high FLOAT, 
	segment VARCHAR(16), 
	category VARCHAR(24) DEFAULT 'other' NOT NULL, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(scan_id) REFERENCES body_scans (id) ON DELETE CASCADE
);

CREATE INDEX ix_body_scan_metrics_scan ON body_scan_metrics (scan_id);

CREATE INDEX ix_body_scan_metrics_key ON body_scan_metrics (metric_key);

CREATE TABLE garmin_weight_exports (
	id SERIAL NOT NULL, 
	date DATE NOT NULL, 
	weight_log_id INTEGER, 
	weight_kg FLOAT NOT NULL, 
	measured_at TIMESTAMP WITHOUT TIME ZONE NOT NULL, 
	dispatch_timestamp_ms BIGINT, 
	status VARCHAR(16) DEFAULT 'pending' NOT NULL, 
	attempts INTEGER DEFAULT '0' NOT NULL, 
	last_attempt_at TIMESTAMP WITHOUT TIME ZONE, 
	next_attempt_at TIMESTAMP WITHOUT TIME ZONE, 
	exported_at TIMESTAMP WITHOUT TIME ZONE, 
	remote_sample_pk VARCHAR(64), 
	remote_weight_kg FLOAT, 
	remote_owned BOOLEAN DEFAULT false NOT NULL, 
	last_error TEXT, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	CONSTRAINT uq_garmin_weight_exports_date UNIQUE (date), 
	CONSTRAINT ck_garmin_weight_exports_weight_positive CHECK (weight_kg > 0), 
	FOREIGN KEY(weight_log_id) REFERENCES weight_logs (id) ON DELETE SET NULL
);

CREATE INDEX ix_garmin_weight_exports_weight_log_id ON garmin_weight_exports (weight_log_id);

CREATE INDEX ix_garmin_weight_exports_status_next ON garmin_weight_exports (status, next_attempt_at);

CREATE TABLE hevy_exercises (
	id SERIAL NOT NULL, 
	workout_id INTEGER NOT NULL, 
	exercise_index INTEGER NOT NULL, 
	title VARCHAR(256) NOT NULL, 
	exercise_template_id VARCHAR(64), 
	notes TEXT, 
	superset_id INTEGER, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(workout_id) REFERENCES hevy_workouts (id) ON DELETE CASCADE
);

CREATE INDEX ix_hevy_exercises_template ON hevy_exercises (exercise_template_id);

CREATE INDEX ix_hevy_exercises_workout ON hevy_exercises (workout_id);

CREATE TABLE hevy_sets (
	id SERIAL NOT NULL, 
	exercise_id INTEGER NOT NULL, 
	set_index INTEGER NOT NULL, 
	set_type VARCHAR(16) NOT NULL, 
	weight_kg FLOAT, 
	reps INTEGER, 
	rpe FLOAT, 
	distance_m FLOAT, 
	duration_seconds INTEGER, 
	created_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	updated_at TIMESTAMP WITHOUT TIME ZONE DEFAULT now() NOT NULL, 
	PRIMARY KEY (id), 
	FOREIGN KEY(exercise_id) REFERENCES hevy_exercises (id) ON DELETE CASCADE
);

CREATE INDEX ix_hevy_sets_exercise ON hevy_sets (exercise_id);