# vitals-integrations

External integration clients for the Vitals Rust workspace.

| Module | Responsibility |
|---|---|
| `garmin` | `GarminClient` over the built-in `garmin_proto` client: token resume/cache, Redis login breaker, daily bundle, weight read/write/delete, paginated activities, activity details |
| `hevy` | `HevyClient` over the Hevy public `/v1` REST API (workout count + paginated event feed) |
| `llm` | `LlmClient` OpenAI-compatible OpenRouter chat completions + JSON extraction helpers |
| `vision` | base64 `data:` URL helpers for image/PDF-page vision input |
| `telegram` | `TelegramNotifier`, `send_message`, inbound update parsing (`parse_update`, `chat_id_of`) |
| `esphome` | `StationClient` + `parse_snapshot` for the ESPHome station contract v1 |
| `cubic` | HelloCubic-Lite JPEG upload/switch HTTP helper |

## Garmin token format

The built-in `garmin_proto` client persists an OAuth1 + OAuth2 token pair
compatible with existing session files and Redis caches:

* Redis key `garmin:session` stores JSON `{"oauth1": {…}, "oauth2": {…}}`
  with a 24 h TTL.
* Disk store uses `oauth1_token.json` + `oauth2_token.json` in
  `VITALS_GARMIN_TOKEN_DIR`, not legacy `garmin_tokens.json`.

Old DI-token sessions and malformed/truncated values fail local validation and
are ignored (falling through to disk, then the breaker-guarded fresh login).
Resumed clients are constructed with empty credentials and only call local
`load_token` / `load_token_by_file`; reads never call `login()`.
The login breaker keys are unchanged: `garmin:login_attempts` (24 h TTL, max
3) and `garmin:login_pause` (6 h).

`garmin_proto` retries HTTP 429/427 up to 3 times by default; `GarminConfig`
defaults `rate_limit_retries` to `0` to match fail-fast behaviour.
`GarminClient` exports and re-saves tokens to Redis/disk after each call/batch
when a lazy OAuth2 refresh updated them.

Endpoint notes:

* sleep and daily heart rate use authenticated raw GETs with `{displayName}`
  (and `nonSleepBufferMinutes=60` for sleep);
* body composition uses `get_weigh_ins(day, Some(day))` (`dateRange` →
  `totalAverage`);
* daily weigh-ins use raw `GET /weight-service/weight/dayview/{date}?includeAll=true`;
* empty 2xx bodies (`""`) normalize to `{}` (204 semantics);
* activities paginate `search_activities` 20 at a time (max 2000 pages) and
  propagate upstream errors, keeping login errors distinct.

### Garmin API surface

`GarminClient` exposes inherent async methods (all returning
`Result<_, GarminError>` unless noted):

* `new(config: GarminConfig, redis: Option<RedisHandle>) -> Self`
* `from_config(core: &CoreConfig, redis: Option<RedisHandle>) -> Self`
* `config() -> &GarminConfig`, `is_configured() -> bool`,
  `token_warnings() -> Vec<String>`, `clear_cached_session(&self)`
* `fetch_daily(jiff::civil::Date) -> Value`
* `fetch_summary(jiff::civil::Date) -> Value`
* `fetch_user_summary`, `fetch_sleep`, `fetch_rhr`, `fetch_hrv`, `fetch_stress`,
  `fetch_heart_rate`, `fetch_training_readiness`, `fetch_max_metrics`,
  `fetch_training_status`, `fetch_body_battery`, `fetch_body_composition`
  (each `jiff::civil::Date -> Value`)
* `fetch_daily_weigh_ins(jiff::civil::Date) -> Value`
* `add_weigh_in(f64, jiff::civil::DateTime) -> Value`
* `delete_weigh_in(&str, jiff::civil::Date) -> Value`
* `fetch_activities(jiff::civil::Date, jiff::civil::Date) -> Vec<Value>`
* `fetch_activity_details(u64) -> Value`

A `GarminOperations` `#[async_trait]` trait mirrors the fetch methods for
service-level fakes. `login_breaker_state(Option<&RedisHandle>)` returns
`LoginBreakerState { used, max, paused }`.

## Other public helpers

* Hevy: `HevyClient::{new, from_config, is_configured, workout_count,
  fetch_workout_events_page(since, page, page_size),
  fetch_workout_events(since)}`. Errors: `HevyError::{NotConfigured, Api { status_code, message }, Request}`.
* LLM: `LlmClient::{new, from_config, complete_text(prompt, CompleteOptions),
  extract_json(prompt, ExtractOptions), ping}`. `build_complete_request`,
  `build_extract_request`, `parse_chat_completion`, `parse_extract_content`,
  `parse_json_object` are public pure helpers. Request timeout is 90 s, no
  retries, optional `HTTP-Referer` / `X-Title` attribution headers, model
  defaults/fallback matching Python. `extract_json` additionally strips
  markdown fences and extracts an embedded balanced JSON object; truncated
  (`finish_reason == "length"`) and blank/non-JSON replies still return
  `_truncated` / `_unparsed` payloads exactly like Python.
* Telegram: `TelegramNotifier::{new, with_base_url, from_config, send, edit,
  answer_callback}`, free `send_message(&TelegramConfig, chat_id, text,
  buttons, reply_to)`, `call_bot_api`, `chat_id_of`, `parse_update`. The client
  sends plain text and clips long messages to 4095 characters plus `…`.
* ESPHome: `StationClient::{new, with_timeouts, from_config, snapshot}` and
  `parse_snapshot(&[u8])`. Stable error codes and strict base-URL/path/size
  guards match Python; non-finite JSON numeric tokens (`NaN`, `Infinity`,
  `-Infinity`) are handled as missing readings instead of parse failures.
* Cubic: `upload_and_set(base_url, filename, jpeg_bytes, timeout)` performs the
  multipart upload + `set?img=` + `set?theme=2` sequence.

## Known limitations

* **PDF vision rasterisation**: uses the `pdftoppm` binary from `poppler-utils`
  (installed in the runtime Docker image) at 150 dpi, up to the caller's page
  limit. Hosts without poppler report `VisionError::PdfRasterizerUnavailable`;
  callers that render pages themselves can encode PNGs with
  `vision::pdf_pages_to_image_urls`.
* **Garmin real-account transport**: `garmin_proto` uses `axios/1.18.1` UA
  and rustls over `reqwest`; verify a fresh login and one read per endpoint
  against a real account when protocol changes are made.
* `RedisHandle` hides individual Redis command errors; the login breaker
  treats a non-positive increment as fail-closed, and breaker-state reads
  report `paused: None` when Redis is absent or fails `ping`.
* Garmin token resume is local-only (no network validation). An API-rejected
  cached token is never escalated to a credential login; the first read fails
  after the crate's one refresh attempt. Use `clear_cached_session()` (and
  remove the disk token files if they hold the rejected session) to force a
  breaker-guarded fresh login on the next client.
