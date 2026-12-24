//! Channel selection, clipping and Telegram wire-format payloads.
//! Ported from `tests/test_proactive_channel.py` (wire/format section).

use serde_json::json;
use vitals_core::config::CoreConfig;
use vitals_notify::channels::{
    build_callback_payload, build_edit_payload, build_notifier, build_send_payload, clip, keyboard,
    Buttons, Notifier, TelegramNotifier, MAX_TEXT, TELEGRAM_API,
};

#[test]
fn build_notifier_needs_both_token_and_chat() {
    let mut cfg = CoreConfig::defaults();
    cfg.telegram_bot_token = "t".to_string();
    cfg.telegram_chat_id = String::new();
    assert!(build_notifier(Some(&cfg)).is_none());

    cfg.telegram_chat_id = "424242".to_string();
    let notifier = build_notifier(Some(&cfg)).expect("telegram notifier");
    assert_eq!(notifier.channel(), "telegram");

    let mut only_chat = CoreConfig::defaults();
    only_chat.telegram_chat_id = "424242".to_string();
    assert!(build_notifier(Some(&only_chat)).is_none());

    assert!(build_notifier(Some(&CoreConfig::defaults())).is_none());
}

#[test]
fn buttons_and_reply_are_sent_in_telegram_shape() {
    let buttons: Buttons = vec![("не то".to_string(), "mis:abc".to_string())];
    let payload =
        build_send_payload("424242", "текст", Some(&buttons), Some("55")).expect("payload");
    assert_eq!(
        payload,
        json!({
            "chat_id": "424242",
            "text": "текст",
            "reply_markup": {
                "inline_keyboard": [[{"text": "не то", "callback_data": "mis:abc"}]]
            },
            "reply_to_message_id": 55,
            "allow_sending_without_reply": true
        })
    );
    assert!(payload.get("parse_mode").is_none());

    let plain = build_send_payload("424242", "текст", None, None).expect("payload");
    assert_eq!(plain, json!({"chat_id": "424242", "text": "текст"}));
}

#[test]
fn empty_buttons_and_reply_are_not_sent() {
    let empty: Buttons = Vec::new();
    let payload = build_send_payload("424242", "текст", Some(&empty), Some("")).expect("payload");
    assert_eq!(payload, json!({"chat_id": "424242", "text": "текст"}));
}

#[test]
fn invalid_reply_id_is_an_error() {
    assert!(build_send_payload("424242", "текст", None, Some("nope")).is_err());
}

#[test]
fn an_overlong_message_is_truncated_not_dropped() {
    let long = "я".repeat(5000);
    let clipped = clip(&long);
    assert_eq!(clipped.chars().count(), MAX_TEXT);
    assert!(clipped.ends_with('…'));

    let payload = build_send_payload("424242", &long, None, None).expect("payload");
    let text = payload
        .get("text")
        .and_then(|value| value.as_str())
        .expect("text");
    assert_eq!(text.chars().count(), MAX_TEXT);
    assert!(text.ends_with('…'));

    assert_eq!(clip("короткое"), "короткое");
}

#[test]
fn keyboard_renders_one_button_per_row() {
    let buttons: Buttons = vec![
        ("а".to_string(), "1".to_string()),
        ("б".to_string(), "2".to_string()),
    ];
    assert_eq!(
        keyboard(Some(&buttons)),
        json!({
            "inline_keyboard": [
                [{"text": "а", "callback_data": "1"}],
                [{"text": "б", "callback_data": "2"}]
            ]
        })
    );
    assert_eq!(keyboard(None), json!({"inline_keyboard": []}));
    assert_eq!(
        keyboard(Some(&Buttons::new())),
        json!({"inline_keyboard": []})
    );
}

#[test]
fn edit_always_sends_reply_markup_even_when_empty() {
    let buttons: Buttons = vec![("а".to_string(), "1".to_string())];
    let payload = build_edit_payload("424242", "9", "текст", Some(&buttons)).expect("payload");
    assert_eq!(
        payload,
        json!({
            "chat_id": "424242",
            "message_id": 9,
            "text": "текст",
            "reply_markup": {
                "inline_keyboard": [[{"text": "а", "callback_data": "1"}]]
            }
        })
    );
    let cleared = build_edit_payload("424242", "9", "текст", None).expect("payload");
    assert_eq!(
        cleared,
        json!({
            "chat_id": "424242",
            "message_id": 9,
            "text": "текст",
            "reply_markup": {"inline_keyboard": []}
        })
    );
    assert!(build_edit_payload("424242", "bad", "текст", None).is_err());
}

#[test]
fn callback_payload_shape() {
    assert_eq!(
        build_callback_payload("cb-1", "Записал"),
        json!({"callback_query_id": "cb-1", "text": "Записал"})
    );
}

#[test]
fn telegram_notifier_defaults_and_base_url_trim() {
    let notifier = TelegramNotifier::new("token", "424242");
    assert_eq!(notifier.chat_id(), "424242");
    assert_eq!(notifier.base_url(), TELEGRAM_API);

    let custom = TelegramNotifier::with_base_url("token", "424242", "https://example.test/");
    assert_eq!(custom.base_url(), "https://example.test");
    assert_eq!(custom.channel(), "telegram");
}
